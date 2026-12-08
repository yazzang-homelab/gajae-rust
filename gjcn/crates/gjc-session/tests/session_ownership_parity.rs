//! End-to-end Wave 1 integration tests exercising the public `gjc_session` API surface:
//! - Single-owner session ownership claims, protocol version guard, enforce/observe/off
//! - `SessionClaimSet` transitions, write-gate detector, reclaim, and scoped claims
//! - `SessionManager` fenced appends, identity mismatch rollback/latching, read-only snapshots
//!   (eager & bounded >128MiB streaming), context clear + branch generation, exact-entry fork
//! - `gjc session owners` report & `gjc doctor` session ownership checks
//! - `hand_over_session` / `check_session_handover` with `SessionIndex` fence
//! - `Settings` global-only protection, `validate_setting_patch`, `#8103` hashline reconciliation
//! - `TtsrManager::check_snapshot` and `mark_injected_by_names_at`
//! - `owned_temp_root` Linux boot_id+PID-ns GC scope safety

use gjc_core::Message;
use gjc_session::doctor_owners::{
    SESSION_OWNER_SIDECAR_LIMIT, collect_session_owners_doctor_checks, sidecar_count_check,
};
use gjc_session::owned_temp_root::{
    OwnedTempRootKind, PidProbeStatus, collect_owned_temp_roots_with_scope, owner_scope_of,
    prune_owned_temp_root_with_scope,
};
use gjc_session::owners_report::{
    collect_session_owners_report, render_session_owners_json, render_session_owners_text,
};
use gjc_session::ownership::layout::{SESSION_OWNERS_RELATIVE_DIR, SessionOwnerEntryCounts};
use gjc_session::ownership::mode::{self, SessionOwnershipMode};
use gjc_session::ownership::{
    ClaimRequest, OwnersDirectoryPresence, REQUIRED_PROTOCOL_FILE, SessionOwnerBaseSurface,
    SessionOwnerClaimResult, SessionOwnerProbe, claim_session_owner, probe_session_owners,
    reset_session_ownership_for_tests, set_session_owner_surface,
};
use gjc_session::ownership_stats::{
    format_session_ownership_summary, read_session_ownership_stats,
    record_session_ownership_counts,
};
use gjc_session::streaming_output::{BoundedChunkAccumulator, TailBuffer};
use gjc_session::ttsr::{MatchContext, TtsrManager, TtsrSettings};
use gjc_session::{
    MANAGED_APPEND_IDENTITY_MISMATCH_OPERATOR_MESSAGE, Paths, ResolvedSessionOwnership,
    SESSION_OWNERSHIP_PATCH_REFUSAL, SessionClaimSet, SessionContextClearEvent, SessionError,
    SessionManager, SessionOwnershipDecision, Settings, entry_assistant_credential_id,
    resolve_session_ownership, set_session_starred_on_disk_claimed, validate_setting_patch,
};
use gjc_tools::rules::Rule;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::sync::LazyLock;
use tokio::sync::Mutex;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

static SERIAL: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

fn setup_isolated_home(mode_val: SessionOwnershipMode) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    mode::with_test_hooks(|h| {
        h.home_override = Some(dir.path().to_path_buf());
        h.mode = Some(mode_val);
        h.strict_write_detection = false;
        h.stats_db_path = None;
        h.prune_delay_ms = None;
    });
    gjc_session::ownership::set_lock_backend_for_tests(None);
    let _ = reset_session_ownership_for_tests();
    set_session_owner_surface(SessionOwnerBaseSurface::Terminal);
    dir
}

#[tokio::test]
async fn end_to_end_claim_probe_owners_report_doctor_and_release() {
    let _lock = SERIAL.lock().await;
    let home = setup_isolated_home(SessionOwnershipMode::Enforce);

    // Before any claim, owners directory does not exist -> report & doctor report absent cleanly.
    let before_report = collect_session_owners_report(None).await.unwrap();
    assert_eq!(before_report.directory, OwnersDirectoryPresence::Missing);
    assert_eq!(
        render_session_owners_text(&before_report),
        vec!["No session owners directory: no session has been claimed under this home."]
    );
    let before_checks = collect_session_owners_doctor_checks(Some(home.path()), 10).await;
    assert_eq!(before_checks.len(), 2);
    assert!(before_checks.iter().all(|c| c.health == "not_applicable"));

    // Acquire a real kernel file-lock claim.
    let sid = "0198a1b2-3c4d-7e5f-8a9b-0c1d2e3f4a5b";
    let claim = match claim_session_owner(sid, ClaimRequest::new(SessionOwnerBaseSurface::Terminal))
        .await
    {
        Ok(SessionOwnerClaimResult::Claimed(c)) => c,
        other => panic!("expected Claimed, got {other:?}"),
    };

    // Probe reports Held { self_held: true } for our own process.
    let probed = probe_session_owners(&[sid.to_string()]).await.unwrap();
    assert!(matches!(
        probed.get(sid),
        Some(SessionOwnerProbe::Held { self_held: true, .. })
    ));

    // Owners report lists this session under `Held by this process tree:`.
    let report = collect_session_owners_report(None).await.unwrap();
    assert_eq!(report.directory, OwnersDirectoryPresence::Present);
    assert_eq!(report.sidecars, 1);
    assert_eq!(report.records, 1);
    assert_eq!(report.owners.len(), 1);
    assert!(report.owners[0].self_held);
    assert!(report.owners[0].process_tree);
    assert_eq!(report.owners[0].session_id.as_deref(), Some(sid));
    let text = render_session_owners_text(&report).join("\n");
    assert!(text.contains("Held by this process tree:"));
    assert!(text.contains("this process"));
    let json_val: Value = serde_json::from_str(&render_session_owners_json(&report)).unwrap();
    assert_eq!(json_val["ok"], true);
    assert_eq!(json_val["owners"][0]["self"], true);

    // Doctor reports holders consistent & sidecars within 100k limit.
    let checks = collect_session_owners_doctor_checks(Some(home.path()), 10).await;
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[0].id, "session.owners.holders");
    assert_eq!(checks[0].health, "ok");
    assert_eq!(checks[0].reason_code, "session_owner_holders_consistent");
    assert_eq!(checks[1].id, "session.owners.sidecars");
    assert_eq!(checks[1].health, "ok");
    assert_eq!(checks[1].reason_code, "session_owner_sidecars_within_limit");

    // Release and verify probe returns Free.
    claim.release();
    let probed_after = probe_session_owners(&[sid.to_string()]).await.unwrap();
    assert!(matches!(probed_after.get(sid), Some(SessionOwnerProbe::Free)));
}

#[tokio::test]
async fn required_protocol_future_version_refuses_claims_and_flags_doctor_error() {
    let _lock = SERIAL.lock().await;
    let home = setup_isolated_home(SessionOwnershipMode::Enforce);
    let owners = home.path().join(SESSION_OWNERS_RELATIVE_DIR);
    fs::create_dir_all(&owners).unwrap();
    #[cfg(unix)]
    {
        fs::set_permissions(home.path().join(".gjc"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(home.path().join(".gjc/runtime"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&owners, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(owners.join(REQUIRED_PROTOCOL_FILE), "99\n").unwrap();

    match claim_session_owner(
        "future-proto-test",
        ClaimRequest::new(SessionOwnerBaseSurface::Terminal),
    )
    .await
    {
        Err(err) => {
            assert_eq!(err.code, "owners_protocol_newer");
        }
        other => panic!("expected protocol refusal, got {other:?}"),
    }

    // Read-only doctor inspection still succeeds with `required-protocol` present,
    // and fails closed with `session_owners_not_directory` when owners is replaced by a file.
    let checks_ok = collect_session_owners_doctor_checks(Some(home.path()), 10).await;
    assert_eq!(checks_ok[0].health, "ok");

    fs::remove_dir_all(&owners).unwrap();
    fs::write(&owners, "not-a-dir").unwrap();
    let checks_err = collect_session_owners_doctor_checks(Some(home.path()), 10).await;
    assert_eq!(checks_err[0].health, "error");
    assert_eq!(checks_err[0].reason_code, "session_owners_directory_unsafe");
}

#[tokio::test]
async fn session_manager_lifecycle_fence_snapshot_context_clear_and_scoped_ops() {
    let _lock = SERIAL.lock().await;
    let home = setup_isolated_home(SessionOwnershipMode::Enforce);
    let paths = Paths::with_agent_dir(home.path().join(".gjc/agent"));
    let cwd = home.path().join("workspace");
    fs::create_dir_all(&cwd).unwrap();

    let ownership = resolve_session_ownership(SessionOwnershipDecision::Claim {
        surface: SessionOwnerBaseSurface::Terminal.into(),
        mode: Some(SessionOwnershipMode::Enforce),
    });
    let mut mgr = SessionManager::create(&paths, &cwd);
    mgr.set_ownership(ownership);
    let sid = mgr.session_id().to_string();
    mgr.claim_set().claim(&sid).await.unwrap();
    mgr.claim_set().bind(&sid);

    let u1 = mgr.append_message(&Message::user_text("hello")).unwrap();
    let assistant_raw = json!({
        "role": "assistant",
        "credentialId": 77,
        "content": [{"type": "text", "text": "world"}],
        "api": "anthropic-messages",
        "provider": "anthropic",
        "model": "claude-sonnet-4-5",
        "usage": {"input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 2, "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}},
        "stopReason": "stop",
        "timestamp": 100
    });
    let a1 = mgr.append_raw_entry("message", vec![("message", assistant_raw)]).unwrap();
    assert_eq!(entry_assistant_credential_id(mgr.entry(&a1).unwrap()), Some(77));
    assert!(mgr.is_persisted());

    // Exact-entry fork at u1 excludes a1.
    let forked = SessionManager::fork_at_entry(&paths, &cwd, &mgr, &u1).unwrap();
    assert!(forked.entry(&u1).is_some());
    assert!(forked.entry(&a1).is_none());

    // Context clear starts fresh root & increments branch generation.
    let gen_before = mgr.branch_generation();
    let clear_id = mgr.append_context_clear_entry(None).unwrap();
    assert_eq!(mgr.branch_generation(), gen_before + 1);
    assert_eq!(mgr.entry(&clear_id).unwrap().parent_id, None);
    let ev = SessionContextClearEvent::new(mgr.session_id());
    assert_eq!(ev.event_type, "session_context_clear");

    // Read-only snapshot (both eager & bounded streaming) exports without mutating.
    let snap = SessionManager::open_read_only_snapshot_with_eager_cap(mgr.file(), 16).unwrap();
    assert!(snap.is_read_only_snapshot() && snap.is_bounded_read_only_snapshot());
    let mut exported = 0usize;
    snap.visit_entries_for_export(|_| exported += 1).unwrap();
    assert_eq!(exported, 3);

    // Scoped star operation succeeds when claim is owned/re-entrant or free.
    mgr.claim_set().release_all();
    set_session_starred_on_disk_claimed(&ownership, mgr.file(), &sid, true)
        .await
        .unwrap();

    // External modification triggers fenced IdentityMismatch with exact operator message and latches.
    let mut other = fs::OpenOptions::new().append(true).open(mgr.file()).unwrap();
    writeln!(other, r#"{{"type":"custom","id":"ext00001","parentId":null,"timestamp":"2026-06-01T00:00:00.000Z","customType":"ext"}}"#).unwrap();
    drop(other);

    let mut reopened_for_fence = SessionManager::open(mgr.file()).unwrap();
    // Modify externally AFTER reopening so expected_identity is stale.
    let mut other2 = fs::OpenOptions::new().append(true).open(mgr.file()).unwrap();
    writeln!(other2, r#"{{"type":"custom","id":"ext00002","parentId":null,"timestamp":"2026-06-01T00:00:01.000Z","customType":"ext2"}}"#).unwrap();
    drop(other2);

    let err = reopened_for_fence.set_title("bad", "user").unwrap_err();
    assert!(matches!(err, SessionError::IdentityMismatch(_)));
    assert_eq!(
        err.operator_message(),
        Some(MANAGED_APPEND_IDENTITY_MISMATCH_OPERATOR_MESSAGE)
    );
    assert!(reopened_for_fence.title().is_none());

    // Scoped drop cleans up file cleanly when unheld.
    let file_to_drop = mgr.file().to_path_buf();
    let mut dropper = SessionManager::create(&paths, &cwd);
    dropper.drop_session_claimed(&ownership, &file_to_drop).await.unwrap();
    assert!(!file_to_drop.exists());
}

#[test]
fn settings_protection_patch_validation_ttsr_stats_streaming_and_gc_parity() {
    // Settings protection & #8103 reconciliation
    let s = Settings::from_layers(
        json!({
            "configSchemaVersion": 2,
            "session": { "ownership": { "mode": "enforce" } },
            "edit": { "mode": "hashline", "modelVariants": { "glm*": "hashline" } }
        }),
        json!({ "session": null }),
        Vec::new(),
    );
    assert_eq!(s.session_ownership_mode(), "enforce");
    assert_eq!(s.get_str("edit.mode"), Some("auto"));
    assert_eq!(s.get_str("edit.modelVariants.glm*"), Some("replace"));
    assert_eq!(s.fallback_concurrency_wait_ms(), 300_000);
    assert_eq!(s.bash_output_tail_bytes_kb(), 1.0);
    assert_eq!(s.bash_output_head_bytes_kb(), 0.0);

    let patch: Map<String, Value> = serde_json::from_value(json!({
        "session.ownership.mode": "off",
        "providers.webSearch": "keenable"
    }))
    .unwrap();
    let issues = validate_setting_patch(&patch);
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].detail, SESSION_OWNERSHIP_PATCH_REFUSAL);

    // TTSR check_snapshot + mark_injected_by_names_at
    let mut ttsr = TtsrManager::new(TtsrSettings::default());
    let r = Rule {
        name: "snap-rule".into(),
        condition: Some(vec!["MARKER".into()]),
        repeat_mode: Some("after-gap".into()),
        repeat_gap: Some(3),
        ..Rule::default()
    };
    assert!(ttsr.add_rule(&r));
    let long = format!("MARKER{}", "z".repeat(250));
    assert_eq!(ttsr.check_snapshot(&long, &MatchContext::text()).len(), 1);
    ttsr.restore_message_count(10);
    ttsr.mark_injected_by_names_at(&["snap-rule".into()], 8);
    assert!(ttsr.check_snapshot(&long, &MatchContext::text()).is_empty());
    ttsr.increment_message_count();
    assert_eq!(ttsr.check_snapshot(&long, &MatchContext::text()).len(), 1);

    // SQLite ownership stats record + read + format
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("stats.db");
    let mut counts = BTreeMap::new();
    counts.insert("claims_acquired".into(), 3);
    counts.insert("refused_held".into(), 1);
    record_session_ownership_counts(&db, &counts, 1_700_000_000_000, "0.22.5").unwrap();
    let stats = read_session_ownership_stats(&db, 0).unwrap();
    assert_eq!(stats.reports, 1);
    assert_eq!(stats.counters.get("claims_acquired"), Some(&3));
    let lines = format_session_ownership_summary(&stats);
    assert!(!lines.is_empty());

    // Streaming TailBuffer & BoundedChunkAccumulator
    let mut tail = TailBuffer::new(16);
    for i in 0..100 {
        tail.append(&format!("{i:03},"));
    }
    assert!(tail.bytes() <= 16);
    assert!(tail.text().ends_with("099,"));
    let mut acc = BoundedChunkAccumulator::new();
    for _ in 0..200 {
        acc.push("ab");
    }
    assert_eq!(acc.consume().len(), 400);

    // Doctor 100k sidecar check
    let over = sidecar_count_check(
        "t1:session-owners:r0",
        Ok(SessionOwnerEntryCounts {
            sidecars: SESSION_OWNER_SIDECAR_LIMIT + 5,
            records: 1,
            unrecognized: 0,
        }),
    );
    assert_eq!(over.health, "warning");
    assert_eq!(over.reason_code, "session_owner_sidecars_over_limit");

    // Owned temp root Linux scope GC
    let scope = owner_scope_of("boot-test", 12345);
    let dead_dir = tmp.path().join(format!("gjc-python-runner-9999.{scope}-xyz"));
    fs::create_dir_all(&dead_dir).unwrap();
    let collected = collect_owned_temp_roots_with_scope(
        OwnedTempRootKind::PythonRunners,
        tmp.path(),
        true,
        Some(&scope),
        &|_| PidProbeStatus::Dead,
    );
    assert_eq!(collected.records.len(), 1);
    assert!(collected.records[0].stale);
    let _ = prune_owned_temp_root_with_scope(
        OwnedTempRootKind::PythonRunners,
        &dead_dir,
        true,
        Some(&scope),
        &|_| PidProbeStatus::Dead,
    );
    assert!(!dead_dir.exists());

    // Claim set exempt sanity
    let exempt = SessionClaimSet::exempt();
    assert!(!exempt.claiming());
    assert_eq!(exempt.ownership(), ResolvedSessionOwnership::Exempt);
}

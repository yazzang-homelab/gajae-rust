//! Held-session TUI integration, broker handover bridge, and operator error message helpers
//! (upstream `session-ownership.ts`, `session-handover.ts`, `operator-error-message.ts`,
//! `session-held-warning.ts`, `selector-controller.ts` held-session flows).

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use gjc_sdk::broker::{BrokerClient, HEARTBEAT_TTL, read_broker_discovery};
use gjc_session::claim_set::{
    ClaimRefusalError, ResolvedSessionOwnership, SessionClaimAttempt, SessionOwnershipDecision,
    attempt_session_claim, claim_refusal, probe_held_sessions, resolve_session_ownership,
    with_scoped_session_claim,
};
use gjc_session::handover::{
    BrokerCloseOutcome, HANDOVER_ACTOR_ID, HANDOVER_ACTOR_NAMESPACE, HANDOVER_CLOSE_TIMEOUT_MS,
    SessionHandoverCheck, SessionHandoverOutcome, SessionHandoverTarget,
    SessionHandoverWaitOptions, check_session_handover, hand_over_session,
};
use gjc_session::ownership::{
    OperatorError, SessionHeldError, SessionOwnerBaseSurface, SessionOwnerClaim,
    SessionOwnerProbe, probe_session_owner, session_held_fork_command, session_held_forked_notice,
    session_held_warning, session_owner_holder_marker, set_session_owner_gjc_version,
    set_session_owner_surface,
};
use gjc_session::session::{SessionError, SessionManager};
use gjc_session::{Paths, SessionOwnershipMode};
use gjc_tui::component::ComponentRef;
use gjc_ui::components::session_held_warning::{
    HeldSessionChoice, HeldSessionWarning, HeldSessionWarningOptions, create_held_session_warning,
};
use serde_json::{Value, json};

use super::driver::App;

const BROKER_CONNECT_TIMEOUT: Duration = Duration::from_millis(3_000);

/// Status line shown when a held-session refusal flow on turn submit is cancelled by the user
/// (matches upstream `input-controller.ts`).
pub const TURN_REFUSAL_CANCELLED_STATUS: &str =
    "Session stays with the other host. Your draft is still in the editor — run /resume to open a fork or switch sessions.";

/// Configure the process-wide session owner surface (`terminal`) and GJC version once on TUI launch.
pub fn configure_terminal_surface() {
    set_session_owner_surface(SessionOwnerBaseSurface::Terminal);
    set_session_owner_gjc_version(crate::VERSION);
}

/// Resolved ownership decision for interactive TUI terminal operations.
pub fn terminal_ownership() -> ResolvedSessionOwnership {
    resolve_session_ownership(SessionOwnershipDecision::Claim {
        surface: SessionOwnerBaseSurface::Terminal.into(),
        mode: None,
    })
}

/// Convert a `gjc_session` held-session warning into the `gjc_ui` dialog warning type.
pub fn ui_held_warning(err: &SessionHeldError) -> HeldSessionWarning {
    let w = session_held_warning(err);
    HeldSessionWarning { heading: w.heading, lines: w.lines }
}

/// Extract the human-readable operator sentence from a [`SessionError`], falling back to its Display string.
pub fn session_error_message(err: &SessionError) -> String {
    if let Some(op) = err.operator_message() {
        return op.to_string();
    }
    err.to_string()
}

/// Extract the operator sentence from any [`OperatorError`] if present, otherwise `fallback`.
#[allow(dead_code)]
pub fn operator_error_message(err: &(dyn OperatorError + 'static), fallback: &str) -> String {
    err.operator_message()
        .filter(|s| !s.trim().is_empty())
        .map_or_else(|| fallback.to_string(), str::to_string)
}

/// Extract the operator sentence from a [`ClaimRefusalError`].
pub fn refusal_message(err: &ClaimRefusalError) -> String {
    err.operator_message().to_string()
}

/// Whether a [`SessionError`] indicates another process modified the transcript on disk.
pub fn is_external_session_change(err: &SessionError) -> bool {
    matches!(err, SessionError::IdentityMismatch(_))
}

/// Whether a failure string represents an unsent-turn refusal (prompt ingress or ownership refusal)
/// where nothing was recorded and the composer draft should be handed back.
#[allow(dead_code)]
pub fn is_unsent_turn_refusal_message(message: &str) -> bool {
    message.contains("session_held")
        || message.contains("open for writing in")
        || message.contains("prompt_ingress_busy")
        || message.contains("session_in_transition")
        || message.contains("session_ownership")
        || message.contains("transcript_busy")
}

/// Format a refusal error when switching/resuming fails because another process holds the target
/// (matches upstream `selector-controller.ts` `/resume` catch formatting).
#[allow(dead_code)]
pub fn format_resume_held_error(err: &SessionHeldError, session_dir: Option<&Path>) -> String {
    let base = err.operator_message.as_str();
    let dir_str = session_dir.map(|p| p.to_string_lossy().into_owned());
    let opts = gjc_session::ownership::ForkCommandOptions {
        print: false,
        source: None,
        session_dir: dir_str.as_deref(),
    };
    match session_held_fork_command(&err.session_id, opts) {
        Some(cmd) => format!("{base} To continue it in a copy, quit and run: {cmd}"),
        None => base.to_string(),
    }
}

/// Read the session `id` from the header line of a transcript file without mutating or claiming it.
pub fn read_session_id_from_file(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = vec![0u8; 4096];
    let n = file.read(&mut buf).ok()?;
    buf.truncate(n);
    let text = String::from_utf8_lossy(&buf);
    let first_line = text.lines().next()?;
    let header: Value = serde_json::from_str(first_line).ok()?;
    if header.get("type").and_then(Value::as_str) != Some("session") {
        return None;
    }
    header
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Probe which session IDs are currently held by another process under `Enforce`.
pub async fn probe_held_map(
    ownership: ResolvedSessionOwnership,
    session_ids: &[String],
) -> Option<HashMap<String, SessionHeldError>> {
    probe_held_sessions(ownership, session_ids).await
}

/// Convert a map of held session errors into `(session_id, marker)` pairs for `SessionSelectorComponent`.
pub fn held_markers(held: &HashMap<String, SessionHeldError>) -> Vec<(String, String)> {
    held.iter()
        .map(|(id, err)| (id.clone(), session_owner_holder_marker(err.holder.as_ref()).to_string()))
        .collect()
}

/// Re-probe one session synchronously via a tokio handle (for `SessionSelectorComponent::HeldSessionCheck`).
pub fn probe_one_held_blocking(
    handle: &tokio::runtime::Handle,
    ownership: ResolvedSessionOwnership,
    session_id: &str,
) -> Result<Option<SessionHeldError>, String> {
    if !matches!(
        ownership,
        ResolvedSessionOwnership::Claim { mode: SessionOwnershipMode::Enforce, .. }
    ) {
        return Ok(None);
    }
    let sid = session_id.to_string();
    let probe = tokio::task::block_in_place(|| handle.block_on(probe_session_owner(&sid)))?;
    let SessionOwnerProbe::Held { self_held: false, holder } = probe else {
        return Ok(None);
    };
    let outcome = gjc_session::claim_set::SessionClaimOutcome::Held { holder };
    match claim_refusal(ownership, session_id, Some(&outcome)) {
        Some(ClaimRefusalError::Held(err)) => Ok(Some(err)),
        Some(ClaimRefusalError::Ownership(err)) => Err(err.operator_message),
        None => Ok(None),
    }
}

/// Attempt an admission claim on `session_id` before switching to it (matches upstream `switchTargetAdmission`).
/// Returns `Ok(Some(claim))` when claimed, `Ok(None)` when ownership is off/observe or fail-open,
/// or `Err(ClaimRefusalError)` when enforce refuses.
#[allow(clippy::result_large_err)]
pub async fn switch_target_admission(
    ownership: ResolvedSessionOwnership,
    session_id: &str,
) -> Result<Option<SessionOwnerClaim>, ClaimRefusalError> {
    if !matches!(
        ownership,
        ResolvedSessionOwnership::Claim { mode: SessionOwnershipMode::Enforce, .. }
    ) {
        return Ok(None);
    }
    let attempt = attempt_session_claim(ownership, session_id, None, true).await;
    let outcome = attempt.outcome();
    if let Some(refusal) = claim_refusal(ownership, session_id, Some(&outcome)) {
        return Err(refusal);
    }
    Ok(match attempt {
        SessionClaimAttempt::Claimed(claim) => Some(claim),
        _ => None,
    })
}

/// Ask the local SDK broker to close a broker-launched session host between turns (`ifIdle: true`).
/// Mirrors upstream `session-handover.ts:closeIdleHost`.
pub async fn close_broker_idle_host(
    target: SessionHandoverTarget,
    request_key: String,
) -> BrokerCloseOutcome {
    tokio::task::spawn_blocking(move || close_broker_idle_host_blocking(&target, &request_key))
        .await
        .unwrap_or_else(|e| BrokerCloseOutcome::TransportError(e.to_string()))
}

fn close_broker_idle_host_blocking(
    target: &SessionHandoverTarget,
    request_key: &str,
) -> BrokerCloseOutcome {
    let discovery = match read_broker_discovery(&target.agent_dir, HEARTBEAT_TTL) {
        Ok(Some(d)) => d,
        Ok(None) => return BrokerCloseOutcome::TransportError("broker not running".into()),
        Err(e) => return BrokerCloseOutcome::TransportError(e.to_string()),
    };
    let mut client = match BrokerClient::connect(&discovery, BROKER_CONNECT_TIMEOUT) {
        Ok(c) => c,
        Err(e) => return BrokerCloseOutcome::TransportError(e.to_string()),
    };
    let input = json!({
        "sessionId": target.session_id,
        "endpointGeneration": target.endpoint_generation,
        "endpointIncarnation": target.endpoint_incarnation,
        "ifIdle": true,
        "actor": {
            "id": HANDOVER_ACTOR_ID,
            "namespace": HANDOVER_ACTOR_NAMESPACE,
        },
    });
    let frame = client.request_frame(
        "session.close",
        input,
        Some(request_key),
        Duration::from_millis(HANDOVER_CLOSE_TIMEOUT_MS),
    );
    client.close();
    let frame = match frame {
        Ok(f) => f,
        Err(e) => return BrokerCloseOutcome::TransportError(e.to_string()),
    };
    if frame.get("ok") == Some(&json!(true)) {
        return BrokerCloseOutcome::Closed;
    }
    let code = frame
        .get("error")
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("unavailable")
        .to_string();
    BrokerCloseOutcome::Refused { code }
}

/// Check handover eligibility for a held session error.
pub async fn check_handover(
    error: SessionHeldError,
    agent_dir: &Path,
    on_waiting: Option<&mut dyn FnMut()>,
) -> SessionHandoverCheck {
    let opts = SessionHandoverWaitOptions {
        cancel: None,
        on_waiting,
        wait_ms_override: None,
    };
    check_session_handover(error, agent_dir, opts).await
}

/// Non-blocking-budget handover check for synchronous picker selection (`wait_ms_override = 0`).
pub fn check_handover_blocking(
    handle: &tokio::runtime::Handle,
    error: SessionHeldError,
    agent_dir: &Path,
) -> SessionHandoverCheck {
    let dir = agent_dir.to_path_buf();
    tokio::task::block_in_place(|| {
        handle.block_on(async move {
            let opts = SessionHandoverWaitOptions {
                cancel: None,
                on_waiting: None,
                wait_ms_override: Some(0),
            };
            check_session_handover(error, &dir, opts).await
        })
    })
}

/// Bind interactive terminal ownership onto `session`, adopting `preacquired` when it matches the
/// session ID, or claiming the session immediately otherwise.
#[allow(clippy::result_large_err)]
pub async fn attach_session_ownership(
    session: &mut SessionManager,
    preacquired: Option<SessionOwnerClaim>,
) -> Result<(), ClaimRefusalError> {
    if session.is_memory() {
        return Ok(());
    }
    session.set_ownership(terminal_ownership());
    let sid = session.session_id().to_string();
    if let Some(claim) = preacquired {
        if claim.session_id() == sid {
            let _ = session.claim_set().add(claim);
            session.claim_set().bind(&sid);
            session.claim_set().settle();
            return Ok(());
        }
        claim.release();
    }
    session.claim_set().bind(&sid);
    session.claim_set().claim(&sid).await?;
    Ok(())
}

/// Best-effort cleanup of an unused fork copy when switching to it fails or is cancelled
/// (matches upstream `discardUnusedForkCopy`).
pub fn discard_session_file_best_effort(path: &Path) {
    let _ = std::fs::remove_file(path);
    let artifacts = path.with_extension("");
    if artifacts.is_dir() {
        let _ = std::fs::remove_dir_all(&artifacts);
    }
}

/// Execute Continue-here handover against the broker and acquire an admission claim.
pub async fn run_handover(
    error: &SessionHeldError,
    agent_dir: &Path,
    ownership: ResolvedSessionOwnership,
) -> SessionHandoverOutcome {
    hand_over_session(error, agent_dir, ownership, close_broker_idle_host).await
}

/// Fork a held session file by reading an exempt read-only snapshot (never claiming/writing the source)
/// and writing a new session copy in `cwd`'s session store.
pub fn fork_held_session_file(
    paths: &Paths,
    cwd: &Path,
    source_path: &Path,
) -> Result<(PathBuf, String), String> {
    let snapshot = SessionManager::open_read_only_snapshot(source_path)
        .map_err(|e| session_error_message(&e))?;
    let fork = SessionManager::fork_from(paths, cwd, &snapshot)
        .map_err(|e| session_error_message(&e))?;
    let fork_path = fork.file().to_path_buf();
    let fork_id = fork.session_id().to_string();
    Ok((fork_path, fork_id))
}

/// Delete a session file + artifacts directory under a scoped ownership claim so another holder's
/// session is never touched.
pub async fn delete_session_claimed(
    ownership: ResolvedSessionOwnership,
    session_path: &Path,
    session_id: &str,
) -> Result<(), String> {
    let path = session_path.to_path_buf();
    match with_scoped_session_claim(ownership, session_id, "delete", || async move {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        }
        let artifacts = path.with_extension("");
        if artifacts.is_dir()
            && let Err(e) = std::fs::remove_dir_all(&artifacts)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(e.to_string());
        }
        Ok::<(), String>(())
    })
    .await
    {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(e),
        Err(refusal) => Err(refusal.message),
    }
}

/// Star or unstar a non-active session on disk under a scoped ownership claim.
pub async fn set_session_starred_claimed(
    ownership: ResolvedSessionOwnership,
    session_path: &Path,
    session_id: &str,
    starred: bool,
) -> Result<(), String> {
    let path = session_path.to_path_buf();
    let sid = session_id.to_string();
    let action = if starred { "star" } else { "unstar" };
    match with_scoped_session_claim(ownership, session_id, action, || async move {
        gjc_session::session::set_session_starred_on_disk(&path, &sid, starred)
    })
    .await
    {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(e),
        Err(refusal) => Err(refusal.message),
    }
}

/// Flush pending session entries before leaving/quitting without failing on an externally changed
/// transcript (upstream `sessionManager.flushBeforeLeaving()`).
pub fn flush_before_leaving(session: &mut SessionManager, lazy: bool) {
    let res = if lazy { session.flush_persisted() } else { session.flush() };
    if let Err(err) = res
        && !is_external_session_change(&err)
    {
        eprintln!("Warning: failed to flush session: {}", session_error_message(&err));
    }
}

/// Format the forked-held-session status notice.
pub fn forked_held_notice(err: &SessionHeldError) -> String {
    session_held_forked_notice(err)
}

/// Show the held-session warning dialog (`create_held_session_warning`, accelerators `f`/`h`/`c`)
/// inside the running interactive TUI and wait for the user's choice.
pub async fn prompt_held_session_dialog(
    app: &mut App,
    error: &SessionHeldError,
    options: &HeldSessionWarningOptions,
) -> HeldSessionChoice {
    let warning = ui_held_warning(error);
    let slot: Rc<RefCell<Option<HeldSessionChoice>>> = Rc::new(RefCell::new(None));
    let chosen = slot.clone();
    let selector = create_held_session_warning(
        &warning,
        Box::new(move |choice| {
            *chosen.borrow_mut() = Some(choice);
        }),
        options,
    );
    let comp: ComponentRef = Rc::new(RefCell::new(selector));
    app.open_selector(comp.clone(), comp, Box::new(|_, _| {}));
    let choice = app.wait_slot(&slot).await.unwrap_or(HeldSessionChoice::Cancel);
    app.close_selector();
    choice
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_session::ownership::{SessionOwnerHolder, SessionOwnershipError};

    fn sample_held_error() -> SessionHeldError {
        SessionHeldError::new(
            "sess-abc-123",
            Some(SessionOwnerHolder {
                surface: SessionOwnerBaseSurface::Terminal.into(),
                pid: 4242,
                host: None,
                gjc_version: None,
                claimed_at: None,
            }),
        )
    }

    #[test]
    fn session_error_message_prefers_operator_sentence() {
        let held = sample_held_error();
        let expected = held.operator_message.clone();
        let err = SessionError::Held(held);
        assert_eq!(session_error_message(&err), expected);

        let own = SessionOwnershipError::new("owner_protocol_unsupported", None);
        let own_expected = own.operator_message.clone();
        let err2 = SessionError::Ownership(own);
        assert_eq!(session_error_message(&err2), own_expected);
    }

    #[test]
    fn format_resume_held_error_appends_fork_command() {
        let held = sample_held_error();
        let msg = format_resume_held_error(&held, None);
        assert!(msg.contains("To continue it in a copy, quit and run:"));
        assert!(msg.contains("--fork"));
        assert!(msg.contains("sess-abc-123"));
    }

    #[test]
    fn ui_held_warning_maps_heading_and_lines() {
        let held = sample_held_error();
        let ui = ui_held_warning(&held);
        assert!(!ui.heading.is_empty());
        assert!(!ui.lines.is_empty());
    }

    #[test]
    fn read_session_id_from_file_extracts_header_id() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("s.jsonl");
        std::fs::write(
            &file,
            "{\"type\":\"session\",\"version\":5,\"id\":\"abc-99\",\"timestamp\":\"2026-12-08T00:00:00Z\"}\n",
        )
        .unwrap();
        assert_eq!(read_session_id_from_file(&file).as_deref(), Some("abc-99"));
    }

    #[test]
    fn fork_held_session_file_copies_via_readonly_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_agent_dir(tmp.path().join("agent"));
        let cwd = tmp.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let mut src = SessionManager::create(&paths, &cwd);
        src.append_message(&gjc_core::Message::user_text("hello from held session"))
            .unwrap();
        src.flush().unwrap();
        let src_path = src.file().to_path_buf();
        let src_id = src.session_id().to_string();

        let (fork_path, fork_id) = fork_held_session_file(&paths, &cwd, &src_path).unwrap();
        assert_ne!(fork_id, src_id);
        assert!(fork_path.exists());
        let reopened = SessionManager::open(&fork_path).unwrap();
        assert_eq!(reopened.session_id(), fork_id);
        assert!(reopened.entries().iter().any(|e| e.kind == "message"));
    }

    #[test]
    fn flush_before_leaving_swallows_external_identity_mismatch() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_agent_dir(tmp.path().join("agent"));
        let cwd = tmp.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let mut mgr = SessionManager::create(&paths, &cwd);
        mgr.append_message(&gjc_core::Message::user_text("first")).unwrap();
        mgr.flush().unwrap();
        // Mutate the file externally so identity mismatches.
        std::fs::write(mgr.file(), b"{\"type\":\"session\",\"id\":\"other\"}\n").unwrap();
        // Should not panic or abort shutdown.
        flush_before_leaving(&mut mgr, false);
    }
}

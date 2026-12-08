//! `gjc doctor` session ownership checks & probe logic.
//!
//! 1:1 Rust port of upstream:
//! - `packages/coding-agent/src/cli/doctor/session-owners.ts`
//! - `packages/coding-agent/src/cli/doctor/session-owners-probe.ts`
//! - `packages/coding-agent/src/cli/doctor/ids.ts` (`canonicalDigest`)

use crate::ownership::layout::{
    SESSION_OWNERS_RELATIVE_DIR, SessionOwnerEntryCounts, count_session_owner_entries,
};
use crate::ownership::runtime_dir::errno_str;
use crate::ownership::{
    OwnersDirectoryPresence, SessionOwnerRecordState, SessionOwnerSidecarState,
    inspect_session_owners, mode,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Above this many sidecars `gjc doctor` warns (raised from 10k to 100k upstream).
pub const SESSION_OWNER_SIDECAR_LIMIT: usize = 100_000;

/// Recheck delay for a suspect `holder_gone` sidecar before warning (design §2.9).
pub const SESSION_OWNER_RECHECK_MS: u64 = 250;

/// Placeholder target ID emitted by the probe before the collector rewrites it.
pub const PROBE_TARGET_ID: &str = "t1:session-owners:probe";

/// Exact port of upstream `canonicalDigest` (`cli/doctor/ids.ts`).
pub fn canonical_digest(parts: &[&str]) -> String {
    let mut vec = Vec::with_capacity(parts.len() + 1);
    vec.push("gjc-doctor-logical-id-v1");
    vec.extend_from_slice(parts);
    let encoded = serde_json::to_string(&vec).unwrap_or_default();
    let hash = Sha256::digest(encoded.as_bytes());
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for b in hash {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Logical target ID for the session owners directory (`t1:session-owners:r<digest>`).
pub fn session_owners_target_id(owners_dir: &str) -> String {
    format!(
        "t1:session-owners:r{}",
        canonical_digest(&["session-owners", owners_dir])
    )
}

/// Wire-compatible doctor check entry emitted by `session.owners.*` checks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorOwnerCheck {
    pub id: String,
    pub target_id: String,
    pub execution: String,
    pub health: String,
    pub evidence_level: String,
    pub reason_code: String,
    pub evidence: Value,
}

/// Wire-compatible probe receipt emitted by [`collect_session_owners_probe`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorOwnerProbeReceipt {
    pub schema_version: u32,
    pub kind: String,
    pub status: String,
    pub reason_code: String,
    pub checks: Vec<DoctorOwnerCheck>,
}

fn make_check(
    id: &str,
    target_id: &str,
    execution: &str,
    health: &str,
    reason_code: &str,
    evidence: Value,
) -> DoctorOwnerCheck {
    DoctorOwnerCheck {
        id: id.to_string(),
        target_id: target_id.to_string(),
        execution: execution.to_string(),
        health: health.to_string(),
        evidence_level: "observed".to_string(),
        reason_code: reason_code.to_string(),
        evidence,
    }
}

fn make_receipt(
    reason_code: &str,
    execution: &str,
    health: &str,
    evidence: Value,
) -> DoctorOwnerProbeReceipt {
    DoctorOwnerProbeReceipt {
        schema_version: 1,
        kind: "session-owners".to_string(),
        status: "completed".to_string(),
        reason_code: reason_code.to_string(),
        checks: vec![make_check(
            "session.owners.holders",
            PROBE_TARGET_ID,
            execution,
            health,
            reason_code,
            evidence,
        )],
    }
}

/// Build the `session.owners.sidecars` doctor check from a `readdir` count result.
pub fn sidecar_count_check(
    target_id: &str,
    counts: Result<SessionOwnerEntryCounts, Option<String>>,
) -> DoctorOwnerCheck {
    match counts {
        Err(errno) => {
            let evidence = match errno {
                Some(code) if !code.is_empty() => json!({ "errno": code }),
                _ => json!({}),
            };
            make_check(
                "session.owners.sidecars",
                target_id,
                "blocked",
                "unknown",
                "session_owner_sidecars_unreadable",
                evidence,
            )
        }
        Ok(c) => {
            let over = c.sidecars > SESSION_OWNER_SIDECAR_LIMIT;
            make_check(
                "session.owners.sidecars",
                target_id,
                "completed",
                if over { "warning" } else { "ok" },
                if over {
                    "session_owner_sidecars_over_limit"
                } else {
                    "session_owner_sidecars_within_limit"
                },
                json!({
                    "count": c.sidecars,
                    "counts": {
                        "records": c.records,
                        "unrecognized": c.unrecognized,
                        "limit": SESSION_OWNER_SIDECAR_LIMIT,
                    }
                }),
            )
        }
    }
}

/// Run the read-only `session.owners.holders` probe with a 250ms second-look recheck
/// on any suspect `holder_gone` sidecars (never creates the owners directory).
pub async fn collect_session_owners_probe(recheck_ms: u64) -> DoctorOwnerProbeReceipt {
    let first = match inspect_session_owners(None).await {
        Ok(inv) => inv,
        Err(err) => {
            let evidence = match &err.errno {
                Some(e) => json!({ "errno": e }),
                None => json!({}),
            };
            return make_receipt(
                &format!("session_{}", err.code),
                "completed",
                "error",
                evidence,
            );
        }
    };
    if first.directory == OwnersDirectoryPresence::Missing {
        return make_receipt(
            "session_owners_absent",
            "completed",
            "not_applicable",
            json!({}),
        );
    }

    let held: Vec<_> = first
        .held
        .into_iter()
        .filter(|s| s.state == SessionOwnerSidecarState::Held)
        .collect();
    let held_count = held.len();
    let mut gone: Vec<_> = held
        .into_iter()
        .filter(|s| s.record == SessionOwnerRecordState::HolderGone)
        .collect();

    if !gone.is_empty() {
        tokio::time::sleep(Duration::from_millis(recheck_ms)).await;
        let suspects: HashMap<String, Option<u32>> =
            gone.iter().map(|s| (s.key.clone(), s.gone_pid)).collect();
        let keys: Vec<String> = suspects.keys().cloned().collect();
        match inspect_session_owners(Some(&keys)).await {
            Ok(again) => {
                gone = again
                    .held
                    .into_iter()
                    .filter(|s| {
                        s.record == SessionOwnerRecordState::HolderGone
                            && s.state == SessionOwnerSidecarState::Held
                            && suspects.get(&s.key).copied().flatten() == s.gone_pid
                    })
                    .collect();
            }
            Err(err) => {
                let evidence = match &err.errno {
                    Some(e) => json!({ "errno": e }),
                    None => json!({}),
                };
                return make_receipt(
                    &format!("session_{}", err.code),
                    "completed",
                    "error",
                    evidence,
                );
            }
        }
    }

    let has_gone = !gone.is_empty();
    make_receipt(
        if has_gone {
            "session_owner_holder_gone"
        } else {
            "session_owner_holders_consistent"
        },
        "completed",
        if has_gone { "warning" } else { "ok" },
        json!({
            "count": held_count,
            "counts": {
                "holderGone": gone.len(),
            }
        }),
    )
}

fn resolve_owners_dir(home_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(home) = home_dir {
        return Some(home.join(SESSION_OWNERS_RELATIVE_DIR));
    }
    if let Some(home) = mode::test_home_override() {
        return Some(home.join(SESSION_OWNERS_RELATIVE_DIR));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(SESSION_OWNERS_RELATIVE_DIR))
}

/// Collect both `session.owners.holders` and `session.owners.sidecars` doctor checks.
///
/// Mirrors `SESSION_COLLECTOR` in upstream `cli/doctor/session-owners.ts`:
/// if the owners directory does not exist (`ENOENT`), returns `not_applicable` for both
/// checks without running any lock probe.
pub async fn collect_session_owners_doctor_checks(
    home_dir: Option<&Path>,
    recheck_ms: u64,
) -> Vec<DoctorOwnerCheck> {
    let owners_path = resolve_owners_dir(home_dir);
    let owners_str = owners_path
        .as_deref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let target_id = session_owners_target_id(&owners_str);

    let absent = match &owners_path {
        Some(p) if !owners_str.is_empty() => match std::fs::symlink_metadata(p) {
            Ok(_) => false,
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        },
        _ => false,
    };
    if absent {
        return vec![
            make_check(
                "session.owners.holders",
                &target_id,
                "completed",
                "not_applicable",
                "session_owners_absent",
                json!({}),
            ),
            make_check(
                "session.owners.sidecars",
                &target_id,
                "completed",
                "not_applicable",
                "session_owners_absent",
                json!({}),
            ),
        ];
    }

    let counts = match &owners_path {
        Some(p) => count_session_owner_entries(p).map_err(|e| Some(errno_str(&e).to_string())),
        None => Err(None),
    };
    let receipt = collect_session_owners_probe(recheck_ms).await;
    let mut out: Vec<DoctorOwnerCheck> = receipt
        .checks
        .into_iter()
        .filter(|c| c.id == "session.owners.holders")
        .map(|mut c| {
            c.target_id = target_id.clone();
            c
        })
        .collect();
    if out.is_empty() {
        out.push(make_check(
            "session.owners.holders",
            &target_id,
            "blocked",
            "unknown",
            &receipt.reason_code,
            json!({}),
        ));
    }
    out.push(sidecar_count_check(&target_id, counts));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_digest_matches_upstream_sha256_format() {
        let tid = session_owners_target_id("/home/test/.gjc/runtime/session-owners");
        assert!(tid.starts_with("t1:session-owners:r"));
        assert_eq!(tid.len(), "t1:session-owners:r".len() + 64);
        assert_eq!(
            canonical_digest(&["session-owners", "/x"]),
            canonical_digest(&["session-owners", "/x"])
        );
    }

    #[test]
    fn sidecar_check_warns_above_100k_and_passes_at_100k() {
        let tid = session_owners_target_id("/tmp/owners");
        let ok = sidecar_count_check(
            &tid,
            Ok(SessionOwnerEntryCounts {
                sidecars: SESSION_OWNER_SIDECAR_LIMIT,
                records: 10,
                unrecognized: 0,
            }),
        );
        assert_eq!(ok.health, "ok");
        assert_eq!(ok.reason_code, "session_owner_sidecars_within_limit");

        let warn = sidecar_count_check(
            &tid,
            Ok(SessionOwnerEntryCounts {
                sidecars: SESSION_OWNER_SIDECAR_LIMIT + 1,
                records: 10,
                unrecognized: 2,
            }),
        );
        assert_eq!(warn.health, "warning");
        assert_eq!(warn.reason_code, "session_owner_sidecars_over_limit");
        assert_eq!(warn.evidence["count"], SESSION_OWNER_SIDECAR_LIMIT + 1);
        assert_eq!(warn.evidence["counts"]["limit"], SESSION_OWNER_SIDECAR_LIMIT);

        let err = sidecar_count_check(&tid, Err(Some("EACCES".into())));
        assert_eq!(err.execution, "blocked");
        assert_eq!(err.health, "unknown");
        assert_eq!(err.reason_code, "session_owner_sidecars_unreadable");
        assert_eq!(err.evidence["errno"], "EACCES");
    }

    #[tokio::test]
    async fn missing_owners_directory_returns_not_applicable_without_probing() {
        let tmp = tempfile::tempdir().unwrap();
        let checks = collect_session_owners_doctor_checks(Some(tmp.path()), 10).await;
        assert_eq!(checks.len(), 2);
        assert_eq!(checks[0].id, "session.owners.holders");
        assert_eq!(checks[0].health, "not_applicable");
        assert_eq!(checks[0].reason_code, "session_owners_absent");
        assert_eq!(checks[1].id, "session.owners.sidecars");
        assert_eq!(checks[1].health, "not_applicable");
        assert_eq!(checks[1].reason_code, "session_owners_absent");
    }
}

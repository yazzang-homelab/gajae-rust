//! Continue here: handover from a broker-launched host to this terminal.
//!
//! Ported 1:1 from upstream `packages/coding-agent/src/session/session-handover.ts`:
//! - `check_session_handover`: verifies holder is a live broker-launched host (index row carries
//!   `lifecycleRequestId`), waiting up to 8s (100ms poll) if a `sdk-host`/`acp-host` claimed
//!   before publishing its index row.
//! - `hand_over_session`: writes generation-0 fence row (`host_registered` with
//!   `endpointGeneration: 0`), asks the broker to close the host with `ifIdle: true` (30s cap),
//!   takes an admission claim, and ALWAYS withdraws the fence row with retries on transient lock
//!   contention.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gjc_sdk_state::index::{Event, IndexedSession, SessionIndex};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::claim_set::{
    ResolvedSessionOwnership, SessionClaimAttempt, attempt_session_claim, claim_refusal,
};
use crate::ownership::{
    SessionHeldError, SessionOwnerBaseSurface, SessionOwnerClaim, SessionOwnerProbe,
    SessionOwnerSurface, probe_session_owner,
};

pub const SESSION_HANDOVER_BUSY_MESSAGE: &str =
    "The session is running a turn; try again when it finishes.";
pub const HANDOVER_ACTOR_ID: &str = "gjc-continue-here";
pub const HANDOVER_ACTOR_NAMESPACE: &str = "session:handover";
pub const HANDOVER_CLOSE_TIMEOUT_MS: u64 = 30_000;
pub const HOST_PUBLICATION_WAIT_MS: u64 = 8_000;
pub const HOST_PUBLICATION_POLL_MS: u64 = 100;
/// Shared with direct-session registration retries for fence withdrawal.
pub const DIRECT_SESSION_REGISTRATION_ATTEMPTS: usize = 5;

fn is_broker_host_surface(surface: SessionOwnerSurface) -> bool {
    !surface.subagent
        && matches!(surface.base, SessionOwnerBaseSurface::SdkHost | SessionOwnerBaseSurface::AcpHost)
}

/// Derive the broker-compatible opaque authority for one indexed endpoint generation.
/// Matches upstream `packages/coding-agent/src/sdk/broker/endpoint-authority.ts:endpointIncarnation`.
pub fn endpoint_incarnation(row: &IndexedSession, session_id: &str) -> Option<String> {
    let generation = row.endpoint_generation;
    let pid = row.pid;
    let mtime = row.endpoint_mtime_ms.as_ref()?.as_f64()?;
    if !generation.is_finite()
        || generation.fract() != 0.0
        || generation <= 0.0
        || !pid.is_finite()
        || pid.fract() != 0.0
        || pid <= 0.0
        || !mtime.is_finite()
        || mtime <= 0.0
    {
        return None;
    }
    let mut obj = Map::new();
    obj.insert("endpointGeneration".into(), json!(generation as i64));
    obj.insert("endpointMtimeMs".into(), json!(mtime.round() as i64));
    if let Some(fid) = row.endpoint_file_id.as_ref().and_then(Value::as_str) {
        obj.insert("endpointFileId".into(), json!(fid));
    }
    obj.insert("pid".into(), json!(pid as i64));
    obj.insert("sessionId".into(), json!(session_id));
    let serialized = serde_json::to_string(&Value::Object(obj)).ok()?;
    let digest = Sha256::digest(serialized.as_bytes());
    Some(digest.iter().map(|b| format!("{b:02x}")).collect())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHandoverTarget {
    pub session_id: String,
    pub agent_dir: PathBuf,
    pub cwd: String,
    pub endpoint_generation: u64,
    pub endpoint_incarnation: String,
}

#[derive(Debug)]
pub enum SessionHandoverOutcome {
    Closed { claim: Option<SessionOwnerClaim> },
    Refused { message: String },
}

#[derive(Debug)]
pub struct SessionHandoverCheck {
    /// Who to warn about now; `None` once nothing holds the session, so it opens as unheld.
    pub error: Option<SessionHeldError>,
    /// The host Continue here closes, when offered for `error`.
    pub target: Option<SessionHandoverTarget>,
}

#[derive(Default)]
pub struct SessionHandoverWaitOptions<'a> {
    pub cancel: Option<tokio_util::sync::CancellationToken>,
    pub on_waiting: Option<&'a mut dyn FnMut()>,
    /// Test override for wait budget (defaults to `HOST_PUBLICATION_WAIT_MS`).
    pub wait_ms_override: Option<u64>,
}

enum HandoverLookup {
    Found(SessionHandoverTarget),
    None,
    LetGo(SessionOwnerProbe),
}

fn handover_target_in(
    rows: &[&IndexedSession],
    session_id: &str,
    agent_dir: &Path,
) -> Option<SessionHandoverTarget> {
    for row in rows {
        if row.lifecycle_request_id.is_none() {
            continue;
        }
        let incarnation = endpoint_incarnation(row, session_id)?;
        let cwd = row
            .locator
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        return Some(SessionHandoverTarget {
            session_id: session_id.to_string(),
            agent_dir: agent_dir.to_path_buf(),
            cwd,
            endpoint_generation: row.endpoint_generation as u64,
            endpoint_incarnation: incarnation,
        });
    }
    None
}

async fn look_up_handover_target(
    error: &SessionHeldError,
    agent_dir: &Path,
    wait_ms: u64,
    options: &mut SessionHandoverWaitOptions<'_>,
) -> HandoverLookup {
    let Some(holder) = &error.holder else {
        return HandoverLookup::None;
    };
    if holder.host.is_some() {
        return HandoverLookup::None;
    }
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    let mut index = match SessionIndex::new(agent_dir) {
        Ok(i) => i,
        Err(_) => return HandoverLookup::None,
    };
    if index.replay().is_err() {
        return HandoverLookup::None;
    }
    let mut waiting = false;
    loop {
        let list = index.list_sessions(None);
        let matching: Vec<&IndexedSession> = list
            .sessions
            .iter()
            .filter(|row| {
                row.session_id == error.session_id
                    && row.live
                    && row.pid == f64::from(holder.pid)
            })
            .collect();
        if let Some(target) = handover_target_in(&matching, &error.session_id, agent_dir) {
            return HandoverLookup::Found(target);
        }
        let cancelled = options.cancel.as_ref().is_some_and(|c| c.is_cancelled());
        if Instant::now() >= deadline
            || cancelled
            || matching.iter().any(|r| r.endpoint_generation > 0.0)
        {
            return HandoverLookup::None;
        }
        let Ok(probe) = probe_session_owner(&error.session_id).await else {
            return HandoverLookup::None;
        };
        let still_same_holder = matches!(
            &probe,
            SessionOwnerProbe::Held { self_held: false, holder: Some(h) } if h.pid == holder.pid
        );
        if !still_same_holder {
            return HandoverLookup::LetGo(probe);
        }
        if !waiting {
            waiting = true;
            if let Some(cb) = options.on_waiting.as_deref_mut() {
                cb();
            }
        }
        tokio::time::sleep(Duration::from_millis(HOST_PUBLICATION_POLL_MS)).await;
        if options.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
            return HandoverLookup::None;
        }
        if index.replay().is_err() {
            return HandoverLookup::None;
        }
    }
}

/// Check whether Continue here is offered for `error`, and for which broker-launched host.
pub async fn check_session_handover(
    error: SessionHeldError,
    agent_dir: &Path,
    mut options: SessionHandoverWaitOptions<'_>,
) -> SessionHandoverCheck {
    let wait_ms = if error.holder.as_ref().is_some_and(|h| is_broker_host_surface(h.surface)) {
        options.wait_ms_override.unwrap_or(HOST_PUBLICATION_WAIT_MS)
    } else {
        0
    };
    match look_up_handover_target(&error, agent_dir, wait_ms, &mut options).await {
        HandoverLookup::Found(target) => {
            SessionHandoverCheck { error: Some(error), target: Some(target) }
        }
        HandoverLookup::None => SessionHandoverCheck { error: Some(error), target: None },
        HandoverLookup::LetGo(probe) => match probe {
            SessionOwnerProbe::Free | SessionOwnerProbe::Held { self_held: true, .. } => {
                SessionHandoverCheck { error: None, target: None }
            }
            SessionOwnerProbe::Held { self_held: false, holder } => {
                let current = SessionHeldError::new(error.session_id, holder);
                let mut empty_opts = SessionHandoverWaitOptions::default();
                let next = look_up_handover_target(&current, agent_dir, 0, &mut empty_opts).await;
                let target = match next {
                    HandoverLookup::Found(t) => Some(t),
                    _ => None,
                };
                SessionHandoverCheck { error: Some(current), target }
            }
            SessionOwnerProbe::Unknown { .. } => {
                SessionHandoverCheck { error: Some(error), target: None }
            }
        },
    }
}

/// Broker close response injected by callers (`gjc-broker` / CLI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerCloseOutcome {
    Closed,
    Refused { code: String },
    TransportError(String),
}

fn is_transient_index_lock_error(msg: &str) -> bool {
    msg.contains("timed out")
        || msg.contains("lock")
        || msg.contains("busy")
        || msg.contains("EAGAIN")
        || msg.contains("EEXIST")
}

fn build_fence_event(event_type: &str, target: &SessionHandoverTarget) -> Event {
    let mut locator = Map::new();
    locator.insert("schemaVersion".into(), json!(2));
    locator.insert("cwd".into(), json!(target.cwd));
    let mut ev = Event::new();
    ev.insert("type".into(), json!(event_type));
    ev.insert("sessionId".into(), json!(target.session_id));
    ev.insert("locator".into(), Value::Object(locator));
    ev.insert("endpointGeneration".into(), json!(0));
    ev.insert("pid".into(), json!(std::process::id()));
    if let Some(inc) = gjc_sdk_state::process::own_incarnation() {
        ev.insert("processIncarnation".into(), json!(inc));
    }
    ev
}

async fn withdraw_fence(agent_dir: &Path, target: &SessionHandoverTarget) {
    let Ok(mut index) = SessionIndex::new(agent_dir) else { return };
    for attempt in 1..=DIRECT_SESSION_REGISTRATION_ATTEMPTS {
        let ev = build_fence_event("host_unregistered", target);
        match index.append(ev) {
            Ok(_) => return,
            Err(err) => {
                if !is_transient_index_lock_error(&err)
                    || attempt >= DIRECT_SESSION_REGISTRATION_ATTEMPTS
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50 * attempt as u64)).await;
            }
        }
    }
}

async fn claim_handed_over(
    session_id: &str,
    ownership: ResolvedSessionOwnership,
) -> SessionHandoverOutcome {
    let attempt = attempt_session_claim(ownership, session_id, None, true).await;
    let outcome = attempt.outcome();
    if let Some(refusal) = claim_refusal(ownership, session_id, Some(&outcome)) {
        return SessionHandoverOutcome::Refused {
            message: refusal.operator_message().to_string(),
        };
    }
    let claim = match attempt {
        SessionClaimAttempt::Claimed(c) => Some(c),
        _ => None,
    };
    SessionHandoverOutcome::Closed { claim }
}

/// Hand the session over to this process:
/// 1. Write a generation-0 fence row into the session index.
/// 2. Ask the broker (`close_idle_host`) to close the host between turns (`ifIdle`, 30s timeout).
/// 3. Take an admission claim on the session.
/// 4. Always withdraw the generation-0 fence row (with retries on transient lock contention).
pub async fn hand_over_session<F, Fut>(
    error: &SessionHeldError,
    agent_dir: &Path,
    ownership: ResolvedSessionOwnership,
    close_idle_host: F,
) -> SessionHandoverOutcome
where
    F: FnOnce(SessionHandoverTarget, String) -> Fut,
    Fut: Future<Output = BrokerCloseOutcome>,
{
    let mut empty_opts = SessionHandoverWaitOptions::default();
    let HandoverLookup::Found(target) =
        look_up_handover_target(error, agent_dir, 0, &mut empty_opts).await
    else {
        return claim_handed_over(&error.session_id, ownership).await;
    };

    let fence_written = match SessionIndex::new(agent_dir) {
        Ok(mut index) => index.append(build_fence_event("host_registered", &target)).is_ok(),
        Err(_) => false,
    };
    if !fence_written {
        withdraw_fence(agent_dir, &target).await;
        return SessionHandoverOutcome::Refused {
            message: "The session index could not be updated to hand the session over.".to_string(),
        };
    }

    let request_key = format!("continue-here:{}:{}", target.session_id, uuid::Uuid::new_v4());
    let close_result = close_idle_host(target.clone(), request_key).await;
    let outcome = match close_result {
        BrokerCloseOutcome::Closed => claim_handed_over(&target.session_id, ownership).await,
        BrokerCloseOutcome::Refused { code } if code == "busy" => SessionHandoverOutcome::Refused {
            message: SESSION_HANDOVER_BUSY_MESSAGE.to_string(),
        },
        BrokerCloseOutcome::Refused { code } => SessionHandoverOutcome::Refused {
            message: format!("The session host could not be closed ({code})."),
        },
        BrokerCloseOutcome::TransportError(_) => SessionHandoverOutcome::Refused {
            message: "The session host could not be reached to close it.".to_string(),
        },
    };
    withdraw_fence(agent_dir, &target).await;
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ownership::{SessionOwnerHolder, SessionOwnershipMode, mode, reset_session_ownership_for_tests};
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn endpoint_incarnation_matches_upstream_sha256_quantized_mtime() {
        let mut row = IndexedSession {
            session_id: "s1".into(),
            ephemeral: false,
            locator: json!({"schemaVersion": 2, "cwd": "/tmp"}),
            endpoint_generation: 2.0,
            pid: 4242.0,
            process_incarnation: None,
            endpoint_mtime_ms: Some(json!(1700000000000.4)),
            endpoint_file_id: Some(json!("1:2")),
            live: true,
            index_seq: 1.0,
            lifecycle_request_id: Some(json!("req-1")),
            abort_capability: None,
            close_capability: None,
            host_unregistered_reason: None,
            terminal_uncertain: false,
            forced_stale_release: false,
            host_incarnation: None,
            identity_provenance: "verified",
            activity: None,
            last_heartbeat_at: None,
            master_role: None,
            ambiguous: false,
            terminal: false,
        };
        let a = endpoint_incarnation(&row, "s1").expect("incarnation");
        row.endpoint_mtime_ms = Some(json!(1700000000000.2));
        let b = endpoint_incarnation(&row, "s1").expect("incarnation");
        assert_eq!(a, b, "1 ulp mtime drift quantizes identically");
        assert_eq!(a.len(), 64);
    }

    #[tokio::test]
    async fn check_handover_returns_none_for_terminal_holder() {
        let _guard =
            crate::ownership::tests::TEST_SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        mode::with_test_hooks(|h| {
            h.home_override = Some(dir.path().to_path_buf());
            h.mode = Some(SessionOwnershipMode::Enforce);
        });
        let _ = reset_session_ownership_for_tests();

        let err = SessionHeldError::new(
            "sess-term",
            Some(SessionOwnerHolder {
                surface: SessionOwnerBaseSurface::Terminal.into(),
                pid: 999999,
                host: None,
                gjc_version: None,
                claimed_at: None,
            }),
        );
        let check = check_session_handover(err.clone(), &dir.path().join("agent"), Default::default()).await;
        assert!(check.target.is_none());
        assert_eq!(check.error, Some(err));
        reset_session_ownership_for_tests().unwrap();
    }
}

//! `gjc_coordinator_read_turn`·`gjc_coordinator_await_turn`. 원본 `server.ts` `readTurnPayload`(7086)·`awaitTurnPayload`(7176)·
//! `waitForTurnStateChange`(3297).

use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};

use crate::errors::{Failure, public_error_code};
use crate::projection::*;
use crate::public::{RESPONSE_BYTE_CAP, bounded_public_value};
use crate::reads::integer_arg;
use crate::questions::reconcile_questions;
use crate::reconcile::{reconcile_runtime_ack, reconcile_session_runtime};
use crate::reports::valid_turn_id;
use crate::session_call::query_context_status;
use crate::sidecar_verify::reportable_final_response;
use crate::turn_commit::{Terminal, project_terminal_transition};
use crate::turns::*;
use crate::wal::*;

const AWAIT_MAX_MS: f64 = 30.0 * 60.0 * 1000.0;
const POLL_MAX_MS: f64 = 10_000.0;

fn positive_or(value: f64, fallback: f64) -> f64 {
    if value.is_finite() && value > 0.0 { value } else { fallback }
}

fn is_gone(error: &Failure) -> bool {
    matches!(error, Failure::Message(m) if m == "resource_gone")
}

/// 원본 `readTurnRecord`: id 검증 후 파일 읽기.
pub fn read_turn_record(ctx: &Ctx, turn_id: Option<&Value>) -> Result<Option<Value>, Failure> {
    match turn_id {
        Some(Value::String(id)) if valid_turn_id(id) => Ok(read_projection(&turn_file(ctx, id))?),
        _ => Err(Failure::message("invalid_turn_id")),
    }
}

fn bounded(value: &Value) -> Value {
    let mut remaining = RESPONSE_BYTE_CAP;
    bounded_public_value(value, &mut remaining, 0)
}

/// 원본 `markTurnFailedForUnavailableSession`.
pub fn failed_for_unavailable_session(turn: &Value, reason: &str) -> Value {
    let timestamp = crate::journal::now_iso();
    let mut failed = turn.clone();
    failed["status"] = json!("failed");
    failed["final_response"] = json!({"text": format!("Coordinator session unavailable: {reason}"), "format": "markdown", "source": "coordinator_liveness", "artifact_path": null, "truncated": false});
    failed["error"] = json!({"code": "session_unavailable", "message": reason, "recoverable": true});
    failed["liveness"] = json!({"checked_at": timestamp, "live": false, "reason": reason});
    failed["updated_at"] = json!(timestamp);
    failed["completed_at"] = json!(timestamp);
    failed
}

/// 원본 `readTurnPayload`.
pub fn read_turn_payload(ctx: &Ctx, turn_id: Option<&Value>, session_arg: Option<&Value>) -> Result<Value, Failure> {
    let requested = match session_arg {
        None | Some(Value::Null) => None,
        Some(value) => Some(safe_session_id(Some(value))?),
    };
    if let Some(session) = &requested {
        match reconcile_session_runtime(ctx, session, None) {
            Err(e) if is_gone(&e) => {}
            Err(e) => return Err(e),
            Ok(_) => {}
        }
        recover_session_projection(ctx, session)?;
    }
    let Some(mut turn) = read_turn_record(ctx, turn_id)? else { return Ok(json!({"ok": false, "reason": "unknown_turn"})) };
    let turn_session = str_of(&turn, "session_id").unwrap_or("").to_string();
    if requested.is_none() {
        reconcile_session_runtime(ctx, &turn_session, None)?;
        recover_session_projection(ctx, &turn_session)?;
        turn = read_turn_record(ctx, turn_id)?.unwrap_or(turn);
    }
    if let Some(requested) = &requested
        && *requested != turn_session
    {
        return Ok(json!({"ok": false, "reason": "turn_session_mismatch"}));
    }
    reconcile_questions(ctx, &turn_session, None)?;
    let session = read_projection(&session_file(ctx.paths, &turn_session))?.filter(Value::is_object);
    let advisory = match &session {
        Some(session) => match query_context_status(ctx, session) {
            Ok(status) => status,
            Err(error) => {
                let code = match &error {
                    Failure::Coded { code, .. } => public_error_code(code),
                    Failure::Message(_) => "unavailable",
                };
                json!({"authority": "sdk", "live": null, "reason": code})
            }
        },
        None => json!({"authority": "sdk", "live": null, "reason": "session_record_missing"}),
    };
    let mut state = read_session_state(ctx, &turn_session)?;
    let mut resolved = reconcile_runtime_ack(ctx, &turn, state.as_ref())?;
    if resolved != turn {
        state = read_session_state(ctx, &turn_session)?;
    }
    if session.is_none() && is_active(status_of(&resolved)) {
        resolved = failed_for_unavailable_session(&resolved, "session_record_missing");
        project_terminal_transition(ctx, &resolved, &Terminal { desired_state: "stale", reason: Some("session_unavailable"), report: None, promote_queued: true })?;
        state = read_session_state(ctx, &turn_session)?;
    }
    if is_active(status_of(&resolved)) {
        resolved = reconcile_runtime_ack(ctx, &resolved, state.as_ref())?;
    }
    let missing = status_of(&resolved) == "completed" && !reportable_final_response(resolved.get("final_response"));
    let mut out = serde_json::Map::new();
    out.insert("ok".into(), json!(true));
    out.insert("turn".into(), bounded(&resolved));
    out.insert("advisory_status".into(), advisory);
    out.insert("session_state".into(), public_session_state(ctx, state.as_ref())?);
    if missing {
        out.insert("completion_missing_final_response".into(), json!(true));
        out.insert("advisory".into(), json!("completion_missing_final_response"));
    }
    Ok(Value::Object(out))
}

fn mtimes(ctx: &Ctx, turn: &Value) -> [Option<SystemTime>; 3] {
    let session = str_of(turn, "session_id").unwrap_or("");
    let turn_id = str_of(turn, "turn_id").unwrap_or("");
    [turn_file(ctx, turn_id), active_turn_file(ctx, session), state_file(ctx.paths, session)].map(|f| std::fs::metadata(f).and_then(|m| m.modified()).ok())
}

/// 원본 `waitForTurnStateChange`: 감시 파일 셋 중 하나가 바뀌거나 제한 시간이 되면 돌아온다.
fn wait_for_turn_state_change(ctx: &Ctx, turn: &Value, timeout: Duration) {
    let before = mtimes(ctx, turn);
    let start = Instant::now();
    while start.elapsed() < timeout {
        std::thread::sleep(Duration::from_millis(10).min(timeout));
        if mtimes(ctx, turn) != before {
            return;
        }
    }
}

/// 원본 `awaitTurnPayload`.
pub fn await_turn_payload(ctx: &Ctx, turn_id: Option<&Value>, session_arg: Option<&Value>, timeout_arg: Option<&Value>, poll_arg: Option<&Value>) -> Result<Value, Failure> {
    let timeout = positive_or(integer_arg(timeout_arg), 1000.0).min(AWAIT_MAX_MS);
    let poll = positive_or(integer_arg(poll_arg), 100.0).clamp(10.0, POLL_MAX_MS);
    let deadline = Instant::now() + Duration::from_millis(timeout as u64);
    let waiting = |payload: &Value| payload["ok"] == true && !is_terminal(status_of(&payload["turn"])) && status_of(&payload["turn"]) != "waiting_for_answer";
    let mut payload = read_turn_payload(ctx, turn_id, session_arg)?;
    while waiting(&payload) && Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        wait_for_turn_state_change(ctx, &payload["turn"], Duration::from_millis(poll as u64).min(remaining));
        payload = read_turn_payload(ctx, turn_id, session_arg)?;
    }
    if waiting(&payload) {
        return Ok(json!({"ok": false, "reason": "timeout", "wait_expired": true, "turn": payload["turn"], "advisory_status": payload["advisory_status"], "session_state": payload["session_state"]}));
    }
    Ok(payload)
}

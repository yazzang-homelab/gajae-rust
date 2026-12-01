//! `gjc_coordinator_send_prompt`와 프롬프트 응답. 원본 `server.ts` 10618-10850.
//! `steer:true`는 클라이언트 참조·소비 검증 길이 따로 있어 이 길에 없다(`not_ported`).

use serde_json::{Value, json};

use crate::errors::Failure;
use crate::idempotency::with_tool_idempotency;
use crate::projection::*;
use crate::prompt::*;
use crate::public::{RESPONSE_BYTE_CAP, bounded_public_value, canonical_object, sha256_hex};
use crate::turn_commit::record_accepted_prompt;
use crate::turns::*;
use crate::txn::{read_session_transaction, with_session_transaction};
use crate::wal::*;

pub const TOOL: &str = "gjc_coordinator_send_prompt";

fn bounded(value: &Value) -> Value {
    let mut remaining = RESPONSE_BYTE_CAP;
    bounded_public_value(value, &mut remaining, 0)
}

/// 시작·전송이 함께 쓰는 성공 응답. `start`이면 `session`·`lifecycle`을 앞에 붙이고 `session_id`는 뺀다.
pub fn prompt_response(ctx: &Ctx, session: &Value, lifecycle: &Value, turn: &Value, operation: &str, ack: &Ack, start: bool) -> Result<Value, Failure> {
    let session_id = str_of(turn, "session_id").unwrap_or("");
    let state = public_session_state(ctx, read_session_state(ctx, session_id)?.as_ref())?;
    let status = status_of(turn);
    let mut out = serde_json::Map::new();
    out.insert("ok".into(), json!(true));
    if start {
        out.insert("session".into(), public_session(session));
        out.insert("lifecycle".into(), lifecycle.clone());
    }
    out.insert("turn_id".into(), turn["turn_id"].clone());
    out.insert("active_turn_id".into(), if is_terminal(status) { Value::Null } else { turn["turn_id"].clone() });
    out.insert("status".into(), json!(status));
    out.insert("queued".into(), turn["delivery"]["queued"].clone());
    out.insert("delivered".into(), turn["delivery"]["delivered"].clone());
    out.insert("operation".into(), json!(operation));
    out.insert("turn".into(), bounded(turn));
    out.insert("result".into(), ack.public());
    out.insert("session_state".into(), state);
    Ok(Value::Object(out))
}

/// 원본 `readCanonicalActiveTurn`.
pub fn read_canonical_active_turn(ctx: &Ctx, session_id: &str) -> Result<Option<Value>, Failure> {
    let Some(tx) = read_session_transaction(ctx.paths, session_id)? else { return Ok(None) };
    let turns = &tx["canonical"]["turns"];
    let active = tx["canonical"]["queue"]["active_turn_id"].as_str().and_then(|id| turns.get(id)).filter(|t| is_active(status_of(t)));
    let found = active.or_else(|| turns.as_object().and_then(|t| t.values().find(|t| is_active(status_of(t)))));
    Ok(found.map(|t| turn_from_canonical(ctx, t)))
}

pub fn send_prompt(ctx: &Ctx, args: &Value) -> Result<Value, Failure> {
    let prompt = args.get("prompt").and_then(Value::as_str).filter(|p| !crate::util::js_trim(p).is_empty());
    let Some(prompt) = prompt else { return Ok(json!({"ok": false, "error": {"code": "invalid_input", "message": "Prompt must not be empty."}})) };
    let key = crate::lifecycle::required_idempotency_key(args)?;
    let session_id = safe_session_id(args.get("session_id"))?;
    if args.get("steer") == Some(&json!(true)) {
        return Err(not_ported(ctx, "send_prompt with steer:true"));
    }
    let queue = args.get("queue") == Some(&json!(true));
    let force = args.get("force") == Some(&json!(true));
    let session_value = json!(session_id);
    let prompt_value = json!(prompt);
    let canonical = canonical_object([("session_id", Some(&session_value)), ("prompt", Some(&prompt_value)), ("queue", Some(&json!(queue))), ("force", Some(&json!(force))), ("allow_mutation", Some(&json!(true)))].into_iter());
    with_tool_idempotency(&ctx.paths.projections, ctx.host_id, TOOL, &key, &canonical, || {
        let Some(session) = read_projection(&session_file(ctx.paths, &session_id))?.filter(Value::is_object) else {
            return Ok(json!({"ok": false, "error": {"code": "not_found", "message": format!("Coordinator session not found: {session_id}")}}));
        };
        let prepared = read_session_state(ctx, &session_id)?;
        if prepared.as_ref().is_some_and(|s| s["state"] == "prepared") {
            return Ok(json!({
                "ok": false, "session_id": session_id, "state": "prepared",
                "error": {"code": "session_not_activated", "message": format!("Session {session_id} is prepared; activate it before sending a prompt.")},
                "session_state": public_session_state(ctx, prepared.as_ref())?,
            }));
        }
        let operation = if force { "turn.abort_and_prompt" } else if queue { "turn.follow_up" } else { "turn.prompt" };
        let prompt_key = sha256_hex(&format!("{key}\0{operation}"));
        let existing_turn = with_session_transaction(ctx.paths, &session_id, |tx| Ok(tx["requests"]["prompts"][&prompt_key]["coordinator_turn_id"].as_str().map(String::from)))?;
        let previous = match read_active_turn(ctx, &session_id)? {
            Some(turn) => Some(turn),
            None => read_canonical_active_turn(ctx, &session_id)?,
        };
        if let Some(previous) = &previous
            && !queue
            && !force
            && existing_turn.as_deref() != str_of(previous, "turn_id")
        {
            let turn_id = str_of(previous, "turn_id").unwrap_or("");
            return Ok(json!({"ok": false, "error": {"code": "active_turn_exists", "message": format!("Session {session_id} already has active turn {turn_id}.")}, "turn_id": previous["turn_id"]}));
        }
        let prompt_key = claim_canonical_prompt(ctx, &session_id, prompt, operation, &key)?;
        let ack = dispatch_or_recover_prompt(ctx, &session, &session_id, operation, prompt, &key, &prompt_key)?;
        if ack.steer {
            return Err(not_ported(ctx, "a runtime steer disposition on send_prompt"));
        }
        let turn = record_accepted_prompt(ctx, &session_id, prompt, operation, previous.as_ref(), &ack, Some(&prompt_key))?;
        let mut response = prompt_response(ctx, &session, &Value::Null, &turn, operation, &ack, false)?;
        let queued = turn["delivery"]["queued"] == true;
        let active = if queued { previous.as_ref().map_or(Value::Null, |p| p["turn_id"].clone()) } else if is_terminal(status_of(&turn)) { Value::Null } else { turn["turn_id"].clone() };
        let object = response.as_object_mut().expect("object");
        object.insert("active_turn_id".into(), active);
        // 원본 키 순서: ok, session_id, turn_id, active_turn_id, status, queued, delivered, operation, result, turn, session_state.
        let mut ordered = serde_json::Map::new();
        ordered.insert("ok".into(), json!(true));
        ordered.insert("session_id".into(), json!(session_id));
        for name in ["turn_id", "active_turn_id", "status", "queued", "delivered", "operation", "result", "turn", "session_state"] {
            ordered.insert(name.into(), object[name].clone());
        }
        Ok(Value::Object(ordered))
    })
}

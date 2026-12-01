//! 턴 레코드·projection·outbox 보조. 원본 `server.ts` `makeTurnRecord`(3216)·`turnFile`·`writeTurnRecord`·`writeActiveTurn`(2791-2836)·
//! `turnFromCanonical`(7898)·`turnEventKind`(2803)·`hasAcceptedRuntimeReceipt`(3079).

use serde_json::{Map, Value, json};

use crate::creation::deterministic_outbox_id;
use crate::errors::Failure;
use crate::journal::now_iso;
use crate::projection::{Ctx, write_json_file};
use crate::util::js_trim;
use crate::wal::*;

/// 원본 `SAFE_EXTERNAL_ID_PATTERN`.
pub fn safe_external_id(text: &str) -> bool {
    let bytes = text.as_bytes();
    !bytes.is_empty() && bytes.len() <= 128 && bytes[0].is_ascii_alphanumeric() && bytes.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

pub fn is_active(status: &str) -> bool {
    ACTIVE_TURN_STATUSES.contains(&status)
}

pub fn is_terminal(status: &str) -> bool {
    TERMINAL_TURN_STATUSES.contains(&status)
}

pub fn status_of(turn: &Value) -> &str {
    str_of(turn, "status").unwrap_or("")
}

pub fn turn_file(ctx: &Ctx, turn_id: &str) -> std::path::PathBuf {
    ctx.paths.projections.join("turns").join(format!("{turn_id}.json"))
}

pub fn active_turn_file(ctx: &Ctx, session_id: &str) -> std::path::PathBuf {
    ctx.paths.projections.join("active-turns").join(format!("{session_id}.json"))
}

/// 원본 `turnEventKind`.
pub fn turn_event_kind(status: &str) -> Option<&'static str> {
    Some(match status {
        "queued" => "turn.queued",
        "delivering" => "turn.delivering",
        "active" => "turn.active",
        "waiting_for_answer" => "turn.waiting_for_answer",
        "completed" => "turn.completed",
        "failed" => "turn.failed",
        "cancelled" => "turn.cancelled",
        "superseded" => "turn.superseded",
        _ => return None,
    })
}

/// 설정의 네임스페이스를 원본 모양(`profile`·`repo`는 없으면 빠진다)으로.
fn namespace_value(ctx: &Ctx) -> Value {
    let mut ns = Map::new();
    if let Some(p) = &ctx.config.namespace.profile {
        ns.insert("profile".into(), json!(p));
    }
    if let Some(r) = &ctx.config.namespace.repo {
        ns.insert("repo".into(), json!(r));
    }
    ns.insert("identity".into(), json!(ctx.config.namespace.identity));
    Value::Object(ns)
}

/// 원본 `makeTurnRecord`.
pub fn make_turn_record(ctx: &Ctx, session_id: &str, prompt: &str, status: &str) -> Value {
    let timestamp = now_iso();
    json!({
        "schema_version": 1,
        "turn_id": format!("turn-{}", uuid::Uuid::new_v4()),
        "session_id": session_id,
        "namespace": namespace_value(ctx),
        "status": status,
        "prompt": {"text": prompt, "created_at": timestamp, "source": "mcp"},
        "delivery": {"delivered": false, "queued": true, "target": null, "tmux_keys_sent": false, "prompt_acknowledged": false, "state": "queued", "attempts": []},
        "question_ids": [],
        "final_response": {"text": null, "format": "markdown", "source": null, "artifact_path": null, "truncated": false},
        "evidence": [],
        "error": null,
        "liveness": {"checked_at": null, "live": null, "reason": null},
        "created_at": timestamp,
        "updated_at": timestamp,
        "started_at": if status == "queued" { Value::Null } else { json!(timestamp) },
        "completed_at": null,
    })
}

/// 원본 `turnFromCanonical`(`terminal_fence`와 `namespace_id`를 떼고 `namespace`를 붙인다).
pub fn turn_from_canonical(ctx: &Ctx, turn: &Value) -> Value {
    json!({
        "schema_version": 1,
        "turn_id": turn["turn_id"],
        "session_id": turn["session_id"],
        "namespace": namespace_value(ctx),
        "status": turn["status"],
        "prompt": turn["prompt"],
        "delivery": turn["delivery"],
        "runtime_provenance": turn.get("runtime_provenance").cloned().unwrap_or(Value::Null),
        "question_ids": turn["question_ids"],
        "final_response": turn["final_response"],
        "evidence": turn["evidence"],
        "error": turn["error"],
        "liveness": turn["liveness"],
        "created_at": turn["created_at"],
        "updated_at": turn["updated_at"],
        "started_at": turn["started_at"],
        "completed_at": turn["completed_at"],
    })
}

/// 정식 WAL에 넣는 턴 스냅샷(원본 `commitCanonicalTurn` 등의 객체 리터럴). `fence`가 `Some`이면 `terminal_fence`로 쓴다.
pub fn canonical_turn(ctx: &Ctx, turn: &Value, question_ids: Value, runtime_provenance: Value, fence: Value) -> Value {
    json!({
        "schema_version": 1,
        "turn_id": turn["turn_id"],
        "session_id": turn["session_id"],
        "namespace_id": ctx.config.namespace.identity,
        "status": turn["status"],
        "prompt": turn["prompt"],
        "delivery": turn["delivery"],
        "runtime_provenance": runtime_provenance,
        "question_ids": question_ids,
        "final_response": turn["final_response"],
        "evidence": turn["evidence"],
        "error": turn["error"],
        "liveness": turn["liveness"],
        "created_at": turn["created_at"],
        "updated_at": turn["updated_at"],
        "started_at": turn["started_at"],
        "completed_at": turn["completed_at"],
        "terminal_fence": fence,
    })
}

/// 원본 `writeTurnRecord`.
pub fn write_turn_record(ctx: &Ctx, turn: &Value) -> Result<(), Failure> {
    let id = str_of(turn, "turn_id").ok_or_else(|| Failure::message("invalid_turn_id"))?;
    write_json_file(&turn_file(ctx, id), turn)
}

/// 원본 `writeActiveTurn`.
pub fn write_active_turn(ctx: &Ctx, turn: &Value) -> Result<(), Failure> {
    let session = str_of(turn, "session_id").unwrap_or("");
    write_json_file(&active_turn_file(ctx, session), &json!({"session_id": turn["session_id"], "turn_id": turn["turn_id"], "status": turn["status"], "updated_at": turn["updated_at"]}))
}

/// 원본 `readActiveTurn`: 표지가 가리키는 턴 projection이 이 세션의 활성 턴일 때만.
pub fn read_active_turn(ctx: &Ctx, session_id: &str) -> Result<Option<Value>, Failure> {
    let Some(active) = crate::projection::read_projection(&active_turn_file(ctx, session_id))?.filter(Value::is_object) else { return Ok(None) };
    let Some(turn_id) = str_of(&active, "turn_id") else { return Ok(None) };
    let turn = crate::projection::read_projection(&turn_file(ctx, turn_id))?;
    Ok(turn.filter(|t| str_of(t, "session_id") == Some(session_id) && is_active(status_of(t))))
}

/// 원본 `hasAcceptedRuntimeReceipt`.
pub fn has_accepted_receipt(turn: &Value) -> bool {
    let delivery = &turn["delivery"];
    delivery["prompt_acknowledged"] == true
        && delivery["state"] == "acknowledged"
        && delivery["runtime_command_id"].as_str().is_some_and(safe_external_id)
        && delivery["runtime_turn_id"].as_str().is_some_and(safe_external_id)
}

/// 원본의 outbox 항목 리터럴.
pub fn outbox_event(id: &str, revision: i64, kind: &str, entity: &str, entity_id: &str, payload: Value) -> Value {
    json!({
        "id": id, "transaction_revision": revision, "kind": kind, "entity": entity, "entity_id": entity_id,
        "payload": payload, "emitted": false, "public_event_id": id,
        "public_delivery": {"public_event_id": id, "state": "pending", "claim_fence": null, "claim_expires_at": null, "journal_seq": null, "acknowledged_at": null},
    })
}

/// 원본 `transaction.outbox[id] ??= {...}`: 이미 있으면 그대로 둔다.
pub fn outbox_insert(tx: &mut Value, kind: &str, entity: &str, entity_id: &str, revision: i64, payload: Value) {
    let session_id = str_of(tx, "session_id").unwrap_or("").to_string();
    let incarnation = tx["canonical"]["session"]["broker"]["endpoint_incarnation"].as_str().map(String::from);
    let id = deterministic_outbox_id(&session_id, revision, kind, entity, entity_id, incarnation.as_deref());
    let outbox = map_mut(tx, "outbox");
    if !outbox.contains_key(&id) {
        outbox.insert(id.clone(), outbox_event(&id, revision, kind, entity, entity_id, payload));
    }
}

/// 원본 `optionalString`.
pub fn optional_text(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(js_trim).filter(|s| !s.is_empty()).map(String::from)
}

//! 등록된 세션의 `read_status`·`read_tail`. 원본 `server.ts` 8828-8947·`reconcileSessionRuntime`(4184-)·`queryLastAssistant`(5265)·
//! `findPersistedBrokerAuthority`(5944)·`boundedLineCount`(3291).
//!

//! 꼬리 읽기는 원본의 영속 `SessionRouter` 대신 호출마다 브로커에서 endpoint를 받아 호스트에 붙는다(알려진 차이).

use std::path::Path;
use std::time::Duration;

use gjc_sdk::Client;
use gjc_sdk::broker::{BrokerClient, EndpointAuthority};
use serde_json::{Map, Value, json};

use crate::broker_call::{canonical_workspace, list_workspace, row_endpoint_generation, row_endpoint_incarnation, row_scope};
use crate::broker_read::{broker_liveness, broker_session_id, list_sessions};
use crate::errors::{BrokerStage, Failure, to_broker_error};
use crate::projection::*;
use crate::reads::integer_arg;
use crate::txn::read_session_transaction;

const CONNECT_TIMEOUT: Duration = Duration::from_millis(3_000);
const QUERY_TIMEOUT: Duration = Duration::from_millis(10_000);

fn not_found(session_id: &str) -> Value {
    json!({"ok": false, "error": {"code": "not_found", "message": format!("Coordinator session not found: {session_id}")}})
}

/// 원본 `reconcileSessionRuntime`(결과는 읽기 길이 쓰지 않는다).
pub fn reconcile_turnless(ctx: &Ctx, session_id: &str) -> Result<(), Failure> {
    crate::reconcile::reconcile_session_runtime(ctx, session_id, None).map(|_| ())
}

fn positive_generation(value: Option<&Value>) -> Option<i64> {
    value.and_then(Value::as_i64).filter(|g| *g > 0)
}

/// 원본 `findPersistedBrokerAuthority`.
fn find_persisted<'a>(rows: &'a [Map<String, Value>], session_id: &str, workspace: &str, generation: Option<i64>, incarnation: Option<&str>) -> Option<&'a Map<String, Value>> {
    let (Some(generation), Some(incarnation)) = (generation, incarnation) else { return None };
    let expected = canonical_workspace(workspace).ok()?;
    rows.iter().find(|row| {
        broker_session_id(row) == Some(session_id)
            && row_endpoint_generation(row) == Some(generation)
            && row_endpoint_incarnation(row, session_id).as_deref() == Some(incarnation)
            && row_scope(row).and_then(|declared| canonical_workspace(declared).ok()).is_some_and(|declared| declared == expected)
    })
}

/// 원본 `read_status`의 `session_id` 길. `Ok(Err(응답))`은 `not_found`다.
pub fn read_status_session(ctx: &Ctx, session_id: &str) -> Result<Value, Failure> {
    let session = read_projection(&session_file(ctx.paths, session_id))?.filter(Value::is_object);
    let cwd = session.as_ref().and_then(|s| optional_string(s.get("cwd")));
    let (Some(session), Some(cwd)) = (session, cwd) else { return Ok(not_found(session_id)) };
    reconcile_turnless(ctx, session_id)?;
    let canonical_broker = read_session_transaction(ctx.paths, session_id)?.map(|tx| tx["canonical"]["session"]["broker"].clone());
    let canonical = canonical_broker.as_ref();
    let workspace = optional_string(session.get("broker_workspace")).or_else(|| canonical.and_then(|b| optional_string(b.get("workspace")))).unwrap_or(cwd);
    let generation = positive_generation(session.get("endpoint_generation")).or_else(|| positive_generation(canonical.and_then(|b| b.get("endpoint_generation"))));
    let incarnation = optional_string(session.get("endpoint_incarnation")).or_else(|| canonical.and_then(|b| optional_string(b.get("endpoint_incarnation"))));
    let rows = list_sessions(ctx.access, ctx.config, Some(Path::new(&workspace)), ctx.process_cwd)?;
    let indexed = match find_persisted(&rows, session_id, &workspace, generation, incarnation.as_deref()) {
        Some(row) => Some(row.clone()),
        None => {
            let unfiltered = list_workspace(ctx.access, &workspace)?;
            find_persisted(&unfiltered, session_id, &workspace, generation, incarnation.as_deref()).cloned()
        }
    };
    let state = public_session_state(ctx, read_session_state(ctx, session_id)?.as_ref())?;
    let mut status = state.as_object().cloned().unwrap_or_default();
    for (key, value) in broker_liveness(indexed.as_ref()).as_object().into_iter().flatten() {
        status.insert(key.clone(), value.clone());
    }
    Ok(json!({"ok": true, "session": public_status_session(&session), "status": status, "session_state": state}))
}

/// 원본 `boundedLineCount`.
fn bounded_line_count(value: Option<&Value>) -> usize {
    let parsed = integer_arg(value);
    if !parsed.is_finite() || parsed <= 0.0 { 80 } else { parsed.min(400.0) as usize }
}

/// 원본 `queryLastAssistant`: 호스트에 `session.last_assistant`를 묻는다.
fn query_last_assistant(ctx: &Ctx, session: &Value, session_id: &str) -> Result<Option<String>, Failure> {
    let discovery = ctx.access.discovery()?;
    let authority = EndpointAuthority {
        generation: positive_generation(session.get("endpoint_generation")).map(|g| g as u64),
        incarnation: optional_string(session.get("endpoint_incarnation")),
    };
    let mut broker = BrokerClient::connect(&discovery, CONNECT_TIMEOUT).map_err(|e| to_broker_error(BrokerStage::Connect, &e))?;
    let endpoint = broker.get_endpoint(session_id, &authority, QUERY_TIMEOUT).map_err(|e| to_broker_error(BrokerStage::Request, &e));
    broker.close();
    let mut client = Client::connect(&endpoint?, &[], QUERY_TIMEOUT).map_err(|e| to_broker_error(BrokerStage::Request, &e))?;
    let frame = client.query_frame("session.last_assistant", json!({}), None, QUERY_TIMEOUT).map_err(|e| to_broker_error(BrokerStage::Request, &e));
    client.close();
    let frame = frame?;
    if frame.get("ok") != Some(&json!(true)) {
        let code = frame.pointer("/error/code").and_then(Value::as_str).unwrap_or("unavailable");
        let message = frame.pointer("/error/message").and_then(Value::as_str).unwrap_or("");
        if code == "resource_gone" && message == "snapshot payload is unavailable" {
            return Ok(None);
        }
        return Err(Failure::coded(code, message));
    }
    let items = frame.pointer("/page/items").and_then(Value::as_array).filter(|i| i.len() == 1);
    let Some(items) = items else { return Err(Failure::coded("unavailable", "SDK session.last_assistant query returned an invalid page.")) };
    Ok(match &items[0] {
        Value::String(text) => Some(text.clone()),
        other => other.get("text").and_then(Value::as_str).or_else(|| other.get("content").and_then(Value::as_str)).map(String::from),
    })
}

/// 원본 `gjc_coordinator_read_tail`.
pub fn read_tail(ctx: &Ctx, session_id: &str, lines: Option<&Value>) -> Result<Value, Failure> {
    let Some(session) = read_projection(&session_file(ctx.paths, session_id))?.filter(Value::is_object) else { return Ok(not_found(session_id)) };
    reconcile_turnless(ctx, session_id)?;
    let text = query_last_assistant(ctx, &session, session_id)?;
    let lines: Vec<&str> = match &text {
        None => Vec::new(),
        Some(text) => {
            let all: Vec<&str> = text.split('\n').collect();
            let keep = bounded_line_count(lines);
            all[all.len().saturating_sub(keep)..].to_vec()
        }
    };
    Ok(json!({"ok": true, "source": "sdk", "lines": lines}))
}

/// 이 조각이 다루지 못하는 비어 있지 않은 네임스페이스의 이유(없으면 빈 네임스페이스이거나 프롬프트 없는 세션만 있는 네임스페이스).
/// 정식 기록이 없는 세션 디렉터리·턴·질문·보고·요청이 있는 세션, 삭제·보존·핸드오프·이전 형식 상태는 거절한다.
pub fn unported_reason(paths: &crate::state::StatePaths) -> Option<&'static str> {
    let reason = crate::state::nonempty_reason(paths)?;
    if !matches!(reason, "namespace registry roster" | "namespace registry creations" | "namespace registry deletions" | "canonical session state" | "session projections") {
        return Some(reason);
    }
    let mut ids = crate::wal::read_roster_ids(paths).ok()?;
    if let Ok(read) = std::fs::read_dir(&paths.sessions) {
        ids.extend(read.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| crate::util::valid_session_id(n)));
    }
    if let Ok(read) = std::fs::read_dir(paths.projections.join("sessions")) {
        for name in read.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".json")) {
            let id = name.trim_end_matches(".json").to_string();
            if !ids.contains(&id) {
                return Some(reason);
            }
        }
    }
    for id in ids {
        let tx = match read_session_transaction(paths, &id) {
            Ok(Some(tx)) => tx,
            // 정지로 WAL이 지워진 세션의 남은 디렉터리(장부에 삭제 기록이 있다)는 이제 다룬다.
            Ok(None) if has_deletion(paths, &id) => continue,
            _ => return Some(reason),
        };
        // 턴·보고·프롬프트 요청·질문·게이트·답변·보고 작업은 이제 다룬다. 그 밖의 작업은 거절한다.
        let foreign_operation = tx["requests"]["operations"].as_object().is_some_and(|o| o.values().any(|r| !matches!(r["tool"].as_str(), Some("gjc_coordinator_report_status" | "gjc_coordinator_stop_session"))));
        if foreign_operation {
            return Some(reason);
        }
    }
    None
}

/// 삭제 장부에 이 세션의 기록이 있는지.
fn has_deletion(paths: &crate::state::StatePaths, session_id: &str) -> bool {
    crate::wal::read_registry_locked(paths, |registry| registry["deletions"].as_object().is_some_and(|d| d.values().any(|e| e["session_id"] == session_id))).unwrap_or(false)
}

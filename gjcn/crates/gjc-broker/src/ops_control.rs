//! `session.control`과 `model.resolve`. 원본 `Broker.#sessionControl`(5228-5288), `#sessionControlAuthority`(5158-5226), `brokerSessionControlRequest`
//! (1105-1130), `brokerControlResponse`(1131-1146), `sessionAbortCapability`(1153-1162), `sameSessionControlAuthority`(1163-1190),
//! `credentialFreeLifecycleResponse`(1016-1032), `sdk/host/model-pin.ts`의 `resolveSdkHostModel`.
//!
//! `session.control`은 `turn.abort`(터미널, 운영자 권한)만 받는다. 브로커는 색인에 기록된 abort 권한(`lifecycleRequestId ?? abortCapability`)을
//! 호스트 제어 요청의 `__gjcBrokerAbortCapability` 필드로 넘기고, 같은 `idempotencyKey`의 재시도는 호스트가 걸러 같은 답을 준다.
//! 세션마다 요청을 한 줄로 세워 연결·권한 재확인·전송이 서로 끼어들지 않게 한다.

use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gjc_sdk::{Client, Endpoint, SdkError};
use gjc_sdk_state::index::IndexedSession;
use serde_json::{Map, Value, json};

use crate::ops_endpoint::{endpoint_incarnation, is_canonical_session_id, read_endpoint_blocking, same_endpoint_record};
use crate::{Broker, error_reply, ok_reply};

/// 호스트 제어 요청을 기다리는 시간(원본 `BROKER_SESSION_CONTROL_TIMEOUT_MS`).
const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
/// 호스트 런타임의 operator abort 문이 기대하는 필드(원본 `BROKER_RUNTIME_ABORT_CAPABILITY_FIELD`).
const ABORT_CAPABILITY_FIELD: &str = "__gjcBrokerAbortCapability";
/// 응답에서 지우는 자격 증명 필드(원본 `credentialFreeLifecycleResponse`; 닫기 권한 필드 이름은 `BROKER_RUNTIME_CLOSE_CAPABILITY_FIELD`).
const CLOSE_CAPABILITY_FIELD: &str = "__gjcBrokerCloseCapability";
/// 브로커 소유 `session.revise` 실행 권한 필드(원본 `BROKER_RUNTIME_REVISE_CAPABILITY_FIELD`).
pub(crate) const REVISE_CAPABILITY_FIELD: &str = "__gjcBrokerReviseCapability";

/// 원본 `sessionAbortCapability`: 길이 1..=128, `[A-Za-z0-9._-]`만.
fn abort_capability(record: &IndexedSession) -> Option<String> {
    let capability = record.lifecycle_request_id.as_ref().or(record.abort_capability.as_ref())?.as_str()?;
    let ok = !capability.is_empty() && capability.len() <= 128 && capability.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    ok.then(|| capability.to_string())
}

/// 원본 `credentialFreeLifecycleResponse`.
fn credential_free(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(credential_free).collect()),
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, nested) in map {
                let secret = key == ABORT_CAPABILITY_FIELD
                    || key == CLOSE_CAPABILITY_FIELD
                    || key == REVISE_CAPABILITY_FIELD
                    || key == "token"
                    || key == "url"
                    || (key == "endpoint" && nested.is_object());
                if !secret {
                    out.insert(key.clone(), credential_free(nested));
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

struct ControlRequest {
    session_id: String,
    scope: &'static str,
}

/// 원본 `brokerSessionControlRequest`. 검사 순서와 문구는 원본과 같다.
fn control_request(input: &Map<String, Value>) -> Result<ControlRequest, Map<String, Value>> {
    let invalid = |m: &str| error_reply("invalid_input", m);
    if let Some(key) = input.keys().find(|k| !matches!(k.as_str(), "sessionId" | "operation" | "input" | "confirm")) {
        return Err(invalid(&format!("Unknown session.control field: {key}")));
    }
    let Some(session_id) = input.get("sessionId").and_then(Value::as_str).filter(|id| is_canonical_session_id(id)) else {
        return Err(invalid("sessionId must be a canonical safe identifier"));
    };
    if input.get("operation").and_then(Value::as_str) != Some("turn.abort") {
        return Err(invalid("session.control only supports turn.abort"));
    }
    if input.get("confirm") != Some(&Value::Bool(true)) {
        return Err(invalid("session.control requires confirm:true"));
    }
    let Some(abort) = input.get("input").and_then(Value::as_object) else { return Err(invalid("session.control input must be an object")) };
    if let Some(key) = abort.keys().find(|k| !matches!(k.as_str(), "mode" | "scope" | "operator")) {
        return Err(invalid(&format!("Unknown turn.abort terminal field: {key}")));
    }
    if abort.get("mode").and_then(Value::as_str) != Some("terminal") {
        return Err(invalid("turn.abort mode must be \"terminal\""));
    }
    let scope = match abort.get("scope") {
        None => "turn",
        Some(Value::String(s)) if s == "turn" => "turn",
        Some(Value::String(s)) if s == "owned" => "owned",
        Some(_) => return Err(invalid("turn.abort scope must be \"turn\" or \"owned\"")),
    };
    if abort.get("operator") != Some(&Value::Bool(true)) {
        return Err(invalid("session.control requires operator:true"));
    }
    Ok(ControlRequest { session_id: session_id.to_string(), scope })
}

/// 원본 `BrokerSessionControlAuthority`: 색인 행, abort 권한, 읽은 endpoint, endpoint 파일의 신원.
struct Authority {
    record: IndexedSession,
    abort_capability: String,
    endpoint: Map<String, Value>,
    identity: (u64, u64, u64, i64, i64, i64, i64),
}

/// 원본 `#sessionControlAuthority`(블로킹).
fn control_authority(broker: &Broker, session_id: &str) -> Result<Authority, Map<String, Value>> {
    let list = broker.index_list_blocking(true).map_err(|_| error_reply("unavailable", "session index is unavailable"))?;
    let gone = || error_reply("resource_gone", "session endpoint record is gone");
    let indexed = list.sessions.into_iter().find(|s| s.session_id == session_id).filter(|s| !s.ambiguous && s.live && !s.terminal && !s.terminal_uncertain).ok_or_else(gone)?;
    let mtime = indexed.endpoint_mtime_ms.as_ref().and_then(Value::as_f64);
    let safe = |v: f64| v.is_finite() && v.fract() == 0.0 && v > 0.0 && v <= 9_007_199_254_740_991.0;
    if !safe(indexed.endpoint_generation) || !safe(indexed.pid) || !mtime.is_some_and(|m| m.is_finite() && m > 0.0) || endpoint_incarnation(&indexed).is_none() {
        return Err(error_reply("endpoint_stale", "session endpoint authority is incomplete"));
    }
    // 끝점은 있는데 호스트가 operator 권한을 게시한 적이 없다(그 경로 이전의 gjc). 다시 시도해도 소용없으니 stale이 아니다.
    let Some(abort_capability) = abort_capability(&indexed) else {
        return Err(error_reply("operator_control_unsupported", "session host does not publish operator control authority"));
    };
    let reply = read_endpoint_blocking(broker, &indexed, &Default::default());
    if reply.get("ok") != Some(&Value::Bool(true)) {
        return Err(reply);
    }
    let endpoint = reply.get("result").and_then(Value::as_object).cloned();
    let stale = |m: &str| error_reply("endpoint_stale", m);
    let Some(endpoint) = endpoint.filter(|e| {
        e.get("sessionId").and_then(Value::as_str) == Some(indexed.session_id.as_str())
            && e.get("pid").and_then(Value::as_f64) == Some(indexed.pid)
            && e.get("url").and_then(Value::as_str).is_some_and(|u| !u.is_empty())
            && e.get("token").and_then(Value::as_str).is_some_and(|t| !t.is_empty())
    }) else {
        return Err(stale("session endpoint is malformed"));
    };
    let path = Path::new(indexed.locator.get("stateRoot").and_then(Value::as_str).unwrap_or_default()).join("sdk").join(format!("{}.json", indexed.session_id));
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(gone()),
        Err(_) => return Err(stale("session endpoint is stale")),
    };
    if !meta.is_file() {
        return Err(stale("session endpoint is not a regular file"));
    }
    let identity = (meta.dev(), meta.ino(), meta.size(), meta.mtime(), meta.mtime_nsec(), meta.ctime(), meta.ctime_nsec());
    Ok(Authority { record: indexed, abort_capability, endpoint, identity })
}

/// 원본 `sameSessionControlAuthority`.
fn same_authority(left: &Authority, right: &Authority) -> bool {
    same_endpoint_record(&left.record, &right.record)
        && left.record.process_incarnation == right.record.process_incarnation
        && left.record.host_incarnation == right.record.host_incarnation
        && left.record.lifecycle_request_id == right.record.lifecycle_request_id
        && left.abort_capability == right.abort_capability
        && endpoint_incarnation(&left.record) == endpoint_incarnation(&right.record)
        && ["sessionId", "pid", "url", "token"].iter().all(|k| left.endpoint.get(*k) == right.endpoint.get(*k))
        && left.identity == right.identity
}

/// 호스트 쪽 실패를 원본 `SdkClientError`의 코드와 문구로 옮긴다.
fn client_error(error: &SdkError) -> Map<String, Value> {
    match error {
        SdkError::Rejected { code, message } => error_reply(code, message),
        SdkError::Timeout | SdkError::Closed | SdkError::Uncertain(_) => error_reply("uncertain_after_send", "SDK request outcome is uncertain after the frame was sent."),
        SdkError::Protocol(message) => error_reply("protocol_error", message),
        SdkError::Connect(_) | SdkError::Endpoint(_) => error_reply("unavailable", "session endpoint is unavailable"),
    }
}

fn valid_control_idempotency_key(idempotency_key: Option<&str>) -> Option<&str> {
    idempotency_key.filter(|k| !k.is_empty() && !k.chars().any(|c| (c as u32) < 0x20 || c == '\u{7f}') && k.len() <= 128)
}

/// `session.control`(원본 `#sessionControl`).
pub(crate) async fn control(broker: &Arc<Broker>, input: &Map<String, Value>, idempotency_key: Option<&str>) -> Map<String, Value> {
    let Some(idempotency_key) = valid_control_idempotency_key(idempotency_key) else {
        return error_reply("invalid_input", "idempotencyKey must be a bounded non-empty string");
    };
    let request = match control_request(input) {
        Ok(request) => request,
        Err(reply) => return reply,
    };
    let payload = json!({"mode": "terminal", "scope": request.scope, "operator": true});
    dispatch_session_control(broker, &request.session_id, "turn.abort", payload, idempotency_key).await
}

/// `session.revise`(원본 `#sessionRevise` / `#dispatchSessionControl`, G11).
pub(crate) async fn revise(broker: &Arc<Broker>, input: &Map<String, Value>, idempotency_key: Option<&str>) -> Map<String, Value> {
    let Some(idempotency_key) = valid_control_idempotency_key(idempotency_key) else {
        return error_reply("invalid_input", "idempotencyKey must be a bounded non-empty string");
    };
    let Some(normalized) = gjc_sdk::revision::normalize_sdk_revision_input(input) else {
        return error_reply("invalid_input", "session.revise requires bounded edit content or an exact revision selection.");
    };
    let session_id = normalized.session_id().to_string();
    let mut payload = normalized.to_value();
    if let Some(obj) = payload.as_object_mut() {
        obj.shift_remove("sessionId");
    }
    dispatch_session_control(broker, &session_id, "session.revise", payload, idempotency_key).await
}

async fn dispatch_session_control(broker: &Arc<Broker>, session_id: &str, operation: &'static str, payload: Value, idempotency_key: &str) -> Map<String, Value> {
    let target = format!("session.control\0{session_id}");
    let lane = {
        let mut chains = broker.query.chains.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(chains.entry(target.clone()).or_default())
    };
    let guard = Arc::clone(&lane).lock_owned().await;
    let me = Arc::clone(broker);
    let sid = session_id.to_string();
    let key = idempotency_key.to_string();
    let reply = tokio::task::spawn_blocking(move || dispatch_blocking(&me, &sid, operation, payload, &key))
        .await
        .unwrap_or_else(|_| error_reply("unavailable", "session control is unavailable"));
    drop(guard);
    let mut chains = broker.query.chains.lock().unwrap_or_else(|e| e.into_inner());
    // 이 자리를 쥔 쪽이 나뿐이면(표 하나 + 내 사본) 비운다.
    if chains.get(&target).is_some_and(|l| Arc::strong_count(l) <= 2) {
        chains.remove(&target);
    }
    reply
}

fn dispatch_blocking(broker: &Broker, session_id: &str, operation: &'static str, mut payload: Value, idempotency_key: &str) -> Map<String, Value> {
    let authority = match control_authority(broker, session_id) {
        Ok(authority) => authority,
        Err(reply) => return reply,
    };
    if operation == "session.revise" && authority.record.lifecycle_request_id.is_none() {
        return error_reply("operation_prohibited", "Prompt revisions require a Broker-owned lifecycle session.");
    }
    let Ok(endpoint) = Endpoint::from_value(&Value::Object(authority.endpoint.clone())) else {
        return error_reply("unavailable", "session endpoint is unavailable");
    };
    let mut client = match Client::connect(&endpoint, &[], CONTROL_TIMEOUT) {
        Ok(client) => client,
        Err(error) => return client_error(&error),
    };
    let current = match control_authority(broker, session_id) {
        Ok(current) => current,
        Err(reply) => return reply,
    };
    if !same_authority(&authority, &current) {
        return error_reply("endpoint_stale", "session endpoint changed before control dispatch");
    }
    // 원본 `beforeDispatch`: 보내기 직전에 브로커 게시 권한이 아직 건강해야 한다.
    if !broker.publication_serves() {
        return error_reply("unavailable", "broker publication is unavailable");
    }
    let cap_field = if operation == "session.revise" { REVISE_CAPABILITY_FIELD } else { ABORT_CAPABILITY_FIELD };
    if let Some(obj) = payload.as_object_mut() {
        obj.insert(cap_field.into(), json!(authority.abort_capability));
    }
    let reply = match client.confirmed_control(operation, payload, Some(idempotency_key), CONTROL_TIMEOUT) {
        Ok(Value::Null) => ok_reply_no_result(),
        Ok(result) => ok_reply(credential_free(&result)),
        Err(error) => client_error(&error),
    };
    client.close();
    reply
}

/// 호스트가 `result`를 주지 않은 성공(원본 `{ ok: true }`).
fn ok_reply_no_result() -> Map<String, Value> {
    let mut reply = Map::new();
    reply.insert("ok".into(), json!(true));
    reply
}

/// `model.resolve`(원본 5700대 + `resolveSdkHostModel`). 모델이 없으면 `result: {ok:true, model:null}`, 못 찾으면 `{ok:false, reason:"unknown_model", …}`.
pub(crate) async fn model_resolve(broker: &Arc<Broker>, input: &Map<String, Value>) -> Map<String, Value> {
    let agent_dir = broker.settings.agent_dir.clone();
    let model = input.get("model").cloned();
    let resolved = tokio::task::spawn_blocking(move || resolve_model(&agent_dir, model.as_ref())).await;
    match resolved {
        Ok(Ok(result)) => ok_reply(result),
        _ => error_reply("unavailable", "SDK host model resolution is unavailable."),
    }
}

pub(crate) fn resolve_model(agent_dir: &Path, raw: Option<&Value>) -> Result<Value, String> {
    let raw = match raw {
        None | Some(Value::Null) => return Ok(json!({"ok": true, "model": null})),
        Some(raw) => raw,
    };
    let requested = raw.as_str().unwrap_or("");
    // 원본은 UTF-16 코드 단위 256개까지 되돌려 준다.
    let echoed: String = {
        let trimmed = requested.trim();
        let mut units = 0usize;
        trimmed.chars().take_while(|c| {
            units += c.len_utf16();
            units <= 256
        }).collect()
    };
    let paths = gjc_session::Paths::with_agent_dir(agent_dir);
    let registry = gjc_session::ModelRegistry::load(&paths)?;
    // 원본 `resolveSdkHostModel`(`sdk/host/model-pin.ts:232`): `resolveCliModel`(번들+models.yml 전체 목록, 자격 무관)이고 사용 순서 선호는 없다.
    // 접미 `inherit`는 `formatModelSelectorValue`가 떼고 `off`는 그대로 붙인다.
    match registry.resolve_cli_all(None, requested, &[]) {
        Ok(pick) => {
            let selector = format!("{}/{}", pick.model.provider, pick.model.id);
            Ok(json!({"ok": true, "model": match pick.thinking.as_deref() { Some(level) if level != "inherit" => format!("{selector}:{level}"), _ => selector }}))
        }
        Err(error) => Ok(json!({"ok": false, "reason": "unknown_model", "model": echoed, "error": error})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    fn message(v: Value) -> String {
        control_request(&obj(v)).err().unwrap()["error"]["message"].as_str().unwrap().to_string()
    }

    #[test]
    fn control_request_validation_order() {
        assert_eq!(message(json!({"extra": 1})), "Unknown session.control field: extra");
        assert_eq!(message(json!({"sessionId": "../x"})), "sessionId must be a canonical safe identifier");
        assert_eq!(message(json!({"sessionId": "a", "operation": "turn.steer"})), "session.control only supports turn.abort");
        assert_eq!(message(json!({"sessionId": "a", "operation": "turn.abort"})), "session.control requires confirm:true");
        assert_eq!(message(json!({"sessionId": "a", "operation": "turn.abort", "confirm": true})), "session.control input must be an object");
        let base = |input: Value| json!({"sessionId": "a", "operation": "turn.abort", "confirm": true, "input": input});
        assert_eq!(message(base(json!({"mode": "terminal", "bad": 1}))), "Unknown turn.abort terminal field: bad");
        assert_eq!(message(base(json!({"mode": "soft"}))), "turn.abort mode must be \"terminal\"");
        assert_eq!(message(base(json!({"mode": "terminal", "scope": "all"}))), "turn.abort scope must be \"turn\" or \"owned\"");
        assert_eq!(message(base(json!({"mode": "terminal"}))), "session.control requires operator:true");
        let ok = control_request(&obj(base(json!({"mode": "terminal", "operator": true})))).unwrap();
        assert_eq!((ok.session_id.as_str(), ok.scope), ("a", "turn"));
        let owned = control_request(&obj(base(json!({"mode": "terminal", "scope": "owned", "operator": true})))).unwrap();
        assert_eq!(owned.scope, "owned");
    }

    #[test]
    fn credentials_are_stripped_recursively() {
        let value = json!({"ok": true, "token": "t", "url": "u", "nested": [{"endpoint": {"url": "x"}, "keep": 1, "__gjcBrokerAbortCapability": "c", "__gjcBrokerReviseCapability": "r", "__gjcBrokerCloseCapability": "k"}], "endpoint": "plain"});
        assert_eq!(credential_free(&value), json!({"ok": true, "nested": [{"keep": 1}], "endpoint": "plain"}));
    }

    #[test]
    fn abort_capability_prefers_the_lifecycle_id_and_is_bounded() {
        let mut row = crate::ops_list::tests_row("s");
        assert_eq!(abort_capability(&row), None);
        row.abort_capability = Some(json!("cap-1"));
        assert_eq!(abort_capability(&row).as_deref(), Some("cap-1"));
        row.lifecycle_request_id = Some(json!("life.2"));
        assert_eq!(abort_capability(&row).as_deref(), Some("life.2"));
        row.lifecycle_request_id = Some(json!("bad value"));
        assert_eq!(abort_capability(&row), None, "lifecycleRequestId가 있으면 그것만 본다");
        row.lifecycle_request_id = None;
        row.abort_capability = Some(json!("a".repeat(129)));
        assert_eq!(abort_capability(&row), None);
    }

    #[test]
    fn unknown_models_echo_a_bounded_selector() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(resolve_model(dir.path(), None).unwrap(), json!({"ok": true, "model": null}));
        assert_eq!(resolve_model(dir.path(), Some(&Value::Null)).unwrap(), json!({"ok": true, "model": null}));
        let long = format!("  {}  ", "x".repeat(300));
        let result = resolve_model(dir.path(), Some(&json!(long))).unwrap();
        assert_eq!(result["ok"], json!(false));
        assert_eq!(result["reason"], json!("unknown_model"));
        assert_eq!(result["model"].as_str().unwrap().len(), 256);
    }
}

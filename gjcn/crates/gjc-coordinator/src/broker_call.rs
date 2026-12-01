//! 브로커 호출과 세션 권한 증명. 원본 `server.ts` `brokerSession`(5640-5690)·`brokerResult`(5766)·`strictBrokerSessionClose`(5855)·
//! `canonicalBrokerWorkspace`(5893)·`brokerEndpointGeneration`·`brokerEndpointIncarnation`(5903-5940)·`exactBrokerSessionAuthority`(5995-6041)·
//! `startup-budget.ts` `lifecycleRequestTimeoutMs`.

use std::path::Path;
use std::time::Duration;

use gjc_sdk::broker::{BrokerClient, DEFAULT_REQUEST_TIMEOUT};
use gjc_sdk_state::js::js_json;
use serde_json::{Map, Value, json};

use crate::artifact::realpath_if_exists;
use crate::broker_read::{BrokerAccess, broker_session_id};
use crate::errors::{BrokerStage, Failure, to_broker_error};
use crate::policy::Config;
use crate::public::sha256_hex;
use crate::util::{is_inside, js_trim, path_resolve};

const CONNECT_TIMEOUT: Duration = Duration::from_millis(3_000);
const DEFAULT_READINESS_MS: i64 = 10_000;
const CALLER_SLACK_MS: i64 = 1_000;

fn valid_readiness(value: &Value) -> Option<i64> {
    value.as_i64().filter(|v| (4_000..=60_000).contains(v))
}

/// 원본 `lifecycleRequestTimeoutMs`(작업공간 없는 요청만). `None`이면 클라이언트 기본 기한을 쓴다.
fn lifecycle_timeout(operation: &str, input: &Value) -> Option<Duration> {
    let supplied = match input.get("readinessTimeoutMs") {
        None => None,
        Some(value) => Some(valid_readiness(value)?),
    };
    if matches!(operation, "session.create" | "session.fork" | "session.resume") {
        let readiness = supplied.unwrap_or(DEFAULT_READINESS_MS);
        return Some(Duration::from_millis((readiness * 2 + CALLER_SLACK_MS) as u64));
    }
    supplied.map(|s| Duration::from_millis((s + CALLER_SLACK_MS) as u64))
}

/// 원본 `brokerSession` + `brokerResult`: 브로커에 한 번 붙어 요청 하나를 보내고 `result`(없으면 응답 자체)를 돌려준다.
/// `ok:false` 응답은 `{code, message}` 오류가 된다.
pub fn broker_result(access: &dyn BrokerAccess, operation: &str, input: Value, idempotency_key: Option<&str>) -> Result<Map<String, Value>, Failure> {
    let discovery = access.discovery()?;
    let mut client = BrokerClient::connect(&discovery, CONNECT_TIMEOUT).map_err(|e| to_broker_error(BrokerStage::Connect, &e))?;
    let timeout = lifecycle_timeout(operation, &input).unwrap_or(DEFAULT_REQUEST_TIMEOUT);
    let frame = client.request_frame(operation, input, idempotency_key, timeout).map_err(|e| to_broker_error(BrokerStage::Request, &e));
    client.close();
    let frame = frame?;
    if frame.get("ok") == Some(&json!(false)) {
        let error = frame.get("error").and_then(Value::as_object);
        let code = error.and_then(|e| e.get("code")).and_then(Value::as_str).unwrap_or("unavailable");
        let message = error.and_then(|e| e.get("message")).and_then(Value::as_str).unwrap_or("SDK broker request failed.");
        return Err(Failure::coded(code, message));
    }
    let record = frame.get("result").and_then(Value::as_object).cloned().or_else(|| frame.as_object().cloned()).unwrap_or_default();
    Ok(record)
}

/// 원본 `strictBrokerSessionClose`: 닫힘을 증명하는 응답이어야 한다.
pub fn strict_session_close(access: &dyn BrokerAccess, input: Value, idempotency_key: &str, expected_session_id: &str) -> Result<Map<String, Value>, Failure> {
    let discovery = access.discovery()?;
    let mut client = BrokerClient::connect(&discovery, CONNECT_TIMEOUT).map_err(|e| to_broker_error(BrokerStage::Connect, &e))?;
    let frame = client.request_frame("session.close", input, Some(idempotency_key), DEFAULT_REQUEST_TIMEOUT).map_err(|e| to_broker_error(BrokerStage::Request, &e));
    client.close();
    let frame = frame?;
    if frame.get("ok") == Some(&json!(false)) {
        let error = frame.get("error").and_then(Value::as_object);
        let code = error.and_then(|e| e.get("code")).and_then(Value::as_str).unwrap_or("unavailable");
        let message = error.and_then(|e| e.get("message")).and_then(Value::as_str).unwrap_or("SDK broker request failed.");
        return Err(Failure::coded(code, message));
    }
    let unobserved = |why: &str| Failure::coded("broker_compensation_unobserved", format!("SDK broker returned {why}; the lifecycle outcome is unobserved."));
    if frame.get("ok") != Some(&json!(true)) || frame.get("result").is_none() {
        return Err(unobserved("a malformed session.close response"));
    }
    let Some(result) = frame.get("result").and_then(Value::as_object) else { return Err(unobserved("a malformed session.close result")) };
    let id = result.get("sessionId").or_else(|| result.get("session_id")).and_then(Value::as_str).filter(|s| !s.is_empty());
    if id != Some(expected_session_id) {
        return Err(Failure::coded("broker_compensation_unobserved", "SDK broker returned no proof that the expected session was closed."));
    }
    Ok(result.clone())
}

/// 원본 `canonicalBrokerWorkspace`.
pub fn canonical_workspace(cwd: &str) -> Result<String, Failure> {
    match std::fs::canonicalize(cwd) {
        Ok(path) => Ok(path.display().to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Failure::coded("not_found", "Coordinator workspace cannot be resolved.")),
        Err(e) => Err(Failure::message(e.to_string())),
    }
}

/// 원본 `brokerEndpointGeneration`.
pub fn row_endpoint_generation(row: &Map<String, Value>) -> Option<i64> {
    let safe = |v: Option<&Value>| v.and_then(Value::as_f64).filter(|f| f.fract() == 0.0 && *f > 0.0 && *f <= 9_007_199_254_740_991.0).map(|f| f as i64);
    safe(row.get("endpointGeneration")).or_else(|| safe(row.get("endpoint_generation")))
}

/// 원본 `brokerEndpointIncarnation` → `endpointIncarnation`(endpoint-authority.ts 25-56).
pub fn row_endpoint_incarnation(row: &Map<String, Value>, session_id: &str) -> Option<String> {
    let generation = row_endpoint_generation(row)?;
    let pid = row.get("pid").and_then(Value::as_f64).filter(|f| f.fract() == 0.0 && *f > 0.0 && *f <= 9_007_199_254_740_991.0)? as i64;
    let mtime = row.get("endpointMtimeMs").and_then(Value::as_f64).filter(|f| f.is_finite() && *f > 0.0)?;
    let mut body = Map::new();
    body.insert("endpointGeneration".into(), json!(generation));
    body.insert("endpointMtimeMs".into(), json!((mtime + 0.5).floor() as i64));
    if let Some(id) = row.get("endpointFileId").and_then(Value::as_str) {
        body.insert("endpointFileId".into(), json!(id));
    }
    body.insert("pid".into(), json!(pid));
    body.insert("sessionId".into(), json!(session_id));
    Some(sha256_hex(&js_json(&Value::Object(body), None)))
}

/// 원본 `brokerSessionScope`.
pub fn row_scope(row: &Map<String, Value>) -> Option<&str> {
    row.get("locator").and_then(Value::as_object).and_then(|l| l.get("cwd")).and_then(Value::as_str).filter(|v| !v.is_empty())
}

/// 원본 `exactBrokerSessionAuthority`의 결과.
#[derive(Debug, Clone)]
pub struct Authority {
    pub workspace: String,
    pub endpoint_generation: i64,
    pub endpoint_incarnation: String,
    pub live: Option<bool>,
    pub ambiguous: Option<bool>,
    pub terminal_uncertain: Option<bool>,
    pub terminal: Option<bool>,
    /// 브로커 행의 `lastHeartbeatAt`(밀리초).
    pub last_heartbeat_at: Option<i64>,
}

/// 원본 `paginatedBrokerSessionList(workspace, {cwd: workspace})`.
pub fn list_workspace(access: &dyn BrokerAccess, workspace: &str) -> Result<Vec<Map<String, Value>>, Failure> {
    let discovery = access.discovery()?;
    let mut client = BrokerClient::connect(&discovery, CONNECT_TIMEOUT).map_err(|e| to_broker_error(BrokerStage::Connect, &e))?;
    let listed = client.session_list_all(json!({"cwd": workspace}), DEFAULT_REQUEST_TIMEOUT).map_err(|e| to_broker_error(BrokerStage::Request, &e));
    client.close();
    Ok(listed?.into_iter().filter_map(|row| row.as_object().cloned()).collect())
}

/// 원본 `exactBrokerSessionAuthority`.
pub fn exact_authority(access: &dyn BrokerAccess, session_id: &str, workspace: &str) -> Result<Authority, Failure> {
    let rows = list_workspace(access, workspace)?;
    let mut matches: Vec<(Map<String, Value>, String)> = Vec::new();
    for row in rows {
        if broker_session_id(&row) != Some(session_id) {
            continue;
        }
        let Some(declared) = row_scope(&row) else { continue };
        let Ok(canonical) = canonical_workspace(declared) else { continue };
        if canonical == workspace {
            matches.push((row, canonical));
        }
    }
    if matches.is_empty() {
        return Err(Failure::coded("not_found", "Session is not uniquely indexed in the requested coordinator workspace."));
    }
    if matches.len() != 1 {
        return Err(Failure::coded("ambiguous", "Session has multiple broker authority rows in the requested coordinator workspace."));
    }
    let (row, canonical) = matches.remove(0);
    let (Some(generation), Some(incarnation)) = (row_endpoint_generation(&row), row_endpoint_incarnation(&row, session_id)) else {
        return Err(Failure::coded("endpoint_stale", "Broker session has no usable endpoint incarnation."));
    };
    let flag = |key: &str| row.get(key).and_then(Value::as_bool);
    Ok(Authority { workspace: canonical, endpoint_generation: generation, endpoint_incarnation: incarnation, live: flag("live"), ambiguous: flag("ambiguous"), terminal_uncertain: flag("terminalUncertain"), terminal: flag("terminal"), last_heartbeat_at: row.get("lastHeartbeatAt").and_then(Value::as_f64).map(|f| f as i64) })
}

fn realpath(value: &str, cwd: &Path) -> Result<std::path::PathBuf, Failure> {
    realpath_if_exists(Path::new(value), cwd).map_err(|e| Failure::message(e.to_string()))
}

/// 원본 `assertCoordinatorWorkdir`: 요청 cwd가 허용 루트(관리 워크트리 루트 포함) 안인지 본다. 요청 경로(`path.resolve`)를 돌려준다.
pub fn assert_workdir(config: &Config, cwd: Option<&Value>, process_cwd: &Path) -> Result<String, Failure> {
    let Some(raw) = cwd.and_then(Value::as_str).filter(|c| !js_trim(c).is_empty()) else { return Err(Failure::message("coordinator_workdir_required")) };
    if config.allowed_roots.is_empty() {
        return Err(Failure::message("coordinator_workdir_roots_required"));
    }
    let requested = path_resolve(raw, process_cwd);
    let canonical = realpath(&requested.display().to_string(), process_cwd)?;
    let mut roots = Vec::new();
    for root in config.allowed_roots.iter().chain(config.managed_worktree_roots.iter()) {
        roots.push(path_resolve(&realpath(&root.display().to_string(), process_cwd)?.display().to_string(), process_cwd));
    }
    if !roots.iter().any(|root| is_inside(&canonical, root)) {
        return Err(Failure::message(format!("coordinator_workdir_outside_allowed_roots:{}", requested.display())));
    }
    Ok(requested.display().to_string())
}

/// 원본 `assertCoordinatorSessionLocations`: 저장된 cwd·작업공간이 지금의 루트 정책 안인지 다시 본다.
pub fn assert_session_locations(config: &Config, cwd: &str, workspace: &str, process_cwd: &Path) -> Result<(), Failure> {
    if js_trim(cwd).is_empty() {
        return Err(Failure::message("coordinator_workdir_required"));
    }
    if js_trim(workspace).is_empty() {
        return Err(Failure::message("coordinator_workspace_required"));
    }
    if config.allowed_roots.is_empty() {
        return Err(Failure::message("coordinator_workdir_roots_required"));
    }
    let canonical_cwd = realpath(cwd, process_cwd)?;
    let canonical_workspace = realpath(workspace, process_cwd)?;
    let mut roots = Vec::new();
    for root in config.allowed_roots.iter().chain(config.managed_worktree_roots.iter()) {
        roots.push(path_resolve(&realpath(&root.display().to_string(), process_cwd)?.display().to_string(), process_cwd));
    }
    if roots.iter().any(|root| is_inside(&canonical_cwd, root)) && roots.iter().any(|root| is_inside(&canonical_workspace, root)) {
        return Ok(());
    }
    Err(Failure::message("coordinator_workdir_outside_allowed_roots"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_timeout_is_queue_plus_readiness_plus_slack() {
        assert_eq!(lifecycle_timeout("session.create", &json!({})), Some(Duration::from_millis(21_000)));
        assert_eq!(lifecycle_timeout("session.create", &json!({"readinessTimeoutMs": 4000})), Some(Duration::from_millis(9_000)));
        assert_eq!(lifecycle_timeout("session.create", &json!({"readinessTimeoutMs": 10})), None);
        assert_eq!(lifecycle_timeout("session.list", &json!({})), None);
        assert_eq!(lifecycle_timeout("session.close", &json!({"readinessTimeoutMs": 5000})), Some(Duration::from_millis(6_000)));
    }

    #[test]
    fn incarnation_matches_the_broker_recipe() {
        let row = json!({"endpointGeneration": 3, "endpointMtimeMs": 1700000000000.4, "pid": 42, "endpointFileId": "1:2"});
        let got = row_endpoint_incarnation(row.as_object().unwrap(), "s-1").unwrap();
        let expected = sha256_hex(r#"{"endpointGeneration":3,"endpointMtimeMs":1700000000000,"endpointFileId":"1:2","pid":42,"sessionId":"s-1"}"#);
        assert_eq!(got, expected);
    }
}

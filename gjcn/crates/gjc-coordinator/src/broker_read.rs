//! 브로커 읽기. 원본 `server.ts` 1679-1735(세션 행 해석), 5640-5690(`brokerSession`), 5864-5943(쪽 넘김), 6068-6097(`listSessions`).
//! 브로커를 찾고 띄우는 일은 gjc-cli가 [`BrokerAccess`]로 주입한다(운영 격리 정책 G1이 거기 있다).

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use gjc_sdk::SdkError;
use gjc_sdk::broker::{BrokerClient, BrokerDiscovery, DEFAULT_REQUEST_TIMEOUT};
use serde_json::{Map, Value, json};

use crate::errors::{BrokerStage, Failure, to_broker_error};
use crate::policy::Config;
use crate::util::path_resolve;

const CONNECT_TIMEOUT: Duration = Duration::from_millis(3_000);

/// 원본 `ensureBroker` + `readSdkBrokerDiscovery`. 실패는 단계별 공개 오류(`to_broker_error`)로 바꿔 돌려준다.
pub trait BrokerAccess: Send + Sync {
    fn discovery(&self) -> Result<BrokerDiscovery, Failure>;
}

/// 원본 `firstString`: 비어 있지 않은 문자열인 첫 키.
fn first_string<'a>(record: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| record.get(*key).and_then(Value::as_str).filter(|v| !v.is_empty()))
}

pub fn broker_session_id(record: &Map<String, Value>) -> Option<&str> {
    first_string(record, &["sessionId", "session_id"])
}

/// 원본 `brokerSessionScope`: locator v2의 `cwd`만 본다(없어진 `repo`는 옮기지 않는다).
fn broker_session_scope(record: &Map<String, Value>) -> Option<&str> {
    record.get("locator").and_then(Value::as_object).and_then(|locator| first_string(locator, &["cwd"]))
}

/// 원본 `brokerSession("session.list")`를 쪽마다 돌려 모은다. 쪽 넘김은 `session_list_all`이 맡고 오류는 단계별로 매핑한다.
fn paginated_session_list(access: &dyn BrokerAccess, input: Value) -> Result<Vec<Value>, Failure> {
    let discovery = access.discovery()?;
    let mut client = BrokerClient::connect(&discovery, CONNECT_TIMEOUT).map_err(|e| to_broker_error(BrokerStage::Connect, &e))?;
    let listed = client.session_list_all(input, DEFAULT_REQUEST_TIMEOUT).map_err(|e: SdkError| to_broker_error(BrokerStage::Request, &e));
    client.close();
    listed
}

/// 원본 `listSessions`: 허용 루트(또는 `cwd` 하나)마다 목록을 받아 `locator.cwd`로 범위를 거르고 id로 합친다(뒤의 것이 이긴다).
pub fn list_sessions(access: &dyn BrokerAccess, config: &Config, cwd: Option<&Path>, process_cwd: &Path) -> Result<Vec<Map<String, Value>>, Failure> {
    let roots: Vec<std::path::PathBuf> = match cwd {
        Some(cwd) => vec![cwd.to_path_buf()],
        None => config.allowed_roots.clone(),
    };
    // 원본 `new Map(entries)`: 같은 정규 경로면 처음 자리에 뒤의 루트 값이 남는다.
    let mut unique: Vec<(String, std::path::PathBuf)> = Vec::new();
    for root in roots {
        let resolved = path_resolve(&root.display().to_string(), process_cwd);
        let canonical = std::fs::canonicalize(&resolved).unwrap_or(resolved).display().to_string();
        match unique.iter_mut().find(|(key, _)| *key == canonical) {
            Some(slot) => slot.1 = root,
            None => unique.push((canonical, root)),
        }
    }
    let mut by_id: BTreeMap<String, usize> = BTreeMap::new();
    let mut ordered: Vec<Map<String, Value>> = Vec::new();
    for (_, root) in unique {
        let root_text = root.display().to_string();
        let rows = paginated_session_list(access, json!({"cwd": root_text}))?;
        let scope = path_resolve(&root_text, process_cwd);
        for row in rows.into_iter().filter_map(|row| match row {
            Value::Object(map) => Some(map),
            _ => None,
        }) {
            let in_scope = broker_session_scope(&row).is_some_and(|session_scope| path_resolve(session_scope, process_cwd) == scope);
            if !in_scope {
                continue;
            }
            if let Some(id) = broker_session_id(&row).map(str::to_string) {
                match by_id.get(&id) {
                    Some(&index) => ordered[index] = row,
                    None => {
                        by_id.insert(id, ordered.len());
                        ordered.push(row);
                    }
                }
            }
        }
    }
    Ok(ordered)
}

/// 원본 `brokerLiveness`.
pub fn broker_liveness(session: Option<&Map<String, Value>>) -> Value {
    let Some(session) = session else { return json!({"authority": "sdk_broker", "live": false, "reason": "not_indexed"}) };
    match session.get("live") {
        Some(Value::Bool(live)) => json!({"authority": "sdk_broker", "live": live}),
        _ => json!({"authority": "sdk_broker", "reason": "liveness_unreported"}),
    }
}

/// 원본 `publicBrokerSession`.
pub fn public_broker_session(session: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(id) = broker_session_id(session) {
        out.insert("session_id".into(), json!(id));
    }
    if let Some(Value::Bool(live)) = session.get("live") {
        out.insert("live".into(), json!(live));
    }
    if session.get("terminalUncertain") == Some(&json!(true)) || session.get("terminal_uncertain") == Some(&json!(true)) {
        out.insert("terminal_uncertain".into(), json!(true));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn liveness_and_public_row_shapes() {
        assert_eq!(broker_liveness(None), json!({"authority": "sdk_broker", "live": false, "reason": "not_indexed"}));
        assert_eq!(broker_liveness(Some(&row(json!({"live": true})))), json!({"authority": "sdk_broker", "live": true}));
        assert_eq!(broker_liveness(Some(&row(json!({"live": "yes"})))), json!({"authority": "sdk_broker", "reason": "liveness_unreported"}));
        let public = public_broker_session(&row(json!({"session_id": "b", "sessionId": "", "live": false, "terminal_uncertain": true, "cwd": "/x"})));
        assert_eq!(Value::Object(public), json!({"session_id": "b", "live": false, "terminal_uncertain": true}));
        assert_eq!(Value::Object(public_broker_session(&row(json!({"terminalUncertain": 1})))), json!({}));
    }

    #[test]
    fn scope_uses_locator_cwd_only() {
        assert_eq!(broker_session_scope(&row(json!({"locator": {"cwd": "/a"}, "cwd": "/b"}))), Some("/a"));
        assert_eq!(broker_session_scope(&row(json!({"locator": {"repo": "/a"}}))), None);
        assert_eq!(broker_session_scope(&row(json!({"cwd": "/a"}))), None);
    }
}

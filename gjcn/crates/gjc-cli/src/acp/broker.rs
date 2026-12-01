//! ACP가 SDK 브로커에 말하는 길. 원본 `AcpAgent`는 목록·live attach·수명 주기를 모두 브로커로 처리한다
//! (`acp-agent.ts` `#brokerAdapter` 4602, `listSessions` 2077, `#scopedBrokerSession` 3597, `#resolveSavedSession` 4667,
//! `#launchSessionWithMcp` 6510). 브로커는 호스트 색인(`index.jsonl`)이 정본이라 이미 떠 있는 호스트(TUI·다른 ACP·앱이 띄운 것)를
//! 다시 띄우지 않고 그 endpoint에 붙는다.
//!
//! 블로킹 `gjc_sdk::broker::BrokerClient`를 `spawn_blocking`으로 부른다. 요청마다 연결을 새로 맺는다(`sdk_session.rs`와 같은 방식).

use super::link::{Endpoint, HostError};
use gjc_sdk::{
    SdkError,
    broker::{BrokerClient, BrokerLauncher, EndpointAuthority, EnsureOptions, connect_broker},
};
use serde_json::{Value, json};
use std::{path::PathBuf, time::Duration};

/// 원본 `ACP_SESSION_READINESS_TIMEOUT_MS`(`acp-agent.ts` 155).
const READINESS_TIMEOUT_MS: u64 = 22_000;
/// 브로커 연결 한 번의 제한 시간.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// 일반 요청(목록·조회·닫기)의 제한 시간.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// 수명 주기 요청의 제한 시간. 호스트 준비 기다림(22초) 뒤에 브로커의 정리 여유가 붙는다(원본 클라이언트 예산 약 45초).
const LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(45);

/// 브로커 요청의 실패.
#[derive(Debug)]
pub enum BrokerError {
    /// 브로커를 보장하지 못했거나 연결하지 못했다(운영 agent-dir에서는 Rust 브로커를 띄우지 않는다, 세대 정책 G1).
    Unavailable(String),
    /// 브로커가 요청을 거절했거나 응답이 깨졌다.
    Failed(HostError),
}

impl BrokerError {
    pub fn into_host_error(self) -> HostError {
        match self {
            BrokerError::Unavailable(message) => HostError::new("unavailable", message),
            BrokerError::Failed(error) => error,
        }
    }
}

fn host_error_of(error: SdkError) -> HostError {
    match error {
        SdkError::Rejected { code, message } => HostError::new(&code, message),
        SdkError::Uncertain(message) => HostError::new("terminal_uncertain", message),
        SdkError::Timeout => HostError::new("timeout", "The SDK broker did not answer in time."),
        other => HostError::new("unavailable", format!("{other:?}")),
    }
}

/// 한 agent-dir의 브로커.
#[derive(Clone)]
pub struct Broker {
    agent_dir: PathBuf,
}

/// 브로커가 만들거나 되살린 세션의 endpoint.
pub struct Launched {
    pub endpoint: Endpoint,
}

impl Broker {
    pub fn new(agent_dir: PathBuf) -> Broker {
        Broker { agent_dir }
    }

    fn options(&self) -> EnsureOptions {
        let mut options = EnsureOptions::new(&self.agent_dir);
        // 세대 정책 G1: 운영 agent-dir이거나 붙기만 하는 모드면 Rust 브로커를 띄우지 않는다(`sdk_session.rs`와 같다).
        if gjc_broker::guard_operational_dir(&self.agent_dir).is_ok()
            && let Ok(exe) = std::env::current_exe()
        {
            options = options.launcher(BrokerLauncher::gjc(exe));
        }
        options
    }

    /// 브로커에 붙어 `work`를 한 번 돌린다. 연결 실패는 `Unavailable`, `work`의 SDK 오류는 `Failed`.
    async fn with<T: Send + 'static>(&self, work: impl FnOnce(&mut BrokerClient) -> Result<T, SdkError> + Send + 'static) -> Result<T, BrokerError> {
        let options = self.options();
        tokio::task::spawn_blocking(move || {
            let mut client = connect_broker(&options, CONNECT_TIMEOUT).map_err(|e| BrokerError::Unavailable(format!("SDK broker is unavailable: {}", host_error_of(e).message)))?;
            let result = work(&mut client).map_err(|e| BrokerError::Failed(host_error_of(e)));
            client.close();
            result
        })
        .await
        .map_err(|e| BrokerError::Unavailable(format!("SDK broker task failed: {e}")))?
    }

    /// 브로커 색인의 세션 전체(`session.list`를 `continuationCursor`로 끝까지, 원본 `collectAcpSessionList`).
    pub async fn list(&self) -> Result<Vec<Value>, BrokerError> {
        self.with(|client| client.session_list_all(json!({}), REQUEST_TIMEOUT)).await
    }

    /// 저장된 기록의 경로(원본 `#resolveSavedSession`, `acp-agent.ts` 4667): `session.list`에 `resolveSessionId`와 `cwd`를 보내 응답 `savedSession`의
    /// `id`가 같고 `path`가 문자열일 때만 돌려준다. 없으면 `Ok(None)`(원본 `not_found`).
    pub async fn saved_path(&self, id: &str, cwd: &str) -> Result<Option<String>, BrokerError> {
        let input = json!({"resolveSessionId": id, "cwd": cwd});
        let id = id.to_string();
        let (_, aggregate) = self.with(move |client| client.session_list_collect(input, REQUEST_TIMEOUT)).await?;
        Ok(aggregate.get("savedSession").and_then(|saved| (saved.get("id").and_then(Value::as_str) == Some(id.as_str())).then(|| saved.get("path").and_then(Value::as_str)).flatten()).map(str::to_string))
    }

    /// 살아 있는 호스트의 endpoint. `row`는 `session.list` 행이라 endpoint 신원(세대·incarnation)을 싣는다.
    pub async fn endpoint(&self, id: &str, row: &Value) -> Result<Endpoint, BrokerError> {
        let (id, authority) = (id.to_string(), EndpointAuthority::from_row(row));
        let endpoint = self.with(move |client| client.get_endpoint(&id, &authority, CONNECT_TIMEOUT)).await?;
        Ok(Endpoint { session_id: endpoint.session_id, url: endpoint.url, token: endpoint.token, pid: endpoint.pid })
    }

    /// `session.create`·`session.resume`·`session.fork`로 호스트를 띄우거나 되돌려 받고 endpoint를 얻는다(원본 `#launchSessionWithMcp` 뒤 `#attach`).
    pub async fn launch(&self, operation: &'static str, mut input: Value) -> Result<Launched, BrokerError> {
        input["readinessTimeoutMs"] = json!(READINESS_TIMEOUT_MS);
        let key = uuid::Uuid::new_v4().to_string();
        self.with(move |client| {
            let result = match operation {
                "session.create" => client.session_create(input, &key, LIFECYCLE_TIMEOUT)?,
                "session.resume" => client.session_resume(input, &key, LIFECYCLE_TIMEOUT)?,
                _ => client.session_fork(input, &key, LIFECYCLE_TIMEOUT)?,
            };
            let id = result.get("sessionId").and_then(Value::as_str).ok_or_else(|| SdkError::Protocol("SDK lifecycle response omitted a session id.".into()))?.to_string();
            let endpoint = client.get_endpoint(&id, &EndpointAuthority::from_row(&result), CONNECT_TIMEOUT)?;
            Ok(Launched { endpoint: Endpoint { session_id: endpoint.session_id, url: endpoint.url, token: endpoint.token, pid: endpoint.pid } })
        })
        .await
    }

    /// 세션 호스트를 닫는다(원본 `#teardownSession`의 `session.close`).
    pub async fn close(&self, id: &str) -> Result<(), BrokerError> {
        let (input, key) = (json!({"sessionId": id}), uuid::Uuid::new_v4().to_string());
        self.with(move |client| client.session_close(input, &key, LIFECYCLE_TIMEOUT).map(|_| ())).await
    }

    /// 저장된 세션을 지운다(원본 `deleteSession`의 `session.delete`).
    pub async fn delete(&self, id: &str, path: &str, cwd: &str) -> Result<(), BrokerError> {
        let (input, key) = (json!({"sessionId": id, "sessionPath": path, "cwd": cwd, "target": {"path": cwd}}), uuid::Uuid::new_v4().to_string());
        self.with(move |client| client.session_delete(input, &key, LIFECYCLE_TIMEOUT).map(|_| ())).await
    }
}

/// 원본 `canonicalSessionCwd`·`resolveEquivalentPath`: 실제 경로로 푼다. 없는 경로면 절대 경로 그대로.
pub fn canonical_cwd(cwd: &str) -> String {
    std::fs::canonicalize(cwd).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| cwd.to_string())
}

/// 원본 `paginateAcpSessions`(`acp-agent.ts` 482): 목록 행을 cwd로 좁히고 `offset`부터 `page`건을 ACP `SessionInfo`로 바꾼다. `(쪽, 걸러진 총수)`.
pub fn paginate(listed: &[Value], cwd: Option<&str>, offset: usize, page: usize) -> (Vec<Value>, usize) {
    let canonical = cwd.map(canonical_cwd);
    let filtered: Vec<(&str, &str, &Value)> = listed
        .iter()
        .filter_map(|row| Some((row.get("sessionId")?.as_str()?, row.pointer("/locator/cwd")?.as_str()?, row)))
        .filter(|(_, row_cwd, _)| canonical.as_deref().is_none_or(|c| c == *row_cwd))
        .collect();
    let total = filtered.len();
    let sessions = filtered
        .into_iter()
        .skip(offset)
        .take(page)
        .map(|(id, row_cwd, row)| {
            let title = row.get("title").and_then(Value::as_str).filter(|t| !t.is_empty()).unwrap_or(id);
            let updated = row.get("updatedAt").and_then(Value::as_str).map(str::to_string).or_else(|| {
                let ms = row.get("endpointMtimeMs").and_then(Value::as_f64).filter(|m| m.is_finite())?;
                chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms as i64).map(|t| t.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
            });
            let mut info = json!({"sessionId": id, "cwd": row_cwd, "title": title});
            if let Some(updated) = updated {
                info["updatedAt"] = json!(updated);
            }
            info
        })
        .collect();
    (sessions, total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, cwd: &str) -> Value {
        json!({"sessionId": id, "locator": {"cwd": cwd}, "title": "", "endpointMtimeMs": 1_700_000_000_123u64})
    }

    #[test]
    fn 목록은_cwd로_좁히고_쪽을_자른다() {
        let rows = vec![row("a", "/x"), row("b", "/y"), row("c", "/x"), json!({"sessionId": "no-locator"})];
        let (page, total) = paginate(&rows, Some("/x"), 0, 50);
        assert_eq!(total, 2);
        assert_eq!(page.iter().map(|s| s["sessionId"].as_str().unwrap()).collect::<Vec<_>>(), ["a", "c"]);
        let (page, total) = paginate(&rows, None, 1, 1);
        assert_eq!((page.len(), total), (1, 3));
        assert_eq!(page[0]["sessionId"], "b");
    }

    #[test]
    fn 제목이_비면_id고_갱신_시각은_endpoint_mtime이다() {
        let (page, _) = paginate(&[row("a", "/x")], None, 0, 50);
        assert_eq!(page[0]["title"], "a");
        assert_eq!(page[0]["updatedAt"], "2023-11-14T22:13:20.123Z");
    }
}

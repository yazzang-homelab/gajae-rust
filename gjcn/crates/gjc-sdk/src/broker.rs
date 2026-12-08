//! 브로커(agent-dir 하나당 하나 뜨는 SDK 제어면 프로세스) 경유 접속: 브로커를 찾고·띄우고·붙어서 세션을 열고 찾는다.
//!
//! 근거는 원본 `sdk/broker/{discovery,transport,ensure}.ts`, `sdk/client/{client,discovery}.ts`, `sdk/lifecycle/broker-client.ts`,
//! `sdk/session-list.ts`와 `appclone/recon/06-sdk-broker.md`.
//!
//! - 발견 파일 `<agentDir>/sdk/broker.json`: `{version:1, protocolVersion:3, packageGeneration, runtime?, ownerId, pid, incarnation, host:"127.0.0.1",
//!   port, url, token, startedAt, heartbeatAt, restartRequestId?, rootDigest?}`. 브로커 프로세스가 살아 있고(`incarnation` 일치)
//!   `heartbeatAt`이 15초 안일 때만 유효하다([`read_broker_discovery`]).
//! - 연결: `ws://127.0.0.1:<port>/?token=<hex>` → 브로커 `broker_hello{protocolVersion:3}`. 클라이언트는 hello를 보내지 않는다
//!   (브로커는 `broker_request` 말고는 `invalid_input`으로 거절한다).
//! - 요청: `broker_request{id, operation, input, idempotencyKey?}` → `broker_response{id, ok, result | error{code,message}}`.
//!   프레임은 4 MiB 이하여야 한다.
//! - 세션 찾기: `session.list`(쪽 나누기, `continuationCursor`)와 `session.get_endpoint` → 호스트가 쓴 endpoint 파일 내용
//!   (`url`·`token`·`pid`)을 받아 그 호스트에 직접 붙는다([`connect_session`]).
//!
//! 원본과 다른 점
//! - 원본 `ensureBroker`는 시작 잠금(`broker.spawn`)과 trampoline 프로세스로 브로커를 띄우고, 쓸 수 없게 된 낡은 브로커를 죽이고 교체한다.
//!   여기서는 발견 파일이 유효하지 않을 때 [`BrokerLauncher`]로 브로커를 떼어 띄우고 발견 파일이 생기길 기다리기만 한다(잠금은 브로커가 스스로 쥐므로
//!   동시에 둘이 떠도 하나만 남는다). 낡은 브로커를 죽이지 않는다.
//! - 브로커 세대(`packageGeneration`)는 원본이 자기 패키지 버전과 견준다. 여기서는 호출하는 쪽이 [`EnsureOptions::expected_generation`]으로 준다(없으면 견주지 않는다).
//! - 재구현 호스트(`gjcn --mode host`)에는 브로커가 없다. 그쪽 세션은 [`crate::discover`]로 작업 폴더의 endpoint 파일을 읽어 붙는다.
//!
//! 미구현: `session.spawn`·`task.dag`의 마스터 권한 흐름(원본 `lifecycle/broker-client.ts`의 `dispatchSpawnGlobal`), 재시작 의도
//! (`broker.prepare_restart` 등)의 소비자 쪽 절차. 요청은 [`BrokerClient::request`]로 그대로 보낼 수 있다.

use crate::{Client, Endpoint, SdkError, open_ws, read_ws_text};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::ffi::OsString;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tungstenite::{Message, WebSocket};

/// 브로커와 주고받는 프로토콜 버전.
pub const BROKER_PROTOCOL_VERSION: u64 = 3;
/// 발견 파일의 `heartbeatAt`이 이보다 오래되면 죽은 브로커로 본다(원본 `BROKER_HEARTBEAT_TTL_MS`).
pub const HEARTBEAT_TTL: Duration = Duration::from_secs(15);
/// 요청 하나의 기본 응답 제한(원본 `DEFAULT_SDK_REQUEST_TIMEOUT_MS`).
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// 브로커가 받는 프레임 상한(원본 `MAX_BROKER_JSON_FRAME_BYTES`).
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// `0`이면 브로커를 띄우지 않고 붙기만 한다(원본 `SDK_BROKER_AUTOSTART_ENV`).
pub const AUTOSTART_ENV: &str = "GJC_SDK_BROKER_AUTOSTART";
/// 브로커가 발견 파일을 발행하길 기다리는 시간(원본 `BROKER_PUBLICATION_TIMEOUT_MS`).
pub const PUBLICATION_TIMEOUT: Duration = Duration::from_secs(15);
/// `session.list`를 쪽 따라 읽는 최대 쪽 수(원본 `MAX_SESSION_LIST_PAGES`).
const MAX_SESSION_LIST_PAGES: usize = 10_000;
const POLL: Duration = Duration::from_millis(50);

/// `<agentDir>/sdk/broker.json`.
pub fn broker_discovery_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join("sdk").join("broker.json")
}

/// 발견 파일에 적힌 브로커.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerDiscovery {
    pub package_generation: String,
    /// 브로커가 내부 프로세스를 띄울 때 쓰는 실행 파일. 옛 기록에는 없다.
    pub runtime: Option<String>,
    pub owner_id: String,
    pub pid: u32,
    pub incarnation: String,
    pub port: u16,
    pub url: String,
    pub token: String,
    pub started_at: u64,
    pub heartbeat_at: u64,
    pub restart_request_id: Option<String>,
    /// 다중 세션 소유자의 세션 단위 종료(`closeCapability`)를 브로커가 지원하는지(`1`).
    pub owner_session_close: Option<u8>,
}

/// 브로커가 `ownerSessionClose: 1`을 광고하는지 확인한다(원본 `brokerSupportsOwnerSessionClose` #8161).
pub fn broker_supports_owner_session_close(discovery: &BrokerDiscovery) -> bool {
    discovery.owner_session_close == Some(1)
}

/// 프로세스의 시작 시각으로 만든 식별자(`linux:<starttime>`). pid가 재사용돼도 다른 값이 된다(원본 `processIncarnation`).
/// `/proc/<pid>/stat`의 22번째 칸이다. 이름 칸(`comm`)에 공백·괄호가 있을 수 있어 마지막 `)`부터 센다.
pub fn process_incarnation(pid: u32) -> Option<String> {
    parse_incarnation(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

fn parse_incarnation(stat: &str) -> Option<String> {
    let close = stat.rfind(')')?;
    let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
    // 첫 칸이 상태(한 글자), 시작 시각은 상태부터 세어 20번째.
    let state = fields.first()?;
    if fields.len() < 20 || state.len() != 1 || !state.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let start = fields[19];
    start.bytes().all(|b| b.is_ascii_digit()).then(|| format!("linux:{start}"))
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// 원본 `ownedLoopbackBrokerUrl`: `ws://127.0.0.1:<port>`(끝의 `/`는 있어도 됨)이고 그 포트가 기록의 포트와 같다.
fn owned_loopback_url(url: &str, port: u64) -> bool {
    let Some(rest) = url.strip_prefix("ws://127.0.0.1:") else { return false };
    let digits = rest.strip_suffix('/').unwrap_or(rest);
    let valid = !digits.is_empty() && digits.len() <= 5 && !digits.starts_with('0') && digits.bytes().all(|b| b.is_ascii_digit());
    valid && digits.parse::<u64>().is_ok_and(|p| p == port && (1..=65_535).contains(&p))
}

/// 발견 파일을 읽고 원본 `readBrokerDiscovery`와 같은 규칙으로 걸러 낸다. 파일이 없거나, 깨졌거나, 계약에 맞지 않거나, 브로커 프로세스가
/// 없거나(`incarnation` 불일치), `heartbeatAt`이 `ttl`보다 오래됐으면 `Ok(None)`이다. 상태 버전이 1보다 크면 오류다(원본은 예외).
pub fn read_broker_discovery(agent_dir: &Path, ttl: Duration) -> Result<Option<BrokerDiscovery>, SdkError> {
    let path = broker_discovery_path(agent_dir);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(SdkError::Endpoint(format!("{}: {e}", path.display()))),
    };
    let Ok(Value::Object(raw)) = serde_json::from_str::<Value>(&text) else { return Ok(None) };
    for key in ["version", "stateVersion"] {
        if raw.get(key).and_then(Value::as_f64).is_some_and(|v| v > 1.0) {
            return Err(SdkError::Endpoint(format!("{}: 지원하지 않는 SDK 상태 버전 {key}입니다", path.display())));
        }
    }
    Ok(parse_discovery(&raw, ttl))
}

fn parse_discovery(raw: &Map<String, Value>, ttl: Duration) -> Option<BrokerDiscovery> {
    let text = |key: &str| raw.get(key).and_then(Value::as_str).map(str::to_string);
    let number = |key: &str| raw.get(key).and_then(Value::as_u64);
    if number("version") != Some(1) || number("protocolVersion") != Some(BROKER_PROTOCOL_VERSION) || text("host").as_deref() != Some("127.0.0.1") {
        return None;
    }
    let port = number("port")?;
    let url = text("url").filter(|u| owned_loopback_url(u, port))?;
    let token = text("token").filter(|t| !t.is_empty())?;
    let pid = number("pid").filter(|p| *p > 0 && *p <= u64::from(u32::MAX))? as u32;
    let incarnation = text("incarnation").filter(|i| !i.is_empty())?;
    let runtime = match raw.get("runtime") {
        None => None,
        Some(Value::String(r)) if !r.is_empty() => Some(r.clone()),
        Some(_) => return None,
    };
    let heartbeat_at = raw.get("heartbeatAt").and_then(Value::as_f64).filter(|v| v.is_finite() && *v >= 0.0)? as u64;
    let restart_request_id = match raw.get("restartRequestId") {
        None => None,
        Some(Value::String(id)) if (1..=256).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') => Some(id.clone()),
        Some(_) => return None,
    };
    let owner_session_close = match raw.get("ownerSessionClose") {
        None => None,
        Some(Value::Number(n)) if n.as_u64() == Some(1) => Some(1),
        Some(_) => None,
    };
    if process_incarnation(pid)? != incarnation || now_ms().saturating_sub(heartbeat_at) > ttl.as_millis() as u64 {
        return None;
    }
    Some(BrokerDiscovery {
        package_generation: text("packageGeneration").unwrap_or_default(),
        runtime,
        owner_id: text("ownerId").unwrap_or_default(),
        pid,
        incarnation,
        port: port as u16,
        url,
        token,
        started_at: number("startedAt").unwrap_or_default(),
        heartbeat_at,
        restart_request_id,
        owner_session_close,
    })
}

/// 브로커에 붙은 연결 하나. 블로킹 방식이며 요청은 한 번에 하나씩 보낸다.
pub struct BrokerClient {
    ws: WebSocket<TcpStream>,
}

/// `session.get_endpoint`가 기대하는 endpoint 신원. 둘 다 `session.list` 행에서 얻는다. 맞지 않으면 브로커가 `endpoint_stale`로 거절한다.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EndpointAuthority {
    pub generation: Option<u64>,
    /// SHA-256 16진수 64자. `generation`이 있어야 한다.
    pub incarnation: Option<String>,
}

impl EndpointAuthority {
    /// `session.list` 행(또는 `session.create` 결과)의 `endpointGeneration`·`endpointIncarnation`으로 만든다.
    pub fn from_row(row: &Value) -> EndpointAuthority {
        EndpointAuthority {
            generation: row.get("endpointGeneration").and_then(Value::as_u64),
            incarnation: row.get("endpointIncarnation").and_then(Value::as_str).map(str::to_string),
        }
    }
}

/// `session.list` 한 쪽.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionPage {
    pub sessions: Vec<Value>,
    /// 다음 쪽을 읽을 때 `cursor`로 보낸다. 없으면 마지막 쪽이다.
    pub continuation_cursor: Option<String>,
    /// 응답 `result` 전체(`savedSessions` 등 다른 칸은 여기서 본다).
    pub raw: Value,
}

impl BrokerClient {
    /// 발견 파일의 브로커에 붙는다.
    pub fn connect(discovery: &BrokerDiscovery, timeout: Duration) -> Result<BrokerClient, SdkError> {
        Self::connect_url(&discovery.url, &discovery.token, timeout)
    }

    /// 주소와 토큰으로 붙고 `broker_hello`를 확인한다.
    pub fn connect_url(url: &str, token: &str, timeout: Duration) -> Result<BrokerClient, SdkError> {
        let ws = open_ws(url, token, timeout)?;
        let mut client = BrokerClient { ws };
        let first = client.read_frame(timeout)?;
        if first.get("type").and_then(Value::as_str) != Some("broker_hello") {
            return Err(SdkError::Protocol("첫 프레임이 broker_hello가 아닙니다".into()));
        }
        let version = first.get("protocolVersion").and_then(Value::as_u64);
        if version != Some(BROKER_PROTOCOL_VERSION) {
            return Err(SdkError::Protocol(format!("브로커 protocolVersion {version:?}, 지원 {BROKER_PROTOCOL_VERSION}")));
        }
        Ok(client)
    }

    fn read_frame(&mut self, timeout: Duration) -> Result<Value, SdkError> {
        let text = read_ws_text(&mut self.ws, timeout)?;
        crate::parse_json_frame(&text)
    }

    /// 브로커 요청 하나를 보내고 `result`를 돌려준다. 거절은 [`SdkError::Rejected`], 보낸 뒤 연결이 끊기면 [`SdkError::Uncertain`],
    /// 시간 안에 답이 없으면 [`SdkError::Timeout`](요청은 브로커에 남아 있을 수 있다 — 세션을 만드는 요청은 같은 `idempotency_key`로 `session.lookup` 한다).
    ///
    /// `input`은 객체여야 한다. 프레임이 4 MiB를 넘으면 보내지 않고 `payload_too_large`로 되돌린다(브로커가 연결을 끊는 것을 막는다).
    pub fn request(&mut self, operation: &str, input: Value, idempotency_key: Option<&str>, timeout: Duration) -> Result<Value, SdkError> {
        crate::reply_result(&self.request_frame(operation, input, idempotency_key, timeout)?)
    }

    /// [`BrokerClient::request`]와 같지만 `result`가 아니라 `broker_response` 프레임 전체를 돌려준다(`ok:false`여도 프레임으로). `gjc sdk session raw global`이 그대로 찍는다.
    pub fn request_frame(&mut self, operation: &str, input: Value, idempotency_key: Option<&str>, timeout: Duration) -> Result<Value, SdkError> {
        // 원본 클라이언트는 요청마다 UUID를 쓴다(응답 프레임의 `id`가 MCP 서버 출력에 그대로 드러난다).
        let id = uuid::Uuid::new_v4().to_string();
        let mut frame = json!({"type": "broker_request", "id": id, "operation": operation, "input": input});
        if let (Some(obj), Some(key)) = (frame.as_object_mut(), idempotency_key) {
            obj.insert("idempotencyKey".into(), json!(key));
        }
        let text = frame.to_string();
        if text.len() > MAX_FRAME_BYTES {
            return Err(SdkError::Rejected { code: "payload_too_large".into(), message: "broker JSON frame exceeds 4 MiB limit".into() });
        }
        self.ws.send(Message::text(text)).map_err(|e| match e {
            tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed => SdkError::Closed,
            other => SdkError::Connect(other.to_string()),
        })?;
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(SdkError::Timeout);
            }
            let frame = match self.read_frame(left) {
                Ok(frame) => frame,
                Err(SdkError::Closed) => return Err(SdkError::Uncertain("응답을 받기 전에 연결이 닫혔습니다".into())),
                Err(SdkError::Connect(m)) => return Err(SdkError::Uncertain(m)),
                Err(e) => return Err(e),
            };
            if frame.get("type").and_then(Value::as_str) != Some("broker_response") {
                continue;
            }
            // 브로커는 종료 중이거나 프레임이 깨졌을 때 `id` 없이 오류를 보낸다. 요청이 하나뿐이므로 그 답으로 본다.
            match frame.get("id").and_then(Value::as_str) {
                Some(got) if got != id => continue,
                _ => return Ok(frame),
            }
        }
    }

    /// 브로커 상태(`broker.status`).
    pub fn status(&mut self, timeout: Duration) -> Result<Value, SdkError> {
        self.request("broker.status", json!({}), None, timeout)
    }

    /// 브로커를 멈추게 한다(`broker.shutdown`). 응답은 `{accepted:true}`이고 브로커는 곧 닫힌다.
    pub fn shutdown(&mut self, timeout: Duration) -> Result<Value, SdkError> {
        self.request("broker.shutdown", json!({}), None, timeout)
    }

    /// `session.list` 한 쪽. `input`은 `{cwd?, scope?, limit?, cursor?, resolveSessionId?}`.
    pub fn session_list(&mut self, input: Value, timeout: Duration) -> Result<SessionPage, SdkError> {
        let raw = self.request("session.list", input, None, timeout)?;
        page_of(raw)
    }

    /// `session.list`를 `continuationCursor`를 따라 끝까지 읽는다. 쪽이 깨졌거나, 같은 커서가 되풀이되거나, 쪽 수가 한도를 넘으면 [`SdkError::Protocol`]이다.
    pub fn session_list_all(&mut self, input: Value, timeout: Duration) -> Result<Vec<Value>, SdkError> {
        Ok(self.session_list_collect(input, timeout)?.0)
    }

    /// [`BrokerClient::session_list_all`]과 같지만 `sessions`와 `continuationCursor`를 뺀 나머지 칸(`savedSession`·`scope` 등)도 모아 돌려준다.
    /// 뒤 쪽의 같은 키가 앞 쪽을 덮는다(원본 `collectAcpSessionList`, `acp-agent.ts` 413).
    pub fn session_list_collect(&mut self, input: Value, timeout: Duration) -> Result<(Vec<Value>, serde_json::Map<String, Value>), SdkError> {
        let mut all = Vec::new();
        let mut aggregate = serde_json::Map::new();
        let mut seen: HashSet<String> = HashSet::new();
        if let Some(first) = input.get("cursor").and_then(Value::as_str).filter(|c| !c.is_empty()) {
            seen.insert(first.to_string());
        }
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_SESSION_LIST_PAGES {
            let mut page_input = input.clone();
            if let (Some(obj), Some(c)) = (page_input.as_object_mut(), &cursor) {
                obj.insert("cursor".into(), json!(c));
            }
            let page = self.session_list(page_input, timeout)?;
            if let Some(raw) = page.raw.as_object() {
                for (key, value) in raw {
                    if key != "sessions" && key != "continuationCursor" {
                        aggregate.insert(key.clone(), value.clone());
                    }
                }
            }
            all.extend(page.sessions);
            match page.continuation_cursor {
                None => return Ok((all, aggregate)),
                Some(next) if !seen.insert(next.clone()) => return Err(SdkError::Protocol("session.list가 같은 continuationCursor를 되풀이했습니다".into())),
                Some(next) => cursor = Some(next),
            }
        }
        Err(SdkError::Protocol("session.list가 쪽 수 한도를 넘었습니다".into()))
    }

    /// 살아 있는 세션 호스트의 endpoint를 받는다(`session.get_endpoint`). 인덱스에 없으면 `resource_gone`, 신원이 다르면 `endpoint_stale`로 거절된다.
    pub fn get_endpoint(&mut self, session_id: &str, authority: &EndpointAuthority, timeout: Duration) -> Result<Endpoint, SdkError> {
        let mut input = json!({"sessionId": session_id});
        if let Some(obj) = input.as_object_mut() {
            if let Some(g) = authority.generation {
                obj.insert("endpointGeneration".into(), json!(g));
            }
            if let Some(i) = &authority.incarnation {
                obj.insert("endpointIncarnation".into(), json!(i));
            }
        }
        let endpoint = Endpoint::from_value(&self.request("session.get_endpoint", input, None, timeout)?)?;
        if endpoint.session_id != session_id {
            return Err(SdkError::Protocol(format!("브로커가 다른 세션({})의 endpoint를 줬습니다", endpoint.session_id)));
        }
        Ok(endpoint)
    }

    /// 세션을 만든다(`session.create`). 같은 `idempotency_key`로 다시 보내도 한 번만 만든다.
    pub fn session_create(&mut self, input: Value, idempotency_key: &str, timeout: Duration) -> Result<Value, SdkError> {
        self.request("session.create", input, Some(idempotency_key), timeout)
    }

    /// 저장된 세션을 다시 연다(`session.resume`).
    pub fn session_resume(&mut self, input: Value, idempotency_key: &str, timeout: Duration) -> Result<Value, SdkError> {
        self.request("session.resume", input, Some(idempotency_key), timeout)
    }

    /// 세션을 갈라 새 세션을 만든다(`session.fork`).
    pub fn session_fork(&mut self, input: Value, idempotency_key: &str, timeout: Duration) -> Result<Value, SdkError> {
        self.request("session.fork", input, Some(idempotency_key), timeout)
    }

    /// 세션을 닫는다(`session.close`).
    pub fn session_close(&mut self, input: Value, idempotency_key: &str, timeout: Duration) -> Result<Value, SdkError> {
        self.request("session.close", input, Some(idempotency_key), timeout)
    }

    /// 유휴 상태일 때만 세션을 닫는다(`session.close` with `ifIdle: true`, #7540).
    pub fn session_close_if_idle(&mut self, session_id: &str, idempotency_key: &str, timeout: Duration) -> Result<Value, SdkError> {
        self.request("session.close", json!({"sessionId": session_id, "ifIdle": true}), Some(idempotency_key), timeout)
    }

    /// 브로커 소유 세션의 사용자 프롬프트를 수정하거나 분기를 선택한다(`session.revise`, G11).
    pub fn session_revise(&mut self, input: Value, idempotency_key: Option<&str>, timeout: Duration) -> Result<Value, SdkError> {
        self.request("session.revise", input, idempotency_key, timeout)
    }

    /// 저장된 세션을 지운다(`session.delete`).
    pub fn session_delete(&mut self, input: Value, idempotency_key: &str, timeout: Duration) -> Result<Value, SdkError> {
        self.request("session.delete", input, Some(idempotency_key), timeout)
    }

    /// 앞서 보낸 생명주기 요청의 결과를 다시 실행하지 않고 읽는다(`session.lookup`). `operation`은 `session.create` 등, `target`은 그 요청의 입력이다.
    pub fn session_lookup(&mut self, operation: &str, target: Value, idempotency_key: &str, timeout: Duration) -> Result<Value, SdkError> {
        self.request("session.lookup", json!({"operation": operation, "target": target}), Some(idempotency_key), timeout)
    }

    pub fn close(mut self) {
        let _ = self.ws.close(None);
        let _ = self.ws.flush();
    }
}

/// 원본 `sessionListPageFromResponse`: `sessions` 배열이 있어야 하고, `continuationCursor`는 있으면 비지 않은 문자열이어야 한다.
fn page_of(raw: Value) -> Result<SessionPage, SdkError> {
    let malformed = || SdkError::Protocol("session.list가 깨진 쪽을 돌려줬습니다".into());
    let Some(sessions) = raw.get("sessions").and_then(Value::as_array).cloned() else { return Err(malformed()) };
    let continuation_cursor = match raw.get("continuationCursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(c)) if !c.is_empty() => Some(c.clone()),
        Some(_) => return Err(malformed()),
    };
    Ok(SessionPage { sessions, continuation_cursor, raw })
}

/// 브로커를 띄우는 명령. 원본은 자기 실행 파일을 `sdk broker-internal --agent-dir <dir>`로 다시 부른다(원본 `sdk/broker/runtime.ts`, `ensure.ts:1602-1607`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerLauncher {
    pub file: PathBuf,
    /// `--agent-dir <dir>` 앞에 붙는 인자.
    pub args: Vec<OsString>,
}

impl BrokerLauncher {
    /// 원본 `gjc` 실행 파일로 띄운다(`<gjc> sdk broker-internal --agent-dir <dir>`).
    pub fn gjc(executable: impl Into<PathBuf>) -> BrokerLauncher {
        BrokerLauncher { file: executable.into(), args: vec!["sdk".into(), "broker-internal".into()] }
    }
}

/// [`ensure_broker`] 설정.
#[derive(Debug, Clone)]
pub struct EnsureOptions {
    pub agent_dir: PathBuf,
    /// 없으면 띄우지 않고 붙기만 한다.
    pub launcher: Option<BrokerLauncher>,
    /// 있으면 발견 파일의 `packageGeneration`이 같을 때만 쓴다.
    pub expected_generation: Option<String>,
    /// 발견 파일의 최대 나이.
    pub heartbeat_ttl: Duration,
    /// 띄운 뒤 발견 파일을 기다리는 시간.
    pub publication_timeout: Duration,
}

impl EnsureOptions {
    pub fn new(agent_dir: impl Into<PathBuf>) -> EnsureOptions {
        EnsureOptions { agent_dir: agent_dir.into(), launcher: None, expected_generation: None, heartbeat_ttl: HEARTBEAT_TTL, publication_timeout: PUBLICATION_TIMEOUT }
    }

    pub fn launcher(mut self, launcher: BrokerLauncher) -> EnsureOptions {
        self.launcher = Some(launcher);
        self
    }

    pub fn expected_generation(mut self, generation: impl Into<String>) -> EnsureOptions {
        self.expected_generation = Some(generation.into());
        self
    }
}

fn unavailable(message: String) -> SdkError {
    SdkError::Rejected { code: "broker_unavailable".into(), message }
}

/// 붙기만 하는 모드인가(`GJC_SDK_BROKER_AUTOSTART=0`).
pub fn attach_only() -> bool {
    attach_only_from(std::env::var(AUTOSTART_ENV).ok().as_deref())
}

fn attach_only_from(value: Option<&str>) -> bool {
    value == Some("0")
}

/// 원본 `isBrokerReusable`: 세대가 맞고(기대값이 있을 때), 브로커가 쓰는 실행 파일이 사라졌다고 입증되지 않았다.
fn reusable(discovery: &BrokerDiscovery, options: &EnsureOptions) -> bool {
    if options.expected_generation.as_deref().is_some_and(|g| g != discovery.package_generation) {
        return false;
    }
    // 실행 파일이 있는지 알 수 없을 때(권한 등)는 쓸 수 있는 것으로 둔다. 없다고 입증될 때만 못 쓴다.
    discovery.runtime.as_deref().is_none_or(|runtime| !matches!(std::fs::metadata(runtime), Err(e) if e.kind() == std::io::ErrorKind::NotFound))
}

fn live_discovery(options: &EnsureOptions) -> Result<Option<BrokerDiscovery>, SdkError> {
    Ok(read_broker_discovery(&options.agent_dir, options.heartbeat_ttl)?.filter(|d| reusable(d, options)))
}

/// 세션 환경 표지: 브로커는 그것을 띄운 세션보다 오래 살므로 그 세션의 신원이 브로커 환경으로 새면 안 된다(원본 `brokerSpawnEnvironment`).
const SESSION_ENV_NAMES: [&str; 14] = [
    "GJC_SESSION_FILE",
    "GJC_SESSION_ID",
    "GJC_SESSION_CWD",
    "GJC_SESSION_PROMPT_ACCEPTED_JSON",
    "GJC_SESSION_WORKTREE_BASELINE_DIRTY",
    "GJC_TMUX_ACTIVE_SESSION",
    "GJC_TMUX_LAUNCHED",
    "TMUX",
    "TMUX_PANE",
    "GJC_LIFECYCLE_REQUEST_ID",
    "GJC_SDK_LIFECYCLE_REQUEST",
    "GJC_STATE_ROOT",
    "GJC_MASTER_CAPABILITY",
    "GJC_MASTER_OWNER_SESSION_ID",
];
const SESSION_ENV_KEPT: [&str; 3] = ["GJC_SESSION_CONTEXT_BUDGET_BYTES", "GJC_SESSION_MEMORY_GC_STRATEGY", "GJC_SESSION_MEMORY_SECONDARY_ARTIFACT_MODE"];
const SESSION_ENV_PREFIXES: [&str; 5] = ["GJC_SESSION_", "GJC_COORDINATOR_SESSION_", "GJC_COORDINATOR_SIDECAR_", "GJC_TMUX_OWNER_", "GJC_MANAGED_OWNER_"];

type LaunchEnvEntries = Vec<(String, String)>;

/// 브로커를 띄울 때 기본 환경 변수를 지정한다(원본 `setBrokerLaunchEnvironment` #8161).
/// `None`을 넘기면 호출 프로세스의 환경을 그대로 시작점으로 쓴다. 세션·런타임 정화 규칙은 그대로 적용된다.
fn launch_environment_slot() -> &'static Mutex<Option<LaunchEnvEntries>> {
    static SLOT: OnceLock<Mutex<Option<LaunchEnvEntries>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

pub fn set_broker_launch_environment(environment: Option<Vec<(String, String)>>) {
    if let Ok(mut guard) = launch_environment_slot().lock() {
        *guard = environment;
    }
}

pub fn broker_launch_environment() -> Option<Vec<(String, String)>> {
    launch_environment_slot().lock().ok().and_then(|g| g.clone())
}

/// 브로커에 넘기지 않을 환경 변수 이름인가(대소문자 무관, `BUN_OPTIONS`·`PI_COMPILED`·`GJC_COMPILED` 포함).
pub fn scrubbed_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    if matches!(upper.as_str(), "BUN_OPTIONS" | "PI_COMPILED" | "GJC_COMPILED") {
        return true;
    }
    if SESSION_ENV_KEPT.contains(&upper.as_str()) {
        return false;
    }
    SESSION_ENV_NAMES.contains(&upper.as_str()) || SESSION_ENV_PREFIXES.iter().any(|p| upper.starts_with(p))
}

/// 환경 목록에서 브로커에 넘기지 않을 키를 대소문자 무관하게 제거한다.
pub fn scrub_broker_environment(env: Vec<(String, String)>) -> Vec<(String, String)> {
    env.into_iter().filter(|(k, _)| !scrubbed_env_name(k)).collect()
}

/// 브로커를 떼어 띄운다. `extra_env`는 재시작 승계자의 일회용 자격처럼 자식에게만 얹는 환경 변수.
pub fn spawn_broker(launcher: &BrokerLauncher, agent_dir: &Path, extra_env: &[(&str, &str)]) -> Result<std::process::Child, SdkError> {
    use std::os::unix::process::CommandExt;
    let mut command = Command::new(&launcher.file);
    command.args(&launcher.args).arg("--agent-dir").arg(agent_dir);
    if let Some(custom) = broker_launch_environment() {
        command.env_clear();
        for (name, value) in scrub_broker_environment(custom) {
            command.env(name, value);
        }
    } else {
        for (name, _) in std::env::vars_os().filter_map(|(k, v)| k.to_str().map(|k| (k.to_string(), v))) {
            if scrubbed_env_name(&name) {
                command.env_remove(&name);
            }
        }
    }
    for (name, value) in extra_env {
        command.env(name, value);
    }
    // 부른 쪽이 끝나도 남도록 새 프로세스 그룹으로 떼어 낸다.
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0);
    command.spawn().map_err(|e| SdkError::Connect(format!("브로커를 띄우지 못했습니다({}): {e}", launcher.file.display())))
}

/// 브로커를 보장한다: 유효한 발견 파일이 있으면 그것을 돌려주고, 없으면 `launcher`로 띄워 발견 파일이 생길 때까지 기다린다.
/// `GJC_SDK_BROKER_AUTOSTART=0`이거나 `launcher`가 없으면 띄우지 않고 `broker_unavailable`로 거절한다(원본 `attachExistingBroker`).
pub fn ensure_broker(options: &EnsureOptions) -> Result<BrokerDiscovery, SdkError> {
    if let Some(found) = live_discovery(options)? {
        return Ok(found);
    }
    let launcher = match (&options.launcher, attach_only()) {
        (Some(launcher), false) => launcher,
        (_, true) => return Err(unavailable(format!("SDK broker is not running and {AUTOSTART_ENV}=0 forbids starting one."))),
        (None, false) => return Err(unavailable("SDK broker is not running and no launcher was given.".into())),
    };
    let mut child = spawn_broker(launcher, &options.agent_dir, &[])?;
    let deadline = Instant::now() + options.publication_timeout;
    loop {
        if let Some(found) = live_discovery(options)? {
            // 띄운 자식이 나중에 끝나도 좀비로 남지 않게 거둔다. 브로커는 떼어 낸 프로세스라 여기서 기다리는 것은 시동 쪽 자식뿐이다.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            return Ok(found);
        }
        // 발견 파일이 없는데 자식이 먼저 끝났다. 다른 브로커가 잠금을 쥐고 있어서일 수 있으니 한 번 더 본다.
        if let Ok(Some(status)) = child.try_wait() {
            std::thread::sleep(POLL);
            if let Some(found) = live_discovery(options)? {
                return Ok(found);
            }
            return Err(unavailable(format!("SDK broker exited before publishing discovery ({status}).")));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(unavailable(format!("SDK broker did not publish discovery within {}ms.", options.publication_timeout.as_millis())));
        }
        std::thread::sleep(POLL);
    }
}

/// 브로커를 보장하고 새 연결을 맺는다(원본 `AgentDirSessionLifecycleClient.global`의 앞부분).
pub fn connect_broker(options: &EnsureOptions, timeout: Duration) -> Result<BrokerClient, SdkError> {
    let discovery = ensure_broker(options)?;
    BrokerClient::connect(&discovery, timeout)
}

/// 브로커로 세션 호스트를 찾아 붙는다: 브로커 보장 → `session.get_endpoint` → 호스트에 직접 연결. 세션이 인덱스에 없거나 살아 있지 않으면
/// `resource_gone`으로 거절된다.
pub fn connect_session(options: &EnsureOptions, session_id: &str, capabilities: &[&str], timeout: Duration) -> Result<Client, SdkError> {
    let mut broker = connect_broker(options, timeout)?;
    let endpoint = broker.get_endpoint(session_id, &EndpointAuthority::default(), timeout);
    broker.close();
    Client::connect(&endpoint?, capabilities, timeout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Respond, scripted_broker};
    use std::collections::VecDeque;
    use std::net::TcpListener;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("gjc-broker-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// 이 프로세스를 브로커로 꾸민 발견 파일 내용.
    fn record() -> Value {
        let pid = std::process::id();
        json!({"version":1,"protocolVersion":3,"packageGeneration":"0.20.0","runtime":"/bin/sh","ownerId":"o","pid":pid,"incarnation":process_incarnation(pid).unwrap(),
               "host":"127.0.0.1","port":4242,"url":"ws://127.0.0.1:4242","token":"tok","startedAt":1,"heartbeatAt":now_ms(),"rootDigest":"d"})
    }

    fn write_record(dir: &Path, value: &Value) {
        std::fs::create_dir_all(dir.join("sdk")).unwrap();
        std::fs::write(broker_discovery_path(dir), format!("{value}\n")).unwrap();
    }

    fn patched(patch: Value) -> Value {
        let mut value = record();
        for (k, v) in patch.as_object().unwrap() {
            if v.is_null() {
                value.as_object_mut().unwrap().remove(k);
            } else {
                value[k] = v.clone();
            }
        }
        value
    }

    #[test]
    fn 프로세스_식별자는_이름에_괄호가_있어도_시작_시각을_읽는다() {
        let stat = "1234 (a (b) c) S 1 1234 1234 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 987654 1000 100 18446744073709551615 0 0 0";
        assert_eq!(parse_incarnation(stat).as_deref(), Some("linux:987654"));
        assert_eq!(parse_incarnation("1234 (x) S 1 2"), None, "칸이 모자라면 읽지 않는다");
        assert_eq!(parse_incarnation("괄호 없음"), None);
        let me = process_incarnation(std::process::id()).unwrap();
        assert!(me.starts_with("linux:"), "{me}");
        assert_eq!(process_incarnation(std::process::id()).as_deref(), Some(me.as_str()), "같은 프로세스는 늘 같다");
        assert_eq!(process_incarnation(u32::MAX), None, "없는 프로세스");
    }

    #[test]
    fn 유효한_발견_파일을_읽는다() {
        let d = tmp("disc-ok");
        write_record(&d, &record());
        let found = read_broker_discovery(&d, HEARTBEAT_TTL).unwrap().expect("유효해야 한다");
        assert_eq!((found.port, found.url.as_str(), found.token.as_str(), found.pid), (4242, "ws://127.0.0.1:4242", "tok", std::process::id()));
        assert_eq!((found.package_generation.as_str(), found.runtime.as_deref()), ("0.20.0", Some("/bin/sh")));
        // 끝 슬래시, runtime·rootDigest 없음도 유효하다.
        write_record(&d, &patched(json!({"url":"ws://127.0.0.1:4242/","runtime":null,"rootDigest":null,"restartRequestId":"req_1-A"})));
        let again = read_broker_discovery(&d, HEARTBEAT_TTL).unwrap().expect("유효해야 한다");
        assert_eq!((again.runtime, again.restart_request_id.as_deref()), (None, Some("req_1-A")));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn 계약에_맞지_않는_발견_파일은_없는_것으로_본다() {
        let d = tmp("disc-bad");
        assert_eq!(read_broker_discovery(&d, HEARTBEAT_TTL).unwrap(), None, "파일 없음");
        let cases = [
            (json!({"protocolVersion":2}), "프로토콜"),
            (json!({"host":"0.0.0.0"}), "호스트"),
            (json!({"url":"ws://127.0.0.1:4243"}), "주소와 포트 불일치"),
            (json!({"url":"ws://10.0.0.1:4242"}), "비루프백"),
            (json!({"url":"ws://127.0.0.1:04242","port":4242}), "앞자리 0"),
            (json!({"token":""}), "빈 토큰"),
            (json!({"pid":0}), "pid 0"),
            (json!({"pid":4_000_000_000u64}), "없는 pid"),
            (json!({"incarnation":"linux:1"}), "incarnation 불일치"),
            (json!({"incarnation":""}), "빈 incarnation"),
            (json!({"runtime":""}), "빈 runtime"),
            (json!({"runtime":7}), "runtime 형식"),
            (json!({"restartRequestId":"안 돼"}), "restartRequestId 형식"),
            (json!({"heartbeatAt":now_ms() - 60_000}), "오래된 heartbeat"),
            (json!({"heartbeatAt":"x"}), "heartbeat 형식"),
        ];
        for (patch, why) in cases {
            write_record(&d, &patched(patch));
            assert_eq!(read_broker_discovery(&d, HEARTBEAT_TTL).unwrap(), None, "{why}는 없는 것으로 봐야 한다");
        }
        std::fs::write(broker_discovery_path(&d), "{깨짐").unwrap();
        assert_eq!(read_broker_discovery(&d, HEARTBEAT_TTL).unwrap(), None, "깨진 JSON");
        write_record(&d, &record());
        assert!(read_broker_discovery(&d, Duration::from_secs(3600)).unwrap().is_some(), "ttl을 늘리면 오래된 것도 유효");
        write_record(&d, &patched(json!({"version":2})));
        assert!(matches!(read_broker_discovery(&d, HEARTBEAT_TTL), Err(SdkError::Endpoint(_))), "미래 버전은 오류");
        let _ = std::fs::remove_dir_all(&d);
    }

    fn reply_ok(frame: &Value, result: Value) -> Value {
        json!({"type":"broker_response","id":frame["id"],"ok":true,"result":result})
    }

    fn reply_err(frame: &Value, code: &str, message: &str) -> Value {
        json!({"type":"broker_response","id":frame["id"],"ok":false,"error":{"code":code,"message":message}})
    }

    #[test]
    fn 브로커에_붙어_요청을_보내고_hello는_보내지_않는다() {
        let (url, token, broker) = scripted_broker("bt", Box::new(|f| Some(vec![reply_ok(f, json!({"echo": f["operation"]}))])));
        let mut c = BrokerClient::connect_url(&url, token, Duration::from_secs(5)).unwrap();
        let result = c.request("broker.status", json!({"a":1}), Some("key-1"), Duration::from_secs(5)).unwrap();
        assert_eq!(result, json!({"echo":"broker.status"}));
        c.close();
        let got = broker.join().unwrap();
        assert_eq!(got.len(), 1, "첫 프레임부터 broker_request여야 한다(브로커는 hello를 모른다): {got:?}");
        assert_eq!((got[0]["type"].as_str(), got[0]["operation"].as_str(), got[0]["idempotencyKey"].as_str()), (Some("broker_request"), Some("broker.status"), Some("key-1")));
        assert_eq!(got[0]["input"], json!({"a":1}));
        assert!(got[0]["id"].as_str().is_some_and(|id| !id.is_empty()));
    }

    #[test]
    fn broker_hello가_아니거나_버전이_다르면_붙지_않는다() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hellos = [json!({"type":"hello","protocolVersion":3}), json!({"type":"broker_hello","protocolVersion":4})];
        let server = std::thread::spawn(move || {
            for hello in hellos {
                let (stream, _) = listener.accept().unwrap();
                let mut ws = tungstenite::accept(stream).unwrap();
                ws.send(Message::text(hello.to_string())).unwrap();
                let _ = ws.read();
            }
        });
        for _ in 0..2 {
            assert!(matches!(BrokerClient::connect_url(&format!("ws://127.0.0.1:{port}"), "t", Duration::from_secs(5)), Err(SdkError::Protocol(_))));
        }
        server.join().unwrap();
    }

    #[test]
    fn 브로커의_거절은_코드와_문구로_돌려주고_연결은_계속_쓴다() {
        let mut first = true;
        let (url, token, _broker) = scripted_broker("bt", Box::new(move |f| {
            let reply = if std::mem::take(&mut first) { reply_err(f, "unknown_operation", "unknown broker operation") } else { reply_ok(f, json!({})) };
            Some(vec![reply])
        }));
        let mut c = BrokerClient::connect_url(&url, token, Duration::from_secs(5)).unwrap();
        let err = c.request("no.such", json!({}), None, Duration::from_secs(5)).unwrap_err();
        assert!(matches!(&err, SdkError::Rejected { code, message } if code == "unknown_operation" && message == "unknown broker operation"), "{err:?}");
        assert!(c.request("broker.status", json!({}), None, Duration::from_secs(5)).is_ok(), "거절 뒤에도 같은 연결로 요청할 수 있다");
    }

    #[test]
    fn id_없는_오류는_진행_중_요청의_답으로_보고_남의_id는_넘긴다() {
        let (url, token, _broker) = scripted_broker("bt", Box::new(|f| {
            Some(match f["operation"].as_str() {
                Some("a") => vec![json!({"type":"broker_response","id":"someone-else","ok":true,"result":1}), reply_ok(f, json!("a-result"))],
                _ => vec![json!({"type":"broker_response","ok":false,"error":{"code":"unavailable","message":"broker is shutting down"}})],
            })
        }));
        let mut c = BrokerClient::connect_url(&url, token, Duration::from_secs(5)).unwrap();
        assert_eq!(c.request("a", json!({}), None, Duration::from_secs(5)).unwrap(), json!("a-result"));
        let err = c.request("b", json!({}), None, Duration::from_secs(5)).unwrap_err();
        assert_eq!(err.code(), Some("unavailable"), "종료 중인 브로커의 id 없는 오류: {err:?}");
    }

    #[test]
    fn 응답_없이_끊기면_불확실이고_답이_늦으면_시간_초과다() {
        let (url, token, _broker) = scripted_broker("bt", Box::new(|_| None));
        let mut c = BrokerClient::connect_url(&url, token, Duration::from_secs(5)).unwrap();
        assert!(matches!(c.request("session.create", json!({}), Some("k"), Duration::from_secs(5)), Err(SdkError::Uncertain(_))));
        let (url, token, _broker) = scripted_broker("bt", Box::new(|_| Some(vec![])));
        let mut c = BrokerClient::connect_url(&url, token, Duration::from_secs(5)).unwrap();
        assert!(matches!(c.request("broker.status", json!({}), None, Duration::from_millis(200)), Err(SdkError::Timeout)));
    }

    #[test]
    fn 프레임이_4mib를_넘으면_보내지_않고_payload_too_large로_거절한다() {
        let (url, token, broker) = scripted_broker("bt", Box::new(|f| Some(vec![reply_ok(f, json!({}))])));
        let mut c = BrokerClient::connect_url(&url, token, Duration::from_secs(5)).unwrap();
        let err = c.request("session.list", json!({"pad": "x".repeat(MAX_FRAME_BYTES)}), None, Duration::from_secs(5)).unwrap_err();
        assert_eq!(err.code(), Some("payload_too_large"));
        assert!(c.request("broker.status", json!({}), None, Duration::from_secs(5)).is_ok(), "연결이 살아 있어야 한다");
        c.close();
        assert_eq!(broker.join().unwrap().len(), 1, "큰 프레임은 나가지 않았다");
    }

    fn page(sessions: Value, next: Option<&str>) -> Value {
        match next {
            Some(c) => json!({"sessions": sessions, "continuationCursor": c}),
            None => json!({"sessions": sessions}),
        }
    }

    #[test]
    fn session_list는_커서를_따라_끝까지_읽는다() {
        let mut pages: VecDeque<Value> = VecDeque::from([page(json!([{"sessionId":"a"},{"sessionId":"b"}]), Some("c1")), page(json!([{"sessionId":"c"}]), Some("c2")), page(json!([]), None)]);
        let (url, token, broker) = scripted_broker("bt", Box::new(move |f| Some(vec![reply_ok(f, pages.pop_front().unwrap())])));
        let mut c = BrokerClient::connect_url(&url, token, Duration::from_secs(5)).unwrap();
        let all = c.session_list_all(json!({"cwd":"/w","limit":2}), Duration::from_secs(5)).unwrap();
        assert_eq!(all.iter().map(|s| s["sessionId"].as_str().unwrap()).collect::<Vec<_>>(), ["a", "b", "c"]);
        c.close();
        let got = broker.join().unwrap();
        assert_eq!(got.iter().map(|g| g["input"]["cursor"].as_str()).collect::<Vec<_>>(), [None, Some("c1"), Some("c2")]);
        assert!(got.iter().all(|g| g["input"]["cwd"] == "/w" && g["input"]["limit"] == 2), "나머지 입력은 쪽마다 그대로");
    }

    #[test]
    fn session_list는_되풀이되는_커서와_깨진_쪽을_거부한다() {
        let (url, token, _b) = scripted_broker("bt", Box::new(|f| Some(vec![reply_ok(f, page(json!([]), Some("same")))])));
        let mut c = BrokerClient::connect_url(&url, token, Duration::from_secs(5)).unwrap();
        let err = c.session_list_all(json!({}), Duration::from_secs(5)).unwrap_err();
        assert!(matches!(&err, SdkError::Protocol(m) if m.contains("되풀이")), "{err:?}");
        let (url, token, _b) = scripted_broker("bt", Box::new(|f| Some(vec![reply_ok(f, page(json!([]), Some("first")))])));
        let mut c = BrokerClient::connect_url(&url, token, Duration::from_secs(5)).unwrap();
        assert!(matches!(c.session_list_all(json!({"cursor":"first"}), Duration::from_secs(5)), Err(SdkError::Protocol(_))), "처음 준 커서가 다시 오는 것도 되풀이");
        for bad in [json!({"nope":[]}), json!({"sessions":{}}), json!({"sessions":[],"continuationCursor":""}), json!({"sessions":[],"continuationCursor":7})] {
            let (url, token, _b) = scripted_broker("bt", Box::new(move |f| Some(vec![reply_ok(f, bad.clone())])));
            let mut c = BrokerClient::connect_url(&url, token, Duration::from_secs(5)).unwrap();
            assert!(matches!(c.session_list(json!({}), Duration::from_secs(5)), Err(SdkError::Protocol(_))), "깨진 쪽");
        }
    }

    #[test]
    fn get_endpoint는_신원을_실어_보내고_다른_세션의_답은_거부한다() {
        let endpoint = |id: &str| json!({"version":1,"sessionId":id,"pid":7,"host":"127.0.0.1","port":9,"url":"ws://127.0.0.1:9","token":"t","stale":false});
        let (url, token, broker) = scripted_broker("bt", Box::new(move |f| {
            let asked = f["input"]["sessionId"].as_str().unwrap_or_default().to_string();
            Some(vec![match asked.as_str() {
                "mixed" => reply_ok(f, endpoint("other")),
                "stale" => reply_err(f, "endpoint_stale", "session endpoint is stale"),
                id => reply_ok(f, endpoint(id)),
            }])
        }));
        let mut c = BrokerClient::connect_url(&url, token, Duration::from_secs(5)).unwrap();
        let authority = EndpointAuthority::from_row(&json!({"endpointGeneration": 5, "endpointIncarnation": "ab".repeat(32)}));
        assert_eq!(authority, EndpointAuthority { generation: Some(5), incarnation: Some("ab".repeat(32)) });
        let ep = c.get_endpoint("s1", &authority, Duration::from_secs(5)).unwrap();
        assert_eq!((ep.session_id.as_str(), ep.url.as_str()), ("s1", "ws://127.0.0.1:9"));
        assert!(matches!(c.get_endpoint("mixed", &EndpointAuthority::default(), Duration::from_secs(5)), Err(SdkError::Protocol(_))));
        assert_eq!(c.get_endpoint("stale", &EndpointAuthority::default(), Duration::from_secs(5)).unwrap_err().code(), Some("endpoint_stale"));
        c.close();
        let got = broker.join().unwrap();
        assert_eq!(got[0]["operation"], "session.get_endpoint");
        assert_eq!((got[0]["input"]["endpointGeneration"].as_u64(), got[0]["input"]["endpointIncarnation"].as_str()), (Some(5), Some("ab".repeat(32).as_str())));
        assert_eq!(got[1]["input"], json!({"sessionId":"mixed"}), "신원이 없으면 칸을 보내지 않는다");
    }

    #[test]
    fn 생명주기_요청은_연산_이름과_멱등_키를_실어_보낸다() {
        let responder: Respond = Box::new(|f| Some(vec![reply_ok(f, json!({"sessionId":"s"}))]));
        let (url, token, broker) = scripted_broker("bt", responder);
        let mut c = BrokerClient::connect_url(&url, token, Duration::from_secs(5)).unwrap();
        let t = Duration::from_secs(5);
        c.session_create(json!({"cwd":"/w"}), "k1", t).unwrap();
        c.session_resume(json!({"sessionId":"s"}), "k2", t).unwrap();
        c.session_fork(json!({"sourceSessionId":"s"}), "k3", t).unwrap();
        c.session_close(json!({"sessionId":"s"}), "k4", t).unwrap();
        c.session_delete(json!({"sessionId":"s"}), "k5", t).unwrap();
        c.session_lookup("session.create", json!({"cwd":"/w"}), "k1", t).unwrap();
        c.shutdown(t).unwrap();
        c.close();
        let got = broker.join().unwrap();
        let sent: Vec<(&str, Option<&str>)> = got.iter().map(|g| (g["operation"].as_str().unwrap(), g["idempotencyKey"].as_str())).collect();
        assert_eq!(sent, [("session.create", Some("k1")), ("session.resume", Some("k2")), ("session.fork", Some("k3")), ("session.close", Some("k4")), ("session.delete", Some("k5")), ("session.lookup", Some("k1")), ("broker.shutdown", None)]);
        assert_eq!(got[5]["input"], json!({"operation":"session.create","target":{"cwd":"/w"}}));
    }

    #[test]
    fn 붙기만_모드는_값이_0일_때만이다() {
        assert!(attach_only_from(Some("0")));
        assert!(!attach_only_from(Some("1")) && !attach_only_from(Some("")) && !attach_only_from(None));
    }

    #[test]
    fn 브로커에_넘기지_않을_환경_변수를_고른다() {
        for name in ["GJC_SESSION_ID", "gjc_session_file", "GJC_SESSION_ANYTHING", "TMUX", "TMUX_PANE", "GJC_STATE_ROOT", "GJC_MASTER_CAPABILITY", "GJC_COORDINATOR_SIDECAR_X", "GJC_TMUX_OWNER_1", "GJC_MANAGED_OWNER_ID", "BUN_OPTIONS"] {
            assert!(scrubbed_env_name(name), "{name}은 지워야 한다");
        }
        for name in ["GJC_SESSION_CONTEXT_BUDGET_BYTES", "GJC_SESSION_MEMORY_GC_STRATEGY", "GJC_TMUX_SESSION", "GJC_TMUX_COMMAND", "HOME", "PATH", "GJC_CODING_AGENT_DIR"] {
            assert!(!scrubbed_env_name(name), "{name}은 남겨야 한다");
        }
    }

    /// 발견 파일을 쓰고 잠시 사는 셸 스크립트 런처(`sh -c <script> sh --agent-dir <dir>`). 셸의 pid가 브로커 pid다.
    fn shell_launcher(body: &str) -> BrokerLauncher {
        BrokerLauncher { file: "/bin/sh".into(), args: vec!["-c".into(), body.into(), "sh".into()] }
    }

    const PUBLISH: &str = r#"d="$2"; mkdir -p "$d/sdk"; stat=$(cat /proc/$$/stat); rest=${stat##*) }; start=$(echo "$rest" | awk '{print $20}');
        printf '{"version":1,"protocolVersion":3,"packageGeneration":"G1","ownerId":"o","pid":%s,"incarnation":"linux:%s","host":"127.0.0.1","port":4242,"url":"ws://127.0.0.1:4242","token":"tok","startedAt":1,"heartbeatAt":%s}
' "$$" "$start" "$(date +%s%3N)" > "$d/sdk/broker.json"; sleep 3"#;

    #[test]
    fn 브로커가_없으면_런처로_띄우고_발견_파일을_기다린다() {
        let d = tmp("ensure-launch");
        let options = EnsureOptions::new(&d);
        let none = ensure_broker(&options).unwrap_err();
        assert_eq!(none.code(), Some("broker_unavailable"), "런처가 없으면 띄우지 않는다: {none:?}");
        let found = ensure_broker(&EnsureOptions::new(&d).launcher(shell_launcher(PUBLISH))).unwrap();
        assert_eq!((found.port, found.token.as_str(), found.package_generation.as_str()), (4242, "tok", "G1"));
        let again = ensure_broker(&EnsureOptions::new(&d)).unwrap();
        assert_eq!(again.pid, found.pid, "이미 떠 있으면 런처 없이도 같은 브로커");
        let mismatch = ensure_broker(&EnsureOptions::new(&d).expected_generation("G2")).unwrap_err();
        assert_eq!(mismatch.code(), Some("broker_unavailable"), "세대가 다르면 쓰지 않는다: {mismatch:?}");
        assert!(ensure_broker(&EnsureOptions::new(&d).expected_generation("G1")).is_ok(), "세대가 같으면 쓴다");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn 발견_파일_없이_끝나거나_기한을_넘기면_broker_unavailable이다() {
        let d = tmp("ensure-fail");
        let exits = ensure_broker(&EnsureOptions::new(&d).launcher(shell_launcher("exit 3"))).unwrap_err();
        assert!(exits.code() == Some("broker_unavailable") && exits.to_string().contains("exited"), "{exits:?}");
        let mut slow = EnsureOptions::new(&d).launcher(shell_launcher("sleep 30"));
        slow.publication_timeout = Duration::from_millis(300);
        let started = Instant::now();
        let timeout = ensure_broker(&slow).unwrap_err();
        assert!(timeout.code() == Some("broker_unavailable") && timeout.to_string().contains("did not publish"), "{timeout:?}");
        assert!(started.elapsed() < Duration::from_secs(5), "기한을 지켜야 한다");
        let missing = ensure_broker(&EnsureOptions::new(&d).launcher(BrokerLauncher { file: "/nonexistent/gjc".into(), args: vec![] })).unwrap_err();
        assert!(matches!(missing, SdkError::Connect(_)), "{missing:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn 쓰던_실행_파일이_사라진_브로커는_다시_쓰지_않는다() {
        let d = tmp("ensure-runtime");
        write_record(&d, &patched(json!({"runtime":"/nonexistent/gjc-runtime"})));
        let err = ensure_broker(&EnsureOptions::new(&d)).unwrap_err();
        assert_eq!(err.code(), Some("broker_unavailable"), "runtime이 없다고 입증되면 못 쓴다: {err:?}");
        write_record(&d, &record());
        assert!(ensure_broker(&EnsureOptions::new(&d)).is_ok(), "runtime이 있으면 쓴다");
        write_record(&d, &patched(json!({"runtime":null})));
        assert!(ensure_broker(&EnsureOptions::new(&d)).is_ok(), "runtime 기록이 없으면 쓴다");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn owner_session_close_flag_env_scrubbing_and_session_revise_work() {
        let d = tmp("owner-close");
        write_record(&d, &patched(json!({"ownerSessionClose": 1})));
        let found = read_broker_discovery(&d, HEARTBEAT_TTL).unwrap().unwrap();
        assert!(broker_supports_owner_session_close(&found));
        write_record(&d, &patched(json!({"ownerSessionClose": 2})));
        let found2 = read_broker_discovery(&d, HEARTBEAT_TTL).unwrap().unwrap();
        assert!(!broker_supports_owner_session_close(&found2));
        let _ = std::fs::remove_dir_all(&d);

        for name in ["bun_options", "BUN_OPTIONS", "pi_compiled", "PI_COMPILED", "gjc_compiled", "GJC_COMPILED"] {
            assert!(scrubbed_env_name(name), "{name} must be scrubbed case-insensitively");
        }
        let scrubbed = scrub_broker_environment(vec![
            ("bun_options".into(), "--smol".into()),
            ("PATH".into(), "/usr/bin".into()),
            ("GJC_SESSION_ID".into(), "s1".into()),
        ]);
        assert_eq!(scrubbed, vec![("PATH".into(), "/usr/bin".into())]);

        let (url, token, broker) = scripted_broker("bt", Box::new(|f| Some(vec![reply_ok(f, json!({"ok": true}))])));
        let mut c = BrokerClient::connect_url(&url, token, Duration::from_secs(5)).unwrap();
        c.session_revise(json!({"sessionId": "s1", "entryId": "e1", "body": "hi"}), Some("rev-1"), Duration::from_secs(5)).unwrap();
        c.session_close_if_idle("s1", "close-1", Duration::from_secs(5)).unwrap();
        c.close();
        let got = broker.join().unwrap();
        assert_eq!(got[0]["operation"], "session.revise");
        assert_eq!(got[0]["idempotencyKey"], "rev-1");
        assert_eq!(got[1]["operation"], "session.close");
        assert_eq!(got[1]["input"], json!({"sessionId": "s1", "ifIdle": true}));
    }
}

//! gjc 세션 호스트에 붙는 외부 클라이언트(SDK 프로토콜 3).
//!
//! 원본을 고치지 않고 바깥에서 쓰는 면만 다룬다. 근거는 `appclone/recon/05-sdk-core.md`.
//! - 발견: `<cwd>/.gjc/state/sdk/<sessionId>.json` = `{version:1, sessionId, url, token, pid}` (디렉터리 0700, 파일 0600)
//! - 연결: `ws://127.0.0.1:<port>/?token=<token>` → 호스트 `hello{protocolVersion:3, connectionId, capabilities}`
//!   → 클라이언트 `hello{protocolVersion:3, capabilities}` (스트림 델타를 받으려면 `turn_stream`)
//! - 구독: `event_replay{id, sinceGeneration?, sinceSeq?}` → `event_replay_result`, 이후 `event` 프레임
//! - 명령: `control_request{id, operation, input, idempotencyKey?}` → `control_response`
//!
//! - 브로커: `<agentDir>/sdk/broker.json` → `ws://127.0.0.1:<port>/?token=<token>` → `broker_hello` → `broker_request`/`broker_response`
//!   ([`broker`] 모듈. 세션 찾기·열기와 endpoint 받기)
//! - 이미지 올리기: `turn.image.begin|append|finish|discard` ([`image`] 모듈)
//!
//! 미구현: 재접속과 재생 커서 영속은 [`follow`]가 맡고 이 모듈의 [`Client`]는 한 연결만 다룬다. 역방향 도구(`register_provider`),
//! 유닉스 소켓/stdio 릴레이(`gjc sdk serve`) 전송.

pub mod broker;
pub mod client_controls;
pub mod follow;
pub mod image;
pub mod protocol;
pub mod revision;
pub mod secure_local;
pub mod surrogates;

use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fmt;
use std::io::ErrorKind;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket};

/// 호스트가 쓰는 프로토콜 버전. 다르면 붙지 않는다.
pub const PROTOCOL_VERSION: u64 = 3;
/// 스트리밍 내용(`message_update` 등)을 받겠다는 능력.
pub const CAP_TURN_STREAM: &str = "turn_stream";
/// WebSocket 세션 호스트의 `ping`/`pong` 생존 확인 능력(원본 #8250).
pub const CAP_CLIENT_PING_PONG: &str = "client_ping_pong";
/// 원본 브로커가 endpoint 파일에 거는 크기 상한.
const MAX_ENDPOINT_FILE_BYTES: u64 = 4096;

#[derive(Debug)]
pub enum SdkError {
    /// endpoint 파일이 계약에 맞지 않는다.
    Endpoint(String),
    /// 연결·핸드셰이크 실패.
    Connect(String),
    /// 프로토콜 위반(버전 불일치, hello 누락 등).
    Protocol(String),
    /// 연결이 닫혔다.
    Closed,
    /// 정해진 시간 안에 오지 않았다.
    Timeout,
    /// 호스트나 브로커가 요청을 거절했다. `code`는 원본 오류 코드(`invalid_input`, `busy`, `resource_gone` …)다.
    Rejected { code: String, message: String },
    /// 요청을 보낸 뒤 응답 없이 연결이 끊겼다. 처리됐는지 알 수 없으니 순서가 있는 요청은 다시 보내지 말고 조회로 확인한다.
    Uncertain(String),
}

impl SdkError {
    /// 거절이면 원본 오류 코드.
    pub fn code(&self) -> Option<&str> {
        match self {
            SdkError::Rejected { code, .. } => Some(code),
            _ => None,
        }
    }
}

impl fmt::Display for SdkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SdkError::Endpoint(m) => write!(f, "endpoint 파일 오류: {m}"),
            SdkError::Connect(m) => write!(f, "연결 실패: {m}"),
            SdkError::Protocol(m) => write!(f, "프로토콜 오류: {m}"),
            SdkError::Closed => write!(f, "연결이 닫혔습니다"),
            SdkError::Timeout => write!(f, "시간 초과"),
            SdkError::Rejected { code, message } => write!(f, "거절됨 {code}: {message}"),
            SdkError::Uncertain(m) => write!(f, "처리 여부를 알 수 없음: {m}"),
        }
    }
}

impl std::error::Error for SdkError {}

/// 세션 endpoint 파일의 내용.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Endpoint {
    pub version: u64,
    pub session_id: String,
    pub url: String,
    pub token: String,
    pub pid: u32,
}

impl Endpoint {
    /// endpoint 파일 하나를 읽는다. 일반 파일이고, 4096바이트 이하이며, 파일 이름이 `sessionId`와 같고, `version`이 1 이하여야 한다.
    pub fn read(path: &Path) -> Result<Endpoint, SdkError> {
        let meta = std::fs::symlink_metadata(path).map_err(|e| SdkError::Endpoint(format!("{}: {e}", path.display())))?;
        if !meta.file_type().is_file() {
            return Err(SdkError::Endpoint(format!("{}: 일반 파일이 아닙니다", path.display())));
        }
        if meta.len() > MAX_ENDPOINT_FILE_BYTES {
            return Err(SdkError::Endpoint(format!("{}: {}바이트로 상한 {MAX_ENDPOINT_FILE_BYTES}을 넘습니다", path.display(), meta.len())));
        }
        let text = std::fs::read_to_string(path).map_err(|e| SdkError::Endpoint(format!("{}: {e}", path.display())))?;
        let ep: Endpoint = serde_json::from_str(&text).map_err(|e| SdkError::Endpoint(format!("{}: {e}", path.display())))?;
        let label = path.display().to_string();
        ep.validate(&label)?;
        if path.file_stem().and_then(|s| s.to_str()) != Some(ep.session_id.as_str()) {
            return Err(SdkError::Endpoint(format!("{label}: 파일 이름과 sessionId가 다릅니다")));
        }
        Ok(ep)
    }

    /// 브로커의 `session.get_endpoint` 결과(호스트가 쓴 endpoint 파일 내용)를 받아 같은 규칙으로 검사한다.
    pub fn from_value(value: &Value) -> Result<Endpoint, SdkError> {
        let ep: Endpoint = serde_json::from_value(value.clone()).map_err(|e| SdkError::Endpoint(format!("브로커가 준 endpoint: {e}")))?;
        ep.validate("브로커가 준 endpoint")?;
        Ok(ep)
    }

    fn validate(&self, label: &str) -> Result<(), SdkError> {
        if self.version > 1 {
            return Err(SdkError::Endpoint(format!("{label}: version {}은 지원하지 않습니다", self.version)));
        }
        if self.token.is_empty() {
            return Err(SdkError::Endpoint(format!("{label}: token이 비어 있습니다")));
        }
        if !self.url.starts_with("ws://127.0.0.1:") {
            return Err(SdkError::Endpoint(format!("{label}: 루프백 ws 주소가 아닙니다")));
        }
        Ok(())
    }

    /// 호스트 프로세스가 살아 있는지(`/proc/<pid>` 존재). pid 재사용은 구별하지 못한다.
    pub fn host_alive(&self) -> bool {
        Path::new("/proc").join(self.pid.to_string()).exists()
    }
}

/// `<cwd>/.gjc/state/sdk` 디렉터리.
pub fn endpoint_dir(cwd: &Path) -> PathBuf {
    cwd.join(".gjc").join("state").join("sdk")
}

/// 작업 폴더의 세션 endpoint를 모두 읽는다. 계약에 맞지 않는 파일은 오류 목록으로 따로 돌려준다.
pub fn discover(cwd: &Path) -> (Vec<Endpoint>, Vec<SdkError>) {
    let (mut found, mut bad) = (Vec::new(), Vec::new());
    let Ok(dir) = std::fs::read_dir(endpoint_dir(cwd)) else { return (found, bad) };
    for entry in dir.flatten() {
        let path = entry.path();
        // 숨김 파일은 호스트의 임시·격리 파일(`<id>.json.<uuid>.tmp`, `.gjc-delete-endpoint-*`, `.gjc-dead-endpoint-*`)이라 건너뛴다.
        let hidden = path.file_name().and_then(|n| n.to_str()).is_none_or(|n| n.starts_with('.'));
        if hidden || path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        match Endpoint::read(&path) {
            Ok(ep) => found.push(ep),
            Err(e) => bad.push(e),
        }
    }
    found.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    (found, bad)
}

/// 루프백 `ws://host:port` 주소에 토큰을 쿼리로 달아 웹소켓을 연다. 호스트와 브로커가 같은 방식이다.
pub(crate) fn open_ws(url: &str, token: &str, timeout: Duration) -> Result<WebSocket<TcpStream>, SdkError> {
    let rest = url.strip_prefix("ws://").ok_or_else(|| SdkError::Connect("ws 주소가 아닙니다".into()))?;
    let authority = rest.split('/').next().unwrap_or_default();
    let addr: std::net::SocketAddr = authority.parse().map_err(|e| SdkError::Connect(format!("{authority}: {e}")))?;
    let stream = TcpStream::connect_timeout(&addr, timeout).map_err(|e| SdkError::Connect(e.to_string()))?;
    stream.set_nodelay(true).map_err(|e| SdkError::Connect(e.to_string()))?;
    stream.set_read_timeout(Some(timeout)).map_err(|e| SdkError::Connect(e.to_string()))?;
    // 토큰은 base64url이나 16진수라 쿼리에 그대로 넣어도 된다.
    let url = format!("ws://{authority}/?token={token}");
    let (ws, _) = tungstenite::client(url.as_str(), stream).map_err(|e| SdkError::Connect(e.to_string()))?;
    Ok(ws)
}

/// 웹소켓에서 다음 텍스트 프레임을 읽는다. 시간이 다 되면 [`SdkError::Timeout`], 끊기면 [`SdkError::Closed`].
pub(crate) fn read_ws_text(ws: &mut WebSocket<TcpStream>, timeout: Duration) -> Result<String, SdkError> {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(SdkError::Timeout);
        }
        ws.get_ref().set_read_timeout(Some(left)).map_err(|e| SdkError::Connect(e.to_string()))?;
        match ws.read() {
            Ok(Message::Text(t)) => return Ok(t.as_str().to_string()),
            Ok(Message::Close(_)) => return Err(SdkError::Closed),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => return Err(SdkError::Timeout),
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => return Err(SdkError::Closed),
            // 호스트는 종료할 때 닫는 인사 없이 소켓을 끊는다(실측). 끊김으로 다룬다.
            Err(tungstenite::Error::Protocol(tungstenite::error::ProtocolError::ResetWithoutClosingHandshake)) => return Err(SdkError::Closed),
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), ErrorKind::ConnectionReset | ErrorKind::UnexpectedEof | ErrorKind::BrokenPipe) => return Err(SdkError::Closed),
            Err(e) => return Err(SdkError::Connect(e.to_string())),
        }
    }
}

/// 호스트가 연결 직후 보내는 인사.
#[derive(Debug, Clone)]
pub struct HostHello {
    pub connection_id: String,
    pub capabilities: Vec<String>,
}

/// 세션 호스트에 붙은 연결 하나. 블로킹 방식이며 스레드 하나가 소유한다.
pub struct Client {
    ws: WebSocket<TcpStream>,
    hello: HostHello,
    /// 응답을 기다리며 읽다가 먼저 온 다른 프레임(이벤트 등). [`Client::next_text`]가 소켓보다 먼저 돌려준다.
    stashed: VecDeque<String>,
}

/// 응답을 기다리는 동안 쌓아 둘 수 있는 다른 프레임 수. 넘으면 그 연결은 쓸 수 없다고 본다.
const MAX_STASHED_FRAMES: usize = 10_000;

impl Client {
    /// 연결하고 인사를 주고받는다. `capabilities`에 [`CAP_TURN_STREAM`]을 넣으면 스트림 델타를 받는다.
    pub fn connect(endpoint: &Endpoint, capabilities: &[&str], timeout: Duration) -> Result<Client, SdkError> {
        let ws = open_ws(&endpoint.url, &endpoint.token, timeout)?;
        let mut client = Client { ws, hello: HostHello { connection_id: String::new(), capabilities: Vec::new() }, stashed: VecDeque::new() };
        let first = client.next_frame(timeout)?;
        if first.get("type").and_then(Value::as_str) != Some("hello") {
            return Err(SdkError::Protocol("첫 프레임이 hello가 아닙니다".into()));
        }
        let version = first.get("protocolVersion").and_then(Value::as_u64);
        if version != Some(PROTOCOL_VERSION) {
            return Err(SdkError::Protocol(format!("호스트 protocolVersion {version:?}, 지원 {PROTOCOL_VERSION}")));
        }
        client.hello = HostHello {
            connection_id: first.get("connectionId").and_then(Value::as_str).unwrap_or_default().to_string(),
            capabilities: first.get("capabilities").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default(),
        };
        client.send(&json!({"type": "hello", "protocolVersion": PROTOCOL_VERSION, "capabilities": capabilities}))?;
        Ok(client)
    }

    pub fn host_hello(&self) -> &HostHello {
        &self.hello
    }

    /// 호스트가 `hello.capabilities`에 해당 능력을 광고했는지 확인한다.
    pub fn supports_capability(&self, capability: &str) -> bool {
        self.hello.capabilities.iter().any(|c| c == capability)
    }

    /// WebSocket 세션 호스트에 `ping` 프레임을 보내고 일치하는 `pong`을 기다린다(원본 #8250 `client_ping_pong`).
    /// 기다리는 동안 먼저 도착한 이벤트·응답 프레임은 버리지 않고 [`Client::next_frame`] 대기열에 쌓아 둔다.
    pub fn ping(&mut self, nonce: Option<&str>, timeout: Duration) -> Result<Option<String>, SdkError> {
        let mut frame = json!({"type": "ping"});
        if let (Some(obj), Some(n)) = (frame.as_object_mut(), nonce) {
            obj.insert("nonce".into(), json!(n));
        }
        self.send(&frame)?;
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(SdkError::Timeout);
            }
            let text = match self.read_text(left) {
                Ok(text) => text,
                Err(SdkError::Closed) => return Err(SdkError::Closed),
                Err(e) => return Err(e),
            };
            let parsed = parse_json_frame(&text)?;
            if parsed.get("type").and_then(Value::as_str) == Some("pong") {
                let got_nonce = parsed.get("nonce").and_then(Value::as_str).map(str::to_string);
                if nonce.is_none() || got_nonce.as_deref() == nonce {
                    return Ok(got_nonce);
                }
            }
            if self.stashed.len() >= MAX_STASHED_FRAMES {
                return Err(SdkError::Protocol(format!("pong을 기다리는 동안 다른 프레임이 {MAX_STASHED_FRAMES}개를 넘게 쌓였습니다")));
            }
            self.stashed.push_back(text);
        }
    }

    fn send(&mut self, frame: &Value) -> Result<(), SdkError> {
        self.ws.send(Message::text(frame.to_string())).map_err(|e| match e {
            tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed => SdkError::Closed,
            other => SdkError::Connect(other.to_string()),
        })
    }

    /// 프레임을 있는 그대로 보낸다. 호스트의 응답을 견주는 탐침에서 쓴다.
    pub fn send_raw(&mut self, frame: &Value) -> Result<(), SdkError> {
        self.send(frame)
    }

    /// 다음 텍스트 프레임을 원문 그대로 돌려준다(파싱하지 않음). 크기·도착 시각을 재는 쪽에서 쓴다.
    pub fn next_text(&mut self, timeout: Duration) -> Result<String, SdkError> {
        if let Some(text) = self.stashed.pop_front() {
            return Ok(text);
        }
        self.read_text(timeout)
    }

    /// 소켓에서 다음 텍스트 프레임을 읽는다(쌓아 둔 것은 보지 않는다).
    fn read_text(&mut self, timeout: Duration) -> Result<String, SdkError> {
        read_ws_text(&mut self.ws, timeout)
    }

    /// 다음 프레임을 JSON으로 돌려준다. 짝 없는 UTF-16 서로게이트 이스케이프는 `\ufffd`로 정규화한다(#7867).
    pub fn next_frame(&mut self, timeout: Duration) -> Result<Value, SdkError> {
        let text = self.next_text(timeout)?;
        parse_json_frame(&text)
    }

    /// 요청 id. 원본 클라이언트처럼 UUID다(응답 프레임의 `id`가 MCP 서버 출력에 그대로 드러난다).
    fn fresh_id(&mut self, _prefix: &str) -> String {
        uuid::Uuid::new_v4().to_string()
    }

    /// 지난 이벤트 재생을 요청한다. 응답(`event_replay_result`)은 `next_frame`으로 받는다. 요청 id를 돌려준다.
    pub fn request_replay(&mut self, since_generation: Option<u64>, since_seq: Option<u64>) -> Result<String, SdkError> {
        let id = self.fresh_id("replay");
        let mut frame = json!({"type": "event_replay", "id": id});
        if let (Some(obj), Some(g)) = (frame.as_object_mut(), since_generation) {
            obj.insert("sinceGeneration".into(), json!(g));
        }
        if let (Some(obj), Some(s)) = (frame.as_object_mut(), since_seq) {
            obj.insert("sinceSeq".into(), json!(s));
        }
        self.send(&frame)?;
        Ok(id)
    }

    /// 제어 명령을 보낸다. 응답(`control_response`)은 `next_frame`으로 받는다. 요청 id를 돌려준다.
    pub fn request_control(&mut self, operation: &str, input: Value, idempotency_key: Option<&str>) -> Result<String, SdkError> {
        self.send_control(operation, input, idempotency_key, false)
    }

    /// 되돌릴 수 없는 제어 명령(`context.clear` 등)을 `confirm: true`와 함께 보낸다. 호스트는 이 표시가 없으면 거절한다.
    pub fn request_confirmed_control(&mut self, operation: &str, input: Value, idempotency_key: Option<&str>) -> Result<String, SdkError> {
        self.send_control(operation, input, idempotency_key, true)
    }

    fn send_control(&mut self, operation: &str, input: Value, idempotency_key: Option<&str>, confirm: bool) -> Result<String, SdkError> {
        let id = self.fresh_id("ctl");
        let mut frame = json!({"type": "control_request", "id": id, "operation": operation, "input": input});
        if let Some(obj) = frame.as_object_mut() {
            if let Some(k) = idempotency_key {
                obj.insert("idempotencyKey".into(), json!(k));
            }
            if confirm {
                obj.insert("confirm".into(), json!(true));
            }
        }
        self.send(&frame)?;
        Ok(id)
    }

    /// 조회를 보낸다(예: 빈 구간 뒤 다시 맞추는 `Q01`~`Q03`). 응답(`query_response`)은 `next_frame`으로 받는다. 요청 id를 돌려준다.
    pub fn request_query(&mut self, query: &str, input: Value) -> Result<String, SdkError> {
        self.request_query_page(query, input, None)
    }

    /// 조회의 다음 쪽을 요청한다. `cursor`는 앞 응답의 `page.continuationCursor`이고, 그 응답을 받은 연결에서만 쓸 수 있다.
    pub fn request_query_page(&mut self, query: &str, input: Value, cursor: Option<&str>) -> Result<String, SdkError> {
        let id = self.fresh_id("qry");
        let mut frame = json!({"type": "query_request", "id": id, "query": query, "input": input});
        if let (Some(obj), Some(c)) = (frame.as_object_mut(), cursor) {
            obj.insert("cursor".into(), json!(c));
        }
        self.send(&frame)?;
        Ok(id)
    }

    /// 제어 명령을 보내고 그 응답의 `result`를 돌려준다. 기다리는 동안 먼저 오는 다른 프레임은 쌓아 두었다가 [`Client::next_frame`]이 돌려준다.
    ///
    /// 호스트가 거절하면 [`SdkError::Rejected`], 보낸 뒤 연결이 끊기면 [`SdkError::Uncertain`], 시간 안에 답이 없으면 [`SdkError::Timeout`]
    /// (요청은 호스트에 남아 있을 수 있다).
    pub fn control(&mut self, operation: &str, input: Value, idempotency_key: Option<&str>, timeout: Duration) -> Result<Value, SdkError> {
        let id = self.request_control(operation, input, idempotency_key)?;
        self.await_reply(&id, "control_response", timeout)
    }

    /// [`Client::control`]에 `confirm: true`를 붙여 보낸다(되돌릴 수 없는 명령).
    pub fn confirmed_control(&mut self, operation: &str, input: Value, idempotency_key: Option<&str>, timeout: Duration) -> Result<Value, SdkError> {
        let id = self.request_confirmed_control(operation, input, idempotency_key)?;
        self.await_reply(&id, "control_response", timeout)
    }

    /// 조회를 보내고 그 응답의 `result`를 돌려준다. 오류 규칙은 [`Client::control`]과 같다.
    pub fn query(&mut self, query: &str, input: Value, timeout: Duration) -> Result<Value, SdkError> {
        let id = self.request_query(query, input)?;
        self.await_reply(&id, "query_response", timeout)
    }

    /// 요청 `id`의 응답(`reply_type`)을 기다려 `result`를 돌려준다. 다른 프레임은 쌓아 둔다.
    fn await_reply(&mut self, id: &str, reply_type: &str, timeout: Duration) -> Result<Value, SdkError> {
        reply_result(&self.await_frame(id, reply_type, timeout)?)
    }

    /// 제어 명령을 보내고 응답 프레임 전체(`control_response`)를 돌려준다. 호스트가 거절한 `ok:false`도 프레임으로 돌려준다. 오류는 [`Client::control`]과 같다.
    pub fn control_frame(&mut self, operation: &str, input: Value, idempotency_key: Option<&str>, confirm: bool, timeout: Duration) -> Result<Value, SdkError> {
        let id = self.send_control(operation, input, idempotency_key, confirm)?;
        self.await_frame(&id, "control_response", timeout)
    }

    /// 조회를 보내고 응답 프레임 전체(`query_response`)를 돌려준다. `cursor`는 앞 응답의 이어 읽기 표지다.
    pub fn query_frame(&mut self, query: &str, input: Value, cursor: Option<&str>, timeout: Duration) -> Result<Value, SdkError> {
        let id = self.request_query_page(query, input, cursor)?;
        self.await_frame(&id, "query_response", timeout)
    }

    /// 요청 `id`의 응답 프레임(`reply_type`) 전체를 기다린다. 다른 프레임은 쌓아 둔다.
    fn await_frame(&mut self, id: &str, reply_type: &str, timeout: Duration) -> Result<Value, SdkError> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(SdkError::Timeout);
            }
            let text = match self.read_text(left) {
                Ok(text) => text,
                Err(SdkError::Closed) => return Err(SdkError::Uncertain("응답을 받기 전에 연결이 닫혔습니다".into())),
                Err(SdkError::Connect(m)) => return Err(SdkError::Uncertain(m)),
                Err(e) => return Err(e),
            };
            let frame = parse_json_frame(&text)?;
            if frame.get("type").and_then(Value::as_str) == Some(reply_type) && frame.get("id").and_then(Value::as_str) == Some(id) {
                return Ok(frame);
            }
            if self.stashed.len() >= MAX_STASHED_FRAMES {
                return Err(SdkError::Protocol(format!("응답을 기다리는 동안 다른 프레임이 {MAX_STASHED_FRAMES}개를 넘게 쌓였습니다")));
            }
            self.stashed.push_back(text);
        }
    }

    pub fn close(mut self) {
        let _ = self.ws.close(None);
        let _ = self.ws.flush();
    }
}

/// 짝 없는 UTF-16 서로게이트 이스케이프를 정규화한 뒤 JSON 프레임으로 해석한다(#7867).
pub(crate) fn parse_json_frame(text: &str) -> Result<Value, SdkError> {
    match serde_json::from_str(text) {
        Ok(value) => Ok(value),
        Err(first_err) => {
            if text.contains("\\u") {
                let fixed = surrogates::replace_lone_surrogate_escapes(text.to_owned());
                if let Ok(value) = serde_json::from_str(&fixed) {
                    return Ok(value);
                }
            }
            Err(SdkError::Protocol(format!("JSON이 아닌 프레임: {first_err}")))
        }
    }
}

/// 응답 프레임에서 `error.details`를 꺼낸다.
pub fn frame_error_details(frame: &Value) -> Option<&Value> {
    frame.pointer("/error/details")
}

/// `live_session` / `session_held` 응답 프레임에서 점유자 요약(`error.details.holder`)을 꺼낸다.
pub fn frame_error_holder(frame: &Value) -> Option<client_controls::SessionHolder> {
    client_controls::SessionHolder::from_value(frame.pointer("/error/details/holder")?)
}

/// 응답 프레임에서 `result`를 꺼낸다. `ok`가 참이 아니면 `error{code,message}`를 거절로 돌려준다.
pub(crate) fn reply_result(frame: &Value) -> Result<Value, SdkError> {
    if frame.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(frame.get("result").cloned().unwrap_or(Value::Null));
    }
    let field = |p: &str| frame.pointer(p).and_then(Value::as_str).unwrap_or_default().to_string();
    Err(SdkError::Rejected { code: field("/error/code"), message: field("/error/message") })
}

/// 시험용 가짜 호스트·브로커. 요청마다 `respond`가 돌려준 프레임을 보내고, 받은 프레임을 모두 기록한다.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::net::TcpListener;
    use std::thread::JoinHandle;
    use tungstenite::handshake::server::{Callback, ErrorResponse, Request, Response};

    /// 쿼리의 `token`이 기대한 값인지 확인하는 접속 검사.
    pub struct TokenCheck(pub &'static str);

    impl Callback for TokenCheck {
        fn on_request(self, req: &Request, resp: Response) -> Result<Response, ErrorResponse> {
            assert_eq!(req.uri().query(), Some(format!("token={}", self.0).as_str()), "토큰이 쿼리로 와야 한다");
            Ok(resp)
        }
    }

    /// 응답 규칙: 받은 프레임(클라이언트의 `hello` 포함)을 보고 보낼 프레임들을 돌려준다. 보낼 것이 없으면 `Some(vec![])`, `None`이면 연결을 끊는다.
    pub type Respond = Box<dyn FnMut(&Value) -> Option<Vec<Value>> + Send>;

    fn serve(hello: Value, mut respond: Respond, token: &'static str) -> (u16, JoinHandle<Vec<Value>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut ws = tungstenite::accept_hdr(stream, TokenCheck(token)).unwrap();
            ws.send(Message::text(hello.to_string())).unwrap();
            let mut got = Vec::new();
            while let Ok(Message::Text(t)) = ws.read() {
                let frame: Value = serde_json::from_str(t.as_str()).unwrap();
                let replies = respond(&frame);
                got.push(frame);
                let Some(replies) = replies else { break };
                for reply in replies {
                    ws.send(Message::text(reply.to_string())).unwrap();
                }
            }
            got
        });
        (port, handle)
    }

    /// 세션 호스트 역할(`hello` 프로토콜 3). 클라이언트의 첫 `hello`도 기록에 들어간다.
    pub fn scripted_host(token: &'static str, respond: Respond) -> (Endpoint, JoinHandle<Vec<Value>>) {
        let (port, handle) = serve(json!({"type":"hello","protocolVersion":3,"connectionId":"c1","capabilities":["turn_stream"]}), respond, token);
        (Endpoint { version: 1, session_id: "s".into(), url: format!("ws://127.0.0.1:{port}/"), token: token.into(), pid: std::process::id() }, handle)
    }

    /// 브로커 역할(`broker_hello`). 반환값은 (주소, 토큰, 기록).
    pub fn scripted_broker(token: &'static str, respond: Respond) -> (String, &'static str, JoinHandle<Vec<Value>>) {
        let (port, handle) = serve(json!({"type":"broker_hello","protocolVersion":3}), respond, token);
        (format!("ws://127.0.0.1:{port}"), token, handle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn write_endpoint(dir: &Path, name: &str, body: &str) -> PathBuf {
        let d = endpoint_dir(dir);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join(name);
        std::fs::write(&p, body).unwrap();
        p
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("gjc-sdk-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn 계약에_맞는_endpoint만_발견한다() {
        let d = tmp("discover");
        write_endpoint(&d, "aaa.json", r#"{"version":1,"sessionId":"aaa","url":"ws://127.0.0.1:1234/","token":"t","pid":1}"#);
        write_endpoint(&d, "bbb.json", r#"{"version":1,"sessionId":"other","url":"ws://127.0.0.1:1234/","token":"t","pid":1}"#);
        write_endpoint(&d, "ccc.json", r#"{"version":2,"sessionId":"ccc","url":"ws://127.0.0.1:1234/","token":"t","pid":1}"#);
        write_endpoint(&d, "ddd.json", r#"{"version":1,"sessionId":"ddd","url":"ws://10.0.0.1:1234/","token":"t","pid":1}"#);
        write_endpoint(&d, "eee.json", r#"{"version":1,"sessionId":"eee","url":"ws://127.0.0.1:1234/","token":"","pid":1}"#);
        write_endpoint(&d, "fff.json", &format!(r#"{{"version":1,"sessionId":"fff","url":"ws://127.0.0.1:1/","token":"t","pid":1,"pad":"{}"}}"#, "x".repeat(5000)));
        write_endpoint(&d, "note.txt", "무시");
        write_endpoint(&d, ".gjc-delete-endpoint-1-aaa.json", "");
        let (found, bad) = discover(&d);
        assert_eq!(found.iter().map(|e| e.session_id.as_str()).collect::<Vec<_>>(), ["aaa"]);
        assert_eq!(bad.len(), 5, "이름 불일치·버전·비루프백·빈 토큰·크기 초과가 각각 거부되어야 한다: {bad:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn 없는_디렉터리는_빈_결과다() {
        let (found, bad) = discover(Path::new("/nonexistent-gjc-sdk"));
        assert!(found.is_empty() && bad.is_empty());
    }

    /// 호스트 역할을 하는 가짜 서버로 인사·재생 요청·이벤트 수신을 확인한다.
    fn fake_host(version: u64, expect_token: &'static str) -> (Endpoint, std::thread::JoinHandle<Vec<Value>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut got = Vec::new();
            let cb = testing::TokenCheck(expect_token);
            let mut ws = tungstenite::accept_hdr(stream, cb).unwrap();
            ws.send(Message::text(json!({"type":"hello","protocolVersion":version,"connectionId":"c1","capabilities":["turn_stream"]}).to_string())).unwrap();
            while let Ok(Message::Text(t)) = ws.read() {
                let v: Value = serde_json::from_str(t.as_str()).unwrap();
                if v["type"] == "event_replay" {
                    ws.send(Message::text(json!({"type":"event_replay_result","id":v["id"],"ok":true,"events":[],"generation":7,"lastSeq":3}).to_string())).unwrap();
                    ws.send(Message::text(json!({"type":"event","kind":"message_update","payload":{"text":"hi"}}).to_string())).unwrap();
                }
                got.push(v);
            }
            got
        });
        (Endpoint { version: 1, session_id: "s".into(), url: format!("ws://127.0.0.1:{port}/"), token: expect_token.into(), pid: std::process::id() }, handle)
    }

    #[test]
    fn 인사와_재생과_이벤트를_주고받는다() {
        let (ep, host) = fake_host(3, "tok-en_1");
        let mut c = Client::connect(&ep, &[CAP_TURN_STREAM], Duration::from_secs(5)).unwrap();
        assert_eq!(c.host_hello().connection_id, "c1");
        assert_eq!(c.host_hello().capabilities, ["turn_stream"]);
        let id = c.request_replay(Some(7), Some(2)).unwrap();
        let result = c.next_frame(Duration::from_secs(5)).unwrap();
        assert_eq!((result["type"].as_str(), result["id"].as_str(), result["lastSeq"].as_u64()), (Some("event_replay_result"), Some(id.as_str()), Some(3)));
        let ev = c.next_frame(Duration::from_secs(5)).unwrap();
        assert_eq!(ev["kind"], "message_update");
        let ctl = c.request_control("turn.abort", json!({}), Some("k1")).unwrap();
        assert!(matches!(c.next_frame(Duration::from_millis(100)), Err(SdkError::Timeout)), "보낼 것이 없으면 시간 초과여야 한다");
        c.close();
        let got = host.join().unwrap();
        assert_eq!(got[0], json!({"type":"hello","protocolVersion":3,"capabilities":["turn_stream"]}));
        assert_eq!(got[1], json!({"type":"event_replay","id":id,"sinceGeneration":7,"sinceSeq":2}));
        assert_eq!(got[2], json!({"type":"control_request","id":ctl,"operation":"turn.abort","input":{},"idempotencyKey":"k1"}));
    }

    #[test]
    fn 프로토콜_버전이_다르면_붙지_않는다() {
        let (ep, _host) = fake_host(4, "t");
        assert!(matches!(Client::connect(&ep, &[], Duration::from_secs(5)), Err(SdkError::Protocol(_))));
    }

    #[test]
    fn 듣는_쪽이_없으면_연결_실패다() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let ep = Endpoint { version: 1, session_id: "s".into(), url: format!("ws://127.0.0.1:{port}/"), token: "t".into(), pid: 1 };
        assert!(matches!(Client::connect(&ep, &[], Duration::from_secs(2)), Err(SdkError::Connect(_))));
    }

    fn ok(frame: &Value, kind: &str, result: Value) -> Value {
        json!({"type": kind, "id": frame["id"], "ok": true, "result": result})
    }

    #[test]
    fn 제어_응답을_기다리는_동안_온_이벤트는_쌓아_두었다가_돌려준다() {
        let (ep, host) = testing::scripted_host("t", Box::new(|frame| {
            (frame["type"] == "control_request").then(|| {
                vec![json!({"type":"event","kind":"turn_start","payload":{}}), json!({"type":"event","kind":"message_update","payload":{}}), ok(frame, "control_response", json!({"accepted": true}))]
            }).or(Some(vec![]))
        }));
        let mut c = Client::connect(&ep, &[], Duration::from_secs(5)).unwrap();
        let result = c.control("turn.prompt", json!({"text":"안녕"}), Some("k"), Duration::from_secs(5)).unwrap();
        assert_eq!(result, json!({"accepted": true}));
        assert_eq!(c.next_frame(Duration::from_secs(1)).unwrap()["kind"], "turn_start", "쌓아 둔 이벤트가 순서대로 먼저 나온다");
        assert_eq!(c.next_frame(Duration::from_secs(1)).unwrap()["kind"], "message_update");
        assert!(matches!(c.next_frame(Duration::from_millis(100)), Err(SdkError::Timeout)));
        c.close();
        let got = host.join().unwrap();
        assert_eq!(got[1]["operation"], "turn.prompt");
        assert_eq!(got[1]["idempotencyKey"], "k");
    }

    #[test]
    fn 호스트가_거절하면_코드와_문구를_돌려준다() {
        let (ep, _host) = testing::scripted_host("t", Box::new(|frame| Some(vec![json!({"type":"control_response","id":frame["id"],"ok":false,"error":{"code":"busy","message":"바쁨"}})])));
        let mut c = Client::connect(&ep, &[], Duration::from_secs(5)).unwrap();
        let err = c.control("x", json!({}), None, Duration::from_secs(5)).unwrap_err();
        assert!(matches!(&err, SdkError::Rejected { code, message } if code == "busy" && message == "바쁨"), "{err:?}");
        assert_eq!(err.code(), Some("busy"));
    }

    #[test]
    fn 응답_없이_끊기면_처리_여부를_알_수_없다고_알린다() {
        let (ep, _host) = testing::scripted_host("t", Box::new(|_| None));
        let mut c = Client::connect(&ep, &[], Duration::from_secs(5)).unwrap();
        let err = c.control("turn.prompt", json!({"text":"안녕"}), None, Duration::from_secs(5)).unwrap_err();
        assert!(matches!(err, SdkError::Uncertain(_)), "{err:?}");
    }

    #[test]
    fn 응답이_늦으면_시간_초과이고_다른_id의_응답은_무시한다() {
        let (ep, _host) = testing::scripted_host("t", Box::new(|_| Some(vec![json!({"type":"control_response","id":"other","ok":true,"result":{}})])));
        let mut c = Client::connect(&ep, &[], Duration::from_secs(5)).unwrap();
        assert!(matches!(c.control("x", json!({}), None, Duration::from_millis(200)), Err(SdkError::Timeout)));
        assert_eq!(c.next_frame(Duration::from_secs(1)).unwrap()["id"], "other", "남의 응답은 버리지 않고 쌓아 둔다");
    }

    #[test]
    fn 조회는_query_response의_result를_돌려준다() {
        let (ep, host) = testing::scripted_host("t", Box::new(|frame| (frame["type"] == "query_request").then(|| vec![ok(frame, "query_response", json!({"turn": "idle"}))]).or(Some(vec![]))));
        let mut c = Client::connect(&ep, &[], Duration::from_secs(5)).unwrap();
        assert_eq!(c.query("turn.result", json!({"kind":"prompt"}), Duration::from_secs(5)).unwrap(), json!({"turn":"idle"}));
        c.close();
        assert_eq!(host.join().unwrap()[1]["query"], "turn.result");
    }

    #[test]
    fn 확인이_필요한_제어는_confirm을_붙여_보낸다() {
        let (ep, host) = testing::scripted_host("t", Box::new(|frame| (frame["type"] == "control_request").then(|| vec![ok(frame, "control_response", json!({}))]).or(Some(vec![]))));
        let mut c = Client::connect(&ep, &[], Duration::from_secs(5)).unwrap();
        c.confirmed_control("context.clear", json!({}), None, Duration::from_secs(5)).unwrap();
        c.close();
        assert_eq!(host.join().unwrap()[1]["confirm"], json!(true));
    }

    #[test]
    fn 브로커가_준_endpoint는_파일과_같은_규칙으로_검사한다() {
        let good = json!({"version":1,"sessionId":"s","pid":7,"host":"127.0.0.1","port":1,"url":"ws://127.0.0.1:1","token":"t","startedAt":1,"updatedAt":1,"stale":false});
        let ep = Endpoint::from_value(&good).unwrap();
        assert_eq!((ep.session_id.as_str(), ep.url.as_str(), ep.pid), ("s", "ws://127.0.0.1:1", 7), "url에 끝 슬래시가 없어도 된다");
        for (patch, why) in [(json!({"version":2}), "버전"), (json!({"token":""}), "빈 토큰"), (json!({"url":"ws://10.0.0.1:1"}), "비루프백"), (json!({"pid":"x"}), "pid 형식")] {
            let mut bad = good.clone();
            for (k, v) in patch.as_object().unwrap() {
                bad[k] = v.clone();
            }
            assert!(matches!(Endpoint::from_value(&bad), Err(SdkError::Endpoint(_))), "{why}는 거부되어야 한다");
        }
    }

    #[test]
    fn client_ping_pong_and_lone_surrogate_frames_succeed() {
        let (ep, host) = testing::scripted_host(
            "t",
            Box::new(|frame| match frame["type"].as_str() {
                Some("ping") => Some(vec![
                    json!({"type": "event", "kind": "heartbeat", "payload": {}}),
                    json!({"type": "pong", "nonce": frame["nonce"]}),
                ]),
                _ => Some(vec![]),
            }),
        );
        let mut c = Client::connect(&ep, &[CAP_CLIENT_PING_PONG], Duration::from_secs(5)).unwrap();
        let got_nonce = c.ping(Some("n-42"), Duration::from_secs(5)).unwrap();
        assert_eq!(got_nonce.as_deref(), Some("n-42"));
        assert_eq!(c.next_frame(Duration::from_secs(1)).unwrap()["kind"], "heartbeat");
        c.close();
        let sent = host.join().unwrap();
        assert_eq!(sent[1], json!({"type": "ping", "nonce": "n-42"}));

        let parsed = parse_json_frame(r#"{"type":"event","text":"한글 \ud83e"}"#).unwrap();
        assert_eq!(parsed["text"], "한글 \u{fffd}");
        let err_frame = json!({"ok": false, "error": {"code": "live_session", "message": "held", "details": {"holder": {"surface": "tui", "pid": 42}}}});
        assert_eq!(frame_error_holder(&err_frame), Some(client_controls::SessionHolder { surface: "tui".into(), pid: 42 }));
    }
}

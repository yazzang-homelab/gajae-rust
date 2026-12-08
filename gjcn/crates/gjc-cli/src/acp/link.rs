//! 세션 호스트(SDK 프로토콜 3)에 붙는 비동기 클라이언트와 호스트 프로세스 띄우기.
//!
//! 원본의 ACP 에이전트는 "순수 SDK 클라이언트"다(`acp-agent.ts` 1795 주석): 세션 프로세스는 브로커가 만들고 세션별 SDK 끝점으로 조작한다.
//! 브로커를 거치는 길은 `broker.rs`다. 여기 `spawn_host`는 브로커를 쓸 수 없을 때(운영 agent-dir에서는 Rust 브로커를 띄우지 않는다, 세대 정책 G1)·
//! 임시 세션·`--session-dir`일 때만 쓰는 직접 띄우기다(`<cwd>/.gjc/state/sdk/<sessionId>.json` 끝점 파일로 붙는다).

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{
    mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    oneshot,
};
use tokio_tungstenite::tungstenite::Message as WsMessage;

/// 호스트가 요청에 `ok:false`로 답한 실패 또는 연결 실패.
#[derive(Debug, Clone)]
pub struct HostError {
    pub code: String,
    pub message: String,
    pub details: Option<Box<Value>>,
    pub operator_message: Option<String>,
}

impl HostError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        HostError { code: code.to_string(), message: message.into(), details: None, operator_message: None }
    }

    pub fn with_details(mut self, details: Option<Value>) -> Self {
        self.details = details.map(Box::new);
        self
    }

    pub fn with_operator_message(mut self, operator_message: Option<String>) -> Self {
        self.operator_message = operator_message.filter(|s| !s.trim().is_empty());
        self
    }
}

/// 짝 없는 UTF-16 서로게이트 이스케이프를 `\ufffd`로 정규화해 JSON 프레임을 읽는다(원본 #7867).
pub fn parse_ws_json(text: &str) -> Option<Value> {
    match serde_json::from_str(text) {
        Ok(value) => Some(value),
        Err(_) if text.contains("\\u") => {
            let fixed = gjc_sdk::surrogates::replace_lone_surrogate_escapes(text.to_owned());
            serde_json::from_str(&fixed).ok()
        }
        Err(_) => None,
    }
}

/// 호스트/브로커 오류 객체에서 `code`, `message`, `details`, `operatorMessage`를 꺼낸다.
pub fn host_error_from_object(error: Option<&Value>, default_message: &str) -> HostError {
    let code = error.and_then(|e| e.get("code")).and_then(Value::as_str).unwrap_or("request_failed");
    let message = error.and_then(|e| e.get("message")).and_then(Value::as_str).unwrap_or(default_message);
    let details = error.and_then(|e| e.get("details")).filter(|d| !d.is_null()).cloned();
    let operator_message = error
        .and_then(|e| e.get("operatorMessage"))
        .or_else(|| details.as_ref().and_then(|d| d.get("operatorMessage")))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    HostError::new(code, message).with_details(details).with_operator_message(operator_message)
}

/// 호스트에서 온, 응답이 아닌 프레임.
#[derive(Debug)]
pub enum Inbound {
    Frame(Value),
    /// 연결이 끊겼다.
    Closed,
}

type Waiters = Mutex<HashMap<String, oneshot::Sender<Value>>>;

/// 호스트 연결 하나. 요청마다 새 id를 달고 같은 id의 응답을 기다린다.
pub struct HostLink {
    out: Mutex<Option<UnboundedSender<String>>>,
    waiters: Arc<Waiters>,
    /// 호스트가 인사에서 알려 준 이 연결의 id(임대 프레임이 싣는다).
    connection_id: String,
    alive: Arc<AtomicBool>,
}

/// 끝점 파일의 내용.
#[derive(Debug, Clone)]
pub struct Endpoint {
    pub session_id: String,
    pub url: String,
    pub token: String,
    pub pid: u32,
    pub generation: Option<u64>,
}

pub fn endpoint_dir(cwd: &Path) -> PathBuf {
    cwd.join(".gjc").join("state").join("sdk")
}

/// 끝점 파일 하나를 읽는다. 없거나 틀리면 `None`.
pub fn read_endpoint(path: &Path) -> Option<Endpoint> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let session_id = value.get("sessionId")?.as_str()?.to_string();
    if path.file_stem().and_then(|s| s.to_str()) != Some(session_id.as_str()) {
        return None;
    }
    let url = value.get("url")?.as_str()?.to_string();
    let token = value.get("token")?.as_str()?.to_string();
    let pid = u32::try_from(value.get("pid")?.as_u64()?).ok()?;
    let generation = value.get("generation").or_else(|| value.get("endpointGeneration")).and_then(Value::as_u64);
    url.starts_with("ws://127.0.0.1:").then_some(Endpoint { session_id, url, token, pid, generation })
}

/// 호스트 자식을 띄운다. `resume`이 있으면 그 세션을 이어받고, `fork`가 있으면 그 세션의 기록을 새 세션으로 옮겨 시작한다.
/// 끝점 파일이 나타날 때까지 기다려 (자식, 끝점)을 준다.
pub async fn spawn_host(cwd: &Path, resume: Option<&str>, fork: Option<&str>, extra: &[String], timeout: Duration) -> Result<(std::process::Child, Endpoint), HostError> {
    let exe = std::env::current_exe().map_err(|e| HostError::new("unavailable", format!("cannot locate the gjcn binary: {e}")))?;
    let mut command = std::process::Command::new(exe);
    command.arg("--mode").arg("host").arg("--host-form").arg("broker");
    if let Some(id) = resume {
        command.arg("--resume").arg(id);
    }
    if let Some(id) = fork {
        command.arg("--fork").arg(id);
    }
    command.args(extra);
    command.current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::inherit());
    let mut child = command.spawn().map_err(|e| HostError::new("unavailable", format!("cannot start the session host: {e}")))?;
    let pid = child.id();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        // 끝점 파일 이름은 세션 id라서 폴더를 훑어 우리 자식의 pid가 적힌 것을 찾는다.
        if let Ok(entries) = std::fs::read_dir(endpoint_dir(cwd)) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") || entry.file_name().to_string_lossy().starts_with('.') {
                    continue;
                }
                if let Some(endpoint) = read_endpoint(&path)
                    && endpoint.pid == pid
                {
                    return Ok((child, endpoint));
                }
            }
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(HostError::new("unavailable", format!("The session host exited before it was ready ({status}).")));
        }
        if tokio::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(HostError::new("unavailable", "The session host did not become ready in time."));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

impl HostLink {
    /// 끝점에 붙는다: WebSocket을 올리고 인사를 주고받는다. 호스트의 나머지 프레임은 돌려주는 수신기로 간다.
    pub async fn connect(endpoint: &Endpoint) -> Result<(Arc<HostLink>, UnboundedReceiver<Inbound>), HostError> {
        let authority = endpoint.url.strip_prefix("ws://").and_then(|rest| rest.split('/').next()).unwrap_or_default().to_string();
        let stream = tokio::net::TcpStream::connect(&authority).await.map_err(|e| HostError::new("unavailable", format!("cannot reach the session host: {e}")))?;
        let _ = stream.set_nodelay(true);
        let url = format!("ws://{authority}/?token={}", endpoint.token);
        let (socket, _) = tokio_tungstenite::client_async(url, stream).await.map_err(|e| HostError::new("unavailable", format!("session host handshake failed: {e}")))?;
        let (mut sink, mut source) = socket.split();
        let (out, mut outgoing) = unbounded_channel::<String>();
        let (inbound_tx, inbound) = unbounded_channel::<Inbound>();
        let waiters: Arc<Waiters> = Arc::new(Mutex::new(HashMap::new()));
        let alive = Arc::new(AtomicBool::new(true));
        // 인사는 연결을 올리자마자 호스트가 먼저 보낸다. 짝 없는 UTF-16 서로게이트 이스케이프도 정규화한다(#7867).
        let first = match source.next().await {
            Some(Ok(WsMessage::Text(text))) => parse_ws_json(text.as_str()),
            _ => None,
        };
        if first.as_ref().and_then(|f| f.get("type")).and_then(Value::as_str) != Some("hello") || first.as_ref().and_then(|f| f.get("protocolVersion")).and_then(Value::as_u64) != Some(3) {
            return Err(HostError::new("unavailable", "The session host did not greet with protocol 3."));
        }
        let connection_id = first.as_ref().and_then(|f| f.get("connectionId")).and_then(Value::as_str).unwrap_or_default().to_string();
        let _ = out.send(json!({"type": "hello", "protocolVersion": 3, "capabilities": ["turn_stream"]}).to_string());
        let pump_waiters = waiters.clone();
        let pump_alive = alive.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    frame = outgoing.recv() => match frame {
                        Some(text) => if sink.send(WsMessage::text(text)).await.is_err() { break },
                        None => {
                            let _ = sink.close().await;
                            break;
                        }
                    },
                    message = source.next() => match message {
                        Some(Ok(WsMessage::Text(text))) => {
                            let Some(frame) = parse_ws_json(text.as_str()) else { continue };
                            let kind = frame.get("type").and_then(Value::as_str).unwrap_or("");
                            if matches!(kind, "control_response" | "query_response" | "event_replay_result" | "reverse_response" | "register_provider_result") {
                                let id = frame.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                                let waiter = pump_waiters.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                                if let Some(waiter) = waiter {
                                    let _ = waiter.send(frame);
                                }
                                continue;
                            }
                            if inbound_tx.send(Inbound::Frame(frame)).is_err() {
                                break;
                            }
                        }
                        Some(Ok(WsMessage::Close(_))) | Some(Err(_)) | None => break,
                        Some(Ok(_)) => {}
                    },
                }
            }
            // 끊겼다: 기다리던 요청을 모두 깨우고(빈 응답은 연결 끊김으로 읽힌다) 알린다.
            pump_alive.store(false, Ordering::SeqCst);
            pump_waiters.lock().unwrap_or_else(|e| e.into_inner()).clear();
            let _ = inbound_tx.send(Inbound::Closed);
        });
        let link = Arc::new(HostLink { out: Mutex::new(Some(out)), waiters, connection_id, alive });
        Ok((link, inbound))
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    /// 호스트 소켓만 조용히 닫는다(세션 호스트 프로세스는 건드리지 않는다).
    pub fn close(&self) {
        self.alive.store(false, Ordering::SeqCst);
        self.out.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    fn send_text(&self, text: String) -> bool {
        self.out.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|tx| tx.send(text).is_ok())
    }

    /// 프레임을 보내고 같은 id의 응답을 기다린다.
    async fn request(&self, mut frame: Value) -> Result<Value, HostError> {
        let id = uuid::Uuid::new_v4().to_string();
        frame["id"] = json!(id);
        let (tx, rx) = oneshot::channel();
        self.waiters.lock().unwrap_or_else(|e| e.into_inner()).insert(id.clone(), tx);
        if !self.send_text(frame.to_string()) {
            self.waiters.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            return Err(HostError::new("connection_closed", "The session host connection is closed."));
        }
        rx.await.map_err(|_| HostError::new("connection_closed", "The session host connection is closed."))
    }

    /// 능력 하나의 역방향 임대를 잡는다(원본 `registerProvider`). 임대 id를 준다.
    pub async fn register_provider(&self, capability: &str, definitions: Value) -> Result<String, HostError> {
        let frame = json!({"type": "register_provider", "connectionId": self.connection_id, "capability": capability, "definitions": definitions, "idempotencyKey": uuid::Uuid::new_v4().to_string()});
        let response = self.request(frame).await?;
        if response.get("ok") == Some(&Value::Bool(false)) {
            return Err(host_error_from_object(response.get("error"), "Provider registration failed."));
        }
        response.get("leaseId").and_then(Value::as_str).map(str::to_string).ok_or_else(|| HostError::new("invalid_reverse_frame", "Provider registration omitted leaseId."))
    }

    /// 임대를 늘린다. 답(`lease_state`)은 기다리지 않는다.
    pub fn heartbeat(&self, lease_id: &str) -> bool {
        self.send_text(json!({"type": "provider_heartbeat", "connectionId": self.connection_id, "leaseId": lease_id}).to_string())
    }

    /// 역방향 요청에 답한다.
    pub fn reverse_respond(&self, id: &str, lease_id: &str, outcome: Result<Value, (String, String)>) {
        let mut frame = json!({"type": "reverse_response", "id": id, "connectionId": self.connection_id, "leaseId": lease_id});
        match outcome {
            Ok(result) => {
                frame["ok"] = json!(true);
                frame["result"] = result;
            }
            Err((code, message)) => {
                frame["ok"] = json!(false);
                frame["error"] = json!({"code": code, "message": message});
            }
        }
        let _ = self.send_text(frame.to_string());
    }

    /// 제어 요청. 응답 봉투를 그대로 준다(원본 `AcpSdkAdapter.#requestSession`의 `raw`).
    pub async fn control_raw(&self, operation: &str, input: Value, extra: Option<(&str, Value)>) -> Result<Value, HostError> {
        let mut frame = json!({"type": "control_request", "operation": operation, "input": input});
        if let Some((key, value)) = extra {
            frame[key] = value;
        }
        self.request(frame).await
    }

    /// 제어 요청의 `result`. `ok:false`면 오류(원본 `#unwrapSessionResponse`).
    pub async fn control(&self, operation: &str, input: Value) -> Result<Value, HostError> {
        unwrap_response(self.control_raw(operation, input, None).await?)
    }

    pub async fn query_raw(&self, query: &str, input: Value, cursor: Option<&str>) -> Result<Value, HostError> {
        let mut frame = json!({"type": "query_request", "query": query, "input": input});
        if let Some(cursor) = cursor {
            frame["cursor"] = json!(cursor);
        }
        self.request(frame).await
    }

    pub async fn query(&self, query: &str, input: Value, cursor: Option<&str>) -> Result<Value, HostError> {
        unwrap_response(self.query_raw(query, input, cursor).await?)
    }
}

/// 원본 `#unwrapSessionResponse`: `ok:false`는 오류, 아니면 `result ?? 봉투 전체`.
pub fn unwrap_response(response: Value) -> Result<Value, HostError> {
    if response.get("ok") == Some(&Value::Bool(false)) {
        return Err(host_error_from_object(response.get("error"), "SDK session request failed."));
    }
    Ok(match response.get("result") {
        Some(result) if !result.is_null() => result.clone(),
        _ => response,
    })
}

/// 자식 호스트에 SIGTERM을 보내고 거둔다. 호스트는 종료 신호에 세션을 정리하고 끝난다.
pub fn terminate(child: &mut std::process::Child) {
    // SAFETY: 우리가 띄운 자식의 pid에 신호 하나를 보낸다.
    unsafe {
        libc::kill(child.id() as i32, libc::SIGTERM);
    }
    let started = std::time::Instant::now();
    while started.elapsed() < Duration::from_secs(3) {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lone_surrogate_ws_frame_is_decoded_without_dropping() {
        let raw = r#"{"type":"event","payload":{"text":"한글 \ud83e 끝","pair":"\ud83e\udd9e"}}"#;
        let frame = parse_ws_json(raw).unwrap();
        assert_eq!(frame["payload"]["text"], "한글 \u{fffd} 끝");
        assert_eq!(frame["payload"]["pair"], "\u{1f99e}");
    }

    #[test]
    fn unwrap_response_preserves_details_and_operator_message() {
        let frame = json!({
            "ok": false,
            "error": {
                "code": "live_session",
                "message": "Session is held",
                "details": {"holder": {"surface": "terminal", "pid": 77}},
                "operatorMessage": "Session abc is open for writing in another process."
            }
        });
        let err = unwrap_response(frame).unwrap_err();
        assert_eq!(err.code, "live_session");
        assert_eq!(err.message, "Session is held");
        assert_eq!(err.details.as_deref(), Some(&json!({"holder": {"surface": "terminal", "pid": 77}})));
        assert_eq!(err.operator_message.as_deref(), Some("Session abc is open for writing in another process."));
    }
}

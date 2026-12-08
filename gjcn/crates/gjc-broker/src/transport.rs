//! 루프백 WebSocket 전송. 원본 `sdk/broker/transport.ts`의 `BrokerTransport`를 tokio-tungstenite로 옮겼다.
//!
//! - `ws://127.0.0.1:<port>/?token=…`. Upgrade 요청이 아니면 426, 토큰이 틀리면 401(sha256 값 비교). 연결이 열리면 `broker_hello{protocolVersion:3}`.
//! - 프레임 하나는 4 MiB(UTF-8 바이트)까지. 넘으면 `payload_too_large`로 거절하고 연결은 유지한다. WebSocket 계층의 상한은 그 두 배(8 MiB)이며
//!   그 이상은 연결이 끊긴다(원본 Bun `maxPayloadLength`).
//! - 요청은 소켓마다 병렬로 처리하므로 응답 순서는 보장되지 않는다.
//! - `broker.shutdown`은 `{accepted:true}`로 먼저 응답하고, 그 뒤 25ms 후에 브로커를 멈춘다. 그 사이의 요청은 `unavailable`.
//!
//! HTTP 머리를 먼저 `peek`으로 들여다본 뒤 WebSocket 핸드셰이크에 넘기는 이유: tungstenite 콜백은 Upgrade 헤더가 없는 요청에서 호출되기 전에
//! 핸드셰이크를 실패시키므로, 426을 줄 수 없기 때문이다.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use crate::dispatch;
use crate::{Broker, PROTOCOL_VERSION, StopRequest, error_reply};

/// 프레임 하나의 JSON 상한(원본 `MAX_BROKER_JSON_FRAME_BYTES`).
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// HTTP 머리 상한과 기다리는 시간.
const MAX_HEAD_BYTES: usize = 16 * 1024;
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
/// shutdown 응답을 보낸 뒤 멈추기까지의 지연(원본 `#scheduleStopAfterShutdownResponse`).
const STOP_AFTER_SHUTDOWN: Duration = Duration::from_millis(25);

/// 원본 `BROKER_OPERATIONS`.
pub const OPERATIONS: [&str; 21] = [
    "broker.diagnostics",
    "session.list",
    "session.get_endpoint",
    "session.create",
    "session.fork",
    "session.resume",
    "session.close",
    "session.delete",
    "session.reconcile_uncertain",
    "session.lookup",
    "broker.shutdown",
    "broker.status",
    "broker.prepare_restart",
    "broker.commit_restart",
    "broker.cancel_restart",
    "session.control",
    "session.revise",
    "broker.lookup_lifecycle",
    "model.resolve",
    "session.spawn",
    "task.dag",
];

/// 열려 있는 전송. `stop`으로 닫는다.
pub struct Transport {
    port: u16,
    stop_tx: watch::Sender<bool>,
    clients: Arc<AtomicUsize>,
    accept: tokio::task::JoinHandle<()>,
}

impl Transport {
    /// `127.0.0.1:<port>`(0이면 임시 포트)에서 연결을 받기 시작한다.
    pub async fn start(broker: Arc<Broker>, token: String, port: u16) -> io::Result<Transport> {
        let listener = TcpListener::bind(("127.0.0.1", port)).await?;
        let bound = listener.local_addr()?.port();
        let (stop_tx, stop_rx) = watch::channel(false);
        let clients = Arc::new(AtomicUsize::new(0));
        let shared = Arc::new(Shared { broker, token, clients: Arc::clone(&clients), shutdown_requested: AtomicBool::new(false) });
        let accept = tokio::spawn(accept_loop(listener, shared, stop_rx));
        Ok(Transport { port: bound, stop_tx, clients, accept })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// 지금 열려 있는 소켓 수(원본 `clientCount`).
    pub fn client_count(&self) -> usize {
        self.clients.load(Ordering::SeqCst)
    }

    /// 수신을 닫고 열린 연결을 모두 끊는다(원본 `server.stop(true)`).
    pub async fn stop(self) {
        self.stop_tx.send_replace(true);
        let _ = self.accept.await;
    }
}

struct Shared {
    broker: Arc<Broker>,
    token: String,
    clients: Arc<AtomicUsize>,
    shutdown_requested: AtomicBool,
}

async fn accept_loop(listener: TcpListener, shared: Arc<Shared>, mut stop: watch::Receiver<bool>) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                if let Ok((stream, _)) = accepted {
                    connections.spawn(serve_connection(stream, Arc::clone(&shared), stop.clone()));
                }
                while connections.try_join_next().is_some() {}
            }
            _ = stop.changed() => break,
        }
    }
    drop(listener);
    connections.shutdown().await;
}

/// 읽은 HTTP 요청 머리.
struct Head {
    target: String,
    upgrade: Option<String>,
}

/// 머리가 다 올 때까지 `peek`으로 들여다본다(바이트를 소비하지 않는다).
async fn peek_head(stream: &TcpStream) -> Option<Head> {
    let mut buffer = vec![0u8; MAX_HEAD_BYTES];
    let mut last = 0;
    let wait = async {
        loop {
            let n = stream.peek(&mut buffer).await.ok()?;
            if n == 0 {
                return None;
            }
            if let Some(end) = buffer[..n].windows(4).position(|w| w == b"\r\n\r\n") {
                return Some(end);
            }
            if n == buffer.len() {
                return None;
            }
            if n == last {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            last = n;
        }
    };
    let end = tokio::time::timeout(HEAD_TIMEOUT, wait).await.ok().flatten()?;
    let text = String::from_utf8_lossy(&buffer[..end]).into_owned();
    let mut lines = text.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split(' ');
    let (_method, target) = (parts.next()?, parts.next()?);
    let upgrade = lines.filter_map(|l| l.split_once(':')).find(|(name, _)| name.trim().eq_ignore_ascii_case("upgrade")).map(|(_, v)| v.trim().to_string());
    Some(Head { target: target.to_string(), upgrade })
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() && bytes[i + 1].is_ascii_hexdigit() && bytes[i + 2].is_ascii_hexdigit() => {
                out.push(u8::from_str_radix(&text[i + 1..i + 3], 16).unwrap_or(b'%'));
                i += 2;
            }
            other => out.push(other),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `URL.searchParams.get("token")`: 첫 번째 `token` 값. 없으면 `None`.
fn token_param(target: &str) -> Option<String> {
    let query = target.split_once('?')?.1;
    let query = query.split('#').next().unwrap_or(query);
    query.split('&').filter(|pair| !pair.is_empty()).find_map(|pair| {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        (percent_decode(name) == "token").then(|| percent_decode(value))
    })
}

/// 원본 `tokenMatches`: 두 값의 sha256을 상수 시간으로 비교한다.
fn token_matches(expected: &str, actual: Option<&str>) -> bool {
    let Some(actual) = actual else { return false };
    let (a, b) = (Sha256::digest(expected.as_bytes()), Sha256::digest(actual.as_bytes()));
    a.iter().zip(b.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn respond_plain(mut stream: TcpStream, status: &str, body: &str) {
    let response = format!("HTTP/1.1 {status}\r\ncontent-type: text/plain;charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn serve_connection(stream: TcpStream, shared: Arc<Shared>, mut stop: watch::Receiver<bool>) {
    let Some(head) = peek_head(&stream).await else { return };
    if !head.upgrade.as_deref().is_some_and(|u| u.eq_ignore_ascii_case("websocket")) {
        respond_plain(stream, "426 Upgrade Required", "Upgrade Required").await;
        return;
    }
    if !token_matches(&shared.token, token_param(&head.target).as_deref()) {
        respond_plain(stream, "401 Unauthorized", "Unauthorized").await;
        return;
    }
    // Bun `maxPayloadLength = MAX_BROKER_JSON_FRAME_BYTES * 2`.
    let config = WebSocketConfig::default().max_message_size(Some(MAX_FRAME_BYTES * 2)).max_frame_size(Some(MAX_FRAME_BYTES * 2));
    let Ok(socket) = tokio_tungstenite::accept_async_with_config(stream, Some(config)).await else { return };
    shared.clients.fetch_add(1, Ordering::SeqCst);
    let (mut sink, mut source) = socket.split();
    let (tx, mut outgoing) = mpsc::unbounded_channel::<String>();
    let _ = tx.send(json!({"type": "broker_hello", "protocolVersion": PROTOCOL_VERSION}).to_string());
    loop {
        tokio::select! {
            frame = outgoing.recv() => match frame {
                Some(text) => {
                    if sink.send(Message::text(text)).await.is_err() {
                        break;
                    }
                }
                None => break,
            },
            message = source.next() => match message {
                Some(Ok(Message::Text(text))) => {
                    tokio::spawn(handle_message(Arc::clone(&shared), text.as_bytes().to_vec(), tx.clone()));
                }
                Some(Ok(Message::Binary(bytes))) => {
                    tokio::spawn(handle_message(Arc::clone(&shared), bytes.to_vec(), tx.clone()));
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
            _ = stop.changed() => break,
        }
    }
    shared.clients.fetch_sub(1, Ordering::SeqCst);
}

/// 원본 `sendError`: `id`가 있을 때만 싣는다.
fn error_frame(id: Option<&Value>, code: &str, message: &str) -> String {
    response_frame(id, error_reply(code, message))
}

fn response_frame(id: Option<&Value>, reply: Map<String, Value>) -> String {
    let mut frame = Map::new();
    frame.insert("type".into(), json!("broker_response"));
    if let Some(id) = id {
        frame.insert("id".into(), id.clone());
    }
    frame.extend(reply);
    // JS `JSON.stringify`와 같은 수 표기(`1.0`이 아니라 `1`).
    gjc_sdk_state::js::js_json(&Value::Object(frame), None)
}

/// 원본 `#handleMessage`(87-160). 검사 순서와 오류 문구를 그대로 따른다.
async fn handle_message(shared: Arc<Shared>, raw: Vec<u8>, tx: mpsc::UnboundedSender<String>) {
    let send = |frame: String| {
        let _ = tx.send(frame);
    };
    if shared.shutdown_requested.load(Ordering::SeqCst) {
        send(error_frame(None, "unavailable", "broker is shutting down"));
        return;
    }
    if raw.len() > MAX_FRAME_BYTES {
        send(error_frame(None, "payload_too_large", "broker JSON frame exceeds 4 MiB limit"));
        return;
    }
    let Ok(parsed) = serde_json::from_slice::<Value>(&raw) else {
        send(error_frame(None, "invalid_input", "malformed JSON"));
        return;
    };
    let frame = parsed.as_object().filter(|f| f.get("type").and_then(Value::as_str) == Some("broker_request"));
    let Some(frame) = frame else {
        send(error_frame(None, "invalid_input", "invalid broker frame"));
        return;
    };
    let id_value = frame.get("id");
    if !id_value.and_then(Value::as_str).is_some_and(|id| !id.is_empty()) {
        send(error_frame(id_value, "invalid_input", "request id is required"));
        return;
    }
    let Some(operation) = frame.get("operation").and_then(Value::as_str).filter(|op| OPERATIONS.contains(op)) else {
        send(error_frame(id_value, "unknown_operation", "unknown broker operation"));
        return;
    };
    let Some(input) = frame.get("input").and_then(Value::as_object) else {
        send(error_frame(id_value, "invalid_input", "request input must be an object"));
        return;
    };
    let idempotency_key = match frame.get("idempotencyKey") {
        None => None,
        Some(Value::String(key)) => Some(key.as_str()),
        Some(_) => {
            send(error_frame(id_value, "invalid_input", "idempotencyKey must be a string"));
            return;
        }
    };
    // 초기 게시 전에는 shutdown도 처리하지 않는다. 게시가 끝난 소유자는 discovery를 잃어도 인증된 endpoint로 자기를 멈출 수 있다.
    let broker = &shared.broker;
    if !broker.owns_discovery() && !(operation == "broker.shutdown" && broker.has_published_discovery()) {
        send(error_frame(id_value, "unavailable", "broker publication is unavailable"));
        return;
    }
    if operation == "broker.shutdown" {
        let mut accepted = Map::new();
        accepted.insert("accepted".into(), json!(true));
        send(response_frame(id_value, crate::ok_reply(Value::Object(accepted))));
        shared.shutdown_requested.store(true, Ordering::SeqCst);
        let broker = Arc::clone(broker);
        tokio::spawn(async move {
            tokio::time::sleep(STOP_AFTER_SHUTDOWN).await;
            broker.stop(StopRequest::ShutdownRequest).await;
        });
        return;
    }
    let reply = dispatch::handle_request(broker, operation, input, idempotency_key).await;
    send(response_frame(id_value, reply));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_param_reads_the_first_decoded_token() {
        assert_eq!(token_param("/?token=abc").as_deref(), Some("abc"));
        assert_eq!(token_param("/?x=1&token=a%62c&token=zzz").as_deref(), Some("abc"));
        assert_eq!(token_param("/?token=").as_deref(), Some(""));
        assert_eq!(token_param("/").as_deref(), None);
        assert_eq!(token_param("/?tokens=abc").as_deref(), None);
    }

    #[test]
    fn token_comparison() {
        assert!(token_matches("abc", Some("abc")));
        assert!(!token_matches("abc", Some("abd")));
        assert!(!token_matches("abc", None));
        assert!(!token_matches("abc", Some("")));
    }

    #[test]
    fn operation_set_has_the_twenty_one_original_names() {
        let unique: std::collections::HashSet<_> = OPERATIONS.iter().collect();
        assert_eq!(unique.len(), 21);
        assert!(OPERATIONS.contains(&"broker.diagnostics") && OPERATIONS.contains(&"session.revise") && OPERATIONS.contains(&"task.dag"));
    }
}

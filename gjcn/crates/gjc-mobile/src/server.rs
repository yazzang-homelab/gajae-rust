//! WebSocket 문. 연결 하나가 폰 하나다. 원본 `bridge/src/server.ts`.
//!
//! 1. 텍스트 프레임 `hello` → 텍스트 프레임 `welcome`(또는 `error` 뒤 닫기)
//! 2. 그 뒤는 바이너리 프레임만. 프레임마다 [`FrameCipher`]로 봉인하고, 내용은 JSON이다:
//!    - 폰 → 브리지 `{id, m, p}` 요청
//!    - 브리지 → 폰 `{id, r}` 또는 `{id, e}` 응답
//!    - 브리지 → 폰 `{ev, p}` 이벤트
//!
//! 허브에는 폰의 첫 프레임이 풀린 뒤(키 확인)에야 붙인다. 두 정적 키가 증명되기 전에는 세션에 관한 것이 호스트를 떠나지 않는다.
//!
//! HTTP: `GET /health`, 데모 호스트에서만 `GET /offer`·`GET /privacy`, `/ws`는 업그레이드. 그 밖은 404.
//!
//! 원본과 다른 점:
//! - HTTP 요청은 하나 답하고 연결을 닫는다(`connection: close`). 원본(Bun)은 keep-alive다.
//! - 유휴 연결: 60초마다 ping을 보내고, 240초 동안 아무것도 오지 않으면 연결을 끊는다(원본은 Bun의 `idleTimeout: 240`,
//!   `sendPings: true`).
//! - 상태 파일을 읽지 못하거나 키를 만들지 못하면 로그를 남기고 1011로 닫는다(원본은 처리기 밖으로 예외가 나간다).
//! - 풀린 프레임이 UTF-8이 아니면 `decrypt_failed`로 닫는다(원본은 대체 문자로 바꿔 JSON으로 읽는다).

use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::spawn_local;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use crate::acp::first_utf16_units;
use crate::crypto::{FrameCipher, KeyPair, random};
use crate::handshake::{
    CLOSE_DEVICE_REVOKED, CLOSE_HANDSHAKE_TIMEOUT, CLOSE_HELLO_REJECTED, CLOSE_PROTOCOL, CODE_BAD_HELLO, CODE_PAIRING_INVALID, HANDSHAKE_TIMEOUT_MS, REASON_BINARY_REQUIRED, REASON_DECRYPT_FAILED,
    REASON_DEVICE_REVOKED, REASON_HANDSHAKE_TIMEOUT, Verdict, device_still_paired, error_json, judge_hello, mark_open,
};
use crate::hub::{Hub, HubClient, Log};
use crate::offer::demo_offer_url;
use crate::router::Router;
use crate::rpc::RpcError;
use crate::state::{Home, HostIdentity, js_string, js_truthy};
use crate::uploads::UploadStore;
use crate::util::{now_ms, uuid_v4};

/// 어느 쪽이든 받는 가장 큰 프레임(앱의 iOS `maximumMessageSize`도 같은 32 MiB다). `server.ts:29`.
pub const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
/// 봉인된 프레임에서 JSON 둘레의 카운터와 태그 자리. `server.ts:31`.
const SEAL_OVERHEAD_BYTES: usize = 64;
/// 이보다 느린 RPC는 로그에 남긴다. `server.ts:34`.
const SLOW_RPC_MS: u128 = 5_000;
/// 아무것도 오지 않는 연결을 끊기까지. 원본 `idleTimeout: 240`.
const IDLE_TIMEOUT: Duration = Duration::from_secs(240);
const PING_EVERY: Duration = Duration::from_secs(60);
/// HTTP 요청 머리를 기다리는 시간과 그 최대 크기.
const HEAD_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_HEAD_BYTES: usize = 64 * 1024;
/// 닫는 인사를 마무리하는 시간.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// 내부 오류로 닫을 때의 코드(RFC 6455).
const CLOSE_INTERNAL: u16 = 1011;

fn mib(bytes: usize) -> String {
    // 표시용이라 정밀도 손실은 문제되지 않는다.
    #[allow(clippy::cast_precision_loss)]
    let value = bytes as f64 / (1024.0 * 1024.0);
    format!("{value:.1}MiB")
}

/// 실패한 폰 RPC의 로그 한 줄. gjc는 에이전트 실패 대부분을 `-32603 Internal error`로 알리고 실패의 종류를 `data.code`에
/// 적으므로, 그 식별자(`[A-Za-z0-9_.-]{1,64}`)가 줄에 들어간다. `data.details`는 넣지 않는다(사용자 입력을 인용할 수 있는
/// 자유 글이다). 메서드, 코드, 문구뿐이다: 프롬프트 글과 파일 바이트는 로그에 닿지 않는다. `server.ts:44-48`.
pub fn rpc_failure_line(method: &str, code: i64, ms: u128, message: &str, data: Option<&Value>) -> String {
    let kind = data.and_then(|data| data.get("code")).and_then(Value::as_str);
    let detail = match kind {
        Some(kind) if !kind.is_empty() && kind.len() <= 64 && kind.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c)) => format!(" ({kind})"),
        _ => String::new(),
    };
    format!("rpc {method} failed {code}{detail} {ms}ms: {}", first_utf16_units(message, 300))
}

/// 데모 호스트 설정: `GET /offer`가 다시 쓸 수 있는 페어링 링크를 내주고(앱의 "데모로 체험"), `GET /privacy`가 스토어
/// 등록용 개인정보 처리방침을 준다. `server.ts:67-69`.
#[derive(Debug, Clone)]
pub struct DemoOptions {
    /// 링크에 넣을 공개 엔드포인트(`wss://…/ws`).
    pub endpoint: String,
    /// 오퍼의 호스트 이름.
    pub host_name: String,
    /// `GET /privacy`로 줄 HTML 파일. 없으면 404.
    pub privacy_file: Option<PathBuf>,
}

/// 서버 설정. `server.ts:60-70`.
pub struct ServerOptions {
    pub home: Home,
    /// 호스트 신원. 부르는 쪽이 문을 열기 전에 읽어 둔다(없으면 그때 만들어진다): 포트를 알린 뒤에 만들면, 같은 상태
    /// 디렉터리를 보는 다른 프로세스(`pair`)가 그 사이에 또 하나를 만들 수 있다. 원본도 서버를 띄울 때 읽는다(`server.ts:75`).
    pub host: HostIdentity,
    pub hub: Hub,
    pub uploads: UploadStore,
    pub log: Log,
    pub demo: Option<DemoOptions>,
}

struct Shared {
    home: Home,
    host: HostIdentity,
    router: Router,
    log: Log,
    demo: Option<DemoOptions>,
}

/// 프레임 한도 안에 드는가. 폰은 한도를 넘는 프레임에서 연결을 끊고 같은 프레임으로 다시 걸어 온다(2026-11-08 pve1:
/// 0.55초 간격으로 32번). 그래서 넘는 것은 나가지 않는다: 그만한 이벤트는 건너뛰고, 그만한 답은 `response_too_large`
/// 오류가 된다. `server.ts:82`.
fn fits_frame(body: &[u8]) -> bool {
    body.len() <= MAX_FRAME_BYTES - SEAL_OVERHEAD_BYTES
}

/// 주소에 묶는다. 포트 0이면 빈 포트를 고른다.
pub async fn bind(hostname: &str, port: u16) -> std::io::Result<TcpListener> {
    TcpListener::bind((hostname, port)).await
}

/// 연결을 받는다. 돌아오지 않는다(받기가 실패해도 잠깐 쉬고 계속한다). `LocalSet` 안에서 불러야 한다.
pub async fn serve(listener: TcpListener, options: ServerOptions) {
    let shared = Rc::new(Shared { home: options.home, host: options.host, router: Router::new(options.hub, options.uploads), log: options.log, demo: options.demo });
    loop {
        match listener.accept().await {
            Ok((stream, _peer)) => {
                let shared = shared.clone();
                spawn_local(async move { connection(shared, stream).await });
            }
            Err(error) => {
                (shared.log)(&format!("accept failed: {error}"));
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

// ── HTTP ─────────────────────────────────────────────────────────────────────

struct Request {
    path: String,
    headers: HashMap<String, String>,
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// 요청 머리(빈 줄까지)를 읽는다. 돌려주는 것은 머리와, 같이 읽힌 그 뒤의 바이트.
async fn read_head(stream: &mut TcpStream) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    loop {
        if let Some(end) = find(&buffer, b"\r\n\r\n") {
            let rest = buffer.split_off(end + 4);
            return Some((buffer, rest));
        }
        if buffer.len() > MAX_HEAD_BYTES {
            return None;
        }
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(chunk.get(..read)?);
    }
}

fn parse_request(head: &[u8]) -> Option<Request> {
    let text = std::str::from_utf8(head).ok()?;
    let mut lines = text.split("\r\n");
    let mut request_line = lines.next()?.split_ascii_whitespace();
    let (_method, target) = (request_line.next()?, request_line.next()?);
    // 절대 URL 꼴(`http://host/path`)도 경로만 본다.
    let target = match target.find("://") {
        Some(scheme_end) => {
            let after = target.get(scheme_end + 3..)?;
            after.find('/').map_or("/", |slash| after.get(slash..).unwrap_or("/"))
        }
        None => target,
    };
    let path = target.split(['?', '#']).next()?.to_string();
    let headers = lines.filter_map(|line| line.split_once(':')).map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string())).collect();
    Some(Request { path, headers })
}

async fn respond(stream: &mut TcpStream, status: &str, content_type: &str, extra: &str, body: &[u8]) {
    let head = format!("HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\n{extra}connection: close\r\n\r\n", body.len());
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.shutdown().await;
}

const TEXT: &str = "text/plain;charset=utf-8";
const JSON: &str = "application/json;charset=utf-8";

/// 업그레이드 요청이면 `Sec-WebSocket-Accept` 값을 준다.
fn upgrade_key(request: &Request) -> Option<String> {
    let header = |name: &str| request.headers.get(name).map(String::as_str);
    let upgrade = header("upgrade")?.eq_ignore_ascii_case("websocket");
    let connection = header("connection")?.split(',').any(|token| token.trim().eq_ignore_ascii_case("upgrade"));
    let version = header("sec-websocket-version")? == "13";
    let key = header("sec-websocket-key")?;
    (upgrade && connection && version && !key.is_empty()).then(|| derive_accept_key(key.as_bytes()))
}

async fn connection(shared: Rc<Shared>, mut stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    let Ok(Some((head, rest))) = tokio::time::timeout(HEAD_TIMEOUT, read_head(&mut stream)).await else { return };
    let Some(request) = parse_request(&head) else {
        respond(&mut stream, "400 Bad Request", TEXT, "", b"bad request").await;
        return;
    };
    match (request.path.as_str(), &shared.demo) {
        ("/health", _) => {
            let body = json!({"ok": true, "hostId": shared.host.host_id}).to_string();
            respond(&mut stream, "200 OK", JSON, "", body.as_bytes()).await;
        }
        ("/privacy", Some(demo)) => match demo.privacy_file.as_ref().and_then(|file| std::fs::read(file).ok()) {
            Some(html) => respond(&mut stream, "200 OK", "text/html; charset=utf-8", "", &html).await,
            None => respond(&mut stream, "404 Not Found", TEXT, "", b"not found").await,
        },
        ("/offer", Some(demo)) => match demo_offer_url(&shared.home, &demo.endpoint, &demo.host_name, now_ms()) {
            Ok(url) => respond(&mut stream, "200 OK", JSON, "cache-control: no-store\r\n", json!({"url": url}).to_string().as_bytes()).await,
            Err(error) => {
                (shared.log)(&format!("demo offer failed: {error}"));
                respond(&mut stream, "500 Internal Server Error", TEXT, "", b"internal error").await;
            }
        },
        ("/ws", _) => {
            let Some(accept) = upgrade_key(&request) else {
                respond(&mut stream, "426 Upgrade Required", TEXT, "", b"upgrade required").await;
                return;
            };
            let head = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n");
            if stream.write_all(head.as_bytes()).await.is_err() {
                return;
            }
            let config = WebSocketConfig::default().max_message_size(Some(MAX_FRAME_BYTES)).max_frame_size(Some(MAX_FRAME_BYTES));
            let socket = WebSocketStream::from_partially_read(stream, rest, Role::Server, Some(config)).await;
            phone(shared, socket).await;
        }
        _ => respond(&mut stream, "404 Not Found", TEXT, "", b"not found").await,
    }
}

// ── 폰 연결 ──────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Hello,
    Confirming,
    Open,
}

/// 연결이 끝난 까닭.
enum End {
    /// 브리지가 닫는다(코드, 이유).
    Ours(u16, String),
    /// 폰이 닫았다(코드, 이유).
    Peer(u16, String),
    /// 닫는 인사 없이 끊겼다.
    Lost,
}

struct Conn {
    id: String,
    phase: Phase,
    cipher: Option<FrameCipher>,
    device_key: Option<String>,
    /// 폰에 보낼 봉인 전 JSON. RPC 답과 허브의 이벤트가 여기로 온다.
    outbox: mpsc::UnboundedSender<Rc<[u8]>>,
}

fn short(device_key: &str) -> String {
    first_utf16_units(device_key, 8)
}

async fn send(socket: &mut WebSocketStream<TcpStream>, message: Message) -> bool {
    matches!(tokio::time::timeout(IDLE_TIMEOUT, socket.send(message)).await, Ok(Ok(())))
}

async fn phone(shared: Rc<Shared>, mut socket: WebSocketStream<TcpStream>) {
    let Ok(id) = uuid_v4() else { return };
    let (outbox, mut outgoing) = mpsc::unbounded_channel::<Rc<[u8]>>();
    let mut conn = Conn { id, phase: Phase::Hello, cipher: None, device_key: None, outbox };
    let handshake = tokio::time::sleep(Duration::from_millis(HANDSHAKE_TIMEOUT_MS));
    tokio::pin!(handshake);
    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + PING_EVERY, PING_EVERY);
    let mut heard = Instant::now();

    let end = loop {
        tokio::select! {
            incoming = socket.next() => {
                heard = Instant::now();
                let step = match incoming {
                    None | Some(Err(WsError::ConnectionClosed | WsError::AlreadyClosed | WsError::Io(_))) => Some(End::Lost),
                    // 한도를 넘는 프레임 등 규약 위반.
                    Some(Err(WsError::Capacity(_))) => Some(End::Ours(1009, String::new())),
                    Some(Err(_)) => Some(End::Ours(1002, String::new())),
                    Some(Ok(Message::Close(frame))) => Some(frame.map_or_else(|| End::Peer(1005, String::new()), |frame| End::Peer(u16::from(frame.code), frame.reason.to_string()))),
                    Some(Ok(Message::Text(text))) => on_text(&shared, &mut conn, &mut socket, text.as_str()).await,
                    Some(Ok(Message::Binary(frame))) => on_binary(&shared, &mut conn, &mut socket, &frame).await,
                    Some(Ok(_)) => None,
                };
                if let Some(end) = step {
                    break end;
                }
            }
            body = outgoing.recv() => {
                // 보내는 쪽(`conn.outbox`)을 이 함수가 쥐고 있으므로 닫히지 않는다.
                let Some(body) = body else { continue };
                if conn.phase != Phase::Open {
                    continue;
                }
                let Some(cipher) = conn.cipher.as_mut() else { continue };
                match cipher.seal(&body) {
                    Ok(sealed) => {
                        if !send(&mut socket, Message::binary(sealed)).await {
                            break End::Lost;
                        }
                    }
                    Err(error) => {
                        (shared.log)(&format!("sealing a frame failed: {error}"));
                        break End::Ours(CLOSE_INTERNAL, String::new());
                    }
                }
            }
            () = &mut handshake, if conn.phase != Phase::Open => break End::Ours(CLOSE_HANDSHAKE_TIMEOUT, REASON_HANDSHAKE_TIMEOUT.to_string()),
            _ = ping.tick() => {
                if heard.elapsed() > IDLE_TIMEOUT || !send(&mut socket, Message::Ping(Vec::new().into())).await {
                    break End::Lost;
                }
            }
        }
    };

    let (code, reason) = match end {
        End::Ours(code, reason) => {
            let frame = CloseFrame { code: CloseCode::from(code), reason: reason.clone().into() };
            // 닫는 프레임을 보내고 폰의 답(또는 끊김)을 기다린다.
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, async {
                if socket.close(Some(frame)).await.is_ok() {
                    while let Some(Ok(_)) = socket.next().await {}
                }
            })
            .await;
            (code, reason)
        }
        End::Peer(code, reason) => {
            // 받은 닫기에 대한 답을 내보낸다.
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, async { while let Some(Ok(_)) = socket.next().await {} }).await;
            (code, reason)
        }
        End::Lost => (1006, String::new()),
    };
    // 누가 닫았는지가 앱이 고른 끊기(1000으로 닫는다. 예: 한도를 넘는 프레임)와 끊긴 망(1006), 브리지 자신의 44xx를 가른다.
    // 이유는 상대가 준 것이고 키를 증명하기 전일 수도 있다: 로그 줄을 더하지 못하게 따옴표로 싼다.
    if let Some(device_key) = &conn.device_key {
        let reason = if reason.is_empty() { String::new() } else { format!(" reason={}", Value::String(reason)) };
        (shared.log)(&format!("disconnected device={} code={code}{reason}", short(device_key)));
    }
    shared.router.hub.detach(&conn.id);
    if let Err(error) = shared.router.uploads.borrow_mut().abort_owner(&conn.id) {
        (shared.log)(&format!("dropping uploads of a closed connection failed: {}", error.message));
    }
}

async fn fail(socket: &mut WebSocketStream<TcpStream>, code: &str, message: &str) -> Option<End> {
    if !send(socket, Message::text(error_json(code, message))).await {
        return Some(End::Lost);
    }
    Some(End::Ours(CLOSE_HELLO_REJECTED, code.to_string()))
}

async fn on_text(shared: &Rc<Shared>, conn: &mut Conn, socket: &mut WebSocketStream<TcpStream>, text: &str) -> Option<End> {
    if conn.phase != Phase::Hello {
        return Some(End::Ours(CLOSE_PROTOCOL, REASON_BINARY_REQUIRED.to_string()));
    }
    let (server_eph, server_nonce) = match (KeyPair::generate(), random::<16>()) {
        (Ok(eph), Ok(nonce)) => (eph, nonce),
        _ => {
            (shared.log)("handshake failed: no randomness");
            return Some(End::Ours(CLOSE_INTERNAL, String::new()));
        }
    };
    // 로그에 쓸 것만 따로 본다(판정은 `judge_hello`가 한다).
    let hello = serde_json::from_str::<Value>(text).ok();
    let pairing = hello.as_ref().and_then(|hello| hello.get("pairing")).is_some_and(js_truthy);
    match judge_hello(text, &shared.home, &shared.host, now_ms(), &server_eph, &server_nonce) {
        Ok(Verdict::Accepted(accepted)) => {
            if pairing {
                let name = hello.as_ref().and_then(|hello| hello.get("name")).filter(|name| !name.is_null()).map(js_string).unwrap_or_default();
                (shared.log)(&format!("paired device={} name={name}", short(&accepted.device_key)));
            }
            conn.cipher = Some(accepted.cipher());
            conn.device_key = Some(accepted.device_key);
            conn.phase = Phase::Confirming;
            if !send(socket, Message::text(accepted.welcome)).await {
                return Some(End::Lost);
            }
            None
        }
        Ok(Verdict::Rejected(rejection)) => {
            if rejection.code == CODE_PAIRING_INVALID {
                let device = hello.as_ref().and_then(|hello| hello.get("deviceKey")).and_then(Value::as_str).unwrap_or_default();
                (shared.log)(&format!("pairing rejected device={}", short(device)));
            }
            fail(socket, rejection.code, rejection.message).await
        }
        Err(error) => {
            (shared.log)(&format!("handshake failed: {error}"));
            Some(End::Ours(CLOSE_INTERNAL, String::new()))
        }
    }
}

async fn on_binary(shared: &Rc<Shared>, conn: &mut Conn, socket: &mut WebSocketStream<TcpStream>, frame: &[u8]) -> Option<End> {
    if conn.phase == Phase::Hello {
        return fail(socket, CODE_BAD_HELLO, "hello must be a text frame").await;
    }
    let (Some(cipher), Some(device_key)) = (conn.cipher.as_mut(), conn.device_key.as_deref()) else {
        return Some(End::Ours(CLOSE_INTERNAL, String::new()));
    };
    let Some(message) = cipher.open(frame).ok().and_then(|plain| serde_json::from_slice::<Value>(&plain).ok()) else {
        return Some(End::Ours(CLOSE_PROTOCOL, REASON_DECRYPT_FAILED.to_string()));
    };
    // 해제(`revoke`)는 그 기기의 다음 프레임부터 듣는다.
    match device_still_paired(&shared.home, device_key) {
        Ok(true) => {}
        Ok(false) => return Some(End::Ours(CLOSE_DEVICE_REVOKED, REASON_DEVICE_REVOKED.to_string())),
        Err(error) => {
            (shared.log)(&format!("reading devices failed: {error}"));
            return Some(End::Ours(CLOSE_INTERNAL, String::new()));
        }
    }
    if conn.phase == Phase::Confirming {
        conn.phase = Phase::Open;
        if let Err(error) = mark_open(&shared.home, device_key, now_ms()) {
            (shared.log)(&format!("recording the device's last connection failed: {error}"));
        }
        shared.router.hub.attach(client_for(shared, conn, device_key));
        (shared.log)(&format!("connected device={}", short(device_key)));
    }
    let (Some(id), Some(method)) = (message.get("id").filter(|id| id.is_number()).cloned(), message.get("m").and_then(Value::as_str)) else { return None };
    let (shared, client_id, method, outbox) = (shared.clone(), conn.id.clone(), method.to_string(), conn.outbox.clone());
    spawn_local(async move {
        let started = Instant::now();
        let params = message.get("p");
        let outcome = match shared.router.dispatch(&client_id, &method, params).await {
            Ok(reply) => {
                let body = format!("{{\"id\":{id},\"r\":{}}}", reply.into_text()).into_bytes();
                if fits_frame(&body) {
                    Ok(body)
                } else {
                    Err(RpcError::with_data(
                        -32030,
                        format!("응답이 너무 커서({}) 폰으로 보낼 수 없습니다. 한도는 {}입니다.", mib(body.len()), mib(MAX_FRAME_BYTES)),
                        json!({"code": "response_too_large", "bytes": body.len(), "limit": MAX_FRAME_BYTES}),
                    ))
                }
            }
            Err(error) => Err(error),
        };
        let ms = started.elapsed().as_millis();
        match outcome {
            Ok(body) => {
                let _ = outbox.send(Rc::from(body));
                if ms >= SLOW_RPC_MS {
                    (shared.log)(&format!("slow rpc {method} {ms}ms"));
                }
            }
            Err(error) => {
                (shared.log)(&rpc_failure_line(&method, error.code, ms, &error.message, error.data.as_ref()));
                let mut failure = serde_json::Map::new();
                failure.insert("code".into(), Value::from(error.code));
                failure.insert("message".into(), Value::String(error.message));
                if let Some(data) = error.data {
                    failure.insert("data".into(), data);
                }
                let body = json!({"id": id, "e": failure}).to_string().into_bytes();
                if fits_frame(&body) {
                    let _ = outbox.send(Rc::from(body));
                } else {
                    (shared.log)(&format!("skipped reply id={id}: {} bytes over the {MAX_FRAME_BYTES}-byte frame limit", body.len()));
                }
            }
        }
    });
    None
}

/// 허브가 이 연결에 이벤트를 보내는 길. `server.ts:320-322`.
fn client_for(shared: &Rc<Shared>, conn: &Conn, device_key: &str) -> HubClient {
    let (outbox, log) = (conn.outbox.clone(), shared.log.clone());
    HubClient {
        id: conn.id.clone(),
        device: Some(device_key.to_string()),
        deliver: Rc::new(move |event: &str, session_id: Option<&str>, body: &Rc<[u8]>| {
            if fits_frame(body) {
                let _ = outbox.send(body.clone());
            } else {
                log(&format!("skipped event {event} session={}: {} bytes over the {MAX_FRAME_BYTES}-byte frame limit", session_id.unwrap_or("-"), body.len()));
            }
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 실패_로그는_종류_식별자만_싣고_문구를_300자에서_자른다() {
        assert_eq!(rpc_failure_line("session.open", -32603, 12, "Internal error", Some(&json!({"code": "prompt_failed", "details": "비밀"}))), "rpc session.open failed -32603 (prompt_failed) 12ms: Internal error");
        assert_eq!(rpc_failure_line("ping", -32601, 0, "unknown", Some(&json!({"code": "줄\n바꿈"}))), "rpc ping failed -32601 0ms: unknown", "식별자 꼴이 아닌 종류는 싣지 않는다");
        assert_eq!(rpc_failure_line("ping", -32601, 0, "unknown", Some(&json!({"code": 7}))), "rpc ping failed -32601 0ms: unknown");
        let long = "가".repeat(400);
        let line = rpc_failure_line("m", 1, 2, &long, None);
        assert_eq!(line, format!("rpc m failed 1 2ms: {}", "가".repeat(300)));
    }

    #[test]
    fn 요청_머리에서_경로와_머리글을_읽고_업그레이드_키를_만든다() {
        let request = parse_request(b"GET /ws?x=1 HTTP/1.1\r\nHost: a\r\nUpgrade: WebSocket\r\nConnection: keep-alive, Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n").unwrap(); // gitleaks:allow (RFC 6455의 예시 값 "the sample nonce")
        assert_eq!(request.path, "/ws");
        // RFC 6455 1.3절의 예.
        assert_eq!(upgrade_key(&request).as_deref(), Some("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));
        let plain = parse_request(b"GET http://host:1/health#top HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
        assert_eq!(plain.path, "/health");
        assert!(upgrade_key(&plain).is_none(), "업그레이드 머리글이 없으면 426으로 답한다");
        assert!(parse_request(b"\r\n\r\n").is_none());
    }

    #[test]
    fn 한도는_봉인_여유를_뺀_크기다() {
        assert!(fits_frame(&vec![0u8; MAX_FRAME_BYTES - 64]));
        assert!(!fits_frame(&vec![0u8; MAX_FRAME_BYTES - 63]));
        assert_eq!(mib(MAX_FRAME_BYTES), "32.0MiB");
        assert_eq!(mib(29_569_843), "28.2MiB");
    }
}

//! 시험용 가짜 디스코드. `fake-discord <포트>`로 띄우면 HTTP(REST)는 `<포트>`, 게이트웨이(WS)는 `<포트>+1`에서 받는다.
//!
//! - 봇이 부르는 REST 경로에 그럴듯한 답을 주고, 호출을 순서대로 기록한다(`typing` 제외).
//! - `POST /_inject`의 본문 `{"t": ..., "d": ...}`을 게이트웨이로 붙은 봇에게 이벤트로 넘긴다.
//!   `MESSAGE_CREATE`는 채널의 메시지 기록에도 넣는다.
//! - `POST /_history`의 본문 `{"message": {…}}`: 메시지를 채널 기록에만 넣고 게이트웨이로는 보내지 않는다(봇이 붙어 있지 않던 동안 온 글 흉내).
//!   `{"clear": true}`를 주면 그 전에 기록을 비운다.
//! - `GET /channels/<id>/messages?after=<id>&limit=<n>`: 기록에서 id가 `after`보다 큰 것을 `after`에 가까운 것부터 n개 골라 최근 것부터 돌려준다.
//!   `after`가 없으면 가장 최근 n개. id가 수가 아닌 메시지는 뺀다. 봇이 올린 메시지는 기록에 넣지 않는다.
//! - `GET /_log`는 지금까지의 기록을 JSON 배열로 돌려준다. 원소는 `{n, method, path, body}`.
//! - `POST /_limit`의 본문 `{"count": N, "retry_after": 초}`: 다음 N번의 메시지 올리기(`POST …/messages`)를
//!   429와 `retry_after`로 거절한다(채널 속도 제한 흉내). 거절한 호출은 기록에 `"status": 429`를 붙인다.
//! - `POST /_file`의 본문 `{"path": "/attachments/…", "hex": "<16진수 내용>"}`: 그 경로의 `GET`에 그 내용을 돌려준다(첨부 파일 CDN 흉내).
//!   `{"path": …, "status": 404}`를 주면 그 경로의 `GET`을 그 상태로 거절한다. 파일 받기는 기록에 `{method: "GET", path}`로 남는다.
//!
//! - 파일을 붙인 메시지(`multipart/form-data`)는 기록의 `body`에 `payload_json`의 필드와 `_files`
//!   (`[{field, filename, content_type, size, sha256}]`)로 남긴다.
//! - `POST /_limit`에 `"status": 413`을 주면 속도 제한 대신 그 상태로 거절한다(파일이 너무 클 때 흉내).
//!
//! 실제 디스코드의 본문 검증(길이 한도, 필드 규칙)은 흉내 내지 않는다. 그것은 실제 API로 따로 확인한다.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tungstenite::Message;

struct Request {
    method: String,
    path: String,
    body: Value,
}

fn read_request(stream: &mut TcpStream) -> Option<Request> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(chunk.get(..n)?);
    };
    let head = String::from_utf8_lossy(buf.get(..head_end)?).to_string();
    let mut first = head.split("\r\n").next()?.split(' ');
    let (method, path) = (first.next()?.to_string(), first.next()?.to_string());
    let header = |name: &str| head.split("\r\n").skip(1).filter_map(|l| l.split_once(':')).find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim().to_string());
    let length: usize = header("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    let content_type = header("content-type").unwrap_or_default();
    while buf.len() < head_end + length {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(chunk.get(..n)?);
    }
    let raw = buf.get(head_end..head_end + length)?;
    let body = form_body(&content_type, raw).unwrap_or_else(|| serde_json::from_slice(raw).unwrap_or(Value::Null));
    Some(Request { method, path, body })
}

/// `multipart/form-data` 본문을 기록용 JSON으로 바꾼다. 글 필드는 그대로(`payload_json`은 풀어서 합친다), 파일은 `_files`에
/// `{field, filename, content_type, size, sha256}`로 남긴다.
fn form_body(content_type: &str, bytes: &[u8]) -> Option<Value> {
    use sha2::Digest as _;
    let mut body = serde_json::Map::new();
    let mut files = Vec::new();
    for part in gjc_bridge::multipart::decode(content_type, bytes)? {
        match part.filename {
            Some(filename) => {
                let sha256: String = sha2::Sha256::digest(&part.bytes).iter().map(|b| format!("{b:02x}")).collect();
                files.push(json!({"field": part.name, "filename": filename, "content_type": part.content_type, "size": part.bytes.len(), "sha256": sha256}));
            }
            None if part.name == "payload_json" => {
                if let Ok(Value::Object(fields)) = serde_json::from_slice::<Value>(&part.bytes) {
                    body.extend(fields);
                }
            }
            None => {
                body.insert(part.name, Value::String(String::from_utf8_lossy(&part.bytes).into_owned()));
            }
        }
    }
    body.insert("_files".into(), Value::Array(files));
    Some(Value::Object(body))
}

fn respond(stream: &mut TcpStream, status: u16, body: Option<&Value>) {
    let text = body.map(Value::to_string).unwrap_or_default();
    let reason = match status {
        204 => "No Content",
        429 => "Too Many Requests",
        413 => "Payload Too Large",
        404 => "Not Found",
        _ => "OK",
    };
    let _ = write!(stream, "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}", text.len());
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len() / 2).map(|i| u8::from_str_radix(text.get(i * 2..i * 2 + 2)?, 16).ok()).collect()
}

fn respond_bytes(stream: &mut TcpStream, bytes: &[u8]) {
    let _ = write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: application/octet-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", bytes.len());
    let _ = stream.write_all(bytes);
}

fn serve_http(listener: &TcpListener, gateway_port: u16, log: &Arc<Mutex<Vec<Value>>>, inject: &Sender<Value>) {
    let mut message_seq = 0u64;
    // 첨부 파일: 경로 → 내용(또는 거절할 상태).
    let mut files: HashMap<String, Result<Vec<u8>, u16>> = HashMap::new();
    // 앞으로 거절할 메시지 올리기 횟수와 그때 돌려줄 대기 시간(초).
    let (mut limited, mut retry_after, mut refuse_status) = (0u64, 1.0f64, 429u16);
    // 채널의 메시지 기록(사용자가 쓴 것).
    let mut history: Vec<Value> = Vec::new();
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let Some(request) = read_request(&mut stream) else { continue };
        let (method, path) = (request.method.as_str(), request.path.as_str());
        if path == "/_inject" {
            if request.body.get("t").and_then(Value::as_str) == Some("MESSAGE_CREATE") {
                history.extend(request.body.get("d").cloned());
            }
            let _ = inject.send(request.body);
            respond(&mut stream, 204, None);
            continue;
        }
        if path == "/_history" {
            if request.body.get("clear").and_then(Value::as_bool) == Some(true) {
                history.clear();
            }
            history.extend(request.body.get("message").cloned());
            respond(&mut stream, 204, None);
            continue;
        }
        if path == "/_log" {
            let snapshot = log.lock().map(|l| Value::Array(l.clone())).unwrap_or(Value::Null);
            respond(&mut stream, 200, Some(&snapshot));
            continue;
        }
        if path == "/_file" {
            let target = request.body.get("path").and_then(Value::as_str).unwrap_or_default().to_string();
            let content = match request.body.get("status").and_then(Value::as_u64) {
                Some(status) => Err(u16::try_from(status).unwrap_or(500)),
                None => Ok(request.body.get("hex").and_then(Value::as_str).and_then(unhex).unwrap_or_default()),
            };
            files.insert(target, content);
            respond(&mut stream, 204, None);
            continue;
        }
        if method == "GET" && let Some(content) = files.get(path) {
            if let Ok(mut l) = log.lock() {
                let n = l.len();
                l.push(json!({"n": n, "method": method, "path": path, "body": Value::Null}));
            }
            match content {
                Ok(bytes) => respond_bytes(&mut stream, bytes),
                Err(status) => respond(&mut stream, *status, None),
            }
            continue;
        }
        if path == "/_limit" {
            limited = request.body.get("count").and_then(Value::as_u64).unwrap_or(0);
            retry_after = request.body.get("retry_after").and_then(Value::as_f64).unwrap_or(1.0);
            refuse_status = request.body.get("status").and_then(Value::as_u64).and_then(|s| u16::try_from(s).ok()).unwrap_or(429);
            respond(&mut stream, 204, None);
            continue;
        }
        // 413은 파일을 붙인 메시지만 거절한다.
        let refuse = limited > 0 && method == "POST" && path.ends_with("/messages") && (refuse_status == 429 || request.body.get("_files").is_some());
        let record = !path.ends_with("/typing");
        if record && let Ok(mut l) = log.lock() {
            let n = l.len();
            let mut entry = json!({"n": n, "method": method, "path": path, "body": request.body});
            if let (true, Some(obj)) = (refuse, entry.as_object_mut()) {
                obj.insert("status".into(), json!(refuse_status));
            }
            l.push(entry);
        }
        if refuse {
            limited -= 1;
            match refuse_status {
                429 => respond(&mut stream, 429, Some(&json!({"message": "You are being rate limited.", "retry_after": retry_after, "global": false}))),
                status => respond(&mut stream, status, Some(&json!({"message": "Request entity too large", "code": 40005}))),
            }
            continue;
        }
        let (route, query) = path.split_once('?').unwrap_or((path, ""));
        let reply = match (method, route) {
            ("GET", p) if p.ends_with("/messages") => Some(messages_page(&history, query)),
            ("GET", "/users/@me") => Some(json!({"id": "bot1", "username": "fake"})),
            ("GET", "/applications/@me") => Some(json!({"id": "app1"})),
            ("POST", "/users/@me/channels") => Some(json!({"id": "dm1", "type": 1})),
            ("GET", "/gateway/bot") => Some(json!({"url": format!("ws://127.0.0.1:{gateway_port}")})),
            ("PUT", p) if p.ends_with("/commands") => Some(request.body.clone()),
            ("POST", p) if p.ends_with("/messages") => {
                message_seq += 1;
                Some(json!({"id": format!("m{message_seq}")}))
            }
            ("PATCH", _) => Some(json!({})),
            _ => None,
        };
        match reply {
            Some(body) => respond(&mut stream, 200, Some(&body)),
            None => respond(&mut stream, 204, None),
        }
    }
}

/// 메시지 조회 한 쪽. `query`는 `after=<id>&limit=<n>` 꼴이다.
fn messages_page(history: &[Value], query: &str) -> Value {
    let parameter = |key: &str| query.split('&').filter_map(|pair| pair.split_once('=')).find(|(k, _)| *k == key).and_then(|(_, v)| v.parse::<u64>().ok());
    let limit = usize::try_from(parameter("limit").unwrap_or(50)).unwrap_or(50);
    let mut numbered: Vec<(u64, &Value)> = history.iter().filter_map(|m| Some((m.get("id")?.as_str()?.parse().ok()?, m))).collect();
    numbered.sort_by_key(|(id, _)| *id);
    let mut page: Vec<&Value> = match parameter("after") {
        Some(after) => numbered.iter().filter(|(id, _)| *id > after).take(limit).map(|(_, m)| *m).collect(),
        None => numbered.iter().rev().take(limit).rev().map(|(_, m)| *m).collect(),
    };
    page.reverse();
    Value::Array(page.into_iter().cloned().collect())
}

/// 게이트웨이 연결 하나: 인사 → 인증 받기 → READY, 이후 주입된 이벤트를 넘기고 박동에 답한다.
fn serve_gateway(stream: TcpStream, inject: &Receiver<Value>) {
    let Ok(mut ws) = tungstenite::accept(stream) else { return };
    let mut seq = 1u64;
    let send = |ws: &mut tungstenite::WebSocket<TcpStream>, v: Value| ws.send(Message::text(v.to_string())).is_ok();
    if !send(&mut ws, json!({"op": 10, "d": {"heartbeat_interval": 30000}})) {
        return;
    }
    let _ = ws.get_ref().set_read_timeout(Some(Duration::from_millis(50)));
    loop {
        while let Ok(event) = inject.try_recv() {
            seq += 1;
            if !send(&mut ws, json!({"op": 0, "t": event.get("t"), "s": seq, "d": event.get("d")})) {
                return;
            }
        }
        match ws.read() {
            Ok(Message::Text(text)) => {
                let payload: Value = serde_json::from_str(text.as_str()).unwrap_or(Value::Null);
                let ok = match payload.get("op").and_then(Value::as_u64) {
                    Some(1) => send(&mut ws, json!({"op": 11})),
                    Some(2) => send(&mut ws, json!({"op": 0, "t": "READY", "s": 1, "d": {"session_id": "fake", "resume_gateway_url": Value::Null}})),
                    Some(6) => send(&mut ws, json!({"op": 0, "t": "RESUMED", "s": seq, "d": {}})),
                    _ => true,
                };
                if !ok {
                    return;
                }
            }
            Ok(Message::Close(_)) => return,
            Ok(_) => {}
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => return,
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let port: u16 = std::env::args().nth(1).ok_or("사용법: fake-discord <포트>")?.parse()?;
    let http = TcpListener::bind(("127.0.0.1", port))?;
    let gateway = TcpListener::bind(("127.0.0.1", port + 1))?;
    let log = Arc::new(Mutex::new(Vec::new()));
    let (tx, rx) = channel::<Value>();
    std::thread::spawn(move || {
        for stream in gateway.incoming().flatten() {
            serve_gateway(stream, &rx);
        }
    });
    eprintln!("fake-discord: REST 127.0.0.1:{port}, 게이트웨이 127.0.0.1:{}", port + 1);
    serve_http(&http, port + 1, &log, &tx);
    Ok(())
}

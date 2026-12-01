//! 시험용 가짜 텔레그램 Bot API. `fake-telegram <포트>`로 띄운다.
//!
//! - 봇이 부르는 `POST /bot<토큰>/<메서드>`에 그럴듯한 답을 주고, 호출을 순서대로 기록한다(`getUpdates`·`sendChatAction` 제외).
//! - `POST /_inject`의 본문(`{"message": …}`이나 `{"callback_query": …}`)에 `update_id`를 붙여 다음 `getUpdates`로 넘긴다.
//! - `GET /_log`는 지금까지의 기록을 JSON 배열로 돌려준다. 원소는 `{n, method, body}`이고 거절한 호출에는 `status`가 붙는다.
//! - `POST /_fail`의 본문 `{"count": N, "code": 코드, "description": 글, "retry_after": 초}`: 다음 N번의 `sendMessage`를
//!   그 오류로 거절한다. 429(속도 제한)와 400(서식 거절)을 흉내 낼 때 쓴다. `retry_after`는 429일 때만 싣는다.
//! - `POST /_file`의 본문 `{"file_id": "…", "hex": "<16진수 내용>"}`: 그 `file_id`의 `getFile`에 `file_path`(`files/<file_id>`)를 주고,
//!   `GET /file/bot<토큰>/files/<file_id>`에 그 내용을 돌려준다. 등록하지 않은 `file_id`의 `getFile`은 400으로 거절한다.
//!   파일 받기는 기록에 `{method: "GET file", body: {file_id}}`로 남는다.
//!
//! - 파일 올리기(`sendPhoto`·`sendDocument`, `multipart/form-data`)는 기록의 `body`에 글 필드와 `_files`
//!   (`[{field, filename, content_type, size, sha256}]`)로 남긴다.
//! - `POST /_fail`에 `"method": "sendPhoto"`를 주면 `sendMessage` 대신 그 메서드를 거절한다.
//!
//! 실제 텔레그램의 본문 검증(길이 한도, HTML 구문)은 흉내 내지 않는다. 그것은 실제 API로 따로 확인한다.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[derive(Default)]
struct State {
    log: Vec<Value>,
    /// 아직 봇이 확인하지 않은 소식.
    updates: Vec<Value>,
    next_update: i64,
    next_message: i64,
    fail_left: u64,
    fail: Value,
    /// 받을 수 있는 파일: file_id → 내용.
    files: HashMap<String, Vec<u8>>,
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len() / 2).map(|i| u8::from_str_radix(text.get(i * 2..i * 2 + 2)?, 16).ok()).collect()
}

struct Shared {
    state: Mutex<State>,
    /// 새 소식이 들어왔음을 기다리는 `getUpdates`에 알린다.
    arrived: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // 다른 스레드가 잠근 채 패닉했어도 상태는 그대로 쓴다.
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

struct Request {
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
    let path = head.split("\r\n").next()?.split(' ').nth(1)?.to_string();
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
    Some(Request { path, body })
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

fn respond(stream: &mut TcpStream, status: u64, body: &Value) {
    let text = body.to_string();
    let _ = write!(stream, "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}", text.len());
}

/// `getUpdates`: `offset` 앞의 소식은 확인된 것으로 지우고, 남은 것이 없으면 `timeout`초까지 기다린다.
fn updates(shared: &Shared, body: &Value) -> Value {
    let offset = body.get("offset").and_then(Value::as_i64).unwrap_or(0);
    let wait = Duration::from_secs(body.get("timeout").and_then(Value::as_u64).unwrap_or(0).min(50));
    let deadline = Instant::now() + wait;
    let mut state = shared.lock();
    loop {
        state.updates.retain(|u| u.get("update_id").and_then(Value::as_i64).unwrap_or(0) >= offset);
        let left = deadline.saturating_duration_since(Instant::now());
        if !state.updates.is_empty() || left.is_zero() {
            return Value::Array(state.updates.clone());
        }
        state = shared.arrived.wait_timeout(state, left).map(|(guard, _)| guard).unwrap_or_else(|e| e.into_inner().0);
    }
}

fn serve(mut stream: TcpStream, shared: &Shared) {
    let Some(request) = read_request(&mut stream) else { return };
    match request.path.as_str() {
        "/_inject" => {
            let mut state = shared.lock();
            state.next_update += 1;
            let mut update = request.body;
            if let Some(obj) = update.as_object_mut() {
                obj.insert("update_id".into(), json!(state.next_update));
            }
            state.updates.push(update);
            drop(state);
            shared.arrived.notify_all();
            return respond(&mut stream, 200, &json!({"ok": true}));
        }
        "/_log" => {
            let snapshot = Value::Array(shared.lock().log.clone());
            return respond(&mut stream, 200, &snapshot);
        }
        "/_file" => {
            let id = request.body.get("file_id").and_then(Value::as_str).unwrap_or_default().to_string();
            let bytes = request.body.get("hex").and_then(Value::as_str).and_then(unhex).unwrap_or_default();
            shared.lock().files.insert(id, bytes);
            return respond(&mut stream, 200, &json!({"ok": true}));
        }
        "/_fail" => {
            let mut state = shared.lock();
            state.fail_left = request.body.get("count").and_then(Value::as_u64).unwrap_or(0);
            state.fail = request.body;
            drop(state);
            return respond(&mut stream, 200, &json!({"ok": true}));
        }
        _ => {}
    }
    // `/file/bot<토큰>/files/<file_id>`
    if request.path.starts_with("/file/bot") {
        let id = request.path.rsplit('/').next().unwrap_or_default().to_string();
        let mut state = shared.lock();
        let n = state.log.len();
        state.log.push(json!({"n": n, "method": "GET file", "body": {"file_id": id}}));
        let Some(bytes) = state.files.get(&id).cloned() else {
            drop(state);
            return respond(&mut stream, 404, &json!({"ok": false, "error_code": 404, "description": "Not Found"}));
        };
        drop(state);
        let _ = write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: application/octet-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", bytes.len());
        let _ = stream.write_all(&bytes);
        return;
    }
    // `/bot<토큰>/<메서드>`
    let method = request.path.rsplit('/').next().unwrap_or_default().to_string();
    if method == "getUpdates" {
        let result = updates(shared, &request.body);
        return respond(&mut stream, 200, &json!({"ok": true, "result": result}));
    }
    let mut state = shared.lock();
    let refuse = state.fail_left > 0 && method == state.fail.get("method").and_then(Value::as_str).unwrap_or("sendMessage");
    if method != "sendChatAction" {
        let n = state.log.len();
        let mut entry = json!({"n": n, "method": method, "body": request.body});
        if let (true, Some(obj)) = (refuse, entry.as_object_mut()) {
            obj.insert("status".into(), state.fail.get("code").cloned().unwrap_or(json!(400)));
        }
        state.log.push(entry);
    }
    if refuse {
        state.fail_left -= 1;
        let code = state.fail.get("code").and_then(Value::as_u64).unwrap_or(400);
        let mut error = json!({"ok": false, "error_code": code, "description": state.fail.get("description").cloned().unwrap_or(json!("Bad Request"))});
        if let (429, Some(obj)) = (code, error.as_object_mut()) {
            obj.insert("parameters".into(), json!({"retry_after": state.fail.get("retry_after").cloned().unwrap_or(json!(1))}));
        }
        drop(state);
        return respond(&mut stream, code, &error);
    }
    if method == "getFile" {
        let id = request.body.get("file_id").and_then(Value::as_str).unwrap_or_default().to_string();
        let size = state.files.get(&id).map(Vec::len);
        drop(state);
        return match size {
            Some(size) => respond(&mut stream, 200, &json!({"ok": true, "result": {"file_id": id, "file_size": size, "file_path": format!("files/{id}")}})),
            None => respond(&mut stream, 400, &json!({"ok": false, "error_code": 400, "description": "Bad Request: file is too big"})),
        };
    }
    let result = match method.as_str() {
        "getMe" => json!({"id": 1, "is_bot": true, "username": "fakebot"}),
        // 올린 파일의 메시지 id는 글과 따로 매긴다(시험이 `sendMessage` 수로 글의 id를 센다).
        "sendPhoto" | "sendDocument" => json!({"message_id": 900_000 + state.log.len()}),
        "sendMessage" => {
            state.next_message += 1;
            json!({"message_id": state.next_message})
        }
        "editMessageText" => json!({"message_id": request.body.get("message_id").cloned().unwrap_or(Value::Null)}),
        _ => json!(true),
    };
    drop(state);
    respond(&mut stream, 200, &json!({"ok": true, "result": result}));
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let port: u16 = std::env::args().nth(1).ok_or("사용법: fake-telegram <포트>")?.parse()?;
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    let shared = Arc::new(Shared { state: Mutex::new(State::default()), arrived: Condvar::new() });
    eprintln!("fake-telegram: http://127.0.0.1:{port}");
    // `getUpdates`가 연결을 붙들고 기다리므로 연결마다 스레드를 쓴다.
    for stream in listener.incoming().flatten() {
        let shared = shared.clone();
        std::thread::spawn(move || serve(stream, &shared));
    }
    Ok(())
}

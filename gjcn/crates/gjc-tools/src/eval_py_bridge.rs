//! 파이썬 커널의 도구 다리(원본 `eval/py/tool-bridge.ts`): 127.0.0.1의 HTTP 서버가 `POST /v1/tool`(Bearer 능력 토큰)을 받아
//! 등록된 세션의 도구를 부른다. 파이썬 prelude의 `tool.<이름>()`이 이 길로 동기 호출한다.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use gjc_core::ToolContext;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

use crate::eval_bridge::{ToolLookup, call_session_tool};

/// 한 번의 실행 동안 등록되는 도구 세션(원본 `PyToolBridgeEntry`).
#[derive(Clone)]
pub struct Registration {
    pub session_id: String,
    pub lookup: ToolLookup,
    pub ctx: ToolContext,
    pub emit_status: Arc<dyn Fn(Value) + Send + Sync>,
}

type Registry = Arc<Mutex<HashMap<String, Registration>>>;

pub struct PyBridge {
    pub url: String,
    regs: Registry,
}

/// 등록을 거둔다(원본 `registerPyToolBridge`가 돌려주는 해제 함수).
pub struct RegGuard {
    regs: Registry,
    capability: String,
}

impl Drop for RegGuard {
    fn drop(&mut self) {
        self.regs.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&self.capability);
    }
}

impl PyBridge {
    /// 원본 `registerPyToolBridge`: 능력 토큰은 비어 있지 않고 공백이 없어야 한다.
    pub fn register(&self, capability: &str, reg: Registration) -> Result<RegGuard, String> {
        if capability.is_empty() || capability.chars().any(char::is_whitespace) {
            return Err("Python tool bridge capability must be a non-empty canonical bearer token".into());
        }
        self.regs.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(capability.to_string(), reg);
        Ok(RegGuard { regs: self.regs.clone(), capability: capability.to_string() })
    }
}

/// 원본 `ensurePyToolBridge`: 서버를 처음 필요할 때 띄운다.
pub async fn ensure() -> Result<&'static PyBridge, String> {
    static BRIDGE: tokio::sync::OnceCell<PyBridge> = tokio::sync::OnceCell::const_new();
    BRIDGE
        .get_or_try_init(|| async {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|e| e.to_string())?;
            let port = listener.local_addr().map_err(|e| e.to_string())?.port();
            let regs: Registry = Arc::default();
            let served = regs.clone();
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    tokio::spawn(serve(stream, served.clone()));
                }
            });
            Ok(PyBridge { url: format!("http://127.0.0.1:{port}"), regs })
        })
        .await
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

async fn respond(stream: &mut TcpStream, code: u16, content_type: &str, body: &str) {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        _ => "Not Found",
    };
    let head = format!("HTTP/1.1 {code} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn serve(mut stream: TcpStream, regs: Registry) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(i) = find(&buf, b"\r\n\r\n") {
            break i;
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(chunk.get(..n).unwrap_or_default()),
        }
    };
    let head = String::from_utf8_lossy(buf.get(..head_end).unwrap_or_default()).into_owned();
    let mut lines = head.split("\r\n");
    let mut request = lines.next().unwrap_or("").split(' ');
    let (method, path) = (request.next().unwrap_or(""), request.next().unwrap_or(""));
    let header = |name: &str| lines.clone().find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case(name)).map(|(_, v)| v.trim().to_string()));
    let length: usize = header("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut body = buf.get(head_end + 4..).unwrap_or_default().to_vec();
    while body.len() < length {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(chunk.get(..n).unwrap_or_default()),
        }
    }
    if method != "POST" || path.split('?').next() != Some("/v1/tool") {
        return respond(&mut stream, 404, "text/plain;charset=utf-8", "Not Found").await;
    }
    let capability = header("authorization").and_then(|a| a.strip_prefix("Bearer ").map(str::to_string)).filter(|c| !c.is_empty() && !c.chars().any(char::is_whitespace));
    let registration = capability.and_then(|c| regs.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&c).cloned());
    let Some(reg) = registration else { return respond(&mut stream, 403, "text/plain;charset=utf-8", "Forbidden").await };
    let Ok(parsed) = serde_json::from_slice::<Value>(&body) else {
        return respond(&mut stream, 400, "application/json;charset=utf-8", &json!({"ok": false, "error": "Invalid JSON body"}).to_string()).await;
    };
    let session = parsed["session"].as_str().unwrap_or("");
    let name = parsed["name"].as_str().unwrap_or("");
    if session.is_empty() || name.is_empty() {
        return respond(&mut stream, 400, "application/json;charset=utf-8", &json!({"ok": false, "error": "Missing session/name"}).to_string()).await;
    }
    if reg.ctx.cancel.is_cancelled() || session != reg.session_id {
        return respond(&mut stream, 403, "text/plain;charset=utf-8", "Forbidden").await;
    }
    let result = call_session_tool(&reg.lookup, name, parsed["args"].clone(), &reg.ctx, &*reg.emit_status).await;
    let out = match result {
        Ok(value) => json!({"ok": true, "value": value}),
        Err(e) => json!({"ok": false, "error": e.message}),
    };
    respond(&mut stream, 200, "application/json;charset=utf-8", &out.to_string()).await;
}

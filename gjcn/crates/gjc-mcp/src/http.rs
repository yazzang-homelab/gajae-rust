//! MCP HTTP 전송(Streamable HTTP). 원본 `runtime-mcp/transports/http.ts`, `mcp-redirect.ts`.
//! legacy: `Mcp-Session-Id` 세션, 독립 GET SSE 수신, 닫을 때 DELETE. modern(2026-07-28): 요청마다 `_meta`·미러 헤더, 세션 없음.

use crate::error::{McpError, NotificationHandler};
use crate::protocol::{ModernContext, modern_headers, with_modern_meta};
use crate::rpc::{handle_server_request, response_line};
use crate::sse::{MAX_CONTENT_BYTES, MAX_ERROR_BYTES, MAX_SSE_BATCH_MESSAGES, MAX_SSE_REQUEST_MESSAGES, SseParser};
use futures::StreamExt;
use gjc_core::Cancel;
use reqwest::{Method, Response, header::HeaderValue};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const DEFAULT_TIMEOUT_MS: f64 = 30_000.0;
const MAX_REDIRECTS: usize = 20;

#[derive(Default)]
struct State {
    session: Option<String>,
    modern: Option<ModernContext>,
    connected: bool,
}

struct Core {
    client: reqwest::Client,
    url: String,
    headers: Vec<(String, String)>,
    timeout_ms: f64,
    state: Mutex<State>,
    next_id: AtomicU64,
    cwd: PathBuf,
    /// 서버의 `roots/list` 요청에 답하는가(tools-only 관리자는 답하지 않는다).
    roots: bool,
    on_notification: Option<NotificationHandler>,
    /// 배경 읽기 작업을 한꺼번에 멈추는 신호.
    streams: Cancel,
}

#[derive(Clone)]
pub struct HttpTransport(Arc<Core>);

pub fn net_error(error: &reqwest::Error) -> McpError {
    if error.is_connect() {
        return McpError::msg("Unable to connect. Is the computer able to access the url?");
    }
    McpError::msg(error.to_string())
}

impl HttpTransport {
    pub fn new(url: String, headers: Vec<(String, String)>, timeout_ms: Option<f64>, cwd: PathBuf, roots: bool, on_notification: Option<NotificationHandler>) -> Result<Self, McpError> {
        let client = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().map_err(|e| McpError::msg(e.to_string()))?;
        Ok(Self(Arc::new(Core {
            client,
            url,
            headers,
            timeout_ms: timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS),
            state: Mutex::new(State::default()),
            next_id: AtomicU64::new(1),
            cwd,
            roots,
            on_notification,
            streams: Cancel::new(),
        })))
    }

    pub fn connect(&self) {
        self.state().connected = true;
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn connected(&self) -> bool {
        self.state().connected
    }

    pub fn is_modern(&self) -> bool {
        self.state().modern.is_some()
    }

    /// modern이면 문맥을 주고, legacy면 `None`(세션도 지운다).
    pub fn set_protocol_mode(&self, modern: Option<ModernContext>) {
        let mut st = self.state();
        if modern.is_some() {
            st.session = None;
        }
        st.modern = modern;
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs_f64(self.0.timeout_ms / 1000.0)
    }

    fn timeout_error(&self) -> McpError {
        let ms = self.0.timeout_ms;
        McpError::msg(format!("Request timeout after {}ms", if ms.fract() == 0.0 { format!("{}", ms as i64) } else { ms.to_string() }))
    }

    /// 같은 출처 리디렉션만 따라간다(원본 `fetchMcpRespectingOrigin`).
    async fn fetch(&self, method: Method, headers: &[(String, String)], body: Option<String>) -> Result<Response, McpError> {
        let mut current = reqwest::Url::parse(&self.0.url).map_err(|e| McpError::msg(e.to_string()))?;
        let mut method = method;
        let mut body = body;
        let mut headers: Vec<(String, String)> = headers.to_vec();
        for count in 0.. {
            let mut req = self.0.client.request(method.clone(), current.clone());
            for (k, v) in &headers {
                if let Ok(value) = HeaderValue::from_str(v) {
                    req = req.header(k.as_str(), value);
                }
            }
            if let Some(b) = &body {
                req = req.body(b.clone());
            }
            let response = req.send().await.map_err(|e| net_error(&e))?;
            if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                return Ok(response);
            }
            let Some(location) = response.headers().get("location").and_then(|v| v.to_str().ok()).map(str::to_string) else { return Ok(response) };
            if count >= MAX_REDIRECTS {
                return Err(McpError::msg("MCP redirect limit exceeded"));
            }
            let next = current.join(&location).map_err(|e| McpError::msg(e.to_string()))?;
            if next.origin() != current.origin() {
                return Err(McpError::msg("cross-origin redirects are not allowed"));
            }
            let status = response.status().as_u16();
            let rewrite = ((status == 301 || status == 302) && method == Method::POST) || (status == 303 && method != Method::GET && method != Method::HEAD);
            if rewrite {
                method = Method::GET;
                body = None;
                headers.retain(|(k, _)| !["content-encoding", "content-language", "content-length", "content-location", "content-type"].contains(&k.to_lowercase().as_str()));
            }
            current = next;
        }
        unreachable!()
    }

    fn request_headers(&self, with_content: bool) -> Vec<(String, String)> {
        let mut h = Vec::new();
        if with_content {
            h.push(("Content-Type".to_string(), "application/json".to_string()));
        }
        h.push(("Accept".to_string(), "application/json, text/event-stream".to_string()));
        for (k, v) in &self.0.headers {
            h.retain(|(e, _)| !e.eq_ignore_ascii_case(k));
            h.push((k.clone(), v.clone()));
        }
        h
    }

    pub async fn request(&self, method: &str, params: Value, cancel: &Cancel, extra: &[(String, String)]) -> Result<Value, McpError> {
        if !self.connected() {
            return Err(McpError::failed());
        }
        let id = self.0.next_id.fetch_add(1, Ordering::SeqCst).to_string();
        let (modern, session) = {
            let st = self.state();
            (st.modern.clone(), st.session.clone())
        };
        let params = match &modern {
            Some(ctx) => with_modern_meta(&params, ctx),
            None => params,
        };
        let body = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string();
        let mut headers = self.request_headers(true);
        if modern.is_some() {
            headers.extend(modern_headers(method, &params));
            headers.extend(extra.iter().cloned());
        } else if let Some(s) = session {
            headers.push(("Mcp-Session-Id".to_string(), s));
        }
        let run = self.exchange(&id, headers, body, cancel);
        tokio::select! {
            r = tokio::time::timeout(self.timeout(), run) => r.unwrap_or_else(|_| Err(self.timeout_error())),
            _ = cancel.cancelled() => Err(McpError::Aborted),
        }
    }

    async fn exchange(&self, id: &str, headers: Vec<(String, String)>, body: String, _cancel: &Cancel) -> Result<Value, McpError> {
        let response = self.fetch(Method::POST, &headers, Some(body)).await?;
        if self.state().modern.is_none()
            && let Some(sid) = response.headers().get("Mcp-Session-Id").and_then(|v| v.to_str().ok())
        {
            self.state().session = Some(sid.to_string());
        }
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let www = response.headers().get("WWW-Authenticate").and_then(|v| v.to_str().ok()).map(str::to_string);
            let auth_server = response.headers().get("Mcp-Auth-Server").and_then(|v| v.to_str().ok()).map(str::to_string);
            let text = read_text(response, MAX_ERROR_BYTES, true).await?;
            let hints: Vec<String> = [www.map(|v| format!("WWW-Authenticate: {v}")), auth_server.map(|v| format!("Mcp-Auth-Server: {v}"))].into_iter().flatten().collect();
            let suffix = if hints.is_empty() { String::new() } else { format!(" [{}]", hints.join("; ")) };
            return Err(McpError::Http { status, message: format!("HTTP {status}: {text}{suffix}"), body: serde_json::from_str(&text).ok() });
        }
        let content_type = response.headers().get("Content-Type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        if content_type.contains("text/event-stream") {
            return self.read_sse_response(response, id).await;
        }
        let text = read_text(response, MAX_CONTENT_BYTES, false).await?;
        let parsed: Value = serde_json::from_str(&text).map_err(|e| McpError::msg(e.to_string()))?;
        let matches_id = parsed.get("id").is_some_and(|v| id_matches(v, id));
        if !matches_id || !(parsed.get("result").is_some() || parsed.get("error").is_some()) {
            return Err(McpError::failed());
        }
        response_outcome(&parsed)
    }

    async fn read_sse_response(&self, response: Response, id: &str) -> Result<Value, McpError> {
        let mut parser = SseParser::new(Some(MAX_CONTENT_BYTES));
        let mut stream = response.bytes_stream();
        let mut count = 0usize;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| McpError::msg(e.to_string()))?;
            for raw in parser.push(&chunk)? {
                let messages = match raw {
                    Value::Array(items) => items,
                    other => vec![other],
                };
                if messages.len() > MAX_SSE_BATCH_MESSAGES {
                    return Err(McpError::msg("MCP SSE batch exceeds message limit"));
                }
                count += messages.len();
                if count > MAX_SSE_REQUEST_MESSAGES {
                    return Err(McpError::msg("MCP SSE response exceeds message limit"));
                }
                for message in messages {
                    let is_response = message.get("id").is_some_and(|v| id_matches(v, id)) && (message.get("result").is_some() || message.get("error").is_some());
                    if is_response {
                        return response_outcome(&message);
                    }
                    self.dispatch(message);
                }
            }
        }
        if let Some(last) = parser.finish()?
            && last.get("id").is_some_and(|v| id_matches(v, id))
        {
            return response_outcome(&last);
        }
        Err(McpError::failed())
    }

    /// SSE로 온 메시지: 알림은 처리기로, 서버 요청은 legacy에서만 답한다.
    fn dispatch(&self, message: Value) {
        if let Value::Array(items) = message {
            for item in items {
                self.dispatch(item);
            }
            return;
        }
        let method = message.get("method").and_then(Value::as_str).map(str::to_string);
        let id = message.get("id").filter(|v| !v.is_null()).cloned();
        match (method, id) {
            (Some(method), Some(id)) => {
                if self.is_modern() {
                    return;
                }
                let this = self.clone();
                tokio::spawn(async move {
                    let outcome = handle_server_request(&method, &this.0.cwd, this.0.roots);
                    this.send_response(response_line(&id, outcome)).await;
                });
            }
            (Some(method), None) => {
                if let Some(handler) = &self.0.on_notification {
                    handler(&method, message.get("params").unwrap_or(&Value::Null));
                }
            }
            _ => {}
        }
    }

    async fn send_response(&self, line: String) {
        let mut headers = self.request_headers(true);
        if let Some(s) = self.state().session.clone() {
            headers.push(("Mcp-Session-Id".to_string(), s));
        }
        let _ = tokio::time::timeout(self.timeout(), self.fetch(Method::POST, &headers, Some(line.trim_end().to_string()))).await;
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        if !self.connected() {
            return Err(McpError::failed());
        }
        let body = json!({"jsonrpc": "2.0", "method": method, "params": params}).to_string();
        let mut headers = self.request_headers(true);
        if let Some(s) = self.state().session.clone() {
            headers.push(("Mcp-Session-Id".to_string(), s));
        }
        let run = async {
            let response = self.fetch(Method::POST, &headers, Some(body)).await?;
            if !response.status().is_success() && response.status().as_u16() != 202 {
                let status = response.status().as_u16();
                let text = read_text(response, MAX_ERROR_BYTES, true).await?;
                return Err(McpError::msg(format!("HTTP {status}: {text}")));
            }
            Ok(())
        };
        match tokio::time::timeout(self.timeout(), run).await {
            Ok(r) => r,
            Err(_) => Err(McpError::msg(format!("Notify timeout after {}ms", self.0.timeout_ms as i64))),
        }
    }

    pub fn streams_cancel(&self) -> &Cancel {
        &self.0.streams
    }

    pub(crate) fn core_headers(&self) -> Vec<(String, String)> {
        self.0.headers.clone()
    }

    pub(crate) fn session_id(&self) -> Option<String> {
        self.state().session.clone()
    }

    pub(crate) fn take_session(&self) -> Option<String> {
        self.state().session.take()
    }

    pub(crate) fn timeout_duration(&self) -> Duration {
        self.timeout()
    }

    pub(crate) async fn raw_fetch(&self, method: Method, headers: &[(String, String)]) -> Result<Response, McpError> {
        self.fetch(method, headers, None).await
    }

    pub(crate) fn dispatch_message(&self, message: Value) {
        self.dispatch(message);
    }

    pub(crate) fn mark_closed(&self) -> bool {
        let mut st = self.state();
        let was = st.connected;
        st.connected = false;
        was
    }
}

fn id_matches(value: &Value, id: &str) -> bool {
    match value {
        Value::String(s) => s == id,
        Value::Number(n) => n.to_string() == id,
        _ => false,
    }
}

fn response_outcome(message: &Value) -> Result<Value, McpError> {
    if let Some(error) = message.get("error") {
        return match (error.get("code").and_then(Value::as_i64), error.get("message").and_then(Value::as_str)) {
            (Some(code), Some(text)) => Err(McpError::json_rpc(code, text, error.get("data").cloned())),
            _ => Err(McpError::failed()),
        };
    }
    Ok(message.get("result").cloned().unwrap_or(Value::Null))
}

/// 응답 본문을 한도까지 읽는다(원본 `readMCPResponseText`). `truncate`면 넘는 부분을 잘라 `…`을 붙인다.
async fn read_text(response: Response, limit: usize, truncate: bool) -> Result<String, McpError> {
    if !truncate
        && let Some(declared) = response.content_length()
        && declared as usize > limit
    {
        return Err(McpError::msg("MCP response exceeds size limit"));
    }
    let mut buf: Vec<u8> = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| McpError::msg(e.to_string()))?;
        let remaining = limit - buf.len();
        if chunk.len() > remaining {
            if !truncate {
                return Err(McpError::msg("MCP response exceeds size limit"));
            }
            buf.extend_from_slice(&chunk[..remaining]);
            return Ok(format!("{}\u{2026}", String::from_utf8_lossy(&buf)));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

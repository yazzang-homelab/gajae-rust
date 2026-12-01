//! MCP 클라이언트: 연결 협상(modern/legacy), 도구 목록, 도구 호출. 원본 `runtime-mcp/client.ts`.

use crate::config::{ServerConfig, Transport};
use crate::error::{McpError, NotificationHandler};
use crate::http::HttpTransport;
use crate::protocol::{self, ModernContext, Preference, ProbeFailure};
use crate::rpc::handle_server_request;
use crate::stdio::{StdioLaunch, StdioTransport};
use gjc_core::Cancel;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const CONNECTION_TIMEOUT_MS: f64 = 30_000.0;
const MAX_PAGINATION_PAGES: usize = 100;
const MAX_PAGINATION_ITEMS: usize = 10_000;
const MAX_INPUT_RETRIES: usize = 3;

pub enum Wire {
    Stdio(Box<StdioTransport>),
    Http(HttpTransport),
}

impl Wire {
    pub async fn request(&self, method: &str, params: Value, cancel: &Cancel, extra: &[(String, String)]) -> Result<Value, McpError> {
        match self {
            Wire::Stdio(t) => t.request(method, params, cancel).await,
            Wire::Http(t) => t.request(method, params, cancel, extra).await,
        }
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        match self {
            Wire::Stdio(t) => t.notify(method, params).await,
            Wire::Http(t) => t.notify(method, params).await,
        }
    }

    pub async fn close(&self) {
        match self {
            Wire::Stdio(t) => t.close().await,
            Wire::Http(t) => t.close().await,
        }
    }

    pub fn connected(&self) -> bool {
        match self {
            Wire::Stdio(t) => t.connected(),
            Wire::Http(t) => t.connected(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolDef {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Value,
}

struct ToolCache {
    tools: Vec<ToolDef>,
    fresh_until: Option<Instant>,
}

pub struct Connection {
    pub name: String,
    pub wire: Wire,
    pub capabilities: Value,
    pub instructions: Option<String>,
    pub modern: bool,
    pub cwd: PathBuf,
    tools: Mutex<Option<ToolCache>>,
}

pub struct ConnectOptions {
    pub cwd: PathBuf,
    pub on_notification: Option<NotificationHandler>,
    /// 능력에 `roots`를 알리고 서버의 `roots/list`에 답하는가(원본 `advertiseRoots`; `--mcp-config`의 tools-only 관리자는 거짓).
    pub advertise_roots: bool,
}

fn is_record(value: &Value) -> bool {
    value.is_object()
}

fn decode_initialize(value: &Value) -> Result<(Value, Option<String>), McpError> {
    let ok = is_record(value)
        && value.get("protocolVersion").is_some_and(Value::is_string)
        && value.get("capabilities").is_some_and(is_record)
        && value.get("serverInfo").is_some_and(|s| s.get("name").is_some_and(Value::is_string) && s.get("version").is_some_and(Value::is_string))
        && value.get("instructions").is_none_or(Value::is_string);
    if !ok {
        return Err(McpError::failed());
    }
    Ok((value["capabilities"].clone(), value.get("instructions").and_then(Value::as_str).map(str::to_string)))
}

struct Negotiated {
    capabilities: Value,
    instructions: Option<String>,
}

fn decode_discover(value: &Value) -> Result<(Vec<String>, Negotiated), McpError> {
    let versions = value.get("supportedVersions").and_then(Value::as_array).filter(|a| a.iter().all(Value::is_string));
    let caps = value.get("capabilities").filter(|c| is_record(c));
    let (Some(versions), Some(caps)) = (versions, caps) else { return Err(McpError::failed()) };
    let versions = versions.iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
    Ok((versions, Negotiated { capabilities: caps.clone(), instructions: value.get("instructions").and_then(Value::as_str).map(str::to_string) }))
}

enum Era {
    Modern(Option<Negotiated>),
    Legacy,
}

/// 원본 `negotiateModernEra`.
async fn negotiate_modern(http: &HttpTransport, strict: bool, cancel: &Cancel) -> Result<Era, McpError> {
    let fail_strict = |detail: String| McpError::msg(format!("strict 2026-07-28: {detail}"));
    let mut version_retry = false;
    loop {
        let discovery = match http.request("server/discover", json!({}), cancel, &[]).await {
            Ok(value) => decode_discover(&value)?,
            Err(e @ McpError::Http { .. }) => {
                let McpError::Http { status, body, .. } = &e else { unreachable!() };
                match protocol::classify_probe_failure(*status, body.as_ref()) {
                ProbeFailure::AuthFailure | ProbeFailure::Other => return Err(e),
                ProbeFailure::LegacySignal => {
                    if strict {
                        return Err(fail_strict("server rejected the modern probe without a recognized modern error".into()));
                    }
                    return Ok(Era::Legacy);
                }
                ProbeFailure::ModernError { code, supported } => {
                    if code == protocol::ERROR_UNSUPPORTED_PROTOCOL_VERSION {
                        if supported.iter().any(|v| v == protocol::MODERN_VERSION) {
                            if version_retry {
                                return Err(McpError::msg("MCP version negotiation did not converge"));
                            }
                            version_retry = true;
                            continue;
                        }
                        if !supported.is_empty() && supported.iter().all(|v| !protocol::is_modern_version(v)) {
                            if strict {
                                return Err(fail_strict(format!("server advertises only legacy-era versions ({})", supported.join(", "))));
                            }
                            return Ok(Era::Legacy);
                        }
                        let shown = if supported.is_empty() { "unknown".to_string() } else { supported.join(", ") };
                        return Err(McpError::msg(format!("MCP server does not support protocol {} (supported: {shown})", protocol::MODERN_VERSION)));
                    }
                    if code == protocol::ERROR_METHOD_NOT_FOUND {
                        return Ok(Era::Modern(None));
                    }
                    return Err(McpError::msg(format!("MCP modern server rejected the request context (code {code})")));
                }
                }
            }
            Err(McpError::JsonRpc { code, .. }) if code == protocol::ERROR_METHOD_NOT_FOUND => {
                return if strict { Ok(Era::Modern(None)) } else { Ok(Era::Legacy) };
            }
            Err(other) => return Err(other),
        };
        let (versions, negotiated) = discovery;
        if versions.iter().any(|v| v == protocol::MODERN_VERSION) {
            return Ok(Era::Modern(Some(negotiated)));
        }
        if versions.iter().any(|v| protocol::is_modern_version(v)) {
            return Err(McpError::msg(format!(
                "MCP server supports only newer modern protocol versions ({}); this client implements {}",
                versions.join(", "),
                protocol::MODERN_VERSION
            )));
        }
        if !versions.is_empty() {
            if strict {
                return Err(fail_strict(format!("server advertises only legacy-era versions ({})", versions.join(", "))));
            }
            return Ok(Era::Legacy);
        }
        return Err(McpError::msg("MCP server/discover returned no supported versions"));
    }
}

async fn initialize_legacy(wire: &Wire, cancel: &Cancel, advertise_roots: bool) -> Result<Negotiated, McpError> {
    let capabilities = if advertise_roots { json!({"roots": {"listChanged": true}}) } else { json!({}) };
    let params = json!({
        "protocolVersion": protocol::LEGACY_VERSION,
        "capabilities": capabilities,
        "clientInfo": {"name": protocol::CLIENT_NAME, "version": protocol::CLIENT_VERSION},
    });
    let result = wire.request("initialize", params, cancel, &[]).await?;
    let (capabilities, instructions) = decode_initialize(&result)?;
    if cancel.is_cancelled() {
        return Err(McpError::Aborted);
    }
    // initialize 응답으로 세션 ID를 얻은 뒤, initialized 알림 전에 독립 SSE 스트림을 연다.
    if let Wire::Http(http) = wire {
        http.start_sse_listener().await;
    }
    wire.notify("notifications/initialized", json!({})).await?;
    Ok(Negotiated { capabilities, instructions })
}

/// 서버에 연결한다(원본 `connectToServer`). 설정한 시간(기본 30초) 안에 끝나야 한다.
pub async fn connect_to_server(name: &str, config: &ServerConfig, options: ConnectOptions, cancel: &Cancel) -> Result<Connection, McpError> {
    let timeout_ms = config.timeout.unwrap_or(CONNECTION_TIMEOUT_MS);
    let connect_cancel = cancel.child_token();
    let run = connect_inner(name, config, options, &connect_cancel);
    let result = tokio::select! {
        r = run => r,
        _ = tokio::time::sleep(Duration::from_secs_f64(timeout_ms / 1000.0)) => {
            connect_cancel.cancel();
            Err(McpError::msg(format!("Connection to MCP server \"{name}\" timed out after {}ms", timeout_ms as i64)))
        }
        _ = cancel.cancelled() => { connect_cancel.cancel(); Err(McpError::Aborted) }
    };
    result
}

async fn connect_inner(name: &str, config: &ServerConfig, options: ConnectOptions, cancel: &Cancel) -> Result<Connection, McpError> {
    let preference = protocol::resolve_preference(config.protocol.as_deref());
    let cwd = options.cwd.clone();
    match &config.transport {
        Transport::Stdio { command, args, env, no_inherit_env, cwd: cfg_cwd } => {
            let launch_cwd = canonical_dir(cfg_cwd.as_deref().map(Path::new).unwrap_or(&cwd));
            let launch = StdioLaunch { command: command.clone(), args: args.clone(), env: env.clone(), no_inherit_env: *no_inherit_env, cwd: launch_cwd, timeout_ms: config.timeout, roots: options.advertise_roots };
            let stdio = StdioTransport::connect(launch, options.on_notification)?;
            let wire = Wire::Stdio(Box::new(stdio));
            match initialize_legacy(&wire, cancel, options.advertise_roots).await {
                Ok(n) => Ok(Connection::new(name, wire, n, false, cwd)),
                Err(e) => {
                    wire.close().await;
                    Err(e)
                }
            }
        }
        Transport::Http { url, headers } => {
            let http = HttpTransport::new(url.clone(), headers.clone(), config.timeout, cwd.clone(), options.advertise_roots, options.on_notification)?;
            http.connect();
            let wire = Wire::Http(http.clone());
            let outcome = async {
                if preference == Preference::Legacy {
                    return initialize_legacy(&wire, cancel, options.advertise_roots).await.map(|n| (n, false));
                }
                http.set_protocol_mode(Some(ModernContext::new(options.advertise_roots)));
                match negotiate_modern(&http, preference == Preference::Strict, cancel).await? {
                    Era::Legacy => {
                        http.set_protocol_mode(None);
                        initialize_legacy(&wire, cancel, options.advertise_roots).await.map(|n| (n, false))
                    }
                    Era::Modern(n) => Ok((n.unwrap_or(Negotiated { capabilities: json!({}), instructions: None }), true)),
                }
            }
            .await;
            match outcome {
                Ok((n, modern)) => Ok(Connection::new(name, wire, n, modern, cwd)),
                Err(e) => {
                    wire.close().await;
                    Err(e)
                }
            }
        }
    }
}

/// 원본 `canonicalMCPWorkingDirectory`: 절대 경로로 바꾸고 심볼릭 링크를 푼다.
pub fn canonical_dir(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(path) };
    std::fs::canonicalize(&absolute).unwrap_or(absolute)
}

impl Connection {
    fn new(name: &str, wire: Wire, n: Negotiated, modern: bool, cwd: PathBuf) -> Self {
        Self { name: name.to_string(), wire, capabilities: n.capabilities, instructions: n.instructions, modern, cwd, tools: Mutex::new(None) }
    }

    pub fn clear_tools_cache(&self) {
        *self.tools.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// 원본 `listTools`: 쪽 나누기, 신선도 힌트, modern의 `x-mcp-header` 검증.
    pub async fn list_tools(&self, cancel: &Cancel) -> Result<Vec<ToolDef>, McpError> {
        if !self.modern && self.capabilities.get("tools").is_none() {
            return Ok(Vec::new());
        }
        {
            let mut cache = self.tools.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(c) = cache.as_ref() {
                if c.fresh_until.is_some_and(|t| Instant::now() >= t) {
                    *cache = None;
                } else {
                    return Ok(c.tools.clone());
                }
            }
        }
        let mut fresh_until: Option<Instant> = None;
        let mut all: Vec<ToolDef> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut cursor: Option<String> = None;
        let failure = |detail: &str| McpError::msg(format!("MCP tools/list pagination {detail}"));
        let paged: Result<(), McpError> = async {
            for page in 1..=MAX_PAGINATION_PAGES {
                let params = match &cursor {
                    Some(c) => json!({"cursor": c}),
                    None => json!({}),
                };
                let value = self.wire.request("tools/list", params, cancel, &[]).await?;
                let (tools, next) = decode_tools(&value)?;
                if let Some(n) = &next
                    && seen.contains(n)
                {
                    return Err(failure("repeated a cursor"));
                }
                let count = all.len() + tools.len();
                if count > MAX_PAGINATION_ITEMS || (count == MAX_PAGINATION_ITEMS && next.is_some()) {
                    return Err(failure("did not complete within the 10000-item budget"));
                }
                all.extend(tools);
                if let Some(ttl) = protocol::cache_ttl_ms(&value) {
                    let deadline = Instant::now() + Duration::from_secs_f64(ttl / 1000.0);
                    fresh_until = Some(fresh_until.map_or(deadline, |f| f.min(deadline)));
                }
                let Some(next) = next else { return Ok(()) };
                if next.is_empty() {
                    return Ok(());
                }
                if page == MAX_PAGINATION_PAGES {
                    return Err(failure("did not complete within the 100-page budget"));
                }
                seen.insert(next.clone());
                cursor = Some(next);
            }
            Ok(())
        }
        .await;
        if let Err(e) = paged {
            let not_found = matches!(&e, McpError::JsonRpc { code, .. } if *code == protocol::ERROR_METHOD_NOT_FOUND) || matches!(&e, McpError::Http { status: 404, .. });
            if self.modern && not_found {
                return Ok(Vec::new());
            }
            return Err(e);
        }
        let valid: Vec<ToolDef> = if self.modern { all.into_iter().filter(|t| protocol::collect_header_bindings(&t.input_schema).1.is_empty()).collect() } else { all };
        *self.tools.lock().unwrap_or_else(|e| e.into_inner()) = Some(ToolCache { tools: valid.clone(), fresh_until });
        Ok(valid)
    }

    /// 원본 `callTool` + `requestWithInputHandling`.
    pub async fn call_tool(&self, tool: &str, args: Value, cancel: &Cancel) -> Result<Value, McpError> {
        let params = json!({"name": tool, "arguments": args});
        let mut extra: Vec<(String, String)> = Vec::new();
        if self.modern {
            let cached = self.tools.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|c| c.tools.iter().find(|t| t.name == tool).cloned());
            if let Some(def) = cached {
                let (bindings, _) = protocol::collect_header_bindings(&def.input_schema);
                extra = protocol::param_headers(&bindings, &args);
            }
        }
        let initial = self.wire.request("tools/call", params.clone(), cancel, &extra).await?;
        if !self.modern {
            return Ok(initial);
        }
        let mut required = protocol::extract_input_required(&initial).map_err(McpError::msg)?;
        let Some(_) = &required else { return Ok(strip_result_type(initial)) };
        let missing = || McpError::msg(format!("MCP server \"{}\" requested additional input (input_required) for tools/call, but no interactive input handler is available", self.name));
        for _ in 0..MAX_INPUT_RETRIES {
            let Some(req) = &required else { break };
            // 대화형 처리기가 없으므로 roots/list만 로컬에서 답한다. 다른 요청은 재시도 전에 실패한다.
            if req.requests.is_empty() {
                return Err(missing());
            }
            let mut responses = Map::new();
            for (key, method) in &req.requests {
                if cancel.is_cancelled() {
                    return Err(McpError::Aborted);
                }
                if method != "roots/list" {
                    return Err(missing());
                }
                responses.insert(key.clone(), handle_server_request("roots/list", &self.cwd, true).unwrap_or(Value::Null));
            }
            let mut retry = params.as_object().cloned().unwrap_or_default();
            retry.insert("inputResponses".into(), Value::Object(responses));
            if let Some(state) = &req.state {
                retry.insert("requestState".into(), Value::String(state.clone()));
            }
            let result = self.wire.request("tools/call", Value::Object(retry), cancel, &extra).await?;
            required = protocol::extract_input_required(&result).map_err(McpError::msg)?;
            if required.is_none() {
                return Ok(strip_result_type(result));
            }
        }
        Err(McpError::msg(format!("MCP server \"{}\" repeatedly requested additional input for tools/call", self.name)))
    }

    pub async fn close(&self) {
        self.wire.close().await;
    }

    /// 원본 `collectPaginated`: 다음 쪽 표시가 없을 때까지(최대 100쪽) 목록을 모은다.
    async fn collect_paginated(&self, method: &str, key: &str, cancel: &Cancel) -> Result<Vec<Value>, McpError> {
        let mut items: Vec<Value> = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGINATION_PAGES {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let value = self.wire.request(method, params, cancel, &[]).await?;
            let Some(page) = value.get(key).and_then(Value::as_array) else { return Err(McpError::failed()) };
            items.extend(page.iter().cloned());
            match value.get("nextCursor").and_then(Value::as_str) {
                Some(next) if !next.is_empty() && items.len() < MAX_PAGINATION_ITEMS => cursor = Some(next.to_string()),
                _ => return Ok(items),
            }
        }
        Ok(items)
    }

    /// 원본 `#loadServerResourcesAndPrompts`: 서버가 자원·프롬프트를 지원하면 도구를 올린 뒤 목록을 불러 둔다. 실패는 무시한다.
    pub async fn load_resources_and_prompts(&self, cancel: &Cancel) {
        if self.capabilities.get("resources").is_some() {
            let _ = tokio::join!(self.collect_paginated("resources/list", "resources", cancel), self.collect_paginated("resources/templates/list", "resourceTemplates", cancel));
        }
        if self.capabilities.get("prompts").is_some() {
            let _ = self.collect_paginated("prompts/list", "prompts", cancel).await;
        }
    }

    /// 원본 풀의 `notifications/roots/list_changed`.
    pub async fn notify_roots_changed(&self) -> Result<(), McpError> {
        self.wire.notify("notifications/roots/list_changed", json!({})).await
    }
}

fn strip_result_type(value: Value) -> Value {
    match value {
        Value::Object(mut map) if map.get("resultType").is_some_and(Value::is_string) => {
            map.shift_remove("resultType");
            Value::Object(map)
        }
        other => other,
    }
}

fn decode_tools(value: &Value) -> Result<(Vec<ToolDef>, Option<String>), McpError> {
    let Some(list) = value.get("tools").and_then(Value::as_array) else { return Err(McpError::failed()) };
    let next = match value.get("nextCursor") {
        None => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(McpError::failed()),
    };
    let mut tools = Vec::new();
    for tool in list {
        let schema = tool.get("inputSchema");
        let ok = tool.get("name").is_some_and(Value::is_string)
            && schema.is_some_and(|s| {
                s.get("type").and_then(Value::as_str) == Some("object")
                    && s.get("properties").is_none_or(is_record)
                    && s.get("required").is_none_or(|r| r.as_array().is_some_and(|a| a.iter().all(Value::is_string)))
            })
            && tool.get("description").is_none_or(Value::is_string);
        if !ok {
            return Err(McpError::failed());
        }
        let mut input = schema.and_then(Value::as_object).cloned().unwrap_or_default();
        input.insert("type".into(), Value::String("object".into()));
        tools.push(ToolDef {
            name: tool["name"].as_str().unwrap_or_default().to_string(),
            description: tool.get("description").and_then(Value::as_str).map(str::to_string),
            input_schema: Value::Object(input),
        });
    }
    Ok((tools, next))
}

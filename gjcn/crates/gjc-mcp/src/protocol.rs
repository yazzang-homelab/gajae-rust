//! MCP 프로토콜 세대(2026-07-28 "modern" / 2025-03-26 "legacy")와 요청 메타·헤더. 원본 `runtime-mcp/protocol.ts`.

use serde_json::{Map, Value, json};

pub const MODERN_VERSION: &str = "2026-07-28";
pub const LEGACY_VERSION: &str = "2025-03-26";
pub const ERROR_HEADER_MISMATCH: i64 = -32020;
pub const ERROR_MISSING_CLIENT_CAPABILITY: i64 = -32021;
pub const ERROR_UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;
pub const ERROR_METHOD_NOT_FOUND: i64 = -32601;

/// 클라이언트 이름·버전(원본 client.ts `CLIENT_INFO`).
pub const CLIENT_NAME: &str = "gjc-coding-agent";
pub const CLIENT_VERSION: &str = "1.0.0";

pub fn is_modern_version(version: &str) -> bool {
    version >= MODERN_VERSION
}

/// 서버별 선호(`protocol` 설정).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preference {
    Auto,
    Strict,
    Legacy,
}

pub fn resolve_preference(value: Option<&str>) -> Preference {
    match value {
        Some("2026-07-28") => Preference::Strict,
        Some("legacy") => Preference::Legacy,
        _ => Preference::Auto,
    }
}

/// modern 요청마다 싣는 클라이언트 문맥.
#[derive(Debug, Clone)]
pub struct ModernContext {
    pub capabilities: Value,
}

impl ModernContext {
    pub fn new(advertise_roots: bool) -> Self {
        let caps = if advertise_roots { json!({"roots": {"listChanged": true}, "elicitation": {"form": {}}}) } else { json!({}) };
        Self { capabilities: caps }
    }
}

/// `params._meta`에 modern 키를 섞는다(원본 `withModernMeta`).
pub fn with_modern_meta(params: &Value, context: &ModernContext) -> Value {
    let mut out: Map<String, Value> = params.as_object().cloned().unwrap_or_default();
    let mut meta: Map<String, Value> = out.get("_meta").and_then(Value::as_object).cloned().unwrap_or_default();
    meta.insert("io.modelcontextprotocol/protocolVersion".into(), json!(MODERN_VERSION));
    meta.insert("io.modelcontextprotocol/clientInfo".into(), json!({"name": CLIENT_NAME, "version": CLIENT_VERSION}));
    meta.insert("io.modelcontextprotocol/clientCapabilities".into(), context.capabilities.clone());
    out.insert("_meta".into(), Value::Object(meta));
    Value::Object(out)
}

fn is_plain_ascii_header_value(value: &str) -> bool {
    if value.is_empty() {
        return true;
    }
    if value != value.trim() {
        return false;
    }
    value.bytes().all(|b| b == 9 || (0x21..=0x7e).contains(&b))
}

/// `Mcp-Name`·`Mcp-Param-*` 값 부호화: 안전한 ASCII면 그대로, 아니면 `=?base64?<값>?=`.
pub fn encode_header_value(value: &str) -> String {
    use base64::Engine;
    if is_plain_ascii_header_value(value) && !(value.starts_with("=?base64?") && value.ends_with("?=")) {
        return value.to_string();
    }
    format!("=?base64?{}?=", base64::engine::general_purpose::STANDARD.encode(value.as_bytes()))
}

/// modern 요청이 반드시 싣는 헤더(원본 `buildModernMcpHeaders`).
pub fn modern_headers(method: &str, params: &Value) -> Vec<(String, String)> {
    let mut headers = vec![("MCP-Protocol-Version".to_string(), MODERN_VERSION.to_string()), ("Mcp-Method".to_string(), encode_header_value(method))];
    if matches!(method, "tools/call" | "resources/read" | "prompts/get") {
        let name = params.get("name").or_else(|| params.get("uri")).and_then(Value::as_str).unwrap_or("");
        if !name.is_empty() {
            headers.push(("Mcp-Name".to_string(), encode_header_value(name)));
        }
    }
    headers
}

/// `x-mcp-header` 묶음: 입력 스키마 속성 → `Mcp-Param-<이름>` 헤더.
#[derive(Debug, Clone)]
pub struct HeaderBinding {
    pub path: Vec<String>,
    pub header: String,
    pub kind: String,
}

fn is_http_token(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// 원본 `collectXMcpHeaderBindings`: (묶음, 위반 목록).
pub fn collect_header_bindings(schema: &Value) -> (Vec<HeaderBinding>, Vec<String>) {
    fn walk(schema: &Value, path: &mut Vec<String>, seen: &mut Vec<String>, bindings: &mut Vec<HeaderBinding>, violations: &mut Vec<String>) {
        let Some(obj) = schema.as_object() else { return };
        if let Some(annotation) = obj.get("x-mcp-header") {
            let label = if path.is_empty() { "(root)".to_string() } else { path.join(".") };
            match annotation.as_str() {
                Some(name) if !name.is_empty() => {
                    if !is_http_token(name) {
                        violations.push(format!("x-mcp-header \"{name}\" on \"{label}\" is not a valid HTTP field-name token"));
                    } else if seen.contains(&name.to_lowercase()) {
                        violations.push(format!("x-mcp-header \"{name}\" is not case-insensitively unique"));
                    } else {
                        match obj.get("type").and_then(Value::as_str) {
                            Some(kind @ ("string" | "integer" | "boolean")) => {
                                if path.is_empty() {
                                    violations.push(format!("x-mcp-header \"{name}\" must annotate a property, not the schema root"));
                                } else {
                                    seen.push(name.to_lowercase());
                                    bindings.push(HeaderBinding { path: path.clone(), header: name.to_string(), kind: kind.to_string() });
                                }
                            }
                            _ => violations.push(format!("x-mcp-header \"{name}\" on \"{label}\" requires a primitive type (string, integer, boolean)")),
                        }
                    }
                }
                _ => violations.push(format!("x-mcp-header on \"{label}\" must be a non-empty string")),
            }
        }
        if let Some(Value::Object(props)) = obj.get("properties") {
            for (key, sub) in props {
                path.push(key.clone());
                walk(sub, path, seen, bindings, violations);
                path.pop();
            }
        }
    }
    let (mut bindings, mut violations) = (Vec::new(), Vec::new());
    walk(schema, &mut Vec::new(), &mut Vec::new(), &mut bindings, &mut violations);
    (bindings, violations)
}

/// 호출 인자에서 `Mcp-Param-*` 헤더를 만든다(원본 `buildXMcpParamHeaders`).
pub fn param_headers(bindings: &[HeaderBinding], args: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for binding in bindings {
        let mut value = Some(args);
        for key in &binding.path {
            value = value.and_then(|v| v.as_object()).and_then(|o| o.get(key));
        }
        let text = match (binding.kind.as_str(), value) {
            ("string", Some(Value::String(s))) => s.clone(),
            ("integer", Some(Value::Number(n))) if n.as_i64().is_some_and(|i| i.abs() <= 9_007_199_254_740_991) => n.to_string(),
            ("boolean", Some(Value::Bool(b))) => b.to_string(),
            _ => continue,
        };
        out.push((format!("Mcp-Param-{}", binding.header), encode_header_value(&text)));
    }
    out
}

/// modern 탐침 실패 분류(원본 `classifyMcpProbeFailure`).
#[derive(Debug, PartialEq)]
pub enum ProbeFailure {
    ModernError { code: i64, supported: Vec<String> },
    LegacySignal,
    AuthFailure,
    Other,
}

pub fn classify_probe_failure(status: u16, body: Option<&Value>) -> ProbeFailure {
    if status == 401 || status == 403 {
        return ProbeFailure::AuthFailure;
    }
    let error = body.and_then(|b| b.get("error")).and_then(Value::as_object);
    let code = error.and_then(|e| e.get("code")).and_then(Value::as_i64);
    if let Some(code) = code
        && matches!(code, ERROR_HEADER_MISMATCH | ERROR_MISSING_CLIENT_CAPABILITY | ERROR_UNSUPPORTED_PROTOCOL_VERSION)
    {
        let supported = error
            .and_then(|e| e.get("data"))
            .and_then(|d| d.get("supported"))
            .and_then(Value::as_array)
            .filter(|a| a.iter().all(Value::is_string))
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        return ProbeFailure::ModernError { code, supported };
    }
    if status == 404 && code == Some(ERROR_METHOD_NOT_FOUND) {
        return ProbeFailure::ModernError { code: ERROR_METHOD_NOT_FOUND, supported: Vec::new() };
    }
    if matches!(status, 400 | 404 | 405) { ProbeFailure::LegacySignal } else { ProbeFailure::Other }
}

/// MRTR `input_required` 결과(원본 `extractMcpInputRequired`). 완료 결과면 `Ok(None)`.
pub struct InputRequired {
    pub requests: Vec<(String, String)>,
    pub state: Option<String>,
}

pub fn extract_input_required(result: &Value) -> Result<Option<InputRequired>, String> {
    let Some(obj) = result.as_object() else { return Ok(None) };
    match obj.get("resultType") {
        None => return Ok(None),
        Some(Value::String(s)) if s == "complete" => return Ok(None),
        Some(Value::String(s)) if s == "input_required" => {}
        Some(other) => {
            let shown = match other {
                Value::String(s) => s.clone(),
                o => o.to_string(),
            };
            return Err(format!("MCP result has unrecognized resultType \"{shown}\""));
        }
    }
    let mut requests = Vec::new();
    if let Some(raw) = obj.get("inputRequests") {
        let Some(map) = raw.as_object() else { return Err("MCP input_required result has malformed inputRequests".into()) };
        for (key, value) in map {
            match value.get("method").and_then(Value::as_str) {
                Some(m @ ("elicitation/create" | "sampling/createMessage" | "roots/list")) => requests.push((key.clone(), m.to_string())),
                _ => return Err(format!("MCP input_required request \"{key}\" is not a supported input request")),
            }
        }
    }
    let state = match obj.get("requestState") {
        None => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err("MCP input_required result has non-string requestState".into()),
    };
    if requests.is_empty() && state.is_none() {
        return Err("MCP input_required result carries neither inputRequests nor requestState".into());
    }
    Ok(Some(InputRequired { requests, state }))
}

/// 서버가 준 캐시 힌트의 `ttlMs`(음수는 0).
pub fn cache_ttl_ms(raw: &Value) -> Option<f64> {
    raw.get("ttlMs").and_then(Value::as_f64).filter(|t| t.is_finite()).map(|t| t.max(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 헤더_값은_안전하지_않으면_base64로_감싼다() {
        assert_eq!(encode_header_value("echo"), "echo");
        assert_eq!(encode_header_value("한"), "=?base64?7ZWc?=");
        assert_eq!(encode_header_value(" x"), "=?base64?IHg=?=");
    }

    #[test]
    fn modern_메타는_기존_키를_보존한다() {
        let out = with_modern_meta(&json!({"a": 1, "_meta": {"progressToken": 2}}), &ModernContext::new(true));
        assert_eq!(out["_meta"]["progressToken"], 2);
        assert_eq!(out["_meta"]["io.modelcontextprotocol/protocolVersion"], MODERN_VERSION);
    }

    #[test]
    fn 탐침_실패를_분류한다() {
        assert_eq!(classify_probe_failure(401, None), ProbeFailure::AuthFailure);
        assert_eq!(classify_probe_failure(400, Some(&json!({"error": {"code": -32601}}))), ProbeFailure::LegacySignal);
        assert_eq!(classify_probe_failure(404, Some(&json!({"error": {"code": -32601}}))), ProbeFailure::ModernError { code: -32601, supported: vec![] });
        assert_eq!(classify_probe_failure(500, None), ProbeFailure::Other);
    }

    #[test]
    fn x_mcp_header_묶음을_모은다() {
        let schema = json!({"type": "object", "properties": {"region": {"type": "string", "x-mcp-header": "Region"}, "n": {"type": "number", "x-mcp-header": "N"}}});
        let (bindings, violations) = collect_header_bindings(&schema);
        assert_eq!(bindings.len(), 1);
        assert_eq!(violations.len(), 1);
        assert_eq!(param_headers(&bindings, &json!({"region": "eu"})), vec![("Mcp-Param-Region".to_string(), "eu".to_string())]);
    }
}

//! OpenAI Codex Responses(`openai-codex-responses`, ChatGPT 구독 OAuth) 요청 생성. 근거: 원본 `providers/openai-codex-responses.ts`
//! (`buildCodexRequestContext` 882, `buildTransformedCodexRequestBody` 962, `createCodexHeaders` 3674, `resolveCodexResponsesUrl` 3752)와
//! `providers/openai-codex/request-transformer.ts`(`transformRequestBody`).
//!
//! 응답 해석(SSE)은 `openai_responses`의 디코더를 쓴다. SSE 전송만 구현한다(웹소켓은 모델이 `preferWebsockets`를 켜거나 환경 변수로 켠 경우뿐).
//!
//! SSE `error`·`response.failed` 이벤트는 `stream_error`가 원본 문구·재시도 판정·전송 사실로 바꾸고, `lib.rs`가 내용 전이면 강제 선택을 빼거나
//! 500ms×회차 뒤 다시 보낸다(부분 도구 호출 재생·웹소켓 재연결·`previous_response_id` 복구는 없다).
//!
//! 미구현(범위 밖): 웹소켓 전송과 세션 상태(`x-codex-turn-state`·`x-models-etag`), 서비스 티어, 샘플링 확장 옵션,
//! 자유 형식(custom) 도구, 도구 이름 바꿔치기(`codexToolWireName`), `parseCodexError`의 사용량 한도 문구, OAuth 토큰 갱신(`agent.db` 쓰기).

use crate::common::{Failure, RequestParts, put_header};
use crate::openai_responses::{convert_input, normalize_prompt_cache_key, supports_reasoning_control};
use crate::strict_schema::try_enforce;
use crate::responses_history::{deep_neutralize, neutralize_reserved_control_tokens, sanitize_schema_for_responses};
use base64::Engine;
use gjc_core::{Context, Model, StreamOptions};
use serde_json::{Map, Value, json};

pub const CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api";
const ORIGINAL_VERSION: &str = "0.20.0";
const JWT_CLAIM_PATH: &str = "https://api.openai.com/auth";
/// RFC 4122 OID namespace (`6ba7b812-9dad-11d1-80b4-00c04fd430c8`).
const UUID_NAMESPACE_OID: [u8; 16] = [
    0x6b, 0xa7, 0xb8, 0x12, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30, 0xc8,
];
/// Content-item kind codex-rs tags its base-instructions developer message with.
const CODEX_BASE_INSTRUCTIONS_KIND: &str = "model.base_instructions";
/// Request fields codex-rs serializes ahead of `input` (`ResponsesApiRequest`, `ResponseCreateWsRequest`).
const CODEX_ROUTING_FIELDS: [&str; 5] = ["type", "model", "stream", "service_tier", "previous_response_id"];

fn uuidv5_bytes(namespace: &[u8; 16], name: &[u8]) -> [u8; 16] {
    use sha1::{Digest, Sha1};
    let mut hasher = Sha1::new();
    hasher.update(namespace);
    hasher.update(name);
    let digest = hasher.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out[6] = (out[6] & 0x0f) | 0x50;
    out[8] = (out[8] & 0x3f) | 0x80;
    out
}

fn format_uuid(bytes: &[u8; 16]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5],
        bytes[6], bytes[7],
        bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    )
}

/// 원본 `codexRoutingHint`: ChatGPT-OAuth Codex 요청의 `x-codex-routing-hint` 헤더 값.
pub fn codex_routing_hint(model: &str, service_tier: Option<&str>) -> String {
    match service_tier.filter(|t| !t.is_empty()) {
        Some(tier) => format!("model={model};tier={tier}"),
        None => format!("model={model}"),
    }
}

/// 원본 `resolveCodexRequestServiceTier`: `ultrafast`는 모델이 명시 지원할 때만 싣는다(fail-closed).
pub fn resolve_codex_request_service_tier(model: &Model, service_tier: Option<&str>) -> Option<&'static str> {
    let resolved = gjc_core::model::resolve_service_tier(service_tier, &model.provider);
    match resolved {
        Some("flex") => Some("flex"),
        Some("scale") => Some("scale"),
        Some("priority") => Some("priority"),
        Some("ultrafast") if model.supports_ultrafast_tier() => Some("ultrafast"),
        _ => None,
    }
}

/// 원본 `moveCodexInstructionsToInput`(#7909/#7910):
/// 최상위 `instructions`를 지우고 프롬프트 캐시되는 선두 `developer` 메시지로 옮긴다.
/// `prompt_cache_key`가 있으면 `msg_<uuidv5(uuidv5(prompt_cache_key, OID), text)>` id를 단다.
pub fn move_codex_instructions_to_input(body: &mut Map<String, Value>) {
    let raw = body.shift_remove("instructions");
    let Some(text) = raw.as_ref().and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return;
    };
    let thread = body.get("prompt_cache_key").and_then(Value::as_str).unwrap_or("");
    let mut item = Map::new();
    if !thread.is_empty() {
        let ns = uuidv5_bytes(&UUID_NAMESPACE_OID, thread.as_bytes());
        let id = format_uuid(&uuidv5_bytes(&ns, text.as_bytes()));
        item.insert("id".into(), json!(format!("msg_{id}")));
    }
    item.insert("type".into(), json!("message"));
    item.insert("role".into(), json!("developer"));
    item.insert("content".into(), json!([{"type": "input_text", "text": text}]));
    item.insert(
        "internal_chat_message_metadata_passthrough".into(),
        json!({"content_item_kinds": [CODEX_BASE_INSTRUCTIONS_KIND]}),
    );
    let mut next_input = vec![Value::Object(item)];
    if let Some(Value::Array(existing)) = body.shift_remove("input") {
        next_input.extend(existing);
    }
    body.insert("input".into(), Value::Array(next_input));
}

/// 원본 `withCodexRoutingFieldsFirst`: 라우팅 키(`type`, `model`, `stream`, `service_tier`, `previous_response_id`)를
/// JSON 직렬화 앞쪽에 놓는다.
pub fn with_codex_routing_fields_first(body: Map<String, Value>) -> Map<String, Value> {
    let mut ordered = Map::with_capacity(body.len());
    for key in CODEX_ROUTING_FIELDS {
        if let Some(v) = body.get(key) {
            ordered.insert(key.to_string(), v.clone());
        }
    }
    for (k, v) in body {
        if !ordered.contains_key(&k) {
            ordered.insert(k, v);
        }
    }
    ordered
}

/// 원본 `getCodexAccountId`: 액세스 토큰(JWT) 페이로드의 `chatgpt_account_id`.
pub fn account_id(access_token: &str) -> Option<String> {
    let parts: Vec<&str> = access_token.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    // Node의 `Buffer.from(_, "base64")`는 URL 안전 문자와 패딩 누락을 받아 준다.
    let cleaned: String = parts[1].chars().filter(|c| *c != '=').map(|c| match c { '-' => '+', '_' => '/', c => c }).collect();
    let bytes = base64::engine::general_purpose::STANDARD_NO_PAD.decode(cleaned).ok()?;
    let payload: Value = serde_json::from_slice(&bytes).ok()?;
    payload.get(JWT_CLAIM_PATH)?.get("chatgpt_account_id")?.as_str().map(str::to_string)
}

/// 원본 `NO_STRICT`(`GJC_NO_STRICT`·`PI_NO_STRICT`).
fn no_strict() -> bool {
    crate::common::env_flag(&["GJC_NO_STRICT", "PI_NO_STRICT"])
}

/// 원본 `resolveCodexResponsesUrl`.
fn responses_url(base_url: &str) -> String {
    let raw = if base_url.trim().is_empty() { CODEX_BASE_URL } else { base_url };
    let normalized = raw.trim_end_matches('/');
    if normalized.ends_with("/codex/responses") {
        normalized.to_string()
    } else if normalized.ends_with("/codex") {
        format!("{normalized}/responses")
    } else {
        format!("{normalized}/codex/responses")
    }
}

/// 원본 `sanitizeHeaderComponent`: 제어 문자·비ASCII는 `_`로, 앞뒤 공백은 뗀다.
fn sanitize_header_component(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii() && !c.is_ascii_control() { c } else { '_' }).collect::<String>().trim().to_string()
}

/// 원본 `getCodexUserAgent`: `codex_cli_rs/<버전> (<플랫폼> <커널 릴리스>; <아키텍처>)`.
fn user_agent() -> String {
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").map(|s| s.trim().to_string()).unwrap_or_default();
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        other => other,
    };
    format!("codex_cli_rs/{ORIGINAL_VERSION} ({} {}; {})", sanitize_header_component(std::env::consts::OS), sanitize_header_component(&release), sanitize_header_component(arch))
}

/// 원본 `createCodexHeaders`(SSE).
fn request_headers(
    model: &Model,
    options: &StreamOptions,
    access_token: &str,
    prompt_cache_key: Option<&str>,
    service_tier: Option<&str>,
) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = Vec::new();
    for (k, v) in model.headers.iter().chain(options.headers.iter()) {
        if k.eq_ignore_ascii_case("x-api-key") {
            continue;
        }
        put_header(&mut headers, k, v.clone());
    }
    let drop = |headers: &mut Vec<(String, String)>, name: &str| headers.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
    put_header(&mut headers, "Authorization", format!("Bearer {access_token}"));
    match account_id(access_token) {
        Some(id) => put_header(&mut headers, "chatgpt-account-id", id),
        None => drop(&mut headers, "chatgpt-account-id"),
    }
    drop(&mut headers, "openai-beta");
    put_header(&mut headers, "OpenAI-Beta", "responses=experimental");
    put_header(&mut headers, "originator", "codex_cli_rs");
    put_header(&mut headers, "User-Agent", user_agent());
    if !model.id.is_empty() {
        put_header(&mut headers, "x-codex-routing-hint", codex_routing_hint(&model.id, service_tier));
    } else {
        drop(&mut headers, "x-codex-routing-hint");
    }
    match prompt_cache_key {
        Some(k) => {
            put_header(&mut headers, "session_id", k);
            put_header(&mut headers, "x-client-request-id", k);
        }
        None => {
            drop(&mut headers, "session_id");
        }
    }
    drop(&mut headers, "x-codex-turn-state");
    drop(&mut headers, "x-models-etag");
    put_header(&mut headers, "accept", "text/event-stream");
    put_header(&mut headers, "content-type", "application/json");
    // 원본 #7942: 호출자 헤더에 들어 있더라도 레거시 `conversation_id`는 무조건 제거한다.
    drop(&mut headers, "conversation_id");
    headers
}

/// 키 확인은 `lib.rs`가 한다. 여기서는 키가 있다고 보고 만든다.
pub fn build_request(model: &Model, context: &Context, options: &StreamOptions) -> RequestParts {
    let access_token = options.api_key.as_deref().unwrap_or("");
    let prompt_cache_key = options.session_id.as_deref().filter(|s| !s.is_empty()).map(normalize_prompt_cache_key);
    let url = responses_url(&model.base_url);

    let mut input = convert_input(model, context, true);
    input.iter_mut().for_each(deep_neutralize);
    // 시스템 글: 첫 글은 `instructions`, 나머지는 입력 맨 앞의 developer 메시지(`transformRequestBody`). 빈 글은 뺀다.
    let system: Vec<String> = context.system_prompt.iter().filter(|s| !s.is_empty()).map(|s| neutralize_reserved_control_tokens(s).into_owned()).collect();
    let developer: Vec<Value> = system.iter().skip(1).map(|t| json!({"type": "message", "role": "developer", "content": [{"type": "input_text", "text": t}]})).collect();
    let mut items = developer;
    items.append(&mut input);
    let input = items;

    let mut body = Map::new();
    body.insert("model".into(), json!(model.id));
    body.insert("input".into(), Value::Array(input));
    body.insert("stream".into(), json!(true));
    if let Some(k) = &prompt_cache_key {
        body.insert("prompt_cache_key".into(), json!(k));
    }
    // `max_output_tokens`는 `transformRequestBody`가 지운다.
    if let Some(t) = options.temperature {
        body.insert("temperature".into(), json!(t));
    }
    let service_tier = resolve_codex_request_service_tier(model, options.service_tier.as_deref());
    if let Some(tier) = service_tier {
        body.insert("service_tier".into(), json!(tier));
    }
    if !context.tool_list().is_empty() {
        let tools: Vec<Value> = context
            .tool_list()
            .iter()
            .map(|t| {
                let base = sanitize_schema_for_responses(&crate::tool_wire::flat_wire_schema(&t.parameters));
                // 원본은 `tool.strict`가 참일 때만(`!NO_STRICT && tool.strict`). `ToolSpec`에 그 필드가 없어 모든 도구를 참으로 본다.
                let (params, strict) = if no_strict() { (base, false) } else { try_enforce(&base) };
                json!({"type": "function", "name": t.name, "description": t.description, "parameters": params, "strict": strict})
            })
            .collect();
        let mut tools = Value::Array(tools);
        deep_neutralize(&mut tools);
        body.insert("tools".into(), tools);
        // 원본 `resolveToolChoice`: 이 모델이 받는 등급까지 낮춘다.
        if let Some(choice) = crate::tool_choice::resolve_tool_choice(model, options.tool_choice) {
            body.insert("tool_choice".into(), choice.responses_value());
        }
    }
    if let Some(first) = system.first() {
        body.insert("instructions".into(), json!(first));
    }
    // 원본 #7909/#7910: 최상위 instructions는 캐시되지 않으므로 선두 developer 메시지로 옮긴다.
    move_codex_instructions_to_input(&mut body);
    body.insert("store".into(), json!(false));
    // 원본 `requireSupportedEffort`는 추론 조절이 없는 모델이면 효과를 싣지 않는다.
    if let Some(e) = options.reasoning.filter(|_| supports_reasoning_control(model)) {
        body.insert("reasoning".into(), json!({"effort": e.as_str(), "summary": "auto"}));
    }
    body.insert("text".into(), json!({"verbosity": "low"}));
    body.insert("include".into(), json!(["reasoning.encrypted_content"]));
    let body = with_codex_routing_fields_first(body);
    RequestParts {
        url,
        headers: request_headers(model, options, access_token, prompt_cache_key.as_deref(), service_tier),
        body: Value::Object(body),
    }
}

// ---------- 오류 ----------

fn redact_persisted_secrets(text: &str) -> String {
    use regex::Regex;
    use std::sync::LazyLock;
    static BEARER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bBearer\s+\S+").unwrap());
    static SK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bsk-[A-Za-z0-9_-]{8,}\b").unwrap());
    let a = BEARER.replace_all(text, "Bearer [REDACTED]");
    SK.replace_all(&a, "[REDACTED]").into_owned()
}

/// 원본 `parseCodexError`(`openai-codex/response-handler.ts`)에서 `errorMessage`와 오류 코드(`providerCode`)만.
/// 반환: (`friendlyMessage || message`, code). 사용량 한도·속도 제한은 친절한 문구가 된다.
pub fn parse_error(status: u16, headers: &reqwest::header::HeaderMap, body: &str, now_ms: u64) -> (String, Option<String>) {
    use regex::Regex;
    use std::sync::LazyLock;
    static USAGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)usage_limit_reached|usage_not_included").unwrap());
    static RATE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)rate_limit_exceeded").unwrap());
    static BLOCKED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^\s*request blocked\b").unwrap());
    let status_text = reqwest::StatusCode::from_u16(status).ok().and_then(|s| s.canonical_reason()).unwrap_or("");
    let mut message = if body.is_empty() { if status_text.is_empty() { format!("Codex request failed (HTTP {status})") } else { status_text.to_string() } } else { body.to_string() };
    let mut friendly: Option<String> = None;
    let mut code: Option<String> = None;
    if let Ok(parsed) = serde_json::from_str::<Value>(body) {
        let err = parsed.get("error").cloned().filter(|e| e.is_object()).unwrap_or_else(|| json!({}));
        let header_num = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<f64>().ok());
        let header_int = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<i64>().ok());
        let has_limits = header_num("x-codex-primary-used-percent").is_some() || header_num("x-codex-secondary-used-percent").is_some();
        let _ = has_limits;
        code = err.get("code").and_then(Value::as_str).or_else(|| err.get("type").and_then(Value::as_str)).map(str::to_string);
        let resets_at = err.get("resets_at").and_then(Value::as_f64).filter(|v| *v != 0.0)
            .or_else(|| header_int("x-codex-primary-reset-at").map(|v| v as f64).filter(|v| *v != 0.0))
            .or_else(|| header_int("x-codex-secondary-reset-at").map(|v| v as f64).filter(|v| *v != 0.0));
        let mins = resets_at.map(|r| ((r * 1000.0 - now_ms as f64) / 60000.0).round().max(0.0) as i64);
        let code_text = code.clone().unwrap_or_default();
        if USAGE.is_match(&code_text) {
            let plan = err.get("plan_type").and_then(Value::as_str).filter(|p| !p.is_empty()).map(|p| format!(" ({} plan)", p.to_lowercase())).unwrap_or_default();
            let when = mins.map(|m| format!(" Try again in ~{m} min.")).unwrap_or_default();
            friendly = Some(format!("You have hit your ChatGPT usage limit{plan}.{when}").trim().to_string());
        } else if RATE.is_match(&code_text) || status == 429 {
            let when = mins.map(|m| format!(" Try again in ~{m} min.")).unwrap_or_default();
            friendly = Some(format!("ChatGPT rate limit exceeded.{when}").trim().to_string());
        }
        let err_message = err.get("message").and_then(Value::as_str).filter(|m| !m.is_empty());
        let detail = match parsed.get("detail") {
            Some(Value::String(s)) => Some(s.as_str()),
            Some(d) => d.get("message").and_then(Value::as_str),
            None => None,
        };
        if let Some(m) = err_message.or(detail.filter(|d| !d.is_empty())).or(friendly.as_deref()) {
            message = m.to_string();
        }
    }
    if code.is_none() && BLOCKED.is_match(&message) {
        code = Some("invalid_prompt".into());
        friendly = Some(format!("{} (code=invalid_prompt)", message.trim().trim_end_matches('.')));
    }
    let message = redact_persisted_secrets(&message);
    let friendly = friendly.map(|f| redact_persisted_secrets(&f));
    // 원본: `new Error(info.friendlyMessage || info.message)`.
    (friendly.filter(|f| !f.is_empty()).unwrap_or(message), code)
}

/// 원본 `CodexProviderStreamError`: SSE `error`·`response.failed` 이벤트에서 만든 오류.
pub(crate) struct StreamError {
    /// 화면에 보이는 문구(`formatCodexErrorEvent`·`formatCodexFailure`).
    pub message: String,
    /// 원본 `isRetryableCodexFailureEvent`.
    pub retryable: bool,
    pub code: Option<String>,
    /// 공급자가 보낸 원문(판정은 이것만 읽는다).
    pub provider_message: String,
    pub deterministic_veto: bool,
    pub credential_model_unavailable: bool,
}

const RETRYABLE_EVENT_CODES: [&str; 4] = ["model_error", "server_error", "internal_error", crate::session_retry::SERVER_OVERLOADED_PROVIDER_CODE];
const TYPED_TRANSPORT_PROVIDER_CODES: [&str; 3] = [crate::session_retry::SERVER_OVERLOADED_PROVIDER_CODE, "server_error", "internal_error"];
const NON_RETRYABLE_EVENT_CODES: [&str; 5] = ["invalid_function_parameters", "invalid_request_error", "invalid_schema", "invalid_tool_schema", "invalid_prompt"];
const EXPLICIT_TERMINAL_VETO_CODES: [&str; 4] = ["invalid_function_parameters", "invalid_schema", "invalid_tool_schema", "invalid_prompt"];
const ACCOUNT_MODEL_UNAVAILABLE_CODES: [&str; 2] = ["invalid_request_error", "model_not_found"];

fn non_retryable_message(message: &str) -> bool {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"(?i)invalid[_ -]function[_ -]parameters|invalid schema for function|invalid[_ -]tool[_ -]schema|schema must have type ["']?object["']?|request blocked[^\n]*invalid[_ -]prompt|code=invalid[_ -]prompt"#,
        )
        .expect("고정 정규식")
    });
    RE.is_match(message)
}

fn retryable_message(message: &str) -> bool {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)processing your request|retry your request|temporar(?:y|ily)|overloaded|service.?unavailable|internal error|server error").expect("고정 정규식")
    });
    RE.is_match(message)
}

fn account_model_unavailable_message(message: &str) -> bool {
    static RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)\bnot supported when using codex with a chatgpt account\b").expect("고정 정규식"));
    RE.is_match(message)
}

fn object(v: Option<&Value>) -> Option<&Map<String, Value>> {
    v.and_then(Value::as_object)
}

fn string(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str)
}

/// 원본 `truncate`: UTF-16 길이로 자르고 잘린 길이를 붙인다.
fn truncate_utf16(text: &str, limit: usize) -> String {
    let total = text.encode_utf16().count();
    if total <= limit {
        return text.to_string();
    }
    let mut units = 0;
    let mut end = 0;
    for (i, c) in text.char_indices() {
        if units + c.len_utf16() > limit {
            break;
        }
        units += c.len_utf16();
        end = i + c.len_utf8();
    }
    format!("{}…[truncated {}]", &text[..end], total - limit)
}

/// 원본 `formatCodexFailure`.
fn format_failure(raw: &Value) -> String {
    let response = object(raw.get("response"));
    let error = object(raw.get("error")).or_else(|| response.and_then(|r| object(r.get("error"))));
    let message = string(error.and_then(|e| e.get("message"))).or_else(|| string(raw.get("message"))).or_else(|| string(response.and_then(|r| r.get("message"))));
    let code = string(error.and_then(|e| e.get("code"))).or_else(|| string(error.and_then(|e| e.get("type")))).or_else(|| string(raw.get("code")));
    let status = string(response.and_then(|r| r.get("status"))).or_else(|| string(raw.get("status")));
    let mut meta = Vec::new();
    if let Some(code) = code.filter(|c| !c.is_empty()) {
        meta.push(format!("code={code}"));
    }
    if let Some(status) = status.filter(|s| !s.is_empty()) {
        meta.push(format!("status={status}"));
    }
    if let Some(message) = message.filter(|m| !m.is_empty()) {
        let meta_text = if meta.is_empty() { String::new() } else { format!(" ({})", meta.join(", ")) };
        return format!("Codex response failed: {message}{meta_text}");
    }
    if !meta.is_empty() {
        return format!("Codex response failed ({})", meta.join(", "));
    }
    format!("Codex response failed: {}", truncate_utf16(&raw.to_string(), 800))
}

/// 원본 `createCodexProviderStreamError`.
pub(crate) fn stream_error(raw: &Value) -> StreamError {
    let response = object(raw.get("response"));
    let error = object(raw.get("error")).or_else(|| response.and_then(|r| object(r.get("error"))));
    let code = string(error.and_then(|e| e.get("code"))).or_else(|| string(error.and_then(|e| e.get("type")))).or_else(|| string(raw.get("code"))).unwrap_or("");
    let provider_message =
        string(error.and_then(|e| e.get("message"))).or_else(|| string(raw.get("message"))).or_else(|| string(response.and_then(|r| r.get("message")))).unwrap_or("");
    let lower = code.to_ascii_lowercase();
    let deterministic_veto = NON_RETRYABLE_EVENT_CODES.contains(&lower.as_str()) || non_retryable_message(provider_message);
    let message = if raw.get("type").and_then(Value::as_str) == Some("error") {
        // 원본 `formatCodexErrorEvent`: 실패 문구의 첫 "response failed"만 "error event"로 바꾼다.
        format_failure(raw).replacen("response failed", "error event", 1)
    } else {
        format_failure(raw)
    };
    let pm = provider_message.to_ascii_lowercase();
    let retryable = !deterministic_veto
        && (RETRYABLE_EVENT_CODES.contains(&lower.as_str())
            || ((lower == "request_timeout" || pm.contains("request_timeout"))
                && (pm.contains("stream disconnected before completion")
                    || pm.contains("stream closed before response.completed")
                    || pm.contains("websocket closed before response completion")))
            || (!provider_message.is_empty() && retryable_message(provider_message)));
    StreamError {
        message,
        retryable,
        code: (!code.is_empty()).then(|| code.to_string()),
        provider_message: provider_message.to_string(),
        deterministic_veto,
        credential_model_unavailable: account_model_unavailable_message(provider_message) && ACCOUNT_MODEL_UNAVAILABLE_CODES.contains(&lower.as_str()),
    }
}

impl StreamError {
    /// 원본 `handleCodexStreamFailure`의 `errorCode`·`transportFailure`.
    pub(crate) fn into_failure(self) -> Failure {
        let explicit_veto = EXPLICIT_TERMINAL_VETO_CODES.contains(&self.code.as_deref().unwrap_or("").to_ascii_lowercase().as_str())
            || non_retryable_message(&self.provider_message);
        let typed = self.code.as_deref().filter(|c| TYPED_TRANSPORT_PROVIDER_CODES.contains(c));
        // 원본 `transportFailureFacts(error)`: 상태·머리글이 없는 오류는 코드가 할당량·인증·속도·문맥 초과·과부하 등일 때만 사실을 만든다.
        let facts = self.code.as_deref().filter(|c| {
            let n = c.to_ascii_lowercase();
            matches!(n.as_str(), "insufficient_quota" | "quota_exceeded" | "quota_exhausted" | "usage_limit_reached" | "usage_not_included" | "out_of_credits")
                || matches!(n.as_str(), "authentication_error" | "invalid_api_key" | "invalid_token" | "token_expired" | "unauthorized" | "forbidden")
                || matches!(n.as_str(), "rate_limit" | "rate_limit_error" | "rate_limit_exceeded" | "too_many_requests")
                || n == "context_length_exceeded"
                || n == crate::session_retry::STREAM_FIRST_EVENT_TIMEOUT_PROVIDER_CODE
                || n == crate::session_retry::EMPTY_RESPONSE_PROVIDER_CODE
                || *c == crate::session_retry::SERVER_OVERLOADED_PROVIDER_CODE
                || self.credential_model_unavailable
        });
        let transport = if explicit_veto {
            None
        } else if let Some(code) = typed {
            let mut t = json!({"kind": "transport", "providerCode": code});
            if self.deterministic_veto {
                t["retryMaxAttempts"] = json!(1);
            }
            Some(t)
        } else {
            facts.map(|code| {
                let mut t = json!({"kind": "transport", "providerCode": code});
                if self.credential_model_unavailable {
                    t["credentialModelUnavailable"] = json!(true);
                }
                t
            })
        };
        Failure {
            message: self.message,
            code: (self.code.as_deref() == Some("request_timeout")).then(|| "request_timeout".to_string()),
            transport,
            ..Default::default()
        }
    }
}

/// 원본 `isCodexStatuslessNamedToolChoiceNotFoundError`: 상태 없는 Codex 오류가 보낸 이름 지정 선택을 도구 목록에서 못 찾았다는 거절인가.
pub(crate) fn is_statusless_named_tool_choice_not_found(message: &str, code: Option<&str>, status: Option<u16>, body: &Value) -> bool {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(?:Tool choice '([^']+)' not found in 'tools' parameter\.|Codex error event: Tool choice '([^']+)' not found in 'tools' parameter\. \(code=invalid_request_error\))$")
            .expect("고정 정규식")
    });
    if status.is_some() || code != Some("invalid_request_error") {
        return false;
    }
    let Some(forced) = body.get("tool_choice").filter(|c| c.get("type").and_then(Value::as_str) == Some("function")).and_then(|c| c.get("name")).and_then(Value::as_str)
    else {
        return false;
    };
    let Some(caps) = RE.captures(message) else { return false };
    let named = caps.get(1).or_else(|| caps.get(2)).map(|m| m.as_str());
    named == Some(forced)
        && body.get("tools").and_then(Value::as_array).is_some_and(|tools| tools.iter().any(|t| t.get("name").and_then(Value::as_str) == Some(forced)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 계정_id는_jwt_페이로드에서_뽑는다() {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"https://api.openai.com/auth":{"chatgpt_account_id":"acct-1"}}"#);
        assert_eq!(account_id(&format!("h.{payload}.s")).as_deref(), Some("acct-1"));
        assert_eq!(account_id("not-a-jwt"), None);
    }

    #[test]
    fn 스트림_오류_문구와_재시도_판정() {
        let e = |s: &str| stream_error(&serde_json::from_str(s).unwrap());
        let x = e(r#"{"type":"error","code":"server_error","message":"boom"}"#);
        assert_eq!((x.message.as_str(), x.retryable), ("Codex error event: boom (code=server_error)", true));
        let x = e(r#"{"type":"error","error":{"code":"invalid_prompt","message":"Request blocked"}}"#);
        assert_eq!((x.message.as_str(), x.retryable, x.deterministic_veto), ("Codex error event: Request blocked (code=invalid_prompt)", false, true));
        assert!(x.into_failure().transport.is_none(), "명시 거부는 전송 사실을 내지 않는다");
        let x = e(r#"{"type":"response.failed","response":{"status":"failed"}}"#);
        assert_eq!((x.message.as_str(), x.retryable), ("Codex response failed (status=failed)", false));
        let x = e(r#"{"type":"error"}"#);
        assert_eq!(x.message, r#"Codex error event: {"type":"error"}"#);
        assert!(e(r#"{"type":"error","message":"Service temporarily unavailable"}"#).retryable);
        let f = e(r#"{"type":"error","code":"invalid_request_error","message":"The 'm' model is not supported when using Codex with a ChatGPT account."}"#).into_failure();
        assert_eq!(f.transport, Some(json!({"kind": "transport", "providerCode": "invalid_request_error", "credentialModelUnavailable": true})));
        assert_eq!(truncate_utf16("가나다라", 2), "가나…[truncated 2]");
    }

    #[test]
    fn 이름_지정_선택_없음_거절() {
        let body = json!({"tool_choice": {"type": "function", "name": "read"}, "tools": [{"name": "read"}]});
        let msg = "Codex error event: Tool choice 'read' not found in 'tools' parameter. (code=invalid_request_error)";
        assert!(is_statusless_named_tool_choice_not_found(msg, Some("invalid_request_error"), None, &body));
        assert!(!is_statusless_named_tool_choice_not_found(msg, Some("invalid_request_error"), Some(400), &body));
        assert!(!is_statusless_named_tool_choice_not_found(msg, Some("server_error"), None, &body));
        let other = json!({"tool_choice": {"type": "function", "name": "bash"}, "tools": [{"name": "bash"}]});
        assert!(!is_statusless_named_tool_choice_not_found(msg, Some("invalid_request_error"), None, &other));
    }

    #[test]
    fn 주소는_codex_responses로_끝난다() {
        assert_eq!(responses_url(""), "https://chatgpt.com/backend-api/codex/responses");
        assert_eq!(responses_url("http://h/x/codex/"), "http://h/x/codex/responses");
        assert_eq!(responses_url("http://h/x/codex/responses"), "http://h/x/codex/responses");
    }

    #[test]
    fn 오류_문구는_친절한_문구와_코드를_고른다() {
        let h = reqwest::header::HeaderMap::new();
        let (m, c) = parse_error(429, &h, r#"{"error":{"message":"slow"}}"#, 0);
        assert_eq!((m.as_str(), c), ("ChatGPT rate limit exceeded.", None));
        let (m, c) = parse_error(400, &h, r#"{"error":{"message":"bad","code":"c1"}}"#, 0);
        assert_eq!((m.as_str(), c.as_deref()), ("bad", Some("c1")));
        let (m, c) = parse_error(500, &h, r#"{"detail":"Request blocked."}"#, 0);
        assert_eq!((m.as_str(), c.as_deref()), ("Request blocked (code=invalid_prompt)", Some("invalid_prompt")));
    }

    #[test]
    fn move_instructions_to_input_uses_deterministic_uuidv5_and_tags_metadata() {
        let mut body = Map::new();
        body.insert("prompt_cache_key".into(), json!("thread-1"));
        body.insert("instructions".into(), json!("You are helpful."));
        body.insert("input".into(), json!([{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]));
        move_codex_instructions_to_input(&mut body);
        assert!(body.get("instructions").is_none());
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 2);
        assert_eq!(input[0]["id"], "msg_fab5c691-cbf6-54fc-b029-457941be23e4");
        assert_eq!(input[0]["role"], "developer");
        assert_eq!(input[0]["content"][0]["text"], "You are helpful.");
        assert_eq!(input[0]["internal_chat_message_metadata_passthrough"]["content_item_kinds"], json!(["model.base_instructions"]));
    }

    #[test]
    fn routing_hint_header_and_field_ordering_and_conversation_id_strip() {
        let mut m = crate::testutil::model(gjc_core::Api::OpenAiCodexResponses, "openai-codex", "gpt-6.2-astra");
        m.compat = json!({"supportsUltrafastTier": true});
        let mut opts = StreamOptions {
            api_key: Some("tok".into()),
            session_id: Some("sess-1".into()),
            service_tier: Some("ultrafast".into()),
            ..Default::default()
        };
        opts.headers.insert("conversation_id".into(), "legacy".into());
        let ctx = Context { system_prompt: vec!["sys0".into(), "sys1".into()], messages: vec![], tools: None };
        let req = build_request(&m, &ctx, &opts);
        assert_eq!(req.header("x-codex-routing-hint"), Some("model=gpt-6.2-astra;tier=ultrafast"));
        assert_eq!(req.header("session_id"), Some("sess-1"));
        assert_eq!(req.header("conversation_id"), None, "conversation_id must always be stripped");
        let keys: Vec<&str> = req.body.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(&keys[..3], &["model", "stream", "service_tier"]);
        assert!(req.body.get("instructions").is_none());
        assert_eq!(req.body["input"][0]["content"][0]["text"], "sys0");
        assert_eq!(req.body["input"][1]["content"][0]["text"], "sys1");
    }
}

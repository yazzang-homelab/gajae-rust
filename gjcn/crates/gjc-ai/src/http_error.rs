//! HTTP 오류 응답의 `errorMessage`를 만든다. 원본 `packages/ai/src/utils/http-inspector.ts`의 `finalizeErrorMessage`와
//! `utils/retry-after.ts`의 `formatErrorMessageWithRetryAfter`, 그리고 원본이 쓰는 두 SDK의 `APIError.makeMessage`.
//!
//! 문구는 차례로 붙는다:
//! 1. SDK 문구 `"<status> <본문에서 뽑은 글>"`. 뽑는 자리가 API마다 다르다(아래 `sdk_message`).
//! 2. 응답 헤더에 대기 시간이 있으면 ` retry-after-ms=<ms>`.
//! 3. OpenAI Chat Completions만: 본문의 `message (type=… param=… code=…)` 줄.
//! 4. 400이고 모델이 없다는 뜻이면 모델을 고르라는 안내.
//! 5. 400이면 보낸 요청을 파일로 남기고 그 경로와 주의 문구.
//!
//! # 원본과 다른 점
//! - 요청 덤프 파일 이름의 해시는 같은 wyhash(`common::short_hash`)지만, 덤프를 직렬화한 글(키 순서·숫자 표기)이 다르면 값이 다르다.
//! - 덤프의 `headers`(Chat Completions만 있다)는 실제로 보낸 헤더다. 원본은 SDK가 더하기 전의 헤더 목록을 적는다.
//! - 본문을 다시 직렬화할 때의 숫자 표기. 원본은 JS 규칙(`1.0` → `1`), 여기서는 serde_json 규칙(`1.0`)이다.
//!   SDK 문구가 본문을 통째로 싣는 경우(Anthropic)에만 드러난다.
//!
//! # 미구현(원본에 있음)
//! - Anthropic 400이 보내지 않은 context-management 전략을 가리킬 때의 중간자 진단(`diagnoseAnthropicContextManagementInjection`).
//! - GitHub Copilot 전용 문구(`rewriteCopilotError`).

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use gjc_core::Api;
use regex::Regex;
use reqwest::header::HeaderMap;
use serde_json::{Map, Value};

use crate::retry::parse_http_date_ms;

/// 원본 `RAW_HTTP_REQUEST_PRIVACY_NOTE`.
const RAW_HTTP_REQUEST_PRIVACY_NOTE: &str = "note: this local file is for your own debugging and may contain prompt content or request metadata — review it before sharing and do not paste its contents into public channels (issues, Discord, etc.).";
/// 원본 `MAX_RETAINED_DUMPS`.
const MAX_RETAINED_DUMPS: usize = 50;
/// 원본 `SENSITIVE_HEADERS`.
const SENSITIVE_HEADERS: [&str; 8] =
    ["authorization", "x-api-key", "api-key", "cookie", "set-cookie", "proxy-authorization", "x-goog-api-key", "cf-aig-authorization"];
const REDACTED: &str = "[redacted]";
/// 원본 `APP_NAME`. 안내 문구의 명령 이름이다.
const APP_NAME: &str = "gjc";

/// 원본 `MODEL_UNAVAILABLE_PATTERNS`.
static MODEL_UNAVAILABLE_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"(?i)\bmodel\b[^\n]*\bdoes not exist\b",
        r"(?i)\bdoes not exist\b[^\n]*\bmodel\b",
        r"(?i)\bmodel\b[^\n]*\b(not found|unavailable|not supported|no access|does not have access)\b",
        r"(?i)\b(unknown|unsupported|invalid)\s+model\b",
    ]
    .iter()
    .filter_map(|p| Regex::new(p).ok())
    .collect()
});
static NO_BODY: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)\bstatus code\s*\(no body\)").ok());

/// 실패한 요청. 문구와 덤프에 쓴다.
pub struct FailedRequest<'a> {
    pub api: Api,
    pub provider: &'a str,
    pub model: &'a str,
    pub url: &'a str,
    /// 보낸 헤더.
    pub headers: &'a [(String, String)],
    /// 보낸 본문.
    pub body: &'a Value,
    /// 400 요청 덤프를 둘 폴더. 없으면 덤프하지 않는다.
    pub dump_dir: Option<&'a Path>,
}

/// JS의 참·거짓.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// 두 SDK의 `APIError.makeMessage`. `error`는 Anthropic SDK에서는 본문 전체, OpenAI SDK에서는 본문의 `error` 필드다
/// (`@anthropic-ai/sdk/core/error.mjs`·`openai/core/error.mjs`의 `generate`). 본문이 JSON이 아니면 글 그대로 쓴다.
fn sdk_message(api: Api, status: u16, body: &str) -> String {
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    let error = match api {
        Api::AnthropicMessages => parsed.as_ref(),
        Api::OpenAiCompletions | Api::OpenAiResponses | Api::AzureOpenAiResponses | Api::GrokCliResponses => parsed.as_ref().and_then(|v| v.get("error")),
        // Bedrock은 SDK 문구를 쓰지 않는다(`Bedrock HTTP <상태>: <본문>`, `bedrock.rs`). 이 함수에 오지 않는다.
        Api::BedrockConverseStream | Api::GoogleGenerativeAi | Api::GoogleVertex | Api::OllamaChat | Api::OpenAiCodexResponses | Api::AntigravityAcp => None,
    };
    let message = error.and_then(|e| e.get("message")).filter(|m| truthy(m));
    let text = match message {
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => Some(other.to_string()),
        None => match error.filter(|e| truthy(e)) {
            Some(e) => Some(e.to_string()),
            // 본문이 JSON으로 읽히고 참이면 SDK는 본문 글을 넘기지 않는다.
            None if parsed.as_ref().is_some_and(truthy) => None,
            None => Some(body.to_string()),
        },
    };
    match text.filter(|t| !t.is_empty()) {
        Some(t) => format!("{status} {t}"),
        None => format!("{status} status code (no body)"),
    }
}

/// 원본 `getRetryAfterMsFromHeaders`: `retry-after`, `x-ratelimit-reset-ms`, `x-ratelimit-reset` 중 가장 긴 대기(ms).
fn retry_after_hint_ms(headers: &HeaderMap, now_ms: u64) -> Option<u64> {
    let get = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let now = now_ms as f64;
    let retry_after = get("retry-after").map(str::trim).filter(|v| !v.is_empty()).and_then(|v| match v.parse::<f64>() {
        Ok(n) if n.is_finite() => (n > 0.0).then(|| (n * 1000.0).ceil()),
        _ => parse_http_date_ms(v).map(|date| date as f64 - now).filter(|delay| *delay > 0.0).map(f64::ceil),
    });
    // 원본 `parseResetHeader`: 값이 크면 시각(ms 또는 초), 작으면 지금부터의 길이.
    let reset = |value: Option<&str>, relative_scale: f64| -> Option<f64> {
        let n = value?.trim().parse::<f64>().ok().filter(|n| n.is_finite() && *n > 0.0)?;
        let target = if n > 1e12 {
            n
        } else if n > 1e9 {
            n * 1000.0
        } else {
            return Some((n * relative_scale).ceil());
        };
        (target > now).then(|| (target - now).ceil())
    };
    let candidates = [retry_after, reset(get("x-ratelimit-reset-ms"), 1.0), reset(get("x-ratelimit-reset"), 1000.0)];
    candidates.into_iter().flatten().fold(None, |best: Option<f64>, v| Some(best.map_or(v, |b| b.max(v)))).map(|v| v as u64)
}

/// 비지 않은 문자열 필드(원본 `getStringProperty`).
fn string_field<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    object.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty())
}

/// 원본 `formatCapturedHttpError`: 본문에서 뽑은 `message (type=… param=… code=…)`.
fn captured_message(body: &str) -> Option<String> {
    let text = body.trim();
    if text.is_empty() {
        return None;
    }
    let Some(Value::Object(payload)) = serde_json::from_str::<Value>(text).ok() else { return Some(text.to_string()) };
    let nested = payload.get("error").and_then(Value::as_object);
    let inner = nested.unwrap_or(&payload);
    // `{"error": "글"}`: 오류 값이 글이면 그것을 쓴다.
    let string_error = if nested.is_none() { string_field(&payload, "error") } else { None };
    let message = string_field(inner, "message").or_else(|| string_field(&payload, "message")).or(string_error).unwrap_or(text);
    // 원본은 빈 값을 걸러 낸 뒤의 자리로 이름표를 붙인다(`http-inspector.ts`의 `.filter(Boolean).map((value, index) => …)`).
    // 그래서 `type`이 없고 `code`만 있으면 `type=<code>`가 된다. 그대로 따른다.
    let extras: Vec<String> = ["type", "param", "code"]
        .iter()
        .filter_map(|key| string_field(inner, key).or_else(|| string_field(&payload, key)))
        .enumerate()
        .map(|(index, value)| format!("{}={value}", ["type", "param", "code"].get(index).copied().unwrap_or("code")))
        .collect();
    Some(if extras.is_empty() { message.to_string() } else { format!("{message} ({})", extras.join(" ")) })
}

/// 원본 `formatModelUnavailableGuidance`.
fn model_unavailable_guidance(request: &FailedRequest<'_>) -> String {
    let model = if request.model.is_empty() { String::new() } else { format!(" '{}'", request.model) };
    let provider = if request.provider.is_empty() { String::new() } else { format!(" on provider '{}'", request.provider) };
    [
        format!("The configured model{model}{provider} is not available on this account/provider."),
        "Pick an available model before retrying:".to_string(),
        format!("  • List available models:  {APP_NAME} --list-models"),
        format!("  • Run with a model:        {APP_NAME} --model <model>"),
        format!("  • Configure a provider:    {APP_NAME} setup provider"),
    ]
    .join("\n")
}

/// 원본 `redactRequestUrl`: 쿼리·조각·자격 증명을 뗀 주소.
fn redact_url(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url.trim()).ok()?;
    Some(format!("{}{}", parsed.origin().ascii_serialization(), parsed.path()))
}

/// 원본 `sanitizeDumpBody`: 생각 블록의 본문과 서명을 가린다.
fn sanitize_body(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(sanitize_body).collect()),
        Value::Object(object) => {
            let redacted: &[&str] = match object.get("type").and_then(Value::as_str) {
                Some("thinking") => &["thinking", "signature", "thinkingSignature", "thoughtSignature"],
                Some("redacted_thinking" | "redactedThinking") => &["data"],
                _ => &[],
            };
            Value::Object(
                object.iter().map(|(key, v)| (key.clone(), if redacted.contains(&key.as_str()) { Value::String(REDACTED.into()) } else { sanitize_body(v) })).collect(),
            )
        }
        other => other.clone(),
    }
}

/// 원본 `sanitizeDump`가 만든 덤프 객체. 키 순서는 원본과 같다.
fn dump_value(request: &FailedRequest<'_>) -> Value {
    let mut dump = Map::new();
    dump.insert("provider".into(), Value::String(request.provider.into()));
    dump.insert("api".into(), Value::String(request.api.as_str().into()));
    dump.insert("model".into(), Value::String(request.model.into()));
    dump.insert("method".into(), Value::String("POST".into()));
    if let Some(url) = redact_url(request.url) {
        dump.insert("url".into(), Value::String(url));
    }
    // 원본은 Chat Completions 요청에만 헤더를 싣는다(`openai-completions.ts:659`). Google은 본문 뒤에 싣는다(`google-shared.ts` 덤프).
    let google = matches!(request.api, Api::GoogleGenerativeAi | Api::GoogleVertex);
    if google {
        dump.insert("body".into(), sanitize_body(request.body));
    }
    if matches!(request.api, Api::OpenAiCompletions) || google {
        let headers: Map<String, Value> = request
            .headers
            .iter()
            .map(|(name, value)| {
                let shown = if SENSITIVE_HEADERS.contains(&name.to_ascii_lowercase().as_str()) { REDACTED } else { value.as_str() };
                (name.clone(), Value::String(shown.into()))
            })
            .collect();
        dump.insert("headers".into(), Value::Object(headers));
    }
    if !google {
        dump.insert("body".into(), sanitize_body(request.body));
    }
    Value::Object(dump)
}

/// 원본 `pruneHttpRequestDumps`: 가장 새 것 `MAX_RETAINED_DUMPS`개만 남긴다. 실패는 넘어간다(원본도 진단이 두 번째
/// 실패를 만들지 않게 모든 단계의 오류를 삼킨다, `http-inspector.ts:139-158`).
fn prune_dumps(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut names: Vec<String> = entries.filter_map(|e| e.ok()).filter_map(|e| e.file_name().into_string().ok()).filter(|n| n.ends_with(".json")).collect();
    // 이름이 `<ms>-<해시>.json`이라 글자 순서가 시간 순서다.
    names.sort();
    let excess = names.len().saturating_sub(MAX_RETAINED_DUMPS);
    for name in names.iter().take(excess) {
        let _ = std::fs::remove_file(dir.join(name));
    }
}

/// 덤프를 쓰고 그 경로를 돌려준다.
fn write_dump(dir: &Path, request: &FailedRequest<'_>, now_ms: u64) -> std::io::Result<PathBuf> {
    let dump = dump_value(request);
    // 원본 `Bun.hash(JSON.stringify(sanitizedDump)).toString(36)`. 직렬화 표기가 같을 때 값도 같다.
    let path = dir.join(format!("{now_ms}-{}.json", crate::common::short_hash(&dump.to_string())));
    std::fs::create_dir_all(dir)?;
    let text = serde_json::to_string_pretty(&dump).map_err(std::io::Error::other)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    std::io::Write::write_all(&mut options.open(&path)?, format!("{text}\n").as_bytes())?;
    prune_dumps(dir);
    Ok(path)
}

/// HTTP 오류 응답의 `errorMessage`. 400이고 `dump_dir`가 있으면 요청 덤프를 쓴다.
pub fn http_error_message(request: &FailedRequest<'_>, status: u16, headers: &HeaderMap, body: &str, now_ms: u64) -> String {
    let mut message = sdk_message(request.api, status, body);
    if !message.contains("retry-after-ms=")
        && let Some(ms) = retry_after_hint_ms(headers, now_ms)
    {
        message = format!("{message} retry-after-ms={ms}");
    }
    // 원본은 Chat Completions에서만 응답 본문을 따로 잡아 넘긴다(`openai-completions.ts:685-716`).
    if request.api == Api::OpenAiCompletions
        && let Some(captured) = captured_message(body)
    {
        if NO_BODY.as_ref().is_some_and(|re| re.is_match(&message)) {
            message = format!("{status} status code: {captured}");
        } else if !message.contains(&captured) {
            message = format!("{message}\n{captured}");
        }
    }
    if status != 400 {
        return message;
    }
    if MODEL_UNAVAILABLE_PATTERNS.iter().any(|re| re.is_match(&message)) {
        message = format!("{message}\n\n{}", model_unavailable_guidance(request));
    }
    match request.dump_dir {
        None => message,
        Some(dir) => match write_dump(dir, request, now_ms) {
            Ok(path) => format!("{message}\nraw-http-request={}\n{RAW_HTTP_REQUEST_PRIVACY_NOTE}", path.display()),
            Err(e) => format!("{message}\nraw-http-request-save-failed={e}"),
        },
    }
}

/// 원본 `appendRawHttpRequestDumpFor400`만 따로: 상태가 400이고 `dump_dir`가 있으면 요청 덤프를 쓰고 경로와 주의 문구를 붙인다.
/// SDK 문구나 모델 안내 없이 호출하는 프로바이더(Bedrock)가 쓴다.
pub fn append_raw_dump_for_400(request: &FailedRequest<'_>, status: Option<u16>, message: String, now_ms: u64) -> String {
    let (Some(400), Some(dir)) = (status, request.dump_dir) else { return message };
    match write_dump(dir, request, now_ms) {
        Ok(path) => format!("{message}\nraw-http-request={}\n{RAW_HTTP_REQUEST_PRIVACY_NOTE}", path.display()),
        Err(e) => format!("{message}\nraw-http-request-save-failed={e}"),
    }
}

/// 상태 코드만 있는 오류(Google `Google API error (<상태>): …`)의 `errorMessage`: 400이고 모델이 없다는 뜻이면 안내, 400이면 요청 덤프.
/// 원본 `finalizeErrorMessage`에서 응답 헤더와 캡처한 본문이 없는 경우다.
pub fn finalize_status_error_message(request: &FailedRequest<'_>, status: u16, message: String, now_ms: u64) -> String {
    let mut message = message;
    if status == 400 && MODEL_UNAVAILABLE_PATTERNS.iter().any(|re| re.is_match(&message)) {
        message = format!("{message}\n\n{}", model_unavailable_guidance(request));
    }
    append_raw_dump_for_400(request, Some(status), message, now_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request<'a>(api: Api, body: &'a Value, headers: &'a [(String, String)], dump_dir: Option<&'a Path>) -> FailedRequest<'a> {
        FailedRequest { api, provider: "mock", model: "m", url: "http://127.0.0.1:9/v1/messages?key=secret#frag", headers, body, dump_dir }
    }

    #[test]
    fn sdk_문구는_api마다_본문의_다른_자리를_쓴다() {
        let anthropic = r#"{"type":"error","error":{"type":"invalid_request_error","message":"too long"}}"#;
        // Anthropic SDK는 본문 전체를 오류로 본다: 맨 위에 `message`가 없으니 본문을 통째로 싣는다.
        assert_eq!(sdk_message(Api::AnthropicMessages, 400, anthropic), format!("400 {anthropic}"));
        assert_eq!(sdk_message(Api::AnthropicMessages, 400, r#"{"message":"top"}"#), "400 top");
        // OpenAI SDK는 `error` 필드를 오류로 본다.
        assert_eq!(sdk_message(Api::OpenAiCompletions, 400, anthropic), "400 too long");
        assert_eq!(sdk_message(Api::OpenAiResponses, 400, r#"{"error":{"message":{"a":1}}}"#), r#"400 {"a":1}"#);
        assert_eq!(sdk_message(Api::OpenAiResponses, 400, r#"{"error":{"code":"x"}}"#), r#"400 {"code":"x"}"#);
        assert_eq!(sdk_message(Api::OpenAiCompletions, 400, r#"{"error":"plain"}"#), r#"400 "plain""#);
        // `error`가 없는 JSON 본문은 OpenAI SDK에서 글이 없다.
        assert_eq!(sdk_message(Api::OpenAiCompletions, 502, r#"{"message":"top"}"#), "502 status code (no body)");
        // JSON이 아니면 글 그대로, 비면 본문 없음.
        assert_eq!(sdk_message(Api::AnthropicMessages, 502, "<html>bad gateway</html>"), "502 <html>bad gateway</html>");
        assert_eq!(sdk_message(Api::OpenAiCompletions, 500, ""), "500 status code (no body)");
        // 거짓인 JSON 값(`null`, `0`)은 본문 글로 돌아간다.
        assert_eq!(sdk_message(Api::AnthropicMessages, 500, "null"), "500 null");
    }

    #[test]
    fn 잡은_본문_줄은_걸러_낸_뒤의_자리로_이름표를_붙인다() {
        assert_eq!(captured_message(r#"{"error":{"message":"bad","type":"t","param":"p","code":"c"}}"#).as_deref(), Some("bad (type=t param=p code=c)"));
        assert_eq!(captured_message(r#"{"error":{"message":"bad","code":"c"}}"#).as_deref(), Some("bad (type=c)"));
        assert_eq!(captured_message(r#"{"error":"plain"}"#).as_deref(), Some("plain"));
        assert_eq!(captured_message(r#"{"message":"top","type":"t"}"#).as_deref(), Some("top (type=t)"));
        assert_eq!(captured_message(" not json \n").as_deref(), Some("not json"));
        assert_eq!(captured_message("  "), None);
    }

    #[test]
    fn 대기_시간은_세_헤더_가운데_가장_긴_것() {
        let headers = |pairs: &[(&'static str, &str)]| -> HeaderMap {
            let mut map = HeaderMap::new();
            for (name, value) in pairs {
                map.insert(*name, value.parse().unwrap());
            }
            map
        };
        assert_eq!(retry_after_hint_ms(&headers(&[]), 0), None);
        assert_eq!(retry_after_hint_ms(&headers(&[("retry-after", "1.5")]), 0), Some(1500));
        assert_eq!(retry_after_hint_ms(&headers(&[("retry-after", "0")]), 0), None);
        assert_eq!(retry_after_hint_ms(&headers(&[("retry-after", "Thu, 01 Jan 1970 00:00:10 GMT")]), 4000), Some(6000));
        assert_eq!(retry_after_hint_ms(&headers(&[("retry-after", "2"), ("x-ratelimit-reset-ms", "2500"), ("x-ratelimit-reset", "1")]), 0), Some(2500));
        // 큰 값은 시각이다: 초 단위 epoch, ms 단위 epoch.
        assert_eq!(retry_after_hint_ms(&headers(&[("x-ratelimit-reset", "2000000000")]), 1_999_999_000_000), Some(1_000_000));
        assert_eq!(retry_after_hint_ms(&headers(&[("x-ratelimit-reset-ms", "2000000000000")]), 2_000_000_000_500), None);
    }

    #[test]
    fn 완성된_문구() {
        let body = json!({});
        let none = HeaderMap::new();
        let completions = request(Api::OpenAiCompletions, &body, &[], None);
        // 실측(`parity/out/stability-orig.json`의 HTTP 400): SDK 문구 다음 줄에 잡은 본문 줄.
        assert_eq!(
            http_error_message(&completions, 400, &none, r#"{"error":{"message":"bad request from mock","type":"invalid_request_error"}}"#, 0),
            "400 bad request from mock\nbad request from mock (type=invalid_request_error)"
        );
        // 잡은 줄이 이미 들어 있으면 붙이지 않는다. 본문 없음 문구는 잡은 줄로 바꾼다.
        assert_eq!(http_error_message(&completions, 500, &none, r#"{"error":{"message":"boom"}}"#, 0), "500 boom");
        assert_eq!(http_error_message(&completions, 502, &none, r#"{"message":"top"}"#, 0), "502 status code: top");
        let mut limited = HeaderMap::new();
        limited.insert("retry-after", "3".parse().unwrap());
        let anthropic = request(Api::AnthropicMessages, &body, &[], None);
        assert_eq!(http_error_message(&anthropic, 429, &limited, r#"{"message":"slow down"}"#, 0), "429 slow down retry-after-ms=3000");
        // 모델이 없다는 400에는 안내가 붙는다.
        let missing = http_error_message(&anthropic, 400, &none, r#"{"message":"The requested model 'm' does not exist."}"#, 0);
        assert!(missing.starts_with("400 The requested model 'm' does not exist.\n\nThe configured model 'm' on provider 'mock' is not available"), "{missing}");
        assert!(missing.ends_with("  • Configure a provider:    gjc setup provider"), "{missing}");
        // 400이 아니면 안내도 덤프도 없다.
        assert_eq!(http_error_message(&anthropic, 404, &none, r#"{"message":"model does not exist"}"#, 0), "404 model does not exist");
    }

    #[test]
    fn 요청_덤프는_비밀을_가리고_가장_새_쉰_개만_남는다() {
        let dir = tempfile::tempdir().unwrap();
        let dumps = dir.path().join("http-400-requests");
        let body = json!({"model": "m", "messages": [{"role": "assistant", "content": [
            {"type": "thinking", "thinking": "secret thought", "signature": "sig"},
            {"type": "redacted_thinking", "data": "blob"},
            {"type": "text", "text": "kept"}]}]});
        let headers = [("Authorization".to_string(), "Bearer sk-x".to_string()), ("x-custom".to_string(), "v".to_string())];
        let completions = request(Api::OpenAiCompletions, &body, &headers, Some(&dumps));
        let message = http_error_message(&completions, 400, &HeaderMap::new(), r#"{"error":{"message":"bad"}}"#, 1_700_000_000_000);
        let lines: Vec<&str> = message.split('\n').collect();
        assert_eq!(lines.first().copied(), Some("400 bad"));
        assert_eq!(lines.last().copied(), Some(RAW_HTTP_REQUEST_PRIVACY_NOTE));
        let path = lines.get(1).and_then(|l| l.strip_prefix("raw-http-request=")).expect("둘째 줄은 덤프 경로");
        assert!(path.starts_with(&format!("{}/1700000000000-", dumps.display())) && path.ends_with(".json"), "{path}");
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.ends_with("}\n") && text.contains("\n  \"provider\": \"mock\""), "두 칸 들여쓰기와 끝 줄바꿈: {text}");
        let dump: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(dump.as_object().unwrap().keys().collect::<Vec<_>>(), ["provider", "api", "model", "method", "url", "headers", "body"]);
        assert_eq!(dump["url"], "http://127.0.0.1:9/v1/messages");
        assert_eq!(dump["headers"], json!({"Authorization": "[redacted]", "x-custom": "v"}));
        let blocks = &dump["body"]["messages"][0]["content"];
        assert_eq!(blocks[0], json!({"type": "thinking", "thinking": "[redacted]", "signature": "[redacted]"}));
        assert_eq!(blocks[1], json!({"type": "redacted_thinking", "data": "[redacted]"}));
        assert_eq!(blocks[2], json!({"type": "text", "text": "kept"}));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // Anthropic 요청의 덤프에는 헤더가 없다.
        let anthropic = request(Api::AnthropicMessages, &body, &headers, Some(&dumps));
        let message = http_error_message(&anthropic, 400, &HeaderMap::new(), "{}", 1_700_000_000_001);
        let path = message.split('\n').find_map(|l| l.strip_prefix("raw-http-request=")).unwrap();
        let dump: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert!(dump.get("headers").is_none());

        for i in 0..60u64 {
            let _ = http_error_message(&anthropic, 400, &HeaderMap::new(), "{}", 1_700_000_001_000 + i);
        }
        let mut names: Vec<String> = std::fs::read_dir(&dumps).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        assert_eq!(names.len(), MAX_RETAINED_DUMPS);
        assert!(names.first().unwrap().starts_with("1700000001010-"), "오래된 것부터 지운다: {:?}", names.first());
    }

    #[test]
    fn 덤프를_쓰지_못하면_그_사유를_붙인다() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("file");
        std::fs::write(&blocker, "x").unwrap();
        let body = json!({});
        let anthropic = request(Api::AnthropicMessages, &body, &[], Some(&blocker));
        let message = http_error_message(&anthropic, 400, &HeaderMap::new(), "{}", 1);
        assert!(message.starts_with("400 {}\nraw-http-request-save-failed="), "{message}");
    }
}

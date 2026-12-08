//! 컨텍스트 오버플로 판정(원본 overflow.ts `classifyContextOverflow`, recon/02 §6.4).

use gjc_core::{AssistantMessage, StopReason};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

/// 이 값 이하의 사용량으로 끝난 빈 `stop` 응답은 조용한 오버플로로 본다.
pub const EMPTY_RESPONSE_USAGE_THRESHOLD: u64 = 5;

const OVERFLOW_PATTERN_SOURCES: &[&str] = &[
    r"(?i)prompt is too long",
    r"(?i)input is too long for requested model",
    r"(?i)exceeds the context window",
    r"(?i)input token count.*exceeds the maximum",
    r"(?i)maximum prompt length is \d+",
    r"(?i)reduce the length of the messages",
    r"(?i)maximum context length is \d+ tokens",
    r"(?i)exceeds the limit of \d+",
    r"(?i)exceeds the available context size",
    r"(?i)requested tokens?.*exceed.*context (window|length|size)",
    r"(?i)context (window|length|size).*(exceeded|overflow|too small)",
    r"(?i)(prompt|input).*(too long|too large).*(context|n_ctx)",
    r"(?i)requested tokens?.*(exceeds?|greater than).*(n_ctx|context)",
    r"(?i)greater than the context length",
    r"(?i)context window exceeds limit",
    r"(?i)exceeded model token limit",
    r"(?i)context[_ ]length[_ ]exceeded",
    r"(?i)too many tokens",
    r"(?i)token limit exceeded",
    r"(?i)request_too_large",
    r"(?i)request exceeds the maximum size",
    r"(?i)payload too large",
    r"(?i)entity too large",
    r"(?i)\b413\b.*\b(request|payload|entity)\b.*\btoo large\b",
    r"(?i)model_context_window_exceeded",
];

static OVERFLOW_PATTERNS: LazyLock<Vec<Regex>> =
    LazyLock::new(|| OVERFLOW_PATTERN_SOURCES.iter().filter_map(|p| Regex::new(p).ok()).collect());

static NO_BODY: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)\b4(00|13)\s*(status code)?\s*\(no body\)").ok());

static MEASURED: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)prompt is too long:\s*(\d+)\s*tokens?\s*>\s*(\d+)\s*maximum").ok());

const OVERFLOW_PROVIDER_CODES: &[&str] = &["context_length_exceeded", "request_too_large"];
const NON_OVERFLOW_PROVIDER_CODES: &[&str] = &[
    "authentication_error",
    "invalid_api_key",
    "invalid_token",
    "token_expired",
    "unauthorized",
    "forbidden",
    "insufficient_quota",
    "quota_exceeded",
    "quota_exhausted",
    "usage_limit_reached",
    "usage_not_included",
    "out_of_credits",
    "rate_limit",
    "rate_limit_error",
    "rate_limit_exceeded",
    "too_many_requests",
    "empty_response",
];
const GENERIC_ENVELOPE_PROVIDER_CODES: &[&str] = &["invalid_request_error"];

/// 정규화된 전송 실패 사실. 메시지의 `transportFailure` 객체에서 읽는다.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransportFacts {
    pub status: Option<u64>,
    pub openai_error_code: Option<String>,
    pub anthropic_error_type: Option<String>,
    pub provider_code: Option<String>,
    /// `retainedHeaderRecord`가 남긴 재시도 신호 헤더(`retry-after`, `retry-after-ms`).
    pub headers: Option<serde_json::Map<String, Value>>,
    /// 제공자가 보고한 총 시도 한도(`retryMaxAttempts`).
    pub retry_max_attempts: Option<u64>,
    /// HTTP/2 리셋 코드·네이티브 코드(진단용).
    pub http2_rst_code: Option<u64>,
    pub native_error_code: Option<String>,
    /// 원본 `credentialModelUnavailable`(자격 회전 갈래는 managed 전용).
    pub credential_model_unavailable: bool,
}

impl TransportFacts {
    /// 메시지의 `extra["transportFailure"]`에서 읽는다. 없으면 `errorStatus`만 쓴다.
    pub fn from_message(msg: &AssistantMessage) -> Option<Self> {
        let t = msg.extra.get("transportFailure");
        let s = |k: &str| t.and_then(|t| t.get(k)).and_then(|v| v.as_str()).map(str::to_string);
        let status = t.and_then(|t| t.get("status")).and_then(|v| v.as_u64()).or(msg.error_status.map(u64::from));
        let headers = t.and_then(|t| t.get("headers")).and_then(Value::as_object).cloned();
        let retry_max_attempts = t.and_then(|t| t.get("retryMaxAttempts")).and_then(Value::as_u64).filter(|n| *n > 0);
        let http2_rst_code = t.and_then(|t| t.get("http2RstCode")).and_then(Value::as_u64);
        let native_error_code = t.and_then(|t| t.get("nativeErrorCode")).and_then(Value::as_str).filter(|c| {
            c.starts_with("ERR_HTTP2_") && c.chars().all(|ch| ch.is_ascii_uppercase() || ch == '_')
        }).map(str::to_string);
        let credential_model_unavailable = t.and_then(|t| t.get("credentialModelUnavailable")).and_then(Value::as_bool) == Some(true);
        let facts = Self { status, openai_error_code: s("openaiErrorCode"), anthropic_error_type: s("anthropicErrorType"), provider_code: s("providerCode"), headers, retry_max_attempts, http2_rst_code, native_error_code, credential_model_unavailable };
        if t.is_none() && facts.status.is_none() { None } else { Some(facts) }
    }

    /// 원본의 코드 우선순위(`openaiErrorCode ?? anthropicErrorType ?? providerCode`) 목록.
    pub fn codes(&self) -> Vec<String> {
        [&self.openai_error_code, &self.anthropic_error_type, &self.provider_code]
            .into_iter()
            .flatten()
            .map(|c| c.to_lowercase())
            .collect()
    }
}

fn is_no_body(s: &str) -> bool {
    NO_BODY.as_ref().is_some_and(|r| r.is_match(s))
}

/// 제공자가 보고한 `<used> tokens > <limit> maximum`이 실제로 초과인가.
fn has_self_verifying_measurement(msg: &AssistantMessage) -> bool {
    if msg.stop_reason != StopReason::Error {
        return false;
    }
    let Some(text) = msg.error_message.as_deref() else { return false };
    let Some(caps) = MEASURED.as_ref().and_then(|r| r.captures(text)) else { return false };
    let used = caps.get(1).and_then(|m| m.as_str().parse::<f64>().ok());
    let max = caps.get(2).and_then(|m| m.as_str().parse::<f64>().ok());
    match (used, max) {
        (Some(u), Some(m)) => m > 0.0 && u > m,
        _ => false,
    }
}

/// 오버플로 판정. `context_window`가 None이거나 0이면 조용한 오버플로(사용량 초과) 검사를 건너뛴다.
pub fn classify_context_overflow(msg: &AssistantMessage, transport: Option<&TransportFacts>, context_window: Option<u64>) -> bool {
    if matches!(transport.and_then(|t| t.status), Some(429) | Some(402)) {
        return false;
    }
    let codes = transport.map(TransportFacts::codes).unwrap_or_default();
    if codes.iter().any(|c| OVERFLOW_PROVIDER_CODES.contains(&c.as_str())) {
        return true;
    }
    if codes.iter().any(|c| NON_OVERFLOW_PROVIDER_CODES.contains(&c.as_str())) {
        return false;
    }
    if codes.iter().any(|c| GENERIC_ENVELOPE_PROVIDER_CODES.contains(&c.as_str())) && !has_self_verifying_measurement(msg) {
        return false;
    }
    let status = transport.and_then(|t| t.status);
    if matches!(status, Some(400) | Some(413)) && msg.error_message.as_deref().is_none_or(|m| m.is_empty() || is_no_body(m)) {
        return true;
    }
    if msg.stop_reason == StopReason::Error
        && let Some(text) = msg.error_message.as_deref().filter(|m| !m.is_empty())
            && (OVERFLOW_PATTERNS.iter().any(|p| p.is_match(text)) || is_no_body(text)) {
                return true;
            }
    if let Some(window) = context_window.filter(|w| *w > 0) {
        let input = msg.usage.input + msg.usage.cache_read + msg.usage.cache_write;
        if input > window {
            return true;
        }
    }
    msg.stop_reason == StopReason::Stop
        && msg.content.is_empty()
        && msg.usage.input + msg.usage.output <= EMPTY_RESPONSE_USAGE_THRESHOLD
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_core::{AssistantContent, TextContent};
    use serde_json::json;

    fn err(msg: &str) -> AssistantMessage {
        let mut m = AssistantMessage::empty("anthropic-messages", "anthropic", "m");
        m.stop_reason = StopReason::Error;
        m.error_message = Some(msg.into());
        m.content.push(AssistantContent::Text(TextContent { text: "x".into(), text_signature: None }));
        m
    }

    #[test]
    fn provider_prose_patterns() {
        assert!(classify_context_overflow(&err("prompt is too long: 213462 tokens > 200000 maximum"), None, None));
        assert!(classify_context_overflow(&err("Your input exceeds the context window of this model"), None, None));
        assert!(classify_context_overflow(&err("400 status code (no body)"), None, None));
        assert!(!classify_context_overflow(&err("Overloaded"), None, None));
        let mut ok = err("prompt is too long");
        ok.stop_reason = StopReason::Stop;
        assert!(!classify_context_overflow(&ok, None, None), "error가 아니면 문구만으로는 판정하지 않는다");
    }

    #[test]
    fn typed_facts_beat_prose() {
        let m = err("context length exceeded");
        let rate = TransportFacts { status: Some(429), ..Default::default() };
        assert!(!classify_context_overflow(&m, Some(&rate), None));
        let payment = TransportFacts { status: Some(402), ..Default::default() };
        assert!(!classify_context_overflow(&m, Some(&payment), None));
        let quota = TransportFacts { provider_code: Some("insufficient_quota".into()), ..Default::default() };
        assert!(!classify_context_overflow(&m, Some(&quota), None));
        let typed = TransportFacts { openai_error_code: Some("context_length_exceeded".into()), ..Default::default() };
        assert!(classify_context_overflow(&err("zzz"), Some(&typed), None));
    }

    #[test]
    fn 메시지_전송_사실은_세션_판정에만_쓴다() {
        // 원본 print는 `isContextOverflow`(사실 없음)라 401·429여도 문구가 초과 패턴이면 초과다. 세션 판정은 사실이 앞선다.
        let mut m = err("token limit exceeded");
        m.extra.insert("transportFailure".into(), json!({"status": 401, "openaiErrorCode": "invalid_api_key"}));
        assert!(crate::is_context_overflow(&m, 200_000));
        assert!(!crate::classify_message_overflow(&m, 200_000));
    }

    #[test]
    fn generic_envelope_requires_self_verifying_measurement() {
        let env = TransportFacts { anthropic_error_type: Some("invalid_request_error".into()), ..Default::default() };
        assert!(classify_context_overflow(&err("prompt is too long: 1158066 tokens > 1000000 maximum"), Some(&env), None));
        assert!(!classify_context_overflow(&err("prompt is too long: 10 tokens > 1000000 maximum"), Some(&env), None));
        assert!(!classify_context_overflow(&err("too many tokens"), Some(&env), None));
    }

    #[test]
    fn status_without_body_and_silent_overflow() {
        let mut m = AssistantMessage::empty("openai-completions", "p", "m");
        m.stop_reason = StopReason::Error;
        let facts = TransportFacts { status: Some(413), ..Default::default() };
        assert!(classify_context_overflow(&m, Some(&facts), None));
        let mut silent = AssistantMessage::empty("openai-completions", "p", "m");
        silent.content.push(AssistantContent::Text(TextContent { text: "x".into(), text_signature: None }));
        silent.usage.input = 150;
        silent.usage.cache_read = 60;
        assert!(classify_context_overflow(&silent, None, Some(200)));
        assert!(!classify_context_overflow(&silent, None, Some(0)));
        assert!(!classify_context_overflow(&silent, None, Some(300)));
    }

    #[test]
    fn empty_stop_response_with_tiny_usage() {
        let mut m = AssistantMessage::empty("a", "p", "m");
        m.usage.input = 1;
        m.usage.output = 1;
        assert!(classify_context_overflow(&m, None, None));
        m.usage.output = 5;
        assert!(!classify_context_overflow(&m, None, None));
    }

    #[test]
    fn reads_transport_failure_from_message_extra() {
        let mut m = err("whatever");
        m.extra.insert("transportFailure".into(), json!({"status": 429, "providerCode": "rate_limit"}));
        let f = TransportFacts::from_message(&m);
        assert_eq!(f.as_ref().and_then(|f| f.status), Some(429));
        assert!(!classify_context_overflow(&m, f.as_ref(), None));
    }
}

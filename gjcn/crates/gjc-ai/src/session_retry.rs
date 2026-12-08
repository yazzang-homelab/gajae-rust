//! 세션 수준 자동 재시도 판정(원본 `session/agent-session.ts`의 `#isRetryableError`·`#classifyErrorForRetry`·
//! `#handleRetryableError` 가운데 managed fallback이 꺼진 갈래). 요청·스트림 재시도(`retry.rs`)가 끝난 뒤에도
//! 실패한 실행을 세션이 같은 모델로 다시 도는가를 정한다.
//!
//! 다루지 않는 것(원본 갈래를 끈 상태와 같은 판정만 한다): `retry.fallbackChains`·managed fallback·서킷·자격 회전
//! (`#markFailedCredential`, codex credential rotation). `scope`/`scopeWasClean`(확장 핸들러가 실행된 적 없는 시도)는
//! 이 실행기에 확장이 없어 항상 있는·깨끗한 것으로 본다. `hasCleanRetryReplaySafety`(그 프롬프트가 보이는 활동을 했는가)는
//! 호출자가 모은 `run_clean`으로 받는다.

use gjc_core::{Api, AssistantContent, AssistantMessage, Message, Model, StopReason};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

use crate::overflow::TransportFacts;

/// 원본 `STREAM_FIRST_EVENT_TIMEOUT_PROVIDER_CODE`.
pub const STREAM_FIRST_EVENT_TIMEOUT_PROVIDER_CODE: &str = "stream_first_event_timeout";
/// 원본 `EMPTY_RESPONSE_PROVIDER_CODE`.
pub const EMPTY_RESPONSE_PROVIDER_CODE: &str = "empty_response";
/// 원본 `SERVER_OVERLOADED_PROVIDER_CODE`(대소문자 구분 비교).
pub const SERVER_OVERLOADED_PROVIDER_CODE: &str = "server_is_overloaded";
/// 원본 `REPETITION_GUARD_ERROR_CODE`(`utils/stream-repetition-guard.ts`).
pub const REPETITION_GUARD_ERROR_CODE: &str = "repetition_guard_tripped";
/// 원본 `PROVIDER_PROTOCOL_MISMATCH_ERROR_CODE`.
pub const PROVIDER_PROTOCOL_MISMATCH_ERROR_CODE: &str = "provider_protocol_mismatch";

/// 원본 `CODEX_PROVIDER_FAILURE_CODES`.
const CODEX_PROVIDER_FAILURE_CODES: &[&str] = &["server_is_overloaded", "server_error", "internal_error"];
/// 원본 `BARE_DEFAULT_CODEX_PROVIDER_FAILURE_CODES`와 같은 목록(위와 같다).
const BARE_DEFAULT_CODEX_PROVIDER_FAILURE_CODES: &[&str] = CODEX_PROVIDER_FAILURE_CODES;

fn is_match(re: &LazyLock<Option<Regex>>, s: &str) -> bool {
    re.as_ref().is_some_and(|r| r.is_match(s))
}

// ── 문구 패턴(원본과 같은 정규식) ──────────────────────────────────────────────

/// 원본 `TRANSIENT_TRANSPORT_ERROR_MESSAGE`.
static TRANSIENT_TRANSPORT_ERROR_MESSAGE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)overloaded|provider.?returned.?error|rate.?limit|too many requests|429|500|502|503|504|service.?unavailable|server.?error|internal.?error|retry your request|network.?error|connection.?error|connection.?refused|other side closed|fetch failed|upstream.?connect|reset before headers|socket hang up|timed? out|timeout|terminated|retry delay|stream stall|no error details in response",
    )
    .ok()
});

/// 원본 `TERMINAL_ERROR_MESSAGE`.
static TERMINAL_ERROR_MESSAGE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)unauthorized|forbidden|authentication_error|permission_error|permission denied|invalid api key|invalid_request_error|invalid request|bad request|bad_request|validation_error|unprocessable|payload too large|payment required|insufficient_quota|insufficient credits|missing required (parameter|field)|invalid schema|invalid tool_choice|unsupported (parameter|value|model)|model_not_found|no such model|unknown model|does not (exist|support)|request was aborted|request aborted|the user aborted",
    )
    .ok()
});

/// 원본 `#isFirstEventTimeoutErrorMessage`의 정규식.
static FIRST_EVENT_TIMEOUT_ERROR_PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)timed?\s*out while waiting for the first event|timeout waiting for first").ok()
});

/// 원본 `PROVIDER_FIRST_EVENT_TIMEOUT_ERROR`/`WRAPPED_…`/`PROVIDER_…_WITHOUT_ARTICLE_ERROR`.
const PROVIDER_FET: &str = "Provider stream timed out while waiting for the first event";
const WRAPPED_PROVIDER_FET: &str = "Error: Provider stream timed out while waiting for the first event";
const PROVIDER_FET_NO_ARTICLE: &str = "Provider stream timed out while waiting for first event";

/// 원본 `terminalProviderFirstEventTimeoutIdentity`.
fn terminal_provider_fet_identity(error_message: &str) -> &str {
    if error_message == WRAPPED_PROVIDER_FET { PROVIDER_FET } else { error_message }
}

/// 원본 `BARE_DEFAULT_WATCHDOG_ERROR`(상태·코드 없는 제공자별 감시 문구).
static BARE_DEFAULT_WATCHDOG_ERROR: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:[A-Za-z][A-Za-z0-9-]*(?: [A-Za-z][A-Za-z0-9-]*){0,3} )stream (?:timed out while waiting for the first event|stalled while waiting for the next event)$").ok()
});

/// 원본 `isIdleStreamStallErrorMessage`가 쓰는 스톨 문구.
static IDLE_STREAM_STALL: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)stream stalled while waiting for the next event").ok());

/// 원본 `isUsageLimitError`의 `USAGE_LIMIT_PATTERN`.
static USAGE_LIMIT_PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)usage.?limit|usage_limit_reached|usage_not_included|limit_reached|model.?limit|model_limit_reached|message.?limit|message_limit_reached|limit for this model|weekly/monthly\s+limit\s+exhausted|quota.?exceeded|quota.?reached|out_of_credits|credits_required|usage credits are required|request would exceed your account.?s rate limit|resource has been exhausted[^\n]*(?:quota|limit)").ok()
});

/// 원본 `#isLocalProviderAvailabilityErrorMessage`.
static LOCAL_PROVIDER_AVAILABILITY_ERROR_MESSAGE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)connection.?refused|econnrefused|timed?\s*out|timeout|fetch failed|network.?error|socket hang up|terminated|service.?unavailable|server.?error|internal.?error|503|model_not_found|model not found|no such model|unknown model|model .*not.*(found|available|loaded)|not ready|not.?ready|warming|loading|currently loading|try again|out of memory|\boom\b|memory guard|insufficient memory|not enough memory|failed to allocate|kv.?cache|malformed (stream|streaming|sse)|invalid (stream|streaming|sse)|stream envelope error|unexpected end of (json|input)|unterminated json|no error details in response",
    )
    .ok()
});

/// 원본 `EXPLICIT_HTTP_STATUS_ERROR`(`classifyErrorForRetry`의 명시 상태 정규식).
static EXPLICIT_HTTP_STATUS_ERROR: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:http(?:\s+status)?|status(?:[\s_-]+code)?)(?:\s+|[:=]\s*)(\d{3})\b").ok());

/// 원본 `isAnthropicOverloadedEnvelope`: 본문이 통째로 `{"type":"error","error":{"type":"overloaded_error"}}`인가.
fn is_anthropic_overloaded_envelope(error_message: &str) -> bool {
    let trimmed = error_message.trim();
    if !trimmed.starts_with('{') {
        return false;
    }
    let Ok(v) = serde_json::from_str::<Value>(trimmed) else { return false };
    v.get("type").and_then(Value::as_str) == Some("error")
        && v.pointer("/error/type").and_then(Value::as_str) == Some("overloaded_error")
}


/// 원본 `/rate.?limit|too many requests/i`(명시 상태 없는 4xx 예외 문구).
static RATE_LIMIT_PROSE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)rate.?limit|too many requests").ok());
/// 원본 `isLegacyProviderSafetyStopMessage`(`session/provider-safety-stop.ts`). 원본 끝의 `(?![\s\S])`(입력 끝)는 `\z`로 옮긴다
/// (`regex`는 앞보기를 받지 않아 그대로 두면 컴파일에 실패해 판정이 늘 거짓이 된다).
static LEGACY_PROVIDER_SAFETY_STOP: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:refusal(?: \([^()\s\r\n](?:[^()\r\n]*[^()\s\r\n])?\))?(?:: \S(?:[^\r\n]*\S)?)?|content flagged by safety filters|blocked under anthropic's usage policy\.|provider finish_reason: content_filter)[ \t]*\z",
    )
    .ok()
});

/// 원본 `BARE_DEFAULT_CODEX_RETRYABLE_ERROR`.
static BARE_DEFAULT_CODEX_RETRYABLE_ERROR: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^Codex error event(?:: .*)? \(code=(?:server_is_overloaded|server_error|internal_error)(?:, [^)]+)*\)$").ok());

/// 원본 `BARE_DEFAULT_CODEX_OVERLOAD_ERROR`.
static BARE_DEFAULT_CODEX_OVERLOAD_ERROR: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^Codex error event(?:: .*)? \(code=server_is_overloaded(?:, [^)]+)*\)$").ok());

/// 원본 `CODEX_EXPLICIT_TERMINAL_VETO_CODES`.
const CODEX_EXPLICIT_TERMINAL_VETO_CODES: &[&str] =
    &["invalid_function_parameters", "invalid_schema", "invalid_tool_schema", "invalid_prompt"];

/// 원본 `CODEX_NON_RETRYABLE_EVENT_MESSAGE`.
static CODEX_NON_RETRYABLE_EVENT_MESSAGE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)invalid[_ -]function[_ -]parameters|invalid schema for function|invalid[_ -]tool[_ -]schema|schema must have type ["']?object["']?|request blocked[^\n]*invalid[_ -]prompt|code=invalid[_ -]prompt"#,
    )
    .ok()
});

/// 원본 `isExplicitCodexTerminalVeto`(`providers/openai-codex-responses.ts`).
fn is_explicit_codex_terminal_veto(code: Option<&str>, provider_message: &str) -> bool {
    code.is_some_and(|c| CODEX_EXPLICIT_TERMINAL_VETO_CODES.contains(&c.to_lowercase().as_str()))
        || is_match(&CODEX_NON_RETRYABLE_EVENT_MESSAGE, provider_message)
}

/// 메시지의 typed transportFact에서 문자열 필드 하나(`null`은 없는 것으로 본다).
/// 메시지의 typed `transportFailure` 객체.
fn typed_transport(msg: &AssistantMessage) -> Option<&serde_json::Map<String, Value>> {
    msg.extra.get("transportFailure").and_then(Value::as_object)
}

/// 원본 `isUnexpectedSocketCloseMessage`(`utils/fetch-retry.ts`).
fn is_unexpected_socket_close_message(message: &str) -> bool {
    static RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"(?i)\b(?:the\s+)?socket connection (?:was )?closed unexpectedly\b").ok());
    is_match(&RE, message)
}

/// 원본 `isLocalModelEndpoint`.
pub fn is_local_model_endpoint(model: &Model) -> bool {
    if matches!(model.provider.as_str(), "ollama" | "lm-studio" | "llama.cpp" | "omlx" | "rapid-mlx") {
        return true;
    }
    let rest = match model.base_url.split_once("://") {
        Some((_, r)) => r,
        None => return false,
    };
    let host = if let Some(rest) = rest.strip_prefix('[') {
        rest.split(']').next().unwrap_or("").to_ascii_lowercase()
    } else {
        rest.split(&['/', '?', '#', ':'][..]).next().unwrap_or("").to_ascii_lowercase()
    };
    if host == "localhost" || host == "0.0.0.0" || host == "::1" || host == "[::1]" || host.ends_with(".local") {
        return true;
    }
    if host.starts_with("127.") || host.starts_with("10.") || host.starts_with("192.168.") {
        return true;
    }
    if let Some(rest) = host.strip_prefix("172.")
        && let Some(second) = rest.split('.').next().and_then(|s| s.parse::<u32>().ok())
    {
        return (16..=31).contains(&second);
    }
    false
}

/// 원본 `assistantMessageHasVisibleOrToolContent`(빈 문자열 블록만 있으면 내용이 없다고 본다).
pub fn has_visible_or_tool_content(msg: &AssistantMessage) -> bool {
    msg.content.iter().any(|c| match c {
        AssistantContent::Text(t) => !t.text.is_empty(),
        AssistantContent::Thinking(t) => !t.thinking.is_empty() || t.thinking_signature.as_deref().is_some_and(|s| !s.is_empty()),
        AssistantContent::RedactedThinking { .. } | AssistantContent::ToolCall(_) => true,
    })
}

/// 원본 `hasBareDefaultRetryDisqualifyingFacts`: 구조화된 오류 사실이 하나라도 있으면 메시지 문구로는 열리지 않는다.
fn has_bare_default_disqualifying_facts(msg: &AssistantMessage) -> bool {
    if msg.extra.get("errorKind").is_some() || msg.error_status.is_some() {
        return true;
    }
    let Some(t) = typed_transport(msg) else { return false };
    let headers_nonempty = t.get("headers").and_then(Value::as_object).is_some_and(|h| !h.is_empty());
    let (class, _) = classify_fallback_trigger(
        t.get("status").and_then(Value::as_u64),
        &TransportFacts::from_message(msg).map(|f| f.codes()).unwrap_or_default(),
        t.get("credentialModelUnavailable").and_then(Value::as_bool) == Some(true),
        None,
    );
    class != TriggerClass::Other
        || t.get("status").is_some_and(|v| !v.is_null())
        || t.get("providerCode").is_some_and(|v| !v.is_null())
        || t.get("anthropicErrorType").is_some_and(|v| !v.is_null())
        || t.get("openaiErrorCode").is_some_and(|v| !v.is_null())
        || headers_nonempty
}

/// 원본 `isExactTypedOverloadFacts`: 구조화된 증거가 정확히 허용된 providerCode 하나뿐인가.
fn is_exact_typed_overload_facts(msg: &AssistantMessage, accepted: &[&str]) -> bool {
    if msg.extra.get("errorKind").is_some() || msg.error_status.is_some() {
        return false;
    }
    let Some(t) = typed_transport(msg) else { return false };
    let present = |k: &str| t.get(k).is_some_and(|v| !v.is_null());
    let provider = t.get("providerCode").and_then(Value::as_str).unwrap_or("");
    accepted.contains(&provider)
        && !present("status")
        && !present("anthropicErrorType")
        && (!present("openaiErrorCode") || t.get("openaiErrorCode").and_then(Value::as_str) == Some(provider))
        && t.get("headers").and_then(Value::as_object).is_none_or(|h| h.is_empty())
        && !present("requestBytes")
        && !present("firstEventElapsedMs")
        && !present("firstEventTimeoutMs")
        && !present("endpointClass")
        && !present("retryMaxAttempts")
}

/// 원본 `isAnthropicOverloadedEnvelopeError`(프로바이더 무관, 봉투만 본다).
pub fn is_anthropic_overloaded_envelope_error(msg: &AssistantMessage) -> bool {
    msg.error_message.as_deref().is_some_and(is_anthropic_overloaded_envelope)
}

/// 원본 `isBareDefaultCodexOverload`.
fn is_bare_default_codex_overload(msg: &AssistantMessage) -> bool {
    if msg.api != "openai-codex-responses" {
        return false;
    }
    let err = msg.error_message.as_deref().unwrap_or("");
    if is_match(&TERMINAL_ERROR_MESSAGE, err) || is_explicit_codex_terminal_veto(None, err) {
        return false;
    }
    (is_exact_typed_overload_facts(msg, &[SERVER_OVERLOADED_PROVIDER_CODE])
        || (is_match(&BARE_DEFAULT_CODEX_OVERLOAD_ERROR, err) && !has_bare_default_disqualifying_facts(msg)))
        && !has_visible_or_tool_content(msg)
}

/// 원본 `isBareDefaultCodexProviderFailure`.
fn is_bare_default_codex_provider_failure(msg: &AssistantMessage) -> bool {
    if msg.api != "openai-codex-responses" {
        return false;
    }
    let err = msg.error_message.as_deref().unwrap_or("");
    let provider_code = typed_transport(msg).and_then(|t| t.get("providerCode")).and_then(Value::as_str);
    if is_match(&TERMINAL_ERROR_MESSAGE, err) || is_explicit_codex_terminal_veto(provider_code, err) {
        return false;
    }
    (is_exact_typed_overload_facts(msg, BARE_DEFAULT_CODEX_PROVIDER_FAILURE_CODES)
        || (is_match(&BARE_DEFAULT_CODEX_RETRYABLE_ERROR, err) && !has_bare_default_disqualifying_facts(msg)))
        && !has_visible_or_tool_content(msg)
}

/// 원본 `isBareDefaultAnthropicOverload`.
fn is_bare_default_anthropic_overload(msg: &AssistantMessage) -> bool {
    msg.api == "anthropic-messages"
        && is_anthropic_overloaded_envelope_error(msg)
        && !has_bare_default_disqualifying_facts(msg)
        && !has_visible_or_tool_content(msg)
}

/// 원본 `isBareDefaultOpenAIResponsesOverload`: typed `openaiErrorCode`와 정확한 사실만 본다.
fn is_bare_default_openai_responses_overload(msg: &AssistantMessage) -> bool {
    msg.api == "openai-responses"
        && typed_transport(msg).and_then(|t| t.get("openaiErrorCode")).and_then(Value::as_str) == Some(SERVER_OVERLOADED_PROVIDER_CODE)
        && is_exact_typed_overload_facts(msg, &[SERVER_OVERLOADED_PROVIDER_CODE])
        && !has_visible_or_tool_content(msg)
}

/// 원본 `isTerminalCodexProviderFailure`.
fn is_terminal_codex_provider_failure(msg: &AssistantMessage) -> bool {
    if msg.api != "openai-codex-responses" {
        return false;
    }
    let err = msg.error_message.as_deref().unwrap_or("");
    let provider_code = typed_transport(msg).and_then(|t| t.get("providerCode")).and_then(Value::as_str);
    if is_explicit_codex_terminal_veto(provider_code, err) {
        return true;
    }
    (provider_code.is_some_and(|c| BARE_DEFAULT_CODEX_PROVIDER_FAILURE_CODES.contains(&c)) || is_match(&BARE_DEFAULT_CODEX_RETRYABLE_ERROR, err))
        && is_match(&TERMINAL_ERROR_MESSAGE, err)
}

/// 원본 `#isCodexCredentialModelUnavailable`.
fn is_codex_credential_model_unavailable(msg: &AssistantMessage) -> bool {
    msg.api == "openai-codex-responses"
        && msg.provider == "openai-codex"
        && typed_transport(msg).and_then(|t| t.get("credentialModelUnavailable")).and_then(Value::as_bool) == Some(true)
}

/// 원본 `#isTypedFirstEventTimeout`·`#isTypedEmptyResponse`(typed `providerCode`, 소문자 비교).
fn is_typed_first_event_timeout(msg: &AssistantMessage) -> bool {
    typed_transport(msg)
        .and_then(|t| t.get("providerCode"))
        .and_then(Value::as_str)
        .is_some_and(|c| c.eq_ignore_ascii_case(STREAM_FIRST_EVENT_TIMEOUT_PROVIDER_CODE))
}
fn is_typed_empty_response(msg: &AssistantMessage) -> bool {
    typed_transport(msg)
        .and_then(|t| t.get("providerCode"))
        .and_then(Value::as_str)
        .is_some_and(|c| c.eq_ignore_ascii_case(EMPTY_RESPONSE_PROVIDER_CODE))
}

/// 원본 `isMessageOnlyFirstEventTimeout`(감싼 canonical 문구만).
fn is_message_only_first_event_timeout(msg: &AssistantMessage) -> bool {
    if has_bare_default_disqualifying_facts(msg) {
        return false;
    }
    let err = msg.error_message.as_deref().unwrap_or("");
    err == WRAPPED_PROVIDER_FET || err == PROVIDER_FET_NO_ARTICLE
}

/// 원본 `isBareDefaultMessageOnlyFirstEventTimeout`: 구조화 사실이 없는 제공자별 감시 문구.
fn is_bare_default_message_only_first_event_timeout(msg: &AssistantMessage) -> bool {
    !has_bare_default_disqualifying_facts(msg)
        && msg.error_message.as_deref().is_some_and(|m| m == WRAPPED_PROVIDER_FET || is_match(&BARE_DEFAULT_WATCHDOG_ERROR, m))
}

/// 원본 `KIMI_CODE_FIRST_EVENT_TIMEOUT_MESSAGES`.
fn kimi_code_fet_messages(api: &str) -> &'static [&'static str] {
    match api {
        "anthropic-messages" => &[PROVIDER_FET, "Anthropic stream timed out while waiting for the first event"],
        "openai-completions" => &[PROVIDER_FET, "OpenAI completions stream timed out while waiting for the first event"],
        _ => &[],
    }
}

/// 원본 `ALIBABA_TOKEN_PLAN_FIRST_EVENT_TIMEOUT_MESSAGES`.
fn alibaba_fet_messages(api: &str) -> &'static [&'static str] {
    match api {
        "openai-responses" => &[PROVIDER_FET, "OpenAI responses stream timed out while waiting for the first event"],
        "openai-completions" => &[PROVIDER_FET, "OpenAI completions stream timed out while waiting for the first event"],
        _ => &[],
    }
}

/// 원본 `#isTerminalProviderFirstEventTimeout`(kimi-code·alibaba-token-plan 제공자 전용 종료 감시 오류).
fn is_terminal_provider_first_event_timeout(msg: &AssistantMessage) -> bool {
    if msg.stop_reason != StopReason::Error {
        return false;
    }
    let err = terminal_provider_fet_identity(msg.error_message.as_deref().unwrap_or(""));
    match msg.provider.as_str() {
        "kimi-code" => kimi_code_fet_messages(&msg.api).contains(&err),
        "alibaba-token-plan" => alibaba_fet_messages(&msg.api).contains(&err),
        _ => false,
    }
}

fn error_kind(msg: &AssistantMessage) -> Option<&str> {
    msg.extra.get("errorKind").and_then(Value::as_str)
}

/// 원본 `RetryClass`(`#classifyErrorForRetry`의 반환 구분).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// 이 메시지는 오류로 보지 않는다.
    None,
    Terminal,
    UsageLimit,
    Transient,
    Unknown,
    FirstEventTimeout,
    EmptyResponse,
    LocalSnapshot,
    LocalBufferOverflow,
    Overflow,
    LocalUnavailable,
}

impl Class {
    /// 원본 `isRetryableError`가 비관리 갈래에서 재시도를 허용하는 분류.
    fn admitted(self) -> bool {
        matches!(
            self,
            Class::UsageLimit | Class::Transient | Class::Unknown | Class::FirstEventTimeout | Class::EmptyResponse | Class::LocalSnapshot | Class::LocalBufferOverflow
        )
    }
}

/// 원본 `#classifyErrorForRetry`(비관리 갈래): 메시지의 오류 분류.
/// `can_rotate_codex`는 codex 자격 회전 가능 여부(이 실행기에는 없으므로 늘 false).
pub fn classify_error_for_retry(msg: &AssistantMessage, model: &Model, context_window: u64, can_rotate_codex: bool) -> Class {
    let err = msg.error_message.as_deref().unwrap_or("");
    if err.starts_with("Managed fallback retried the escaped non-ASCII") {
        return Class::Terminal;
    }
    if msg.stop_reason != StopReason::Error {
        return Class::None;
    }
    if error_kind(msg) == Some("provider_safety_stop") {
        return Class::Terminal;
    }
    if msg.error_code.as_deref() == Some(REPETITION_GUARD_ERROR_CODE) {
        return Class::Terminal;
    }
    if msg.error_code.as_deref() == Some(crate::thinking_loop::GEMINI_HEADER_RUNAWAY_ERROR_CODE) {
        return Class::Terminal;
    }
    if msg.error_code.as_deref() == Some(PROVIDER_PROTOCOL_MISMATCH_ERROR_CODE) {
        return Class::Terminal;
    }
    if error_kind(msg) == Some("local_snapshot_failure") {
        return Class::LocalSnapshot;
    }
    if error_kind(msg) == Some("local_buffer_overflow") {
        return Class::LocalBufferOverflow;
    }
    if is_typed_first_event_timeout(msg) {
        return Class::FirstEventTimeout;
    }
    if error_kind(msg) == Some("local_empty_response") {
        return Class::EmptyResponse;
    }
    if is_typed_empty_response(msg) {
        return Class::EmptyResponse;
    }
    if is_codex_credential_model_unavailable(msg) {
        return if can_rotate_codex { Class::Unknown } else { Class::Terminal };
    }
    if err.is_empty() {
        return Class::None;
    }
    if err.starts_with("Managed fallback attempt could not produce a serializable event snapshot") {
        return Class::LocalSnapshot;
    }
    if err.starts_with("Managed fallback attempt exceeded the provisional event buffer limit") {
        return Class::LocalBufferOverflow;
    }
    if is_match(&LEGACY_PROVIDER_SAFETY_STOP, err) {
        return Class::Terminal;
    }
    if crate::overflow::classify_context_overflow(msg, TransportFacts::from_message(msg).as_ref(), Some(context_window)) {
        return Class::Overflow;
    }
    if is_local_model_endpoint(model) && is_match(&LOCAL_PROVIDER_AVAILABILITY_ERROR_MESSAGE, err) {
        return Class::LocalUnavailable;
    }
    // 원본: 봉투 오류는 `message_start` 앞 형태만 transient.
    if is_match(&ANTHROPIC_ENVELOPE_ERROR, err) {
        return if is_match(&ENVELOPE_BEFORE_MESSAGE_START, err) { Class::Transient } else { Class::Terminal };
    }
    let explicit_status = EXPLICIT_HTTP_STATUS_ERROR.as_ref().and_then(|r| r.captures(err)).and_then(|c| c.get(1)).and_then(|m| m.as_str().parse::<u16>().ok());
    let terminal_status = explicit_status.or(msg.error_status);
    let terminal_http_4xx = terminal_status.is_some_and(|s| (400..=499).contains(&s) && !matches!(s, 408 | 425 | 429));
    if is_match(&TERMINAL_ERROR_MESSAGE, err) {
        return Class::Terminal;
    }
    if is_match(&USAGE_LIMIT_PATTERN, err) {
        return Class::UsageLimit;
    }
    if terminal_http_4xx && (explicit_status.is_some() || !is_match(&RATE_LIMIT_PROSE, err)) {
        return Class::Terminal;
    }
    if is_terminal_provider_first_event_timeout(msg) {
        return Class::Terminal;
    }
    if is_message_only_first_event_timeout(msg) {
        return Class::FirstEventTimeout;
    }
    // 원본 `#shouldFailClosedOnFirstEventTimeout`: 세션 모델이나 오류 메시지의 api가 ollama-chat일 때만 유한 재시도.
    if is_match(&FIRST_EVENT_TIMEOUT_ERROR_PATTERN, err) && (model.api == Api::OllamaChat || msg.api == "ollama-chat") {
        return Class::FirstEventTimeout;
    }
    if is_transient_error(err) {
        return Class::Transient;
    }
    Class::Unknown
}

/// 원본 `/anthropic stream envelope error:/i`와 `before message_start` 판정.
static ANTHROPIC_ENVELOPE_ERROR: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)anthropic stream envelope error:").ok());
static ENVELOPE_BEFORE_MESSAGE_START: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)before message_start").ok());

/// 원본 `#isTransientErrorMessage`(봉투 오류의 전치부 또는 전송 문구).
fn is_transient_error(err: &str) -> bool {
    (is_match(&ANTHROPIC_ENVELOPE_ERROR, err) && is_match(&ENVELOPE_BEFORE_MESSAGE_START, err))
        || is_unexpected_socket_close_message(err)
        || is_match(&TRANSIENT_TRANSPORT_ERROR_MESSAGE, err)
}

/// 원본 `#isRetryableError`(비관리 갈래): 재시도 판정에 들어갈 후보인가.
/// `retry_enabled`는 `retry.enabled`(기본 true), `can_rotate_codex`는 이 실행기에 없는 codex 자격 회전(늘 false).
pub fn is_retryable_error(msg: &AssistantMessage, model: &Model, context_window: u64, retry_enabled: bool, can_rotate_codex: bool) -> bool {
    if is_terminal_codex_provider_failure(msg) {
        return false;
    }
    if is_terminal_provider_first_event_timeout(msg) {
        return false;
    }
    let err = msg.error_message.as_deref().unwrap_or("");
    if err.starts_with("Model fallback chain exhausted;") || err.starts_with("Managed fallback retried the escaped non-ASCII") {
        return false;
    }
    if msg.stop_reason == StopReason::Error && error_kind(msg) == Some("provider_safety_stop") && msg.extra.contains_key("transportFailure") {
        return false;
    }
    if crate::overflow::classify_context_overflow(msg, TransportFacts::from_message(msg).as_ref(), Some(context_window)) {
        return false;
    }
    if (is_bare_default_codex_overload(msg) || is_bare_default_codex_provider_failure(msg)) && retry_enabled {
        return true;
    }
    if is_codex_credential_model_unavailable(msg) && !can_rotate_codex {
        return false;
    }
    classify_error_for_retry(msg, model, context_window, can_rotate_codex).admitted()
}

// ── 설정·트리거·판정 ─────────────────────────────────────────────────────────

/// 원본 `retry` 그룹 가운데 세션 재시도가 쓰는 값. 스키마 기본값: enabled=true, maxRetries=3,
/// baseDelayMs=2000, maxDelayMs=300000.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetrySettings {
    pub enabled: bool,
    pub max_retries: u32,
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
}

impl RetrySettings {
    /// `get("retry.<키>")` 형태의 조회로 읽는다. 명시가 없으면 스키마 기본값.
    pub fn from_lookup(mut get: impl FnMut(&str) -> Option<Value>) -> Self {
        let num = |get: &mut dyn FnMut(&str) -> Option<Value>, k: &str| get(k).and_then(|v| v.as_f64()).filter(|v| v.is_finite() && *v >= 0.0).map(|v| v as u64);
        Self {
            enabled: get("retry.enabled").and_then(|v| v.as_bool()).unwrap_or(true),
            max_retries: num(&mut get, "retry.maxRetries").map_or(3, |v| v as u32),
            base_delay_ms: num(&mut get, "retry.baseDelayMs").unwrap_or(2_000),
            max_delay_ms: num(&mut get, "retry.maxDelayMs").unwrap_or(300_000),
        }
    }
}

/// 원본 `legacyRetryConfigured`: `retry` 그룹의 네 키 가운데 하나라도 명시됐다.
/// 호출자가 `settings.has` 계열로 넘긴다.
pub fn legacy_retry_configured(has: impl FnMut(&str) -> bool) -> bool {
    let mut has = has;
    has("retry.enabled") || has("retry.maxRetries") || has("retry.baseDelayMs") || has("retry.maxDelayMs")
}

/// 원본 `FallbackTriggerClass`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerClass {
    RateLimit,
    Quota,
    Auth,
    Credential,
    Server,
    Unknown,
    Other,
    None,
}

fn is_quota_code(c: &str) -> bool {
    matches!(c, "insufficient_quota" | "quota_exceeded" | "quota_exhausted" | "usage_limit_reached" | "usage_not_included" | "out_of_credits")
}
fn is_credential_auth_code(c: &str) -> bool {
    matches!(c, "authentication_error" | "invalid_api_key" | "invalid_token" | "token_expired" | "unauthorized")
}
fn is_auth_code(c: &str) -> bool {
    is_credential_auth_code(c) || c == "forbidden"
}
fn is_rate_limit_code(c: &str) -> bool {
    matches!(c, "rate_limit" | "rate_limit_error" | "rate_limit_exceeded" | "too_many_requests" | "429")
}

/// 원본 `isConcurrencyLimitCode`: 계정의 동시 실행 요청 수 한도에 걸린 429 코드.
pub fn is_concurrency_limit_code(c: &str) -> bool {
    matches!(
        c.to_ascii_lowercase().as_str(),
        "session_limit_reached"
            | "concurrency_limit_exceeded"
            | "concurrent_request_limit_exceeded"
            | "too_many_concurrent_requests"
    )
}

/// 메시지의 전송 사실이 동시성 포화 429(`trigger.class == "rate_limit" && trigger.concurrencyLimited`)인가.
pub fn is_concurrency_limited_message(msg: &AssistantMessage) -> bool {
    let Some(facts) = TransportFacts::from_message(msg) else {
        return false;
    };
    let codes = facts.codes();
    let (class, _) = classify_fallback_trigger(
        facts.status.or(msg.error_status.map(u64::from)),
        &codes,
        facts.credential_model_unavailable,
        None,
    );
    class == TriggerClass::RateLimit && codes.iter().any(|c| is_concurrency_limit_code(c))
}

/// 원본 `CONCURRENCY_WAIT_MAX_POLL_MS`: 병렬 요청 슬롯 대기 중 한 번의 최대 정지 시간(15초).
pub const CONCURRENCY_WAIT_MAX_POLL_MS: u64 = 15_000;
/// 원본 `CONCURRENCY_POLL_MIN_INTERVAL_MS`: `Retry-After: 0`일 때도 1초 미만 폭주를 막는 최소 간격.
pub const CONCURRENCY_POLL_MIN_INTERVAL_MS: u64 = 1_000;

/// 동시성 포화 429 대기 판정(원본 `#nextConcurrencyWaitMs`, `f6fc03be91`..`9839141c3a`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConcurrencyWaitDecision {
    /// 같은 항목에서 `ms`만큼 기다린 뒤 다시 보낸다.
    Wait(u64),
    /// `Retry-After`가 남은 대기 예산을 넘어섰다: 같은 항목 재시도·자격 회전 대신 다음 후보로 넘긴다.
    ForceAdvance,
    /// `fallback.concurrencyWaitMs` 예산이 0이거나 모두 소진됐다: 일반 속도 제한 경로로 간다.
    Exhausted,
}

/// 요청 단위 동시성 포화 429 대기 추적기(`fallback.concurrencyWaitMs`, 항목별 `Retry-After` 마감).
#[derive(Debug, Clone, Default)]
pub struct ConcurrencyWaitTracker {
    started_at_ms: Option<u64>,
    retry_after_deadlines: std::collections::HashMap<String, u64>,
}

impl ConcurrencyWaitTracker {
    pub fn reset(&mut self) {
        self.started_at_ms = None;
        self.retry_after_deadlines.clear();
    }

    /// `9839141c3a`: 이 선택자에 아직 지나지 않은 `Retry-After` 마감이 있으면 같은 선택자의 자격 회전도 막는다.
    pub fn is_before_retry_after_deadline(&self, selector: &str, now_ms: u64) -> bool {
        self.retry_after_deadlines.get(selector).is_some_and(|&deadline| now_ms < deadline)
    }

    /// 원본 `#nextConcurrencyWaitMs`: `rand`는 `[0.0, 1.0)` 지터 난수.
    pub fn next_wait_with_rand(
        &mut self,
        selector: &str,
        budget_ms: u64,
        retry_after_ms: Option<u64>,
        rand: f64,
        now_ms: u64,
    ) -> ConcurrencyWaitDecision {
        if budget_ms == 0 {
            return ConcurrencyWaitDecision::Exhausted;
        }
        let started = *self.started_at_ms.get_or_insert(now_ms);
        let deadline = started.saturating_add(budget_ms);
        let remaining_ms = deadline.saturating_sub(now_ms);
        if remaining_ms == 0 {
            return ConcurrencyWaitDecision::Exhausted;
        }
        if let Some(ra) = retry_after_ms
            && ra > remaining_ms
        {
            self.retry_after_deadlines.insert(selector.to_string(), now_ms.saturating_add(ra));
            return ConcurrencyWaitDecision::ForceAdvance;
        }
        let r = rand.clamp(0.0, 1.0);
        let delay_ms = match retry_after_ms {
            Some(ra) => {
                let jitter_ms = if ra > 0 { (r * 1000.0).round() as u64 } else { 0 };
                CONCURRENCY_POLL_MIN_INTERVAL_MS.max(ra.saturating_add(jitter_ms))
            }
            None => {
                let span = CONCURRENCY_WAIT_MAX_POLL_MS.saturating_sub(CONCURRENCY_POLL_MIN_INTERVAL_MS);
                CONCURRENCY_POLL_MIN_INTERVAL_MS.saturating_add((span as f64 * r).round() as u64)
            }
        };
        let capped = remaining_ms.min(delay_ms);
        if capped < CONCURRENCY_POLL_MIN_INTERVAL_MS {
            if let Some(ra) = retry_after_ms
                && ra > 0
            {
                self.retry_after_deadlines.insert(selector.to_string(), now_ms.saturating_add(ra));
            }
            return ConcurrencyWaitDecision::Exhausted;
        }
        ConcurrencyWaitDecision::Wait(capped)
    }

    pub fn next_wait(
        &mut self,
        selector: &str,
        budget_ms: u64,
        retry_after_ms: Option<u64>,
        now_ms: u64,
    ) -> ConcurrencyWaitDecision {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let rand = (nanos % 1_000_000) as f64 / 1_000_000.0;
        self.next_wait_with_rand(selector, budget_ms, retry_after_ms, rand, now_ms)
    }
}

/// 원본 `classifyFallbackTrigger`: 구조화된 코드 → 상태 순으로 트리거를 분류한다.
fn classify_fallback_trigger(status: Option<u64>, codes: &[String], credential_model_unavailable: bool, retry_after_ms: Option<u64>) -> (TriggerClass, Option<u64>) {
    let code = codes.first().map(|c| c.to_lowercase());
    if credential_model_unavailable {
        return (TriggerClass::Credential, retry_after_ms);
    }
    if code.as_deref() == Some(STREAM_FIRST_EVENT_TIMEOUT_PROVIDER_CODE) || code.as_deref() == Some(EMPTY_RESPONSE_PROVIDER_CODE) {
        return (TriggerClass::Server, None);
    }
    if status.is_none() && code.as_deref() == Some(SERVER_OVERLOADED_PROVIDER_CODE) {
        return (TriggerClass::Server, None);
    }
    if code.as_deref().is_some_and(is_quota_code) {
        return (TriggerClass::Quota, retry_after_ms);
    }
    if status == Some(401) || status == Some(403) || code.as_deref().is_some_and(is_auth_code) {
        // 원본 트리거 클래스는 "auth"(자격 회전 판정은 managed 경로에서만 쓴다).
        return (TriggerClass::Auth, retry_after_ms);
    }
    if status == Some(429) || code.as_deref().is_some_and(is_rate_limit_code) {
        return (TriggerClass::RateLimit, retry_after_ms);
    }
    if status.is_some_and(|s| (500..=599).contains(&s)) {
        return (TriggerClass::Server, retry_after_ms);
    }
    (TriggerClass::Other, None)
}

/// 원본 `extractRetryHint`의 본문 문구 부분(`quotaResetDelay` → `Resets in/after` → `Please retry in` → `retryDelay` → `try again in`).
fn extract_retry_hint_body(body: &str, _now_ms: u64) -> Option<u64> {
    crate::bedrock::extract_retry_hint(None, Some(body)).map(|ms| ms.floor().max(0.0) as u64)
}

/// 원본 `parseRetryAfterSeconds`/`parseRetryAfterMilliseconds`의 숫자 부분.
fn parse_after_seconds(v: &str, now_ms: u64) -> Option<u64> {
    if let Ok(secs) = v.trim().parse::<f64>()
        && secs.is_finite()
        && secs >= 0.0
    {
        return Some((secs * 1000.0).round() as u64);
    }
    crate::retry::parse_http_date_ms(v.trim()).map(|ms| (ms - now_ms as i64).max(0) as u64)
}

/// `retainedHeaderRecord`가 남긴 헤더에서 대기(ms). 원본 `classifyFallbackTrigger`의
/// `parseRetryAfterMilliseconds(retry-after-ms) ?? parseRetryAfterSeconds(retry-after)`.
fn hint_from_headers(headers: Option<&serde_json::Map<String, Value>>, now_ms: u64) -> Option<u64> {
    let headers = headers?;
    if let Some(v) = headers.get("retry-after-ms").and_then(Value::as_str).and_then(|v| v.trim().parse::<f64>().ok())
        && v.is_finite()
        && v >= 0.0
    {
        return Some(v.round() as u64);
    }
    if let Some(v) = headers.get("retry-after").and_then(Value::as_str) {
        return parse_after_seconds(v, now_ms);
    }
    None
}

/// 원본 `#parseRetryAfterMsFromError`: 메시지 안의 명시 힌트를 순서대로 본다
/// (`retry-after-ms` → `retry-after` → 본문 문구 → `x-ratelimit-reset-ms` → `x-ratelimit-reset`).
pub fn parse_retry_after_hint_from_message(err: &str, now_ms: u64) -> Option<u64> {
    static MS: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)retry-after-ms\s*[:=]\s*(\d+)").ok());
    if let Some(v) = MS.as_ref().and_then(|r| r.captures(err)).and_then(|c| c.get(1)).and_then(|m| m.as_str().parse::<f64>().ok())
        && v.is_finite()
    {
        return Some(v.max(0.0) as u64);
    }
    static SEC: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)retry-after\s*[:=]\s*([^\s,;]+)").ok());
    if let Some(v) = SEC.as_ref().and_then(|r| r.captures(err)).and_then(|c| c.get(1)).map(|m| m.as_str()) {
        if let Ok(secs) = v.parse::<f64>()
            && !secs.is_nan() {
                return Some((secs * 1000.0).max(0.0) as u64);
            }
        if let Some(ms) = crate::retry::parse_http_date_ms(v) {
            return Some((ms - now_ms as i64).max(0) as u64);
        }
    }
    if let Some(hint) = extract_retry_hint_body(err, now_ms) {
        return Some(hint);
    }
    static RESET_MS: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)x-ratelimit-reset-ms\s*[:=]\s*(\d+)").ok());
    if let Some(v) = RESET_MS.as_ref().and_then(|r| r.captures(err)).and_then(|c| c.get(1)).and_then(|m| m.as_str().parse::<f64>().ok())
        && v.is_finite()
    {
        if v > 1_000_000_000_000.0 {
            return Some((v - now_ms as f64).max(0.0) as u64);
        }
        return Some(v.max(0.0) as u64);
    }
    static RESET: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)x-ratelimit-reset\s*[:=]\s*(\d+)").ok());
    if let Some(v) = RESET.as_ref().and_then(|r| r.captures(err)).and_then(|c| c.get(1)).and_then(|m| m.as_str().parse::<f64>().ok())
        && v.is_finite()
    {
        if v > 1_000_000_000.0 {
            return Some((v * 1000.0 - now_ms as f64).max(0.0) as u64);
        }
        return Some((v * 1000.0).max(0.0) as u64);
    }
    None
}

/// 원본 `#handleRetryableError`의 `trigger.retryAfterMs ?? #parseRetryAfterMsFromError(...)`.
pub fn parse_retry_after_ms(msg: &AssistantMessage, trigger_hint_ms: Option<u64>, now_ms: u64) -> Option<u64> {
    trigger_hint_ms.or_else(|| parse_retry_after_hint_from_message(msg.error_message.as_deref().unwrap_or(""), now_ms))
}

/// 원본 `cappedExponentialWithFullJitter`: `floor(min(base*2^(k-1), max) * rand[0,1))`.
/// `max`가 0이면 상한을 씌우지 않는다. `rand`는 [0,1).
pub fn capped_exponential_full_jitter(base: u64, max: u64, attempt: u32, rand: f64) -> u64 {
    let exp = (base as f64) * 2f64.powi(attempt.saturating_sub(1) as i32);
    let capped = if max > 0 { exp.min(max as f64) } else { exp };
    (capped * rand.clamp(0.0, 1.0)).floor().max(0.0) as u64
}

/// 원본 `compactionRetryDelay`와 같은 힌트 우선 규칙: 힌트가 있으면 max(exp, hint)까지 `maxDelayMs`로 묶고, 없으면 지수.
/// 세션 재시도는 원본이 `min(retryAfterMs, maxDelayMs)`다.
pub fn retry_delay_ms(base: u64, max: u64, attempt: u32, hint_ms: Option<u64>, rand: f64) -> u64 {
    match hint_ms {
        Some(hint) => hint.min(max),
        None => capped_exponential_full_jitter(base, max, attempt, rand),
    }
}

// ── 실행 평가(원본 `#handleRetryableError`의 비관리 갈래) ─────────────────────

/// `evaluate`에 넣는 입력.
#[derive(Debug, Clone)]
pub struct Eval {
    pub settings: RetrySettings,
    /// 원본 `legacyRetryConfigured`(네 `retry.*` 키 가운데 명시된 것이 있다).
    pub legacy_configured: bool,
    /// 원본 `#hasCleanRetryReplaySafety`: 이 프롬프트가 보이는 활동(텍스트·사고·도구 실행)을 하지 않았다.
    pub run_clean: bool,
    /// 원본 `scopeWasClean`(확장 미실행). 이 실행기에는 확장이 없어 항상 true다.
    pub scope_clean: bool,
    /// 원본 `#retryAttempt`: 지금까지 시작한 세션 재시도 수.
    pub attempt: u32,
    /// 원본 `retryCancelled()`: 세션 취소·종료·dispose.
    pub cancelled: bool,
    /// 원본 `#providerRetryMaxAttempts`의 누적 최솟값(`transportFailure.retryMaxAttempts`).
    pub provider_retry_max_attempts: Option<u64>,
    /// 원본 `#firstEventTimeoutRetryStartedAt`(첫 이벤트 타임아웃 재시도 체인의 시작 시각).
    pub first_event_started_ms: Option<u64>,
    /// 원본 `Date.now()`에 해당하는 지금 시각.
    pub now_ms: u64,
    /// 원본 `#model?.contextWindow`(오버플로 판정용).
    pub context_window: u64,
}

/// `evaluate`의 판정.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// 재시도하지 않는다(터미널·게이트 실패·한도 소진·취소).
    NoRetry,
    /// 재시도한다. `attempt`는 사용된 시도 수(`#retryAttempt + 1`), `max_attempts`는 이벤트에 실리는 표시 한도.
    Retry { attempt: u32, max_attempts: u64, retry_after_ms: Option<u64>, unbounded: bool },
    /// 한도 소진으로 표면한다. `rewritten`이 있으면 원본처럼 `errorMessage`를 그 문구로 고친다(첫 이벤트 타임아웃만).
    Exhausted { rewritten: Option<String> },
}

/// 판정과 함께 호출자가 갱신해야 하는 상태.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub outcome: Outcome,
    /// 원본 `#providerRetryMaxAttempts` 갱신값(보고된 상한의 누적 최솟값).
    pub provider_retry_max_attempts: Option<u64>,
    /// 원본 `#firstEventTimeoutRetryStartedAt`을 지금 시각으로 켜라.
    pub start_first_event_timer: bool,
    /// 원본 `credentialRotated`: 다른 저장 자격 행으로 옮겼다. 재시도는 기다리지 않고(`delayMs` 0) 새 키로 보낸다.
    pub credential_rotated: bool,
    /// 원본 `#stampQuotaRetryableAt`: 같은 종류의 행이 모두 막혔다. 오류 글 끝에 `retryable at <ISO>`를 붙일 시각(ms).
    pub quota_retryable_at_ms: Option<u64>,
}

/// 원본 `#markFailedCredential`의 결과(`rotated`·`alternate`·`exhausted`·`unchanged`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialMark {
    Rotated,
    Alternate,
    /// 남은 행이 없다. 값은 그 종류 행이 가장 먼저 풀리는 시각(원본 `getEarliestUnblockAt`).
    Exhausted(Option<u64>),
    Unchanged,
}

/// 원본 `attachRetryableAtHint`: 오류 글 끝에 `; retryable at <ISO>`를 붙인다(이미 있으면 그대로).
pub fn attach_retryable_at_hint(error_message: Option<&str>, retryable_at_ms: u64) -> String {
    let current = error_message.map(str::trim).unwrap_or("");
    let hint = format!("retryable at {}", crate::aws_eventstream::iso_timestamp(retryable_at_ms as i64));
    if current.contains("retryable at ") {
        current.to_string()
    } else if current.is_empty() {
        hint
    } else {
        format!("{current}; {hint}")
    }
}

/// 원본 `#handleRetryableError`(managedFallback=false)의 판정. `rotate`는 원본 `#markFailedCredential`이다:
/// 내용 없는 사용 한도·속도 제한 실패에서 (트리거, 응답 헤더의 재시도 힌트 ms)로 한 번 불린다.
pub fn evaluate(msg: &AssistantMessage, model: &Model, ctx: &Eval, rotate: &mut dyn FnMut(TriggerClass, Option<u64>) -> CredentialMark) -> Decision {
    let no = |provider_max| Decision { outcome: Outcome::NoRetry, provider_retry_max_attempts: provider_max, start_first_event_timer: false, credential_rotated: false, quota_retryable_at_ms: None };
    if is_terminal_codex_provider_failure(msg) {
        return no(ctx.provider_retry_max_attempts);
    }
    if ctx.cancelled {
        return no(ctx.provider_retry_max_attempts);
    }
    if typed_transport(msg).is_some_and(|t| {
        t.get("status").is_none()
            && t.get("providerCode").and_then(Value::as_str) == Some(SERVER_OVERLOADED_PROVIDER_CODE)
            && (t.get("openaiErrorCode").is_none() || t.get("openaiErrorCode").and_then(Value::as_str) == Some(SERVER_OVERLOADED_PROVIDER_CODE))
    }) && !ctx.run_clean
    {
        return no(ctx.provider_retry_max_attempts);
    }
    let classification = classify_error_for_retry(msg, model, ctx.context_window, false);
    if matches!(classification, Class::LocalSnapshot | Class::LocalBufferOverflow) {
        return no(ctx.provider_retry_max_attempts);
    }
    // 원본: typed provider safety stop은 관리형에서도 항상 종결(실제 응답을 커밋한다).
    if msg.stop_reason == StopReason::Error && error_kind(msg) == Some("provider_safety_stop") {
        return no(ctx.provider_retry_max_attempts);
    }
    if is_codex_credential_model_unavailable(msg) {
        return no(ctx.provider_retry_max_attempts);
    }
    if !ctx.settings.enabled {
        return no(ctx.provider_retry_max_attempts);
    }
    // 원본 `#providerRetryMaxAttempts`: 보고된 상한의 누적 최솟값(typed 사실에만 온다).
    let reported = typed_transport(msg).and_then(|t| t.get("retryMaxAttempts")).and_then(Value::as_u64);
    let provider_max = match (ctx.provider_retry_max_attempts, reported) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let first_event_timeout = classification == Class::FirstEventTimeout;
    let empty_response = classification == Class::EmptyResponse;
    let can_replay_provider_overload = is_bare_default_codex_overload(msg) || is_bare_default_anthropic_overload(msg) || is_bare_default_openai_responses_overload(msg);
    let can_replay_bare_default_codex_failure = is_bare_default_codex_provider_failure(msg);
    let can_replay_codex_provider_overload = is_bare_default_codex_overload(msg);
    let bound_bare_default_codex_failure = can_replay_bare_default_codex_failure && !ctx.legacy_configured;
    let message_only_watchdog_timeout = is_bare_default_message_only_first_event_timeout(msg);
    let start_timer = first_event_timeout && ctx.attempt == 0;
    if empty_response && (has_visible_or_tool_content(msg) || !ctx.scope_clean) {
        return no(provider_max);
    }
    let requires_scoped_first_event_timeout = !ctx.legacy_configured;
    if (first_event_timeout || message_only_watchdog_timeout)
        && (has_visible_or_tool_content(msg)
            || (ctx.attempt > 0 && !ctx.run_clean)
            || (requires_scoped_first_event_timeout && ((!is_typed_first_event_timeout(msg) && !message_only_watchdog_timeout) || !ctx.scope_clean)))
    {
        return no(provider_max);
    }
    // 원본 `#fallbackTriggerFor`(비관리 갈래): codex·anthropic·openai 과부하 메시지는 server로 열고,
    // 그 외에는 typed transport → `errorStatus`만 → 분류 순이다.
    if classification == Class::Overflow {
        return no(provider_max);
    }
    let mut trigger_hint = None;
    let trigger: TriggerClass = if can_replay_codex_provider_overload || can_replay_bare_default_codex_failure {
        TriggerClass::Server
    } else {
        let facts = TransportFacts::from_message(msg);
        // 원본 `classifyFallbackTrigger(transportFailure ?? { status: errorStatus })`: typed 사실이 없으면 `errorStatus`만 먹인다.
        let (class, hint_ms) = classify_fallback_trigger(
            facts.as_ref().and_then(|f| f.status).or(msg.error_status.map(u64::from)),
            &facts.as_ref().map(|f| f.codes()).unwrap_or_default(),
            facts.as_ref().is_some_and(|f| f.credential_model_unavailable),
            facts.as_ref().and_then(|f| hint_from_headers(f.headers.as_ref(), ctx.now_ms)),
        );
        if class != TriggerClass::Other {
            trigger_hint = hint_ms;
            class
        } else if facts.as_ref().is_some_and(|f| f.http2_rst_code.is_some() || f.native_error_code.is_some()) {
            return no(provider_max);
        } else if typed_transport(msg).is_some() {
            TriggerClass::Unknown
        } else {
            match classification {
                Class::UsageLimit => TriggerClass::Quota,
                Class::Transient | Class::FirstEventTimeout | Class::EmptyResponse => TriggerClass::Server,
                Class::Unknown => TriggerClass::Unknown,
                _ => return no(provider_max),
            }
        }
    };
    if trigger == TriggerClass::None {
        return no(provider_max);
    }
    let can_replay_empty_response = empty_response && (ctx.attempt == 0 || ctx.run_clean);
    let attempts_used = ctx.attempt + 1;
    let provider_retry_ceiling_reached = provider_max.is_some_and(|ceiling| (attempts_used as u64) >= ceiling);
    // 원본: 내용 없는 사용 한도·속도 제한 실패는 관측 상태가 없어 다시 보내도 안전하다. 실패한 행을 막고 다른 행으로 옮긴다.
    let mut credential_rotated = false;
    let mut quota_retryable_at_ms = None;
    if !has_visible_or_tool_content(msg) && matches!(trigger, TriggerClass::Quota | TriggerClass::RateLimit) {
        match rotate(trigger, trigger_hint) {
            CredentialMark::Rotated => credential_rotated = true,
            CredentialMark::Exhausted(at) => quota_retryable_at_ms = at,
            CredentialMark::Alternate | CredentialMark::Unchanged => {}
        }
    }
    let no = |provider_max| Decision { quota_retryable_at_ms, ..no(provider_max) };
    if has_visible_or_tool_content(msg) {
        return no(provider_max);
    }
    // 원본 `canReplayRotatedCredential`: 자격을 옮겼거나 제공자 한도에 닿았으면 이 게이트를 건너뛴다.
    let can_replay_unexpected_socket_close = classification == Class::Transient
        && msg.error_message.as_deref().is_some_and(is_unexpected_socket_close_message)
        && !has_bare_default_disqualifying_facts(msg)
        && ctx.run_clean;
    if !ctx.legacy_configured
        && !credential_rotated
        && !provider_retry_ceiling_reached
        && !can_replay_empty_response
        && ((!can_replay_provider_overload
            && !can_replay_bare_default_codex_failure
            && !can_replay_unexpected_socket_close
            && !is_typed_first_event_timeout(msg)
            && !message_only_watchdog_timeout
            && (has_bare_default_disqualifying_facts(msg)
                || !matches!(classification, Class::Transient | Class::FirstEventTimeout)
                || !msg.error_message.as_deref().is_some_and(|m| is_match(&BARE_DEFAULT_WATCHDOG_ERROR, m))))
            || (!first_event_timeout && !message_only_watchdog_timeout && !can_replay_unexpected_socket_close && !ctx.run_clean))
    {
        return no(provider_max);
    }
    let legacy_unbounded = classification == Class::Transient
        && !can_replay_provider_overload
        && !bound_bare_default_codex_failure
        && !can_replay_unexpected_socket_close
        && !msg.error_message.as_deref().is_some_and(|m| is_match(&IDLE_STREAM_STALL, m));
    let outcome = if credential_rotated && !provider_retry_ceiling_reached {
        // 원본: 새 자격은 그 자체로 재시도 차원이다. 재시도 예산이 다 찼어도 다시 보낸다.
        let max_attempts = if first_event_timeout || provider_max.is_some() {
            u64::from(ctx.settings.max_retries + 1).min(provider_max.unwrap_or(u64::MAX))
        } else {
            u64::from(ctx.settings.max_retries)
        };
        Outcome::Retry { attempt: attempts_used, max_attempts, retry_after_ms: Some(0), unbounded: legacy_unbounded }
    } else if provider_retry_ceiling_reached {
        Outcome::Exhausted {
            rewritten: {
                let prefix = if first_event_timeout { "First-event stream timeout exhausted" } else { "First-event/grace retry ceiling exhausted" };
                Some(format!("{prefix} after {attempts_used} attempts; waited {}ms total: {}", ctx.now_ms.saturating_sub(ctx.first_event_started_ms.unwrap_or(ctx.now_ms)), msg.error_message.as_deref().unwrap_or("")))
            },
        }
    } else if legacy_unbounded || attempts_used <= ctx.settings.max_retries {
        let max_attempts = if first_event_timeout || provider_max.is_some() {
            u64::from(ctx.settings.max_retries + 1).min(provider_max.unwrap_or(u64::MAX))
        } else {
            u64::from(ctx.settings.max_retries)
        };
        Outcome::Retry { attempt: attempts_used, max_attempts, retry_after_ms: parse_retry_after_ms(msg, trigger_hint, ctx.now_ms), unbounded: legacy_unbounded }
    } else {
        Outcome::Exhausted {
            rewritten: (first_event_timeout || provider_max.is_some()).then(|| {
                let prefix = if first_event_timeout { "First-event stream timeout exhausted" } else { "First-event/grace retry ceiling exhausted" };
                format!("{prefix} after {attempts_used} attempts; waited {}ms total: {}", ctx.now_ms.saturating_sub(ctx.first_event_started_ms.unwrap_or(ctx.now_ms)), msg.error_message.as_deref().unwrap_or(""))
            }),
        }
    };
    Decision { outcome, provider_retry_max_attempts: provider_max, start_first_event_timer: start_timer, credential_rotated, quota_retryable_at_ms }
}


// ── 백오프 대기 상태(원본 `#retryAbortController`·`#retryNowRequested`) ───────

/// 재시도 백오프 대기의 공유 상태. 실행기(대기)와 호스트·TUI(`retry.now`·`retry.abort`)가 나눠 쓴다.
#[derive(Debug, Default)]
pub struct RetryGate {
    state: std::sync::Mutex<GateState>,
    notify: tokio::sync::Notify,
}

#[derive(Debug, Default)]
struct GateState {
    /// 지금 백오프 대기 중인가(`retry.now`가 응답할 대상이 있는가).
    pending: bool,
    deadline_ms: u64,
    /// `retryNow()`: 백오프를 건너뛰고 바로 재시도.
    now: bool,
    /// `abortRetry()`: 대기와 재시도를 모두 취소.
    abort: bool,
}

/// `RetryGate::wait`의 끝.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitEnd {
    /// 정해진 시간이 지났거나 `retry.now`로 건너뛰었다.
    Due,
    /// `retry.abort`로 취소됐다.
    Aborted,
    /// 세션 취소(Cancel).
    Cancelled,
}

impl RetryGate {
    /// 대기 중 표시를 켠다. `deadline_ms`는 표시용(끝나는 시각).
    pub fn begin_wait(&self, deadline_ms: u64) {
        let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        g.pending = true;
        g.deadline_ms = deadline_ms;
        g.now = false;
        g.abort = false;
    }

    /// 대기 표시를 끄고 지금까지 모은 신호를 돌려준다.
    pub fn end_wait(&self) -> (bool, bool) {
        let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        g.pending = false;
        (std::mem::take(&mut g.now), std::mem::take(&mut g.abort))
    }

    /// `retryNow()`에 해당한다. 대기 중이면 건너뛰기 신호를 싣고 true.
    pub fn retry_now(&self) -> bool {
        let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !g.pending {
            return false;
        }
        g.now = true;
        drop(g);
        self.notify.notify_one();
        true
    }

    /// `abortRetry()`에 해당한다. 대기 중이면 취소 신호를 싣고 true.
    pub fn abort_retry(&self) -> bool {
        let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !g.pending {
            return false;
        }
        g.abort = true;
        drop(g);
        self.notify.notify_one();
        true
    }

    /// 지금 백오프 대기 중인가(`retry.now`의 응답 분기).
    pub fn is_pending(&self) -> bool {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).pending
    }

    /// 표시용 끝나는 시각.
    pub fn deadline_ms(&self) -> u64 {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).deadline_ms
    }

    /// `delay_ms`를 기다린다. `retry.now`/`retry.abort`/`cancel`이 오면 일찍 끝난다.
    pub async fn wait(&self, delay_ms: u64, cancel: &gjc_core::Cancel) -> WaitEnd {
        let sleep = tokio::time::sleep(std::time::Duration::from_millis(delay_ms));
        tokio::pin!(sleep);
        loop {
            let (abort, now) = {
                let g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                (g.abort, g.now)
            };
            if abort {
                return WaitEnd::Aborted;
            }
            if now {
                return WaitEnd::Due;
            }
            tokio::select! {
                _ = &mut sleep => return WaitEnd::Due,
                _ = self.notify.notified() => {}
                _ = cancel.cancelled() => return WaitEnd::Cancelled,
            }
        }
    }
}

/// 원본 `stripFailedAssistantTail`: 끝이 assistant일 때 그 마지막 응답과 그 앞에 연달아 쌓인 실패한(error·aborted)
/// assistant까지 한 덩어리로 잘라 이어가기가 거부되지 않게 한다. 세션 파일에는 남는다(컨텍스트만).
pub fn strip_failed_assistant_tail(messages: &mut Vec<Message>) {
    if !matches!(messages.last(), Some(Message::Assistant(_))) {
        return;
    }
    let mut end = messages.len() - 1;
    while end > 0 {
        match &messages[end - 1] {
            Message::Assistant(a) if matches!(a.stop_reason, StopReason::Error | StopReason::Aborted) => end -= 1,
            _ => break,
        }
    }
    messages.truncate(end);
}

/// `history`의 마지막 assistant 메시지.
pub fn last_assistant(messages: &[Message]) -> Option<&AssistantMessage> {
    messages.iter().rev().find_map(|m| if let Message::Assistant(a) = m { Some(a) } else { None })
}

// ── 관리형 모델 폴백 사슬(원본 `session/fallback-chain-controller.ts`·`model-registry.ts`의 서킷) ──

/// 원본 `FallbackFailure`: 실패를 기록할 때 고정하는 셀렉터·트리거·이유.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackFailure {
    pub selector: String,
    pub trigger_class: TriggerClass,
    pub reason: String,
}

impl TriggerClass {
    /// 원본 `FallbackTriggerClass` 문자열.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RateLimit => "rate_limit",
            Self::Quota => "quota",
            Self::Auth => "auth",
            Self::Credential => "credential",
            Self::Server => "server",
            Self::Unknown => "unknown",
            Self::Other => "other",
            Self::None => "other",
        }
    }
}

/// 원본 `FallbackChainController`: 기본 모델 체인을 따라 시도 예산을 세고 같은 모델 재시도 ↔ 다음 셀렉터
/// 진행 ↔ 사슬 소진을 판정한다. 자격 회전 `restorePreviousEntryForRetry` 갈래는 이 실행기에 없다(자격 회전 미구현).
#[derive(Debug, Clone)]
pub struct FallbackChain {
    entries: Vec<String>,
    max_attempts: u32,
    active_index: usize,
    attempts_used: u32,
    total_attempts_used: u32,
    attempt_started: bool,
    /// 원본 `restoredEntryIndices`: 자격 회전 복구를 없애도 총예산 공식을 맞추기 위해 둔다(항상 비어 있다).
    restored_entry_indices: std::collections::BTreeSet<usize>,
    tried: Vec<FallbackFailure>,
    skips: Vec<(String, String)>,
    exhausted_for_turn: bool,
    /// 원본 `#escapedNonAsciiExhaustedModelKeys`: 이 턴에 이스케이프 재시도 예산을 다 쓴 모델(`provider\0id`).
    /// 사슬 이동 해석이 건너뛴다. 새 사용자 턴에 비운다.
    escaped_exhausted: std::collections::BTreeSet<String>,
}

impl FallbackChain {
    /// `max_attempts`는 `fallback.maxAttempts`(기본 3).
    pub fn new(entries: Vec<String>, max_attempts: u32) -> Self {
        Self {
            entries,
            max_attempts: max_attempts.max(1),
            active_index: 0,
            attempts_used: 0,
            total_attempts_used: 0,
            attempt_started: false,
            restored_entry_indices: std::collections::BTreeSet::new(),
            tried: Vec::new(),
            skips: Vec::new(),
            exhausted_for_turn: false,
            escaped_exhausted: std::collections::BTreeSet::new(),
        }
    }

    /// 원본 `recordEscapedArgumentsFailure`: 이스케이프 재시도 예산을 다 쓴 현재 모델에 한 번만 청구한다.
    /// `advance`가 거짓이면 옮기지 않고 다음 항목이 남았는지만 돌려준다.
    pub fn record_escaped_arguments_failure(&mut self, reason: &str, advance: bool) -> bool {
        let Some(selector) = self.current_selector().map(str::to_string) else { return false };
        if self.exhausted_for_turn {
            return false;
        }
        self.attempt_started = false;
        self.attempts_used = self.max_attempts;
        self.total_attempts_used = self.total_attempts_used.saturating_add(1);
        self.tried.push(FallbackFailure { selector, trigger_class: TriggerClass::Unknown, reason: reason.to_string() });
        if advance { self.advance() == "advance" } else { self.active_index + 1 < self.entries.len() }
    }

    pub fn mark_escaped_exhausted(&mut self, model: &Model) {
        self.escaped_exhausted.insert(format!("{}\0{}", model.provider, model.id));
    }

    pub fn clear_escaped_exhausted(&mut self) {
        self.escaped_exhausted.clear();
    }

    fn is_escaped_exhausted(&self, model: &Model) -> bool {
        self.escaped_exhausted.contains(&format!("{}\0{}", model.provider, model.id))
    }

    pub fn entries(&self) -> &[String] {
        &self.entries
    }
    pub fn max_attempts(&self) -> u32 {
        self.max_attempts
    }
    pub fn active_index(&self) -> usize {
        self.active_index
    }
    pub fn attempts_used(&self) -> u32 {
        self.attempts_used
    }
    pub fn tried(&self) -> &[FallbackFailure] {
        &self.tried
    }
    pub fn skips(&self) -> &[(String, String)] {
        &self.skips
    }
    pub fn current_selector(&self) -> Option<&str> {
        self.entries.get(self.active_index).map(String::as_str)
    }
    /// 원본 `maxTotalAttempts` = maxAttempts * entries + restored.
    fn max_total_attempts(&self) -> usize {
        self.max_attempts as usize * self.entries.len() + self.restored_entry_indices.len()
    }
    /// 원본 `isExhausted`: 끝 셀렉터를 지났다.
    pub fn is_exhausted(&self) -> bool {
        self.entries.is_empty() || self.exhausted_for_turn || self.active_index >= self.entries.len()
    }
    /// 원본 `hasRetriedAnyAttempt`.
    pub fn has_retried_any_attempt(&self) -> bool {
        !self.tried.is_empty()
    }

    /// 원본 `onAttemptStarted`: 요청 하나가 실제로 시작됐다(시도 1 충전). 총 예산이 다 떨어졌으면 충전 없이 소진이다.
    pub fn on_attempt_started(&mut self) {
        if self.current_selector().is_none() || self.exhausted_for_turn {
            return;
        }
        if self.total_attempts_used as usize >= self.max_total_attempts() {
            self.active_index = self.entries.len();
            self.exhausted_for_turn = true;
            return;
        }
        self.charge();
        self.attempt_started = true;
    }
    fn charge(&mut self) {
        self.attempts_used = self.attempts_used.saturating_add(1);
        self.total_attempts_used = self.total_attempts_used.saturating_add(1);
    }

    /// 원본 `discardStartedAttempt`: 요청이 모델 경계에 닿지 않고 버려져 청구분을 돌려준다.
    pub fn discard_started_attempt(&mut self) {
        if !self.attempt_started {
            return;
        }
        self.attempt_started = false;
        self.attempts_used = self.attempts_used.saturating_sub(1);
        self.total_attempts_used = self.total_attempts_used.saturating_sub(1);
    }

    /// 원본 `onAttemptFailure`: 실패 기록을 적고 retry/advance/exhausted를 돌려준다.
    pub fn on_attempt_failure(&mut self, trigger_class: TriggerClass, reason: &str) -> &'static str {
        let Some(selector) = self.current_selector().map(str::to_string) else { return "exhausted" };
        if self.exhausted_for_turn {
            return "exhausted";
        }
        if !self.attempt_started {
            self.charge();
        }
        self.attempt_started = false;
        self.tried.push(FallbackFailure { selector, trigger_class, reason: reason.to_string() });
        if self.total_attempts_used as usize >= self.max_total_attempts() {
            self.exhausted_for_turn = true;
            self.active_index = self.entries.len();
            return "exhausted";
        }
        if self.attempts_used < self.max_attempts {
            return "retry";
        }
        self.advance()
    }

    /// 원본 `advance`: 다음 셀렉터로 옮기고 그 항목의 시도 수를 0으로 돌린다.
    pub fn advance(&mut self) -> &'static str {
        if self.exhausted_for_turn {
            return "exhausted";
        }
        self.active_index += 1;
        self.attempts_used = 0;
        if self.active_index >= self.entries.len() {
            self.exhausted_for_turn = true;
            return "exhausted";
        }
        "advance"
    }

    /// 원본 `onResolutionSkip`: 해석 단계에서 건너뛴 셀렉터(시도 소모 없음).
    pub fn on_resolution_skip(&mut self, reason: &str) -> bool {
        let selector = match self.current_selector() {
            Some(s) => s.to_string(),
            None => return false,
        };
        self.skips.push((selector, reason.to_string()));
        self.advance() == "advance"
    }
    /// 원본 `resetAttemptBudget`: 받아들인 요청 뒤에 시도 예산을 리셋한다(건너뜀 로그는 남긴다).
    pub fn reset_attempt_budget(&mut self) {
        self.attempts_used = 0;
        self.total_attempts_used = 0;
        self.attempt_started = false;
        self.restored_entry_indices.clear();
        self.tried.clear();
    }

    /// 원본 `resetForNewTurn`/`resetSticky`: 새 사용자 턴에 스티키 위치와 시도 로그를 돌린다.
    pub fn reset_for_new_turn(&mut self) {
        self.active_index = 0;
        self.attempts_used = 0;
        self.total_attempts_used = 0;
        self.attempt_started = false;
        self.restored_entry_indices.clear();
        self.tried.clear();
        self.skips.clear();
        self.exhausted_for_turn = self.entries.is_empty();
    }

    /// 원본 `seedResolution`: 해석 결과를 스티키 위치로 박는다(건너뜀 로그는 호출자가 합쳐 넘긴다).
    pub fn seed_resolution(&mut self, index: usize, skips: Vec<(String, String)>) {
        self.active_index = index.min(self.entries.len());
        self.skips = skips;
        self.attempts_used = 0;
        self.total_attempts_used = 0;
        self.attempt_started = false;
        self.restored_entry_indices.clear();
        self.exhausted_for_turn = self.active_index >= self.entries.len();
    }

    /// 원본 `#fallbackExhaustionError`: 소진 오류 문구(시도·건너뜀 로그를 핀다).
    pub fn exhaustion_error(&self) -> String {
        let tried = if self.tried.is_empty() {
            "none".to_string()
        } else {
            self.tried.iter().map(|t| format!("{} ({})", t.selector, t.reason)).collect::<Vec<_>>().join(", ")
        };
        let skipped = if self.skips.is_empty() {
            "none".to_string()
        } else {
            self.skips.iter().map(|(s, r)| format!("{s} ({r})")).collect::<Vec<_>>().join(", ")
        };
        format!("Model fallback chain exhausted; models tried: {tried}; models skipped: {skipped}")
    }
}

/// 원본 `normalizeSuppressedSelector`: `provider/id`로 자르고 셀렉터의 thinking 꼬리를 뗀다.
pub fn normalize_selector(selector: &str) -> String {
    let trimmed = selector.trim();
    let Some(slash) = trimmed.find('/') else { return trimmed.to_string() };
    let provider = &trimmed[..slash];
    let rest = &trimmed[slash + 1..];
    // thinking 접미(`id:level`)는 원본 `parseModelString`의 `splitSelectorThinkingSuffix`가 뗀다.
    let id = rest.split(':').next().unwrap_or(rest);
    format!("{provider}/{id}")
}

/// 원본 `SelectorCircuit`(`model-registry.ts`): 열림 시각·연속 열림·쿨다운·하프오픈 조사 리스.
#[derive(Debug, Clone)]
pub struct SelectorCircuit {
    pub open_until: u64,
    pub consecutive_opens: u32,
    pub cooldown_ms: u64,
    pub probe: Option<(String, u64)>,
}

/// 원본 모델 레지스트리의 선택기 서킷·억제 상태. 세션마다 새로 만들며 sibling 세션과도 공유되지 않는다
/// (print 실행 하나 = 레지스트리 하나).
#[derive(Debug, Default)]
pub struct SelectorCircuits {
    circuits: std::collections::HashMap<String, SelectorCircuit>,
    suppressed: std::collections::HashMap<String, u64>,
}

/// 원본 하프오픈 조사 리스의 수명.
const CIRCUIT_PROBE_LEASE_MS: u64 = 5_000;

impl SelectorCircuits {
    /// 원본 `suppressSelector`.
    pub fn suppress_selector(&mut self, selector: &str, suppressed_until: u64) {
        self.suppressed.insert(normalize_selector(selector), suppressed_until);
    }
    /// 원본 `getSelectorSuppressionStatus`: active(만료 전) → 만료되면 지우고 expired → 없으면 none.
    pub fn suppression_status(&mut self, selector: &str, now_ms: u64) -> &'static str {
        let key = normalize_selector(selector);
        match self.suppressed.get(&key).copied() {
            Some(until) if until > now_ms => "active",
            Some(_) => {
                self.suppressed.remove(&key);
                "expired"
            }
            None => "none",
        }
    }
    /// 원본 `openSelectorCircuit`: opens번째 쿨다운 = `min(base*2^(opens-1), max(base,max))`;
    /// `retry_at`(Retry-After)이 있으면 그 시각이 openUntil이다.
    pub fn open_circuit(&mut self, selector: &str, base_ms: u64, max_ms: u64, now_ms: u64, retry_at: Option<u64>) {
        let key = normalize_selector(selector);
        let opens = self.circuits.get(&key).map_or(0, |c| c.consecutive_opens) + 1;
        let cooldown = (base_ms * 2u64.saturating_pow(opens.saturating_sub(1))).min(base_ms.max(max_ms));
        self.circuits.insert(
            key,
            SelectorCircuit { open_until: retry_at.unwrap_or(now_ms + cooldown), consecutive_opens: opens, cooldown_ms: cooldown, probe: None },
        );
    }
    /// 원본 `isSelectorCircuitOpen(selector, probeOwner)`: openUntil이 지났으면 `probe_owner`에게
    /// 하프오픈 리스(~5s)를 내고 열려 있지 않다고 본다.
    pub fn is_circuit_open(&mut self, selector: &str, probe_owner: &str, now_ms: u64) -> bool {
        let key = normalize_selector(selector);
        let Some(c) = self.circuits.get_mut(&key) else { return false };
        if c.open_until > now_ms {
            return true;
        }
        if let Some((owner, lease)) = &c.probe
            && *lease > now_ms
        {
            return *owner != probe_owner;
        }
        c.probe = Some((probe_owner.to_string(), now_ms + CIRCUIT_PROBE_LEASE_MS));
        false
    }
    /// 원본 `isSelectorCircuitHalfOpen`: 쿨다운이 지났고 다른 소유자의 리스가 살아 있지 않다.
    pub fn is_circuit_half_open(&mut self, selector: &str, now_ms: u64) -> bool {
        let key = normalize_selector(selector);
        let Some(c) = self.circuits.get(&key) else { return false };
        if c.open_until > now_ms {
            return false;
        }
        c.probe.as_ref().is_none_or(|(_, lease)| *lease <= now_ms)
    }
    /// 원본 `closeSelectorCircuit`: 받아들인 시도가 다시 연 상태이면 지운다.
    pub fn close_circuit(&mut self, selector: &str) {
        self.circuits.remove(&normalize_selector(selector));
    }
}

/// `evaluate_managed`에 넣는 입력(원본 `#handleRetryableError`의 managedFallback 갈래).
#[derive(Debug, Clone)]
pub struct ManagedEval {
    /// 원본 `scopeWasClean`: 이 시도 안에서 보이는 활동(텍스트·도구 실행)이 없었다.
    pub scope_clean: bool,
    /// 원본 `#hasCleanRetryReplaySafety`: 이 프롬프트 전체가 깨끗했다.
    pub run_clean: bool,
    /// 원본 `#retryAttempt`: 지금까지 시작한 세션 재시도 수.
    pub retry_attempt: u32,
    /// 원본 `retryCancelled()`.
    pub cancelled: bool,
    /// 원본 `#providerRetryMaxAttempts` 누적값.
    pub provider_retry_max_attempts: Option<u64>,
    /// 원본 `#managedFallbackProviderAttemptCount`: 제공자 요청 경계에서 센 수.
    pub provider_attempt_count: u32,


    pub context_window: u64,
    pub now_ms: u64,
    /// 세션 재시도 지연 파라미터(`retry.baseDelayMs`/`retry.maxDelayMs`).
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
    /// 서킷 파라미터(`fallback.circuitCooldownMs`/`fallback.circuitMaxCooldownMs`).
    pub circuit_cooldown_ms: u64,
    pub circuit_max_cooldown_ms: u64,
    /// `Math.random` 대체.
    pub rand: f64,
}

/// 원본 `#handleRetryableError`의 managed 갈래 판정.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagedVerdict {
    /// 재시도하지 않는다. 시도는 버려지지 않고 커밋된 채로 나간다(원본의 비버림 종결).
    Terminal,
    /// `!trigger` 종결(원본 `#managedFallbackExhaustionDecision`): 시도를 버리고 본문을 지운 끝 메시지를
    /// 낸다. 알림·소진 표지·auto_retry 꼬리 없이 원래 오류 문구를 그대로 싣는다.
    TerminalDiscarded { error_message: String },
    /// 같은 모델을 `delay_ms` 뒤에 다시 돈다(시도 이벤트는 버린다).
    Retry { attempt: u32, max_attempts: u64, delay_ms: u64, error_message: String },
    /// 다음 셀렉터로 진행한다(호출자가 해석 루프를 돌린다). `attempts_used`는 auto_retry_start의 `attempt`,
    /// `trigger`는 `model_fallback_switched`의 `reason`이다.
    Advance { attempts_used: u32, max_attempts: u64, error_message: String, trigger: TriggerClass, failed_selector: String },
    /// 사슬 소진(또는 제공자 한도 도달). `message`는 소진 오류 문구.
    Exhausted { message: String },
}

/// `evaluate_managed`의 부수 출력(원본 `#providerRetryMaxAttempts` 갱신값).
#[derive(Debug, Clone)]
pub struct ManagedDecision {
    pub verdict: ManagedVerdict,
    pub provider_retry_max_attempts: Option<u64>,
}

/// 원본 `#isRetryableError`의 managedFallback 갈래: 이 오류가 관리형 재시도 판정에 들어갈 후보인가.
pub fn is_retryable_error_managed(msg: &AssistantMessage, model: &Model, context_window: u64) -> bool {
    if is_terminal_codex_provider_failure(msg) || is_terminal_provider_first_event_timeout(msg) {
        return false;
    }
    let err = msg.error_message.as_deref().unwrap_or("");
    if err.starts_with("Model fallback chain exhausted;") || err.starts_with("Managed fallback retried the escaped non-ASCII") {
        return false;
    }
    if msg.stop_reason == StopReason::Error && error_kind(msg) == Some("provider_safety_stop") && msg.extra.contains_key("transportFailure") {
        return false;
    }
    if crate::overflow::classify_context_overflow(msg, TransportFacts::from_message(msg).as_ref(), Some(context_window)) {
        return false;
    }
    if is_codex_credential_model_unavailable(msg) {
        return false;
    }
    let facts = TransportFacts::from_message(msg);
    let codes = facts.as_ref().map(|f| f.codes()).unwrap_or_default();
    let status = facts.as_ref().and_then(|f| f.status).or(msg.error_status.map(u64::from));
    let (class, _) = classify_fallback_trigger(status, &codes, facts.as_ref().is_some_and(|f| f.credential_model_unavailable), None);
    if class == TriggerClass::Auth && is_forbidden_auth(&codes, status) {
        return false;
    }
    if facts.is_some() {
        return true;
    }
    if matches!(class, TriggerClass::RateLimit | TriggerClass::Quota | TriggerClass::Auth | TriggerClass::Server) {
        return true;
    }
    matches!(
        classify_error_for_retry(msg, model, context_window, false),
        Class::Transient | Class::Unknown | Class::FirstEventTimeout | Class::LocalSnapshot | Class::LocalBufferOverflow
    )
}

/// 원본 agent-loop `managedRetryableFailure`: 관리형 시도의 실패를 버릴(트랜잭션 안에서 다시 돌릴) 수 있는가.
/// 거짓이면 원본은 시도를 커밋하고(이벤트·세션 기록이 나간다) 세션의 평소 `agent_end` 처리기가
/// `#handleRetryableError(managedOutcome=false)`로 같은 사슬 판정을 한다. 그 길의 소진은 끝 메시지를
/// 바꾸지 않고 알림만 낸다.
pub fn managed_retryable_failure(msg: &AssistantMessage) -> bool {
    let has_output = has_visible_or_tool_content(msg);
    if msg.stop_reason == StopReason::Error && error_kind(msg) == Some("local_empty_response") {
        return !has_output;
    }
    let Some(t) = typed_transport(msg) else {
        return false;
    };
    if t.get("status").is_none()
        && t.get("providerCode").and_then(Value::as_str) == Some(SERVER_OVERLOADED_PROVIDER_CODE)
        && (t.get("openaiErrorCode").is_none() || t.get("openaiErrorCode").and_then(Value::as_str) == Some(SERVER_OVERLOADED_PROVIDER_CODE))
    {
        return !has_output;
    }
    if msg.stop_reason == StopReason::Error && error_kind(msg) == Some("provider_safety_stop") {
        return false;
    }
    let facts = TransportFacts::from_message(msg);
    let codes = facts.as_ref().map(|f| f.codes()).unwrap_or_default();
    let status = facts.as_ref().and_then(|f| f.status);
    let (class, _) = classify_fallback_trigger(status, &codes, facts.as_ref().is_some_and(|f| f.credential_model_unavailable), None);
    match class {
        TriggerClass::Auth => !is_forbidden_auth(&codes, status),
        TriggerClass::RateLimit | TriggerClass::Quota | TriggerClass::Credential | TriggerClass::Server => true,
        _ => false,
    }
}

/// 원본 `resolveAuthDisposition`: 자격 코드가 없고 `forbidden` 코드나 403이면 금지(재시도 불가)다.
fn is_forbidden_auth(codes: &[String], status: Option<u64>) -> bool {
    if codes.iter().any(|c| is_credential_auth_code(&c.to_lowercase())) {
        return false;
    }
    codes.iter().any(|c| c.eq_ignore_ascii_case("forbidden")) || status == Some(403)
}

/// 원본 `#handleRetryableError`의 managedFallback 갈래. 자격 회전 분기는 이 실행기에 없다.
/// 판정과 함께 컨트롤러·서킷 상태를 갱신한다(`chain`·`circuits`는 가변).
pub fn evaluate_managed(msg: &AssistantMessage, model: &Model, ctx: &ManagedEval, chain: &mut FallbackChain, circuits: &mut SelectorCircuits) -> ManagedDecision {
    let no = |provider_max| ManagedDecision { verdict: ManagedVerdict::Terminal, provider_retry_max_attempts: provider_max };
    if is_terminal_codex_provider_failure(msg) || ctx.cancelled {
        return no(ctx.provider_retry_max_attempts);
    }
    // 원본 `#isRetryableError`(managed) 게이트를 여기서 접는다.
    if !is_retryable_error_managed(msg, model, ctx.context_window) {
        return no(ctx.provider_retry_max_attempts);
    }
    // 상태 없는 typed 과부하는 깨끗한 시도에서만 다시 돈다(원본 `scopeWasClean`).
    if typed_transport(msg).is_some_and(|t| {
        t.get("status").is_none()
            && t.get("providerCode").and_then(Value::as_str) == Some(SERVER_OVERLOADED_PROVIDER_CODE)
            && (t.get("openaiErrorCode").is_none() || t.get("openaiErrorCode").and_then(Value::as_str) == Some(SERVER_OVERLOADED_PROVIDER_CODE))
    }) && !ctx.scope_clean
    {
        return no(ctx.provider_retry_max_attempts);
    }
    let classification = classify_error_for_retry(msg, model, ctx.context_window, false);
    if matches!(classification, Class::LocalSnapshot | Class::LocalBufferOverflow) {
        // 원본: 지워진 시도의 충전분을 돌려준다(사슬 위치는 그대로).
        chain.discard_started_attempt();
        return no(ctx.provider_retry_max_attempts);
    }
    // 원본: typed provider safety stop은 관리형에서도 항상 종결(실제 응답을 커밋한다).
    if msg.stop_reason == StopReason::Error && error_kind(msg) == Some("provider_safety_stop") {
        return no(ctx.provider_retry_max_attempts);
    }
    // `retry.enabled`와 codex 자격 회전 부재 게이트는 managed를 막지 않는다(원본 `!managedFallback` 조건).
    let reported = typed_transport(msg).and_then(|t| t.get("retryMaxAttempts")).and_then(Value::as_u64);
    let provider_max = match (ctx.provider_retry_max_attempts, reported) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let first_event_timeout = classification == Class::FirstEventTimeout;
    let empty_response = classification == Class::EmptyResponse;
    let can_replay_codex_provider_overload = is_bare_default_codex_overload(msg);
    let can_replay_bare_default_codex_failure = is_bare_default_codex_provider_failure(msg);
    let message_only_watchdog_timeout = is_bare_default_message_only_first_event_timeout(msg);
    if empty_response && (has_visible_or_tool_content(msg) || !ctx.scope_clean) {
        return no(provider_max);
    }
    // managed에서는 항상 스코프 조건을 단다(원본 `requiresScopedFirstEventTimeout`).
    if (first_event_timeout || message_only_watchdog_timeout)
        && (has_visible_or_tool_content(msg)
            || (ctx.retry_attempt > 0 && !ctx.run_clean)
            || ((!is_typed_first_event_timeout(msg) && !message_only_watchdog_timeout) || !ctx.scope_clean))
    {
        return no(provider_max);
    }
    if classification == Class::Overflow {
        return no(provider_max);
    }
    let mut trigger_hint = None;
    // 원본 `#fallbackTriggerFor`(managed): `allowLegacyUsageLimit`이 꺼져 usage_limit 분류는 트리거가 되지 않는다.
    let trigger: TriggerClass = if can_replay_codex_provider_overload || can_replay_bare_default_codex_failure {
        TriggerClass::Server
    } else {
        let facts = TransportFacts::from_message(msg);
        let (class, hint_ms) = classify_fallback_trigger(
            facts.as_ref().and_then(|f| f.status).or(msg.error_status.map(u64::from)),
            &facts.as_ref().map(|f| f.codes()).unwrap_or_default(),
            facts.as_ref().is_some_and(|f| f.credential_model_unavailable),
            facts.as_ref().and_then(|f| hint_from_headers(f.headers.as_ref(), ctx.now_ms)),
        );
        if class != TriggerClass::Other {
            trigger_hint = hint_ms;
            class
        } else if facts.as_ref().is_some_and(|f| f.http2_rst_code.is_some() || f.native_error_code.is_some()) {
            // 원본 `#fallbackTriggerFor`의 undefined 갈래: 트리거가 없어 시도를 버리고 끝 메시지를 낸다.
            return ManagedDecision {
                verdict: ManagedVerdict::TerminalDiscarded { error_message: msg.error_message.clone().unwrap_or_else(|| "Model fallback attempt failed".to_string()) },
                provider_retry_max_attempts: provider_max,
            };
        } else if typed_transport(msg).is_some() {
            TriggerClass::Unknown
        } else {
            match classification {
                Class::Transient | Class::FirstEventTimeout | Class::EmptyResponse => TriggerClass::Server,
                Class::Unknown => TriggerClass::Unknown,
                _ => {
                    return ManagedDecision {
                        verdict: ManagedVerdict::TerminalDiscarded { error_message: msg.error_message.clone().unwrap_or_else(|| "Model fallback attempt failed".to_string()) },
                        provider_retry_max_attempts: provider_max,
                    };
                }
            }
        }
    };
    let attempts_used = chain.attempts_used().max(1);
    let provider_attempts_used = ctx.provider_attempt_count.max(attempts_used);
    let provider_retry_ceiling_reached = provider_max.is_some_and(|ceiling| (provider_attempts_used as u64) >= ceiling);
    let failed_selector = chain.current_selector().unwrap_or("").to_string();
    let reason = msg.error_message.clone().unwrap_or_else(|| "Unknown error".to_string());
    let mut outcome = chain.on_attempt_failure(trigger, &reason);
    if provider_retry_ceiling_reached && outcome == "retry" {
        outcome = chain.advance();
    }
    if outcome != "retry" {
        // 원본: rate_limit + typed Retry-After(헤더만)는 셀렉터 억제로, 나머지는 서킷 쿨다운으로 담근다.
        let retry_after = trigger_hint;
        if trigger == TriggerClass::RateLimit && retry_after.is_some() {
            circuits.suppress_selector(&failed_selector, ctx.now_ms + retry_after.unwrap_or(0));
        }
        if ctx.circuit_cooldown_ms > 0 && !failed_selector.is_empty() {
            circuits.open_circuit(&failed_selector, ctx.circuit_cooldown_ms, ctx.circuit_max_cooldown_ms, ctx.now_ms, retry_after.map(|r| ctx.now_ms + r));
        }
    }
    // 자동 재시도 표시 상한: 첫 이벤트 타임아웃·제공자 한도가 있으면 더 작은 쪽.
    let display_max = if first_event_timeout || provider_max.is_some() {
        u64::from(chain.max_attempts()).min(provider_max.unwrap_or(u64::MAX))
    } else {
        u64::from(chain.max_attempts())
    };
    let decision = |verdict| ManagedDecision { verdict, provider_retry_max_attempts: provider_max };
    match outcome {
        "retry" => decision(ManagedVerdict::Retry {
            attempt: attempts_used,
            max_attempts: display_max,
            // 원본 `effectiveFallbackDelay`: 지수+풀지터(Retry-After를 쓰지 않는다).
            delay_ms: capped_exponential_full_jitter(ctx.base_delay_ms, ctx.max_delay_ms, attempts_used, ctx.rand),
            error_message: reason,
        }),
        "advance" => ManagedDecision {
            // 원본: 새 셀렉터에 진행하면 제공자 한도 누적과 제공자 시도 수를 지운다.
            verdict: ManagedVerdict::Advance { attempts_used, max_attempts: display_max, error_message: reason, trigger, failed_selector },
            provider_retry_max_attempts: None,
        },
        _ => {
            let message = chain.exhaustion_error();
            // 원본 `controller.resetSticky()`: 소진 로그는 이미 문구에 핀 뒤라 지운다.
            chain.reset_for_new_turn();
            decision(ManagedVerdict::Exhausted { message })
        }
    }
}

/// 해석으로 정한 다음 항목(`#advanceDefaultFallback`/`#ensureDefaultFallbackResolution`의 결과).
#[derive(Debug, Clone)]
pub struct AdvanceResolution {
    /// 바꾸기 이벤트의 `from`(원본: `tried.at(-1) ?? entries[activeIndex-1] ?? selector`).
    pub from: String,
    /// 바꿀 셀렉터(이벤트의 `to`는 체인 항목 문자열 그대로).
    pub to: String,
    /// 바꿀 모델과 그 자격(`resolve`가 돌려준 것).
    pub model: Model,
    pub api_key: Option<String>,
    pub active_index: usize,
    pub chain_length: usize,
    pub attempts_used: u32,
    /// `model_fallback_switched`를 낼지: `ensureResolution`은 시드 위치가 앞으로 움직였을 때만,
    /// `advanceDefault`는 `from !== to`일 때만 낸다(같은 셀렉터가 사슬에 두 번 있으면 조용하다).
    pub moved: bool,
}

/// 원본 `#advanceDefaultFallback`의 해석 루프: `active_index`부터 마지막 항목까지 걸으며 서킷이 열린
/// 비마지막 항목·해석 불가·인증 불가를 건너뛴다. `resolve(selector)`는 `(인증됨, 해석한 모델, API 키)`를
/// 돌려줘야 한다.
pub fn resolve_advance(
    chain: &mut FallbackChain,
    circuits: &mut SelectorCircuits,
    session_id: &str,
    now_ms: u64,
    mut resolve: impl FnMut(&str) -> Option<(bool, Model, Option<String>)>,
) -> Option<AdvanceResolution> {
    while let Some(selector) = chain.current_selector().map(str::to_string) {
        if chain.active_index() < chain.entries().len().saturating_sub(1) && circuits.is_circuit_open(&selector, session_id, now_ms) {
            chain.on_resolution_skip("circuit_open");
            continue;
        }
        let Some((authenticated, model, api_key)) = resolve(&selector) else {
            chain.on_resolution_skip("unknown_model");
            continue;
        };
        if chain.is_escaped_exhausted(&model) {
            chain.on_resolution_skip("escaped_non_ascii_model_exhausted");
            continue;
        }
        if !authenticated {
            chain.on_resolution_skip("unauthenticated");
            continue;
        }
        let from = chain
            .tried()
            .last()
            .map(|f| f.selector.clone())
            .or_else(|| chain.entries().get(chain.active_index().checked_sub(1)?).cloned())
            .unwrap_or_else(|| selector.clone());
        let moved = from != selector;
        return Some(AdvanceResolution { from, to: selector, model, api_key, active_index: chain.active_index(), chain_length: chain.entries().len(), attempts_used: chain.attempts_used(), moved });
    }
    None
}

/// 원본 `#ensureDefaultFallbackResolution`: 새 사용자 턴에 `active_index`부터 처음 쓸 수 있는 항목으로
/// 시드한다(건너뜀 로그만 쌓는다). 되돌릴 항목을 해석해서 돌려준다(없으면 None → 모델 교체 없음).
pub fn ensure_resolution(
    chain: &mut FallbackChain,
    circuits: &mut SelectorCircuits,
    session_id: &str,
    now_ms: u64,
    mut resolve: impl FnMut(&str) -> Option<(bool, Model, Option<String>)>,
) -> Option<AdvanceResolution> {
    let start = chain.active_index();
    let mut skips: Vec<(String, String)> = Vec::new();
    let mut index = start;
    while index < chain.entries().len() {
        let selector = chain.entries()[index].clone();
        let open = index < chain.entries().len().saturating_sub(1) && circuits.is_circuit_open(&selector, session_id, now_ms);
        let resolved = if open { None } else { resolve(&selector) };
        let authenticated = resolved.as_ref().map(|(a, _, _)| *a);
        if open || resolved.is_none() || authenticated == Some(false) {
            skips.push((selector, if open { "circuit_open" } else if resolved.is_none() { "unknown_model" } else { "unauthenticated" }.to_string()));
            index += 1;
            continue;
        }
        // 원본 `seedDefaultFallbackResolution`: 기존 건너뜀 로그에 이번 해석의 건너뜀을 이어 시드한다.
        let mut all_skips = chain.skips().to_vec();
        all_skips.extend(skips);
        chain.seed_resolution(index, all_skips);
        let (model, api_key) = resolved.map(|(_, m, k)| (m, k)).unwrap();
        let moved = index > start;
        return Some(AdvanceResolution {
            // 원본 `#emitResolutionFallbackSwitch`의 `from`은 올라선 위치 바로 앞 항목이다.
            from: chain.entries().get(index.wrapping_sub(1)).cloned().unwrap_or_else(|| selector.clone()),
            to: selector,
            model,
            api_key,
            active_index: index,
            chain_length: chain.entries().len(),
            attempts_used: 0,
            moved,
        });
    }
    let mut all_skips = chain.skips().to_vec();
    all_skips.extend(skips);
    chain.seed_resolution(index, all_skips);
    None
}

// ── 압축 요약의 후보·재시도 판정(원본 `#runAutoCompactionImpl`의 요약 갈래) ─────

/// 원본 `modelSupportsMaintenanceCalls`(`ai/models.ts`): agent급 프로바이더 api는 유지보수 호출을 못 받는다.
/// 이 실행기에는 `devin-acp`가 없어 항상 true다(필터를 남겨 두어 원본 분기가 보이게 한다).
pub fn model_supports_maintenance_calls(model: &Model) -> bool {
    model.api.as_str() != "devin-acp"
}

/// 원본 `#isTransientErrorMessage`(봉투 전치부 또는 전송 문구).
pub fn is_transient_error_message(error_message: &str) -> bool {
    is_transient_error(error_message)
}

/// 원본 `isUsageLimitError`(`ai/rate-limit-utils.ts`)의 문구 판정.
pub fn is_usage_limit_message(error_message: &str) -> bool {
    is_match(&USAGE_LIMIT_PATTERN, error_message)
}

/// 원본 `#isCompactionAuthFailure`: 스트림 스톨·첫 이벤트 타임아웃은 인증 실패가 아니다.
pub fn is_compaction_auth_failure(error_message: &str) -> bool {
    static STALL: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"(?i)stream stalled while waiting for the next event|timed? out while waiting for the first event").ok());
    if is_match(&STALL, error_message) {
        return false;
    }
    static AUTH: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)auth_unavailable|no auth available").ok());
    is_match(&AUTH, error_message)
}

/// 원본 `#isKimiCodeCompactionTimeout`·`#isAlibabaTokenPlanCompactionTimeout` 합본
/// (`#isTerminalProviderCompactionTimeout`): 제공자별 종료 감시 오류는 재시도해도 소용없다.
pub fn is_terminal_provider_compaction_timeout(provider: &str, api: &str, error_message: &str) -> bool {
    match provider {
        "kimi-code" => {
            static KIMI: LazyLock<Option<Regex>> = LazyLock::new(|| {
                Regex::new(r"(?i)^(?:Summarization failed|Turn prefix summarization failed): (?:Provider|Anthropic|OpenAI completions) stream timed out while waiting for the first event$").ok()
            });
            is_match(&KIMI, error_message)
        }
        "alibaba-token-plan" => alibaba_fet_messages(api)
            .iter()
            .any(|t| error_message == format!("Summarization failed: {t}") || error_message == format!("Turn prefix summarization failed: {t}")),
        _ => false,
    }
}

/// 원본 `compactionRetryDelay`(`session/fallback-chain-controller.ts`): 지수 백오프와
/// 제공자 힌트 가운데 큰 값을 `maxDelayMs`로 묶는다(0이하면 상한 없음). 지터는 없다.
pub fn compaction_retry_delay_ms(base: u64, max: u64, attempt: u32, hint_ms: Option<u64>) -> u64 {
    let exp = (base as f64) * 2f64.powi(attempt as i32);
    let hint = hint_ms.map(|h| h as f64).filter(|h| h.is_finite()).unwrap_or(0.0).max(0.0);
    let hinted = exp.max(hint);
    let bounded = if max > 0 { hinted.min(max as f64) } else { hinted };
    bounded.max(0.0) as u64
}

/// 원본 `cleanReason`(`ai/auth-broker/redact.ts`): 원격이 섞일 수 있는 실패 글에서
/// 자격 증거를 걷어 낸다. 자격 냄새가 나면 전부 "Credential diagnostic unavailable."이다.
pub fn clean_reason(reason: &str) -> Option<String> {
    const UNAVAILABLE: &str = "Credential diagnostic unavailable.";
    let mut reason = reason.to_string();
    if reason.chars().any(|c| c.is_control()) || reason.contains('\\') {
        return Some(UNAVAILABLE.into());
    }
    static GUARD1: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r#"(?i)["']?authorization(?:[_-]header)?["']?\s*[:=]"#).ok());
    static GUARD2: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r#"(?i)\b["']?(?:key|api[_-]?key|client[_-]?secret|clientSecret|token|secret|password|access|refresh|cookie|credential)(?:[_-](?:token|key|secret|header|headers))?["']?\s*[:=]"#).ok()
    });
    static GUARD3: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r#"(?i)\b(?:bearer|basic)\s+["']"#).ok());
    static GUARD4: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)^No credential with id=\d+$").ok());
    static GUARD5: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)\b(?:api\s*[-_]?key|access\s*[-_]?token|refresh\s*[-_]?token|credential)\b").ok());
    if is_match(&GUARD1, &reason) || is_match(&GUARD2, &reason) || is_match(&GUARD3, &reason) {
        return Some(UNAVAILABLE.into());
    }
    if is_match(&GUARD4, &reason) {
        return Some(reason);
    }
    if is_match(&GUARD5, &reason) {
        return Some(UNAVAILABLE.into());
    }
    static BEARER: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)bearer\s+[^\s,;]+").ok());
    static BASIC: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)basic\s+[^\s,;]+").ok());
    if let Some(re) = BEARER.as_ref() {
        reason = re.replace_all(&reason, "Bearer [redacted]").into_owned();
    }
    if let Some(re) = BASIC.as_ref() {
        reason = re.replace_all(&reason, "Basic [redacted]").into_owned();
    }
    // URL의 자격·쿼리·조각을 뗀다(앞글자 경계가 전방 탐색이라 fancy-regex다).
    static URL_CRED: LazyLock<Option<fancy_regex::Regex>> =
        LazyLock::new(|| fancy_regex::Regex::new(r"(?i)(?<![A-Za-z0-9+.-])([0-9+.-]*[a-z][a-z0-9+.-]*://)[^\s/@]+@").ok());
    if let Some(re) = URL_CRED.as_ref() {
        reason = re.replace_all(&reason, "$1[redacted]@").into_owned();
    }
    static URL_TAIL: LazyLock<Option<fancy_regex::Regex>> =
        LazyLock::new(|| fancy_regex::Regex::new(r#"(?i)(?<![A-Za-z0-9+.-])([0-9+.-]*[a-z][a-z0-9+.-]*://[^\s<>"']*?)(?:[?#][^\s<>"']*)"#).ok());
    if let Some(re) = URL_TAIL.as_ref() {
        reason = re.replace_all(&reason, "$1").into_owned();
    }
    static QUOTED_VALUE: LazyLock<Option<fancy_regex::Regex>> = LazyLock::new(|| {
        fancy_regex::Regex::new(
            r#"(?i)((?:\\?["']?(?:key|api[_-]?key|client[_-]?secret|clientSecret|token|secret|authorization|password|access|refresh|cookie|credential)(?:[_-](?:token|key|secret|header|headers))?\\?["']?)\s*:\s*)\\?(["'])(?:\\.|(?!\2)[^\\])*\2"#,
        )
        .ok()
    });
    if let Some(re) = QUOTED_VALUE.as_ref() {
        reason = re.replace_all(&reason, "$1$2[redacted]$2").into_owned();
    }
    static KV: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?i)((?:key|api[_-]?key|client[_-]?secret|clientSecret|token|secret|authorization|password|access|refresh|cookie|credential)(?:[_-](?:token|key|secret|header|headers))?)\s*[:=]\s*[^\s,;]+").ok()
    });
    if let Some(re) = KV.as_ref() {
        reason = re.replace_all(&reason, "$1=[redacted]").into_owned();
    }
    static WS: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"[\r\n\t ]+").ok());
    if let Some(re) = WS.as_ref() {
        reason = re.replace_all(&reason, " ").into_owned();
    }
    let mut reason = reason.trim().to_string();
    // JS의 slice는 UTF-16 단위다.
    let units: Vec<u16> = reason.encode_utf16().collect();
    if units.len() > 256 {
        reason = format!("{}...", String::from_utf16_lossy(&units[..253]));
    }
    (!reason.is_empty()).then_some(reason)
}

const COMPACTION_FAILURE_REASON_MAX_LENGTH: usize = 512;
const COMPACTION_FAILURE_SCAN_MAX_LENGTH: usize = 8_192;
const UNLABELLED_CREDENTIAL_MIN_LENGTH: usize = 16;
const CREDENTIAL_WITHHELD: &str = "[credential details withheld]";

const CREDENTIAL_PROSE_WORDS: [&str; 24] = [
    "a", "an", "and", "are", "at", "by", "for", "from", "has", "have", "in", "into", "is",
    "missing", "not", "of", "on", "or", "the", "to", "via", "was", "were", "with",
];

fn is_unicode_format_char(c: char) -> bool {
    matches!(
        c as u32,
        0x00AD
            | 0x0600..=0x0605
            | 0x061C
            | 0x06DD
            | 0x070F
            | 0x0890..=0x0891
            | 0x08E2
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x110BD
            | 0x110CD
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

fn sanitize_display_line(text: &str) -> String {
    static ANSI_OSC: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new("\x1b\\][^\x07]*(?:\x07|\x1b\\\\)").ok());
    static ANSI_CSI: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new("\x1b\\[[0-?]*[ -/]*[@-~]").ok());
    let mut s = text.to_string();
    if let Some(re) = ANSI_OSC.as_ref() {
        s = re.replace_all(&s, " ").into_owned();
    }
    if let Some(re) = ANSI_CSI.as_ref() {
        s = re.replace_all(&s, " ").into_owned();
    }
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let code = c as u32;
        if is_unicode_format_char(c) {
            continue;
        }
        if code <= 0x1F || (0x7F..=0x9F).contains(&code) {
            out.push(' ');
        } else {
            out.push(c);
        }
    }
    out
}

fn decode_json_escapes(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'n' | b'r' | b't' => {
                    out.push(' ');
                    i += 2;
                    continue;
                }
                b'"' => {
                    out.push('"');
                    i += 2;
                    continue;
                }
                b'/' => {
                    out.push('/');
                    i += 2;
                    continue;
                }
                b'u' if i + 6 <= bytes.len() => {
                    if let Ok(hex) = std::str::from_utf8(&bytes[i + 2..i + 6])
                        && let Ok(code) = u32::from_str_radix(hex, 16)
                        && let Some(ch) = char::from_u32(code)
                    {
                        out.push(ch);
                        i += 6;
                        continue;
                    }
                }
                _ => {}
            }
        }
        if let Some(ch) = text[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn redact_structured_secrets(text: &str) -> String {
    static VENDOR_TOKEN: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"\b(?:sk-(?:ant-|proj-|live-|test-)?[A-Za-z0-9_-]{16,}|gh[pousr]_[A-Za-z0-9]{16,}|AIza[A-Za-z0-9_-]{20,}|AKIA[0-9A-Z]{16}|xox[baprs]-[A-Za-z0-9-]{10,}|eyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,})").ok()
    });
    static QUOTED_ASSIGN: LazyLock<Option<fancy_regex::Regex>> = LazyLock::new(|| {
        fancy_regex::Regex::new(
            r#"(?i)((?:\\?["'`]?(?:api[._ -]?key|apikey|access[._ -]?token|refresh[._ -]?token|id[._ -]?token|session[._ -]?token|client[._ -]?secret|secret[._ -]?key|private[._ -]?key|authorization|password|passwd|pwd|passphrase|token|secret|credential|cookie)s?\\?["'`]?\s*[:=]\s*))(\\*["'`])(?:\\.|(?!\2)[^\\\r\n])*\2?"#,
        )
        .ok()
    });
    static UNQUOTED_ASSIGN: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r#"(?i)((?:api[._ -]?key|apikey|access[._ -]?token|refresh[._ -]?token|id[._ -]?token|session[._ -]?token|client[._ -]?secret|secret[._ -]?key|private[._ -]?key|authorization|password|passwd|pwd|passphrase|secret|credential|cookie)s?\s*[:=]\s*)([^\s"'`,;}\]]+)"#).ok()
    });
    let mut s = text.to_string();
    if let Some(re) = VENDOR_TOKEN.as_ref() {
        s = re.replace_all(&s, "«redacted»").into_owned();
    }
    if let Some(re) = QUOTED_ASSIGN.as_ref() {
        s = re.replace_all(&s, "$1«redacted»").into_owned();
    }
    if let Some(re) = UNQUOTED_ASSIGN.as_ref() {
        s = re.replace_all(&s, "$1«redacted»").into_owned();
    }
    s
}

fn scrub_urls_and_paths(text: &str) -> String {
    static URL_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r#"(?i)\b[a-z][a-z0-9+.-]*://[^\s<>'"\\]+"#).ok());
    static WIN_PATH: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r#"(?:\b[A-Za-z]:|\\\\[^\\\s"'`]+)\\[^"'`\r\n<>|]*"#).ok());
    static POSIX_PATH: LazyLock<Option<fancy_regex::Regex>> = LazyLock::new(|| {
        fancy_regex::Regex::new(r#"(?<![\w.~/-])~?/(?=[^\s/"'`])[^"'`\r\n<>|]*"#).ok()
    });
    static AUTH_SCHEME: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r#"(?i)\b(basic|bearer)\s+(?:"[^"\r\n]*"?|'[^'\r\n]*'?|`[^`\r\n]*`?|[^\s"'`,;]+)"#).ok()
    });
    let mut s = text.replace("\\/", "/");
    if let Some(re) = URL_RE.as_ref() {
        s = re.replace_all(&s, "[redacted URL]").into_owned();
    }
    if let Some(re) = WIN_PATH.as_ref() {
        s = re.replace_all(&s, "<path>").into_owned();
    }
    if let Some(re) = POSIX_PATH.as_ref() {
        s = re.replace_all(&s, "<path>").into_owned();
    }
    if let Some(re) = AUTH_SCHEME.as_ref() {
        s = re.replace_all(&s, "$1 [redacted]").into_owned();
    }
    s
}

fn withhold_known_credentials(text: &str, credentials: &[&str]) -> String {
    let mut out = text.to_string();
    for cred in credentials {
        if !cred.is_empty() {
            out = out.replace(cred, "[redacted]");
        }
    }
    out
}

fn utf16_take(s: &str, max_units: usize) -> &str {
    let mut units = 0usize;
    for (idx, ch) in s.char_indices() {
        let w = ch.len_utf16();
        if units + w > max_units {
            return &s[..idx];
        }
        units += w;
    }
    s
}

/// 원본 `compactionFailureClassificationText`(#8222): 오버플로 분류는 표시가 유지하는 앞 512자만 본다.
pub fn compaction_failure_classification_text(message: &str) -> &str {
    utf16_take(message, COMPACTION_FAILURE_REASON_MAX_LENGTH)
}

/// 원본 `sanitizeCompactionCandidateFailureMessage`(#8222):
/// 다중 줄/이스케이프 JSON 공급자 오류 사유를 유지하되, 자격/URL/로컬 경로를 가리고
/// 첫 자격 마커 이후는 모두 `[credential details withheld]`로 차단(fail-closed)한다.
pub fn sanitize_compaction_candidate_failure_message_with_credentials(message: &str, credentials: &[&str]) -> String {
    static ECHOED_CREDENTIAL: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r#"(?i)\b((?:api[\s_-]?key|access[\s_-]?token|refresh[\s_-]?token|token|secret|password|credential|key)s?(?:\s+(?:provided|is|was))?)(["'`]?\s*[:=]?\s*["'`]?)([^\s"'`,;]+)"#).ok()
    });
    static TOKEN_RUN: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"[A-Za-z0-9_+/=-]+").ok());
    static CREDENTIAL_MARKER: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"«redacted[^»]*»|\[redacted\]").ok());
    static WS_FOLD: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"[\x00-\x1f\x7f-\x9f\s]+").ok());

    let bounded = utf16_take(message, COMPACTION_FAILURE_SCAN_MAX_LENGTH);
    let scanned = withhold_known_credentials(bounded, credentials);
    let decoded = sanitize_display_line(&decode_json_escapes(&scrub_urls_and_paths(&redact_structured_secrets(&scanned))));
    let mut reason = redact_structured_secrets(&scrub_urls_and_paths(&withhold_known_credentials(&decoded, credentials)));
    if let Some(re) = ECHOED_CREDENTIAL.as_ref() {
        reason = re
            .replace_all(&reason, |caps: &regex::Captures| {
                let full = caps.get(0).map_or("", |m| m.as_str());
                let label = caps.get(1).map_or("", |m| m.as_str());
                let sep = caps.get(2).map_or("", |m| m.as_str());
                let value = caps.get(3).map_or("", |m| m.as_str());
                let has_alnum = value.bytes().any(|b| b.is_ascii_alphanumeric());
                if !has_alnum {
                    return full.to_string();
                }
                let has_delim = sep.contains(':') || sep.contains('=');
                let has_digit = value.bytes().any(|b| b.is_ascii_digit());
                let lower_label = label.to_ascii_lowercase();
                let is_bare_token = lower_label == "token" || lower_label == "tokens";
                let lower_val = value.to_ascii_lowercase();
                let is_prose = CREDENTIAL_PROSE_WORDS.contains(&lower_val.as_str());
                if has_delim || has_digit || value.len() >= 12 || (!is_bare_token && !is_prose) {
                    format!("{label}{sep}[redacted]")
                } else {
                    full.to_string()
                }
            })
            .into_owned();
    }
    if let Some(re) = TOKEN_RUN.as_ref() {
        reason = re
            .replace_all(&reason, |caps: &regex::Captures| {
                let tok = caps.get(0).map_or("", |m| m.as_str());
                let is_unlabelled_secret = tok.split(|c: char| !c.is_ascii_alphanumeric()).any(|seg| {
                    seg.len() >= UNLABELLED_CREDENTIAL_MIN_LENGTH
                        && seg.bytes().any(|b| b.is_ascii_alphabetic())
                        && seg.bytes().any(|b| b.is_ascii_digit())
                });
                if is_unlabelled_secret { "[redacted]".to_string() } else { tok.to_string() }
            })
            .into_owned();
    }
    let display = match WS_FOLD.as_ref() {
        Some(re) => re.replace_all(&reason, " ").trim().to_string(),
        None => reason.trim().to_string(),
    };
    if display.is_empty() {
        return "Compaction candidate failed.".into();
    }
    let marker_at = CREDENTIAL_MARKER.as_ref().and_then(|re| re.find(&display)).map(|m| m.start());
    let (kept, suffix) = match marker_at {
        None => (display.as_str(), ""),
        Some(at) => {
            let prefix = display[..at].trim_end();
            let sfx = if prefix.is_empty() { CREDENTIAL_WITHHELD } else { " [credential details withheld]" };
            (prefix, sfx)
        }
    };
    let budget = COMPACTION_FAILURE_REASON_MAX_LENGTH.saturating_sub(suffix.encode_utf16().count());
    if kept.encode_utf16().count() > budget {
        format!("{}...{suffix}", utf16_take(kept, budget.saturating_sub(3)))
    } else {
        format!("{kept}{suffix}")
    }
}

/// 원본 `sanitizeCompactionCandidateFailureMessage`(설정 키 목록 없이 호출할 때).
pub fn sanitize_compaction_candidate_failure_message(message: &str) -> String {
    sanitize_compaction_candidate_failure_message_with_credentials(message, &[])
}

/// 원본 `#compactionFailureReason`(#8222): 원문에서 분류를 먼저 하고, 그다음 키 값을 포함해 가린다.
pub fn compaction_failure_reason_with_credentials(error_message: &str, credentials: &[&str]) -> String {
    static STALL: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)stream stalled while waiting for the next event").ok());
    if is_match(&STALL, error_message) {
        return "SSE stream stalled while waiting for the next event".into();
    }
    static FIRST: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)timed? out while waiting for the first event").ok());
    if is_match(&FIRST, error_message) {
        return "SSE stream timed out while waiting for the first event".into();
    }
    static CRED: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)auth_unavailable|no auth available|credential").ok());
    if is_match(&CRED, error_message) {
        return "candidate credentials unavailable".into();
    }
    let message = sanitize_compaction_candidate_failure_message_with_credentials(error_message, credentials);
    if message.encode_utf16().count() > 160 {
        return format!("{}...", utf16_take(&message, 157));
    }
    message
}

/// 원본 `#compactionFailureReason`(설정 키 목록 없이 호출할 때).
pub fn compaction_failure_reason(error_message: &str) -> String {
    compaction_failure_reason_with_credentials(error_message, &[])
}

/// 원본 `describeCompactionCandidateFailures`(#8222): 모든 후보의 시도 키를 모든 줄에서 함께 가린다.
pub fn describe_compaction_candidate_failures_with_credentials(failures: &[(String, String, Vec<String>)]) -> String {
    let Some(first) = failures.first() else {
        return "Compaction failed: no candidate failure details available.".into();
    };
    let all_creds: Vec<&str> = failures.iter().flat_map(|(_, _, creds)| creds.iter().map(String::as_str)).collect();
    let first_message = sanitize_compaction_candidate_failure_message_with_credentials(&first.1, &all_creds);
    let lines: Vec<String> = failures
        .iter()
        .map(|(model, message, _)| format!("  {model}: {}", sanitize_compaction_candidate_failure_message_with_credentials(message, &all_creds)))
        .collect();
    format!("{first_message} ({}); {} compaction candidates failed:\n{}", first.0, failures.len(), lines.join("\n"))
}

/// 원본 `describeCompactionCandidateFailures`: 후보 사슬이 전부 실패했을 때의 오류 문구
/// (첫 실패를 앞세우고 후보마다 한 줄씩 늘어놓는다). `failures`는 `(provider/id, 오류 문구)` 순서쌍.
pub fn describe_compaction_candidate_failures(failures: &[(String, String)]) -> String {
    let Some(first) = failures.first() else {
        return "Compaction failed: no candidate failure details available.".into();
    };
    let first_message = sanitize_compaction_candidate_failure_message(&first.1);
    let lines: Vec<String> = failures.iter().map(|(model, message)| format!("  {model}: {}", sanitize_compaction_candidate_failure_message(message))).collect();
    format!("{first_message} ({}); {} compaction candidates failed:\n{}", first.0, failures.len(), lines.join("\n"))
}
#[cfg(test)]
mod tests {
    use super::*;
    use gjc_core::{Api, AssistantContent, Message, UserContent, UserContentBlock, UserMessage};
    use serde_json::json;

    fn model() -> Model {
        gjc_core::Model {
            api: Api::AnthropicMessages,
            provider: "mock".into(),
            id: "m".into(),
            name: "m".into(),
            base_url: String::new(),
            reasoning: false,
            input: vec!["text".into()],
            cost: Default::default(),
            context_window: 200_000,
            max_tokens: 8_000,
            max_tokens_configured: false,
            headers: Default::default(),
            compat: Value::Null,
            thinking: None,
            wire_model_id: None,
            apply_patch_tool_type: None, is_oauth: false, long_context_pricing: None, cache_retention: None, stream_idle_timeout_ms: None, request_transform: None, context_promotion_target: None,
        }
    }

    fn failed(err: &str) -> AssistantMessage {
        let mut m = AssistantMessage::empty("anthropic-messages", "mock", "m");
        m.stop_reason = StopReason::Error;
        m.error_message = Some(err.into());
        m
    }

    #[test]
    fn 관리형_시도는_재시도_가능한_전송_사실이_있을_때만_버린다() {
        // 전송 사실이 없으면(SSE 산문 오류·CPA 종결 오류) 원본 agent-loop은 시도를 커밋한다.
        assert!(!managed_retryable_failure(&failed("weird upstream thing")));
        let with = |facts: Value| {
            let mut m = failed("x");
            m.extra.insert("transportFailure".into(), facts);
            m
        };
        assert!(managed_retryable_failure(&with(json!({"status": 429}))));
        assert!(managed_retryable_failure(&with(json!({"status": 503}))));
        // 트리거가 other인 400과 금지(403)는 커밋 쪽이다.
        assert!(!managed_retryable_failure(&with(json!({"status": 400}))));
        assert!(!managed_retryable_failure(&with(json!({"status": 403}))));
        // 상태 없는 typed 과부하는 내용이 없을 때만 버린다.
        let mut overload = with(json!({"providerCode": SERVER_OVERLOADED_PROVIDER_CODE}));
        assert!(managed_retryable_failure(&overload));
        overload.content.push(AssistantContent::Text(gjc_core::TextContent { text: "half".into(), text_signature: None }));
        assert!(!managed_retryable_failure(&overload));
    }

    fn eval_ctx(attempt: u32) -> Eval {
        Eval {
            settings: RetrySettings::from_lookup(|_| None),
            legacy_configured: false,
            run_clean: true,
            scope_clean: true,
            attempt,
            cancelled: false,
            provider_retry_max_attempts: None,
            first_event_started_ms: None,
            now_ms: 100_000,
            context_window: 200_000,
        }
    }

    #[test]
    fn 지터는_지수에_상한을_씌워_바닥으로_내린다() {
        // base*2^(k-1): k=3이면 400. rand는 [0,1)만 곱한다.
        assert_eq!(capped_exponential_full_jitter(100, 1000, 3, 0.5), 200);
        assert_eq!(capped_exponential_full_jitter(100, 1000, 3, 0.999), 399);
        // 상한: 지수가 max를 넘으면 max가 기준이다.
        assert_eq!(capped_exponential_full_jitter(2000, 300, 5, 1.0), 300);
        // max=0은 상한 없음.
        assert_eq!(capped_exponential_full_jitter(100, 0, 2, 0.5), 100);
    }

    #[test]
    fn 재시도_지연은_힌트가_있으면_max와_묶고_없으면_지터다() {
        assert_eq!(retry_delay_ms(100, 300, 2, Some(5000), 0.9), 300);
        assert_eq!(retry_delay_ms(100, 300, 2, Some(40), 0.9), 40);
        assert_eq!(retry_delay_ms(100, 300, 1, None, 0.5), 50);
    }

    #[test]
    fn 대기_힌트는_메시지_패턴_차례대로_읽는다() {
        let now = 1_000_000u64;
        assert_eq!(parse_retry_after_hint_from_message("boom retry-after-ms=1500", now), Some(1500));
        assert_eq!(parse_retry_after_hint_from_message("boom retry-after=2", now), Some(2000));
        assert_eq!(parse_retry_after_hint_from_message("429 slow down x-ratelimit-reset-ms=250", now), Some(250));
        assert_eq!(parse_retry_after_hint_from_message("429 slow down x-ratelimit-reset=5", now), Some(5000));
        // 순서: retry-after-ms가 retry-after보다 앞선다(더 큰 쪽을 고르지 않는다).
        assert_eq!(parse_retry_after_hint_from_message("retry-after=9 retry-after-ms=100", now), Some(100));
        // 본문 문구(원본 extractRetryHint의 body 갈래).
        assert_eq!(parse_retry_after_hint_from_message("Your quota will reset after 1h2m3s", now), Some(3_723_000));
        assert_eq!(parse_retry_after_hint_from_message("\"retryDelay\": \"1.5s\"", now), Some(1500));
        assert_eq!(parse_retry_after_hint_from_message("Please retry in 250ms", now), Some(250));
        assert_eq!(parse_retry_after_hint_from_message("plain error", now), None);
    }

    #[test]
    fn 분류는_과부하·종결·첫이벤트·빈응답을_가른다() {
        let m = model();
        assert_eq!(classify_error_for_retry(&failed("the service is overloaded"), &m, 200_000, false), Class::Transient);
        assert_eq!(classify_error_for_retry(&failed("invalid api key"), &m, 200_000, false), Class::Terminal);
        assert_eq!(classify_error_for_retry(&failed("usage limit reached"), &m, 200_000, false), Class::UsageLimit);
        // FET 문구는 ollama-chat에서만 first_event_timeout, 그 밖은 일시 오류(timed out 포함).
        assert_eq!(classify_error_for_retry(&failed("stream timed out while waiting for the first event"), &m, 200_000, false), Class::Transient);
        let mut om = model();
        om.api = Api::OllamaChat;
        assert_eq!(classify_error_for_retry(&failed("stream timed out while waiting for the first event"), &om, 200_000, false), Class::FirstEventTimeout);
        assert_eq!(classify_error_for_retry(&failed("totally weird"), &m, 200_000, false), Class::Unknown);
    }

    #[test]
    fn 빈응답은_typed_code로_분류된다() {
        let mut a = failed("Provider returned an empty response with zero token usage");
        a.extra.insert("transportFailure".into(), json!({"kind": "transport", "providerCode": "empty_response"}));
        assert_eq!(classify_error_for_retry(&a, &model(), 200_000, false), Class::EmptyResponse);
    }

    #[test]
    fn evaluate의_기본경로는_명시_상태가_있으면_닫는다() {
        // bare 기본 경로: 구조화된 오류 사실(errorStatus)이 있으면 메시지 문구로는 열리지 않는다.
        let mut a = failed("503 upstream");
        a.error_status = Some(503);
        let d = evaluate(&a, &model(), &eval_ctx(0), &mut |_, _| CredentialMark::Unchanged);
        assert!(matches!(d.outcome, Outcome::NoRetry));
        // legacy 설정이 있으면 같은 메시지는 server 트리거로 열린다(일시 오류 → 무제한).
        let mut ctx = eval_ctx(0);
        ctx.legacy_configured = true;
        let d = evaluate(&a, &model(), &ctx, &mut |_, _| CredentialMark::Unchanged);
        match d.outcome {
            Outcome::Retry { attempt, max_attempts, unbounded, retry_after_ms } => {
                assert_eq!(attempt, 1);
                assert_eq!(max_attempts, 3);
                assert!(unbounded);
                assert_eq!(retry_after_ms, None);
            }
            other => panic!("재시도여야 합니다: {other:?}"),
        }
    }

    #[test]
    fn typed_첫이벤트_타임아웃은_기본경로에서도_연다() {
        let mut a = failed("OpenAI completions stream timed out while waiting for the first event");
        a.extra.insert("transportFailure".into(), json!({"kind": "transport", "providerCode": "stream_first_event_timeout"}));
        let d = evaluate(&a, &model(), &eval_ctx(0), &mut |_, _| CredentialMark::Unchanged);
        match d.outcome {
            Outcome::Retry { attempt, max_attempts, unbounded, .. } => {
                assert_eq!(attempt, 1);
                assert_eq!(max_attempts, 4); // FET는 maxRetries+1까지.
                assert!(!unbounded);
            }
            other => panic!("재시도여야 합니다: {other:?}"),
        }
        assert!(d.start_first_event_timer);
        // 한도 소진: attempt=3이면 attempts_used=4 = 한도 → 소진 문구로 고친다.
        let mut ctx = eval_ctx(3);
        ctx.first_event_started_ms = Some(98_000);
        let d = evaluate(&a, &model(), &ctx, &mut |_, _| CredentialMark::Unchanged);
        match d.outcome {
            Outcome::Exhausted { rewritten: Some(text) } => {
                assert!(text.starts_with("First-event stream timeout exhausted after 4 attempts; waited 2000ms total: "), "{text}");
            }
            other => panic!("소진이어야 합니다: {other:?}"),
        }
        assert!(!d.start_first_event_timer);
    }

    #[test]
    fn 빈응답은_typed_code로_열린다() {
        let mut a = failed("Provider returned an empty response with zero token usage");
        a.extra.insert("transportFailure".into(), json!({"kind": "transport", "providerCode": "empty_response"}));
        let d = evaluate(&a, &model(), &eval_ctx(0), &mut |_, _| CredentialMark::Unchanged);
        match d.outcome {
            Outcome::Retry { attempt, unbounded, .. } => {
                assert_eq!(attempt, 1);
                assert!(!unbounded);
            }
            other => panic!("재시도여야 합니다: {other:?}"),
        }
    }

    #[test]
    fn 꼬리_자르기는_실패한_assistant_한_덩어리만_뗀다() {
        let user = |t: &str| Message::User(UserMessage { provider_payload: None, content: UserContent::Text(t.into()), attribution: None, timestamp: 0, custom: None, synthetic: None });
        let ok = || {
            let mut a = AssistantMessage::empty("anthropic-messages", "p", "m");
            a.stop_reason = StopReason::Stop;
            a.content = vec![AssistantContent::Text(gjc_core::TextContent { text: "ok".into(), text_signature: None })];
            Message::Assistant(a)
        };
        let bad = || Message::Assistant(failed("boom"));
        let mut msgs = vec![user("a"), bad(), bad()];
        strip_failed_assistant_tail(&mut msgs);
        assert_eq!(msgs.len(), 1);
        // 호출 시점에는 끝 assistant가 실패다(원본 `slice(0, end)`의 계약): 성공한 앞 응답은 남고 실패한 꼬리만 뗀다.
        let mut msgs = vec![user("a"), ok(), bad(), bad()];
        strip_failed_assistant_tail(&mut msgs);
        assert_eq!(msgs.len(), 2);
        assert!(matches!(msgs.last(), Some(Message::Assistant(a)) if a.stop_reason == StopReason::Stop));
        // 도구 결과 꼬리는 자르지 않는다.
        let mut msgs = vec![user("a"), bad()];
        msgs.push(Message::ToolResult(gjc_core::ToolResultMessage { tool_call_id: "t".into(), tool_name: "read".into(), content: vec![UserContentBlock::text("x")], details: None, is_error: false, timestamp: 0 }));
        strip_failed_assistant_tail(&mut msgs);
        assert_eq!(msgs.len(), 3);
    }

    #[test]
    fn 종결_분류는_재시도_후보가_아니다() {
        let m = model();
        assert!(!is_retryable_error(&failed("invalid api key"), &m, 200_000, true, false));
        assert!(is_retryable_error(&failed("service unavailable"), &m, 200_000, true, false));
    }

    #[test]
    fn 옛_안전_중단_문구는_종결이다() {
        // 원본 `isLegacyProviderSafetyStopMessage`: 전체가 그 문구일 때만(끝의 공백은 허용) 종결로 본다.
        let m = model();
        assert!(LEGACY_PROVIDER_SAFETY_STOP.is_some());
        for text in ["refusal", "Refusal (policy): no", "content flagged by safety filters ", "provider finish_reason: content_filter"] {
            assert!(!is_retryable_error(&failed(text), &m, 200_000, true, false), "{text}");
        }
        assert!(is_retryable_error(&failed("refusal\nservice unavailable"), &m, 200_000, true, false));
    }
    #[test]
    fn 압축_인증_실패_판정() {
        assert!(is_compaction_auth_failure("Summarization failed: 503 auth_unavailable: no auth available"));
        assert!(is_compaction_auth_failure("Summarization failed: AUTH_UNAVAILABLE"));
        // 스트림 스톨·첫 이벤트 타임아웃은 인증 실패로 오인하지 않는다.
        assert!(!is_compaction_auth_failure("stream stalled while waiting for the next event: no auth available"));
        assert!(!is_compaction_auth_failure("Anthropic stream timed out while waiting for the first event"));
        assert!(!is_compaction_auth_failure("Summarization failed: 500 internal error"));
    }

    #[test]
    fn 압축_제공자_종결_타임아웃() {
        assert!(is_terminal_provider_compaction_timeout(
            "kimi-code",
            "openai-completions",
            "Summarization failed: OpenAI completions stream timed out while waiting for the first event"
        ));
        assert!(is_terminal_provider_compaction_timeout(
            "kimi-code",
            "anthropic-messages",
            "Turn prefix summarization failed: Anthropic stream timed out while waiting for the first event"
        ));
        // 다른 프로바이더의 같은 문구는 종결 판정이 아니다.
        assert!(!is_terminal_provider_compaction_timeout(
            "openai",
            "openai-completions",
            "Summarization failed: OpenAI completions stream timed out while waiting for the first event"
        ));
        for t in alibaba_fet_messages("openai-completions") {
            let msg = format!("Summarization failed: {t}");
            assert!(is_terminal_provider_compaction_timeout("alibaba-token-plan", "openai-completions", &msg), "{msg}");
        }
        assert!(!is_terminal_provider_compaction_timeout("alibaba-token-plan", "bedrock-converse-stream", "Summarization failed: Provider stream timed out while waiting for the first event"));
    }

    #[test]
    fn 압축_재시도_지연은_힌트와_지수의_큰_값을_묶는다() {
        // compactionRetryDelay: 지터 없이 max(base*2^attempt, hint)를 maxDelay로 묶는다.
        assert_eq!(compaction_retry_delay_ms(40, 300_000, 0, None), 40);
        assert_eq!(compaction_retry_delay_ms(40, 300_000, 2, None), 160);
        assert_eq!(compaction_retry_delay_ms(40, 300_000, 0, Some(1_000)), 1_000, "힌트가 지수보다 크면 힌트");
        assert_eq!(compaction_retry_delay_ms(40, 100, 3, Some(500)), 100, "상한으로 묶인다");
        assert_eq!(compaction_retry_delay_ms(40, 0, 3, Some(5_000)), 5_000, "상한 0은 묶지 않는다");
    }

    #[test]
    fn 압축_후보_실패_문구() {
        let failures = vec![
            ("p1/m1".to_string(), "Summarization failed: 503".to_string()),
            ("p2/m2".to_string(), "Summarization failed: no auth available".to_string()),
        ];
        let out = describe_compaction_candidate_failures(&failures);
        assert!(out.starts_with("Summarization failed: 503 (p1/m1); 2 compaction candidates failed:\n"), "{out}");
        assert!(out.contains("\n  p1/m1: Summarization failed: 503\n  p2/m2: Summarization failed: no auth available"), "{out}");
        // URL은 가린다.
        let failures = vec![
            ("p1/m1".to_string(), "get https://secret.example/x".to_string()),
            ("p2/m2".to_string(), "b".to_string()),
        ];
        let out = describe_compaction_candidate_failures(&failures);
        assert!(!out.contains("secret.example"), "{out}");
        assert!(out.contains("[redacted URL]"), "{out}");
        assert_eq!(describe_compaction_candidate_failures(&[]), "Compaction failed: no candidate failure details available.");
    }

    #[test]
    fn clean_reason은_자격_냄새를_걷고_길이를_자른다() {
        assert_eq!(clean_reason("plain failure"), Some("plain failure".into()));
        assert_eq!(clean_reason("api_key=sk-123 failed"), Some("Credential diagnostic unavailable.".into()));
        assert_eq!(clean_reason("No credential with id=42"), Some("No credential with id=42".into()));
        assert_eq!(clean_reason("Bearer abc.def done"), Some("Bearer [redacted] done".into()));
        assert_eq!(clean_reason("see https://u:p@h.example/path?q=1"), Some("see https://[redacted]@h.example/path".into()));
        let long = "x".repeat(300);
        assert_eq!(clean_reason(&long).map(|s| s.len()), Some(256), "256자로 자른다");
        assert_eq!(clean_reason("   "), None);
        assert_eq!(sanitize_compaction_candidate_failure_message("Bearer abc"), "Bearer [credential details withheld]");
        assert_eq!(sanitize_compaction_candidate_failure_message("   "), "Compaction candidate failed.");
        // #8222: multi-line JSON errors survive scrubbed instead of collapsing to "Credential diagnostic unavailable."
        let multiline = "HTTP 503 ServiceUnavailableException\n{\"error\":\"overloaded\",\"detail\":\"523041 tokens > 500000\"}";
        let scrubbed = sanitize_compaction_candidate_failure_message(multiline);
        assert!(scrubbed.contains("ServiceUnavailableException"), "{scrubbed}");
        assert!(scrubbed.contains("523041 tokens > 500000"), "{scrubbed}");
        assert!(!scrubbed.contains("Credential diagnostic unavailable"), "{scrubbed}");
        // Configured custom keys of any shape/length are withheld even when split by zero-width/bidi controls.
        let bidi_echo = "Rejected custom value AB\u{200b}CD-EFGH";
        assert_eq!(
            sanitize_compaction_candidate_failure_message_with_credentials(bidi_echo, &["ABCD-EFGH"]),
            "Rejected custom value [credential details withheld]"
        );
        // Paths (POSIX + Windows with spaces) and JSON-escaped URLs are scrubbed.
        let with_paths = r#"Error at "C:\Users\Alice Smith\secret.txt" and "/opt/Private Workspace/notes.txt" via https:\/\/proxy.local\/v1"#;
        let scrubbed_paths = sanitize_compaction_candidate_failure_message(with_paths);
        assert!(!scrubbed_paths.contains("Alice Smith"), "{scrubbed_paths}");
        assert!(!scrubbed_paths.contains("Private Workspace"), "{scrubbed_paths}");
        assert!(!scrubbed_paths.contains("proxy.local"), "{scrubbed_paths}");
        assert!(scrubbed_paths.contains("[redacted URL]"), "{scrubbed_paths}");
        // Concurrency wait tracker: Retry-After exceeding budget records deadline and forces advance.
        let mut tracker = ConcurrencyWaitTracker::default();
        assert_eq!(tracker.next_wait_with_rand("p/m", 10_000, Some(2_000), 0.5, 1_000), ConcurrencyWaitDecision::Wait(2_500));
        assert_eq!(tracker.next_wait_with_rand("p/m", 10_000, Some(0), 0.5, 1_500), ConcurrencyWaitDecision::Wait(1_000));
        assert_eq!(tracker.next_wait_with_rand("p/m", 10_000, Some(20_000), 0.5, 2_000), ConcurrencyWaitDecision::ForceAdvance);
        assert!(tracker.is_before_retry_after_deadline("p/m", 21_999));
        assert!(!tracker.is_before_retry_after_deadline("p/m", 22_000));
        // Sub-1s remaining budget exits instead of bursting.
        assert_eq!(tracker.next_wait_with_rand("p/m", 10_000, None, 0.5, 10_500), ConcurrencyWaitDecision::Exhausted);
    }

    #[test]
    fn 모델_교체_사유_문구() {
        assert_eq!(compaction_failure_reason("503 auth_unavailable"), "candidate credentials unavailable");
        assert_eq!(compaction_failure_reason("stream stalled while waiting for the next event"), "SSE stream stalled while waiting for the next event");
        assert_eq!(compaction_failure_reason("timed out while waiting for the first event"), "SSE stream timed out while waiting for the first event");
        let long = "x".repeat(200);
        assert_eq!(compaction_failure_reason(&long).len(), 160);
        assert!(compaction_failure_reason(&long).ends_with("..."));
    }

    fn managed_ctx() -> ManagedEval {
        ManagedEval {
            scope_clean: true,
            run_clean: true,
            retry_attempt: 0,
            cancelled: false,
            provider_retry_max_attempts: None,
            provider_attempt_count: 0,
            context_window: 200_000,
            now_ms: 1_000_000,
            base_delay_ms: 100,
            max_delay_ms: 300,
            circuit_cooldown_ms: 60_000,
            circuit_max_cooldown_ms: 1_800_000,
            rand: 0.5,
        }
    }

    #[test]
    fn 사슬은_항목_예산을_다_쓰면_다음으로_진행하고_끝에서_소진한다() {
        let mut chain = FallbackChain::new(vec!["mock/m".into(), "mock/m2".into()], 3);
        // 첫 항목: 시도 충전 2번은 retry, 3번째 실패가 advance.
        chain.on_attempt_started();
        assert_eq!(chain.on_attempt_failure(TriggerClass::Server, "e"), "retry");
        chain.on_attempt_started();
        assert_eq!(chain.on_attempt_failure(TriggerClass::Server, "e"), "retry");
        chain.on_attempt_started();
        assert_eq!(chain.on_attempt_failure(TriggerClass::Server, "e"), "advance");
        assert_eq!(chain.current_selector(), Some("mock/m2"));
        assert_eq!(chain.attempts_used(), 0);
        // 두 번째 항목도 3번 실패하면 끝 항목을 지나 소진.
        for expected in ["retry", "retry", "exhausted"] {
            chain.on_attempt_started();
            assert_eq!(chain.on_attempt_failure(TriggerClass::Server, "e"), expected);
        }
        assert!(chain.is_exhausted());
        // 소진 문구는 시도 로그를 핀다(원본 `#fallbackExhaustionError`).
        let err = chain.exhaustion_error();
        assert!(err.contains("Model fallback chain exhausted;"), "{err}");
        assert!(err.contains("mock/m (e)") && err.contains("mock/m2 (e)"), "{err}");
    }

    #[test]
    fn 서킷은_연속_열림마다_쿨다운을_두_배로_늘리고_상한을_묶는다() {
        let mut circuits = SelectorCircuits::default();
        // 1번째: base*1, 2번째: base*2, 상한은 max(base,max)다.
        circuits.open_circuit("mock/m", 1000, 4000, 0, None);
        assert!(circuits.is_circuit_open("mock/m", "s", 500));
        assert!(!circuits.is_circuit_open("mock/m", "s", 1500));
        circuits.open_circuit("mock/m", 1000, 4000, 0, None);
        assert!(circuits.is_circuit_open("mock/m", "s", 1500));
        // 쿨다운이 지나면 조사 소유자에게는 열리지 않은 것으로 본다(하프오픈 리스).
        assert!(!circuits.is_circuit_open("mock/m", "owner", 5000));
        assert!(circuits.is_circuit_open("mock/m", "other", 5000));
        // 하프오픈 신고(소유자 자신은 이미 리스를 잡았다).
        assert!(circuits.is_circuit_half_open("mock/m", 5000 + CIRCUIT_PROBE_LEASE_MS));
        circuits.close_circuit("mock/m");
        assert!(!circuits.is_circuit_open("mock/m", "s", 0));
    }

    #[test]
    fn 관리형_판정은_일시_오류를_같은_모델_재시도로_돌린다() {
        let m = model();
        let mut chain = FallbackChain::new(vec!["mock/m".into(), "mock/m2".into()], 3);
        let mut circuits = SelectorCircuits::default();
        chain.on_attempt_started();
        let decision = evaluate_managed(&failed("the service is overloaded"), &m, &managed_ctx(), &mut chain, &mut circuits);
        let ManagedVerdict::Retry { attempt, delay_ms, .. } = decision.verdict else { panic!("{:?}", decision.verdict) };
        assert_eq!(attempt, 1);
        assert!(delay_ms <= 300);
        // 재시도 갈래는 서킷을 열지 않는다.
        assert!(!circuits.is_circuit_open("mock/m", "s", 0));
    }

    #[test]
    fn 관리형_판정은_항목_예산을_다_쓰면_다음_셀렉터로_진행하고_서킷을_연다() {
        let m = model();
        let mut chain = FallbackChain::new(vec!["mock/m".into(), "mock/m2".into()], 1);
        let mut circuits = SelectorCircuits::default();
        chain.on_attempt_started();
        let decision = evaluate_managed(&failed("the service is overloaded"), &m, &managed_ctx(), &mut chain, &mut circuits);
        let ManagedVerdict::Advance { trigger, failed_selector, .. } = decision.verdict else { panic!("{:?}", decision.verdict) };
        assert_eq!(failed_selector, "mock/m");
        assert!(matches!(trigger, TriggerClass::Server));
        assert!(circuits.is_circuit_open("mock/m", "s", 0), "실패한 셀렉터는 서킷이 연다");
        assert_eq!(chain.current_selector(), Some("mock/m2"));
    }

    #[test]
    fn 관리형_판정은_트리거_없는_오류를_버림_종결로_돌린다() {
        let m = model();
        let mut chain = FallbackChain::new(vec!["mock/m".into(), "mock/m2".into()], 3);
        let mut circuits = SelectorCircuits::default();
        chain.on_attempt_started();
        // h2 리셋 사실만 있는 실패는 재시도 후보지만 트리거가 없다(원본 `#fallbackTriggerFor`의 undefined 갈래).
        let mut msg = failed("stream reset");
        msg.extra.insert("transportFailure".into(), json!({"kind": "transport", "http2RstCode": 7}));
        let decision = evaluate_managed(&msg, &m, &managed_ctx(), &mut chain, &mut circuits);
        let ManagedVerdict::TerminalDiscarded { error_message } = decision.verdict else { panic!("{:?}", decision.verdict) };
        assert_eq!(error_message, "stream reset");
        // 분류상 종결 메시지는 트랜잭션 밖으로 그대로 나간다(실제 응답 커밋).
        let msg = failed("invalid api key");
        assert_eq!(evaluate_managed(&msg, &m, &managed_ctx(), &mut chain, &mut circuits).verdict, ManagedVerdict::Terminal);
    }

    #[test]
    fn 해석_진행은_서킷_열린_비마지막_항목을_건너뛴다() {
        let mut chain = FallbackChain::new(vec!["mock/m".into(), "mock/m2".into(), "mock/m3".into()], 3);
        let mut circuits = SelectorCircuits::default();
        circuits.open_circuit("mock/m", 60_000, 100_000, 0, None);
        chain.tried.push(FallbackFailure { selector: "mock/m".into(), trigger_class: TriggerClass::Server, reason: "e".into() });
        chain.active_index = 1;
        let resolved = resolve_advance(&mut chain, &mut circuits, "s", 1000, |sel| {
            let (auth, key) = (true, Some("k".to_string()));
            let mut m = model();
            m.id = sel.rsplit('/').next().unwrap_or_default().to_string();
            Some((auth, m, key))
        })
        .unwrap();
        assert_eq!(resolved.to, "mock/m2");
        assert_eq!(resolved.from, "mock/m");
        assert!(resolved.moved);
        // 마지막 항목은 서킷이 열려 있어도 조사한다(전부 열린 사슬은 거절이 아니라 조사다).
        chain.active_index = 2;
        circuits.open_circuit("mock/m3", 60_000, 100_000, 0, None);
        let resolved = resolve_advance(&mut chain, &mut circuits, "s", 1000, |sel| {
            let mut m = model();
            m.id = sel.rsplit('/').next().unwrap_or_default().to_string();
            Some((true, m, None))
        });
        assert_eq!(resolved.map(|r| r.to), Some("mock/m3".into()));
    }

    #[test]
    fn 이스케이프_소진은_한_번만_청구하고_소진_모델을_건너뛴다() {
        let mut chain = FallbackChain::new(vec!["mock/m".into(), "mock/m2".into(), "mock/m".into(), "mock/m3".into()], 3);
        let mut circuits = SelectorCircuits::default();
        let resolve = |sel: &str| {
            let mut m = model();
            m.id = sel.rsplit('/').next().unwrap_or_default().to_string();
            Some((true, m, None))
        };
        let mut m = model();
        m.id = "m".into();
        chain.mark_escaped_exhausted(&m);
        // 옮기지 않는 기록: 다음 항목이 남았는지만 알리고, 시도 수는 한도까지 채운다.
        assert!(chain.record_escaped_arguments_failure("esc", false));
        assert_eq!(chain.active_index(), 0);
        assert_eq!(chain.attempts_used(), 3);
        assert_eq!(chain.tried().len(), 1);
        assert_eq!(chain.tried()[0].trigger_class, TriggerClass::Unknown);
        assert_eq!(chain.advance(), "advance");
        let resolved = resolve_advance(&mut chain, &mut circuits, "s", 1000, resolve).unwrap();
        assert_eq!(resolved.to, "mock/m2");
        // 사슬에 다시 나온 소진 모델은 건너뛴다.
        chain.advance();
        let resolved = resolve_advance(&mut chain, &mut circuits, "s", 1000, resolve).unwrap();
        assert_eq!(resolved.to, "mock/m3");
        assert_eq!(chain.skips().to_vec(), vec![("mock/m".to_string(), "escaped_non_ascii_model_exhausted".to_string())]);
        // 마지막 항목이면 다음이 없다. 새 턴에 비우면 다시 고를 수 있다.
        assert!(!chain.record_escaped_arguments_failure("esc", false));
        chain.clear_escaped_exhausted();
        chain.reset_for_new_turn();
        assert_eq!(resolve_advance(&mut chain, &mut circuits, "s", 1000, resolve).map(|r| r.to), Some("mock/m".into()));
    }

    #[test]
    fn 턴_시작_해석은_시드하고_움직였을_때만_알린다() {
        let mut chain = FallbackChain::new(vec!["mock/m".into(), "mock/m2".into()], 3);
        let mut circuits = SelectorCircuits::default();
        circuits.open_circuit("mock/m", 60_000, 100_000, 0, None);
        let resolved = ensure_resolution(&mut chain, &mut circuits, "s", 1000, |sel| {
            let mut m = model();
            m.id = sel.rsplit('/').next().unwrap_or_default().to_string();
            Some((true, m, None))
        })
        .unwrap();
        assert_eq!(resolved.active_index, 1);
        assert!(resolved.moved, "머리를 건너뛰었으니 resolution 이벤트를 낸다");
        // 건너뜀 로그는 사슬에 시드된다(소진 문구의 models skipped 자리).
        assert_eq!(chain.skips(), &[("mock/m".to_string(), "circuit_open".to_string())]);
    }

    fn rate_limited() -> AssistantMessage {
        let mut a = failed("429 Rate limit reached for requests");
        a.error_status = Some(429);
        a
    }

    #[test]
    fn 자격을_옮기면_재시도_예산과_기본_게이트를_넘어_바로_다시_보낸다() {
        let mut calls = Vec::new();
        // 재시도 예산(기본 3)을 다 쓴 뒤라도 새 자격이면 다시 보낸다.
        let d = evaluate(&rate_limited(), &model(), &eval_ctx(5), &mut |class, hint| {
            calls.push((class, hint));
            CredentialMark::Rotated
        });
        assert_eq!(calls, vec![(TriggerClass::RateLimit, None)]);
        assert!(d.credential_rotated);
        assert!(matches!(d.outcome, Outcome::Retry { attempt: 6, retry_after_ms: Some(0), .. }), "{:?}", d.outcome);
    }

    #[test]
    fn 자격이_다하면_다시_보내지_않고_풀리는_시각을_돌려준다() {
        let d = evaluate(&rate_limited(), &model(), &eval_ctx(0), &mut |_, _| CredentialMark::Exhausted(Some(1_700_000_000_123)));
        assert_eq!(d.outcome, Outcome::NoRetry);
        assert!(!d.credential_rotated);
        assert_eq!(d.quota_retryable_at_ms, Some(1_700_000_000_123));
        // 회전 못 함(고정 자격): 기본 게이트대로 다시 보내지 않고 시각도 없다.
        let d = evaluate(&rate_limited(), &model(), &eval_ctx(0), &mut |_, _| CredentialMark::Unchanged);
        assert_eq!(d.outcome, Outcome::NoRetry);
        assert_eq!(d.quota_retryable_at_ms, None);
    }

    #[test]
    fn 보이는_내용이_있는_실패는_자격을_건드리지_않는다() {
        let mut a = rate_limited();
        a.content.push(AssistantContent::Text(gjc_core::TextContent { text: "half".into(), text_signature: None }));
        let mut called = false;
        let d = evaluate(&a, &model(), &eval_ctx(0), &mut |_, _| {
            called = true;
            CredentialMark::Rotated
        });
        assert!(!called);
        assert_eq!(d.outcome, Outcome::NoRetry);
    }

    #[test]
    fn 재시도_시각_힌트는_한_번만_붙는다() {
        assert_eq!(attach_retryable_at_hint(Some("boom "), 1_700_000_000_123), "boom; retryable at 2023-11-14T22:13:20.123Z");
        assert_eq!(attach_retryable_at_hint(Some("x; retryable at 2020"), 5), "x; retryable at 2020");
        assert_eq!(attach_retryable_at_hint(None, 0), "retryable at 1970-01-01T00:00:00.000Z");
    }
}

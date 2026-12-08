//! 프로바이더 스트리밍(Anthropic Messages, OpenAI Chat Completions, OpenAI Responses).
//!
//! 미구현(범위 밖): 에이전트 루프(§3), OAuth, codex/cursor 등 나머지 프로바이더(bedrock·google-generative-ai·google-vertex는 각자의 스트림 함수 `bedrock.rs`·`google.rs`가 처리한다; google-gemini-cli는 없다), 프로바이더별 특이 동작
//! (Copilot 동적 헤더, Azure 변형, 서비스 티어 등), `onPayload`/`onResponse` 훅, 폴백 매니저, 스트림 재시도 중 SDK 수준 세부 정책.
//! 스트림 감시 시간과 진행 판정은 [`stream_watchdog`]에 있다.
//!
//! 공개 API는 [`stream`]이다. 모든 실패(HTTP, 전송, 취소, 유휴 타임아웃, 키 누락)는 패닉이나 `Err`가 아니라
//! 종결 `Error` 이벤트로 끝난다.

pub mod anthropic;
mod anthropic_recovery;
pub mod antigravity_acp;
pub mod claude_code;
pub mod azure;
pub mod codex;
pub mod anthropic_schema;
pub mod aws_credentials;
pub mod aws_eventstream;
pub mod aws_sigv4;
pub mod bedrock;
pub mod common;
pub mod credential_id;
pub mod loopback_transport;
pub mod model_pricing;
pub mod composer_discipline;
pub mod google;
pub mod grammar;
pub mod google_auth;
pub mod grok_build;
pub mod http_error;
pub mod ollama;
pub mod oauth;
pub mod openai_completions;
pub mod openai_responses;
pub mod provider_auth_catalog;
pub mod provider_presets;
pub mod remote_compaction;
mod responses_history;
pub mod thinking_loop;
pub use bedrock::extract_retry_hint;
pub use responses_history::is_known_provider;
/// JSC `JSON.parse` 오류 문구(`JSON Parse error: …`). 받아들이는 입력이면 `None`.
pub use jsc_json::parse_error as jsc_parse_error;
pub mod overflow;
pub mod partial_json;
pub mod stream_filters;
pub mod model_family;
pub mod tool_choice;
pub mod unicode_escape;
pub mod zcode;
pub mod retry;
pub mod session_retry;
pub mod sse;
mod stream_watchdog;
pub mod strict_schema;
mod jsc_json;
mod tool_wire;
pub mod transform;

#[cfg(test)]
mod testutil;

use bytes::Bytes;
use common::{Failure, RequestParts};
use futures::Stream;
use gjc_core::{
    Api, AssistantMessage, AssistantMessageEvent as E, Cancel, Context, ErrorReason, Model, StreamOptions, now_ms,
};
use retry::{
    DEFAULT_REQUEST_MAX_RETRIES, DEFAULT_STREAM_MAX_RETRIES, RetryDecision, backoff_delay_ms, decide_http_retry,
    is_retryable_message, resolve_retry_budget,
};
use serde_json::{Map, Value, json};
use sse::SseParser;
use std::pin::Pin;
use std::time::Duration;

/// 이벤트 스트림. 마지막 이벤트는 항상 `Done` 또는 `Error` 하나다.
pub type EventStream = Pin<Box<dyn Stream<Item = AssistantMessageEvent> + Send>>;

use gjc_core::AssistantMessageEvent;

const FAR_FUTURE: Duration = Duration::from_secs(315_360_000);

/// 연결 재사용, gzip, 연결 타임아웃을 갖춘 기본 HTTP 클라이언트. 스트림이 길게 열리므로 전체 요청 타임아웃은 두지 않는다.
///
/// 원본과 다른 점: 원본의 `user-agent`는 번들된 JS SDK의 것(`zr/JS 0.94.0`, `ve/JS 6.49.0`)이다. 여기서는 자기 이름을 보낸다.
/// `user-agent`가 없는 요청을 막는 게이트웨이가 있어 비워 두지 않는다.
pub fn default_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(concat!("gjcn/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_nodelay(true)
        .gzip(true)
        // 원본(Bun)처럼 `NODE_TLS_REJECT_UNAUTHORIZED=0`이면 인증서를 검증하지 않는다(모의 서버·사설 프록시 시험용).
        .danger_accept_invalid_certs(std::env::var("NODE_TLS_REJECT_UNAUTHORIZED").is_ok_and(|v| v == "0"))
        .build()
        .unwrap_or_default()
}

/// 모델이 추론 강도(thinking 단계) 제어를 받는가(원본 `modelSupportsReasoningControl`, `model-thinking.ts:299-331`).
/// `reasoning`이 참이어도 completions는 `compat.supportsReasoningEffort`나 확인해 둔 주소가 있어야 하고, Responses도 같다.
/// MiniMax 직통 경로는 M3 스위치만 조절로 친다(M2.x는 늘 생각한다).
pub fn supports_reasoning_control(model: &Model) -> bool {
    if !model.reasoning {
        return false;
    }
    if let Some(mode) = model_family::minimax_thinking_mode(model) {
        return mode == model_family::MiniMaxThinkingMode::Toggle;
    }
    match model.api {
        gjc_core::Api::OpenAiCompletions => {
            let explicit = common::compat_bool(model, "supportsReasoningEffort");
            if explicit == Some(false) || (explicit != Some(true) && !openai_completions::is_audited_reasoning_transport(model)) {
                return false;
            }
            let compat = openai_completions::resolve_compat(model);
            compat.thinking_format != "openai" || compat.supports_reasoning_effort
        }
        gjc_core::Api::OpenAiResponses | gjc_core::Api::AzureOpenAiResponses | gjc_core::Api::OpenAiCodexResponses => openai_responses::supports_reasoning_control(model),
        gjc_core::Api::OllamaChat => true,
        // 원본 `modelSupportsReasoningControl`의 마지막 갈래: `reasoning` 그대로(위에서 이미 참).
        gjc_core::Api::BedrockConverseStream => true,
        gjc_core::Api::GoogleGenerativeAi | gjc_core::Api::GoogleVertex => true,
        gjc_core::Api::AnthropicMessages => true,
        // 원본 `modelSupportsReasoningControl`은 모르는 api(`grok-cli-responses`)를 `reasoning` 그대로 본다(위에서 이미 참).
        gjc_core::Api::GrokCliResponses | gjc_core::Api::AntigravityAcp => true,
    }
}

/// 원본 `clampThinkingLevelForModel`(`model-thinking.ts:447-466`)의 Anthropic 갈래: `anthropic` 공급자의 Messages 모델은
/// 주소가 `https://api.anthropic.com`(포트 무관)일 때만 사고 단계를 받는다. 다른 주소(`ANTHROPIC_BASE_URL`·models.yml 재정의)면
/// 요청한 단계가 모두 사라져 요청에 thinking이 실리지 않고 상태 줄에도 단계가 보이지 않는다. 다른 공급자·API는 늘 참이다.
pub fn reasoning_endpoint_allowed(model: &Model) -> bool {
    if model.api != gjc_core::Api::AnthropicMessages || model.provider != "anthropic" {
        return true;
    }
    let base = if model.base_url.is_empty() { "https://api.anthropic.com" } else { model.base_url.as_str() };
    reqwest::Url::parse(base).is_ok_and(|u| u.scheme() == "https" && u.host_str() == Some("api.anthropic.com"))
}

/// 원본 `clampThinkingLevelForModel`의 앞 두 관문(추론 제어·Anthropic 주소)을 모두 통과하는가.
pub fn accepts_thinking_level(model: &Model) -> bool {
    supports_reasoning_control(model) && reasoning_endpoint_allowed(model)
}


/// 원본 `classifyContextOverflow(message, message.transportFailure, contextWindow)`: 메시지에 실린 전송 사실(상태·공급자 코드)이
/// 오류 문구보다 앞선다(세션의 압축·재시도 판정). `context_window`가 0이면 조용한 오버플로 검사는 건너뛴다.
pub fn classify_message_overflow(msg: &AssistantMessage, context_window: u64) -> bool {
    let facts = overflow::TransportFacts::from_message(msg);
    overflow::classify_context_overflow(msg, facts.as_ref(), Some(context_window))
}

/// 원본 `isContextOverflow(message, contextWindow)`: 전송 사실 없이 문구·사용량만 본다(print 모드의 종료 78 판정).
/// 그래서 401·429라도 문구가 초과 패턴이면 초과로 본다(2026-11-26 overflow_wording_probe 실측).
pub fn is_context_overflow(msg: &AssistantMessage, context_window: u64) -> bool {
    overflow::classify_context_overflow(msg, None, Some(context_window))
}

/// 원본 `isAnthropicFastModeUnsupportedError`: 모델이 `speed`를 받지 않는 400, fast 모드 사용 자격이 없는 429.
fn is_anthropic_fast_mode_unsupported(status: u16, text: &str) -> bool {
    let lower = text.to_lowercase();
    match status {
        400 => {
            lower.contains("invalid_request_error")
                && regex::Regex::new(r"\bspeed\b").is_ok_and(|r| r.is_match(&lower))
                && lower.contains("not support")
        }
        429 => lower.contains("rate_limit_error") && lower.contains("fast mode"),
        _ => false,
    }
}

/// 세 프로바이더 디코더를 하나로 묶는다.
enum Dec {
    Anthropic(anthropic::Decoder),
    /// 공급자 특례 거르개 상태가 커서 상자에 담는다.
    Completions(Box<openai_completions::Decoder>),
    Responses(openai_responses::Decoder),
}

impl Dec {
    fn new(model: &Model) -> Self {
        match model.api {
            Api::AnthropicMessages => Self::Anthropic(anthropic::Decoder::new(model)),
            Api::OpenAiCompletions => Self::Completions(Box::new(openai_completions::Decoder::new(model))),
            Api::OpenAiResponses | Api::AzureOpenAiResponses | Api::OpenAiCodexResponses => Self::Responses(openai_responses::Decoder::new(model)),
            // `stream`이 먼저 `bedrock::stream`으로 보내므로 여기에 오지 않는다(eventstream 해석기는 SSE 디코더와 따로 있다).
            Api::BedrockConverseStream | Api::GoogleGenerativeAi | Api::GoogleVertex | Api::OllamaChat | Api::AntigravityAcp => unreachable!("별도 스트림 함수가 처리한다"),
            Api::GrokCliResponses => unreachable!("`stream`이 api를 openai-responses로 바꿔 부른다"),
        }
    }

    /// 요청 옵션을 아는 디코더(Anthropic OAuth의 도구 이름 접두 떼기·보낸 `service_tier`의 비용 배수·DSML/Venice 게이트).
    fn for_request(model: &Model, context: &Context, options: &StreamOptions, body: &Value) -> Self {
        let tier = body.get("service_tier").and_then(Value::as_str);
        match model.api {
            Api::AnthropicMessages => {
                let mut d = anthropic::Decoder::for_request(model, options).with_request_body(body);
                if gjc_core::model::resolve_service_tier(options.service_tier.as_deref(), &model.provider) == Some("priority") && body.get("speed").is_none() {
                    d.mark_priority_disabled();
                }
                Self::Anthropic(d)
            }
            Api::OpenAiCompletions => Self::Completions(Box::new(
                openai_completions::Decoder::new(model)
                    .with_request_tier(tier)
                    .with_request_context(context.tool_list(), body, options.tool_choice),
            )),
            Api::OpenAiResponses | Api::AzureOpenAiResponses | Api::OpenAiCodexResponses => Self::Responses(openai_responses::Decoder::new(model).with_request_tier(tier)),
            _ => Self::new(model),
        }
    }

    fn on_event(&mut self, sse: &sse::SseEvent) -> Vec<E> {
        match self {
            Self::Anthropic(d) => d.on_event(sse),
            Self::Completions(d) => d.on_event(sse),
            Self::Responses(d) => d.on_event(sse),
        }
    }

    /// 디코더가 스스로 요청을 끊기로 했는가(Completions 반복 감시의 창이 찼을 때).
    fn self_abort_requested(&self) -> bool {
        matches!(self, Self::Completions(d) if d.abort_requested())
    }

    /// Codex SSE 오류 이벤트로 끝났으면 (재시도 가능 여부, 공급자 코드).
    fn codex_error(&self) -> Option<(bool, Option<String>)> {
        match self {
            Self::Responses(d) => d.codex_error().cloned(),
            _ => None,
        }
    }

    fn finish(&mut self) -> Vec<E> {
        match self {
            Self::Anthropic(d) => d.finish(),
            Self::Completions(d) => d.finish(),
            Self::Responses(d) => d.finish(),
        }
    }

    fn fail(&mut self, f: Failure) -> Vec<E> {
        match self {
            Self::Anthropic(d) => d.fail(f),
            Self::Completions(d) => d.fail(f),
            Self::Responses(d) => d.fail(f),
        }
    }
}

/// 원본 `OPENAI_COMPLETIONS_NETWORK_ERROR_RETRY_MAX_RETRIES`·`_BASE_DELAY_MS`.
const NETWORK_ERROR_RETRY_MAX_RETRIES: u32 = 3;
/// 원본 `CODEX_MAX_RETRIES`·`CODEX_RETRY_DELAY_MS`.
const CODEX_MAX_RETRIES: u32 = 5;
const CODEX_RETRY_DELAY_MS: u64 = 500;
const NETWORK_ERROR_RETRY_BASE_DELAY_MS: u64 = 2000;

/// 보낸 본문의 도구 선택이 강제였는가. Anthropic은 원본 `isSentForcedAnthropicToolChoice`(`any`·`tool`),
/// 나머지는 `isForcedToolChoice`·`isForcedOpenAIResponsesToolChoice`(없음·`auto`·`none`이 아니면 강제)다.
fn sent_forced_tool_choice(api: Api, body: &Value) -> bool {
    match (api, body.get("tool_choice")) {
        (_, None | Some(Value::Null)) => false,
        (Api::AnthropicMessages, Some(choice)) => matches!(choice.get("type").and_then(Value::as_str), Some("any" | "tool")),
        (_, Some(Value::String(s))) => !s.is_empty() && s != "auto" && s != "none",
        (_, Some(Value::Bool(false))) => false,
        _ => true,
    }
}

fn build_request(model: &Model, context: &Context, options: &StreamOptions) -> Result<RequestParts, String> {
    Ok(match model.api {
        Api::AnthropicMessages => anthropic::build_request(model, context, options),
        Api::OpenAiCompletions => openai_completions::build_request(model, context, options),
        Api::OpenAiResponses => openai_responses::build_request(model, context, options),
        Api::AzureOpenAiResponses => return azure::build_request(model, context, options),
        Api::OpenAiCodexResponses => codex::build_request(model, context, options),
        Api::BedrockConverseStream | Api::GoogleGenerativeAi | Api::GoogleVertex | Api::OllamaChat | Api::AntigravityAcp => unreachable!("별도 스트림 함수가 처리한다"),
        Api::GrokCliResponses => unreachable!("`stream`이 api를 openai-responses로 바꿔 부른다"),
    })
}

fn has_auth_header(model: &Model, options: &StreamOptions) -> bool {
    model
        .headers
        .keys()
        .chain(options.headers.keys())
        .any(|k| k.eq_ignore_ascii_case("authorization") || k.eq_ignore_ascii_case("x-api-key"))
}

fn resolve_api_key(model: &Model, options: &StreamOptions) -> Option<String> {
    if let Some(k) = options.api_key.as_deref().filter(|k| !k.is_empty()) {
        return Some(k.to_string());
    }
    let var = match model.provider.as_str() {
        _ if model.api == Api::AzureOpenAiResponses => "AZURE_OPENAI_API_KEY",
        "anthropic" => "ANTHROPIC_API_KEY",
        "openai" => "OPENAI_API_KEY",
        _ => return None,
    };
    // 원본 `getEnvApiKey`는 `$credentialEnv`: 프로젝트 `.env` 층이 넣은 값은 자격증명으로 쓰지 않는다.
    gjc_core::startup_env::credential_var(var)
}

fn missing_key_message(model: &Model) -> String {
    match model.api {
        Api::AzureOpenAiResponses => {
            "Azure OpenAI API key is required. Set AZURE_OPENAI_API_KEY environment variable or pass it as an argument.".to_string()
        }
        Api::OpenAiCompletions | Api::OpenAiResponses | Api::OpenAiCodexResponses | Api::GrokCliResponses => {
            "OpenAI API key is required. Set OPENAI_API_KEY environment variable or pass it as an argument.".to_string()
        }
        Api::AnthropicMessages | Api::BedrockConverseStream | Api::GoogleGenerativeAi | Api::GoogleVertex | Api::OllamaChat | Api::AntigravityAcp => format!("No API key for provider: {}.", model.provider),
    }
}

/// 실패의 전송 사실(`transportFailure`)에 키를 덧붙인다(원본은 오류 객체에 속성을 더하고 `transportFailureFacts`가 읽는다).
fn attach_transport_facts<'a>(failure: &mut Failure, facts: impl IntoIterator<Item = (&'a str, Value)>) {
    let t = failure.transport.get_or_insert_with(|| json!({"kind": "transport"}));
    if let Some(o) = t.as_object_mut() {
        for (k, v) in facts {
            o.insert(k.to_string(), v);
        }
    }
}

/// 원본 `attachAnthropicGraceFailureFacts`: 사용자 주소의 큰 요청이 첫 진행 이벤트 전, 설정한 첫 이벤트 시간을 넘겨 실패하면
/// 유예 사실과 한 번 업로드 상한을 싣는다. 실었으면 공급자 재시도를 하지 않는다(`providerRetryAttempt + 1 >= 1`).
fn attach_grace_facts(failure: &mut Failure, watch: &stream_watchdog::Watchdog, is_anthropic: bool, endpoint_class: &str, request_bytes: usize, first_event_ms: Option<u64>) -> bool {
    let Some(timeout) = first_event_ms.filter(|ms| *ms > 0) else { return false };
    let elapsed = watch.elapsed_ms();
    if !is_anthropic || !watch.awaiting_first() || elapsed < timeout || endpoint_class != "custom" || request_bytes < stream_watchdog::ANTHROPIC_LARGE_REQUEST_BYTES {
        return false;
    }
    attach_transport_facts(
        failure,
        [
            ("requestBytes", json!(request_bytes)),
            ("firstEventElapsedMs", json!(elapsed)),
            ("firstEventTimeoutMs", json!(timeout)),
            ("endpointClass", json!(endpoint_class)),
            ("retryMaxAttempts", json!(1)),
        ],
    );
    true
}

fn watchdog_message(model: &Model, first: bool) -> String {
    let who = match model.api {
        Api::AnthropicMessages => "Anthropic",
        Api::OpenAiCompletions => "OpenAI completions",
        Api::OpenAiResponses => "OpenAI responses",
        Api::AzureOpenAiResponses => "Azure OpenAI responses",
        Api::OpenAiCodexResponses => "OpenAI Codex responses",
        Api::OllamaChat => "Ollama",
        Api::GrokCliResponses => "OpenAI responses",
        Api::BedrockConverseStream => "Bedrock",
        Api::GoogleGenerativeAi | Api::GoogleVertex => "Google",
        Api::AntigravityAcp => "Antigravity ACP",
    };
    if first {
        format!("{who} stream timed out while waiting for the first event")
    } else {
        format!("{who} stream stalled while waiting for the next event")
    }
}

/// HTTP 오류 응답을 `errorStatus` + `errorMessage`(`http_error` 모듈)로 바꾼다.
fn http_failure(request: &http_error::FailedRequest<'_>, status: u16, headers: &reqwest::header::HeaderMap, body: &str) -> Failure {
    if request.api == Api::OpenAiCodexResponses {
        return codex_http_failure(request, status, headers, body);
    }
    let message = http_error::http_error_message(request, status, headers, body, now_ms());
    let parsed: Option<Value> = serde_json::from_str(body.trim()).ok();
    let mut facts = Map::new();
    // 원본 `transportFailureFacts`(`ai/src/utils/fallback-transport.ts`)의 모양과 키 순서:
    // kind, status, providerCode, anthropicErrorType, openaiErrorCode. 오류 객체의 `error`는 SDK가 파싱한 본문 전체다.
    // 따라서 anthropicErrorType은 본문 최상위 `type`(Anthropic은 "error"), openaiErrorCode는 본문 최상위 `code`다.
    facts.insert("kind".into(), json!("transport"));
    facts.insert("status".into(), json!(status));
    let mut diagnostic = None;
    if let Some(v) = &parsed {
        let body_type = v.get("type").and_then(Value::as_str);
        let body_code = v.get("code").and_then(Value::as_str);
        if request.api == Api::AnthropicMessages {
            // `anthropicProviderDiagnosticFromError`: 직접 `type`(= 본문 error.type)과 중첩 코드가 쓰이고 상태는 그대로 쓴다.
            let code = v.pointer("/error/type").and_then(Value::as_str);
            diagnostic = provider_diagnostic(Some(status), code);
        }
        // Anthropic은 위 원본 규칙, 그 밖의 프로바이더는 기존 동작(중첩 error.code/type)을 유지한다.
        let (openai, kind) = if request.api == Api::AnthropicMessages {
            (body_code, body_type)
        } else {
            (v.pointer("/error/code").or_else(|| v.get("code")).and_then(Value::as_str), v.pointer("/error/type").and_then(Value::as_str))
        };
        if let Some(provider_code) = openai.or(kind) {
            facts.insert("providerCode".into(), json!(provider_code));
        }
        if let Some(t) = kind {
            facts.insert("anthropicErrorType".into(), json!(t));
        }
        if let Some(c) = openai {
            facts.insert("openaiErrorCode".into(), json!(c));
        }
    } else if request.api == Api::AnthropicMessages {
        diagnostic = provider_diagnostic(Some(status), None);
    }
    // 원본 `retainedHeaderRecord`: 재시도 신호 헤더(`retry-after`, `retry-after-ms`)만 남긴다.
    let mut kept = Map::new();
    for name in ["retry-after", "retry-after-ms"] {
        if let Some(v) = headers.get(name).and_then(|v| v.to_str().ok()) {
            kept.insert(name.into(), json!(v));
        }
    }
    if !kept.is_empty() {
        facts.insert("headers".into(), Value::Object(kept));
    }
    Failure { message, status: Some(status), transport: Some(Value::Object(facts)), provider_diagnostic: diagnostic, ..Default::default() }
}

/// 구조화된 상태·코드에서 `providerDiagnostic`을 만든다(`provider-diagnostic-mapping.ts`의 `classifyProviderFacts`, 상태 있음 경로).
pub(crate) fn provider_diagnostic(status: Option<u16>, code: Option<&str>) -> Option<Value> {
    if let Some(s) = status
        && !(400..=599).contains(&s) {
            return None;
        }
    let recognized = code.and_then(|c| {
        let (category, expected): (&str, &dyn Fn(u16) -> bool) = match c {
            "authentication_error" => ("auth", &|s| s == 401),
            "rate_limit_error" => ("rate_limit", &|s| s == 429),
            "invalid_request_error" => ("invalid_request", &|s| s == 400),
            "overloaded_error" | "api_error" | "timeout_error" => ("provider_unavailable", &|s| (500..=599).contains(&s)),
            "billing_error" => ("unknown", &|s| s == 402),
            "permission_error" => ("unknown", &|s| s == 403),
            "not_found_error" => ("unknown", &|s| s == 404),
            _ => return None,
        };
        Some((category, status.is_none_or(expected)))
    });
    match (recognized, status) {
        // 코드와 상태가 모순이면 진단 없음.
        (Some((_, false)), _) => None,
        (Some((category, true)), _) => {
            let mut d = json!({"category": category, "evidence": "structured_code"});
            if let Some(s) = status {
                d["httpStatus"] = json!(s);
            }
            d["code"] = json!(code);
            Some(d)
        }
        (None, None) => None,
        (None, Some(status)) => {
            let category = match status {
                401 => "auth",
                400 => "invalid_request",
                500..=599 => "provider_unavailable",
                _ => "unknown",
            };
            Some(json!({"category": category, "evidence": "structured_status", "httpStatus": status}))
        }
    }
}

/// Codex는 SDK가 아니라 `parseCodexError`가 문구를 만든다. 전송 사실에는 오류 코드만 `providerCode`로 실린다.
fn codex_http_failure(request: &http_error::FailedRequest<'_>, status: u16, headers: &reqwest::header::HeaderMap, body: &str) -> Failure {
    let (message, code) = codex::parse_error(status, headers, body, now_ms());
    let message = http_error::finalize_status_error_message(request, status, message, now_ms());
    let mut facts = Map::new();
    facts.insert("kind".into(), json!("transport"));
    facts.insert("status".into(), json!(status));
    if let Some(c) = code {
        facts.insert("providerCode".into(), json!(c));
    }
    let mut kept = Map::new();
    for name in ["retry-after", "retry-after-ms"] {
        if let Some(v) = headers.get(name).and_then(|v| v.to_str().ok()) {
            kept.insert(name.into(), json!(v));
        }
    }
    if !kept.is_empty() {
        facts.insert("headers".into(), Value::Object(kept));
    }
    Failure { message, status: Some(status), transport: Some(Value::Object(facts)), ..Default::default() }
}

/// 전송 실패의 원인 코드. 원본(Bun)의 표기를 따른다(실측: `ConnectionRefused`, `ECONNRESET`).
fn transport_code(e: &reqwest::Error) -> Option<&'static str> {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = source {
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            return match io.kind() {
                std::io::ErrorKind::ConnectionRefused => Some("ConnectionRefused"),
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted | std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::BrokenPipe => Some("ECONNRESET"),
                _ => None,
            };
        }
        source = err.source();
    }
    // hyper는 응답 전에 닫힌 연결을 io 오류 없이 보고한다.
    if e.is_request() && !e.is_connect() && !e.is_timeout() { Some("ECONNRESET") } else { None }
}

fn transport_failure(e: &reqwest::Error, url: &str) -> Failure {
    let base = if e.is_timeout() { "Request timed out." } else { "Connection error." };
    let message = match transport_code(e) {
        Some(code) => format!("{base} (transport={code} url={url})"),
        None => base.to_string(),
    };
    // 원본 `transportFailureFacts`는 필드가 모두 없으면 객체를 싣지 않는다.
    Failure { message, transport: None, ..Default::default() }
}


/// 응답을 받기 전(요청 단계)의 실패. `Start` 없이 종결 이벤트만 낸다: 원본 프로바이더는 응답을 받은 뒤에야 `start`를
/// 내고(`anthropic.ts:2548`, `openai-completions.ts:741`, `openai-responses.ts:428`), 그 앞의 실패는 오류 이벤트 하나로 끝난다.
/// 그래서 에이전트 루프의 `message_start`에 완성된 오류 메시지가 실린다(실측 `parity/compaction_probe.py` turn400).
fn request_failure(model: &Model, failure: Failure) -> Vec<E> {
    Dec::new(model).fail(failure).into_iter().filter(|ev| !matches!(ev, E::Start { .. })).collect()
}

/// 재시도로 버려질 `Start`는 한 번만 내보내도록 걸러낸다.
fn dedupe_start(evs: Vec<E>, started: &mut bool) -> Vec<E> {
    let mut out = Vec::with_capacity(evs.len());
    for ev in evs {
        if matches!(ev, E::Start { .. }) {
            if *started {
                continue;
            }
            *started = true;
        }
        out.push(ev);
    }
    out
}

static TRANSIENT_ENVELOPE: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?i)json parse error|unterminated string|unexpected end of json input|stream event order|before message_start|before terminal stop signal").ok()
});

fn is_transient_envelope_failure(msg: &str) -> bool {
    msg.contains(anthropic::ENVELOPE_ERROR_PREFIX) || TRANSIENT_ENVELOPE.as_ref().is_some_and(|r| r.is_match(msg))
}

/// 콘텐츠가 나가기 전에 끝난 일시적 오류인가(스트림 수준 재시도 대상).
fn is_transient_early_error(ev: &E) -> bool {
    match ev {
        E::Error { reason: ErrorReason::Error, error } => {
            if !error.content.is_empty() || error.error_status.is_some_and(|s| !retry::is_retryable_status(s)) {
                return false;
            }
            let msg = error.error_message.as_deref().unwrap_or("");
            // 원본 Anthropic `isTransientStreamParseError || isTransientStreamEnvelopeError`: 응답 내용이 나가기 전이면
            // 상태·사용량 판정과 상관없이 다시 보낸다(이 함수는 프로바이더 재시도를 하는 Anthropic에서만 불린다).
            if is_transient_envelope_failure(msg) {
                return true;
            }
            // 원본 `isUsageLimitError`(`rate-limit-utils.ts`): 자격을 바꿔야 풀리는 사용 한도는 다시 보내지 않는다.
            if session_retry::is_usage_limit_message(msg) {
                return false;
            }
            // 원본 `isProviderRetryableError` → `isRetryableError`: 재시도 대상 상태(5xx·408·429)면 문구와 상관없이 다시 보낸다.
            error.error_status.is_some_and(retry::is_retryable_status) || error.error_code.as_deref() == Some("upstream_stream_interrupted") || is_retryable_message(msg)
        }
        _ => false,
    }
}

enum Sleep {
    Done,
    Cancelled,
}

async fn sleep_or_cancel(cancel: &Cancel, ms: u64) -> Sleep {
    tokio::select! {
        _ = cancel.cancelled() => Sleep::Cancelled,
        _ = tokio::time::sleep(Duration::from_millis(ms)) => Sleep::Done,
    }
}

/// 본문 소비의 한 걸음: SSE 이벤트 하나, 정상 종료, 실패.
enum Step<S> {
    Sse(S),
    Finish,
    Fail(Failure),
}

enum Chunk {
    Data(Bytes),
    End,
    Cancelled,
    Timeout,
    Failed(reqwest::Error),
}

/// 모델에 스트리밍 요청을 보내고 이벤트 스트림을 돌려준다. 실패는 모두 `Error` 종결 이벤트로 표현된다.
///
/// 원본은 `startTime`을 공급자 stream 함수에 들어올 때 한 번 잡는다(요청·스트림 재시도를 지나도 그대로). 디코더는 응답 머리를
/// 받은 뒤 시도마다 새로 생기므로, 종결 메시지의 `duration`·`ttft`를 여기서 이 호출의 시작 기준으로 옮긴다.
pub fn stream(client: &reqwest::Client, model: &Model, context: &Context, options: &StreamOptions, cancel: Cancel) -> EventStream {
    use futures::StreamExt;
    let started = std::time::Instant::now();
    // 원본 #8100: `options.credential_id`는 `options.api_key`가 직접 제공된 요청의 응답 증거가 있을 때만 기록한다.
    let attr_credential_id = options
        .credential_id
        .filter(|_| options.api_key.as_deref().is_some_and(|k| !k.is_empty()));
    let mut responded = false;
    Box::pin(stream_inner(client, model, context, options, cancel).map(move |mut ev| {
        rebase_timing(&mut ev, started.elapsed().as_millis() as u64);
        if let Some(cid) = attr_credential_id {
            responded = responded || credential_id::is_provider_response_evidence(&ev);
            if responded {
                credential_id::stamp_credential_id_on_event(&mut ev, cid);
            }
        }
        ev
    }))
}

/// 디코더 기준 `duration`(그 시도의 디코더가 생긴 뒤 흐른 시간)을 호출 시작 기준 `total_ms`로 바꾸고 `ttft`도 같은 만큼 민다.
fn rebase_timing(ev: &mut AssistantMessageEvent, total_ms: u64) {
    let msg = match ev {
        AssistantMessageEvent::Done { message, .. } => message,
        AssistantMessageEvent::Error { error, .. } => error,
        _ => return,
    };
    let Some(decoder_ms) = msg.duration else { return };
    let before_decoder = total_ms.saturating_sub(decoder_ms);
    msg.duration = Some(total_ms.max(decoder_ms));
    if let Some(t) = msg.ttft.as_mut() {
        *t += before_decoder;
    }
}

fn stream_inner(client: &reqwest::Client, model: &Model, context: &Context, options: &StreamOptions, cancel: Cancel) -> EventStream {
    // `grok-build`: 원본 `streamGrokCli`가 헤더를 더하고 api를 `openai-responses`로 바꿔 Responses 전송을 부른다.
    let grok = (model.api == Api::GrokCliResponses).then(|| grok_build::prepare(model, options));
    let (model, options) = match &grok {
        Some(g) => (&g.model, &g.options),
        None => (model, options),
    };
    let grok_version = grok.as_ref().map(|g| g.version.clone());
    // 원본 `streamSimple`(stream.ts 742): 관리형 시도는 요청·스트림 재시도를 하지 않는다(사슬이 맡는다).
    let managed_options;
    let options = if options.fallback_managed {
        managed_options = StreamOptions { request_max_retries: Some(0), stream_max_retries: Some(0), ..options.clone() };
        &managed_options
    } else {
        options
    };
    if model.api == Api::BedrockConverseStream {
        return bedrock::stream(client, model, context, options, cancel);
    }
    if matches!(model.api, Api::GoogleGenerativeAi | Api::GoogleVertex) {
        return google::stream(client, model, context, options, cancel);
    }
    if model.api == Api::OllamaChat {
        return ollama::stream(client, model, context, options, cancel);
    }
    if model.api == Api::AntigravityAcp {
        return antigravity_acp::stream_antigravity_acp(model, context, options, cancel);
    }
    let client = client.clone();
    let model = model.clone();
    let context = context.clone();
    let mut options = options.clone();
    Box::pin(async_stream::stream! {
        let mut started = false;

        if cancel.is_cancelled() {
            for ev in request_failure(&model, Failure::aborted()) {
                yield ev;
            }
            return;
        }
        match resolve_api_key(&model, &options) {
            Some(k) => options.api_key = Some(k),
            None => {
                // Azure는 `Authorization` 헤더를 줘도 키가 있어야 한다(SDK 생성 전에 확인한다).
                if model.api == Api::AzureOpenAiResponses || !has_auth_header(&model, &options) {
                    for ev in request_failure(&model, Failure::error(missing_key_message(&model))) {
                        yield ev;
                    }
                    return;
                }
            }
        }
        let mut parts = match build_request(&model, &context, &options) {
            Ok(mut p) => {
                // 원본 `before_provider_request`(grok-build 확장): 본문을 만든 뒤 xAI가 받는 모양으로 고친다.
                if grok_version.is_some() {
                    grok_build::sanitize_request_body(&mut p.body, &model.id, options.session_id.as_deref());
                }
                p
            }
            Err(message) => {
                for ev in request_failure(&model, Failure::error(message)) {
                    yield ev;
                }
                return;
            }
        };
        let request_client = if matches!(model.api, Api::OpenAiCompletions | Api::OpenAiResponses)
            && loopback_transport::uses_loopback_direct_transport(&model.provider)
            && loopback_transport::is_direct_loopback_endpoint_url(&parts.url)
        {
            loopback_transport::loopback_direct_client()
        } else {
            client.clone()
        };
        let mut body: Bytes = match serde_json::to_vec(&parts.body) {
            Ok(b) => Bytes::from(b),
            Err(e) => {
                for ev in request_failure(&model, Failure::error(format!("Failed to serialize request body: {e}"))) {
                    yield ev;
                }
                return;
            }
        };
        let max_request_retries = resolve_retry_budget(options.request_max_retries, DEFAULT_REQUEST_MAX_RETRIES);
        let max_stream_retries = resolve_retry_budget(options.stream_max_retries, DEFAULT_STREAM_MAX_RETRIES);
        let timeouts = stream_watchdog::resolve(&model, &options);
        let is_anthropic = model.api == Api::AnthropicMessages;
        // 원본 `classifyAnthropicEndpoint(baseUrl)`. 비어 있으면 기본 주소(공식)로 보낸다.
        let endpoint_class = if model.base_url.is_empty() { "canonical" } else { stream_watchdog::anthropic_endpoint_class(&model.base_url) };
        // 원본 `providerUploadCount`: 이 호출에서 이미 보낸 업로드 수(공급자 재시도·교정 재전송 모두 센다).
        let mut upload_count = 0u32;
        // 원본에서 첫 토큰 전 실패를 공급자 수준에서 다시 보내는 것은 Anthropic Messages뿐이다(`anthropic.ts` `providerRetryAttempt`,
        // 실측: 지속 503·ECONNRESET에서 원본 anthropic 6×6회, openai-completions·responses는 SDK 재시도 6회뿐).
        let provider_retries = is_anthropic;
        let mut request_retries: u32;
        let mut stream_retries = 0u32;
        // 426으로 배운 버전으로 다시 보낼 때만 채운다(그 한 번의 전송에만 쓴다. 원본 `wrapFetchForVersionHandling`은 fetch 한 번 안에서 한 번만 다시 보낸다).
        let mut grok_retry_version: Option<String> = None;
        // 원본 openai-completions: strict 없이 다시 보내기는 한 호출에서 한 번뿐이다(그 뒤 실패는 그대로 던진다).
        let mut strict_retried = false;
        // 원본 `strictFallbackErrorMessage`: strict 없이 다시 보내 성공해도 처음 거절 문구를 응답의 `errorMessage`로 남긴다.
        let mut strict_fallback_error: Option<String> = None;
        // 원본: 강제 도구 선택 거절을 알아내 `auto`로 낮춰 다시 보내기는 한 호출에서 한 번뿐이다.
        let mut tool_choice_dropped = false;
        // 원본 openai-completions `iterateWithNetworkErrorRetry`: 내용이 나오기 전 `finish_reason: network_error`면 새 요청으로 다시 받는다.
        let network_error_budget = if options.fallback_managed { 0 } else { resolve_retry_budget(options.stream_max_retries, NETWORK_ERROR_RETRY_MAX_RETRIES) };
        // Anthropic 거절 뒤 요청 고치기 상태(원본 `prepareParams`가 쌓는 수리).
        let mut recovery = is_anthropic.then(|| anthropic_recovery::Recovery::load(&model, &context, &options));
        let mut network_error_retries = 0u32;
        // 원본 Codex `tryRetryCodexProviderError`: 예산 `resolveRetryBudget(streamMaxRetries, 5)`.
        let codex_retry_budget = resolve_retry_budget(options.stream_max_retries, CODEX_MAX_RETRIES);
        let mut codex_retries = 0u32;

        'attempt: loop {
            // 공급자 수준 재시도는 SDK 호출을 새로 만든다(원본 anthropic `client.messages.create`를 다시 부른다): 요청 재시도 예산도 새로 받는다.
            request_retries = 0;
            let uploads_before = upload_count;
            upload_count += 1;
            // 원본 `fingerprintAnthropicPayload(params).bytes`.
            let request_bytes = body.len();
            let first_watchdog_ms = if is_anthropic {
                stream_watchdog::anthropic_first_event_watchdog_ms(timeouts.first_event_ms, endpoint_class, request_bytes)
            } else {
                timeouts.first_event_ms
            };
            // 원본 `requestUploadCeilingBound`: 사용자 주소로 가는 큰 요청은 SDK 재시도 없이 한 번만 올린다.
            let ceiling_bound = is_anthropic
                && endpoint_class == "custom"
                && request_bytes >= stream_watchdog::ANTHROPIC_LARGE_REQUEST_BYTES
                && timeouts.first_event_ms.is_some_and(|ms| ms > 0);
            let max_request_retries = if ceiling_bound { 0 } else { max_request_retries };
            // 1단계: 요청 전송과 HTTP 오류 재시도.
            let mut resp = loop {
                let mut rb = request_client.post(parts.url.as_str());
                let retry_version = grok_retry_version.take();
                for (k, v) in &parts.headers {
                    match &retry_version {
                        Some(version) if k.eq_ignore_ascii_case("x-grok-client-version") => rb = rb.header(k.as_str(), version.as_str()),
                        _ => rb = rb.header(k.as_str(), v.as_str()),
                    }
                }
                let rb = rb.body(body.clone());
                let sent = tokio::select! {
                    _ = cancel.cancelled() => None,
                    r = rb.send() => Some(r),
                };
                // 다시 보내지 않고 끝낼 수리 오류(원본 `createCpaToolAliasTerminalError`).
                let mut terminal_repair: Option<String> = None;
                let mut upstream_forbids_retry = false;
                let failure = match sent {
                    None => Failure::aborted(),
                    Some(Err(e)) => {
                        if !e.is_builder() {
                            request_retries += 1;
                            if request_retries <= max_request_retries {
                                match sleep_or_cancel(&cancel, retry::sdk_backoff_ms(request_retries)).await {
                                    Sleep::Done => continue,
                                    Sleep::Cancelled => Failure::aborted(),
                                }
                            } else if model.api == Api::OpenAiCompletions && e.is_timeout() {
                                // 원본: 응답 헤더 전 타임아웃은 공급자 무관하게 FirstEventTimeoutError로 정규화한다.
                                Failure {
                                    message: watchdog_message(&model, true),
                                    transport: Some(json!({"kind": "transport", "providerCode": session_retry::STREAM_FIRST_EVENT_TIMEOUT_PROVIDER_CODE})),
                                    ..Default::default()
                                }
                            } else {
                                transport_failure(&e, parts.url.as_str())
                            }
                        } else {
                            Failure::error(e.to_string())
                        }
                    }
                    Some(Ok(r)) => {
                        let status = r.status().as_u16();
                        if r.status().is_success() {
                            break r;
                        }
                        let headers = r.headers().clone();
                        upstream_forbids_retry = retry::should_retry_from_headers(&headers) == Some(false);
                        let text = tokio::select! {
                            _ = cancel.cancelled() => None,
                            t = r.text() => Some(t.unwrap_or_default()),
                        };
                        match text {
                            None => Failure::aborted(),
                            Some(text) => {
                                if let Some(requested) = &grok_version
                                    && status == 426
                                {
                                    // 한 번 더 보낸 응답이 다시 426이면 그 본문에서도 배우고 그대로 오류로 낸다.
                                    if retry_version.is_some() {
                                        grok_build::update_version_from_error(&text);
                                    } else if let Some(newer) = grok_build::retry_version_for_426(&text, requested) {
                                        grok_retry_version = Some(newer);
                                        continue;
                                    }
                                }
                                request_retries += 1;
                                // 원본의 429 경계 래퍼(`wrapAnthropicFetchForBoundedRateLimits`·`wrapOpenAIFetchForBoundedRateLimits`):
                                // 사용량 소진으로 판정되면 요청 수준 재시도를 건너뛰고(`x-should-retry: false`) Anthropic은 본문에 헤더 증거를 싣는다.
                                let mut text = text;
                                let mut bounded_429 = false;
                                if status == 429 {
                                    let cap = options.max_retry_delay_ms.unwrap_or(crate::retry::RETRY_DELAY_CAP_MS);
                                    if cap != 0 {
                                        let hint = crate::retry::retry_after_ms(&headers, now_ms());
                                        match model.api {
                                            Api::AnthropicMessages => {
                                                if crate::retry::is_anthropic_usage_exhaustion(&headers, &text, hint, cap) {
                                                    bounded_429 = true;
                                                    text = crate::retry::append_anthropic_rate_limit_evidence(&text, &headers);
                                                }
                                            }
                                            Api::OpenAiCompletions | Api::OpenAiResponses | Api::AzureOpenAiResponses
                                                if crate::retry::is_openai_usage_exhaustion(&text, hint, cap) => {
                                                    bounded_429 = true;
                                                }
                                            _ => {}
                                        }
                                    }
                                }
                                let decision = if bounded_429 { RetryDecision::GiveUp } else { decide_http_retry(status, &headers, &text, request_retries, max_request_retries, is_anthropic, now_ms()) };
                                match decision {
                                    RetryDecision::Retry { delay_ms } => match sleep_or_cancel(&cancel, delay_ms).await {
                                        Sleep::Done => continue,
                                        Sleep::Cancelled => Failure::aborted(),
                                    },
                                    RetryDecision::GiveUp
                                        if is_anthropic
                                            && !options.fallback_managed
                                            && parts.body.get("speed").is_some()
                                            && is_anthropic_fast_mode_unsupported(status, &text) =>
                                    {
                                        // 원본: 첫 토큰 전에 서버가 fast 모드를 거절하면 이 세션에서는 `speed`를 빼고 공급자 재시도 횟수를 새로 센다.
                                        if let Some(state) = &options.provider_state {
                                            state.disable_fast_mode(&model.provider);
                                        }
                                        if let Some(r) = recovery.as_mut() {
                                            r.drop_fast_mode();
                                        }
                                        if let Some(o) = parts.body.as_object_mut() {
                                            o.remove("speed");
                                        }
                                        body = Bytes::from(serde_json::to_vec(&parts.body).unwrap_or_default());
                                        stream_retries = 0;
                                        continue 'attempt;
                                    }
                                    RetryDecision::GiveUp
                                        if !tool_choice_dropped
                                            && !options.fallback_managed
                                            && sent_forced_tool_choice(model.api, &parts.body)
                                            && tool_choice::is_forced_tool_choice_unsupported(&text, Some(status)) =>
                                    {
                                        // 원본(anthropic.ts 3090–3115, openai-completions.ts 686–707): 첫 토큰 전에 강제 도구 선택이 거절되면
                                        // 이 모델의 상한을 `auto`로 적고 요청을 다시 만든다(강제 선택이 빠지므로 사고·추론 값도 되살아난다).
                                        // Anthropic은 공급자 재시도 횟수를 새로 센다. Responses 계열(openai-responses.ts 393–420,
                                        // azure-openai-responses.ts 160–190, openai-codex-responses.ts 436–472)은 본문에서 `tool_choice`만 지운다.
                                        tool_choice::mark_auto(&model);
                                        tool_choice_dropped = true;
                                        let rebuilt: Result<RequestParts, String> = match model.api {
                                            Api::OpenAiCompletions => {
                                                Ok(openai_completions::build_request_with_strict(&model, &context, &options, strict_retried.then_some("none")))
                                            }
                                            Api::AnthropicMessages => Ok(match recovery.as_ref() {
                                                Some(r) => r.build(&model, &context, &options),
                                                None => anthropic::build_request(&model, &context, &options),
                                            }),
                                            _ => {
                                                let mut p = parts.clone();
                                                if let Some(o) = p.body.as_object_mut() {
                                                    o.shift_remove("tool_choice");
                                                }
                                                Ok(p)
                                            }
                                        };
                                        match rebuilt {
                                            Ok(p) => {
                                                parts = p;
                                                body = Bytes::from(serde_json::to_vec(&parts.body).unwrap_or_default());
                                                stream_retries = 0;
                                                continue 'attempt;
                                            }
                                            Err(message) => Failure::error(message),
                                        }
                                    }
                                    RetryDecision::GiveUp
                                        if !strict_retried
                                            && !options.fallback_managed
                                            && (openai_completions::should_retry_without_strict_tools(&model, &parts.body, status, &text)
                                                || (openai_completions::is_compiled_grammar_too_large(&model, status, &text)
                                                    && !options.provider_state.as_ref().is_some_and(|s| s.strict_tools_disabled(&openai_completions::strict_state_key(&model))))) =>
                                    {
                                        // 원본 `createCompletionsStream("none")`: strict를 탓한 거절이면 도구 strict 없이 한 번 다시 만든다.
                                        // 문법이 너무 크다는 OpenRouter 거절은 이 세션 내내 strict를 끈다.
                                        if openai_completions::is_compiled_grammar_too_large(&model, status, &text)
                                            && let Some(state) = &options.provider_state
                                        {
                                            state.disable_strict_tools(&openai_completions::strict_state_key(&model));
                                        }
                                        strict_retried = true;
                                        let request = http_error::FailedRequest {
                                            api: model.api,
                                            provider: &model.provider,
                                            model: &model.id,
                                            url: parts.url.as_str(),
                                            headers: &parts.headers,
                                            body: &parts.body,
                                            dump_dir: options.http_400_dump_dir.as_deref(),
                                        };
                                        strict_fallback_error = Some(http_failure(&request, status, &headers, &text).message);
                                        parts = openai_completions::build_request_with_strict(&model, &context, &options, Some("none"));
                                        body = Bytes::from(serde_json::to_vec(&parts.body).unwrap_or_default());
                                        continue 'attempt;
                                    }
                                    RetryDecision::GiveUp => {
                                        // 원본 anthropic 재시도 고리: strict 끔·이미지 생략·사고 재전송 수선·캐시 표지 줄이기.
                                        let step = match recovery.as_mut() {
                                            Some(r) => r.on_failure(&model, &context, &options, &parts.body, Some(status), &text),
                                            None => anthropic_recovery::Step::Pass,
                                        };
                                        let prefix = match step {
                                            anthropic_recovery::Step::Retry { parts: next, reset_retries, keep_error } => {
                                                if keep_error {
                                                    let request = http_error::FailedRequest {
                                                        api: model.api,
                                                        provider: &model.provider,
                                                        model: &model.id,
                                                        url: parts.url.as_str(),
                                                        headers: &parts.headers,
                                                        body: &parts.body,
                                                        dump_dir: options.http_400_dump_dir.as_deref(),
                                                    };
                                                    strict_fallback_error = Some(http_failure(&request, status, &headers, &text).message);
                                                }
                                                parts = next;
                                                body = Bytes::from(serde_json::to_vec(&parts.body).unwrap_or_default());
                                                if reset_retries {
                                                    stream_retries = 0;
                                                }
                                                continue 'attempt;
                                            }
                                            anthropic_recovery::Step::Terminal(prefix) => Some(prefix),
                                            anthropic_recovery::Step::Replace(text) => {
                                                terminal_repair = Some(text);
                                                None
                                            }
                                            anthropic_recovery::Step::Pass => None,
                                        };
                                        let request = http_error::FailedRequest {
                                            api: model.api,
                                            provider: &model.provider,
                                            model: &model.id,
                                            url: parts.url.as_str(),
                                            headers: &parts.headers,
                                            body: &parts.body,
                                            dump_dir: options.http_400_dump_dir.as_deref(),
                                        };
                                        let mut f = http_failure(&request, status, &headers, &text);
                                        if let Some(prefix) = prefix {
                                            f.message = format!("{prefix}\n{}", f.message);
                                        }
                                        match &terminal_repair {
                                            // 상태·전송 사실 없는 오류로 바꾸어 공급자 재시도도 사슬도 그대로 다시 보내지 않게 한다.
                                            Some(text) => Failure::error(text.clone()),
                                            None => f,
                                        }
                                    }
                                }
                            }
                        }
                    }
                };
                let mut failure = failure;
                // 원본: 상한이 걸린 업로드가 응답 상태로 실패하면(연결 전 실패는 제외) 한 번 상한을 사실로 싣고 공급자 재시도를 하지 않는다.
                let ceiling_stop = ceiling_bound && failure.status.is_some();
                if ceiling_stop {
                    attach_transport_facts(&mut failure, [("requestBytes", json!(request_bytes)), ("endpointClass", json!(endpoint_class)), ("retryMaxAttempts", json!(1))]);
                }
                for ev in request_failure(&model, failure) {
                    // 원본 `isProviderRetryableError` + `providerRetryAttempt`: 요청 단계의 실패(첫 토큰 전)도 스트림
                    // 재시도 예산을 소비한다. 다시 보낼 때는 오류 이벤트를 내지 않는다(SSE 소비 중의 같은 분기와 마찬가지).
                    if ev.is_terminal()
                        && !ceiling_stop
                        && !upstream_forbids_retry
                        && terminal_repair.is_none()
                        && provider_retries
                        && !cancel.is_cancelled()
                        && stream_retries < max_stream_retries
                        && is_transient_early_error(&ev)
                    {
                        stream_retries += 1;
                        match sleep_or_cancel(&cancel, backoff_delay_ms(stream_retries)).await {
                            Sleep::Done => continue 'attempt,
                            Sleep::Cancelled => {
                                for ev in dedupe_start(Dec::new(&model).fail(Failure::aborted()), &mut started) {
                                    yield ev;
                                }
                                return;
                            }
                        }
                    }
                    yield ev;
                }
                return;
            };

            // 2단계: SSE 본문 소비.
            // 원본 #7917/#8186: HTTP 200 응답에 `x-should-retry: false`가 붙었으면 스트림 오류에서도 재시도를 금지한다.
            let response_forbids_retry = retry::should_retry_from_headers(resp.headers()) == Some(false);
            let mut dec = Dec::for_request(&model, &context, &options, &parts.body);
            // Chat Completions는 내용 있는 청크가 오기 전까지 청크를 잡아 둔다(원본 `replaySafeChunks`). 그 사이 `network_error`로
            // 끝나면 잡아 둔 것을 버리고 다시 보낸다. `None`이면 이미 내용이 나와 그대로 흘려보낸다.
            let mut replay_buffer: Option<Vec<sse::SseEvent>> = (model.api == Api::OpenAiCompletions).then(Vec::new);
            let mut parser = SseParser::new();
            let mut progress = stream_watchdog::Progress::for_request(&model, &parts.body, timeouts.idle_ms);
            // 원본 `firstEventWaitStartedAt`: 응답 머리를 받은 뒤부터 잰다.
            let mut watch = stream_watchdog::Watchdog::start(first_watchdog_ms, timeouts.idle_ms);
            // 원본 #8239: 청크마다 타이머를 새로 만들지 않고 핀된 단일 Sleep을 마감 변화 시에만 reset한다.
            let watchdog_sleep = tokio::time::sleep_until(tokio::time::Instant::now() + FAR_FUTURE);
            tokio::pin!(watchdog_sleep);
            let mut armed_deadline: Option<std::time::Instant> = None;
            // 원본 `activeAbortTracker.abortLocally`: 감시 시간 초과는 공급자 재시도 없이 그대로 던진다.
            let watchdog_failure = |watch: &stream_watchdog::Watchdog| -> Failure {
                if !watch.awaiting_first() {
                    return Failure::error(watchdog_message(&model, false));
                }
                // 원본 `FirstEventTimeoutError`: typed `providerCode`가 세션 재시도의 `first_event_timeout` 분류를 연다.
                let mut f = Failure { message: watchdog_message(&model, true), transport: Some(json!({"kind": "transport", "providerCode": session_retry::STREAM_FIRST_EVENT_TIMEOUT_PROVIDER_CODE})), ..Default::default() };
                if is_anthropic {
                    // 원본 `createAnthropicFirstEventTimeoutError`: 진단 문구와 세션에 넘길 업로드 상한(이미 쓴 업로드를 뺀다).
                    let elapsed = watch.elapsed_ms();
                    let ceiling = stream_watchdog::anthropic_first_event_timeout_max_attempts(request_bytes);
                    let retry_max = ceiling.saturating_sub(uploads_before).max(1);
                    f.message = stream_watchdog::anthropic_first_event_timeout_message(elapsed, request_bytes, endpoint_class, timeouts.first_event_ms);
                    let mut facts = vec![("requestBytes", json!(request_bytes)), ("firstEventElapsedMs", json!(elapsed))];
                    if let Some(ms) = timeouts.first_event_ms {
                        facts.push(("firstEventTimeoutMs", json!(ms)));
                    }
                    facts.push(("endpointClass", json!(endpoint_class)));
                    facts.push(("retryMaxAttempts", json!(retry_max)));
                    attach_transport_facts(&mut f, facts);
                }
                f
            };
            loop {
                let target = watch.next_deadline();
                if target != armed_deadline {
                    armed_deadline = target;
                    let tokio_deadline = match target {
                        Some(d) => tokio::time::Instant::from_std(d),
                        None => tokio::time::Instant::now() + FAR_FUTURE,
                    };
                    watchdog_sleep.as_mut().reset(tokio_deadline);
                }
                // 이번 걸음의 실패가 공급자 재시도를 받지 않는가(로컬 감시 중단·업로드 상한).
                let mut no_provider_retry = false;
                let next = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Chunk::Cancelled,
                    c = resp.chunk() => match c {
                        Ok(Some(b)) => Chunk::Data(b),
                        Ok(None) => Chunk::End,
                        Err(e) => Chunk::Failed(e),
                    },
                    _ = &mut watchdog_sleep, if target.is_some() => Chunk::Timeout,
                };
                // SSE 이벤트 하나씩 디코드해 바로 내보낸다. 한 네트워크 청크의 이벤트를 모아서 내보내면
                // 앞선 `partial` 스냅샷이 살아 있어 델타마다 메시지 전체가 복사된다(긴 응답에서 제곱 비용).
                let steps: Vec<Step<_>> = match next {
                    Chunk::Data(b) => {
                        let events = parser.push(&b);
                        let mut steps: Vec<Step<_>> = Vec::with_capacity(events.len() + 1);
                        let mut timed_out = false;
                        for ev in events {
                            // 원본: 첫 진행 이벤트 마감이 지난 뒤 도착한 항목은 타임아웃으로 처리한다.
                            if watch.first_deadline_passed() {
                                timed_out = true;
                                break;
                            }
                            if progress.classify_sse(&ev.data) == Some(true) {
                                watch.mark_progress();
                            }
                            steps.push(Step::Sse(ev));
                        }
                        if timed_out {
                            no_provider_retry = true;
                            steps.push(Step::Fail(watchdog_failure(&watch)));
                        } else if let Some(err) = parser.error() {
                            let mut f = Failure::error(err.to_string());
                            no_provider_retry |= attach_grace_facts(&mut f, &watch, is_anthropic, endpoint_class, request_bytes, timeouts.first_event_ms);
                            steps.push(Step::Fail(f));
                        }
                        steps
                    }
                    Chunk::End => {
                        watch.mark_finished();
                        let mut steps: Vec<Step<_>> = parser.finish().into_iter().map(Step::Sse).collect();
                        steps.push(Step::Finish);
                        steps
                    }
                    Chunk::Cancelled => vec![Step::Fail(Failure::aborted())],
                    Chunk::Timeout => {
                        no_provider_retry = true;
                        vec![Step::Fail(watchdog_failure(&watch))]
                    }
                    Chunk::Failed(e) => {
                        let mut f = transport_failure(&e, parts.url.as_str());
                        f.code = Some("upstream_stream_interrupted".into());
                        no_provider_retry |= attach_grace_facts(&mut f, &watch, is_anthropic, endpoint_class, request_bytes, timeouts.first_event_ms);
                        vec![Step::Fail(f)]
                    }
                };

                let mut retry = false;
                let mut finished = false;
                let mut network_retry = false;
                let mut codex_retry = false;
                for step in steps {
                    let evs = match step {
                        Step::Sse(s) if replay_buffer.is_some() => {
                            let chunk: Option<Value> = serde_json::from_str(&s.data).ok();
                            if chunk.as_ref().is_some_and(openai_completions::is_replay_unsafe_chunk) {
                                let mut evs: Vec<AssistantMessageEvent> = Vec::new();
                                for held in replay_buffer.take().unwrap_or_default() {
                                    evs.extend(dec.on_event(&held));
                                }
                                evs.extend(dec.on_event(&s));
                                evs
                            } else if chunk.as_ref().is_some_and(openai_completions::is_network_error_chunk) {
                                // 원본: 다시 받을 예산이 없으면 잡아 둔 청크까지 내보내고 그 자리에서 스트림을 닫는다.
                                if network_error_retries < network_error_budget && !cancel.is_cancelled() {
                                    network_retry = true;
                                    break;
                                }
                                let mut evs: Vec<AssistantMessageEvent> = Vec::new();
                                for held in replay_buffer.take().unwrap_or_default() {
                                    evs.extend(dec.on_event(&held));
                                }
                                evs.extend(dec.on_event(&s));
                                evs.extend(dec.finish());
                                evs
                            } else {
                                if let Some(buf) = replay_buffer.as_mut() {
                                    buf.push(s);
                                }
                                Vec::new()
                            }
                        }
                        Step::Sse(s) => dec.on_event(&s),
                        Step::Finish | Step::Fail(_) => {
                            let mut evs: Vec<AssistantMessageEvent> = Vec::new();
                            for held in replay_buffer.take().unwrap_or_default() {
                                evs.extend(dec.on_event(&held));
                            }
                            match step {
                                Step::Fail(f) => evs.extend(dec.fail(f)),
                                _ => evs.extend(dec.finish()),
                            }
                            evs
                        }
                    };
                    for mut ev in dedupe_start(evs, &mut started) {
                        if ev.is_terminal() {
                            // 원본 Codex `recoverCodexStreamError`: 내용이 나가기 전 SSE 오류 이벤트면 강제 선택 거절은 선택을 빼고,
                            // 재시도 가능한 오류는 500ms×회차 뒤 다시 보낸다(관리형 폴백 시도는 사슬에 맡긴다).
                            if model.api == Api::OpenAiCodexResponses
                                && let AssistantMessageEvent::Error { error, .. } = &ev
                                && error.content.is_empty()
                                && !options.fallback_managed
                                && !cancel.is_cancelled()
                                && let Some((retryable, code)) = dec.codex_error()
                            {
                                let message = error.error_message.as_deref().unwrap_or("");
                                if !tool_choice_dropped
                                    && sent_forced_tool_choice(model.api, &parts.body)
                                    && (tool_choice::is_forced_tool_choice_unsupported(message, None)
                                        || codex::is_statusless_named_tool_choice_not_found(message, code.as_deref(), None, &parts.body))
                                {
                                    tool_choice::mark_auto(&model);
                                    tool_choice_dropped = true;
                                    if let Some(o) = parts.body.as_object_mut() {
                                        o.shift_remove("tool_choice");
                                    }
                                    body = Bytes::from(serde_json::to_vec(&parts.body).unwrap_or_default());
                                    continue 'attempt;
                                }
                                if retryable && codex_retries < codex_retry_budget {
                                    codex_retry = true;
                                    break;
                                }
                            }
                            // 원본: 프록시가 HTTP 200 안의 SSE `error`로 보낸 거절(상태 없음)도 첫 토큰 전이면 같은 수리를 받는다.
                            if let (Some(r), AssistantMessageEvent::Error { error, .. }) = (recovery.as_mut(), &mut ev)
                                && error.content.is_empty()
                                && !cancel.is_cancelled()
                            {
                                let message = error.error_message.clone().unwrap_or_default();
                                match r.on_failure(&model, &context, &options, &parts.body, error.error_status, &message) {
                                    anthropic_recovery::Step::Retry { parts: next, reset_retries, .. } => {
                                        parts = next;
                                        body = Bytes::from(serde_json::to_vec(&parts.body).unwrap_or_default());
                                        if reset_retries {
                                            stream_retries = 0;
                                        }
                                        continue 'attempt;
                                    }
                                    anthropic_recovery::Step::Terminal(prefix) => {
                                        error.error_message = Some(format!("{prefix}\n{message}"));
                                    }
                                    anthropic_recovery::Step::Replace(text) => {
                                        error.error_message = Some(text);
                                        error.error_status = None;
                                        error.error_code = None;
                                        error.extra.shift_remove("providerDiagnostic");
                                        error.extra.shift_remove("transportFailure");
                                        no_provider_retry = true;
                                    }
                                    anthropic_recovery::Step::Pass => {}
                                }
                            }
                            if let AssistantMessageEvent::Done { message, .. } = &mut ev {
                                if let Some(r) = recovery.as_ref() {
                                    r.on_success(options.provider_state.as_ref());
                                }
                                if message.error_message.is_none() {
                                    message.error_message.clone_from(&strict_fallback_error);
                                }
                            }
                            if provider_retries && !no_provider_retry && !response_forbids_retry && stream_retries < max_stream_retries && is_transient_early_error(&ev) {
                                retry = true;
                                break;
                            }
                            finished = true;
                            // 끝까지 받은 Responses 응답부터는 저장해 둔 출력 항목을 그대로 되돌려 보낸다.
                            if model.api == Api::OpenAiResponses
                                && matches!(ev, AssistantMessageEvent::Done { .. })
                                && let Some(state) = &options.provider_state
                            {
                                state.warm(&openai_responses::provider_state_key(&model));
                            }
                        }
                        yield ev;
                    }
                    if retry || finished || codex_retry {
                        break;
                    }
                }
                if codex_retry {
                    codex_retries += 1;
                    match sleep_or_cancel(&cancel, CODEX_RETRY_DELAY_MS * u64::from(codex_retries)).await {
                        Sleep::Done => continue 'attempt,
                        Sleep::Cancelled => {
                            for ev in dedupe_start(Dec::new(&model).fail(Failure::aborted()), &mut started) {
                                yield ev;
                            }
                            return;
                        }
                    }
                }
                if network_retry {
                    network_error_retries += 1;
                    let delay = NETWORK_ERROR_RETRY_BASE_DELAY_MS << (network_error_retries - 1).min(16);
                    match sleep_or_cancel(&cancel, delay).await {
                        Sleep::Done => continue 'attempt,
                        Sleep::Cancelled => {
                            for ev in dedupe_start(Dec::new(&model).fail(Failure::aborted()), &mut started) {
                                yield ev;
                            }
                            return;
                        }
                    }
                }
                if retry {
                    stream_retries += 1;
                    match sleep_or_cancel(&cancel, backoff_delay_ms(stream_retries)).await {
                        Sleep::Done => continue 'attempt,
                        Sleep::Cancelled => {
                            for ev in dedupe_start(Dec::new(&model).fail(Failure::aborted()), &mut started) {
                                yield ev;
                            }
                            return;
                        }
                    }
                }
                if finished {
                    return;
                }
                // 원본: 반복 감시가 끊은 요청은 다음 네트워크 읽기에서 끝나 정상 종료 갈래로 닫힌다. 이미 받은 청크는 위에서 다 처리했다.
                if dec.self_abort_requested() {
                    for ev in dedupe_start(dec.finish(), &mut started) {
                        yield ev;
                    }
                    return;
                }
            }
        }
    })
}

#[cfg(test)]
mod endpoint_tests {
    use super::*;
    use crate::testutil::model;
    use gjc_core::Api;

    #[test]
    fn 공식_주소가_아닌_anthropic은_사고_단계를_받지_않는다() {
        let mut m = model(Api::AnthropicMessages, "anthropic", "claude-haiku-4-5");
        m.reasoning = true;
        for (base, ok) in [("", true), ("https://api.anthropic.com/v1", true), ("https://api.anthropic.com:8443", true), ("http://api.anthropic.com", false), ("http://127.0.0.1:9", false), ("https://proxy.example/anthropic", false), ("not a url", false)] {
            m.base_url = base.into();
            assert_eq!(reasoning_endpoint_allowed(&m), ok, "{base}");
            assert_eq!(accepts_thinking_level(&m), ok, "{base}");
        }
        // 다른 공급자는 주소와 상관없다.
        let mut z = model(Api::AnthropicMessages, "glm-zcode", "glm-4.6");
        z.base_url = "http://127.0.0.1:9".into();
        assert!(reasoning_endpoint_allowed(&z));
    }
}

#[cfg(test)]
mod fast_mode_tests {
    #[test]
    fn fast_모드_거절_판정() {
        let f = super::is_anthropic_fast_mode_unsupported;
        assert!(f(400, r#"{"type":"error","error":{"type":"invalid_request_error","message":"'claude-opus-4-5' does not support the `speed` parameter."}}"#));
        assert!(f(429, r#"{"type":"error","error":{"type":"rate_limit_error","message":"Extra usage is required for fast mode."}}"#));
        assert!(!f(429, r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#));
        assert!(!f(400, r#"{"error":{"type":"invalid_request_error","message":"speedy is not supported"}}"#));
        assert!(!f(500, "speed not supported invalid_request_error"));
    }
}

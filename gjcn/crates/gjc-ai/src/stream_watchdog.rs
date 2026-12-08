//! 스트림 감시 시간과 진행 판정.
//!
//! 원본 `ai/src/utils/idle-iterator.ts`(`iterateWithIdleTimeout`, 시간 해석 함수들)와 프로바이더별 진행 판정
//! (`createAnthropicStreamProgressPredicate`, `isOpenAICompletionsProgressChunk`, `isOpenAIResponsesProgressEvent`,
//! `createCodexStreamProgressClassifier`)을 옮겼다. 진행 이벤트가 아닌 것(keepalive `ping`, 역할만 있는 머리 청크 등)은
//! 첫 이벤트 감시를 끝내지 않고 유휴 시계도 되돌리지 않는다.

use gjc_core::{Api, Model, StreamOptions};
use serde_json::Value;
use std::collections::HashMap;
use std::time::{Duration, Instant};

const DEFAULT_STREAM_IDLE_TIMEOUT_MS: u64 = 900_000;
const DEFAULT_STREAM_FIRST_EVENT_TIMEOUT_MS: u64 = 900_000;
const ANTHROPIC_STREAM_IDLE_TIMEOUT_MS: u64 = 600_000;
const LONG_REASONING_STREAM_IDLE_TIMEOUT_MS: u64 = 300_000;
/// 원본 `ANTHROPIC_SILENT_THINKING_IDLE_WINDOWS`: 요약 없는 thinking 블록이 열린 동안 `ping`을 진행으로 보는 유휴 창 수.
const ANTHROPIC_SILENT_THINKING_IDLE_WINDOWS: u32 = 3;
/// 원본 `ANTHROPIC_CUSTOM_ENDPOINT_FIRST_EVENT_GRACE_MS`.
const ANTHROPIC_CUSTOM_ENDPOINT_FIRST_EVENT_GRACE_MS: u64 = 120_000;
/// 원본 `ANTHROPIC_LARGE_REQUEST_BYTES`.
pub(crate) const ANTHROPIC_LARGE_REQUEST_BYTES: usize = 1_000_000;
const ANTHROPIC_LARGE_FIRST_EVENT_TIMEOUT_MAX_ATTEMPTS: u32 = 1;
const ANTHROPIC_SMALL_FIRST_EVENT_TIMEOUT_MAX_ATTEMPTS: u32 = 2;

/// 원본 `getProviderStreamIdleTimeoutFallbackMs`.
fn provider_idle_fallback_ms(provider: &str) -> Option<u64> {
    match provider {
        "anthropic" => Some(ANTHROPIC_STREAM_IDLE_TIMEOUT_MS),
        "xai" | "grok-build" => Some(LONG_REASONING_STREAM_IDLE_TIMEOUT_MS),
        _ => None,
    }
}

/// 원본 `getProviderFirstEventTimeoutFallbackMs`.
fn provider_first_event_fallback_ms(provider: &str) -> Option<u64> {
    match provider {
        "alibaba-token-plan" => Some(600_000),
        "lm-studio" | "ollama-cloud" | "kimi-code" => Some(300_000),
        _ => None,
    }
}

/// 원본 `isGrokModelId`: `/(?:^|[/._-])grok(?:[/._-]|$)/i`.
fn is_grok_model_id(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    let sep = |c: Option<char>| c.is_none_or(|c| matches!(c, '/' | '.' | '_' | '-'));
    lower.match_indices("grok").any(|(i, m)| sep(lower[..i].chars().next_back()) && sep(lower[i + m.len()..].chars().next()))
}

/// 원본 `normalizeIdleTimeoutMs`: 값이 없거나 숫자가 아니면 fallback, 0 이하면 감시 끔, 그 밖은 정수로 자른다.
fn normalize(value: Option<String>, fallback: Option<u64>) -> Option<u64> {
    let Some(v) = value else { return fallback };
    // JS `Number("")`는 0이다.
    let trimmed = v.trim();
    let parsed = if trimmed.is_empty() { Some(0.0) } else { trimmed.parse::<f64>().ok() };
    match parsed {
        Some(f) if f.is_finite() && f <= 0.0 => None,
        Some(f) if f.is_finite() => Some(f.trunc() as u64),
        _ => fallback,
    }
}

const IDLE_ENV: [&str; 3] = ["GJC_OPENAI_STREAM_IDLE_TIMEOUT_MS", "PI_STREAM_IDLE_TIMEOUT_MS", "PI_OPENAI_STREAM_IDLE_TIMEOUT_MS"];

/// 해석된 감시 시간(ms). `None`은 감시 없음.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Timeouts {
    /// 프로바이더가 보고하는 첫 이벤트 시간(원본 `firstEventTimeoutMs`). 호출자 옵션 0은 `Some(0)`으로 남아 감시를 끈다.
    /// `None`(env로 끔)이면 감시기는 유휴 시간을 대신 쓴다(원본 `firstItemTimeoutMs ?? idleTimeoutMs`).
    pub first_event_ms: Option<u64>,
    pub idle_ms: Option<u64>,
}

/// 원본 각 프로바이더의 `idleTimeoutMs`·`firstEventTimeoutMs` 계산. 호출자 옵션이 env보다 앞선다.
pub(crate) fn resolve(model: &Model, options: &StreamOptions) -> Timeouts {
    resolve_with(model, options, &|n: &str| std::env::var(n).ok())
}

fn resolve_with(model: &Model, options: &StreamOptions, env: &dyn Fn(&str) -> Option<String>) -> Timeouts {
    let env_first = |names: &[&str]| names.iter().find_map(|n| env(n));
    let provider = model.provider.as_str();
    let idle_fallback = match model.api {
        // `getStreamIdleTimeoutMs(model.streamIdleTimeoutMs ?? getProviderStreamIdleTimeoutFallbackMs(provider))`
        // 모델 값 0은 `normalizeIdleTimeoutMs`가 감시 끔으로 읽는다.
        Api::AnthropicMessages => {
            Some(model.stream_idle_timeout_ms.or_else(|| provider_idle_fallback_ms(provider)).unwrap_or(DEFAULT_STREAM_IDLE_TIMEOUT_MS)).filter(|v| *v > 0)
        }
        // `getOpenAIStreamIdleTimeoutMs(provider, model.id, model.streamIdleTimeoutMs)`: 설정값 0은 내장 기본값을 끄고(env만 남음),
        // 양수는 내장 기본값을 대신한다.
        Api::OpenAiCompletions | Api::OpenAiResponses | Api::GrokCliResponses => match model.stream_idle_timeout_ms {
            Some(0) => None,
            Some(v) => Some(v),
            None => Some(
                provider_idle_fallback_ms(provider)
                    .or_else(|| is_grok_model_id(&model.id).then_some(LONG_REASONING_STREAM_IDLE_TIMEOUT_MS))
                    .unwrap_or(DEFAULT_STREAM_IDLE_TIMEOUT_MS),
            ),
        },
        // Azure·Codex: 인자 없는 `getOpenAIStreamIdleTimeoutMs()`.
        _ => Some(DEFAULT_STREAM_IDLE_TIMEOUT_MS),
    };
    let idle_ms = match options.stream_idle_timeout_ms {
        Some(v) => (v > 0).then_some(v),
        None => normalize(env_first(&IDLE_ENV), idle_fallback),
    };
    // Azure·Codex는 프로바이더 첫 이벤트 fallback을 넘기지 않는다.
    let first_fallback = match model.api {
        Api::AnthropicMessages | Api::OpenAiCompletions | Api::OpenAiResponses | Api::GrokCliResponses => provider_first_event_fallback_ms(provider),
        _ => None,
    }
    .unwrap_or(DEFAULT_STREAM_FIRST_EVENT_TIMEOUT_MS);
    let first_event_ms = match options.stream_first_event_timeout_ms {
        Some(v) => Some(v),
        // `getStreamFirstEventTimeoutMs(idle, fallback)`: 유휴 시간보다 짧지 않게.
        None => normalize(env_first(&["PI_STREAM_FIRST_EVENT_TIMEOUT_MS"]), Some(idle_ms.map_or(first_fallback, |i| first_fallback.max(i)))),
    };
    Timeouts { first_event_ms, idle_ms }
}

/// 원본 `classifyAnthropicEndpoint`.
pub(crate) fn anthropic_endpoint_class(base_url: &str) -> &'static str {
    let Ok(url) = reqwest::Url::parse(base_url) else { return "custom" };
    let canonical = url.scheme() == "https"
        && url.host_str() == Some("api.anthropic.com")
        && url.port().is_none_or(|p| p == 443)
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && (url.path().is_empty() || url.path() == "/");
    if canonical { "canonical" } else { "custom" }
}

/// 원본 `resolveAnthropicFirstEventWatchdogMs`: 사용자 주소의 큰 요청은 업로드 시간만큼 유예를 더한다.
pub(crate) fn anthropic_first_event_watchdog_ms(first_event_ms: Option<u64>, endpoint_class: &str, request_bytes: usize) -> Option<u64> {
    match first_event_ms {
        Some(ms) if ms > 0 && endpoint_class == "custom" && request_bytes >= ANTHROPIC_LARGE_REQUEST_BYTES => Some(ms + ANTHROPIC_CUSTOM_ENDPOINT_FIRST_EVENT_GRACE_MS),
        other => other,
    }
}

/// 원본 `resolveAnthropicFirstEventTimeoutMaxAttempts`.
pub(crate) fn anthropic_first_event_timeout_max_attempts(request_bytes: usize) -> u32 {
    if request_bytes >= ANTHROPIC_LARGE_REQUEST_BYTES { ANTHROPIC_LARGE_FIRST_EVENT_TIMEOUT_MAX_ATTEMPTS } else { ANTHROPIC_SMALL_FIRST_EVENT_TIMEOUT_MAX_ATTEMPTS }
}

/// 원본 `createAnthropicFirstEventTimeoutError`의 문구.
pub(crate) fn anthropic_first_event_timeout_message(elapsed_ms: u64, request_bytes: usize, endpoint_class: &str, first_event_ms: Option<u64>) -> String {
    let label = first_event_ms.map_or_else(|| "disabled".to_string(), |ms| format!("{ms}ms"));
    format!(
        "Anthropic stream timed out while waiting for the first event (elapsed={elapsed_ms}ms request_bytes={request_bytes} endpoint={endpoint_class} configured_timeout={label}; override with PI_STREAM_FIRST_EVENT_TIMEOUT_MS)"
    )
}

/// 원본 `iterateWithIdleTimeout`의 시계. 첫 진행 이벤트 전에는 시작 시각에서 잰 고정 마감을, 그 뒤에는 마지막 진행에서 잰 유휴 시간을 쓴다.
pub(crate) struct Watchdog {
    started: Instant,
    first_deadline: Option<Instant>,
    idle: Option<Duration>,
    awaiting_first: bool,
    last_progress: Instant,
}

impl Watchdog {
    /// `first_item_ms`가 없으면 원본처럼 유휴 시간을 첫 이벤트 감시에도 쓴다(`firstItemTimeoutMs ?? idleTimeoutMs`).
    pub(crate) fn start(first_item_ms: Option<u64>, idle_ms: Option<u64>) -> Self {
        let now = Instant::now();
        let first = first_item_ms.or(idle_ms).filter(|ms| *ms > 0);
        Self { started: now, first_deadline: first.map(|ms| now + Duration::from_millis(ms)), idle: idle_ms.filter(|ms| *ms > 0).map(Duration::from_millis), awaiting_first: true, last_progress: now }
    }

    pub(crate) fn awaiting_first(&self) -> bool {
        self.awaiting_first
    }

    pub(crate) fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// 다음 마감 시각(`Instant`). `None`이면 제한 없음. 단일 재사용 타이머(#8239)가 쓴다.
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        if self.awaiting_first {
            self.first_deadline
        } else {
            self.idle.map(|idle| self.last_progress + idle)
        }
    }

    /// 다음 청크를 기다릴 시간. `None`이면 제한 없음.
    #[allow(dead_code)]
    pub(crate) fn remaining(&self) -> Option<Duration> {
        let now = Instant::now();
        if self.awaiting_first {
            self.first_deadline.map(|d| d.saturating_duration_since(now))
        } else {
            self.idle.map(|idle| idle.saturating_sub(now.saturating_duration_since(self.last_progress)))
        }
    }

    /// 항목을 받았는데 첫 이벤트 마감이 이미 지났는가(원본: 받은 뒤 다시 확인해 타임아웃으로 처리한다).
    pub(crate) fn first_deadline_passed(&self) -> bool {
        self.awaiting_first && self.first_deadline.is_some_and(|d| Instant::now() >= d)
    }

    pub(crate) fn mark_progress(&mut self) {
        self.awaiting_first = false;
        self.last_progress = Instant::now();
    }

    /// 스트림이 자연스럽게 끝났다.
    pub(crate) fn mark_finished(&mut self) {
        self.awaiting_first = false;
    }
}

/// 프로바이더별 진행 판정기.
pub(crate) enum Progress {
    Anthropic {
        saw_message_start: bool,
        output_tokens: i64,
        silent_thinking_max: Option<Duration>,
        open_thinking: Option<(Value, Instant)>,
    },
    Completions,
    Responses,
    Codex {
        /// 함수 호출 인자 버퍼. 항목 id와 출력 순번 키가 같은 버퍼를 가리킬 수 있어 색인으로 공유한다.
        keys: HashMap<String, usize>,
        buffers: Vec<String>,
    },
    /// 판정이 없는 프로바이더: 이벤트마다 진행으로 본다.
    Any,
}

impl Progress {
    pub(crate) fn for_request(model: &Model, body: &Value, idle_ms: Option<u64>) -> Self {
        match model.api {
            Api::AnthropicMessages => {
                // 원본 `summarizedThinking`: 보낸 thinking의 `display`가 "summarized"일 때만 요약이 온다.
                let summarized = body.pointer("/thinking/display").and_then(Value::as_str) == Some("summarized");
                let silent_thinking_max = (!summarized).then_some(idle_ms).flatten().filter(|ms| *ms > 0).map(|ms| Duration::from_millis(ms) * ANTHROPIC_SILENT_THINKING_IDLE_WINDOWS);
                Self::Anthropic { saw_message_start: false, output_tokens: -1, silent_thinking_max, open_thinking: None }
            }
            Api::OpenAiCompletions => Self::Completions,
            Api::OpenAiResponses | Api::AzureOpenAiResponses | Api::GrokCliResponses => Self::Responses,
            Api::OpenAiCodexResponses => Self::Codex { keys: HashMap::new(), buffers: Vec::new() },
            _ => Self::Any,
        }
    }

    /// SSE 이벤트 하나가 진행인가. `[DONE]`·빈 data처럼 SDK가 항목으로 내지 않는 것은 `None`.
    pub(crate) fn classify_sse(&mut self, data: &str) -> Option<bool> {
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return None;
        }
        let value: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            // 해석 못 하는 이벤트는 디코더가 오류로 처리한다. 진행 판정에서는 객체가 아니므로 진행 아님.
            Err(_) => return Some(matches!(self, Self::Any)),
        };
        Some(self.classify(&value))
    }

    pub(crate) fn classify(&mut self, event: &Value) -> bool {
        match self {
            Self::Any => true,
            Self::Completions => is_completions_progress(event),
            Self::Responses => event.get("type").and_then(Value::as_str).is_some_and(|t| RESPONSES_PROGRESS.contains(&t)),
            Self::Codex { keys, buffers } => classify_codex(keys, buffers, event),
            Self::Anthropic { saw_message_start, output_tokens, silent_thinking_max, open_thinking } => {
                let ty = event.get("type").and_then(Value::as_str);
                // 원본 래퍼: `message_start` 전의 이벤트는 진행이 아니다.
                let gated = !*saw_message_start && ty != Some("message_start");
                if ty == Some("message_start") {
                    *saw_message_start = true;
                }
                if gated {
                    return false;
                }
                classify_anthropic(event, output_tokens, *silent_thinking_max, open_thinking)
            }
        }
    }
}

fn classify_anthropic(event: &Value, output_tokens: &mut i64, silent_max: Option<Duration>, open_thinking: &mut Option<(Value, Instant)>) -> bool {
    let Some(ty) = event.get("type").and_then(Value::as_str) else { return false };
    let non_empty = |v: Option<&Value>| v.and_then(Value::as_str).is_some_and(|s| !s.is_empty());
    match ty {
        "ping" => silent_max.is_some_and(|max| open_thinking.as_ref().is_some_and(|(_, at)| at.elapsed() < max)),
        "content_block_start" => {
            let thinking = event.pointer("/content_block/type").and_then(Value::as_str) == Some("thinking");
            *open_thinking = thinking.then(|| (event.get("index").cloned().unwrap_or(Value::Null), Instant::now()));
            true
        }
        "content_block_stop" => {
            if open_thinking.as_ref().is_some_and(|(i, _)| Some(i) == event.get("index")) {
                *open_thinking = None;
            }
            true
        }
        "message_start" | "message_stop" => true,
        "content_block_delta" => {
            let Some(delta) = event.get("delta").filter(|d| d.is_object()) else { return false };
            ["text", "thinking", "partial_json", "signature"].iter().any(|k| non_empty(delta.get(*k)))
        }
        "message_delta" => {
            if event.get("delta").filter(|d| d.is_object()).and_then(|d| d.get("stop_reason")).is_some_and(|s| !s.is_null()) {
                return true;
            }
            let Some(tokens) = event.pointer("/usage/output_tokens").and_then(Value::as_f64) else { return false };
            let tokens = tokens as i64;
            if tokens <= *output_tokens {
                return false;
            }
            *output_tokens = tokens;
            true
        }
        _ => false,
    }
}

/// JS 참값 판정(객체·배열·0이 아닌 수·빈 문자열이 아닌 문자열·true).
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// 원본 `isOpenAICompletionsProgressChunk`: 역할만 있는 머리 청크는 진행이 아니다.
fn is_completions_progress(chunk: &Value) -> bool {
    if !chunk.is_object() {
        return false;
    }
    if truthy(chunk.get("usage")) {
        return true;
    }
    let Some(choice) = chunk.get("choices").and_then(Value::as_array).and_then(|c| c.first()) else { return false };
    if truthy(choice.get("finish_reason")) || truthy(choice.get("usage")) {
        return true;
    }
    let Some(delta) = choice.get("delta").filter(|d| truthy(Some(d))) else { return false };
    let non_empty_str = |k: &str| delta.get(k).and_then(Value::as_str).is_some_and(|s| !s.is_empty());
    let content = match delta.get("content") {
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        _ => false,
    };
    content
        || delta.get("tool_calls").and_then(Value::as_array).is_some_and(|a| !a.is_empty())
        || ["reasoning", "reasoning_content", "reasoning_text", "refusal"].iter().any(|k| non_empty_str(k))
}

/// 원본 `OPENAI_RESPONSES_PROGRESS_EVENT_TYPES`.
const RESPONSES_PROGRESS: &[&str] = &[
    "response.created",
    "response.output_item.added",
    "response.reasoning_summary_part.added",
    "response.reasoning_summary_text.delta",
    "response.reasoning_summary_part.done",
    "response.reasoning_text.delta",
    "response.content_part.added",
    "response.output_text.delta",
    "response.refusal.delta",
    "response.function_call_arguments.delta",
    "response.function_call_arguments.done",
    "response.custom_tool_call_input.delta",
    "response.custom_tool_call_input.done",
    "response.output_item.done",
    "response.completed",
    "response.incomplete",
    "response.failed",
    "error",
];

fn codex_argument_key(event: &Value) -> Option<String> {
    if let Some(id) = event.get("item_id").and_then(Value::as_str) {
        return Some(format!("item:{id}"));
    }
    event.get("output_index").filter(|v| v.is_number()).map(|n| format!("output:{n}"))
}

/// 원본 `createCodexStreamProgressClassifier`: Responses 유형에 `response.done`을 더하고, 빈 델타와
/// 이미 완성된 함수 인자 뒤의 공백 델타는 진행으로 보지 않는다.
fn classify_codex(keys: &mut HashMap<String, usize>, buffers: &mut Vec<String>, event: &Value) -> bool {
    let Some(ty) = event.get("type").and_then(Value::as_str) else { return false };
    if !(RESPONSES_PROGRESS.contains(&ty) || ty == "response.done") {
        return false;
    }
    if ty.ends_with(".delta") {
        let Some(delta) = event.get("delta").and_then(Value::as_str).filter(|d| !d.is_empty()) else { return false };
        if ty != "response.function_call_arguments.delta" {
            return true;
        }
        let Some(key) = codex_argument_key(event) else { return true };
        let slot = *keys.entry(key).or_insert_with(|| {
            buffers.push(String::new());
            buffers.len() - 1
        });
        let was_complete = delta.trim().is_empty() && serde_json::from_str::<Value>(&buffers[slot]).is_ok();
        buffers[slot].push_str(delta);
        return !was_complete;
    }
    if ty == "response.output_item.added"
        && let Some(item) = event.get("item").filter(|i| i.is_object())
        && item.get("type").and_then(Value::as_str) == Some("function_call")
        && let Some(args) = item.get("arguments").and_then(Value::as_str)
    {
        buffers.push(args.to_string());
        let slot = buffers.len() - 1;
        if let Some(id) = item.get("id").and_then(Value::as_str) {
            keys.insert(format!("item:{id}"), slot);
        }
        if let Some(n) = event.get("output_index").filter(|v| v.is_number()) {
            keys.insert(format!("output:{n}"), slot);
        }
    }
    if ty == "response.function_call_arguments.done"
        && let Some(slot) = codex_argument_key(event).and_then(|k| keys.get(&k).copied())
        && let Some(args) = event.get("arguments").and_then(Value::as_str)
    {
        buffers[slot] = args.to_string();
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::model;
    use serde_json::json;

    fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |n| pairs.iter().find(|(k, _)| *k == n).map(|(_, v)| v.to_string())
    }

    #[test]
    fn 감시_시간_해석은_원본_순서를_따른다() {
        let anth = model(Api::AnthropicMessages, "anthropic", "claude-sonnet-4-5");
        let opts = StreamOptions::default();
        let none = env_of(&[]);
        // anthropic 공급자는 유휴 600초, 첫 이벤트는 기본 900초(유휴보다 짧지 않음).
        assert_eq!(resolve_with(&anth, &opts, &none), Timeouts { first_event_ms: Some(900_000), idle_ms: Some(600_000) });
        // 같은 API라도 다른 공급자는 기본 900초·900초.
        let zc = model(Api::AnthropicMessages, "glm-zcode", "glm-4.6");
        assert_eq!(resolve_with(&zc, &opts, &none), Timeouts { first_event_ms: Some(900_000), idle_ms: Some(900_000) });
        // kimi-code 유휴 900초가 첫 이벤트 기본 300초보다 크므로 max(300초, 900초) = 900초.
        let kimi = model(Api::AnthropicMessages, "kimi-code", "k2");
        assert_eq!(resolve_with(&kimi, &opts, &none).first_event_ms, Some(900_000));
        // grok 모델 id는 공급자와 상관없이 300초.
        let grok = model(Api::OpenAiCompletions, "openrouter", "x-ai/grok-4");
        assert_eq!(resolve_with(&grok, &opts, &none).idle_ms, Some(300_000));
        assert_eq!(resolve_with(&model(Api::OpenAiCompletions, "openrouter", "grokking"), &opts, &none).idle_ms, Some(900_000));
        // 유휴를 끄면 첫 이벤트는 기본 900초로 남는다.
        let off = env_of(&[("PI_STREAM_IDLE_TIMEOUT_MS", "0")]);
        assert_eq!(resolve_with(&zc, &opts, &off), Timeouts { first_event_ms: Some(900_000), idle_ms: None });
        // 첫 이벤트 env는 유휴 바닥을 무시한다.
        let fe = env_of(&[("PI_STREAM_FIRST_EVENT_TIMEOUT_MS", "1500")]);
        assert_eq!(resolve_with(&anth, &opts, &fe).first_event_ms, Some(1500));
        // 숫자가 아닌 env는 fallback, 소수는 자른다.
        assert_eq!(resolve_with(&zc, &opts, &env_of(&[("PI_STREAM_IDLE_TIMEOUT_MS", "abc")])).idle_ms, Some(900_000));
        assert_eq!(resolve_with(&zc, &opts, &env_of(&[("PI_STREAM_IDLE_TIMEOUT_MS", "2500.9")])).idle_ms, Some(2500));
        // 호출자 옵션이 env보다 앞선다.
        let o = StreamOptions { stream_idle_timeout_ms: Some(7000), stream_first_event_timeout_ms: Some(0), ..Default::default() };
        assert_eq!(resolve_with(&zc, &o, &fe), Timeouts { first_event_ms: Some(0), idle_ms: Some(7000) });
        assert_eq!(anthropic_first_event_watchdog_ms(Some(0), "custom", ANTHROPIC_LARGE_REQUEST_BYTES), Some(0));
    }

    #[test]
    fn models_yml_유휴_시간은_내장_기본값을_대신하고_env가_앞선다() {
        let opts = StreamOptions::default();
        let none = env_of(&[]);
        let mut comp = model(Api::OpenAiCompletions, "p", "m");
        comp.stream_idle_timeout_ms = Some(1500);
        assert_eq!(resolve_with(&comp, &opts, &none), Timeouts { first_event_ms: Some(900_000), idle_ms: Some(1500) });
        // env가 모델 값보다 앞선다.
        assert_eq!(resolve_with(&comp, &opts, &env_of(&[("PI_STREAM_IDLE_TIMEOUT_MS", "900")])).idle_ms, Some(900));
        // 0은 내장 기본값을 끄고 env만 남긴다.
        comp.stream_idle_timeout_ms = Some(0);
        assert_eq!(resolve_with(&comp, &opts, &none).idle_ms, None);
        assert_eq!(resolve_with(&comp, &opts, &env_of(&[("PI_STREAM_IDLE_TIMEOUT_MS", "900")])).idle_ms, Some(900));
        let mut resp = model(Api::OpenAiResponses, "p", "m");
        resp.stream_idle_timeout_ms = Some(2500);
        assert_eq!(resolve_with(&resp, &opts, &none).idle_ms, Some(2500));
    }

    #[test]
    fn anthropic_주소_분류와_유예() {
        assert_eq!(anthropic_endpoint_class("https://api.anthropic.com"), "canonical");
        assert_eq!(anthropic_endpoint_class("https://API.anthropic.com:443/"), "canonical");
        assert_eq!(anthropic_endpoint_class("https://api.anthropic.com/v1"), "custom");
        assert_eq!(anthropic_endpoint_class("http://127.0.0.1:9"), "custom");
        assert_eq!(anthropic_endpoint_class(""), "custom");
        assert_eq!(anthropic_first_event_watchdog_ms(Some(1000), "custom", ANTHROPIC_LARGE_REQUEST_BYTES), Some(121_000));
        assert_eq!(anthropic_first_event_watchdog_ms(Some(1000), "canonical", ANTHROPIC_LARGE_REQUEST_BYTES), Some(1000));
        assert_eq!(anthropic_first_event_watchdog_ms(Some(1000), "custom", 10), Some(1000));
        assert_eq!(anthropic_first_event_timeout_max_attempts(10), 2);
        assert_eq!(anthropic_first_event_timeout_max_attempts(ANTHROPIC_LARGE_REQUEST_BYTES), 1);
        assert_eq!(
            anthropic_first_event_timeout_message(1500, 17021, "custom", Some(1500)),
            "Anthropic stream timed out while waiting for the first event (elapsed=1500ms request_bytes=17021 endpoint=custom configured_timeout=1500ms; override with PI_STREAM_FIRST_EVENT_TIMEOUT_MS)"
        );
        assert!(anthropic_first_event_timeout_message(1, 2, "canonical", None).contains("configured_timeout=disabled;"));
    }

    #[test]
    fn anthropic_진행_판정() {
        let m = model(Api::AnthropicMessages, "anthropic", "claude-sonnet-4-5");
        let mut p = Progress::for_request(&m, &json!({}), Some(1000));
        // message_start 전의 ping·델타는 진행이 아니다.
        assert!(!p.classify(&json!({"type": "ping"})));
        assert!(!p.classify(&json!({"type": "content_block_delta", "delta": {"text": "a"}})));
        assert!(p.classify(&json!({"type": "message_start"})));
        assert!(!p.classify(&json!({"type": "ping"})), "열린 thinking 블록이 없으면 ping은 진행이 아니다");
        assert!(p.classify(&json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking"}})));
        assert!(p.classify(&json!({"type": "ping"})), "요약 없는 thinking 중의 ping은 진행");
        assert!(!p.classify(&json!({"type": "content_block_delta", "delta": {"thinking": ""}})));
        assert!(p.classify(&json!({"type": "content_block_stop", "index": 0})));
        assert!(!p.classify(&json!({"type": "ping"})));
        assert!(p.classify(&json!({"type": "message_delta", "usage": {"output_tokens": 3}})));
        assert!(!p.classify(&json!({"type": "message_delta", "usage": {"output_tokens": 3}})), "같은 토큰 수는 진행이 아니다");
        assert!(p.classify(&json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 3}})));
        // 요약을 요청했으면 ping은 진행이 아니다.
        let mut s = Progress::for_request(&m, &json!({"thinking": {"display": "summarized"}}), Some(1000));
        s.classify(&json!({"type": "message_start"}));
        s.classify(&json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking"}}));
        assert!(!s.classify(&json!({"type": "ping"})));
    }

    #[test]
    fn openai_진행_판정() {
        let mut c = Progress::Completions;
        assert_eq!(c.classify_sse("[DONE]"), None);
        assert_eq!(c.classify_sse(r#"{"choices":[{"delta":{"role":"assistant"}}]}"#), Some(false));
        assert_eq!(c.classify_sse(r#"{"choices":[{"delta":{"content":""}}]}"#), Some(false));
        assert_eq!(c.classify_sse(r#"{"choices":[{"delta":{"content":"x"}}]}"#), Some(true));
        assert_eq!(c.classify_sse(r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#), Some(true));
        assert_eq!(c.classify_sse(r#"{"choices":[],"usage":{"total_tokens":1}}"#), Some(true));
        let mut r = Progress::Responses;
        assert_eq!(r.classify_sse(r#"{"type":"response.in_progress"}"#), Some(false));
        assert_eq!(r.classify_sse(r#"{"type":"response.created"}"#), Some(true));
        assert_eq!(r.classify_sse(r#"{"type":"response.done"}"#), Some(false));
        let mut x = Progress::Codex { keys: HashMap::new(), buffers: Vec::new() };
        assert!(x.classify(&json!({"type": "response.done"})));
        assert!(!x.classify(&json!({"type": "response.output_text.delta", "delta": ""})));
        assert!(x.classify(&json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "function_call", "id": "fc", "arguments": ""}})));
        assert!(x.classify(&json!({"type": "response.function_call_arguments.delta", "item_id": "fc", "delta": "{}"})));
        assert!(!x.classify(&json!({"type": "response.function_call_arguments.delta", "output_index": 0, "delta": "  "})), "완성된 인자 뒤의 공백 델타");
        assert!(x.classify(&json!({"type": "response.function_call_arguments.delta", "item_id": "other", "delta": " "})), "새 버퍼의 공백은 진행");
    }

    #[test]
    fn 감시_시계() {
        let w = Watchdog::start(None, Some(50));
        assert!(w.awaiting_first());
        assert!(w.remaining().is_some_and(|d| d <= Duration::from_millis(50)), "첫 이벤트 시간이 없으면 유휴 시간을 쓴다");
        let mut w = Watchdog::start(Some(0), None);
        assert_eq!(w.remaining(), None);
        w.mark_progress();
        assert_eq!(w.remaining(), None);
        assert!(!w.first_deadline_passed());
        let w = Watchdog::start(Some(1), Some(10_000));
        std::thread::sleep(Duration::from_millis(5));
        assert!(w.first_deadline_passed());
        assert_eq!(w.remaining(), Some(Duration::ZERO));
    }
}

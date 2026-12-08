//! OpenAI Chat Completions(`openai-completions`) 요청 생성과 SSE 디코더. 근거: recon/02 §4.2, §5.4.
//!
//! 도구는 원본 `convertTools`처럼 `tool_wire`로 손질하고 `supportsStrictMode`·`toolStrictMode`(mixed·all_strict·none)에 따라 strict를
//! 싣는다. 모두 strict로 보낸 요청이 strict를 탓해 400·422로 거절되면 한 번 strict 없이 다시 보내고(`lib.rs`), OpenRouter Anthropic의
//! 문법 크기 거절이면 그 세션 내내 strict를 끈다.
//!
//! 미구현(프로바이더 특례·비목표):
//! 서비스 티어/샘플링 확장 옵션(`top_p` 등 StreamOptions에 없는 값), `tool_choice`의 모델별 지원 등급 낮추기(`resolveToolChoice`),
//! 네트워크 오류 청크 재시도, 반복 가드 옵션(`repetitionGuard`: 코딩 에이전트는 넘기지 않아 기본값인 글 채널 끔·추론 채널 12회만 쓴다).
//!
//! 의도된 차이: `requiresThinkingAsText`(Mistral 기본)에서 글과 추론이 함께 든 assistant 턴을 원본은 `unshift is not a function`
//! TypeError로 보내지 못한다. 여기서는 추론 글 조각 뒤에 답 글 조각을 둔다.

use crate::common::{
    Assembler, Failure, NON_VISION_IMAGE_PLACEHOLDER, OPENAI_DEFAULT_BASE_URL, RequestParts, calculate_cost, compat_bool,
    data_url, host_matches, host_of, join_url, put_header, resolve_max_tokens, sanitize_id, short_hash,
};
use crate::composer_discipline::{COMPOSER_EDIT_DISCIPLINE_PROMPT, is_composer_harness_model};
use crate::partial_json::{finalize_tool_arguments, parse_streaming_json};
use crate::unicode_escape::capture_unicode_escape_evidence;
use crate::sse::SseEvent;
use crate::stream_filters::{
    DEFAULT_REPETITION_THRESHOLD, DsmlToolCallHealer, HealedToolCall, MINIMAX_THINK_CLOSE_TAGS, MINIMAX_THINK_OPEN_TAGS,
    REPETITION_GUARD_STOP_MESSAGE, StreamRepetitionGuard, ToolCallHealer, ToolFenceStripper, VeniceMalformedDsmlFilter,
    find_first_tag, model_may_leak_kimi_tool_calls, strip_deepseek_special_tokens,
    trailing_partial_deepseek_token_len, trailing_partial_tag_len,
};
use crate::transform::transform_messages;
use gjc_core::{
    AssistantContent, AssistantMessage, AssistantMessageEvent as E, Context, DeveloperMessage, Effort, Message, Model, StopReason,
    StreamOptions, TextContent, ThinkingContent, ToolCall, ToolChoice, ToolSpec, UserContent, UserContentBlock, UserMessage,
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant};

/// 요청 주소가 추론 강도 제어를 확인해 둔 곳인가(원본 `isAuditedOpenAIReasoningTransport`, `openai-completions-compat.ts:103`).
pub(crate) fn is_audited_reasoning_transport(model: &Model) -> bool {
    if model.base_url.trim().is_empty() && (model.provider == "openai" || model.provider == "azure-openai") {
        return true;
    }
    let host = host_of(&model.base_url);
    AUDITED_REASONING_EFFORT_HOST_SUFFIXES.iter().any(|s| host_matches(host.as_deref(), s))
}

const AUDITED_REASONING_EFFORT_HOST_SUFFIXES: &[&str] = &[
    "api.openai.com",
    "chatgpt.com",
    "openai.azure.com",
    "models.inference.ai.azure.com",
    "api.githubcopilot.com",
    "openrouter.ai",
    "api.cerebras.ai",
    "api.together.xyz",
    "fireworks.ai",
    "api.groq.com",
    "deepseek.com",
    "deepinfra.com",
    "mistral.ai",
    "api.x.ai",
    "api.z.ai",
    "api.kilo.ai",
    "opencode.ai",
    "api.moonshot.ai",
    "api.kimi.com",
    "maas.aliyuncs.com",
    "dashscope.aliyuncs.com",
    "dashscope-intl.aliyuncs.com",
    "bizrouter.ai",
    "cloud.gitlab.com",
    "huggingface.co",
    "labs.jb.gg",
    "mara.com",
    "nano-gpt.com",
    "nvidia.com",
    "opengateway.ai",
    "baidubce.com",
    "venice.ai",
    "xiaomimimo.com",
    "zenmux.ai",
];

/// 해석된 compat 설정(원본 `detectOpenAICompat` + `model.compat` 덮어쓰기).
#[derive(Debug, Clone)]
pub struct Compat {
    pub supports_store: bool,
    pub supports_developer_role: bool,
    pub supports_multiple_system_messages: bool,
    pub supports_reasoning_effort: bool,
    pub reasoning_effort_map: BTreeMap<String, String>,
    pub supports_usage_in_streaming: bool,
    pub max_tokens_field: String,
    pub requires_tool_result_name: bool,
    pub requires_thinking_as_text: bool,
    pub requires_mistral_tool_ids: bool,
    pub thinking_format: String,
    pub reasoning_content_field: String,
    pub requires_reasoning_content_for_tool_calls: bool,
    pub allows_synthetic_reasoning_content: bool,
    pub requires_assistant_content_for_tool_calls: bool,
    pub send_session_headers: bool,
    /// 원본 `supportsStrictMode`(`detectStrictModeSupport`): 도구 `strict`를 받는 끝점인가.
    pub supports_strict_mode: bool,
    /// 원본 `toolStrictMode`: `all_strict`(모두 strict일 때만 싣는다)·`none`·`mixed`(도구마다).
    pub tool_strict_mode: String,
    /// 원본 `disableReasoningOnToolChoice`: `tool_choice`를 싣는 요청에서 추론 필드를 뺀다(DeepSeek 추론 모델, OpenRouter 제외).
    pub disable_reasoning_on_tool_choice: bool,
    /// 원본 `disableReasoningOnForcedToolChoice`: 강제 `tool_choice`(auto·none 외) 요청에서 추론을 끈다(Kimi·Anthropic·opencode-go 추론).
    pub disable_reasoning_on_forced_tool_choice: bool,
    /// 원본 `supportsToolChoice`(감지: DeepSeek 직통 추론 모델은 거짓)·`supportsForcedToolChoice`(감지: opencode-go Kimi 추론 모델은 거짓)·
    /// `toolChoiceSupport`(감지값 없음). `resolveToolChoice`가 이 셋으로 보낼 수 있는 등급을 정한다.
    pub supports_tool_choice: bool,
    pub supports_forced_tool_choice: bool,
    pub tool_choice_support: Option<String>,
    /// 원본 `requiresAssistantAfterToolResult`: 도구 결과 바로 뒤 user 메시지 앞에 다리 assistant를 넣고, assistant 내용을 빈 글로 시작한다.
    pub requires_assistant_after_tool_result: bool,
}

fn is_kimi_model(id: &str) -> bool {
    id.contains("moonshotai/kimi") || id.to_ascii_lowercase().split('/').any(|seg| seg.starts_with("kimi-") || seg.starts_with("kimi."))
}

/// 원본 `detectStrictModeSupport`(`openai-completions-compat.ts:165`): 공급자 id가 먼저, 아니면 주소 조각으로 본다.
fn detect_strict_mode_support(provider: &str, base_url: &str) -> bool {
    if matches!(provider, "openai" | "openrouter" | "cerebras" | "together" | "github-copilot" | "zenmux") {
        return true;
    }
    let url = base_url.to_ascii_lowercase();
    [
        "api.openai.com",
        ".openai.azure.com",
        "models.inference.ai.azure.com",
        "api.cerebras.ai",
        "api.together.xyz",
        "openrouter.ai",
        "api.deepseek.com",
        "deepseek.com",
    ]
    .iter()
    .any(|s| url.contains(s))
}

/// 원본 `convertTools`(`openai-completions.ts:2489`). 요청한 strict 방식(`override`가 compat보다 앞선다)에 따라 도구마다
/// strict 스키마를 실을지 정한다. `all_strict`는 모든 도구가 strict로 강제될 때만 유지되고, 아니면 `none`이 된다.
/// 돌려주는 두 번째 값은 실제로 쓴 방식이다(원본 `toolStrictMode`).
fn convert_tools(tools: &[ToolSpec], compat: &Compat, strict_override: Option<&str>) -> (Vec<Value>, &'static str) {
    let no_strict = crate::common::env_flag(&["GJC_NO_STRICT", "PI_NO_STRICT"]);
    let adapted: Vec<(&ToolSpec, Value, Value, bool)> = tools
        .iter()
        .map(|t| {
            // `ToolSpec`에는 `strict`가 없어 도구는 모두 strict를 거부하지 않은 것으로 본다(Responses와 같다).
            let strict = !no_strict && compat.supports_strict_mode;
            let base = crate::tool_wire::flat_wire_schema(&t.parameters);
            let (params, strict) = if strict { crate::strict_schema::try_enforce(&base) } else { (base.clone(), false) };
            (t, base, params, strict)
        })
        .collect();
    let mode = match strict_override.unwrap_or(compat.tool_strict_mode.as_str()) {
        "none" => "none",
        "all_strict" if adapted.iter().all(|a| a.3) => "all_strict",
        "all_strict" => "none",
        _ => "mixed",
    };
    let out = adapted
        .into_iter()
        .map(|(t, base, params, strict)| {
            let include = mode == "all_strict" || (mode == "mixed" && strict);
            let mut function = json!({"name": t.name, "description": t.description, "parameters": if include { params } else { base }});
            // 받지 않는 필드를 거절하는 공급자가 있어 strict일 때만 싣는다.
            if include {
                function["strict"] = json!(true);
            }
            json!({"type": "function", "function": function})
        })
        .collect();
    (out, mode)
}

/// 원본 `shouldRetryWithoutStrictTools`: 모두 strict로 보낸 요청을 400·422로 거절하며 strict를 탓하면, strict 없이 한 번 다시 보낸다.
pub(crate) fn should_retry_without_strict_tools(model: &Model, body: &Value, status: u16, text: &str) -> bool {
    if model.api != gjc_core::Api::OpenAiCompletions || !(status == 400 || status == 422) {
        return false;
    }
    let Some(tools) = body.get("tools").and_then(Value::as_array).filter(|t| !t.is_empty()) else { return false };
    // 실제로 쓴 방식이 `all_strict`였는가: 요청 방식이 `all_strict`이고 모든 도구에 strict가 실렸다.
    if resolve_compat(model).tool_strict_mode != "all_strict" || !tools.iter().all(|t| t["function"]["strict"] == true) {
        return false;
    }
    static RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)wrong_api_format|mixed values for 'strict'|tools?\b.*strict|\bstrict\b.*tool").expect("고정 정규식"));
    RE.is_match(text)
}

/// 원본 `isOpenRouterAnthropicModel` + `isCompiledGrammarTooLargeStrictError`: OpenRouter의 Anthropic 모델이 strict 문법이
/// 너무 크다고 400을 내면 이 세션에서는 strict를 끄고 다시 보낸다.
pub(crate) fn is_compiled_grammar_too_large(model: &Model, status: u16, text: &str) -> bool {
    model.api == gjc_core::Api::OpenAiCompletions
        && model.provider == "openrouter"
        && model.id.to_ascii_lowercase().starts_with("anthropic/")
        && status == 400
        && {
            let lower = text.to_ascii_lowercase();
            lower.contains("invalid_request_error") && lower.contains("compiled grammar") && lower.contains("too large")
        }
}

/// 원본 `getOpenAICompletionsProviderSessionState`의 키.
pub(crate) fn strict_state_key(model: &Model) -> String {
    format!("openai-completions:{}:{}:{}", model.provider, model.base_url, model.id)
}

/// 프로바이더·baseUrl·모델 id로 기본 compat를 감지하고 `model.compat`로 덮어쓴다.
pub fn resolve_compat(model: &Model) -> Compat {
    let provider = model.provider.as_str();
    let base = model.base_url.as_str();
    let host = host_of(base);
    let h = host.as_deref();
    let lower_id = model.id.to_ascii_lowercase();
    let lower_name = model.name.to_ascii_lowercase();
    let is_cerebras = provider == "cerebras" || host_matches(h, "cerebras.ai");
    let is_zai = host_matches(h, "api.z.ai");
    let is_kilo = host_matches(h, "api.kilo.ai");
    let is_kimi = is_kimi_model(&model.id);
    static ANTHROPIC_ID: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)(^|/)(claude[-.]|anthropic/)").expect("고정 정규식"));
    let is_anthropic_model = provider == "anthropic" || base.contains("api.anthropic.com") || ANTHROPIC_ID.is_match(&model.id);
    let is_moonshot_kimi = is_kimi && (host_matches(h, "api.moonshot.ai") || host_matches(h, "api.kimi.com"));
    let is_alibaba =
        host_matches(h, "maas.aliyuncs.com") || host_matches(h, "dashscope.aliyuncs.com") || host_matches(h, "dashscope-intl.aliyuncs.com");
    let is_qwen = lower_id.contains("qwen");
    let is_deepseek_family =
        provider == "deepseek" || base.contains("deepseek.com") || lower_id.contains("deepseek") || lower_name.contains("deepseek");
    let is_direct_deepseek_api = provider == "deepseek" || base.contains("api.deepseek.com");
    let is_direct_deepseek_reasoning = is_direct_deepseek_api && is_deepseek_family && model.reasoning;
    let is_non_standard = is_cerebras
        || provider == "xai"
        || base.contains("api.x.ai")
        || provider == "mistral"
        || base.contains("mistral.ai")
        || base.contains("chutes.ai")
        || base.contains("deepseek.com")
        || base.contains("fireworks.ai")
        || is_alibaba
        || is_zai
        || is_kilo
        || is_qwen
        || provider == "opencode-zen"
        || provider == "opencode-go"
        || base.contains("opencode.ai");
    let is_opencode_provider = provider == "opencode-go" || provider == "opencode-zen";
    let is_mistral = provider == "mistral" || base.contains("mistral.ai");
    let use_max_tokens = is_mistral || base.contains("chutes.ai") || base.contains("fireworks.ai") || is_direct_deepseek_api;
    let is_grok = provider == "xai" || base.contains("api.x.ai") || crate::model_family::parse_grok_generation(&model.id).is_some();
    let is_openai_host = provider == "openai" || base.contains("api.openai.com");
    let is_azure_host = provider == "azure"
        || base.contains(".openai.azure.com")
        || base.contains("models.inference.ai.azure.com")
        || base.contains("azure.com/openai");
    let is_openrouter = host_matches(h, "openrouter.ai");
    let is_together = provider == "together" || base.contains("api.together.xyz");
    let is_fireworks = base.contains("fireworks.ai");
    let is_groq = provider == "groq" || base.contains("api.groq.com");
    let is_copilot = provider == "github-copilot";
    let is_zenmux = provider == "zenmux";
    let audited = AUDITED_REASONING_EFFORT_HOST_SUFFIXES.iter().any(|s| host_matches(h, s));
    let is_minimax = provider == "minimax-code" || provider == "minimax-code-cn" || base.contains("api.minimax.io") || base.contains("api.minimaxi.com");
    let is_qwen_portal = provider == "qwen-portal" || base.contains("portal.qwen.ai");
    let multi_system_default = !is_minimax
        && !is_alibaba
        && !is_qwen_portal
        && (is_openai_host
            || is_azure_host
            || is_openrouter
            || is_cerebras
            || is_together
            || is_fireworks
            || is_groq
            || is_deepseek_family
            || is_mistral
            || is_grok
            || is_zai
            || is_copilot
            || is_zenmux);

    let mut effort_map: BTreeMap<String, String> = BTreeMap::new();
    if provider == "groq" && model.id == "qwen/qwen3-32b" {
        for e in ["minimal", "low", "medium", "high", "xhigh", "max"] {
            effort_map.insert(e.into(), "default".into());
        }
    } else if is_deepseek_family && model.reasoning {
        for (k, v) in [("minimal", "high"), ("low", "high"), ("medium", "high"), ("high", "high"), ("xhigh", "max"), ("max", "max")] {
            effort_map.insert(k.into(), v.into());
        }
    } else if is_fireworks {
        effort_map.insert("minimal".into(), "none".into());
    }

    let mut c = Compat {
        supports_store: !is_non_standard,
        supports_developer_role: !is_non_standard,
        supports_multiple_system_messages: multi_system_default,
        supports_reasoning_effort: audited && ((!is_grok && !is_zai) || is_openrouter || crate::model_family::is_direct_xai_reasoning_effort_model(model)),
        reasoning_effort_map: effort_map,
        supports_usage_in_streaming: !is_cerebras,
        max_tokens_field: if use_max_tokens { "max_tokens" } else { "max_completion_tokens" }.into(),
        requires_tool_result_name: is_mistral,
        requires_thinking_as_text: is_mistral,
        requires_mistral_tool_ids: is_mistral,
        thinking_format: if audited && (is_zai || is_moonshot_kimi) {
            "zai"
        } else if audited && is_openrouter {
            "openrouter"
        } else if audited && is_alibaba && is_qwen {
            "qwen"
        } else {
            "openai"
        }
        .into(),
        reasoning_content_field: "reasoning_content".into(),
        requires_reasoning_content_for_tool_calls: (is_kimi && !is_opencode_provider)
            || (is_deepseek_family && model.reasoning)
            || ((provider == "openrouter" || base.contains("openrouter.ai")) && model.reasoning),
        allows_synthetic_reasoning_content: !is_deepseek_family || !model.reasoning,
        requires_assistant_content_for_tool_calls: is_kimi || is_direct_deepseek_reasoning,
        send_session_headers: false,
        supports_strict_mode: detect_strict_mode_support(provider, base) && !(is_deepseek_family && is_openrouter),
        tool_strict_mode: if is_cerebras { "all_strict" } else { "mixed" }.into(),
        disable_reasoning_on_tool_choice: is_deepseek_family && model.reasoning && !is_openrouter,
        disable_reasoning_on_forced_tool_choice: is_kimi || is_anthropic_model || (provider == "opencode-go" && model.reasoning),
        requires_assistant_after_tool_result: false,
        supports_tool_choice: !(is_direct_deepseek_api && is_deepseek_family && model.reasoning),
        supports_forced_tool_choice: !(provider == "opencode-go" && is_kimi && model.reasoning),
        tool_choice_support: None,
    };

    // `model.compat` 덮어쓰기.
    let b = |k: &str| compat_bool(model, k);
    if let Some(v) = b("supportsStore") {
        c.supports_store = v;
    }
    if let Some(v) = b("supportsDeveloperRole") {
        c.supports_developer_role = v;
    }
    if let Some(v) = b("supportsMultipleSystemMessages") {
        c.supports_multiple_system_messages = v;
    }
    if let Some(v) = b("supportsReasoningEffort") {
        c.supports_reasoning_effort = v;
    }
    if let Some(v) = b("supportsUsageInStreaming") {
        c.supports_usage_in_streaming = v;
    }
    if let Some(v) = b("requiresToolResultName") {
        c.requires_tool_result_name = v;
    }
    if let Some(v) = b("requiresThinkingAsText") {
        c.requires_thinking_as_text = v;
    }
    if let Some(v) = b("requiresMistralToolIds") {
        c.requires_mistral_tool_ids = v;
    }
    if let Some(v) = b("requiresReasoningContentForToolCalls") {
        c.requires_reasoning_content_for_tool_calls = v;
    }
    if let Some(v) = b("requiresAssistantContentForToolCalls") {
        c.requires_assistant_content_for_tool_calls = v;
    }
    if let Some(v) = b("sendSessionHeaders") {
        c.send_session_headers = v;
    }
    if let Some(v) = b("supportsStrictMode") {
        c.supports_strict_mode = v;
    }
    if let Some(v) = b("supportsToolChoice") {
        c.supports_tool_choice = v;
    }
    if let Some(v) = b("supportsForcedToolChoice") {
        c.supports_forced_tool_choice = v;
    }
    if let Some(v) = model.compat.get("toolChoiceSupport").and_then(Value::as_str) {
        c.tool_choice_support = Some(v.to_string());
    }
    if let Some(v) = b("requiresAssistantAfterToolResult") {
        c.requires_assistant_after_tool_result = v;
    }
    if let Some(v) = b("allowsSyntheticReasoningContentForToolCalls") {
        c.allows_synthetic_reasoning_content = v;
    }
    if let Some(v) = b("disableReasoningOnToolChoice") {
        c.disable_reasoning_on_tool_choice = v;
    }
    if let Some(v) = b("disableReasoningOnForcedToolChoice") {
        c.disable_reasoning_on_forced_tool_choice = v;
    }
    if let Some(v) = model.compat.get("toolStrictMode").and_then(Value::as_str) {
        c.tool_strict_mode = v.to_string();
    }
    if let Some(v) = model.compat.get("maxTokensField").and_then(Value::as_str) {
        c.max_tokens_field = v.to_string();
    }
    if let Some(v) = model.compat.get("thinkingFormat").and_then(Value::as_str) {
        c.thinking_format = v.to_string();
    }
    if let Some(v) = model.compat.get("reasoningContentField").and_then(Value::as_str) {
        c.reasoning_content_field = v.to_string();
    }
    if let Some(m) = model.compat.get("reasoningEffortMap").and_then(Value::as_object) {
        for (k, v) in m {
            if let Some(s) = v.as_str() {
                c.reasoning_effort_map.insert(k.clone(), s.to_string());
            }
        }
    }
    c
}

/// 원본 `maybeAddOpenRouterAnthropicCacheControl`: OpenRouter의 Anthropic 모델은 마지막 user·assistant·developer 메시지의
/// 마지막 글 조각에 `cache_control`을 단다(문자열 내용은 글 조각 하나로 바꾼다).
fn add_openrouter_anthropic_cache_control(model: &Model, messages: &mut [Value]) {
    if model.provider != "openrouter" || !model.id.starts_with("anthropic/") {
        return;
    }
    for msg in messages.iter_mut().rev() {
        if !matches!(msg.get("role").and_then(Value::as_str), Some("user" | "assistant" | "developer")) {
            continue;
        }
        match msg.get_mut("content") {
            Some(Value::String(text)) => {
                let text = std::mem::take(text);
                msg["content"] = json!([{"type": "text", "text": text, "cache_control": {"type": "ephemeral"}}]);
                return;
            }
            Some(Value::Array(parts)) => {
                if let Some(part) = parts.iter_mut().rev().find(|p| p.get("type").and_then(Value::as_str) == Some("text")) {
                    part["cache_control"] = json!({"type": "ephemeral"});
                    return;
                }
            }
            _ => {}
        }
    }
}

fn map_effort(effort: Effort, map: &BTreeMap<String, String>) -> String {
    map.get(effort.as_str()).cloned().unwrap_or_else(|| effort.as_str().to_string())
}

/// 대상 API가 요구하는 tool call id 형태로 바꾼다(다른 모델이 만든 id에만 적용된다).
fn normalize_tool_call_id(id: &str, model: &Model, compat: &Compat) -> String {
    let out = if compat.requires_mistral_tool_ids {
        let mut s: String = id.chars().filter(char::is_ascii_alphanumeric).take(9).collect();
        let pad = "ABCDEFGHI";
        let missing = 9 - s.len();
        s.push_str(pad.get(..missing).unwrap_or(""));
        s
    } else if let Some((first, _)) = id.split_once('|') {
        sanitize_id(first, 40)
    } else if model.provider == "openai" {
        let mut s = id.to_string();
        s.truncate(s.char_indices().nth(40).map_or(s.len(), |(i, _)| i));
        s
    } else {
        id.to_string()
    };
    if out.is_empty() { format!("call_{}", short_hash(id)) } else { out }
}

fn image_part(mime: &str, data: &str) -> Value {
    json!({"type": "image_url", "image_url": {"url": data_url(mime, data)}})
}

/// 원본 `convertMessages`의 사용자 블록: 공백뿐인 글은 빼고, 비전이 없으면 이미지를 모두 빼고 자리표시 글을 끝에 한 번 단다.
fn user_parts(blocks: &[UserContentBlock], vision: bool) -> Vec<Value> {
    let mut parts = Vec::new();
    let mut omitted = false;
    for b in blocks {
        match b {
            UserContentBlock::Text(t) if t.text.trim().is_empty() => {}
            UserContentBlock::Text(t) => parts.push(json!({"type": "text", "text": t.text})),
            UserContentBlock::Image(i) if vision => parts.push(image_part(&i.mime_type, &i.data)),
            UserContentBlock::Image(_) => omitted = true,
        }
    }
    if omitted {
        parts.push(json!({"type": "text", "text": NON_VISION_IMAGE_PLACEHOLDER}));
    }
    parts
}

/// `serializeToolArguments`: 객체면 그대로 직렬화, 문자열이면 객체일 때만 재직렬화, 그 외 `"{}"`.
fn serialize_tool_arguments(args: &Value) -> String {
    match args {
        Value::Object(_) => args.to_string(),
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(v @ Value::Object(_)) => v.to_string(),
            _ => "{}".to_string(),
        },
        _ => "{}".to_string(),
    }
}

/// 메시지를 Chat Completions 형식으로 변환한다(`convertMessages`).
pub fn convert_messages(model: &Model, context: &Context, compat: &Compat) -> Vec<Value> {
    let norm = |id: &str, m: &Model, _: &AssistantMessage| normalize_tool_call_id(id, m, compat);
    let transformed = transform_messages(&context.messages, model, Some(&norm));
    let mut out: Vec<Value> = Vec::new();

    let system: Vec<&str> = context.system_prompt.iter().map(String::as_str).filter(|s| !s.trim().is_empty()).collect();
    // Composer 하네스 모델은 앵커·편집 규율을 호스트 프롬프트보다 앞에 박는다(원본 `openai-completions.ts:2128-2131`).
    let mut system = system;
    if is_composer_harness_model(&model.id) {
        system.insert(0, COMPOSER_EDIT_DISCIPLINE_PROMPT);
    }
    if !system.is_empty() {
        let role = if model.reasoning && compat.supports_developer_role { "developer" } else { "system" };
        if compat.supports_multiple_system_messages {
            for s in system {
                out.push(json!({"role": role, "content": s}));
            }
        } else {
            out.push(json!({"role": role, "content": system.join("\n\n")}));
        }
    }

    let vision = model.supports_images();
    // 원본 `lastRole`: 다리 assistant를 넣을지 정한다. 내보내지 않고 건너뛴 메시지는 바꾸지 않는다.
    let mut after_tool_result = false;
    let bridge = json!({"role": "assistant", "content": "I have processed the tool results."});
    let mut i = 0usize;
    while i < transformed.len() {
        let Some(msg) = transformed.get(i) else { break };
        match msg {
            Message::User(UserMessage { content, .. }) | Message::Developer(DeveloperMessage { content, .. }) => {
                if compat.requires_assistant_after_tool_result && after_tool_result {
                    out.push(bridge.clone());
                }
                let role = if matches!(msg, Message::Developer(_)) && compat.supports_developer_role { "developer" } else { "user" };
                match content {
                    UserContent::Text(s) => {
                        if !s.trim().is_empty() {
                            out.push(json!({"role": role, "content": s}));
                            after_tool_result = false;
                        }
                    }
                    // 원본(`openai-completions.ts` 2169–2209): 배열 내용은 developer여도 늘 `user`로 보낸다. `developer`는 글 내용일 때만이다.
                    UserContent::Blocks(b) => {
                        let parts = user_parts(b, vision);
                        if !parts.is_empty() {
                            out.push(json!({"role": "user", "content": parts}));
                            after_tool_result = false;
                        }
                    }
                }
            }
            Message::Assistant(a) => {
                if let Some(m) = convert_assistant(a, model, compat) {
                    out.push(m);
                    after_tool_result = false;
                }
            }
            Message::ToolResult(_) => {
                let mut images: Vec<Value> = Vec::new();
                let mut j = i;
                while let Some(Message::ToolResult(t)) = transformed.get(j) {
                    let texts: Vec<&str> = t
                        .content
                        .iter()
                        .filter_map(|c| if let UserContentBlock::Text(x) = c { Some(x.text.as_str()) } else { None })
                        .collect();
                    let has_image = t.content.iter().any(|c| matches!(c, UserContentBlock::Image(_)));
                    // 원본 `joinTextWithImagePlaceholder`: 비전이 없는 모델이면 이미지를 빼고 자리표시 글을 글 뒤에 단다.
                    let content = if has_image && !vision {
                        texts.iter().copied().filter(|t| !t.is_empty()).chain(std::iter::once(NON_VISION_IMAGE_PLACEHOLDER)).collect::<Vec<_>>().join("\n")
                    } else if !texts.is_empty() {
                        texts.join("\n")
                    } else if has_image {
                        "(see attached image)".to_string()
                    } else {
                        String::new()
                    };
                    let mut m = json!({"role": "tool", "content": content, "tool_call_id": normalize_tool_call_id(&t.tool_call_id, model, compat)});
                    if compat.requires_tool_result_name {
                        m["name"] = json!(t.tool_name);
                    }
                    out.push(m);
                    if vision {
                        for c in &t.content {
                            if let UserContentBlock::Image(img) = c {
                                images.push(image_part(&img.mime_type, &img.data));
                            }
                        }
                    }
                    j += 1;
                }
                i = j;
                after_tool_result = images.is_empty();
                if !images.is_empty() {
                    if compat.requires_assistant_after_tool_result {
                        out.push(bridge.clone());
                    }
                    let mut parts = vec![json!({"type": "text", "text": "Attached image(s) from tool result:"})];
                    parts.extend(images);
                    out.push(json!({"role": "user", "content": parts}));
                }
                continue;
            }
        }
        i += 1;
    }
    out
}

const ALLOWED_REASONING_FIELDS: [&str; 3] = ["reasoning_content", "reasoning", "reasoning_text"];

/// 원본 `convertMessages`의 assistant 갈래(`openai-completions.ts` 2214–2393).
fn convert_assistant(a: &AssistantMessage, model: &Model, compat: &Compat) -> Option<Value> {
    let mut m = Map::new();
    m.insert("role".into(), json!("assistant"));
    // Mistral처럼 null 내용을 받지 않는 공급자는 빈 글로 시작한다.
    m.insert("content".into(), if compat.requires_assistant_after_tool_result { json!("") } else { Value::Null });

    let text: Vec<&str> = a
        .content
        .iter()
        .filter_map(|b| match b {
            AssistantContent::Text(t) if !t.text.trim().is_empty() => Some(t.text.as_str()),
            _ => None,
        })
        .collect();
    if !text.is_empty() {
        m.insert("content".into(), json!(text.concat()));
    }

    let all_thinking: Vec<&ThinkingContent> = a.content.iter().filter_map(|b| if let AssistantContent::Thinking(t) = b { Some(t) } else { None }).collect();
    let thinking: Vec<&ThinkingContent> = all_thinking.iter().copied().filter(|t| !t.thinking.trim().is_empty()).collect();
    let recognized = |sig: Option<&str>| sig.filter(|s| ALLOWED_REASONING_FIELDS.contains(s)).map(str::to_string);
    let join = |blocks: &[&ThinkingContent], sep: &str| blocks.iter().map(|t| t.thinking.as_str()).collect::<Vec<_>>().join(sep);
    if !thinking.is_empty() {
        if compat.requires_thinking_as_text {
            // 원본은 글 내용이 이미 있으면(문자열) `unshift`에서 TypeError로 요청이 실패한다. 여기서는 추론 글을 앞 조각으로 둔다.
            let mut parts = vec![json!({"type": "text", "text": join(&thinking, "\n\n")})];
            if let Some(t) = m.get("content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                parts.push(json!({"type": "text", "text": t}));
            }
            m.insert("content".into(), Value::Array(parts));
        } else if compat.requires_reasoning_content_for_tool_calls
            && let Some(sig) = recognized(thinking[0].thinking_signature.as_deref())
        {
            m.insert(sig, json!(join(&thinking, "\n")));
        }
    }

    if compat.thinking_format == "openai" && compat.requires_reasoning_content_for_tool_calls {
        let field = recognized(thinking.first().and_then(|t| t.thinking_signature.as_deref())).unwrap_or_else(|| compat.reasoning_content_field.clone());
        let truthy = |v: Option<&Value>| v.is_some_and(|v| !v.is_null() && v.as_str() != Some(""));
        if !truthy(m.get(&field)) {
            if truthy(m.get("reasoning")) && field != "reasoning" {
                let v = m["reasoning"].clone();
                m.insert(field, v);
            } else if truthy(m.get("reasoning_text")) && field != "reasoning_text" {
                let v = m["reasoning_text"].clone();
                m.insert(field, v);
            } else if !thinking.is_empty() {
                m.insert(field, json!(join(&thinking, "\n")));
            }
        }
    }

    let tool_calls: Vec<&ToolCall> = a.content.iter().filter_map(|b| if let AssistantContent::ToolCall(tc) = b { Some(tc) } else { None }).collect();
    // DeepSeek처럼 추론을 그대로 되보내야 하는 백엔드는 모든 assistant 턴에, Kimi·OpenRouter는 도구 호출 턴에만 추론 필드가 필요하다.
    let can_use_synthetic = compat.requires_reasoning_content_for_tool_calls
        && compat.allows_synthetic_reasoning_content
        && matches!(compat.thinking_format.as_str(), "openai" | "openrouter" | "zai");
    let exact_replay = compat.requires_reasoning_content_for_tool_calls && !compat.allows_synthetic_reasoning_content;
    let needs_field = exact_replay || !tool_calls.is_empty();
    let mut has_field = ALLOWED_REASONING_FIELDS.iter().any(|f| m.contains_key(*f));
    // 1단: 빈 글을 포함한 모든 추론 블록에서 서명 필드로 되살린다.
    if needs_field && !has_field && exact_replay
        && let Some(first) = all_thinking.first()
        && let Some(sig) = recognized(first.thinking_signature.as_deref())
    {
        m.insert(sig, json!(join(&all_thinking, "\n")));
        has_field = true;
    }
    // 2단: 추론이 전혀 없으면 빈 글.
    if needs_field && !has_field && exact_replay {
        m.insert(compat.reasoning_content_field.clone(), json!(""));
        has_field = true;
    }
    // 3단: 자리표시를 받는 공급자는 ".".
    if !tool_calls.is_empty() && can_use_synthetic && !has_field {
        m.insert(compat.reasoning_content_field.clone(), json!("."));
        has_field = true;
    }
    if !tool_calls.is_empty() {
        let wire: Vec<Value> = tool_calls
            .iter()
            .map(|tc| {
                json!({
                    "id": normalize_tool_call_id(&tc.id, model, compat),
                    "type": "function",
                    "function": {"name": tc.name, "arguments": serialize_tool_arguments(&tc.arguments)},
                })
            })
            .collect();
        m.insert("tool_calls".into(), Value::Array(wire));
        let details: Vec<Value> = tool_calls
            .iter()
            .filter_map(|tc| tc.thought_signature.as_deref().filter(|s| !s.is_empty()))
            .filter_map(|s| serde_json::from_str::<Value>(s).ok())
            .filter(|v| !matches!(v, Value::Null | Value::Bool(false)) && v.as_f64() != Some(0.0) && v.as_str() != Some(""))
            .collect();
        if !details.is_empty() {
            m.insert("reasoning_details".into(), Value::Array(details));
        }
    }
    // DeepSeek는 추론 필드가 있으면 null이 아닌 내용을 요구한다.
    if m["content"].is_null() && has_field {
        m.insert("content".into(), json!(""));
    }
    let has_content = match &m["content"] {
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        _ => false,
    };
    if !has_content && !tool_calls.is_empty() && compat.requires_assistant_content_for_tool_calls {
        m.insert("content".into(), json!("."));
    }
    if !has_content && tool_calls.is_empty() && !has_field {
        return None;
    }
    Some(Value::Object(m))
}

/// 원본 `hasToolHistory`: 도구 결과나 도구 호출이 든 assistant 메시지가 있는가.
fn has_tool_history(messages: &[Message]) -> bool {
    messages.iter().any(|m| match m {
        Message::ToolResult(_) => true,
        Message::Assistant(a) => a.content.iter().any(|c| matches!(c, AssistantContent::ToolCall(_))),
        _ => false,
    })
}

/// 요청 생성(순수 함수).
pub fn build_request(model: &Model, context: &Context, options: &StreamOptions) -> RequestParts {
    build_request_with_strict(model, context, options, None)
}

/// `strict_override`는 원본 `createCompletionsStream(toolStrictModeOverride)`. 이 세션에서 strict를 끈 적이 있으면 `none`이 이긴다.
pub(crate) fn build_request_with_strict(model: &Model, context: &Context, options: &StreamOptions, strict_override: Option<&str>) -> RequestParts {
    let strict_disabled = options.provider_state.as_ref().is_some_and(|s| s.strict_tools_disabled(&strict_state_key(model)));
    let strict_override = if strict_disabled { Some("none") } else { strict_override };
    let compat = resolve_compat(model);
    let base = if model.base_url.trim().is_empty() { OPENAI_DEFAULT_BASE_URL } else { model.base_url.as_str() };
    let url = join_url(base, "chat/completions");

    let mut headers: Vec<(String, String)> = Vec::new();
    put_header(&mut headers, "Content-Type", "application/json");
    put_header(&mut headers, "Accept", "text/event-stream");
    if let Some(key) = options.api_key.as_deref().filter(|k| !k.is_empty()) {
        put_header(&mut headers, "Authorization", format!("Bearer {key}"));
    }
    if model.provider == "openrouter" || host_matches(host_of(base).as_deref(), "openrouter.ai") {
        put_header(&mut headers, "HTTP-Referer", "https://gaebal-gajae.dev/");
        put_header(&mut headers, "X-OpenRouter-Title", "Gajae-Code");
        put_header(&mut headers, "X-OpenRouter-Categories", "cli-agent");
        put_header(&mut headers, "X-OpenRouter-Cache", "true");
        put_header(&mut headers, "X-OpenRouter-Cache-TTL", "3600");
    }
    for (k, v) in model.headers.iter().chain(options.headers.iter()) {
        put_header(&mut headers, k, v.clone());
    }
    if compat.send_session_headers
        && let Some(sid) = options.session_id.as_deref().filter(|s| !s.is_empty()) {
            put_header(&mut headers, "session_id", sid);
            put_header(&mut headers, "x-session-id", sid);
        }

    let mut messages = convert_messages(model, context, &compat);
    add_openrouter_anthropic_cache_control(model, &mut messages);
    let mut body = Map::new();
    body.insert("model".into(), json!(model.wire_id()));
    body.insert("messages".into(), Value::Array(messages));
    body.insert("stream".into(), json!(true));
    if compat.supports_usage_in_streaming {
        body.insert("stream_options".into(), json!({"include_usage": true}));
    }
    if compat.supports_store {
        body.insert("store".into(), json!(false));
    }
    body.insert(compat.max_tokens_field.clone(), json!(resolve_max_tokens(model, options)));
    if let Some(t) = options.temperature {
        body.insert("temperature".into(), json!(t));
    }
    if let Some(tier) = crate::common::wire_service_tier(model, options, false) {
        body.insert("service_tier".into(), json!(tier));
    }
    if !context.tool_list().is_empty() {
        let (tools, _) = convert_tools(context.tool_list(), &compat, strict_override);
        body.insert("tools".into(), Value::Array(tools));
    } else if context.tools.is_none() && has_tool_history(&context.messages) {
        // 원본: 도구를 정하지 않은 요청(요약 등)이 도구 이력을 담으면 빈 `tools`를 넣는다(LiteLLM 경유 Anthropic이 요구한다).
        // 일부러 비운 `Some(vec![])`(`/btw` 등)은 그 뜻대로 넣지 않는다.
        body.insert("tools".into(), json!([]));
    }
    // 원본 1784–1809: 도구가 없는데 `none`을 보내면 일부 게이트웨이가 거절하므로 뺀다.
    // 원본 `resolveToolChoice(model, toolChoice, compat)`: 모델이 못 받는 등급은 낮추거나 뺀다(실행 중 거절로 알아낸 상한 포함).
    let derived = crate::tool_choice::derive_support(compat.tool_choice_support.as_deref(), Some(compat.supports_tool_choice), Some(compat.supports_forced_tool_choice));
    if let Some(choice) = crate::tool_choice::resolve_with(model, options.tool_choice, derived)
        && !(choice == gjc_core::ToolChoice::None && context.tool_list().is_empty())
    {
        body.insert("tool_choice".into(), choice.completions_value());
    }

    // 추론 매핑(원본 1811-1871 우선순위). `disableReasoning` 옵션은 StreamOptions에 없으므로 항상 false.
    // 원본 `supportsReasoningParams`: Copilot·Groq compound가 아니고 사용자에게 보이는 추론 조절이 있는 전송이다.
    let supports_params = model.provider != "github-copilot"
        && !(model.provider == "groq" && matches!(model.id.as_str(), "groq/compound" | "groq/compound-mini"))
        && crate::supports_reasoning_control(model);
    let reasoning = options.reasoning;
    if supports_params && crate::model_family::minimax_thinking_mode(model) == Some(crate::model_family::MiniMaxThinkingMode::Toggle) {
        // MiniMax-M3는 reasoning_effort 대신 켜기·끄기 스위치만 받는다. 에이전트의 끔(강도 없음)은 `stream.ts`가
        // `disableReasoning`으로 바꿔 보내므로 늘 명시된다.
        body.insert("thinking".into(), json!({"type": if reasoning.is_some() { "adaptive" } else { "disabled" }}));
    } else if supports_params {
        match (compat.thinking_format.as_str(), reasoning) {
            ("zai", r) => {
                body.insert("thinking".into(), json!({"type": if r.is_some() { "enabled" } else { "disabled" }}));
            }
            ("qwen", r) => {
                body.insert("enable_thinking".into(), json!(r.is_some()));
            }
            ("qwen-chat-template", r) => {
                let mut kw = Map::new();
                kw.insert("enable_thinking".into(), json!(r.is_some()));
                if let Some(e) = r {
                    kw.insert("reasoning_effort".into(), json!(map_effort(e, &compat.reasoning_effort_map)));
                }
                body.insert("chat_template_kwargs".into(), Value::Object(kw));
            }
            ("openrouter", Some(e)) => {
                body.insert("reasoning".into(), json!({"effort": map_effort(e, &compat.reasoning_effort_map)}));
            }
            ("openrouter", None) => {}
            (_, Some(e)) if compat.supports_reasoning_effort => {
                body.insert("reasoning_effort".into(), json!(map_effort(e, &compat.reasoning_effort_map)));
            }
            _ => {}
        }
    }
    // 원본 1873–1887: OpenRouter·Vercel AI Gateway 공급자 라우팅 선호.
    if model.base_url.contains("openrouter.ai")
        && let Some(routing) = model.compat.get("openRouterRouting").filter(|v| !v.is_null())
    {
        body.insert("provider".into(), routing.clone());
    }
    if model.base_url.contains("ai-gateway.vercel.sh")
        && let Some(routing) = model.compat.get("vercelGatewayRouting").and_then(Value::as_object)
    {
        let mut gateway = Map::new();
        for k in ["only", "order"] {
            if let Some(v) = routing.get(k).filter(|v| !v.is_null()) {
                gateway.insert(k.into(), v.clone());
            }
        }
        if !gateway.is_empty() {
            body.insert("providerOptions".into(), json!({"gateway": gateway}));
        }
    }
    // 원본 `compat.extraBody`(`openai-completions.ts:1889`): 출력 한도 필드는 빼고 덮어쓴다. `tool_choice`는 도구를 내민
    // 턴이 스스로 정한 값이 없을 때만 채운다.
    if let Some(extra) = model.compat.get("extraBody").and_then(Value::as_object) {
        if let Some(tc) = extra.get("tool_choice")
            && !body.contains_key("tool_choice")
            && body.get("tools").and_then(Value::as_array).is_some_and(|t| !t.is_empty())
        {
            body.insert("tool_choice".into(), tc.clone());
        }
        for (k, v) in extra {
            if !["max_tokens", "max_completion_tokens", "max_output_tokens", "tool_choice"].contains(&k.as_str()) {
                body.insert(k.clone(), v.clone());
            }
        }
    }
    // 원본 1913–1928: tool_choice와 추론을 함께 받지 않는 백엔드는 이 요청 한 번만 추론을 끈다.
    let has_tool_choice = body.contains_key("tool_choice");
    let forced = body.get("tool_choice").is_some_and(|c| c != "auto" && c != "none");
    if compat.disable_reasoning_on_tool_choice && has_tool_choice {
        body.shift_remove("reasoning_effort");
        body.shift_remove("reasoning");
    }
    if compat.disable_reasoning_on_forced_tool_choice && forced {
        body.shift_remove("reasoning_effort");
        body.shift_remove("reasoning");
        if compat.thinking_format == "zai" {
            body.insert("thinking".into(), json!({"type": "disabled"}));
        }
    }
    crate::common::apply_request_transform_body(&mut body, model.request_transform.as_ref());
    // 원본은 변환 뒤 추론 조절을 못 받는 모델에서 추론 필드를 지운다(`extraBody`가 넣은 것 포함).
    if !supports_params {
        for k in ["reasoning", "reasoning_effort", "thinking", "enable_thinking", "chat_template_kwargs"] {
            body.shift_remove(k);
        }
    }
    crate::common::apply_request_transform_headers(&mut headers, model.request_transform.as_ref());
    RequestParts { url, headers, body: Value::Object(body) }
}

#[derive(Debug)]
enum Cur {
    None,
    Text(usize),
    /// 블록 위치와 서명(추론 필드 이름, MiniMax 태그 추론은 없음).
    Thinking(usize, Option<String>),
    Tool { idx: usize, partial: String, wire_index: Option<u64> },
}

/// Chat Completions SSE → `AssistantMessageEvent` 상태 머신. 순수(네트워크 없음).
pub struct Decoder {
    asm: Assembler,
    model: Model,
    cur: Cur,
    explicit_usage: bool,
    saw_data: bool,
    /// 원본 `effectiveServiceTier`: 보낸 `service_tier`, 청크가 등급을 알려 주면 그 값. 사용량 비용 배수에 쓴다.
    tier: Option<String>,
    /// 원본 `parseMiniMaxThinkTags`(minimax-code·minimax-code-cn): 글 채널의 `<think>`·`<thinking>` 태그 안을 추론으로 가른다.
    minimax_tags: bool,
    tag_buf: String,
    in_tag_thinking: bool,
    /// 원본 `stripDeepseekChatTemplateTokens`(nvidia·deepseek 공급자의 deepseek 모델): 새어 나온 템플릿 토큰을 글에서 지운다.
    deepseek_strip: bool,
    deepseek_buf: String,
    /// 원본 #8154: Venice DeepSeek의 깨진 `_i` DSML 누출 필터.
    venice_filter: VeniceMalformedDsmlFilter,
    /// 원본 #7807: DeepSeek DSML 도구 호출 복구기(스트림 끝에서 구조화 호출과 대조).
    dsml: Option<DsmlToolCallHealer>,
    recovered_dsml: Vec<(HealedToolCall, usize)>,
    offered_tool_names: HashSet<String>,
    submitted_tool_names: HashSet<String>,
    effective_tool_choice: Option<Value>,
    logical_tool_choice: Option<ToolChoice>,
    /// 블록마다 고유 ID(`asm.msg.content`와 1:1 유지)와 지연 블록 이벤트 버퍼(DSML 복구 삽입 시 contentIndex 일관성 유지).
    next_block_id: usize,
    block_ids: Vec<usize>,
    defer_events: bool,
    deferred_events: Vec<(usize, E)>,
    /// 원본 `kimiHealer`: 글로 새어 나온 Kimi 도구 호출 구간을 호출로 되살린다.
    kimi: Option<ToolCallHealer>,
    healed_emitted: bool,
    /// 추론 채널 전용 펜스 지우개와 반복 감시(글 채널 감시는 원본 기본값대로 끔).
    fence: ToolFenceStripper,
    last_thinking_sig: Option<String>,
    thinking_guard: StreamRepetitionGuard,
    /// 감시가 걸린 시각과 그 뒤 소비한 청크 수(원본 `repetitionTrippedAt`·`repetitionDrainedChunks`).
    repetition: Option<(Instant, usize)>,
    /// 원본 #7926: Gemini 추론 요약 머리말 폭주 감지기.
    gemini_header_run: Option<crate::thinking_loop::GeminiHeaderRunDetector>,
    gemini_header_runaway_self_abort: bool,
    abort_requested: bool,
}

/// 원본 `extractToolChoiceLevel`: OpenAI 와이어 `tool_choice`에서 요청 등급과 지정 도구 이름을 뽑는다.
fn extract_wire_tool_choice_level(choice: Option<&Value>) -> (&'static str, Option<String>) {
    match choice {
        Some(Value::String(s)) if s == "none" => ("none", None),
        Some(Value::String(s)) if s == "required" => ("required", None),
        Some(Value::Object(obj)) if obj.get("type").and_then(Value::as_str) == Some("function") => {
            if let Some(name) = obj.get("function").and_then(|f| f.get("name")).and_then(Value::as_str) {
                ("named", Some(name.to_string()))
            } else {
                ("auto", None)
            }
        }
        _ => ("auto", None),
    }
}

/// 원본 `areJsonValuesEqual`: JSON 숫자 정수/실수 동등성(예: `1 == 1.0`)을 포함한 구조적 값 비교.
fn are_json_values_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => x == y || x.as_f64().zip(y.as_f64()).is_some_and(|(fx, fy)| fx == fy),
        (Value::Array(xs), Value::Array(ys)) => xs.len() == ys.len() && xs.iter().zip(ys.iter()).all(|(x, y)| are_json_values_equal(x, y)),
        (Value::Object(xo), Value::Object(yo)) => {
            xo.len() == yo.len() && xo.iter().all(|(k, xv)| yo.get(k).is_some_and(|yv| are_json_values_equal(xv, yv)))
        }
        _ => false,
    }
}

fn remap_event_content_index(ev: &mut E, new_index: usize) -> Option<usize> {
    match ev {
        E::TextStart { content_index, .. }
        | E::TextDelta { content_index, .. }
        | E::TextEnd { content_index, .. }
        | E::ThinkingStart { content_index, .. }
        | E::ThinkingDelta { content_index, .. }
        | E::ThinkingEnd { content_index, .. }
        | E::ReasoningSummaryStart { content_index, .. }
        | E::ReasoningSummaryDelta { content_index, .. }
        | E::ReasoningSummaryEnd { content_index, .. }
        | E::ToolCallStart { content_index, .. }
        | E::ToolCallDelta { content_index, .. }
        | E::ToolCallEnd { content_index, .. } => {
            *content_index = new_index;
            Some(new_index)
        }
        _ => None,
    }
}

/// 감시가 걸린 뒤 늦게 오는 도구 호출을 기다리는 창(원본 `REPETITION_DRAIN_*`).
const REPETITION_DRAIN_MAX_CHUNKS: usize = 64;
const REPETITION_DRAIN_MAX: Duration = Duration::from_millis(2_000);
const REPETITION_DRAIN_PENDING_TOOL_MAX_CHUNKS: usize = 256;
const REPETITION_DRAIN_PENDING_TOOL_MAX: Duration = Duration::from_millis(8_000);

fn map_finish_reason(r: &str) -> (StopReason, Option<String>) {
    match r {
        "stop" | "end" => (StopReason::Stop, None),
        "length" => (StopReason::Length, None),
        "function_call" | "tool_calls" => (StopReason::ToolUse, None),
        other => (StopReason::Error, Some(format!("Provider finish_reason: {other}"))),
    }
}

impl Decoder {
    pub fn new(model: &Model) -> Self {
        let is_deepseek_id = model.id.to_ascii_lowercase().contains("deepseek");
        let deepseek_strip = is_deepseek_id && (model.provider == "nvidia" || model.provider == "deepseek");
        let dsml = (is_deepseek_id && !deepseek_strip)
            .then(|| DsmlToolCallHealer::new(DsmlToolCallHealer::random_id_prefix(), false));
        Self {
            asm: Assembler::new(model),
            model: model.clone(),
            cur: Cur::None,
            explicit_usage: false,
            saw_data: false,
            tier: None,
            minimax_tags: model.provider == "minimax-code" || model.provider == "minimax-code-cn",
            tag_buf: String::new(),
            in_tag_thinking: false,
            deepseek_strip,
            deepseek_buf: String::new(),
            venice_filter: VeniceMalformedDsmlFilter::new(false),
            dsml,
            recovered_dsml: Vec::new(),
            offered_tool_names: HashSet::new(),
            submitted_tool_names: HashSet::new(),
            effective_tool_choice: None,
            logical_tool_choice: None,
            next_block_id: 0,
            block_ids: Vec::new(),
            defer_events: false,
            deferred_events: Vec::new(),
            kimi: model_may_leak_kimi_tool_calls(&model.provider, &model.id).then(ToolCallHealer::default),
            healed_emitted: false,
            fence: ToolFenceStripper::default(),
            last_thinking_sig: None,
            thinking_guard: StreamRepetitionGuard::new(DEFAULT_REPETITION_THRESHOLD),
            repetition: None,
            gemini_header_run: crate::thinking_loop::is_gemini_model(&model.id)
                .then(crate::thinking_loop::GeminiHeaderRunDetector::new),
            gemini_header_runaway_self_abort: false,
            abort_requested: false,
        }
    }

    /// 요청에 실어 보낸 도구·`tool_choice` 정보를 디코더에 알려 DSML 복구 게이트 및 Venice 필터를 구성한다(#7807, #8154).
    pub fn with_request_context(mut self, offered_tools: &[ToolSpec], body: &Value, logical_tool_choice: Option<ToolChoice>) -> Self {
        self.offered_tool_names = offered_tools.iter().map(|t| t.name.clone()).collect();
        self.submitted_tool_names = body
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|t| {
                (t.get("type").and_then(Value::as_str) == Some("function"))
                    .then(|| t.pointer("/function/name").and_then(Value::as_str).map(str::to_string))
                    .flatten()
            })
            .collect();
        self.effective_tool_choice = body
            .get("tool_choice")
            .cloned()
            .or_else(|| self.model.compat.pointer("/extraBody/tool_choice").cloned());
        self.logical_tool_choice = logical_tool_choice;

        let wire_level = extract_wire_tool_choice_level(self.effective_tool_choice.as_ref()).0;
        let logical_level = crate::tool_choice::requested_tool_choice_level(logical_tool_choice.as_ref()).0;
        let check_malformed_venice = self.model.provider == "venice"
            && self.model.id.to_ascii_lowercase().contains("deepseek")
            && !self.submitted_tool_names.is_empty()
            && wire_level != "none"
            && logical_level != crate::tool_choice::Support::None;
        self.venice_filter = VeniceMalformedDsmlFilter::new(check_malformed_venice);
        if self.model.id.to_ascii_lowercase().contains("deepseek") && !self.deepseek_strip {
            self.dsml = Some(DsmlToolCallHealer::new(DsmlToolCallHealer::random_id_prefix(), check_malformed_venice));
        }
        self
    }

    fn alloc_block_id(&mut self) -> usize {
        let id = self.next_block_id;
        self.next_block_id += 1;
        id
    }

    fn push_block(&mut self, block: AssistantContent) -> usize {
        let idx = self.asm.msg.content.len();
        self.asm.msg.content.push(block);
        let id = self.alloc_block_id();
        self.block_ids.push(id);
        idx
    }

    fn publish_block_event(&mut self, idx: usize, ev: E, out: &mut Vec<E>) {
        if self.defer_events {
            if let Some(&bid) = self.block_ids.get(idx) {
                self.deferred_events.push((bid, ev));
            } else {
                out.push(ev);
            }
        } else {
            out.push(ev);
        }
    }

    fn count_tool_calls(&self) -> usize {
        self.asm.msg.content.iter().filter(|b| matches!(b, AssistantContent::ToolCall(_))).count()
    }

    /// 보낸 요청의 `service_tier`(원본은 이 값을 바로 `output.serviceTier`로 적는다).
    pub fn with_request_tier(mut self, tier: Option<&str>) -> Self {
        self.set_tier(tier);
        self
    }

    fn set_tier(&mut self, tier: Option<&str>) {
        if let Some(t) = gjc_core::model::parse_resolved_service_tier(tier) {
            self.tier = Some(t.to_string());
            self.asm.msg.extra.insert("serviceTier".into(), json!(t));
        }
    }

    /// 반복 감시가 요청을 끊기로 했는가(원본 `requestAbortController.abort()`). 구동부는 받은 청크를 다 넘긴 뒤 `finish`를 부른다.
    pub fn abort_requested(&self) -> bool {
        self.abort_requested && !self.asm.is_terminal()
    }

    pub fn partial(&self) -> &AssistantMessage {
        &self.asm.msg
    }

    pub fn on_event(&mut self, sse: &SseEvent) -> Vec<E> {
        let mut out = Vec::new();
        if self.asm.is_terminal() {
            return out;
        }
        self.asm.ensure_start(&mut out);
        let data = sse.data.trim();
        if data.is_empty() {
            return out;
        }
        if data == "[DONE]" {
            self.finalize(&mut out);
            return out;
        }
        self.saw_data = true;
        if let Some((_, chunks)) = &mut self.repetition {
            *chunks += 1;
        }
        let v: Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(_) => {
                self.fail_inner(Failure::error(crate::jsc_json::sse_parse_failure(&sse.data)), &mut out);
                return out;
            }
        };
        if let Err(f) = self.on_chunk(&v, &mut out) {
            self.fail_inner(f, &mut out);
        } else {
            self.maybe_abort_after_repetition_drain();
        }
        out
    }

    /// 원본 `maybeAbortAfterRepetitionDrain`: 걸린 뒤 창이 다 차면 요청을 끊는다. 끊기는 다음 네트워크 읽기에서 효력이 나므로
    /// 이미 받은 청크는 계속 처리하고, 구동부가 [`Self::abort_requested`]를 보고 `finish`로 정상 종료 갈래(붙잡은 글 내보내기·
    /// 열린 블록 닫기)를 거쳐 감시 종료로 끝낸다(실측 `completions_filters_probe` repeat-drain-cut·repeat-drain-cut-slow).
    fn maybe_abort_after_repetition_drain(&mut self) {
        let Some((at, chunks)) = self.repetition else { return };
        let tool_pending = matches!(&self.cur, Cur::Tool { partial, .. } if !crate::partial_json::is_complete_json(partial));
        let (max_chunks, max_wait) = if tool_pending {
            (REPETITION_DRAIN_PENDING_TOOL_MAX_CHUNKS, REPETITION_DRAIN_PENDING_TOOL_MAX)
        } else {
            (REPETITION_DRAIN_MAX_CHUNKS, REPETITION_DRAIN_MAX)
        };
        if chunks >= max_chunks || at.elapsed() >= max_wait {
            self.abort_requested = true;
        }
    }

    /// 원본 `finalizeRepetitionGuardStop`: `aborted`가 아니라 `error`, 고정 문구, 전송 사실 없이 `errorCode`만 단다.
    fn repetition_stop(&mut self, out: &mut Vec<E>) {
        let f = Failure { message: REPETITION_GUARD_STOP_MESSAGE.into(), code: Some(crate::session_retry::REPETITION_GUARD_ERROR_CODE.into()), ..Default::default() };
        self.asm.fail(out, f);
    }

    fn note_repetition_trip(&mut self) {
        if self.repetition.is_none() && self.thinking_guard.tripped() {
            self.repetition = Some((Instant::now(), 0));
        }
    }

    fn append_text_delta(&mut self, text: &str, out: &mut Vec<E>) {
        if text.is_empty() {
            return;
        }
        self.asm.mark_first_token();
        self.text_delta(text, out);
    }

    fn emit_thinking_text(&mut self, text: &str, sig: Option<&str>, out: &mut Vec<E>) {
        if text.is_empty() {
            return;
        }
        let emit = self.thinking_guard.feed(text);
        self.note_repetition_trip();
        if !emit.is_empty() {
            self.thinking_delta(sig, emit, out);
        }
    }

    /// 원본 `appendThinkingDelta`: 첫 토큰 시각을 찍고 펜스 토큰을 지운 뒤 반복 감시를 거쳐 낸다.
    fn append_thinking_delta(&mut self, text: &str, sig: Option<&str>, out: &mut Vec<E>) {
        if text.is_empty() {
            return;
        }
        self.asm.mark_first_token();
        self.last_thinking_sig = sig.map(str::to_string);
        let clean = self.fence.feed(text);
        self.emit_thinking_text(&clean, sig, out);
    }

    /// 원본 `flushTaggedTextBuffer`.
    fn flush_tagged_text(&mut self, out: &mut Vec<E>) {
        while !self.tag_buf.is_empty() {
            let tags: &[&'static str] = if self.in_tag_thinking { &MINIMAX_THINK_CLOSE_TAGS } else { &MINIMAX_THINK_OPEN_TAGS };
            if let Some((i, tag)) = find_first_tag(&self.tag_buf, tags) {
                let before = self.tag_buf[..i].to_string();
                self.tag_buf.drain(..i + tag.len());
                if self.in_tag_thinking { self.append_thinking_delta(&before, None, out) } else { self.append_text_delta(&before, out) }
                self.in_tag_thinking = !self.in_tag_thinking;
                continue;
            }
            let cut = self.tag_buf.len() - trailing_partial_tag_len(&self.tag_buf, tags);
            let flush = self.tag_buf[..cut].to_string();
            self.tag_buf.drain(..cut);
            if self.in_tag_thinking { self.append_thinking_delta(&flush, None, out) } else { self.append_text_delta(&flush, out) }
            break;
        }
    }

    /// 원본 `flushDeepseekStripBuffer`.
    fn flush_deepseek(&mut self, last: bool, out: &mut Vec<E>) {
        if self.deepseek_buf.is_empty() {
            return;
        }
        let flushable = if last {
            std::mem::take(&mut self.deepseek_buf)
        } else {
            let cut = self.deepseek_buf.len() - trailing_partial_deepseek_token_len(&self.deepseek_buf);
            let head = self.deepseek_buf[..cut].to_string();
            self.deepseek_buf.drain(..cut);
            head
        };
        let stripped = strip_deepseek_special_tokens(&flushable);
        if !stripped.is_empty() && (stripped == flushable || !stripped.trim().is_empty()) {
            self.append_text_delta(&stripped, out);
        }
    }

    /// 원본 `emitHealedToolCall`: 되살린 호출을 시작·델타·끝 이벤트로 한 번에 낸다.
    /// `before_block_id`가 있으면 그 블록 바로 앞에 끼워 넣는다(DSML 복구 시 원래 발화 순서를 지킨다).
    fn emit_healed_tool_call(&mut self, call: HealedToolCall, before_block_id: Option<usize>, out: &mut Vec<E>) {
        self.finish_current(out);
        let escaped = call.escaped_unicode_argument_evidence.is_some();
        let mut tc = ToolCall {
            id: call.id,
            name: call.name,
            arguments: parse_streaming_json(&call.arguments),
            escaped_non_ascii_arguments: escaped.then_some(true),
            escaped_unicode_argument_evidence: call.escaped_unicode_argument_evidence,
            ..Default::default()
        };
        if call.incomplete {
            tc.incomplete_arguments = Some(true);
            tc.incomplete_arguments_reason = Some("malformed".into());
        }
        let bid = self.alloc_block_id();
        let idx = if let Some(target_bid) = before_block_id
            && let Some(pos) = self.block_ids.iter().position(|&id| id == target_bid)
        {
            self.asm.msg.content.insert(pos, AssistantContent::ToolCall(tc));
            self.block_ids.insert(pos, bid);
            pos
        } else {
            let pos = self.asm.msg.content.len();
            self.asm.msg.content.push(AssistantContent::ToolCall(tc));
            self.block_ids.push(bid);
            pos
        };
        let snap1 = self.asm.msg.snapshot();
        self.publish_block_event(idx, E::ToolCallStart { content_index: idx, partial: snap1 }, out);
        let snap2 = self.asm.msg.snapshot();
        self.publish_block_event(idx, E::ToolCallDelta { content_index: idx, delta: call.arguments.clone(), partial: snap2 }, out);
        self.cur = Cur::Tool { idx, partial: call.arguments, wire_index: None };
        self.finish_current(out);
        self.healed_emitted = true;
    }

    fn flush_healed_tool_calls(&mut self, out: &mut Vec<E>) {
        let calls = match &mut self.kimi {
            Some(h) => h.drain_completed(),
            None => return,
        };
        for call in calls {
            self.emit_healed_tool_call(call, None, out);
        }
    }

    fn collect_dsml_tool_calls(&mut self) {
        let calls = match &mut self.dsml {
            Some(h) => h.drain_completed(),
            None => return,
        };
        if calls.is_empty() {
            return;
        }
        let structured_before = self.count_tool_calls();
        self.defer_events = true;
        for call in calls {
            self.recovered_dsml.push((call, structured_before));
        }
    }

    /// EOF에서 호출한다. `[DONE]` 없이 끝난 스트림도 원본처럼 정상 종료로 본다.
    pub fn finish(&mut self) -> Vec<E> {
        let mut out = Vec::new();
        if self.asm.is_terminal() {
            return out;
        }
        self.asm.ensure_start(&mut out);
        self.finalize(&mut out);
        out
    }

    pub fn fail(&mut self, f: Failure) -> Vec<E> {
        let mut out = Vec::new();
        if self.asm.is_terminal() {
            return out;
        }
        self.asm.ensure_start(&mut out);
        self.fail_inner(f, &mut out);
        out
    }

    fn fail_inner(&mut self, f: Failure, out: &mut Vec<E>) {
        self.close_tool_as_truncated();
        self.asm.fail(out, f);
    }

    fn close_tool_as_truncated(&mut self) {
        if let Cur::Tool { idx, partial, .. } = &self.cur
            && let Some(AssistantContent::ToolCall(tc)) = self.asm.msg.content.get_mut(*idx) {
                let ta = finalize_tool_arguments(partial);
                tc.arguments = ta.arguments;
                tc.incomplete_arguments = Some(true);
                tc.incomplete_arguments_reason = Some(ta.incomplete.unwrap_or("truncated").to_string());
                capture_unicode_escape_evidence(tc, partial);
            }
        self.cur = Cur::None;
    }

    fn finish_current(&mut self, out: &mut Vec<E>) {
        match std::mem::replace(&mut self.cur, Cur::None) {
            Cur::None => {}
            Cur::Text(idx) => {
                if let Some(AssistantContent::Text(t)) = self.asm.msg.content.get(idx) {
                    let content = t.text.clone();
                    let snap = self.asm.msg.snapshot();
                    self.publish_block_event(idx, E::TextEnd { content_index: idx, content, partial: snap }, out);
                }
            }
            Cur::Thinking(idx, _) => {
                if let Some(AssistantContent::Thinking(t)) = self.asm.msg.content.get(idx) {
                    let content = t.thinking.clone();
                    let snap = self.asm.msg.snapshot();
                    self.publish_block_event(idx, E::ThinkingEnd { content_index: idx, content, partial: snap }, out);
                }
            }
            Cur::Tool { idx, partial, .. } => {
                let mut call = None;
                if let Some(AssistantContent::ToolCall(tc)) = self.asm.msg.content.get_mut(idx) {
                    let ta = finalize_tool_arguments(&partial);
                    tc.arguments = ta.arguments;
                    if let Some(r) = ta.incomplete {
                        tc.incomplete_arguments = Some(true);
                        tc.incomplete_arguments_reason = Some(r.to_string());
                    }
                    capture_unicode_escape_evidence(tc, &partial);
                    call = Some(tc.clone());
                }
                if let Some(tool_call) = call {
                    let snap = self.asm.msg.snapshot();
                    self.publish_block_event(idx, E::ToolCallEnd { content_index: idx, tool_call, partial: snap }, out);
                }
            }
        }
    }

    fn finalize(&mut self, out: &mut Vec<E>) {
        let venice_tail = self.venice_filter.flush_tail();
        if !venice_tail.is_empty() {
            let clean = match &mut self.dsml {
                Some(h) => h.feed(&venice_tail),
                None => venice_tail,
            };
            if !clean.is_empty() {
                self.append_text_delta(&clean, out);
            }
            self.collect_dsml_tool_calls();
        }
        if self.minimax_tags && !self.tag_buf.is_empty() {
            let rest = std::mem::take(&mut self.tag_buf);
            if self.in_tag_thinking { self.append_thinking_delta(&rest, None, out) } else { self.append_text_delta(&rest, out) }
        }
        if self.deepseek_strip {
            self.flush_deepseek(true, out);
        }
        // 마지막 청크에서 붙잡은 펜스 조각은 끝내 토큰이 아니었으므로 평범한 추론 글이다.
        let held = self.fence.flush();
        let sig = self.last_thinking_sig.clone();
        self.emit_thinking_text(&held, sig.as_deref(), out);
        // 줄바꿈 없이 끝난 마지막 반복도 센다(정상 종료 갈래에서만).
        self.thinking_guard.finalize();
        self.note_repetition_trip();

        // 길이 제한으로 잘린 구조화 도구 호출을 먼저 닫아 표시한다(복구 호출이 닫기 전에).
        if self.asm.msg.stop_reason == StopReason::Length
            && let Cur::Tool { idx, partial, .. } = &self.cur
            && !crate::partial_json::is_complete_json(partial)
            && let Some(AssistantContent::ToolCall(tc)) = self.asm.msg.content.get_mut(*idx)
        {
            tc.incomplete_arguments = Some(true);
            tc.incomplete_arguments_reason = Some("truncated".into());
        }

        if let Some(h) = &mut self.kimi {
            let trailing = h.flush_pending();
            self.append_text_delta(&trailing, out);
            self.flush_healed_tool_calls(out);
        }

        if self.dsml.is_some() {
            let trailing = self.dsml.as_mut().map(DsmlToolCallHealer::flush_pending).unwrap_or_default();
            if !trailing.is_empty() {
                self.append_text_delta(&trailing, out);
            }
            self.collect_dsml_tool_calls();

            let (wire_level, wire_target) = extract_wire_tool_choice_level(self.effective_tool_choice.as_ref());
            let (logical_level, logical_target) = crate::tool_choice::requested_tool_choice_level(self.logical_tool_choice.as_ref());
            let reject_all = wire_level == "none" || logical_level == crate::tool_choice::Support::None;
            let allowed_names: Vec<String> = [wire_target, logical_target.map(str::to_string)].into_iter().flatten().collect();

            // 구조화 호출 목록(이름, 인자, incomplete, block_id)을 미리 떠서 대조한다.
            let structured: Vec<(String, Value, bool, usize)> = self
                .asm
                .msg
                .content
                .iter()
                .zip(self.block_ids.iter().copied())
                .filter_map(|(b, bid)| match b {
                    AssistantContent::ToolCall(tc) => Some((
                        tc.name.clone(),
                        tc.arguments.clone(),
                        tc.incomplete_arguments == Some(true),
                        bid,
                    )),
                    _ => None,
                })
                .collect();
            let mut matched_structured: HashSet<usize> = HashSet::new();
            let recovered = std::mem::take(&mut self.recovered_dsml);
            for (call, structured_before) in recovered {
                if reject_all
                    || call.incomplete
                    || !self.offered_tool_names.contains(&call.name)
                    || !self.submitted_tool_names.contains(&call.name)
                    || !allowed_names.iter().all(|n| n == &call.name)
                {
                    continue;
                }
                let recovered_args = parse_streaming_json(&call.arguments);
                let dup_idx = structured.iter().enumerate().position(|(i, (name, args, inc, _))| {
                    !matched_structured.contains(&i)
                        && !*inc
                        && name == &call.name
                        && are_json_values_equal(args, &recovered_args)
                });
                if let Some(idx) = dup_idx {
                    matched_structured.insert(idx);
                    continue;
                }
                let before_bid = structured.get(structured_before).map(|(_, _, _, bid)| *bid);
                self.emit_healed_tool_call(call, before_bid, out);
            }
        }

        if self.healed_emitted && self.asm.msg.stop_reason == StopReason::Stop {
            // 표지를 흘리는 호스트는 대개 `finish_reason: stop`을 보낸다. 자연 종료만 toolUse로 올린다.
            self.asm.msg.stop_reason = StopReason::ToolUse;
        }
        self.finish_current(out);

        if self.defer_events {
            let final_index_by_id: std::collections::HashMap<usize, usize> =
                self.block_ids.iter().enumerate().map(|(i, &bid)| (bid, i)).collect();
            let mut ordered: Vec<(usize, E)> = std::mem::take(&mut self.deferred_events)
                .into_iter()
                .map(|(bid, mut ev)| {
                    let idx = final_index_by_id.get(&bid).copied().unwrap_or(usize::MAX);
                    remap_event_content_index(&mut ev, idx);
                    (idx, ev)
                })
                .collect();
            ordered.sort_by_key(|(idx, _)| *idx);
            for (_, ev) in ordered {
                out.push(ev);
            }
            self.defer_events = false;
        }

        if self.repetition.is_some() {
            self.repetition_stop(out);
            return;
        }
        if self.gemini_header_runaway_self_abort {
            let count = self.gemini_header_run.as_ref().map_or(0, |d| d.count());
            let f = Failure {
                message: crate::thinking_loop::runaway_error_message(count),
                code: Some(crate::thinking_loop::GEMINI_HEADER_RUNAWAY_ERROR_CODE.into()),
                ..Default::default()
            };
            self.asm.fail(out, f);
            return;
        }
        if self.venice_filter.detected_malformed()
            && matches!(self.asm.msg.stop_reason, StopReason::Stop | StopReason::ToolUse)
            && self.count_tool_calls() == 0
        {
            let f = Failure {
                message: "Venice DeepSeek returned malformed tool-call markup without a structured tool call.".into(),
                code: Some("venice_deepseek_malformed_tool_call".into()),
                ..Default::default()
            };
            self.asm.fail(out, f);
            return;
        }
        let u = &self.asm.msg.usage;
        let zero = u.input == 0 && u.output == 0 && u.cache_read == 0 && u.cache_write == 0;
        if self.explicit_usage && zero && self.asm.msg.stop_reason == StopReason::Stop && self.asm.msg.content.is_empty() {
            let f = Failure {
                message: "Provider returned an empty response with zero token usage".into(),
                transport: Some(json!({"kind": "transport", "providerCode": "empty_response"})),
                ..Default::default()
            };
            self.asm.fail(out, f);
            return;
        }
        if self.asm.msg.stop_reason == StopReason::Error {
            let msg = self.asm.msg.error_message.clone().unwrap_or_else(|| "Provider returned an error stop reason".into());
            self.asm.msg.error_message = Some(msg);
        }
        self.asm.done(out);
    }

    fn apply_usage(&mut self, u: &Value) {
        let get = |k: &str| u.get(k).and_then(Value::as_u64);
        let ptd = |k: &str| u.pointer(&format!("/prompt_tokens_details/{k}")).and_then(Value::as_u64);
        let prompt = get("prompt_tokens").unwrap_or(0) as i64;
        let cached = get("cached_tokens").or_else(|| ptd("cached_tokens")).or_else(|| get("prompt_cache_hit_tokens")).unwrap_or(0);
        let cache_write = ptd("cache_write_tokens").unwrap_or(0);
        let input = match get("prompt_cache_miss_tokens") {
            Some(m) => m as i64,
            None => prompt - cached as i64 - cache_write as i64,
        }
        .max(0) as u64;
        let output = get("completion_tokens").unwrap_or(0);
        let total = (input + output + cached + cache_write).max(get("total_tokens").unwrap_or(0));
        if total >= self.asm.msg.usage.total_tokens {
            let reasoning = u.pointer("/completion_tokens_details/reasoning_tokens").and_then(Value::as_u64);
            let usage = &mut self.asm.msg.usage;
            usage.input = input;
            usage.output = output;
            usage.cache_read = cached;
            usage.cache_write = cache_write;
            usage.total_tokens = total;
            usage.reasoning_tokens = reasoning;
            calculate_cost(&self.model, &mut self.asm.msg.usage);
            crate::common::apply_service_tier_cost(&mut self.asm.msg.usage, self.tier.as_deref(), false);
        }
        self.explicit_usage = true;
    }

    fn on_chunk(&mut self, v: &Value, out: &mut Vec<E>) -> Result<(), Failure> {
        if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
            let message = match err.get("message").and_then(Value::as_str) {
                Some(m) => m.to_string(),
                None => err.to_string(),
            };
            let mut f = Failure::error(message);
            if let Some(code) = err.get("code").and_then(Value::as_str) {
                f.transport = Some(json!({"kind": "transport", "openaiErrorCode": code}));
            }
            return Err(f);
        }
        self.set_tier(v.get("service_tier").and_then(Value::as_str));
        if self.asm.msg.response_id.is_none()
            && let Some(id) = v.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                self.asm.msg.response_id = Some(id.to_string());
            }
        let choice = v.pointer("/choices/0");
        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
            self.apply_usage(&u.clone());
        } else if let Some(u) = choice.and_then(|c| c.get("usage")).filter(|u| u.is_object()) {
            self.apply_usage(&u.clone());
        }
        let Some(choice) = choice else { return Ok(()) };

        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            let (stop, err) = map_finish_reason(reason);
            self.asm.msg.stop_reason = stop;
            if err.is_some() {
                self.asm.msg.error_message = err;
            }
        }
        let delta = choice.get("delta").unwrap_or(&Value::Null);

        if let Some(refusal) = delta.get("refusal").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            self.text_delta(refusal, out);
            self.asm.msg.stop_reason = StopReason::Error;
            self.asm.msg.error_message = Some("Provider returned a safety refusal".into());
        }

        let content = self.venice_filter.feed(&streaming_content_text(delta.get("content")));
        if !content.is_empty() {
            if let Some(detector) = &mut self.gemini_header_run {
                detector.reset();
            }
            self.asm.mark_first_token();
            if self.minimax_tags {
                self.tag_buf.push_str(&content);
                self.flush_tagged_text(out);
            } else if self.deepseek_strip {
                self.deepseek_buf.push_str(&content);
                self.flush_deepseek(false, out);
            } else if self.dsml.is_some() {
                let clean = self.dsml.as_mut().map(|h| h.feed(&content)).unwrap_or_default();
                if !clean.is_empty() {
                    self.append_text_delta(&clean, out);
                }
                self.collect_dsml_tool_calls();
            } else if let Some(h) = &mut self.kimi {
                // 같은 청크에 구조화 tool_calls도 있으면 표지만 지우고 되살린 호출은 버린다(이중 실행 방지).
                if delta.get("tool_calls").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) {
                    let clean = h.consume_without_calls(&content);
                    self.append_text_delta(&clean, out);
                } else {
                    let clean = h.feed(&content);
                    self.append_text_delta(&clean, out);
                    self.flush_healed_tool_calls(out);
                }
            } else {
                self.append_text_delta(&content, out);
            }
        }

        let reasoning = ["reasoning_content", "reasoning", "reasoning_text"]
            .into_iter()
            .find_map(|f| delta.get(f).and_then(Value::as_str).filter(|s| !s.is_empty()).map(|s| (f, s)));
        if let Some((field, text)) = reasoning {
            self.append_thinking_delta(text, Some(field), out);
            if let Some(detector) = &mut self.gemini_header_run
                && detector.push(text)
            {
                self.gemini_header_runaway_self_abort = true;
            }
        }

        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            if !calls.is_empty()
                && let Some(detector) = &mut self.gemini_header_run
            {
                detector.reset();
            }
            for tc in calls {
                self.tool_delta(tc, out);
            }
        }

        if self.gemini_header_runaway_self_abort && self.repetition.is_none() {
            self.abort_requested = true;
        }

        if let Some(details) = delta.get("reasoning_details").and_then(Value::as_array) {
            for d in details {
                if d.get("type").and_then(Value::as_str) != Some("reasoning.encrypted") {
                    continue;
                }
                let (Some(id), Some(_)) = (d.get("id").and_then(Value::as_str), d.get("data")) else { continue };
                for b in &mut self.asm.msg.content {
                    if let AssistantContent::ToolCall(tc) = b
                        && tc.id == id {
                            tc.thought_signature = Some(d.to_string());
                        }
                }
            }
        }
        Ok(())
    }

    fn text_delta(&mut self, text: &str, out: &mut Vec<E>) {
        let idx = match &self.cur {
            Cur::Text(i) => *i,
            _ => {
                self.finish_current(out);
                let idx = self.push_block(AssistantContent::Text(TextContent { text: String::new(), text_signature: None }));
                self.cur = Cur::Text(idx);
                self.asm.mark_first_token();
                let snap = self.asm.msg.snapshot();
                self.publish_block_event(idx, E::TextStart { content_index: idx, partial: snap }, out);
                idx
            }
        };
        if let Some(AssistantContent::Text(t)) = self.asm.msg.content.get_mut(idx) {
            t.text.push_str(text);
        }
        let snap = self.asm.msg.snapshot();
        self.publish_block_event(idx, E::TextDelta { content_index: idx, delta: text.to_string(), partial: snap }, out);
    }

    /// 원본 `appendThinking`: 서명이 있고 지금 블록 서명과 다르면 새 블록, 서명이 없으면 지금 추론 블록에 잇는다.
    fn thinking_delta(&mut self, sig: Option<&str>, text: &str, out: &mut Vec<E>) {
        let idx = match &self.cur {
            Cur::Thinking(i, f) if sig.is_none() || f.as_deref() == sig => *i,
            _ => {
                self.finish_current(out);
                let idx = self.push_block(AssistantContent::Thinking(ThinkingContent {
                    thinking: String::new(),
                    thinking_signature: sig.map(str::to_string),
                    ..Default::default()
                }));
                self.cur = Cur::Thinking(idx, sig.map(str::to_string));
                // 첫 토큰 시각은 부르는 쪽(`append_thinking_delta`)이 찍는다. 도구 호출만 있는 응답에는 `ttft`가 없다
                // (실측 `parity/out/host/wire-orig.txt`).
                let snap = self.asm.msg.snapshot();
                self.publish_block_event(idx, E::ThinkingStart { content_index: idx, partial: snap }, out);
                idx
            }
        };
        if let Some(AssistantContent::Thinking(t)) = self.asm.msg.content.get_mut(idx) {
            t.thinking.push_str(text);
        }
        let snap = self.asm.msg.snapshot();
        self.publish_block_event(idx, E::ThinkingDelta { content_index: idx, delta: text.to_string(), partial: snap }, out);
    }

    fn tool_delta(&mut self, tc: &Value, out: &mut Vec<E>) {
        let id = tc.get("id").and_then(Value::as_str).filter(|s| !s.is_empty());
        let wire_index = tc.get("index").and_then(Value::as_u64);
        let func = tc.get("function").unwrap_or(&Value::Null);
        let name = func.get("name").and_then(Value::as_str).filter(|s| !s.is_empty());
        let args = func.get("arguments").and_then(Value::as_str).unwrap_or("");

        let continues = match &self.cur {
            Cur::Tool { idx, wire_index: wi, .. } => {
                let cur_id = match self.asm.msg.content.get(*idx) {
                    Some(AssistantContent::ToolCall(c)) => c.id.as_str(),
                    _ => "",
                };
                match id {
                    Some(id) => id == cur_id,
                    None => wire_index.is_none() || wire_index == *wi,
                }
            }
            _ => false,
        };
        if !continues {
            self.finish_current(out);
            let idx = self.push_block(AssistantContent::ToolCall(ToolCall {
                id: id.unwrap_or("").to_string(),
                name: name.unwrap_or("").to_string(),
                arguments: json!({}),
                ..Default::default()
            }));
            self.cur = Cur::Tool { idx, partial: String::new(), wire_index };
            let snap = self.asm.msg.snapshot();
            self.publish_block_event(idx, E::ToolCallStart { content_index: idx, partial: snap }, out);
        }
        let Cur::Tool { idx, partial, .. } = &mut self.cur else { return };
        let idx = *idx;
        if let Some(AssistantContent::ToolCall(call)) = self.asm.msg.content.get_mut(idx) {
            if continues {
                if let Some(id) = id {
                    call.id = id.to_string();
                }
                if let Some(name) = name {
                    call.name = name.to_string();
                }
            }
            partial.push_str(args);
            call.arguments = parse_streaming_json(partial);
        }
        let snap = self.asm.msg.snapshot();
        self.publish_block_event(idx, E::ToolCallDelta { content_index: idx, delta: args.to_string(), partial: snap }, out);
    }
}

/// 원본 `normalizeStreamingContentText`: 문자열, 문자열·text 조각 배열, text 객체에서 글만 모은다.
pub(crate) fn streaming_content_text(content: Option<&Value>) -> String {
    let text_of = |o: &Value| -> Option<String> {
        if o.get("type").is_none_or(|t| t.as_str() == Some("text")) { o.get("text").and_then(Value::as_str).map(str::to_string) } else { None }
    };
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| match p {
                Value::String(s) => Some(s.clone()),
                Value::Object(_) => text_of(p),
                _ => None,
            })
            .collect(),
        Some(o @ Value::Object(_)) => text_of(o).unwrap_or_default(),
        _ => String::new(),
    }
}

/// 원본 `hasReplayUnsafeOpenAICompletionsDelta`: 이미 화면에 낼 내용(거절·글·도구 호출·추론)이 든 청크인가.
/// 이런 청크를 받은 뒤에는 같은 요청을 다시 보내 이어 붙일 수 없다.
pub(crate) fn is_replay_unsafe_chunk(chunk: &Value) -> bool {
    let Some(delta) = chunk.pointer("/choices/0/delta").filter(|d| d.is_object()) else { return false };
    let nonempty = |k: &str| delta.get(k).and_then(Value::as_str).is_some_and(|s| !s.is_empty());
    nonempty("refusal")
        || !streaming_content_text(delta.get("content")).is_empty()
        || delta.get("tool_calls").and_then(Value::as_array).is_some_and(|a| !a.is_empty())
        || ["reasoning_content", "reasoning", "reasoning_text"].iter().any(|k| nonempty(k))
}

/// 원본 `hasNetworkErrorFinishReason`.
pub(crate) fn is_network_error_chunk(chunk: &Value) -> bool {
    chunk.pointer("/choices/0/finish_reason").and_then(Value::as_str) == Some("network_error")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sse::SseParser;
    use crate::testutil::{check_invariants, model};
    use gjc_core::{Api, ImageContent, ToolSpec};

    fn m() -> Model {
        let mut m = model(Api::OpenAiCompletions, "openai", "gpt-4o");
        m.base_url = "https://api.openai.com/v1".into();
        m
    }

    fn user_img() -> Message {
        Message::User(UserMessage { provider_payload: None,
            content: UserContent::Blocks(vec![
                UserContentBlock::text("봐"),
                UserContentBlock::Image(ImageContent { data: "QUJD".into(), mime_type: "image/png".into() }),
            ]),
            synthetic: None, custom: None,
            attribution: None,
            timestamp: 1,
        })
    }

    fn tool_result(id: &str, content: Vec<UserContentBlock>) -> Message {
        Message::ToolResult(gjc_core::ToolResultMessage {
            tool_call_id: id.into(),
            tool_name: "read".into(),
            content,
            details: None,
            is_error: false,
            timestamp: 5,
        })
    }

    #[test]
    fn compat_detection_and_override() {
        let c = resolve_compat(&m());
        assert!(c.supports_store && c.supports_developer_role && c.supports_reasoning_effort);
        assert_eq!(c.max_tokens_field, "max_completion_tokens");
        assert_eq!(c.thinking_format, "openai");

        let mut ds = model(Api::OpenAiCompletions, "deepseek", "deepseek-reasoner");
        ds.base_url = "https://api.deepseek.com/v1".into();
        let c = resolve_compat(&ds);
        assert!(!c.supports_store && !c.supports_developer_role);
        assert_eq!(c.max_tokens_field, "max_tokens");
        assert_eq!(c.reasoning_effort_map.get("medium").map(String::as_str), Some("high"));
        assert_eq!(c.reasoning_effort_map.get("xhigh").map(String::as_str), Some("max"));
        assert!(c.requires_reasoning_content_for_tool_calls && !c.allows_synthetic_reasoning_content);

        let mut custom = m();
        custom.compat = json!({"maxTokensField": "max_tokens", "supportsReasoningEffort": false, "reasoningEffortMap": {"low": "tiny"}, "thinkingFormat": "qwen"});
        let c = resolve_compat(&custom);
        assert_eq!(c.max_tokens_field, "max_tokens");
        assert!(!c.supports_reasoning_effort);
        assert_eq!(c.thinking_format, "qwen");
        assert_eq!(c.reasoning_effort_map.get("low").map(String::as_str), Some("tiny"));
    }

    #[test]
    fn request_basics() {
        let model = m();
        let mut a = AssistantMessage::empty("openai-completions", "openai", "gpt-4o");
        a.content = vec![
            AssistantContent::Text(TextContent { text: "찾는 중".into(), text_signature: None }),
            AssistantContent::ToolCall(ToolCall { id: "call_1".into(), name: "read".into(), arguments: json!({"path": "a"}), ..Default::default() }),
            AssistantContent::ToolCall(ToolCall { id: "call_2".into(), name: "read".into(), arguments: json!({"path": "b"}), ..Default::default() }),
        ];
        a.stop_reason = StopReason::ToolUse;
        let ctx = Context {
            system_prompt: vec!["규칙1".into(), "규칙2".into()],
            messages: vec![
                user_img(),
                Message::Assistant(a),
                tool_result("call_1", vec![UserContentBlock::text("A")]),
                tool_result("call_2", vec![UserContentBlock::Image(ImageContent { data: "QQ==".into(), mime_type: "image/png".into() })]),
            ],
            tools: Some(vec![ToolSpec { name: "read".into(), description: "읽기".into(), parameters: json!({"type":"object","properties":{}}), ..Default::default() }]),
        };
        let opts = StreamOptions { api_key: Some("sk-x".into()), reasoning: Some(Effort::High), temperature: Some(0.2), ..Default::default() };
        let r = build_request(&model, &ctx, &opts);
        assert_eq!(r.url, "https://api.openai.com/v1/chat/completions");
        assert_eq!(r.header("authorization"), Some("Bearer sk-x"));
        let b = &r.body;
        assert_eq!(b["model"], "gpt-4o");
        assert_eq!(b["stream"], true);
        assert_eq!(b["stream_options"], json!({"include_usage": true}));
        assert_eq!(b["store"], false);
        assert_eq!(b["max_completion_tokens"], 32000);
        assert!(b.get("max_tokens").is_none());
        assert_eq!(b["temperature"], 0.2);
        assert_eq!(b["reasoning_effort"], "high");
        // 공급자 openai는 strict를 받으므로(mixed) 강제한 스키마와 `strict: true`를 싣는다.
        assert_eq!(b["tools"][0], json!({"type":"function","function":{"name":"read","description":"읽기","parameters":{"type":"object","properties":{},"required":[],"additionalProperties":false},"strict":true}}));
        let msgs = b["messages"].as_array().unwrap();
        // reasoning 모델 + developer 지원 + 다중 system 지원 → 항목별 developer 메시지
        assert_eq!(msgs[0], json!({"role": "developer", "content": "규칙1"}));
        assert_eq!(msgs[1], json!({"role": "developer", "content": "규칙2"}));
        assert_eq!(msgs[2]["content"][1]["image_url"]["url"], "data:image/png;base64,QUJD");
        assert_eq!(msgs[3]["role"], "assistant");
        assert_eq!(msgs[3]["content"], "찾는 중");
        assert_eq!(msgs[3]["tool_calls"][0]["function"]["arguments"], "{\"path\":\"a\"}");
        assert_eq!(msgs[3]["tool_calls"][1]["id"], "call_2");
        assert_eq!(msgs[4], json!({"role": "tool", "content": "A", "tool_call_id": "call_1"}));
        assert_eq!(msgs[5], json!({"role": "tool", "content": "(see attached image)", "tool_call_id": "call_2"}));
        assert_eq!(msgs[6]["role"], "user");
        assert_eq!(msgs[6]["content"][0]["text"], "Attached image(s) from tool result:");
        assert_eq!(msgs[6]["content"][1]["image_url"]["url"], "data:image/png;base64,QQ==");
        assert_eq!(msgs.len(), 7);
    }

    #[test]
    fn 도구_선택은_문자열로_실리고_도구가_없으면_none은_뺀다() {
        let tool = gjc_core::ToolSpec { name: "ask".into(), description: "d".into(), parameters: json!({"type": "object"}), ..Default::default() };
        let with_tools = Context { system_prompt: vec![], messages: vec![Message::user_text("hi")], tools: Some(vec![tool]) };
        let bare = Context { system_prompt: vec![], messages: vec![Message::user_text("hi")], tools: None };
        let required = StreamOptions { tool_choice: Some(gjc_core::ToolChoice::Required), ..Default::default() };
        let none = StreamOptions { tool_choice: Some(gjc_core::ToolChoice::None), ..Default::default() };
        assert_eq!(build_request(&m(), &with_tools, &required).body["tool_choice"], "required");
        assert_eq!(build_request(&m(), &with_tools, &none).body["tool_choice"], "none");
        assert!(build_request(&m(), &bare, &none).body.get("tool_choice").is_none());
        assert!(build_request(&m(), &with_tools, &StreamOptions::default()).body.get("tool_choice").is_none());
    }

    #[test]
    fn system_joined_when_multiple_unsupported_and_role_system_for_non_reasoning() {
        let mut model = m();
        model.reasoning = false;
        model.compat = json!({"supportsMultipleSystemMessages": false});
        let ctx = Context { system_prompt: vec!["a".into(), "b".into()], messages: vec![Message::user_text("hi")], tools: None };
        let b = build_request(&model, &ctx, &StreamOptions::default()).body;
        assert_eq!(b["messages"][0], json!({"role": "system", "content": "a\n\nb"}));
        assert!(b.get("reasoning_effort").is_none(), "reasoning 미지원 모델에는 추론 매핑 없음");
        assert!(b.get("tools").is_none());
    }

    #[test]
    fn composer_모델이면_규율_문구가_시스템_프롬프트_맨_앞에_들어간다() {
        let ctx = Context { system_prompt: vec!["a".into(), "b".into()], messages: vec![Message::user_text("hi")], tools: None };
        let mut model = m();
        model.id = "grok-composer-2.5-fast".into();
        let b = build_request(&model, &ctx, &StreamOptions::default()).body;
        let msgs = b["messages"].as_array().unwrap();
        assert_eq!(msgs[0], json!({"role": "developer", "content": COMPOSER_EDIT_DISCIPLINE_PROMPT}));
        assert_eq!(msgs[1], json!({"role": "developer", "content": "a"}));
        assert_eq!(msgs[2], json!({"role": "developer", "content": "b"}));

        // 호스트 프롬프트가 없어도 들어간다. 한 덩어리 모드면 맨 앞에 합친다.
        let none = Context { system_prompt: vec![], messages: vec![Message::user_text("hi")], tools: None };
        assert_eq!(build_request(&model, &none, &StreamOptions::default()).body["messages"][0]["content"], COMPOSER_EDIT_DISCIPLINE_PROMPT);
        model.reasoning = false;
        model.compat = json!({"supportsMultipleSystemMessages": false});
        let b = build_request(&model, &ctx, &StreamOptions::default()).body;
        assert_eq!(b["messages"][0], json!({"role": "system", "content": format!("{COMPOSER_EDIT_DISCIPLINE_PROMPT}\n\na\n\nb")}));

        // composer가 아니면 그대로다.
        let b = build_request(&m(), &ctx, &StreamOptions::default()).body;
        assert_eq!(b["messages"][0], json!({"role": "developer", "content": "a"}));
        assert!(!b.to_string().contains("File-editing discipline"));
    }

    #[test]
    fn reasoning_mappings_by_thinking_format() {
        let ctx = Context { system_prompt: vec![], messages: vec![Message::user_text("hi")], tools: None };
        let on = StreamOptions { reasoning: Some(Effort::Low), ..Default::default() };
        let off = StreamOptions::default();

        let mut zai = m();
        zai.compat = json!({"thinkingFormat": "zai"});
        assert_eq!(build_request(&zai, &ctx, &on).body["thinking"], json!({"type": "enabled"}));
        assert_eq!(build_request(&zai, &ctx, &off).body["thinking"], json!({"type": "disabled"}));

        let mut qwen = m();
        qwen.compat = json!({"thinkingFormat": "qwen"});
        assert_eq!(build_request(&qwen, &ctx, &on).body["enable_thinking"], true);
        assert_eq!(build_request(&qwen, &ctx, &off).body["enable_thinking"], false);

        let mut tmpl = m();
        tmpl.compat = json!({"thinkingFormat": "qwen-chat-template", "reasoningEffortMap": {"low": "default"}});
        assert_eq!(build_request(&tmpl, &ctx, &on).body["chat_template_kwargs"], json!({"enable_thinking": true, "reasoning_effort": "default"}));

        let mut or = m();
        or.compat = json!({"thinkingFormat": "openrouter"});
        assert_eq!(build_request(&or, &ctx, &on).body["reasoning"], json!({"effort": "low"}));
        assert!(build_request(&or, &ctx, &off).body.get("reasoning").is_none());

        let mut ds = model(Api::OpenAiCompletions, "deepseek", "deepseek-reasoner");
        ds.base_url = "https://api.deepseek.com".into();
        let b = build_request(&ds, &ctx, &StreamOptions { reasoning: Some(Effort::Xhigh), ..Default::default() }).body;
        assert_eq!(b["reasoning_effort"], "max");
        assert_eq!(b["max_tokens"], 32000);
        assert!(b.get("store").is_none() && b.get("max_completion_tokens").is_none());
    }

    #[test]
    fn 도구를_정하지_않은_요청만_도구_이력에_빈_tools를_넣는다() {
        let mut a = AssistantMessage::empty("openai-completions", "openai", "gpt-4o");
        a.content = vec![AssistantContent::ToolCall(ToolCall { id: "c".into(), name: "n".into(), arguments: json!({}), ..Default::default() })];
        a.stop_reason = StopReason::ToolUse;
        let history = vec![Message::user_text("u"), Message::Assistant(a), tool_result("c", vec![UserContentBlock::text("r")])];
        let none = StreamOptions { tool_choice: Some(gjc_core::ToolChoice::None), ..Default::default() };
        let unspecified = Context { system_prompt: vec![], messages: history.clone(), tools: None };
        let b = build_request(&m(), &unspecified, &none).body;
        assert_eq!(b["tools"], json!([]));
        assert!(b.get("tool_choice").is_none(), "빈 목록이면 none을 빼다");
        // 일부러 비운 목록(`/btw`)은 넣지 않는다.
        let empty = Context { system_prompt: vec![], messages: history, tools: Some(vec![]) };
        assert!(build_request(&m(), &empty, &none).body.get("tools").is_none());
        // 도구 이력이 없으면 정하지 않아도 넣지 않는다.
        let plain = Context { system_prompt: vec![], messages: vec![Message::user_text("u")], tools: None };
        assert!(build_request(&m(), &plain, &none).body.get("tools").is_none());
    }

    #[test]
    fn minimax_m3는_reasoning_effort_대신_스위치를_보낸다() {
        let ctx = Context { system_prompt: vec![], messages: vec![Message::user_text("u")], tools: None };
        let mut mm = model(Api::OpenAiCompletions, "minimax-code", "MiniMax-M3");
        mm.base_url = "https://api.minimax.io/v1".into();
        mm.reasoning = true;
        let b = build_request(&mm, &ctx, &StreamOptions { reasoning: Some(Effort::Low), ..Default::default() }).body;
        assert_eq!(b["thinking"], json!({"type": "adaptive"}));
        assert!(b.get("reasoning_effort").is_none());
        assert_eq!(build_request(&mm, &ctx, &StreamOptions::default()).body["thinking"], json!({"type": "disabled"}));
        // M2.x는 조절이 없다.
        mm.id = "MiniMax-M2.7".into();
        let b = build_request(&mm, &ctx, &StreamOptions { reasoning: Some(Effort::High), ..Default::default() }).body;
        assert!(b.get("thinking").is_none() && b.get("reasoning_effort").is_none());
        // 감사 안 된 주소의 zai 형식은 추론 조절이 없으므로 끔도 보내지 않는다.
        let mut z = model(Api::OpenAiCompletions, "custom", "glm-5");
        z.base_url = "https://llm.example.com/v1".into();
        z.reasoning = true;
        z.compat = json!({"thinkingFormat": "zai"});
        assert!(build_request(&z, &ctx, &StreamOptions::default()).body.get("thinking").is_none());
    }

    #[test]
    fn 도구_결과_뒤_user_앞에_다리_assistant를_넣는다() {
        let mut model = m();
        model.compat = json!({"requiresAssistantAfterToolResult": true});
        let mut a = AssistantMessage::empty("openai-completions", "openai", "gpt-4o");
        a.content = vec![AssistantContent::ToolCall(ToolCall { id: "c".into(), name: "n".into(), arguments: json!({}), ..Default::default() })];
        let ctx = Context {
            system_prompt: vec![],
            messages: vec![Message::user_text("u"), Message::Assistant(a), tool_result("c", vec![UserContentBlock::text("r")]), Message::user_text("다음")],
            tools: None,
        };
        let msgs = convert_messages(&model, &ctx, &resolve_compat(&model));
        let roles: Vec<&str> = msgs.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["user", "assistant", "tool", "assistant", "user"]);
        assert_eq!(msgs[1]["content"], "", "null 대신 빈 글로 시작한다");
        assert_eq!(msgs[3]["content"], "I have processed the tool results.");
        // 플래그가 없으면 넣지 않는다.
        assert_eq!(convert_messages(&m(), &ctx, &resolve_compat(&m())).len(), 4);
    }

    #[test]
    fn tool_choice와_추론을_함께_못_받는_백엔드는_추론을_뺀다() {
        let tools = Context { system_prompt: vec![], messages: vec![Message::user_text("u")], tools: Some(vec![ToolSpec { name: "t".into(), description: "d".into(), parameters: json!({"type": "object"}), ..Default::default() }]) };
        let opts = |c| StreamOptions { tool_choice: Some(c), reasoning: Some(Effort::High), ..Default::default() };
        // DeepSeek 직통 추론 모델은 tool_choice 자체를 받지 않는다(감지 `supportsToolChoice: false`): 선택을 빼고 추론은 둔다.
        let mut direct = model(Api::OpenAiCompletions, "deepseek", "deepseek-reasoner");
        direct.reasoning = true;
        direct.base_url = "https://api.deepseek.com".into();
        let b = build_request(&direct, &tools, &opts(gjc_core::ToolChoice::Required)).body;
        assert!(b.get("tool_choice").is_none() && b.get("reasoning_effort").is_some(), "{b}");
        // 다른 경로의 DeepSeek은 선택을 보내고, 그 요청에서 추론을 뺀다.
        let mut ds = model(Api::OpenAiCompletions, "nvidia", "deepseek-ai/deepseek-v4");
        ds.reasoning = true;
        ds.base_url = "https://integrate.api.nvidia.com/v1".into();
        ds.compat = json!({"supportsReasoningEffort": true});
        let with_effort = build_request(&ds, &tools, &StreamOptions { reasoning: Some(Effort::High), ..Default::default() }).body;
        assert!(with_effort.get("reasoning_effort").is_some());
        let b = build_request(&ds, &tools, &opts(gjc_core::ToolChoice::Auto)).body;
        assert!(b.get("reasoning_effort").is_none() && b["tool_choice"] == "auto", "DeepSeek 추론은 tool_choice가 있으면 auto여도 뺀다: {b}");
        let mut kimi = model(Api::OpenAiCompletions, "moonshot", "kimi-k2-thinking");
        kimi.reasoning = true;
        kimi.base_url = "https://api.moonshot.ai/v1".into();
        let auto = build_request(&kimi, &tools, &opts(gjc_core::ToolChoice::Auto)).body;
        assert_eq!(auto["thinking"], json!({"type": "enabled"}));
        let forced = build_request(&kimi, &tools, &opts(gjc_core::ToolChoice::Required)).body;
        assert_eq!(forced["thinking"], json!({"type": "disabled"}), "강제 선택이면 zai 형식 추론을 끈다");
    }

    #[test]
    fn openrouter_anthropic은_마지막_글에_cache_control을_단다() {
        let model = model(Api::OpenAiCompletions, "openrouter", "anthropic/claude-sonnet-4");
        let ctx = Context { system_prompt: vec!["s".into()], messages: vec![Message::user_text("u")], tools: None };
        let b = build_request(&model, &ctx, &StreamOptions::default()).body;
        let last = b["messages"].as_array().unwrap().last().unwrap().clone();
        assert_eq!(last["content"], json!([{"type": "text", "text": "u", "cache_control": {"type": "ephemeral"}}]));
        let other = build_request(&crate::testutil::model(Api::OpenAiCompletions, "openrouter", "openai/gpt-4o"), &ctx, &StreamOptions::default()).body;
        assert_eq!(other["messages"].as_array().unwrap().last().unwrap()["content"], "u");
    }

    #[test]
    fn assistant_reasoning_field_and_synthetic_placeholder() {
        let mut model = m();
        model.compat = json!({"requiresReasoningContentForToolCalls": true});
        let mut a = AssistantMessage::empty("openai-completions", "openai", "gpt-4o");
        a.content = vec![AssistantContent::ToolCall(ToolCall { id: "c".into(), name: "n".into(), arguments: json!({}), ..Default::default() })];
        a.stop_reason = StopReason::ToolUse;
        let ctx = Context { system_prompt: vec![], messages: vec![Message::user_text("u"), Message::Assistant(a), tool_result("c", vec![UserContentBlock::text("r")])], tools: None };
        let msgs = convert_messages(&model, &ctx, &resolve_compat(&model));
        assert_eq!(msgs[1]["reasoning_content"], ".");
        assert_eq!(msgs[1]["content"], "", "추론 필드가 있으면 null 대신 빈 글(원본 실측 completions_history_wire_probe)");

        let mut b = AssistantMessage::empty("openai-completions", "openai", "gpt-4o");
        b.content = vec![
            AssistantContent::Thinking(ThinkingContent { thinking: "생각".into(), thinking_signature: Some("reasoning".into()), ..Default::default() }),
            AssistantContent::Text(TextContent { text: "답".into(), text_signature: None }),
            AssistantContent::ToolCall(ToolCall { id: "c".into(), name: "n".into(), arguments: json!({}), ..Default::default() }),
        ];
        b.stop_reason = StopReason::ToolUse;
        let ctx = Context {
            system_prompt: vec![],
            messages: vec![Message::user_text("u"), Message::Assistant(b.clone()), tool_result("c", vec![UserContentBlock::text("r")])],
            tools: None,
        };
        let msgs = convert_messages(&model, &ctx, &resolve_compat(&model));
        assert_eq!(msgs[1]["reasoning"], "생각", "첫 thinking의 서명이 필드명이 된다");
        assert!(msgs[1].get("reasoning_content").is_none());
        assert_eq!(msgs[1]["content"], "답");
        // 플래그가 없으면 thinking을 되돌려 보내지 않는다.
        let plain = convert_messages(&m(), &ctx, &resolve_compat(&m()));
        assert!(plain[1].get("reasoning").is_none() && plain[1].get("reasoning_content").is_none());
    }

    #[test]
    fn foreign_tool_ids_are_normalized_with_results() {
        let mut model = m();
        model.provider = "openai".into();
        let mut a = AssistantMessage::empty("openai-responses", "openai", "gpt-5");
        a.content = vec![AssistantContent::ToolCall(ToolCall {
            id: "call_abc|fc_".to_string() + &"x".repeat(100),
            name: "n".into(),
            arguments: json!({}),
            ..Default::default()
        })];
        a.stop_reason = StopReason::ToolUse;
        let id = match &a.content[0] {
            AssistantContent::ToolCall(t) => t.id.clone(),
            _ => unreachable!(),
        };
        let ctx = Context { system_prompt: vec![], messages: vec![Message::Assistant(a), tool_result(&id, vec![UserContentBlock::text("r")])], tools: None };
        let msgs = convert_messages(&model, &ctx, &resolve_compat(&model));
        assert_eq!(msgs[0]["tool_calls"][0]["id"], "call_abc");
        assert_eq!(msgs[1]["tool_call_id"], "call_abc");
    }

    fn feed(dec: &mut Decoder, chunks: &[&str]) -> Vec<E> {
        let mut events = Vec::new();
        let mut p = SseParser::new();
        for c in chunks {
            for ev in p.push(c.as_bytes()) {
                events.extend(dec.on_event(&ev));
            }
        }
        for ev in p.finish() {
            events.extend(dec.on_event(&ev));
        }
        events
    }

    const RECORDING: [&str; 12] = [
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"음, \"}}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"생각\"}}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"파일을 \"}}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"읽습니다\"}}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_A\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"\"}}]}}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"a.ts\\\"}\"}}]}}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_B\",\"type\":\"function\",\"function\":{\"name\":\"ls\",\"arguments\":\"{}\"}}]}}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":40,\"total_tokens\":160,\"prompt_tokens_details\":{\"cached_tokens\":20,\"cache_write_tokens\":10},\"completion_tokens_details\":{\"reasoning_tokens\":7}}}\n\n",
        "data: [DONE]\n\n",
    ];

    fn delta_chunk(delta: Value) -> String {
        format!("data: {}\n\n", json!({"id": "c", "choices": [{"index": 0, "delta": delta}]}))
    }

    fn stop_chunk(reason: &str) -> String {
        format!("data: {}\n\n", json!({"id": "c", "choices": [{"index": 0, "delta": {}, "finish_reason": reason}], "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}}))
    }

    fn decode(model: &Model, chunks: Vec<String>) -> (Vec<E>, AssistantMessage) {
        let mut dec = Decoder::new(model);
        let refs: Vec<&str> = chunks.iter().map(String::as_str).collect();
        let mut events = feed(&mut dec, &refs);
        events.extend(dec.finish());
        let msg = check_invariants(&events);
        (events, msg)
    }

    #[test]
    fn minimax_태그는_추론_블록이_된다() {
        let model = model(Api::OpenAiCompletions, "minimax-code", "MiniMax-M2");
        let chunks = ["앞 <thi", "nk>생각", "</th", "ink>답"].iter().map(|c| delta_chunk(json!({"content": c}))).chain([stop_chunk("stop")]).collect();
        let (_, msg) = decode(&model, chunks);
        let kinds: Vec<_> = msg.content.iter().map(|c| match c {
            AssistantContent::Text(t) => format!("text:{}", t.text),
            AssistantContent::Thinking(t) => format!("thinking:{}:{:?}", t.thinking, t.thinking_signature),
            _ => "tool".into(),
        }).collect();
        assert_eq!(kinds, ["text:앞 ", "thinking:생각:None", "text:답"]);
    }

    #[test]
    fn kimi_토큰은_도구_호출로_되살리고_stop을_tool_use로_올린다() {
        let model = model(Api::OpenAiCompletions, "mock", "kimi-k2-instruct");
        let leak = "<|tool_calls_section_begin|><|tool_call_begin|>functions.read:0<|tool_call_argument_begin|>{\"path\": \"a\"}<|tool_call_end|><|tool_calls_section_end|>";
        let (_, msg) = decode(&model, vec![delta_chunk(json!({"content": format!("읽음 {leak}")})), stop_chunk("stop")]);
        assert_eq!(msg.stop_reason, StopReason::ToolUse);
        let AssistantContent::ToolCall(tc) = &msg.content[1] else { panic!("도구 호출 아님: {:?}", msg.content) };
        assert_eq!((tc.name.as_str(), &tc.arguments), ("read", &json!({"path": "a"})));
        assert!(matches!(&msg.content[0], AssistantContent::Text(t) if t.text == "읽음 "));
    }

    #[test]
    fn 추론_반복이_걸리면_감시_종료로_끝난다() {
        let model = m();
        let line = "same thought again and again\n";
        let chunks = (0..14).map(|_| delta_chunk(json!({"reasoning_content": line}))).chain([delta_chunk(json!({"content": "답"})), stop_chunk("stop")]).collect();
        let (events, msg) = decode(&model, chunks);
        assert!(matches!(events.last(), Some(E::Error { .. })));
        assert_eq!(msg.stop_reason, StopReason::Error);
        assert_eq!(msg.error_message.as_deref(), Some(REPETITION_GUARD_STOP_MESSAGE));
        assert_eq!(msg.error_code.as_deref(), Some(crate::session_retry::REPETITION_GUARD_ERROR_CODE));
        let AssistantContent::Thinking(t) = &msg.content[0] else { panic!("추론 아님") };
        assert_eq!(t.thinking, line.repeat(12), "걸린 줄까지만 낸다");
        assert!(matches!(&msg.content[1], AssistantContent::Text(t) if t.text == "답"), "걸린 뒤 창 안의 글은 처리한다");
    }

    #[test]
    fn 걸린_뒤_창이_차면_끊기를_요청한다() {
        let model = m();
        let mut dec = Decoder::new(&model);
        // 열두 번째 줄에서 걸린다. 그 뒤 청크 64개를 받으면 끊기를 요청한다.
        let chunks: Vec<String> = (0..12).map(|_| delta_chunk(json!({"reasoning_content": "loop line here\n"}))).collect();
        let refs: Vec<&str> = chunks.iter().map(String::as_str).collect();
        feed(&mut dec, &refs);
        assert!(!dec.abort_requested());
        let more: Vec<String> = (0..64).map(|i| delta_chunk(json!({"content": format!("t{i} ")}))).collect();
        let refs: Vec<&str> = more.iter().map(String::as_str).collect();
        feed(&mut dec, &refs[..63]);
        assert!(!dec.abort_requested());
        feed(&mut dec, &refs[63..]);
        assert!(dec.abort_requested());
        let end = dec.finish();
        assert!(matches!(end.last(), Some(E::Error { error, .. }) if error.error_code.as_deref() == Some("repetition_guard_tripped")));
        assert!(!dec.abort_requested());
    }

    #[test]
    fn decodes_full_recording() {
        let model = m();
        let mut dec = Decoder::new(&model);
        let mut events = feed(&mut dec, &RECORDING);
        events.extend(dec.finish());
        let msg = check_invariants(&events);
        assert!(matches!(events.last(), Some(E::Done { reason: gjc_core::DoneReason::ToolUse, .. })));
        assert_eq!(msg.response_id.as_deref(), Some("chatcmpl-1"));
        assert_eq!(msg.content.len(), 4, "thinking, text, tool, tool");
        let AssistantContent::Thinking(t) = &msg.content[0] else { panic!("thinking 아님") };
        assert_eq!((t.thinking.as_str(), t.thinking_signature.as_deref()), ("음, 생각", Some("reasoning_content")));
        assert_eq!(msg.text(), "파일을 읽습니다");
        let calls: Vec<_> = msg.tool_calls().collect();
        assert_eq!((calls[0].id.as_str(), calls[0].name.as_str()), ("call_A", "read"));
        assert_eq!(calls[0].arguments, json!({"path": "a.ts"}));
        assert_eq!((calls[1].id.as_str(), calls[1].arguments.clone()), ("call_B", json!({})));
        // usage: input = 120 - 20 - 10, cacheRead=20, cacheWrite=10, reasoning은 output의 부분집합
        assert_eq!((msg.usage.input, msg.usage.output, msg.usage.cache_read, msg.usage.cache_write), (90, 40, 20, 10));
        assert_eq!(msg.usage.total_tokens, 160);
        assert_eq!(msg.usage.reasoning_tokens, Some(7));
        let expect = 3.0 / 1e6 * 90.0 + 15.0 / 1e6 * 40.0 + 0.3 / 1e6 * 20.0 + 3.75 / 1e6 * 10.0;
        assert!((msg.usage.cost.total - expect).abs() < 1e-12);
    }

    #[test]
    fn same_result_when_stream_is_split_per_byte() {
        let joined = RECORDING.concat();
        let model = m();
        let mut whole = Decoder::new(&model);
        let mut a = feed(&mut whole, &[joined.as_str()]);
        a.extend(whole.finish());
        let bytes: Vec<String> = joined.chars().map(String::from).collect();
        let refs: Vec<&str> = bytes.iter().map(String::as_str).collect();
        let mut dec = Decoder::new(&model);
        let mut b = feed(&mut dec, &refs);
        b.extend(dec.finish());
        let (ma, mb) = (check_invariants(&a), check_invariants(&b));
        assert_eq!(ma.content, mb.content);
        assert_eq!(ma.usage, mb.usage);
    }

    #[test]
    fn eof_without_done_still_completes_and_finish_reasons_map() {
        let model = m();
        for (reason, want, err) in [
            ("stop", StopReason::Stop, None),
            ("length", StopReason::Length, None),
            ("content_filter", StopReason::Error, Some("Provider finish_reason: content_filter")),
            ("weird", StopReason::Error, Some("Provider finish_reason: weird")),
        ] {
            let mut dec = Decoder::new(&model);
            let chunk = format!("data: {{\"id\":\"x\",\"choices\":[{{\"delta\":{{\"content\":\"hi\"}},\"finish_reason\":\"{reason}\"}}]}}\n\n");
            let mut events = feed(&mut dec, &[chunk.as_str()]);
            events.extend(dec.finish());
            let msg = check_invariants(&events);
            assert_eq!(msg.stop_reason, want, "{reason}");
            assert_eq!(msg.error_message.as_deref(), err, "{reason}");
        }
    }

    #[test]
    fn truncated_tool_arguments_are_flagged() {
        let model = m();
        let mut dec = Decoder::new(&model);
        let mut events = feed(
            &mut dec,
            &[
                "data: {\"id\":\"x\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c\",\"function\":{\"name\":\"w\",\"arguments\":\"{\\\"a\\\":\\\"b\"}}]}}]}\n\n",
                "data: {\"id\":\"x\",\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
            ],
        );
        events.extend(dec.finish());
        let msg = check_invariants(&events);
        assert_eq!(msg.stop_reason, StopReason::Length);
        let tc = msg.tool_calls().next().unwrap();
        assert_eq!(tc.incomplete_arguments, Some(true));
        assert_eq!(tc.arguments, json!({"a": "b"}));
    }

    #[test]
    fn empty_zero_usage_response_is_an_error_and_refusal_is_safety_stop() {
        let model = m();
        let mut dec = Decoder::new(&model);
        let mut events = feed(
            &mut dec,
            &["data: {\"id\":\"x\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":0,\"completion_tokens\":0,\"total_tokens\":0}}\n\n", "data: [DONE]\n\n"],
        );
        events.extend(dec.finish());
        let msg = check_invariants(&events);
        assert_eq!(msg.error_message.as_deref(), Some("Provider returned an empty response with zero token usage"));
        assert_eq!(msg.extra["transportFailure"]["providerCode"], "empty_response");

        let mut dec = Decoder::new(&model);
        let mut events = feed(&mut dec, &["data: {\"id\":\"x\",\"choices\":[{\"delta\":{\"refusal\":\"안 됩니다\"}}]}\n\n", "data: [DONE]\n\n"]);
        events.extend(dec.finish());
        let msg = check_invariants(&events);
        assert_eq!(msg.stop_reason, StopReason::Error);
        assert_eq!(msg.text(), "안 됩니다");
        assert_eq!(msg.error_message.as_deref(), Some("Provider returned a safety refusal"));
    }

    #[test]
    fn error_chunk_and_bad_json_fail_the_turn() {
        let model = m();
        let mut dec = Decoder::new(&model);
        let events = feed(&mut dec, &["data: {\"error\":{\"message\":\"boom\",\"code\":\"context_length_exceeded\"}}\n\n"]);
        let msg = check_invariants(&events);
        assert_eq!(msg.error_message.as_deref(), Some("boom"));
        assert_eq!(msg.extra["transportFailure"]["openaiErrorCode"], "context_length_exceeded");
        let mut dec = Decoder::new(&model);
        let events = feed(&mut dec, &["data: {not json\n\n"]);
        assert_eq!(check_invariants(&events).stop_reason, StopReason::Error);
    }

    #[test]
    fn usage_is_replaced_only_when_total_does_not_shrink() {
        let model = m();
        let mut dec = Decoder::new(&model);
        let mut events = feed(
            &mut dec,
            &[
                "data: {\"id\":\"x\",\"choices\":[{\"delta\":{\"content\":\"a\"}}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\n\n",
                "data: {\"id\":\"x\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2}}\n\n",
            ],
        );
        events.extend(dec.finish());
        let msg = check_invariants(&events);
        assert_eq!((msg.usage.input, msg.usage.output, msg.usage.total_tokens), (10, 5, 15));
    }

    /// 공백 글 + 이미지 둘 + 글: 원본은 공백 글을 빼고, 비전이 없으면 자리표시 글을 끝에 한 번만 단다.
    fn mixed_user() -> Context {
        let img = || UserContentBlock::Image(ImageContent { data: "QUJD".into(), mime_type: "image/png".into() });
        Context {
            system_prompt: Vec::new(),
            messages: vec![
                Message::User(UserMessage { provider_payload: None,
                    content: UserContent::Blocks(vec![UserContentBlock::text("  "), img(), UserContentBlock::text("둘"), img()]),
                    synthetic: None, custom: None,
                    attribution: None,
                    timestamp: 1,
                }),
                Message::User(UserMessage { provider_payload: None, content: UserContent::Text(" \n".into()), synthetic: None, custom: None, attribution: None, timestamp: 2 }),
            ],
            tools: None,
        }
    }

    #[test]
    fn 사용자_블록은_공백_글을_빼고_비전이_없으면_자리표시를_끝에_한_번_단다() {
        let mut model = m();
        let ctx = mixed_user();
        model.input = vec!["text".into()];
        let msgs = convert_messages(&model, &ctx, &resolve_compat(&model));
        assert_eq!(msgs.len(), 1, "공백뿐인 문자열 메시지는 보내지 않는다");
        assert_eq!(msgs[0]["content"], json!([{"type": "text", "text": "둘"}, {"type": "text", "text": NON_VISION_IMAGE_PLACEHOLDER}]));
        model.input = vec!["text".into(), "image".into()];
        let msgs = convert_messages(&model, &ctx, &resolve_compat(&model));
        let kinds: Vec<&str> = msgs[0]["content"].as_array().unwrap().iter().map(|p| p["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["image_url", "text", "image_url"], "비전이 있으면 블록 차례 그대로");
    }

    #[test]
    fn 도구_strict_방식() {
        let read = ToolSpec { name: "read".into(), description: "읽기".into(), parameters: json!({"type": "object", "properties": {"p": {"type": "string"}}}), ..Default::default() };
        let ctx = Context { system_prompt: vec![], messages: vec![Message::user_text("u")], tools: Some(vec![read]) };
        let opts = StreamOptions::default();
        // 모르는 공급자·주소는 strict를 싣지 않는다(원래 스키마 그대로).
        let mut plain = m();
        plain.provider = "mock".into();
        plain.base_url = "http://127.0.0.1:9/v1".into();
        let b = build_request(&plain, &ctx, &opts).body;
        assert_eq!(b["tools"][0]["function"], json!({"name": "read", "description": "읽기", "parameters": {"type": "object", "properties": {"p": {"type": "string"}}}}));
        // compat로 켤 수 있다.
        plain.compat = json!({"supportsStrictMode": true});
        assert_eq!(build_request(&plain, &ctx, &opts).body["tools"][0]["function"]["strict"], true);
        // `none`이면 끈다. cerebras는 `all_strict`.
        plain.compat = json!({"supportsStrictMode": true, "toolStrictMode": "none"});
        assert!(build_request(&plain, &ctx, &opts).body["tools"][0]["function"].get("strict").is_none());
        let mut cerebras = m();
        cerebras.provider = "cerebras".into();
        cerebras.base_url = "https://api.cerebras.ai/v1".into();
        let b = build_request(&cerebras, &ctx, &opts).body;
        assert_eq!(b["tools"][0]["function"]["strict"], true);
        // `all_strict`로 보낸 요청이 strict를 탓하며 거절되면 strict 없이 다시 보낸다. mixed 요청은 다시 보내지 않는다.
        assert!(should_retry_without_strict_tools(&cerebras, &b, 400, "Tools with mixed values for 'strict' are not allowed"));
        assert!(should_retry_without_strict_tools(&cerebras, &b, 422, "wrong_api_format"));
        assert!(!should_retry_without_strict_tools(&cerebras, &b, 500, "wrong_api_format"));
        assert!(!should_retry_without_strict_tools(&cerebras, &b, 400, "bad request"));
        assert!(!should_retry_without_strict_tools(&m(), &build_request(&m(), &ctx, &opts).body, 400, "wrong_api_format"));
        let retried = build_request_with_strict(&cerebras, &ctx, &opts, Some("none")).body;
        assert!(retried["tools"][0]["function"].get("strict").is_none());
        // OpenRouter의 Anthropic 모델이 문법이 너무 크다고 하면 이 세션 내내 strict를 끈다.
        let mut or = m();
        or.provider = "openrouter".into();
        or.id = "anthropic/claude-x".into();
        assert!(is_compiled_grammar_too_large(&or, 400, "invalid_request_error: compiled grammar is too large"));
        assert!(!is_compiled_grammar_too_large(&m(), 400, "invalid_request_error: compiled grammar is too large"));
        let state = gjc_core::ProviderSessionState::new();
        let with_state = StreamOptions { provider_state: Some(state.clone()), ..Default::default() };
        assert_eq!(build_request(&or, &ctx, &with_state).body["tools"][0]["function"]["strict"], true);
        state.disable_strict_tools(&strict_state_key(&or));
        assert!(build_request(&or, &ctx, &with_state).body["tools"][0]["function"].get("strict").is_none());
        // 같은 OpenRouter라도 deepseek 계열은 strict를 받지 않는다.
        let mut ds = or.clone();
        ds.id = "deepseek/deepseek-chat".into();
        ds.base_url = "https://openrouter.ai/api/v1".into();
        assert!(build_request(&ds, &ctx, &opts).body["tools"][0]["function"].get("strict").is_none());
    }

    #[test]
    fn dsml_recovery_venice_malformed_and_gemini_header_runaway() {
        let bash_tool = ToolSpec {
            name: "bash".into(),
            description: "run".into(),
            parameters: json!({"type": "object", "properties": {"command": {"type": "string"}}}),
            ..Default::default()
        };
        let req_body = json!({"tools": [{"type": "function", "function": {"name": "bash"}}]});

        // 1. DSML recovery emits recovered tool call and promotes stop -> toolUse.
        let ds_model = model(Api::OpenAiCompletions, "openrouter", "deepseek/deepseek-v3.2");
        let mut dec = Decoder::new(&ds_model).with_request_context(std::slice::from_ref(&bash_tool), &req_body, None);
        let chunk = json!({
            "choices": [{
                "delta": {"content": "Checking.\n<｜DSML｜tool_calls><｜DSML｜invoke name=\"bash\"><｜DSML｜parameter name=\"command\" string=\"true\">ls</｜DSML｜parameter></｜DSML｜invoke></｜DSML｜tool_calls>"},
                "finish_reason": "stop"
            }]
        });
        let mut evs = dec.on_event(&SseEvent { event: None, data: chunk.to_string(), id: None, raw: vec![], carried: vec![] });
        evs.extend(dec.finish());
        let msg = check_invariants(&evs);
        assert_eq!(msg.stop_reason, StopReason::ToolUse);
        let calls: Vec<_> = msg.tool_calls().collect();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "bash");
        assert_eq!(calls[0].arguments, json!({"command": "ls"}));

        // 2. Venice malformed `_i` + `command` payload fails with venice_deepseek_malformed_tool_call.
        let venice = model(Api::OpenAiCompletions, "venice", "deepseek-v3.2");
        let mut vdec = Decoder::new(&venice).with_request_context(std::slice::from_ref(&bash_tool), &req_body, None);
        let vchunk = json!({
            "choices": [{
                "delta": {"content": "Let me check <｜DSML｜ invoke name=\"_i\" string=\"true\">test</｜DSML｜ parameter>\n<｜DSML｜ parameter name=\"command\" string=\"true\">ls</｜DSML｜ parameter>"},
                "finish_reason": "stop"
            }]
        });
        let mut vevs = vdec.on_event(&SseEvent { event: None, data: vchunk.to_string(), id: None, raw: vec![], carried: vec![] });
        vevs.extend(vdec.finish());
        let vmsg = check_invariants(&vevs);
        assert_eq!(vmsg.stop_reason, StopReason::Error);
        assert_eq!(vmsg.error_code.as_deref(), Some("venice_deepseek_malformed_tool_call"));

        // 3. Gemini reasoning-summary header runaway trips abort_requested and fails with gemini_header_runaway.
        let gem = model(Api::OpenAiCompletions, "openrouter", "google/gemini-3-pro-preview");
        let mut gdec = Decoder::new(&gem);
        let mut gevs = Vec::new();
        for i in 0..64 {
            let c = json!({"choices": [{"delta": {"reasoning": format!("**Step {i}**\n")}}]});
            gevs.extend(gdec.on_event(&SseEvent { event: None, data: c.to_string(), id: None, raw: vec![], carried: vec![] }));
        }
        assert!(gdec.abort_requested());
        gevs.extend(gdec.finish());
        let gmsg = check_invariants(&gevs);
        assert_eq!(gmsg.stop_reason, StopReason::Error);
        assert_eq!(gmsg.error_code.as_deref(), Some(crate::thinking_loop::GEMINI_HEADER_RUNAWAY_ERROR_CODE));
    }
}

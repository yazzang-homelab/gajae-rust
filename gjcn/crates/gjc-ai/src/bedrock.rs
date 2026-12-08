//! Amazon Bedrock Converse Stream(`bedrock-converse-stream`). 원본 `packages/ai/src/providers/amazon-bedrock.ts`와
//! `bedrock-claude-cache-policy.ts`를 옮긴 것이다.
//!
//! `https://bedrock-runtime.{region}.amazonaws.com/model/{모델 id}/converse-stream`에 SigV4(또는 `AWS_BEARER_TOKEN_BEDROCK`
//! 베어러 토큰)로 요청하고, `application/vnd.amazon.eventstream` 응답을 푼다. 주소는 모델의 `baseUrl`이 아니라 리전에서 만든다
//! (원본도 같다). 프록시는 reqwest가 `HTTPS_PROXY`를 읽어 따른다.
//!
//! # 원본과 다른 점 / 미구현
//! - 요청 머리의 `user-agent`·`accept-encoding` 등 HTTP 클라이언트가 붙이는 값(원본은 Bun의 `fetch`).
//! - `cacheRetention`은 모델 값(models.yml) → `GJC_CACHE_RETENTION`·`PI_CACHE_RETENTION` → `short` 순으로 정하고, `none`이면 캐시 지점을 넣지 않는다.
//!   `region`·`profile`·`thinkingBudgets`·`interleavedThinking`·`thinkingDisplay`·`topP` 옵션도 [`StreamOptions`]에 없어 기본값을 쓴다
//!   (리전은 `AWS_REGION`/`AWS_DEFAULT_REGION`/`us-east-1`, 프로필은 `AWS_PROFILE`).
//! - 1시간 캐시 쓰기 단가가 따로 있는 모델(Haiku 5.5)의 `usage.cttl`.
//! - 이름으로 도구를 지정하는 `toolChoice`(`ToolChoice`에 그 꼴이 없다)와 `toolChoiceIncapability` 이벤트, 지원 등급의 디스크 캐시.
//! - `onPayload` 훅, 서로 다른 모델 간 `fallbackManaged` 협조.

use crate::tool_choice::{is_forced_tool_choice_unsupported, resolve_tool_choice};
use crate::aws_credentials::{credential_env, is_valid_bearer_token, assert_region_label, resolve_credentials};
use crate::aws_eventstream::{EventStreamDecoder, EventStreamMessage};
use crate::aws_sigv4::{AwsCredentials, SignParams, encode_uri_component, sign_request};
use crate::common::{Assembler, Failure, NON_VISION_IMAGE_PLACEHOLDER, calculate_cost, env_flag, normalize_tool_call_id, resolve_max_tokens};
use crate::partial_json::parse_streaming_json;
use crate::unicode_escape::capture_unicode_escape_evidence;
use crate::retry::{RETRY_DELAY_CAP_MS, is_retryable_status, parse_http_date_ms, resolve_retry_budget};
use crate::transform::transform_messages;
use bytes::Bytes;
use gjc_core::{
    Api, AssistantContent, CacheRetention, AssistantMessage, AssistantMessageEvent as E, Cancel, Context, DeveloperMessage, Effort, Message, Model, StopReason,
    StreamOptions, TextContent, ThinkingContent, ToolCall, ToolChoice, ToolResultMessage, UserContent, UserContentBlock, UserMessage, now_ms,
};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::sync::LazyLock;
use std::time::Duration;

/// 요청 재시도의 기본 예산(`resolveRetryBudget(options.requestMaxRetries, 4)`).
const DEFAULT_REQUEST_MAX_RETRIES: u32 = 4;
const MIN_OUTPUT_TOKENS: u64 = 1024;

// ---------- 캐시 정책(`bedrock-claude-cache-policy.ts`) ----------

/// `parseBedrockClaudeGeneration`의 결과.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeGeneration {
    pub major: u32,
    pub minor: u32,
    pub kind: String,
}

static ARN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^arn:(?:aws|aws-us-gov|aws-cn|aws-iso|aws-iso-b|aws-eusc):bedrock:[a-z0-9-]+:(?:[0-9]{12})?:(?:foundation-model|inference-profile)/([^/]+)$").ok()
});

fn claude_patterns() -> &'static (Option<Regex>, Option<Regex>) {
    static P: LazyLock<(Option<Regex>, Option<Regex>)> = LazyLock::new(|| {
        let prefix = r"(?:(?:us|eu|au|jp|apac|global|in)\.)?anthropic\.claude-";
        let component = r"(?:0|[1-9][0-9]?)";
        let suffix = r"(?:-(?:[a-z][a-z0-9]*(?::[a-z0-9]+)?|[0-9]{8}))*";
        let family_first = Regex::new(&format!("^{prefix}([1-9][0-9]?)(?:-({component}))?-([a-z][a-z0-9]*){suffix}$")).ok();
        let kind_first = Regex::new(&format!("^{prefix}([a-z][a-z0-9]*)-([1-9][0-9]?)(?:[.-]({component}))?{suffix}$")).ok();
        (family_first, kind_first)
    });
    &P
}

fn extract_bedrock_model_id(id: &str) -> Option<String> {
    if id != id.to_lowercase() {
        return None;
    }
    if id.starts_with("arn:") {
        let caps = ARN_RE.as_ref()?.captures(id)?;
        return caps.get(1).map(|m| m.as_str().to_string());
    }
    if id.contains('/') { None } else { Some(id.to_string()) }
}

/// Bedrock Claude id(`anthropic.claude-3-5-haiku-…`, `…claude-opus-4-…`, 리전 접두 프로필, 추론 프로필 ARN)의 세대와 종류.
pub fn parse_bedrock_claude_generation(id: &str) -> Option<ClaudeGeneration> {
    let model_id = extract_bedrock_model_id(id)?;
    let (family_first, kind_first) = claude_patterns();
    if let Some(c) = family_first.as_ref().and_then(|re| re.captures(&model_id)) {
        return Some(ClaudeGeneration {
            major: c.get(1)?.as_str().parse().ok()?,
            minor: c.get(2).map_or(Some(0), |m| m.as_str().parse().ok())?,
            kind: c.get(3)?.as_str().to_string(),
        });
    }
    let c = kind_first.as_ref()?.captures(&model_id)?;
    Some(ClaudeGeneration {
        major: c.get(2)?.as_str().parse().ok()?,
        minor: c.get(3).map_or(Some(0), |m| m.as_str().parse().ok())?,
        kind: c.get(1)?.as_str().to_string(),
    })
}

/// Claude가 아니면 `None`, 깨졌거나 지원 안 하는 Claude id면 `Some(false)`, AWS가 문서화한 세대면 `Some(true)`.
pub fn supports_bedrock_claude_prompt_caching(id: &str) -> Option<bool> {
    if !id.to_lowercase().contains("anthropic.claude") {
        return None;
    }
    let Some(claude) = parse_bedrock_claude_generation(id) else { return Some(false) };
    if claude.major >= 4 {
        return Some(true);
    }
    if claude.major != 3 {
        return Some(false);
    }
    Some((claude.minor == 5 && claude.kind == "haiku") || (claude.minor == 7 && claude.kind == "sonnet"))
}

/// 원본 `supportsPromptCaching`: Claude는 세대로, 그 밖은 가격표에 캐시 단가가 있거나 `AWS_BEDROCK_FORCE_CACHE`일 때.
pub fn supports_prompt_caching(model: &Model) -> bool {
    if let Some(claude) = supports_bedrock_claude_prompt_caching(&model.id) {
        return claude;
    }
    if model.cost.cache_read != 0.0 || model.cost.cache_write != 0.0 {
        return true;
    }
    env_flag(&["AWS_BEDROCK_FORCE_CACHE"])
}

/// 원본 `resolveCacheRetention(options.cacheRetention)`(기본 `short`, `stream.ts`가 모델 값을 넘긴다).
fn cache_retention(model: &Model) -> CacheRetention {
    crate::common::resolve_cache_retention(model.cache_retention, CacheRetention::Short)
}

fn cache_point(retention: CacheRetention) -> Value {
    if retention == CacheRetention::Long { json!({"cachePoint": {"type": "default", "ttl": "1h"}}) } else { json!({"cachePoint": {"type": "default"}}) }
}

// ---------- 요청 변환 ----------

/// JS `String.prototype.trim`이 공백으로 보는 글자.
fn is_js_whitespace(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

fn blank(s: &str) -> bool {
    s.chars().all(is_js_whitespace)
}

fn supports_thinking_signature(model: &Model) -> bool {
    let id = model.id.to_lowercase();
    id.contains("anthropic.claude") || id.contains("anthropic/claude")
}

fn image_block(mime: &str, data: &str) -> Result<Value, String> {
    let format = match mime {
        "image/jpeg" | "image/jpg" => "jpeg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        other => return Err(format!("Unknown image type: {other}")),
    };
    Ok(json!({"source": {"bytes": data}, "format": format}))
}

fn build_system(context: &Context, model: &Model, retention: CacheRetention) -> Option<Value> {
    let prompts: Vec<&String> = context.system_prompt.iter().filter(|p| !p.is_empty()).collect();
    if prompts.is_empty() {
        return None;
    }
    let mut blocks: Vec<Value> = prompts.iter().map(|p| json!({"text": p})).collect();
    if retention != CacheRetention::None && supports_prompt_caching(model) {
        blocks.push(cache_point(retention));
    }
    Some(Value::Array(blocks))
}

fn tool_result_content(content: &[UserContentBlock], supports_images: bool) -> Result<Vec<Value>, String> {
    content
        .iter()
        .map(|c| match c {
            UserContentBlock::Text(t) => Ok(json!({"text": t.text})),
            UserContentBlock::Image(i) if !supports_images => {
                let _ = i;
                Ok(json!({"text": NON_VISION_IMAGE_PLACEHOLDER}))
            }
            UserContentBlock::Image(i) => Ok(json!({"image": image_block(&i.mime_type, &i.data)?})),
        })
        .collect()
}

fn tool_result_block(m: &ToolResultMessage, supports_images: bool) -> Result<Value, String> {
    Ok(json!({"toolResult": {
        "toolUseId": normalize_tool_call_id(&m.tool_call_id),
        "content": tool_result_content(&m.content, supports_images)?,
        "status": if m.is_error { "error" } else { "success" },
    }}))
}

fn convert_messages(context: &Context, model: &Model, retention: CacheRetention) -> Result<Vec<Value>, String> {
    let mut result: Vec<Value> = Vec::new();
    let supports_images = model.supports_images();
    let norm = |id: &str, _: &Model, _: &AssistantMessage| normalize_tool_call_id(id);
    let transformed = transform_messages(&context.messages, model, Some(&norm));

    let mut i = 0usize;
    while i < transformed.len() {
        let Some(m) = transformed.get(i) else { break };
        match m {
            Message::User(UserMessage { content, .. }) | Message::Developer(DeveloperMessage { content, .. }) => match content {
                UserContent::Text(s) => {
                    if !blank(s) {
                        result.push(json!({"role": "user", "content": [{"text": s}]}));
                    }
                }
                UserContent::Blocks(blocks) => {
                    let mut out: Vec<Value> = Vec::new();
                    for c in blocks {
                        match c {
                            UserContentBlock::Text(TextContent { text, .. }) => {
                                if !blank(text) {
                                    out.push(json!({"text": text}));
                                }
                            }
                            UserContentBlock::Image(img) => out.push(if supports_images {
                                json!({"image": image_block(&img.mime_type, &img.data)?})
                            } else {
                                json!({"text": NON_VISION_IMAGE_PLACEHOLDER})
                            }),
                        }
                    }
                    if !out.is_empty() {
                        result.push(json!({"role": "user", "content": out}));
                    }
                }
            },
            Message::Assistant(a) => {
                if !a.content.is_empty() {
                    let mut out: Vec<Value> = Vec::new();
                    for c in &a.content {
                        match c {
                            AssistantContent::Text(t) => {
                                if !blank(&t.text) {
                                    out.push(json!({"text": t.text}));
                                }
                            }
                            AssistantContent::ToolCall(tc) => out.push(json!({"toolUse": {
                                "toolUseId": normalize_tool_call_id(&tc.id),
                                "name": tc.name,
                                "input": tc.arguments,
                            }})),
                            AssistantContent::Thinking(t) => {
                                if blank(&t.thinking) {
                                    continue;
                                }
                                let signature = t.thinking_signature.as_deref().filter(|s| !s.is_empty());
                                if supports_thinking_signature(model) && let Some(sig) = signature {
                                    out.push(json!({"reasoningContent": {"reasoningText": {"text": t.thinking, "signature": sig}}}));
                                } else if !supports_thinking_signature(model) {
                                    out.push(json!({"reasoningContent": {"reasoningText": {"text": t.thinking}}}));
                                } else {
                                    out.push(json!({"text": format!("[Thinking]: {}", t.thinking)}));
                                }
                            }
                            AssistantContent::RedactedThinking { .. } => return Err("Unknown assistant content type".into()),
                        }
                    }
                    if !out.is_empty() {
                        result.push(json!({"role": "assistant", "content": out}));
                    }
                }
            }
            Message::ToolResult(first) => {
                // 이어지는 결과 메시지는 한 user 메시지로 모은다(Bedrock 요구).
                let mut blocks = vec![tool_result_block(first, supports_images)?];
                let mut j = i + 1;
                while let Some(Message::ToolResult(next)) = transformed.get(j) {
                    blocks.push(tool_result_block(next, supports_images)?);
                    j += 1;
                }
                i = j - 1;
                result.push(json!({"role": "user", "content": blocks}));
            }
        }
        i += 1;
    }

    // 마지막 user 메시지에 캐시 지점.
    if retention != CacheRetention::None
        && supports_prompt_caching(model)
        && let Some(last) = result.last_mut()
        && last.get("role").and_then(Value::as_str) == Some("user")
        && let Some(content) = last.get_mut("content").and_then(Value::as_array_mut)
    {
        content.push(cache_point(retention));
    }
    Ok(result)
}

// ---------- 도구 선택 ----------

/// `convertToolConfig`. `toolChoice`가 `none`이면 도구 설정을 통째로 뺀다.
fn convert_tool_config(context: &Context, choice: Option<ToolChoice>) -> Option<Value> {
    if context.tool_list().is_empty() || choice == Some(ToolChoice::None) {
        return None;
    }
    let tools: Vec<Value> = context
        .tool_list()
        .iter()
        .map(|t| json!({"toolSpec": {"name": t.name, "description": t.description, "inputSchema": {"json": crate::tool_wire::flat_wire_schema(&t.parameters)}}}))
        .collect();
    let mut cfg = Map::new();
    cfg.insert("tools".into(), Value::Array(tools));
    match choice {
        Some(ToolChoice::Auto) => {
            cfg.insert("toolChoice".into(), json!({"auto": {}}));
        }
        Some(ToolChoice::Required) => {
            cfg.insert("toolChoice".into(), json!({"any": {}}));
        }
        Some(ToolChoice::Named(name)) => {
            cfg.insert("toolChoice".into(), json!({"tool": {"name": name}}));
        }
        _ => {}
    }
    Some(Value::Object(cfg))
}

// ---------- 추론(thinking) 필드 ----------

static HAIKU_ADAPTIVE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)claude-haiku-([0-9]{1,2})(?:[^0-9]|$)").ok());

/// Haiku 5+는 `thinking` 필드를 빼면 적응형 생각이 켜진다. 끄려면 명시적으로 `disabled`를 보내야 한다.
fn requires_thinking_disable_when_off(model_id: &str) -> bool {
    HAIKU_ADAPTIVE.as_ref().and_then(|re| re.captures(model_id)).and_then(|c| c.get(1)).and_then(|m| m.as_str().parse::<u32>().ok()).is_some_and(|major| major >= 5)
}

/// `requireSupportedEffort`: 모델이 허용하는 단계에 있어야 한다(단계 목록이 없으면 통과).
fn require_supported_effort(model: &Model, effort: Effort) -> Result<Effort, String> {
    let levels = model.thinking.as_ref().map(|t| t.levels.as_slice()).unwrap_or(&[]);
    if !levels.is_empty() && !levels.iter().any(|l| l == effort.as_str()) {
        return Err(format!(
            "Thinking effort {} is not supported by {}/{}. Supported efforts: {}",
            effort.as_str(),
            model.provider,
            model.id,
            levels.join(", ")
        ));
    }
    Ok(effort)
}

/// `BEDROCK_CLAUDE_THINKING`(stream.ts): `maxTokens`를 늘릴 때 쓰는 예산표.
fn simple_stream_budget(effort: Effort) -> u64 {
    match effort {
        Effort::Minimal => 1024,
        Effort::Low => 2048,
        Effort::Medium => 8192,
        Effort::High | Effort::Xhigh => 16384,
        Effort::Max => 32768,
    }
}

/// `buildAdditionalModelRequestFields`의 기본 예산표.
fn request_field_budget(effort: Effort) -> u64 {
    match effort {
        Effort::Minimal => 1024,
        Effort::Low => 2048,
        Effort::Medium => 8192,
        Effort::High => 16384,
        Effort::Xhigh | Effort::Max => 32768,
    }
}

/// 요청에 실을 `maxTokens`와 단계별 예산 덮어쓰기. 원본 `mapOptionsForApi`의 bedrock 갈래(stream.ts:1265-1291).
fn max_tokens_and_budget(model: &Model, options: &StreamOptions) -> Result<(u64, Option<(Effort, u64)>), String> {
    let base = resolve_max_tokens(model, options);
    let mode = model.thinking.as_ref().and_then(|t| t.mode.as_deref());
    let Some(effort) = options.reasoning.filter(|_| model.reasoning) else { return Ok((base, None)) };
    if mode == Some("anthropic-adaptive") {
        return Ok((base, None));
    }
    let level = require_supported_effort(model, effort)?;
    let budget = simple_stream_budget(level);
    let mut max_tokens = base;
    if max_tokens <= budget {
        let desired = model.max_tokens.min(budget + MIN_OUTPUT_TOKENS);
        if desired > max_tokens {
            max_tokens = desired;
        }
    }
    let mut override_budget = None;
    if max_tokens <= budget {
        override_budget = Some((level, max_tokens.saturating_sub(MIN_OUTPUT_TOKENS)));
    }
    Ok((max_tokens, override_budget))
}

fn build_additional_model_request_fields(model: &Model, options: &StreamOptions, budget_override: Option<(Effort, u64)>) -> Result<Option<Value>, String> {
    let reasoning = options.reasoning;
    if requires_thinking_disable_when_off(&model.id) && (reasoning.is_none() || !model.reasoning) {
        return Ok(Some(json!({"thinking": {"type": "disabled"}})));
    }
    let Some(effort) = reasoning.filter(|_| model.reasoning) else { return Ok(None) };
    let mode = model.thinking.as_ref().and_then(|t| t.mode.as_deref());
    if mode == Some("anthropic-adaptive") {
        let level = require_supported_effort(model, effort)?;
        let mut adaptive = Map::new();
        adaptive.insert("type".into(), json!("adaptive"));
        if crate::anthropic::supports_adaptive_thinking_display(&model.id) {
            adaptive.insert("display".into(), json!(crate::anthropic::thinking_display(options)));
        }
        return Ok(Some(json!({"thinking": adaptive, "output_config": {"effort": crate::anthropic::adaptive_effort(level)}})));
    }
    let level = require_supported_effort(model, effort)?;
    let budget = match budget_override {
        Some((l, b)) if l == level => b,
        _ => request_field_budget(level),
    };
    Ok(Some(json!({"thinking": {"type": "enabled", "budget_tokens": budget, "display": crate::anthropic::thinking_display(options)}})))
}

/// 조립된 요청 본문과, 도구 선택을 강제했을 때 되돌릴 정보.
#[derive(Debug, Clone)]
pub struct BuiltRequest {
    pub body: Value,
    /// 강제 도구 선택(`any`/`tool`)을 보내는가.
    pub sent_forced_tool_choice: bool,
    /// Haiku 5+에서 강제 선택 때문에 `disabled`로 바꾼 추론 필드의 원래 값(재시도 때 되돌린다).
    pub unforced_fields: Option<Value>,
    /// 강제 선택으로 바꿔 보낸 추론 필드(본문이 아직 이 값일 때만 되돌린다).
    pub forced_fields: Option<Value>,
}

pub fn build_request_body(model: &Model, context: &Context, options: &StreamOptions) -> Result<BuiltRequest, String> {
    let retention = cache_retention(model);
    let resolved = resolve_tool_choice(model, options.tool_choice);
    let tool_config = convert_tool_config(context, resolved);
    let (max_tokens, budget_override) = max_tokens_and_budget(model, options)?;
    let mut fields = build_additional_model_request_fields(model, options, budget_override)?;
    let mut unforced: Option<Value> = None;
    let sent_forced = tool_config.as_ref().and_then(|c| c.get("toolChoice")).is_some_and(|c| c.get("any").is_some() || c.get("tool").is_some());

    // Bedrock은 thinking과 강제 도구 선택을 함께 받지 않는다.
    if sent_forced && let Some(current) = fields.clone() {
        if requires_thinking_disable_when_off(&model.id) {
            let effort = current.pointer("/output_config/effort").and_then(Value::as_str).map(str::to_string);
            unforced = Some(current);
            let mut forced = Map::new();
            forced.insert("thinking".into(), json!({"type": "disabled"}));
            if let Some(effort) = effort {
                let capped = if effort == "xhigh" || effort == "max" { "high".to_string() } else { effort };
                forced.insert("output_config".into(), json!({"effort": capped}));
            }
            fields = Some(Value::Object(forced));
        } else {
            fields = None;
        }
    }

    let mut inference = Map::new();
    inference.insert("maxTokens".into(), json!(max_tokens));
    // 원본 #7778: Fable 5+, Opus 4.7+, Haiku 5+는 샘플링 파라미터를 거절하므로 생략한다.
    if let Some(t) = options.temperature
        && !crate::model_family::has_sampling_restrictions(&model.id)
    {
        inference.insert("temperature".into(), json!(t));
    }
    let mut body = Map::new();
    body.insert("messages".into(), Value::Array(convert_messages(context, model, retention)?));
    if let Some(system) = build_system(context, model, retention) {
        body.insert("system".into(), system);
    }
    body.insert("inferenceConfig".into(), Value::Object(inference));
    if let Some(cfg) = tool_config {
        body.insert("toolConfig".into(), cfg);
    }
    if let Some(f) = &fields {
        body.insert("additionalModelRequestFields".into(), f.clone());
    }
    Ok(BuiltRequest { body: Value::Object(body), sent_forced_tool_choice: sent_forced, unforced_fields: unforced, forced_fields: if sent_forced { fields } else { None } })
}

/// `stripBedrockForcedToolChoiceForRetry`: 강제 도구 선택을 떼고, 바꿔 보냈던 추론 필드를 되돌린다.
pub fn strip_forced_tool_choice(built: &mut BuiltRequest) {
    if let Some(cfg) = built.body.get_mut("toolConfig").and_then(Value::as_object_mut) {
        cfg.remove("toolChoice");
    }
    if let (Some(forced), Some(restored)) = (&built.forced_fields, &built.unforced_fields)
        && built.body.get("additionalModelRequestFields") == Some(forced)
        && let Some(obj) = built.body.as_object_mut()
    {
        obj.insert("additionalModelRequestFields".into(), restored.clone());
    }
    built.sent_forced_tool_choice = false;
}

// ---------- 오류 ----------

static STATUS_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [r"(?i)\berror\s*[:=]\s*(\d{3})\b", r"(?i)error\s*\((\d{3})\)", r"(?i)status\s*[:=]?\s*(\d{3})", r"(?i)\bhttp\s*(\d{3})\b", r"(?i)\b(\d{3})\s*(?:status|error)\b"]
        .iter()
        .filter_map(|p| Regex::new(p).ok())
        .collect()
});

/// `extractHttpStatusFromError`의 문구 갈래: 문구 속 상태 코드.
pub fn extract_status_from_message(message: &str) -> Option<u16> {
    STATUS_PATTERNS.iter().find_map(|re| {
        let value: u16 = re.captures(message)?.get(1)?.as_str().parse().ok()?;
        (100..=599).contains(&value).then_some(value)
    })
}

/// `status` 속성을 가진 오류(`withHttpStatus`)면 `explicit`로 준다. 속성이 없으면 문구에서 뽑는다.
pub(crate) fn error_failure(message: String, explicit: Option<u16>) -> Failure {
    let status = explicit.filter(|s| (100..=599).contains(s)).or_else(|| extract_status_from_message(&message));
    // `transportFailureFacts`는 속성만 읽는다: 상태 속성이 있을 때만 사실이 생긴다.
    let transport = explicit.map(|s| json!({"kind": "transport", "status": s}));
    Failure { message, status, transport, ..Default::default() }
}

fn first_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn http_error_failure(status: u16, body: &str) -> Failure {
    error_failure(format!("Bedrock HTTP {status}: {}", first_chars(body, 1000)), Some(status))
}

/// 서명이나 thinking을 말하는 오류에 붙이는 진단(`[thinking-diag]`).
fn thinking_diagnostics(message: &str, context: &Context) -> String {
    if !(message.contains("signature") || message.contains("thinking")) {
        return String::new();
    }
    let mut rows: Vec<Value> = Vec::new();
    let assistants = context.messages.iter().filter_map(|m| if let Message::Assistant(a) = m { Some(a) } else { None });
    for (mi, a) in assistants.enumerate() {
        let thinking = a.content.iter().filter_map(|c| if let AssistantContent::Thinking(t) = c { Some(t) } else { None });
        for (bi, t) in thinking.enumerate() {
            let sig_len = t.thinking_signature.as_deref().map_or(-1, |s| s.encode_utf16().count() as i64);
            rows.push(json!({
                "msg": mi,
                "block": bi,
                "stop": serde_json::to_value(a.stop_reason).unwrap_or(Value::Null),
                "sigLen": sig_len,
                "thinkLen": t.thinking.encode_utf16().count(),
            }));
        }
    }
    if rows.is_empty() { String::new() } else { format!("\n[thinking-diag] {}", Value::Array(rows)) }
}

// ---------- 응답 해석 ----------

#[derive(Debug)]
enum SlotKind {
    Text,
    Thinking,
    Tool { partial: String },
}

#[derive(Debug)]
struct Slot {
    index: i64,
    content_idx: usize,
    kind: SlotKind,
}

fn map_stop_reason(reason: Option<&str>) -> StopReason {
    match reason {
        Some("end_turn" | "stop_sequence") => StopReason::Stop,
        Some("max_tokens" | "model_context_window_exceeded") => StopReason::Length,
        Some("tool_use") => StopReason::ToolUse,
        _ => StopReason::Error,
    }
}

/// 이벤트 스트림 메시지 → `AssistantMessageEvent` 상태 머신. 순수(네트워크 없음).
pub struct Decoder {
    asm: Assembler,
    model: Model,
    slots: Vec<Slot>,
    started: bool,
    first_token: bool,
}

fn payload_json(payload: &[u8]) -> Option<Value> {
    if payload.is_empty() {
        return Some(json!({}));
    }
    serde_json::from_slice(payload).ok()
}

/// JS 참·거짓: 페이로드가 `null`·`0`·`""`·`false`면 건너뛴다.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

impl Decoder {
    pub fn new(model: &Model) -> Self {
        Self { asm: Assembler::new(model), model: model.clone(), slots: Vec::new(), started: false, first_token: false }
    }

    /// 첫 콘텐츠 이벤트를 받았는가(`firstTokenTime`). 강제 도구 선택 재시도는 그 전에만 한다.
    pub fn has_first_token(&self) -> bool {
        self.first_token
    }

    pub fn partial(&self) -> &AssistantMessage {
        &self.asm.msg
    }

    fn ensure_start(&mut self, out: &mut Vec<E>) {
        self.started = true;
        self.asm.ensure_start(out);
    }

    fn mark_first_token(&mut self) {
        self.first_token = true;
        self.asm.mark_first_token();
    }

    fn slot_pos(&self, index: i64) -> Option<usize> {
        self.slots.iter().position(|s| s.index == index)
    }

    /// 메시지 하나를 처리한다. 오류는 종결 사유로 돌려주고, 종결 처리는 호출자가 한다.
    pub fn on_message(&mut self, msg: &EventStreamMessage) -> Result<Vec<E>, Failure> {
        let mut out = Vec::new();
        let message_type = msg.header(":message-type");
        let event_type = msg.header(":event-type");
        if message_type == Some("exception") {
            let exception_type = msg.header(":exception-type").filter(|s| !s.is_empty()).unwrap_or("Exception");
            let payload = payload_json(&msg.payload);
            let from_payload = payload.as_ref().and_then(|p| p.get("message")).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
            let error_message = from_payload.unwrap_or_else(|| String::from_utf8_lossy(&msg.payload).into_owned());
            let status = (exception_type == "validationException").then_some(400u16);
            return Err(error_failure(format!("{exception_type}: {error_message}"), status));
        }
        if message_type == Some("error") {
            let code = msg.header(":error-code").filter(|s| !s.is_empty()).unwrap_or("UnknownError");
            let error_message = msg.header(":error-message").filter(|s| !s.is_empty()).map_or_else(|| String::from_utf8_lossy(&msg.payload).into_owned(), str::to_string);
            return Err(error_failure(format!("{code}: {error_message}"), None));
        }
        if message_type != Some("event") {
            return Ok(out);
        }
        let Some(payload) = payload_json(&msg.payload).filter(truthy) else { return Ok(out) };
        match event_type {
            Some("messageStart") => {
                if payload.get("role").and_then(Value::as_str) != Some("assistant") {
                    return Err(error_failure("Unexpected assistant message start but got user message start instead".into(), None));
                }
                self.ensure_start(&mut out);
            }
            Some("contentBlockStart") => {
                if !self.first_token {
                    self.mark_first_token();
                }
                self.block_start(&payload, &mut out);
            }
            Some("contentBlockDelta") => {
                if !self.first_token {
                    self.mark_first_token();
                }
                self.block_delta(&payload, &mut out);
            }
            Some("contentBlockStop") => self.block_stop(&payload, &mut out),
            Some("messageStop") => {
                self.asm.msg.stop_reason = map_stop_reason(payload.get("stopReason").and_then(Value::as_str));
            }
            Some("metadata") => self.metadata(&payload),
            _ => {}
        }
        Ok(out)
    }

    fn block_start(&mut self, ev: &Value, out: &mut Vec<E>) {
        let Some(tool_use) = ev.pointer("/start/toolUse").filter(|v| truthy(v)) else { return };
        let index = ev.get("contentBlockIndex").and_then(Value::as_i64).unwrap_or(-1);
        let id = tool_use.get("toolUseId").and_then(Value::as_str).unwrap_or("");
        let name = tool_use.get("name").and_then(Value::as_str).unwrap_or("");
        self.ensure_start(out);
        let tc = ToolCall { id: normalize_tool_call_id(id), name: name.to_string(), arguments: json!({}), ..Default::default() };
        self.asm.msg.content.push(AssistantContent::ToolCall(tc));
        let content_idx = self.asm.msg.content.len() - 1;
        self.slots.push(Slot { index, content_idx, kind: SlotKind::Tool { partial: String::new() } });
        out.push(E::ToolCallStart { content_index: content_idx, partial: self.asm.msg.snapshot() });
    }

    fn block_delta(&mut self, ev: &Value, out: &mut Vec<E>) {
        let index = ev.get("contentBlockIndex").and_then(Value::as_i64).unwrap_or(-1);
        let delta = ev.get("delta").filter(|v| truthy(v));
        let pos = self.slot_pos(index);
        let text = delta.and_then(|d| d.get("text")).filter(|v| !v.is_null());
        if let Some(text) = text {
            // 원본은 `delta.text`가 글이 아니면 `+=`로 문자열화한다. 글이 아닌 값은 보내지 않는다고 보고 글만 다룬다.
            let text = text.as_str().unwrap_or("").to_string();
            self.ensure_start(out);
            let content_idx = match pos {
                Some(p) => self.slots.get(p).map(|s| (s.content_idx, matches!(s.kind, SlotKind::Text))),
                None => {
                    self.asm.msg.content.push(AssistantContent::Text(TextContent { text: String::new(), text_signature: None }));
                    let idx = self.asm.msg.content.len() - 1;
                    self.slots.push(Slot { index, content_idx: idx, kind: SlotKind::Text });
                    out.push(E::TextStart { content_index: idx, partial: self.asm.msg.snapshot() });
                    Some((idx, true))
                }
            };
            if let Some((idx, true)) = content_idx {
                if let Some(AssistantContent::Text(t)) = self.asm.msg.content.get_mut(idx) {
                    t.text.push_str(&text);
                }
                out.push(E::TextDelta { content_index: idx, delta: text, partial: self.asm.msg.snapshot() });
            }
        } else if let Some(tool_use) = delta.and_then(|d| d.get("toolUse")).filter(|v| truthy(v))
            && let Some(p) = pos
            && let Some(Slot { content_idx, kind: SlotKind::Tool { partial }, .. }) = self.slots.get_mut(p)
        {
            let piece = tool_use.get("input").and_then(Value::as_str).unwrap_or("").to_string();
            partial.push_str(&piece);
            let parsed = parse_streaming_json(partial);
            let idx = *content_idx;
            if let Some(AssistantContent::ToolCall(tc)) = self.asm.msg.content.get_mut(idx) {
                tc.arguments = parsed;
            }
            self.ensure_start(out);
            out.push(E::ToolCallDelta { content_index: idx, delta: piece, partial: self.asm.msg.snapshot() });
        } else if let Some(reasoning) = delta.and_then(|d| d.get("reasoningContent")).filter(|v| truthy(v)) {
            self.ensure_start(out);
            let (idx, is_thinking) = match pos.and_then(|p| self.slots.get(p)) {
                Some(s) => (s.content_idx, matches!(s.kind, SlotKind::Thinking)),
                None => {
                    self.asm.msg.content.push(AssistantContent::Thinking(ThinkingContent { thinking: String::new(), thinking_signature: Some(String::new()), ..Default::default() }));
                    let idx = self.asm.msg.content.len() - 1;
                    self.slots.push(Slot { index, content_idx: idx, kind: SlotKind::Thinking });
                    out.push(E::ThinkingStart { content_index: idx, partial: self.asm.msg.snapshot() });
                    (idx, true)
                }
            };
            if !is_thinking {
                return;
            }
            if let Some(text) = reasoning.get("text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                if let Some(AssistantContent::Thinking(t)) = self.asm.msg.content.get_mut(idx) {
                    t.thinking.push_str(text);
                }
                out.push(E::ThinkingDelta { content_index: idx, delta: text.to_string(), partial: self.asm.msg.snapshot() });
            }
            if let Some(sig) = reasoning.get("signature").and_then(Value::as_str).filter(|s| !s.is_empty())
                && let Some(AssistantContent::Thinking(t)) = self.asm.msg.content.get_mut(idx)
            {
                t.thinking_signature.get_or_insert_with(String::new).push_str(sig);
            }
        }
    }

    fn block_stop(&mut self, ev: &Value, out: &mut Vec<E>) {
        let index = ev.get("contentBlockIndex").and_then(Value::as_i64).unwrap_or(-1);
        let Some(pos) = self.slot_pos(index) else { return };
        let slot = self.slots.remove(pos);
        let idx = slot.content_idx;
        match slot.kind {
            SlotKind::Text => {
                if let Some(AssistantContent::Text(t)) = self.asm.msg.content.get(idx) {
                    let content = t.text.clone();
                    out.push(E::TextEnd { content_index: idx, content, partial: self.asm.msg.snapshot() });
                }
            }
            SlotKind::Thinking => {
                if let Some(AssistantContent::Thinking(t)) = self.asm.msg.content.get(idx) {
                    let content = t.thinking.clone();
                    out.push(E::ThinkingEnd { content_index: idx, content, partial: self.asm.msg.snapshot() });
                }
            }
            SlotKind::Tool { partial } => {
                let mut finished = None;
                if let Some(AssistantContent::ToolCall(tc)) = self.asm.msg.content.get_mut(idx) {
                    tc.arguments = parse_streaming_json(&partial);
                    capture_unicode_escape_evidence(tc, &partial);
                    finished = Some(tc.clone());
                }
                if let Some(tool_call) = finished {
                    out.push(E::ToolCallEnd { content_index: idx, tool_call, partial: self.asm.msg.snapshot() });
                }
            }
        }
    }

    fn metadata(&mut self, ev: &Value) {
        let Some(usage) = ev.get("usage").filter(|v| truthy(v)) else { return };
        let get = |k: &str| usage.get(k).and_then(Value::as_f64).filter(|v| *v != 0.0).map_or(0, |v| v as u64);
        let u = &mut self.asm.msg.usage;
        u.input = get("inputTokens");
        u.output = get("outputTokens");
        u.cache_read = get("cacheReadInputTokens");
        u.cache_write = get("cacheWriteInputTokens");
        let total = get("totalTokens");
        u.total_tokens = if total != 0 { total } else { u.input + u.output };
        // 원본 `handleMetadata`: Converse는 캐시 쓰기 합계만 준다. 1시간 쓰기 단가가 따로 있는 모델(Haiku 5.5)은
        // 긴 보존 요청의 캐시 지점이 모두 `ttl: "1h"`라 쓰기 전부를 1시간 쓰기로 본다.
        if cache_retention(&self.model) == CacheRetention::Long && u.cache_write > 0 && crate::model_pricing::anthropic_cache_write_one_hour_rate(&self.model, 0.0).is_some() {
            u.cttl = Some(gjc_core::CacheTtl { ephemeral_5m: None, ephemeral_1h: Some(u.cache_write) });
        }
        calculate_cost(&self.model, &mut self.asm.msg.usage);
    }

    /// 스트림이 정상으로 끝났을 때. 정지 사유가 오류로 남아 있으면 원본처럼 오류로 닫는다.
    pub fn finish(&mut self) -> Vec<E> {
        if self.asm.msg.stop_reason == StopReason::Error {
            return self.fail(Failure::error("An unknown error occurred"));
        }
        let mut out = Vec::new();
        self.started = true;
        self.asm.done(&mut out);
        out
    }

    /// 디코더 밖의 사유(HTTP 오류, 취소, 해석 오류)로 끝낸다. `messageStart`를 받지 못했으면 `Start` 없이 오류 이벤트만 낸다.
    pub fn fail(&mut self, f: Failure) -> Vec<E> {
        let mut out = Vec::new();
        self.asm.fail(&mut out, f);
        if !self.started {
            out.retain(|e| !matches!(e, E::Start { .. }));
        }
        out
    }

    /// 오류 메시지에 진단과 400 요청 덤프를 붙여 종결한다.
    pub fn fail_with_context(&mut self, mut f: Failure, context: &Context, request: Option<&crate::http_error::FailedRequest<'_>>) -> Vec<E> {
        f.message = format!("{}{}", f.message, thinking_diagnostics(&f.message, context));
        if let Some(request) = request {
            f.message = crate::http_error::append_raw_dump_for_400(request, f.status, f.message, now_ms());
        }
        self.fail(f)
    }
}

// ---------- 전송 ----------

enum Auth {
    Bearer(String),
    SigV4(AwsCredentials),
}

fn request_headers(auth: &Auth, host: &str, path: &str, region: &str, body: &[u8]) -> Vec<(String, String)> {
    let base = vec![("content-type".to_string(), "application/json".to_string()), ("accept".to_string(), "application/vnd.amazon.eventstream".to_string())];
    match auth {
        Auth::Bearer(token) => {
            let mut h = base;
            h.push(("authorization".into(), format!("Bearer {token}")));
            h
        }
        Auth::SigV4(credentials) => {
            let signed = sign_request(&SignParams { method: "POST", host, path, query: None, headers: &base, body, region, service: "bedrock", credentials, unix_secs: None });
            let mut h = base;
            // `host`는 HTTP 클라이언트가 주소에서 정한다(서명에는 이미 들어갔다).
            h.extend(signed.into_iter().filter(|(k, _)| k != "host"));
            h
        }
    }
}

/// Go duration 문자열(예: `"30m"`, `"1h30m"`, `"2h5m54s"`, `"835.150299ms"`)을 정수 밀리초(내림)로 해석한다.
/// 원본 `packages/utils/src/fetch-retry.ts`의 `parseGoDuration`.
pub(crate) fn parse_go_duration_ms(duration_str: &str) -> Option<f64> {
    if duration_str.is_empty() {
        return None;
    }
    static FULL: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)^(?:\d+(?:\.\d+)?(?:ms|[hms]))+$").ok());
    static PART: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)(\d+(?:\.\d+)?)(ms|[hms])").ok());
    if !FULL.as_ref().is_some_and(|re| re.is_match(duration_str)) {
        return None;
    }
    let mut total_ms = 0.0_f64;
    for cap in PART.as_ref()?.captures_iter(duration_str) {
        let value = cap.get(1)?.as_str().parse::<f64>().ok()?;
        if !value.is_finite() {
            continue;
        }
        match cap.get(2)?.as_str().to_ascii_lowercase().as_str() {
            "h" => total_ms += value * 3_600_000.0,
            "m" => total_ms += value * 60_000.0,
            "s" => total_ms += value * 1_000.0,
            "ms" => total_ms += value,
            _ => return None,
        }
    }
    (total_ms > 0.0).then(|| total_ms.floor())
}

/// `extractRetryHint`(원본 `utils/fetch-retry.ts`). 반환: ms.
pub fn extract_retry_hint(headers: Option<&reqwest::header::HeaderMap>, body: Option<&str>) -> Option<f64> {
    if let Some(headers) = headers {
        let get = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).filter(|v| !v.is_empty());
        if let Some(retry_after) = get("retry-after") {
            if let Ok(seconds) = retry_after.trim().parse::<f64>()
                && seconds.is_finite()
            {
                return Some((seconds * 1000.0).max(0.0));
            }
            if let Some(date) = parse_http_date_ms(retry_after) {
                return Some((date as f64 - now_ms() as f64).max(0.0));
            }
        }
        if let Some(reset) = get("x-ratelimit-reset") {
            let digits: String = reset.trim_start().chars().take_while(char::is_ascii_digit).collect();
            if let Ok(secs) = digits.parse::<f64>() {
                let delta = secs * 1000.0 - now_ms() as f64;
                if delta > 0.0 {
                    return Some(delta);
                }
            }
        }
        if let Some(after) = get("x-ratelimit-reset-after")
            && let Ok(seconds) = after.trim().parse::<f64>()
            && seconds.is_finite()
            && seconds > 0.0
        {
            return Some(seconds * 1000.0);
        }
    }
    let body = body?;
    // 원본 #7924: Google RPC `"quotaResetDelay": "<GoDuration>"`을 문구보다 우선한다.
    static GOOGLE_RPC: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r#"(?i)"quotaResetDelay"\s*:\s*"([^"]+)""#).ok());
    // 원본 #8242: `"reset after 1h2m3s"`, `"Resets in 2h5m54s"`, `"reset in 500ms"` (뒤에 영숫자가 이어지는 단위 제외).
    static QUOTA: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)\bresets?\s+(?:after|in)\s+([0-9a-z]+(?:\.[0-9a-z]+)*)").ok());
    static OTHERS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        [r"(?i)Please retry in ([0-9.]+)(ms|s)", r#"(?i)"retryDelay":\s*"([0-9.]+)(ms|s)""#, r"(?i)try again in\s+(\d+(?:\.\d+)?)\s*(ms|s)(?:ec)?"]
            .iter()
            .filter_map(|p| Regex::new(p).ok())
            .collect()
    });
    if let Some(c) = GOOGLE_RPC.as_ref().and_then(|re| re.captures(body))
        && let Some(raw) = c.get(1)
        && let Some(ms) = parse_go_duration_ms(raw.as_str())
    {
        return Some(ms);
    }
    if let Some(c) = QUOTA.as_ref().and_then(|re| re.captures(body))
        && let Some(raw) = c.get(1)
        && let Some(ms) = parse_go_duration_ms(raw.as_str())
    {
        return Some(ms);
    }
    for re in OTHERS.iter() {
        if let Some(c) = re.captures(body)
            && let Some(value) = c.get(1).and_then(|m| m.as_str().parse::<f64>().ok()).filter(|v| v.is_finite() && *v > 0.0)
        {
            return Some(if c.get(2).is_some_and(|u| u.as_str().eq_ignore_ascii_case("ms")) { value } else { value * 1000.0 });
        }
    }
    None
}

/// 요청 결과: 성공 응답, 또는 (재시도를 마친) 실패 응답의 상태와 본문.
pub(crate) enum Fetched {
    Ok(reqwest::Response),
    Http { status: u16, body: String },
}

pub(crate) enum FetchError {
    Aborted,
    Network(String),
}

pub fn network_message(e: &reqwest::Error) -> String {
    // Bun의 `fetch`는 연결 실패를 이 문구로 보고한다.
    if e.is_connect() {
        "Unable to connect. Is the computer able to access the url?".to_string()
    } else if e.is_timeout() {
        "The operation timed out.".to_string()
    } else {
        e.to_string()
    }
}

/// `fetchWithRetry`(원본 `utils/fetch-retry.ts`): 재시도할 상태(5xx·408·429)와 네트워크 오류를 `max_attempts`번까지 시도한다.
/// 서버 힌트(Retry-After 등)가 상한(60초)을 넘으면 그 응답을 그대로 돌려준다. 지연 기본값은 `500ms * 2^시도`.
pub(crate) async fn fetch_with_retry(client: &reqwest::Client, url: &str, headers: &[(String, String)], body: &Bytes, max_attempts: u32, delays: Option<&[u64]>, cancel: &Cancel) -> Result<Fetched, FetchError> {
    let max_delay = RETRY_DELAY_CAP_MS as f64;
    let mut attempt = 0u32;
    loop {
        if cancel.is_cancelled() {
            return Err(FetchError::Aborted);
        }
        let mut rb = client.post(url);
        for (k, v) in headers {
            rb = rb.header(k.as_str(), v.as_str());
        }
        let sent = tokio::select! {
            _ = cancel.cancelled() => return Err(FetchError::Aborted),
            r = rb.body(body.clone()).send() => r,
        };
        let default_delay = match delays {
            Some(d) => d.get((attempt as usize).min(d.len().saturating_sub(1))).copied().unwrap_or(0) as f64,
            None => (500u64 << attempt.min(20)) as f64,
        };
        let response = match sent {
            Ok(r) => r,
            Err(e) => {
                if attempt + 1 >= max_attempts {
                    return Err(FetchError::Network(network_message(&e)));
                }
                sleep_or_abort(default_delay.min(max_delay), cancel).await?;
                attempt += 1;
                continue;
            }
        };
        let status = response.status().as_u16();
        if response.status().is_success() {
            return Ok(Fetched::Ok(response));
        }
        let headers_copy = response.headers().clone();
        let text = tokio::select! {
            _ = cancel.cancelled() => return Err(FetchError::Aborted),
            t = response.text() => t.unwrap_or_default(),
        };
        if !is_retryable_status(status) || attempt + 1 >= max_attempts {
            return Ok(Fetched::Http { status, body: text });
        }
        let hint = extract_retry_hint(Some(&headers_copy), None).or_else(|| extract_retry_hint(None, Some(&text)));
        if hint.is_some_and(|h| h > max_delay) {
            return Ok(Fetched::Http { status, body: text });
        }
        sleep_or_abort(hint.unwrap_or(default_delay).clamp(0.0, max_delay), cancel).await?;
        attempt += 1;
    }
}

async fn sleep_or_abort(ms: f64, cancel: &Cancel) -> Result<(), FetchError> {
    tokio::select! {
        _ = cancel.cancelled() => Err(FetchError::Aborted),
        _ = tokio::time::sleep(Duration::from_millis(ms as u64)) => Ok(()),
    }
}

pub(crate) fn network_failure(e: FetchError) -> Failure {
    match e {
        FetchError::Aborted => Failure::aborted(),
        FetchError::Network(m) => Failure::error(m),
    }
}

/// 모델에 스트리밍 요청을 보내고 이벤트 스트림을 돌려준다. 실패는 모두 `Error` 종결 이벤트로 표현된다.
pub fn stream(client: &reqwest::Client, model: &Model, context: &Context, options: &StreamOptions, cancel: Cancel) -> crate::EventStream {
    let client = client.clone();
    let model = model.clone();
    let context = context.clone();
    let options = options.clone();
    Box::pin(async_stream::stream! {
        debug_assert!(model.api == Api::BedrockConverseStream);
        let mut dec = Decoder::new(&model);
        if cancel.is_cancelled() {
            for ev in dec.fail(Failure::aborted()) {
                yield ev;
            }
            return;
        }
        let region = options_region();

        // 준비 단계의 오류는 모두 오류 이벤트 하나로 끝난다(원본의 `try` 블록과 같다).
        if let Err(message) = assert_region_label(&region) {
            for ev in dec.fail_with_context(error_failure(message, None), &context, None) {
                yield ev;
            }
            return;
        }
        let mut built = match build_request_body(&model, &context, &options) {
            Ok(b) => b,
            Err(message) => {
                for ev in dec.fail_with_context(error_failure(message, None), &context, None) {
                    yield ev;
                }
                return;
            }
        };
        let host = format!("bedrock-runtime.{region}.amazonaws.com");
        let path = format!("/model/{}/converse-stream", encode_uri_component(&model.id));
        let url = format!("https://{host}{path}");

        let bearer = credential_env("AWS_BEARER_TOKEN_BEDROCK");
        let auth = match bearer {
            Some(token) if !is_valid_bearer_token(&token) => {
                for ev in dec.fail_with_context(error_failure("AWS_BEARER_TOKEN_BEDROCK contains unsafe control characters.".into(), None), &context, None) {
                    yield ev;
                }
                return;
            }
            Some(token) => Auth::Bearer(token),
            None if env_flag(&["AWS_BEDROCK_SKIP_AUTH"]) => {
                Auth::SigV4(AwsCredentials { access_key_id: "dummy-access-key".into(), secret_access_key: "dummy-secret-key".into(), session_token: None })
            }
            None => match resolve_credentials(&client, None, Some(&region), &cancel).await {
                Ok(c) => Auth::SigV4(c),
                Err(message) => {
                    let f = if cancel.is_cancelled() { Failure::aborted() } else { error_failure(message, None) };
                    for ev in dec.fail_with_context(f, &context, None) {
                        yield ev;
                    }
                    return;
                }
            },
        };

        let max_attempts = resolve_retry_budget(options.request_max_retries, DEFAULT_REQUEST_MAX_RETRIES) + 1;
        let mut fallback_ran = false;
        let mut body_bytes = Bytes::from(serde_json::to_vec(&built.body).unwrap_or_default());
        let mut headers = request_headers(&auth, &host, &path, &region, &body_bytes);
        let mut fetched = fetch_with_retry(&client, &url, &headers, &body_bytes, max_attempts, None, &cancel).await;

        // 400 응답 덤프에 쓰는 요청 정보. 본문은 재시도로 바뀔 수 있어 그때그때 만든다.
        macro_rules! failed_request {
            ($body:expr) => {
                crate::http_error::FailedRequest {
                    api: Api::BedrockConverseStream,
                    provider: &model.provider,
                    model: &model.id,
                    url: url.as_str(),
                    headers: &[],
                    body: $body,
                    dump_dir: options.http_400_dump_dir.as_deref(),
                }
            };
        }

        // 강제 도구 선택이 거절되면 한 번만 선택 없이 다시 보낸다.
        if let (Ok(Fetched::Http { status, body }), true) = (&fetched, built.sent_forced_tool_choice) {
            let failure = http_error_failure(*status, body);
            if !fallback_ran && !options.fallback_managed && is_forced_tool_choice_unsupported(&failure.message, failure.status) {
                fallback_ran = true;
                crate::tool_choice::mark_auto(&model);
                strip_forced_tool_choice(&mut built);
                body_bytes = Bytes::from(serde_json::to_vec(&built.body).unwrap_or_default());
                headers = request_headers(&auth, &host, &path, &region, &body_bytes);
                fetched = fetch_with_retry(&client, &url, &headers, &body_bytes, 1, None, &cancel).await;
            } else {
                let request = failed_request!(&built.body);
                for ev in dec.fail_with_context(failure, &context, Some(&request)) {
                    yield ev;
                }
                return;
            }
        }
        let mut response = match fetched {
            Ok(Fetched::Ok(r)) => r,
            Ok(Fetched::Http { status, body }) => {
                let request = failed_request!(&built.body);
                for ev in dec.fail_with_context(http_error_failure(status, &body), &context, Some(&request)) {
                    yield ev;
                }
                return;
            }
            Err(e) => {
                for ev in dec.fail_with_context(network_failure(e), &context, None) {
                    yield ev;
                }
                return;
            }
        };

        // 본문 소비. 재시도(`continue 'stream_loop`)는 강제 도구 선택 거절 예외에만 쓴다.
        'stream_loop: loop {
            let mut decoder = EventStreamDecoder::new();
            loop {
                let chunk = tokio::select! {
                    _ = cancel.cancelled() => None,
                    c = response.chunk() => Some(c),
                };
                let (messages, decode_error, ended) = match chunk {
                    None => {
                        for ev in dec.fail_with_context(Failure::aborted(), &context, None) {
                            yield ev;
                        }
                        return;
                    }
                    Some(Err(e)) => {
                        for ev in dec.fail_with_context(error_failure(e.to_string(), None), &context, None) {
                            yield ev;
                        }
                        return;
                    }
                    Some(Ok(Some(bytes))) => {
                        let (m, e) = decoder.push(&bytes);
                        (m, e, false)
                    }
                    Some(Ok(None)) => (Vec::new(), decoder.finish().err(), true),
                };
                for message in &messages {
                    match dec.on_message(message) {
                        Ok(evs) => {
                            for ev in evs {
                                yield ev;
                            }
                        }
                        Err(failure) => {
                            let retry_forced = !dec.has_first_token()
                                && built.sent_forced_tool_choice
                                && !fallback_ran
                                && !options.fallback_managed
                                && is_forced_tool_choice_unsupported(&failure.message, failure.status);
                            if retry_forced {
                                fallback_ran = true;
                                crate::tool_choice::mark_auto(&model);
                                strip_forced_tool_choice(&mut built);
                                body_bytes = Bytes::from(serde_json::to_vec(&built.body).unwrap_or_default());
                                headers = request_headers(&auth, &host, &path, &region, &body_bytes);
                                match fetch_with_retry(&client, &url, &headers, &body_bytes, 1, None, &cancel).await {
                                    Ok(Fetched::Ok(r)) => {
                                        response = r;
                                        continue 'stream_loop;
                                    }
                                    Ok(Fetched::Http { status, body }) => {
                                        let request = failed_request!(&built.body);
                                        for ev in dec.fail_with_context(http_error_failure(status, &body), &context, Some(&request)) {
                                            yield ev;
                                        }
                                        return;
                                    }
                                    Err(e) => {
                                        for ev in dec.fail_with_context(network_failure(e), &context, None) {
                                            yield ev;
                                        }
                                        return;
                                    }
                                }
                            }
                            let request = failed_request!(&built.body);
                            for ev in dec.fail_with_context(failure, &context, Some(&request)) {
                                yield ev;
                            }
                            return;
                        }
                    }
                }
                if let Some(message) = decode_error {
                    let request = failed_request!(&built.body);
                    for ev in dec.fail_with_context(error_failure(message, None), &context, Some(&request)) {
                        yield ev;
                    }
                    return;
                }
                if ended {
                    for ev in dec.finish() {
                        yield ev;
                    }
                    return;
                }
            }
        }
    })
}

/// 리전: `AWS_REGION` → `AWS_DEFAULT_REGION` → `us-east-1`(원본은 옵션 `region`이 가장 앞이나 [`StreamOptions`]에 없다).
fn options_region() -> String {
    // 원본 `amazon-bedrock.ts:210`: 지역은 자격증명이 아니라 병합 환경(`$env`)에서 읽는다.
    ["AWS_REGION", "AWS_DEFAULT_REGION"].iter().find_map(|n| std::env::var(n).ok().filter(|v| !v.is_empty())).unwrap_or_else(|| "us-east-1".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aws_eventstream::{decode_message, encode_frame};
    use crate::testutil::{check_invariants, model};
    use gjc_core::{ToolSpec, UserContentBlock};

    fn m(id: &str) -> Model {
        let mut x = model(Api::BedrockConverseStream, "amazon-bedrock", id);
        x.cost = gjc_core::ModelCost { input: 3.0, output: 15.0, cache_read: 0.0, cache_write: 0.0 };
        x
    }

    fn ctx(messages: Vec<Message>) -> Context {
        Context { system_prompt: vec!["sys".into()], messages, tools: None }
    }

    #[test]
    fn 캐시_정책은_세대와_종류로_정한다() {
        let s = supports_bedrock_claude_prompt_caching;
        assert_eq!(s("anthropic.claude-3-5-haiku-20241022-v1:0"), Some(true));
        assert_eq!(s("anthropic.claude-3-7-sonnet-20250219-v1:0"), Some(true));
        assert_eq!(s("anthropic.claude-3-5-sonnet-20241022-v2:0"), Some(false));
        assert_eq!(s("anthropic.claude-3-haiku-20240307-v1:0"), Some(false));
        assert_eq!(s("anthropic.claude-opus-4-20250514-v1:0"), Some(true));
        assert_eq!(s("us.anthropic.claude-haiku-4-5-20251001-v1:0"), Some(true));
        assert_eq!(s("global.anthropic.claude-sonnet-4-5-20250929-v1:0"), Some(true));
        assert_eq!(s("arn:aws:bedrock:us-east-1:123456789012:inference-profile/us.anthropic.claude-sonnet-4-20250514-v1:0"), Some(true));
        // 이름이 안 들어 있는 애플리케이션 프로필 ARN은 Claude로 알 수 없다.
        assert_eq!(s("arn:aws:bedrock:us-east-1:123456789012:application-inference-profile/abc"), None);
        assert_eq!(s("amazon.nova-pro-v1:0"), None);
        // 대문자·깨진 Claude id는 거짓.
        assert_eq!(s("Anthropic.Claude-3-5-haiku-20241022-v1:0"), Some(false));
        assert_eq!(s("anthropic.claude-instant-v1"), Some(false));
        assert_eq!(parse_bedrock_claude_generation("anthropic.claude-opus-4-1-20250805-v1:0"), Some(ClaudeGeneration { major: 4, minor: 1, kind: "opus".into() }));
        assert_eq!(parse_bedrock_claude_generation("anthropic.claude-3-5-haiku-20241022-v1:0"), Some(ClaudeGeneration { major: 3, minor: 5, kind: "haiku".into() }));
    }

    #[test]
    fn 요청_본문은_시스템_사용자_추론_순서와_캐시_지점을_갖는다() {
        let model = m("anthropic.claude-opus-4-20250514-v1:0");
        let c = ctx(vec![Message::user_text("hi")]);
        let b = build_request_body(&model, &c, &StreamOptions::default()).unwrap().body;
        assert_eq!(
            b,
            json!({
                "messages": [{"role": "user", "content": [{"text": "hi"}, {"cachePoint": {"type": "default"}}]}],
                "system": [{"text": "sys"}, {"cachePoint": {"type": "default"}}],
                "inferenceConfig": {"maxTokens": 32000}
            })
        );
        let keys: Vec<&String> = b.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["messages", "system", "inferenceConfig"]);
        // 캐시를 못 쓰는 모델에는 지점이 없다.
        let plain = m("amazon.nova-pro-v1:0");
        let b = build_request_body(&plain, &c, &StreamOptions::default()).unwrap().body;
        assert_eq!(b["messages"][0]["content"], json!([{"text": "hi"}]));
        assert_eq!(b["system"], json!([{"text": "sys"}]));
    }

    #[test]
    fn 도구_결과는_한_사용자_메시지로_모이고_도구_설정이_붙는다() {
        let model = m("anthropic.claude-3-5-sonnet-20241022-v2:0");
        let assistant = AssistantMessage {
            content: vec![
                AssistantContent::Thinking(ThinkingContent { thinking: "생각".into(), thinking_signature: Some("sig".into()), ..Default::default() }),
                AssistantContent::ToolCall(ToolCall { id: "a|b.c".into(), name: "read".into(), arguments: json!({"p": 1}), ..Default::default() }),
                AssistantContent::ToolCall(ToolCall { id: "d".into(), name: "read".into(), arguments: json!({}), ..Default::default() }),
            ],
            api: "bedrock-converse-stream".into(),
            provider: "amazon-bedrock".into(),
            model: model.id.clone(),
            stop_reason: StopReason::ToolUse,
            ..AssistantMessage::empty("bedrock-converse-stream", "amazon-bedrock", &model.id)
        };
        let tr = |id: &str, err: bool| {
            Message::ToolResult(ToolResultMessage { tool_call_id: id.into(), tool_name: "read".into(), content: vec![UserContentBlock::text("r")], details: None, is_error: err, timestamp: 0 })
        };
        let c = Context {
            system_prompt: vec![],
            messages: vec![Message::user_text("go"), Message::Assistant(assistant), tr("a|b.c", false), tr("d", true)],
            tools: Some(vec![ToolSpec { name: "read".into(), description: String::new(), parameters: json!({"type": "object", "properties": {}}), ..Default::default() }]),
        };
        let opts = StreamOptions { tool_choice: Some(ToolChoice::Auto), ..Default::default() };
        let b = build_request_body(&model, &c, &opts).unwrap().body;
        assert_eq!(b["messages"][1]["content"][0], json!({"reasoningContent": {"reasoningText": {"text": "생각", "signature": "sig"}}}));
        assert_eq!(b["messages"][1]["content"][1]["toolUse"]["toolUseId"], "a_b_c");
        assert_eq!(
            b["messages"][2]["content"],
            json!([
                {"toolResult": {"toolUseId": "a_b_c", "content": [{"text": "r"}], "status": "success"}},
                {"toolResult": {"toolUseId": "d", "content": [{"text": "r"}], "status": "error"}}
            ])
        );
        assert_eq!(b["toolConfig"]["toolChoice"], json!({"auto": {}}));
        assert_eq!(b["toolConfig"]["tools"][0]["toolSpec"], json!({"name": "read", "description": "", "inputSchema": {"json": {"type": "object", "properties": {}}}}));
        assert!(b.get("system").is_none());
        // `none`이면 도구 설정이 통째로 빠진다. `required`는 `any`.
        let none = StreamOptions { tool_choice: Some(ToolChoice::None), ..Default::default() };
        assert!(build_request_body(&model, &c, &none).unwrap().body.get("toolConfig").is_none());
        let req = StreamOptions { tool_choice: Some(ToolChoice::Required), ..Default::default() };
        let built = build_request_body(&model, &c, &req).unwrap();
        assert_eq!(built.body["toolConfig"]["toolChoice"], json!({"any": {}}));
        assert!(built.sent_forced_tool_choice);
    }

    #[test]
    fn 서명_없는_thinking은_모델에_따라_글로_바뀐다() {
        let claude = m("anthropic.claude-3-5-sonnet-20241022-v2:0");
        let nova = m("amazon.nova-pro-v1:0");
        let mk = |sig: Option<&str>, model: &Model| {
            let a = AssistantMessage {
                content: vec![AssistantContent::Thinking(ThinkingContent { thinking: "T".into(), thinking_signature: sig.map(str::to_string), ..Default::default() }), AssistantContent::Text(TextContent { text: "x".into(), text_signature: None })],
                ..AssistantMessage::empty("bedrock-converse-stream", "amazon-bedrock", &model.id)
            };
            build_request_body(model, &ctx(vec![Message::user_text("u"), Message::Assistant(a), Message::user_text("v")]), &StreamOptions::default()).unwrap().body["messages"][1]["content"].clone()
        };
        assert_eq!(mk(None, &claude)[0], json!({"text": "[Thinking]: T"}));
        assert_eq!(mk(Some(""), &claude)[0], json!({"text": "[Thinking]: T"}));
        assert_eq!(mk(None, &nova)[0], json!({"reasoningContent": {"reasoningText": {"text": "T"}}}));
    }

    #[test]
    fn 추론_필드는_적응형_예산형_끔으로_나뉜다() {
        let mut adaptive = m("anthropic.claude-opus-4-7-20260101-v1:0");
        adaptive.thinking = Some(gjc_core::ThinkingConfig { mode: Some("anthropic-adaptive".into()), levels: vec!["low".into(), "high".into()], default_level: None });
        let o = StreamOptions { reasoning: Some(Effort::High), ..Default::default() };
        let f = build_additional_model_request_fields(&adaptive, &o, None).unwrap().unwrap();
        assert_eq!(f, json!({"thinking": {"type": "adaptive", "display": "summarized"}, "output_config": {"effort": "high"}}));
        // 단계 밖의 값은 오류.
        let bad = StreamOptions { reasoning: Some(Effort::Medium), ..Default::default() };
        assert!(build_additional_model_request_fields(&adaptive, &bad, None).unwrap_err().starts_with("Thinking effort medium is not supported by amazon-bedrock/"));
        // 예산형: maxTokens가 예산 이하면 늘리고, 그래도 모자라면 예산을 깎는다.
        let budget = m("anthropic.claude-sonnet-4-20250514-v1:0");
        let o = StreamOptions { reasoning: Some(Effort::High), max_tokens: Some(1000), ..Default::default() };
        let (max, over) = max_tokens_and_budget(&budget, &o).unwrap();
        assert_eq!(max, 17_408);
        assert_eq!(over, None);
        let f = build_additional_model_request_fields(&budget, &o, over).unwrap().unwrap();
        assert_eq!(f, json!({"thinking": {"type": "enabled", "budget_tokens": 16384, "display": "summarized"}}));
        let mut small = budget.clone();
        small.max_tokens = 4000;
        let (max, over) = max_tokens_and_budget(&small, &o).unwrap();
        assert_eq!((max, over), (4000, Some((Effort::High, 2976))));
        // Haiku 5는 끌 때도 disabled를 명시한다.
        let haiku = m("anthropic.claude-haiku-5-20260301-v1:0");
        assert_eq!(build_additional_model_request_fields(&haiku, &StreamOptions::default(), None).unwrap(), Some(json!({"thinking": {"type": "disabled"}})));
        assert!(!requires_thinking_disable_when_off("anthropic.claude-3-5-haiku-20241022-v1:0"));
        assert!(!requires_thinking_disable_when_off("anthropic.claude-haiku-4-5-20251001-v1:0"));
    }

    #[test]
    fn 강제_도구_선택은_thinking을_끄고_재시도에서_되돌린다() {
        let mut haiku = m("anthropic.claude-haiku-5-20260301-v1:0");
        haiku.thinking = Some(gjc_core::ThinkingConfig { mode: Some("anthropic-adaptive".into()), levels: vec!["low".into(), "high".into(), "xhigh".into(), "max".into()], default_level: None });
        let c = Context { system_prompt: vec![], messages: vec![Message::user_text("u")], tools: Some(vec![ToolSpec { name: "t".into(), description: "d".into(), parameters: json!({"type": "object"}), ..Default::default() }]) };
        let o = StreamOptions { reasoning: Some(Effort::Xhigh), tool_choice: Some(ToolChoice::Required), ..Default::default() };
        let mut built = build_request_body(&haiku, &c, &o).unwrap();
        assert_eq!(built.body["additionalModelRequestFields"], json!({"thinking": {"type": "disabled"}, "output_config": {"effort": "high"}}));
        strip_forced_tool_choice(&mut built);
        assert_eq!(built.body["additionalModelRequestFields"]["thinking"]["type"], "adaptive");
        assert!(built.body["toolConfig"].get("toolChoice").is_none());
        // Haiku 5가 아니면 필드를 통째로 뺀다.
        let mut other = haiku.clone();
        other.id = "anthropic.claude-sonnet-4-5-20250929-v1:0".into();
        let built = build_request_body(&other, &c, &o).unwrap();
        assert!(built.body.get("additionalModelRequestFields").is_none());
    }

    #[test]
    fn 도구_선택_지원_등급이_낮으면_선택을_뺀다() {
        let mut model = m("anthropic.claude-opus-4-20250514-v1:0");
        model.compat = json!({"supportsForcedToolChoice": false});
        assert_eq!(resolve_tool_choice(&model, Some(ToolChoice::Required)), None);
        assert_eq!(resolve_tool_choice(&model, Some(ToolChoice::Auto)), Some(ToolChoice::Auto));
        model.compat = json!({"supportsToolChoice": false});
        assert_eq!(resolve_tool_choice(&model, Some(ToolChoice::Auto)), None);
        assert_eq!(resolve_tool_choice(&m("x"), None), None);
    }

    #[test]
    fn 강제_도구_선택_거절_판정() {
        let t = |s: &str| is_forced_tool_choice_unsupported(s, Some(400));
        assert!(t("Bedrock HTTP 400: tool_choice forces tool use is not compatible with this model"));
        assert!(t("The tool choice is not supported by this model"));
        assert!(t("This model does not support forced tool choice"));
        assert!(!t("The tool choice is not supported by billing"));
        assert!(t("tool choice not supported by the model"));
        assert!(!is_forced_tool_choice_unsupported("tool_choice is not compatible", Some(500)));
        assert!(!t("validation failed"));
    }

    #[test]
    fn 상태는_문구에서도_뽑는다() {
        assert_eq!(extract_status_from_message("Bedrock HTTP 503: x"), Some(503));
        assert_eq!(extract_status_from_message("request failed with error: 429"), Some(429));
        assert_eq!(extract_status_from_message("throttlingException: Rate exceeded"), None);
        let f = error_failure("validationException: bad".into(), Some(400));
        assert_eq!((f.status, f.transport), (Some(400), Some(json!({"kind": "transport", "status": 400}))));
        let f = error_failure("x HTTP 502 y".into(), None);
        assert_eq!((f.status, f.transport), (Some(502), None));
    }

    fn frame(event: &str, payload: Value) -> EventStreamMessage {
        decode_message(&encode_frame(&[(":message-type", "event"), (":event-type", event)], payload.to_string().as_bytes())).unwrap()
    }

    fn run(dec: &mut Decoder, msgs: Vec<EventStreamMessage>) -> Vec<E> {
        let mut evs = Vec::new();
        for msg in &msgs {
            evs.extend(dec.on_message(msg).unwrap());
        }
        evs.extend(dec.finish());
        evs
    }

    #[test]
    fn 글_생각_도구_호출과_사용량을_해석한다() {
        let model = m("anthropic.claude-opus-4-20250514-v1:0");
        let mut dec = Decoder::new(&model);
        let evs = run(
            &mut dec,
            vec![
                frame("messageStart", json!({"role": "assistant"})),
                frame("contentBlockDelta", json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"text": "앞"}}})),
                frame("contentBlockDelta", json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"text": "뒤"}}})),
                frame("contentBlockDelta", json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"signature": "sg"}}})),
                frame("contentBlockStop", json!({"contentBlockIndex": 0})),
                frame("contentBlockDelta", json!({"contentBlockIndex": 1, "delta": {"text": "a"}})),
                frame("contentBlockDelta", json!({"contentBlockIndex": 1, "delta": {"text": "b"}})),
                frame("contentBlockStop", json!({"contentBlockIndex": 1})),
                frame("contentBlockStart", json!({"contentBlockIndex": 2, "start": {"toolUse": {"toolUseId": "tu.1", "name": "read"}}})),
                frame("contentBlockDelta", json!({"contentBlockIndex": 2, "delta": {"toolUse": {"input": "{\"path\":"}}})),
                frame("contentBlockDelta", json!({"contentBlockIndex": 2, "delta": {"toolUse": {"input": "\"a\"}"}}})),
                frame("contentBlockStop", json!({"contentBlockIndex": 2})),
                frame("messageStop", json!({"stopReason": "tool_use"})),
                frame("metadata", json!({"usage": {"inputTokens": 100, "outputTokens": 20, "cacheReadInputTokens": 5, "cacheWriteInputTokens": 7}})),
            ],
        );
        let msg = check_invariants(&evs);
        assert_eq!(msg.stop_reason, StopReason::ToolUse);
        assert_eq!(msg.content.len(), 3);
        let AssistantContent::Thinking(t) = &msg.content[0] else { panic!() };
        assert_eq!((t.thinking.as_str(), t.thinking_signature.as_deref()), ("앞뒤", Some("sg")));
        assert_eq!(msg.text(), "ab");
        let tc = msg.tool_calls().next().unwrap();
        assert_eq!((tc.id.as_str(), tc.arguments.clone()), ("tu_1", json!({"path": "a"})));
        assert_eq!((msg.usage.input, msg.usage.output, msg.usage.cache_read, msg.usage.cache_write, msg.usage.total_tokens), (100, 20, 5, 7, 120));
        assert!(msg.usage.cost.input > 0.0);
    }

    #[test]
    fn 정지_사유가_없거나_모르면_오류다() {
        let model = m("x");
        let mut dec = Decoder::new(&model);
        let evs = run(&mut dec, vec![frame("messageStart", json!({"role": "assistant"})), frame("messageStop", json!({}))]);
        let msg = check_invariants(&evs);
        assert_eq!(msg.stop_reason, StopReason::Error);
        assert_eq!(msg.error_message.as_deref(), Some("An unknown error occurred"));
        // messageStop이 아예 없이 끝나도 정상 종료다(원본 그대로).
        let mut dec = Decoder::new(&model);
        let evs = run(&mut dec, vec![frame("messageStart", json!({"role": "assistant"}))]);
        assert_eq!(check_invariants(&evs).stop_reason, StopReason::Stop);
        for (reason, want) in [("end_turn", StopReason::Stop), ("stop_sequence", StopReason::Stop), ("max_tokens", StopReason::Length), ("model_context_window_exceeded", StopReason::Length)] {
            let mut dec = Decoder::new(&model);
            let evs = run(&mut dec, vec![frame("messageStart", json!({"role": "assistant"})), frame("messageStop", json!({"stopReason": reason}))]);
            assert_eq!(check_invariants(&evs).stop_reason, want, "{reason}");
        }
    }

    #[test]
    fn 예외_메시지는_유형과_문구로_오류가_된다() {
        let model = m("x");
        let mut dec = Decoder::new(&model);
        let ex = |ty: &str, payload: &str| {
            decode_message(&encode_frame(&[(":message-type", "exception"), (":exception-type", ty)], payload.as_bytes())).unwrap()
        };
        let f = dec.on_message(&ex("validationException", r#"{"message":"Input is too long for requested model."}"#)).unwrap_err();
        assert_eq!(f.message, "validationException: Input is too long for requested model.");
        assert_eq!(f.status, Some(400));
        assert_eq!(f.transport, Some(json!({"kind": "transport", "status": 400})));
        let f = dec.on_message(&ex("throttlingException", "plain text")).unwrap_err();
        assert_eq!((f.message.as_str(), f.status, f.transport), ("throttlingException: plain text", None, None));
        let f = dec.on_message(&ex("modelStreamErrorException", r#"{"originalStatusCode":500}"#)).unwrap_err();
        assert_eq!(f.message, r#"modelStreamErrorException: {"originalStatusCode":500}"#);
        let err = decode_message(&encode_frame(&[(":message-type", "error"), (":error-code", "InternalFailure"), (":error-message", "boom")], b"")).unwrap();
        assert_eq!(dec.on_message(&err).unwrap_err().message, "InternalFailure: boom");
        // 역할이 assistant가 아닌 시작.
        assert_eq!(dec.on_message(&frame("messageStart", json!({"role": "user"}))).unwrap_err().message, "Unexpected assistant message start but got user message start instead");
        // 모르는 이벤트와 JSON이 아닌 페이로드는 건너뛴다.
        assert!(dec.on_message(&frame("somethingNew", json!({"a": 1}))).unwrap().is_empty());
        let raw = decode_message(&encode_frame(&[(":message-type", "event"), (":event-type", "contentBlockDelta")], b"not json")).unwrap();
        assert!(dec.on_message(&raw).unwrap().is_empty());
    }

    #[test]
    fn 시작_전_실패는_start_없이_오류만_낸다() {
        let model = m("x");
        let mut dec = Decoder::new(&model);
        let evs = dec.fail(error_failure("Bedrock HTTP 403: nope".into(), Some(403)));
        assert_eq!(evs.len(), 1);
        let E::Error { error, .. } = &evs[0] else { panic!() };
        assert_eq!((error.error_status, error.stop_reason), (Some(403), StopReason::Error));
        assert_eq!(error.extra["transportFailure"], json!({"kind": "transport", "status": 403}));
        // messageStart를 받은 뒤라면 start가 앞선다.
        let mut dec = Decoder::new(&model);
        let mut evs = dec.on_message(&frame("messageStart", json!({"role": "assistant"}))).unwrap();
        evs.extend(dec.fail(Failure::aborted()));
        assert!(matches!(evs[0], E::Start { .. }));
        assert!(matches!(evs[1], E::Error { reason: gjc_core::ErrorReason::Aborted, .. }));
    }

    #[test]
    fn 서명_진단은_thinking_오류에만_붙는다() {
        let a = AssistantMessage {
            content: vec![AssistantContent::Thinking(ThinkingContent { thinking: "abc".into(), thinking_signature: None, ..Default::default() })],
            stop_reason: StopReason::Aborted,
            ..AssistantMessage::empty("bedrock-converse-stream", "p", "m")
        };
        let c = ctx(vec![Message::Assistant(a)]);
        assert_eq!(thinking_diagnostics("other", &c), "");
        assert_eq!(thinking_diagnostics("bad signature", &c), "\n[thinking-diag] [{\"msg\":0,\"block\":0,\"stop\":\"aborted\",\"sigLen\":-1,\"thinkLen\":3}]");
    }

    #[test]
    fn 재시도_힌트() {
        let mut h = reqwest::header::HeaderMap::new();
        h.insert("retry-after", "3".parse().unwrap());
        assert_eq!(extract_retry_hint(Some(&h), None), Some(3000.0));
        assert_eq!(extract_retry_hint(None, Some("Please retry in 250ms")), Some(250.0));
        assert_eq!(extract_retry_hint(None, Some("try again in 12s")), Some(12_000.0));
        assert_eq!(extract_retry_hint(None, Some("Your quota will reset after 1h2m3s")), Some(3_723_000.0));
        assert_eq!(extract_retry_hint(None, Some("nothing")), None);
    }

    #[test]
    fn 영어_공백_판정은_js_trim과_같다() {
        assert!(blank(" \t\n\u{feff}\u{a0}"));
        assert!(!blank("\u{85}"));
        assert!(!blank("a"));
    }

    #[test]
    fn retry_hint_parses_go_durations_and_fable_omits_temperature() {
        assert_eq!(extract_retry_hint(None, Some(r#"{"quotaResetDelay":"30m"}"#)), Some(1_800_000.0));
        assert_eq!(extract_retry_hint(None, Some(r#"{"quotaResetDelay":"835.150299ms"}"#)), Some(835.0));
        assert_eq!(extract_retry_hint(None, Some("Third-party quota reached. Resets in 2h5m54s.")), Some(7_554_000.0));
        assert_eq!(extract_retry_hint(None, Some("Please wait, reset in 500ms")), Some(500.0));
        assert_eq!(extract_retry_hint(None, Some("Resets in 30minutes")), None);

        let fable = m("us.anthropic.claude-fable-5-2");
        let ctx = Context { system_prompt: vec![], messages: vec![Message::user_text("hi")], tools: None };
        let opts = StreamOptions { temperature: Some(0.4), ..Default::default() };
        let built = build_request_body(&fable, &ctx, &opts).unwrap();
        assert!(built.body["inferenceConfig"].get("temperature").is_none());
    }
}

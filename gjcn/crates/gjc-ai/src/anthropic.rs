//! Anthropic Messages(`anthropic-messages`) 요청 생성과 SSE 디코더. 근거: recon/02 §4.1, §5.3.
//!
//! OAuth(`model.isOAuth`·`sk-ant-oat`) 요청은 원본처럼 Claude Code로 꾸민다(`claude_code.rs`: 머리글·베타·UA·`proxy_` 접두·청구 머리말·지시문).
//!
//! 거절 뒤 요청 고치기(strict 끔·cache 예산 감소·이미지 생략·thinking 재생 수리)는 `anthropic_recovery.rs`가 판정하고 `lib.rs` 재시도 고리가
//! 다시 보낸다. 수리 상태는 `ProviderSessionState`에 남아 다음 턴 요청도 `Repairs::load`로 같은 모양을 만든다.
//!
//! 미구현(원본에는 있으나 이 크레이트 범위 밖): Claude Code TLS 지문(`buildClaudeCodeTlsFetchOptions`), Copilot/Foundry/cloudflare 게이트웨이 인증 분기,
//! usage extras(`cttl`/`server`), 서비스 티어.
//!
//! 원본과 다른 점: 원본은 Anthropic JS SDK가 붙이는 `user-agent`(`zr/JS 0.94.0`)·`x-stainless-*` 헤더를 보낸다. 이 구현은 그 SDK가 아니므로
//! `x-stainless-*`는 보내지 않고 `user-agent`는 자기 이름(`gjcn/<판>`)으로 보낸다(실측: `parity/out/wire/anthropic`).

use crate::anthropic_schema::tool_schema_plans;
use crate::claude_code;
use crate::common::{
    Assembler, Failure, NON_VISION_IMAGE_PLACEHOLDER, RequestParts, calculate_cost, compat_bool, compat_str, env_flag, host_of,
    looks_like_base64, normalize_tool_call_id, put_header, resolve_max_tokens,
};
use crate::partial_json::{finalize_tool_arguments, parse_streaming_value};
use crate::unicode_escape::capture_unicode_escape_evidence;
use crate::sse::SseEvent;
use crate::transform::{ThinkingRepair, TransformOptions, transform_messages_with_options};
use gjc_core::{
    AssistantContent, AssistantMessage, AssistantMessageEvent as E, Context, DeveloperMessage, Effort, Message, Model, StopReason,
    StreamOptions, TextContent, ThinkingContent, ToolCall, ToolResultMessage, UserContent, UserContentBlock, UserMessage,
};
use serde_json::{Map, Value, json};

pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const ANTHROPIC_VERSION: &str = "2023-06-01";
const CLAUDE_CODE_BETAS: [&str; 2] = ["claude-code-20250219", "oauth-2025-04-20"];
const FEATURE_BETAS: [&str; 2] = ["context-management-2025-06-27", "prompt-caching-scope-2026-01-05"];
const FINE_GRAINED_TOOL_STREAMING_BETA: &str = "fine-grained-tool-streaming-2025-05-14";
const INTERLEAVED_THINKING_BETA: &str = "interleaved-thinking-2025-05-14";
/// 원본 `fastModeBeta`: `serviceTier`가 `priority`로 풀리면 붙는다(`speed`를 뺀 재전송에서도 그대로 남는다).
const FAST_MODE_BETA: &str = "fast-mode-2026-02-01";
const OUTPUT_FALLBACK_BUFFER: u64 = 4_000;

/// `normalizeAnthropicBaseUrl`: 공백 제거 → 경로 끝 `/` 제거 → 경로 끝 `/v1` 제거(서명된 쿼리/프래그먼트는 그대로 보존).
/// 비면 기본 주소.
pub fn normalize_base_url(base: &str) -> String {
    let trimmed = base.trim();
    if trimmed.is_empty() {
        return DEFAULT_BASE_URL.to_string();
    }
    let suffix_start = trimmed.find(['?', '#']).unwrap_or(trimmed.len());
    let path = &trimmed[..suffix_start];
    let suffix = &trimmed[suffix_start..];
    let without_trailing = path.trim_end_matches('/');
    let origin = without_trailing.strip_suffix("/v1").unwrap_or(without_trailing);
    if origin.is_empty() && suffix.is_empty() {
        DEFAULT_BASE_URL.to_string()
    } else {
        format!("{origin}{suffix}")
    }
}

/// 원본 `splitAnthropicBaseUrlQuery`: 정규화된 baseUrl에서 쿼리 없는 경로 부분과 원문 쿼리를 가른다.
fn split_base_url_query(base: &str) -> (&str, &str) {
    let Some(suffix_start) = base.find(['?', '#']) else {
        return (base, "");
    };
    let suffix = &base[suffix_start..];
    let query = suffix
        .strip_prefix('?')
        .map(|q| q.split('#').next().unwrap_or(""))
        .unwrap_or("");
    (&base[..suffix_start], query)
}

/// 원본 `buildAnthropicMessagesUrl`: 경로에 `/v1/messages`를 한 번만 붙이고 base 쿼리를 `extra_query` 앞에 원문 그대로 되살린다.
pub fn build_anthropic_messages_url(base_url: &str, extra_query: Option<&str>) -> String {
    let normalized = normalize_base_url(base_url);
    let (origin, base_query) = split_base_url_query(&normalized);
    let extra = extra_query.unwrap_or("");
    let search = match (base_query.is_empty(), extra.is_empty()) {
        (true, true) => String::new(),
        (false, true) => base_query.to_string(),
        (true, false) => extra.to_string(),
        (false, false) => format!("{base_query}&{extra}"),
    };
    if search.is_empty() {
        format!("{origin}/v1/messages")
    } else {
        format!("{origin}/v1/messages?{search}")
    }
}

fn thinking_budget(effort: Effort) -> u64 {
    match effort {
        Effort::Minimal => 1024,
        Effort::Low => 4096,
        Effort::Medium => 8192,
        Effort::High => 16384,
        Effort::Xhigh => 32768,
        Effort::Max => 65536,
    }
}

/// 어댑티브 thinking의 `output_config.effort` 값. Anthropic에는 `minimal`이 없으므로 `low`로 올린다.
pub(crate) fn adaptive_effort(effort: Effort) -> &'static str {
    match effort {
        Effort::Minimal | Effort::Low => "low",
        Effort::Medium => "medium",
        Effort::High => "high",
        Effort::Xhigh => "xhigh",
        Effort::Max => "max",
    }
}

/// 사고 `display` 값(원본 `options.thinkingDisplay ?? "summarized"`, 사고 숨김이면 `omitted`).
pub(crate) fn thinking_display(options: &StreamOptions) -> &'static str {
    if options.hide_thinking_summary { "omitted" } else { "summarized" }
}

pub(crate) use crate::model_family::supports_adaptive_thinking_display;
use crate::model_family::{MiniMaxThinkingMode, minimax_thinking_mode};

fn is_claude_family(model: &Model) -> bool {
    model.id.to_ascii_lowercase().contains("claude")
}

/// 서명 없는 thinking을 `signature:""`로 되돌려 보내야 하는 비서명 엔드포인트(원본 `isNonSigningAnthropicEndpoint`).
fn is_unsigned_endpoint(model: &Model) -> bool {
    if matches!(model.provider.as_str(), "zai" | "glm-zcode" | "deepseek") {
        return true;
    }
    reqwest::Url::parse(&model.base_url).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase)).is_some_and(|h| h == "api.deepseek.com" || h.ends_with(".deepseek.com"))
}

/// 원본 `latestAssistantThinkingIsUnreplayable`: 마지막 assistant(Anthropic 응답)에 다시 보낼 수 없는 사고 블록이 있는가
/// (서명 끝점에서 서명이 없거나, 서명은 있는데 글이 비었거나, 비어 있는 redacted).
fn latest_assistant_thinking_unreplayable(messages: &[Message], model: &Model) -> bool {
    let Some(Message::Assistant(a)) = messages.iter().rev().find(|m| matches!(m, Message::Assistant(_))) else { return false };
    if a.api != "anthropic-messages" {
        return false;
    }
    let requires_signature = !is_unsigned_endpoint(model);
    a.content.iter().any(|b| match b {
        AssistantContent::RedactedThinking { data } => data.trim().is_empty(),
        AssistantContent::Thinking(t) => {
            let signed = t.thinking_signature.as_deref().is_some_and(|s| !s.trim().is_empty());
            if !signed {
                requires_signature
            } else {
                t.thinking.trim().is_empty() && requires_signature
            }
        }
        _ => false,
    })
}

/// 원본 `hasNativeThinkingBlocks`.
pub(crate) fn has_native_thinking_blocks(messages: &[Value]) -> bool {
    messages.iter().any(|m| m.get("content").and_then(Value::as_array).is_some_and(|c| c.iter().any(is_thinking_type)))
}

/// 원본 `mapAnthropicToolChoice`(공급자 쪽): `required`는 `any`, 이름 지정은 `tool`(OAuth면 도구 이름 접두).
fn anthropic_tool_choice(choice: gjc_core::ToolChoice, oauth: bool) -> Value {
    match choice {
        gjc_core::ToolChoice::Auto => json!({"type": "auto"}),
        gjc_core::ToolChoice::None => json!({"type": "none"}),
        gjc_core::ToolChoice::Required => json!({"type": "any"}),
        gjc_core::ToolChoice::Named(name) => json!({"type": "tool", "name": if oauth { claude_code::apply_tool_prefix(name) } else { name.to_string() }}),
    }
}

fn convert_content_blocks(blocks: &[UserContentBlock], supports_images: bool) -> Value {
    let mut texts: Vec<String> = Vec::new();
    let mut images: Vec<(&str, &str)> = Vec::new();
    for b in blocks {
        if let UserContentBlock::Text(t) = b
            && !t.text.trim().is_empty() {
                texts.push(t.text.clone());
            }
    }
    for b in blocks {
        if let UserContentBlock::Image(i) = b {
            if looks_like_base64(&i.data) {
                images.push((&i.mime_type, &i.data));
            } else if !i.data.trim().is_empty() {
                texts.push(i.data.trim().to_string());
            }
        }
    }
    if images.is_empty() || !supports_images {
        if !images.is_empty() {
            texts.push(NON_VISION_IMAGE_PLACEHOLDER.to_string());
        }
        return Value::String(texts.join("\n"));
    }
    let mut out: Vec<Value> = Vec::new();
    if texts.is_empty() {
        out.push(json!({"type": "text", "text": "(see attached image)"}));
    }
    for t in &texts {
        out.push(json!({"type": "text", "text": t}));
    }
    for (mime, data) in images {
        out.push(json!({"type": "image", "source": {"type": "base64", "media_type": mime, "data": data}}));
    }
    Value::Array(out)
}

fn tool_result_block(model: &Model, msg: &ToolResultMessage) -> Value {
    let mut block = Map::new();
    block.insert("type".into(), json!("tool_result"));
    block.insert("tool_use_id".into(), json!(msg.tool_call_id));
    block.insert("content".into(), convert_content_blocks(&msg.content, model.supports_images()));
    block.insert("is_error".into(), json!(msg.is_error));
    if model.provider == "zai" || model.provider == "glm-zcode" {
        // Z.AI 우회(원본 issue #814): `tool_use_id`의 별칭 `id`를 추가한다.
        block.insert("id".into(), json!(msg.tool_call_id));
    }
    Value::Object(block)
}

fn is_thinking_type(v: &Value) -> bool {
    matches!(v.get("type").and_then(Value::as_str), Some("thinking") | Some("redacted_thinking"))
}

/// 메시지 목록을 Anthropic 형식으로 변환한다(`convertAnthropicMessages`).
pub fn convert_messages(messages: &[Message], model: &Model) -> Vec<Value> {
    convert_messages_with_repair(messages, model, ThinkingRepair::None)
}

/// [`convert_messages`]에 사고 재전송 수선(`thinkingRepair`)을 더한 것.
fn convert_messages_with_repair(messages: &[Message], model: &Model, repair: ThinkingRepair) -> Vec<Value> {
    let norm = |id: &str, _: &Model, _: &AssistantMessage| normalize_tool_call_id(id);
    // 원본 #8258: 클라이언트 압축 요약 뒤 유지된 턴의 사고 블록은 서명을 검증하는 끝점에서 거절되므로 미리 뺀다.
    let transformed = transform_messages_with_options(
        messages,
        model,
        Some(&norm),
        TransformOptions { repair, drop_prefix_invalidated_thinking: !is_unsigned_endpoint(model) },
    );
    let mut params: Vec<Value> = Vec::new();
    let mut i = 0usize;
    while i < transformed.len() {
        let Some(msg) = transformed.get(i) else { break };
        match msg {
            Message::User(UserMessage { content, .. }) | Message::Developer(DeveloperMessage { content, .. }) => {
                match content {
                    UserContent::Text(s) => {
                        if !s.trim().is_empty() {
                            params.push(json!({"role": "user", "content": s}));
                        }
                    }
                    UserContent::Blocks(b) => match convert_content_blocks(b, model.supports_images()) {
                        Value::String(s) => {
                            if !s.trim().is_empty() {
                                params.push(json!({"role": "user", "content": s}));
                            }
                        }
                        Value::Array(a)
                            if !a.is_empty() => {
                                params.push(json!({"role": "user", "content": a}));
                            }
                        _ => {}
                    },
                }
            }
            Message::Assistant(a) => {
                let has_signed = a.content.iter().any(|b| {
                    matches!(b, AssistantContent::Thinking(t) if t.thinking_signature.as_deref().is_some_and(|s| !s.trim().is_empty()))
                });
                let mut blocks: Vec<Value> = Vec::new();
                for b in &a.content {
                    match b {
                        AssistantContent::Text(t) => {
                            if !t.text.trim().is_empty() {
                                blocks.push(json!({"type": "text", "text": t.text}));
                            }
                        }
                        AssistantContent::Thinking(t) => {
                            if t.thinking.trim().is_empty() {
                                continue;
                            }
                            let sig = t.thinking_signature.as_deref().filter(|s| !s.trim().is_empty());
                            match sig {
                                Some(sig) => blocks.push(json!({"type": "thinking", "thinking": t.thinking, "signature": sig})),
                                None if has_signed => blocks.push(json!({"type": "text", "text": t.thinking})),
                                None if is_unsigned_endpoint(model) => {
                                    blocks.push(json!({"type": "thinking", "thinking": t.thinking, "signature": ""}))
                                }
                                None => blocks.push(json!({"type": "text", "text": t.thinking})),
                            }
                        }
                        AssistantContent::RedactedThinking { data } => {
                            if !data.trim().is_empty() {
                                blocks.push(json!({"type": "redacted_thinking", "data": data}));
                            }
                        }
                        AssistantContent::ToolCall(tc) => {
                            let input = if tc.arguments.is_object() { tc.arguments.clone() } else { json!({}) };
                            blocks.push(json!({"type": "tool_use", "id": tc.id, "name": tc.name, "input": input}));
                        }
                    }
                }
                if !blocks.is_empty() {
                    params.push(json!({"role": "assistant", "content": blocks}));
                }
            }
            Message::ToolResult(_) => {
                let mut results: Vec<Value> = Vec::new();
                let mut j = i;
                while let Some(Message::ToolResult(t)) = transformed.get(j) {
                    results.push(tool_result_block(model, t));
                    j += 1;
                }
                i = j;
                params.push(json!({"role": "user", "content": results}));
                continue;
            }
        }
        i += 1;
    }
    // 마지막 단계 불변식: 연속된 thinking/redacted_thinking은 첫 블록만 남긴다.
    for p in &mut params {
        if p.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        if let Some(arr) = p.get_mut("content").and_then(Value::as_array_mut) {
            let mut prev = false;
            arr.retain(|b| {
                let t = is_thinking_type(b);
                let drop = t && prev;
                prev = t;
                !drop
            });
        }
    }
    if params.last().and_then(|p| p.get("role")).and_then(Value::as_str) == Some("assistant") {
        params.push(json!({"role": "user", "content": "Continue."}));
    }
    params
}

/// 마지막 블록에 cache_control을 붙인다(thinking 블록은 붙일 수 없다). 문자열 content는 text 블록 배열로 바꾼다.
fn attach_cache_control(message: &mut Value, cc: &Value) -> bool {
    let Some(content) = message.get_mut("content") else { return false };
    if let Value::String(s) = content {
        if s.is_empty() {
            return false;
        }
        *content = json!([{"type": "text", "text": s.clone()}]);
    }
    let Some(arr) = content.as_array_mut() else { return false };
    for block in arr.iter_mut().rev() {
        if is_thinking_type(block) {
            continue;
        }
        if let Some(o) = block.as_object_mut() {
            o.insert("cache_control".into(), cc.clone());
            return true;
        }
    }
    false
}

fn is_human_user_message(m: &Value) -> bool {
    if m.get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    match m.get("content") {
        Some(Value::String(_)) => true,
        Some(Value::Array(a)) => !a.iter().any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result")),
        _ => false,
    }
}

/// 요청 생성(순수 함수). API 키가 없으면 인증 헤더는 생략된다. 세션 상태에 남은 수리(strict 끔·사고 재전송 수선·캐시 예산·뺀 이미지)를 따른다.
pub fn build_request(model: &Model, context: &Context, options: &StreamOptions) -> RequestParts {
    build_request_with(model, context, options, &Repairs::load(model, context, options.provider_state.as_ref()))
}

/// 원본 `prepareParams`가 거절 뒤 다시 만들 때 쌓아 가는 수리 상태.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Repairs {
    /// 원본 `thinkingReplayRepairScope`.
    pub thinking: ThinkingRepair,
    /// 원본 `GeneratedCacheBudget`(2·1·0): 우리가 다는 캐시 표지 수의 상한.
    pub cache_budget: u8,
    /// 원본 `disableStrictTools`(세션 `strictToolsDisabled` 또는 `compat.disableStrictTools`).
    pub disable_strict: bool,
    /// 원본 `dropFastMode`.
    pub drop_fast: bool,
    /// 원본 `omittedImageDigests`: 자리표시 글로 바꿀 이미지 본문의 sha256.
    pub omitted_images: std::collections::BTreeSet<String>,
    /// 원본 `cpaToolAliasSteering`: 앞선 관리형 시도가 이 턴에 남긴 도구 이름 교정 글(마지막 사용자 턴 뒤에 붙인다).
    pub cpa_steering: Option<String>,
}

/// 세션 상태 이름(원본 `AnthropicProviderSessionState` 필드).
pub(crate) const STATE_STRICT_DISABLED: &str = "anthropic.strictToolsDisabled";
pub(crate) const STATE_THINKING_SCOPE: &str = "anthropic.thinkingReplayRepairScope";
pub(crate) const STATE_THINKING_ATTEMPTS: &str = "anthropic.thinkingReplayRepairAttempts";
pub(crate) const STATE_CACHE_BUDGET: &str = "anthropic.generatedCacheBudget";
pub(crate) const STATE_OMITTED_IMAGES: &str = "anthropic.omittedImageDigests";
pub(crate) const STATE_IMAGE_REPAIRS: &str = "anthropic.imageOmissionRepairs";
/// 값은 `<턴 지문>\n<교정 글>`.
pub(crate) const STATE_CPA_STEERING: &str = "anthropic.cpaToolAliasSteering";

/// 원본 `cpaTurnFingerprint`: 지금 묻는 턴의 정체(마지막 사용자 메시지의 직렬화). 같은 턴을 다시 만들면 같고, 다음 프롬프트면 바뀐다.
pub(crate) fn cpa_turn_fingerprint(context: &Context) -> String {
    let last_user = context.messages.iter().rev().find(|m| matches!(m, Message::User(_)));
    last_user.map_or_else(String::new, |m| sha256_hex(serde_json::to_string(m).unwrap_or_default().as_bytes()))
}

/// 원본 `appendCpaSteeringToMessages`: 마지막이 사용자 턴이면 거기에 글을 더하고, 아니면 사용자 턴을 새로 붙인다.
pub(crate) fn append_cpa_steering(body: &mut Value, text: &str) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else { return };
    match messages.last_mut() {
        Some(last) if last.get("role").and_then(Value::as_str) == Some("user") => match last.get_mut("content") {
            Some(Value::Array(blocks)) => blocks.push(json!({"type": "text", "text": text})),
            Some(Value::String(s)) => {
                s.push_str("\n\n");
                s.push_str(text);
            }
            _ => {}
        },
        _ => messages.push(json!({"role": "user", "content": text})),
    }
}

impl Repairs {
    /// 세션 상태의 수리를 읽는다. CPA 교정 글은 지금 턴과 같을 때만 쓰고, 다른 턴이면 지운다(원본 `prepareParams`).
    pub(crate) fn load(model: &Model, context: &Context, state: Option<&gjc_core::ProviderSessionState>) -> Self {
        let cpa_steering = state.and_then(|s| {
            let stored = s.value(STATE_CPA_STEERING)?;
            let (turn, text) = stored.split_once('\n')?;
            if turn == cpa_turn_fingerprint(context) {
                Some(text.to_string())
            } else {
                s.set_value(STATE_CPA_STEERING, None);
                None
            }
        });
        let thinking = match state.and_then(|s| s.value(STATE_THINKING_SCOPE)).as_deref() {
            Some("latest") => ThinkingRepair::Latest,
            Some("all") => ThinkingRepair::All,
            _ => ThinkingRepair::None,
        };
        Repairs {
            thinking,
            cache_budget: state.and_then(|s| s.value(STATE_CACHE_BUDGET)).and_then(|v| v.parse().ok()).unwrap_or(2).min(2),
            disable_strict: state.is_some_and(|s| s.value(STATE_STRICT_DISABLED).is_some()) || compat_bool(model, "disableStrictTools") == Some(true),
            drop_fast: state.is_some_and(|s| s.fast_mode_disabled(&model.provider)),
            omitted_images: state.map(|s| s.values(STATE_OMITTED_IMAGES).into_iter().collect()).unwrap_or_default(),
            cpa_steering,
        }
    }
}

/// 원본 `ANTHROPIC_OMITTED_IMAGE_PLACEHOLDER`.
pub const OMITTED_IMAGE_PLACEHOLDER: &str = "[Image omitted: Anthropic could not process this image. The file may be corrupt or truncated; re-export or convert it before attaching it again.]";

/// 원본 `collectAnthropicImageSites`: (메시지 번호, 본문 sha256) — `tool_result` 안의 이미지도 센다.
fn image_sites(body: &Value) -> Vec<(usize, String)> {
    fn visit(container: &[Value], index: usize, out: &mut Vec<(usize, String)>) {
        for block in container {
            if block.get("type").and_then(Value::as_str) == Some("tool_result")
                && let Some(inner) = block.get("content").and_then(Value::as_array)
            {
                visit(inner, index, out);
                continue;
            }
            if block.get("type").and_then(Value::as_str) != Some("image") {
                continue;
            }
            if let Some(data) = block.pointer("/source/data").and_then(Value::as_str) {
                out.push((index, sha256_hex(data.as_bytes())));
            }
        }
    }
    let mut out = Vec::new();
    for (i, m) in body.get("messages").and_then(Value::as_array).into_iter().flatten().enumerate() {
        if let Some(c) = m.get("content").and_then(Value::as_array) {
            visit(c, i, &mut out);
        }
    }
    out
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// 원본 `omitAnthropicImages`: 목록에 든 이미지를 자리표시 글로 바꾼다(캐시 표지는 남긴다).
fn omit_images(body: &mut Value, digests: &std::collections::BTreeSet<String>) {
    fn visit(container: &mut [Value], digests: &std::collections::BTreeSet<String>) {
        for block in container.iter_mut() {
            if block.get("type").and_then(Value::as_str) == Some("tool_result")
                && let Some(inner) = block.get_mut("content").and_then(Value::as_array_mut)
            {
                visit(inner, digests);
                continue;
            }
            if block.get("type").and_then(Value::as_str) != Some("image") {
                continue;
            }
            let Some(data) = block.pointer("/source/data").and_then(Value::as_str) else { continue };
            if !digests.contains(&sha256_hex(data.as_bytes())) {
                continue;
            }
            let mut text = Map::new();
            text.insert("type".into(), json!("text"));
            text.insert("text".into(), json!(OMITTED_IMAGE_PLACEHOLDER));
            if let Some(cc) = block.get("cache_control") {
                text.insert("cache_control".into(), cc.clone());
            }
            *block = Value::Object(text);
        }
    }
    if digests.is_empty() {
        return;
    }
    for m in body.get_mut("messages").and_then(Value::as_array_mut).into_iter().flatten() {
        if let Some(c) = m.get_mut("content").and_then(Value::as_array_mut) {
            visit(c, digests);
        }
    }
}

/// 원본 `selectAnthropicImagesToOmit`: 아직 빼지 않은 이미지 중 가장 뒤 메시지의 것(`latest`) 또는 전부(`all`).
pub(crate) fn select_images_to_omit(body: &Value, omitted: &std::collections::BTreeSet<String>, all: bool) -> Vec<String> {
    let remaining: Vec<(usize, String)> = image_sites(body).into_iter().filter(|(_, d)| !omitted.contains(d)).collect();
    let Some(newest) = remaining.iter().map(|(i, _)| *i).max() else { return Vec::new() };
    let mut out: Vec<String> = Vec::new();
    for (i, d) in remaining {
        if (all || i == newest) && !out.contains(&d) {
            out.push(d);
        }
    }
    out
}

/// 수리 상태를 반영해 요청을 만든다.
pub(crate) fn build_request_with(model: &Model, context: &Context, options: &StreamOptions, repairs: &Repairs) -> RequestParts {
    // 원본 `resolveAnthropicBaseUrl`: glm-zcode는 디스커버리·캐시·번들 주소와 무관하게 Z.AI 끝점으로 고정한다.
    let base = if model.provider == "glm-zcode" { crate::zcode::resolve_base_url() } else { normalize_base_url(&model.base_url) };
    let canonical = host_of(&base).as_deref() == Some("api.anthropic.com");
    let url = build_anthropic_messages_url(&base, None);

    // 헤더
    let mut headers: Vec<(String, String)> = Vec::new();
    put_header(&mut headers, "Accept", "text/event-stream");
    put_header(&mut headers, "Content-Type", "application/json");
    put_header(&mut headers, "Anthropic-Version", ANTHROPIC_VERSION);
    put_header(&mut headers, "Anthropic-Dangerous-Direct-Browser-Access", "true");
    let has_tools = !context.tool_list().is_empty();
    // 원본 `buildAnthropicClientOptions`: OAuth는 모델 표지(`model.isOAuth`) 또는 `sk-ant-oat` 토큰이다. OAuth 요청은 Claude Code처럼 꾸민다
    // (`claudeCodeBetaDefaults`·`claudeCodeHeaders`·`X-App`·`claude-cli` UA·도구 이름 접두·청구 머리말·시스템 지시문).
    let oauth = model.is_oauth || options.api_key.as_deref().is_some_and(|k| !k.is_empty() && k.contains("sk-ant-oat"));
    let mut betas: Vec<&str> = if oauth { CLAUDE_CODE_BETAS.iter().chain(FEATURE_BETAS.iter()).copied().collect() } else { FEATURE_BETAS.to_vec() };
    let wants_priority = gjc_core::model::resolve_service_tier(options.service_tier.as_deref(), &model.provider) == Some("priority");
    if wants_priority {
        betas.push(FAST_MODE_BETA);
    }
    if has_tools && compat_bool(model, "supportsEagerToolInputStreaming") == Some(false) {
        betas.push(FINE_GRAINED_TOOL_STREAMING_BETA);
    }
    if !supports_adaptive_thinking_display(&model.id) {
        betas.push(INTERLEAVED_THINKING_BETA);
    }
    put_header(&mut headers, "Anthropic-Beta", betas.join(","));
    if let Some(key) = options.api_key.as_deref().filter(|k| !k.is_empty()) {
        // `buildAnthropicHeaders`(anthropic.ts:283) + `buildAnthropicClientOptions`(3581): OAuth 모델(`model.isOAuth`
        // 또는 `sk-ant-oat` 토큰)은 `Authorization: Bearer`만 나간다(실측: `auth`를 안 적은 anthropic-messages
        // 사용자 끝점). OAuth가 아니면 SDK가 `apiKey`로 `X-Api-Key`를 붙이고, 비정규 끝점은 Bearer도 함께 나간다.
        // JetBrains만 SDK에 키를 주지 않는다(anthropic.ts:3697-3716).
        if oauth {
            put_header(&mut headers, "Authorization", format!("Bearer {key}"));
        } else {
            if !canonical {
                put_header(&mut headers, "Authorization", format!("Bearer {key}"));
            }
            if model.provider != "jetbrains-junie" {
                put_header(&mut headers, "X-Api-Key", key);
            }
        }
    }
    if oauth {
        for (k, v) in claude_code::stainless_headers() {
            put_header(&mut headers, k, v);
        }
        put_header(&mut headers, "X-App", "cli");
    }
    // `buildAnthropicHeaders`는 어느 갈래든 모델·호출자 머리글에서 강제 키(`enforcedHeaderKeys`: 인증·Accept·베타·UA 등)를
    // 빼고 받는다. 들어온 `User-Agent`는 OAuth면 `claude-cli`로 시작할 때만, 비 Anthropic 끝점이면 그대로 쓴다.
    let mut incoming_ua: Option<String> = None;
    for (k, v) in model.headers.iter().chain(options.headers.iter()) {
        if claude_code::is_enforced_header(k) {
            if k.eq_ignore_ascii_case("user-agent") {
                incoming_ua = Some(v.clone());
            }
            continue;
        }
        put_header(&mut headers, k, v.clone());
    }
    if oauth {
        let ua = incoming_ua
            .filter(|ua| ua.to_lowercase().starts_with("claude-cli"))
            .unwrap_or_else(|| format!("claude-cli/{} (external, cli)", claude_code::version()));
        put_header(&mut headers, "User-Agent", ua);
    } else if !canonical
        && let Some(ua) = incoming_ua
    {
        put_header(&mut headers, "User-Agent", ua);
    }
    // 원본 `buildAnthropicHeaders`의 비 Anthropic 끝점 갈래: glm-zcode는 ZCode 출처 헤더를 맨 뒤에 얹어 들어온 `User-Agent`보다 앞선다.
    if model.provider == "glm-zcode" && !oauth && !canonical {
        for (k, v) in crate::zcode::source_headers() {
            put_header(&mut headers, &k, v);
        }
    }

    // 본문
    // 원본 `resolveToolChoice`+`mapAnthropicToolChoice`: 모델이 못 받는 등급은 낮추거나 뺀다.
    let tool_choice = crate::tool_choice::resolve_tool_choice(model, options.tool_choice);
    let forced_tool_choice = crate::tool_choice::is_forced(tool_choice.as_ref());
    let mut messages = convert_messages_with_repair(&context.messages, model, repairs.thinking);
    // 원본: 강제 도구 선택은 사고를 끈다. 이력의 서명된 사고 블록은 사고가 켜진 요청에 속하므로 함께 보내면 거절된다:
    // 같은 재구성에서 원래 사고로 되돌아갈 블록을 모두 뺀다. 마지막 assistant의 사고를 다시 보낼 수 없을 때도 같다.
    if repairs.thinking != ThinkingRepair::All
        && (forced_tool_choice || latest_assistant_thinking_unreplayable(&context.messages, model))
        && has_native_thinking_blocks(&messages)
    {
        messages = convert_messages_with_repair(&context.messages, model, ThinkingRepair::All);
    }
    if oauth {
        for m in &mut messages {
            for block in m.get_mut("content").and_then(Value::as_array_mut).into_iter().flatten() {
                if block.get("type").and_then(Value::as_str) == Some("tool_use")
                    && let Some(name) = block.get("name").and_then(Value::as_str).map(claude_code::apply_tool_prefix)
                {
                    block["name"] = json!(name);
                }
            }
        }
    }
    let mut max_tokens = resolve_max_tokens(model, options);
    // 청구 머리말 해시는 원본 `buildParams`가 `ensureMaxTokensForThinking` 전에 찍는다: 그때의 max_tokens·thinking을 따로 둔다.
    let mut billing_max_tokens = max_tokens;
    let mode = model.thinking.as_ref().and_then(|t| t.mode.as_deref());
    // 원본 `stream.ts`의 `thinkingEnabled`: MiniMax 직통은 M3 스위치일 때만 정하고(M2.x는 정하지 않음), 그 밖은 추론 모델에 강도가 있을 때다.
    let effective_reasoning = if options.disable_reasoning { None } else { options.reasoning };
    let minimax = minimax_thinking_mode(model);
    let thinking_enabled = match minimax {
        Some(MiniMaxThinkingMode::Toggle) => Some(effective_reasoning.is_some()),
        Some(MiniMaxThinkingMode::AlwaysOn) => None,
        None => Some(model.reasoning && effective_reasoning.is_some()),
    };
    // Claude 예산·어댑티브 사고는 MiniMax 직통이 아닐 때만 쓴다.
    let thinking_on = minimax.is_none() && thinking_enabled == Some(true);
    let adaptive = thinking_on && mode == Some("anthropic-adaptive") && compat_bool(model, "disableAdaptiveThinking") != Some(true);
    let mut thinking: Option<Value> = None;
    let mut output_config: Option<Value> = None;
    // `ensureMaxTokensForThinking`(anthropic.ts:3841)는 본문을 다 만든 뒤에 돈다. 그래서 줄인 예산에는 `display`가 없다.
    if thinking_enabled == Some(false) && crate::model_family::requires_thinking_disable_when_off(&model.id) {
        // Haiku 5+는 필드를 빼면 어댑티브 사고를 켠다. 끔을 명시한다.
        thinking = Some(json!({"type": "disabled"}));
    } else if model.reasoning && minimax == Some(MiniMaxThinkingMode::Toggle) {
        // MiniMax Messages 끝점은 기본이 끔이고 켜기·끄기만 받는다. Claude 예산·강도는 보내지 않는다.
        thinking = Some(json!({"type": if thinking_enabled == Some(true) { "adaptive" } else { "disabled" }}));
    } else if let (true, Some(effort)) = (thinking_on, effective_reasoning) {
        if adaptive {
            let mut t = json!({"type": "adaptive"});
            if supports_adaptive_thinking_display(&model.id) {
                t["display"] = json!(thinking_display(options));
            }
            thinking = Some(t);
            output_config = Some(json!({"effort": adaptive_effort(effort)}));
            if options.max_tokens.is_none() && model.max_tokens > 32_000 {
                max_tokens = model.max_tokens;
            }
            billing_max_tokens = max_tokens;
        } else {
            thinking = Some(json!({"type": "enabled", "budget_tokens": thinking_budget(effort), "display": thinking_display(options)}));
            if mode == Some("anthropic-budget-effort") {
                output_config = Some(json!({"effort": adaptive_effort(effort)}));
            }
        }
    }
    // 원본 `disableThinkingIfToolChoiceForced`: 강제 선택(`any`·`tool`)은 사고와 함께 받지 않는다. Haiku 5+는 필드를 빼면
    // 어댑티브 사고가 켜지므로 끔을 명시하고 강도는 `high`까지로 둔다. 그 밖은 명시된 끔만 남기고 사고·강도를 뺀다.
    if forced_tool_choice {
        if crate::model_family::requires_thinking_disable_when_off(&model.id) {
            thinking = Some(json!({"type": "disabled"}));
            if let Some(o) = output_config.as_mut().and_then(Value::as_object_mut)
                && matches!(o.get("effort").and_then(Value::as_str), Some("xhigh" | "max"))
            {
                o.insert("effort".into(), json!("high"));
            }
        } else {
            if thinking.as_ref().and_then(|t| t.get("type")).and_then(Value::as_str) != Some("disabled") {
                thinking = None;
            }
            output_config = None;
        }
    }
    // 청구 해시는 여기까지의 사고 값으로 찍힌다.
    let billing_thinking = thinking.clone();
    // 원본 `ensureMaxTokensForThinking`: 예산 사고는 max_tokens가 예산+출력 여유분을 담게 늘리고, 모델 상한에 걸리면 예산을 줄이거나 끈다.
    // 줄인 예산에는 `display`가 없다.
    if let Some(budget) = thinking.as_ref().filter(|t| t.get("type").and_then(Value::as_str) == Some("enabled")).and_then(|t| t.get("budget_tokens")).and_then(Value::as_u64).filter(|b| *b > 0) {
        let required = budget + OUTPUT_FALLBACK_BUFFER;
        if max_tokens < required {
            let model_max = if model.max_tokens > 0 { model.max_tokens } else { max_tokens.max(required) };
            max_tokens = required.min(model_max);
        }
        if max_tokens.saturating_sub(OUTPUT_FALLBACK_BUFFER) < budget {
            thinking = Some(if max_tokens > OUTPUT_FALLBACK_BUFFER {
                json!({"type": "enabled", "budget_tokens": max_tokens - OUTPUT_FALLBACK_BUFFER})
            } else {
                json!({"type": "disabled"})
            });
        }
    }

    // 캐시 제어
    let cache_mode = match compat_str(model, "promptCacheMode") {
        Some("none") => "none",
        Some("explicit") => "explicit",
        Some("automatic") => "automatic",
        _ if canonical => "automatic",
        _ if is_claude_family(model) => "explicit",
        _ => "none",
    };
    let long_supported = if canonical {
        compat_bool(model, "supportsLongCacheRetention").unwrap_or(true)
    } else {
        compat_bool(model, "supportsLongCacheRetention") == Some(true)
    };
    // 원본 `getCacheControl`: 보존은 모델 값 → env → `long`. `none`이면 캐시 표지를 달지 않는다.
    let retention = crate::common::resolve_cache_retention(model.cache_retention, gjc_core::CacheRetention::Long);
    // 원본 `getCacheControl(generatedCacheBudget)`: 예산이 0이면 표지를 하나도 달지 않는다.
    let cache_control = if repairs.cache_budget == 0 || cache_mode == "none" || retention == gjc_core::CacheRetention::None {
        None
    } else if long_supported && retention == gjc_core::CacheRetention::Long {
        Some(json!({"type": "ephemeral", "ttl": "1h"}))
    } else {
        Some(json!({"type": "ephemeral"}))
    };

    let system_prompts: Vec<&String> = context.system_prompt.iter().filter(|s| !s.trim().is_empty()).collect();
    let mut system: Vec<Value> = system_prompts.iter().map(|s| json!({"type": "text", "text": s})).collect();
    // 캐시 표지를 붙이기 전의 메시지(청구 해시용).
    let billing_messages = oauth.then(|| messages.clone());
    if let Some(cc) = &cache_control {
        if cache_mode == "automatic" {
            // 원본 `applyPromptCaching`: 시스템 고정 표지는 예산이 둘일 때만 단다(뿌리 표지는 늘 단다).
            if repairs.cache_budget > 1
                && let Some(last) = system.last_mut().and_then(Value::as_object_mut)
            {
                last.insert("cache_control".into(), cc.clone());
            }
        } else if let Some(idx) = messages.iter().rposition(is_human_user_message) {
            // 원본 `applyExplicitPromptCaching`: 앞 assistant의 재사용 표지가 먼저, 예산이 남으면 현재 user 표지.
            let mut remaining = repairs.cache_budget;
            if let Some(prev) = messages.get_mut(..idx).and_then(|s| s.iter_mut().rev().find(|m| m.get("role").and_then(Value::as_str) == Some("assistant")))
                && attach_cache_control(prev, cc)
            {
                remaining -= 1;
            }
            if remaining >= 1
                && let Some(m) = messages.get_mut(idx)
            {
                attach_cache_control(m, cc);
            }
        }
    }

    let mut body = Map::new();
    // 원본 `buildParams`: `params.model = model.id`. 이 전송은 `wireModelId`를 보내지 않는다(anthropic.ts:895 주석).
    body.insert("model".into(), json!(model.id.as_str()));
    body.insert("messages".into(), Value::Array(messages));
    body.insert("max_tokens".into(), json!(max_tokens));
    body.insert("stream".into(), json!(true));
    // 원본은 `thinkingEnabled`이면 온도를 넣지 않는다(예산이 모자라 생각이 꺼진 경우에도).
    // Opus 4.7+·Haiku 5+는 샘플링 값을 거절하므로 늘 뺀다(`hasAnthropicModelSamplingRestrictions`).
    if let Some(t) = options.temperature
        && thinking_enabled != Some(true)
        && !crate::model_family::has_sampling_restrictions(&model.id)
    {
        body.insert("temperature".into(), json!(t));
    }
    // 원본 `if (context.tools)`: 빈 목록도 `tools: []`로 보낸다.
    if context.tools.is_some() {
        let eager = compat_bool(model, "supportsEagerToolInputStreaming").unwrap_or(true);
        // OAuth 표면은 strict 도구를 잘못 다룬다(원본 주석): OAuth 요청은 strict를 끈다.
        let disable_strict = repairs.disable_strict || env_flag(&["GJC_NO_STRICT", "PI_NO_STRICT"]) || oauth || model.provider == "github-copilot";
        let tools: Vec<Value> = context
            .tool_list()
            .iter()
            .zip(tool_schema_plans(context.tool_list(), disable_strict))
            .map(|(t, (schema, strict))| {
                let mut o = Map::new();
                o.insert("name".into(), json!(if oauth { claude_code::apply_tool_prefix(&t.name) } else { t.name.clone() }));
                o.insert("description".into(), json!(t.description));
                o.insert("input_schema".into(), schema);
                if eager {
                    o.insert("eager_input_streaming".into(), json!(true));
                }
                if strict {
                    o.insert("strict".into(), json!(true));
                }
                Value::Object(o)
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }
    if let Some(t) = thinking {
        body.insert("thinking".into(), t);
    }
    if let Some(o) = output_config {
        body.insert("output_config".into(), o);
    }
    // `buildSessionMetadata`(agent-session.ts:2030)가 만드는 값. API 키 요청에서는 세션 id만 든다.
    // OAuth는 `resolveAnthropicMetadataUserId`가 세션 JSON이 아니면 가린 id를 새로 만든다.
    let session_user_id = options.session_id.as_deref().filter(|s| !s.is_empty()).map(|id| json!({"session_id": id}).to_string());
    if let Some(user_id) = claude_code::metadata_user_id(session_user_id.as_deref(), oauth) {
        body.insert("metadata".into(), json!({"user_id": user_id}));
    }
    // 원본: `priority`면 `speed: "fast"`. 이 세션에서 서버가 이미 거절했으면(`fastModeDisabled`) 빼고 보낸다.
    if wants_priority && !repairs.drop_fast && !options.provider_state.as_ref().is_some_and(|s| s.fast_mode_disabled(&model.provider)) {
        body.insert("speed".into(), json!("fast"));
    }
    if let Some(choice) = tool_choice {
        body.insert("tool_choice".into(), anthropic_tool_choice(choice, oauth));
    }
    // 원본 `buildAnthropicSystemBlocks(includeClaudeCodeInstruction)`: claude-3-5-haiku가 아닌 OAuth 요청은 청구 머리말과 지시문을 시스템 맨 앞에 둔다.
    // 해시 본문은 캐시 표지 전의 `params`에 시스템 문자열 배열을 얹은 것이다.
    if let Some(billing_messages) = billing_messages
        && !model.id.starts_with("claude-3-5-haiku")
        && !system_prompts.iter().any(|p| p.contains(claude_code::BILLING_HEADER_PREFIX))
    {
        let mut payload = Map::new();
        for (k, v) in &body {
            let v = match k.as_str() {
                "messages" => Value::Array(billing_messages.clone()),
                "max_tokens" => json!(billing_max_tokens),
                "thinking" => billing_thinking.clone().unwrap_or_else(|| v.clone()),
                _ => v.clone(),
            };
            payload.insert(k.clone(), v);
        }
        if !system_prompts.is_empty() {
            payload.insert("system".into(), json!(system_prompts));
        }
        let mut blocks = vec![
            json!({"type": "text", "text": claude_code::billing_header(&Value::Object(payload))}),
            json!({"type": "text", "text": claude_code::SYSTEM_INSTRUCTION}),
        ];
        if system.is_empty()
            && let (Some(cc), "automatic") = (&cache_control, cache_mode)
            && let Some(last) = blocks.last_mut().and_then(Value::as_object_mut)
        {
            last.insert("cache_control".into(), cc.clone());
        }
        blocks.append(&mut system);
        system = blocks;
    }
    if !system.is_empty() {
        body.insert("system".into(), Value::Array(system));
    }
    if let (Some(cc), "automatic") = (&cache_control, cache_mode) {
        body.insert("cache_control".into(), cc.clone());
    }
    let mut body = Value::Object(body);
    omit_images(&mut body, &repairs.omitted_images);
    if let Some(text) = &repairs.cpa_steering {
        append_cpa_steering(&mut body, text);
    }
    RequestParts { url, headers, body }
}

fn map_stop_reason(reason: &str) -> Result<StopReason, String> {
    Ok(match reason {
        "end_turn" | "pause_turn" | "stop_sequence" => StopReason::Stop,
        "max_tokens" => StopReason::Length,
        "tool_use" => StopReason::ToolUse,
        "refusal" | "sensitive" => StopReason::Error,
        other => return Err(format!("Unhandled stop reason: {other}")),
    })
}

#[derive(Debug)]
enum SlotKind {
    Text,
    Thinking,
    Tool { partial: String },
    Redacted,
    Ignored,
}

#[derive(Debug)]
struct Slot {
    index: u64,
    content_idx: usize,
    kind: SlotKind,
    open: bool,
}

/// 원본 `createAnthropicStreamEnvelopeError`의 접두어. 세션 재시도와 스트림 재시도가 이 문구로 판정한다.
pub(crate) const ENVELOPE_ERROR_PREFIX: &str = "Anthropic stream envelope error:";

/// JS 템플릿 문자열에 넣었을 때의 `String(value)`(없으면 `undefined`).
fn js_string(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Object(_)) => "[object Object]".into(),
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| match x {
                Value::Null => String::new(),
                other => js_string(Some(other)),
            })
            .collect::<Vec<_>>()
            .join(","),
    }
}

/// 원본 `parseJsonWithRepair`: 그대로 읽고, 실패하면 `repairJson`으로 고친 본문을 다시 읽는다. 고칠 것이 없으면 처음 오류를,
/// 고쳤으면 고친 본문의 오류를 낸다(JSC `JSON.parse` 문구).
fn parse_event_json(data: &str) -> Result<Value, String> {
    let fail = |text: &str| crate::jsc_json::parse_error(text).unwrap_or_else(|| format!("Could not parse message into JSON:{text}"));
    if let Ok(v) = serde_json::from_str(data) {
        return Ok(v);
    }
    match crate::jsc_json::repair_json(data) {
        Some(fixed) => serde_json::from_str(&fixed).map_err(|_| fail(&fixed)),
        None => Err(fail(data)),
    }
}

/// Anthropic SSE → `AssistantMessageEvent` 상태 머신. 순수(네트워크 없음).
pub struct Decoder {
    asm: Assembler,
    model: Model,
    slots: Vec<Slot>,
    seen_message_start: bool,
    /// `message_stop`을 받았다(원본 `sawMessageStop`). 끝내기는 스트림 끝(EOF)까지 미루고, 그 사이 메시지
    /// 이벤트가 더 오면 봉투 오류다.
    seen_message_stop: bool,
    /// 안전 정지(refusal·sensitive)를 받았다(원본 `sawProviderSafetyStop`): 뒤 이벤트는 `message_stop`만 본다.
    saw_safety_stop: bool,
    /// OAuth 요청이면 도구 이름의 `proxy_` 접두를 떼어 낸다(원본 `stripClaudeToolPrefix`).
    oauth: bool,
    /// 요청 본문의 `thinking.display`가 `"summarized"`인가(원본 `summarizedThinking`, `anthropic.ts:2507`).
    /// 그러면 사고 글을 `reasoning_summary_*`로 내고 블록에 `summaryText`·`provenance: "summary"`를 단다.
    summarized: bool,
}

fn n(v: &Value) -> Option<u64> {
    v.as_u64()
}

/// 원본 `applyAnthropicUsageExtras`: 캐시 쓰기 TTL 내역(`cache_creation`)과 서버 도구 호출 수(`server_tool_use`)를 담는다.
/// 0보다 큰 값이 하나라도 보고됐을 때만 바꾸므로, 이것을 빼먹은 `message_delta`가 `message_start`의 내역을 지우지 않는다.
fn apply_usage_extras(u: &mut gjc_core::Usage, usage: &Value) {
    let get = |o: &Value, k: &str| o.get(k).and_then(n).unwrap_or(0);
    if let Some(c) = usage.get("cache_creation").filter(|v| v.is_object()) {
        let (m5, h1) = (get(c, "ephemeral_5m_input_tokens"), get(c, "ephemeral_1h_input_tokens"));
        if m5 > 0 || h1 > 0 {
            u.cttl = Some(gjc_core::CacheTtl { ephemeral_5m: (m5 > 0).then_some(m5), ephemeral_1h: (h1 > 0).then_some(h1) });
        }
    }
    if let Some(t) = usage.get("server_tool_use").filter(|v| v.is_object()) {
        let (search, fetch) = (get(t, "web_search_requests"), get(t, "web_fetch_requests"));
        if search > 0 || fetch > 0 {
            u.server = Some(gjc_core::ServerToolUse { web_search: (search > 0).then_some(search), web_fetch: (fetch > 0).then_some(fetch) });
        }
    }
}

impl Decoder {
    pub fn new(model: &Model) -> Self {
        Self { asm: Assembler::new(model), model: model.clone(), slots: Vec::new(), seen_message_start: false, seen_message_stop: false, saw_safety_stop: false, oauth: false, summarized: false }
    }

    /// 요청과 같은 OAuth 판정(`model.isOAuth` 또는 `sk-ant-oat` 토큰)으로 만든다.
    pub fn for_request(model: &Model, options: &StreamOptions) -> Self {
        let mut d = Self::new(model);
        d.oauth = model.is_oauth || options.api_key.as_deref().is_some_and(|k| !k.is_empty() && k.contains("sk-ant-oat"));
        d
    }

    /// 보낸 요청 본문에서 요약 사고 여부를 읽는다.
    pub fn with_request_body(mut self, body: &Value) -> Self {
        self.summarized = body.pointer("/thinking/display").and_then(Value::as_str) == Some("summarized");
        self
    }

    /// 원본 `output.disabledFeatures = [..., "priority"]`: fast 모드를 빼고 보낸 응답이라고 표시한다(세션이 한 번 경고한다).
    pub fn mark_priority_disabled(&mut self) {
        self.asm.msg.extra.insert("disabledFeatures".into(), json!(["priority"]));
    }

    /// SSE 이벤트 하나를 처리한다. 종결 이후의 이벤트는 무시한다.
    pub fn on_event(&mut self, sse: &SseEvent) -> Vec<E> {
        let mut out = Vec::new();
        if self.asm.is_terminal() {
            return out;
        }
        self.asm.ensure_start(&mut out);
        if let Err(f) = self.handle(sse, &mut out) {
            self.abort_open_tool_calls();
            self.asm.fail(&mut out, f);
        }
        out
    }

    /// 스트림이 끝났을 때(EOF) 호출한다. 종결 신호 없이 끝났다면 오류로 닫는다.
    pub fn finish(&mut self) -> Vec<E> {
        if self.asm.is_terminal() {
            return Vec::new();
        }
        // 원본: `message_stop` 뒤 스트림이 끝나야 메시지를 닫는다.
        if self.seen_message_stop {
            let mut out = Vec::new();
            self.abort_open_tool_calls();
            self.asm.done(&mut out);
            return out;
        }
        // message_start를 받았으면 원본 `iterateAnthropicEvents`가 먼저 "message_stop 전에 끝남"을 던진다.
        let msg = if self.seen_message_start {
            format!("{ENVELOPE_ERROR_PREFIX} stream ended before message_stop")
        } else {
            format!("{ENVELOPE_ERROR_PREFIX} stream ended before message_start")
        };
        self.fail(Failure::interrupted(msg))
    }

    /// 디코더 밖의 사유(HTTP 오류, 취소, 타임아웃)로 스트림을 끝낸다.
    pub fn fail(&mut self, f: Failure) -> Vec<E> {
        let mut out = Vec::new();
        if self.asm.is_terminal() {
            return out;
        }
        self.asm.ensure_start(&mut out);
        self.abort_open_tool_calls();
        self.asm.fail(&mut out, f);
        out
    }

    /// 지금까지 쌓인 부분 메시지.
    pub fn partial(&self) -> &AssistantMessage {
        &self.asm.msg
    }

    fn abort_open_tool_calls(&mut self) {
        for slot in &mut self.slots {
            if let (true, SlotKind::Tool { partial }) = (slot.open, &slot.kind) {
                if let Some(AssistantContent::ToolCall(tc)) = self.asm.msg.content.get_mut(slot.content_idx) {
                    let ta = if partial.trim().is_empty() {
                        crate::partial_json::ToolArgs { arguments: tc.arguments.clone(), incomplete: Some("truncated") }
                    } else {
                        let mut ta = finalize_tool_arguments(partial);
                        ta.incomplete = Some(ta.incomplete.unwrap_or("truncated"));
                        ta
                    };
                    tc.arguments = ta.arguments;
                    tc.incomplete_arguments = Some(true);
                    tc.incomplete_arguments_reason = ta.incomplete.map(str::to_string);
                    if !partial.trim().is_empty() {
                        capture_unicode_escape_evidence(tc, partial);
                    }
                }
                slot.open = false;
            }
        }
    }

    fn slot_pos(&self, index: u64) -> Option<usize> {
        self.slots.iter().position(|s| s.index == index)
    }

    fn apply_usage(&mut self, usage: &Value, overwrite_only_present: bool) {
        let u = &mut self.asm.msg.usage;
        let pairs: [(&str, &mut u64); 4] = [
            ("input_tokens", &mut u.input),
            ("output_tokens", &mut u.output),
            ("cache_read_input_tokens", &mut u.cache_read),
            ("cache_creation_input_tokens", &mut u.cache_write),
        ];
        for (key, slot) in pairs {
            let v = usage.get(key);
            if overwrite_only_present {
                if let Some(x) = v.filter(|v| !v.is_null()).and_then(n) {
                    *slot = x;
                }
            } else {
                *slot = v.and_then(n).unwrap_or(0);
            }
        }
        apply_usage_extras(u, usage);
        u.total_tokens = u.input + u.output + u.cache_read + u.cache_write;
        calculate_cost(&self.model, &mut self.asm.msg.usage);
    }

    fn handle(&mut self, sse: &SseEvent, out: &mut Vec<E>) -> Result<(), Failure> {
        if sse.event.as_deref() == Some("ping") {
            return Ok(());
        }
        if sse.event.as_deref() == Some("error") {
            return Err(error_event_failure(&sse.data));
        }
        // 원본 `iterateAnthropicEvents`: 이름이 메시지 이벤트인 것만 읽고 나머지(이름 없는 이벤트 포함)는 버린다.
        const MESSAGE_EVENTS: [&str; 6] =
            ["message_start", "message_delta", "message_stop", "content_block_start", "content_block_delta", "content_block_stop"];
        let Some(name) = sse.event.as_deref().filter(|n| MESSAGE_EVENTS.contains(n)) else {
            return Ok(());
        };
        let v = parse_event_json(&sse.data).map_err(|msg| {
            Failure::error(format!(
                "Could not parse Anthropic SSE event {name}: {msg}; data={}; raw={}",
                sse.data,
                sse.raw.join("\\n")
            ))
        })?;
        // 본문 type이 "error"여도 원본은 오류로 보지 않는다(`event: error`만 오류 이벤트다).
        let ty = v.get("type").and_then(Value::as_str).unwrap_or("");
        // 원본 스트림 루프: 본문 type ping은 감시용이라 넘기고, `message_stop` 뒤에 온 이벤트는 봉투 오류,
        // 안전 정지 뒤에는 `message_stop`만 받아 둔다.
        if ty == "ping" {
            return Ok(());
        }
        if self.seen_message_stop {
            return Err(Failure::error(format!("{ENVELOPE_ERROR_PREFIX} received event after message_stop")));
        }
        if self.saw_safety_stop {
            self.seen_message_stop |= ty == "message_stop";
            return Ok(());
        }
        // 원본 `shouldIgnoreAnthropicPreambleEvent`: message_start 전에는 문자열 type 중 ping·모르는 것만 넘기고,
        // 메시지 이벤트 type이나 문자열이 아닌 type(없으면 `undefined`)은 envelope 오류다.
        if !self.seen_message_start && ty != "message_start" {
            let pre = MESSAGE_EVENTS.contains(&ty);
            match v.get("type") {
                Some(Value::String(_)) if !pre => return Ok(()),
                t => {
                    return Err(Failure::error(format!("{ENVELOPE_ERROR_PREFIX} received {} before message_start", js_string(t))));
                }
            }
        }
        match ty {
            "ping" => return Ok(()),
            "message_start" | "message_delta" | "message_stop" | "content_block_start" | "content_block_delta"
            | "content_block_stop" => {}
            _ => return Ok(()),
        }
        match ty {
            "message_start" => {
                if !self.seen_message_start {
                    self.seen_message_start = true;
                    if let Some(id) = v.pointer("/message/id").and_then(Value::as_str) {
                        self.asm.msg.response_id = Some(id.to_string());
                    }
                    if let Some(u) = v.pointer("/message/usage") {
                        let u = u.clone();
                        self.apply_usage(&u, false);
                    }
                }
            }
            "content_block_start" => self.block_start(&v, out)?,
            "content_block_delta" => self.block_delta(&v, out)?,
            "content_block_stop" => self.block_stop(&v, out)?,
            "message_delta" => self.message_delta(&v)?,
            _ => {
                // message_stop: 닫기는 `finish`(EOF)에서 한다.
                self.seen_message_stop = true;
            }
        }
        Ok(())
    }

    fn push_block(&mut self, index: u64, block: AssistantContent, kind: SlotKind) -> Result<usize, Failure> {
        if self.slots.iter().any(|s| s.index == index && s.open) {
            // 활성 인덱스 재사용: 두 도구 블록은 모호하다.
            for s in &self.slots {
                if s.index == index
                    && let Some(AssistantContent::ToolCall(tc)) = self.asm.msg.content.get_mut(s.content_idx) {
                        tc.incomplete_arguments = Some(true);
                        tc.incomplete_arguments_reason = Some("ambiguous".into());
                    }
            }
            return Err(Failure::error("Anthropic stream reused an active content block index"));
        }
        let content_idx = self.asm.msg.content.len();
        self.asm.msg.content.push(block);
        self.slots.retain(|s| s.index != index);
        self.slots.push(Slot { index, content_idx, kind, open: true });
        self.asm.mark_first_token();
        Ok(content_idx)
    }

    fn block_start(&mut self, v: &Value, out: &mut Vec<E>) -> Result<(), Failure> {
        let index = v.get("index").and_then(n).unwrap_or(0);
        let cb = v.get("content_block").unwrap_or(&Value::Null);
        match cb.get("type").and_then(Value::as_str).unwrap_or("") {
            "text" => {
                let idx = self.push_block(
                    index,
                    AssistantContent::Text(TextContent { text: String::new(), text_signature: None }),
                    SlotKind::Text,
                )?;
                out.push(E::TextStart { content_index: idx, partial: self.asm.msg.snapshot() });
            }
            "thinking" => {
                let idx = self.push_block(
                    index,
                    AssistantContent::Thinking(ThinkingContent { thinking: String::new(), thinking_signature: Some(String::new()), ..Default::default() }),
                    SlotKind::Thinking,
                )?;
                out.push(E::ThinkingStart { content_index: idx, partial: self.asm.msg.snapshot() });
                // 원본 2707줄: 사고 시작을 먼저 내야 Responses SSE 인코더가 요약 시작을 받는다.
                if self.summarized {
                    out.push(E::ReasoningSummaryStart { content_index: idx, partial: self.asm.msg.snapshot() });
                }
            }
            "redacted_thinking" => {
                let data = cb.get("data").and_then(Value::as_str).unwrap_or("").to_string();
                self.push_block(index, AssistantContent::RedactedThinking { data }, SlotKind::Redacted)?;
            }
            "tool_use" => {
                let input = cb.get("input").cloned().unwrap_or_else(|| json!({}));
                if !input.is_object() {
                    return Err(Failure::error("Anthropic tool_use started with non-object arguments"));
                }
                let tc = ToolCall {
                    id: cb.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
                    name: cb.get("name").and_then(Value::as_str).map(|n| if self.oauth { claude_code::strip_tool_prefix(n) } else { n.to_string() }).unwrap_or_default(),
                    arguments: input,
                    ..Default::default()
                };
                let idx = self.push_block(index, AssistantContent::ToolCall(tc), SlotKind::Tool { partial: String::new() })?;
                out.push(E::ToolCallStart { content_index: idx, partial: self.asm.msg.snapshot() });
            }
            _ => {
                // server_tool_use, web_search_tool_result 등: 델타/종료를 무시하도록 자리만 잡는다.
                self.slots.retain(|s| s.index != index);
                self.slots.push(Slot { index, content_idx: usize::MAX, kind: SlotKind::Ignored, open: true });
            }
        }
        Ok(())
    }

    fn block_delta(&mut self, v: &Value, out: &mut Vec<E>) -> Result<(), Failure> {
        let index = v.get("index").and_then(n).unwrap_or(0);
        let Some(pos) = self.slot_pos(index) else { return Ok(()) };
        let delta = v.get("delta").unwrap_or(&Value::Null);
        let dty = delta.get("type").and_then(Value::as_str).unwrap_or("");
        let (content_idx, is_tool, is_text, is_thinking) = match self.slots.get(pos) {
            Some(s) => (
                s.content_idx,
                matches!(s.kind, SlotKind::Tool { .. }),
                matches!(s.kind, SlotKind::Text),
                matches!(s.kind, SlotKind::Thinking),
            ),
            None => return Ok(()),
        };
        match dty {
            "text_delta" if is_text => {
                let text = delta.get("text").and_then(Value::as_str).unwrap_or("");
                if let Some(AssistantContent::Text(t)) = self.asm.msg.content.get_mut(content_idx) {
                    t.text.push_str(text);
                }
                out.push(E::TextDelta { content_index: content_idx, delta: text.to_string(), partial: self.asm.msg.snapshot() });
            }
            "thinking_delta" if is_thinking => {
                let text = delta.get("thinking").and_then(Value::as_str).unwrap_or("");
                if let Some(AssistantContent::Thinking(t)) = self.asm.msg.content.get_mut(content_idx) {
                    t.thinking.push_str(text);
                }
                let partial = self.asm.msg.snapshot();
                out.push(if self.summarized {
                    E::ReasoningSummaryDelta { content_index: content_idx, delta: text.to_string(), partial }
                } else {
                    E::ThinkingDelta { content_index: content_idx, delta: text.to_string(), partial }
                });
            }
            "signature_delta" if is_thinking => {
                let sig = delta.get("signature").and_then(Value::as_str).unwrap_or("");
                if let Some(AssistantContent::Thinking(t)) = self.asm.msg.content.get_mut(content_idx) {
                    t.thinking_signature.get_or_insert_with(String::new).push_str(sig);
                }
            }
            "input_json_delta" if is_tool => {
                let Some(piece) = delta.get("partial_json").and_then(Value::as_str) else {
                    return Err(Failure::error(
                        "Anthropic stream sent a non-string input_json_delta tool-argument increment; failing the turn instead of assembling wrong tool arguments",
                    ));
                };
                if let Some(Slot { kind: SlotKind::Tool { partial }, .. }) = self.slots.get_mut(pos) {
                    partial.push_str(piece);
                    // 원본 `anthropic.ts:2817`: 객체가 아니어도 파싱한 값을 그대로 둔다(실패한 턴의 세션 기록에 남는다).
                    let parsed = parse_streaming_value(partial);
                    if let Some(AssistantContent::ToolCall(tc)) = self.asm.msg.content.get_mut(content_idx) {
                        tc.arguments = parsed;
                    }
                }
                out.push(E::ToolCallDelta { content_index: content_idx, delta: piece.to_string(), partial: self.asm.msg.snapshot() });
            }
            _ => {}
        }
        Ok(())
    }

    fn block_stop(&mut self, v: &Value, out: &mut Vec<E>) -> Result<(), Failure> {
        let index = v.get("index").and_then(n).unwrap_or(0);
        let Some(pos) = self.slot_pos(index) else { return Ok(()) };
        let Some(slot) = self.slots.get_mut(pos) else { return Ok(()) };
        if !slot.open {
            return Ok(());
        }
        slot.open = false;
        let content_idx = slot.content_idx;
        match &slot.kind {
            SlotKind::Text => {
                if let Some(AssistantContent::Text(t)) = self.asm.msg.content.get(content_idx) {
                    let content = t.text.clone();
                    out.push(E::TextEnd { content_index: content_idx, content, partial: self.asm.msg.snapshot() });
                }
            }
            SlotKind::Thinking => {
                if self.summarized
                    && let Some(AssistantContent::Thinking(t)) = self.asm.msg.content.get_mut(content_idx)
                {
                    // 원본 2850줄: 요약 버퍼는 이 블록의 사고 델타를 모은 글이라 블록 글과 같다.
                    let summary = t.thinking.clone();
                    t.summary_text.get_or_insert_with(|| summary.clone());
                    t.provenance.get_or_insert_with(|| "summary".into());
                    out.push(E::ReasoningSummaryEnd { content_index: content_idx, content: summary, partial: self.asm.msg.snapshot() });
                }
                if let Some(AssistantContent::Thinking(t)) = self.asm.msg.content.get(content_idx) {
                    let content = t.thinking.clone();
                    out.push(E::ThinkingEnd { content_index: content_idx, content, partial: self.asm.msg.snapshot() });
                }
            }
            SlotKind::Tool { partial } => {
                let partial = partial.clone();
                let mut final_call = None;
                if let Some(AssistantContent::ToolCall(tc)) = self.asm.msg.content.get_mut(content_idx) {
                    if !partial.trim().is_empty() {
                        // 원본 `anthropic.ts:2878`: 끝난 인자가 객체가 아니면(문자열·배열·null) 턴을 오류로 끝낸다.
                        if !parse_streaming_value(&partial).is_object() {
                            return Err(Failure::error("Anthropic tool_use completed with non-object arguments"));
                        }
                        let ta = finalize_tool_arguments(&partial);
                        tc.arguments = ta.arguments;
                        if let Some(r) = ta.incomplete {
                            tc.incomplete_arguments = Some(true);
                            tc.incomplete_arguments_reason = Some(r.to_string());
                        }
                        capture_unicode_escape_evidence(tc, &partial);
                    }
                    final_call = Some(tc.clone());
                }
                if let Some(tool_call) = final_call {
                    out.push(E::ToolCallEnd { content_index: content_idx, tool_call, partial: self.asm.msg.snapshot() });
                }
            }
            SlotKind::Redacted | SlotKind::Ignored => {}
        }
        Ok(())
    }

    fn message_delta(&mut self, v: &Value) -> Result<(), Failure> {
        let delta = v.get("delta").unwrap_or(&Value::Null);
        if let Some(raw) = delta.get("stop_reason").and_then(Value::as_str) {
            self.asm.msg.stop_reason = map_stop_reason(raw).map_err(Failure::error)?;
            let details = delta.get("stop_details").filter(|d| d.is_object());
            let details_type = details.and_then(|d| d.get("type")).and_then(Value::as_str);
            let safety = matches!(raw, "refusal" | "sensitive") || matches!(details_type, Some("refusal") | Some("sensitive"));
            if safety {
                self.saw_safety_stop = true;
                self.asm.msg.stop_reason = StopReason::Error;
                // 어댑터 권한 없는 호출의 안전 정지(원본 `anthropic.ts:2931`): 오류 전송 사실이 남는다.
                self.asm.msg.extra.insert("transportFailure".into(), json!({"kind": "transport", "status": 500, "providerCode": "untrusted_safety_stop"}));
                if details_type == Some("refusal") {
                    let d = details.unwrap_or(&Value::Null);
                    let explanation = d.get("explanation").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
                    let label = match d.get("category").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        Some(c) => format!("Refusal ({c})"),
                        None => "Refusal".to_string(),
                    };
                    self.asm.msg.error_message = Some(match explanation {
                        Some(e) => format!("{label}: {e}"),
                        None => label,
                    });
                } else if self.asm.msg.error_message.is_none() {
                    self.asm.msg.error_message = Some(
                        if raw == "refusal" { "Refusal (no details provided)" } else { "Content flagged by safety filters" }.to_string(),
                    );
                }
            }
        }
        if let Some(u) = v.get("usage") {
            let u = u.clone();
            self.apply_usage(&u, true);
        }
        Ok(())
    }
}

fn error_event_failure(data: &str) -> Failure {
    let mut f = Failure::error(data);
    if let Ok(v) = serde_json::from_str::<Value>(data)
        && let Some(t) = v.pointer("/error/type").and_then(Value::as_str) {
        // 원본은 `error` SSE 이벤트를 `new Error(data)` + `providerDiagnostic`로만 던진다(typed transportFailure 사실은 없다).
        f.provider_diagnostic = crate::provider_diagnostic(None, Some(t));
    }
    f
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sse::SseParser;
    use crate::testutil::{check_invariants, model};
    use gjc_core::{Api, ImageContent, ThinkingConfig, ToolSpec};

    fn m() -> Model {
        let mut m = model(Api::AnthropicMessages, "anthropic", "claude-sonnet-4-5");
        m.base_url = "https://api.anthropic.com/v1/".into();
        m
    }

    fn tool(name: &str) -> ToolSpec {
        ToolSpec { name: name.into(), description: format!("{name} 도구"), parameters: json!({"type":"object","properties":{"path":{"type":"string"}}}), ..Default::default() }
    }

    fn tool_call(id: &str, args: Value) -> AssistantContent {
        AssistantContent::ToolCall(ToolCall { id: id.into(), name: "read".into(), arguments: args, ..Default::default() })
    }

    fn tool_result(id: &str, text: &str) -> Message {
        Message::ToolResult(ToolResultMessage {
            tool_call_id: id.into(),
            tool_name: "read".into(),
            content: vec![UserContentBlock::text(text)],
            details: None,
            is_error: false,
            timestamp: 3,
        })
    }

    #[test]
    fn 사용량_부가_정보는_보고된_양수만_덮어쓴다() {
        let mut u = gjc_core::Usage::default();
        apply_usage_extras(&mut u, &json!({"cache_creation": {"ephemeral_5m_input_tokens": 40, "ephemeral_1h_input_tokens": 0}, "server_tool_use": {"web_search_requests": 2}}));
        assert_eq!(u.cttl, Some(gjc_core::CacheTtl { ephemeral_5m: Some(40), ephemeral_1h: None }));
        assert_eq!(u.server, Some(gjc_core::ServerToolUse { web_search: Some(2), web_fetch: None }));
        // 0만 담긴 내역이나 빠진 항목은 앞선 값을 지우지 않는다.
        apply_usage_extras(&mut u, &json!({"cache_creation": {"ephemeral_5m_input_tokens": 0}, "server_tool_use": null}));
        assert_eq!(u.cttl.and_then(|t| t.ephemeral_5m), Some(40));
        assert_eq!(serde_json::to_value(&u).unwrap()["cttl"], json!({"ephemeral5m": 40}));
        assert_eq!(serde_json::to_value(&u).unwrap()["server"], json!({"webSearch": 2}));
    }

    #[test]
    fn base_url_normalization() {
        assert_eq!(normalize_base_url(" https://x.dev/v1/ "), "https://x.dev");
        assert_eq!(normalize_base_url("https://x.dev//"), "https://x.dev");
        assert_eq!(normalize_base_url(""), DEFAULT_BASE_URL);
    }

    #[test]
    fn request_core_fields_headers_and_tool_result_grouping() {
        let model = m();
        let mut a = AssistantMessage::empty("anthropic-messages", "anthropic", "claude-sonnet-4-5");
        a.content = vec![tool_call("toolu_1", json!({"path": "a"})), tool_call("toolu_2", json!({"path": "b"}))];
        a.stop_reason = StopReason::ToolUse;
        let ctx = Context {
            system_prompt: vec!["첫째 시스템".into(), "둘째 시스템".into()],
            messages: vec![Message::user_text("읽어줘"), Message::Assistant(a), tool_result("toolu_1", "A"), tool_result("toolu_2", "B")],
            tools: Some(vec![tool("read")]),
        };
        let opts = StreamOptions { api_key: Some("sk-ant-api-123".into()), ..Default::default() };
        let r = build_request(&model, &ctx, &opts);
        assert_eq!(r.url, "https://api.anthropic.com/v1/messages");
        assert_eq!(r.header("x-api-key"), Some("sk-ant-api-123"));
        assert_eq!(r.header("anthropic-version"), Some("2023-06-01"));
        assert_eq!(r.header("accept"), Some("text/event-stream"));
        assert!(r.header("anthropic-beta").is_some_and(|b| b.contains("prompt-caching-scope-2026-01-05") && b.contains("interleaved-thinking")));
        assert!(r.header("authorization").is_none());
        let b = &r.body;
        assert_eq!(b["model"], "claude-sonnet-4-5");
        assert_eq!(b["stream"], true);
        assert_eq!(b["max_tokens"], 32000);
        assert_eq!(b["system"][0]["text"], "첫째 시스템");
        assert_eq!(b["system"][1]["text"], "둘째 시스템");
        assert_eq!(b["system"][1]["cache_control"], json!({"type": "ephemeral", "ttl": "1h"}), "automatic 모드는 마지막 system에 부착");
        assert_eq!(b["cache_control"]["type"], "ephemeral");
        assert_eq!(b["tools"][0]["name"], "read");
        assert_eq!(b["tools"][0]["input_schema"]["type"], "object");
        assert_eq!(b["tools"][0]["eager_input_streaming"], true);
        let msgs = b["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3, "user, assistant, tool_result 묶음");
        assert_eq!(msgs[1]["content"][1]["type"], "tool_use");
        assert_eq!(msgs[2]["role"], "user");
        let results = msgs[2]["content"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["tool_use_id"], "toolu_1");
        assert_eq!(results[0]["content"], "A");
        assert_eq!(results[1]["is_error"], false);
        assert!(b.get("thinking").is_none() && b.get("temperature").is_none());
    }

    #[test]
    fn non_canonical_host_uses_bearer_and_explicit_cache_on_claude() {
        let mut model = m();
        model.base_url = "https://proxy.example.com".into();
        let ctx = Context { system_prompt: vec!["s".into()], messages: vec![Message::user_text("hi")], tools: None };
        let opts = StreamOptions { api_key: Some("k".into()), headers: [("X-Extra".to_string(), "1".to_string())].into(), ..Default::default() };
        let r = build_request(&model, &ctx, &opts);
        assert_eq!(r.header("authorization"), Some("Bearer k"));
        assert_eq!(r.header("x-api-key"), Some("k"), "원본은 SDK가 붙이는 X-Api-Key도 함께 보낸다(실측)");
        let mut jetbrains = model.clone();
        jetbrains.provider = "jetbrains-junie".into();
        let j = build_request(&jetbrains, &ctx, &opts);
        assert_eq!(j.header("authorization"), Some("Bearer k"));
        assert!(j.header("x-api-key").is_none(), "JetBrains는 X-Api-Key가 있으면 거절한다");
        assert_eq!(r.header("x-extra"), Some("1"));
        assert!(r.body.get("cache_control").is_none());
        // 비표준 호스트는 1h ttl 지원을 명시하지 않으면 ttl 없음
        let content = &r.body["messages"][0]["content"];
        assert_eq!(content[0]["text"], "hi");
        assert_eq!(content[0]["cache_control"], json!({"type": "ephemeral"}));
    }

    #[test]
    fn api_key_branch_drops_enforced_model_headers_and_honours_cache_retention() {
        // 원본 `buildAnthropicHeaders`는 OAuth가 아니어도 모델 머리글의 강제 키(Authorization 등)를 버린다(실측: models.yml
        // 모델 `headers.authorization`이 있어도 `Bearer <키>`가 나간다).
        let mut model = m();
        model.base_url = "http://127.0.0.1:9".into();
        model.headers.insert("authorization".into(), "Bearer mine".into());
        model.headers.insert("User-Agent".into(), "my-agent/1".into());
        model.headers.insert("X-Keep".into(), "1".into());
        let ctx = Context { system_prompt: vec![], messages: vec![Message::user_text("hi")], tools: None };
        let opts = StreamOptions { api_key: Some("k".into()), ..Default::default() };
        let r = build_request(&model, &ctx, &opts);
        assert_eq!(r.header("authorization"), Some("Bearer k"));
        assert_eq!(r.header("x-keep"), Some("1"));
        assert_eq!(r.header("user-agent"), Some("my-agent/1"), "비 Anthropic 끝점은 들어온 UA를 쓴다");
        // cacheRetention: none은 캐시 표지를 달지 않고, short는 1h 지원이 있어도 ttl을 붙이지 않는다.
        model.compat = json!({"supportsLongCacheRetention": true});
        model.cache_retention = Some(gjc_core::CacheRetention::None);
        assert!(!build_request(&model, &ctx, &opts).body.to_string().contains("cache_control"));
        model.cache_retention = Some(gjc_core::CacheRetention::Short);
        let short = build_request(&model, &ctx, &opts).body.to_string();
        assert!(short.contains("cache_control") && !short.contains("\"ttl\""));
        model.cache_retention = Some(gjc_core::CacheRetention::Long);
        assert!(build_request(&model, &ctx, &opts).body.to_string().contains("\"ttl\":\"1h\""));
    }

    #[test]
    fn oauth_models_send_only_bearer() {
        // `auth`를 안 적은 anthropic-messages 사용자 끝점(is_oauth)·`sk-ant-oat` 토큰은 SDK에 키를 넘기지 않아
        // `X-Api-Key` 없이 `Authorization: Bearer`만 나간다(원본 실측).
        let ctx = Context { system_prompt: vec![], messages: vec![Message::user_text("hi")], tools: None };
        let mut oauth = m();
        oauth.is_oauth = true;
        oauth.base_url = "http://127.0.0.1:9".into();
        let opts = StreamOptions { api_key: Some("lit".into()), ..Default::default() };
        let r = build_request(&oauth, &ctx, &opts);
        assert_eq!(r.header("authorization"), Some("Bearer lit"));
        assert!(r.header("x-api-key").is_none());
        let mut keyed = m();
        keyed.base_url = "https://api.anthropic.com".into();
        let r2 = build_request(&keyed, &ctx, &StreamOptions { api_key: Some("sk-ant-oat01-x".into()), ..Default::default() });
        assert_eq!(r2.header("authorization"), Some("Bearer sk-ant-oat01-x"));
        assert!(r2.header("x-api-key").is_none());
    }

    #[test]
    fn oauth_요청은_claude_code처럼_꾸민다() {
        let mut a = AssistantMessage::empty("anthropic-messages", "anthropic", "claude-sonnet-4-5");
        a.content = vec![tool_call("toolu_1", json!({"path": "a"}))];
        a.stop_reason = StopReason::ToolUse;
        let ctx = Context {
            system_prompt: vec!["시스템".into()],
            messages: vec![Message::user_text("읽어줘"), Message::Assistant(a), tool_result("toolu_1", "A")],
            tools: Some(vec![tool("read")]),
        };
        let mut model = m();
        model.headers.insert("X-Custom".into(), "1".into());
        model.headers.insert("Anthropic-Beta".into(), "bogus".into());
        let opts = StreamOptions { api_key: Some("sk-ant-oat01-x".into()), session_id: Some("sid".into()), ..Default::default() };
        let r = build_request(&model, &ctx, &opts);
        assert_eq!(r.header("x-app"), Some("cli"));
        assert_eq!(r.header("x-custom"), Some("1"), "강제 키가 아닌 머리글은 남는다");
        assert!(r.header("anthropic-beta").is_some_and(|b| b.starts_with("claude-code-20250219,oauth-2025-04-20,")));
        assert!(r.header("user-agent").is_some_and(|ua| ua.starts_with("claude-cli/") && ua.ends_with(" (external, cli)")));
        assert_eq!(r.header("x-stainless-timeout"), Some("600"));
        let b = &r.body;
        assert_eq!(b["tools"][0]["name"], "proxy_read");
        assert!(b["tools"][0].get("strict").is_none());
        assert_eq!(b["messages"][1]["content"][0]["name"], "proxy_read");
        let system = b["system"].as_array().unwrap();
        assert_eq!(system.len(), 3);
        assert!(system[0]["text"].as_str().unwrap().starts_with("x-anthropic-billing-header: cc_version="));
        assert_eq!(system[1]["text"], claude_code::SYSTEM_INSTRUCTION);
        assert_eq!(system[2]["text"], "시스템");
        assert_eq!(b["metadata"]["user_id"], r#"{"session_id":"sid"}"#);
        // claude-3-5-haiku는 지시문을 넣지 않는다.
        let mut haiku = m();
        haiku.id = "claude-3-5-haiku-latest".into();
        let r = build_request(&haiku, &ctx, &opts);
        assert_eq!(r.body["system"].as_array().unwrap().len(), 1);
        // 세션 id가 없으면 가린 사용자 id를 만든다.
        let r = build_request(&model, &ctx, &StreamOptions { api_key: Some("sk-ant-oat01-x".into()), ..Default::default() });
        assert!(r.body["metadata"]["user_id"].as_str().is_some_and(|id| id.starts_with("user_")));
        // API 키 요청은 그대로다.
        let r = build_request(&model, &ctx, &StreamOptions { api_key: Some("sk-ant-api-1".into()), ..Default::default() });
        assert_eq!(r.body["tools"][0]["name"], "read");
        assert!(r.header("x-app").is_none());
    }

    #[test]
    fn oauth_디코더는_도구_이름_접두를_뗀다() {
        let model = m();
        let opts = StreamOptions { api_key: Some("sk-ant-oat01-x".into()), ..Default::default() };
        let mut dec = Decoder::for_request(&model, &opts);
        let mut events = feed(&mut dec, &RECORDING.replace(r#""name":"read""#, r#""name":"proxy_read""#));
        events.extend(dec.finish());
        let msg = check_invariants(&events);
        assert!(msg.tool_calls().all(|c| c.name == "read"));
    }

    #[test]
    fn thinking_budget_and_max_tokens_adjustment() {
        let model = m();
        let ctx = Context { system_prompt: vec![], messages: vec![Message::user_text("hi")], tools: None };
        let opts = StreamOptions { reasoning: Some(Effort::Medium), temperature: Some(0.5), ..Default::default() };
        let b = build_request(&model, &ctx, &opts).body;
        assert_eq!(b["thinking"], json!({"type": "enabled", "budget_tokens": 8192, "display": "summarized"}));
        assert!(b.get("temperature").is_none(), "thinking이 켜지면 temperature 제거");
        assert!(b.get("output_config").is_none());
        // max_tokens가 예산+4000보다 작으면 올린다
        let opts = StreamOptions { reasoning: Some(Effort::High), max_tokens: Some(5000), ..Default::default() };
        let b = build_request(&model, &ctx, &opts).body;
        assert_eq!(b["max_tokens"], 16384 + 4000);
        // 모델 상한이 낮으면 예산을 줄인다
        let mut small = m();
        small.max_tokens = 6000;
        let b = build_request(&small, &ctx, &StreamOptions { reasoning: Some(Effort::High), ..Default::default() }).body;
        assert_eq!(b["max_tokens"], 6000);
        assert_eq!(b["thinking"], json!({"type": "enabled", "budget_tokens": 2000}), "줄인 예산에는 display가 없다(원본 실측)");
        // 출력 여유분을 빼고 남는 예산이 없으면 생각을 끈다고 적어 보낸다
        small.max_tokens = 3000;
        let opts_low = StreamOptions { reasoning: Some(Effort::Low), temperature: Some(0.5), ..Default::default() };
        let b = build_request(&small, &ctx, &opts_low).body;
        assert_eq!(b["thinking"], json!({"type": "disabled"}));
        assert!(b.get("temperature").is_none(), "생각을 요청한 요청에는 온도를 넣지 않는다");
        // 모델 상한을 모르면(0) 예산에 맞춰 올린다
        let mut unknown = m();
        unknown.max_tokens = 0;
        let b = build_request(&unknown, &ctx, &StreamOptions { reasoning: Some(Effort::Low), max_tokens: Some(1000), ..Default::default() }).body;
        assert_eq!(b["max_tokens"], 4096 + 4000);
        assert_eq!(b["thinking"], json!({"type": "enabled", "budget_tokens": 4096, "display": "summarized"}));
        // reasoning을 지원하지 않는 모델은 옵션이 있어도 무시
        let mut plain = m();
        plain.reasoning = false;
        let b = build_request(&plain, &ctx, &opts).body;
        assert!(b.get("thinking").is_none());
    }

    #[test]
    fn 세션_id가_있으면_metadata에_넣고_도구_스키마를_anthropic용으로_바꾼다() {
        let mut model = m();
        model.base_url = "http://127.0.0.1:18767".into();
        let find = ToolSpec {
            name: "find".into(),
            description: "찾기".into(),
            parameters: json!({"type": "object", "properties": {"paths": {"type": "array", "minItems": 1, "items": {"type": "string"}}, "timeout": {"default": 5, "description": "초", "type": "number", "minimum": 0.5}}, "required": ["paths"], "additionalProperties": false}),
            ..Default::default()
        };
        let ctx = Context { system_prompt: vec!["s".into()], messages: vec![Message::user_text("hi")], tools: Some(vec![find, tool("read")]) };
        let opts = StreamOptions { api_key: Some("k".into()), session_id: Some("01a1cd37-f9b4-756f-91e0-333a70e437ed".into()), ..Default::default() };
        let b = build_request(&model, &ctx, &opts).body;
        assert_eq!(b["metadata"], json!({"user_id": "{\"session_id\":\"01a1cd37-f9b4-756f-91e0-333a70e437ed\"}"}));
        assert_eq!(b["tools"][0]["strict"], true, "find는 닫힌 객체라 strict");
        assert_eq!(b["tools"][0]["input_schema"]["properties"]["timeout"], json!({"default": 5, "description": "초\n\n{minimum: 0.5}", "type": "number"}));
        assert!(b["tools"][1].get("strict").is_none(), "read는 strict 허용 목록에 없다");
        let keys: Vec<&str> = b.as_object().map(|o| o.keys().map(String::as_str).collect()).unwrap_or_default();
        assert_eq!(keys, ["model", "messages", "max_tokens", "stream", "tools", "metadata", "system"], "원본이 보내는 순서");
        let none = build_request(&model, &ctx, &StreamOptions { api_key: Some("k".into()), ..Default::default() }).body;
        assert!(none.get("metadata").is_none());
        // 원본 `if (context.tools)`: 빈 목록(`--no-tools`)은 `tools: []`로, 정하지 않은 요청은 키 없이 보낸다.
        let empty = Context { tools: Some(vec![]), ..ctx.clone() };
        assert_eq!(build_request(&model, &empty, &opts).body["tools"], json!([]));
        let unspecified = Context { tools: None, ..ctx };
        assert!(build_request(&model, &unspecified, &opts).body.get("tools").is_none());
    }

    #[test]
    fn adaptive_thinking_uses_output_config() {
        let mut model = m();
        model.id = "claude-opus-4-7".into();
        model.max_tokens = 128_000;
        model.thinking = Some(ThinkingConfig { mode: Some("anthropic-adaptive".into()), ..Default::default() });
        let ctx = Context { system_prompt: vec![], messages: vec![Message::user_text("hi")], tools: None };
        let b = build_request(&model, &ctx, &StreamOptions { reasoning: Some(Effort::Xhigh), ..Default::default() }).body;
        assert_eq!(b["thinking"], json!({"type": "adaptive", "display": "summarized"}));
        assert_eq!(b["output_config"]["effort"], "xhigh");
        assert_eq!(b["max_tokens"], 128_000, "명시 maxTokens가 없으면 모델 상한 사용");
        // 이 모델은 interleaved 베타를 보내지 않는다
        let r = build_request(&model, &ctx, &StreamOptions::default());
        assert!(!r.header("anthropic-beta").unwrap_or("").contains("interleaved"));
        // 사고 숨김(원본 `thinkingDisplay: "omitted"`)은 어댑티브와 예산식 모두 `display`를 바꾼다.
        let hidden = StreamOptions { reasoning: Some(Effort::Xhigh), hide_thinking_summary: true, ..Default::default() };
        assert_eq!(build_request(&model, &ctx, &hidden).body["thinking"], json!({"type": "adaptive", "display": "omitted"}));
        model.thinking = None;
        let b = build_request(&model, &ctx, &StreamOptions { reasoning: Some(Effort::Low), hide_thinking_summary: true, ..Default::default() }).body;
        assert_eq!(b["thinking"]["display"], "omitted");
    }

    #[test]
    fn 강제_도구_선택은_사고를_빼고_이력의_사고_블록을_고친다() {
        let mut model = m();
        model.reasoning = true;
        model.max_tokens = 64_000;
        let mut prev = AssistantMessage::empty("anthropic-messages", "anthropic", "claude-sonnet-4-5");
        prev.content = vec![
            AssistantContent::Thinking(ThinkingContent { thinking: "생각".into(), thinking_signature: Some("SIG".into()), ..Default::default() }),
            AssistantContent::Text(TextContent { text: "답".into(), text_signature: None }),
        ];
        let ctx = Context { system_prompt: vec![], messages: vec![Message::user_text("u"), Message::Assistant(prev), Message::user_text("다음")], tools: Some(vec![tool("yield")]) };
        let auto = StreamOptions { reasoning: Some(Effort::High), tool_choice: Some(gjc_core::ToolChoice::Auto), ..Default::default() };
        let b = build_request(&model, &ctx, &auto).body;
        assert_eq!(b["tool_choice"], json!({"type": "auto"}));
        assert_eq!(b["thinking"]["type"], "enabled");
        assert_eq!(b["messages"][1]["content"][0]["type"], "thinking");
        let base_max = b["max_tokens"].as_u64().unwrap();

        let forced = StreamOptions { reasoning: Some(Effort::High), tool_choice: Some(gjc_core::ToolChoice::Named("yield")), ..Default::default() };
        let b = build_request(&model, &ctx, &forced).body;
        assert_eq!(b["tool_choice"], json!({"type": "tool", "name": "yield"}));
        assert!(b.get("thinking").is_none() && b.get("output_config").is_none(), "강제 선택이면 사고를 뺀다: {b}");
        assert_eq!(b["messages"][1]["content"], json!([{"type": "text", "text": "답"}]), "서명된 사고 블록은 같이 뺀다");
        assert!(b["max_tokens"].as_u64().unwrap() <= base_max, "사고가 없으니 예산만큼 늘리지 않는다");
        let required = StreamOptions { tool_choice: Some(gjc_core::ToolChoice::Required), ..Default::default() };
        assert_eq!(build_request(&model, &ctx, &required).body["tool_choice"], json!({"type": "any"}));

        // Haiku 5+는 끔을 명시하고 강도를 high까지로 둔다.
        let mut haiku = model.clone();
        haiku.id = "claude-haiku-5".into();
        haiku.thinking = Some(gjc_core::ThinkingConfig { mode: Some("anthropic-adaptive".into()), levels: vec!["low".into(), "max".into()], default_level: None });
        let max = StreamOptions { reasoning: Some(Effort::Max), tool_choice: Some(gjc_core::ToolChoice::Required), ..Default::default() };
        let b = build_request(&haiku, &ctx, &max).body;
        assert_eq!(b["thinking"], json!({"type": "disabled"}));
        assert_eq!(b["output_config"], json!({"effort": "high"}));

        // 모델이 강제 선택을 못 받으면(`supportsForcedToolChoice: false`) 선택을 빼고 사고는 그대로 둔다.
        let mut weak = model.clone();
        weak.compat = json!({"supportsForcedToolChoice": false});
        let b = build_request(&weak, &ctx, &forced).body;
        assert!(b.get("tool_choice").is_none());
        assert_eq!(b["thinking"]["type"], "enabled");
    }

    #[test]
    fn 마지막_assistant의_사고를_다시_보낼_수_없으면_이력의_사고를_뺀다() {
        let mut model = m();
        model.reasoning = true;
        let mut prev = AssistantMessage::empty("anthropic-messages", "anthropic", "claude-sonnet-4-5");
        prev.content = vec![
            AssistantContent::Thinking(ThinkingContent { thinking: "서명 있음".into(), thinking_signature: Some("SIG".into()), ..Default::default() }),
            AssistantContent::Text(TextContent { text: "중간".into(), text_signature: None }),
            AssistantContent::Thinking(ThinkingContent { thinking: "서명 없음".into(), thinking_signature: None, ..Default::default() }),
            AssistantContent::Text(TextContent { text: "답".into(), text_signature: None }),
        ];
        let ctx = Context { system_prompt: vec![], messages: vec![Message::user_text("u"), Message::Assistant(prev)], tools: None };
        let content = |b: &Value| {
            let mut c = b["messages"][1]["content"].clone();
            for x in c.as_array_mut().unwrap() {
                x.as_object_mut().unwrap().remove("cache_control");
            }
            c
        };
        // 서명 끝점: 서명 없는 사고는 다시 보낼 수 없으므로 원래 사고로 되돌아갈 블록을 모두 뺀다.
        let b = build_request(&model, &ctx, &StreamOptions::default()).body;
        assert_eq!(content(&b), json!([{"type": "text", "text": "중간"}, {"type": "text", "text": "답"}]));
        // 비서명 끝점(DeepSeek 호스트)은 고치지 않는다.
        let mut ds = model.clone();
        ds.provider = "anth".into();
        ds.base_url = "https://api.deepseek.com/anthropic".into();
        let b = build_request(&ds, &ctx, &StreamOptions::default()).body;
        assert_eq!(content(&b)[0], json!({"type": "thinking", "thinking": "서명 있음", "signature": "SIG"}));
    }

    #[test]
    fn minimax_스위치_haiku5_끔_샘플링_제한() {
        let ctx = Context { system_prompt: vec![], messages: vec![Message::user_text("u")], tools: None };
        let high = StreamOptions { reasoning: Some(Effort::High), temperature: Some(0.5), ..Default::default() };
        let off = StreamOptions { temperature: Some(0.5), ..Default::default() };
        let mut mm = model(Api::AnthropicMessages, "minimax", "MiniMax-M3");
        mm.base_url = "https://api.minimax.io/anthropic".into();
        mm.reasoning = true;
        let b = build_request(&mm, &ctx, &high).body;
        assert_eq!(b["thinking"], json!({"type": "adaptive"}), "강도·예산 없이 스위치만");
        assert!(b.get("output_config").is_none() && b.get("temperature").is_none());
        let b = build_request(&mm, &ctx, &off).body;
        assert_eq!(b["thinking"], json!({"type": "disabled"}));
        assert_eq!(b["temperature"], json!(0.5));
        // M2.x는 늘 생각한다: 사고 필드를 보내지 않고 온도는 남긴다.
        mm.id = "MiniMax-M2.7".into();
        let b = build_request(&mm, &ctx, &high).body;
        assert!(b.get("thinking").is_none());
        assert_eq!(b["temperature"], json!(0.5));

        let mut haiku = m();
        haiku.id = "claude-haiku-5".into();
        haiku.reasoning = true;
        let b = build_request(&haiku, &ctx, &off).body;
        assert_eq!(b["thinking"], json!({"type": "disabled"}), "Haiku 5+는 끔을 명시한다");
        assert!(b.get("temperature").is_none(), "Haiku 5+는 샘플링 값을 받지 않는다");
        let mut old = m();
        old.reasoning = true;
        let b = build_request(&old, &ctx, &off).body;
        assert!(b.get("thinking").is_none());
        assert_eq!(b["temperature"], json!(0.5));
        old.id = "claude-opus-4-7".into();
        assert!(build_request(&old, &ctx, &off).body.get("temperature").is_none());
    }

    #[test]
    fn user_images_thinking_and_trailing_assistant() {
        let mut model = m();
        model.input = vec!["text".into()];
        let mut a = AssistantMessage::empty("anthropic-messages", "anthropic", "claude-sonnet-4-5");
        a.content = vec![
            AssistantContent::Thinking(ThinkingContent { thinking: "깊은 생각".into(), thinking_signature: Some("SIG".into()), ..Default::default() }),
            AssistantContent::Text(TextContent { text: "   ".into(), text_signature: None }),
            AssistantContent::Text(TextContent { text: "답".into(), text_signature: None }),
        ];
        let img = UserContentBlock::Image(ImageContent { data: "QUJD".into(), mime_type: "image/png".into() });
        let user = Message::User(gjc_core::UserMessage { provider_payload: None,
            content: UserContent::Blocks(vec![UserContentBlock::text("보세요"), img]),
            synthetic: None, custom: None,
            attribution: None,
            timestamp: 1,
        });
        let ctx = Context { system_prompt: vec![], messages: vec![user, Message::Assistant(a)], tools: None };
        let msgs = convert_messages(&ctx.messages, &model);
        assert_eq!(msgs[0]["content"], format!("보세요\n{NON_VISION_IMAGE_PLACEHOLDER}"));
        assert_eq!(msgs[1]["content"][0], json!({"type": "thinking", "thinking": "깊은 생각", "signature": "SIG"}));
        assert_eq!(msgs[1]["content"].as_array().unwrap().len(), 2, "공백 텍스트는 생략");
        assert_eq!(msgs[2], json!({"role": "user", "content": "Continue."}));
        // 비전 모델은 이미지 블록 배열
        let vision = convert_messages(&ctx.messages[..1], &m());
        assert_eq!(vision[0]["content"][1]["source"], json!({"type": "base64", "media_type": "image/png", "data": "QUJD"}));
    }

    /// 시험 편의: `event:` 줄 없이 쓴 이벤트는 본문 `type`을 이름으로 채운다(디코더는 이름 있는 이벤트만 읽는다).
    fn feed(dec: &mut Decoder, sse: &str) -> Vec<E> {
        let mut p = SseParser::new();
        let mut events = Vec::new();
        for mut ev in p.push(sse.as_bytes()).into_iter().chain(p.finish()) {
            if ev.event.is_none() {
                ev.event = serde_json::from_str::<Value>(&ev.data).ok().and_then(|v| v.get("type").and_then(Value::as_str).map(str::to_string));
            }
            events.extend(dec.on_event(&ev));
        }
        // `message_stop`까지 받은 녹화는 그 뒤 스트림이 끝난 것으로 본다(디코더는 EOF에서 닫는다).
        if dec.seen_message_stop {
            events.extend(dec.finish());
        }
        events
    }

    const RECORDING: &str = r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_01","type":"message","role":"assistant","model":"claude-sonnet-4-5","content":[],"stop_reason":null,"usage":{"input_tokens":100,"output_tokens":1,"cache_read_input_tokens":20,"cache_creation_input_tokens":10}}}

event: ping
data: {"type":"ping"}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"먼저 "}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"생각한다"}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"EqQB"}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"파일을 "}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"읽겠습니다."}}

event: content_block_stop
data: {"type":"content_block_stop","index":1}

event: content_block_start
data: {"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_01A","name":"read","input":{}}}

event: content_block_delta
data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\": \"a."}}

event: content_block_delta
data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"ts\"}"}}

event: content_block_stop
data: {"type":"content_block_stop","index":2}

event: content_block_start
data: {"type":"content_block_start","index":3,"content_block":{"type":"tool_use","id":"toolu_01B","name":"read","input":{}}}

event: content_block_stop
data: {"type":"content_block_stop","index":3}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":55}}

event: message_stop
data: {"type":"message_stop"}

"#;

    #[test]
    fn 요약_사고는_reasoning_summary_이벤트와_출처를_단다() {
        let model = m();
        let kinds = |summarized: bool| {
            let body = if summarized { json!({"thinking": {"type": "adaptive", "display": "summarized"}}) } else { json!({"thinking": {"type": "adaptive", "display": "omitted"}}) };
            let mut dec = Decoder::new(&model).with_request_body(&body);
            let events = feed(&mut dec, RECORDING);
            check_invariants(&events);
            let kinds: Vec<String> = events
                .iter()
                .filter_map(|e| match e {
                    E::ThinkingStart { .. } => Some("thinking_start".into()),
                    E::ThinkingDelta { delta, .. } => Some(format!("thinking_delta:{delta}")),
                    E::ThinkingEnd { content, .. } => Some(format!("thinking_end:{content}")),
                    E::ReasoningSummaryStart { .. } => Some("summary_start".into()),
                    E::ReasoningSummaryDelta { delta, .. } => Some(format!("summary_delta:{delta}")),
                    E::ReasoningSummaryEnd { content, .. } => Some(format!("summary_end:{content}")),
                    _ => None,
                })
                .collect();
            let thinking = match dec.asm.msg.content.first() {
                Some(AssistantContent::Thinking(t)) => (t.summary_text.clone(), t.provenance.clone()),
                other => panic!("{other:?}"),
            };
            (kinds, thinking)
        };
        let (on, block) = kinds(true);
        assert_eq!(
            on,
            ["thinking_start", "summary_start", "summary_delta:먼저 ", "summary_delta:생각한다", "summary_end:먼저 생각한다", "thinking_end:먼저 생각한다"]
        );
        assert_eq!(block, (Some("먼저 생각한다".into()), Some("summary".into())));
        let (off, block) = kinds(false);
        assert_eq!(off, ["thinking_start", "thinking_delta:먼저 ", "thinking_delta:생각한다", "thinking_end:먼저 생각한다"]);
        assert_eq!(block, (None, None));
    }

    #[test]
    fn decodes_full_recording() {
        let model = m();
        let mut dec = Decoder::new(&model);
        let mut events = feed(&mut dec, RECORDING);
        events.extend(dec.finish());
        let msg = check_invariants(&events);
        assert!(matches!(events.last(), Some(E::Done { reason: gjc_core::DoneReason::ToolUse, .. })));
        assert_eq!(msg.stop_reason, StopReason::ToolUse);
        assert_eq!(msg.response_id.as_deref(), Some("msg_01"));
        assert_eq!(msg.content.len(), 4);
        let AssistantContent::Thinking(t) = &msg.content[0] else { panic!("thinking 아님") };
        assert_eq!((t.thinking.as_str(), t.thinking_signature.as_deref()), ("먼저 생각한다", Some("EqQB")));
        assert_eq!(msg.text(), "파일을 읽겠습니다.");
        let calls: Vec<_> = msg.tool_calls().collect();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "toolu_01A");
        assert_eq!(calls[0].arguments, json!({"path": "a.ts"}));
        assert_eq!(calls[0].incomplete_arguments, None);
        assert_eq!(calls[1].arguments, json!({}), "인자 델타가 없으면 start의 input(빈 객체)");
        // usage: message_start 이후 message_delta가 output만 덮어쓴다
        assert_eq!((msg.usage.input, msg.usage.output, msg.usage.cache_read, msg.usage.cache_write), (100, 55, 20, 10));
        assert_eq!(msg.usage.total_tokens, 185);
        let expect = 3.0 / 1e6 * 100.0 + 15.0 / 1e6 * 55.0 + 0.3 / 1e6 * 20.0 + 3.75 / 1e6 * 10.0;
        assert!((msg.usage.cost.total - expect).abs() < 1e-12);
        // 툴콜 델타 이벤트는 델타마다 부분 인자를 갱신한다
        let partial_args: Vec<Value> = events
            .iter()
            .filter_map(|e| match e {
                E::ToolCallDelta { content_index: 2, partial, .. } => match &partial.content[2] {
                    AssistantContent::ToolCall(tc) => Some(tc.arguments.clone()),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(partial_args, vec![json!({}), json!({"path": "a."}), json!({"path": "a.ts"})]);
    }

    #[test]
    fn stream_without_message_stop_ends_in_error() {
        let model = m();
        let mut dec = Decoder::new(&model);
        let cut = RECORDING.split("event: message_delta").next().unwrap();
        let mut events = feed(&mut dec, cut);
        events.extend(dec.finish());
        let msg = check_invariants(&events);
        assert_eq!(msg.stop_reason, StopReason::Error);
        assert_eq!(msg.error_message.as_deref(), Some("Anthropic stream envelope error: stream ended before message_stop"));
        assert_eq!(msg.error_code.as_deref(), Some("upstream_stream_interrupted"));
        assert_eq!(msg.text(), "파일을 읽겠습니다.", "받은 부분은 보존");
        assert!(dec.finish().is_empty(), "종결 후에는 아무것도 내지 않는다");
    }

    #[test]
    fn message_stop_뒤_이벤트는_봉투_오류고_안전_정지_뒤는_넘긴다() {
        let model = m();
        let start = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n";
        let text = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
                    event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n";
        let stop = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        // message_stop만으로는 닫지 않고, 뒤에 메시지 이벤트가 오면 오류다(받은 내용은 남는다).
        let mut dec = Decoder::new(&model);
        let mut p = SseParser::new();
        let mut events = Vec::new();
        for ev in p.push(format!("{start}{text}{stop}").as_bytes()) {
            events.extend(dec.on_event(&ev));
        }
        assert!(!events.iter().any(E::is_terminal), "EOF 전에는 닫지 않는다");
        for ev in p.push(b"event: ping\ndata: {\"type\":\"ping\"}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n") {
            events.extend(dec.on_event(&ev));
        }
        let msg = check_invariants(&events);
        assert_eq!(msg.error_message.as_deref(), Some("Anthropic stream envelope error: received event after message_stop"));
        assert_eq!(msg.text(), "ok");

        // 안전 정지 뒤의 내용 이벤트는 버리고 message_stop으로 닫는다.
        let mut dec = Decoder::new(&model);
        let refusal = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\"}}\n\n";
        let events = feed(&mut dec, &format!("{start}{refusal}{text}event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"));
        let msg = check_invariants(&events);
        assert_eq!(msg.error_message.as_deref(), Some("Refusal (no details provided)"));
        assert_eq!(msg.text(), "");
    }

    #[test]
    fn tool_json_with_a_broken_unicode_escape_is_flagged_but_canonical_escapes_are_not() {
        let run = |partial_json: &str| {
            let model = m();
            let mut dec = Decoder::new(&model);
            let sse = format!(
                "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"m\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}}}\n\n\
                 event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"ask\",\"input\":{{}}}}}}\n\n\
                 event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":{}}}}}\n\n\
                 event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n\
                 event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"tool_use\"}}}}\n\n\
                 event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n",
                serde_json::to_string(partial_json).unwrap()
            );
            let events = feed(&mut dec, &sse);
            check_invariants(&events).tool_calls().next().unwrap().clone()
        };
        // 유효한 이스케이프는 글자 그대로의 UTF-8과 같은 값이라 표지가 없다.
        let canonical = run(r#"{"q":"\ub9c8\uc9c0\ub9c9"}"#);
        assert_eq!((canonical.escaped_non_ascii_arguments, canonical.arguments), (None, json!({"q": "마지막"})));
        // 이스케이프가 든 JSON이 깨졌으면(자리 모자란 16진수) 원문을 믿을 수 없다.
        let broken = run(r#"{"q":"\u2014\u12"}"#);
        assert_eq!(broken.escaped_non_ascii_arguments, Some(true));
        assert!(broken.escaped_unicode_argument_evidence.is_some_and(|e| e.malformed));
    }

    #[test]
    fn truncated_tool_json_is_flagged_on_failure_and_on_stop() {
        let model = m();
        let mut dec = Decoder::new(&model);
        let sse = r#"event: message_start
data: {"type":"message_start","message":{"id":"m","usage":{"input_tokens":1,"output_tokens":1}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t","name":"write","input":{}}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"x\",\"content\":\"abc"}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"max_tokens"}}

event: message_stop
data: {"type":"message_stop"}

"#;
        let events = feed(&mut dec, sse);
        let msg = check_invariants(&events);
        assert_eq!(msg.stop_reason, StopReason::Length);
        let tc = msg.tool_calls().next().unwrap();
        assert_eq!(tc.incomplete_arguments, Some(true));
        assert_eq!(tc.incomplete_arguments_reason.as_deref(), Some("truncated"));
        assert_eq!(tc.arguments, json!({"path": "x", "content": "abc"}));
    }

    #[test]
    fn refusal_and_unknown_stop_reason_and_error_event() {
        let model = m();
        let head = r#"event: message_start
data: {"type":"message_start","message":{"id":"m","usage":{"input_tokens":1,"output_tokens":1}}}

"#;
        let mut dec = Decoder::new(&model);
        let mut events = feed(&mut dec, head);
        events.extend(feed(
            &mut dec,
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\",\"stop_details\":{\"type\":\"refusal\",\"category\":\"cyber\",\"explanation\":\" 거절 \"}}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ));
        let msg = check_invariants(&events);
        assert_eq!(msg.stop_reason, StopReason::Error);
        assert_eq!(msg.error_message.as_deref(), Some("Refusal (cyber): 거절"));

        let mut dec = Decoder::new(&model);
        let mut events = feed(&mut dec, head);
        events.extend(feed(&mut dec, "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"weird\"}}\n\n"));
        let msg = check_invariants(&events);
        assert_eq!(msg.error_message.as_deref(), Some("Unhandled stop reason: weird"));

        let mut dec = Decoder::new(&model);
        let events = feed(&mut dec, "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n");
        let msg = check_invariants(&events);
        assert_eq!(msg.stop_reason, StopReason::Error);
        assert_eq!(msg.extra["providerDiagnostic"]["code"], "overloaded_error");
        assert!(msg.extra.get("transportFailure").is_none());
    }

    #[test]
    fn 이름_없는_이벤트와_preamble_규칙은_원본과_같다() {
        let err = |sse: &str| {
            let mut dec = Decoder::new(&m());
            let mut p = SseParser::new();
            let mut evs = Vec::new();
            for ev in p.push(sse.as_bytes()).into_iter().chain(p.finish()) {
                evs.extend(dec.on_event(&ev));
            }
            evs.extend(dec.finish());
            match evs.last() {
                Some(E::Error { error, .. }) => error.error_message.clone().unwrap_or_default(),
                other => panic!("오류로 끝나야 한다: {other:?}"),
            }
        };
        // 이름 없는 이벤트는 읽지 않는다.
        assert_eq!(err("data: {not json\n\n"), "Anthropic stream envelope error: stream ended before message_start");
        assert_eq!(
            err(": c\nevent: message_start\ndata: {not json\n\n"),
            "Could not parse Anthropic SSE event message_start: JSON Parse error: Expected '}'; data={not json; raw=: c\\nevent: message_start\\ndata: {not json"
        );
        // repairJson이 고쳐 읽은 본문의 type이 없으면 `undefined`.
        assert_eq!(err("event: message_start\ndata: {\"a\":\"\\x\"}\n\n"), "Anthropic stream envelope error: received undefined before message_start");
        assert_eq!(err("event: message_delta\ndata: {\"type\":5}\n\n"), "Anthropic stream envelope error: received 5 before message_start");
        // 모르는 문자열 type과 본문 type "error"는 넘긴다.
        assert_eq!(err("event: message_start\ndata: {\"type\":\"zzz\"}\n\n"), "Anthropic stream envelope error: stream ended before message_start");
        assert_eq!(err("event: message_start\ndata: {\"type\":\"error\"}\n\n"), "Anthropic stream envelope error: stream ended before message_start");
    }

    #[test]
    fn envelope_violations_fail_the_turn() {
        let model = m();
        let mut dec = Decoder::new(&model);
        let events = feed(&mut dec, "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\"}}\n\n");
        let msg = check_invariants(&events);
        assert_eq!(msg.error_message.as_deref(), Some("Anthropic stream envelope error: received content_block_start before message_start"));

        let mut dec = Decoder::new(&model);
        let mut events = feed(&mut dec, "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\n\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\"}}\n\n");
        events.extend(feed(&mut dec, "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\"}}\n\n"));
        let msg = check_invariants(&events);
        assert_eq!(msg.error_message.as_deref(), Some("Anthropic stream reused an active content block index"));

        let mut dec = Decoder::new(&model);
        let mut events = feed(&mut dec, "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\n\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"a\",\"name\":\"n\",\"input\":{}}}\n\n");
        events.extend(feed(&mut dec, "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":5}}\n\n"));
        let msg = check_invariants(&events);
        assert!(msg.error_message.unwrap_or_default().starts_with("Anthropic stream sent a non-string input_json_delta"));

        // 끝난 인자가 객체가 아니면(문자열·배열·null) 턴 실패. 인자는 파싱한 값 그대로 남는다(원본 세션 기록 실측).
        for (piece, kept) in [("\\\"notobject\\\"", json!("notobject")), ("[1,2]", json!([1, 2])), ("null", Value::Null)] {
            let mut dec = Decoder::new(&model);
            let mut events = feed(&mut dec, "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\n\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"a\",\"name\":\"n\",\"input\":{}}}\n\n");
            events.extend(feed(&mut dec, &format!("data: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":\"{piece}\"}}}}\n\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n")));
            let msg = check_invariants(&events);
            assert_eq!(msg.error_message.as_deref(), Some("Anthropic tool_use completed with non-object arguments"), "{piece}");
            let Some(AssistantContent::ToolCall(tc)) = msg.content.first() else { panic!("{piece}") };
            assert_eq!(tc.arguments, kept, "{piece}");
        }
    }

    #[test]
    fn external_failure_after_partial_content_keeps_partial_and_flags_tools() {
        let model = m();
        let mut dec = Decoder::new(&model);
        let mut events = feed(
            &mut dec,
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\n\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"a\",\"name\":\"n\",\"input\":{}}}\n\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"k\\\":1\"}}\n\n",
        );
        events.extend(dec.fail(Failure::aborted()));
        let msg = check_invariants(&events);
        assert_eq!(msg.stop_reason, StopReason::Aborted);
        assert_eq!(msg.error_message.as_deref(), Some("Request was aborted"));
        assert!(matches!(events.last(), Some(E::Error { reason: gjc_core::ErrorReason::Aborted, .. })));
        let tc = msg.tool_calls().next().unwrap();
        assert_eq!(tc.incomplete_arguments_reason.as_deref(), Some("truncated"));
        assert_eq!(tc.arguments, json!({"k": 1}));
    }

    #[test]
    fn signed_base_url_query_preserved_and_fable_restrictions_and_prefix_invalidation() {
        assert_eq!(
            normalize_base_url("https://proxy.example/anthropic/v1/?sig=abc/v1"),
            "https://proxy.example/anthropic?sig=abc/v1"
        );
        assert_eq!(
            build_anthropic_messages_url("https://proxy.example/v1?sig=abc/v1", Some("beta=true")),
            "https://proxy.example/v1/messages?sig=abc/v1&beta=true"
        );

        let mut fable = m();
        fable.id = "claude-fable-5-2".into();
        fable.reasoning = true;
        fable.thinking = Some(gjc_core::ThinkingConfig {
            mode: Some("anthropic-adaptive".into()),
            levels: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into(), "max".into()],
            ..Default::default()
        });
        let ctx = Context { system_prompt: vec![], messages: vec![Message::user_text("hi")], tools: None };
        let mut opts = StreamOptions { temperature: Some(0.5), ..Default::default() };
        // Fable 5.2 omits temperature and does not emit thinking.type = "disabled" when off.
        let req_off = build_request(&fable, &ctx, &opts);
        assert!(req_off.body.get("temperature").is_none());
        assert!(req_off.body.get("thinking").is_none());
        // Fable 5.2 supports max effort on adaptive thinking.
        opts.reasoning = Some(Effort::Max);
        let req_max = build_request(&fable, &ctx, &opts);
        assert_eq!(req_max.body["thinking"]["type"], "adaptive");
        assert_eq!(req_max.body["output_config"]["effort"], "max");

        // Prefix-invalidated thinking dropped on signing Anthropic endpoint, kept on non-signing zai endpoint.
        let mut prev = AssistantMessage::empty("anthropic-messages", "anthropic", "claude-fable-5-2");
        prev.content = vec![
            AssistantContent::Thinking(ThinkingContent {
                thinking: "old thought".into(),
                thinking_signature: Some("sig-1".into()),
                ..Default::default()
            }),
            AssistantContent::Text(TextContent { text: "reply".into(), text_signature: None }),
        ];
        prev.mark_thinking_prefix_invalidated();
        let converted = convert_messages(&[Message::Assistant(prev), Message::user_text("next")], &fable);
        assert_eq!(converted[0]["content"], json!([{"type": "text", "text": "reply"}]));

        let mut zai = model(Api::AnthropicMessages, "zai", "glm-5");
        zai.base_url = "https://api.z.ai/api/anthropic".into();
        let mut z_prev = AssistantMessage::empty("anthropic-messages", "zai", "glm-5");
        z_prev.content = vec![
            AssistantContent::Thinking(ThinkingContent {
                thinking: "zai thought".into(),
                thinking_signature: None,
                ..Default::default()
            }),
            AssistantContent::Text(TextContent { text: "ok".into(), text_signature: None }),
        ];
        z_prev.mark_thinking_prefix_invalidated();
        let z_conv = convert_messages(&[Message::Assistant(z_prev), Message::user_text("next")], &zai);
        assert_eq!(z_conv[0]["content"][0]["type"], "thinking");
    }
}

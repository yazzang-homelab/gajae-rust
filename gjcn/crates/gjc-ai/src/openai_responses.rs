//! OpenAI Responses(`openai-responses`) 요청 생성과 SSE 디코더. 근거: recon/02 §4.3, §5.5.
//!
//! 응답의 출력 항목은 메시지의 `providerPayload`에 그대로 실어 두고, 같은 프로바이더의 다음 요청에서 `id`만 떼어
//! 되돌려 보낸다(원본의 네이티브 히스토리 재생. `responses_history.rs`). 재생은 이 프로세스에서 그 프로바이더의 응답을
//! 한 번 끝까지 받은 뒤부터 한다. 그 전(세션을 이어 연 직후의 첫 요청)에는 메시지에서 항목을 다시 만들고 추론 항목은 뺀다.
//!
//! 도구는 원본 `convertTools`처럼 빈 스키마·뿌리 조합자를 손질하고(`tool_wire`), `supportsStrictMode` 끝점이면 strict로 강제하며,
//! 예약 이름(opencode-zen·go의 `web_search`)을 빼고, custom 도구가 있으면 `parallel_tool_calls: false`를 싣는다.
//!
//! 미구현(범위 밖): 스키마 판 올리기(`upgradeJsonSchemaTo202012`, 입력이 이미 2020-12다), `tool_choice`의 모델별 지원 등급 낮추기,
//! `prompt_cache_retention`/서비스 티어/샘플링 확장 옵션, Copilot 동적 헤더·baseUrl 해석, Azure/Codex 변형,
//! `reasoning_summary_*` 별도 이벤트(핵심 이벤트 집합에 없어 `thinking_*`로 합쳐 낸다), OpenCode-Go 빈 응답 판정.

use crate::common::{
    Assembler, Failure, NON_VISION_IMAGE_PLACEHOLDER, OPENAI_DEFAULT_BASE_URL, RequestParts, calculate_cost, compat_bool,
    data_url, host_matches, host_of, join_url, put_header, resolve_max_tokens, sanitize_id, short_hash,
};
use crate::openai_completions::is_audited_reasoning_transport;
use crate::composer_discipline::{COMPOSER_EDIT_DISCIPLINE_PROMPT, is_composer_harness_model};
use crate::partial_json::{finalize_tool_arguments, parse_streaming_json};
use crate::unicode_escape::capture_unicode_escape_evidence;
use crate::responses_history::{
    collect_known_call_ids, deep_neutralize, history_items, history_items_of, history_payload, neutralize_reserved_control_tokens, sanitize_history_items_for_replay,
    sanitize_schema_for_responses, should_send_session_headers,
};
use crate::sse::SseEvent;
use crate::transform::transform_messages;
use gjc_core::{
    Api, AssistantContent, AssistantMessage, AssistantMessageEvent as E, Context, DeveloperMessage, Effort, Message, Model, StopReason,
    StreamOptions, TextContent, ThinkingContent, ToolCall, UserContent, UserContentBlock, UserMessage,
};
use serde_json::{Map, Value, json};

/// 프롬프트 캐시 키: 64자 이하면 그대로, 아니면 `pc_<해시>`.
pub fn normalize_prompt_cache_key(session_id: &str) -> String {
    if session_id.chars().count() <= 64 { session_id.to_string() } else { format!("pc_{}", short_hash(session_id)) }
}

fn supports_developer_role(model: &Model) -> bool {
    if let Some(v) = compat_bool(model, "supportsDeveloperRole") {
        return v;
    }
    let host = host_of(&model.base_url);
    let h = host.as_deref();
    model.provider == "github-copilot"
        || (model.provider == "openai" && model.base_url.trim().is_empty())
        || host_matches(h, "api.openai.com")
        || host_matches(h, "openai.azure.com")
        || model.base_url.contains("azure.com/openai")
        || host_matches(h, "api.githubcopilot.com")
}

/// 다른 모델이 만든 tool call id를 `<call_id>|<item_id>` 형태로 정규화한다.
pub fn normalize_responses_tool_call_id(id: &str) -> String {
    match id.split_once('|') {
        Some((call, item)) => {
            let call = if call.is_empty() { format!("call_{}", short_hash(id)) } else { sanitize_id(call, 64) };
            let item = sanitize_id(item, 64);
            let item = if item.is_empty() {
                format!("fc_{}", short_hash(id))
            } else if item.starts_with("fc_") || item.starts_with("ctc_") {
                item
            } else {
                sanitize_id(&format!("fc_{item}"), 64)
            };
            format!("{call}|{item}")
        }
        None => {
            let h = short_hash(id);
            format!("call_{h}|fc_{h}")
        }
    }
}

fn split_call_id(id: &str) -> (String, String) {
    match id.split_once('|') {
        Some((c, i)) if !i.is_empty() => (c.to_string(), i.to_string()),
        Some((c, _)) => (c.to_string(), format!("fc_{}", short_hash(c))),
        None => (id.to_string(), format!("fc_{}", short_hash(id))),
    }
}

fn input_image(mime: &str, data: &str) -> Value {
    json!({"type": "input_image", "detail": "auto", "image_url": data_url(mime, data)})
}

/// 원본 `normalizeResponsesMessageContent`: 공백뿐이 아닌 글 블록 → 이미지 블록 → (비전이 없어 뺀 이미지가 있으면) 자리표시 글 차례.
fn user_parts(blocks: &[UserContentBlock], vision: bool) -> Vec<Value> {
    let mut parts: Vec<Value> = blocks
        .iter()
        .filter_map(|b| match b {
            UserContentBlock::Text(t) if !t.text.trim().is_empty() => Some(json!({"type": "input_text", "text": t.text})),
            _ => None,
        })
        .collect();
    let mut omitted = false;
    for b in blocks {
        if let UserContentBlock::Image(i) = b {
            if vision {
                parts.push(input_image(&i.mime_type, &i.data));
            } else {
                omitted = true;
            }
        }
    }
    if omitted {
        parts.push(json!({"type": "input_text", "text": NON_VISION_IMAGE_PLACEHOLDER}));
    }
    parts
}

fn serialize_arguments(args: &Value) -> String {
    match args {
        Value::Object(_) => args.to_string(),
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(v @ Value::Object(_)) => v.to_string(),
            _ => "{}".to_string(),
        },
        _ => "{}".to_string(),
    }
}

/// 텍스트 서명(`TextSignatureV1` JSON 또는 레거시 id 문자열)에서 `(id, phase)`.
pub(crate) fn parse_text_signature(sig: &str) -> (Option<String>, Option<String>) {
    if sig.starts_with('{')
        && let Ok(v) = serde_json::from_str::<Value>(sig)
            && v.get("v").and_then(Value::as_u64) == Some(1) {
                let id = v.get("id").and_then(Value::as_str).map(str::to_string);
                let phase = v.get("phase").and_then(Value::as_str).map(str::to_string);
                return (id, phase);
            }
    (if sig.is_empty() { None } else { Some(sig.to_string()) }, None)
}

/// `encodeTextSignatureV1`.
fn encode_text_signature(id: &str, phase: Option<&str>) -> String {
    match phase {
        Some(p) => json!({"v": 1, "id": id, "phase": p}).to_string(),
        None => json!({"v": 1, "id": id}).to_string(),
    }
}

/// 프로바이더 세션 상태의 열쇠(원본 `getOpenAIResponsesProviderSessionStateKey`).
pub(crate) fn provider_state_key(model: &Model) -> String {
    format!("openai-responses:{}", model.provider)
}

/// 저장해 둔 출력 항목을 되돌려 보낼 수 있는가(원본 `canReplayOpenAIResponsesNativeHistory`): 세션 상태가 없으면 늘,
/// 있으면 이 프로바이더의 응답을 한 번 끝까지 받은 뒤부터.
fn can_replay_native_history(model: &Model, options: &StreamOptions) -> bool {
    options.provider_state.as_ref().is_none_or(|s| s.is_warmed(&provider_state_key(model)))
}

/// 추론 강도를 요청에 실을 수 있는 모델인가(원본 `modelSupportsReasoningControl`의 Responses 갈래, `model-thinking.ts:318-328`):
/// `compat.supportsReasoningEffort`가 있으면 그 값, 없으면 확인해 둔 주소인지로 정한다.
pub(crate) fn supports_reasoning_control(model: &Model) -> bool {
    model.reasoning && compat_bool(model, "supportsReasoningEffort").unwrap_or_else(|| is_audited_reasoning_transport(model))
}

/// 입력 항목 목록을 만든다(`convertConversationMessages`). 짝 없는 `function_call_output`은 버린다.
/// `replay_native`가 참이면 메시지에 실린 출력 항목을 그대로 되돌려 보내고, 거짓이면 추론 항목을 뺀다.
pub fn convert_input(model: &Model, context: &Context, replay_native: bool) -> Vec<Value> {
    let norm = |id: &str, _: &Model, _: &AssistantMessage| normalize_responses_tool_call_id(id);
    let transformed = transform_messages(&context.messages, model, Some(&norm));
    let mut input: Vec<Value> = Vec::new();
    let vision = model.supports_images();

    let mut known_calls: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < transformed.len() {
        let Some(msg) = transformed.get(i) else { break };
        match msg {
            Message::User(UserMessage { content, .. }) | Message::Developer(DeveloperMessage { content, .. }) => {
                // 원본(`openai-responses.ts:840-856`, `openai-codex-responses.ts:3812-3826`): 사용자 메시지의
                // `providerPayload`(원격 압축 꾸러미)는 재생 세션이거나 `compaction`/`compaction_summary` 항목이
                // 있을 때 살균해 그대로 되돌려 보낸다. Codex는 조건 없이, Azure는 사용자 꾸러미를 보지 않는다.
                let payload_items = match msg {
                    Message::User(u) => u.provider_payload.as_ref().and_then(|p| history_items_of(p, &model.provider, "").map(|(i, _)| i)),
                    _ => None,
                };
                if model.api != gjc_core::Api::AzureOpenAiResponses
                    && let Some(items) = payload_items
                    && (replay_native || items.iter().any(|i| matches!(i.get("type").and_then(Value::as_str), Some("compaction" | "compaction_summary"))))
                {
                    input.extend(sanitize_history_items_for_replay(items));
                    known_calls = collect_known_call_ids(&input);
                    i += 1;
                    continue;
                }
                // 원본(`openai-responses.ts` 858): user·developer 모두 `role: "user"` 입력 항목이다.
                let parts = match content {
                    UserContent::Text(s) => {
                        if s.trim().is_empty() {
                            Vec::new()
                        } else {
                            vec![json!({"type": "input_text", "text": s})]
                        }
                    }
                    UserContent::Blocks(b) => user_parts(b, vision),
                };
                if !parts.is_empty() {
                    // Azure만: 글뿐인 developer 메시지는 문자열 그대로 보낸다(`azure-openai-responses.ts:329-333`).
                    // Codex는 developer 역할을 보존한다(`openai-codex-responses.ts:3824`); OpenAI·Azure는 `user`로 내린다.
                    let codex_developer = model.api == gjc_core::Api::OpenAiCodexResponses && matches!(msg, Message::Developer(_));
                    match (model.api, msg, content) {
                        (gjc_core::Api::AzureOpenAiResponses, Message::Developer(_), UserContent::Text(s)) => input.push(json!({"role": "user", "content": s})),
                        _ => input.push(json!({"role": if codex_developer { "developer" } else { "user" }, "content": parts})),
                    }
                }
            }
            Message::Assistant(a) => {
                if replay_native && let Some((items, incremental)) = history_items(&a.extra, &model.provider, &a.provider) {
                    let sanitized = sanitize_history_items_for_replay(items);
                    // 증분 꾸러미는 뒤에 붙이고, 통째 꾸러미는 지금까지의 입력을 갈아 치운다.
                    if incremental {
                        input.extend(sanitized);
                    } else {
                        input = sanitized;
                    }
                    known_calls = collect_known_call_ids(&input);
                    i += 1;
                    continue;
                }
                // 같은 프로바이더·형식의 다른 모델이 낸 호출은 항목 id를 싣지 않는다(그 모델의 id는 이 모델에 없다).
                let different_model = a.model != model.id && a.provider == model.provider && a.api == model.api.as_str();
                for b in &a.content {
                    match b {
                        AssistantContent::Thinking(t) => {
                            if replay_native
                                && a.stop_reason != StopReason::Error
                                && let Some(sig) = t.thinking_signature.as_deref()
                                && let Ok(item @ Value::Object(_)) = serde_json::from_str::<Value>(sig) {
                                    input.push(item);
                                }
                        }
                        AssistantContent::RedactedThinking { .. } => {}
                        AssistantContent::Text(t) => {
                            if t.text.trim().is_empty() {
                                continue;
                            }
                            let (id, phase) = t.text_signature.as_deref().map(parse_text_signature).unwrap_or((None, None));
                            let id = match id {
                                Some(id) if id.chars().count() > 64 => format!("msg_{}", short_hash(&id)),
                                Some(id) => id,
                                None => format!("msg_{i}"),
                            };
                            let mut item = json!({
                                "type": "message",
                                "role": "assistant",
                                "content": [{"type": "output_text", "text": t.text, "annotations": []}],
                                "status": "completed",
                                "id": id,
                            });
                            if let Some(p) = phase {
                                item["phase"] = json!(p);
                            }
                            input.push(item);
                        }
                        AssistantContent::ToolCall(tc) => {
                            let (call_id, item_id) = split_call_id(&tc.id);
                            known_calls.push(call_id.clone());
                            let mut item = Map::new();
                            item.insert("type".into(), json!(if tc.custom_wire_name.is_some() { "custom_tool_call" } else { "function_call" }));
                            if !(different_model && ["fc_", "fcr_", "ctc_"].iter().any(|p| item_id.starts_with(p))) {
                                item.insert("id".into(), json!(item_id));
                            }
                            item.insert("call_id".into(), json!(call_id));
                            if let Some(wire) = &tc.custom_wire_name {
                                // 원본 `convertAssistantMessage`: 자유 형식 호출은 `input`에 원문을 그대로 싣는다.
                                item.insert("name".into(), json!(wire));
                                item.insert("input".into(), json!(tc.arguments.get("input").and_then(Value::as_str).unwrap_or("")));
                            } else {
                                item.insert("name".into(), json!(tc.name));
                                item.insert("arguments".into(), json!(serialize_arguments(&tc.arguments)));
                            }
                            input.push(Value::Object(item));
                        }
                    }
                }
            }
            Message::ToolResult(_) => {
                let mut image_sections: Vec<Value> = Vec::new();
                let mut j = i;
                while let Some(Message::ToolResult(t)) = transformed.get(j) {
                    j += 1;
                    let (call_id, _) = split_call_id(&t.tool_call_id);
                    if !known_calls.contains(&call_id) {
                        continue;
                    }
                    let texts: Vec<&str> = t
                        .content
                        .iter()
                        .filter_map(|c| if let UserContentBlock::Text(x) = c { Some(x.text.as_str()) } else { None })
                        .collect();
                    let has_image = t.content.iter().any(|c| matches!(c, UserContentBlock::Image(_)));
                    let output = if !texts.is_empty() {
                        texts.join("\n")
                    } else if has_image {
                        "(see attached image)".to_string()
                    } else {
                        String::new()
                    };
                    // 자유 형식 호출의 결과는 `custom_tool_call_output`이다(원본 `customCallIds`: 되살린 항목에 든 custom 호출도 센다).
                    let is_custom = input.iter().any(|it| it.get("type").and_then(Value::as_str) == Some("custom_tool_call") && it.get("call_id").and_then(Value::as_str) == Some(call_id.as_str()));
                    input.push(json!({"type": if is_custom { "custom_tool_call_output" } else { "function_call_output" }, "call_id": call_id, "output": output}));
                    if vision && has_image {
                        image_sections.push(json!({"type": "input_text", "text": format!("call_id={call_id}")}));
                        for c in &t.content {
                            if let UserContentBlock::Image(img) = c {
                                image_sections.push(input_image(&img.mime_type, &img.data));
                            }
                        }
                    }
                }
                i = j;
                if !image_sections.is_empty() {
                    let mut parts = vec![json!({"type": "input_text", "text": "Attached image(s) from tool result:"})];
                    parts.extend(image_sections);
                    input.push(json!({"role": "user", "content": parts}));
                }
                continue;
            }
        }
        i += 1;
    }
    input
}

fn map_effort(model: &Model, effort: Effort) -> String {
    model
        .compat
        .get("reasoningEffortMap")
        .and_then(|m| m.get(effort.as_str()))
        .and_then(Value::as_str)
        .map_or_else(|| effort.as_str().to_string(), str::to_string)
}

/// 원본 `applyResponsesReasoningParams`의 `options.reasoning || options.reasoningSummary !== undefined`: 강도를 요청받았거나 사고 숨김이면
/// 추론 칸을 싣는다(강도가 없으면 `medium`).
pub(crate) fn requested_reasoning(options: &StreamOptions) -> Option<Effort> {
    options.reasoning.or(options.hide_thinking_summary.then_some(Effort::Medium))
}

/// 추론 칸. 사고 숨김(`reasoningSummary: null`)이면 요약을 빼고, 아니면 `summary: auto`.
pub(crate) fn reasoning_param(effort: &str, options: &StreamOptions) -> Value {
    if options.hide_thinking_summary { json!({"effort": effort}) } else { json!({"effort": effort, "summary": "auto"}) }
}

/// 원본 `supportsStrictMode`: OpenAI 본가·Azure·Copilot 끝점만 strict 도구를 받는다.
fn supports_strict_mode(model: &Model) -> bool {
    if matches!(model.provider.as_str(), "openai" | "azure" | "github-copilot") {
        return true;
    }
    let lower = model.base_url.to_lowercase();
    crate::remote_compaction::is_default_openai_base_url(&model.base_url) || lower.contains(".openai.azure.com") || lower.contains("models.inference.ai.azure.com")
}

/// 원본 `resolveReservedToolNames`: `compat.reservedToolNames`가 있으면 그것, 없으면 공급자 기본값.
fn reserved_tool_names(model: &Model) -> Vec<String> {
    if let Some(list) = model.compat.get("reservedToolNames").and_then(Value::as_array) {
        return list.iter().filter_map(Value::as_str).map(str::to_string).collect();
    }
    match model.provider.as_str() {
        "opencode-go" | "opencode-zen" => vec!["web_search".to_string()],
        _ => Vec::new(),
    }
}

/// 원본 `mapOpenAIResponsesToolChoiceForTools`: 자유 형식 모델에서 문법 도구를 지목하면 custom 선택으로 바꾼다.
fn tool_choice_for_tools(choice: gjc_core::ToolChoice, tools: &[gjc_core::ToolSpec], allow_freeform: bool) -> Value {
    let mapped = choice.responses_value();
    if !allow_freeform || mapped["type"] != "function" {
        return mapped;
    }
    let name = mapped["name"].as_str().unwrap_or_default();
    match tools.iter().find(|t| t.custom_format.is_some() && (t.name == name || t.custom_wire_name.as_deref() == Some(name))) {
        Some(t) => json!({"type": "custom", "name": t.custom_wire_name.as_deref().unwrap_or(&t.name)}),
        None => mapped,
    }
}

/// 요청 생성(순수 함수).
pub fn build_request(model: &Model, context: &Context, options: &StreamOptions) -> RequestParts {
    let base = if model.base_url.trim().is_empty() { OPENAI_DEFAULT_BASE_URL } else { model.base_url.as_str() };
    let url = join_url(base, "responses");
    let cache_key = options.session_id.as_deref().filter(|s| !s.is_empty()).map(normalize_prompt_cache_key);
    // 원본 `resolveCacheRetention(options?.cacheRetention ?? model.cacheRetention)`(기본 `short`).
    let retention = crate::common::resolve_cache_retention(model.cache_retention, gjc_core::CacheRetention::Short);

    let mut headers: Vec<(String, String)> = Vec::new();
    put_header(&mut headers, "Content-Type", "application/json");
    // 실측: 원본(OpenAI SDK)은 스트림 요청에도 `Accept: application/json`을 보낸다(`parity/out/wire/responses`).
    put_header(&mut headers, "Accept", "application/json");
    if let Some(key) = options.api_key.as_deref().filter(|k| !k.is_empty()) {
        put_header(&mut headers, "Authorization", format!("Bearer {key}"));
    }
    for (k, v) in model.headers.iter().chain(options.headers.iter()) {
        put_header(&mut headers, k, v.clone());
    }
    // 세션 헤더는 프롬프트 캐시 키와 같은 값을 쓴다. 모델·호출자가 준 같은 이름의 헤더는 덮지 않는다(원본 `??=`).
    if let Some(k) = &cache_key
        && should_send_session_headers(model, base, retention)
    {
        for name in ["session_id", "x-client-request-id"] {
            if !headers.iter().any(|(h, _)| h.eq_ignore_ascii_case(name)) {
                headers.push((name.to_string(), k.clone()));
            }
        }
    }

    let mut input = convert_input(model, context, can_replay_native_history(model, options));
    // 새어 나온 제어 토큰은 입력 전체와 시스템 글에서 중화한다(`openai-responses.ts:673-682`).
    input.iter_mut().for_each(deep_neutralize);
    let neutral_system: Vec<String> = context.system_prompt.iter().map(|s| neutralize_reserved_control_tokens(s).into_owned()).collect();
    let system: Vec<&str> = neutral_system.iter().map(String::as_str).filter(|s| !s.trim().is_empty()).collect();
    // Composer 하네스 모델(`grok-build`의 `grok-composer-2.5-fast` 포함)은 규율 문구를 호스트 프롬프트보다 앞에 박는다. 중화는 이미 끝났다(원본 `openai-responses.ts:684-686`).
    let mut system = system;
    if is_composer_harness_model(&model.id) {
        system.insert(0, COMPOSER_EDIT_DISCIPLINE_PROMPT);
    }
    let mut instructions: Option<String> = None;
    if !system.is_empty() {
        let use_developer = model.reasoning && ((model.provider == "openai" && model.base_url.trim().is_empty()) || supports_developer_role(model));
        if use_developer {
            let mut items: Vec<Value> = system.iter().map(|s| json!({"role": "developer", "content": s})).collect();
            items.append(&mut input);
            input = items;
        } else {
            instructions = Some(system.join("\n\n"));
        }
    }
    // 추론 강도는 제어를 확인해 둔 곳에만 싣는다(원본 `applyResponsesReasoningParams`). 그런 곳에서 강도를 요청받지 않은
    // gpt-5 계열(모델 표시 이름 기준)에는 추론을 최소화하는 지시를 덧붙인다.
    let mut reasoning_obj: Option<Value> = None;
    if supports_reasoning_control(model) {
        if let Some(e) = requested_reasoning(options) {
            reasoning_obj = Some(reasoning_param(&map_effort(model, e), options));
        } else if model.name.to_lowercase().starts_with("gpt-5") {
            input.push(json!({"role": "developer", "content": [{"type": "input_text", "text": "# Juice: 0 !important"}]}));
        }
    }

    let mut body = Map::new();
    body.insert("model".into(), json!(model.wire_id()));
    body.insert("input".into(), Value::Array(input));
    if let Some(i) = instructions {
        body.insert("instructions".into(), json!(i));
    }
    body.insert("stream".into(), json!(true));
    if let Some(k) = &cache_key {
        body.insert("prompt_cache_key".into(), json!(k));
    }
    // 원본 `getPromptCacheRetention`: 긴 보존은 공식 OpenAI 주소에만 `24h`로 싣는다.
    if retention == gjc_core::CacheRetention::Long && crate::remote_compaction::is_default_openai_base_url(base) {
        body.insert("prompt_cache_retention".into(), json!("24h"));
    }
    body.insert("store".into(), json!(false));
    if model.provider == "openai" {
        body.insert("stream_options".into(), json!({"include_obfuscation": false}));
    }
    body.insert("max_output_tokens".into(), json!(resolve_max_tokens(model, options)));
    if let Some(t) = options.temperature {
        body.insert("temperature".into(), json!(t));
    }
    if let Some(tier) = crate::common::wire_service_tier(model, options, false) {
        body.insert("service_tier".into(), json!(tier));
    }
    // 원본 `supportsFreeformApplyPatch`: 카탈로그가 정한 모델만 자유 형식 도구를 받는다.
    let allow_freeform = model.apply_patch_tool_type.as_deref() == Some("freeform");
    // 원본 `if (context.tools)`: 빈 목록도 `tools: []`로 보낸다.
    if let Some(declared) = &context.tools {
        // 원본 `!NO_STRICT && strictMode && tool.strict !== false`. `ToolSpec`에 `strict`가 없어 도구는 모두 거부하지 않은 것으로 본다.
        let strict = !crate::common::env_flag(&["GJC_NO_STRICT", "PI_NO_STRICT"]) && supports_strict_mode(model);
        let reserved = reserved_tool_names(model);
        let tools: Vec<Value> = declared
            .iter()
            // 원본 `resolveReservedToolNames`: 끝점이 자기 내장 도구 이름으로 막는 선언은 뺀다(이름을 바꾸면 호출을 되돌릴 수 없다).
            .filter(|t| !reserved.iter().any(|r| r == &t.name))
            .map(|t| {
                // 원본 `convertTools`: 자유 형식을 쓸 수 있는 모델(`applyPatchToolType === "freeform"`)에서 문법이 있는 도구는
                // custom 도구로 선언한다. 이름은 와이어 이름(`apply_patch`)이다(`openai-responses.ts:958-974`).
                if allow_freeform && let Some(format) = &t.custom_format {
                    let syntax = format.get("syntax").and_then(Value::as_str).unwrap_or("lark");
                    let definition = format.get("definition").and_then(Value::as_str).unwrap_or("");
                    let mut tool = json!({
                        "type": "custom",
                        "name": t.custom_wire_name.as_deref().unwrap_or(&t.name),
                        "description": t.description,
                        "format": {"type": "grammar", "syntax": syntax, "definition": crate::grammar::compact_grammar_definition(syntax, definition)},
                    });
                    deep_neutralize(&mut tool);
                    return tool;
                }
                let base = sanitize_schema_for_responses(&crate::tool_wire::flat_wire_schema(&t.parameters));
                // 원본 `adaptSchemaForStrict`: strict이면 강제해 보고, 못 하면 원래 스키마에 strict false.
                let (params, strict) = if strict { crate::strict_schema::try_enforce(&base) } else { (base, false) };
                let mut tool = json!({"type": "function", "name": t.name, "description": t.description, "parameters": params, "strict": strict});
                // 도구 선언은 입력·시스템 글의 중화를 거치지 않으므로 따로 한다(`openai-responses.ts:986-989`).
                deep_neutralize(&mut tool);
                tool
            })
            .collect();
        let has_custom = tools.iter().any(|t| t["type"] == "custom");
        body.insert("tools".into(), Value::Array(tools));
        // 원본 `resolveToolChoice`: 이 모델이 받는 등급까지 낮춘다.
        if let Some(choice) = crate::tool_choice::resolve_tool_choice(model, options.tool_choice) {
            body.insert("tool_choice".into(), tool_choice_for_tools(choice, declared, allow_freeform));
        }
        // 원본: `apply_patch` 문법 도구는 병렬 호출을 받지 않으므로 요청 전체의 병렬 호출을 끈다.
        if has_custom {
            body.insert("parallel_tool_calls".into(), json!(false));
        }
    }
    if model.reasoning {
        body.insert("include".into(), json!(["reasoning.encrypted_content"]));
    }
    if let Some(r) = reasoning_obj {
        body.insert("reasoning".into(), r);
    }
    // 원본 `applyOpenAIRequestTransformBody`(추론 매개변수 뒤)와 최종 fetch의 헤더 변환.
    crate::common::apply_request_transform_body(&mut body, model.request_transform.as_ref());
    crate::common::apply_request_transform_headers(&mut headers, model.request_transform.as_ref());
    RequestParts { url, headers, body: Value::Object(body) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Reasoning,
    Message,
    Function,
    Custom,
}

/// 추론 델타의 출처. 요약(`reasoning_summary_*`)과 원문(`reasoning_text`)은 따로 쌓인다.
#[derive(Clone, Copy)]
enum ThinkingSource {
    /// `reasoning_summary_text.delta`.
    Summary,
    /// `reasoning_summary_part.done`의 조각 구분자 `\n\n`.
    SummaryPartDone,
    Raw,
}

#[derive(Debug)]
struct Entry {
    output_index: Option<u64>,
    item_id: Option<String>,
    content_idx: usize,
    kind: Kind,
    partial: String,
    done: bool,
    /// 추론 항목의 요약 조각 수(`output_item.added`의 `summary` 길이 + `reasoning_summary_part.added` 수).
    /// 원본은 조각이 하나도 없으면 요약 델타를 버린다(`openai-responses-shared.ts:723`의 `if (lastPart)`).
    summary_parts: usize,
    /// 스트림으로 받은 요약 글(조각 끝의 `\n\n` 포함). 원본 `summaryBuffer`.
    summary_buffer: String,
    /// 스트림으로 받은 원문 추론 글. 원본 `rawBuffer`.
    raw_buffer: String,
    /// `reasoning_summary_start`를 냈는가(원본 `summaryStarted`).
    summary_started: bool,
}

/// Responses SSE → `AssistantMessageEvent` 상태 머신. 순수(네트워크 없음).
pub struct Decoder {
    asm: Assembler,
    model: Model,
    entries: Vec<Entry>,
    /// 끝난 출력 항목의 원본(`response.output_item.done`의 `item`). 응답이 끝나면 메시지의 `providerPayload`가 된다.
    native_items: Vec<Value>,
    /// 요청에 실어 보낸 `service_tier`. 응답이 등급을 알려 주지 않으면 이것으로 비용 배수를 정한다.
    request_tier: Option<String>,
    /// Codex 응답(`openai-codex-responses`)인가. 추론 요약 시작 시점이 다르다.
    codex: bool,
    /// Codex SSE 오류 이벤트로 끝났을 때 그 오류의 재시도 가능 여부와 공급자 코드(원본 `CodexProviderStreamError`).
    codex_error: Option<(bool, Option<String>)>,
}

fn map_status(status: Option<&str>) -> StopReason {
    match status {
        Some("incomplete") => StopReason::Length,
        Some("failed") | Some("cancelled") => StopReason::Error,
        _ => StopReason::Stop,
    }
}

fn failure_message(resp: &Value) -> String {
    if let Some(err) = resp.get("error").filter(|e| e.is_object()) {
        let code = err.get("code").and_then(Value::as_str).unwrap_or("unknown");
        let message = err.get("message").and_then(Value::as_str).unwrap_or("no message");
        return format!("{code}: {message}");
    }
    if let Some(reason) = resp.pointer("/incomplete_details/reason").and_then(Value::as_str) {
        return format!("incomplete: {reason}");
    }
    if let Some(reason) = resp.pointer("/status_details/reason").and_then(Value::as_str) {
        return format!("status_details: {reason}");
    }
    "Unknown error (no error details in response)".to_string()
}

impl Decoder {
    pub fn new(model: &Model) -> Self {
        Self { asm: Assembler::new(model), model: model.clone(), entries: Vec::new(), native_items: Vec::new(), request_tier: None, codex: model.api == Api::OpenAiCodexResponses, codex_error: None }
    }

    /// Codex SSE 오류 이벤트로 끝났으면 (재시도 가능 여부, 공급자 코드).
    pub(crate) fn codex_error(&self) -> Option<&(bool, Option<String>)> {
        self.codex_error.as_ref()
    }

    /// 보낸 요청 본문의 `service_tier`를 기억한다(원본 `processResponsesStream`의 `serviceTier`·codex `requestBodyForState.service_tier`).
    pub fn with_request_tier(mut self, tier: Option<&str>) -> Self {
        self.request_tier = tier.map(str::to_string);
        self
    }

    /// 원본이 OpenAI SDK 스트림(`Stream.fromSSEResponse`)으로 읽는 API(OpenAI·Azure). Codex는 `readSseJson`이다.
    fn sdk_stream(&self) -> bool {
        matches!(self.model.api, gjc_core::Api::OpenAiResponses | gjc_core::Api::AzureOpenAiResponses)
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
        if data.is_empty() || data == "[DONE]" {
            return out;
        }
        let v: Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(_) => {
                // OpenAI·Azure는 원본이 SDK 스트림(`Stream.fromSSEResponse`)으로 읽는다. SDK는 기본 로거(`console`)로
                // 두 줄을 stderr에 찍고 `JSON.parse` 오류를 그대로 던진다. Codex는 `readSseJson`이라 찍지 않는다.
                if self.sdk_stream() {
                    eprintln!("Could not parse message into JSON: {}", sse.data);
                    eprintln!("{}", crate::jsc_json::bun_inspect_strings("From chunk:", &sse.sdk_raw()));
                }
                self.fail_inner(Failure::error(crate::jsc_json::sse_parse_failure(&sse.data)), &mut out);
                return out;
            }
        };
        // SDK 스트림은 본문에 참으로 읽히는 `error`가 있으면 `APIError`(상태 없음)를 던진다. Codex(`readSseJson`)는 보지 않는다.
        if self.sdk_stream()
            && let Some(error) = v.get("error").filter(|e| js_truthy(e))
        {
            self.fail_inner(Failure::error(sdk_api_error_message(error)), &mut out);
            return out;
        }
        if let Err(f) = self.handle(&v, &mut out) {
            self.fail_inner(f, &mut out);
        }
        out
    }

    /// EOF에서 호출한다. 종결 이벤트(`response.completed` 등) 없이 끝났다면 오류로 닫는다.
    pub fn finish(&mut self) -> Vec<E> {
        if self.asm.is_terminal() {
            return Vec::new();
        }
        // 원본 `unexpectedResponsesStreamEndError`(OpenAI·Azure)와 Codex의 EOF 문구.
        let message = if self.model.api == gjc_core::Api::OpenAiCodexResponses {
            "Codex stream ended before terminal completion event"
        } else {
            "Upstream response stream ended before a terminal response event"
        };
        self.fail(Failure::interrupted(message))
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
        self.flag_truncated_tools();
        self.asm.fail(out, f);
    }

    fn flag_truncated_tools(&mut self) {
        for e in &mut self.entries {
            if e.done || !matches!(e.kind, Kind::Function | Kind::Custom) {
                continue;
            }
            if let Some(AssistantContent::ToolCall(tc)) = self.asm.msg.content.get_mut(e.content_idx) {
                if e.kind == Kind::Function {
                    let ta = finalize_tool_arguments(&e.partial);
                    tc.arguments = ta.arguments;
                }
                tc.incomplete_arguments = Some(true);
                tc.incomplete_arguments_reason = Some("truncated".into());
            }
            e.done = true;
        }
    }

    fn resolve(&self, v: &Value, item: Option<&Value>) -> Option<usize> {
        let oi = v.get("output_index").and_then(Value::as_u64);
        let iid = v.get("item_id").and_then(Value::as_str).or_else(|| item.and_then(|i| i.get("id")).and_then(Value::as_str));
        if let Some(oi) = oi
            && let Some(p) = self.entries.iter().position(|e| e.output_index == Some(oi)) {
                return Some(p);
            }
        if let Some(iid) = iid
            && let Some(p) = self.entries.iter().position(|e| e.item_id.as_deref() == Some(iid)) {
                return Some(p);
            }
        self.entries.iter().rposition(|e| !e.done).or(self.entries.len().checked_sub(1))
    }

    fn push_entry(&mut self, v: &Value, item: &Value, kind: Kind, block: AssistantContent) -> usize {
        let content_idx = self.asm.msg.content.len();
        self.asm.msg.content.push(block);
        self.asm.mark_first_token();
        self.entries.push(Entry {
            output_index: v.get("output_index").and_then(Value::as_u64),
            item_id: item.get("id").and_then(Value::as_str).map(str::to_string),
            content_idx,
            kind,
            partial: String::new(),
            done: false,
            summary_parts: item.get("summary").and_then(Value::as_array).map_or(0, Vec::len),
            summary_buffer: String::new(),
            raw_buffer: String::new(),
            summary_started: false,
        });
        content_idx
    }

    fn handle(&mut self, v: &Value, out: &mut Vec<E>) -> Result<(), Failure> {
        let ty = v.get("type").and_then(Value::as_str).unwrap_or("");
        match ty {
            // Codex는 응답 id를 끝(`handleResponseCompleted`)에서만 싣는다.
            "response.created" if !self.codex => {
                if let Some(id) = v.pointer("/response/id").and_then(Value::as_str) {
                    self.asm.msg.response_id = Some(id.to_string());
                }
            }
            "response.output_item.added" => self.item_added(v, out),
            "response.reasoning_summary_part.added" => {
                // 원본 Responses(`openai-responses-shared.ts:708`)는 첫 조각에서 `reasoning_summary_start`를 내고,
                // Codex(`handleReasoningSummaryPartAdded`)는 조각만 더한다(시작은 첫 요약 글 델타에서).
                let codex = self.codex;
                if let Some(p) = self.resolve(v, None)
                    && let Some(e) = self.entries.get_mut(p)
                    && e.kind == Kind::Reasoning
                {
                    e.summary_parts += 1;
                    if !codex && !e.summary_started {
                        e.summary_started = true;
                        let idx = e.content_idx;
                        out.push(E::ReasoningSummaryStart { content_index: idx, partial: self.asm.msg.snapshot() });
                    }
                }
            }
            "response.reasoning_summary_text.delta" => {
                let delta = v.get("delta").and_then(Value::as_str).unwrap_or("");
                self.thinking_delta(v, delta, ThinkingSource::Summary, out);
            }
            "response.reasoning_summary_part.done" => self.thinking_delta(v, "\n\n", ThinkingSource::SummaryPartDone, out),
            "response.reasoning_text.delta" => {
                let delta = v.get("delta").and_then(Value::as_str).unwrap_or("");
                self.thinking_delta(v, delta, ThinkingSource::Raw, out);
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                let delta = v.get("delta").and_then(Value::as_str).unwrap_or("");
                if let Some(p) = self.resolve(v, None)
                    && let Some(e) = self.entries.get(p)
                        && e.kind == Kind::Message {
                            let idx = e.content_idx;
                            if let Some(AssistantContent::Text(t)) = self.asm.msg.content.get_mut(idx) {
                                t.text.push_str(delta);
                            }
                            out.push(E::TextDelta { content_index: idx, delta: delta.to_string(), partial: self.asm.msg.snapshot() });
                        }
            }
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
                let delta = v.get("delta").and_then(Value::as_str).unwrap_or("");
                self.tool_delta(v, delta, out);
            }
            "response.function_call_arguments.done" | "response.custom_tool_call_input.done" => {
                if let Some(p) = self.resolve(v, None) {
                    let full = v.get("arguments").or_else(|| v.get("input")).and_then(Value::as_str);
                    if let (Some(full), Some(e)) = (full, self.entries.get_mut(p)) {
                        e.partial = full.to_string();
                        if e.kind == Kind::Custom
                            && let Some(AssistantContent::ToolCall(tc)) = self.asm.msg.content.get_mut(e.content_idx) {
                                tc.arguments = json!({"input": full});
                            }
                    }
                }
            }
            "response.output_item.done" => self.item_done(v, out),
            "response.completed" => self.complete(v, false, out)?,
            "response.incomplete" => self.complete(v, true, out)?,
            "error" | "response.failed" if self.codex => {
                let error = crate::codex::stream_error(v);
                self.codex_error = Some((error.retryable, error.code.clone()));
                return Err(error.into_failure());
            }
            "response.failed" => {
                let resp = v.get("response").unwrap_or(&Value::Null);
                return Err(Failure { message: failure_message(resp), code: Some("upstream_stream_interrupted".into()), ..Default::default() });
            }
            "error" => {
                let code = v.get("code").and_then(Value::as_str).map(str::to_string);
                let message = v.get("message").and_then(Value::as_str).unwrap_or("");
                return Err(Failure {
                    message: format!("Error Code {}: {}", code.as_deref().unwrap_or("unknown"), message),
                    code: Some("upstream_stream_interrupted".into()),
                    transport: code.map(|c| json!({"kind": "transport", "providerCode": c})),
                    ..Default::default()
                });
            }
            _ => {}
        }
        Ok(())
    }

    fn item_added(&mut self, v: &Value, out: &mut Vec<E>) {
        let item = v.get("item").unwrap_or(&Value::Null);
        let item_id = item.get("id").and_then(Value::as_str);
        match item.get("type").and_then(Value::as_str).unwrap_or("") {
            "reasoning" => {
                let block = AssistantContent::Thinking(ThinkingContent {
                    thinking: String::new(),
                    // Codex는 생각 블록에 항목 id를 싣지 않는다(`openai-codex-responses.ts`에는 `itemId` 대입이 없다).
                    item_id: item_id.filter(|_| self.model.api != gjc_core::Api::OpenAiCodexResponses).map(str::to_string),
                    ..Default::default()
                });
                let idx = self.push_entry(v, item, Kind::Reasoning, block);
                out.push(E::ThinkingStart { content_index: idx, partial: self.asm.msg.snapshot() });
            }
            "message" => {
                let block = AssistantContent::Text(TextContent { text: String::new(), text_signature: None });
                let idx = self.push_entry(v, item, Kind::Message, block);
                out.push(E::TextStart { content_index: idx, partial: self.asm.msg.snapshot() });
            }
            ty @ ("function_call" | "custom_tool_call") => {
                let call_id = item.get("call_id").and_then(Value::as_str).filter(|s| !s.is_empty());
                let id = match (call_id, item_id) {
                    (Some(c), Some(i)) => format!("{c}|{i}"),
                    (Some(c), None) => c.to_string(),
                    (None, Some(i)) => format!("fc_{}", short_hash(i)),
                    (None, None) => format!("fc_{}", short_hash(&self.asm.msg.content.len().to_string())),
                };
                let name = item.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                let (kind, arguments, partial) = if ty == "custom_tool_call" {
                    let input = item.get("input").and_then(Value::as_str).unwrap_or("").to_string();
                    (Kind::Custom, json!({"input": input}), input)
                } else {
                    (Kind::Function, json!({}), String::new())
                };
                // 자유 형식 호출은 와이어 이름을 `custom_wire_name`에 남긴다(원본 `customWireName`): 에이전트 루프가 이 이름으로 도구를 찾고,
                // 이력을 다시 보낼 때 `custom_tool_call`로 되돌린다.
                let custom_wire_name = (kind == Kind::Custom).then(|| name.clone());
                let block = AssistantContent::ToolCall(ToolCall { id, name, arguments, custom_wire_name, ..Default::default() });
                let idx = self.push_entry(v, item, kind, block);
                if let Some(e) = self.entries.last_mut() {
                    e.partial = partial;
                }
                out.push(E::ToolCallStart { content_index: idx, partial: self.asm.msg.snapshot() });
            }
            _ => {}
        }
    }

    /// 원본 `openai-responses-shared.ts:718-765`: 요약 델타는 요약 조각이 있을 때만 받고, 받은 글은 블록과 버퍼 양쪽에 쌓는다.
    fn thinking_delta(&mut self, v: &Value, delta: &str, source: ThinkingSource, out: &mut Vec<E>) {
        let Some(p) = self.resolve(v, None) else { return };
        let Some(e) = self.entries.get_mut(p) else { return };
        if e.kind != Kind::Reasoning {
            return;
        }
        let idx = e.content_idx;
        match source {
            ThinkingSource::Summary | ThinkingSource::SummaryPartDone => {
                // Codex(`handleReasoningSummaryTextDelta`)는 요약 글 델타가 오면 조각이 없어도 먼저 시작을 낸다.
                if self.codex && matches!(source, ThinkingSource::Summary) && !e.summary_started {
                    e.summary_started = true;
                    out.push(E::ReasoningSummaryStart { content_index: idx, partial: self.asm.msg.snapshot() });
                }
                if e.summary_parts == 0 {
                    return;
                }
                e.summary_buffer.push_str(delta);
            }
            ThinkingSource::Raw => e.raw_buffer.push_str(delta),
        }
        if let Some(AssistantContent::Thinking(t)) = self.asm.msg.content.get_mut(idx) {
            t.thinking.push_str(delta);
        }
        let partial = self.asm.msg.snapshot();
        out.push(match source {
            ThinkingSource::Raw => E::ThinkingDelta { content_index: idx, delta: delta.to_string(), partial },
            _ => E::ReasoningSummaryDelta { content_index: idx, delta: delta.to_string(), partial },
        });
    }

    fn tool_delta(&mut self, v: &Value, delta: &str, out: &mut Vec<E>) {
        let Some(p) = self.resolve(v, None) else { return };
        let Some(e) = self.entries.get_mut(p) else { return };
        let idx = e.content_idx;
        let kind = e.kind;
        let arguments = match kind {
            Kind::Function => {
                e.partial.push_str(delta);
                parse_streaming_json(&e.partial)
            }
            Kind::Custom => {
                e.partial.push_str(delta);
                json!({"input": e.partial})
            }
            _ => return,
        };
        if let Some(AssistantContent::ToolCall(tc)) = self.asm.msg.content.get_mut(idx) {
            tc.arguments = arguments;
        }
        out.push(E::ToolCallDelta { content_index: idx, delta: delta.to_string(), partial: self.asm.msg.snapshot() });
    }

    fn item_done(&mut self, v: &Value, out: &mut Vec<E>) {
        let item = v.get("item").unwrap_or(&Value::Null);
        // 원본 `onOutputItemDone`: 블록으로 풀리든 말든 끝난 항목은 모두 그대로 모아 둔다.
        self.native_items.push(item.clone());
        let Some(p) = self.resolve(v, Some(item)) else { return };
        let (idx, kind, streamed, already, summary_buffer, raw_buffer, summary_started) = match self.entries.get_mut(p) {
            Some(e) => (
                e.content_idx,
                e.kind,
                e.partial.clone(),
                e.done,
                std::mem::take(&mut e.summary_buffer),
                std::mem::take(&mut e.raw_buffer),
                e.summary_started,
            ),
            None => return,
        };
        if already {
            return;
        }
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
        match (kind, item_type) {
            (Kind::Reasoning, "reasoning") => {
                // 원본 `openai-responses-shared.ts:862-893`. 스트림으로 받은 요약에 실제 글이 있으면 그것을 쓰고(조각 끝의
                // `\n\n` 포함), 구분자뿐이면 끝난 항목의 `summary`를 `\n\n`으로 이어 쓴다. 원문은 스트림 버퍼가 먼저이고,
                // 없으면 `content`의 첫 조각이 `reasoning_text`일 때 그 글이다.
                let item_summary = item
                    .get("summary")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().map(|p| p.get("text").and_then(Value::as_str).unwrap_or("")).collect::<Vec<_>>().join("\n\n"))
                    .unwrap_or_default();
                let summary = if summary_buffer.trim().is_empty() { item_summary } else { summary_buffer };
                let raw = if raw_buffer.is_empty() {
                    item.pointer("/content/0")
                        .filter(|c| c.get("type").and_then(Value::as_str) == Some("reasoning_text"))
                        .and_then(|c| c.get("text").and_then(Value::as_str))
                        .unwrap_or("")
                        .to_string()
                } else {
                    raw_buffer
                };
                if let Some(AssistantContent::Thinking(t)) = self.asm.msg.content.get_mut(idx) {
                    t.thinking_signature = Some(item.to_string());
                    let provenance = match (summary.is_empty(), raw.is_empty()) {
                        (false, true) => Some("summary"),
                        (true, false) => Some("raw"),
                        (false, false) => Some("mixed"),
                        (true, true) => None,
                    };
                    t.provenance = provenance.map(str::to_string);
                    // 요약이 있으면 원문 추론을 화면 글에 넣지 않는다. 둘 다 비면 빈 글이 된다(원본 893줄).
                    t.thinking = if summary.is_empty() { raw.clone() } else { summary.clone() };
                    if !summary.is_empty() {
                        t.summary_text = Some(summary.clone());
                    }
                    if !raw.is_empty() {
                        t.raw_text = Some(raw);
                    }
                }
                if let Some(AssistantContent::Thinking(_)) = self.asm.msg.content.get(idx)
                    && !summary.is_empty()
                {
                    // 원본 913줄: 끝난 항목의 `summary`에서만 요약을 얻었으면 시작을 아직 내지 않았으므로 여기서 낸다.
                    if !summary_started {
                        out.push(E::ReasoningSummaryStart { content_index: idx, partial: self.asm.msg.snapshot() });
                    }
                    out.push(E::ReasoningSummaryEnd { content_index: idx, content: summary, partial: self.asm.msg.snapshot() });
                }
                if let Some(AssistantContent::Thinking(t)) = self.asm.msg.content.get(idx) {
                    out.push(E::ThinkingEnd { content_index: idx, content: t.thinking.clone(), partial: self.asm.msg.snapshot() });
                }
            }
            (Kind::Message, "message") => {
                let parts: String = item
                    .get("content")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|p| match p.get("type").and_then(Value::as_str) {
                                Some("output_text") => p.get("text").and_then(Value::as_str),
                                Some("refusal") => p.get("refusal").and_then(Value::as_str),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .concat()
                    })
                    .unwrap_or_default();
                if let Some(AssistantContent::Text(t)) = self.asm.msg.content.get_mut(idx) {
                    if !parts.is_empty() || t.text.is_empty() {
                        t.text = parts;
                    }
                    if let Some(id) = item.get("id").and_then(Value::as_str) {
                        t.text_signature = Some(encode_text_signature(id, item.get("phase").and_then(Value::as_str)));
                    }
                }
                if let Some(AssistantContent::Text(t)) = self.asm.msg.content.get(idx) {
                    out.push(E::TextEnd { content_index: idx, content: t.text.clone(), partial: self.asm.msg.snapshot() });
                }
            }
            (Kind::Function, "function_call") => {
                let final_args = item.get("arguments").and_then(Value::as_str).unwrap_or("");
                let (arguments, incomplete) = if final_args.trim().is_empty() {
                    let ta = finalize_tool_arguments(&streamed);
                    (ta.arguments, ta.incomplete)
                } else {
                    match serde_json::from_str::<Value>(final_args) {
                        Ok(obj @ Value::Object(_)) => {
                            let conflict = !streamed.trim().is_empty()
                                && serde_json::from_str::<Value>(&streamed).is_ok_and(|s| s != obj);
                            (obj, if conflict { Some("conflicting") } else { None })
                        }
                        _ => (parse_streaming_json(final_args), Some("malformed")),
                    }
                };
                let mut call = None;
                if let Some(AssistantContent::ToolCall(tc)) = self.asm.msg.content.get_mut(idx) {
                    tc.arguments = arguments;
                    // 원본: 블록의 이전 표지를 지우고 최종 원문(`rawArguments`)으로 다시 잰다.
                    tc.escaped_non_ascii_arguments = None;
                    tc.escaped_unicode_argument_evidence = None;
                    capture_unicode_escape_evidence(tc, if final_args.trim().is_empty() { &streamed } else { final_args });
                    if let Some(r) = incomplete {
                        tc.incomplete_arguments = Some(true);
                        tc.incomplete_arguments_reason = Some(r.to_string());
                    }
                    if let (Some(c), Some(i)) =
                        (item.get("call_id").and_then(Value::as_str).filter(|s| !s.is_empty()), item.get("id").and_then(Value::as_str))
                    {
                        tc.id = format!("{c}|{i}");
                    }
                    call = Some(tc.clone());
                }
                if let Some(tool_call) = call {
                    out.push(E::ToolCallEnd { content_index: idx, tool_call, partial: self.asm.msg.snapshot() });
                }
            }
            (Kind::Custom, "custom_tool_call") => {
                let raw = item.get("input").and_then(Value::as_str).unwrap_or(&streamed).to_string();
                let mut call = None;
                if let Some(AssistantContent::ToolCall(tc)) = self.asm.msg.content.get_mut(idx) {
                    tc.arguments = json!({"input": raw});
                    call = Some(tc.clone());
                }
                if let Some(tool_call) = call {
                    out.push(E::ToolCallEnd { content_index: idx, tool_call, partial: self.asm.msg.snapshot() });
                }
            }
            _ => return,
        }
        if let Some(e) = self.entries.get_mut(p) {
            e.done = true;
        }
    }

    fn close_open_blocks(&mut self, out: &mut Vec<E>) {
        let open: Vec<(usize, Kind)> = self.entries.iter().filter(|e| !e.done).map(|e| (e.content_idx, e.kind)).collect();
        for (idx, kind) in open {
            match (kind, self.asm.msg.content.get(idx)) {
                (Kind::Reasoning, Some(AssistantContent::Thinking(t))) => {
                    out.push(E::ThinkingEnd { content_index: idx, content: t.thinking.clone(), partial: self.asm.msg.snapshot() });
                }
                (Kind::Message, Some(AssistantContent::Text(t))) => {
                    out.push(E::TextEnd { content_index: idx, content: t.text.clone(), partial: self.asm.msg.snapshot() });
                }
                _ => {}
            }
        }
        // 끝나지 않은 도구 호출은 잘렸다고 표시하고 종료 이벤트를 낸다.
        let tools: Vec<usize> =
            self.entries.iter().filter(|e| !e.done && matches!(e.kind, Kind::Function | Kind::Custom)).map(|e| e.content_idx).collect();
        self.flag_truncated_tools();
        for idx in tools {
            if let Some(AssistantContent::ToolCall(tc)) = self.asm.msg.content.get(idx) {
                out.push(E::ToolCallEnd { content_index: idx, tool_call: tc.clone(), partial: self.asm.msg.snapshot() });
            }
        }
        for e in &mut self.entries {
            e.done = true;
        }
    }

    fn complete(&mut self, v: &Value, incomplete: bool, out: &mut Vec<E>) -> Result<(), Failure> {
        let resp = v.get("response").unwrap_or(&Value::Null);
        let status = resp.get("status").and_then(Value::as_str);
        if let Some(id) = resp.get("id").and_then(Value::as_str)
            && self.asm.msg.response_id.is_none() {
                self.asm.msg.response_id = Some(id.to_string());
            }
        if matches!(status, Some("failed") | Some("cancelled")) {
            return Err(Failure { message: failure_message(resp), code: Some("upstream_stream_interrupted".into()), ..Default::default() });
        }
        if let Some(u) = resp.get("usage").filter(|u| u.is_object()) {
            let get = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
            let cached = u.pointer("/input_tokens_details/cached_tokens").and_then(Value::as_u64).unwrap_or(0);
            let input_tokens = get("input_tokens");
            let cache_write = u
                .pointer("/input_tokens_details/cache_write_tokens")
                .and_then(Value::as_u64)
                .filter(|w| cached + w <= input_tokens)
                .unwrap_or(0);
            let usage = &mut self.asm.msg.usage;
            usage.input = input_tokens.saturating_sub(cached).saturating_sub(cache_write);
            usage.output = get("output_tokens");
            usage.cache_read = cached;
            usage.cache_write = cache_write;
            usage.total_tokens = get("total_tokens");
            usage.reasoning_tokens = u.pointer("/output_tokens_details/reasoning_tokens").and_then(Value::as_u64).filter(|r| *r > 0);
            calculate_cost(&self.model, &mut self.asm.msg.usage);
        }
        // 원본: 응답이 알려 준 등급, 없으면 보낸 등급으로 `serviceTier`를 적고 비용에 등급 배수를 곱한다(codex는 배수가 다르다).
        let tier = gjc_core::model::parse_resolved_service_tier(resp.get("service_tier").and_then(Value::as_str))
            .or(self.request_tier.as_deref())
            .map(str::to_string);
        crate::common::apply_service_tier_cost(&mut self.asm.msg.usage, tier.as_deref(), self.model.api == gjc_core::Api::OpenAiCodexResponses);
        if let Some(t) = tier.filter(|t| gjc_core::model::parse_resolved_service_tier(Some(t)).is_some()) {
            self.asm.msg.extra.insert("serviceTier".into(), json!(t));
        }
        self.asm.msg.stop_reason = if incomplete { StopReason::Length } else { map_status(status) };
        if self.asm.msg.stop_reason == StopReason::Length && resp.pointer("/incomplete_details/reason").and_then(Value::as_str) == Some("content_filter") {
            self.asm.msg.error_message = Some(
                "Provider reported content_filter: the response was stopped by content filtering, not an output-token limit.".into(),
            );
        }
        self.close_open_blocks(out);
        if self.asm.msg.stop_reason == StopReason::Stop && self.asm.msg.tool_calls().next().is_some() {
            self.asm.msg.stop_reason = StopReason::ToolUse;
        }
        // 끝까지 받은 응답만 출력 항목을 실어 둔다(`openai-responses.ts:474`). 오류로 끝난 응답에는 없다.
        // Azure는 출력 항목을 저장하지 않는다(`azure-openai-responses.ts`에는 `providerPayload`가 없다).
        let items = std::mem::take(&mut self.native_items);
        if self.model.api != gjc_core::Api::AzureOpenAiResponses {
            self.asm.msg.extra.insert("providerPayload".into(), history_payload(&self.model.provider, items));
        }
        self.asm.done(out);
        Ok(())
    }
}

/// JS 참 판정(`if (data.error)`).
fn js_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// OpenAI SDK `APIError.makeMessage(undefined, error, undefined)`: `error.message`(문자열이 아니면 JSON),
/// 없으면 `error` 전체의 JSON.
fn sdk_api_error_message(error: &Value) -> String {
    match error.get("message").filter(|m| js_truthy(m)) {
        Some(Value::String(m)) => m.clone(),
        Some(m) => m.to_string(),
        None => error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sse::SseParser;
    use crate::testutil::{check_invariants, model};
    use gjc_core::{Api, ImageContent, ToolResultMessage, ToolSpec};

    fn m() -> Model {
        let mut m = model(Api::OpenAiResponses, "openai", "gpt-5");
        m.base_url = "https://api.openai.com/v1".into();
        m
    }

    fn tool_result(id: &str, content: Vec<UserContentBlock>) -> Message {
        Message::ToolResult(ToolResultMessage {
            tool_call_id: id.into(),
            tool_name: "read".into(),
            content,
            details: None,
            is_error: false,
            timestamp: 9,
        })
    }

    #[test]
    fn cache_retention_controls_24h_and_relay_session_headers() {
        let ctx = Context { system_prompt: vec![], messages: vec![Message::user_text("hi")], tools: None };
        let opts = StreamOptions { api_key: Some("k".into()), session_id: Some("sid".into()), ..Default::default() };
        // 긴 보존은 공식 주소에만 `24h`다.
        let mut official = m();
        official.cache_retention = Some(gjc_core::CacheRetention::Long);
        assert_eq!(build_request(&official, &ctx, &opts).body["prompt_cache_retention"], "24h");
        let mut relay = model(Api::OpenAiResponses, "relay", "r");
        relay.base_url = "http://127.0.0.1:9/v1".into();
        relay.cache_retention = Some(gjc_core::CacheRetention::Long);
        let r = build_request(&relay, &ctx, &opts);
        assert!(r.body.get("prompt_cache_retention").is_none());
        assert_eq!(r.header("session_id"), Some("sid"), "루프백 중계는 세션 헤더를 보낸다");
        // 보존 none이면 중계에 세션 헤더를 보내지 않지만 캐시 키는 남는다(원본 실측).
        relay.cache_retention = Some(gjc_core::CacheRetention::None);
        let none = build_request(&relay, &ctx, &opts);
        assert!(none.header("session_id").is_none() && none.header("x-client-request-id").is_none());
        assert_eq!(none.body["prompt_cache_key"], "sid");
        // 공식 OpenAI는 캐시를 꺼도 세션 헤더를 유지한다.
        official.cache_retention = Some(gjc_core::CacheRetention::None);
        assert_eq!(build_request(&official, &ctx, &opts).header("session_id"), Some("sid"));
    }

    #[test]
    fn id_helpers() {
        assert_eq!(normalize_prompt_cache_key("sess-1"), "sess-1");
        let long = "s".repeat(80);
        assert!(normalize_prompt_cache_key(&long).starts_with("pc_"));
        assert_eq!(normalize_responses_tool_call_id("call_1|item.2"), "call_1|fc_item_2");
        assert_eq!(normalize_responses_tool_call_id("call_1|fc_9"), "call_1|fc_9");
        let single = normalize_responses_tool_call_id("toolu_01");
        assert!(single.starts_with("call_") && single.contains("|fc_"));
        assert_eq!(split_call_id("a|b"), ("a".to_string(), "b".to_string()));
        assert_eq!(parse_text_signature(&encode_text_signature("msg_x", Some("final_answer"))), (Some("msg_x".into()), Some("final_answer".into())));
        assert_eq!(parse_text_signature("legacy_id"), (Some("legacy_id".into()), None));
    }

    #[test]
    fn request_core_fields() {
        let model = m();
        let mut a = AssistantMessage::empty("openai-responses", "openai", "gpt-5");
        a.content = vec![
            AssistantContent::Thinking(ThinkingContent {
                thinking: "요약".into(),
                thinking_signature: Some(r#"{"type":"reasoning","id":"rs_1","summary":[]}"#.into()),
                ..Default::default()
            }),
            AssistantContent::Text(TextContent { text: "안내".into(), text_signature: Some(encode_text_signature("msg_a", Some("final_answer"))) }),
            AssistantContent::ToolCall(ToolCall { id: "call_1|fc_1".into(), name: "read".into(), arguments: json!({"path": "a"}), ..Default::default() }),
        ];
        a.stop_reason = StopReason::ToolUse;
        let user = Message::User(UserMessage { provider_payload: None,
            content: UserContent::Blocks(vec![
                UserContentBlock::text("봐"),
                UserContentBlock::Image(ImageContent { data: "QUJD".into(), mime_type: "image/png".into() }),
            ]),
            synthetic: None, custom: None,
            attribution: None,
            timestamp: 1,
        });
        let ctx = Context {
            system_prompt: vec!["시스템".into(), "둘째".into()],
            messages: vec![
                user,
                Message::Assistant(a),
                tool_result("call_1|fc_1", vec![UserContentBlock::text("결과")]),
                Message::user_text("다음"),
                tool_result("zzz", vec![UserContentBlock::text("고아")]),
            ],
            tools: Some(vec![ToolSpec { name: "read".into(), description: "읽기".into(), parameters: json!({"type":"object","properties":{}}), ..Default::default() }]),
        };
        let opts = StreamOptions { api_key: Some("sk".into()), reasoning: Some(Effort::Medium), session_id: Some("sess-1".into()), ..Default::default() };
        let r = build_request(&model, &ctx, &opts);
        assert_eq!(r.url, "https://api.openai.com/v1/responses");
        assert_eq!(r.header("authorization"), Some("Bearer sk"));
        let b = &r.body;
        assert_eq!(b["model"], "gpt-5");
        assert_eq!(b["stream"], true);
        assert_eq!(b["store"], false);
        assert_eq!(b["stream_options"], json!({"include_obfuscation": false}));
        assert_eq!(b["prompt_cache_key"], "sess-1");
        assert_eq!(b["max_output_tokens"], 32000);
        assert_eq!(b["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(b["reasoning"], json!({"effort": "medium", "summary": "auto"}));
        // 사고 숨김(원본 `reasoningSummary: null`): 요약을 빼고, 강도를 요청받지 않아도 `medium`으로 싣는다(gpt-5 지시도 붙지 않음).
        let hidden = |reasoning| build_request(&model, &ctx, &StreamOptions { reasoning, hide_thinking_summary: true, ..Default::default() }).body;
        assert_eq!(hidden(Some(Effort::High))["reasoning"], json!({"effort": "high"}));
        let quiet = hidden(None);
        assert_eq!(quiet["reasoning"], json!({"effort": "medium"}));
        assert!(!quiet["input"].to_string().contains("Juice"));
        assert!(b.get("instructions").is_none(), "추론 모델 + OpenAI 호스트는 developer 입력 항목으로 보낸다");
        // 공급자 openai는 원본 `supportsStrictMode`라 도구를 strict로 강제한다.
        assert_eq!(b["tools"][0], json!({"type":"function","name":"read","description":"읽기","parameters":{"type":"object","properties":{},"required":[],"additionalProperties":false},"strict":true}));
        let input = b["input"].as_array().unwrap();
        assert_eq!(input[0], json!({"role": "developer", "content": "시스템"}));
        assert_eq!(input[1], json!({"role": "developer", "content": "둘째"}));
        assert_eq!(input[2]["content"][0], json!({"type": "input_text", "text": "봐"}));
        assert_eq!(input[2]["content"][1], json!({"type": "input_image", "detail": "auto", "image_url": "data:image/png;base64,QUJD"}));
        assert_eq!(input[3]["type"], "reasoning");
        assert_eq!(input[4]["type"], "message");
        assert_eq!(input[4]["id"], "msg_a");
        assert_eq!(input[4]["phase"], "final_answer");
        assert_eq!(input[4]["content"][0]["annotations"], json!([]));
        assert_eq!(input[5], json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read", "arguments": "{\"path\":\"a\"}"}));
        assert_eq!(input[6], json!({"type": "function_call_output", "call_id": "call_1", "output": "결과"}));
        assert_eq!(input.len(), 9, "열린 도구 호출 창 밖의 고아 결과는 stale user 메시지로 강등된다");
        assert_eq!(input[7]["role"], "user");
        assert_eq!(input[8]["role"], "user");
        assert!(input[8]["content"][0]["text"].as_str().unwrap().starts_with("<stale-tool-result tool=\"read\" id=\"zzz\">"));
    }

    #[test]
    fn composer_모델이면_규율_문구가_instructions_맨_앞에_들어간다() {
        let mut model = m();
        model.base_url = "https://proxy.example.com/v1".into();
        model.provider = "grok-build".into();
        model.id = "grok-composer-2.5-fast".into();
        let ctx = Context { system_prompt: vec!["a".into(), "b".into()], messages: vec![Message::user_text("hi")], tools: None };
        let b = build_request(&model, &ctx, &StreamOptions::default()).body;
        assert_eq!(b["instructions"], format!("{COMPOSER_EDIT_DISCIPLINE_PROMPT}\n\na\n\nb"));
        // 호스트 프롬프트가 없어도 들어간다.
        let none = Context { system_prompt: vec![], messages: vec![Message::user_text("hi")], tools: None };
        assert_eq!(build_request(&model, &none, &StreamOptions::default()).body["instructions"], COMPOSER_EDIT_DISCIPLINE_PROMPT);
        // developer 입력 항목 경로(추론 모델 + OpenAI 호스트)에서도 맨 앞이다.
        let mut dev = m();
        dev.id = "composer-1".into();
        let b = build_request(&dev, &ctx, &StreamOptions::default()).body;
        assert_eq!(b["input"][0], json!({"role": "developer", "content": COMPOSER_EDIT_DISCIPLINE_PROMPT}));
        assert_eq!(b["input"][1], json!({"role": "developer", "content": "a"}));
        // composer가 아니면 그대로다.
        model.id = "grok-4.3".into();
        assert_eq!(build_request(&model, &ctx, &StreamOptions::default()).body["instructions"], "a\n\nb");
    }

    #[test]
    fn instructions_for_non_developer_hosts_and_gpt5_juice() {
        let mut model = m();
        model.base_url = "https://proxy.example.com/v1".into();
        model.provider = "custom".into();
        let ctx = Context { system_prompt: vec!["a".into(), "b".into()], messages: vec![Message::user_text("hi")], tools: None };
        let b = build_request(&model, &ctx, &StreamOptions::default()).body;
        assert_eq!(b["instructions"], "a\n\nb");
        assert!(b.get("stream_options").is_none(), "provider가 openai일 때만 stream_options");
        // 추론 제어를 확인해 두지 않은 주소: 강도도 Juice 지시도 싣지 않는다. 암호화된 추론 내용은 늘 요청한다.
        let juice = json!({"role": "developer", "content": [{"type": "input_text", "text": "# Juice: 0 !important"}]});
        assert_ne!(b["input"].as_array().unwrap().last().unwrap(), &juice);
        assert_eq!(b["include"], json!(["reasoning.encrypted_content"]));
        let high = StreamOptions { reasoning: Some(Effort::High), ..Default::default() };
        let b = build_request(&model, &ctx, &high).body;
        assert!(b.get("reasoning").is_none(), "실측: 사용자 릴레이에는 --thinking high여도 reasoning이 없다");
        assert_eq!(b["include"], json!(["reasoning.encrypted_content"]));
        // `compat.supportsReasoningEffort: true`로 켜면 싣는다. 강도를 요청하지 않은 gpt-5 계열에는 Juice 지시가 붙는다.
        model.compat = json!({"supportsReasoningEffort": true});
        let b = build_request(&model, &ctx, &high).body;
        assert_eq!(b["reasoning"], json!({"effort": "high", "summary": "auto"}));
        let b = build_request(&model, &ctx, &StreamOptions::default()).body;
        assert_eq!(b["input"].as_array().unwrap().last().unwrap(), &juice);
        assert!(b.get("reasoning").is_none());
        // 추론 미지원 모델: include/reasoning 없음
        model.reasoning = false;
        let b = build_request(&model, &ctx, &StreamOptions { reasoning: Some(Effort::High), ..Default::default() }).body;
        assert!(b.get("include").is_none() && b.get("reasoning").is_none());
    }

    #[test]
    fn 도구_strict_예약_이름_custom_선택() {
        let read = ToolSpec { name: "read".into(), description: "읽기".into(), parameters: json!({"type": "object", "properties": {}}), ..Default::default() };
        let web = ToolSpec { name: "web_search".into(), description: "검색".into(), parameters: json!({"type": "object", "properties": {}}), ..Default::default() };
        let patch = ToolSpec {
            name: "edit".into(),
            description: "패치".into(),
            parameters: json!({"type": "object", "properties": {}}),
            custom_wire_name: Some("apply_patch".into()),
            custom_format: Some(json!({"syntax": "lark", "definition": "start: x"})),
        };
        let ctx = Context { system_prompt: vec![], messages: vec![Message::user_text("u")], tools: Some(vec![read.clone(), web.clone(), patch]) };
        // 공식 주소가 아닌 사용자 공급자는 strict를 끈다.
        let mut plain = m();
        plain.provider = "mock".into();
        plain.base_url = "http://127.0.0.1:9/v1".into();
        let b = build_request(&plain, &ctx, &StreamOptions::default()).body;
        assert_eq!(b["tools"][0]["strict"], false);
        assert!(b.get("parallel_tool_calls").is_none(), "자유 형식이 아닌 모델은 custom 도구가 없다");
        // 본가 주소면 공급자 id와 상관없이 strict.
        plain.base_url = "https://api.openai.com/v1".into();
        assert_eq!(build_request(&plain, &ctx, &StreamOptions::default()).body["tools"][0]["strict"], true);
        // opencode-zen은 `web_search` 선언을 뺀다. compat가 정하면 그것을 따른다.
        let mut zen = m();
        zen.provider = "opencode-zen".into();
        let names = |b: &Value| b["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(names(&build_request(&zen, &ctx, &StreamOptions::default()).body), ["read", "edit"]);
        zen.compat = json!({"reservedToolNames": ["read"]});
        assert_eq!(names(&build_request(&zen, &ctx, &StreamOptions::default()).body), ["web_search", "edit"]);
        // 자유 형식 모델: 문법 도구는 custom 선언·지목도 custom·병렬 호출 끔.
        let mut free = m();
        free.apply_patch_tool_type = Some("freeform".into());
        let b = build_request(&free, &ctx, &StreamOptions { tool_choice: Some(gjc_core::ToolChoice::Named("edit")), ..Default::default() }).body;
        assert_eq!(b["tools"][2]["type"], "custom");
        assert_eq!(b["tool_choice"], json!({"type": "custom", "name": "apply_patch"}));
        assert_eq!(b["parallel_tool_calls"], false);
        let b = build_request(&free, &ctx, &StreamOptions { tool_choice: Some(gjc_core::ToolChoice::Named("read")), ..Default::default() }).body;
        assert_eq!(b["tool_choice"], json!({"type": "function", "name": "read"}));
    }

    #[test]
    fn tool_result_images_follow_batch_and_effort_map_applies() {
        let mut model = m();
        model.compat = json!({"reasoningEffortMap": {"minimal": "low"}});
        let mut a = AssistantMessage::empty("openai-responses", "openai", "gpt-5");
        a.content = vec![AssistantContent::ToolCall(ToolCall { id: "c1|fc_1".into(), name: "shot".into(), arguments: json!({}), ..Default::default() })];
        a.stop_reason = StopReason::ToolUse;
        let ctx = Context {
            system_prompt: vec![],
            messages: vec![
                Message::user_text("u"),
                Message::Assistant(a),
                tool_result("c1|fc_1", vec![UserContentBlock::Image(ImageContent { data: "QQ==".into(), mime_type: "image/png".into() })]),
            ],
            tools: None,
        };
        let b = build_request(&model, &ctx, &StreamOptions { reasoning: Some(Effort::Minimal), ..Default::default() }).body;
        assert_eq!(b["reasoning"]["effort"], "low");
        assert!(b.get("tools").is_none(), "정하지 않은 도구는 보내지 않는다");
        let empty = Context { tools: Some(vec![]), ..ctx.clone() };
        assert_eq!(build_request(&model, &empty, &StreamOptions::default()).body["tools"], json!([]), "원본 `if (context.tools)`: 빈 목록도 보낸다");
        let input = b["input"].as_array().unwrap();
        assert_eq!(input[2], json!({"type": "function_call_output", "call_id": "c1", "output": "(see attached image)"}));
        assert_eq!(input[3]["content"][0]["text"], "Attached image(s) from tool result:");
        assert_eq!(input[3]["content"][1]["text"], "call_id=c1");
        assert_eq!(input[3]["content"][2]["type"], "input_image");
    }

    fn feed(dec: &mut Decoder, sse: &str) -> Vec<E> {
        let mut p = SseParser::new();
        let mut events = Vec::new();
        for ev in p.push(sse.as_bytes()).into_iter().chain(p.finish()) {
            events.extend(dec.on_event(&ev));
        }
        events
    }

    fn ev(data: &str) -> String {
        format!("data: {data}\n\n")
    }

    fn recording() -> String {
        let reasoning_item = r#"{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"계획 수립"}]}"#;
        [
            ev(r#"{"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}"#),
            ev(r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[]}}"#),
            ev(r#"{"type":"response.reasoning_summary_part.added","item_id":"rs_1","output_index":0,"summary_index":0}"#),
            ev(r#"{"type":"response.reasoning_summary_text.delta","item_id":"rs_1","output_index":0,"delta":"계획 "}"#),
            ev(r#"{"type":"response.reasoning_summary_text.delta","item_id":"rs_1","output_index":0,"delta":"수립"}"#),
            ev(r#"{"type":"response.reasoning_summary_part.done","item_id":"rs_1","output_index":0}"#),
            ev(&format!(r#"{{"type":"response.output_item.done","output_index":0,"item":{reasoning_item}}}"#)),
            ev(r#"{"type":"response.output_item.added","output_index":1,"item":{"type":"message","id":"msg_1","role":"assistant","content":[]}}"#),
            ev(r#"{"type":"response.content_part.added","item_id":"msg_1","output_index":1,"part":{"type":"output_text","text":""}}"#),
            ev(r#"{"type":"response.output_text.delta","item_id":"msg_1","output_index":1,"delta":"파일을 "}"#),
            ev(r#"{"type":"response.output_text.delta","item_id":"msg_1","output_index":1,"delta":"읽습니다"}"#),
            ev(r#"{"type":"response.output_item.done","output_index":1,"item":{"type":"message","id":"msg_1","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"파일을 읽습니다","annotations":[]}]}}"#),
            ev(r#"{"type":"response.output_item.added","output_index":2,"item":{"type":"function_call","id":"fc_A","call_id":"call_A","name":"read","arguments":""}}"#),
            ev(r#"{"type":"response.function_call_arguments.delta","item_id":"fc_A","output_index":2,"delta":"{\"path\":"}"#),
            ev(r#"{"type":"response.function_call_arguments.delta","item_id":"fc_A","output_index":2,"delta":"\"a.ts\"}"}"#),
            ev(r#"{"type":"response.function_call_arguments.done","item_id":"fc_A","output_index":2,"arguments":"{\"path\":\"a.ts\"}"}"#),
            ev(r#"{"type":"response.output_item.done","output_index":2,"item":{"type":"function_call","id":"fc_A","call_id":"call_A","name":"read","arguments":"{\"path\":\"a.ts\"}"}}"#),
            ev(r#"{"type":"response.output_item.added","output_index":3,"item":{"type":"function_call","id":"fc_B","call_id":"call_B","name":"ls","arguments":""}}"#),
            ev(r#"{"type":"response.function_call_arguments.delta","item_id":"fc_B","output_index":3,"delta":"{}"}"#),
            ev(r#"{"type":"response.output_item.done","output_index":3,"item":{"type":"function_call","id":"fc_B","call_id":"call_B","name":"ls","arguments":"{}"}}"#),
            ev(r#"{"type":"response.completed","response":{"id":"resp_1","status":"completed","usage":{"input_tokens":120,"output_tokens":40,"total_tokens":160,"input_tokens_details":{"cached_tokens":20,"cache_write_tokens":10},"output_tokens_details":{"reasoning_tokens":7}}}}"#),
        ]
        .concat()
    }

    /// 추론 항목 하나만 있는 스트림을 풀어 생각 블록을 돌려준다.
    fn reasoning_block(middle: &[&str], done_item: &str) -> ThinkingContent {
        let mut sse = ev(r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[]}}"#);
        for m in middle {
            sse.push_str(&ev(m));
        }
        sse.push_str(&ev(&format!(r#"{{"type":"response.output_item.done","output_index":0,"item":{done_item}}}"#)));
        let mut dec = Decoder::new(&m());
        feed(&mut dec, &sse);
        match dec.asm.msg.content.first() {
            Some(AssistantContent::Thinking(t)) => t.clone(),
            other => panic!("생각 블록이 아님: {other:?}"),
        }
    }

    /// 추론 항목 스트림의 사고·요약 이벤트 종류 순서.
    fn summary_kinds(api: Api, middle: &[&str], done_item: &str) -> Vec<String> {
        let mut sse = ev(r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[]}}"#);
        for m in middle {
            sse.push_str(&ev(m));
        }
        sse.push_str(&ev(&format!(r#"{{"type":"response.output_item.done","output_index":0,"item":{done_item}}}"#)));
        let mut model = m();
        model.api = api;
        let mut dec = Decoder::new(&model);
        feed(&mut dec, &sse)
            .iter()
            .filter_map(|e| match e {
                E::ThinkingStart { .. } => Some("thinking_start".to_string()),
                E::ThinkingDelta { delta, .. } => Some(format!("thinking_delta:{delta}")),
                E::ThinkingEnd { .. } => Some("thinking_end".to_string()),
                E::ReasoningSummaryStart { .. } => Some("summary_start".to_string()),
                E::ReasoningSummaryDelta { delta, .. } => Some(format!("summary_delta:{delta}")),
                E::ReasoningSummaryEnd { content, .. } => Some(format!("summary_end:{content}")),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn 요약_시작은_responses는_조각_추가에서_codex는_첫_요약_글에서() {
        let middle = [
            r#"{"type":"response.reasoning_summary_part.added","item_id":"rs_1","output_index":0,"part":{"type":"summary_text","text":""}}"#,
            r#"{"type":"response.reasoning_text.delta","item_id":"rs_1","output_index":0,"delta":"원"}"#,
            r#"{"type":"response.reasoning_summary_text.delta","item_id":"rs_1","output_index":0,"delta":"요"}"#,
            r#"{"type":"response.reasoning_summary_part.done","item_id":"rs_1","output_index":0}"#,
        ];
        let done = r#"{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"요"}]}"#;
        assert_eq!(
            summary_kinds(Api::OpenAiResponses, &middle, done),
            ["thinking_start", "summary_start", "thinking_delta:원", "summary_delta:요", "summary_delta:\n\n", "summary_end:요\n\n", "thinking_end"]
        );
        assert_eq!(
            summary_kinds(Api::OpenAiCodexResponses, &middle, done),
            ["thinking_start", "thinking_delta:원", "summary_start", "summary_delta:요", "summary_delta:\n\n", "summary_end:요\n\n", "thinking_end"]
        );
        // Codex: 조각 없이 온 요약 글 델타도 시작은 낸다(글은 버린다). 끝난 항목의 요약으로 끝을 낸다.
        let orphan = [r#"{"type":"response.reasoning_summary_text.delta","item_id":"rs_1","output_index":0,"delta":"버림"}"#];
        assert_eq!(
            summary_kinds(Api::OpenAiCodexResponses, &orphan, done),
            ["thinking_start", "summary_start", "summary_end:요", "thinking_end"]
        );
        assert_eq!(summary_kinds(Api::OpenAiResponses, &orphan, done), ["thinking_start", "summary_start", "summary_end:요", "thinking_end"]);
        // 요약이 없으면 요약 이벤트도 없다.
        let raw = [r#"{"type":"response.reasoning_text.delta","item_id":"rs_1","output_index":0,"delta":"원"}"#];
        assert_eq!(
            summary_kinds(Api::OpenAiResponses, &raw, r#"{"type":"reasoning","id":"rs_1","summary":[]}"#),
            ["thinking_start", "thinking_delta:원", "thinking_end"]
        );
    }

    #[test]
    fn 요약_조각이_없으면_요약_델타를_버리고_끝난_항목의_요약을_쓴다() {
        let t = reasoning_block(
            &[r#"{"type":"response.reasoning_summary_text.delta","item_id":"rs_1","output_index":0,"delta":"버려짐"}"#],
            r#"{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"가"},{"type":"summary_text","text":"나"}]}"#,
        );
        assert_eq!(t.thinking, "가\n\n나");
        assert_eq!(t.summary_text.as_deref(), Some("가\n\n나"));
        assert_eq!(t.provenance.as_deref(), Some("summary"));
    }

    #[test]
    fn 요약_버퍼가_구분자뿐이면_끝난_항목의_요약으로_돌아간다() {
        let t = reasoning_block(
            &[
                r#"{"type":"response.reasoning_summary_part.added","item_id":"rs_1","output_index":0,"summary_index":0}"#,
                r#"{"type":"response.reasoning_summary_part.done","item_id":"rs_1","output_index":0}"#,
            ],
            r#"{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"정본"}]}"#,
        );
        assert_eq!(t.thinking, "정본");
        // 끝난 항목에도 요약이 없으면 구분자를 남기지 않고 빈 글이 된다.
        let t = reasoning_block(
            &[
                r#"{"type":"response.reasoning_summary_part.added","item_id":"rs_1","output_index":0,"summary_index":0}"#,
                r#"{"type":"response.reasoning_summary_part.done","item_id":"rs_1","output_index":0}"#,
            ],
            r#"{"type":"reasoning","id":"rs_1","summary":[]}"#,
        );
        assert_eq!(t.thinking, "");
        assert_eq!(t.provenance, None);
        assert_eq!(t.summary_text, None);
    }

    #[test]
    fn 원문_추론은_요약이_없을_때만_화면_글이_된다() {
        let raw_delta = r#"{"type":"response.reasoning_text.delta","item_id":"rs_1","output_index":0,"delta":"원문"}"#;
        let t = reasoning_block(&[raw_delta], r#"{"type":"reasoning","id":"rs_1","summary":[]}"#);
        assert_eq!((t.thinking.as_str(), t.provenance.as_deref(), t.raw_text.as_deref()), ("원문", Some("raw"), Some("원문")));
        // 요약이 함께 오면 화면 글은 요약이고 원문은 `rawText`에만 남는다.
        let t = reasoning_block(&[raw_delta], r#"{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"요약"}]}"#);
        assert_eq!((t.thinking.as_str(), t.provenance.as_deref(), t.raw_text.as_deref()), ("요약", Some("mixed"), Some("원문")));
        // 스트림 원문이 없으면 `content`의 첫 조각이 `reasoning_text`일 때만 그 글을 쓴다.
        let t = reasoning_block(
            &[],
            r#"{"type":"reasoning","id":"rs_1","summary":[],"content":[{"type":"reasoning_text","text":"첫"},{"type":"reasoning_text","text":"둘"}]}"#,
        );
        assert_eq!((t.thinking.as_str(), t.provenance.as_deref()), ("첫", Some("raw")));
    }

    #[test]
    fn decodes_full_recording() {
        let model = m();
        let mut dec = Decoder::new(&model);
        let mut events = feed(&mut dec, &recording());
        events.extend(dec.finish());
        let msg = check_invariants(&events);
        assert!(matches!(events.last(), Some(E::Done { reason: gjc_core::DoneReason::ToolUse, .. })), "도구 호출이 있으면 stop이 toolUse로 승격");
        assert_eq!(msg.response_id.as_deref(), Some("resp_1"));
        assert_eq!(msg.content.len(), 4);
        let AssistantContent::Thinking(t) = &msg.content[0] else { panic!("thinking 아님") };
        // 원본은 스트림으로 받은 요약을 조각 끝의 `\n\n`까지 그대로 둔다(세션 파일 관측: "생각 0 앞 뒤\n\n").
        assert_eq!(t.thinking, "계획 수립\n\n");
        assert_eq!(t.summary_text.as_deref(), Some("계획 수립\n\n"));
        assert_eq!(t.provenance.as_deref(), Some("summary"));
        assert_eq!(t.item_id.as_deref(), Some("rs_1"));
        assert!(t.thinking_signature.as_deref().unwrap().contains("\"rs_1\""));
        let AssistantContent::Text(x) = &msg.content[1] else { panic!("text 아님") };
        assert_eq!(x.text, "파일을 읽습니다");
        assert_eq!(x.text_signature.as_deref(), Some(r#"{"v":1,"id":"msg_1","phase":"final_answer"}"#));
        let calls: Vec<_> = msg.tool_calls().collect();
        assert_eq!((calls[0].id.as_str(), calls[0].name.as_str()), ("call_A|fc_A", "read"));
        assert_eq!(calls[0].arguments, json!({"path": "a.ts"}));
        assert_eq!(calls[0].incomplete_arguments, None);
        assert_eq!((calls[1].id.as_str(), calls[1].arguments.clone()), ("call_B|fc_B", json!({})));
        // usage: input = 120 - 20 - 10
        assert_eq!((msg.usage.input, msg.usage.output, msg.usage.cache_read, msg.usage.cache_write), (90, 40, 20, 10));
        assert_eq!(msg.usage.total_tokens, 160);
        assert_eq!(msg.usage.reasoning_tokens, Some(7));
        let expect = 3.0 / 1e6 * 90.0 + 15.0 / 1e6 * 40.0 + 0.3 / 1e6 * 20.0 + 3.75 / 1e6 * 10.0;
        assert!((msg.usage.cost.total - expect).abs() < 1e-12);
        // 끝난 출력 항목은 그대로 메시지에 실린다.
        let payload = &msg.extra["providerPayload"];
        assert_eq!((payload["type"].as_str(), payload["provider"].as_str(), payload["dt"].as_bool()), (Some("openaiResponsesHistory"), Some("openai"), Some(true)));
        let stored = payload["items"].as_array().unwrap();
        assert_eq!(stored.iter().map(|i| i["type"].as_str().unwrap()).collect::<Vec<_>>(), ["reasoning", "message", "function_call", "function_call"]);
        assert_eq!(stored[0]["id"], "rs_1");
        // 재생: 실린 항목을 id만 떼고 그대로 되돌린다.
        let ctx = Context { system_prompt: vec![], messages: vec![Message::user_text("u"), Message::Assistant(msg.clone())], tools: None };
        let input = convert_input(&model, &ctx, true);
        // 답 없는 도구 호출 둘에는 변환 단계가 합성 결과를 붙인다.
        let kinds = |input: &[Value]| input.iter().map(|i| i["type"].as_str().unwrap_or("user").to_string()).collect::<Vec<_>>();
        assert_eq!(kinds(&input), ["user", "reasoning", "message", "function_call", "function_call", "function_call_output", "function_call_output"]);
        for (sent, kept) in input[1..].iter().zip(stored) {
            let mut want = kept.clone();
            want.as_object_mut().unwrap().shift_remove("id");
            assert_eq!(sent, &want);
        }
        // 재생하지 않을 때(이어 연 세션의 첫 요청): 메시지에서 다시 만들고 추론 항목은 뺀다.
        let input = convert_input(&model, &ctx, false);
        assert_eq!(kinds(&input), ["user", "message", "function_call", "function_call", "function_call_output", "function_call_output"]);
        assert_eq!(input[1]["id"], "msg_1");
        assert_eq!((input[2]["id"].as_str(), input[2]["call_id"].as_str()), (Some("fc_A"), Some("call_A")));
        // 다른 프로바이더의 꾸러미는 쓰지 않는다. 같은 프로바이더의 다른 모델이 낸 호출은 항목 id를 싣지 않는다.
        let mut other = model.clone();
        other.id = "gpt-5-mini".into();
        let mut foreign = msg;
        foreign.extra["providerPayload"]["provider"] = json!("elsewhere");
        let ctx = Context { system_prompt: vec![], messages: vec![Message::user_text("u"), Message::Assistant(foreign)], tools: None };
        let input = convert_input(&other, &ctx, true);
        let call = input.iter().find(|i| i["type"] == "function_call").unwrap();
        assert!(call.get("id").is_none(), "{call}");
        assert_eq!(call["call_id"], "call_A");
    }

    #[test]
    fn 세션_상태가_덥혀지기_전에는_출력_항목을_재생하지_않는다() {
        let mut model = m();
        model.provider = "mock".into();
        model.base_url = "http://127.0.0.1:18768/v1".into();
        let mut dec = Decoder::new(&model);
        let mut events = feed(&mut dec, &recording());
        events.extend(dec.finish());
        let msg = check_invariants(&events);
        let ctx = Context { system_prompt: vec!["s".into()], messages: vec![Message::user_text("u"), Message::Assistant(msg)], tools: None };
        let state = gjc_core::ProviderSessionState::new();
        let opts = StreamOptions { api_key: Some("k".into()), session_id: Some("sid".into()), provider_state: Some(state.clone()), ..Default::default() };
        let cold = build_request(&model, &ctx, &opts);
        assert!(cold.body["input"].as_array().unwrap().iter().all(|i| i["type"] != "reasoning"));
        state.warm(&provider_state_key(&model));
        let warm = build_request(&model, &ctx, &opts);
        assert_eq!(warm.body["input"][1]["type"], "reasoning");
        assert!(warm.body["input"][1].get("id").is_none());
        // 상태 없이 부르면 늘 재생한다.
        let stateless = build_request(&model, &ctx, &StreamOptions { api_key: Some("k".into()), ..Default::default() });
        assert_eq!(stateless.body["input"][1]["type"], "reasoning");
        // 실측과 같은 헤더: 루프백 사용자 릴레이에는 세션 헤더가 붙고 Accept는 application/json이다.
        assert_eq!(warm.header("accept"), Some("application/json"));
        assert_eq!((warm.header("session_id"), warm.header("x-client-request-id")), (Some("sid"), Some("sid")));
        assert!(stateless.header("session_id").is_none(), "세션 id가 없으면 붙이지 않는다");
    }

    #[test]
    fn 제어_토큰은_입력과_시스템_글과_도구_선언에서_중화한다() {
        let mut model = m();
        model.provider = "custom".into();
        model.base_url = "https://proxy.example.com/v1".into();
        let tool = gjc_core::ToolSpec {
            name: "t".into(),
            description: "쓰지 말 것: <|call|>".into(),
            parameters: json!({"type": "object", "properties": {"env": {"type": "object", "additionalProperties": {"type": "string"}}}}),
            ..Default::default()
        };
        let ctx = Context { system_prompt: vec!["규칙 <|channel|>".into()], messages: vec![Message::user_text("봐: <|message|>")], tools: Some(vec![tool]) };
        let b = build_request(&model, &ctx, &StreamOptions::default()).body;
        let z = "\u{200b}";
        assert_eq!(b["instructions"], format!("규칙 <{z}|channel|>"));
        assert_eq!(b["input"][0]["content"][0]["text"], format!("봐: <{z}|message|>"));
        assert_eq!(b["tools"][0]["description"], format!("쓰지 말 것: <{z}|call|>"));
        assert_eq!(b["tools"][0]["parameters"]["properties"]["env"]["properties"], json!({}), "properties 없는 객체에 빈 properties를 채운다");
    }

    #[test]
    fn stream_without_terminal_event_errors_and_keeps_partial() {
        let model = m();
        let mut dec = Decoder::new(&model);
        let full = recording();
        let cut = full.split("data: {\"type\":\"response.output_item.added\",\"output_index\":3").next().unwrap_or("");
        let mut events = feed(&mut dec, cut);
        events.extend(dec.finish());
        let msg = check_invariants(&events);
        assert_eq!(msg.stop_reason, StopReason::Error);
        assert_eq!(msg.error_code.as_deref(), Some("upstream_stream_interrupted"));
        assert_eq!(msg.text(), "파일을 읽습니다");
        assert_eq!(msg.tool_calls().count(), 1);
    }

    #[test]
    fn unfinished_tool_call_at_completion_is_flagged_truncated() {
        let model = m();
        let mut dec = Decoder::new(&model);
        let sse = [
            ev(r#"{"type":"response.created","response":{"id":"r"}}"#),
            ev(r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_A","call_id":"call_A","name":"w","arguments":""}}"#),
            ev(r#"{"type":"response.function_call_arguments.delta","item_id":"fc_A","output_index":0,"delta":"{\"a\":\"b"}"#),
            ev(r#"{"type":"response.incomplete","response":{"id":"r","status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3}}}"#),
        ]
        .concat();
        let events = feed(&mut dec, &sse);
        let msg = check_invariants(&events);
        assert_eq!(msg.stop_reason, StopReason::Length);
        let tc = msg.tool_calls().next().unwrap();
        assert_eq!(tc.incomplete_arguments, Some(true));
        assert_eq!(tc.incomplete_arguments_reason.as_deref(), Some("truncated"));
        assert_eq!(tc.arguments, json!({"a": "b"}));
    }

    #[test]
    fn conflicting_and_malformed_final_arguments_are_flagged() {
        let model = m();
        for (streamed, final_args, reason) in [("{\\\"a\\\":1}", "{\\\"a\\\":2}", "conflicting"), ("", "{\\\"a\\\":", "malformed")] {
            let mut dec = Decoder::new(&model);
            let sse = [
                ev(r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc","call_id":"c","name":"w"}}"#),
                ev(&format!(r#"{{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{streamed}"}}"#)),
                ev(&format!(r#"{{"type":"response.output_item.done","output_index":0,"item":{{"type":"function_call","id":"fc","call_id":"c","name":"w","arguments":"{final_args}"}}}}"#)),
                ev(r#"{"type":"response.completed","response":{"status":"completed"}}"#),
            ]
            .concat();
            let msg = check_invariants(&feed(&mut dec, &sse));
            let tc = msg.tool_calls().next().unwrap();
            assert_eq!(tc.incomplete_arguments_reason.as_deref(), Some(reason));
        }
    }

    #[test]
    fn failed_incomplete_and_error_events() {
        let model = m();
        let mut dec = Decoder::new(&model);
        let msg = check_invariants(&feed(
            &mut dec,
            &ev(r#"{"type":"response.failed","response":{"status":"failed","error":{"code":"server_error","message":"boom"}}}"#),
        ));
        assert_eq!(msg.error_message.as_deref(), Some("server_error: boom"));
        assert_eq!(msg.stop_reason, StopReason::Error);

        let mut dec = Decoder::new(&model);
        let msg = check_invariants(&feed(&mut dec, &ev(r#"{"type":"error","code":"rate_limit_exceeded","message":"slow down"}"#)));
        assert_eq!(msg.error_message.as_deref(), Some("Error Code rate_limit_exceeded: slow down"));
        assert_eq!(msg.extra["transportFailure"]["providerCode"], "rate_limit_exceeded");

        let mut dec = Decoder::new(&model);
        let msg = check_invariants(&feed(&mut dec, &ev(r#"{"type":"response.completed","response":{"status":"failed"}}"#)));
        assert_eq!(msg.error_message.as_deref(), Some("Unknown error (no error details in response)"));

        // SDK 스트림: 참인 `error` 필드는 `APIError` 문구(`error.message`, 없으면 `error`의 JSON)로 끝난다.
        for (body, want) in [
            (r#"{"type":"error","error":{"type":"overloaded_error","message":"m"}}"#, "m"),
            (r#"{"type":"zzz","error":{"code":5}}"#, r#"{"code":5}"#),
            (r#"{"error":"boom"}"#, r#""boom""#),
            (r#"{"error":{"message":{"a":1}}}"#, r#"{"a":1}"#),
        ] {
            let mut dec = Decoder::new(&model);
            let msg = check_invariants(&feed(&mut dec, &ev(body)));
            assert_eq!(msg.error_message.as_deref(), Some(want), "{body}");
        }
        // 거짓으로 읽히는 `error`는 보지 않는다(종결 없이 끝난 스트림 문구가 된다).
        let mut dec = Decoder::new(&model);
        let mut evs = feed(&mut dec, &ev(r#"{"type":"zzz","error":0}"#));
        evs.extend(dec.finish());
        let msg = check_invariants(&evs);
        assert_eq!(msg.error_message.as_deref(), Some("Upstream response stream ended before a terminal response event"));

        let mut dec = Decoder::new(&model);
        let msg = check_invariants(&feed(
            &mut dec,
            &ev(r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"content_filter"}}}"#),
        ));
        assert_eq!(msg.stop_reason, StopReason::Length);
        assert!(msg.error_message.unwrap_or_default().starts_with("Provider reported content_filter"));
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
    fn 사용자_블록은_글_이미지_자리표시_차례로_모은다() {
        let mut model = m();
        let ctx = mixed_user();
        model.input = vec!["text".into()];
        let input = convert_input(&model, &ctx, false);
        assert_eq!(input.len(), 1, "공백뿐인 문자열 메시지는 보내지 않는다");
        assert_eq!(
            input[0]["content"],
            json!([{"type": "input_text", "text": "둘"}, {"type": "input_text", "text": NON_VISION_IMAGE_PLACEHOLDER}])
        );
        model.input = vec!["text".into(), "image".into()];
        let input = convert_input(&model, &ctx, false);
        let kinds: Vec<&str> = input[0]["content"].as_array().unwrap().iter().map(|p| p["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["input_text", "input_image", "input_image"], "원본은 글 블록을 이미지보다 앞에 모은다");
    }

    fn apply_patch_spec() -> ToolSpec {
        ToolSpec {
            name: "edit".into(),
            description: "패치".into(),
            parameters: json!({"type": "object", "properties": {"input": {"type": "string"}}}),
            custom_wire_name: Some("apply_patch".into()),
            custom_format: Some(json!({"syntax": "lark", "definition": "// 주석\nstart: item+  // 뒤\n\nitem: \"x\"\n"})),
        }
    }

    #[test]
    fn freeform_모델은_문법이_있는_도구를_custom_도구로_선언한다() {
        let mut model = m();
        model.apply_patch_tool_type = Some("freeform".into());
        let ctx = Context { system_prompt: vec![], messages: vec![Message::user_text("u")], tools: Some(vec![apply_patch_spec()]) };
        let r = build_request(&model, &ctx, &StreamOptions { api_key: Some("k".into()), ..Default::default() });
        assert_eq!(
            r.body["tools"][0],
            json!({"type": "custom", "name": "apply_patch", "description": "패치", "format": {"type": "grammar", "syntax": "lark", "definition": "start: item+\nitem: \"x\""}})
        );
        // 카탈로그가 freeform을 정하지 않은 모델은 같은 도구를 함수 도구(내부 이름)로 받는다.
        let plain = build_request(&m(), &ctx, &StreamOptions { api_key: Some("k".into()), ..Default::default() });
        assert_eq!(plain.body["tools"][0]["type"], "function");
        assert_eq!(plain.body["tools"][0]["name"], "edit");
    }

    #[test]
    fn custom_호출은_와이어_이름을_남기고_이력에서_custom_항목으로_되돌아간다() {
        let model = m();
        let mut dec = Decoder::new(&model);
        let sse = [
            ev(r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"custom_tool_call","id":"ctc_1","call_id":"call_1","name":"apply_patch","input":""}}"#),
            ev(r#"{"type":"response.custom_tool_call_input.delta","item_id":"ctc_1","output_index":0,"delta":"*** Begin Patch\n"}"#),
            ev(r#"{"type":"response.custom_tool_call_input.done","item_id":"ctc_1","output_index":0,"input":"*** Begin Patch\n*** End Patch"}"#),
            ev(r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"custom_tool_call","id":"ctc_1","call_id":"call_1","name":"apply_patch","input":"*** Begin Patch\n*** End Patch"}}"#),
        ]
        .concat();
        let mut events = feed(&mut dec, &sse);
        events.extend(dec.finish());
        let msg = check_invariants(&events);
        let Some(AssistantContent::ToolCall(call)) = msg.content.first() else { panic!("도구 호출이 없다: {:?}", msg.content) };
        assert_eq!(call.name, "apply_patch");
        assert_eq!(call.custom_wire_name.as_deref(), Some("apply_patch"));
        assert_eq!(call.arguments, json!({"input": "*** Begin Patch\n*** End Patch"}));
        // 이력을 메시지에서 다시 만들 때(네이티브 재생 없이)도 custom 항목과 custom 결과로 보낸다.
        let mut stripped = msg.clone();
        stripped.extra.clear();
        let ctx = Context {
            system_prompt: vec![],
            messages: vec![Message::user_text("u"), Message::Assistant(stripped), tool_result("call_1|ctc_1", vec![UserContentBlock::text("Updated a.txt")])],
            tools: None,
        };
        let input = convert_input(&model, &ctx, false);
        assert_eq!(input[1], json!({"type": "custom_tool_call", "id": "ctc_1", "call_id": "call_1", "name": "apply_patch", "input": "*** Begin Patch\n*** End Patch"}));
        assert_eq!(input[2], json!({"type": "custom_tool_call_output", "call_id": "call_1", "output": "Updated a.txt"}));
    }
}

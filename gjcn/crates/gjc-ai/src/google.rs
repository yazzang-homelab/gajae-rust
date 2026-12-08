//! Google Generative AI(`google-generative-ai`)와 Vertex AI(`google-vertex`)의 요청 생성과 스트림 디코더.
//! 원본: `providers/google.ts`, `providers/google-vertex.ts`, 공유 `providers/google-shared.ts`(`convertMessages`·`convertTools`·
//! `buildGoogleGenerateContentParams`·`paramsToWireBody`·`consumeGoogleStream`), 추론 옵션은 `stream.ts:1337-1465`(`mapOptionsForApi`).
//!
//! 원본과 다른 점·미구현:
//! - `claude-` 모델(Cloud Code Assist의 Anthropic 모델)의 도구 스키마는 원본이 `normalizeSchemaForCCA`로 다듬는다. 여기서는 `parameters`
//!   키에 원래 스키마를 싣는다. 해당 모델은 `google-gemini-cli`(antigravity)에만 있다.
//! - 강제 도구 선택(`ANY`)이 400으로 거절될 때 도구 선택 없이 다시 보내는 재시도와 `toolChoiceIncapability` 이벤트.
//! - 줄바꿈 JSON 응답(`application/x-ndjson` 등)과 `onSseEvent` 관찰자.
//! - 안전 정지의 어댑터 권한(`mintProviderSafetyStop`)은 신뢰 모델에만 주어진다. 신뢰 모델 개념이 없으므로 신뢰하지 않는 쪽의
//!   결과(`providerCode: "untrusted_safety_stop"`)만 낸다.
//! - 샘플링 옵션 중 `topP`·`topK`·`minP`·`presencePenalty`·`repetitionPenalty`는 `StreamOptions`에 없어 보내지 않는다.

use crate::common::{
    Assembler, Failure, NON_VISION_IMAGE_PLACEHOLDER, RequestParts, calculate_cost, put_header, resolve_max_tokens, sanitize_id,
};
use crate::sse::SseEvent;
use crate::transform::transform_messages;
use gjc_core::{
    Api, AssistantContent, AssistantMessage, AssistantMessageEvent as E, Context, Effort, Message, Model, StopReason, StreamOptions,
    TextContent, ThinkingContent, ToolCall, ToolChoice, UserContent, UserContentBlock,
};
use serde_json::{Map, Value, json};
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) const DEFAULT_GENERATIVE_LANGUAGE_BASE: &str = "https://generativelanguage.googleapis.com/v1beta";
const SKIP_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";
/// Vertex 응답은 글 블록의 서명을 남긴다(`retainTextSignature`).
pub(crate) const VERTEX_API_VERSION: &str = "v1";

/// 원본 `nextToolCallId`: 프로세스 전체에서 늘어나는 번호. 유일성만 위한 값이다.
static TOOL_CALL_COUNTER: AtomicU64 = AtomicU64::new(0);

fn next_tool_call_id(name: &str) -> String {
    format!("{name}_{}_{}", gjc_core::now_ms(), TOOL_CALL_COUNTER.fetch_add(1, Ordering::Relaxed) + 1)
}

/// 원본 `requiresToolCallId`: Google 경유 Anthropic 모델은 함수 호출·응답에 명시적 id가 필요하다.
pub(crate) fn requires_tool_call_id(model_id: &str) -> bool {
    model_id.starts_with("claude-")
}

/// 원본 `getGeminiMajorVersion`: `^gemini(?:-live)?-(\d+)`.
fn gemini_major_version(model_id: &str) -> Option<u32> {
    let lower = model_id.to_lowercase();
    let rest = lower.strip_prefix("gemini")?;
    let digits = |s: &str| -> Option<u32> {
        let body = s.strip_prefix('-')?;
        let end = body.find(|c: char| !c.is_ascii_digit()).unwrap_or(body.len());
        if end == 0 { None } else { body.get(..end)?.parse().ok() }
    };
    rest.strip_prefix("-live").and_then(digits).or_else(|| digits(rest))
}

fn supports_multimodal_function_response(model_id: &str) -> bool {
    gemini_major_version(model_id).is_none_or(|major| major >= 3)
}

fn is_gemini3_model(model_id: &str) -> bool {
    model_id.contains("gemini-3")
}

/// 사고 서명은 base64여야 한다(`^[A-Za-z0-9+/]+={0,2}$`, 길이는 4의 배수).
fn is_valid_thought_signature(signature: &str) -> bool {
    if signature.is_empty() || !signature.len().is_multiple_of(4) {
        return false;
    }
    let body = signature.trim_end_matches('=');
    signature.len() - body.len() <= 2 && !body.is_empty() && body.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
}

/// 같은 프로바이더·모델이고 base64로 읽히는 서명만 남긴다.
fn resolve_thought_signature(same: bool, signature: Option<&str>) -> Option<String> {
    signature.filter(|s| same && is_valid_thought_signature(s)).map(str::to_string)
}

fn text_part(text: &str, signature: Option<String>) -> Value {
    let mut part = Map::new();
    part.insert("text".into(), json!(text));
    if let Some(s) = signature {
        part.insert("thoughtSignature".into(), json!(s));
    }
    Value::Object(part)
}

fn inline_data(mime: &str, data: &str) -> Value {
    json!({"inlineData": {"mimeType": mime, "data": data}})
}

/// 원본 `convertMessages`: 내부 메시지를 Gemini `Content[]`로 바꾼다.
pub(crate) fn convert_messages(model: &Model, context: &Context) -> Vec<Value> {
    let mut contents: Vec<Value> = Vec::new();
    let claude = requires_tool_call_id(&model.id);
    let normalize = |id: &str, _m: &Model, _s: &AssistantMessage| -> String { if claude { sanitize_id(id, 64) } else { id.to_string() } };
    let messages = transform_messages(&context.messages, model, Some(&normalize));
    let vertex = model.provider == "google-vertex";

    for msg in &messages {
        match msg {
            Message::User(_) | Message::Developer(_) => {
                let content = match msg {
                    Message::User(u) => &u.content,
                    Message::Developer(d) => &d.content,
                    _ => continue,
                };
                match content {
                    UserContent::Text(text) => {
                        if text.trim().is_empty() {
                            continue;
                        }
                        contents.push(json!({"role": "user", "parts": [{"text": text}]}));
                    }
                    UserContent::Blocks(blocks) => {
                        let vision = model.supports_images();
                        let mut parts: Vec<Value> = Vec::new();
                        let mut omitted = false;
                        for block in blocks {
                            match block {
                                UserContentBlock::Text(t) => {
                                    if t.text.trim().is_empty() {
                                        continue;
                                    }
                                    parts.push(json!({"text": t.text}));
                                }
                                UserContentBlock::Image(i) if vision => parts.push(inline_data(&i.mime_type, &i.data)),
                                UserContentBlock::Image(_) => omitted = true,
                            }
                        }
                        if omitted {
                            parts.push(json!({"text": NON_VISION_IMAGE_PLACEHOLDER}));
                        }
                        if parts.is_empty() {
                            continue;
                        }
                        contents.push(json!({"role": "user", "parts": parts}));
                    }
                }
            }
            Message::Assistant(a) => {
                let same = a.provider == model.provider && a.model == model.id;
                let mut parts: Vec<Value> = Vec::new();
                for block in &a.content {
                    match block {
                        AssistantContent::Text(t) => {
                            if t.text.trim().is_empty() {
                                continue;
                            }
                            parts.push(text_part(&t.text, resolve_thought_signature(same, t.text_signature.as_deref())));
                        }
                        AssistantContent::Thinking(t) => {
                            if t.thinking.trim().is_empty() {
                                continue;
                            }
                            // 서명 없는 `thought: true` 파트는 되돌려 보낼 수 없다(Cloud Code Assist가 요청 전체를 거절한다).
                            // 같은 모델이라도 서명이 없으면 다른 모델의 생각처럼 일반 글로 낮춘다.
                            let signature = if same { resolve_thought_signature(same, t.thinking_signature.as_deref()) } else { None };
                            match signature {
                                Some(s) => parts.push(json!({"thought": true, "text": t.thinking, "thoughtSignature": s})),
                                None => parts.push(json!({"text": t.thinking})),
                            }
                        }
                        AssistantContent::ToolCall(tc) => {
                            let signature = resolve_thought_signature(same, tc.thought_signature.as_deref());
                            let effective = signature.or_else(|| is_gemini3_model(&model.id).then(|| SKIP_THOUGHT_SIGNATURE.to_string()));
                            let mut call = Map::new();
                            call.insert("name".into(), json!(tc.name));
                            call.insert("args".into(), if tc.arguments.is_null() { json!({}) } else { tc.arguments.clone() });
                            // Vertex AI는 functionCall의 `id`를 받지 않는다.
                            if claude && !vertex {
                                call.insert("id".into(), json!(tc.id));
                            }
                            let mut part = Map::new();
                            part.insert("functionCall".into(), Value::Object(call));
                            if let Some(s) = effective {
                                part.insert("thoughtSignature".into(), json!(s));
                            }
                            parts.push(Value::Object(part));
                        }
                        AssistantContent::RedactedThinking { .. } => {}
                    }
                }
                if parts.is_empty() {
                    continue;
                }
                contents.push(json!({"role": "model", "parts": parts}));
            }
            Message::ToolResult(t) => {
                let vision = model.supports_images();
                let text_result = t
                    .content
                    .iter()
                    .filter_map(|c| if let UserContentBlock::Text(x) = c { Some(x.text.as_str()) } else { None })
                    .collect::<Vec<_>>()
                    .join("\n");
                let images: Vec<&gjc_core::ImageContent> =
                    if vision { t.content.iter().filter_map(|c| if let UserContentBlock::Image(i) = c { Some(i) } else { None }).collect() } else { Vec::new() };
                let omitted_images = !vision && t.content.iter().any(|c| matches!(c, UserContentBlock::Image(_)));
                let has_text = !text_result.is_empty();
                let has_images = !images.is_empty();
                let multimodal = supports_multimodal_function_response(&model.id);

                let response_value = if omitted_images {
                    [if has_text { text_result.as_str() } else { "" }, NON_VISION_IMAGE_PLACEHOLDER].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n")
                } else if has_text {
                    text_result.clone()
                } else if has_images {
                    "(see attached image)".to_string()
                } else {
                    String::new()
                };
                let image_parts: Vec<Value> = images.iter().map(|i| inline_data(&i.mime_type, &i.data)).collect();

                let mut response = Map::new();
                response.insert(if t.is_error { "error" } else { "output" }.into(), json!(response_value));
                let mut function_response = Map::new();
                function_response.insert("name".into(), json!(t.tool_name));
                function_response.insert("response".into(), Value::Object(response));
                if has_images && multimodal {
                    function_response.insert("parts".into(), Value::Array(image_parts.clone()));
                }
                if claude && !vertex {
                    function_response.insert("id".into(), json!(t.tool_call_id));
                }
                let function_response_part = json!({"functionResponse": Value::Object(function_response)});

                // Cloud Code Assist는 함수 응답을 한 user 턴에 모두 담기를 요구한다. 직전이 함수 응답 턴이면 합친다.
                let merged = contents
                    .last_mut()
                    .filter(|last| {
                        last.get("role").and_then(Value::as_str) == Some("user")
                            && last.get("parts").and_then(Value::as_array).is_some_and(|ps| ps.iter().any(|p| p.get("functionResponse").is_some()))
                    })
                    .and_then(|last| last.get_mut("parts"))
                    .and_then(Value::as_array_mut)
                    .map(|ps| ps.push(function_response_part.clone()))
                    .is_some();
                if !merged {
                    contents.push(json!({"role": "user", "parts": [function_response_part]}));
                }
                // Gemini 3 미만은 이미지를 별도 user 메시지로 보낸다.
                if has_images && !multimodal {
                    let mut parts = vec![json!({"text": "Tool result image:"})];
                    parts.extend(image_parts);
                    contents.push(json!({"role": "user", "parts": parts}));
                }
            }
        }
    }
    contents
}

/// 원본 `convertTools`: 함수 선언. 전체 JSON Schema를 `parametersJsonSchema`로 보낸다.
pub(crate) fn convert_tools(context: &Context, model: &Model) -> Option<Value> {
    if context.tool_list().is_empty() {
        return None;
    }
    let use_parameters = requires_tool_call_id(&model.id);
    let decls: Vec<Value> = context
        .tool_list()
        .iter()
        .map(|t| {
            let mut d = Map::new();
            d.insert("name".into(), json!(t.name));
            d.insert("description".into(), json!(t.description));
            d.insert(if use_parameters { "parameters" } else { "parametersJsonSchema" }.into(), crate::tool_wire::wire_schema(&t.parameters));
            Value::Object(d)
        })
        .collect();
    Some(json!([{"functionDeclarations": decls}]))
}

/// 원본 `mapToolChoice`(`mapGoogleToolChoice`로 문자열을 거친 뒤).
/// 원본 `sentForcedToolChoice`: 보낸 `toolConfig.functionCallingConfig.mode`가 `ANY`인가.
fn sent_forced_tool_config(body: &Value) -> bool {
    body.pointer("/toolConfig/functionCallingConfig/mode").and_then(Value::as_str) == Some("ANY")
}

fn map_tool_choice(choice: ToolChoice) -> &'static str {
    match choice {
        ToolChoice::Auto => "AUTO",
        ToolChoice::None => "NONE",
        // 원본 `mapGoogleToolChoice`: 이름 지정은 `any`로 줄인다.
        ToolChoice::Required | ToolChoice::Named(_) => "ANY",
    }
}

/// 원본 `getGoogleBudget`(`stream.ts:1500`)은 호출자의 `thinkingBudgets`가 있으면 그것을 쓴다. 코딩 에이전트는 설정
/// `thinkingBudgets.*`의 기본값을 항상 넘기므로(`settings-schema.ts:4321-4331`, `sdk/session.ts:5551`) 실제로 나가는 값은 그 표다.
/// 값을 바꾸는 설정은 `StreamOptions`에 없어 반영하지 않는다. 표가 없는 모델 id 규칙(`2.5-`)은 이 경로에 닿지 않는다.
pub(crate) fn google_thinking_budget(_model: &Model, effort: Effort) -> i64 {
    match effort {
        Effort::Minimal => 1024,
        Effort::Low => 2048,
        Effort::Medium => 8192,
        Effort::High => 16384,
        Effort::Xhigh => 32768,
        Effort::Max => 65536,
    }
}

/// 원본 `mapEffortToGoogleThinkingLevel`.
pub(crate) fn google_thinking_level(effort: Effort) -> &'static str {
    match effort {
        Effort::Minimal => "MINIMAL",
        Effort::Low => "LOW",
        Effort::Medium => "MEDIUM",
        Effort::High | Effort::Xhigh | Effort::Max => "HIGH",
    }
}

/// `thinkingConfig`. 추론을 요청하지 않았거나 추론 모델이 아니면 없다(Gemini는 기본이 동적 사고라 원본은 `enabled: false`로
/// 보내지만 `buildGoogleGenerateContentParams`는 그 경우 설정을 싣지 않는다).
fn thinking_config(model: &Model, options: &StreamOptions) -> Option<Value> {
    let effort = options.reasoning.filter(|_| model.reasoning)?;
    let mut cfg = Map::new();
    cfg.insert("includeThoughts".into(), json!(true));
    if model.thinking.as_ref().and_then(|t| t.mode.as_deref()) == Some("google-level") {
        cfg.insert("thinkingLevel".into(), json!(google_thinking_level(effort)));
    } else {
        cfg.insert("thinkingBudget".into(), json!(google_thinking_budget(model, effort)));
    }
    Some(Value::Object(cfg))
}

/// JS `JSON.stringify`처럼 정수값 실수는 소수점 없이 낸다.
pub(crate) fn js_number(v: f64) -> Value {
    if v.is_finite() && v.fract() == 0.0 && v.abs() < 9_007_199_254_740_992.0 { json!(v as i64) } else { json!(v) }
}

/// 원본 `buildGoogleGenerateContentParams` + `paramsToWireBody`: 요청 본문. 키 순서도 원본과 같다.
pub(crate) fn build_body(model: &Model, context: &Context, options: &StreamOptions) -> Value {
    let mut body = Map::new();
    body.insert("contents".into(), Value::Array(convert_messages(model, context)));
    let system: Vec<Value> = context.system_prompt.iter().filter(|s| !s.is_empty()).map(|s| json!({"text": s})).collect();
    if !system.is_empty() {
        body.insert("systemInstruction".into(), json!({"parts": system}));
    }
    if let Some(tools) = convert_tools(context, model) {
        body.insert("tools".into(), tools);
        // 원본 `resolveToolChoice`: 이 모델이 받는 등급까지 낮춘다.
        if let Some(choice) = crate::tool_choice::resolve_tool_choice(model, options.tool_choice) {
            body.insert("toolConfig".into(), json!({"functionCallingConfig": {"mode": map_tool_choice(choice)}}));
        }
    }
    let mut generation = Map::new();
    if let Some(t) = options.temperature {
        generation.insert("temperature".into(), js_number(t));
    }
    generation.insert("maxOutputTokens".into(), json!(resolve_max_tokens(model, options)));
    if let Some(cfg) = thinking_config(model, options) {
        generation.insert("thinkingConfig".into(), cfg);
    }
    body.insert("generationConfig".into(), Value::Object(generation));
    Value::Object(body)
}

fn merged_headers(first: Vec<(String, String)>, model: &Model, options: &StreamOptions) -> Vec<(String, String)> {
    let mut headers = first;
    for (k, v) in model.headers.iter().chain(options.headers.iter()) {
        put_header(&mut headers, k, v.clone());
    }
    put_header(&mut headers, "Content-Type", "application/json");
    put_header(&mut headers, "Accept", "text/event-stream");
    headers
}

/// `google-generative-ai` 요청(`google.ts`). `model.baseUrl`은 API 버전 구간을 이미 담는다.
pub fn build_request(model: &Model, context: &Context, options: &StreamOptions) -> RequestParts {
    let base = model.base_url.trim();
    let base = if base.is_empty() { DEFAULT_GENERATIVE_LANGUAGE_BASE } else { base };
    let url = format!("{base}/models/{}:streamGenerateContent?alt=sse", model.id);
    let key = options.api_key.clone().unwrap_or_default();
    let headers = merged_headers(vec![("x-goog-api-key".to_string(), key)], model, options);
    RequestParts { url, headers, body: build_body(model, context, options) }
}

/// Vertex 요청이 쓰는 인증과 목적지.
#[derive(Debug, Clone)]
pub enum VertexTarget {
    /// `x-goog-api-key`로 보내는 Vertex API 키(주소에 프로젝트·위치가 없다).
    ApiKey(String),
    /// ADC 액세스 토큰(`Authorization: Bearer`).
    Bearer { token: String, project: String, location: String },
}

/// `google-vertex` 요청(`google-vertex.ts:29-60`). 주소는 `model.baseUrl`을 쓰지 않고 고정이다.
pub fn build_vertex_request(model: &Model, context: &Context, options: &StreamOptions, target: &VertexTarget) -> RequestParts {
    let (url, auth) = match target {
        VertexTarget::ApiKey(key) => (
            format!("https://aiplatform.googleapis.com/{VERTEX_API_VERSION}/publishers/google/models/{}:streamGenerateContent?alt=sse", model.id),
            ("x-goog-api-key".to_string(), key.clone()),
        ),
        VertexTarget::Bearer { token, project, location } => {
            let host = if location == "global" { "aiplatform.googleapis.com".to_string() } else { format!("{location}-aiplatform.googleapis.com") };
            (
                format!("https://{host}/{VERTEX_API_VERSION}/projects/{project}/locations/{location}/publishers/google/models/{}:streamGenerateContent?alt=sse", model.id),
                ("Authorization".to_string(), format!("Bearer {token}")),
            )
        }
    };
    // 인증 헤더는 모델·호출자 헤더 뒤에 둔다(`{ ...baseHeaders, "x-goog-api-key": apiKey }`).
    let mut headers = merged_headers(Vec::new(), model, options);
    let at = headers.len() - 2;
    headers.insert(at, auth);
    RequestParts { url, headers, body: build_body(model, context, options) }
}

/// 원본 `extractGoogleErrorMessage`.
fn extract_error_message(body: &str) -> String {
    if body.is_empty() {
        return "Unknown error".into();
    }
    if let Ok(v) = serde_json::from_str::<Value>(body)
        && let Some(m) = v.pointer("/error/message").and_then(Value::as_str).filter(|m| !m.is_empty())
    {
        return m.to_string();
    }
    body.to_string()
}

/// HTTP 오류 문구(`google-shared.ts` 오류 경로). 상태 코드 외 전송 사실은 없다(`transportFailureFacts`가 상태만 읽는다).
pub(crate) fn http_error_text(status: u16, body: &str) -> String {
    format!("Google API error ({status}): {}", extract_error_message(body))
}

fn is_candidate_safety_stop(reason: &str) -> bool {
    matches!(
        reason,
        "SAFETY" | "IMAGE_SAFETY" | "PROHIBITED_CONTENT" | "IMAGE_PROHIBITED_CONTENT" | "SPII" | "BLOCKLIST" | "RECITATION" | "IMAGE_RECITATION" | "MODEL_ARMOR"
    )
}

fn is_prompt_safety_stop(reason: &str) -> bool {
    matches!(reason, "SAFETY" | "IMAGE_SAFETY" | "PROHIBITED_CONTENT" | "BLOCKLIST" | "MODEL_ARMOR" | "JAILBREAK")
}

/// 원본 `mapStopReason`: 모르는 값은 던진다(`Unhandled stop reason`).
fn map_stop_reason(reason: &str) -> Result<StopReason, String> {
    match reason {
        "STOP" => Ok(StopReason::Stop),
        "MAX_TOKENS" => Ok(StopReason::Length),
        "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "SAFETY" | "IMAGE_SAFETY" | "IMAGE_PROHIBITED_CONTENT" | "IMAGE_RECITATION" | "IMAGE_OTHER" | "RECITATION"
        | "FINISH_REASON_UNSPECIFIED" | "OTHER" | "LANGUAGE" | "MALFORMED_FUNCTION_CALL" | "MALFORMED_RESPONSE" | "UNEXPECTED_TOOL_CALL" | "NO_IMAGE" => Ok(StopReason::Error),
        other => Err(format!("Unhandled stop reason: {other}")),
    }
}

/// 사고 서명 유지: 비어 있지 않은 새 값이 있으면 그것, 아니면 기존 값.
fn retain_signature(existing: Option<String>, incoming: Option<&str>) -> Option<String> {
    match incoming {
        Some(s) if !s.is_empty() => Some(s.to_string()),
        _ => existing,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Open {
    Text(usize),
    Thinking(usize),
}

/// Gemini `streamGenerateContent` SSE → `AssistantMessageEvent` 상태 머신(`consumeGoogleStream`). 순수(네트워크 없음).
pub struct Decoder {
    asm: Assembler,
    model: Model,
    /// Vertex는 스트리밍 글 델타의 `thoughtSignature`를 글 블록에 남긴다. 공개 Gemini API는 남기지 않는다.
    retain_text_signature: bool,
    cur: Option<Open>,
    provider_safety_stop: bool,
    transport: Option<Value>,
    /// 원본 #7926: Gemini 추론 요약 머리말 폭주 감지기(Gemini 모델 전용).
    gemini_header_run: Option<crate::thinking_loop::GeminiHeaderRunDetector>,
    deferred_runaway: Option<Failure>,
}

impl Decoder {
    pub fn new(model: &Model) -> Self {
        Self {
            asm: Assembler::new(model),
            model: model.clone(),
            retain_text_signature: model.api == Api::GoogleVertex,
            cur: None,
            provider_safety_stop: false,
            transport: None,
            gemini_header_run: crate::thinking_loop::is_gemini_model(&model.id)
                .then(crate::thinking_loop::GeminiHeaderRunDetector::new),
            deferred_runaway: None,
        }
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
        let data = sse.data.as_str();
        if data.is_empty() {
            return out;
        }
        if data == "[DONE]" {
            // `readSseJson`은 `[DONE]`에서 스트림 읽기를 끝낸다.
            self.finalize(&mut out);
            return out;
        }
        match serde_json::from_str::<Value>(data) {
            Ok(v) => {
                if let Err(f) = self.handle(&v, &mut out) {
                    self.fail_inner(f, &mut out);
                }
            }
            // 원본 `readSseJson`은 `JSON.parse`의 문구를 그대로 던진다(JSC 문구).
            Err(e) => self.fail_inner(Failure::error(crate::jsc_json::parse_error(data).unwrap_or_else(|| format!("JSON Parse error: {e}"))), &mut out),
        }
        out
    }

    /// EOF에서 호출한다. 종결 표지 없이 끝나도 원본은 정상 종료로 본다.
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

    fn fail_inner(&mut self, mut f: Failure, out: &mut Vec<E>) {
        if f.transport.is_none() {
            f.transport = self.transport.clone();
        }
        self.asm.fail(out, f);
    }

    fn flush_current(&mut self, out: &mut Vec<E>) {
        match self.cur.take() {
            Some(Open::Text(idx)) => {
                if let Some(AssistantContent::Text(t)) = self.asm.msg.content.get(idx) {
                    out.push(E::TextEnd { content_index: idx, content: t.text.clone(), partial: self.asm.msg.snapshot() });
                }
            }
            Some(Open::Thinking(idx)) => {
                if let Some(AssistantContent::Thinking(t)) = self.asm.msg.content.get(idx) {
                    out.push(E::ThinkingEnd { content_index: idx, content: t.thinking.clone(), partial: self.asm.msg.snapshot() });
                }
            }
            None => {}
        }
    }

    /// 스트림이 끝난 뒤: 열린 블록을 닫고, 오류 정지 이유가 남았으면 던진 것처럼 실패로 끝낸다.
    fn finalize(&mut self, out: &mut Vec<E>) {
        self.flush_current(out);
        if self.asm.msg.stop_reason == StopReason::Error {
            let message = self.asm.msg.error_message.clone().unwrap_or_else(|| "An unknown error occurred".into());
            self.fail_inner(Failure::error(message), out);
            return;
        }
        self.asm.done(out);
    }

    fn handle(&mut self, v: &Value, out: &mut Vec<E>) -> Result<(), Failure> {
        let candidate = v.pointer("/candidates/0");
        if let Some(parts) = candidate.and_then(|c| c.pointer("/content/parts")).and_then(Value::as_array) {
            for part in parts {
                self.part(part, out)?;
            }
        }
        // 같은 청크에 tool call이 뒤따르지 않았더라도 폭주 오류를 여기서 발생시킨다.
        if let Some(err) = self.deferred_runaway.take() {
            self.flush_current(out);
            return Err(err);
        }
        if let Some(reason) = candidate.and_then(|c| c.get("finishReason")).and_then(Value::as_str).filter(|r| !r.is_empty()) {
            if is_candidate_safety_stop(reason) {
                self.safety_stop();
            } else if !self.provider_safety_stop {
                self.asm.msg.stop_reason = map_stop_reason(reason).map_err(Failure::error)?;
                if self.asm.msg.stop_reason == StopReason::Stop && self.asm.msg.tool_calls().next().is_some() {
                    self.asm.msg.stop_reason = StopReason::ToolUse;
                }
            }
        }
        if let Some(block) = v.pointer("/promptFeedback/blockReason").and_then(Value::as_str).filter(|r| !r.is_empty()) {
            if is_prompt_safety_stop(block) {
                self.safety_stop();
            } else if !self.provider_safety_stop {
                self.asm.msg.stop_reason = StopReason::Error;
            }
        }
        if let Some(u) = v.get("usageMetadata").filter(|u| u.is_object()) {
            self.apply_usage(u);
        }
        Ok(())
    }

    /// 신뢰하지 않는 호출에서의 안전 정지: 어댑터 권한 없이 오류로 끝나고 `transportFailure`가 남는다.
    fn safety_stop(&mut self) {
        self.provider_safety_stop = true;
        self.asm.msg.stop_reason = StopReason::Error;
        self.transport = Some(json!({"kind": "transport", "status": 500, "providerCode": "untrusted_safety_stop"}));
    }

    fn apply_usage(&mut self, u: &Value) {
        let get = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
        let cached = get("cachedContentTokenCount");
        let thinking = get("thoughtsTokenCount");
        let usage = &mut self.asm.msg.usage;
        usage.input = get("promptTokenCount").saturating_sub(cached);
        usage.output = get("candidatesTokenCount") + thinking;
        usage.cache_read = cached;
        usage.cache_write = 0;
        usage.total_tokens = get("totalTokenCount");
        usage.reasoning_tokens = (thinking > 0).then_some(thinking);
        calculate_cost(&self.model, &mut self.asm.msg.usage);
    }

    fn part(&mut self, part: &Value, out: &mut Vec<E>) -> Result<(), Failure> {
        if let Some(text) = part.get("text").and_then(Value::as_str) {
            self.asm.mark_first_token();
            let thinking = part.get("thought").and_then(Value::as_bool) == Some(true);
            let matches_current = match self.cur {
                Some(Open::Thinking(_)) => thinking,
                Some(Open::Text(_)) => !thinking,
                None => false,
            };
            if !matches_current {
                self.flush_current(out);
                let idx = self.asm.msg.content.len();
                if thinking {
                    self.asm.msg.content.push(AssistantContent::Thinking(ThinkingContent::default()));
                    self.cur = Some(Open::Thinking(idx));
                    out.push(E::ThinkingStart { content_index: idx, partial: self.asm.msg.snapshot() });
                } else {
                    self.asm.msg.content.push(AssistantContent::Text(TextContent { text: String::new(), text_signature: None }));
                    self.cur = Some(Open::Text(idx));
                    out.push(E::TextStart { content_index: idx, partial: self.asm.msg.snapshot() });
                }
            }
            let signature = part.get("thoughtSignature").and_then(Value::as_str);
            match self.cur {
                Some(Open::Thinking(idx)) => {
                    if let Some(AssistantContent::Thinking(t)) = self.asm.msg.content.get_mut(idx) {
                        t.thinking.push_str(text);
                        t.thinking_signature = retain_signature(t.thinking_signature.take(), signature);
                    }
                    out.push(E::ThinkingDelta { content_index: idx, delta: text.to_string(), partial: self.asm.msg.snapshot() });
                    if let Some(detector) = &mut self.gemini_header_run
                        && detector.push(text)
                    {
                        self.deferred_runaway = Some(Failure {
                            message: crate::thinking_loop::runaway_error_message(detector.count()),
                            code: Some(crate::thinking_loop::GEMINI_HEADER_RUNAWAY_ERROR_CODE.into()),
                            ..Default::default()
                        });
                    }
                }
                Some(Open::Text(idx)) => {
                    if let Some(detector) = &mut self.gemini_header_run {
                        detector.reset();
                    }
                    let retain = self.retain_text_signature;
                    if let Some(AssistantContent::Text(t)) = self.asm.msg.content.get_mut(idx) {
                        t.text.push_str(text);
                        if retain {
                            t.text_signature = retain_signature(t.text_signature.take(), signature);
                        }
                    }
                    out.push(E::TextDelta { content_index: idx, delta: text.to_string(), partial: self.asm.msg.snapshot() });
                }
                None => {}
            }
        }

        if let Some(call) = part.get("functionCall").filter(|c| c.is_object()) {
            if let Some(detector) = &mut self.gemini_header_run {
                detector.reset();
            }
            self.flush_current(out);
            let name = call.get("name").and_then(Value::as_str).unwrap_or("");
            let provided = call.get("id").and_then(Value::as_str).filter(|s| !s.is_empty());
            let id = match provided {
                Some(p) if !self.asm.msg.tool_calls().any(|t| t.id == p) => p.to_string(),
                _ => next_tool_call_id(if name.is_empty() { "tool" } else { name }),
            };
            let arguments = call.get("args").filter(|a| !a.is_null()).cloned().unwrap_or_else(|| json!({}));
            let tool_call = ToolCall {
                id,
                name: name.to_string(),
                arguments: arguments.clone(),
                thought_signature: part.get("thoughtSignature").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string),
                ..Default::default()
            };
            let idx = self.asm.msg.content.len();
            self.asm.msg.content.push(AssistantContent::ToolCall(tool_call.clone()));
            out.push(E::ToolCallStart { content_index: idx, partial: self.asm.msg.snapshot() });
            out.push(E::ToolCallDelta { content_index: idx, delta: serde_json::to_string(&arguments).unwrap_or_default(), partial: self.asm.msg.snapshot() });
            out.push(E::ToolCallEnd { content_index: idx, tool_call, partial: self.asm.msg.snapshot() });
            if let Some(err) = self.deferred_runaway.take() {
                return Err(err);
            }
        }
        Ok(())
    }
}

/// 원본 `paramsToWireBody`의 입력인 SDK 매개변수 모양(`{model, contents, config}`). 400 요청 덤프의 본문이 이것이다(`rawRequestDump.body`).
/// `config`는 생성 옵션이 평평하게 놓이고, 호출자가 취소 신호를 주었으므로 마지막에 `abortSignal`(JSON으로는 `{}`)이 붙는다.
fn params_dump(model: &Model, body: &Value) -> Value {
    let mut config = Map::new();
    if let Some(generation) = body.get("generationConfig").and_then(Value::as_object) {
        for key in ["temperature", "maxOutputTokens"] {
            if let Some(v) = generation.get(key) {
                config.insert(key.into(), v.clone());
            }
        }
    }
    for key in ["systemInstruction", "tools", "toolConfig"] {
        if let Some(v) = body.get(key) {
            config.insert(key.into(), v.clone());
        }
    }
    if let Some(v) = body.pointer("/generationConfig/thinkingConfig") {
        config.insert("thinkingConfig".into(), v.clone());
    }
    config.insert("abortSignal".into(), json!({}));
    json!({"model": model.id, "contents": body.get("contents").cloned().unwrap_or(Value::Null), "config": Value::Object(config)})
}

/// 원본 `getEnvApiKey`(`stream.ts:133`)의 Google 계열 항목.
fn env_api_key(provider: &str) -> Option<String> {
    match provider {
        "google" => gjc_core::startup_env::credential_var("GEMINI_API_KEY"),
        "opencode-zen" => gjc_core::startup_env::credential_var("OPENCODE_API_KEY"),
        _ => None,
    }
}

/// 원본 `formatMissingApiKeyError`: 문자열 환경 변수 이름이 있는 프로바이더에는 안내가 붙는다.
fn missing_key_message(provider: &str) -> String {
    let base = format!("No API key for provider: {provider}.");
    let var = match provider {
        "google" => "GEMINI_API_KEY",
        "opencode-zen" => "OPENCODE_API_KEY",
        _ => return base,
    };
    format!("{base} Headless GJC reads this provider's key from {var} (exported in your shell or set in ~/.gjc/.env). A value set only in a project .env is intentionally ignored for provider credentials.")
}

/// 요청 전 실패: `Start` 없이 종결 이벤트만 낸다(원본은 응답을 받은 뒤에야 `start`를 낸다).
fn request_failure(model: &Model, failure: Failure) -> Vec<E> {
    Decoder::new(model).fail(failure).into_iter().filter(|ev| !matches!(ev, E::Start { .. })).collect()
}

fn status_failure(model: &Model, parts: &RequestParts, options: &StreamOptions, status: u16, text: &str) -> Failure {
    let message = http_error_text(status, text);
    let shown: Vec<(String, String)> =
        parts.headers.iter().filter(|(k, _)| !k.eq_ignore_ascii_case("content-type") && !k.eq_ignore_ascii_case("accept")).cloned().collect();
    let dump = params_dump(model, &parts.body);
    let request = crate::http_error::FailedRequest {
        api: model.api,
        provider: &model.provider,
        model: &model.id,
        url: parts.url.as_str(),
        headers: &shown,
        body: &dump,
        dump_dir: options.http_400_dump_dir.as_deref(),
    };
    let message = crate::http_error::finalize_status_error_message(&request, status, message, gjc_core::now_ms());
    Failure { message, status: Some(status), transport: Some(json!({"kind": "transport", "status": status})), ..Default::default() }
}

enum Next {
    Data(bytes::Bytes),
    End,
    Cancelled,
    Failed(reqwest::Error),
}

/// 요청을 보내고 이벤트 스트림을 돌려준다. 원본 Google 프로바이더에는 요청·스트림 재시도와 유휴 감시가 없다.
pub fn stream(client: &reqwest::Client, model: &Model, context: &Context, options: &StreamOptions, cancel: gjc_core::Cancel) -> crate::EventStream {
    let client = client.clone();
    let model = model.clone();
    let context = context.clone();
    let options = options.clone();
    Box::pin(async_stream::stream! {
        if cancel.is_cancelled() {
            for ev in request_failure(&model, Failure::aborted()) {
                yield ev;
            }
            return;
        }
        let key = options.api_key.clone().filter(|k| !k.is_empty());
        let mut parts = match model.api {
            Api::GoogleVertex => {
                let target = tokio::select! {
                    _ = cancel.cancelled() => Err(Failure::aborted()),
                    t = crate::google_auth::resolve_vertex_target(&client, key.as_deref(), &options) => t.map_err(Failure::error),
                };
                match target {
                    Ok(target) => build_vertex_request(&model, &context, &options, &target),
                    Err(f) => {
                        for ev in request_failure(&model, f) {
                            yield ev;
                        }
                        return;
                    }
                }
            }
            _ => {
                let Some(key) = key.or_else(|| env_api_key(&model.provider)) else {
                    for ev in request_failure(&model, Failure::error(missing_key_message(&model.provider))) {
                        yield ev;
                    }
                    return;
                };
                let mut options = options.clone();
                options.api_key = Some(key);
                build_request(&model, &context, &options)
            }
        };
        // 원본(google-shared.ts 915–960): 강제 도구 선택(`ANY`)을 보냈다가 400 거절을 받으면 이 모델의 상한을 `auto`로 적고
        // `toolConfig`를 뺀 본문으로 한 번 다시 보낸다.
        let mut tool_choice_dropped = false;
        let mut resp = loop {
            let body = match serde_json::to_vec(&parts.body) {
                Ok(b) => bytes::Bytes::from(b),
                Err(e) => {
                    for ev in request_failure(&model, Failure::error(format!("Failed to serialize request body: {e}"))) {
                        yield ev;
                    }
                    return;
                }
            };
            let mut rb = client.post(parts.url.as_str());
            for (k, v) in &parts.headers {
                rb = rb.header(k.as_str(), v.as_str());
            }
            let sent = tokio::select! {
                _ = cancel.cancelled() => None,
                r = rb.body(body).send() => Some(r),
            };
            let resp = match sent {
                None => {
                    for ev in request_failure(&model, Failure::aborted()) {
                        yield ev;
                    }
                    return;
                }
                Some(Err(e)) => {
                    for ev in request_failure(&model, crate::transport_failure(&e, parts.url.as_str())) {
                        yield ev;
                    }
                    return;
                }
                Some(Ok(r)) => r,
            };
            let status = resp.status().as_u16();
            if resp.status().is_success() {
                break resp;
            }
            let text = tokio::select! {
                _ = cancel.cancelled() => None,
                t = resp.text() => Some(t.unwrap_or_default()),
            };
            let failure = match text {
                None => Failure::aborted(),
                Some(text) => status_failure(&model, &parts, &options, status, &text),
            };
            if !tool_choice_dropped
                && !options.fallback_managed
                && !failure.aborted
                && sent_forced_tool_config(&parts.body)
                && crate::tool_choice::is_forced_tool_choice_unsupported(&failure.message, Some(status))
            {
                crate::tool_choice::mark_auto(&model);
                tool_choice_dropped = true;
                if let Some(o) = parts.body.as_object_mut() {
                    o.shift_remove("toolConfig");
                }
                continue;
            }
            for ev in request_failure(&model, failure) {
                yield ev;
            }
            return;
        };

        let mut dec = Decoder::new(&model);
        let mut parser = crate::sse::SseParser::new();
        loop {
            let next = tokio::select! {
                _ = cancel.cancelled() => Next::Cancelled,
                r = resp.chunk() => match r {
                    Ok(Some(b)) => Next::Data(b),
                    Ok(None) => Next::End,
                    Err(e) => Next::Failed(e),
                },
            };
            let mut events: Vec<E> = Vec::new();
            let mut done = false;
            match next {
                Next::Data(b) => {
                    for sse in parser.push(&b) {
                        events.extend(dec.on_event(&sse));
                    }
                    if let Some(err) = parser.error() {
                        events.extend(dec.fail(Failure::error(err.to_string())));
                    }
                }
                Next::End => {
                    for sse in parser.finish() {
                        events.extend(dec.on_event(&sse));
                    }
                    events.extend(dec.finish());
                    done = true;
                }
                Next::Cancelled => {
                    events.extend(dec.fail(Failure::aborted()));
                    done = true;
                }
                Next::Failed(e) => {
                    events.extend(dec.fail(crate::transport_failure(&e, parts.url.as_str())));
                    done = true;
                }
            }
            for ev in events {
                let terminal = ev.is_terminal();
                yield ev;
                if terminal {
                    return;
                }
            }
            if done {
                return;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sse::SseParser;
    use crate::testutil::{check_invariants, model};
    use gjc_core::{ImageContent, ThinkingConfig, ToolResultMessage, ToolSpec, UserMessage, now_ms};

    fn gemini(id: &str) -> Model {
        let mut m = model(Api::GoogleGenerativeAi, "google", id);
        m.base_url = "https://generativelanguage.googleapis.com/v1beta".into();
        m
    }

    fn user(text: &str) -> Message {
        Message::user_text(text)
    }

    fn tool_result(id: &str, name: &str, content: Vec<UserContentBlock>, is_error: bool) -> Message {
        Message::ToolResult(ToolResultMessage { tool_call_id: id.into(), tool_name: name.into(), content, details: None, is_error, timestamp: now_ms() })
    }

    fn assistant(model: &Model, content: Vec<AssistantContent>) -> Message {
        let mut a = AssistantMessage::empty(model.api.as_str(), &model.provider, &model.id);
        a.content = content;
        Message::Assistant(a)
    }

    fn call(id: &str, name: &str, sig: Option<&str>) -> AssistantContent {
        AssistantContent::ToolCall(ToolCall { id: id.into(), name: name.into(), arguments: json!({"a": 1}), thought_signature: sig.map(str::to_string), ..Default::default() })
    }

    fn feed(dec: &mut Decoder, chunks: &[Value]) -> Vec<E> {
        let mut out = Vec::new();
        let mut parser = SseParser::new();
        for c in chunks {
            for ev in parser.push(format!("data: {c}\r\n\r\n").as_bytes()) {
                out.extend(dec.on_event(&ev));
            }
        }
        out.extend(dec.finish());
        out
    }

    #[test]
    fn 요청은_원본_주소와_헤더와_본문_키_순서를_따른다() {
        let m = gemini("gemini-2.5-flash");
        let mut ctx = Context { system_prompt: vec!["규칙".into(), String::new()], messages: vec![user("안녕")], tools: None };
        ctx.tools.get_or_insert_with(Vec::new).push(ToolSpec { name: "read".into(), description: "읽기".into(), parameters: json!({"type": "object", "properties": {}}), ..Default::default() });
        let opts = StreamOptions { api_key: Some("k".into()), temperature: Some(1.0), tool_choice: Some(ToolChoice::Required), ..Default::default() };
        let r = build_request(&m, &ctx, &opts);
        assert_eq!(r.url, "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse");
        assert_eq!(r.header("x-goog-api-key"), Some("k"));
        assert_eq!(r.header("accept"), Some("text/event-stream"));
        assert_eq!(r.headers.first().map(|(k, _)| k.as_str()), Some("x-goog-api-key"));
        let keys: Vec<&str> = r.body.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["contents", "systemInstruction", "tools", "toolConfig", "generationConfig"]);
        assert_eq!(r.body["systemInstruction"], json!({"parts": [{"text": "규칙"}]}));
        assert_eq!(r.body["toolConfig"], json!({"functionCallingConfig": {"mode": "ANY"}}));
        assert_eq!(r.body["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"], json!({"type": "object", "properties": {}}));
        assert_eq!(r.body["generationConfig"], json!({"temperature": 1, "maxOutputTokens": 32000}));
        assert_eq!(r.body["generationConfig"]["temperature"].to_string(), "1");
    }

    #[test]
    fn 사고_설정은_모드에_따라_수준이나_예산이다() {
        let mut m = gemini("gemini-2.5-pro");
        let opts = StreamOptions { reasoning: Some(Effort::High), ..Default::default() };
        assert_eq!(build_body(&m, &Context::default(), &opts)["generationConfig"].get("thinkingConfig"), Some(&json!({"includeThoughts": true, "thinkingBudget": 16384})));
        m.id = "gemini-2.5-flash".into();
        assert_eq!(build_body(&m, &Context::default(), &opts)["generationConfig"]["thinkingConfig"]["thinkingBudget"], 16384);
        let low = StreamOptions { reasoning: Some(Effort::Minimal), ..Default::default() };
        assert_eq!(build_body(&m, &Context::default(), &low)["generationConfig"]["thinkingConfig"]["thinkingBudget"], 1024);
        m.id = "gemini-3-pro".into();
        m.thinking = Some(ThinkingConfig { mode: Some("google-level".into()), levels: vec![], default_level: None });
        let x = StreamOptions { reasoning: Some(Effort::Xhigh), ..Default::default() };
        assert_eq!(build_body(&m, &Context::default(), &x)["generationConfig"]["thinkingConfig"], json!({"includeThoughts": true, "thinkingLevel": "HIGH"}));
        m.id = "gemini-1.5-pro".into();
        m.thinking = None;
        let xh = StreamOptions { reasoning: Some(Effort::Xhigh), ..Default::default() };
        assert_eq!(build_body(&m, &Context::default(), &xh)["generationConfig"]["thinkingConfig"]["thinkingBudget"], 32768);
        assert!(build_body(&m, &Context::default(), &StreamOptions::default())["generationConfig"].get("thinkingConfig").is_none());
        m.reasoning = false;
        assert!(build_body(&m, &Context::default(), &opts)["generationConfig"].get("thinkingConfig").is_none());
    }

    #[test]
    fn 메시지_변환은_서명_규칙과_함수_응답_합치기를_따른다() {
        let m = gemini("gemini-3-pro");
        let good = "QUJDRA==";
        let ctx = Context {
            system_prompt: vec![],
            messages: vec![
                user("질문"),
                assistant(
                    &m,
                    vec![
                        AssistantContent::Thinking(ThinkingContent { thinking: "생각".into(), thinking_signature: Some(good.into()), ..Default::default() }),
                        AssistantContent::Thinking(ThinkingContent { thinking: "서명 없음".into(), ..Default::default() }),
                        AssistantContent::Text(TextContent { text: "답".into(), text_signature: Some("not base64!".into()) }),
                        call("c1", "read", None),
                        call("c2", "find", Some(good)),
                    ],
                ),
                tool_result("c1", "read", vec![UserContentBlock::text("결과1")], false),
                tool_result("c2", "find", vec![UserContentBlock::text("실패")], true),
            ],
            tools: None,
        };
        let c = convert_messages(&m, &ctx);
        assert_eq!(c.len(), 3);
        let parts = c[1]["parts"].as_array().unwrap();
        assert_eq!(parts[0], json!({"thought": true, "text": "생각", "thoughtSignature": good}));
        assert_eq!(parts[1], json!({"text": "서명 없음"}));
        assert_eq!(parts[2], json!({"text": "답"}));
        assert_eq!(parts[3], json!({"functionCall": {"name": "read", "args": {"a": 1}}, "thoughtSignature": SKIP_THOUGHT_SIGNATURE}));
        assert_eq!(parts[4]["thoughtSignature"], good);
        assert_eq!(c[2]["role"], "user");
        assert_eq!(c[2]["parts"], json!([
            {"functionResponse": {"name": "read", "response": {"output": "결과1"}}},
            {"functionResponse": {"name": "find", "response": {"error": "실패"}}}
        ]));
    }

    #[test]
    fn 다른_모델의_생각은_글이_되고_서명은_버린다() {
        let m = gemini("gemini-2.5-flash");
        let other = gemini("gemini-2.5-pro");
        let ctx = Context {
            system_prompt: vec![],
            messages: vec![user("q"), assistant(&other, vec![AssistantContent::Thinking(ThinkingContent { thinking: "남의 생각".into(), thinking_signature: Some("QUJDRA==".into()), ..Default::default() }), call("x", "read", Some("QUJDRA=="))])],
            tools: None,
        };
        let c = convert_messages(&m, &ctx);
        // 남은 파트는 글과 함수 호출뿐이며, gemini-2.5에는 건너뛰기 서명을 붙이지 않는다.
        assert_eq!(c[1]["parts"], json!([{"text": "남의 생각"}, {"functionCall": {"name": "read", "args": {"a": 1}}}]));
    }

    #[test]
    fn 이미지_결과는_gemini3부터_함수_응답_안에_들어간다() {
        let img = || vec![UserContentBlock::text("본문"), UserContentBlock::Image(ImageContent { data: "AAAA".into(), mime_type: "image/png".into() })];
        let new = gemini("gemini-3-flash");
        let old = gemini("gemini-2.5-flash");
        let mk = |m: &Model| convert_messages(m, &Context { system_prompt: vec![], messages: vec![user("q"), assistant(m, vec![call("c", "read", None)]), tool_result("c", "read", img(), false)], tools: None });
        let n = mk(&new);
        assert_eq!(n.len(), 3);
        assert_eq!(n[2]["parts"][0]["functionResponse"]["parts"], json!([{"inlineData": {"mimeType": "image/png", "data": "AAAA"}}]));
        let o = mk(&old);
        assert_eq!(o.len(), 4);
        assert!(o[2]["parts"][0]["functionResponse"].get("parts").is_none());
        assert_eq!(o[3], json!({"role": "user", "parts": [{"text": "Tool result image:"}, {"inlineData": {"mimeType": "image/png", "data": "AAAA"}}]}));
        // 이미지 입력이 없는 모델은 자리표시 문구로 바뀐다.
        let mut text_only = gemini("gemini-3-flash");
        text_only.input = vec!["text".into()];
        let t = mk(&text_only);
        assert_eq!(t[2]["parts"][0]["functionResponse"]["response"]["output"], format!("본문\n{NON_VISION_IMAGE_PLACEHOLDER}"));
    }

    #[test]
    fn claude_모델은_id를_싣고_vertex는_뺀다() {
        let mut m = gemini("claude-sonnet-4-5");
        m.provider = "google-antigravity".into();
        let ctx = |m: &Model| Context { system_prompt: vec![], messages: vec![user("q"), assistant(m, vec![call("a.b/c", "read", None)]), tool_result("a.b/c", "read", vec![UserContentBlock::text("r")], false)], tools: Some(vec![ToolSpec { name: "t".into(), description: String::new(), parameters: json!({"type": "object"}), ..Default::default() }]) };
        let c = convert_messages(&m, &ctx(&m));
        assert_eq!(c[1]["parts"][0]["functionCall"]["id"], "a.b/c");
        assert_eq!(c[2]["parts"][0]["functionResponse"]["id"], "a.b/c");
        assert!(convert_tools(&ctx(&m), &m).unwrap()[0]["functionDeclarations"][0].get("parameters").is_some());
        m.provider = "google-vertex".into();
        let v = convert_messages(&m, &ctx(&m));
        assert!(v[1]["parts"][0]["functionCall"].get("id").is_none());
        assert!(v[2]["parts"][0]["functionResponse"].get("id").is_none());
    }

    #[test]
    fn vertex_요청은_키_또는_토큰으로_주소와_인증이_갈린다() {
        let mut m = gemini("gemini-2.5-flash");
        m.api = Api::GoogleVertex;
        m.provider = "google-vertex".into();
        m.headers.insert("x-extra".into(), "e".into());
        let ctx = Context { system_prompt: vec![], messages: vec![user("q")], tools: None };
        let k = build_vertex_request(&m, &ctx, &StreamOptions::default(), &VertexTarget::ApiKey("kk".into()));
        assert_eq!(k.url, "https://aiplatform.googleapis.com/v1/publishers/google/models/gemini-2.5-flash:streamGenerateContent?alt=sse");
        assert_eq!(k.headers.iter().map(|(a, _)| a.as_str()).collect::<Vec<_>>(), ["x-extra", "x-goog-api-key", "Content-Type", "Accept"]);
        let b = build_vertex_request(&m, &ctx, &StreamOptions::default(), &VertexTarget::Bearer { token: "tok".into(), project: "p".into(), location: "us-central1".into() });
        assert_eq!(b.url, "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/us-central1/publishers/google/models/gemini-2.5-flash:streamGenerateContent?alt=sse");
        assert_eq!(b.header("authorization"), Some("Bearer tok"));
        let g = build_vertex_request(&m, &ctx, &StreamOptions::default(), &VertexTarget::Bearer { token: "t".into(), project: "p".into(), location: "global".into() });
        assert!(g.url.starts_with("https://aiplatform.googleapis.com/v1/projects/p/locations/global/"));
    }

    #[test]
    fn 스트림_해석은_생각_글_도구_호출_사용량_정지_이유를_낸다() {
        let m = gemini("gemini-2.5-flash");
        let mut dec = Decoder::new(&m);
        let evs = feed(
            &mut dec,
            &[
                json!({"candidates": [{"content": {"parts": [{"text": "앞 ", "thought": true, "thoughtSignature": "QUJDRA=="}]}}]}),
                json!({"candidates": [{"content": {"parts": [{"text": "뒤", "thought": true}, {"text": "답", "thoughtSignature": "ZZZZ"}]}}]}),
                json!({"candidates": [{"content": {"parts": [{"functionCall": {"name": "read", "args": {"path": "a"}}, "thoughtSignature": "QUJD"}]}, "finishReason": "STOP"}],
                       "usageMetadata": {"promptTokenCount": 100, "cachedContentTokenCount": 30, "candidatesTokenCount": 5, "thoughtsTokenCount": 7, "totalTokenCount": 112}}),
            ],
        );
        let msg = check_invariants(&evs);
        assert_eq!(msg.stop_reason, StopReason::ToolUse);
        assert_eq!(msg.content.len(), 3);
        let AssistantContent::Thinking(t) = &msg.content[0] else { panic!() };
        assert_eq!((t.thinking.as_str(), t.thinking_signature.as_deref()), ("앞 뒤", Some("QUJDRA==")));
        let AssistantContent::Text(x) = &msg.content[1] else { panic!() };
        assert_eq!((x.text.as_str(), x.text_signature.as_deref()), ("답", None), "공개 API는 글 서명을 남기지 않는다");
        let AssistantContent::ToolCall(c) = &msg.content[2] else { panic!() };
        assert!(c.id.starts_with("read_"));
        assert_eq!((c.arguments.clone(), c.thought_signature.as_deref()), (json!({"path": "a"}), Some("QUJD")));
        assert_eq!((msg.usage.input, msg.usage.output, msg.usage.cache_read, msg.usage.total_tokens, msg.usage.reasoning_tokens), (70, 12, 30, 112, Some(7)));
        assert!(evs.iter().any(|e| matches!(e, E::ToolCallDelta { delta, .. } if delta == r#"{"path":"a"}"#)));
    }

    #[test]
    fn vertex_디코더는_글_서명을_남긴다() {
        let mut m = gemini("gemini-2.5-flash");
        m.api = Api::GoogleVertex;
        let mut dec = Decoder::new(&m);
        let msg = check_invariants(&feed(&mut dec, &[json!({"candidates": [{"content": {"parts": [{"text": "a"}]}}]}), json!({"candidates": [{"content": {"parts": [{"text": "b", "thoughtSignature": "QUJDRA=="}]}, "finishReason": "STOP"}]})]));
        let AssistantContent::Text(x) = &msg.content[0] else { panic!() };
        assert_eq!((x.text.as_str(), x.text_signature.as_deref()), ("ab", Some("QUJDRA==")));
        assert_eq!(msg.stop_reason, StopReason::Stop);
    }

    #[test]
    fn 같은_id_도구_호출은_새_id를_받고_정지_이유_없이_끝나면_정상이다() {
        let m = gemini("gemini-2.5-flash");
        let mut dec = Decoder::new(&m);
        let part = json!({"functionCall": {"name": "read", "args": {}, "id": "dup"}});
        let msg = check_invariants(&feed(&mut dec, &[json!({"candidates": [{"content": {"parts": [part.clone(), part]}}]})]));
        let ids: Vec<&str> = msg.tool_calls().map(|t| t.id.as_str()).collect();
        assert_eq!(ids[0], "dup");
        assert!(ids[1].starts_with("read_"));
        assert_eq!(msg.stop_reason, StopReason::Stop, "도구 호출이 있어도 finishReason이 없으면 stop");
    }

    #[test]
    fn 정지_이유_오류와_안전_정지와_모르는_값() {
        let m = gemini("gemini-2.5-flash");
        let run = |chunks: Vec<Value>| check_invariants(&feed(&mut Decoder::new(&m), &chunks));
        let max = run(vec![json!({"candidates": [{"content": {"parts": [{"text": "x"}]}, "finishReason": "MAX_TOKENS"}]})]);
        assert_eq!(max.stop_reason, StopReason::Length);
        let other = run(vec![json!({"candidates": [{"finishReason": "OTHER"}]})]);
        assert_eq!((other.stop_reason, other.error_message.as_deref()), (StopReason::Error, Some("An unknown error occurred")));
        let safety = run(vec![json!({"candidates": [{"content": {"parts": [{"text": "x"}]}, "finishReason": "SAFETY"}]}), json!({"candidates": [{"finishReason": "STOP"}]})]);
        assert_eq!(safety.stop_reason, StopReason::Error);
        assert_eq!(safety.extra["transportFailure"], json!({"kind": "transport", "status": 500, "providerCode": "untrusted_safety_stop"}));
        assert_eq!(safety.content.len(), 1, "정지 전까지 받은 글은 남는다");
        let blocked = run(vec![json!({"promptFeedback": {"blockReason": "JAILBREAK"}})]);
        assert_eq!(blocked.extra["transportFailure"]["providerCode"], "untrusted_safety_stop");
        let plain_block = run(vec![json!({"promptFeedback": {"blockReason": "OTHER"}})]);
        assert_eq!((plain_block.stop_reason, plain_block.extra.get("transportFailure")), (StopReason::Error, None));
        let unknown = run(vec![json!({"candidates": [{"finishReason": "WEIRD"}]})]);
        assert_eq!(unknown.error_message.as_deref(), Some("Unhandled stop reason: WEIRD"));
    }

    #[test]
    fn 오류_본문과_깨진_json과_전송_중단() {
        assert_eq!(http_error_text(400, r#"{"error":{"message":"bad key"}}"#), "Google API error (400): bad key");
        assert_eq!(http_error_text(500, ""), "Google API error (500): Unknown error");
        assert_eq!(http_error_text(502, "<html>"), "Google API error (502): <html>");
        let m = gemini("gemini-2.5-flash");
        let mut dec = Decoder::new(&m);
        let mut evs = dec.on_event(&SseEvent { event: None, data: r#"{"candidates":[{"content":{"parts":[{"text":"부분"}]}}]}"#.into(), id: None, raw: Vec::new(), carried: Vec::new() });
        evs.extend(dec.on_event(&SseEvent { event: None, data: "{oops".into(), id: None, raw: Vec::new(), carried: Vec::new() }));
        let msg = check_invariants(&evs);
        assert_eq!(msg.stop_reason, StopReason::Error);
        assert!(msg.error_message.as_deref().is_some_and(|m| m.starts_with("JSON Parse error")));
        // 도중 끊김은 열린 블록을 닫지 않는다.
        let mut dec = Decoder::new(&m);
        let mut evs = dec.on_event(&SseEvent { event: None, data: r#"{"candidates":[{"content":{"parts":[{"text":"부분"}]}}]}"#.into(), id: None, raw: Vec::new(), carried: Vec::new() });
        evs.extend(dec.fail(Failure::aborted()));
        assert!(!evs.iter().any(|e| matches!(e, E::TextEnd { .. })));
        assert_eq!(evs.last().and_then(|e| e.clone().into_final()).map(|m| m.stop_reason), Some(StopReason::Aborted));
    }

    #[test]
    fn 서명_검증과_모델_버전_판별() {
        for ok in ["QUJD", "QUJDRA==", "QQ=="] {
            assert!(is_valid_thought_signature(ok), "{ok}");
        }
        for bad in ["", "QUJ", "====", "QUJD=A==", "QUJ===", "QU JD", "QUJ-"] {
            assert!(!is_valid_thought_signature(bad), "{bad}");
        }
        assert_eq!(gemini_major_version("gemini-3-pro"), Some(3));
        assert_eq!(gemini_major_version("Gemini-live-2.5-flash"), Some(2));
        assert_eq!(gemini_major_version("gemini-live"), None);
        assert_eq!(gemini_major_version("claude-x"), None);
        assert!(supports_multimodal_function_response("claude-sonnet-4-5") && !supports_multimodal_function_response("gemini-2.5-pro"));
        let _ = UserMessage { provider_payload: None, content: UserContent::Text(String::new()), synthetic: None, attribution: None, timestamp: 0, custom: None };
    }

    #[test]
    fn malformed_response_and_gemini_header_runaway() {
        assert_eq!(map_stop_reason("MALFORMED_RESPONSE"), Ok(StopReason::Error));
        let m = gemini("gemini-3-pro");
        let mut dec = Decoder::new(&m);
        let mut evs = Vec::new();
        for i in 0..64 {
            let chunk = json!({"candidates": [{"content": {"parts": [{"text": format!("**Header {i}**\n"), "thought": true}]}}]});
            evs.extend(dec.on_event(&SseEvent { event: None, data: chunk.to_string(), id: None, raw: Vec::new(), carried: Vec::new() }));
        }
        let msg = check_invariants(&evs);
        assert_eq!(msg.stop_reason, StopReason::Error);
        assert_eq!(msg.error_code.as_deref(), Some(crate::thinking_loop::GEMINI_HEADER_RUNAWAY_ERROR_CODE));
    }
}

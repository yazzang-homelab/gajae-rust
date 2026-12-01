//! Ollama 네이티브 채팅(`ollama-chat`, `POST <baseUrl>/api/chat`, NDJSON 스트림). 근거: 원본 `providers/ollama.ts`.
//!
//! 요청 본문은 `createChatBody`(`ollama.ts:288`), 응답 해석은 `streamOllama`(`ollama.ts:394-600`)를 따른다.
//! 인증은 `Authorization: Bearer <키>`, 재시도는 `fetchWithRetry`(지연 2·5·10초, 시도 `요청 재시도 예산+1`(원본 코드의 기본 4는 쓰이지 않는다: 에이전트가 `requestMaxRetries`를 5로 채워 보낸다. 실측 6회))다.
//! 이 프로바이더에는 유휴·첫 이벤트 타임아웃 감시가 없다(원본 `iterateNdjson`은 감시 없이 읽는다).
//!
//! 도구 스키마는 다른 공급자와 같이 `tool_wire::flat_wire_schema`(빈 스키마 `true`·뿌리 조합자 펴기)를 거친다.
//!
//! 미구현(범위 밖): 이름 지정 `toolChoice`(`ToolChoice`에 그 꼴이 없다), `toolChoiceIncapability` 이벤트, `onPayload` 훅.

use crate::bedrock::{FetchError, Fetched, error_failure, fetch_with_retry, network_failure};
use crate::tool_choice::{mark_auto as mark_tool_choice_auto, resolve_tool_choice};
use crate::common::{Assembler, Failure, NON_VISION_IMAGE_PLACEHOLDER, resolve_max_tokens};
use crate::partial_json::{is_complete_json, parse_streaming_json};
use crate::unicode_escape::capture_unicode_escape_evidence;
use crate::retry::{DEFAULT_REQUEST_MAX_RETRIES, resolve_retry_budget};
use crate::transform::transform_messages;
use bytes::Bytes;
use gjc_core::{
    Api, AssistantContent, AssistantMessageEvent as E, Cancel, Context, DeveloperMessage, Effort, Message, Model, StopReason, StreamOptions,
    TextContent, ThinkingContent, ToolCall, ToolChoice, UserContent, UserContentBlock, UserMessage, now_ms,
};
use serde_json::{Map, Value, json};

/// 원본 `OLLAMA_RETRY_DELAYS_MS`.
const RETRY_DELAYS_MS: [u64; 3] = [2_000, 5_000, 10_000];

/// 원본 `normalizeBaseUrl`: 비면 `https://ollama.com`, 끝의 `/`와 `/api`를 뗀다.
fn normalize_base_url(base_url: &str) -> String {
    let value = base_url.trim();
    if value.is_empty() {
        return "https://ollama.com".to_string();
    }
    let trimmed = value.strip_suffix('/').unwrap_or(value);
    trimmed.strip_suffix("/api").unwrap_or(trimmed).to_string()
}

/// 원본 `mapReasoning`: 모델 쪽 `think` 값.
fn map_reasoning(effort: Option<Effort>) -> Option<&'static str> {
    match effort? {
        Effort::Minimal | Effort::Low => Some("low"),
        Effort::Medium => Some("medium"),
        Effort::High | Effort::Xhigh | Effort::Max => Some("high"),
    }
}

/// 원본 `toPlainContent`: 글은 `\n`으로 잇고(이미지를 못 받으면 자리 표시 문구를 덧붙인다), 이미지는 `images` 배열로 보낸다.
fn plain_content(content: &UserContent, supports_images: bool) -> (String, Vec<String>) {
    let blocks = match content {
        UserContent::Text(s) => return (s.clone(), Vec::new()),
        UserContent::Blocks(b) => b.as_slice(),
    };
    plain_blocks(blocks, supports_images)
}

fn plain_blocks(blocks: &[UserContentBlock], supports_images: bool) -> (String, Vec<String>) {
    let mut texts: Vec<&str> = Vec::new();
    let mut images: Vec<String> = Vec::new();
    let mut omitted = false;
    for b in blocks {
        match b {
            UserContentBlock::Text(t) => texts.push(&t.text),
            UserContentBlock::Image(i) => {
                if supports_images {
                    images.push(i.data.clone());
                } else {
                    omitted = true;
                }
            }
        }
    }
    // 원본 `joinTextWithImagePlaceholder`.
    let joined = texts.join("\n");
    let mut parts: Vec<&str> = Vec::new();
    if !joined.is_empty() {
        parts.push(&joined);
    }
    if omitted {
        parts.push(NON_VISION_IMAGE_PLACEHOLDER);
    }
    (parts.join("\n"), images)
}

fn message_object(role: &str, content: String, images: Vec<String>) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("role".into(), json!(role));
    m.insert("content".into(), json!(content));
    if !images.is_empty() {
        m.insert("images".into(), json!(images));
    }
    m
}

/// 원본 `convertMessage`.
fn convert_message(message: &Message, supports_images: bool) -> Map<String, Value> {
    match message {
        Message::User(UserMessage { content, .. }) => {
            let (c, i) = plain_content(content, supports_images);
            message_object("user", c, i)
        }
        Message::Developer(DeveloperMessage { content, .. }) => {
            let (c, i) = plain_content(content, supports_images);
            message_object("system", c, i)
        }
        Message::ToolResult(t) => {
            let (c, i) = plain_blocks(&t.content, supports_images);
            // 키 순서: role, tool_name, content, images.
            let mut m = Map::new();
            m.insert("role".into(), json!("tool"));
            m.insert("tool_name".into(), json!(t.tool_name));
            m.insert("content".into(), json!(c));
            if !i.is_empty() {
                m.insert("images".into(), json!(i));
            }
            m
        }
        Message::Assistant(a) => {
            let mut text: Vec<&str> = Vec::new();
            let mut thinking: Vec<&str> = Vec::new();
            let mut calls: Vec<Value> = Vec::new();
            for b in &a.content {
                match b {
                    AssistantContent::Text(t) => text.push(&t.text),
                    AssistantContent::Thinking(t) => thinking.push(&t.thinking),
                    AssistantContent::ToolCall(tc) => {
                        calls.push(json!({"type": "function", "function": {"name": tc.name, "arguments": tc.arguments}}));
                    }
                    AssistantContent::RedactedThinking { .. } => {}
                }
            }
            let mut m = Map::new();
            m.insert("role".into(), json!("assistant"));
            m.insert("content".into(), json!(text.join("\n")));
            if !thinking.is_empty() {
                m.insert("thinking".into(), json!(thinking.join("\n")));
            }
            if !calls.is_empty() {
                m.insert("tool_calls".into(), Value::Array(calls));
            }
            m
        }
    }
}

/// 원본 `convertMessages`: 시스템 글마다 developer 메시지 하나(→ `system`), 이어서 변환된 대화.
/// 빈 시스템 글은 뺀다(`normalizeSystemPrompts`). Ollama 클라우드는 assistant 이력의 `thinking`을 거절하므로 뗀다.
fn convert_messages(model: &Model, context: &Context) -> Vec<Value> {
    let mut messages: Vec<Message> = Vec::new();
    for prompt in context.system_prompt.iter().filter(|p| !p.is_empty()) {
        messages.push(Message::Developer(DeveloperMessage { content: UserContent::Text(prompt.clone()), attribution: None, timestamp: now_ms() }));
    }
    messages.extend(context.messages.iter().cloned());
    let cloud = model.provider == "ollama-cloud";
    let images = model.supports_images();
    transform_messages(&messages, model, None)
        .iter()
        .map(|m| {
            let mut obj = convert_message(m, images);
            if cloud && obj.get("role").and_then(Value::as_str) == Some("assistant") && obj.get("thinking").is_some_and(|t| t.as_str().is_some_and(|s| !s.is_empty())) {
                obj.remove("thinking");
            }
            Value::Object(obj)
        })
        .collect()
}

/// 요청 본문과 강제 도구 선택을 실었는지.
pub struct Built {
    pub body: Value,
    pub sent_forced_tool_choice: bool,
}

/// 원본 `createChatBody`. 키 순서: model, messages, tools, think, tool_choice, options, stream.
pub fn build_body(model: &Model, context: &Context, options: &StreamOptions) -> Built {
    let think = if model.reasoning { map_reasoning(options.reasoning) } else { None };
    let resolved = resolve_tool_choice(model, options.tool_choice);
    // 원본 `mapToolChoice`: auto는 싣지 않는다.
    let tool_choice = match resolved {
        Some(ToolChoice::None) => Some("none"),
        Some(ToolChoice::Required | ToolChoice::Named(_)) => Some("required"),
        _ => None,
    };
    // 원본 `createChatBody`: Ollama에는 이름 지정이 없어 `required`로 보내되 도구 목록을 그 도구 하나로 좁힌다.
    let target = match (options.tool_choice, resolved) {
        (Some(ToolChoice::Named(name)), Some(ToolChoice::Named(_) | ToolChoice::Required)) => Some(name),
        _ => None,
    };
    let tools: Vec<Value> = context
        .tool_list()
        .iter()
        .filter(|t| target.is_none_or(|name| t.name == name))
        .map(|t| {
            let params = crate::tool_wire::flat_wire_schema(&t.parameters);
            json!({"type": "function", "function": {"name": t.name, "description": t.description, "parameters": params}})
        })
        .collect();
    let mut body = Map::new();
    body.insert("model".into(), json!(model.id));
    body.insert("messages".into(), Value::Array(convert_messages(model, context)));
    if !tools.is_empty() {
        body.insert("tools".into(), Value::Array(tools));
    }
    if let Some(t) = think {
        body.insert("think".into(), json!(t));
    }
    if let Some(c) = tool_choice {
        body.insert("tool_choice".into(), json!(c));
    }
    // 원본은 `mapOptionsForApi`가 `maxTokens`를 항상 채워 보낸다(`resolveDefaultRequestMaxTokens`).
    body.insert("options".into(), json!({"num_predict": resolve_max_tokens(model, options)}));
    body.insert("stream".into(), json!(true));
    Built { body: Value::Object(body), sent_forced_tool_choice: tool_choice == Some("required") }
}

// ---------- 응답 해석 ----------

/// 원본 `mapDoneReason`.
fn map_done_reason(done_reason: Option<&str>, has_tool_call: bool) -> StopReason {
    match done_reason {
        Some("length") => StopReason::Length,
        Some("tool_calls") => StopReason::ToolUse,
        None if has_tool_call => StopReason::ToolUse,
        _ => StopReason::Stop,
    }
}

/// 도구 호출 블록 하나의 스트림 중 상태. 원본의 `partialJson` 임시 필드다.
struct ToolSlot {
    content_idx: usize,
    partial: String,
    /// 인자가 문자열이 아니었다면(객체를 다시 직렬화한 값) 잘림을 확인할 근거가 없다(`unverifiableArgumentToolCallIds`).
    unverifiable: bool,
}

/// NDJSON 줄 → `AssistantMessageEvent` 상태 머신. 순수(네트워크 없음).
pub struct Decoder {
    asm: Assembler,
    thinking_idx: Option<usize>,
    text_idx: Option<usize>,
    tools: Vec<ToolSlot>,
    saw_terminal: bool,
}

fn js_truthy_str(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str).filter(|s| !s.is_empty())
}

impl Decoder {
    pub fn new(model: &Model) -> Self {
        Self { asm: Assembler::new(model), thinking_idx: None, text_idx: None, tools: Vec::new(), saw_terminal: false }
    }

    pub fn is_terminal(&self) -> bool {
        self.asm.is_terminal()
    }

    pub fn saw_terminal_chunk(&self) -> bool {
        self.saw_terminal
    }

    /// 응답을 받은 뒤 `start`를 낸다(원본은 `response.ok`와 본문 확인 뒤 `start`).
    pub fn start(&mut self) -> Vec<E> {
        let mut out = Vec::new();
        self.asm.ensure_start(&mut out);
        out
    }

    fn end_thinking(&mut self, out: &mut Vec<E>) {
        if let Some(i) = self.thinking_idx.take()
            && let Some(AssistantContent::Thinking(t)) = self.asm.msg.content.get(i)
        {
            let content = t.thinking.clone();
            out.push(E::ThinkingEnd { content_index: i, content, partial: self.asm.msg.snapshot() });
        }
    }

    fn end_text(&mut self, out: &mut Vec<E>) {
        if let Some(i) = self.text_idx.take()
            && let Some(AssistantContent::Text(t)) = self.asm.msg.content.get(i)
        {
            let content = t.text.clone();
            out.push(E::TextEnd { content_index: i, content, partial: self.asm.msg.snapshot() });
        }
    }

    /// 한 줄(JSON 객체)을 처리한다.
    pub fn on_chunk(&mut self, chunk: &Value) -> Vec<E> {
        let mut out = Vec::new();
        if self.asm.is_terminal() || self.saw_terminal {
            return out;
        }
        let message = chunk.get("message");
        if let Some(thinking) = js_truthy_str(message.and_then(|m| m.get("thinking"))) {
            self.end_text(&mut out);
            if self.thinking_idx.is_none() {
                self.asm.msg.content.push(AssistantContent::Thinking(ThinkingContent::default()));
                let i = self.asm.msg.content.len() - 1;
                self.thinking_idx = Some(i);
                out.push(E::ThinkingStart { content_index: i, partial: self.asm.msg.snapshot() });
            }
            if let Some(i) = self.thinking_idx {
                if let Some(AssistantContent::Thinking(t)) = self.asm.msg.content.get_mut(i) {
                    t.thinking.push_str(thinking);
                }
                out.push(E::ThinkingDelta { content_index: i, delta: thinking.to_string(), partial: self.asm.msg.snapshot() });
            }
            self.asm.mark_first_token();
        }
        if let Some(content) = js_truthy_str(message.and_then(|m| m.get("content"))) {
            self.end_thinking(&mut out);
            if self.text_idx.is_none() {
                self.asm.msg.content.push(AssistantContent::Text(TextContent { text: String::new(), text_signature: None }));
                let i = self.asm.msg.content.len() - 1;
                self.text_idx = Some(i);
                out.push(E::TextStart { content_index: i, partial: self.asm.msg.snapshot() });
            }
            if let Some(i) = self.text_idx {
                if let Some(AssistantContent::Text(t)) = self.asm.msg.content.get_mut(i) {
                    t.text.push_str(content);
                }
                out.push(E::TextDelta { content_index: i, delta: content.to_string(), partial: self.asm.msg.snapshot() });
            }
            self.asm.mark_first_token();
        }
        if let Some(calls) = message.and_then(|m| m.get("tool_calls")).and_then(Value::as_array).filter(|c| !c.is_empty()) {
            self.end_thinking(&mut out);
            self.end_text(&mut out);
            for call in calls {
                let function = call.get("function");
                let name = function.and_then(|f| f.get("name")).and_then(Value::as_str).unwrap_or("unknown_tool").to_string();
                let raw = function.and_then(|f| f.get("arguments")).filter(|a| !a.is_null());
                let unverifiable = !matches!(raw, Some(Value::String(_)));
                let partial = match raw {
                    Some(Value::String(s)) => s.clone(),
                    Some(other) => other.to_string(),
                    None => "{}".to_string(),
                };
                let id = format!("ollama:{}:{name}", self.asm.msg.content.len());
                self.asm.msg.content.push(AssistantContent::ToolCall(ToolCall { id, name, arguments: parse_streaming_json(&partial), ..Default::default() }));
                let i = self.asm.msg.content.len() - 1;
                out.push(E::ToolCallStart { content_index: i, partial: self.asm.msg.snapshot() });
                out.push(E::ToolCallDelta { content_index: i, delta: partial.clone(), partial: self.asm.msg.snapshot() });
                self.tools.push(ToolSlot { content_idx: i, partial, unverifiable });
                self.asm.mark_first_token();
            }
        }
        if chunk.get("done").and_then(Value::as_bool) == Some(true) {
            self.saw_terminal = true;
            self.end_thinking(&mut out);
            self.end_text(&mut out);
            let done_reason = chunk.get("done_reason").and_then(Value::as_str);
            let has_tool = self.asm.msg.content.iter().any(|b| matches!(b, AssistantContent::ToolCall(_)));
            let stop = map_done_reason(done_reason, has_tool);
            self.asm.msg.stop_reason = stop;
            // `flagTruncatedToolCalls`: 길이 때문에 끝났으면 확인할 수 없는 호출은 잘린 것으로, 나머지는 JSON이 온전한지로 본다.
            if stop == StopReason::Length {
                for slot in &self.tools {
                    if let Some(AssistantContent::ToolCall(tc)) = self.asm.msg.content.get_mut(slot.content_idx)
                        && (slot.unverifiable || !is_complete_json(&slot.partial))
                    {
                        tc.incomplete_arguments = Some(true);
                        tc.incomplete_arguments_reason = Some("truncated".into());
                    }
                }
            }
            if done_reason.is_none() {
                for slot in &self.tools {
                    if !is_complete_json(&slot.partial)
                        && let Some(AssistantContent::ToolCall(tc)) = self.asm.msg.content.get_mut(slot.content_idx)
                    {
                        tc.incomplete_arguments = Some(true);
                        tc.incomplete_arguments_reason = Some("truncated".into());
                    }
                }
            }
            for slot in std::mem::take(&mut self.tools) {
                let finished = if let Some(AssistantContent::ToolCall(tc)) = self.asm.msg.content.get_mut(slot.content_idx) {
                    if !slot.partial.trim().is_empty() {
                        tc.arguments = parse_streaming_json(&slot.partial);
                        capture_unicode_escape_evidence(tc, &slot.partial);
                    }
                    Some(tc.clone())
                } else {
                    None
                };
                if let Some(tool_call) = finished {
                    out.push(E::ToolCallEnd { content_index: slot.content_idx, tool_call, partial: self.asm.msg.snapshot() });
                }
            }
            let u = &mut self.asm.msg.usage;
            u.input = chunk.get("prompt_eval_count").and_then(Value::as_u64).unwrap_or(0);
            u.output = chunk.get("eval_count").and_then(Value::as_u64).unwrap_or(0);
            u.total_tokens = u.input + u.output;
        }
        out
    }

    /// 본문이 끝났을 때. 종결 청크(`done`)가 없었다면 오류다.
    pub fn finish(&mut self) -> Vec<E> {
        if self.asm.is_terminal() {
            return Vec::new();
        }
        if !self.saw_terminal {
            return self.fail(Failure::error("Ollama stream ended before terminal done chunk"));
        }
        let mut out = Vec::new();
        self.asm.done(&mut out);
        out
    }

    /// 디코더 밖의 사유로 끝낸다. 응답을 받기 전이면 `Start` 없이 오류 이벤트만 낸다.
    pub fn fail(&mut self, f: Failure) -> Vec<E> {
        let mut out = Vec::new();
        // 원본 catch: 스트림 중 도구 호출의 임시 JSON은 버리고(인자는 그대로) 오류로 닫는다.
        self.asm.fail(&mut out, f);
        out
    }
}

// ---------- 전송 ----------

/// 원본 `getEnvApiKey(provider)`의 Ollama 갈래: `OLLAMA_API_KEY`, `OLLAMA_CLOUD_API_KEY`.
fn env_api_key(provider: &str) -> Option<String> {
    let var = match provider {
        "ollama" => "OLLAMA_API_KEY",
        "ollama-cloud" => "OLLAMA_CLOUD_API_KEY",
        _ => return None,
    };
    gjc_core::startup_env::credential_var(var)
}

/// 요청 헤더. 원본은 `{...model.headers, ...options.headers, Authorization, "Content-Type"}`이고 뒤의 것이 이긴다.
fn request_headers(model: &Model, options: &StreamOptions, api_key: &str) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = Vec::new();
    for (k, v) in model.headers.iter().chain(options.headers.iter()) {
        crate::common::put_header(&mut headers, k, v.clone());
    }
    crate::common::put_header(&mut headers, "Authorization", format!("Bearer {api_key}"));
    crate::common::put_header(&mut headers, "Content-Type", "application/json");
    headers
}

/// 응답 전의 실패는 `Start` 없이 종결 이벤트만 낸다.
fn pre_response_failure(dec: &mut Decoder, f: Failure) -> Vec<E> {
    dec.fail(f).into_iter().filter(|e| !matches!(e, E::Start { .. })).collect()
}

/// 모델에 스트리밍 요청을 보내고 이벤트 스트림을 돌려준다. 실패는 모두 `Error` 종결 이벤트로 표현된다.
pub fn stream(client: &reqwest::Client, model: &Model, context: &Context, options: &StreamOptions, cancel: Cancel) -> crate::EventStream {
    let client = client.clone();
    let model = model.clone();
    let context = context.clone();
    let options = options.clone();
    Box::pin(async_stream::stream! {
        debug_assert!(model.api == Api::OllamaChat);
        let mut dec = Decoder::new(&model);
        if cancel.is_cancelled() {
            for ev in pre_response_failure(&mut dec, Failure::aborted()) {
                yield ev;
            }
            return;
        }
        let Some(api_key) = options.api_key.clone().filter(|k| !k.is_empty()).or_else(|| env_api_key(&model.provider)) else {
            for ev in pre_response_failure(&mut dec, error_failure(format!("No API key for provider: {}", model.provider), None)) {
                yield ev;
            }
            return;
        };
        let base = normalize_base_url(&model.base_url);
        let url = format!("{base}/api/chat");
        let mut built = build_body(&model, &context, &options);
        let headers = request_headers(&model, &options, &api_key);
        let max_attempts = resolve_retry_budget(options.request_max_retries, DEFAULT_REQUEST_MAX_RETRIES) + 1;
        let mut body_bytes = Bytes::from(serde_json::to_vec(&built.body).unwrap_or_default());
        let mut fetched = fetch_with_retry(&client, &url, &headers, &body_bytes, max_attempts, Some(&RETRY_DELAYS_MS), &cancel).await;

        macro_rules! failed_request {
            ($body:expr) => {
                crate::http_error::FailedRequest {
                    api: Api::OllamaChat,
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
            let failure = error_failure(format!("HTTP {status} from {url}: {body}"), Some(*status));
            if !options.fallback_managed && crate::tool_choice::is_forced_tool_choice_unsupported(&failure.message, failure.status) {
                mark_tool_choice_auto(&model);
                if let Some(obj) = built.body.as_object_mut() {
                    obj.remove("tool_choice");
                }
                built.sent_forced_tool_choice = false;
                body_bytes = Bytes::from(serde_json::to_vec(&built.body).unwrap_or_default());
                fetched = fetch_with_retry(&client, &url, &headers, &body_bytes, 1, Some(&RETRY_DELAYS_MS), &cancel).await;
            } else {
                let mut f = failure;
                f.message = crate::http_error::finalize_status_error_message(&failed_request!(&built.body), *status, f.message, now_ms());
                for ev in pre_response_failure(&mut dec, f) {
                    yield ev;
                }
                return;
            }
        }
        let mut response = match fetched {
            Ok(Fetched::Ok(r)) => r,
            Ok(Fetched::Http { status, .. }) => {
                let mut f = error_failure(format!("HTTP {status} from {url}"), None);
                f.message = crate::http_error::finalize_status_error_message(&failed_request!(&built.body), status, f.message, now_ms());
                for ev in pre_response_failure(&mut dec, f) {
                    yield ev;
                }
                return;
            }
            Err(FetchError::Aborted) => {
                for ev in pre_response_failure(&mut dec, network_failure(FetchError::Aborted)) {
                    yield ev;
                }
                return;
            }
            Err(e) => {
                for ev in pre_response_failure(&mut dec, network_failure(e)) {
                    yield ev;
                }
                return;
            }
        };

        for ev in dec.start() {
            yield ev;
        }
        let mut buffer: Vec<u8> = Vec::new();
        'body: loop {
            let chunk = tokio::select! {
                _ = cancel.cancelled() => None,
                c = response.chunk() => Some(c),
            };
            let bytes = match chunk {
                None => {
                    for ev in dec.fail(Failure::aborted()) {
                        yield ev;
                    }
                    return;
                }
                Some(Err(e)) => {
                    for ev in dec.fail(Failure::error(e.to_string())) {
                        yield ev;
                    }
                    return;
                }
                Some(Ok(Some(b))) => Some(b),
                Some(Ok(None)) => None,
            };
            let eof = bytes.is_none();
            if let Some(b) = bytes {
                buffer.extend_from_slice(&b);
            }
            // 줄 단위로 자른다. 끝에서는 개행이 없는 마지막 줄도 한 줄로 친다.
            loop {
                let line: Vec<u8> = match buffer.iter().position(|b| *b == b'\n') {
                    Some(pos) => buffer.drain(..=pos).collect(),
                    None if eof && !buffer.is_empty() => std::mem::take(&mut buffer),
                    None => break,
                };
                let text = String::from_utf8_lossy(&line);
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(trimmed) {
                    Ok(v) => {
                        for ev in dec.on_chunk(&v) {
                            yield ev;
                        }
                        if dec.saw_terminal_chunk() {
                            break 'body;
                        }
                    }
                    Err(e) => {
                        for ev in dec.fail(Failure::error(format!("JSON Parse error: {e}"))) {
                            yield ev;
                        }
                        return;
                    }
                }
            }
            if eof {
                break;
            }
        }
        for ev in dec.finish() {
            yield ev;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(provider: &str) -> Model {
        Model {
            id: "qwen".into(),
            name: "qwen".into(),
            api: Api::OllamaChat,
            provider: provider.into(),
            base_url: "http://127.0.0.1:11434/api/".into(),
            reasoning: true,
            input: vec!["text".into()],
            cost: Default::default(),
            context_window: 1000,
            max_tokens: 100,
            headers: Default::default(),
            compat: Value::Null,
            thinking: None,
            wire_model_id: None,
            max_tokens_configured: false,
            apply_patch_tool_type: None, is_oauth: false, long_context_pricing: None, cache_retention: None, stream_idle_timeout_ms: None, request_transform: None, context_promotion_target: None,
        }
    }

    #[test]
    fn 주소는_끝의_슬래시와_api를_뗀다() {
        assert_eq!(normalize_base_url(""), "https://ollama.com");
        assert_eq!(normalize_base_url(" http://h:1/api/ "), "http://h:1", "슬래시를 뗀 뒤 /api도 뗀다");
        assert_eq!(normalize_base_url("http://h:1/x/"), "http://h:1/x");
        assert_eq!(normalize_base_url("http://h:1/api"), "http://h:1");
    }

    #[test]
    fn 본문_키_순서와_추론_매핑() {
        let m = model("ollama");
        let ctx = Context { system_prompt: vec!["a".into(), String::new(), "b".into()], messages: vec![Message::user_text("hi")], tools: None };
        let opts = StreamOptions { reasoning: Some(Effort::Xhigh), max_tokens: Some(7), ..Default::default() };
        let b = build_body(&m, &ctx, &opts).body;
        let keys: Vec<&str> = b.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["model", "messages", "think", "options", "stream"]);
        let none = build_body(&m, &ctx, &StreamOptions::default()).body;
        assert_eq!(none["options"]["num_predict"], 100, "요청값이 없으면 모델 maxTokens(상한 32000)");
        assert_eq!(b["think"], "high");
        assert_eq!(b["options"]["num_predict"], 7);
        assert_eq!(b["messages"][0], json!({"role": "system", "content": "a"}));
        assert_eq!(b["messages"][1], json!({"role": "system", "content": "b"}));
        assert_eq!(b["messages"][2], json!({"role": "user", "content": "hi"}));
    }

    #[test]
    fn 클라우드는_이력의_thinking을_뗀다() {
        let mut a = gjc_core::AssistantMessage::empty("ollama-chat", "ollama-cloud", "qwen");
        let mut local_a = a.clone();
        local_a.provider = "ollama".into();
        a.content = vec![
            AssistantContent::Thinking(ThinkingContent { thinking: "생각".into(), ..Default::default() }),
            AssistantContent::Text(TextContent { text: "답".into(), text_signature: None }),
        ];
        local_a.content = a.content.clone();
        let ctx = Context { system_prompt: vec![], messages: vec![Message::user_text("q"), Message::Assistant(a)], tools: None };
        let cloud = build_body(&model("ollama-cloud"), &ctx, &StreamOptions::default()).body;
        assert!(cloud["messages"][1].get("thinking").is_none());
        let ctx = Context { system_prompt: vec![], messages: vec![Message::user_text("q"), Message::Assistant(local_a)], tools: None };
        let local = build_body(&model("ollama"), &ctx, &StreamOptions::default()).body;
        assert_eq!(local["messages"][1]["thinking"], "생각");
    }

    fn feed(lines: &[Value]) -> (Decoder, Vec<E>) {
        let mut d = Decoder::new(&model("ollama"));
        let mut out = d.start();
        for l in lines {
            out.extend(d.on_chunk(l));
        }
        (d, out)
    }

    #[test]
    fn 글_생각_도구_호출과_사용량() {
        let (mut d, mut ev) = feed(&[
            json!({"message": {"thinking": "음"}}),
            json!({"message": {"content": "안"}}),
            json!({"message": {"content": "녕"}}),
            json!({"message": {"tool_calls": [{"function": {"name": "read", "arguments": {"path": "a"}}}]}}),
            json!({"done": true, "done_reason": "stop", "prompt_eval_count": 5, "eval_count": 3}),
        ]);
        ev.extend(d.finish());
        let Some(E::Done { message, .. }) = ev.last() else { panic!("Done 아님") };
        assert_eq!(message.stop_reason, StopReason::Stop, "done_reason가 stop이면 도구 호출이 있어도 stop");
        assert_eq!(message.usage.total_tokens, 8);
        let AssistantContent::ToolCall(tc) = &message.content[2] else { panic!() };
        assert_eq!((tc.id.as_str(), &tc.arguments), ("ollama:2:read", &json!({"path": "a"})));
        let AssistantContent::Text(t) = &message.content[1] else { panic!() };
        assert_eq!(t.text, "안녕");
    }

    #[test]
    fn done_reason이_없으면_도구_호출이_있을_때_tool_use() {
        let (mut d, mut ev) = feed(&[json!({"message": {"tool_calls": [{"function": {"name": "x", "arguments": "{\"a\":"}}]}}), json!({"done": true})]);
        ev.extend(d.finish());
        let Some(E::Done { message, .. }) = ev.last() else { panic!() };
        assert_eq!(message.stop_reason, StopReason::ToolUse);
        let AssistantContent::ToolCall(tc) = &message.content[0] else { panic!() };
        assert_eq!(tc.incomplete_arguments, Some(true));
    }

    #[test]
    fn 종결_청크_없이_끝나면_오류() {
        let (mut d, _) = feed(&[json!({"message": {"content": "x"}})]);
        let ev = d.finish();
        let Some(E::Error { error, .. }) = ev.last() else { panic!() };
        assert_eq!(error.error_message.as_deref(), Some("Ollama stream ended before terminal done chunk"));
    }
}

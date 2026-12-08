//! OpenAI 원격 압축과 일반 원격 요약 끝점. 원본 `packages/agent/src/compaction/openai.ts`.
//!
//! - `/responses/compact` 계열(`request`/`compact_endpoint`/`build_native_history`): 전체 네이티브 이력을 보내
//!   돌아온 `compaction`/`compaction_summary` 항목을 `preserveData.openaiRemoteCompaction`에 보존한다. 이후 요청에서
//!   압축 요약 메시지의 `providerPayload`로 되돌려 보내 암호화된 추론 상태를 이어 간다.
//! - 일반 끝점(`request_generic`): `compaction.remoteEndpoint`로 가는 `{systemPrompt, prompt}` POST → `{summary}`.
//!
//! # 원본과 다른 점
//! - `EndpointConfiguration` 꼬리표는 없다. `OPENAI_BASE_URL`은 호출 시점의 `credential_var`로 읽는다
//!   (원본의 꼬리표가 없을 때의 살아 있는 환경 읽기와 같다).
//! - `logger.warn`으로 가는 추론 항목 파싱 실패 기록은 로그 파일 전송이 없어 낸다.
//! - `toWellFormed`는 없다(Rust 문자열에는 짝 없는 서러게이트가 올 수 없다).

use gjc_core::{AssistantContent, AssistantMessage, Cancel, Message, Model, StopReason, UserContent, UserContentBlock};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::sync::LazyLock;

use crate::codex::{CODEX_BASE_URL, account_id};
use crate::common::{OPENAI_DEFAULT_BASE_URL, short_hash};
use crate::responses_history::{collect_known_call_ids, deep_neutralize, history_items, history_items_of, neutralize_reserved_control_tokens};
use crate::transform::transform_messages;

/// 원본 `OPENAI_REMOTE_COMPACTION_PRESERVE_KEY`.
pub const PRESERVE_KEY: &str = "openaiRemoteCompaction";

/// OpenAI Responses 프로토콜을 쓰는 API 목록(#8253).
pub const RESPONSES_PROTOCOL_APIS: &[&str] = &[
    "openai-responses",
    "openai-codex-responses",
    "azure-openai-responses",
];

/// #8204 이전에 직렬화기가 보조 사고 블록 앞에 붙이던 라벨.
pub const LEGACY_THINKING_PART_LABEL: &str = "[Assistant thinking]:";

/// 원본 `packages/agent/src/compaction/prompts/compaction-summary-context.md` 서두(#8205).
pub const COMPACTION_SUMMARY_CONTEXT_INTRO: &str = "This conversation continues from an earlier part that was compacted into the summary below. You also have access to the current state of the tools and files from that work. You MUST use this to build on the work that has already been done and NEVER duplicate work. Here is the summary; you MUST use the information in this summary to assist with your own analysis:";

/// 원본 `providerReasoningSummary`(#8253):
/// Responses 프로토콜 API가 공개한 추론 요약(`provenance`가 `"summary"` 또는 `"mixed"`이고 비지 않은 `summary_text`)만
/// 허용한다. Anthropic 사고 블록과 원문(`raw_text`)·무표식·redacted 블록은 절대 포함하지 않는다.
pub fn provider_reasoning_summary<'a>(block: &'a gjc_core::ThinkingContent, api: &str) -> Option<&'a str> {
    if !RESPONSES_PROTOCOL_APIS.contains(&api) {
        return None;
    }
    if !matches!(block.provenance.as_deref(), Some("summary" | "mixed")) {
        return None;
    }
    block.summary_text.as_deref().filter(|s| !s.trim().is_empty())
}

/// 원본 `stripLegacyThinkingParts`(#8253):
/// `#8204` 이전에 저장된 요약에서 `[Assistant thinking]:` 줄과 그 뒤의 복사된 추론 본문을 나가는 복사본에서 제거한다.
pub fn strip_legacy_thinking_parts(summary: &str) -> String {
    if !summary.contains(LEGACY_THINKING_PART_LABEL) {
        return summary.to_string();
    }
    let lines: Vec<&str> = summary.split('\n').collect();
    let Some(idx) = lines.iter().position(|line| line.starts_with(LEGACY_THINKING_PART_LABEL)) else {
        return summary.to_string();
    };
    lines[..idx].join("\n")
}

/// 원본 `shouldUseOpenAiRemoteCompaction`.
pub fn should_use(model: &Model) -> bool {
    model.provider == "openai" || model.provider == "openai-codex"
}

// ───────────────────────── 보존 데이터 ─────────────────────────

/// 원본 `OpenAiRemoteCompactionPreserveData`/`OpenAiRemoteCompactionResponse`.
#[derive(Debug, Clone)]
pub struct RemotePreserve {
    pub provider: Option<String>,
    pub replacement_history: Vec<Value>,
    pub compaction_item: Value,
}

impl RemotePreserve {
    /// `preserveData.openaiRemoteCompaction`에 적는 객체(`provider`는 있을 때만).
    pub fn to_value(&self) -> Value {
        let mut o = Map::new();
        if let Some(p) = &self.provider {
            o.insert("provider".into(), json!(p));
        }
        o.insert("replacementHistory".into(), Value::Array(self.replacement_history.clone()));
        o.insert("compactionItem".into(), self.compaction_item.clone());
        Value::Object(o)
    }
}

/// 원본 `getPreservedOpenAiRemoteCompactionData`: 모양이 맞을 때만 꺼낸다.
pub fn preserved(preserve_data: Option<&Value>) -> Option<RemotePreserve> {
    let candidate = preserve_data?.get(PRESERVE_KEY)?;
    if !candidate.is_object() {
        return None;
    }
    let history = candidate.get("replacementHistory")?.as_array()?.clone();
    let item = candidate.get("compactionItem")?;
    if !item.is_object() {
        return None;
    }
    let classic = item.get("type").and_then(Value::as_str) == Some("compaction") && item.get("encrypted_content").and_then(Value::as_str).is_some();
    let summary = item.get("type").and_then(Value::as_str) == Some("compaction_summary");
    if !classic && !summary {
        return None;
    }
    Some(RemotePreserve {
        provider: candidate.get("provider").and_then(Value::as_str).map(str::to_string),
        replacement_history: history,
        compaction_item: item.clone(),
    })
}

/// 원본 `withOpenAiRemoteCompactionPreserveData`: `remote`가 있으면 키를 덮어쓰고, 없으면 뺀다.
/// 반환은 병합된 `preserveData` 객체다(남은 키가 없어도 빈 객체다 — 원본의 `undefined` 갈래는 호출자가 빈 객체로 적는다는 실측).
pub fn with_preserved(previous: Option<&Value>, remote: Option<&RemotePreserve>) -> Value {
    let mut kept = previous.and_then(Value::as_object).cloned().unwrap_or_default();
    match remote {
        Some(r) => {
            kept.insert(PRESERVE_KEY.into(), r.to_value());
        }
        None => {
            kept.remove(PRESERVE_KEY);
        }
    }
    Value::Object(kept)
}

// ───────────────────────── 끝점 해석 ─────────────────────────

/// 원본 `isDefaultOpenAIBaseUrl`: 딱 `https://api.openai.com`(경로는 없거나 `/`·`/v1`)이어야만
/// 신뢰된 라우팅(`OPENAI_BASE_URL`)으로 바꿀 수 있다.
pub(crate) fn is_default_openai_base_url(base_url: &str) -> bool {
    let trimmed = base_url.trim().trim_end_matches('/');
    let Ok(url) = reqwest::Url::parse(trimmed) else { return false };
    url.scheme() == "https"
        && url.host_str() == Some("api.openai.com")
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(url.path(), "" | "/" | "/v1")
        && url.query().is_none()
        && url.fragment().is_none()
}

/// 원본 `resolveOpenAiCompactEndpoint`. `env_base_url`은 `OPENAI_BASE_URL`의 읽은 값(시험 솔기).
pub fn compact_endpoint_with(model: &Model, auth_credential_type: Option<&str>, env_base_url: Option<&str>) -> Result<String, String> {
    if model.provider == "openai-codex" {
        return codex_compact_endpoint(&model.base_url);
    }
    if auth_credential_type == Some("oauth") {
        return Ok(format!("{OPENAI_DEFAULT_BASE_URL}/responses/compact"));
    }
    let configured = model.base_url.trim();
    let is_default = configured.is_empty() || is_default_openai_base_url(configured);
    let raw = if let (Some(env), true) = (env_base_url, is_default) {
        env.to_string()
    } else if is_default {
        OPENAI_DEFAULT_BASE_URL.to_string()
    } else {
        configured.to_string()
    };
    let mut url = reqwest::Url::parse(&raw).map_err(|e| e.to_string())?;
    let pathname = url.path().trim_end_matches('/');
    let pathname = if pathname.ends_with("/v1") { pathname.to_string() } else { format!("{pathname}/v1") };
    url.set_path(&format!("{pathname}/responses/compact"));
    Ok(url.to_string())
}

/// [`compact_endpoint_with`]에 살아 있는 `OPENAI_BASE_URL`을 읽어 준다(원본 `readEndpointConfiguration`의 무내용 갈래).
pub fn compact_endpoint(model: &Model, auth_credential_type: Option<&str>) -> Result<String, String> {
    compact_endpoint_with(model, auth_credential_type, gjc_core::startup_env::credential_var("OPENAI_BASE_URL").as_deref())
}

/// 원본 `resolveOpenAiCodexCompactEndpoint`: `<base>/codex/responses/compact`.
fn codex_compact_endpoint(base_url: &str) -> Result<String, String> {
    // 원본은 다듬지 않은 `baseUrl`을 본다(빈 문자열만 기본값으로).
    let raw = if base_url.is_empty() { CODEX_BASE_URL } else { base_url };
    let mut url = reqwest::Url::parse(raw).map_err(|e| e.to_string())?;
    let pathname = url.path().trim_end_matches('/');
    // `/codex(?:/v\d+)?$`
    let kept = pathname.ends_with("/codex")
        || pathname
            .rsplit_once('/')
            .is_some_and(|(head, tail)| head.ends_with("/codex") && tail.len() > 1 && tail.starts_with('v') && tail[1..].chars().all(|c| c.is_ascii_digit()));
    let pathname = if kept { pathname.to_string() } else { format!("{pathname}/codex") };
    url.set_path(&format!("{pathname}/responses/compact"));
    Ok(url.to_string())
}

// ───────────────────────── id 정규화(원본 `normalizeResponsesToolCallId`) ─────────────────────────

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// 원본 `truncateResponseItemId`: 64자를 넘는 id만 `<접두>_<해시>`로 바꾼다.
fn truncate_item_id(id: &str, prefix: &str) -> String {
    if utf16_len(id) <= 64 { id.to_string() } else { format!("{prefix}_{}", short_hash(id)) }
}

/// 원본 `getIdPrefix`: `^([a-zA-Z][a-zA-Z0-9]*)_`의 접두, 없으면 `fallback`.
fn id_prefix<'a>(id: &'a str, fallback: &'a str) -> &'a str {
    let end = id.find('_');
    if let Some(end) = end {
        let p = &id[..end];
        if p.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) && p.chars().all(|c| c.is_ascii_alphanumeric()) {
            return p;
        }
    }
    fallback
}

/// 원본 `normalizeResponsesItemId(itemId, fallbackPrefix)`: 허용 접두(`fc`/`fcr`, `ctc` 갈래는 `ctc`만)가 있으면 그대로, 없으면 `<접두>_<해시>`.
fn normalize_item_id(item_id: &str, fallback_prefix: &str) -> String {
    let explicit = {
        let end = item_id.find('_');
        end.map(|e| &item_id[..e]).filter(|p| p.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) && p.chars().all(|c| c.is_ascii_alphanumeric()))
    };
    let allowed = match (explicit, fallback_prefix) {
        (Some(p), "ctc") => p == "ctc",
        (Some(p), _) => p == "fc" || p == "fcr",
        (None, _) => false,
    };
    match explicit {
        Some(p) if allowed => truncate_item_id(item_id, p),
        _ => format!("{fallback_prefix}_{}", short_hash(item_id)),
    }
}

/// 원본 `normalizeResponsesToolCallId(id, itemPrefix)`: `(callId, itemId)`.
fn normalize_responses_call(id: &str, item_prefix: &str) -> (String, String) {
    // JS `id.split("|")`의 앞 두 조각(나머지 `|`는 버린다).
    let mut parts = id.splitn(3, '|');
    let call = parts.next().unwrap_or("");
    let item = parts.next().unwrap_or("");
    if !call.is_empty() && !item.is_empty() {
        let prefix = id_prefix(call, "call").to_string();
        return (truncate_item_id(call, &prefix), normalize_item_id(item, item_prefix));
    }
    let hash = short_hash(id);
    let call = if id.starts_with("call_") { truncate_item_id(id, "call") } else { format!("call_{hash}") };
    (call, format!("{item_prefix}_{hash}"))
}

/// 원본 `normalizeOpenAiCompactionToolCallId`: `callId|itemId`.
fn compaction_tool_call_id(id: &str) -> String {
    let (call, item) = normalize_responses_call(id, "fc");
    format!("{call}|{item}")
}

// ───────────────────────── 입력/출력 거르기 ─────────────────────────

/// 원본 `resolveOpenAiCompactInputBudget`: 창의 15%(버림)·출력 예약·1 가운데 큰 것을 남긴 나머지.
pub fn input_budget(context_window: u64, max_output_tokens: u64) -> u64 {
    if context_window == 0 {
        return 0;
    }
    let reserved = ((context_window as f64 * 0.15).floor() as u64).max(max_output_tokens).max(1);
    context_window.saturating_sub(reserved).max(1)
}

/// 원본 `estimateOpenAiCompactInputTokens`: 글자 수(UTF-16 단위)를 4로 나눠 올린다.
pub fn estimate_compact_input_tokens(input: &[Value], instructions: &str) -> u64 {
    let chars = instructions.encode_utf16().count() + input.iter().map(|i| serde_json::to_string(i).unwrap_or_default().encode_utf16().count()).sum::<usize>();
    chars.div_ceil(4) as u64
}

/// 원본 `shouldTrimOpenAiCompactInputItem`: 꼬리부터 뗄 수 있는 항목.
fn should_trim_item(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("function_call_output")
        || (item.get("type").and_then(Value::as_str) == Some("message") && item.get("role").and_then(Value::as_str) == Some("developer"))
}

/// 원본 `trimOpenAiCompactInput`: 예산을 넘는 동안 꼬리의 도구 출력(+짝 호출)·developer 메시지를 뗀다.
pub fn trim_compact_input(input: Vec<Value>, budget_tokens: u64, instructions: &str) -> Vec<Value> {
    let mut trimmed = input;
    let mut lengths: Vec<usize> = trimmed.iter().map(|i| serde_json::to_string(i).unwrap_or_default().encode_utf16().count()).collect();
    let mut chars = instructions.encode_utf16().count() + lengths.iter().sum::<usize>();
    fn remove_at(trimmed: &mut Vec<Value>, lengths: &mut Vec<usize>, chars: &mut usize, index: usize) {
        *chars -= lengths.get(index).copied().unwrap_or(0);
        trimmed.remove(index);
        lengths.remove(index);
    }
    while !trimmed.is_empty() && (chars as f64 / 4.0).ceil() as u64 > budget_tokens {
        let last = trimmed.last().cloned().unwrap_or(Value::Null);
        let ty = last.get("type").and_then(Value::as_str);
        if matches!(ty, Some("function_call_output" | "custom_tool_call_output")) {
            let call_id = last.get("call_id").and_then(Value::as_str).map(str::to_string);
            let call_type = if ty == Some("custom_tool_call_output") { "custom_tool_call" } else { "function_call" };
            let index = trimmed.len() - 1;
            remove_at(&mut trimmed, &mut lengths, &mut chars, index);
            if let Some(cid) = call_id
                && let Some(matching) = trimmed.iter().rposition(|it| it.get("type").and_then(Value::as_str) == Some(call_type) && it.get("call_id").and_then(Value::as_str) == Some(cid.as_str()))
            {
                remove_at(&mut trimmed, &mut lengths, &mut chars, matching);
            }
            continue;
        }
        if !should_trim_item(&last) {
            break;
        }
        let index = trimmed.len() - 1;
        remove_at(&mut trimmed, &mut lengths, &mut chars, index);
    }
    trimmed
}

/// 원본 `shouldKeepOpenAiCompactOutputUserMessage`: 상황 조각(리마인더·AGENTS·환경·스킬·셸·중단·하위 알림)이 아닌 사용자 메시지만 남긴다.
fn keep_output_user_message(item: &Value) -> bool {
    if item.get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    let Some(content) = item.get("content").and_then(Value::as_array) else { return false };
    if content.is_empty() {
        return false;
    }
    // 원본 `[strictPattern, markerPattern]`: 둘 다 `i` 플래그다(대소문자 무시).
    static MARKERS: LazyLock<Vec<(Regex, Regex)>> = LazyLock::new(|| {
        [
            (r"^<system-reminder>[\s\S]*</system-reminder>$", r"<system-reminder>"),
            (r"^#\s*AGENTS\.md instructions for\b[\s\S]*</INSTRUCTIONS>$", r"# AGENTS\.md instructions"),
            (r"^<environment-context>[\s\S]*</environment-context>$", r"<environment-context>"),
            (r"^<skill>[\s\S]*</skill>$", r"<skill>"),
            (r"^<user-shell-command>[\s\S]*</user-shell-command>$", r"<user-shell-command>"),
            (r"^<turn-aborted>[\s\S]*</turn-aborted>$", r"<turn-aborted>"),
            (r"^<subagent-notification>[\s\S]*</subagent-notification>$", r"<subagent-notification>"),
        ]
        .iter()
        .filter_map(|(s, m)| Some((Regex::new(&("(?i)".to_string() + s)).ok()?, Regex::new(&("(?i)".to_string() + m)).ok()?)))
        .collect()
    });
    content.iter().all(|part| {
        let Some(part) = part.as_object() else { return false };
        if part.get("type").and_then(Value::as_str) == Some("input_image") {
            return true;
        }
        if part.get("type").and_then(Value::as_str) != Some("input_text") {
            return false;
        }
        let Some(text) = part.get("text").and_then(Value::as_str) else { return false };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return false;
        }
        !MARKERS.iter().any(|(strict, marker)| strict.is_match(trimmed) || marker.is_match(trimmed))
    })
}

/// 원본 `shouldKeepOpenAiCompactOutputItem`.
fn keep_output_item(item: &Value) -> bool {
    match item.get("type").and_then(Value::as_str) {
        Some("compaction" | "compaction_summary") => true,
        Some("message") => match item.get("role").and_then(Value::as_str) {
            Some("developer") => false,
            Some("assistant") => true,
            _ => keep_output_user_message(item),
        },
        _ => false,
    }
}

fn collect_custom_call_ids(items: &[Value]) -> Vec<String> {
    items
        .iter()
        .filter(|i| i.get("type").and_then(Value::as_str) == Some("custom_tool_call"))
        .filter_map(|i| i.get("call_id").and_then(Value::as_str).map(str::to_string))
        .collect()
}

// ───────────────────────── 네이티브 이력 만들기(원본 `buildOpenAiNativeHistory`) ─────────────────────────

fn input_image(mime: &str, data: &str) -> Value {
    json!({"type": "input_image", "detail": "auto", "image_url": format!("data:{mime};base64,{data}")})
}

/// 원본 `buildOpenAiNativeHistory`: LLM 메시지를 Responses-API 네이티브 입력 항목으로 바꾼다.
/// `previous_replacement`는 앞선 원격 압축의 `replacementHistory`(암호화된 추론을 이어 가려고 그대로 앞에 둔다).
pub fn build_native_history(messages: &[Message], model: &Model, previous_replacement: Option<&[Value]>) -> Vec<Value> {
    let mut input: Vec<Value> = previous_replacement.map(|h| h.to_vec()).unwrap_or_default();
    let norm = |id: &str, _: &Model, _: &AssistantMessage| compaction_tool_call_id(id);
    let transformed = transform_messages(messages, model, Some(&norm));

    let mut msg_index = 0usize;
    let mut known_calls = collect_known_call_ids(&input);
    let mut custom_calls = collect_custom_call_ids(&input);
    for message in &transformed {
        match message {
            Message::User(u) => {
                if let Some(payload) = u.provider_payload.as_ref()
                    && let Some((items, _)) = history_items_of(payload, &model.provider, "")
                {
                    input.extend_from_slice(items);
                    known_calls = collect_known_call_ids(&input);
                    custom_calls = collect_custom_call_ids(&input);
                    msg_index += 1;
                    continue;
                }
                let parts = user_content_parts(&u.content);
                if !parts.is_empty() {
                    input.push(json!({"type": "message", "role": "user", "content": parts}));
                }
            }
            Message::Developer(d) => {
                let parts = user_content_parts(&d.content);
                if !parts.is_empty() {
                    input.push(json!({"type": "message", "role": "developer", "content": parts}));
                }
            }
            Message::Assistant(a) => {
                if let Some((items, incremental)) = history_items(&a.extra, &model.provider, &a.provider) {
                    if incremental {
                        input.extend_from_slice(items);
                    } else {
                        input = items.to_vec();
                    }
                    known_calls = collect_known_call_ids(&input);
                    custom_calls = collect_custom_call_ids(&input);
                    msg_index += 1;
                    continue;
                }
                let different_model = a.model != model.id && a.provider == model.provider && a.api == model.api.as_str();
                for block in &a.content {
                    match block {
                        AssistantContent::Thinking(t) => {
                            if a.stop_reason != StopReason::Error
                                && let Some(sig) = t.thinking_signature.as_deref()
                                && let Ok(item @ Value::Object(_)) = serde_json::from_str::<Value>(sig)
                            {
                                input.push(item);
                            }
                        }
                        AssistantContent::RedactedThinking { .. } => {}
                        AssistantContent::Text(t) => {
                            if t.text.trim().is_empty() {
                                continue;
                            }
                            let (id, phase) = t.text_signature.as_deref().map(crate::openai_responses::parse_text_signature).unwrap_or((None, None));
                            let id = match id {
                                None => format!("msg_{msg_index}"),
                                Some(id) if id.chars().count() > 64 => format!("msg_{}", short_hash(&id)),
                                Some(id) => id,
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
                            let prefix = if tc.custom_wire_name.is_some() { "ctc" } else { "fc" };
                            let (call_id, item_id) = normalize_responses_call(&tc.id, prefix);
                            // 원본: 다른 모델이 낸 호출의 fc_/fcr_/ctc_ 항목 id는 싣지 않는다.
                            let item_id = if different_model && (item_id.starts_with("fc_") || item_id.starts_with("fcr_") || item_id.starts_with("ctc_")) { None } else { Some(item_id) };
                            known_calls.push(call_id.clone());
                            if let Some(wire) = &tc.custom_wire_name {
                                custom_calls.push(call_id.clone());
                                let raw_input = tc.arguments.get("input").and_then(Value::as_str).unwrap_or("");
                                let mut item = Map::new();
                                item.insert("type".into(), json!("custom_tool_call"));
                                if let Some(id) = item_id {
                                    item.insert("id".into(), json!(id));
                                }
                                item.insert("call_id".into(), json!(call_id));
                                item.insert("name".into(), json!(wire));
                                item.insert("input".into(), json!(raw_input));
                                input.push(Value::Object(item));
                            } else {
                                let mut item = Map::new();
                                item.insert("type".into(), json!("function_call"));
                                if let Some(id) = item_id {
                                    item.insert("id".into(), json!(id));
                                }
                                item.insert("call_id".into(), json!(call_id));
                                item.insert("name".into(), json!(tc.name));
                                item.insert("arguments".into(), json!(tc.arguments.to_string()));
                                input.push(Value::Object(item));
                            }
                        }
                    }
                }
            }
            Message::ToolResult(t) => {
                let (call_id, _) = normalize_responses_call(&t.tool_call_id, "fc");
                if !known_calls.contains(&call_id) {
                    msg_index += 1;
                    continue;
                }
                let text: Vec<&str> = t.content.iter().filter_map(|c| if let UserContentBlock::Text(x) = c { Some(x.text.as_str()) } else { None }).collect();
                let has_images = t.content.iter().any(|c| matches!(c, UserContentBlock::Image(_)));
                let output = if !text.is_empty() { text.join("\n") } else if has_images { "(see attached image)".to_string() } else { String::new() };
                input.push(json!({
                    "type": if custom_calls.contains(&call_id) { "custom_tool_call_output" } else { "function_call_output" },
                    "call_id": call_id,
                    "output": output,
                }));
                if has_images && model.supports_images() {
                    let mut parts = vec![json!({"type": "input_text", "text": "Attached image(s) from tool result:"})];
                    for c in &t.content {
                        if let UserContentBlock::Image(img) = c {
                            parts.push(input_image(&img.mime_type, &img.data));
                        }
                    }
                    input.push(json!({"type": "message", "role": "user", "content": parts}));
                }
            }
        }
        msg_index += 1;
    }
    input
}

fn user_content_parts(content: &UserContent) -> Vec<Value> {
    match content {
        UserContent::Text(s) => {
            if s.trim().is_empty() {
                Vec::new()
            } else {
                vec![json!({"type": "input_text", "text": s})]
            }
        }
        UserContent::Blocks(bs) => bs
            .iter()
            .filter_map(|b| match b {
                UserContentBlock::Text(t) if !t.text.trim().is_empty() => Some(json!({"type": "input_text", "text": t.text})),
                UserContentBlock::Image(i) => Some(input_image(&i.mime_type, &i.data)),
                _ => None,
            })
            .collect(),
    }
}

// ───────────────────────── 요청 ─────────────────────────

/// 원본 `requestOpenAiRemoteCompaction`의 응답(`provider`는 요청 모델의 프로바이더로 채운다).
pub async fn request(model: &Model, api_key: &str, compact_input: Vec<Value>, instructions: &str, cancel: &Cancel, auth_credential_type: Option<&str>) -> Result<RemotePreserve, String> {
    let endpoint = compact_endpoint(model, auth_credential_type)?;
    let input: Vec<Value> = trim_compact_input(compact_input, input_budget(model.context_window, model.max_tokens), instructions)
        .into_iter()
        .map(|mut i| {
            deep_neutralize(&mut i);
            i
        })
        .collect();
    let mut body_map = Map::new();
    body_map.insert("model".into(), json!(model.id));
    body_map.insert("input".into(), Value::Array(input));
    body_map.insert("instructions".into(), json!(instructions));
    // 원본 #7909/#7910: Codex 백엔드 `/responses/compact`는 instructions를 선두 developer 메시지로 옮긴다.
    if model.provider == "openai-codex" {
        crate::codex::move_codex_instructions_to_input(&mut body_map);
    }
    let body = Value::Object(body_map);

    let mut headers: Vec<(String, String)> = Vec::new();
    headers.push(("content-type".into(), "application/json".into()));
    headers.push(("Authorization".into(), format!("Bearer {api_key}")));
    for (k, v) in &model.headers {
        crate::common::put_header(&mut headers, k, v.clone());
    }
    // OpenAI code 백엔드 끝점에는 추가 인증 헤더가 필요하다.
    if model.provider == "openai-codex" {
        if let Some(id) = account_id(api_key) {
            crate::common::put_header(&mut headers, "chatgpt-account-id", id);
        }
        crate::common::put_header(&mut headers, "OpenAI-Beta", "responses=experimental");
        crate::common::put_header(&mut headers, "originator", "codex_cli_rs");
    }

    if cancel.is_cancelled() {
        return Err("request aborted".into());
    }
    let client = crate::default_client();
    let mut req = client.post(&endpoint).body(body.to_string());
    for (k, v) in &headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let response = tokio::select! {
        _ = cancel.cancelled() => return Err("request aborted".into()),
        r = req.send() => r.map_err(|e| e.to_string())?,
    };
    let status = response.status();
    if !status.is_success() {
        return Err(format!("Remote compaction failed ({} {})", status.as_u16(), status.canonical_reason().unwrap_or("")));
    }
    let text = response.text().await.map_err(|e| e.to_string())?;
    let data: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let output = data.get("output");
    let Some(raw) = output.and_then(Value::as_array) else {
        return Err(format!("Remote compaction response malformed output (outputType={})", js_typeof(output)));
    };
    let replacement_history: Vec<Value> = raw.iter().filter(|i| keep_output_item(i)).cloned().collect();
    let compaction_item = replacement_history
        .iter()
        .rev()
        .find(|i| match i.get("type").and_then(Value::as_str) {
            Some("compaction") => i.get("encrypted_content").and_then(Value::as_str).is_some(),
            Some("compaction_summary") => true,
            _ => false,
        })
        .cloned();
    let Some(compaction_item) = compaction_item else {
        let types: Vec<String> = raw.iter().map(js_type_name).collect();
        return Err(format!(
            "Remote compaction response missing compaction item (rawOutputLength={}, outputTypes={}, replacementHistoryLength={})",
            raw.len(),
            types.join(","),
            replacement_history.len()
        ));
    };
    Ok(RemotePreserve { provider: Some(model.provider.clone()), replacement_history, compaction_item })
}

/// JS `typeof`(빠진 값은 `undefined`).
fn js_typeof(v: Option<&Value>) -> &'static str {
    match v {
        None => "undefined",
        Some(Value::Null) => "object",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_) | Value::Object(_)) => "object",
    }
}

/// `outputTypes` 한 칸: 객체면 그 `type` 값(JS `${}`로 적은 것), 아니면 `typeof` 이름.
fn js_type_name(v: &Value) -> String {
    match v {
        Value::Object(_) => match v.get("type") {
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => "undefined".to_string(),
        },
        Value::Null => "object".to_string(),
        Value::Bool(_) => "boolean".to_string(),
        Value::Number(_) => "number".to_string(),
        Value::String(_) => "string".to_string(),
        Value::Array(_) => "object".to_string(),
    }
}

/// 원본 `requestRemoteCompaction`: `{systemPrompt, prompt}` POST → `summary`.
pub async fn request_generic(endpoint: &str, system_prompt: &str, prompt: &str, cancel: &Cancel) -> Result<String, String> {
    let body = json!({
        "systemPrompt": neutralize_reserved_control_tokens(system_prompt).into_owned(),
        "prompt": neutralize_reserved_control_tokens(prompt).into_owned(),
    });
    if cancel.is_cancelled() {
        return Err("request aborted".into());
    }
    let client = crate::default_client();
    let req = client.post(endpoint).header("content-type", "application/json").body(body.to_string());
    let response = tokio::select! {
        _ = cancel.cancelled() => return Err("request aborted".into()),
        r = req.send() => r.map_err(|e| e.to_string())?,
    };
    let status = response.status();
    if !status.is_success() {
        return Err(format!("Remote compaction failed ({} {})", status.as_u16(), status.canonical_reason().unwrap_or("")));
    }
    let text = response.text().await.map_err(|e| e.to_string())?;
    let data: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    data.get("summary")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "Remote compaction response missing summary".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::model;
    use gjc_core::{Api, AssistantContent, AssistantMessage, TextContent, ToolCall, UserMessage};

    fn openai() -> Model {
        let mut m = model(Api::OpenAiResponses, "openai", "gpt-5.6");
        m.base_url = "https://api.openai.com/v1".into();
        m
    }

    #[test]
    fn 끝점_openai_기본은_v1을_단다() {
        let mut m = openai();
        m.base_url = String::new();
        assert_eq!(compact_endpoint_with(&m, Some("api_key"), None).unwrap(), "https://api.openai.com/v1/responses/compact");
        let mut m = openai();
        m.base_url = "https://api.openai.com".into();
        assert_eq!(compact_endpoint_with(&m, Some("api_key"), None).unwrap(), "https://api.openai.com/v1/responses/compact");
        // 기본 주소일 때만 OPENAI_BASE_URL로 바뀐다.
        assert_eq!(compact_endpoint_with(&m, Some("api_key"), Some("http://r/v1")).unwrap(), "http://r/v1/responses/compact");
        // 설정한 주소는 환경보다 우선이고 `/v1`을 보태 쓴다.
        m.base_url = "http://127.0.0.1:19183".into();
        assert_eq!(compact_endpoint_with(&m, Some("api_key"), Some("http://r/v1")).unwrap(), "http://127.0.0.1:19183/v1/responses/compact");
        m.base_url = "http://127.0.0.1:19183/v1".into();
        assert_eq!(compact_endpoint_with(&m, Some("api_key"), None).unwrap(), "http://127.0.0.1:19183/v1/responses/compact");
        // OAuth 자격은 무조건 기본 주소다.
        assert_eq!(compact_endpoint_with(&m, Some("oauth"), Some("http://r/v1")).unwrap(), "https://api.openai.com/v1/responses/compact");
    }

    #[test]
    fn 끝점_codex는_codex_응답_아래_컴팩트다() {
        let mut m = model(Api::OpenAiCodexResponses, "openai-codex", "gpt-5.1-codex");
        assert_eq!(compact_endpoint_with(&m, Some("oauth"), None).unwrap(), "https://chatgpt.com/backend-api/codex/responses/compact");
        m.base_url = "http://127.0.0.1:19183/backend-api".into();
        assert_eq!(compact_endpoint_with(&m, None, None).unwrap(), "http://127.0.0.1:19183/backend-api/codex/responses/compact");
        // 끝이 `/codex`·`/codex/vN`이면 `/codex`를 또 붙이지 않는다.
        m.base_url = "http://h/x/codex".into();
        assert_eq!(compact_endpoint_with(&m, None, None).unwrap(), "http://h/x/codex/responses/compact");
        m.base_url = "http://h/x/codex/v2".into();
        assert_eq!(compact_endpoint_with(&m, None, None).unwrap(), "http://h/x/codex/v2/responses/compact");
    }

    #[test]
    fn 예산은_창의_15퍼센트와_출력_예약_중_큰_것을_남긴다() {
        assert_eq!(input_budget(100, 0), 85);
        assert_eq!(input_budget(100, 20), 80);
        assert_eq!(input_budget(2, 0), 1);
        assert_eq!(input_budget(10, 20), 1);
        assert_eq!(input_budget(0, 0), 0);
    }

    #[test]
    fn 끝_자르기는_도구_출력과_짝_호출을_먼저_뗀다() {
        let items = vec![
            json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "x".repeat(200)}]}),
            json!({"type": "function_call", "call_id": "call_1", "name": "read", "arguments": "{}"}),
            json!({"type": "function_call_output", "call_id": "call_1", "output": "y".repeat(200)}),
        ];
        // 예산 안이면 그대로.
        assert_eq!(trim_compact_input(items.clone(), 10_000, "i"), items);
        // 예산이 부족하면 꼬리의 출력과 짝 호출을 뗀다.
        let trimmed = trim_compact_input(items.clone(), 30, "i");
        assert_eq!(trimmed.len(), 1);
        assert_eq!(trimmed[0]["type"], "message");
    }

    #[test]
    fn 네이티브_이력은_메시지를_입력_항목으로_바꾼다() {
        let m = openai();
        let assistant = {
            let mut a = AssistantMessage::empty("openai-responses", "openai", "gpt-5.6");
            a.stop_reason = StopReason::ToolUse;
            a.content = vec![
                AssistantContent::Text(TextContent { text: "앞 답".into(), text_signature: Some("msg_00".into()) }),
                AssistantContent::ToolCall(ToolCall { id: "call_00|fc_00".into(), name: "read".into(), arguments: json!({"path": "x"}), ..Default::default() }),
            ];
            a
        };
        let result = Message::ToolResult(gjc_core::ToolResultMessage {
            tool_call_id: "call_00|fc_00".into(), tool_name: "read".into(),
            content: vec![UserContentBlock::Text(TextContent { text: "본문".into(), text_signature: None })],
            details: None, timestamp: 0, is_error: false,
        });
        let user = Message::User(UserMessage { provider_payload: None,
            content: UserContent::Text("질문".into()), synthetic: None, custom: None, attribution: None, timestamp: 0 });
        let items = build_native_history(&[user, Message::Assistant(assistant), result], &m, None);
        assert_eq!(items[0], json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "질문"}]}));
        assert_eq!(items[1]["id"], "msg_00");
        assert_eq!(items[2]["type"], "function_call");
        assert_eq!(items[2]["call_id"], "call_00");
        assert_eq!(items[2]["id"], "fc_00");
        assert_eq!(items[3], json!({"type": "function_call_output", "call_id": "call_00", "output": "본문"}));
    }

    #[test]
    fn 네이티브_이력은_짝_없는_도구_결과를_stale로_바꾸고_이전_보존을_앞에_둔다() {
        let m = openai();
        let result = Message::ToolResult(gjc_core::ToolResultMessage {
            tool_call_id: "call_zz|fc_zz".into(), tool_name: "read".into(),
            content: vec![UserContentBlock::Text(TextContent { text: "본문".into(), text_signature: None })],
            details: None, timestamp: 0, is_error: false,
        });
        // 원본 `transformMessages`처럼 짝 없는 결과는 `stale-tool-result` 사용자 메시지가 되어 보존 항목 뒤에 간다.
        let items = build_native_history(&[result], &m, Some(&[json!({"type": "compaction", "encrypted_content": "enc"})]));
        assert_eq!(items[0], json!({"type": "compaction", "encrypted_content": "enc"}));
        assert_eq!(items[1]["type"], "message");
        assert_eq!(items[1]["role"], "user");
        assert!(items[1]["content"][0]["text"].as_str().unwrap().contains("<stale-tool-result tool=\"read\""));
    }

    #[test]
    fn 보존은_모양이_맞을_때만_꺼내고_병합한다() {
        assert!(preserved(Some(&json!({"openaiRemoteCompaction": {"provider": "openai", "replacementHistory": [1], "compactionItem": {"type": "compaction", "encrypted_content": "e"}}}))).is_some());
        // compactionItem이 없거나 모양이 틀리면 몫이 없는 것이다.
        assert!(preserved(Some(&json!({"openaiRemoteCompaction": {"provider": "openai", "replacementHistory": [1]}}))).is_none());
        assert!(preserved(Some(&json!({"openaiRemoteCompaction": {"replacementHistory": "x", "compactionItem": {"type": "compaction", "encrypted_content": "e"}}}))).is_none());
        // 병합: 새 몫이 키를 덮어쓰고 다른 키는 보존한다.
        let remote = RemotePreserve { provider: Some("openai".into()), replacement_history: vec![json!({"type": "compaction", "encrypted_content": "e"})], compaction_item: json!({"type": "compaction", "encrypted_content": "e"}) };
        assert_eq!(with_preserved(Some(&json!({"keep": 1})), Some(&remote)), json!({"keep": 1, "openaiRemoteCompaction": {"provider": "openai", "replacementHistory": [{"type": "compaction", "encrypted_content": "e"}], "compactionItem": {"type": "compaction", "encrypted_content": "e"}}}));
    }

    #[test]
    fn 출력_거르기는_상황_조각을_빼고_남긴다() {
        let keep = |v: Value| keep_output_item(&v);
        assert!(keep(json!({"type": "compaction", "encrypted_content": "e"})));
        assert!(keep(json!({"type": "message", "role": "assistant", "content": []})));
        assert!(keep(json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "실제 질문"}]})));
        assert!(!keep(json!({"type": "message", "role": "developer", "content": []})));
        assert!(!keep(json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "<system-reminder>x</system-reminder>"}]})));
        assert!(!keep(json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "# AGENTS.md instructions for x</INSTRUCTIONS>"}]})));
        assert!(!keep(json!({"type": "reasoning"})));
    }

    #[test]
    fn provider_reasoning_summary_and_legacy_thinking_scrub() {
        let mut block = gjc_core::ThinkingContent {
            provenance: Some("summary".into()),
            summary_text: Some("Checked auth store.".into()),
            raw_text: Some("secret raw chain".into()),
            ..Default::default()
        };
        assert_eq!(provider_reasoning_summary(&block, "openai-responses"), Some("Checked auth store."));
        assert_eq!(provider_reasoning_summary(&block, "openai-codex-responses"), Some("Checked auth store."));
        assert_eq!(provider_reasoning_summary(&block, "azure-openai-responses"), Some("Checked auth store."));
        // Anthropic thinking must never qualify even if provenance == "summary".
        assert_eq!(provider_reasoning_summary(&block, "anthropic-messages"), None);
        block.provenance = Some("raw".into());
        assert_eq!(provider_reasoning_summary(&block, "openai-responses"), None);

        let legacy = "## Goal\nFix bug\n[Assistant thinking]: secret chain\nmore lines\n## Tail";
        assert_eq!(strip_legacy_thinking_parts(legacy), "## Goal\nFix bug");
        let mid_line = "Mentioned [Assistant thinking]: inline in prose";
        assert_eq!(strip_legacy_thinking_parts(mid_line), mid_line);
    }
}

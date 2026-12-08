//! 모든 프로바이더 공통 전처리 `transformMessages`(원본 transform-messages.ts:169-492, recon/02 §4.0).
//!
//! - 오류/중단 assistant의 thinking·redactedThinking 제거, 다른 모델의 thinking은 text로 강등,
//! - 다른 모델이 만든 tool call의 thoughtSignature 제거와 id 재매핑(결과 메시지의 id도 같이 치환),
//! - assistant 직후 결과 없는 tool call에 `No result provided` 결과 합성,
//! - 오류/중단 assistant의 tool call에 `aborted` 결과와 turn-aborted developer 가이던스 삽입,
//! - 대응 tool call 없는 고아 tool 결과는 `<stale-tool-result>` user 메시지로 강등,
//! - anthropic-messages 대상이면 인접 thinking 블록 압축.

use gjc_core::{
    Api, AssistantContent, AssistantMessage, DeveloperMessage, Message, Model, StopReason, TextContent, ToolResultMessage,
    UserContent, UserContentBlock, UserMessage, now_ms,
};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

/// `turn-aborted-guidance.md` 원문(끝 줄바꿈 포함).
pub const TURN_ABORTED_GUIDANCE: &str = "<turn-aborted>\nThe previous turn was aborted. Any running tools/commands were terminated. \nIf tools were aborted, they may have partially executed; verify current state before retrying.\n</turn-aborted>\n";

const MIN_CROSS_MODEL_THINKING_REPEAT_COUNT: usize = 64;
const MIN_CROSS_MODEL_THINKING_REPEAT_SAVED_CHARACTERS: usize = 4_096;

/// 다른 모델이 만든 tool call id를 대상 API 규칙에 맞게 바꾸는 함수. `(id, model, source)`.
pub type NormalizeToolCallId<'a> = &'a dyn Fn(&str, &Model, &AssistantMessage) -> String;

static PARAGRAPH_SEPARATOR: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\r?\n(?:[ \t]*\r?\n)+").ok());

/// JS `thinking.split(/(\r?\n(?:[ \t]*\r?\n)+)/)`와 같은 결과: [문단, 구분자, 문단, ...].
fn split_keep_separators(s: &str) -> Vec<&str> {
    let Some(re) = PARAGRAPH_SEPARATOR.as_ref() else { return vec![s] };
    let mut parts = Vec::new();
    let mut last = 0;
    for m in re.find_iter(s) {
        parts.push(s.get(last..m.start()).unwrap_or(""));
        parts.push(m.as_str());
        last = m.end();
    }
    parts.push(s.get(last..).unwrap_or(""));
    parts
}

/// 같은 문단이 64회 이상 연속되고 절감 문자가 4096 이상이면 첫 문단과 표식만 남긴다.
fn compress_repeated_thinking_paragraphs(thinking: &str) -> String {
    let parts = split_keep_separators(thinking);
    let mut out: Vec<String> = Vec::new();
    let mut compressed = false;
    let mut idx = 0usize;
    while idx < parts.len() {
        let paragraph = parts.get(idx).copied().unwrap_or("");
        let mut run_end = idx;
        while run_end + 2 < parts.len() && parts.get(run_end + 2).copied() == Some(paragraph) {
            run_end += 2;
        }
        let repeat = (run_end - idx) / 2 + 1;
        let mut marker: Option<String> = None;
        let mut saved: i64 = 0;
        if !paragraph.is_empty() && repeat >= MIN_CROSS_MODEL_THINKING_REPEAT_COUNT {
            let m = format!("[Repeated paragraph occurred exactly {repeat} consecutive times; only its first occurrence is shown.]");
            saved = (repeat as i64 - 1) * paragraph.chars().count() as i64 - m.chars().count() as i64;
            let mut sep = idx + 3;
            while sep < run_end {
                saved += parts.get(sep).map_or(0, |p| p.chars().count() as i64);
                sep += 2;
            }
            marker = Some(m);
        }
        match marker {
            Some(m) if saved >= MIN_CROSS_MODEL_THINKING_REPEAT_SAVED_CHARACTERS as i64 => {
                out.push(paragraph.to_string());
                if let Some(sep) = parts.get(idx + 1) {
                    out.push((*sep).to_string());
                }
                out.push(m);
                compressed = true;
            }
            _ => {
                for p in parts.iter().take(run_end + 1).skip(idx) {
                    out.push((*p).to_string());
                }
            }
        }
        if let Some(sep) = parts.get(run_end + 1) {
            out.push((*sep).to_string());
        }
        idx = run_end + 2;
    }
    if compressed { out.concat() } else { thinking.to_string() }
}

fn escape_xml_text(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            c => o.push(c),
        }
    }
    o
}

fn escape_xml_attribute(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&apos;"),
            c => o.push(c),
        }
    }
    o
}

fn message_timestamp(m: &Message) -> u64 {
    match m {
        Message::User(u) => u.timestamp,
        Message::Developer(d) => d.timestamp,
        Message::Assistant(a) => a.timestamp,
        Message::ToolResult(t) => t.timestamp,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Resolved,
    Aborted,
}

/// 원본 `repairLatestAssistantThinking`·`repairAllAssistantThinking`: Anthropic 재전송에서 원래 사고 블록으로 되돌아갈 블록을 뺀다.
/// (다른 모델 사고는 글로 바뀌므로 그대로 둔다.)
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ThinkingRepair {
    #[default]
    None,
    Latest,
    All,
}

/// [`transform_messages_with_options`]의 선택지(원본 `transformMessages`의 `options`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct TransformOptions {
    pub repair: ThinkingRepair,
    /// 원본 `dropPrefixInvalidatedThinking`(#8258): 클라이언트 압축 뒤 살아남은 턴처럼 서명된 앞부분이 바뀐
    /// Anthropic 사고 블록을 첫 요청에서 미리 뺀다.
    pub drop_prefix_invalidated_thinking: bool,
}

/// 원본 `carryThinkingPrefixInvalidated`: 복사본 메시지에 무효화 표식을 옮긴다.
pub fn carry_thinking_prefix_invalidated(source: &AssistantMessage, target: &mut AssistantMessage) {
    if source.is_thinking_prefix_invalidated() {
        target.mark_thinking_prefix_invalidated();
    }
}

/// 첫 패스: assistant 블록 변환과 tool call id 재매핑.
fn first_pass(messages: &[Message], model: &Model, normalize: Option<NormalizeToolCallId>, options: TransformOptions) -> Vec<Message> {
    let mut id_map: HashMap<String, String> = HashMap::new();
    let latest_assistant = messages.iter().rposition(|m| matches!(m, Message::Assistant(_)));
    let mut out = Vec::with_capacity(messages.len());
    for (index, msg) in messages.iter().enumerate() {
        match msg {
            // 원본 `convertToLlm`(`session/messages.ts` 524): custom 메시지는 글 내용도 `[{type:"text", text}]` 블록 배열로 모델에 간다.
            Message::User(u) if u.custom.is_some() && matches!(u.content, UserContent::Text(_)) => {
                let mut u = u.clone();
                if let UserContent::Text(text) = &u.content {
                    u.content = UserContent::Blocks(vec![UserContentBlock::Text(TextContent { text: text.clone(), text_signature: None })]);
                }
                out.push(Message::User(u));
            }
            Message::User(_) | Message::Developer(_) => out.push(msg.clone()),
            Message::ToolResult(t) => match id_map.get(&t.tool_call_id) {
                Some(n) if n != &t.tool_call_id => {
                    let mut t = t.clone();
                    t.tool_call_id = n.clone();
                    out.push(Message::ToolResult(t));
                }
                _ => out.push(msg.clone()),
            },
            Message::Assistant(a) => {
                let same = a.provider == model.provider && a.api == model.api.as_str() && a.model == model.id;
                let preserve_latest_anthropic =
                    Some(index) == latest_assistant && model.api == Api::AnthropicMessages && a.api == "anthropic-messages";
                let partial = matches!(a.stop_reason, StopReason::Aborted | StopReason::Error);
                let drop_for_repair = (options.repair == ThinkingRepair::All
                    || (options.repair == ThinkingRepair::Latest && Some(index) == latest_assistant)
                    || (options.drop_prefix_invalidated_thinking && a.is_thinking_prefix_invalidated()))
                    && model.api == Api::AnthropicMessages
                    && a.api == "anthropic-messages";
                let mut content: Vec<AssistantContent> = Vec::with_capacity(a.content.len());
                for block in &a.content {
                    match block {
                        AssistantContent::Thinking(t) => {
                            if partial || (drop_for_repair && (preserve_latest_anthropic || same)) {
                                continue;
                            }
                            if preserve_latest_anthropic {
                                content.push(block.clone());
                                continue;
                            }
                            let signed = t.thinking_signature.as_deref().is_some_and(|s| !s.is_empty());
                            if same && signed {
                                if t.thinking.trim().is_empty() && model.api == Api::AnthropicMessages {
                                    continue;
                                }
                                content.push(block.clone());
                                continue;
                            }
                            if t.thinking.trim().is_empty() {
                                continue;
                            }
                            if same {
                                content.push(block.clone());
                            } else {
                                content.push(AssistantContent::Text(TextContent {
                                    text: compress_repeated_thinking_paragraphs(&t.thinking),
                                    text_signature: None,
                                }));
                            }
                        }
                        AssistantContent::RedactedThinking { .. } => {
                            if partial || (drop_for_repair && (preserve_latest_anthropic || same)) {
                                continue;
                            }
                            if preserve_latest_anthropic || same {
                                content.push(block.clone());
                            }
                        }
                        AssistantContent::Text(t) => {
                            if same {
                                content.push(block.clone());
                            } else {
                                content.push(AssistantContent::Text(TextContent { text: t.text.clone(), text_signature: None }));
                            }
                        }
                        AssistantContent::ToolCall(tc) => {
                            let mut tc = tc.clone();
                            if !same {
                                tc.thought_signature = None;
                                if let Some(norm) = normalize {
                                    let n = norm(&tc.id, model, a);
                                    if n != tc.id {
                                        id_map.insert(tc.id.clone(), n.clone());
                                        tc.id = n;
                                    }
                                }
                            }
                            content.push(AssistantContent::ToolCall(tc));
                        }
                    }
                }
                if model.api == Api::AnthropicMessages {
                    collapse_adjacent_thinking(&mut content);
                }
                let mut a = a.clone();
                a.content = content;
                out.push(Message::Assistant(a));
            }
        }
    }
    out
}

fn collapse_adjacent_thinking(content: &mut Vec<AssistantContent>) {
    let mut prev = false;
    content.retain(|b| {
        let thinking = matches!(b, AssistantContent::Thinking(_));
        let drop = thinking && prev;
        prev = thinking;
        !drop
    });
}

struct Pass2 {
    result: Vec<Message>,
    pending: Vec<(String, String)>,
    pending_aborted: Vec<(String, String)>,
    pending_aborted_ts: Option<u64>,
    status: HashMap<String, Status>,
}

impl Pass2 {
    fn flush_pending(&mut self, ts: u64, real_ids: &HashSet<String>) {
        for (id, name) in std::mem::take(&mut self.pending) {
            if !self.status.contains_key(&id) && !real_ids.contains(&id) {
                self.result.push(Message::ToolResult(ToolResultMessage {
                    tool_call_id: id.clone(),
                    tool_name: name,
                    content: vec![UserContentBlock::text("No result provided")],
                    details: None,
                    is_error: true,
                    timestamp: ts,
                }));
                self.status.insert(id, Status::Resolved);
            }
        }
    }

    fn flush_aborted(&mut self) {
        let Some(ts) = self.pending_aborted_ts.take() else { return };
        for (id, name) in std::mem::take(&mut self.pending_aborted) {
            if !self.status.contains_key(&id) {
                self.result.push(Message::ToolResult(ToolResultMessage {
                    tool_call_id: id.clone(),
                    tool_name: name,
                    content: vec![UserContentBlock::text("aborted")],
                    details: None,
                    is_error: true,
                    timestamp: ts,
                }));
                self.status.insert(id, Status::Aborted);
            }
        }
        self.result.push(Message::Developer(DeveloperMessage {
            content: UserContent::Text(TURN_ABORTED_GUIDANCE.to_string()),
            attribution: None,
            timestamp: ts + 1,
        }));
    }
}

/// 공통 전처리. 입력을 바꾸지 않고 새 목록을 돌려준다.
pub fn transform_messages(messages: &[Message], model: &Model, normalize: Option<NormalizeToolCallId>) -> Vec<Message> {
    transform_messages_with_repair(messages, model, normalize, ThinkingRepair::None)
}

/// [`transform_messages`]에 Anthropic 사고 재전송 수선을 더한 것.
pub fn transform_messages_with_repair(messages: &[Message], model: &Model, normalize: Option<NormalizeToolCallId>, repair: ThinkingRepair) -> Vec<Message> {
    transform_messages_with_options(messages, model, normalize, TransformOptions { repair, drop_prefix_invalidated_thinking: false })
}

/// [`transform_messages`]에 사고 수선과 압축 뒤 무효화 사고 제거(#8258) 옵션을 더한 것.
pub fn transform_messages_with_options(messages: &[Message], model: &Model, normalize: Option<NormalizeToolCallId>, options: TransformOptions) -> Vec<Message> {
    let transformed = first_pass(messages, model, normalize, options);
    let real_ids: HashSet<String> = transformed
        .iter()
        .filter_map(|m| if let Message::ToolResult(t) = m { Some(t.tool_call_id.clone()) } else { None })
        .collect();
    let mut valid_ids: HashSet<String> = HashSet::new();
    for m in &transformed {
        if let Message::Assistant(a) = m {
            for tc in a.tool_calls() {
                valid_ids.insert(tc.id.clone());
            }
        }
    }
    let mut p = Pass2 {
        result: Vec::with_capacity(transformed.len() + 2),
        pending: Vec::new(),
        pending_aborted: Vec::new(),
        pending_aborted_ts: None,
        status: HashMap::new(),
    };
    for msg in &transformed {
        let ts = message_timestamp(msg);
        match msg {
            Message::Assistant(a) => {
                p.flush_pending(ts, &real_ids);
                p.flush_aborted();
                let calls: Vec<(String, String)> = a.tool_calls().map(|t| (t.id.clone(), t.name.clone())).collect();
                if matches!(a.stop_reason, StopReason::Error | StopReason::Aborted) {
                    p.result.push(msg.clone());
                    // Map 삽입 순서와 같게, 같은 id는 마지막 것이 이긴다.
                    let mut dedup: Vec<(String, String)> = Vec::new();
                    for c in calls {
                        match dedup.iter_mut().find(|(i, _)| *i == c.0) {
                            Some(slot) => slot.1 = c.1,
                            None => dedup.push(c),
                        }
                    }
                    p.pending_aborted = dedup;
                    p.pending_aborted_ts = Some(a.timestamp);
                    continue;
                }
                if !calls.is_empty() {
                    p.pending = calls;
                }
                p.result.push(msg.clone());
            }
            Message::ToolResult(t) => {
                if let Some(pos) = p.pending_aborted.iter().position(|(i, _)| *i == t.tool_call_id) {
                    p.pending_aborted.remove(pos);
                    p.status.insert(t.tool_call_id.clone(), Status::Resolved);
                    p.result.push(msg.clone());
                    continue;
                }
                if p.status.get(&t.tool_call_id) == Some(&Status::Aborted) {
                    continue;
                }
                if !valid_ids.contains(&t.tool_call_id) {
                    if !p.pending.is_empty() || !p.pending_aborted.is_empty() {
                        continue;
                    }
                    let texts: Vec<&str> = t
                        .content
                        .iter()
                        .filter_map(|c| match c {
                            UserContentBlock::Text(x) if !x.text.trim().is_empty() => Some(x.text.as_str()),
                            _ => None,
                        })
                        .collect();
                    if !texts.is_empty() {
                        let err_attr = if t.is_error { " is-error=\"true\"" } else { "" };
                        let body = escape_xml_text(&texts.join("\n"));
                        p.result.push(Message::User(UserMessage { provider_payload: None,
                            content: UserContent::Text(format!(
                                "<stale-tool-result tool=\"{}\" id=\"{}\"{}>\n{}\n</stale-tool-result>",
                                escape_xml_attribute(&t.tool_name),
                                escape_xml_attribute(&t.tool_call_id),
                                err_attr,
                                body
                            )),
                            synthetic: None, custom: None,
                            attribution: None,
                            timestamp: ts,
                        }));
                    }
                    continue;
                }
                p.status.insert(t.tool_call_id.clone(), Status::Resolved);
                p.result.push(msg.clone());
            }
            Message::User(_) | Message::Developer(_) => {
                p.flush_pending(ts, &real_ids);
                p.flush_aborted();
                p.result.push(msg.clone());
            }
        }
    }
    p.flush_pending(now_ms(), &real_ids);
    p.flush_aborted();
    p.result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::model;
    use gjc_core::{ThinkingContent, ToolCall, Usage};
    use serde_json::json;

    fn assistant(model: &Model, content: Vec<AssistantContent>, stop: StopReason, ts: u64) -> Message {
        let mut a = AssistantMessage::empty(model.api.as_str(), &model.provider, &model.id);
        a.content = content;
        a.stop_reason = stop;
        a.timestamp = ts;
        a.usage = Usage::default();
        Message::Assistant(a)
    }

    fn call(id: &str) -> AssistantContent {
        AssistantContent::ToolCall(ToolCall { id: id.into(), name: "read".into(), arguments: json!({}), ..Default::default() })
    }

    fn result(id: &str, text: &str, ts: u64) -> Message {
        Message::ToolResult(ToolResultMessage {
            tool_call_id: id.into(),
            tool_name: "read".into(),
            content: vec![UserContentBlock::text(text)],
            details: None,
            is_error: false,
            timestamp: ts,
        })
    }

    fn roles(v: &[Message]) -> Vec<&'static str> {
        v.iter().map(Message::role).collect()
    }

    #[test]
    fn synthesizes_missing_results_before_next_user_turn() {
        let m = model(Api::AnthropicMessages, "anthropic", "claude");
        let msgs = vec![
            Message::user_text("go"),
            assistant(&m, vec![call("a"), call("b")], StopReason::ToolUse, 10),
            result("a", "ok", 11),
            Message::user_text("next"),
        ];
        let out = transform_messages(&msgs, &m, None);
        assert_eq!(roles(&out), ["user", "assistant", "toolResult", "toolResult", "user"]);
        let Message::ToolResult(t) = &out[3] else { panic!("합성 결과 아님") };
        assert_eq!(t.tool_call_id, "b");
        assert!(t.is_error);
        assert_eq!(t.content, vec![UserContentBlock::text("No result provided")]);
    }

    #[test]
    fn aborted_assistant_gets_aborted_results_and_guidance() {
        let m = model(Api::OpenAiCompletions, "openai", "gpt");
        let msgs = vec![
            assistant(
                &m,
                vec![AssistantContent::Thinking(ThinkingContent { thinking: "부분".into(), ..Default::default() }), call("x")],
                StopReason::Aborted,
                100,
            ),
            Message::user_text("again"),
        ];
        let out = transform_messages(&msgs, &m, None);
        assert_eq!(roles(&out), ["assistant", "toolResult", "developer", "user"]);
        let Message::Assistant(a) = &out[0] else { panic!() };
        assert_eq!(a.content.len(), 1, "중단된 assistant의 thinking은 제거");
        let Message::Developer(d) = &out[2] else { panic!() };
        assert_eq!(d.timestamp, 101);
        assert_eq!(d.content.joined_text(), TURN_ABORTED_GUIDANCE);
    }

    #[test]
    fn real_result_after_aborted_call_is_kept_without_synthetic() {
        let m = model(Api::OpenAiCompletions, "openai", "gpt");
        let msgs = vec![assistant(&m, vec![call("x")], StopReason::Error, 5), result("x", "real", 6), Message::user_text("u")];
        let out = transform_messages(&msgs, &m, None);
        assert_eq!(roles(&out), ["assistant", "toolResult", "developer", "user"]);
        let Message::ToolResult(t) = &out[1] else { panic!() };
        assert_eq!(t.content, vec![UserContentBlock::text("real")]);
    }

    #[test]
    fn orphan_result_becomes_escaped_stale_user_message() {
        let m = model(Api::OpenAiCompletions, "openai", "gpt");
        let mut orphan = result("gone\"id", "a<b>&c", 7);
        if let Message::ToolResult(t) = &mut orphan {
            t.is_error = true;
        }
        let out = transform_messages(&[Message::user_text("u"), orphan], &m, None);
        assert_eq!(roles(&out), ["user", "user"]);
        let Message::User(u) = &out[1] else { panic!() };
        assert_eq!(
            u.content.joined_text(),
            "<stale-tool-result tool=\"read\" id=\"gone&quot;id\" is-error=\"true\">\na&lt;b&gt;&amp;c\n</stale-tool-result>"
        );
    }

    #[test]
    fn orphan_inside_open_window_is_dropped() {
        let m = model(Api::OpenAiCompletions, "openai", "gpt");
        let msgs = vec![assistant(&m, vec![call("a")], StopReason::ToolUse, 1), result("zzz", "orphan", 2), result("a", "ok", 3)];
        let out = transform_messages(&msgs, &m, None);
        assert_eq!(roles(&out), ["assistant", "toolResult"]);
    }

    #[test]
    fn foreign_model_thinking_degrades_and_ids_are_remapped() {
        let src = model(Api::OpenAiResponses, "openai", "gpt-5");
        let dst = model(Api::AnthropicMessages, "anthropic", "claude");
        let mut tc = ToolCall { id: "call|item.1".into(), name: "read".into(), arguments: json!({}), ..Default::default() };
        tc.thought_signature = Some("sig".into());
        let msgs = vec![
            assistant(
                &src,
                vec![
                    AssistantContent::Thinking(ThinkingContent { thinking: "생각".into(), thinking_signature: Some("{}".into()), ..Default::default() }),
                    AssistantContent::RedactedThinking { data: "x".into() },
                    AssistantContent::ToolCall(tc),
                ],
                StopReason::ToolUse,
                1,
            ),
            result("call|item.1", "ok", 2),
        ];
        let norm = |id: &str, _: &Model, _: &AssistantMessage| crate::common::normalize_tool_call_id(id);
        let out = transform_messages(&msgs, &dst, Some(&norm));
        let Message::Assistant(a) = &out[0] else { panic!() };
        assert_eq!(a.content.len(), 2);
        assert!(matches!(&a.content[0], AssistantContent::Text(t) if t.text == "생각"));
        let AssistantContent::ToolCall(c) = &a.content[1] else { panic!() };
        assert_eq!(c.id, "call_item_1");
        assert_eq!(c.thought_signature, None);
        let Message::ToolResult(r) = &out[1] else { panic!() };
        assert_eq!(r.tool_call_id, "call_item_1");
    }

    #[test]
    fn same_model_signed_thinking_kept_but_empty_signed_dropped_for_anthropic() {
        let m = model(Api::AnthropicMessages, "anthropic", "claude");
        let signed = |t: &str| {
            AssistantContent::Thinking(ThinkingContent { thinking: t.into(), thinking_signature: Some("sig".into()), ..Default::default() })
        };
        let msgs = vec![
            assistant(&m, vec![signed("keep"), call("a")], StopReason::ToolUse, 1),
            result("a", "ok", 2),
            assistant(&m, vec![signed(" "), AssistantContent::Text(TextContent { text: "t".into(), text_signature: None })], StopReason::Stop, 3),
            Message::user_text("u"),
            assistant(&m, vec![signed("x")], StopReason::Stop, 4),
        ];
        let out = transform_messages(&msgs, &m, None);
        let Message::Assistant(a0) = &out[0] else { panic!() };
        assert_eq!(a0.content.len(), 2);
        let Message::Assistant(a1) = &out[2] else { panic!() };
        // 마지막 assistant가 아니고 서명 있는 빈 thinking은 제거된다.
        assert_eq!(a1.content.len(), 1);
    }

    #[test]
    fn adjacent_thinking_collapsed_for_anthropic_only() {
        let m = model(Api::AnthropicMessages, "anthropic", "claude");
        let th = |t: &str| AssistantContent::Thinking(ThinkingContent { thinking: t.into(), thinking_signature: Some("s".into()), ..Default::default() });
        let msgs = vec![assistant(&m, vec![th("a"), th("b"), call("c")], StopReason::ToolUse, 1), result("c", "ok", 2)];
        let Message::Assistant(a) = &transform_messages(&msgs, &m, None)[0] else { panic!() };
        assert_eq!(a.content.len(), 2);
    }

    #[test]
    fn repeated_paragraphs_compressed_only_over_threshold() {
        let para = "같은 문단 ".repeat(50);
        let many = vec![para.as_str(); 80].join("\n\n");
        let out = compress_repeated_thinking_paragraphs(&many);
        assert!(out.ends_with("[Repeated paragraph occurred exactly 80 consecutive times; only its first occurrence is shown.]"));
        assert!(out.starts_with(&para));
        let few = [para.as_str(); 5].join("\n\n");
        assert_eq!(compress_repeated_thinking_paragraphs(&few), few);
    }

    #[test]
    fn prefix_invalidated_thinking_dropped_only_when_option_enabled_for_anthropic() {
        let m = model(Api::AnthropicMessages, "anthropic", "claude-sonnet-4-6");
        let signed = AssistantContent::Thinking(ThinkingContent {
            thinking: "old thought".into(),
            thinking_signature: Some("sig-1".into()),
            ..Default::default()
        });
        let redacted = AssistantContent::RedactedThinking { data: "opaque".into() };
        let text = AssistantContent::Text(TextContent { text: "kept reply".into(), text_signature: None });
        let mut msg = assistant(&m, vec![signed, redacted, text], StopReason::Stop, 1);
        if let Message::Assistant(a) = &mut msg {
            a.mark_thinking_prefix_invalidated();
        }
        // Without option enabled, native thinking stays intact.
        let keep = transform_messages(&[msg.clone()], &m, None);
        let Message::Assistant(a_keep) = &keep[0] else { panic!() };
        assert_eq!(a_keep.content.len(), 3);

        // With drop_prefix_invalidated_thinking enabled, signed & redacted thinking are dropped.
        let dropped = transform_messages_with_options(
            &[msg],
            &m,
            None,
            TransformOptions { repair: ThinkingRepair::None, drop_prefix_invalidated_thinking: true },
        );
        let Message::Assistant(a_drop) = &dropped[0] else { panic!() };
        assert_eq!(a_drop.content.len(), 1);
        assert!(matches!(&a_drop.content[0], AssistantContent::Text(t) if t.text == "kept reply"));
    }
}

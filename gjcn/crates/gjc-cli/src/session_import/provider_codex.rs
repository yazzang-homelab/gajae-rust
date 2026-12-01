//! 원본 `session-import/provider-codex.ts`: Codex CLI rollout JSONL(`rollout-*.jsonl`)을
//! provider 중립 IR로 파싱한다.
//! 파싱 실패·필수 필드 부재 레코드는 결정적 다이제스트와 함께 격리하고 절대 조용히 버리지 않는다.

use serde_json::Value;

use super::types::{Counts, FormatId, ImportedConversation, ProviderId, QuarantineRecord, Role};
use super::{ImportSink, bound_evidence};

/// 원본 `CodexParseResult`.
pub struct CodexParseResult {
    pub conversation: ImportedConversation,
    pub quarantine: Vec<QuarantineRecord>,
    pub counts: Counts,
    pub redaction_kinds: Vec<String>,
}

/// 원본 `textFromContentBlocks`: output_text/input_text/text 블록의 text만 이어 붙인다.
fn text_from_content_blocks(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    let Some(blocks) = content.as_array() else { return String::new() };
    let parts: Vec<&str> = blocks
        .iter()
        .filter(|b| {
            b.get("text").is_some_and(Value::is_string)
                && matches!(b.get("type").and_then(Value::as_str), Some("output_text" | "input_text" | "text"))
        })
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect();
    parts.join("\n")
}

/// 원본 `summarizeArguments`: JSON이면 command/cmd/path/file_path/input/query를 꺼낸다.
fn summarize_arguments(args: &Value) -> String {
    let Some(raw) = args.as_str().filter(|s| !s.is_empty()) else { return String::new() };
    let trimmed = raw.trim();
    if let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
        && let Some(obj) = parsed.as_object()
    {
        if let Some(command) = obj.get("command") {
            if let Some(parts) = command.as_array()
                && parts.iter().all(Value::is_string)
            {
                return parts.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ");
            }
            if let Some(command) = command.as_str() {
                return command.to_string();
            }
        }
        for key in ["cmd", "path", "file_path", "input", "query"] {
            if let Some(v) = obj.get(key).and_then(Value::as_str) {
                return v.to_string();
            }
        }
    }
    trimmed.to_string()
}

/// 원본 `parseCodexRollout`.
pub fn parse_codex_rollout(text: &str) -> CodexParseResult {
    let mut sink = ImportSink::new();
    let mut source_session_id: Option<String> = None;
    let mut title: Option<String> = None;
    let mut cwd: Option<String> = None;

    for (index, raw_line) in text.split('\n').enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let record_number = index + 1;
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            sink.quarantine_record(record_number, line, "invalid_json");
            continue;
        };
        if !record.is_object() || !record.get("type").is_some_and(Value::is_string) {
            sink.quarantine_record(record_number, line, "invalid_json");
            continue;
        }
        let timestamp = record.get("timestamp").and_then(Value::as_str);

        match record.get("type").and_then(Value::as_str) {
            Some("session_meta") => {
                let Some(payload) = record.get("payload").filter(|p| p.is_object()) else {
                    sink.quarantine_record(record_number, line, "missing_fields");
                    continue;
                };
                if let Some(id) = payload.get("id").and_then(Value::as_str) {
                    source_session_id = Some(sink.redact(id));
                }
                if let Some(c) = payload.get("cwd").and_then(Value::as_str) {
                    cwd = Some(sink.redact(c));
                }
                if let Some(t) = payload.get("title").and_then(Value::as_str).filter(|t| !t.trim().is_empty()) {
                    title = Some(sink.redact(t).trim().to_string());
                }
                sink.counts.mapped += 1;
            }
            Some("response_item") => {
                let Some(payload) = record.get("payload").filter(|p| p.is_object() && p.get("type").is_some_and(Value::is_string)) else {
                    sink.quarantine_record(record_number, line, "missing_fields");
                    continue;
                };
                match payload.get("type").and_then(Value::as_str) {
                    Some("message") => {
                        let role = payload.get("role").and_then(Value::as_str);
                        sink.counts.mapped += 1;
                        match role {
                            Some("user") => sink.push_message(Role::User, &text_from_content_blocks(payload.get("content").unwrap_or(&Value::Null)), timestamp),
                            Some("assistant") => sink.push_message(Role::Assistant, &text_from_content_blocks(payload.get("content").unwrap_or(&Value::Null)), timestamp),
                            // developer/system 프롬프트는 provider 프레이밍이지 대화가 아니다.
                            _ => {}
                        }
                    }
                    // 모델 내부 추론은 절대 가져오지 않는다(non-goal).
                    Some("reasoning") => sink.counts.mapped += 1,
                    Some("function_call") => {
                        let name = sink.redact(payload.get("name").and_then(Value::as_str).unwrap_or("tool"));
                        let summary = sink.redact(&bound_evidence(&summarize_arguments(payload.get("arguments").unwrap_or(&Value::Null))));
                        sink.add_evidence(if summary.is_empty() { format!("$ {name}") } else { format!("$ {name} {summary}") });
                        sink.counts.mapped += 1;
                    }
                    Some("function_call_output" | "custom_tool_call_output") => {
                        let output = match payload.get("output") {
                            Some(o) if o.is_object() => serde_json::to_string(o).unwrap_or_default(),
                            Some(o) => o.as_str().unwrap_or("").to_string(),
                            None => String::new(),
                        };
                        let summary = sink.redact(&bound_evidence(&output));
                        if !summary.is_empty() {
                            sink.add_evidence(format!("→ {summary}"));
                        }
                        sink.counts.mapped += 1;
                    }
                    Some("custom_tool_call") => {
                        let name = sink.redact(payload.get("name").and_then(Value::as_str).unwrap_or("tool"));
                        let input = payload.get("input").and_then(Value::as_str).unwrap_or("");
                        let summary = sink.redact(&bound_evidence(input));
                        sink.add_evidence(if summary.is_empty() { format!("$ {name}") } else { format!("$ {name} {summary}") });
                        sink.counts.mapped += 1;
                    }
                    Some("local_shell_call") => {
                        let command = payload
                            .get("action")
                            .filter(|a| a.is_object())
                            .and_then(|a| a.get("command"))
                            .and_then(Value::as_array)
                            .map(|c| c.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "))
                            .unwrap_or_default();
                        let summary = sink.redact(&bound_evidence(&command));
                        sink.add_evidence(if summary.is_empty() { "$ shell".to_string() } else { format!("$ {summary}") });
                        sink.counts.mapped += 1;
                    }
                    Some("web_search_call") => {
                        sink.add_evidence("[web search]".to_string());
                        sink.counts.mapped += 1;
                    }
                    _ => sink.quarantine_record(record_number, line, "unknown_record"),
                }
            }
            Some("event_msg") => {
                let Some(payload) = record.get("payload").filter(|p| p.is_object() && p.get("type").is_some_and(Value::is_string)) else {
                    sink.quarantine_record(record_number, line, "missing_fields");
                    continue;
                };
                match payload.get("type").and_then(Value::as_str) {
                    Some("user_message") => {
                        sink.counts.mapped += 1;
                        sink.push_message(Role::User, payload.get("message").and_then(Value::as_str).unwrap_or(""), timestamp);
                    }
                    Some("agent_message") => {
                        sink.counts.mapped += 1;
                        sink.push_message(Role::Assistant, payload.get("message").and_then(Value::as_str).unwrap_or(""), timestamp);
                    }
                    // 추론/토큰 텔레메트리는 모델 내부 또는 표시 전용이다.
                    Some(
                        "agent_reasoning"
                        | "agent_reasoning_delta"
                        | "agent_reasoning_raw_content"
                        | "agent_reasoning_raw_content_delta"
                        | "agent_reasoning_section_break"
                        | "token_count",
                    ) => sink.counts.mapped += 1,
                    // 알아본 이벤트 봉투, 매핑할 수 없는 페이로드 변형.
                    _ => sink.quarantine_record(record_number, line, "unknown_record"),
                }
            }
            // provider 환경 프레이밍; 대화 내용이 아니다.
            Some("turn_context" | "world_state") => sink.counts.mapped += 1,
            _ => sink.quarantine_record(record_number, line, "unknown_record"),
        }
    }
    sink.close_evidence();

    CodexParseResult {
        conversation: ImportedConversation {
            provider: ProviderId::Codex,
            format: FormatId::CodexRolloutJsonl,
            source_session_id,
            title,
            cwd,
            messages: sink.messages,
        },
        quarantine: sink.quarantine,
        counts: sink.counts,
        redaction_kinds: sink.redaction_kinds.into_iter().collect(),
    }
}

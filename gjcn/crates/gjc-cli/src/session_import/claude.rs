//! 원본 `session-import/claude.ts`: Claude의 두 1st-party 관찰 가능 형식.
//!
//! 1. `claude-code-jsonl` — Claude Code 세션 기록(`~/.claude/projects/<slug>/<uuid>.jsonl`),
//!    줄마다 `type: "user" | "assistant" | "summary" | "system" | …`인 JSON 객체.
//! 2. `claude-export-json` — claude.ai 데이터 내보내기(`conversations.json`): `chat_messages`가
//!    `sender: "human" | "assistant"`와 `content` 블록을 싣는 대화 배열(또는 단일 객체).
//!
//! 격리 계약은 Codex 어댑터와 같다: 매핑할 수 없는 레코드/메시지는 세고 다이제스트한다.

use serde_json::Value;

use super::types::{Counts, FormatId, ImportedConversation, ProviderId, QuarantineRecord, Role};
use super::{ImportSink, bound_evidence};

/// 원본 `ClaudeParseResult`.
pub struct ClaudeParseResult {
    pub conversation: ImportedConversation,
    pub quarantine: Vec<QuarantineRecord>,
    pub counts: Counts,
    pub redaction_kinds: Vec<String>,
}

/// 원본 `toolUseSummary`.
fn tool_use_summary(input: &Value) -> String {
    if !input.is_object() {
        return String::new();
    }
    for key in ["command", "file_path", "path", "pattern", "query", "url"] {
        if let Some(v) = input.get(key).and_then(Value::as_str) {
            return v.to_string();
        }
    }
    if let Some(v) = input.get("prompt").and_then(Value::as_str) {
        return bound_evidence(v);
    }
    if let Some(v) = input.get("content").and_then(Value::as_str) {
        return bound_evidence(v);
    }
    String::new()
}

/// 원본 `toolResultText`: 문자열이면 그대로, 배열이면 text 블록만 이어 붙인다.
fn tool_result_text(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    let Some(blocks) = content.as_array() else { return String::new() };
    let parts: Vec<&str> = blocks
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect();
    parts.join("\n")
}

/// 원본 `parseClaudeCodeTranscript`: Claude Code 세션 JSONL 기록을 파싱한다.
pub fn parse_claude_code_transcript(text: &str) -> ClaudeParseResult {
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
        if source_session_id.is_none()
            && let Some(id) = record.get("sessionId").and_then(Value::as_str)
        {
            source_session_id = Some(sink.redact(id));
        }
        if cwd.is_none()
            && let Some(c) = record.get("cwd").and_then(Value::as_str)
        {
            cwd = Some(sink.redact(c));
        }
        let timestamp = record.get("timestamp").and_then(Value::as_str);

        match record.get("type").and_then(Value::as_str) {
            Some("summary") => {
                if let Some(s) = record.get("summary").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                    title = Some(sink.redact(s).trim().to_string());
                }
                sink.counts.mapped += 1;
            }
            Some("user" | "assistant") => {
                let Some(message) = record.get("message").filter(|m| m.is_object()) else {
                    sink.quarantine_record(record_number, line, "missing_fields");
                    continue;
                };
                sink.counts.mapped += 1;
                // 명령/시스템 부기 행은 대화가 아니다.
                let is_meta = record.get("isMeta").and_then(Value::as_bool) == Some(true)
                    || record.get("isSidechain").and_then(Value::as_bool) == Some(true);
                if is_meta {
                    continue;
                }
                let role = if record.get("type").and_then(Value::as_str) == Some("user") { Role::User } else { Role::Assistant };
                let content = message.get("content").unwrap_or(&Value::Null);
                if let Some(s) = content.as_str() {
                    sink.push_message(role, s, timestamp);
                    continue;
                }
                let Some(blocks) = content.as_array() else { continue };
                for block in blocks {
                    if !block.is_object() || !block.get("type").is_some_and(Value::is_string) {
                        continue;
                    }
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => sink.push_message(role, block.get("text").and_then(Value::as_str).unwrap_or(""), timestamp),
                        // 모델 내부 추론은 절대 가져오지 않는다(non-goal).
                        Some("thinking") => {}
                        Some("tool_use") => {
                            let name = sink.redact(block.get("name").and_then(Value::as_str).unwrap_or("tool"));
                            let summary = sink.redact(&bound_evidence(&tool_use_summary(block.get("input").unwrap_or(&Value::Null))));
                            sink.add_evidence(if summary.is_empty() { format!("$ {name}") } else { format!("$ {name} {summary}") });
                        }
                        Some("tool_result") => {
                            let summary = sink.redact(&bound_evidence(&tool_result_text(block.get("content").unwrap_or(&Value::Null))));
                            if !summary.is_empty() {
                                sink.add_evidence(format!("→ {summary}"));
                            }
                        }
                        // image/document 블록과 미래 변형: 안전하게 표현할 수 없는 보이는 내용은
                        // 한도 안의 자리표시 증거가 된다.
                        Some(ty @ ("image" | "document")) => sink.add_evidence(format!("[{ty}]")),
                        _ => {}
                    }
                }
            }
            // provider 훅/부기; 대화 내용이 아니다.
            Some("system" | "file-history-snapshot" | "queue-operation") => sink.counts.mapped += 1,
            _ => sink.quarantine_record(record_number, line, "unknown_record"),
        }
    }
    sink.close_evidence();

    ClaudeParseResult {
        conversation: ImportedConversation {
            provider: ProviderId::Claude,
            format: FormatId::ClaudeCodeJsonl,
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

/// 원본 `claudeExportMessageText`: 현재 export는 구조화 content, 예전 것은 `text`.
fn claude_export_message_text(message: &Value) -> String {
    if let Some(blocks) = message.get("content").and_then(Value::as_array) {
        let parts: Vec<&str> = blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect();
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    message.get("text").and_then(Value::as_str).unwrap_or("").to_string()
}

fn empty_result(sink: ImportSink) -> ClaudeParseResult {
    ClaudeParseResult {
        conversation: ImportedConversation {
            provider: ProviderId::Claude,
            format: FormatId::ClaudeExportJson,
            source_session_id: None,
            title: None,
            cwd: None,
            messages: sink.messages,
        },
        quarantine: sink.quarantine,
        counts: sink.counts,
        redaction_kinds: sink.redaction_kinds.into_iter().collect(),
    }
}

/// 원본 `parseClaudeExport`: claude.ai 데이터 export(배열 또는 단일 객체)를 파싱한다.
pub fn parse_claude_export(text: &str) -> ClaudeParseResult {
    let mut sink = ImportSink::new();
    let parsed: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => {
            sink.quarantine_record(1, text, "invalid_json");
            return empty_result(sink);
        }
    };

    let conversations: &[Value] = match &parsed {
        Value::Array(a) => a.as_slice(),
        other => std::slice::from_ref(other),
    };
    if conversations.is_empty() || !conversations.iter().all(Value::is_object) {
        sink.quarantine_record(1, text, "missing_fields");
        return empty_result(sink);
    }
    // 결정적 순서: export 배열 순서를 보존하고, 아니면 created_at으로 정렬해
    // 여러 대화 파일도 시간순으로 재구성한다(원본은 `created_at` 문자열 localeCompare 정렬).
    let mut ordered: Vec<&Value> = conversations.iter().collect();
    ordered.sort_by(|a, b| {
        let left = a.get("created_at").and_then(Value::as_str).unwrap_or("");
        let right = b.get("created_at").and_then(Value::as_str).unwrap_or("");
        left.cmp(right)
    });

    let mut title: Option<String> = None;
    let mut source_session_id: Option<String> = None;
    let mut record_number = 0usize;
    for conversation in ordered {
        if source_session_id.is_none()
            && let Some(id) = conversation.get("uuid").and_then(Value::as_str)
        {
            source_session_id = Some(sink.redact(id));
        }
        if title.is_none()
            && let Some(name) = conversation.get("name").and_then(Value::as_str).filter(|n| !n.trim().is_empty())
        {
            title = Some(sink.redact(name).trim().to_string());
        }
        let Some(chat_messages) = conversation.get("chat_messages").and_then(Value::as_array) else {
            record_number += 1;
            let raw = serde_json::to_string(conversation).unwrap_or_default();
            sink.quarantine_record(record_number, &raw, "missing_fields");
            continue;
        };
        for message in chat_messages {
            record_number += 1;
            if !message.is_object() {
                let raw = serde_json::to_string(message).unwrap_or_default();
                sink.quarantine_record(record_number, &raw, "invalid_json");
                continue;
            }
            let sender = message.get("sender").and_then(Value::as_str);
            if sender != Some("human") && sender != Some("assistant") {
                let raw = serde_json::to_string(message).unwrap_or_default();
                sink.quarantine_record(record_number, &raw, "unknown_record");
                continue;
            }
            sink.counts.mapped += 1;
            let timestamp = message.get("created_at").and_then(Value::as_str);
            let role = if sender == Some("human") { Role::User } else { Role::Assistant };
            sink.push_message(role, &claude_export_message_text(message), timestamp);
        }
    }
    sink.close_evidence();

    ClaudeParseResult {
        conversation: ImportedConversation {
            provider: ProviderId::Claude,
            format: FormatId::ClaudeExportJson,
            source_session_id,
            title,
            cwd: None,
            messages: sink.messages,
        },
        quarantine: sink.quarantine,
        counts: sink.counts,
        redaction_kinds: sink.redaction_kinds.into_iter().collect(),
    }
}

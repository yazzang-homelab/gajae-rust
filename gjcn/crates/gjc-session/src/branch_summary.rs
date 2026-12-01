//! 트리 이동 때 떠나는 가지의 요약(원본 `packages/agent/src/compaction/branch-summarization.ts`).
//!
//! 옛 leaf에서 새 자리와의 공통 조상까지 엔트리를 모으고([`collect_entries`]), 최근 것부터 토큰 예산 안에서 메시지를 고른 뒤
//! ([`prepare_branch_entries`]) 대화를 글로 직렬화해 요약 요청 글을 만든다([`summary_prompt`]). 모델 호출은 실행기(`gjc-cli`)가 하고,
//! 받은 글에 머리말과 파일 목록을 붙이는 것은 [`finish_summary`]다.

use std::collections::HashSet;

use gjc_core::Message;
use serde_json::{Value, json};

use crate::compaction::{self, FileOps};
use crate::session::{SessionEntry, SessionManager, branch_entry_message};

const BRANCH_SUMMARY_PROMPT: &str = include_str!("../prompts/branch-summary.md");
const BRANCH_SUMMARY_PREAMBLE: &str = include_str!("../prompts/branch-summary-preamble.md");

/// 원본 `generateBranchSummary`의 `reserveTokens` 기본값.
pub const DEFAULT_RESERVE_TOKENS: u64 = 16384;
/// 원본 `generateBranchSummary`의 `maxTokens`.
pub const SUMMARY_MAX_TOKENS: u64 = 2048;
/// 원본 `generateBranchSummary`: 예산에 든 메시지가 없을 때의 요약.
pub const NO_CONTENT_SUMMARY: &str = "No content to summarize";

/// `branchSummary.*` 설정(원본 `settings-schema.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BranchSummarySettings {
    pub enabled: bool,
    pub reserve_tokens: u64,
}

impl BranchSummarySettings {
    pub fn from_settings(settings: &crate::Settings) -> Self {
        Self {
            enabled: settings.get_bool("branchSummary.enabled").unwrap_or(false),
            reserve_tokens: settings.get("branchSummary.reserveTokens").and_then(Value::as_f64).filter(|v| v.is_finite()).unwrap_or(DEFAULT_RESERVE_TOKENS as f64) as u64,
        }
    }
}

/// 원본 `#isEphemeralCustomMessageType`: 요청마다 새로 붙는 휘발 컨텍스트는 요약에 넣지 않는다.
fn is_ephemeral_custom(entry: &SessionEntry) -> bool {
    entry.kind == "custom_message" && matches!(entry.field("customType").and_then(Value::as_str), Some("volatile-project-context" | "untrusted-mcp-server-instructions"))
}

/// 원본 `collectEntriesForBranchSummary`(+ `#withoutEphemeralCustomMessageEntries`): 옛 leaf에서 거슬러 올라가 `target`과의
/// 가장 깊은 공통 조상 앞까지의 엔트리(시간순)와 그 공통 조상 id. 압축 경계에서 멈추지 않는다.
pub fn collect_entries(session: &SessionManager, old_leaf: Option<&str>, target: &str) -> (Vec<SessionEntry>, Option<String>) {
    let Some(old_leaf) = old_leaf else { return (Vec::new(), None) };
    let old_path: HashSet<&str> = session.get_branch(Some(old_leaf)).iter().map(|e| e.id.as_str()).collect();
    let common = session.get_branch(Some(target)).iter().rev().find(|e| old_path.contains(e.id.as_str())).map(|e| e.id.clone());
    let mut entries = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut current = Some(old_leaf.to_string());
    while let Some(id) = current.filter(|c| Some(c) != common.as_ref()) {
        if !seen.insert(id.clone()) {
            break;
        }
        let Some(entry) = session.entry(&id) else { break };
        current = entry.parent_id.clone();
        entries.push(entry.clone());
    }
    entries.reverse();
    entries.retain(|e| !is_ephemeral_custom(e));
    (entries, common)
}

/// 원본 `BranchPreparation`.
#[derive(Debug, Clone, Default)]
pub struct BranchPreparation {
    /// 요약할 메시지(시간순, LLM 모양).
    pub messages: Vec<Message>,
    pub file_ops: FileOps,
    pub total_tokens: u64,
}

/// 원본 `getMessageFromEntry`가 내는 세션 모양 메시지(토큰 어림·파일 연산 추출용).
fn agent_message(entry: &SessionEntry) -> Option<Value> {
    match entry.kind.as_str() {
        "message" => entry.field("message").filter(|m| m.get("role").and_then(Value::as_str) != Some("toolResult")).cloned(),
        "custom_message" => Some(json!({"role": "custom", "content": entry.field("content").cloned().unwrap_or(Value::Null)})),
        "branch_summary" => Some(json!({"role": "branchSummary", "summary": entry.field("summary").cloned().unwrap_or(Value::Null)})),
        "compaction" => Some(json!({"role": "compactionSummary", "summary": entry.field("summary").cloned().unwrap_or(Value::Null)})),
        _ => None,
    }
}

/// 원본 `prepareBranchEntries`: 파일 연산은 모든 엔트리(앞선 가지 요약의 `details` 포함)에서 모으고, 메시지는 최근 것부터
/// `token_budget`(0 이하면 무제한)에 닿을 때까지 고른다. 예산을 넘긴 것이 요약 엔트리면 예산의 90% 아래일 때 하나 더 넣는다.
pub fn prepare_branch_entries(entries: &[SessionEntry], token_budget: i64) -> BranchPreparation {
    let mut file_ops = FileOps::default();
    for entry in entries {
        if entry.kind != "branch_summary" || entry.field("fromExtension").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(details) = entry.field("details").filter(|d| d.is_object()) else { continue };
        let strings = |key: &str| details.get(key).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>());
        if let Some(read) = strings("readFiles") {
            file_ops.read.extend(read);
        }
        if let Some(modified) = strings("modifiedFiles") {
            file_ops.edited.extend(modified);
        }
    }
    let mut picked: Vec<Message> = Vec::new();
    let mut total_tokens = 0u64;
    for entry in entries.iter().rev() {
        let Some(agent) = agent_message(entry) else { continue };
        let Some(message) = branch_entry_message(entry) else { continue };
        compaction::extract_file_ops(&agent, &mut file_ops);
        let tokens = compaction::estimate_message_tokens(&agent);
        if token_budget > 0 && (total_tokens + tokens) as i64 > token_budget {
            if matches!(entry.kind.as_str(), "compaction" | "branch_summary") && (total_tokens as f64) < token_budget as f64 * 0.9 {
                picked.push(message);
                total_tokens += tokens;
            }
            break;
        }
        picked.push(message);
        total_tokens += tokens;
    }
    picked.reverse();
    BranchPreparation { messages: picked, file_ops, total_tokens }
}

/// 원본 `generateBranchSummary`의 예산: 모델 창(없으면 128000)에서 `reserveTokens`를 뺀 값.
pub fn token_budget(context_window: u64, reserve_tokens: u64) -> i64 {
    let window = if context_window == 0 { 128_000 } else { context_window };
    window as i64 - reserve_tokens as i64
}

/// 원본 `generateBranchSummary`의 요청 글: 직렬화한 대화 뒤에 사용자 지시(없으면 기본 요약 지시).
pub fn summary_prompt(messages: &[Message], custom_instructions: Option<&str>) -> String {
    let conversation = compaction::serialize_conversation(messages);
    let instructions = custom_instructions.filter(|c| !c.is_empty()).unwrap_or_else(|| BRANCH_SUMMARY_PROMPT.trim_end());
    format!("<conversation>\n{conversation}\n</conversation>\n\n{instructions}")
}

/// 원본 `generateBranchSummary`의 마무리: 머리말을 앞에 붙이고(사이에 줄바꿈 없음) 파일 목록을 넣는다. `(요약, 읽은 파일, 고친 파일)`.
pub fn finish_summary(text: &str, file_ops: &FileOps) -> (String, Vec<String>, Vec<String>) {
    let summary = format!("{}{text}", BRANCH_SUMMARY_PREAMBLE.trim_end());
    let (read_files, modified_files) = compaction::compute_file_lists(file_ops);
    let summary = compaction::upsert_file_operations(&summary, &read_files, &modified_files);
    (summary, read_files, modified_files)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, parent: Option<&str>, raw: Value) -> SessionEntry {
        let mut raw = raw;
        raw["id"] = json!(id);
        raw["parentId"] = parent.map_or(Value::Null, |p| json!(p));
        SessionEntry { id: id.into(), parent_id: parent.map(str::to_string), kind: raw["type"].as_str().unwrap_or("").to_string(), raw: std::sync::Arc::new(raw) }
    }

    fn user(id: &str, parent: Option<&str>, text: &str) -> SessionEntry {
        entry(id, parent, json!({"type": "message", "timestamp": "2026-01-01T00:00:00.000Z", "message": {"role": "user", "content": text, "timestamp": 1}}))
    }

    #[test]
    fn 예산을_넘기면_최근_메시지만_남기고_요약_엔트리는_90퍼센트_아래면_더_넣는다() {
        let long = "가".repeat(400);
        let entries = vec![
            entry("s", None, json!({"type": "compaction", "summary": "앞선 요약", "timestamp": "2026-01-01T00:00:00.000Z"})),
            user("a", Some("s"), &long),
            user("b", Some("a"), "짧은 글"),
        ];
        let all = prepare_branch_entries(&entries, 0);
        assert_eq!(all.messages.len(), 3, "예산 0은 무제한");
        let b_tokens = compaction::estimate_message_tokens(&agent_message(&entries[2]).unwrap());
        let cut = prepare_branch_entries(&entries, b_tokens as i64 + 1);
        assert_eq!(cut.messages.len(), 1, "긴 메시지에서 멈춘다(그 앞 압축 요약까지 가지 않는다)");
        assert_eq!(cut.total_tokens, b_tokens);
    }

    #[test]
    fn 도구_결과는_건너뛰고_앞선_가지_요약의_파일_목록을_이어받는다() {
        let entries = vec![
            entry("p", None, json!({"type": "branch_summary", "fromId": "x", "summary": "옛 요약", "details": {"readFiles": ["r.txt"], "modifiedFiles": ["m.txt"]}, "fromExtension": false, "timestamp": "2026-01-01T00:00:00.000Z"})),
            entry("e", Some("p"), json!({"type": "branch_summary", "fromId": "x", "summary": "확장 요약", "details": {"readFiles": ["ext.txt"]}, "fromExtension": true, "timestamp": "2026-01-01T00:00:00.000Z"})),
            entry("t", Some("e"), json!({"type": "message", "timestamp": "2026-01-01T00:00:00.000Z", "message": {"role": "toolResult", "toolCallId": "c", "toolName": "read", "content": [{"type": "text", "text": "결과"}], "isError": false, "timestamp": 1}})),
        ];
        let prep = prepare_branch_entries(&entries, 0);
        assert_eq!(prep.messages.len(), 2, "도구 결과는 빠진다");
        let (summary, read, modified) = finish_summary("본문", &prep.file_ops);
        assert_eq!(read, vec!["r.txt".to_string()]);
        assert_eq!(modified, vec!["m.txt".to_string()]);
        assert!(summary.starts_with("The user explored a different conversation branch before returning here.\nSummary of that exploration:본문"), "{summary}");
        assert!(summary.contains("m.txt"));
    }

    #[test]
    fn 사용자_지시가_비면_기본_요약_지시를_쓴다() {
        let p = summary_prompt(&[], Some(""));
        assert!(p.starts_with("<conversation>\n\n</conversation>\n\n"), "{p}");
        assert!(p.ends_with("function names, error messages."), "{p}");
        assert!(summary_prompt(&[], Some("짧게")).ends_with("\n\n짧게"));
    }

    #[test]
    fn 예산은_창이_없으면_128000에서_뺀다() {
        assert_eq!(token_budget(0, 16384), 128_000 - 16384);
        assert_eq!(token_budget(1000, 16384), 1000 - 16384);
    }
}

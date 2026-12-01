//! 세션 JSONL → 통계 행. 원본 `packages/stats/src/parser.ts`.
//!
//! 원본 `Bun.JSONL.parseChunk`의 관대한 읽기를 줄 단위로 옮겼다: 문법 오류 줄은 건너뛰고, 끝에 줄바꿈 없이 끊긴 마지막 줄은
//! (불완전하든 오류든) 읽은 위치에 넣지 않아 다음 동기화에서 다시 읽는다. 한 줄에 값 둘이 붙은 줄은 오류 줄로 건너뛴다(원본은 둘 다 읽는다 — 세션 기록기가 만들지 않는 모양).

use super::quick_lane::js_trim;
use super::stats_metrics;
use serde_json::{Number, Value};
use std::path::{Component, Path};

/// 원본 `AgentRole`.
pub type AgentRole = &'static str;

/// 원본 `ParsedMessageStats`(어시스턴트 요청 한 건). 숫자는 JSON 숫자 그대로 두어 SQL에 정수/실수 구분을 보존한다.
#[derive(Debug, Clone)]
pub struct MessageStats {
    pub session_file: String,
    pub entry_id: String,
    pub folder: String,
    pub agent: AgentRole,
    pub model: String,
    pub provider: String,
    pub api: String,
    pub timestamp: Number,
    pub duration: Option<Number>,
    pub ttft: Option<Number>,
    pub stop_reason: String,
    pub error_message: Option<String>,
    pub input: Number,
    pub output: Number,
    pub cache_read: Number,
    pub cache_write: Number,
    pub total_tokens: Number,
    pub premium_requests: Number,
    /// 기록된 비용 payload(검증 전).
    pub cost: Value,
    pub prefix_change: Option<&'static str>,
    pub prefix_role: Option<String>,
}

/// 원본 `UserMessageStats`.
#[derive(Debug, Clone)]
pub struct UserStats {
    pub session_file: String,
    pub entry_id: String,
    pub folder: String,
    pub timestamp: i64,
    pub metrics: stats_metrics::UserMessageMetrics,
}

/// 원본 `UserMessageLink`.
#[derive(Debug, Clone)]
pub struct UserLink {
    pub session_file: String,
    pub entry_id: String,
    pub model: String,
    pub provider: String,
}

#[derive(Debug, Default)]
pub struct ParseResult {
    pub stats: Vec<MessageStats>,
    pub user_stats: Vec<UserStats>,
    pub user_links: Vec<UserLink>,
    pub new_offset: usize,
}

fn nonempty_string(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str).filter(|s| !js_trim(s).is_empty())
}

fn nonneg_number(v: Option<&Value>) -> Option<&Number> {
    let Some(Value::Number(n)) = v else { return None };
    n.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|_| n)
}

const PROMPT_PREFIX_CHANGES: [&str; 7] = ["initial", "append", "model", "tools", "system", "messages", "options"];
const MESSAGE_ROLES: [&str; 4] = ["user", "developer", "assistant", "toolResult"];

/// 원본 `extractPromptPrefix`: 모르거나 깨진 payload는 무시한다.
fn extract_prompt_prefix(v: Option<&Value>) -> (Option<&'static str>, Option<String>) {
    let Some(Value::Object(o)) = v else { return (None, None) };
    let Some(change) = o.get("change").and_then(Value::as_str).and_then(|c| PROMPT_PREFIX_CHANGES.iter().find(|p| **p == c).copied()) else { return (None, None) };
    let role = if change == "messages" { o.get("divergedRole").and_then(Value::as_str).filter(|r| MESSAGE_ROLES.contains(r)).map(str::to_string) } else { None };
    (Some(change), role)
}

fn rel_components(sessions_dir: &Path, session_path: &str) -> Vec<String> {
    let rel = Path::new(session_path).strip_prefix(sessions_dir).map(Path::to_path_buf).unwrap_or_else(|_| Path::new(session_path).to_path_buf());
    rel.components().filter_map(|c| if let Component::Normal(s) = c { Some(s.to_string_lossy().into_owned()) } else { None }).collect()
}

/// 원본 `extractFolderFromPath`: `--work--pi--` → `/work/pi`.
fn folder_from_path(sessions_dir: &Path, session_path: &str) -> String {
    let first = rel_components(sessions_dir, session_path).into_iter().next().unwrap_or_default();
    let stripped = first.strip_prefix("--").map(|r| format!("/{r}")).unwrap_or(first);
    stripped.replace("--", "/")
}

/// 원본 `inferAgentRoleFromPath`: 프로젝트 폴더 바로 아래면 `default`, 더 깊으면 `unknown`.
fn infer_role_from_path(sessions_dir: &Path, session_path: &str) -> AgentRole {
    if rel_components(sessions_dir, session_path).len() <= 2 { "default" } else { "unknown" }
}

/// 원본 `agentRoleFromSessionEntry`.
fn role_from_entry(entry: &Value) -> Option<AgentRole> {
    let o = entry.as_object()?;
    if o.get("type").and_then(Value::as_str) != Some("configured_model_chain") {
        return None;
    }
    if o.get("role").and_then(Value::as_str) != Some("default") || o.get("origin").and_then(Value::as_str) != Some("subagent") {
        return None;
    }
    let Some(identity) = nonempty_string(o.get("identity")) else { return Some("unknown") };
    Some(match identity {
        "executor" => "executor",
        "planner" => "planner",
        "architect" => "architect",
        "critic" => "critic",
        _ => "other",
    })
}

/// 원본 `headerCwdFromEntry`.
fn header_cwd(entry: &Value) -> Option<String> {
    let o = entry.as_object()?;
    if o.get("type").and_then(Value::as_str) != Some("session") {
        return None;
    }
    nonempty_string(o.get("cwd")).map(str::to_string)
}

fn is_service_tier_change(entry: &Value) -> bool {
    entry.get("type").and_then(Value::as_str) == Some("service_tier_change")
}

/// 원본 `resolveServiceTier`+`isFastModeEffectiveForProvider`+`getPriorityPremiumRequests`.
fn priority_premium_requests(tier: Option<&str>, provider: &str) -> i64 {
    let resolved = match tier {
        None | Some("") => return 0,
        Some("openai-only") => if matches!(provider, "openai" | "openai-codex") { "priority" } else { return 0 },
        Some("claude-only") => if provider == "anthropic" { "priority" } else { return 0 },
        Some(other) => other,
    };
    if resolved == "priority" && matches!(provider, "openai" | "openai-codex" | "anthropic" | "deepinfra") { 1 } else { 0 }
}

/// 원본 `parseSessionEntriesLenient`: `(항목들, 읽은 바이트 수)`.
fn parse_entries_lenient(bytes: &[u8]) -> (Vec<Value>, usize) {
    let mut entries = Vec::new();
    let mut cursor = 0usize;
    let mut pos = 0usize;
    while pos < bytes.len() {
        let (line_end, terminated) = match bytes[pos..].iter().position(|b| *b == b'\n') {
            Some(i) => (pos + i, true),
            None => (bytes.len(), false),
        };
        let line = &bytes[pos..line_end];
        let blank = line.iter().all(|b| matches!(b, b' ' | b'\t' | b'\r'));
        if !blank {
            match serde_json::from_slice::<Value>(line) {
                Ok(v) => entries.push(v),
                Err(_) if !terminated => break,
                Err(_) => {}
            }
        }
        pos = if terminated { line_end + 1 } else { bytes.len() };
        cursor = pos;
    }
    (entries, cursor)
}

/// 원본 `scanSessionMetadata`: 이미 읽은 앞부분에서 현재 서비스 티어·역할·헤더 cwd만 모은다.
fn scan_metadata(bytes: &[u8], initial_role: AgentRole) -> (Option<String>, AgentRole, Option<String>) {
    let (entries, _) = parse_entries_lenient(bytes);
    let (mut tier, mut role, mut cwd) = (None, initial_role, None);
    for e in &entries {
        if is_service_tier_change(e) {
            tier = e.get("serviceTier").and_then(Value::as_str).map(str::to_string);
        }
        if let Some(r) = role_from_entry(e) {
            role = r;
        }
        if cwd.is_none() {
            cwd = header_cwd(e);
        }
    }
    (tier, role, cwd)
}

fn extract_user_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| if b.get("type").and_then(Value::as_str) == Some("text") { b.get("text").and_then(Value::as_str) } else { None })
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

/// JS `Date.parse`가 받는 ISO 8601 시각(`2024-01-01T00:00:00.000Z` 꼴과 오프셋·날짜만 형태). 못 읽으면 `None`.
fn parse_iso_ms(text: &str) -> Option<i64> {
    let t = text.trim();
    if let Ok(d) = chrono::DateTime::parse_from_rfc3339(t) {
        return Some(d.timestamp_millis());
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(t, "%Y-%m-%d") {
        return d.and_hms_opt(0, 0, 0).map(|n| n.and_utc().timestamp_millis());
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(d) = chrono::NaiveDateTime::parse_from_str(t, fmt) {
            // 오프셋 없는 날짜·시각은 JS가 지역 시각으로 읽는다(Date.parse): 이 구현은 UTC로 읽는다(세션 기록기는 항상 `Z`를 쓴다).
            return Some(d.and_utc().timestamp_millis());
        }
    }
    None
}

fn extract_user_stats(session_file: &str, folder: &str, entry: &Value) -> Option<UserStats> {
    let msg = entry.get("message")?;
    if msg.get("role").and_then(Value::as_str) != Some("user") || msg.get("synthetic").is_some_and(|s| !matches!(s, Value::Null | Value::Bool(false)) && !matches!(s, Value::Number(n) if n.as_f64() == Some(0.0)) && !matches!(s, Value::String(t) if t.is_empty())) {
        return None;
    }
    let text = extract_user_text(msg.get("content"));
    if js_trim(&text).is_empty() {
        return None;
    }
    let metrics = stats_metrics::compute(&text);
    let ts = entry.get("timestamp").and_then(Value::as_str).and_then(parse_iso_ms).unwrap_or(0);
    Some(UserStats { session_file: session_file.to_string(), entry_id: entry.get("id")?.as_str()?.to_string(), folder: folder.to_string(), timestamp: ts, metrics })
}

fn extract_stats(session_file: &str, folder: &str, entry: &Value, tier: Option<&str>, role: AgentRole) -> Option<MessageStats> {
    let msg = entry.get("message")?;
    if msg.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let (model, provider, api) = (nonempty_string(msg.get("model"))?, nonempty_string(msg.get("provider"))?, nonempty_string(msg.get("api"))?);
    let timestamp = nonneg_number(msg.get("timestamp"))?;
    let usage = msg.get("usage").and_then(Value::as_object)?;
    let (input, output) = (nonneg_number(usage.get("input"))?, nonneg_number(usage.get("output"))?);
    let (cache_read, cache_write, total_tokens) = (nonneg_number(usage.get("cacheRead"))?, nonneg_number(usage.get("cacheWrite"))?, nonneg_number(usage.get("totalTokens"))?);
    // 기록된 값이 있으면 신뢰하고, 없거나 0이면 서비스 티어에서 우선(priority) 요청 수를 유도한다.
    let recorded = nonneg_number(usage.get("premiumRequests")).and_then(Number::as_f64).unwrap_or(0.0);
    let premium_requests = if recorded > 0.0 { nonneg_number(usage.get("premiumRequests")).cloned().unwrap_or_else(|| Number::from(0)) } else { Number::from(priority_premium_requests(tier, provider)) };
    let (prefix_change, prefix_role) = extract_prompt_prefix(msg.get("promptPrefix"));
    Some(MessageStats {
        session_file: session_file.to_string(),
        entry_id: entry.get("id")?.as_str()?.to_string(),
        folder: folder.to_string(),
        agent: role,
        model: model.to_string(),
        provider: provider.to_string(),
        api: api.to_string(),
        timestamp: timestamp.clone(),
        duration: nonneg_number(msg.get("duration")).cloned(),
        ttft: nonneg_number(msg.get("ttft")).cloned(),
        stop_reason: nonempty_string(msg.get("stopReason")).unwrap_or("unknown").to_string(),
        error_message: msg.get("errorMessage").and_then(Value::as_str).map(str::to_string),
        input: input.clone(),
        output: output.clone(),
        cache_read: cache_read.clone(),
        cache_write: cache_write.clone(),
        total_tokens: total_tokens.clone(),
        premium_requests,
        cost: usage.get("cost").cloned().unwrap_or(Value::Null),
        prefix_change,
        prefix_role,
    })
}

/// 원본 `isAssistantMessage`/`isUserMessage`: `id`가 비지 않은 문자열인 `message` 항목.
fn message_role(entry: &Value) -> Option<&str> {
    let o = entry.as_object()?;
    if o.get("type").and_then(Value::as_str) != Some("message") {
        return None;
    }
    if o.get("id").and_then(Value::as_str).is_none_or(str::is_empty) {
        return None;
    }
    o.get("message")?.as_object()?.get("role").and_then(Value::as_str)
}

/// 원본 `parseSessionFile(path, fromOffset)`.
pub fn parse_session_file(sessions_dir: &Path, session_path: &str, from_offset: usize) -> std::io::Result<ParseResult> {
    let bytes = match std::fs::read(session_path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ParseResult { new_offset: from_offset, ..Default::default() }),
        Err(e) => return Err(e),
    };
    let path_folder = folder_from_path(sessions_dir, session_path);
    let start = from_offset.min(bytes.len());
    let initial_role = infer_role_from_path(sessions_dir, session_path);
    let (entries, read) = parse_entries_lenient(&bytes[start..]);
    let (mut tier, mut role, mut cwd) = (None::<String>, initial_role, None::<String>);
    if start > 0 {
        (tier, role, cwd) = scan_metadata(&bytes[..start], initial_role);
    }
    let mut out = ParseResult::default();
    for entry in &entries {
        if let Some(c) = header_cwd(entry) {
            cwd = Some(c);
            continue;
        }
        let folder = cwd.clone().unwrap_or_else(|| path_folder.clone());
        if is_service_tier_change(entry) {
            tier = entry.get("serviceTier").and_then(Value::as_str).map(str::to_string);
            continue;
        }
        if let Some(r) = role_from_entry(entry) {
            role = r;
            continue;
        }
        match message_role(entry) {
            Some("user") => {
                if let Some(u) = extract_user_stats(session_path, &folder, entry) {
                    out.user_stats.push(u);
                }
            }
            Some("assistant") => {
                if let Some(s) = extract_stats(session_path, &folder, entry, tier.as_deref(), role) {
                    out.stats.push(s);
                }
                let msg = entry.get("message");
                if let (Some(parent), Some(model), Some(provider)) =
                    (nonempty_string(entry.get("parentId")), nonempty_string(msg.and_then(|m| m.get("model"))), nonempty_string(msg.and_then(|m| m.get("provider"))))
                {
                    out.user_links.push(UserLink { session_file: session_path.to_string(), entry_id: parent.to_string(), model: model.to_string(), provider: provider.to_string() });
                }
            }
            _ => {}
        }
    }
    out.new_offset = start + read;
    Ok(out)
}

/// 원본 `listAllSessionFiles`: 세션 루트 바로 아래 폴더들 안의 `*.jsonl` 파일(재귀, 심볼릭 링크 제외).
pub fn list_all_session_files(sessions_dir: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let Ok(top) = std::fs::read_dir(sessions_dir) else { return files };
    for folder in top.flatten() {
        if folder.file_type().is_ok_and(|t| t.is_dir()) {
            collect_jsonl(&folder.path(), &mut files);
        }
    }
    files
}

fn collect_jsonl(dir: &Path, files: &mut Vec<String>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let Ok(t) = e.file_type() else { continue };
        if t.is_dir() {
            collect_jsonl(&e.path(), files);
        } else if t.is_file() && e.file_name().to_string_lossy().ends_with(".jsonl") {
            files.push(e.path().to_string_lossy().into_owned());
        }
    }
}

/// 원본 `getSessionEntry`: 항목 id로 세션 파일에서 항목을 찾는다.
#[allow(dead_code)] // 원본 aggregator의 메시지 상세 조회(getMessageDetails) 경로 미연결(보고 참조)
pub fn get_session_entry(session_path: &str, entry_id: &str) -> Option<Value> {
    let bytes = std::fs::read(session_path).ok()?;
    let (entries, _) = parse_entries_lenient(&bytes);
    entries.into_iter().find(|e| e.as_object().is_some_and(|o| o.get("id").and_then(Value::as_str) == Some(entry_id)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 우선_요청은_지원_공급자에서만_센다() {
        assert_eq!(priority_premium_requests(Some("priority"), "openai"), 1);
        assert_eq!(priority_premium_requests(Some("priority"), "xai"), 0);
        assert_eq!(priority_premium_requests(Some("openai-only"), "anthropic"), 0);
        assert_eq!(priority_premium_requests(Some("claude-only"), "anthropic"), 1);
        assert_eq!(priority_premium_requests(None, "openai"), 0);
    }

    #[test]
    fn 줄_단위_관대한_읽기는_끊긴_마지막_줄을_남긴다() {
        let (entries, read) = parse_entries_lenient(b"{\"a\":1}\nbad\n{\"b\":2}\n{\"c\"");
        assert_eq!(entries.len(), 2);
        assert_eq!(read, "{\"a\":1}\nbad\n{\"b\":2}\n".len());
    }

    #[test]
    fn 폴더_복원과_역할_추정() {
        let dir = Path::new("/s");
        assert_eq!(folder_from_path(dir, "/s/--work--pi--/a.jsonl"), "/work/pi/");
        assert_eq!(infer_role_from_path(dir, "/s/p/a.jsonl"), "default");
        assert_eq!(infer_role_from_path(dir, "/s/p/a/b.jsonl"), "unknown");
    }
}

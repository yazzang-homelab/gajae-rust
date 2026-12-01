//! 오래된 도구 출력 가지치기 계산(원본 `packages/agent/src/compaction/pruning.ts`,
//! `packages/coding-agent/src/session/{file-mention-pruning,volatile-context-pruning}.ts`).
//!
//! 후보 고르기는 낡음(staleness)을 본다: 같은 대상을 뒤에서 다시 조회한(같은 파일을 다시 읽거나 같은 검색을 다시 돌린)
//! 결과나, 뒤의 성공한 편집·쓰기로 덮힌 파일의 결과를 먼저 가지친다. 보호 창과 최소 절약 이력은 원본과 같다.
//!
//! 여기 있는 것은 순수 계산이다: 계획·대체 문구·인수 가지치기·파일 언급·휘발성 컨텍스트·유지보수 알림.
//! 산출물 게시, 세션 파일 기록, 이벤트는 부르는 쪽(`gjc-cli`)이 한다.
//!
//! # 원본과 다른 점
//! - 도구 인자의 JSON 글은 `serde_json`이 만든다. 소수부가 없는 실수(`1.0`)는 JS(`1`)와 다르게 적힌다.
//!   같은 실행 안에서만 대소를 비교하므로 드리프트는 없다.
//! - `\b`는 JS처럼 ASCII 어휘 경계로 본다(`(?-u)`).

use std::collections::{HashMap, HashSet};

use regex::Regex;
use serde_json::{Value, json};

use crate::compaction::{estimate_entry_tokens, estimate_text_tokens};
use crate::session::SessionEntry;

/// 원본 `DEFAULT_PRUNE_CONFIG`.
pub fn default_prune_config() -> PruneConfig {
    PruneConfig {
        protect_tokens: 40_000,
        minimum_savings: 20_000,
        protected_tools: vec!["skill".to_string(), "read".to_string()],
        protect_recent_turns: Some(2),
        stale_overridable_tools: vec!["read".to_string()],
    }
}

/// 원본 `PruneConfig`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PruneConfig {
    /// 가장 최근 도구 출력 이 어림 토큰만큼은 그대로 둔다.
    pub protect_tokens: u64,
    /// 절약 총량이 이 임계에 못 미치면 가지치지 않는다.
    pub minimum_savings: u64,
    /// 절대 가지치지 않는 도구 이름.
    pub protected_tools: Vec<String>,
    /// 결과가 뒤의 것으로 대체되면(낡음) 보호가 풀리는 `protected_tools`의 도구. 대상마다 가장 최근 결과는 절대 낡지 않는다.
    pub stale_overridable_tools: Vec<String>,
    /// 최신 사용자 턴 몇 개의 도구 출력을 그대로 둘지(기본 2). `Some(0)`이면 울타리를 두지 않는다.
    pub protect_recent_turns: Option<u32>,
}

/// 원본 `ToolOutputPruneDigest`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PruneDigest {
    pub entry_id: String,
    pub sha256: String,
    pub bytes: u64,
}

/// 원본 `ToolOutputPruneReplacement`.
#[derive(Debug, Clone)]
pub struct PruneReplacement {
    pub entry_id: String,
    pub replacement_text: String,
    /// 글뿐인 결과만 산출물로 덜어 낼 수 있다.
    pub complete: bool,
    pub tokens: u64,
}

/// 원본 `ToolOutputPrunePlan`. 원문은 담지 않는다(다이제스트와 대체 제안만).
#[derive(Debug, Clone, Default)]
pub struct PrunePlan {
    pub pruned_count: usize,
    pub tokens_saved: u64,
    pub digests: Vec<PruneDigest>,
    pub replacements: Vec<PruneReplacement>,
}

/// 원본 `ToolOutputPruneEvictionHandle`.
#[derive(Debug, Clone, PartialEq)]
pub struct EvictionHandle {
    pub artifact_id: String,
    pub uri: String,
    pub bytes: u64,
    pub sha256: String,
}

impl EvictionHandle {
    /// 세션 엔트리 `details.meta.eviction`에 적는 모양(원본 `ToolOutputPruneEvictionHandle` JSON).
    pub fn to_json(&self) -> Value {
        json!({
            "v": 1,
            "artifactId": self.artifact_id,
            "uri": self.uri,
            "encoding": "utf-8",
            "bytes": self.bytes,
            "sha256": self.sha256,
            "complete": true,
        })
    }
}

/// 원본 `ToolOutputPruneCommitReplacement`.
#[derive(Debug, Clone)]
pub struct CommitReplacement {
    pub replacement_text: Option<String>,
    pub eviction: Option<EvictionHandle>,
}

/// 원본 `ToolOutputCommitOutcome`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitOutcome {
    Committed { entry_id: String },
    Mismatch { entry_id: String, diagnostic: String },
    Unavailable { entry_id: String, diagnostic: String },
}

impl CommitOutcome {
    pub fn entry_id(&self) -> &str {
        match self {
            Self::Committed { entry_id } | Self::Mismatch { entry_id, .. } | Self::Unavailable { entry_id, .. } => entry_id,
        }
    }
    pub fn is_committed(&self) -> bool {
        matches!(self, Self::Committed { .. })
    }
}

/// 원본 `PruneToolOutputsOptions`.
#[derive(Debug, Clone, Copy, Default)]
pub struct PruneOptions {
    /// 임계를 이미 넘은 부르는 곳에서만 보통의 최솟값을 내린다.
    pub relaxed_minimum: Option<u64>,
    /// 계획에 넣는 산출물 참조의 보수적 최대 ASCII 길이.
    pub artifact_ref_max_chars: Option<usize>,
}

const ERROR_DIGEST_MAX_CHARS: usize = 240;
const TAIL_DIGEST_MAX_CHARS: usize = 160;
const PATH_DIGEST_MAX_CHARS: usize = 120;
/// 조합한 다이제스트의 절대 상한(~64토큰). 오류 우선 순서라 자르면 꼬리·개수부터 빠진다.
const DIGEST_TOTAL_MAX_CHARS: usize = 256;
const MAX_ARTIFACT_REF_CHARS: usize = 16_384;

fn generic_pruned_notice(tokens: u64) -> String {
    format!("[Output truncated - {tokens} tokens]")
}

fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

fn utf16_prefix(s: &str, n: usize) -> &str {
    let mut used = 0usize;
    for (i, c) in s.char_indices() {
        if used + c.len_utf16() > n {
            return &s[..i];
        }
        used += c.len_utf16();
    }
    s
}

/// 원본 `truncateField`(UTF-16 단위).
fn truncate_field(value: &str, max_length: usize) -> String {
    if utf16_len(value) <= max_length {
        return value.to_string();
    }
    if max_length <= 1 {
        return "…".to_string();
    }
    format!("{}…", utf16_prefix(value, max_length - 1))
}

// ───────────────────────── 메시지 접근 ─────────────────────────

/// 메시지 엔트리의 `message` 객체.
fn message(entry: &SessionEntry) -> Option<&Value> {
    if entry.kind != "message" {
        return None;
    }
    entry.raw.get("message")
}

fn role_of(message: &Value) -> &str {
    message.get("role").and_then(Value::as_str).unwrap_or("")
}

/// 원본 `getToolResultMessage`: `toolResult` 역할의 메시지 엔트리.
fn tool_result_message(entry: &SessionEntry) -> Option<&Value> {
    let m = message(entry)?;
    (role_of(m) == "toolResult").then_some(m)
}

fn is_error(message: &Value) -> bool {
    message.get("isError").and_then(Value::as_bool) == Some(true)
}

/// 원본 `extractToolOutputText`: 글 블록만 모아 이은 글과 `complete`(글뿐인가).
pub fn extract_tool_output_text(message: &Value) -> (String, bool) {
    match message.get("content") {
        Some(Value::String(s)) => (s.clone(), true),
        Some(Value::Array(blocks)) => {
            let mut texts = Vec::new();
            let mut complete = true;
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("text") {
                    texts.push(block.get("text").and_then(Value::as_str).unwrap_or("").to_string());
                } else {
                    complete = false;
                }
            }
            (texts.join("\n"), complete)
        }
        _ => (String::new(), true),
    }
}

fn first_error_line(text: &str) -> Option<String> {
    text.split('\n').map(str::trim).find(|line| {
        let l = line.to_lowercase();
        l.contains("error") || l.contains("failed") || l.contains("exception") || l.contains("panic")
    }).map(str::to_string)
}

fn first_non_empty_line(text: &str) -> Option<String> {
    text.split('\n').map(str::trim).find(|line| !line.is_empty()).map(str::to_string)
}

fn last_non_empty_line(text: &str) -> Option<String> {
    text.trim().lines().map(str::trim).rfind(|l| !l.is_empty()).map(str::to_string)
}

// ───────────────────────── 도구 호출 접근 ─────────────────────────

/// `arguments`가 오브젝트 모양이면 그 값. 영속된 `arguments: null`이나 배열도 다룬다(원본 `toolArguments`: typeof object).
fn tool_arguments(call: &Value) -> Option<&Value> {
    call.get("arguments").filter(|v| v.is_object() || v.is_array())
}

/// 호출 인자의 파일 경로(원본 `toolCallPath`).
fn tool_call_path(call: &Value) -> Option<&str> {
    let args = tool_arguments(call)?;
    for key in ["path", "file_path", "filePath"] {
        if let Some(p) = args.get(key).and_then(Value::as_str).filter(|p| !p.is_empty()) {
            return Some(p);
        }
    }
    None
}

fn call_name(call: &Value) -> &str {
    call.get("name").and_then(Value::as_str).unwrap_or("")
}

fn is_edit_tool_call(call: &Value) -> bool {
    EDIT_TOOL_NAMES.contains(&call_name(call)) || call.get("customWireName").and_then(Value::as_str) == Some("apply_patch")
}

const EDIT_TOOL_NAMES: [&str; 4] = ["edit", "write", "apply_patch", "ast_edit"];

/// `*** Add|Update|Delete File: <path>` 헤더가 헝크를 열고, `*** Move to: <path>`는 그 헝크에 붙는다(원본 `editToolPathGroups`).
fn edit_tool_path_groups(call: &Value) -> Vec<Vec<String>> {
    if let Some(path) = tool_call_path(call) {
        return vec![vec![path.to_string()]];
    }
    let Some(input) = tool_arguments(call).and_then(|a| a.get("input")).and_then(Value::as_str) else {
        return Vec::new();
    };
    let re = Regex::new(r"(?m)^\*\*\* (?:((?:Add|Update|Delete) File)|(Move to)): (.+)$").unwrap();
    let mut groups: Vec<Vec<String>> = Vec::new();
    for caps in re.captures_iter(input) {
        let header_path = caps.get(3).map(|m| m.as_str().trim()).filter(|p| !p.is_empty());
        let Some(header_path) = header_path else { continue };
        if caps.get(2).is_some() && !groups.is_empty() {
            groups.last_mut().unwrap().push(header_path.to_string());
        } else {
            groups.push(vec![header_path.to_string()]);
        }
    }
    groups
}

fn path_group_key(group: &[String]) -> String {
    let mut sorted: Vec<&String> = group.iter().collect();
    sorted.sort();
    Value::Array(sorted.iter().map(|s| json!(s)).collect()).to_string()
}

fn path_hints_for_groups(groups: &[Vec<String>]) -> Vec<String> {
    let mut hints: Vec<String> = groups.iter().flatten().cloned().collect();
    hints.sort();
    hints.dedup();
    hints
}

/// 가지친 인수를 대신 넣는 표지(원본 `PrunedToolArgumentsSentinel`).
fn is_pruned_arguments_sentinel(value: &Value) -> bool {
    value.get("pruned").and_then(Value::as_bool) == Some(true) && value.get("reason").and_then(Value::as_str) == Some("stale_tool_arguments")
}

// ───────────────────────── 읽기 대상 문법 ─────────────────────────

/// 원본의 읽기 선택자 문법(그대로).
fn read_selector_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^(?:L?\d+(?:[-+]L?\d+|-)?(?:,L?\d+(?:[-+]L?\d+|-)?)*|raw|conflicts)$").unwrap())
}
fn read_range_selector_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^L?\d+(?:[-+]L?\d+|-)?(?:,L?\d+(?:[-+]L?\d+|-)?)*$").unwrap())
}
fn read_raw_selector_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^raw$").unwrap())
}

struct ReadTarget {
    base_path: String,
    selector: Option<String>,
}

/// 원본 `splitReadTarget`: `path:selector`에서 유효한 선택자 하나를 뗀다(`raw:범위` 복합 선택자도 본다).
fn split_read_target(path: &str) -> ReadTarget {
    let outer_colon = path.rfind(':');
    let Some(outer_colon) = outer_colon.filter(|c| *c > 0) else {
        return ReadTarget { base_path: path.to_string(), selector: None };
    };
    let outer = &path[outer_colon + 1..];
    if !read_selector_re().is_match(outer) {
        return ReadTarget { base_path: path.to_string(), selector: None };
    }
    let mut base_path = path[..outer_colon].to_string();
    let mut selector = outer.to_string();
    if let Some(inner_colon) = base_path.rfind(':').filter(|c| *c > 0) {
        let inner = &base_path[inner_colon + 1..];
        let compound = (read_raw_selector_re().is_match(inner) && read_range_selector_re().is_match(outer))
            || (read_range_selector_re().is_match(inner) && read_raw_selector_re().is_match(outer));
        if compound {
            selector = format!("{inner}:{outer}");
            base_path = base_path[..inner_colon].to_string();
        }
    }
    ReadTarget { base_path, selector: Some(selector) }
}

/// 읽기 대상의 기본 경로(원본 `readBasePath`).
fn read_base_path(path: &str) -> String {
    split_read_target(path).base_path
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReadLineRange {
    start: u64,
    end: u64,
}

/// 원본 `readLineRanges`: 명시적이고 분명히 경계가 있는 뒤쪽 범위 하나만 읽는다.
fn read_line_ranges(path: &str) -> Vec<ReadLineRange> {
    let Some(selector) = split_read_target(path).selector else {
        return Vec::new();
    };
    // `(?:^|:)raw(?:$|:)` 또는 `^conflicts$`이면 범위로 읽지 않는다.
    let lower = selector.to_lowercase();
    if lower == "raw" || lower == "conflicts" || lower.starts_with("raw:") || lower.ends_with(":raw") || lower.contains(":raw:") {
        return Vec::new();
    }
    let range_re = Regex::new(r"(?i)^L?(\d+)([-+])L?(\d+)$").unwrap();
    selector
        .split(',')
        .filter_map(|part| {
            let caps = range_re.captures(part)?;
            let start: u64 = caps[1].parse().ok()?;
            let n: u64 = caps[3].parse().ok()?;
            let end = if &caps[2] == "+" { start.checked_add(n)?.checked_sub(1)? } else { n };
            (start > 0 && end >= start).then_some(ReadLineRange { start, end })
        })
        .collect()
}

fn strictly_contains(container: ReadLineRange, contained: ReadLineRange) -> bool {
    container.start <= contained.start && container.end >= contained.end && (container.start < contained.start || container.end > contained.end)
}



// ───────────────────────── 낡음 지표 ─────────────────────────

/// 원본 `IDEMPOTENT_BASH_COMMAND`의 정규화: 공백을 하나로 모으고 셸 연결자가 없는 명령만.
fn normalized_idempotent_bash_command(call: &Value) -> Option<String> {
    if call_name(call) != "bash" {
        return None;
    }
    let args = tool_arguments(call)?;
    let command = args.get("command").and_then(Value::as_str)?;
    let normalized = command.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.contains(';') || normalized.contains('&') || normalized.contains('|') {
        return None;
    }
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let idempotent = RE.get_or_init(|| {
        Regex::new(r"^(?-u:(?:bun|npm|pnpm|yarn)\s+(?:run\s+)?(?:test|build)\b|git\s+status\b|cargo\s+build\b|(?:make|just)\s+build\b)").unwrap()
    });
    if !idempotent.is_match(&normalized) {
        return None;
    }
    let cwd = args.get("cwd").filter(|v| v.is_string()).cloned().unwrap_or(Value::Null);

    Some(json!([normalized, cwd]).to_string())
}

/// 원본 `toolTargetKey`: "같은 조회"의 안정적 동일성. 정식 JSON 튜플이라 구분자 충돌이 없다.
fn tool_target_key(call: &Value) -> Option<String> {
    if let Some(path) = tool_call_path(call) {
        return Some(json!([call_name(call), "path", path]).to_string());
    }
    if let Some(command) = normalized_idempotent_bash_command(call) {
        return Some(json!([call_name(call), "command", command]).to_string());
    }
    let args = tool_arguments(call)?;
    let pattern = args.get("pattern").and_then(Value::as_str).filter(|p| !p.is_empty())?;
    let paths: Vec<Value> = args.get("paths").and_then(Value::as_array).map(|a| a.iter().filter(|p| p.is_string()).cloned().collect()).unwrap_or_default();
    let skip = args.get("skip").filter(|v| v.is_number()).cloned().unwrap_or(json!(0));

    let case_insensitive = args.get("i").and_then(Value::as_bool) == Some(true);
    let gitignore = args.get("gitignore").and_then(Value::as_bool) != Some(false);
    Some(json!([call_name(call), "pattern", pattern, paths, skip, case_insensitive, gitignore]).to_string())
}

/// 결과 `details`가 보고하는 실제 변경 파일(원본 `resultDetailFiles`). `applied: true`일 때만.
fn result_detail_files(message: &Value) -> Vec<&str> {
    let details = message.get("details");
    for candidate in [details, details.and_then(|d| d.get("sourceResultDetails"))].into_iter().flatten() {
        if candidate.get("applied").and_then(Value::as_bool) == Some(true)
            && let Some(files) = candidate.get("files").and_then(Value::as_array) {
                return files.iter().filter_map(Value::as_str).filter(|f| !f.is_empty()).collect();
            }
    }
    Vec::new()
}

/// 파일별 편집 결과가 증명하는 성공한 변경 경로(원본 `successfulEditPaths`). 표가 없으면 `None`.
fn successful_edit_paths(message: &Value) -> Option<HashSet<&str>> {
    let per_file = message.get("details").and_then(|d| d.get("perFileResults")).and_then(Value::as_array)?;
    let mut succeeded = HashSet::new();
    for item in per_file {
        let Some(path) = item.get("path").and_then(Value::as_str) else { continue };
        match item.get("isError") {
            // 명시적 성공이거나, 오류 표지 없이 보통의 성공 모양(diff 글)이면 건드린 것으로 본다.
            Some(Value::Bool(false)) => {
                succeeded.insert(path);
            }
            None if item.get("diff").and_then(Value::as_str).is_some() => {
                succeeded.insert(path);
            }
            _ => {}
        }

    }
    Some(succeeded)
}

/// `read` 결과가 실제로 온 구체 경로(원본 `readResolvedPath`).
fn read_resolved_path(message: &Value) -> Option<&str> {
    message.get("details").and_then(|d| d.get("resolvedPath")).and_then(Value::as_str).filter(|p| !p.is_empty())
}

/// 어시스턴트 메시지의 `toolCall` 블록(원본 `callsById` 수집과 같다).
fn collect_calls_by_id(entries: &[SessionEntry]) -> HashMap<String, (usize, usize)> {
    let mut calls = HashMap::new();
    for (ei, entry) in entries.iter().enumerate() {
        let Some(m) = message(entry) else { continue };
        if role_of(m) != "assistant" {
            continue;
        }
        for (bi, block) in m.get("content").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default().iter().enumerate() {
            if block.get("type").and_then(Value::as_str) == Some("toolCall")
                && let Some(id) = block.get("id").and_then(Value::as_str) {
                    calls.insert(id.to_string(), (ei, bi));
                }
        }
    }
    calls
}

fn call_block(entries: &[SessionEntry], at: (usize, usize)) -> Option<&Value> {
    let (ei, bi) = at;
    message(&entries[ei])?.get("content")?.as_array()?.get(bi)
}

/// 읽기 도구 호출 하나: (항목 첨자, (호출 첨자, 결과 첨자)).
type ReadAt = (usize, (usize, usize));
/// 원본 `buildStalenessIndex`: 뒤의 같은-대상 결과나 뒤의 편집으로 낡아진 결과의 엔트리 첨자.
fn build_staleness_index(entries: &[SessionEntry]) -> HashSet<usize> {
    let calls_by_id = collect_calls_by_id(entries);

    struct Meta {
        key: Option<String>,
        at: (usize, usize),
    }
    let mut last_result_index_by_key: HashMap<String, usize> = HashMap::new();
    let mut result_meta: Vec<(usize, Meta)> = Vec::new();

    let mut last_edit_index_by_path: HashMap<String, usize> = HashMap::new();

    for (i, entry) in entries.iter().enumerate() {
        let Some(msg) = tool_result_message(entry) else { continue };
        let Some(&call_at) = msg.get("toolCallId").and_then(Value::as_str).and_then(|id| calls_by_id.get(id)) else { continue };
        let Some(call) = call_block(entries, call_at) else { continue };

        // ast_edit/resolve는 결과 details에 실제로 건드린 파일을 싣는다(오류를 내기 전에 모은다).
        if call_name(call) == "resolve" || call_name(call) == "ast_edit" {
            for edit_path in result_detail_files(msg) {
                last_edit_index_by_path.insert(edit_path.to_string(), i);
            }
        }
        if is_error(msg) {
            continue;
        }
        let key = tool_target_key(call);
        result_meta.push((i, Meta { key: key.clone(), at: call_at }));

        if let Some(k) = key {
            last_result_index_by_key.insert(k, i);
        }
        if EDIT_TOOL_NAMES.contains(&call_name(call)) {
            let successful = successful_edit_paths(msg);
            for group in edit_tool_path_groups(call) {
                if let Some(paths) = &successful
                    && !group.iter().any(|p| paths.contains(p.as_str())) {
                        continue;
                    }
                for edit_path in group {
                    last_edit_index_by_path.insert(edit_path, i);
                }
            }
        }
    }

    let mut stale = HashSet::new();
    for &(index, ref meta) in &result_meta {

        if let Some(key) = &meta.key
            && last_result_index_by_key.get(key).is_some_and(|last| *last > index) {
                stale.insert(index);
                continue;
            }
        let Some(call) = call_block(entries, meta.at) else { continue };
        if call_name(call) != "read" {
            continue;
        }
        // 호출 인자(선택자를 뗀 것)와 결과의 resolvedPath 둘 다 본다.
        let mut lookup_paths = HashSet::new();
        if let Some(arg_path) = tool_call_path(call) {
            lookup_paths.insert(read_base_path(arg_path));
        }
        let Some(msg) = tool_result_message(&entries[index]) else { continue };
        if let Some(resolved) = read_resolved_path(msg) {
            lookup_paths.insert(resolved.to_string());
        }
        for lookup in lookup_paths {
            if last_edit_index_by_path.get(&lookup).is_some_and(|edit| *edit > index) {
                stale.insert(index);
                break;
            }
        }
    }

    // 같은 기본 경로의 읽기끼리 범위 대체(엄격한 포함이거나 정확한 반복).
    let mut reads_by_base_path: HashMap<String, Vec<ReadAt>> = HashMap::new();
    let mut line_ranges_by_call: HashMap<usize, Vec<ReadLineRange>> = HashMap::new();
    for &(index, ref meta) in &result_meta {
        let Some(call) = call_block(entries, meta.at) else { continue };
        if call_name(call) != "read" {
            continue;
        }
        let Some(path) = tool_call_path(call) else { continue };
        // 호출 식별은 (엔트리 첨자, 블록 첨자) 짝이 아니라, 원본처럼 "같은 호출 블록"을 임의 키로 묶는다.
        // 여기서는 resultMeta가 이미 (index -> call_at)을 쥐므로 범위표의 키를 call_at로 둔다.
        line_ranges_by_call.insert(index, read_line_ranges(path));
        let base = read_base_path(path);
        reads_by_base_path.entry(base).or_default().push((index, meta.at));
    }
    for reads in reads_by_base_path.values() {
        if reads.len() < 2 {
            continue;
        }
        for earlier in 0..reads.len() - 1 {
            let (index, _) = reads[earlier];
            for (later_index, _) in &reads[earlier + 1..] {
                let later_ranges = line_ranges_by_call.get(later_index);
                let earlier_ranges = line_ranges_by_call.get(&index);
                if matches!((later_ranges, earlier_ranges), (Some(l), Some(e)) if l.len() == 1 && e.len() == 1 && strictly_contains(l[0], e[0])) {
                    stale.insert(index);
                    break;
                }
            }
        }
    }

    stale
}

/// 원본 `recentTurnFenceStart`: 최신 `protect_recent_turns`개의 사용자 턴 울타리 시작 첨자.
fn recent_turn_fence_start(entries: &[SessionEntry], protect_recent_turns: u32) -> Option<usize> {
    if protect_recent_turns == 0 {
        return None;
    }
    let mut starts = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        let Some(m) = message(entry) else { continue };
        if matches!(role_of(m), "user" | "bashExecution") {
            starts.push(i);
        }
    }
    if starts.is_empty() {
        return None;
    }
    Some(starts[starts.len().saturating_sub(protect_recent_turns as usize)])

}

// ───────────────────────── 다이제스트와 통지 ─────────────────────────

/// 결과 경로 힌트(원본 `resultPathHint`): 호출 인자의 경로, 없으면 읽기 결과의 resolvedPath.
fn result_path_hint<'a>(message: &'a Value, call: Option<&'a Value>) -> Option<&'a str> {
    call.and_then(tool_call_path).or_else(|| read_resolved_path(message))
}

/// 원본 `resultDigest`: 보존 가치가 높은 단서(오류 우선)를 "; "로 잇는다.
fn result_digest(message: &Value, call: Option<&Value>) -> Option<String> {
    let tool_name = message.get("toolName").and_then(Value::as_str).unwrap_or("").to_lowercase();
    let text = gjc_core::sanitize_text(&extract_tool_output_text(message).0);
    let error = first_error_line(&text);
    let path = result_path_hint(message, call);
    let path_part = path.map(|p| format!("path={}", truncate_field(p, PATH_DIGEST_MAX_CHARS)));

    if tool_name == "bash" {
        let details_exit = message.get("details").and_then(|d| d.get("exitCode")).and_then(Value::as_f64);
        let exit_code = details_exit.unwrap_or_else(|| if is_error(message) { 1.0 } else { 0.0 });
        let tail = text.trim().lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("");
        let mut parts = vec![format!("exit={}", fmt_number(exit_code))];
        if let Some(e) = error {
            parts.push(format!("error={}", truncate_field(&e, ERROR_DIGEST_MAX_CHARS)));
        }
        if let Some(p) = path_part {
            parts.push(p);
        }
        if !tail.is_empty() {
            parts.push(format!("tail={}", truncate_field(tail, TAIL_DIGEST_MAX_CHARS)));
        }
        return Some(parts.join("; "));
    }
    if tool_name == "search" || tool_name == "grep" {
        static MATCH_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        static FILES_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        let m = MATCH_RE.get_or_init(|| Regex::new(r#"(?i)(\d+)\s+matches?|totalMatches["']?:\s*(\d+)"#).unwrap());
        let f = FILES_RE.get_or_init(|| Regex::new(r#"(?i)(\d+)\s+files?|filesWithMatches["']?:\s*(\d+)"#).unwrap());
        let grab = |re: &Regex| -> Option<String> {
            re.captures(&text).and_then(|c| c.get(1).or_else(|| c.get(2))).map(|g| g.as_str().to_string())
        };
        let mut parts = Vec::new();
        if let Some(e) = error {
            parts.push(format!("error={}", truncate_field(&e, ERROR_DIGEST_MAX_CHARS)));
        }
        if let Some(p) = path_part {
            parts.push(p);
        }
        if let Some(n) = grab(m) {
            parts.push(format!("matches={n}"));
        }
        if let Some(n) = grab(f) {
            parts.push(format!("files={n}"));
        }
        return Some(if parts.is_empty() { "search digest unavailable".to_string() } else { parts.join("; ") });
    }
    if !is_error(message) {
        return None;
    }
    if text.trim().is_empty() {
        return Some("error=tool result failed without text".to_string());
    }
    if let Some(e) = error {
        let mut parts = vec![format!("error={}", truncate_field(&e, ERROR_DIGEST_MAX_CHARS))];
        if let Some(p) = path_part {
            parts.push(p);
        }
        return Some(parts.join("; "));
    }
    let summary = first_non_empty_line(&text).or_else(|| last_non_empty_line(&text))?;
    Some(format!("summary={}", truncate_field(&summary, ERROR_DIGEST_MAX_CHARS)))
}

/// JS `String(number)`의 정수 모양(1.0 → "1").
fn fmt_number(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

/// 원본 `createPrunedNotice`.
pub fn create_pruned_notice(tokens: u64, message: Option<&Value>, call: Option<&Value>, artifact: Option<&str>) -> String {
    let generic = generic_pruned_notice(tokens);
    let digest = message
        .and_then(|m| result_digest(m, call))
        .map(|d| truncate_field(&d, DIGEST_TOTAL_MAX_CHARS))
        .filter(|d| !d.is_empty());
    if digest.is_none() && artifact.is_none() {
        return generic;
    }
    if let Some(artifact) = artifact {
        return match digest {
            Some(d) => format!("[Output truncated - {tokens} tokens; full output: {artifact}] {d}"),
            None => format!("[Output truncated - {tokens} tokens; full output: {artifact}]"),
        };
    }
    format!("[Output truncated - {tokens} tokens; {}]", digest.unwrap())
}

fn estimate_pruned_savings(tokens: u64, notice: &str) -> u64 {
    tokens.saturating_sub(estimate_text_tokens(&[notice]))
}

// ───────────────────────── 후보 수집·계획·커밋 ─────────────────────────

struct Candidate {
    entry_index: usize,
    call_at: Option<(usize, usize)>,
    tokens: u64,
    original_text: String,
    complete: bool,
    notice: String,
    savings: u64,
}

/// 원본 `collectToolOutputPruneCandidates`(읽기만 한다).
fn collect_candidates(entries: &[SessionEntry], config: &PruneConfig) -> (Vec<Candidate>, u64) {
    let mut accumulated = 0u64;
    let stale = build_staleness_index(entries);
    let calls_by_id = collect_calls_by_id(entries);
    let fence = recent_turn_fence_start(entries, config.protect_recent_turns.unwrap_or(2));
    let overridable: HashSet<&str> = config.stale_overridable_tools.iter().map(String::as_str).collect();
    let mut candidates = Vec::new();

    for i in (0..entries.len()).rev() {
        let entry = &entries[i];
        let Some(msg) = tool_result_message(entry) else { continue };

        let tokens = estimate_entry_tokens(entry);
        let is_stale = stale.contains(&i);
        let tool_name = msg.get("toolName").and_then(Value::as_str).unwrap_or("");
        let is_protected = config.protected_tools.iter().any(|t| t == tool_name) && !(is_stale && overridable.contains(tool_name));

        if msg.get("prunedAt").is_some() || fence.is_some_and(|f| i >= f) {
            accumulated += tokens;
            continue;
        }

        // 낡은 결과는 보호 창 안에서도 가지칠 수 있다(대체됐으므로). 창 계산에는 계속 넣는다.
        let inside_protect_window = accumulated < config.protect_tokens;
        if (inside_protect_window && !is_stale) || is_protected {
            accumulated += tokens;
            continue;
        }

        let call_at = msg.get("toolCallId").and_then(Value::as_str).and_then(|id| calls_by_id.get(id).copied());
        let call = call_at.and_then(|at| call_block(entries, at));
        let (text, complete) = extract_tool_output_text(msg);
        let notice = create_pruned_notice(tokens, Some(msg), call, None);
        let savings = estimate_pruned_savings(tokens, &notice);
        let error_notice_grows = is_error(msg) && utf16_len(&notice) > utf16_len(&text);
        if savings == 0 || error_notice_grows {
            accumulated += tokens;
            continue;
        }
        candidates.push(Candidate { entry_index: i, call_at, tokens, original_text: text, complete, notice, savings });
        accumulated += tokens;
    }

    let tokens_saved = candidates.iter().map(|c| c.savings).sum();
    (candidates, tokens_saved)
}

/// 원본 `minimumSavings`(낮춘 최솟값은 0과 설정값의 최소).
fn minimum_savings(config: &PruneConfig, options: &PruneOptions) -> u64 {
    match options.relaxed_minimum {
        Some(relaxed) => config.minimum_savings.min(relaxed),
        None => config.minimum_savings,
    }
}

fn artifact_ref_max_chars(options: &PruneOptions) -> Result<usize, String> {
    let Some(max) = options.artifact_ref_max_chars else { return Ok(0) };
    if max == 0 || max > MAX_ARTIFACT_REF_CHARS {
        return Err(format!("artifactRefMaxChars must be an integer between 1 and {MAX_ARTIFACT_REF_CHARS}"));
    }
    Ok(max)
}

/// 원본 `planToolOutputPruneCandidates`: 산출물 예산을 넣은 통지로 실제 절약을 다시 가른다.
fn plan_candidates(entries: &[SessionEntry], candidates: Vec<Candidate>, options: &PruneOptions) -> Result<Vec<Candidate>, String> {
    let max_chars = artifact_ref_max_chars(options)?;
    let budget: Option<String> = (max_chars > 0).then(|| "x".repeat(max_chars));
    Ok(candidates
        .into_iter()
        .filter_map(|mut c| {
            let msg = tool_result_message(&entries[c.entry_index])?;
            let call = c.call_at.and_then(|at| call_block(entries, at));
            let notice = create_pruned_notice(c.tokens, Some(msg), call, if c.complete { budget.as_deref() } else { None });
            let savings = estimate_pruned_savings(c.tokens, &notice);
            let error_notice_grows = is_error(msg) && utf16_len(&notice) > utf16_len(&c.original_text);
            if savings > 0 && !error_notice_grows {
                c.notice = notice;
                c.savings = savings;
                Some(c)
            } else {
                None
            }
        })
        .collect())
}

/// 원본 `planToolOutputPrune`(읽기 전용 다이제스트 계획).
pub fn plan_tool_output_prune(entries: &[SessionEntry], config: &PruneConfig, options: &PruneOptions) -> Result<PrunePlan, String> {
    let (candidates, base_saved) = collect_candidates(entries, config);
    let minimum = minimum_savings(config, options);
    if base_saved < minimum || candidates.is_empty() {
        return Ok(PrunePlan::default());
    }
    let planned = plan_candidates(entries, candidates, options)?;
    let tokens_saved: u64 = planned.iter().map(|c| c.savings).sum();
    if tokens_saved < minimum || planned.is_empty() {
        return Ok(PrunePlan::default());
    }
    let digests = planned
        .iter()
        .map(|c| {
            let hash: String = crate::paths::sha256(c.original_text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
            PruneDigest { entry_id: entries[c.entry_index].id.clone(), bytes: c.original_text.len() as u64, sha256: hash }
        })
        .collect::<Vec<_>>();
    let replacements = planned
        .iter()
        .map(|c| PruneReplacement {
            entry_id: entries[c.entry_index].id.clone(),
            replacement_text: c.notice.clone(),
            complete: c.complete,
            tokens: c.tokens,
        })
        .collect();
    Ok(PrunePlan { pruned_count: planned.len(), tokens_saved, digests, replacements })
}

/// 원본 `estimateToolOutputPruneSavings`(돌려주는 것: 가지칠 수 있는 수와 어림 절약).
pub struct PruneSavings {
    pub prunable_count: usize,
    pub tokens_saved: u64,
}

pub fn estimate_tool_output_prune_savings(entries: &[SessionEntry], config: &PruneConfig, options: &PruneOptions) -> Result<PruneSavings, String> {
    let (candidates, base_saved) = collect_candidates(entries, config);
    let minimum = minimum_savings(config, options);
    if base_saved < minimum || candidates.is_empty() {
        return Ok(PruneSavings { prunable_count: 0, tokens_saved: 0 });
    }
    let planned = plan_candidates(entries, candidates, options)?;
    let tokens_saved: u64 = planned.iter().map(|c| c.savings).sum();
    if tokens_saved < minimum || planned.is_empty() {
        return Ok(PruneSavings { prunable_count: 0, tokens_saved: 0 });
    }
    Ok(PruneSavings { prunable_count: planned.len(), tokens_saved })
}

/// 원본 `shouldRunMaintenancePrune`(증거 게이트): 켜져 있고, 어림 절약이 높은 최솟값을 넘고, 캐시 세대 초기화 비용보다 커야 한다.
pub fn should_run_maintenance_prune(enabled: bool, estimated_savings: u64, min_savings: u64, cache_epoch_reset_cost: u64) -> bool {
    if !enabled {
        return false;
    }
    if estimated_savings < min_savings {
        return false;
    }
    estimated_savings > cache_epoch_reset_cost
}

/// 원본 `commitToolOutputPrune`: 다이제스트를 다시 확인한 뒤에만 엔트리를 바꾼다.
pub fn commit_tool_output_prune(
    entries: &mut [SessionEntry],
    plan: &PrunePlan,
    overrides: &HashMap<String, CommitReplacement>,
    pruned_at_ms: u64,
) -> Vec<CommitOutcome> {
    let by_id: HashMap<String, usize> = entries.iter().enumerate().filter(|(_, e)| e.kind == "message").map(|(i, e)| (e.id.clone(), i)).collect();
    let proposals: HashMap<&str, &PruneReplacement> = plan.replacements.iter().map(|r| (r.entry_id.as_str(), r)).collect();
    plan.digests
        .iter()
        .map(|digest| {
            let Some(&at) = by_id.get(digest.entry_id.as_str()) else {
                return CommitOutcome::Unavailable { entry_id: digest.entry_id.clone(), diagnostic: "entry not found".to_string() };
            };
            let entry = &entries[at];
            let Some(msg) = tool_result_message(entry) else {
                return CommitOutcome::Unavailable { entry_id: digest.entry_id.clone(), diagnostic: "entry not found".to_string() };
            };
            let (text, _) = extract_tool_output_text(msg);
            let bytes = text.len() as u64;
            let sha: String = crate::paths::sha256(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
            if bytes != digest.bytes || sha != digest.sha256 {
                return CommitOutcome::Mismatch { entry_id: digest.entry_id.clone(), diagnostic: "tool output changed before commit".to_string() };
            }
            let Some(proposal) = proposals.get(digest.entry_id.as_str()) else {
                return CommitOutcome::Unavailable { entry_id: digest.entry_id.clone(), diagnostic: "replacement proposal missing".to_string() };
            };
            let override_ = overrides.get(digest.entry_id.as_str());
            let replacement_text = override_.and_then(|o| o.replacement_text.clone()).unwrap_or_else(|| proposal.replacement_text.clone());
            let msg_mut = std::sync::Arc::make_mut(&mut entries[at].raw).get_mut("message").unwrap();
            msg_mut.as_object_mut().unwrap().insert(
                "content".into(),
                json!([{ "type": "text", "text": replacement_text }]),
            );
            msg_mut.as_object_mut().unwrap().insert("prunedAt".into(), json!(pruned_at_ms));
            if let Some(eviction) = override_.and_then(|o| o.eviction.as_ref()) {
                let details = msg_mut.get("details").filter(|d| d.is_object()).cloned().unwrap_or_else(|| json!({}));
                let mut details = details;
                let meta = details.get("meta").filter(|m| m.is_object()).cloned().unwrap_or_else(|| json!({}));
                let mut meta = meta;
                meta.as_object_mut().unwrap().insert("eviction".into(), eviction.to_json());
                details.as_object_mut().unwrap().insert("meta".into(), meta);
                msg_mut.as_object_mut().unwrap().insert("details".into(), details);
            }
            CommitOutcome::Committed { entry_id: digest.entry_id.clone() }
        })
        .collect()
}

// ───────────────────────── 어시스턴트 인수 가지치기 ─────────────────────────

/// 원본 `AssistantArgumentPruneResult`.
pub struct ArgumentPruneResult {
    pub argument_pruned_count: usize,
    pub argument_tokens_saved: u64,
    /// 바뀐 어시스턴트 메시지 엔트리의 id(부르는 쪽이 이 id로 기록을 되돌려 쓴다).
    pub pruned_entry_ids: Vec<String>,
}

/// 원본 `buildAssistantArgumentStalenessIndex`.
fn build_argument_staleness_index(entries: &[SessionEntry]) -> (HashMap<String, (usize, String)>, HashSet<String>) {
    let calls_by_id = collect_calls_by_id(entries);
    let mut latest_successful: HashMap<String, (usize, String)> = HashMap::new();
    let mut failed_call_ids: HashSet<String> = HashSet::new();

    for (i, entry) in entries.iter().enumerate() {
        let Some(msg) = tool_result_message(entry) else { continue };
        let Some(&call_at) = msg.get("toolCallId").and_then(Value::as_str).and_then(|id| calls_by_id.get(id)) else { continue };
        let Some(call) = call_block(entries, call_at) else { continue };
        if !is_edit_tool_call(call) {
            continue;
        }
        let call_id = call.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let detail_files: Vec<String> = if call_name(call) == "ast_edit" { result_detail_files(msg).iter().map(|s| s.to_string()).collect() } else { Vec::new() };
        let groups: Vec<Vec<String>> = if !detail_files.is_empty() { detail_files.into_iter().map(|f| vec![f]).collect() } else { edit_tool_path_groups(call) };
        if groups.is_empty() {
            continue;
        }
        if is_error(msg) {
            failed_call_ids.insert(call_id);
            continue;
        }
        let successful = successful_edit_paths(msg);
        let mut mutated = false;
        for group in groups {
            if let Some(paths) = &successful
                && !group.iter().any(|p| paths.contains(p.as_str())) {
                    continue;
                }
            latest_successful.insert(path_group_key(&group), (i, call_id.clone()));
            mutated = true;
        }
        if !mutated {
            failed_call_ids.insert(call_id);
        }
    }
    (latest_successful, failed_call_ids)
}

/// 원본 `pruneAssistantToolArguments`.
pub fn prune_assistant_tool_arguments(entries: &mut [SessionEntry], config: &PruneConfig, pruned_at_ms: u64) -> ArgumentPruneResult {
    let empty = ArgumentPruneResult { argument_pruned_count: 0, argument_tokens_saved: 0, pruned_entry_ids: Vec::new() };
    let mut accumulated = 0u64;
    let (latest_successful, failed_call_ids) = build_argument_staleness_index(entries);
    let fence = recent_turn_fence_start(entries, config.protect_recent_turns.unwrap_or(2));

    struct ArgCandidate {
        entry_index: usize,
        block_index: usize,
        path_hints: Vec<String>,
        original_chars: usize,
    }
    let mut candidates: Vec<ArgCandidate> = Vec::new();

    for i in (0..entries.len()).rev() {
        let entry = &entries[i];
        let Some(m) = message(entry) else { continue };
        if fence.is_some_and(|f| i >= f) {
            continue;
        }
        if role_of(m) != "assistant" {
            continue;
        }
        let entry_tokens = estimate_entry_tokens(entry);
        let inside_protect_window = accumulated < config.protect_tokens;
        accumulated += entry_tokens;
        for (bi, block) in m.get("content").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default().iter().enumerate() {
            if block.get("type").and_then(Value::as_str) != Some("toolCall") || !is_edit_tool_call(block) {
                continue;
            }
            let Some(args_value) = block.get("arguments") else { continue };
            let argument_json = serde_json::to_string(args_value).unwrap_or_default();
            let original_chars = utf16_len(&argument_json);
            if is_pruned_arguments_sentinel(args_value) {
                continue;
            }

            let call_id = block.get("id").and_then(Value::as_str).unwrap_or("");
            if inside_protect_window || failed_call_ids.contains(call_id) {
                continue;
            }
            let groups = edit_tool_path_groups(block);
            if groups.is_empty() {
                continue;
            }
            // 인수는 한 덩어리로 가지치므로 모든 구체 경로 그룹이 뒤의 성공한 변경으로 낡아 있어야 한다.
            let is_stale = groups.iter().all(|group| {
                latest_successful
                    .get(&path_group_key(group))
                    .is_some_and(|(index, latest_call_id)| *index > i && *latest_call_id != call_id)
            });
            if !is_stale {
                continue;
            }
            candidates.push(ArgCandidate { entry_index: i, block_index: bi, path_hints: path_hints_for_groups(&groups), original_chars });
        }
    }

    if candidates.is_empty() {
        return empty;
    }

    // 엔트리 단위로 묶는다(삽입 차례 = 최신 엔트리부터).
    let mut order: Vec<usize> = Vec::new();
    let mut by_entry: HashMap<usize, Vec<usize>> = HashMap::new();
    for (ci, c) in candidates.iter().enumerate() {
        if let std::collections::hash_map::Entry::Vacant(v) = by_entry.entry(c.entry_index) {
            v.insert(Vec::new());
            order.push(c.entry_index);
        }
        by_entry.get_mut(&c.entry_index).unwrap().push(ci);
    }

    let mut tokens_saved = 0u64;
    let mut admitted: Vec<usize> = Vec::new();
    for &ei in &order {
        let cands = &by_entry[&ei];
        // 준비 사본: 후보 블록만 표지로 바꾼 엔트리.
        let mut staged = entries[ei].clone();
        let cand_by_call: HashMap<&str, &ArgCandidate> = cands
            .iter()
            .map(|&ci| {
                let c = &candidates[ci];
                let block = message(&entries[ei]).and_then(|m| m.get("content")).and_then(Value::as_array).and_then(|a| a.get(c.block_index)).unwrap();
                (block.get("id").and_then(Value::as_str).unwrap_or(""), c)
            })
            .collect();
        let content = std::sync::Arc::make_mut(&mut staged.raw).get_mut("message").unwrap().get_mut("content").unwrap().as_array_mut().unwrap();
        for block in content.iter_mut() {
            if block.get("type").and_then(Value::as_str) != Some("toolCall") {
                continue;
            }
            let Some(c) = cand_by_call.get(block.get("id").and_then(Value::as_str).unwrap_or("")) else { continue };
            block.as_object_mut().unwrap().insert(
                "arguments".into(),
                json!({
                    "pruned": true,
                    "reason": "stale_tool_arguments",
                    "pathHints": c.path_hints,
                    "originalChars": c.original_chars,
                    "prunedAt": pruned_at_ms,
                }),
            );
        }
        let savings = estimate_entry_tokens(&entries[ei]).saturating_sub(estimate_entry_tokens(&staged));
        if savings == 0 {
            continue;
        }
        tokens_saved += savings;
        admitted.push(ei);
    }

    if tokens_saved < config.minimum_savings || admitted.is_empty() {
        return empty;
    }

    let mut count = 0;
    for &ei in &admitted {
        for &ci in &by_entry[&ei] {
            let c = &candidates[ci];
            let block = std::sync::Arc::make_mut(&mut entries[ei].raw)
                .get_mut("message")
                .and_then(|m| m.get_mut("content"))
                .and_then(Value::as_array_mut)
                .and_then(|a| a.get_mut(c.block_index));
            if let Some(block) = block {
                block.as_object_mut().unwrap().insert(
                    "arguments".into(),
                    json!({
                        "pruned": true,
                        "reason": "stale_tool_arguments",
                        "pathHints": c.path_hints,
                        "originalChars": c.original_chars,
                        "prunedAt": pruned_at_ms,
                    }),
                );
                count += 1;
            }
        }
    }
    ArgumentPruneResult { argument_pruned_count: count, argument_tokens_saved: tokens_saved, pruned_entry_ids: admitted.iter().map(|&ei| entries[ei].id.clone()).collect() }
}

// ───────────────────────── 파일 언급 가지치기 ─────────────────────────

/// 원본 `stalefileMentionNotice`.
pub fn stale_file_mention_notice(path: &str) -> String {
    format!("(pruned: a newer view of `{path}` appears later in the conversation; use the read tool to fetch it again)")
}

/// 원본 `FileMentionPruneResult`.
pub struct FileMentionPruneResult {
    pub changed: Vec<String>,
    pub bytes_saved: u64,
}

/// 원본 `pruneStaleFileMentions`: 같은 절대 경로의 더 새로운 보기(읽기·언급)가 뒤에 있으면 본문을 통지로 바꾼다.
pub fn prune_stale_file_mentions(entries: &mut [SessionEntry], resolve_abs: &dyn Fn(&str) -> String) -> FileMentionPruneResult {
    let mut latest_shown: HashMap<String, usize> = HashMap::new();
    for (i, entry) in entries.iter().enumerate() {
        let Some(m) = message(entry) else { continue };
        match role_of(m) {
            "fileMention" => {
                for file in m.get("files").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default() {
                    if file.get("duplicate").and_then(Value::as_bool) == Some(true) || file.get("pruned").and_then(Value::as_bool) == Some(true) {
                        continue;
                    }
                    if let Some(path) = file.get("path").and_then(Value::as_str) {
                        latest_shown.insert(resolve_abs(path), i);
                    }
                }
            }
            "toolResult" => {
                if let Some(resolved) = read_resolved_path(m) {
                    latest_shown.insert(resolve_abs(resolved), i);
                }
            }
            _ => {}
        }
    }

    let mut changed = Vec::new();
    let mut bytes_saved = 0u64;
    // 같은 자리를 읽은 뒤 바꾸므로 첨자로 돈다.
    #[allow(clippy::needless_range_loop)]
    for i in 0..entries.len() {
        let Some(m) = message(&entries[i]) else { continue };
        if role_of(m) != "fileMention" {
            continue;
        }
        // 바꿀 파일 칸을 먼저 고르고(읽기만) 다음에 바꾼다.
        let mut marks = Vec::new();
        for (fi, file) in m.get("files").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default().iter().enumerate() {
            if file.get("duplicate").and_then(Value::as_bool) == Some(true)
                || file.get("pruned").and_then(Value::as_bool) == Some(true)
                || !file.get("content").and_then(Value::as_str).is_some_and(|c| !c.is_empty())
            {
                continue;
            }
            let Some(path) = file.get("path").and_then(Value::as_str).map(str::to_string) else { continue };
            if latest_shown.get(&resolve_abs(&path)).is_some_and(|latest| *latest > i) {
                let notice = stale_file_mention_notice(&path);
                let old = file.get("content").and_then(Value::as_str).unwrap_or("");
                bytes_saved = bytes_saved.saturating_add(old.len().saturating_sub(notice.len()) as u64);
                marks.push(fi);
            }
        }
        if marks.is_empty() {
            continue;
        }
        let files = std::sync::Arc::make_mut(&mut entries[i].raw).get_mut("message").unwrap().get_mut("files").unwrap().as_array_mut().unwrap();
        for fi in marks {
            let file = &mut files[fi];
            let path = file.get("path").and_then(Value::as_str).unwrap_or("").to_string();
            let obj = file.as_object_mut().unwrap();
            obj.insert("content".into(), json!(stale_file_mention_notice(&path)));
            obj.insert("pruned".into(), json!(true));
            // JS에서 `undefined`를 넣은 키는 직렬화할 때 빠진다.
            obj.remove("image");
            obj.remove("lineCount");
        }
        changed.push(entries[i].id.clone());
    }
    FileMentionPruneResult { changed, bytes_saved }
}

// ───────────────────────── 휘발성 컨텍스트·유지보수 알림 ─────────────────────────

/// 원본 `SUPERSEDED_VOLATILE_CONTEXT_NOTICE`.
pub const SUPERSEDED_VOLATILE_CONTEXT_NOTICE: &str = "[superseded volatile context pruned]";

/// 원본 `SUPERSEDED_SINGLETON_REMINDER_TYPES`.
const SUPERSEDED_SINGLETON_REMINDER_TYPES: [&str; 3] = ["todo-write-error-reminder", "resolve-reminder", "eager-todo-prelude"];

/// 원본 `CustomMessagePruneResult` 모양.
pub struct CustomMessagePruneResult {
    pub changed: Vec<String>,
    pub bytes_saved: u64,
}

fn custom_message_content(entry: &SessionEntry) -> String {
    match entry.raw.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .map(|b| if b.get("type").and_then(Value::as_str) == Some("text") { b.get("text").and_then(Value::as_str).unwrap_or("") } else { "" })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn is_custom_message_of(entry: &SessionEntry, custom_type: &str) -> bool {
    entry.kind == "custom_message" && entry.raw.get("customType").and_then(Value::as_str) == Some(custom_type)
}

/// 원본 `pruneSupersededVolatileProjectContext`: 매 프롬프트마다 새로 싣는 휘발 컨텍스트는 최신 것만 남긴다.
pub fn prune_superseded_volatile_project_context(entries: &mut [SessionEntry]) -> CustomMessagePruneResult {
    let latest = entries.iter().rposition(|e| is_custom_message_of(e, "volatile-project-context"));
    let Some(latest) = latest else {
        return CustomMessagePruneResult { changed: Vec::new(), bytes_saved: 0 };
    };
    let mut changed = Vec::new();
    let mut bytes_saved = 0u64;
    for (i, entry) in entries.iter_mut().enumerate() {
        if i >= latest || !is_custom_message_of(entry, "volatile-project-context") {
            continue;
        }
        let content = custom_message_content(entry);
        if content.is_empty() {
            continue;
        }
        bytes_saved += content.len() as u64;
        std::sync::Arc::make_mut(&mut entry.raw).as_object_mut().unwrap().insert("content".into(), json!(SUPERSEDED_VOLATILE_CONTEXT_NOTICE));
        changed.push(entry.id.clone());
    }
    CustomMessagePruneResult { changed, bytes_saved }
}

/// 원본 `pruneSupersededMaintenanceReminders`: 알려진 단일 보관 유지보수 알림의 낡은 것만 거둔다.
pub fn prune_superseded_maintenance_reminders(entries: &mut [SessionEntry]) -> CustomMessagePruneResult {
    let mut latest: HashMap<String, usize> = HashMap::new();
    for (i, entry) in entries.iter().enumerate() {
        if entry.kind == "custom_message"
            && let Some(t) = entry.raw.get("customType").and_then(Value::as_str)
                && SUPERSEDED_SINGLETON_REMINDER_TYPES.contains(&t) {
                    latest.insert(t.to_string(), i);
                }
    }
    let mut changed = Vec::new();
    let mut bytes_saved = 0u64;
    for (i, entry) in entries.iter_mut().enumerate() {
        if entry.kind != "custom_message" {
            continue;
        }
        let Some(t) = entry.raw.get("customType").and_then(Value::as_str).map(str::to_string) else { continue };
        if latest.get(&t).is_none_or(|l| *l == i) {
            continue;
        }
        let text = custom_message_content(entry);
        if text.is_empty() {
            continue;
        }
        bytes_saved += text.len() as u64;
        std::sync::Arc::make_mut(&mut entry.raw).as_object_mut().unwrap().insert("content".into(), json!(SUPERSEDED_VOLATILE_CONTEXT_NOTICE));
        changed.push(entry.id.clone());
    }
    CustomMessagePruneResult { changed, bytes_saved }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn assistant_entry(call_id: &str, tool: &str, args: Value) -> SessionEntry {
        SessionEntry {
            id: format!("a-{call_id}"),
            parent_id: None,
            kind: "message".into(),
            raw: std::sync::Arc::new(json!({
                "type": "message",
                "id": format!("a-{call_id}"),
                "timestamp": "2026-06-12T00:00:00.000Z",
                "message": {
                    "role": "assistant",
                    "content": [{ "type": "toolCall", "id": call_id, "name": tool, "arguments": args }],
                    "api": "anthropic-messages",
                    "provider": "anthropic",
                    "model": "m",
                    "stopReason": "toolUse",
                    "usage": {"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},
                    "timestamp": 1,
                },
            })),
        }
    }

    fn result_entry(call_id: &str, tool: &str, size_chars: usize, is_error: bool) -> SessionEntry {
        SessionEntry {
            id: format!("r-{call_id}"),
            parent_id: None,
            kind: "message".into(),
            raw: std::sync::Arc::new(json!({
                "type": "message",
                "id": format!("r-{call_id}"),
                "timestamp": "2026-06-12T00:00:00.000Z",
                "message": {
                    "role": "toolResult",
                    "toolCallId": call_id,
                    "toolName": tool,
                    "content": [{ "type": "text", "text": format!("result-{call_id} {}", "x ".repeat(size_chars / 2)) }],
                    "isError": is_error,
                    "timestamp": 1,
                },
            })),
        }
    }

    fn pair(entries: &mut Vec<SessionEntry>, call_id: &str, tool: &str, args: Value, size_chars: usize, is_error: bool) -> String {
        entries.push(assistant_entry(call_id, tool, args));
        let result = result_entry(call_id, tool, size_chars, is_error);
        let id = result.id.clone();
        entries.push(result);
        id
    }

    fn user_entry(id: &str) -> SessionEntry {
        SessionEntry { id: id.into(), parent_id: None, kind: "message".into(), raw: std::sync::Arc::new(json!({"type":"message","id":id,"timestamp":"t","message":{"role":"user","content":"continue","timestamp":1}})) }
    }

    fn eager() -> PruneConfig {
        PruneConfig { protect_tokens: 0, minimum_savings: 0, protected_tools: vec!["skill".into(), "read".into()], protect_recent_turns: None, stale_overridable_tools: vec!["read".into()] }
    }

    /// 원본 시험 도구 `applyToolOutputPrune`의 무산출물 길: 계획→커밋(덮어쓰기 없음).
    fn apply_prune(entries: &mut [SessionEntry], config: &PruneConfig, options: &PruneOptions) -> (usize, Vec<String>) {
        let mut effective = config.clone();
        if let Some(r) = options.relaxed_minimum {
            effective.minimum_savings = effective.minimum_savings.min(r);
        }
        let plan = plan_tool_output_prune(entries, &effective, options).unwrap();
        if plan.digests.is_empty() {
            return (0, Vec::new());
        }
        let outcomes = commit_tool_output_prune(entries, &plan, &HashMap::new(), 1000);
        let ids: Vec<String> = outcomes.iter().filter(|o| o.is_committed()).map(|o| o.entry_id().to_string()).collect();
        (ids.len(), ids)
    }

    fn text_of(entry: &SessionEntry) -> String {
        extract_tool_output_text(&entry.raw["message"]).0
    }

    #[test]
    fn 나중에_같은_파일을_읽으면_앞의_읽기가_낡아져_가지친다() {
        let mut entries = Vec::new();
        let old = pair(&mut entries, "c1", "read", json!({"path": "src/a.ts"}), 8000, false);
        let new = pair(&mut entries, "c2", "read", json!({"path": "src/a.ts"}), 8000, false);
        let (_, ids) = apply_prune(&mut entries, &eager(), &PruneOptions::default());
        assert!(ids.contains(&old));
        assert!(!ids.contains(&new));
    }

    #[test]
    fn 멱등_bash_시험_명령은_최근_것만_남기고_낡아진다() {
        let mut entries = Vec::new();
        let oldest = pair(&mut entries, "c1", "bash", json!({"command": "bun   test packages/agent"}), 8000, false);
        let middle = pair(&mut entries, "c2", "bash", json!({"command": "bun test packages/agent"}), 8000, false);
        let latest = pair(&mut entries, "c3", "bash", json!({"command": "bun test packages/agent"}), 8000, false);
        let config = PruneConfig { protect_tokens: 1_000_000, ..eager() };
        let (_, ids) = apply_prune(&mut entries, &config, &PruneOptions::default());
        assert!(ids.contains(&oldest));
        assert!(ids.contains(&middle));
        assert!(!ids.contains(&latest));
    }

    #[test]
    fn 다른_폴더의_멱등_명령과_허용_밖_명령은_낡지_않는다() {
        let mut entries = Vec::new();
        let a = pair(&mut entries, "c1", "bash", json!({"command": "bun test p", "cwd": "/a"}), 8000, false);
        let b = pair(&mut entries, "c2", "bash", json!({"command": "bun test p", "cwd": "/b"}), 8000, false);
        let g1 = pair(&mut entries, "c3", "bash", json!({"command": "git log --oneline"}), 8000, false);
        let g2 = pair(&mut entries, "c4", "bash", json!({"command": "git log --oneline"}), 8000, false);
        let config = PruneConfig { protect_tokens: 1_000_000, ..eager() };
        let (_, ids) = apply_prune(&mut entries, &config, &PruneOptions::default());
        for id in [a, b, g1, g2] {
            assert!(!ids.contains(&id));
        }
    }

    #[test]
    fn 읽기_범위_대체는_엄격한_포함과_정확한_반복만_인정한다() {
        for (earlier, later, supersedes) in [
            ("file.ts:50-60", "file.ts:1-500", true),
            ("file.ts:100-200", "file.ts:raw", false),
            ("file.ts:2-4:raw", "file.ts:2-4:raw", true),
            ("file.ts:5-16", "file.ts:5-16,960-973", false),
            ("file.ts:960-973", "file.ts:5-16,960-973", false),
            ("file.ts:50-60", "file.ts:1-500:raw", false),
            ("file.ts:50-60", "file.ts:1-500:conflicts", false),
            ("file.ts:50-60:conflicts", "file.ts:1-500", false),
            ("file.ts:50-60:conflicts", "file.ts:50-60:conflicts", true),
            ("file.ts:L50-L60", "file.ts:L1-L500", true),
            ("file.ts:L50-L60", "file.ts:RAW", false),
            ("file.ts:301-450", "file.ts:1", false),
            ("file.ts:10000-10050", "file.ts:1-", false),
            ("file.ts:50-100", "file.ts:75-125", false),
        ] {
            let mut entries = Vec::new();
            let old = pair(&mut entries, "e", "read", json!({"path": earlier}), 8000, false);
            let new = pair(&mut entries, "l", "read", json!({"path": later}), 8000, false);
            let (_, ids) = apply_prune(&mut entries, &eager(), &PruneOptions::default());
            assert_eq!(ids.contains(&old), supersedes, "{earlier} vs {later}");
            assert!(!ids.contains(&new));
        }
    }

    #[test]
    fn 최신_두_사용자_턴_안의_낡은_출력은_가지치지_않는다() {
        let mut entries = vec![user_entry("u-old")];
        let old = pair(&mut entries, "c1", "read", json!({"path": "src/a.ts"}), 8000, false);
        entries.push(user_entry("u-middle"));
        pair(&mut entries, "c2", "read", json!({"path": "src/a.ts"}), 8000, false);
        entries.push(user_entry("u-current"));
        let stale_current = pair(&mut entries, "c3", "read", json!({"path": "src/a.ts"}), 8000, false);
        pair(&mut entries, "c4", "read", json!({"path": "src/a.ts"}), 8000, false);
        let config = PruneConfig { protect_recent_turns: Some(2), ..eager() };
        let (_, ids) = apply_prune(&mut entries, &config, &PruneOptions::default());
        assert!(ids.contains(&old));
        assert!(!ids.contains(&stale_current));
    }

    #[test]
    fn 편집과_이름_바꾸기와_성공한_부분_패치가_읽기를_낡게_한다() {
        // 뒤의 편집으로 낡아지는 읽기(선택자 포함 여러 형태).
        let mut entries = Vec::new();
        for (i, p) in ["src/a.ts:50-100", "src/a.ts:2-4:raw", "src/a.ts:50-", "src/a.ts:L50-"].iter().enumerate() {
            let id = pair(&mut entries, &format!("r{i}"), "read", json!({"path": p}), 8000, false);
            assert!(id.starts_with('r'));
        }
        let other = pair(&mut entries, "rx", "read", json!({"path": "src/b.ts:50-100"}), 8000, false);
        pair(&mut entries, "e1", "edit", json!({"path": "src/a.ts"}), 100, false);
        let (_, ids) = apply_prune(&mut entries, &eager(), &PruneOptions::default());
        for i in 0..4 {
            assert!(ids.contains(&format!("r-r{i}")));
        }
        assert!(!ids.contains(&other));

        // apply_patch 봉투: Move to 도착지와 Delete도 건드린다.
        let mut entries = Vec::new();
        let read_dest = pair(&mut entries, "c1", "read", json!({"path": "src/dest.ts"}), 8000, false);
        let read_b = pair(&mut entries, "cb", "read", json!({"path": "src/b.ts"}), 8000, false);
        let read_c = pair(&mut entries, "cc", "read", json!({"path": "src/c.ts"}), 8000, false);
        let envelope = "*** Begin Patch\n*** Update File: src/a.ts\n*** Move to: src/dest.ts\n@@\n-old\n+new\n*** Delete File: src/b.ts\n*** End Patch";
        pair(&mut entries, "c4", "apply_patch", json!({"input": envelope}), 100, false);
        let (_, ids) = apply_prune(&mut entries, &eager(), &PruneOptions::default());
        assert!(ids.contains(&read_dest));
        assert!(ids.contains(&read_b));
        assert!(!ids.contains(&read_c));

        // 파일별 실패는 낡게 하지 않지만 같은 파일의 성공 행은 낡게 한다.
        let mut entries = Vec::new();
        let read_ok = pair(&mut entries, "c1", "read", json!({"path": "src/ok.ts"}), 8000, false);
        let read_failed = pair(&mut entries, "c2", "read", json!({"path": "src/failed.ts"}), 8000, false);
        entries.push(assistant_entry("c3", "apply_patch", json!({"input": "*** Begin Patch\n*** Update File: src/ok.ts\n@@\n-a\n+b\n*** Update File: src/failed.ts\n@@\n-x\n+y\n*** End Patch"})));

        let mut res = result_entry("c3", "apply_patch", 100, false);
        std::sync::Arc::make_mut(&mut res.raw)["message"]["details"] = json!({"perFileResults": [{"path": "src/ok.ts", "isError": false}, {"path": "src/failed.ts", "isError": true, "errorText": "hash mismatch"}]});
        entries.push(res);
        let (_, ids) = apply_prune(&mut entries, &eager(), &PruneOptions::default());
        assert!(ids.contains(&read_ok));
        assert!(!ids.contains(&read_failed));
    }

    #[test]
    fn 접미_해석_읽기는_resolved_path로_낡아진다() {
        let mut entries = Vec::new();
        entries.push(assistant_entry("c1", "read", json!({"path": "foo.ts"})));
        let mut r = result_entry("c1", "read", 8000, false);
        std::sync::Arc::make_mut(&mut r.raw)["message"]["details"] = json!({"resolvedPath": "src/foo.ts", "suffixResolution": {"from": "foo.ts", "to": "src/foo.ts"}});
        let suffix_read = r.id.clone();
        entries.push(r);
        pair(&mut entries, "c2", "edit", json!({"path": "src/foo.ts"}), 100, false);
        let (_, ids) = apply_prune(&mut entries, &eager(), &PruneOptions::default());
        assert!(ids.contains(&suffix_read));
    }

    #[test]
    fn 오류로_끝난_뒤의_결과는_앞의_성공을_낡게_하지_않는다() {
        let mut entries = Vec::new();
        let ok = pair(&mut entries, "c1", "read", json!({"path": "src/a.ts"}), 8000, false);
        pair(&mut entries, "c2", "read", json!({"path": "src/a.ts"}), 100, true);
        let (_, ids) = apply_prune(&mut entries, &eager(), &PruneOptions::default());
        assert!(!ids.contains(&ok));
    }

    #[test]
    fn 검색_키는_페이지와_모양_옵션까지_같아야_대체한다() {
        let mut entries = Vec::new();
        let a = pair(&mut entries, "c1", "search", json!({"pattern": "foo", "paths": ["src"]}), 8000, false);
        let b = pair(&mut entries, "c2", "search", json!({"pattern": "foo", "paths": ["src"], "skip": 20}), 8000, false);
        let c = pair(&mut entries, "c3", "search", json!({"pattern": "foo", "paths": ["src"], "i": true}), 8000, false);
        let d = pair(&mut entries, "c4", "search", json!({"pattern": "foo", "paths": ["src"], "gitignore": false}), 8000, false);
        let e2 = pair(&mut entries, "c5", "search", json!({"pattern": "foo", "paths": ["src"]}), 8000, false);
        let config = PruneConfig { protect_tokens: 1_000_000, ..eager() };
        let (_, ids) = apply_prune(&mut entries, &config, &PruneOptions::default());
        assert!(ids.contains(&a));
        for id in [b, c, d, e2] {
            assert!(!ids.contains(&id));
        }
    }

    #[test]
    fn 보호_도구는_낡어도_덮을_수_없는_것은_남는다() {
        let mut entries = Vec::new();
        let old_skill = pair(&mut entries, "c1", "skill", json!({"path": "skills/x.md"}), 8000, false);
        pair(&mut entries, "c2", "skill", json!({"path": "skills/x.md"}), 8000, false);
        let (_, ids) = apply_prune(&mut entries, &eager(), &PruneOptions::default());
        assert!(!ids.contains(&old_skill));

        // staleOverridableTools이 없으면 낡은 read도 보호된다.
        let mut entries = Vec::new();
        let old = pair(&mut entries, "c1", "read", json!({"path": "src/a.ts"}), 8000, false);
        pair(&mut entries, "c2", "read", json!({"path": "src/a.ts"}), 8000, false);
        let config = PruneConfig { protect_tokens: 0, minimum_savings: 0, protected_tools: vec!["read".into()], protect_recent_turns: None, stale_overridable_tools: vec![] };
        let (_, ids) = apply_prune(&mut entries, &config, &PruneOptions::default());
        assert!(!ids.contains(&old));
    }

    #[test]
    fn 보호_창은_최신부터_채우고_창_밖의_낡지_않은_것만_가지친다() {
        let mut entries = Vec::new();
        let stale_read = pair(&mut entries, "c1", "read", json!({"path": "src/a.ts"}), 8000, false);
        let fresh_bash = pair(&mut entries, "c2", "bash", json!({"command": "ls"}), 8000, false);
        let new_read = pair(&mut entries, "c3", "read", json!({"path": "src/a.ts"}), 8000, false);
        let config = PruneConfig { protect_tokens: 1_000_000, ..eager() };
        let (_, ids) = apply_prune(&mut entries, &config, &PruneOptions::default());
        assert!(ids.contains(&stale_read));
        assert!(!ids.contains(&fresh_bash));
        assert!(!ids.contains(&new_read));

        // 창보다 큰 두 결과: 새 것만 남는다(낡음이 아니라 창 밖).
        let mut entries = Vec::new();
        let old_bash = pair(&mut entries, "c1", "bash", json!({"command": "a"}), 60_000, false);
        let new_bash = pair(&mut entries, "c2", "bash", json!({"command": "b"}), 60_000, false);
        let config = PruneConfig { protect_tokens: 10_000, ..eager() };
        let (_, ids) = apply_prune(&mut entries, &config, &PruneOptions::default());
        assert!(ids.contains(&old_bash));
        assert!(!ids.contains(&new_bash));
    }

    #[test]
    fn 최소_절약_이력이_낡음_가지치기도_막는다() {
        let mut entries = Vec::new();
        pair(&mut entries, "c1", "read", json!({"path": "src/a.ts"}), 400, false);
        pair(&mut entries, "c2", "read", json!({"path": "src/a.ts"}), 400, false);
        let config = PruneConfig { minimum_savings: 50_000, ..eager() };
        let (count, ids) = apply_prune(&mut entries, &config, &PruneOptions::default());
        assert_eq!(count, 0);
        assert!(ids.is_empty());
    }

    #[test]
    fn 낮춘_최솟값은_임계_아래에서만_쓴다() {
        let mut entries = Vec::new();
        pair(&mut entries, "c1", "read", json!({"path": "src/a.ts"}), 62_000, false);
        pair(&mut entries, "c2", "read", json!({"path": "src/a.ts"}), 62_000, false);
        let (count_default, _) = apply_prune(&mut entries, &default_prune_config(), &PruneOptions::default());
        assert_eq!(count_default, 0);
        let savings = estimate_tool_output_prune_savings(&entries, &default_prune_config(), &PruneOptions { relaxed_minimum: Some(0), artifact_ref_max_chars: None }).unwrap();
        assert!(savings.tokens_saved >= 15_000 && savings.tokens_saved < default_prune_config().minimum_savings);
        assert_eq!(savings.prunable_count, 1);
    }

    #[test]
    fn 인수_null이_담긴_호출이_있어도_가지치기가_죽지_않는다() {
        let mut entries = Vec::new();
        pair(&mut entries, "c1", "write", Value::Null, 8000, false);
        pair(&mut entries, "c2", "bash", Value::Null, 8000, false);
        pair(&mut entries, "c3", "search", Value::Null, 8000, false);
        let (_, _) = apply_prune(&mut entries, &eager(), &PruneOptions::default());
        let result = prune_assistant_tool_arguments(&mut entries, &eager(), 1000);
        assert_eq!(result.argument_pruned_count, 0);

        // null 인자 호출이 있어도 진짜 낡은 편집은 가지친다.
        let mut entries = Vec::new();
        pair(&mut entries, "c0", "write", Value::Null, 8000, false);
        entries.push(assistant_entry("c1", "edit", json!({"path": "src/a.ts", "input": "x".repeat(2000)})));
        entries.push(result_entry("c1", "edit", 100, false));
        pair(&mut entries, "c2", "write", json!({"path": "src/a.ts", "content": "new"}), 100, false);
        let result = prune_assistant_tool_arguments(&mut entries, &eager(), 1000);
        assert_eq!(result.argument_pruned_count, 1);
        assert_eq!(result.pruned_entry_ids, vec!["a-c1"]);
    }

    #[test]
    fn 낡은_편집_인수는_뒤의_성공한_변경으로만_가지친다() {
        let mut entries = Vec::new();
        entries.push(assistant_entry("c1", "edit", json!({"path": "src/a.ts", "old_string": "a", "new_string": "b".repeat(2000)})));
        entries.push(result_entry("c1", "edit", 100, false));
        pair(&mut entries, "c2", "write", json!({"path": "src/a.ts", "content": "c"}), 100, false);
        let result = prune_assistant_tool_arguments(&mut entries, &eager(), 1000);
        assert_eq!(result.argument_pruned_count, 1);
        let args = &entries[0].raw["message"]["content"][0]["arguments"];
        assert_eq!(args["reason"], "stale_tool_arguments");
        assert_eq!(args["pathHints"], json!(["src/a.ts"]));

        // 실패한 편집은 낡게 하지 않는다.
        let mut entries = Vec::new();
        entries.push(assistant_entry("c1", "edit", json!({"path": "src/a.ts", "old_string": "a", "new_string": "b".repeat(2000)})));
        entries.push(result_entry("c1", "edit", 100, false));
        pair(&mut entries, "c2", "write", json!({"path": "src/a.ts", "content": "c"}), 100, true);
        let result = prune_assistant_tool_arguments(&mut entries, &eager(), 1000);
        assert_eq!(result.argument_pruned_count, 0);
    }

    #[test]
    fn 다중_파일_apply_patch_인수는_건드린_파일_모두가_낡아야_가지친다() {
        let make = || {
            let mut entries = Vec::new();
            entries.push(assistant_entry("c1", "apply_patch", json!({
                "input": "*** Begin Patch\n*** Update File: src/a.ts\n@@\n-olda\n+newa\n*** Update File: src/b.ts\n@@\n-oldb\n+newb\n*** End Patch",
                "payload": "x".repeat(2000),
            })));
            entries.push(result_entry("c1", "apply_patch", 100, false));
            entries
        };
        let mut entries = make();
        pair(&mut entries, "c2", "write", json!({"path": "src/a.ts", "content": "c"}), 100, false);
        let result = prune_assistant_tool_arguments(&mut entries, &eager(), 1000);
        assert_eq!(result.argument_pruned_count, 0);

        let mut entries = make();
        pair(&mut entries, "c2", "write", json!({"path": "src/a.ts", "content": "c"}), 100, false);
        pair(&mut entries, "c3", "write", json!({"path": "src/b.ts", "content": "d"}), 100, false);
        let result = prune_assistant_tool_arguments(&mut entries, &eager(), 1000);
        assert_eq!(result.argument_pruned_count, 1);
        let args = &entries[0].raw["message"]["content"][0]["arguments"];
        assert_eq!(args["pathHints"], json!(["src/a.ts", "src/b.ts"]));
    }

    #[test]
    fn 최신_보호_턴_안의_편집_인수는_울타리가_지킨다() {
        let mut entries = vec![user_entry("u1")];
        entries.push(assistant_entry("c1", "edit", json!({"path": "src/old.ts", "old_string": "a", "new_string": "b".repeat(2000)})));
        entries.push(result_entry("c1", "edit", 100, false));
        pair(&mut entries, "c2", "write", json!({"path": "src/old.ts", "content": "c"}), 100, false);
        entries.push(user_entry("u2"));
        entries.push(user_entry("u3"));
        entries.push(assistant_entry("c3", "edit", json!({"path": "src/active.ts", "old_string": "x", "new_string": "y".repeat(2000)})));
        entries.push(result_entry("c3", "edit", 100, false));
        pair(&mut entries, "c4", "write", json!({"path": "src/active.ts", "content": "z"}), 100, false);
        let config = PruneConfig { protect_recent_turns: Some(2), ..eager() };
        let result = prune_assistant_tool_arguments(&mut entries, &config, 1000);
        assert_eq!(result.pruned_entry_ids, vec!["a-c1"]);
        assert_eq!(entries[1].raw["message"]["content"][0]["arguments"]["reason"], "stale_tool_arguments");
        assert_eq!(entries[7].raw["message"]["content"][0]["arguments"]["path"], "src/active.ts");
    }

    #[test]
    fn 대체_문구는_오류_단서를_먼저_남기고_산출물_참조를_단다() {
        // bash: exit + error + tail.
        let mut entries = Vec::new();
        entries.push(assistant_entry("c1", "bash", json!({"command": "false"})));
        let mut r = result_entry("c1", "bash", 0, true);
        std::sync::Arc::make_mut(&mut r.raw)["message"]["content"] = json!([{ "type": "text", "text": format!("command failed\n{}", "tail ".repeat(200)) }]);
        std::sync::Arc::make_mut(&mut r.raw)["message"]["details"] = json!({"exitCode": 17});
        let rid = r.id.clone();
        entries.push(r);
        let (_, ids) = apply_prune(&mut entries, &eager(), &PruneOptions::default());
        assert_eq!(ids, vec![rid.clone()]);
        let notice = text_of(entries.iter().find(|x| x.id == rid).unwrap());
        assert!(notice.starts_with("[Output truncated - "));
        assert!(notice.contains("exit=17"));
        assert!(notice.contains("error=command failed"));
        assert!(notice.contains("tail="));

        // 산출물 참조(override로 넣는다, 원본의 실제 경로).
        let mut entries = Vec::new();
        entries.push(assistant_entry("c1", "edit", json!({"path": "x"})));
        let r = result_entry("c1", "edit", 80_000, false);
        let rid = r.id.clone();
        entries.push(r);
        let plan = plan_tool_output_prune(&entries, &eager(), &PruneOptions::default()).unwrap();
        assert_eq!(plan.digests.len(), 1);
        let mut overrides = HashMap::new();
        overrides.insert(
            rid.clone(),
            CommitReplacement {
                replacement_text: Some(create_pruned_notice(plan.replacements[0].tokens, Some(&entries[1].raw["message"]), None, Some("artifact://0"))),
                eviction: Some(EvictionHandle { artifact_id: "0".into(), uri: "artifact://0".into(), bytes: 10, sha256: "aa".repeat(32) }),
            },
        );
        let outcomes = commit_tool_output_prune(&mut entries, &plan, &overrides, 42);
        assert!(outcomes[0].is_committed());
        let msg = &entries[1].raw["message"];
        assert!(msg["content"][0]["text"].as_str().unwrap().contains("full output: artifact://0"));
        assert_eq!(msg["prunedAt"], 42);
        assert_eq!(msg["details"]["meta"]["eviction"]["uri"], "artifact://0");

        // 커밋 직전 본문이 바뀌었으면 다이제스트가 맞지 않아 거절한다.
        let mut entries = Vec::new();
        entries.push(assistant_entry("c1", "edit", json!({"path": "x"})));
        entries.push(result_entry("c1", "edit", 80_000, false));
        let plan = plan_tool_output_prune(&entries, &eager(), &PruneOptions::default()).unwrap();
        std::sync::Arc::make_mut(&mut entries[1].raw)["message"]["content"] = json!([{ "type": "text", "text": "changed" }]);
        let outcomes = commit_tool_output_prune(&mut entries, &plan, &HashMap::new(), 42);
        assert!(matches!(outcomes[0], CommitOutcome::Mismatch { .. }));
    }

    #[test]
    fn 어림과_실제_절약이_같고_엔트리를_건드리지_않는다() {
        let big = |label: &str| (0..200).map(|i| format!("{label}-{i} {}", "x".repeat(60))).collect::<Vec<_>>().join("\n");
        let mut entries = Vec::new();
        for (i, t) in [big("old1"), big("old2"), big("recent")].iter().enumerate() {
            let mut r = result_entry(&format!("e{i}"), "bash", 0, false);
            std::sync::Arc::make_mut(&mut r.raw)["message"]["content"] = json!([{ "type": "text", "text": t }]);
            r.id = format!("e{i}");
            entries.push(r);
        }
        let before = text_of(&entries[0]);
        let config = PruneConfig { protect_tokens: 50, minimum_savings: 50, protected_tools: vec!["skill".into(), "read".into()], protect_recent_turns: None, stale_overridable_tools: vec!["read".into()] };
        let estimate = estimate_tool_output_prune_savings(&entries, &config, &PruneOptions::default()).unwrap();
        assert_eq!(text_of(&entries[0]), before);
        assert!(estimate.tokens_saved > 0 && estimate.prunable_count > 0);
        let mut real = entries.clone();
        let (count, _) = apply_prune(&mut real, &config, &PruneOptions::default());
        assert_eq!(estimate.prunable_count, count);
    }

    #[test]
    fn 유지보수_게이트는_켜짐과_최솟값과_초기화_비용을_모두_본다() {
        assert!(should_run_maintenance_prune(true, 30_000, 8_000, 5_000));
        assert!(!should_run_maintenance_prune(false, 30_000, 8_000, 5_000));
        assert!(!should_run_maintenance_prune(true, 7_999, 8_000, 5_000));
        assert!(!should_run_maintenance_prune(true, 30_000, 8_000, 30_000));
        assert!(!should_run_maintenance_prune(true, 30_000, 8_000, 40_000));
        assert!(should_run_maintenance_prune(true, 30_000, 8_000, 0));
    }

    #[test]
    fn 낡은_파일_언급은_통지로_바뀌고_최신은_그대로다() {
        let resolve = |p: &str| if p.starts_with('/') { p.to_string() } else { format!("/cwd/{p}") };
        let mention = |id: &str, files: Vec<Value>| SessionEntry {
            id: id.into(),
            parent_id: None,
            kind: "message".into(),
            raw: std::sync::Arc::new(json!({"type":"message","id":id,"timestamp":"t","message":{"role":"fileMention","files":files,"timestamp":0}})),
        };
        let mut entries = vec![
            mention("m0", vec![json!({"path": "a.txt", "content": "BODY_A_OLD ".repeat(50)})]),
            mention("m1", vec![json!({"path": "a.txt", "content": "BODY_A_NEW"})]),
        ];
        let result = prune_stale_file_mentions(&mut entries, &resolve);
        assert_eq!(result.changed, vec!["m0"]);
        assert!(result.bytes_saved > 0);
        let f0 = &entries[0].raw["message"]["files"][0];
        assert_eq!(f0["pruned"], true);
        assert!(f0["content"].as_str().unwrap().contains("pruned"));
        assert!(!f0["content"].as_str().unwrap().contains("BODY_A_OLD"));
        assert_eq!(entries[1].raw["message"]["files"][0]["content"], "BODY_A_NEW");

        // 뒤의 읽기도 언급을 낡게 한다.
        let mut entries = vec![mention("m0", vec![json!({"path": "b.txt", "content": "BODY_B"})])];
        entries.push(SessionEntry {
            id: "r0".into(),
            parent_id: None,
            kind: "message".into(),
            raw: std::sync::Arc::new(json!({"type":"message","id":"r0","timestamp":"t","message":{"role":"toolResult","toolName":"read","content":[],"details":{"resolvedPath":"/cwd/b.txt"}}})),
        });
        let result = prune_stale_file_mentions(&mut entries, &resolve);
        assert_eq!(result.changed, vec!["m0"]);

        // 이미 가지친 것은 다시 건드리지 않는다.
        let mut entries = vec![
            mention("m0", vec![json!({"path": "a.txt", "content": "already", "pruned": true})]),
            mention("m1", vec![json!({"path": "a.txt", "content": "NEW"})]),
        ];
        let result = prune_stale_file_mentions(&mut entries, &resolve);
        assert!(result.changed.is_empty());
        assert_eq!(entries[0].raw["message"]["files"][0]["content"], "already");
    }

    #[test]
    fn 휘발_컨텍스트와_유지보수_알림은_최신_것만_남긴다() {
        let custom = |id: &str, t: &str, content: &str| SessionEntry {
            id: id.into(),
            parent_id: None,
            kind: "custom_message".into(),
            raw: std::sync::Arc::new(json!({"type":"custom_message","id":id,"timestamp":"t","customType":t,"content":content,"display":false})),
        };
        let mut entries = vec![custom("one", "volatile-project-context", "old tree"), custom("two", "volatile-project-context", "new tree")];
        let result = prune_superseded_volatile_project_context(&mut entries);
        assert_eq!(result.changed, vec!["one"]);
        assert_eq!(entries[0].raw["content"], SUPERSEDED_VOLATILE_CONTEXT_NOTICE);
        assert_eq!(entries[1].raw["content"], "new tree");

        let mut entries = vec![
            custom("one", "todo-write-error-reminder", "old"),
            custom("two", "goal-reminder", "ordinary context"),
            custom("three", "todo-write-error-reminder", "new"),
        ];
        let result = prune_superseded_maintenance_reminders(&mut entries);
        assert_eq!(result.changed, vec!["one"]);
        assert_eq!(entries[0].raw["content"], SUPERSEDED_VOLATILE_CONTEXT_NOTICE);
        assert_eq!(entries[1].raw["content"], "ordinary context");

        // 알려지지 않은 종류는 건드리지 않는다.
        let mut entries = vec![custom("one", "goal-continuation", "continue first"), custom("two", "goal-continuation", "continue second")];
        let result = prune_superseded_maintenance_reminders(&mut entries);
        assert!(result.changed.is_empty());
    }
}

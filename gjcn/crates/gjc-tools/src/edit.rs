//! edit 도구. 모드는 원본 `edit.mode` 해석(`crate::edit_mode`)이 정한다. 설명·스키마·와이어 이름은 호출 시점의 모드를 따른다.
//! - `hashline`(기본, 원본 `DEFAULT_EDIT_MODE`): `{_i?, input, path?}`. 패치 언어 구현은 `crate::hashline`.
//! - `replace`: `{path, edits:[{old_text,new_text,all?}]}`.
//! - `patch`: `{path, edits:[{op?,rename?,diff?}]}`, `apply_patch`: `{input}`. 실행은 `crate::edit_patch`.
//! - `vim`: 해석은 되지만 실행은 미구현이다.
//!
//! replace 모드는 정확 일치 → fuzzy(`fuzzy.rs`) 순서로 찾고, 여러 edit는 메모리에서 순차 적용한 뒤 한 번에
//! 원자적으로 기록한다(하나라도 실패하면 파일은 그대로). BOM과 원래 줄바꿈(CRLF)은 복원한다.

use std::sync::Arc;

use futures::future::BoxFuture;
use gjc_core::{AgentTool, Concurrency, MatcherEntry, ToolContext, ToolError, ToolResult, UserContentBlock};
use gjc_hot::find;
use serde_json::{Value, json};
use similar::{ChangeTag, TextDiff};

use crate::edit_patch::{PatchEntry, PatchEnv, execute_apply_patch, execute_patch_entries};
pub use crate::edit_mode::EditMode;
use crate::edit_mode::{EditModeContext, EditSettings};
use crate::fuzzy::{DEFAULT_FUZZY_THRESHOLD, FuzzyMatch, MAX_RECORDED_MATCHES, MatchOutcome, adjust_indentation, find_match};
use crate::local::{enforce_plan_write, resolve_plan_path};
use crate::write::atomic_write;
use crate::{join_err, req_str};

const REPLACE_DESCRIPTION: &str = include_str!("../prompts/edit.md");
const HASHLINE_DESCRIPTION: &str = include_str!("../prompts/edit_hashline.md");
const PATCH_DESCRIPTION: &str = include_str!("../prompts/edit_patch.md");
const APPLY_PATCH_DESCRIPTION: &str = include_str!("../prompts/edit_apply_patch.md");
const APPLY_PATCH_GRAMMAR: &str = include_str!("../prompts/apply_patch.lark");
const HASHLINE_GRAMMAR: &str = include_str!("../prompts/hashline.lark");
/// 원본 `MAX_EDIT_FILE_BYTES`.
const MAX_EDIT_FILE_BYTES: u64 = 8 * 1024 * 1024;
const DIFF_CONTEXT_LINES: usize = 4;

/// 모드를 지정해 edit 도구를 만든다(해석을 거치지 않고 고정).
pub fn edit_tool(mode: EditMode) -> EditTool {
    EditTool { mode_override: Some(mode), ..EditTool::default() }
}

/// `edit` 도구.
#[derive(Debug, Clone)]
pub struct EditTool {
    /// 모드 해석에 쓰는 세션 상태(설정·현재 모델). 읽기·검색·쓰기 도구와 함께 쥔다.
    pub ctx: Arc<EditModeContext>,
    mode_override: Option<EditMode>,
    /// `edit.fuzzyMatch`(기본 true).
    pub fuzzy: bool,
    /// `edit.fuzzyThreshold`(기본 0.95).
    pub fuzzy_threshold: f64,
}

impl Default for EditTool {
    fn default() -> Self {
        Self { ctx: Arc::new(EditModeContext::default()), mode_override: None, fuzzy: true, fuzzy_threshold: DEFAULT_FUZZY_THRESHOLD }
    }
}

/// JS `Number.parseFloat`: 앞 공백을 걷고 가장 긴 십진 접두를 읽는다(없으면 `None`).
fn js_parse_float(raw: &str) -> Option<f64> {
    let t = crate::hashline::js_trim_start(raw);
    let bytes = t.as_bytes();
    let mut end = 0;
    let mut best = None;
    while end < bytes.len() {
        end += 1;
        if !t.is_char_boundary(end) {
            continue;
        }
        let part = &t[..end];
        if part.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.' | b'e' | b'E')) && let Ok(v) = part.parse::<f64>() {
            best = Some(v);
        }
    }
    best
}

/// 원본 `resolveAllowFuzzy`·`resolveFuzzyThreshold`: `PI_EDIT_FUZZY`·`PI_EDIT_FUZZY_THRESHOLD` 환경 변수가 설정보다 앞선다.
fn fuzzy_from_env(settings: &EditSettings) -> Result<(bool, f64), String> {
    let raw = std::env::var("PI_EDIT_FUZZY").unwrap_or_else(|_| "auto".into());
    let fuzzy = match raw.as_str() {
        "true" | "1" => true,
        "false" | "0" => false,
        "auto" => settings.fuzzy_match,
        other => return Err(format!("Invalid PI_EDIT_FUZZY: {other}")),
    };
    let raw = std::env::var("PI_EDIT_FUZZY_THRESHOLD").unwrap_or_else(|_| "auto".into());
    let threshold = if raw == "auto" {
        settings.fuzzy_threshold
    } else {
        match js_parse_float(&raw) {
            Some(t) if (0.0..=1.0).contains(&t) => t,
            _ => return Err(format!("Invalid PI_EDIT_FUZZY_THRESHOLD: {raw}")),
        }
    };
    Ok((fuzzy, threshold))
}

impl EditTool {
    /// 공유 세션 상태로 만든다. 무효 환경 변수(`GJC_EDIT_VARIANT`·`PI_EDIT_FUZZY*`)는 원본 생성자처럼 여기서 실패한다.
    pub fn with_context(ctx: Arc<EditModeContext>) -> Result<Self, String> {
        crate::edit_mode::resolve_forced_env_edit_mode()?;
        let (fuzzy, fuzzy_threshold) = fuzzy_from_env(&ctx.settings())?;
        Ok(Self { ctx, mode_override: None, fuzzy, fuzzy_threshold })
    }

    /// 지금 적용되는 모드.
    pub fn mode(&self) -> EditMode {
        self.mode_override.unwrap_or_else(|| self.ctx.mode_or_default())
    }
}

struct Edit {
    old: String,
    new: String,
    all: bool,
}

pub(crate) fn normalize_to_lf(s: &str) -> String {
    if !s.contains('\r') {
        return s.to_string();
    }
    s.replace("\r\n", "\n").replace('\r', "\n")
}

/// 첫 줄바꿈이 CRLF인지.
pub(crate) fn first_newline_is_crlf(s: &str) -> bool {
    let b = s.as_bytes();
    match find(b, b"\n") {
        Some(p) => p > 0 && b.get(p - 1) == Some(&b'\r'),
        None => false,
    }
}

fn occurrence_error(n: usize, previews: &[String]) -> String {
    let more = if n > MAX_RECORDED_MATCHES { format!(" (showing first {MAX_RECORDED_MATCHES} of {n})") } else { String::new() };
    format!("Found {n} occurrences{more}:\n\n{}\n\nAdd more context lines to disambiguate.", previews.join("\n\n"))
}

fn first_different_line<'a>(old: &[&'a str], new: &[&'a str]) -> (&'a str, &'a str) {
    let max = old.len().max(new.len());
    for i in 0..max {
        let o = old.get(i).copied().unwrap_or("");
        let n = new.get(i).copied().unwrap_or("");
        if o != n {
            return (o, n);
        }
    }
    (old.first().copied().unwrap_or(""), new.first().copied().unwrap_or(""))
}

/// 원본 `EditMatchError.formatMessage`.
fn match_error_message(path: &str, search: &str, closest: Option<&FuzzyMatch>, fuzzy: bool, threshold: f64, fuzzy_matches: Option<usize>) -> String {
    let Some(closest) = closest else {
        return if fuzzy {
            format!("Could not find a close enough match in {path}.")
        } else {
            format!("Could not find the exact text in {path}. The old text must match exactly including all whitespace and newlines.")
        };
    };
    let similarity = (closest.confidence * 100.0).round() as i64;
    let search_lines: Vec<&str> = search.split('\n').collect();
    let actual_lines: Vec<&str> = closest.actual_text.split('\n').collect();
    let (old_line, new_line) = first_different_line(&search_lines, &actual_lines);
    let threshold_percent = (threshold * 100.0).round() as i64;
    let hint = if fuzzy {
        match fuzzy_matches {
            Some(n) if n > 1 => format!("Found {n} high-confidence matches. Provide more context to make it unique."),
            _ => format!("Closest match was below the {threshold_percent}% similarity threshold."),
        }
    } else {
        "Fuzzy matching is disabled. Enable 'Edit fuzzy match' in settings to accept high-confidence matches.".to_string()
    };
    [
        if fuzzy { format!("Could not find a close enough match in {path}.") } else { format!("Could not find the exact text in {path}.") },
        String::new(),
        format!("Closest match ({similarity}% similar) at line {}:", closest.start_line),
        format!("  - {old_line}"),
        format!("  + {new_line}"),
        hint,
    ]
    .join("\n")
}

enum Replaced {
    Done(String, usize),
    NoMatch(MatchOutcome),
}

fn splice(content: &str, start: usize, len: usize, with: &str) -> String {
    let head = content.get(..start).unwrap_or("");
    let tail = content.get(start + len..).unwrap_or("");
    let mut out = String::with_capacity(head.len() + with.len() + tail.len());
    out.push_str(head);
    out.push_str(with);
    out.push_str(tail);
    out
}

/// 원본 `replaceText`. 정확 일치 다중이면(단일 모드) 오류 문자열.
fn replace_text(content: &str, old: &str, new: &str, all: bool, fuzzy: bool, threshold: f64) -> Result<Replaced, String> {
    if all {
        let exact = content.matches(old).count();
        if exact > 0 {
            return Ok(Replaced::Done(content.replace(old, new), exact));
        }
        let mut cur = content.to_string();
        let mut count = 0usize;
        let cap = content.split('\n').count() + 1;
        while count < cap {
            let o = find_match(&cur, old, fuzzy, threshold);
            let use_closest = fuzzy && o.closest.as_ref().is_some_and(|c| c.confidence >= threshold) && o.fuzzy_matches.is_none_or(|n| n <= 1);
            let m = o.matched.or(if use_closest { o.closest } else { None });
            let Some(m) = m else { break };
            let adjusted = adjust_indentation(old, &m.actual_text, new);
            if adjusted == m.actual_text {
                break;
            }
            cur = splice(&cur, m.start_index, m.actual_text.len(), &adjusted);
            count += 1;
        }
        if count == 0 {
            return Ok(Replaced::NoMatch(find_match(content, old, fuzzy, threshold)));
        }
        return Ok(Replaced::Done(cur, count));
    }
    let mut o = find_match(content, old, fuzzy, threshold);
    if let Some(n) = o.occurrences.filter(|n| *n > 1) {
        return Err(occurrence_error(n, &o.occurrence_previews));
    }
    let matched = o.matched.take();
    let Some(m) = matched else { return Ok(Replaced::NoMatch(o)) };
    let adjusted = adjust_indentation(old, &m.actual_text, new);
    Ok(Replaced::Done(splice(content, m.start_index, m.actual_text.len(), &adjusted), 1))
}

/// 모든 edit를 순차 적용한다. 성공하면 `(최종 내용, 편집별 결과 문구)`.
fn apply_edits(path: &str, content: &str, edits: &[Edit], fuzzy: bool, threshold: f64) -> Result<(String, Vec<String>), String> {
    let mut cur = content.to_string();
    let mut texts = Vec::with_capacity(edits.len());
    for e in edits {
        match replace_text(&cur, &e.old, &e.new, e.all, fuzzy, threshold)? {
            Replaced::NoMatch(o) => return Err(match_error_message(path, &e.old, o.closest.as_ref(), fuzzy, threshold, o.fuzzy_matches)),
            Replaced::Done(next, count) => {
                if next == cur {
                    return Err(format!("Edits to {path} resulted in no changes being made."));
                }
                cur = next;
                texts.push(if count > 1 { format!("Successfully replaced {count} occurrences in {path}.") } else { format!("Successfully replaced text in {path}.") });
            }
        }
    }
    Ok((cur, texts))
}

/// 원본 `generateDiffString`: `{+|-| }{줄번호}|{내용}` 형식, 생략은 `...`.
/// 두 번째 값은 새 파일 기준 첫 변경 줄.
pub(crate) fn generate_diff_string(old: &str, new: &str, context_lines: usize) -> (String, Option<usize>) {
    let diff = TextDiff::from_lines(old, new);
    let mut parts: Vec<(ChangeTag, Vec<String>)> = Vec::new();
    for change in diff.iter_all_changes() {
        let v = change.value();
        let line = v.strip_suffix('\n').unwrap_or(v).to_string();
        let tag = change.tag();
        if let Some(last) = parts.last_mut()
            && last.0 == tag
        {
            last.1.push(line);
            continue;
        }
        parts.push((tag, vec![line]));
    }
    let mut out: Vec<String> = Vec::new();
    let (mut old_n, mut new_n) = (1usize, 1usize);
    let mut last_was_change = false;
    let mut first_changed: Option<usize> = None;
    let ctx = context_lines;
    for (i, (tag, raw)) in parts.iter().enumerate() {
        if *tag != ChangeTag::Equal {
            first_changed.get_or_insert(new_n);
            for line in raw {
                if *tag == ChangeTag::Insert {
                    out.push(format!("+{new_n}|{line}"));
                    new_n += 1;
                } else {
                    out.push(format!("-{old_n}|{line}"));
                    old_n += 1;
                }
            }
            last_was_change = true;
            continue;
        }
        let next_is_change = parts.get(i + 1).is_some_and(|(t, _)| *t != ChangeTag::Equal);
        if last_was_change || next_is_change {
            let (mut leading_skip, mut middle_skip, mut trailing_skip) = (0usize, 0usize, 0usize);
            let shown: Vec<&String> = if last_was_change && next_is_change {
                if raw.len() > ctx * 2 {
                    middle_skip = raw.len() - ctx * 2;
                    raw.iter().take(ctx).chain(raw.iter().skip(raw.len() - ctx)).collect()
                } else {
                    raw.iter().collect()
                }
            } else if next_is_change {
                leading_skip = raw.len().saturating_sub(ctx);
                raw.iter().skip(leading_skip).collect()
            } else {
                trailing_skip = raw.len().saturating_sub(ctx);
                raw.iter().take(ctx).collect()
            };
            if leading_skip > 0 {
                out.push(format!(" {old_n}|..."));
                old_n += leading_skip;
                new_n += leading_skip;
            }
            let first_chunk = if middle_skip > 0 { ctx } else { shown.len() };
            for line in shown.iter().take(first_chunk) {
                out.push(format!(" {old_n}|{line}"));
                old_n += 1;
                new_n += 1;
            }
            if middle_skip > 0 {
                out.push(format!(" {old_n}|..."));
                old_n += middle_skip;
                new_n += middle_skip;
                for line in shown.iter().skip(first_chunk) {
                    out.push(format!(" {old_n}|{line}"));
                    old_n += 1;
                    new_n += 1;
                }
            }
            if trailing_skip > 0 {
                out.push(format!(" {old_n}|..."));
                old_n += trailing_skip;
                new_n += trailing_skip;
            }
        } else {
            old_n += raw.len();
            new_n += raw.len();
        }
        last_was_change = false;
    }
    (out.join("\n"), first_changed)
}

fn parse_edits(args: &Value) -> Result<Vec<Edit>, ToolError> {
    let arr = match args.get("edits") {
        Some(Value::Array(a)) => a,
        _ => return Err(ToolError::new("Invalid arguments: `edits` must be an array")),
    };
    let mut out = Vec::with_capacity(arr.len());
    for (i, e) in arr.iter().enumerate() {
        let get = |k: &str| -> Result<String, ToolError> {
            match e.get(k) {
                Some(Value::String(s)) => Ok(s.clone()),
                _ => Err(ToolError::new(format!("Invalid arguments: edits[{i}].{k} must be a string"))),
            }
        };
        out.push(Edit { old: get("old_text")?, new: get("new_text")?, all: e.get("all").and_then(Value::as_bool).unwrap_or(false) });
    }
    Ok(out)
}

fn run_edit(cwd: &std::path::Path, scope: Option<&gjc_core::SessionScope>, path_arg: &str, edits: &[Edit], fuzzy: bool, threshold: f64) -> Result<ToolResult, ToolError> {
    let multi = edits.len() > 1;
    // 복수 edit의 실패는 원본처럼 `Error editing {path}: …` 본문의 isError 결과로 돌려준다.
    let fail = |msg: String| -> Result<ToolResult, ToolError> {
        if multi {
            Ok(ToolResult {
                content: vec![UserContentBlock::text(format!("Error editing {path_arg}: {msg}"))],
                details: Some(json!({ "diff": "", "path": path_arg })),
                is_error: true,
                body_truncation_footer: None,
            })
        } else {
            Err(ToolError::new(msg))
        }
    };
    if edits.is_empty() {
        return Err(ToolError::new("edits must not be empty."));
    }
    // 원본 `executeReplace*`: 계획 모드 쓰기 가드가 먼저다(복수 edit의 실패는 `Error editing` 본문으로 간다).
    if let Err(e) = enforce_plan_write(cwd, scope, path_arg) {
        return fail(e.0);
    }
    if edits.iter().any(|e| e.old.is_empty()) {
        return fail("old_text must not be empty.".to_string());
    }
    let abs = resolve_plan_path(cwd, scope, path_arg)?;
    let meta = match std::fs::metadata(&abs) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return fail(format!("File not found: {path_arg}")),
        Err(e) => return fail(format!("Cannot read {path_arg}: {e}")),
    };
    if meta.is_dir() {
        return fail(format!("Cannot edit {path_arg}: path is a directory."));
    }
    if meta.len() > MAX_EDIT_FILE_BYTES {
        return fail(format!("File too large to edit safely: {path_arg} is {} bytes (limit {MAX_EDIT_FILE_BYTES}).", meta.len()));
    }
    let bytes = match std::fs::read(&abs) {
        Ok(b) => b,
        Err(e) => return fail(format!("Cannot read {path_arg}: {e}")),
    };
    let raw_content = match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(_) => return fail(format!("Cannot edit {path_arg}: file is not valid UTF-8.")),
    };
    let (bom, content) = match raw_content.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", raw_content.as_str()),
    };
    let crlf = first_newline_is_crlf(content);
    let original = normalize_to_lf(content);
    let normalized_edits: Vec<Edit> = edits.iter().map(|e| Edit { old: normalize_to_lf(&e.old), new: normalize_to_lf(&e.new), all: e.all }).collect();
    let (updated, texts) = match apply_edits(path_arg, &original, &normalized_edits, fuzzy, threshold) {
        Ok(r) => r,
        Err(msg) => return fail(msg),
    };
    let mut final_content = String::with_capacity(bom.len() + updated.len() + 16);
    final_content.push_str(bom);
    if crlf {
        final_content.push_str(&updated.replace('\n', "\r\n"));
    } else {
        final_content.push_str(&updated);
    }
    if let Err(e) = atomic_write(&abs, final_content.as_bytes()) {
        return fail(e.0);
    }
    let (diff, first_changed) = generate_diff_string(&original, &updated, DIFF_CONTEXT_LINES);
    Ok(ToolResult::text(texts.join("\n")).with_details(json!({
        "diff": diff,
        "path": abs.to_string_lossy(),
        "firstChangedLine": first_changed,
        "oldText": raw_content,
        "newText": final_content,
    })))
}

fn parse_patch_entries(args: &Value) -> Result<Vec<PatchEntry>, ToolError> {
    let path = req_str(args, "path")?;
    let arr = match args.get("edits") {
        Some(Value::Array(a)) => a,
        _ => return Err(ToolError::new("Invalid arguments: `edits` must be an array")),
    };
    let opt = |e: &Value, k: &str| e.get(k).and_then(Value::as_str).map(str::to_string);
    Ok(arr.iter().map(|e| PatchEntry { path: path.to_string(), op: opt(e, "op"), rename: opt(e, "rename"), diff: opt(e, "diff") }).collect())
}

fn replace_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "_i": { "type": "string" },
            "path": { "type": "string", "description": "file path" },
            "edits": {
                "type": "array",
                "minItems": 1,
                "description": "replacements",
                "items": {
                    "type": "object",
                    "properties": {
                        "old_text": { "type": "string", "description": "text to find" },
                        "new_text": { "type": "string", "description": "replacement text" },
                        "all": { "type": "boolean", "description": "replace all occurrences" }
                    },
                    "required": ["old_text", "new_text"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["path", "edits"],
        "additionalProperties": false
    })
}

fn patch_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "_i": { "type": "string" },
            "path": { "type": "string", "description": "file path" },
            "edits": {
                "type": "array",
                "minItems": 1,
                "description": "patch operations",
                "items": {
                    "type": "object",
                    "properties": {
                        "op": { "type": "string", "enum": ["create", "delete", "update"], "description": "operation (default update)" },
                        "rename": { "type": "string", "description": "new path for move" },
                        "diff": { "type": "string", "description": "diff hunks or full content for create" }
                    },
                    "required": [],
                    "additionalProperties": false
                }
            }
        },
        "required": ["path", "edits"],
        "additionalProperties": false
    })
}

fn apply_patch_schema() -> Value {
    json!({"type": "object", "properties": {"_i": {"type": "string"}, "input": {"type": "string", "description": "apply_patch envelope"}}, "required": ["input"], "additionalProperties": false})
}

/// 원본 `addedPatchDigest`: diff 본문에서 `+` 줄(`+++ ` 머리 제외)만 접두 없이 잇는다.
fn added_patch_digest(diff: &str) -> Option<String> {
    let added: Vec<&str> = diff.split('\n').filter(|line| line.starts_with('+') && !line.starts_with("+++ ")).map(|line| &line[1..]).collect();
    (!added.is_empty()).then(|| added.join("\n"))
}

/// 같은 경로의 조각은 줄바꿈으로 이어 한 항목으로 둔다(원본 `add`; 경로가 비었거나 조각이 없으면 건너뛴다).
fn add_matcher_digest(entries: &mut Vec<MatcherEntry>, path: &str, digest: Option<String>) {
    let Some(digest) = digest else { return };
    if path.is_empty() {
        return;
    }
    match entries.iter_mut().find(|e| e.path == path) {
        Some(entry) => {
            entry.digest.push('\n');
            entry.digest.push_str(&digest);
        }
        None => entries.push(MatcherEntry { path: path.to_string(), digest }),
    }
}

/// 원본 `patchEditEntrySchema`(엄격 객체): `op`(create|delete|update)·`rename`·`diff`만, 있으면 문자열.
fn parse_patch_matcher_entry(entry: &Value) -> Option<(Option<&str>, Option<&str>, Option<&str>)> {
    let map = entry.as_object()?;
    if map.keys().any(|k| !matches!(k.as_str(), "op" | "rename" | "diff")) {
        return None;
    }
    let text = |key: &str| match map.get(key) {
        None => Some(None),
        Some(Value::String(s)) => Some(Some(s.as_str())),
        Some(_) => None,
    };
    let op = text("op")?;
    if op.is_some_and(|o| !matches!(o, "create" | "delete" | "update")) {
        return None;
    }
    Some((op, text("rename")?, text("diff")?))
}

fn matcher_entries_for(mode: EditMode, args: &Value, cwd: &std::path::Path) -> Option<Vec<MatcherEntry>> {
    let record = args.as_object()?;
    let mut entries: Vec<MatcherEntry> = Vec::new();
    match mode {
        EditMode::Replace => {
            let (path, edits) = (record.get("path")?.as_str()?, record.get("edits")?.as_array()?);
            for entry in edits {
                let entry = entry.as_object()?;
                let text = match entry.get("new_text") {
                    None => None,
                    Some(Value::String(s)) => Some(s.clone()),
                    Some(_) => return None,
                };
                add_matcher_digest(&mut entries, path, text);
            }
        }
        EditMode::Patch => {
            let (path, edits) = (record.get("path")?.as_str()?, record.get("edits")?.as_array()?);
            for entry in edits {
                let (op, rename, diff) = parse_patch_matcher_entry(entry)?;
                let Some(diff) = diff else { continue };
                if op == Some("delete") {
                    continue;
                }
                let digest = if op == Some("create") { Some(crate::patch::diff_parse::normalize_create_content(diff)) } else { added_patch_digest(diff) };
                add_matcher_digest(&mut entries, rename.unwrap_or(path), digest);
            }
        }
        EditMode::Hashline => {
            let input = record.get("input")?.as_str()?;
            let path = match record.get("path") {
                None => None,
                Some(Value::String(s)) => Some(s.as_str()),
                Some(_) => return None,
            };
            for section in crate::hashline::input::split_hashline_inputs(input, Some(cwd), path).ok()? {
                // 아직 스트리밍 중인 구역(앵커 없는 끝 연산 등)은 파싱되지 않아 아무것도 더하지 않는다. 앞선 완결 구역의 항목은 남는다.
                let Ok(edits) = crate::hashline::parser::parse_hashline(&section.diff) else { continue };
                let inserted: Vec<String> = edits
                    .into_iter()
                    .filter_map(|edit| match edit {
                        crate::hashline::HashlineEdit::Insert { text, .. } => Some(text),
                        crate::hashline::HashlineEdit::Delete { .. } => None,
                    })
                    .collect();
                if !inserted.is_empty() {
                    add_matcher_digest(&mut entries, &section.path, Some(inserted.join("\n")));
                }
            }
        }
        EditMode::ApplyPatch => {
            let input = record.get("input")?.as_str()?;
            // 완결한 봉투가 아니면(오류·빈 봉투) 스트리밍 미리보기 항목으로 대신한다(원본 `expandApplyPatchToPreviewEntries`).
            let parsed = match crate::patch::envelope::parse_apply_patch(input) {
                Ok(list) if !list.is_empty() => list,
                _ => crate::patch::envelope::parse_apply_patch_streaming(input),
            };
            for entry in parsed {
                use crate::patch::envelope::Operation;
                let Some(diff) = entry.diff.as_deref() else { continue };
                if entry.op == Operation::Delete {
                    continue;
                }
                // 봉투 파서가 이미 Add File 접두를 벗겼다.
                let digest = if entry.op == Operation::Create { Some(diff.to_string()) } else { added_patch_digest(diff) };
                add_matcher_digest(&mut entries, entry.rename.as_deref().unwrap_or(&entry.path), digest);
            }
        }
        EditMode::Vim => return None,
    }
    (!entries.is_empty()).then_some(entries)
}

fn grammar(definition: &'static str) -> Value {
    json!({"syntax": "lark", "definition": definition})
}

impl AgentTool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn description(&self) -> &str {
        match self.mode() {
            // vim은 실행 미구현이라 설명은 기본 모드(hashline)를 쓴다.
            EditMode::Hashline | EditMode::Vim => HASHLINE_DESCRIPTION,
            EditMode::Replace => REPLACE_DESCRIPTION.trim_end(),
            EditMode::Patch => PATCH_DESCRIPTION.trim_end(),
            EditMode::ApplyPatch => APPLY_PATCH_DESCRIPTION.trim_end(),
        }
    }

    fn parameters(&self) -> Value {
        match self.mode() {
            EditMode::Hashline | EditMode::Vim => {
                json!({"type": "object", "properties": {"_i": {"type": "string"}, "input": {"type": "string"}, "path": {"type": "string"}}, "required": ["input"], "additionalProperties": true})
            }
            EditMode::Replace => replace_schema(),
            EditMode::Patch => patch_schema(),
            EditMode::ApplyPatch => apply_patch_schema(),
        }
    }

    /// 원본 `customWireName`: apply_patch 모드에서만 모델에 `apply_patch`로 보인다.
    fn custom_wire_name(&self) -> Option<&str> {
        (self.mode() == EditMode::ApplyPatch).then_some("apply_patch")
    }

    /// 원본 `customFormat`: apply_patch·hashline 모드의 lark 문법.
    fn custom_format(&self) -> Option<Value> {
        match self.mode() {
            EditMode::ApplyPatch => Some(grammar(APPLY_PATCH_GRAMMAR)),
            EditMode::Hashline => Some(grammar(HASHLINE_GRAMMAR)),
            _ => None,
        }
    }

    fn concurrency(&self) -> Concurrency {
        Concurrency::Exclusive
    }

    /// 원본 `EditTool.matcherDigest`: 항목별 소스 조각을 줄바꿈으로 이은 것(비면 `None`).
    fn matcher_digest(&self, args: &Value, cwd: &std::path::Path) -> Option<String> {
        let digest = self.matcher_entries(args, cwd)?.into_iter().map(|e| e.digest).filter(|d| !d.is_empty()).collect::<Vec<_>>().join("\n");
        (!digest.is_empty()).then_some(digest)
    }

    /// 원본 `EditTool.matcherEntries`: 모드별로 호출이 파일에 새로 넣는 소스를 경로별로 모은다. 스트리밍 도중의 미완·오형 인자는 `None`.
    fn matcher_entries(&self, args: &Value, cwd: &std::path::Path) -> Option<Vec<MatcherEntry>> {
        matcher_entries_for(self.mode(), args, cwd)
    }

    fn execute<'a>(&'a self, _tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            let mode = self.mode();
            let cwd = ctx.cwd.clone();
            let scope = ctx.scope.clone();
            let (fuzzy, threshold) = (self.fuzzy, self.fuzzy_threshold);
            match mode {
                EditMode::Hashline => {
                    let input = req_str(&args, "input")?.to_string();
                    let path = args.get("path").and_then(Value::as_str).map(str::to_string);
                    tokio::task::spawn_blocking(move || crate::hashline::exec::execute_hashline(&cwd, scope.as_deref(), &input, path.as_deref())).await.map_err(join_err)?
                }
                EditMode::Replace => {
                    let path = req_str(&args, "path")?.to_string();
                    let edits = parse_edits(&args)?;
                    tokio::task::spawn_blocking(move || run_edit(&cwd, scope.as_deref(), &path, &edits, fuzzy, threshold)).await.map_err(join_err)?
                }
                EditMode::ApplyPatch => {
                    let input = req_str(&args, "input")?.to_string();
                    tokio::task::spawn_blocking(move || execute_apply_patch(&PatchEnv { cwd: &cwd, scope: scope.as_deref(), fuzzy, threshold }, &input)).await.map_err(join_err)?
                }
                EditMode::Patch => {
                    let path = req_str(&args, "path")?.to_string();
                    let entries = parse_patch_entries(&args)?;
                    tokio::task::spawn_blocking(move || execute_patch_entries(&PatchEnv { cwd: &cwd, scope: scope.as_deref(), fuzzy, threshold }, &path, &entries)).await.map_err(join_err)?
                }
                EditMode::Vim => Err(ToolError::new("edit mode \"vim\" is not implemented in gjcn; set edit.mode to hashline, replace, patch, or apply_patch.")),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    async fn run(dir: &Path, args: Value) -> Result<ToolResult, ToolError> {
        edit_tool(EditMode::Replace).execute("t", args, ToolContext::new(dir)).await
    }

    fn write(dir: &Path, name: &str, content: &str) {
        std::fs::write(dir.join(name), content).unwrap();
    }

    fn read(dir: &Path, name: &str) -> String {
        std::fs::read_to_string(dir.join(name)).unwrap()
    }

    #[tokio::test]
    async fn exact_replacement_reports_diff() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "f.txt", "one\ntwo\nthree\n");
        let r = run(d.path(), json!({"path": "f.txt", "edits": [{"old_text": "two", "new_text": "2"}]})).await.unwrap();
        assert_eq!(r.joined_text(), "Successfully replaced text in f.txt.");
        assert_eq!(read(d.path(), "f.txt"), "one\n2\nthree\n");
        let details = r.details.unwrap();
        assert_eq!(details["firstChangedLine"], 2);
        let diff = details["diff"].as_str().unwrap();
        assert!(diff.contains("-2|two") && diff.contains("+2|2"), "{diff}");
    }

    #[tokio::test]
    async fn fuzzy_whitespace_match_applies_with_indentation_shift() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "f.rs", "fn a() {\n    let  x = 1;\n    foo();\n}\n");
        // 공백 개수가 다르고 들여쓰기가 없는 old_text도 fuzzy로 일치해야 한다.
        let r = run(d.path(), json!({"path": "f.rs", "edits": [{"old_text": "let x = 1;\nfoo();", "new_text": "let x = 2;\nbar();"}]})).await.unwrap();
        assert!(!r.is_error);
        assert_eq!(read(d.path(), "f.rs"), "fn a() {\n    let x = 2;\n    bar();\n}\n");
    }

    #[tokio::test]
    async fn multiple_exact_matches_are_rejected_with_previews() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "f.txt", "x\nfoo\ny\nfoo\n");
        let e = run(d.path(), json!({"path": "f.txt", "edits": [{"old_text": "foo", "new_text": "bar"}]})).await.unwrap_err();
        assert!(e.0.starts_with("Found 2 occurrences:\n\n"), "{e}");
        assert!(e.0.ends_with("Add more context lines to disambiguate."), "{e}");
        assert_eq!(read(d.path(), "f.txt"), "x\nfoo\ny\nfoo\n");
    }

    #[tokio::test]
    async fn all_flag_replaces_every_occurrence() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "f.txt", "foo foo\nfoo\n");
        let r = run(d.path(), json!({"path": "f.txt", "edits": [{"old_text": "foo", "new_text": "b", "all": true}]})).await.unwrap();
        assert_eq!(r.joined_text(), "Successfully replaced 3 occurrences in f.txt.");
        assert_eq!(read(d.path(), "f.txt"), "b b\nb\n");
    }

    #[tokio::test]
    async fn not_found_error_names_the_file() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "f.txt", "alpha\nbeta\n");
        let e = run(d.path(), json!({"path": "f.txt", "edits": [{"old_text": "zzzzzzzz\nyyyyyyyy", "new_text": "x"}]})).await.unwrap_err();
        assert!(e.0.starts_with("Could not find a close enough match in f.txt."), "{e}");
        let e = run(d.path(), json!({"path": "nope.txt", "edits": [{"old_text": "a", "new_text": "b"}]})).await.unwrap_err();
        assert_eq!(e.0, "File not found: nope.txt");
    }

    #[tokio::test]
    async fn failing_edit_leaves_file_untouched_atomically() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "f.txt", "a\nb\nc\n");
        let r = run(d.path(), json!({"path": "f.txt", "edits": [
            {"old_text": "a", "new_text": "A"},
            {"old_text": "does-not-exist-anywhere", "new_text": "x"}
        ]}))
        .await
        .unwrap();
        assert!(r.is_error);
        assert!(r.joined_text().starts_with("Error editing f.txt: Could not find"), "{}", r.joined_text());
        assert_eq!(read(d.path(), "f.txt"), "a\nb\nc\n");
    }

    #[tokio::test]
    async fn sequential_edits_see_previous_results() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "f.txt", "a\nb\n");
        let r = run(d.path(), json!({"path": "f.txt", "edits": [
            {"old_text": "a", "new_text": "b2"},
            {"old_text": "b2", "new_text": "c"}
        ]}))
        .await
        .unwrap();
        assert!(!r.is_error);
        assert_eq!(read(d.path(), "f.txt"), "c\nb\n");
    }

    #[tokio::test]
    async fn crlf_and_bom_are_preserved() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("f.txt"), "\u{feff}a\r\nb\r\nc\r\n").unwrap();
        run(d.path(), json!({"path": "f.txt", "edits": [{"old_text": "b\nc", "new_text": "B\nC\nD"}]})).await.unwrap();
        let bytes = std::fs::read(d.path().join("f.txt")).unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), "\u{feff}a\r\nB\r\nC\r\nD\r\n");
    }

    #[tokio::test]
    async fn no_change_and_empty_old_text_are_errors() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "f.txt", "a\n");
        let e = run(d.path(), json!({"path": "f.txt", "edits": [{"old_text": "a", "new_text": "a"}]})).await.unwrap_err();
        assert_eq!(e.0, "Edits to f.txt resulted in no changes being made.");
        let e = run(d.path(), json!({"path": "f.txt", "edits": [{"old_text": "", "new_text": "a"}]})).await.unwrap_err();
        assert_eq!(e.0, "old_text must not be empty.");
        let e = run(d.path(), json!({"path": "f.txt", "edits": []})).await.unwrap_err();
        assert_eq!(e.0, "edits must not be empty.");
    }

    #[tokio::test]
    async fn hashline_is_the_default_mode_with_original_schema() {
        let t = EditTool::default();
        assert_eq!(t.mode(), EditMode::Hashline);
        assert_eq!(t.parameters(), json!({"type": "object", "properties": {"_i": {"type": "string"}, "input": {"type": "string"}, "path": {"type": "string"}}, "required": ["input"], "additionalProperties": true}));
        assert!(t.description().starts_with("Your patch language is a compact, line-anchored edit format."));
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "f.txt", "a\nb\n");
        let anchor = format!("2{}", crate::hashline::compute_line_hash("b"));
        let r = t.execute("t", json!({"_i": "x", "input": format!("§f.txt\n≔{anchor}\nB")}), ToolContext::new(d.path())).await.unwrap();
        assert!(!r.is_error);
        assert_eq!(read(d.path(), "f.txt"), "a\nB\n");
        let e = t.execute("t", json!({}), ToolContext::new(d.path())).await.unwrap_err();
        assert_eq!(e.0, "Missing required parameter: input");
        assert_eq!(edit_tool(EditMode::Replace).mode(), EditMode::Replace);
    }

    #[test]
    fn 모드마다_설명_스키마_와이어_이름이_다르다() {
        let mut seen = std::collections::HashSet::new();
        for (mode, wire, grammar) in [(EditMode::Hashline, None, true), (EditMode::Replace, None, false), (EditMode::Patch, None, false), (EditMode::ApplyPatch, Some("apply_patch"), true)] {
            let t = edit_tool(mode);
            assert_eq!(t.custom_wire_name(), wire, "{mode:?}");
            assert_eq!(t.custom_format().is_some(), grammar, "{mode:?}");
            assert!(seen.insert(t.description().to_string()), "설명이 다른 모드와 같다: {mode:?}");
            assert!(!t.description().ends_with('\n'), "{mode:?}: 원본 렌더 결과는 끝 줄바꿈이 없다");
        }
        assert_eq!(edit_tool(EditMode::ApplyPatch).parameters(), json!({"type": "object", "properties": {"_i": {"type": "string"}, "input": {"type": "string", "description": "apply_patch envelope"}}, "required": ["input"], "additionalProperties": false}));
        let patch = edit_tool(EditMode::Patch).parameters();
        assert_eq!(patch["required"], json!(["path", "edits"]));
        assert_eq!(patch["properties"]["edits"]["items"]["properties"]["op"]["enum"], json!(["create", "delete", "update"]));
        let grammar = edit_tool(EditMode::ApplyPatch).custom_format().unwrap();
        assert_eq!(grammar["syntax"], "lark");
        assert!(grammar["definition"].as_str().unwrap().contains("*** Begin Patch"));
    }

    #[test]
    fn 모델이_바뀌면_같은_도구의_모드가_따라_바뀐다() {
        let ctx = EditModeContext::new(EditSettings::default(), Some("anthropic/claude-sonnet-4".into()));
        let t = EditTool::with_context(ctx.clone()).unwrap();
        assert_eq!(t.mode(), EditMode::Replace);
        assert_eq!(t.custom_wire_name(), None);
        ctx.set_model(Some("openai/gpt-5.4".into()));
        assert_eq!(t.mode(), EditMode::ApplyPatch);
        assert_eq!(t.custom_wire_name(), Some("apply_patch"));
        ctx.set_model(Some("zai/glm-4.6".into()));
        assert_eq!(t.mode(), EditMode::Hashline);
    }

    #[tokio::test]
    async fn apply_patch_모드는_봉투를_실행하고_patch_모드는_항목을_실행한다() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "f.txt", "a\nb\n");
        let r = edit_tool(EditMode::ApplyPatch).execute("t", json!({"input": "*** Begin Patch\n*** Update File: f.txt\n@@\n-b\n+B\n*** End Patch"}), ToolContext::new(d.path())).await.unwrap();
        assert_eq!(r.joined_text(), "Updated f.txt");
        assert_eq!(read(d.path(), "f.txt"), "a\nB\n");
        let r = edit_tool(EditMode::Patch).execute("t", json!({"path": "g.txt", "edits": [{"op": "create", "diff": "x"}]}), ToolContext::new(d.path())).await.unwrap();
        assert_eq!(r.joined_text(), "Created g.txt");
        let e = edit_tool(EditMode::Patch).execute("t", json!({"path": "g.txt"}), ToolContext::new(d.path())).await.unwrap_err();
        assert_eq!(e.0, "Invalid arguments: `edits` must be an array");
        let e = edit_tool(EditMode::Vim).execute("t", json!({}), ToolContext::new(d.path())).await.unwrap_err();
        assert!(e.0.contains("not implemented"), "{}", e.0);
    }

    #[test]
    fn diff_elides_distant_context() {
        let old: String = (1..=20).map(|i| format!("l{i}\n")).collect();
        let new = old.replace("l10\n", "X\n");
        let (diff, first) = generate_diff_string(&old, &new, 2);
        assert_eq!(first, Some(10));
        assert_eq!(diff, " 1|...\n 8|l8\n 9|l9\n-10|l10\n+10|X\n 11|l11\n 12|l12\n 13|...");
    }

    // ───────── TTSR 매처 훅(원본 `EditTool.matcherEntries`) ─────────

    fn entries(mode: EditMode, args: Value) -> Option<Vec<(String, String)>> {
        edit_tool(mode).matcher_entries(&args, Path::new("/w")).map(|v| v.into_iter().map(|e| (e.path, e.digest)).collect())
    }

    fn pair(path: &str, digest: &str) -> (String, String) {
        (path.to_string(), digest.to_string())
    }

    #[test]
    fn replace_모드는_new_text를_경로별로_잇고_오형_인자는_없음이다() {
        let args = json!({"path": "a.ts", "edits": [{"old_text": "x", "new_text": "one"}, {"old_text": "y", "new_text": "two"}]});
        assert_eq!(entries(EditMode::Replace, args.clone()), Some(vec![pair("a.ts", "one\ntwo")]));
        assert_eq!(edit_tool(EditMode::Replace).matcher_digest(&args, Path::new("/w")).as_deref(), Some("one\ntwo"));
        // new_text가 없는 항목은 건너뛰고, 문자열이 아니면 전체가 없음이다. 경로가 문자열이 아니거나 edits가 배열이 아니어도 없음.
        assert_eq!(entries(EditMode::Replace, json!({"path": "a.ts", "edits": [{"old_text": "x"}, {"new_text": "k"}]})), Some(vec![pair("a.ts", "k")]));
        assert_eq!(entries(EditMode::Replace, json!({"path": "a.ts", "edits": [{"new_text": 3}]})), None);
        assert_eq!(entries(EditMode::Replace, json!({"path": "a.ts", "edits": [1]})), None);
        assert_eq!(entries(EditMode::Replace, json!({"path": 1, "edits": []})), None);
        assert_eq!(entries(EditMode::Replace, json!({"path": "", "edits": [{"new_text": "k"}]})), None);
        assert_eq!(entries(EditMode::Replace, json!("x")), None);
    }

    #[test]
    fn patch_모드는_더해진_줄과_생성_본문을_뽑고_삭제는_뺀다() {
        let args = json!({"path": "a.ts", "edits": [
            {"op": "update", "diff": "--- a\n+++ b\n@@ -1,2 +1,2 @@\n-old\n+console.log(1)\n keep"},
            {"op": "create", "rename": "b.ts", "diff": "+first\n+second"},
            {"op": "delete", "diff": "+ignored"},
            {"diff": "-only removed"},
        ]});
        assert_eq!(entries(EditMode::Patch, args), Some(vec![pair("a.ts", "console.log(1)"), pair("b.ts", "first\nsecond")]));
        // 엄격 객체: 모르는 키·잘못된 op는 전체가 없음.
        assert_eq!(entries(EditMode::Patch, json!({"path": "a.ts", "edits": [{"diff": "+x", "extra": 1}]})), None);
        assert_eq!(entries(EditMode::Patch, json!({"path": "a.ts", "edits": [{"op": "merge", "diff": "+x"}]})), None);
    }

    #[test]
    fn hashline_모드는_삽입_본문만_구역별로_뽑는다() {
        let a = crate::hashline::compute_line_hash("a");
        let input = format!("§src/a.ts\n»1{a}\nconsole.log(1)\nlet x = 2\n");
        assert_eq!(entries(EditMode::Hashline, json!({"input": input})), Some(vec![pair("src/a.ts", "console.log(1)\nlet x = 2")]));
        // 머리가 없으면 `path`가 대신하고, 머리도 `path`도 없으면(오류) 없음이다.
        let bare = format!("»1{a}\nfoo()\n");
        assert_eq!(entries(EditMode::Hashline, json!({"input": bare, "path": "b.ts"})), Some(vec![pair("b.ts", "foo()")]));
        assert_eq!(entries(EditMode::Hashline, json!({"input": "nothing here"})), None);
        assert_eq!(entries(EditMode::Hashline, json!({"input": 5})), None);
        assert_eq!(entries(EditMode::Hashline, json!({"input": bare, "path": 5})), None);
        // 아직 스트리밍 중인 구역은 건너뛰고 앞의 완결 구역은 남는다.
        let partial = format!("§a.ts\n»1{a}\nok()\n§b.ts\n»\n");
        assert_eq!(entries(EditMode::Hashline, json!({"input": partial})), Some(vec![pair("a.ts", "ok()")]));
    }

    #[test]
    fn apply_patch_모드는_봉투를_풀어_추가_파일_본문과_더해진_줄을_뽑는다() {
        let input = "*** Begin Patch\n*** Add File: n.ts\n+console.log(1)\n+two\n*** Update File: u.ts\n*** Move to: v.ts\n@@\n-a\n+b\n*** Delete File: d.ts\n*** End Patch";
        assert_eq!(entries(EditMode::ApplyPatch, json!({"input": input})), Some(vec![pair("n.ts", "console.log(1)\ntwo\n"), pair("v.ts", "b")]));
        // 끝 표지가 아직 없는 스트리밍 입력은 미리보기 항목으로 대신한다.
        let streaming = "*** Begin Patch\n*** Add File: n.ts\n+console.log(1)";
        assert_eq!(entries(EditMode::ApplyPatch, json!({"input": streaming})), Some(vec![pair("n.ts", "console.log(1)\n")]));
        assert_eq!(entries(EditMode::ApplyPatch, json!({"input": "garbage"})), None);
    }

    #[test]
    fn vim_모드는_매처가_없다() {
        assert_eq!(entries(EditMode::Vim, json!({"input": "x"})), None);
    }
}

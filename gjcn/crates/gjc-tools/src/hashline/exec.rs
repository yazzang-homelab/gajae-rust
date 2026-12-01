//! hashline 편집 실행: 섹션 분할 → 파싱 → 검증·적용 → 기록 → 결과 문구. 원본 `hashline/execute.ts`.
//!
//! 원본의 스트리밍 미리보기, LSP 진단, 자동 생성 파일 가드, 계획 모드 가드, 읽기 스냅샷 캐시 기반 앵커 복구,
//! 노트북 편집은 이식하지 않았다(모듈 문서의 미구현 목록 참고).

use std::path::Path;

use gjc_core::{SessionScope, ToolError, ToolResult};
use serde_json::json;

use super::apply::{ApplyError, ApplyOptions, ApplyResult, apply_hashline_edits};
use super::input::{Section, split_hashline_inputs};
use super::parser::{ParseError, parse_hashline_with_warnings};
use super::{Cursor, HL_BODY_SEP, HashlineEdit, compute_line_hash, describe_anchor_examples, json_string, slice_utf16_prefix};
use crate::edit::{first_newline_is_crlf, generate_diff_string, normalize_to_lf};
use crate::local::{enforce_plan_write, resolve_plan_path};
use crate::write::atomic_write;

/// 원본 `MAX_EDIT_FILE_BYTES`.
const MAX_EDIT_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// 줄 번호만 준 참조에 대해 되돌려 주는 현재 앵커의 최대 개수.
const MISSING_HASH_ANCHOR_LIMIT: usize = 20;
/// 원본 `DEFAULT_MAX_COLUMN`(UTF-16 코드 유닛).
const MAX_COLUMN: usize = 1024;
const DIFF_CONTEXT_LINES: usize = 4;

fn tool_err(m: impl Into<String>) -> ToolError {
    // 원본 hashline 실행은 평범한 `Error`를 던진다(`hashline/execute.ts`·`parser.ts`·`anchors.ts`): 집계의 오류 이름이 `Error`다.
    ToolError::named("Error", m)
}

/// 원본 `escapeUntrustedContent`: `</untrusted-content>`(공백 변형 포함, 대소문자 무시)를 무력화한다.
fn escape_untrusted_content(s: &str) -> String {
    const TAG: &str = "</untrusted-content";
    let lower = s.to_ascii_lowercase();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < s.len() {
        let rest_lower = lower.get(i..).unwrap_or("");
        if rest_lower.starts_with(TAG) {
            let after = i + TAG.len();
            let tail = s.get(after..).unwrap_or("");
            let ws = tail.find(|c: char| !matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{c}')).unwrap_or(tail.len());
            if tail.get(ws..).is_some_and(|t| t.starts_with('>')) {
                out.push_str("&lt;/untrusted-content>");
                i = after + ws + 1;
                continue;
            }
        }
        let Some(c) = s.get(i..).and_then(|r| r.chars().next()) else { break };
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// 원본 `wrapUntrustedContent`.
pub fn wrap_untrusted_content(s: &str) -> String {
    format!("<untrusted-content>\n{}\n</untrusted-content>", escape_untrusted_content(s))
}

/// 원본 `formatFullAnchorRequirement`.
fn format_full_anchor_requirement(raw: Option<&str>) -> String {
    let suffix = raw.map_or("", super::js_trim);
    let is_hash = suffix.len() == 2 && suffix.bytes().all(|b| b.is_ascii_alphabetic());
    let hash_only_hint = if is_hash {
        format!(" It looks like you supplied only the hash suffix ({}). Copy the full anchor exactly as shown (for example, \"160{suffix}\").", json_string(suffix))
    } else {
        String::new()
    };
    let received = raw.map_or(String::new(), |r| format!(" Received {}.", json_string(r)));
    format!(
        "the full anchor exactly as shown by read/search output (line number + hash, for example {}){received}{hash_only_hint}",
        describe_anchor_examples("160")
    )
}

struct Source {
    exists: bool,
    raw: String,
}

fn read_source(abs: &Path, path_text: &str) -> Result<Source, ToolError> {
    match std::fs::metadata(abs) {
        Ok(m) => {
            if m.is_dir() {
                return Err(tool_err(format!("Cannot edit {path_text}: path is a directory.")));
            }
            if m.len() > MAX_EDIT_FILE_BYTES {
                return Err(tool_err(format!(
                    "File too large to edit safely: {path_text} is {} bytes (limit {MAX_EDIT_FILE_BYTES}). Editing loads and diffs the whole file on the main thread; make a more targeted change, split the file, or use a specialized tool.",
                    m.len()
                )));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Source { exists: false, raw: String::new() }),
        Err(e) => return Err(tool_err(format!("Cannot read {path_text}: {e}"))),
    }
    let bytes = std::fs::read(abs).map_err(|e| tool_err(format!("Cannot read {path_text}: {e}")))?;
    let raw = String::from_utf8(bytes).map_err(|_| tool_err(format!("Cannot edit {path_text}: file is not valid UTF-8.")))?;
    Ok(Source { exists: true, raw })
}

/// BOM을 떼고 LF로 정규화한 파일 줄들.
fn normalized_lines(raw: &str) -> Vec<String> {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    normalize_to_lf(text).split('\n').map(str::to_string).collect()
}

fn has_anchor_scoped_edit(edits: &[HashlineEdit]) -> bool {
    edits.iter().any(|e| match e {
        HashlineEdit::Delete { .. } => true,
        HashlineEdit::Insert { cursor, .. } => matches!(cursor, Cursor::BeforeAnchor(_) | Cursor::AfterAnchor(_)),
    })
}

fn truncate_line(text: &str) -> String {
    if text.encode_utf16().count() <= MAX_COLUMN { text.to_string() } else { format!("{}…", slice_utf16_prefix(text, MAX_COLUMN)) }
}

/// 줄 번호만 준 참조에 되돌려 주는 현재 앵커. 양 끝점은 항상 남기고 긴 구간은 가운데를 줄인다.
fn format_missing_hash_anchors(file_lines: &[String], start: usize, end: usize) -> Vec<String> {
    let fmt = |line: usize| {
        let text = line.checked_sub(1).and_then(|i| file_lines.get(i)).map_or("", String::as_str);
        format!("{line}{}{HL_BODY_SEP}{}", compute_line_hash(text), truncate_line(text))
    };
    let count = end - start + 1;
    if count <= MISSING_HASH_ANCHOR_LIMIT {
        return (0..count).map(|o| fmt(start + o)).collect();
    }
    let mut out: Vec<String> = (0..MISSING_HASH_ANCHOR_LIMIT - 1).map(|o| fmt(start + o)).collect();
    out.push("...".to_string());
    out.push(fmt(end));
    out
}

fn anchor_of(file_lines: &[String], line: usize) -> String {
    let text = line.checked_sub(1).and_then(|i| file_lines.get(i)).map_or("", String::as_str);
    format!("{line}{}", compute_line_hash(text))
}

/// 섹션 파싱. 줄 번호만 있는 연산에는 현재 앵커를 알려 주는 오류로 답한다(번호만으로는 절대 적용하지 않는다).
fn parse_section(diff: &str, abs: &Path, path_text: &str) -> Result<(Vec<HashlineEdit>, Vec<String>), ToolError> {
    let err = match parse_hashline_with_warnings(diff) {
        Ok(r) => return Ok(r),
        Err(e) => e,
    };
    match err {
        ParseError::Message(m) => Err(tool_err(m)),
        ParseError::MissingLine { hash, line_num: _, op_sigil, range_raw } => {
            if let Some((s, e)) = range_raw {
                return Err(tool_err(format!(
                    "Anchor \"{hash}\" lacks its line number. The range {s}..{e} is incomplete. Expected {} Re-read the target to get the full range. The edit was NOT applied.",
                    format_full_anchor_requirement(Some(&hash))
                )));
            }
            let source = read_source(abs, path_text)?;
            let file_lines = if source.exists { normalized_lines(&source.raw) } else { Vec::new() };
            let matches: Vec<usize> = file_lines.iter().enumerate().filter(|(_, l)| compute_line_hash(l) == hash).map(|(i, _)| i + 1).collect();
            if let [only] = matches.as_slice() {
                let suggestion = ParseError::MissingLine { hash, line_num: Some(*only), op_sigil, range_raw: None };
                return Err(tool_err(format!("{} The edit was NOT applied.", suggestion.message())));
            }
            let base = ParseError::MissingLine { hash: hash.clone(), line_num: None, op_sigil, range_raw: None }.message();
            Err(tool_err(format!(
                "{base} Expected {} The hash matches {} lines; re-read the target. The edit was NOT applied.",
                format_full_anchor_requirement(Some(&hash)),
                matches.len()
            )))
        }
        ParseError::MissingHash { message, start, end, op_sigil, range_raw } => {
            if let Some((s, e)) = range_raw {
                return Err(tool_err(format!("{message} The anchors are missing from the range {s}..{e}. Re-read the target to get the full range with hashes. The edit was NOT applied.")));
            }
            let source = read_source(abs, path_text)?;
            if !source.exists {
                return Err(tool_err(message));
            }
            let file_lines = normalized_lines(&source.raw);
            if end > file_lines.len() {
                return Err(tool_err(format!("{message}\nThe edit was NOT applied. Line {end} does not exist ({path_text} has {} lines).", file_lines.len())));
            }
            let anchors = format_missing_hash_anchors(&file_lines, start, end);
            let retry_range = if start == end { anchor_of(&file_lines, start) } else { format!("{}..{}", anchor_of(&file_lines, start), anchor_of(&file_lines, end)) };
            Err(tool_err(format!("{message}\nUse {op_sigil}{retry_range}\nThe edit was NOT applied. Current anchors for {path_text}:\n{}", anchors.join("\n"))))
        }
    }
}

fn apply_error(e: ApplyError) -> ToolError {
    match e {
        // 원본 `HashlineMismatchError`(`this.name = "HashlineMismatchError"`).
        ApplyError::Mismatch { .. } => ToolError::named("HashlineMismatchError", e.message()),
        ApplyError::Message(m) => tool_err(m),
    }
}

struct Applied {
    exists: bool,
    bom: &'static str,
    crlf: bool,
    original: String,
    result: ApplyResult,
    parse_warnings: Vec<String>,
}

/// 앞단 검사(파싱, 파일 읽기, 적용)를 쓰지 않고 수행한다.
fn compute_section(cwd: &Path, scope: Option<&SessionScope>, section: &Section) -> Result<(std::path::PathBuf, Applied), ToolError> {
    // 원본 `executeHashlineSingle`: 경로 풀이(계획 파일 돌리기) → 파싱 → 쓰기 가드 → 파일 읽기 차례다.
    let abs = resolve_plan_path(cwd, scope, &section.path)?;
    let (edits, parse_warnings) = parse_section(&section.diff, &abs, &section.path)?;
    enforce_plan_write(cwd, scope, &section.path)?;
    let source = read_source(&abs, &section.path)?;
    if !source.exists && has_anchor_scoped_edit(&edits) {
        return Err(tool_err(format!("File not found: {}", section.path)));
    }
    let (bom, text) = match source.raw.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", source.raw.as_str()),
    };
    let crlf = first_newline_is_crlf(text);
    let original = normalize_to_lf(text);
    let result = apply_hashline_edits(&original, &edits, ApplyOptions::default()).map_err(apply_error)?;
    Ok((abs, Applied { exists: source.exists, bom, crlf, original, result, parse_warnings }))
}

fn no_change_text(path: &str) -> String {
    format!("Edits to {path} resulted in no changes being made.")
}

/// 원본 `buildCompactHashlineDiffPreview`: diff의 줄 번호를 편집 후 기준의 새 앵커로 바꾼다.
fn compact_diff_preview(diff: &str) -> String {
    if diff.is_empty() {
        return String::new();
    }
    let (mut added, mut removed) = (0i64, 0i64);
    let formatted: Vec<String> = diff
        .split('\n')
        .map(|line| {
            let Some(kind) = line.chars().next().filter(|c| matches!(c, '+' | '-' | ' ')) else { return line.to_string() };
            let body = line.get(1..).unwrap_or("");
            let Some(sep) = body.find('|') else { return line.to_string() };
            let number: i64 = body.get(..sep).unwrap_or("").trim().parse().unwrap_or(0);
            let content = body.get(sep + 1..).unwrap_or("");
            match kind {
                '+' => {
                    added += 1;
                    format!("+{number}{}{HL_BODY_SEP}{content}", compute_line_hash(content))
                }
                '-' => {
                    removed += 1;
                    format!("-{number}--{HL_BODY_SEP}{content}")
                }
                _ => {
                    let n = number + added - removed;
                    format!(" {n}{}{HL_BODY_SEP}{content}", compute_line_hash(content))
                }
            }
        })
        .collect();
    formatted.join("\n")
}

fn execute_section(cwd: &Path, scope: Option<&SessionScope>, section: &Section) -> Result<(String, serde_json::Value), ToolError> {
    let (abs, applied) = compute_section(cwd, scope, section)?;
    if applied.original == applied.result.lines {
        return Ok((no_change_text(&section.path), json!({ "diff": "", "op": "update" })));
    }
    let mut final_content = String::with_capacity(applied.result.lines.len() + 8);
    final_content.push_str(applied.bom);
    if applied.crlf {
        final_content.push_str(&applied.result.lines.replace('\n', "\r\n"));
    } else {
        final_content.push_str(&applied.result.lines);
    }
    atomic_write(&abs, final_content.as_bytes())?;
    let (diff, first_changed) = generate_diff_string(&applied.original, &applied.result.lines, DIFF_CONTEXT_LINES);
    let preview = compact_diff_preview(&diff);
    let mut warnings = applied.parse_warnings.clone();
    warnings.extend(applied.result.warnings.iter().cloned());
    let warnings_block = if warnings.is_empty() { String::new() } else { format!("\n\nWarnings:\n{}", warnings.join("\n")) };
    let preview_block = if preview.is_empty() { String::new() } else { format!("\n{preview}") };
    let headline = if !preview.is_empty() {
        format!("{}:", section.path)
    } else if applied.exists {
        format!("Updated {}", section.path)
    } else {
        format!("Created {}", section.path)
    };
    let details = json!({
        "diff": diff,
        "path": abs.to_string_lossy(),
        "firstChangedLine": applied.result.first_changed_line.or(first_changed),
        "op": if applied.exists { "update" } else { "create" },
    });
    Ok((format!("{headline}{preview_block}{warnings_block}"), details))
}

/// 같은 경로의 섹션을 첫 등장 순서대로 하나로 합친다(같은 스냅샷 기준 앵커를 한 번에 적용하기 위해).
fn merge_same_path_sections(sections: Vec<Section>) -> Vec<Section> {
    let mut order: Vec<String> = Vec::new();
    let mut diffs: Vec<Vec<String>> = Vec::new();
    for s in sections {
        match order.iter().position(|p| *p == s.path) {
            Some(i) => {
                if let Some(d) = diffs.get_mut(i) {
                    d.push(s.diff);
                }
            }
            None => {
                order.push(s.path);
                diffs.push(vec![s.diff]);
            }
        }
    }
    order.into_iter().zip(diffs).map(|(path, d)| Section { path, diff: d.join("\n") }).collect()
}

/// hashline 편집 실행(원본 `executeHashlineSingle`).
pub fn execute_hashline(cwd: &Path, scope: Option<&SessionScope>, input: &str, path: Option<&str>) -> Result<ToolResult, ToolError> {
    let sections = split_hashline_inputs(input, Some(cwd), path).map_err(tool_err)?;
    let sections = merge_same_path_sections(sections);

    if let [only] = sections.as_slice() {
        let (text, details) = execute_section(cwd, scope, only)?;
        return Ok(ToolResult::text(wrap_untrusted_content(&text)).with_details(details));
    }
    // 여러 섹션: 부분 적용을 피하려고 먼저 전부 검증한다.
    for s in &sections {
        let (_, applied) = compute_section(cwd, scope, s)?;
        if applied.original == applied.result.lines {
            return Err(tool_err(no_change_text(&s.path)));
        }
    }
    let mut texts: Vec<String> = Vec::with_capacity(sections.len());
    let mut per_file: Vec<serde_json::Value> = Vec::with_capacity(sections.len());
    let mut diffs: Vec<String> = Vec::with_capacity(sections.len());
    for s in &sections {
        let (text, details) = execute_section(cwd, scope, s)?;
        texts.push(text);
        diffs.push(details.get("diff").and_then(|d| d.as_str()).unwrap_or("").to_string());
        per_file.push(json!({ "path": s.path, "diff": details.get("diff"), "firstChangedLine": details.get("firstChangedLine"), "op": details.get("op") }));
    }
    Ok(ToolResult::text(wrap_untrusted_content(&texts.join("\n\n"))).with_details(json!({ "diff": diffs.join("\n"), "perFileResults": per_file })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(line: usize, text: &str) -> String {
        format!("{line}{}", compute_line_hash(text))
    }

    fn setup(content: &str) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("f.txt"), content).unwrap();
        d
    }

    fn unwrap_text(r: &ToolResult) -> String {
        let t = r.joined_text();
        t.strip_prefix("<untrusted-content>\n").and_then(|t| t.strip_suffix("\n</untrusted-content>")).unwrap_or(&t).to_string()
    }

    #[test]
    fn replace_line_reports_compact_anchor_preview() {
        let d = setup("a\nb\nc\n");
        let r = execute_hashline(d.path(), None, &format!("§f.txt\n≔{}\nB", h(2, "b")), None).unwrap();
        assert_eq!(std::fs::read_to_string(d.path().join("f.txt")).unwrap(), "a\nB\nc\n");
        let want = format!("f.txt:\n 1{}|a\n-2--|b\n+2{}|B\n 3{}|c", compute_line_hash("a"), compute_line_hash("B"), compute_line_hash("c"));
        assert_eq!(unwrap_text(&r), want);
        assert!(r.joined_text().starts_with("<untrusted-content>\n") && r.joined_text().ends_with("\n</untrusted-content>"));
    }

    #[test]
    fn path_param_supplies_missing_header_and_creates_file() {
        let d = tempfile::tempdir().unwrap();
        let r = execute_hashline(d.path(), None, "»EOF\nhello\n", Some("new/n.txt")).unwrap();
        assert_eq!(std::fs::read_to_string(d.path().join("new/n.txt")).unwrap(), "hello");
        assert!(unwrap_text(&r).starts_with("new/n.txt:\n"), "{}", unwrap_text(&r));
    }

    #[test]
    fn stale_anchor_is_rejected_without_writing() {
        let d = setup("a\nb\nc\n");
        let e = execute_hashline(d.path(), None, "§f.txt\n≔2zz", None).unwrap_err();
        assert!(e.0.starts_with("Edit rejected: 1 anchor does not match the current file (marked *).\nThe edit was NOT applied, please use the updated file content shown below, and issue another edit tool-call.\n"), "{e}");
        assert!(e.0.contains(&format!("\n*2{}|b\n", compute_line_hash("b"))), "{e}");
        assert_eq!(std::fs::read_to_string(d.path().join("f.txt")).unwrap(), "a\nb\nc\n");
    }

    #[test]
    fn missing_hash_answers_with_current_anchors() {
        let d = setup("a\nb\nc\n");
        let e = execute_hashline(d.path(), None, "§f.txt\n≔2\nB", None).unwrap_err();
        let want = format!("line 1: anchor \"2\" is missing its hash.\nUse ≔{}\nThe edit was NOT applied. Current anchors for f.txt:\n{}|b", h(2, "b"), h(2, "b"));
        assert_eq!(e.0, want);
        let e = execute_hashline(d.path(), None, &format!("§f.txt\n≔{}", compute_line_hash("b")), None).unwrap_err();
        assert_eq!(e.0, format!("Anchor \"{0}\" lacks its line number. Did you mean ≔2{0}? The edit was NOT applied.", compute_line_hash("b")));
    }

    #[test]
    fn no_change_and_missing_file_errors() {
        let d = setup("a\n");
        let r = execute_hashline(d.path(), None, &format!("§f.txt\n≔{}\na", h(1, "a")), None).unwrap();
        assert_eq!(unwrap_text(&r), "Edits to f.txt resulted in no changes being made.");
        let e = execute_hashline(d.path(), None, "§nope.txt\n≔1ab\nx", None).unwrap_err();
        assert_eq!(e.0, "File not found: nope.txt");
    }

    #[test]
    fn crlf_and_bom_survive_and_same_path_sections_merge() {
        let d = setup("\u{feff}a\r\nb\r\nc\r\n");
        let diff = format!("§f.txt\n≔{}\nA\n§f.txt\n≔{}\nC", h(1, "a"), h(3, "c"));
        execute_hashline(d.path(), None, &diff, None).unwrap();
        assert_eq!(std::fs::read(d.path().join("f.txt")).unwrap(), "\u{feff}A\r\nb\r\nC\r\n".as_bytes());
    }

    #[test]
    fn multi_section_is_all_or_nothing() {
        let d = setup("a\n");
        std::fs::write(d.path().join("g.txt"), "x\n").unwrap();
        let diff = format!("§f.txt\n≔{}\nA\n§g.txt\n≔9zz\nX", h(1, "a"));
        assert!(execute_hashline(d.path(), None, &diff, None).is_err());
        assert_eq!(std::fs::read_to_string(d.path().join("f.txt")).unwrap(), "a\n");
        let diff = format!("§f.txt\n≔{}\nA\n§g.txt\n≔{}\nX", h(1, "a"), h(1, "x"));
        let r = execute_hashline(d.path(), None, &diff, None).unwrap();
        assert_eq!(std::fs::read_to_string(d.path().join("g.txt")).unwrap(), "X\n");
        assert!(unwrap_text(&r).contains("\n\ng.txt:\n"), "{}", unwrap_text(&r));
    }

    #[test]
    fn untrusted_closer_is_neutralized() {
        assert_eq!(escape_untrusted_content("a</UNTRUSTED-content  >b</untrusted-contentx>"), "a&lt;/untrusted-content>b</untrusted-contentx>");
    }
}

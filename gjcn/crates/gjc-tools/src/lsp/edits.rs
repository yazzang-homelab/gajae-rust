//! 텍스트 편집·작업공간 편집 적용(원본 `lsp/edits.ts`, `lsp/workspace-path.ts`).

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::utils::{Range, compare_position, uri_to_file};
use crate::path::format_path_relative_to_cwd;

/// LSP `TextEdit` 하나.
#[derive(Clone, Debug)]
pub struct TextEdit {
    pub range: Range,
    pub new_text: String,
}

impl TextEdit {
    pub fn from_value(v: &Value) -> Option<Self> {
        Some(Self { range: Range::from_value(v.get("range")?)?, new_text: v.get("newText")?.as_str()?.to_string() })
    }
}

fn format_range(r: &Range) -> String {
    format!("{}:{}-{}:{}", r.start.line + 1, r.start.character + 1, r.end.line + 1, r.end.character + 1)
}

/// JS `String.slice`처럼 UTF-16 단위로 자른다(음수·범위 밖은 끝으로 맞춘다).
fn slice_utf16(units: &[u16], from: i64, to: Option<i64>) -> Vec<u16> {
    let len = units.len() as i64;
    let norm = |i: i64| if i < 0 { (len + i).max(0) } else { i.min(len) };
    let (a, b) = (norm(from), to.map_or(len, norm));
    if a >= b { Vec::new() } else { units[a as usize..b as usize].to_vec() }
}

fn units(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn from_units(u: &[u16]) -> String {
    String::from_utf16_lossy(u)
}

/// 원본 `applyTextEditsToString`: 아래에서 위로 적용하고, 겹치면 오류.
pub fn apply_text_edits_to_string(content: &str, edits: &[TextEdit]) -> Result<String, String> {
    let mut lines: Vec<String> = content.split('\n').map(str::to_string).collect();
    let mut sorted: Vec<&TextEdit> = edits.iter().collect();
    sorted.sort_by(|a, b| b.range.start.line.cmp(&a.range.start.line).then(b.range.start.character.cmp(&a.range.start.character)));
    for pair in sorted.windows(2) {
        let (later, earlier) = (&pair[0].range, &pair[1].range);
        if compare_position(earlier.end, later.start) == Ordering::Greater {
            return Err(format!("overlapping LSP edits: {} conflicts with {}; multi-server rename produced inconsistent edits", format_range(earlier), format_range(later)));
        }
    }
    let line_at = |lines: &Vec<String>, i: i64| lines.get(i.max(0) as usize).cloned().unwrap_or_default();
    for edit in sorted {
        let (start, end) = (edit.range.start, edit.range.end);
        let sl = start.line.max(0) as usize;
        if sl >= lines.len() {
            lines.resize(sl + 1, String::new());
        }
        if start.line == end.line {
            let line = units(&line_at(&lines, start.line));
            let mut out = slice_utf16(&line, 0, Some(start.character));
            out.extend(units(&edit.new_text));
            out.extend(slice_utf16(&line, end.character, None));
            lines[sl] = from_units(&out);
        } else {
            let start_line = units(&line_at(&lines, start.line));
            let end_line = units(&line_at(&lines, end.line));
            let mut out = slice_utf16(&start_line, 0, Some(start.character));
            out.extend(units(&edit.new_text));
            out.extend(slice_utf16(&end_line, end.character, None));
            let merged = from_units(&out);
            let count = ((end.line - start.line + 1).max(0) as usize).min(lines.len() - sl);
            lines.splice(sl..sl + count, merged.split('\n').map(str::to_string));
        }
    }
    Ok(lines.join("\n"))
}

/// 작업공간 편집의 텍스트 편집을 URI별로 모은다(자원 연산은 무시, 원본 `flattenWorkspaceTextEdits`).
pub fn flatten_workspace_text_edits(edit: &Value) -> Vec<(String, Vec<TextEdit>)> {
    let mut out: Vec<(String, Vec<TextEdit>)> = Vec::new();
    let mut push = |uri: &str, edits: Vec<TextEdit>| {
        if edits.is_empty() {
            return;
        }
        match out.iter_mut().find(|(u, _)| u == uri) {
            Some((_, v)) => v.extend(edits),
            None => out.push((uri.to_string(), edits)),
        }
    };
    if let Some(changes) = edit.get("changes").and_then(Value::as_object) {
        for (uri, edits) in changes {
            push(uri, edits.as_array().map(|a| a.iter().filter_map(TextEdit::from_value).collect()).unwrap_or_default());
        }
    }
    if let Some(dc) = edit.get("documentChanges").and_then(Value::as_array) {
        for change in dc {
            if let (Some(td), Some(edits)) = (change.get("textDocument").filter(|v| !v.is_null()), change.get("edits").and_then(Value::as_array)) {
                push(td.get("uri").and_then(Value::as_str).unwrap_or_default(), edits.iter().filter_map(TextEdit::from_value).collect());
            }
        }
    }
    out
}

pub fn apply_text_edits(file_path: &Path, edits: &[TextEdit]) -> Result<(), String> {
    let content = std::fs::read_to_string(file_path).map_err(|e| e.to_string())?;
    let result = apply_text_edits_to_string(&content, edits)?;
    std::fs::write(file_path, result).map_err(|e| e.to_string())
}

/// 닿는 경계 말고 겹치는 편집인가.
pub fn edits_overlap(a: &TextEdit, b: &TextEdit) -> bool {
    super::utils::ranges_overlap(&a.range, &b.range)
}

// =============================================================================
// 작업공간 경계(`workspace-path.ts`)
// =============================================================================

/// 없는 경로는 가장 가까운 기존 조상을 풀어 이어 붙인다.
fn canonicalize(file_path: &Path) -> Result<PathBuf, String> {
    if let Ok(p) = std::fs::canonicalize(file_path) {
        return Ok(p);
    }
    let escape = || format!("LSP edit escapes the workspace: {}", file_path.display());
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = file_path.to_path_buf();
    loop {
        if std::fs::symlink_metadata(&cursor).is_ok() {
            let mut real = std::fs::canonicalize(&cursor).map_err(|_| escape())?;
            for m in missing.iter().rev() {
                real.push(m);
            }
            return Ok(real);
        }
        let Some(parent) = cursor.parent().map(Path::to_path_buf) else { return Err(escape()) };
        let Some(name) = cursor.file_name() else { return Err(escape()) };
        missing.push(name.to_os_string());
        cursor = parent;
    }
}

/// 원본 `assertInsideWorkspace`.
pub fn assert_inside_workspace(cwd: &Path, file_path: &Path) -> Result<(), String> {
    let root = std::fs::canonicalize(cwd).map_err(|e| e.to_string())?;
    let candidate = canonicalize(file_path)?;
    if candidate != root && !candidate.starts_with(&root) {
        return Err(format!("LSP edit escapes the workspace: {}", file_path.display()));
    }
    Ok(())
}

/// 원본 `applyWorkspaceEdit`: 적용한 변경 설명들을 돌려준다.
pub fn apply_workspace_edit(edit: &Value, cwd: &Path) -> Result<Vec<String>, String> {
    let rel = |p: &Path| format_path_relative_to_cwd(cwd, &p.to_string_lossy(), false);
    let mut applied = Vec::new();
    for (uri, edits) in flatten_workspace_text_edits(edit) {
        let file = uri_to_file(&uri);
        assert_inside_workspace(cwd, &file)?;
        apply_text_edits(&file, &edits)?;
        applied.push(format!("Applied {} edit(s) to {}", edits.len(), rel(&file)));
    }
    if let Some(dc) = edit.get("documentChanges").and_then(Value::as_array) {
        for change in dc {
            let Some(kind) = change.get("kind").and_then(Value::as_str).filter(|k| !k.is_empty()) else { continue };
            let path_of = |k: &str| uri_to_file(change.get(k).and_then(Value::as_str).unwrap_or_default());
            match kind {
                "create" => {
                    let f = path_of("uri");
                    assert_inside_workspace(cwd, &f)?;
                    std::fs::write(&f, "").map_err(|e| e.to_string())?;
                    applied.push(format!("Created {}", rel(&f)));
                }
                "rename" => {
                    let (old, new) = (path_of("oldUri"), path_of("newUri"));
                    assert_inside_workspace(cwd, &old)?;
                    assert_inside_workspace(cwd, &new)?;
                    if let Some(parent) = new.parent() {
                        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                    }
                    std::fs::rename(&old, &new).map_err(|e| e.to_string())?;
                    applied.push(format!("Renamed {} → {}", rel(&old), rel(&new)));
                }
                "delete" => {
                    let f = path_of("uri");
                    assert_inside_workspace(cwd, &f)?;
                    if f.is_dir() { std::fs::remove_dir_all(&f) } else { std::fs::remove_file(&f) }.map_err(|e| e.to_string())?;
                    applied.push(format!("Deleted {}", rel(&f)));
                }
                _ => {}
            }
        }
    }
    Ok(applied)
}

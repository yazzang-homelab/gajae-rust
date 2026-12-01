//! 로컬 파일의 노트북·변환 문서 읽기. 원본 `read.ts:2905-2951`(노트북은 `readEditableNotebookText`, 문서는 `convertFileWithMarkit`).

use std::path::Path;

use serde_json::{Value, json};

use super::read_mem::{MemOpts, Source, build_multi, build_text};
use super::{DisplayMode, ParsedSel, RAW_COLLECTOR_MAX_BYTES, READ_SPILL_THRESHOLD_BYTES};
use gjc_core::{ToolError, ToolResult};
use crate::meta::ResultBuilder;
use crate::truncate::Direction;

/// 원본 `sourceToText`.
fn source_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a.iter().map(|x| x.as_str().map_or_else(|| x.to_string(), str::to_string)).collect(),
        _ => String::new(),
    }
}

/// 원본 `readNotebookDocument` + `notebookToEditableText`.
fn notebook_text(bytes: &[u8], display_path: &str) -> Result<String, ToolError> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| ToolError::new(format!("Invalid JSON in notebook: {display_path}")))?;
    let Some(obj) = value.as_object() else {
        return Err(ToolError::new(format!("Invalid notebook structure (expected object): {display_path}")));
    };
    let Some(cells) = obj.get("cells").and_then(Value::as_array) else {
        return Err(ToolError::new(format!("Invalid notebook structure (missing cells array): {display_path}")));
    };
    let mut parts = Vec::with_capacity(cells.len());
    for (index, cell) in cells.iter().enumerate() {
        let kind = cell.get("cell_type").and_then(Value::as_str).filter(|k| matches!(*k, "code" | "markdown" | "raw"));
        let Some(kind) = kind.filter(|_| cell.is_object()) else {
            return Err(ToolError::new(format!("Invalid notebook cell {index} in {display_path}")));
        };
        let source = source_text(cell.get("source"));
        parts.push(if source.is_empty() { format!("# %% [{kind}] cell:{index}") } else { format!("# %% [{kind}] cell:{index}\n{source}") });
    }
    Ok(parts.join("\n"))
}

fn details_for(abs: &Path) -> serde_json::Map<String, Value> {
    let mut d = serde_json::Map::new();
    d.insert("resolvedPath".into(), json!(abs.to_string_lossy()));
    d
}

/// 노트북(`:raw`가 아닐 때)과 변환 문서를 읽는다. 해당 없으면 `None`.
pub(super) fn try_read(abs: &Path, path_part: &str, ext: &str, parsed: &ParsedSel, explicit: Option<Direction>, display: DisplayMode) -> Option<Result<ToolResult, ToolError>> {
    let is_notebook = ext == "ipynb" && !parsed.is_raw();
    let convertible = super::DOC_EXTENSIONS.contains(&ext);
    if !is_notebook && !convertible {
        return None;
    }
    let bytes = match std::fs::read(abs) {
        Ok(b) => b,
        Err(e) => return Some(Err(ToolError::new(format!("Cannot read '{path_part}': {e}")))),
    };
    // 원본 `resolveEffectiveDirection(.., "converted")`: 명시하지 않으면 머리.
    let direction = explicit.unwrap_or(Direction::Head);
    let (text, label) = if is_notebook {
        match notebook_text(&bytes, path_part) {
            Ok(t) => (t, "notebook"),
            Err(e) => return Some(Err(e)),
        }
    } else {
        match super::read_doc::convert_bytes(&bytes, &format!(".{ext}")) {
            Ok(t) if !t.is_empty() => (t, "converted document"),
            Ok(_) => return Some(Ok(failure(ext, "Conversion produced no output"))),
            Err(e) => return Some(Ok(failure(ext, &e))),
        }
    };
    let multi = matches!(parsed, ParsedSel::Lines { ranges, .. } if ranges.len() > 1);
    let mut opts = MemOpts::new(label);
    opts.details = details_for(abs);
    opts.source = Source::Path(abs.to_string_lossy().into_owned());
    opts.direction = direction;
    if is_notebook && multi {
        let ParsedSel::Lines { ranges, .. } = parsed else { return None };
        return Some(Ok(build_multi(&text, ranges, opts, display)));
    }
    let bare = *parsed == ParsedSel::None;
    opts.raw = !is_notebook && parsed.is_raw();
    opts.spill_eligible = !bare;
    opts.result_byte_ceiling = (!bare).then_some(RAW_COLLECTOR_MAX_BYTES.max(READ_SPILL_THRESHOLD_BYTES));
    opts.receipt_path = bare.then_some(path_part);
    let (offset, limit) = parsed.offset_limit();
    Some(Ok(build_text(&text, offset, limit, opts, display)))
}

fn failure(ext: &str, error: &str) -> ToolResult {
    let mut details = serde_json::Map::new();
    details.insert("spillEligible".into(), json!(false));
    ResultBuilder::new(details).text(format!("[Cannot read .{ext} file: {error}]")).done()
}

//! `edit` 렌더러(원본 `edit/renderer.ts`와 대상 목록 계산 `edit/streaming.ts:getEditRequestTargetInventory`).
//! 이식하지 않은 것: vim 모드(`vimToolRenderer`, 재구현에 vim 도구가 없다), 렌더 캐시, 파일 하이퍼링크(꺼진 상태).
//! `renderContext`는 JSON으로 받는다: `editMode`, `editDiffPreview`({diff,firstChangedLine}|{error}), `perFileDiffPreview`, `editStreamingFallback`, `renderDiff`(참이면 색 입힌 diff).

use std::rc::Rc;
use std::sync::OnceLock;

use gjc_core::sanitize::sanitize_text;
use gjc_tools::patch::envelope::{parse_apply_patch, parse_apply_patch_streaming, ApplyPatchEntry, Operation};
use gjc_tui::component::Component;
use gjc_tui::components::Text;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{replace_tabs, truncate_to_width, visible_width, wrap_text_with_ansi};
use regex::Regex;
use serde_json::{json, Map, Value};

use super::diff::render_diff;
use super::lang_from_path::get_language_from_path;
use super::render_utils::*;
use super::tui_blocks::{render_status_line, StatusLineOptions};
use super::{truthy, FnComponent, RenderOptions, ToolRenderer, ToolResultView};
use crate::js::{js_trim, js_trim_end};
use crate::theme::Theme;
use crate::theme_keys::ThemeColor;

const EDIT_STREAMING_PREVIEW_LINES: usize = 12;
const CALL_TEXT_PREVIEW_LINES: usize = 6;
const CALL_TEXT_PREVIEW_WIDTH: usize = 80;
const END_PATCH_MARKER: &str = "*** End Patch";
const ABORT_MARKER: &str = "*** Abort";
const HL_FILE_PREFIX: char = '§';

// ── 대상 목록(streaming.ts) ──

#[derive(Default)]
pub(crate) struct Inventory {
    pub paths: Vec<String>,
    parse_error: Option<String>,
    op: Option<String>,
    rename: Option<String>,
}

pub(crate) fn ordered_distinct_paths<'a>(paths: impl IntoIterator<Item = Option<&'a str>>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in paths.into_iter().flatten() {
        if !p.is_empty() && !out.iter().any(|x| x == p) {
            out.push(p.to_string());
        }
    }
    out
}

fn decode_partial_json_string_fragment(fragment: &str) -> String {
    static TAIL_U: OnceLock<Regex> = OnceLock::new();
    let re = TAIL_U.get_or_init(|| Regex::new(r"\\u[0-9a-fA-F]{0,3}$").unwrap());
    let mut text = re.replace(fragment, "").into_owned();
    let trailing = text.chars().rev().take_while(|c| *c == '\\').count();
    if trailing % 2 == 1 {
        text.pop();
    }
    serde_json::from_str::<String>(&format!("\"{text}\"")).unwrap_or(text)
}

fn extract_trailing_partial_json_path(partial: Option<&str>) -> Option<String> {
    static PAT: OnceLock<Regex> = OnceLock::new();
    let re = PAT.get_or_init(|| Regex::new(r#""(?:file_path|path)"\s*:\s*"((?:\\.|[^"\\])*)"#).unwrap());
    re.captures_iter(partial?).last().map(|c| decode_partial_json_string_fragment(&c[1]))
}

fn normalize_hashline_target_path(raw: &str) -> String {
    let t = js_trim(raw);
    let cs: Vec<char> = t.chars().collect();
    if t.encode_utf16().count() < 2 {
        return t.to_string();
    }
    let (first, last) = (cs[0], cs[cs.len() - 1]);
    if (first == '"' || first == '\'') && first == last { cs[1..cs.len() - 1].iter().collect() } else { t.to_string() }
}

fn hashline_target_paths(input: &str) -> Vec<String> {
    let stripped = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut paths = Vec::new();
    for raw in stripped.split('\n') {
        let line = js_trim_end(raw.strip_suffix('\r').unwrap_or(raw));
        if line == END_PATCH_MARKER || line == ABORT_MARKER {
            break;
        }
        if line.starts_with(HL_FILE_PREFIX) {
            let path = js_trim(line.trim_start_matches(HL_FILE_PREFIX));
            let p = normalize_hashline_target_path(path);
            if !p.is_empty() {
                paths.push(p);
            }
        }
    }
    paths
}

fn op_name(op: Operation) -> &'static str {
    match op {
        Operation::Create => "create",
        Operation::Delete => "delete",
        Operation::Update => "update",
    }
}

fn apply_patch_entry_inventory(entries: &[ApplyPatchEntry]) -> Inventory {
    Inventory {
        paths: ordered_distinct_paths(entries.iter().map(|e| Some(e.path.as_str()))),
        op: entries.first().map(|e| op_name(e.op).to_string()),
        rename: entries.first().and_then(|e| e.rename.clone()),
        parse_error: None,
    }
}

fn str_field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

pub(crate) fn get_edit_request_target_inventory(args: Option<&Value>, edit_mode: Option<&str>, is_partial: bool) -> Inventory {
    if edit_mode == Some("vim") {
        return Inventory::default();
    }
    let empty = json!({});
    let values = args.filter(|a| a.is_object()).unwrap_or(&empty);
    let partial_json = str_field(values, "__partialJson");
    let top_level = str_field(values, "file_path").or_else(|| str_field(values, "path"));
    if edit_mode == Some("hashline") {
        let header_paths = hashline_target_paths(str_field(values, "input").unwrap_or(""));
        if !header_paths.is_empty() {
            return Inventory { paths: ordered_distinct_paths(header_paths.iter().map(|p| Some(p.as_str()))), ..Default::default() };
        }
        return Inventory { paths: ordered_distinct_paths([top_level]), ..Default::default() };
    }
    if edit_mode == Some("apply_patch") || (edit_mode.is_none() && values.get("input").is_some_and(Value::is_string)) {
        let input = str_field(values, "input").unwrap_or("");
        match parse_apply_patch(input) {
            Ok(entries) => return apply_patch_entry_inventory(&entries),
            Err(err) => {
                let parse_error = err.to_string();
                let inventory = apply_patch_entry_inventory(&parse_apply_patch_streaming(input));
                if is_partial && parse_error == format!("The last line of the patch must be '{END_PATCH_MARKER}'") {
                    return inventory;
                }
                return Inventory { parse_error: Some(parse_error), ..inventory };
            }
        }
    }
    let edit_paths: Vec<Option<&str>> = values.get("edits").and_then(Value::as_array).map(|a| a.iter().map(|e| e.get("path").and_then(Value::as_str)).collect()).unwrap_or_default();
    let partial_path = if is_partial { extract_trailing_partial_json_path(partial_json) } else { None };
    let mut all = vec![top_level];
    all.extend(edit_paths);
    all.push(partial_path.as_deref());
    Inventory { paths: ordered_distinct_paths(all), ..Default::default() }
}

// ── 표시 문자열 ──

fn get_operation_title(op: Option<&str>) -> &'static str {
    match op {
        Some("create") => "Create",
        Some("delete") => "Delete",
        _ => "Edit",
    }
}

fn sanitize_display_path(path: &str) -> String {
    replace_tabs(&sanitize_text(path).replace(['\r', '\n'], " "))
}

fn format_edit_path_display(raw_path: &str, theme: &Theme, rename: Option<&str>, first_changed_line: Option<u64>, home: Option<&str>) -> String {
    let display = sanitize_display_path(raw_path);
    let mut out = if display.is_empty() { theme.fg(ThemeColor::ToolOutput, "…") } else { theme.fg(ThemeColor::Accent, &shorten_path(&display, home)) };
    if let Some(n) = first_changed_line.filter(|n| *n != 0) {
        out.push_str(&theme.fg(ThemeColor::Warning, &format!(":{n}")));
    }
    if let Some(r) = rename.filter(|r| !r.is_empty()) {
        let r = sanitize_display_path(r);
        out.push_str(&format!(" {} {}", theme.fg(ThemeColor::Dim, "→"), theme.fg(ThemeColor::Accent, &shorten_path(&r, home))));
    }
    out
}

fn format_edit_description(raw_path: &str, theme: &Theme, rename: Option<&str>, first_changed_line: Option<u64>, home: Option<&str>) -> String {
    let language = get_language_from_path(raw_path).unwrap_or("text");
    let icon = theme.fg(ThemeColor::Muted, theme.get_lang_icon(Some(language)));
    format!("{icon} {}", format_edit_path_display(raw_path, theme, rename, first_changed_line, home))
}

fn tw(text: &str, width: usize) -> String {
    truncate_to_width(text, width, Ellipsis::Unicode, false)
}

fn render_plain_text_preview(text: &str, theme: &Theme) -> String {
    let sanitized = sanitize_text(text);
    let lines: Vec<&str> = sanitized.split('\n').collect();
    let mut preview = String::from("\n\n");
    for line in lines.iter().take(CALL_TEXT_PREVIEW_LINES) {
        preview.push_str(&format!("{}\n", theme.fg(ThemeColor::ToolOutput, &tw(&replace_tabs(line), CALL_TEXT_PREVIEW_WIDTH))));
    }
    if lines.len() > CALL_TEXT_PREVIEW_LINES {
        preview.push_str(&theme.fg(ThemeColor::Dim, &format!("… {} more lines", lines.len() - CALL_TEXT_PREVIEW_LINES)));
    }
    js_trim_end(&preview).to_string()
}

fn format_streaming_diff(diff: &str, raw_path: &str, theme: &Theme, label: &str) -> String {
    if diff.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = diff.split('\n').collect();
    let total = lines.len();
    let shown = &lines[total.saturating_sub(EDIT_STREAMING_PREVIEW_LINES)..];
    let hidden = total - shown.len();
    let mut text = String::from("\n\n");
    text.push_str(&render_diff(&shown.join("\n"), Some(raw_path), theme));
    if hidden > 0 {
        text.push_str(&theme.fg(ThemeColor::Dim, &format!("\n… ({label} +{hidden} lines)")));
    } else {
        text.push_str(&theme.fg(ThemeColor::Dim, &format!("\n({label})")));
    }
    text
}

fn format_multi_file_streaming_diff(previews: &[Value], theme: &Theme, home: Option<&str>) -> String {
    let mut parts = String::new();
    for p in previews {
        let (diff, error) = (str_field(p, "diff").filter(|d| !d.is_empty()), str_field(p, "error").filter(|d| !d.is_empty()));
        if diff.is_none() && error.is_none() {
            continue;
        }
        let path = str_field(p, "path").unwrap_or("");
        let header = theme.fg(ThemeColor::Dim, &format!("\n\n── {} ──", shorten_path(&sanitize_display_path(path), home)));
        if let Some(e) = error {
            parts.push_str(&format!("{header}\n{}", theme.fg(ThemeColor::Error, &replace_tabs(&sanitize_text(e)))));
            continue;
        }
        if let Some(d) = diff {
            parts.push_str(&format!("{header}{}", format_streaming_diff(d, path, theme, "preview")));
        }
    }
    parts
}

fn get_call_preview(args: &Value, raw_path: &str, theme: &Theme, ctx: Option<&Value>, home: Option<&str>) -> String {
    if let Some(multi) = ctx.and_then(|c| c.get("perFileDiffPreview")).and_then(Value::as_array)
        && multi.len() > 1
        && multi.iter().any(|p| truthy(p.get("diff")) || truthy(p.get("error")))
    {
        return format_multi_file_streaming_diff(multi, theme, home);
    }
    let s = |k: &str| str_field(args, k).filter(|v| !v.is_empty());
    if let Some(p) = s("previewDiff") {
        return format_streaming_diff(p, raw_path, theme, "preview");
    }
    if let Some(d) = s("diff") {
        if s("op").is_some() {
            return format_streaming_diff(d, raw_path, theme, "streaming");
        }
        return render_plain_text_preview(d, theme);
    }
    if s("newText").is_some() || s("patch").is_some() {
        // `args.newText ?? args.patch ?? ""`: 빈 newText도 `??`는 통과시킨다.
        let text = str_field(args, "newText").or_else(|| str_field(args, "patch")).unwrap_or("");
        return render_plain_text_preview(text, theme);
    }
    if let Some(f) = ctx.and_then(|c| str_field(c, "editStreamingFallback")).filter(|f| !f.is_empty()) {
        return f.to_string();
    }
    String::new()
}

fn render_diff_section(diff: &str, raw_path: &str, expanded: bool, theme: &Theme, color_diff: bool) -> String {
    let stats = get_diff_stats(diff);
    let mut text = format!("\n{}{}{}", theme.fg(ThemeColor::Dim, theme.format().bracket_left), format_diff_stats(stats.added, stats.removed, stats.hunks, theme), theme.fg(ThemeColor::Dim, theme.format().bracket_right));
    let t = if expanded { TruncatedDiff { text: diff.to_string(), hidden_hunks: 0, hidden_lines: 0 } } else { truncate_diff_by_hunk(diff, PREVIEW_DIFF_COLLAPSED_HUNKS, PREVIEW_DIFF_COLLAPSED_LINES) };
    let body = if color_diff { render_diff(&t.text, Some(raw_path), theme) } else { t.text.clone() };
    text.push_str(&format!("\n\n{body}"));
    if !expanded && (t.hidden_hunks > 0 || t.hidden_lines > 0) {
        let mut rem: Vec<String> = Vec::new();
        if t.hidden_hunks > 0 {
            rem.push(format!("{} more hunks", t.hidden_hunks));
        }
        if t.hidden_lines > 0 {
            rem.push(format!("{} more lines", t.hidden_lines));
        }
        text.push_str(&theme.fg(ThemeColor::ToolOutput, &format!("\n… ({}) {}", rem.join(", "), format_expand_hint(theme, false, None))));
    }
    text
}

fn wrap_edit_renderer_line(line: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![line.to_string()];
    }
    if line.is_empty() {
        return vec![String::new()];
    }
    static START: OnceLock<Regex> = OnceLock::new();
    static DIFF: OnceLock<Regex> = OnceLock::new();
    let start_re = START.get_or_init(|| Regex::new(r"^(?:\x1b\[[0-9;]*m)*").unwrap());
    let diff_re = DIFF.get_or_init(|| Regex::new(r"(?s)^([+\-\s])(\s*\d+)([|│])(.*)$").unwrap());
    let start_ansi = start_re.find(line).map_or("", |m| m.as_str());
    let with_reset = &line[start_ansi.len()..];
    let body = with_reset.strip_suffix("\x1b[39m").unwrap_or(with_reset);
    let Some(c) = diff_re.captures(body) else {
        return wrap_text_with_ansi(line, width);
    };
    let (marker, line_num, sep, content) = (&c[1], &c[2], &c[3], &c[4]);
    let prefix = format!("{marker}{line_num}{sep}");
    let prefix_width = visible_width(&prefix);
    let content_width = width.saturating_sub(prefix_width).max(1);
    let cont = format!("{}{sep}", " ".repeat(prefix_width.saturating_sub(1)));
    wrap_text_with_ansi(content, content_width).into_iter().enumerate().map(|(i, seg)| format!("{start_ansi}{}{seg}\x1b[39m", if i == 0 { &prefix } else { &cont })).collect()
}

// ── 완료 결과 ──

struct Identity {
    path: String,
    op: Option<String>,
    mv: Option<String>,
    first_changed_line: Option<u64>,
}

fn nonempty(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

fn first_edit(args: Option<&Value>) -> Option<&Value> {
    args.and_then(|a| a.get("edits")).and_then(Value::as_array).and_then(|a| a.first())
}

fn resolve_completed_edit_identity(details: Option<&Value>, args: Option<&Value>, edit_mode: Option<&str>, is_partial: bool) -> Identity {
    let first = first_edit(args);
    let inventory = get_edit_request_target_inventory(args, edit_mode, is_partial);
    let a = |k: &str| args.and_then(|a| str_field(a, k)).map(str::to_string);
    let d = |k: &str| details.and_then(|d| str_field(d, k)).map(str::to_string);
    Identity {
        path: d("path").or_else(|| a("file_path")).or_else(|| a("path")).or_else(|| first.and_then(|f| str_field(f, "path")).map(str::to_string)).or_else(|| inventory.paths.first().cloned()).unwrap_or_default(),
        op: d("op").or_else(|| a("op")).or_else(|| first.and_then(|f| str_field(f, "op")).map(str::to_string)),
        mv: d("move").or_else(|| a("rename")).or_else(|| first.and_then(|f| str_field(f, "rename").or_else(|| str_field(f, "move"))).map(str::to_string)),
        first_changed_line: details.and_then(|d| d.get("firstChangedLine")).and_then(Value::as_u64).or_else(|| first.and_then(|f| f.get("firstChangedLine")).and_then(Value::as_u64)),
    }
}

pub(crate) fn get_per_file_edit_render_args(args: Option<&Value>, path: &str, edit_mode: Option<&str>) -> Option<Value> {
    let args = args?;
    if let Some(m) = args.get("edits").and_then(Value::as_array).and_then(|a| a.iter().find(|e| str_field(e, "path") == Some(path))) {
        let mut o: Map<String, Value> = args.as_object().cloned().unwrap_or_default();
        o.insert("path".into(), m.get("path").cloned().unwrap_or(Value::Null));
        o.insert("op".into(), m.get("op").cloned().unwrap_or(Value::Null));
        o.insert("rename".into(), m.get("rename").filter(|v| truthy(Some(v))).or_else(|| m.get("move")).cloned().unwrap_or(Value::Null));
        o.insert("edits".into(), json!([m]));
        return Some(Value::Object(o));
    }
    if str_field(args, "path") == Some(path) || str_field(args, "file_path") == Some(path) {
        return Some(args.clone());
    }
    if edit_mode == Some("apply_patch")
        && let Some(input) = str_field(args, "input")
        && let Some(e) = parse_apply_patch_streaming(input).into_iter().find(|e| e.path == path)
    {
        let entry = json!({"path": e.path, "op": op_name(e.op), "rename": e.rename, "diff": e.diff});
        return Some(json!({"path": e.path, "op": op_name(e.op), "rename": e.rename, "edits": [entry]}));
    }
    None
}

pub(crate) fn get_per_file_edit_render_context(ctx: Option<&Value>, path: &str) -> Option<Value> {
    let ctx = ctx?;
    let m = ctx.get("perFileDiffPreview").and_then(Value::as_array).and_then(|a| a.iter().find(|p| str_field(p, "path") == Some(path)));
    let preview = match m {
        Some(p) if truthy(p.get("error")) => json!({"error": p["error"]}),
        Some(p) => {
            let mut o = Map::new();
            o.insert("diff".into(), json!(str_field(p, "diff").unwrap_or("")));
            if let Some(f) = p.get("firstChangedLine").filter(|v| !v.is_null()) {
                o.insert("firstChangedLine".into(), f.clone());
            }
            Value::Object(o)
        }
        None => Value::Null,
    };
    let mut o = ctx.as_object().cloned().unwrap_or_default();
    if preview.is_null() { o.remove("editDiffPreview"); } else { o.insert("editDiffPreview".into(), preview); }
    Some(Value::Object(o))
}

fn render_single_file_result(result: ToolResultView, o: RenderOptions, theme: Rc<Theme>, args: Option<Value>) -> Box<dyn Component> {
    let details = result.details.clone();
    let d = details.as_ref();
    let is_error = result.is_error || d.is_some_and(|d| truthy(d.get("isError")));
    let error_text = if is_error {
        nonempty(d.and_then(|d| d.get("displayErrorText"))).or_else(|| nonempty(d.and_then(|d| d.get("errorText")))).unwrap_or_else(|| result.first_text().unwrap_or("").to_string())
    } else {
        String::new()
    };
    let ctx = o.render_context.clone();
    let edit_mode = ctx.as_ref().and_then(|c| str_field(c, "editMode")).map(str::to_string);
    let base = resolve_completed_edit_identity(d, args.as_ref(), edit_mode.as_deref(), o.is_partial);
    let diagnostics = d.and_then(|d| d.get("diagnostics")).filter(|v| !v.is_null()).and_then(Diagnostics::from_value);
    let color_diff = ctx.as_ref().is_some_and(|c| truthy(c.get("renderDiff")));
    let diff = nonempty(d.and_then(|d| d.get("diff")));
    let expanded = o.expanded;
    Box::new(FnComponent(move |width| {
        let preview = ctx.as_ref().and_then(|c| c.get("editDiffPreview")).filter(|p| p.is_object());
        let preview_line = preview.and_then(|p| p.get("firstChangedLine")).and_then(Value::as_u64);
        let first_changed_line = base.first_changed_line.or(preview_line);
        let description = format_edit_description(&base.path, &theme, base.mv.as_deref(), first_changed_line, o.home.as_deref());
        let header = render_status_line(&StatusLineOptions { icon: Some(if is_error { ToolUiStatus::Error } else { ToolUiStatus::Success }), title: get_operation_title(base.op.as_deref()).into(), description: Some(description), ..Default::default() }, &theme);
        let mut text = header;
        if !expanded {
            if is_error {
                let sanitized = sanitize_text(&error_text);
                let cause = sanitized.split('\n').map(js_trim).find(|l| !l.is_empty());
                if let Some(cause) = cause {
                    let available = 1usize.max(80usize.min(if width > 0 { width } else { 80 }));
                    text.push_str(&format!("\n{}", theme.fg(ThemeColor::Error, &tw(&replace_tabs(cause), available))));
                }
            } else if let Some(diff) = &diff {
                let s = get_diff_stats(diff);
                text.push_str(&format!("\n{}{}{}", theme.fg(ThemeColor::Dim, theme.format().bracket_left), format_diff_stats(s.added, s.removed, s.hunks, &theme), theme.fg(ThemeColor::Dim, theme.format().bracket_right)));
            }
            if diagnostics.is_some() {
                text.push_str(&format!("\n{}", theme.fg(ThemeColor::Dim, "Diagnostics available")));
            }
        } else {
            if is_error {
                if !error_text.is_empty() {
                    text.push_str(&format!("\n\n{}", theme.fg(ThemeColor::Error, &replace_tabs(&sanitize_text(&error_text)))));
                }
            } else if let Some(diff) = &diff {
                text.push_str(&render_diff_section(diff, &base.path, true, &theme, color_diff));
            } else if let Some(p) = preview {
                if let Some(e) = p.get("error").and_then(Value::as_str) {
                    text.push_str(&format!("\n\n{}", theme.fg(ThemeColor::Error, &replace_tabs(&sanitize_text(e)))));
                } else if let Some(pd) = nonempty(p.get("diff")) {
                    text.push_str(&render_diff_section(&pd, &base.path, true, &theme, color_diff));
                }
            }
            if let Some(dg) = &diagnostics {
                text.push_str(&format_diagnostics(dg, true, &theme, &|fp| theme.get_lang_icon(get_language_from_path(fp)).to_string()));
            }
        }
        if width > 0 { text.split('\n').flat_map(|l| wrap_edit_renderer_line(l, width)).collect() } else { text.split('\n').map(str::to_string).collect() }
    }))
}

fn render_multi_file_result(per_file: Vec<Value>, total_files: usize, represented: usize, o: RenderOptions, theme: Rc<Theme>, args: Option<Value>) -> Box<dyn Component> {
    let edit_mode = o.render_context.as_ref().and_then(|c| str_field(c, "editMode")).map(str::to_string);
    let mut comps: Vec<Box<dyn Component>> = per_file
        .iter()
        .map(|fr| {
            let path = str_field(fr, "path").unwrap_or("");
            let file_opts = RenderOptions { render_context: get_per_file_edit_render_context(o.render_context.as_ref(), path), ..o.clone() };
            let file_args = get_per_file_edit_render_args(args.as_ref(), path, edit_mode.as_deref());
            let view = ToolResultView { content: Vec::new(), details: Some(fr.clone()), is_error: truthy(fr.get("isError")) };
            render_single_file_result(view, file_opts, theme.clone(), file_args)
        })
        .collect();
    let remaining = if o.is_partial { total_files.saturating_sub(represented) } else { 0 };
    Box::new(FnComponent(move |width| {
        let mut all: Vec<String> = Vec::new();
        for (i, c) in comps.iter_mut().enumerate() {
            if i > 0 {
                all.push(String::new());
            }
            all.extend(c.render(width));
        }
        if remaining > 0 {
            if !all.is_empty() {
                all.push(String::new());
            }
            let spinner = o.spinner_frame.map(|f| format_status_icon(ToolUiStatus::Running, &theme, Some(f))).unwrap_or_default();
            let mut line = render_status_line(&StatusLineOptions { icon: Some(ToolUiStatus::Pending), title: "Edit".into(), description: Some(theme.fg(ThemeColor::Dim, &format!("{remaining} more file{} pending…", if remaining > 1 { "s" } else { "" }))), ..Default::default() }, &theme);
            if !spinner.is_empty() {
                static LEAD: OnceLock<Regex> = OnceLock::new();
                let re = LEAD.get_or_init(|| Regex::new(r"^(?:\x1b\[[^m]*m)*.").unwrap());
                line = re.replace(&line, regex::NoExpand(&spinner)).into_owned();
            }
            all.push(line);
        }
        all
    }))
}

pub struct EditRenderer;

impl ToolRenderer for EditRenderer {
    fn render_call(&self, args: &Value, o: &RenderOptions, theme: &Rc<Theme>) -> Box<dyn Component> {
        let ctx = o.render_context.as_ref();
        let edit_mode = ctx.and_then(|c| str_field(c, "editMode"));
        let inventory = get_edit_request_target_inventory(Some(args), edit_mode, o.is_partial);
        let first = first_edit(Some(args));
        let raw_path = inventory.paths.first().cloned().unwrap_or_default();
        let rename = nonempty(args.get("rename")).or_else(|| first.and_then(|f| nonempty(f.get("rename")))).or_else(|| first.and_then(|f| nonempty(f.get("move")))).or(inventory.rename.clone());
        let op = nonempty(args.get("op")).or_else(|| first.and_then(|f| nonempty(f.get("op")))).or(inventory.op.clone());
        let description = format_edit_description(&raw_path, theme, if o.expanded { rename.as_deref() } else { None }, None, o.home.as_deref());
        let spinner = o.spinner_frame.map(|f| format_status_icon(ToolUiStatus::Running, theme, Some(f))).unwrap_or_default();
        let mut text = format!("{} {}{description}", format_title(get_operation_title(op.as_deref()), theme), if spinner.is_empty() { String::new() } else { format!("{spinner} ") });
        if inventory.paths.len() > 1 {
            text.push_str(&theme.fg(ThemeColor::Dim, &format!(" (+{} more)", inventory.paths.len() - 1)));
        }
        if !o.expanded {
            return Box::new(Text::new(text, 0, 0, None));
        }
        text.push_str(&get_call_preview(args, &raw_path, theme, ctx, o.home.as_deref()));
        if let Some(pe) = &inventory.parse_error {
            text.push_str(&format!("\n\n{}", theme.fg(ThemeColor::Error, &tw(&replace_tabs(&sanitize_text(pe)), CALL_TEXT_PREVIEW_WIDTH))));
        }
        Box::new(Text::new(text, 0, 0, None))
    }

    fn render_result(&self, result: &ToolResultView, o: &RenderOptions, theme: &Rc<Theme>, args: Option<&Value>) -> Box<dyn Component> {
        let edit_mode = o.render_context.as_ref().and_then(|c| str_field(c, "editMode"));
        let per_file = result.details.as_ref().and_then(|d| d.get("perFileResults")).and_then(Value::as_array);
        let inventory = get_edit_request_target_inventory(args, edit_mode, o.is_partial);
        if let Some(per_file) = per_file {
            let represented = ordered_distinct_paths(per_file.iter().map(|f| str_field(f, "path"))).len();
            if per_file.len() > 1 || inventory.paths.len() > 1 {
                return render_multi_file_result(per_file.clone(), inventory.paths.len(), represented, o.clone(), theme.clone(), args.cloned());
            }
        }
        render_single_file_result(ToolResultView { content: result.content.clone(), details: result.details.clone(), is_error: result.is_error }, o.clone(), theme.clone(), args.cloned())
    }

    fn merge_call_and_result(&self) -> bool {
        true
    }
}

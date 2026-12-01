//! `read` 렌더러(원본 `tools/read.ts:3666-3858`, URL 읽기는 `tools/fetch.ts:1705-1840`).
//! 하이퍼링크(OSC 8)는 꺼진 상태만 다룬다. `isReadableUrlPath`가 참인 경로는 URL 렌더를 따른다.

use std::rc::Rc;

use gjc_core::message::UserContentBlock;
use gjc_tools::meta::{OutputMeta, format_full_output_reference, format_output_notice, format_truncation_meta_notice};
use gjc_tools::path::{parse_range_token, split_path_and_sel};
use gjc_tui::component::Component;
use gjc_tui::components::Text;
use gjc_tui::utils::replace_tabs;
use serde_json::Value;

use super::lang_from_path::get_language_from_path;
use super::render_utils::*;
use super::tui_blocks::{CodeCellOptions, CellStatus, MarkdownCellOptions, OutputBlockOptions, Section, State, StatusLineOptions, render_code_cell, render_markdown_cell, render_output_block, render_status_line};
use super::{FnComponent, RenderOptions, ToolRenderer, ToolResultView, js_to_string, truthy};
use crate::js::{js_trim, js_trim_end};
use crate::theme::Theme;
use crate::theme_keys::ThemeColor;

/// 원본 `isReadableUrlPath`(tools/fetch.ts:166).
pub fn is_readable_url_path(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("www.")
}

/// 원본 `isRawSelector(parseSel(sel))`: `raw` 단독이거나 `범위:raw`·`raw:범위` 합성이면 참. 잘못된 범위(원본은 던짐)는 거짓으로 둔다.
fn is_raw_selector(sel: &str) -> bool {
    if sel.is_empty() {
        return false;
    }
    if sel.contains(':') {
        let chunks: Vec<&str> = sel.split(':').collect();
        if chunks.len() == 2 {
            let (a, b) = (chunks[0], chunks[1]);
            let (a_raw, b_raw) = (a.eq_ignore_ascii_case("raw"), b.eq_ignore_ascii_case("raw"));
            let range = if a_raw { Some(b) } else if b_raw { Some(a) } else { None };
            if let Some(range) = range {
                return range.split(',').all(|t| matches!(parse_range_token(t), Some(Ok(_))));
            }
        }
        return false;
    }
    sel.eq_ignore_ascii_case("raw")
}

fn raw_path(args: Option<&Value>) -> String {
    let g = |k: &str| args.and_then(|a| a.get(k)).filter(|v| truthy(Some(v))).and_then(Value::as_str).map(str::to_string);
    g("file_path").or_else(|| g("path")).unwrap_or_default()
}

/// 원본 `args.offset !== undefined || args.limit !== undefined`일 때 붙는 `:시작-끝`.
fn range_suffix(args: Option<&Value>) -> String {
    let offset = args.and_then(|a| a.get("offset"));
    let limit = args.and_then(|a| a.get("limit"));
    if offset.is_none() && limit.is_none() {
        return String::new();
    }
    let start = offset.and_then(Value::as_f64).unwrap_or(1.0);
    let end = limit.and_then(Value::as_f64).map(|l| start + l - 1.0);
    let start_s = crate::js::js_num_to_string(start);
    match end.filter(|e| *e != 0.0 && !e.is_nan()) {
        Some(e) => format!(":{start_s}-{}", crate::js::js_num_to_string(e)),
        None => format!(":{start_s}"),
    }
}

/// 원본 `stripOutputNotice`.
fn strip_output_notice(text: &str, meta: Option<&OutputMeta>) -> String {
    let Some(meta) = meta else { return text.to_string() };
    let notice = format_output_notice(meta);
    if notice.is_empty() {
        return text.to_string();
    }
    let trimmed_text = js_trim_end(text);
    let trimmed_notice = js_trim_end(&notice);
    match trimmed_text.strip_suffix(trimmed_notice) {
        Some(prefix) => prefix.to_string(),
        None => text.to_string(),
    }
}

/// 원본 `formatStyledTruncationWarning`(tools/output-meta.ts:722).
pub fn format_styled_truncation_warning(meta: Option<&OutputMeta>, theme: &Theme) -> Option<String> {
    let t = meta?.truncation.as_ref()?;
    let body = t.notice_owner.as_deref() == Some("body");
    if body && t.total_bytes == t.output_bytes && t.total_lines == t.output_lines {
        return None;
    }
    let mut warning_meta = t.clone();
    if body {
        warning_meta.artifact_id = None;
        warning_meta.artifact_truncated_bytes = None;
        warning_meta.artifact_failure_diagnostic = None;
    }
    Some(theme.fg(ThemeColor::Warning, &wrap_brackets(&format_truncation_meta_notice(&warning_meta), theme)))
}

fn block_component(theme: &Rc<Theme>, header: String, state: State, sections: Vec<Section>, apply_bg: bool) -> Box<dyn Component> {
    let theme = theme.clone();
    Box::new(FnComponent(move |width| {
        let secs: Vec<Section> = sections.iter().map(|s| Section { label: s.label.clone(), lines: s.lines.clone() }).collect();
        render_output_block(&OutputBlockOptions { header: Some(header.clone()), header_meta: None, state: Some(state), sections: secs, width, apply_bg }, &theme)
    }))
}

fn error_block(theme: &Rc<Theme>, header: String, error_text: &str) -> Box<dyn Component> {
    let lines: Vec<String> = error_text.split('\n').map(|l| theme.fg(ThemeColor::Error, &replace_tabs(l))).collect();
    block_component(theme, header, State::Error, vec![Section { label: None, lines }], true)
}

fn strip_error_prefix(text: &str) -> String {
    // 원본 `.replace(/^Error:\s*/, "")`.
    match text.strip_prefix("Error:") {
        Some(rest) => crate::js::js_trim_start(rest).to_string(),
        None => text.to_string(),
    }
}

fn url_path_part(url: &str) -> String {
    // 원본 `.replace(/^https?:\/\/[^/]+/, "")`.
    let lower = url.to_ascii_lowercase();
    let scheme = if lower.starts_with("https://") { 8 } else if lower.starts_with("http://") { 7 } else { return url.to_string() };
    let rest = &url[scheme..];
    match rest.find('/') {
        Some(i) if i > 0 => rest[i..].to_string(),
        Some(_) => url.to_string(),
        None if !rest.is_empty() => String::new(),
        None => url.to_string(),
    }
}

fn render_read_url_call(args: &Value, theme: &Rc<Theme>) -> Box<dyn Component> {
    let url = args.get("path").filter(|v| !v.is_null()).or_else(|| args.get("url")).map(js_to_string).unwrap_or_default();
    let domain = get_domain(&url);
    let path = truncate(&url_path_part(&url), 50, "…");
    let description = js_trim(&format!("{domain}{}", if path.is_empty() { String::new() } else { format!(" {path}") })).to_string();
    let mut meta: Vec<String> = Vec::new();
    if truthy(args.get("raw")) {
        meta.push("raw".into());
    }
    Box::new(Text::new(render_status_line(&StatusLineOptions { icon: Some(ToolUiStatus::Pending), title: "Read".into(), description: Some(description), meta, ..Default::default() }, theme), 0, 0, None))
}

fn render_read_url_result(result: &ToolResultView, o: &RenderOptions, theme: &Rc<Theme>) -> Box<dyn Component> {
    let details = result.details.as_ref();
    let ds = |k: &str| details.and_then(|d| d.get(k)).and_then(Value::as_str);
    if result.is_error || details.is_none() {
        let raw_error = result.first_text().unwrap_or("");
        let error_text = strip_error_prefix(if raw_error.is_empty() { "No response data" } else { raw_error });
        let url_text = ds("finalUrl").or_else(|| ds("url")).unwrap_or("");
        let description = (!url_text.is_empty()).then(|| format!("{}{}", get_domain(url_text), url_path_part(url_text)));
        let header = render_status_line(&StatusLineOptions { icon: Some(ToolUiStatus::Error), title: "Read".into(), description, ..Default::default() }, theme);
        return error_block(theme, header, &error_text);
    }
    let details = details.unwrap();
    let final_url = ds("finalUrl").unwrap_or("");
    let domain = get_domain(final_url);
    let path = truncate(&url_path_part(final_url), 50, "…");
    let has_redirect = ds("url") != ds("finalUrl");
    let notes: Vec<String> = details.get("notes").and_then(Value::as_array).map(|a| a.iter().map(js_to_string).collect()).unwrap_or_default();
    let meta = OutputMeta::from_details(Some(details));
    let truncation = meta.as_ref().and_then(|m| m.truncation.as_ref());
    let truncated = truthy(details.get("truncated")) || truncation.is_some();
    let header = render_status_line(
        &StatusLineOptions { icon: Some(if truncated { ToolUiStatus::Warning } else { ToolUiStatus::Success }), title: "Read".into(), description: Some(format!("{domain}{}", if path.is_empty() { String::new() } else { format!(" {path}") })), ..Default::default() },
        theme,
    );
    let content_text = match result.content.first() {
        Some(UserContentBlock::Text(t)) => t.text.as_str(),
        _ => "",
    };
    let content_body = if content_text.contains("---\n\n") { content_text.split("---\n\n").skip(1).collect::<Vec<_>>().join("---\n\n") } else { content_text.to_string() };
    let content_lines: Vec<&str> = content_body.split('\n').filter(|l| !js_trim(l).is_empty()).collect();
    let line_count = content_lines.len();
    let char_count = js_trim(&content_body).encode_utf16().count();

    let content_type = ds("contentType").filter(|c| !c.is_empty()).unwrap_or("unknown");
    let method = details.get("method").map_or_else(|| "undefined".to_string(), js_to_string);
    let mut metadata_lines = vec![format!("{} {content_type}", theme.fg(ThemeColor::Muted, "Content-Type:")), format!("{} {method}", theme.fg(ThemeColor::Muted, "Method:"))];
    if has_redirect {
        metadata_lines.push(format!("{} {}", theme.fg(ThemeColor::Muted, "Final URL:"), theme.fg(ThemeColor::MdLinkUrl, final_url)));
    }
    metadata_lines.push(format!("{} {line_count} line{}", theme.fg(ThemeColor::Muted, "Lines:"), if line_count == 1 { "" } else { "s" }));
    metadata_lines.push(format!("{} {char_count}", theme.fg(ThemeColor::Muted, "Chars:")));
    if truncated {
        metadata_lines.push(theme.fg(ThemeColor::Warning, &format!("{} Output truncated", theme.symbol("status.warning"))));
        if let Some(id) = truncation.and_then(|t| t.artifact_id.as_deref()) {
            metadata_lines.push(theme.fg(ThemeColor::Warning, &format_full_output_reference(id)));
        }
    }
    if !notes.is_empty() {
        metadata_lines.push(format!("{} {}", theme.fg(ThemeColor::Muted, "Notes:"), notes.join("; ")));
    }

    let expanded = o.expanded;
    let content_lines: Vec<String> = content_lines.into_iter().map(str::to_string).collect();
    let theme = theme.clone();
    Box::new(FnComponent(move |width| {
        let preview_limit = if expanded { 12 } else { 3 };
        let shown: Vec<&String> = content_lines.iter().take(preview_limit).collect();
        let remaining = content_lines.len() - shown.len();
        let mut preview: Vec<String> = if shown.is_empty() { vec![theme.fg(ThemeColor::Dim, "(no content)")] } else { shown.iter().map(|l| theme.fg(ThemeColor::Dim, js_trim_end(l))).collect() };
        if remaining > 0 {
            let hint = format_expand_hint(&theme, expanded, Some(true));
            preview.push(theme.fg(ThemeColor::Muted, &format!("… {remaining} more lines{}", if hint.is_empty() { String::new() } else { format!(" {hint}") })));
        }
        render_output_block(
            &OutputBlockOptions {
                header: Some(header.clone()),
                header_meta: None,
                state: Some(if truncated { State::Warning } else { State::Success }),
                sections: vec![Section { label: Some(theme.fg(ThemeColor::ToolTitle, "Metadata")), lines: metadata_lines.clone() }, Section { label: Some(theme.fg(ThemeColor::ToolTitle, "Content Preview")), lines: preview }],
                width,
                apply_bg: false,
            },
            &theme,
        )
    }))
}

pub struct ReadRenderer;

impl ToolRenderer for ReadRenderer {
    fn render_call(&self, args: &Value, o: &RenderOptions, theme: &Rc<Theme>) -> Box<dyn Component> {
        let raw = raw_path(Some(args));
        if is_readable_url_path(&raw) {
            return render_read_url_call(args, theme);
        }
        let short = shorten_path(&raw, o.home.as_deref());
        let mut path_display = if short.is_empty() { "…".to_string() } else { short };
        path_display.push_str(&range_suffix(Some(args)));
        Box::new(Text::new(render_status_line(&StatusLineOptions { icon: Some(ToolUiStatus::Pending), title: "Read".into(), description: Some(path_display), ..Default::default() }, theme), 0, 0, None))
    }

    fn render_result(&self, result: &ToolResultView, o: &RenderOptions, theme: &Rc<Theme>, args: Option<&Value>) -> Box<dyn Component> {
        let raw = raw_path(args);
        let details = result.details.as_ref();
        if details.and_then(|d| d.get("kind")).and_then(Value::as_str) == Some("url") || is_readable_url_path(&raw) {
            return render_read_url_result(result, o, theme);
        }
        let home = o.home.as_deref();
        let range = range_suffix(args);
        if result.is_error {
            let raw_error = result.first_text().unwrap_or("");
            let error_text = strip_error_prefix(if raw_error.is_empty() { "Unknown error" } else { raw_error });
            let file_path = shorten_path(&raw, home);
            let title = format!("{}{range}", if file_path.is_empty() { "Read".to_string() } else { format!("Read {file_path}") });
            let header = render_status_line(&StatusLineOptions { icon: Some(ToolUiStatus::Error), title, ..Default::default() }, theme);
            return error_block(theme, header, &error_text);
        }

        let d = |k: &str| details.and_then(|d| d.get(k));
        let raw_text = result.first_text().unwrap_or("");
        let meta = OutputMeta::from_details(details);
        let content_text = d("displayContent").and_then(|dc| dc.get("text")).and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| strip_output_notice(raw_text, meta.as_ref()));
        let has_image = result.content.iter().any(|b| matches!(b, UserContentBlock::Image(_)));
        let file_path = shorten_path(&raw, home);
        let (path_only, sel) = split_path_and_sel(&raw);
        let lang = get_language_from_path(path_only);

        let mut warning_lines: Vec<String> = Vec::new();
        let truncation = meta.as_ref().and_then(|m| m.truncation.as_ref());
        let fallback = d("truncation").filter(|v| truthy(Some(v)));
        if let Some(rp) = d("resolvedPath").filter(|v| truthy(Some(v))) {
            warning_lines.push(theme.fg(ThemeColor::Dim, &wrap_brackets(&format!("Resolved path: {}", js_to_string(rp)), theme)));
        }
        if let Some(t) = truncation {
            if fallback.is_some_and(|f| truthy(f.get("firstLineExceedsLimit"))) {
                let f = fallback.unwrap();
                let bytes = f.get("outputBytes").filter(|v| !v.is_null()).or_else(|| f.get("totalBytes")).and_then(Value::as_f64).unwrap_or(f64::NAN);
                let mut warning = format!("First line exceeds {} limit", format_bytes(bytes));
                if let Some(id) = t.artifact_id.as_deref() {
                    warning.push_str(&format!(". {}", format_full_output_reference(id)));
                }
                warning_lines.push(theme.fg(ThemeColor::Warning, &wrap_brackets(&warning, theme)));
            } else if let Some(w) = format_styled_truncation_warning(meta.as_ref(), theme) {
                warning_lines.push(w);
            }
        }

        let suffix = d("suffixResolution").filter(|v| !v.is_null());
        let suffix_str = |k: &str| suffix.and_then(|s| s.get(k)).and_then(Value::as_str).unwrap_or("");

        if has_image {
            let display_path = if suffix.is_some() {
                shorten_path(suffix_str("to"), home)
            } else if !file_path.is_empty() {
                file_path.clone()
            } else if !raw.is_empty() {
                raw.clone()
            } else {
                "image".to_string()
            };
            let correction = if suffix.is_some() { format!(" {}", theme.fg(ThemeColor::Dim, &format!("(corrected from {})", shorten_path(suffix_str("from"), home)))) } else { String::new() };
            let header = render_status_line(&StatusLineOptions { icon: Some(if suffix.is_some() { ToolUiStatus::Warning } else { ToolUiStatus::Success }), title: "Read".into(), description: Some(format!("{display_path}{correction}")), ..Default::default() }, theme);
            let mut lines: Vec<String> = if content_text.is_empty() { Vec::new() } else { content_text.split('\n').map(|l| theme.fg(ThemeColor::ToolOutput, l)).collect() };
            lines.extend(warning_lines);
            if lines.is_empty() {
                lines = vec![theme.fg(ThemeColor::Dim, "(image)")];
            }
            return block_component(theme, header, State::Success, vec![Section { label: Some(theme.fg(ThemeColor::ToolTitle, "Details")), lines }], true);
        }

        let plain_display_path = if suffix.is_some() { shorten_path(suffix_str("to"), home) } else { file_path };
        let correction = if suffix.is_some() { format!(" {}", theme.fg(ThemeColor::Dim, &format!("(corrected from {})", shorten_path(suffix_str("from"), home)))) } else { String::new() };
        let mut title = if plain_display_path.is_empty() { "Read".to_string() } else { format!("Read {plain_display_path}{correction}") };
        title.push_str(&range);
        if let Some(summary) = d("summary").filter(|v| truthy(Some(v))) {
            let spans = summary.get("elidedSpans").and_then(Value::as_f64).unwrap_or(f64::NAN);
            title.push_str(&format!(" (summary: {} elided span{})", crate::js::js_num_to_string(spans), if spans == 1.0 { "" } else { "s" }));
        }
        if let Some(n) = d("conflictCount").and_then(Value::as_f64).filter(|n| *n > 0.0) {
            title.push_str(&format!(" {}", theme.fg(ThemeColor::Warning, &format!("(⚠ {} conflict{})", crate::js::js_num_to_string(n), if n == 1.0 { "" } else { "s" }))));
        }
        let raw_requested = args.and_then(|a| a.get("raw")) == Some(&Value::Bool(true)) || is_raw_selector(sel);
        let is_markdown = d("contentType").and_then(Value::as_str) == Some("text/markdown") && !raw_requested;
        let output = (!warning_lines.is_empty()).then(|| warning_lines.join("\n"));
        let expanded = o.expanded;
        let theme = theme.clone();
        Box::new(FnComponent(move |width| {
            if is_markdown {
                render_markdown_cell(&MarkdownCellOptions { content: &content_text, index: None, total: None, title: Some(&title), status: Some(CellStatus::Complete), spinner_frame: None, duration: None, output: output.as_deref(), output_max_lines: 6, content_max_lines: 12, expanded, width }, &theme)
            } else {
                render_code_cell(&CodeCellOptions { code: &content_text, language: lang, index: None, total: None, title: Some(&title), status: Some(CellStatus::Complete), spinner_frame: None, duration: None, output: output.as_deref(), output_max_lines: 6, code_max_lines: 12, expanded, width }, &theme)
            }
        }))
    }

    fn merge_call_and_result(&self) -> bool {
        true
    }
}

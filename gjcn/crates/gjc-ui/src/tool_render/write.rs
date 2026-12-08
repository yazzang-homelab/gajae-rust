//! `write` 렌더러(원본 `tools/write.ts:838-1003`). 문법 강조는 `highlight_code`(네이티브 syntect 강조기)를 따르고, SIXEL 통과는 이식하지 않았다.

use std::rc::Rc;

use gjc_core::sanitize::sanitize_text;
use gjc_tui::component::Component;
use gjc_tui::components::Text;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{replace_tabs, truncate_to_width};
use serde_json::Value;

use super::lang_from_path::get_language_from_path;
use super::render_utils::*;
use super::tui_blocks::{StatusLineOptions, render_status_line};
use super::{FnComponent, RenderOptions, ToolRenderer, ToolResultView, truthy};
use crate::js::{js_trim, js_trim_end};
use crate::theme::Theme;
use crate::theme_keys::ThemeColor;
use crate::theme_tui::highlight_code;

// Streaming and final previews share one row budget: a streaming preview taller
// than the collapsed result shrinks the transcript when the call completes, which
// the live frontier pads with blank rows (`#8217`).
const WRITE_PREVIEW_LINES: usize = 6;

fn count_lines(text: &str) -> usize {
    if text.is_empty() { 0 } else { text.split('\n').count() }
}

fn format_line_count_suffix(line_count: usize, theme: &Theme) -> String {
    if line_count == 0 {
        return String::new();
    }
    theme.fg(ThemeColor::Dim, &format!(" · {line_count} line{}", if line_count == 1 { "" } else { "s" }))
}

/// 원본 `displayWriteContent`: 미리보기 전용 정리.
fn display_write_content(content: &str) -> String {
    sanitize_text(content).replace('\r', "")
}

fn pad_start(n: usize, width: usize) -> String {
    format!("{n:>width$}")
}

fn format_streaming_content(content: &str, language: Option<&str>, theme: &Theme) -> String {
    if content.is_empty() {
        return String::new();
    }
    let display = display_write_content(content);
    let lines: Vec<&str> = display.split('\n').collect();
    let total = lines.len();
    let start = total.saturating_sub(WRITE_PREVIEW_LINES);
    let hidden = start;
    let highlighted = highlight_code(&lines[start..].join("\n"), language);
    let width = total.to_string().len();
    let mut text = String::from("\n\n");
    for (i, line) in highlighted.iter().enumerate() {
        let gutter = theme.fg(ThemeColor::Dim, &format!("{}│", pad_start(start + i + 1, width)));
        text.push_str(&format!(" {gutter}{}\n", replace_tabs(line)));
    }
    let earlier = if hidden > 0 {
        format!("{hidden} earlier line{}, ", if hidden == 1 { "" } else { "s" })
    } else {
        String::new()
    };
    text.push_str(&theme.fg(ThemeColor::Dim, &format!("… ({earlier}streaming)")));
    text
}

fn render_content_preview(content: &str, expanded: bool, language: Option<&str>, theme: &Theme) -> String {
    if content.is_empty() {
        return String::new();
    }
    let display = display_write_content(content);
    let raw: Vec<&str> = display.split('\n').collect();
    let total = raw.len();
    let max_lines = if expanded { total } else { total.min(WRITE_PREVIEW_LINES) };
    let highlighted = highlight_code(&raw[..max_lines].join("\n"), language);
    let width = max_lines.to_string().len();
    let hidden = total - max_lines;
    let mut text = String::from("\n\n");
    for (i, line) in highlighted.iter().enumerate() {
        let gutter = theme.fg(ThemeColor::Dim, &format!("{}│", pad_start(i + 1, width)));
        text.push_str(&format!(" {gutter}{}\n", replace_tabs(line)));
    }
    if !expanded && hidden > 0 {
        let hint = format_expand_hint(theme, expanded, Some(hidden > 0));
        let more = format!("{}{}", format_more_items(hidden as f64, "line"), if hint.is_empty() { String::new() } else { format!(" {hint}") });
        text.push_str(&theme.fg(ThemeColor::Dim, &more));
    }
    js_trim_end(&text).to_string()
}

/// `file_path || path || ""`.
fn raw_path(args: Option<&Value>) -> String {
    let g = |k: &str| args.and_then(|a| a.get(k)).filter(|v| truthy(Some(v))).and_then(Value::as_str).map(str::to_string);
    g("file_path").or_else(|| g("path")).unwrap_or_default()
}

pub struct WriteRenderer;

impl ToolRenderer for WriteRenderer {
    fn render_call(&self, args: &Value, o: &RenderOptions, theme: &Rc<Theme>) -> Box<dyn Component> {
        let raw = raw_path(Some(args));
        let file_path = shorten_path(&raw, o.home.as_deref());
        let lang = get_language_from_path(&raw).unwrap_or("text");
        let lang_icon = theme.fg(ThemeColor::Muted, theme.get_lang_icon(Some(lang)));
        let path_display = if file_path.is_empty() { theme.fg(ThemeColor::ToolOutput, "…") } else { theme.fg(ThemeColor::Accent, &file_path) };
        let spinner = o.spinner_frame.map(|f| format_status_icon(ToolUiStatus::Running, theme, Some(f))).unwrap_or_default();
        let mut text = format!("{} {}{lang_icon} {path_display}", format_title("Write", theme), if spinner.is_empty() { String::new() } else { format!("{spinner} ") });
        if let Some(content) = args.get("content").and_then(Value::as_str).filter(|c| !c.is_empty()) {
            text.push_str(&format_streaming_content(content, Some(lang), theme));
        }
        Box::new(Text::new(text, 0, 0, None))
    }

    fn render_result(&self, result: &ToolResultView, o: &RenderOptions, theme: &Rc<Theme>, args: Option<&Value>) -> Box<dyn Component> {
        let raw = raw_path(args);
        let file_path = shorten_path(&raw, o.home.as_deref());
        let file_content = args.and_then(|a| a.get("content")).and_then(Value::as_str).unwrap_or("").to_string();
        let lang = get_language_from_path(&raw);
        let lang_icon = theme.fg(ThemeColor::Muted, theme.get_lang_icon(lang));
        let path_display = if file_path.is_empty() { theme.fg(ThemeColor::ToolOutput, "…") } else { theme.fg(ThemeColor::Accent, &file_path) };
        let line_suffix = format_line_count_suffix(count_lines(&file_content), theme);
        let header = render_status_line(&StatusLineOptions { icon: Some(ToolUiStatus::Success), title: "Write".into(), description: Some(format!("{lang_icon} {path_display}{line_suffix}")), ..Default::default() }, theme);
        let diagnostics = result.details.as_ref().and_then(|d| d.get("diagnostics")).and_then(Diagnostics::from_value);
        let expanded = o.expanded;
        let theme = theme.clone();
        Box::new(FnComponent(move |width| {
            let mut text = header.clone();
            text.push_str(&render_content_preview(&file_content, expanded, lang, &theme));
            if let Some(diag) = &diagnostics {
                let diag_text = format_diagnostics(diag, expanded, &theme, &|fp| theme.get_lang_icon(get_language_from_path(fp)).to_string());
                if !js_trim(&diag_text).is_empty() {
                    let diag_lines: Vec<&str> = diag_text.split('\n').collect();
                    if let Some(first) = diag_lines.iter().position(|l| !js_trim(l).is_empty()) {
                        text.push_str(&format!("\n{}", diag_lines[first..].join("\n")));
                    }
                }
            }
            text.split('\n').map(|l| truncate_to_width(l, width, Ellipsis::Omit, false)).collect()
        }))
    }

    fn merge_call_and_result(&self) -> bool {
        true
    }
}

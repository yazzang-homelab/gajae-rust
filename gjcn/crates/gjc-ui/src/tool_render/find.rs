//! `find` 렌더러(원본 `tools/find.ts:454-583`). 하이퍼링크(OSC 8)는 꺼진 상태(`tui.hyperlinks` 자동 + 비TTY)만 다룬다.

use std::rc::Rc;

use gjc_core::sanitize::sanitize_text;
use gjc_tui::component::Component;
use gjc_tui::components::Text;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::truncate_to_width;
use serde_json::Value;

use super::render_utils::*;
use super::tui_blocks::{FileEntry, StatusLineOptions, TreeListOptions, render_file_list, render_status_line, render_tree_list};
use super::{FnComponent, RenderOptions, ToolRenderer, ToolResultView, js_to_string, one, truthy};
use crate::js::js_trim;
use gjc_tools::meta::format_full_output_reference;
use crate::theme::Theme;
use crate::theme_keys::ThemeColor;

const COLLAPSED_LIST_LIMIT: usize = PREVIEW_COLLAPSED_ITEMS;

fn paths_joined(args: Option<&Value>) -> Option<String> {
    let paths = args?.get("paths")?.as_array()?;
    Some(paths.iter().map(|p| if p.is_null() { String::new() } else { js_to_string(p) }).collect::<Vec<_>>().join(", "))
}

pub struct FindRenderer;

impl ToolRenderer for FindRenderer {
    fn render_call(&self, args: &Value, _o: &RenderOptions, theme: &Rc<Theme>) -> Box<dyn Component> {
        let mut meta: Vec<String> = Vec::new();
        if let Some(limit) = args.get("limit") {
            meta.push(format!("limit:{}", js_to_string(limit)));
        }
        let description = paths_joined(Some(args)).filter(|d| !d.is_empty()).unwrap_or_else(|| "*".into());
        Box::new(Text::new(render_status_line(&StatusLineOptions { icon: Some(ToolUiStatus::Pending), title: "Find".into(), description: Some(description), meta, ..Default::default() }, theme), 0, 0, None))
    }

    fn render_result(&self, result: &ToolResultView, o: &RenderOptions, theme: &Rc<Theme>, args: Option<&Value>) -> Box<dyn Component> {
        let details = result.details.as_ref();
        let d = |k: &str| details.and_then(|d| d.get(k));
        let description = paths_joined(args);
        let text_content = result.first_text();

        if result.is_error || truthy(d("error")) {
            let error_text = d("error").filter(|e| truthy(Some(e))).map(js_to_string).or_else(|| text_content.filter(|t| !t.is_empty()).map(str::to_string)).unwrap_or_else(|| "Unknown error".into());
            return Box::new(Text::new(format_error_message(Some(&error_text), theme), 0, 0, None));
        }

        let expanded = o.expanded;
        if d("fileCount").is_none() {
            if text_content.is_none_or(|t| t.is_empty() || t.contains("No files matching") || t.contains("No files found") || js_trim(t).is_empty()) {
                return Box::new(Text::new(format_empty_message("No files found", theme), 0, 0, None));
            }
            let lines: Vec<String> = text_content.unwrap().split('\n').filter(|l| !js_trim(l).is_empty()).map(sanitize_text).collect();
            let header = render_status_line(&StatusLineOptions { icon: Some(ToolUiStatus::Success), title: "Find".into(), description, meta: vec![format_count("file", lines.len() as f64)], ..Default::default() }, theme);
            let theme = theme.clone();
            return Box::new(FnComponent(move |width| {
                let list = render_tree_list(
                    &TreeListOptions { items: &lines, expanded, max_collapsed: COLLAPSED_LIST_LIMIT, max_collapsed_lines: None, item_type: "file", render_item: &|line, _| one(theme.fg(ThemeColor::Accent, line)) },
                    &theme,
                );
                std::iter::once(header.clone()).chain(list).map(|l| truncate_to_width(&l, width, Ellipsis::Omit, false)).collect()
            }));
        }

        let file_count = d("fileCount").and_then(Value::as_f64).unwrap_or(0.0);
        let meta_obj = d("meta");
        let truncation = d("truncation").filter(|v| !v.is_null()).or_else(|| meta_obj.and_then(|m| m.get("truncation")).filter(|v| !v.is_null()));
        let limits = meta_obj.and_then(|m| m.get("limits"));
        let result_limit = limits.and_then(|l| l.get("resultLimit")).filter(|v| !v.is_null());
        let truncated = truthy(d("truncated")) || truncation.is_some() || truthy(d("resultLimitReached")) || truthy(result_limit);
        let files: Vec<String> = d("files").and_then(Value::as_array).map(|a| a.iter().map(js_to_string).collect()).unwrap_or_default();
        let missing: Vec<String> = d("missingPaths").and_then(Value::as_array).map(|a| a.iter().map(js_to_string).collect()).unwrap_or_default();
        let missing_note = (!missing.is_empty()).then(|| theme.fg(ThemeColor::Warning, &format!("skipped missing: {}", missing.join(", "))));

        if file_count == 0.0 {
            let header = render_status_line(&StatusLineOptions { icon: Some(ToolUiStatus::Warning), title: "Find".into(), description, meta: vec!["0 files".into()], ..Default::default() }, theme);
            let mut lines = vec![header, format_empty_message("No files found", theme)];
            lines.extend(missing_note);
            return Box::new(Text::new(lines.join("\n"), 0, 0, None));
        }
        let mut meta = vec![format_count("file", file_count)];
        if let Some(scope) = d("scopePath").filter(|v| truthy(Some(v))) {
            meta.push(format!("in {}", js_to_string(scope)));
        }
        if truncated {
            meta.push(theme.fg(ThemeColor::Warning, "truncated"));
        }
        let header = render_status_line(&StatusLineOptions { icon: Some(if truncated { ToolUiStatus::Warning } else { ToolUiStatus::Success }), title: "Find".into(), description, meta, ..Default::default() }, theme);

        let mut reasons: Vec<String> = Vec::new();
        if truthy(d("resultLimitReached")) {
            reasons.push(format!("limit {} results", js_to_string(d("resultLimitReached").unwrap())));
        }
        if let Some(rl) = result_limit.filter(|v| truthy(Some(v))) {
            reasons.push(format!("limit {} results", rl.get("reached").map_or_else(|| "undefined".to_string(), js_to_string)));
        }
        if let Some(t) = truncation {
            reasons.push(if t.get("truncatedBy").and_then(Value::as_str) == Some("lines") { "line limit" } else { "size limit" }.into());
            if let Some(id) = t.get("artifactId").filter(|v| truthy(Some(v))) {
                reasons.push(format_full_output_reference(&js_to_string(id)));
            }
        }
        let mut extra: Vec<String> = Vec::new();
        if !reasons.is_empty() {
            extra.push(theme.fg(ThemeColor::Warning, &format!("truncated: {}", reasons.join(", "))));
        }
        extra.extend(missing_note);

        let theme = theme.clone();
        Box::new(FnComponent(move |width| {
            let entries: Vec<FileEntry> = files.iter().map(|f| FileEntry { path: f.clone(), abs_path: None, is_directory: Some(f.ends_with('/')), meta: None }).collect();
            let file_lines = render_file_list(&entries, expanded, COLLAPSED_LIST_LIMIT, true, None, &theme);
            std::iter::once(header.clone()).chain(file_lines).chain(extra.clone()).map(|l| truncate_to_width(&l, width, Ellipsis::Omit, false)).collect()
        }))
    }

    fn merge_call_and_result(&self) -> bool {
        true
    }
    fn inline(&self) -> bool {
        true
    }
}

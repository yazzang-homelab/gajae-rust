//! `search` 렌더러(원본 `tools/search.ts:723-852`).

use std::rc::Rc;

use gjc_core::sanitize::sanitize_text;
use gjc_tui::component::Component;
use gjc_tui::components::Text;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::truncate_to_width;
use serde_json::Value;

use super::grouped_file_tree::render_grouped_file_tree;
use super::render_utils::*;
use super::tui_blocks::{StatusLineOptions, TreeListOptions, render_status_line, render_tree_list};
use super::{FnComponent, RenderOptions, ToolRenderer, ToolResultView, js_to_string, one, truthy};
use crate::js::js_trim;
use gjc_tools::meta::format_full_output_reference;
use crate::theme::Theme;
use crate::theme_keys::ThemeColor;

const COLLAPSED_TEXT_LIMIT: usize = PREVIEW_COLLAPSED_LINES * 2;

pub struct SearchRenderer;

impl ToolRenderer for SearchRenderer {
    fn render_call(&self, args: &Value, _o: &RenderOptions, theme: &Rc<Theme>) -> Box<dyn Component> {
        let mut meta: Vec<String> = Vec::new();
        if let Some(paths) = args.get("paths").and_then(Value::as_array).filter(|p| !p.is_empty()) {
            meta.push(format!("in {}", paths.iter().map(js_to_string).collect::<Vec<_>>().join(", ")));
        }
        if truthy(args.get("i")) {
            meta.push("case:insensitive".into());
        }
        if args.get("gitignore") == Some(&Value::Bool(false)) {
            meta.push("gitignore:false".into());
        }
        if let Some(skip) = args.get("skip").and_then(Value::as_f64).filter(|s| *s > 0.0) {
            meta.push(format!("skip:{}", crate::js::js_num_to_string(skip)));
        }
        if let Some(t) = args.get("timeout").filter(|t| t.as_f64() != Some(5.0)) {
            meta.push(format!("timeout:{}s", js_to_string(t)));
        }
        let pattern = args.get("pattern").filter(|p| truthy(Some(p))).map_or_else(|| "?".to_string(), js_to_string);
        Box::new(Text::new(render_status_line(&StatusLineOptions { icon: Some(ToolUiStatus::Pending), title: "Search".into(), description: Some(pattern), meta, ..Default::default() }, theme), 0, 0, None))
    }

    fn render_result(&self, result: &ToolResultView, o: &RenderOptions, theme: &Rc<Theme>, args: Option<&Value>) -> Box<dyn Component> {
        let details = result.details.as_ref();
        let d = |k: &str| details.and_then(|d| d.get(k));
        let pattern = args.and_then(|a| a.get("pattern")).filter(|p| !p.is_null()).map(js_to_string);
        let expanded = o.expanded;

        if result.is_error || truthy(d("error")) {
            let error_text = d("error").filter(|e| truthy(Some(e))).map(js_to_string).or_else(|| result.first_text().filter(|t| !t.is_empty()).map(str::to_string)).unwrap_or_else(|| "Unknown error".into());
            return Box::new(Text::new(format_error_message(Some(&error_text), theme), 0, 0, None));
        }

        let display_content = d("displayContent").and_then(Value::as_str).filter(|s| !s.is_empty());
        if d("matchCount").is_none() && d("fileCount").is_none() {
            // `details.displayContent ?? text`: 빈 문자열도 `??`을 통과하지만 아래 `!textContent`에서 걸린다.
            let text_content = d("displayContent").and_then(Value::as_str).or_else(|| result.first_text());
            let Some(text) = text_content.filter(|t| !t.is_empty() && *t != "No matches found") else {
                return Box::new(Text::new(format_empty_message("No matches found", theme), 0, 0, None));
            };
            let lines: Vec<String> = text.split('\n').filter(|l| !js_trim(l).is_empty()).map(sanitize_text).collect();
            let header = render_status_line(&StatusLineOptions { icon: Some(ToolUiStatus::Success), title: "Search".into(), description: pattern, meta: vec![format_count("item", lines.len() as f64)], ..Default::default() }, theme);
            let theme = theme.clone();
            return Box::new(FnComponent(move |width| {
                let list = render_tree_list(
                    &TreeListOptions { items: &lines, expanded, max_collapsed: COLLAPSED_TEXT_LIMIT, max_collapsed_lines: Some(COLLAPSED_TEXT_LIMIT), item_type: "item", render_item: &|line, _| one(theme.fg(ThemeColor::ToolOutput, line)) },
                    &theme,
                );
                std::iter::once(header.clone()).chain(list).map(|l| truncate_to_width(&l, width, Ellipsis::Omit, false)).collect()
            }));
        }

        let num = |k: &str| d(k).and_then(Value::as_f64).unwrap_or(0.0);
        let (match_count, file_count) = (num("matchCount"), num("fileCount"));
        let meta_obj = d("meta");
        let truncation = meta_obj.and_then(|m| m.get("truncation")).filter(|v| !v.is_null());
        let column_truncated = meta_obj.and_then(|m| m.get("limits")).and_then(|l| l.get("columnTruncated")).filter(|v| truthy(Some(v)));
        let truncated = truthy(d("truncated")) || truncation.is_some() || column_truncated.is_some();
        let missing: Vec<String> = d("missingPaths").and_then(Value::as_array).map(|a| a.iter().map(js_to_string).collect()).unwrap_or_default();
        let missing_note = (!missing.is_empty()).then(|| theme.fg(ThemeColor::Warning, &format!("skipped missing: {}", missing.join(", "))));

        if match_count == 0.0 {
            let header = render_status_line(&StatusLineOptions { icon: Some(ToolUiStatus::Warning), title: "Search".into(), description: pattern, meta: vec!["0 matches".into()], ..Default::default() }, theme);
            let mut lines = vec![header, format_empty_message("No matches found", theme)];
            lines.extend(missing_note);
            return Box::new(Text::new(lines.join("\n"), 0, 0, None));
        }

        let mut meta = vec![format_count("match", match_count), format_count("file", file_count)];
        if let Some(scope) = d("scopePath").filter(|v| truthy(Some(v))) {
            meta.push(format!("in {}", js_to_string(scope)));
        }
        if truncated {
            meta.push(theme.fg(ThemeColor::Warning, "truncated"));
        }
        let header = render_status_line(&StatusLineOptions { icon: Some(if truncated { ToolUiStatus::Warning } else { ToolUiStatus::Success }), title: "Search".into(), description: pattern, meta, ..Default::default() }, theme);

        let text_content = if d("displayContent").is_some_and(|v| !v.is_null()) { display_content.unwrap_or("") } else { result.first_text().unwrap_or("") };
        let raw_lines: Vec<String> = text_content.split('\n').map(str::to_string).collect();
        let match_groups = split_groups_by_blank_line(&raw_lines);

        let mut reasons: Vec<String> = Vec::new();
        if truthy(d("fileLimitReached")) {
            reasons.push(format!("first {} files (skip to paginate)", js_to_string(d("fileLimitReached").unwrap())));
        }
        if truthy(d("perFileLimitReached")) {
            reasons.push(format!("first {} matches per file", js_to_string(d("perFileLimitReached").unwrap())));
        }
        if let Some(t) = truncation {
            reasons.push(if t.get("truncatedBy").and_then(Value::as_str) == Some("lines") { "line limit" } else { "size limit" }.into());
        }
        if let Some(c) = column_truncated {
            reasons.push(format!("line length {}", c.get("maxColumn").map_or_else(|| "undefined".to_string(), js_to_string)));
        }
        if let Some(id) = truncation.and_then(|t| t.get("artifactId")).filter(|v| truthy(Some(v))) {
            reasons.push(format_full_output_reference(&js_to_string(id)));
        }
        let mut extra: Vec<String> = Vec::new();
        if !reasons.is_empty() {
            extra.push(theme.fg(ThemeColor::Warning, &format!("truncated: {}", reasons.join(", "))));
        }
        extra.extend(missing_note);

        let theme = theme.clone();
        Box::new(FnComponent(move |width| {
            let budget = COLLAPSED_TEXT_LIMIT.saturating_sub(extra.len());
            let match_lines = render_grouped_file_tree(&match_groups, expanded, budget, "match", &theme);
            std::iter::once(header.clone()).chain(match_lines).chain(extra.clone()).map(|l| truncate_to_width(&l, width, Ellipsis::Omit, false)).collect()
        }))
    }

    fn merge_call_and_result(&self) -> bool {
        true
    }
    fn inline(&self) -> bool {
        true
    }
}

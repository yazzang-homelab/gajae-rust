//! `search_tool_bm25` 렌더러(원본 `tools/search-tool-bm25.ts:117-297`).

use std::rc::Rc;

use gjc_tui::component::Component;
use gjc_tui::components::Text;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{replace_tabs, truncate_to_width};
use serde_json::Value;

use super::render_utils::*;
use super::tui_blocks::{StatusLineOptions, TreeListOptions, render_status_line, render_tree_list};
use super::{RenderOptions, ToolRenderer, ToolResultView};
use crate::js::{js_to_fixed, js_trim};
use crate::theme::Theme;
use crate::theme_keys::ThemeColor;

const TOOL_DISCOVERY_TITLE: &str = "Tool Discovery";
const COLLAPSED_MATCH_LIMIT: usize = 5;
const MATCH_LABEL_LEN: usize = 72;
const MATCH_DESCRIPTION_LEN: usize = 96;

fn trunc(s: &str, w: usize) -> String {
    truncate_to_width(s, w, Ellipsis::Unicode, false)
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn render_match_lines(m: &Value, theme: &Theme) -> Vec<String> {
    let server = m.get("server_name").and_then(Value::as_str).filter(|v| !v.is_empty()).map(replace_tabs);
    let label = replace_tabs(s(m, "label"));
    let description = replace_tabs(js_trim(s(m, "description")));
    let mut meta_parts: Vec<String> = Vec::new();
    if let Some(server) = server {
        meta_parts.push(theme.fg(ThemeColor::Muted, &server));
    }
    meta_parts.push(theme.fg(ThemeColor::Dim, &format!("score {}", js_to_fixed(m.get("score").and_then(Value::as_f64).unwrap_or(f64::NAN), 3))));
    let meta_sep = theme.fg(ThemeColor::Dim, theme.sep().dot);
    let meta_suffix = format!(" {}", meta_parts.join(&meta_sep));
    let mut lines = vec![format!("{}{meta_suffix}", theme.fg(ThemeColor::Accent, &trunc(&label, MATCH_LABEL_LEN)))];
    if !description.is_empty() {
        lines.push(theme.fg(ThemeColor::Muted, &trunc(&description, MATCH_DESCRIPTION_LEN)));
    }
    lines
}

fn render_fallback_result(text: &str, theme: &Rc<Theme>) -> Box<dyn Component> {
    let header = render_status_line(&StatusLineOptions { icon: Some(ToolUiStatus::Warning), title: TOOL_DISCOVERY_TITLE.into(), ..Default::default() }, theme);
    let body = if text.is_empty() { "Tool discovery completed" } else { text };
    let mut lines = vec![header];
    lines.extend(body.split('\n').map(|l| theme.fg(ThemeColor::Dim, &trunc(&replace_tabs(l), TRUNCATE_LINE))));
    Box::new(Text::new(lines.join("\n"), 0, 0, None))
}

pub struct SearchToolBm25Renderer;

impl ToolRenderer for SearchToolBm25Renderer {
    fn render_call(&self, args: &Value, _o: &RenderOptions, theme: &Rc<Theme>) -> Box<dyn Component> {
        let query = args.get("query").and_then(Value::as_str).map(|q| replace_tabs(js_trim(q))).unwrap_or_default();
        // 원본 `args.limit ? [...] : []`: 0·없음은 거짓.
        let limit = args.get("limit").and_then(Value::as_f64).filter(|l| *l != 0.0);
        let meta = limit.map(|l| vec![format!("limit:{}", crate::js::js_num_to_string(l))]).unwrap_or_default();
        let description = if query.is_empty() { "(empty query)".to_string() } else { query };
        Box::new(Text::new(render_status_line(&StatusLineOptions { icon: Some(ToolUiStatus::Pending), title: TOOL_DISCOVERY_TITLE.into(), description: Some(description), meta, ..Default::default() }, theme), 0, 0, None))
    }

    fn render_result(&self, result: &ToolResultView, o: &RenderOptions, theme: &Rc<Theme>, _args: Option<&Value>) -> Box<dyn Component> {
        let Some(details) = result.details.as_ref() else {
            let text = result.text_parts().into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n");
            return render_fallback_result(&text, theme);
        };
        let tools: &[Value] = details.get("tools").and_then(Value::as_array).map_or(&[], Vec::as_slice);
        let active = details.get("active_selected_tools").and_then(Value::as_array).map_or(0, Vec::len);
        let num = |k: &str| details.get(k).and_then(Value::as_f64).unwrap_or(f64::NAN);
        let total = num("total_tools");
        let meta = vec![format_count("match", tools.len() as f64), format!("{active} active"), format!("{} total", crate::js::js_num_to_string(total)), format!("limit:{}", crate::js::js_num_to_string(num("limit")))];
        let safe_query = replace_tabs(s(details, "query"));
        let header = render_status_line(
            &StatusLineOptions { icon: Some(if tools.is_empty() { ToolUiStatus::Warning } else { ToolUiStatus::Success }), title: TOOL_DISCOVERY_TITLE.into(), description: Some(trunc(&safe_query, MATCH_LABEL_LEN)), meta, ..Default::default() },
            theme,
        );
        if tools.is_empty() {
            let empty = if total == 0.0 { "No discoverable tools are currently loaded." } else { "No matching tools found." };
            return Box::new(Text::new(format!("{header}\n{}", theme.fg(ThemeColor::Muted, empty)), 0, 0, None));
        }
        let mut lines = vec![header];
        lines.extend(render_tree_list(
            &TreeListOptions { items: tools, expanded: o.expanded, max_collapsed: COLLAPSED_MATCH_LIMIT, max_collapsed_lines: None, item_type: "tool", render_item: &|m, _| render_match_lines(m, theme) },
            theme,
        ));
        Box::new(Text::new(lines.join("\n"), 0, 0, None))
    }

    fn merge_call_and_result(&self) -> bool {
        true
    }
    fn inline(&self) -> bool {
        true
    }
}

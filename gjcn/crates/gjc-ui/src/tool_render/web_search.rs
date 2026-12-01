//! `web_search` 렌더러(원본 `web/search/render.ts`). 도구 결과와 `gjc q`/`gjc web-search` 출력이 같은 함수를 쓴다.

use std::rc::Rc;

use gjc_core::sanitize::sanitize_text;
use gjc_tui::component::Component;
use gjc_tui::components::Text;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{truncate_to_width, visible_width, wrap_text_with_ansi};
use serde_json::Value;

use super::render_utils::*;
use super::tui_blocks::{OutputBlockOptions, Section, State, StatusLineOptions, TreeListOptions, render_output_block, render_status_line, render_tree_list};
use super::{FnComponent, RenderOptions, ToolRenderer, ToolResultView};
use crate::js::js_trim;
use crate::theme::Theme;
use crate::theme_keys::ThemeColor;

const MAX_COLLAPSED_ANSWER_LINES: usize = PREVIEW_COLLAPSED_LINES;
const MAX_EXPANDED_ANSWER_LINES: usize = PREVIEW_EXPANDED_LINES;
const MAX_ANSWER_LINE_LEN: usize = TRUNCATE_LINE;
const MAX_SNIPPET_LINES: usize = 2;
const MAX_SNIPPET_LINE_LEN: usize = TRUNCATE_LINE;
const MAX_COLLAPSED_ITEMS: usize = PREVIEW_COLLAPSED_ITEMS;
const MAX_QUERY_PREVIEW: usize = 2;
const MAX_QUERY_LEN: usize = 90;
const MAX_REQUEST_ID_LEN: usize = 36;
const NO_ANSWER: &str = "No answer text returned";

fn trunc(s: &str, w: usize) -> String {
    truncate_to_width(s, w, Ellipsis::Unicode, false)
}

/// 원본 `renderSearchResult`의 세 번째 인자(`args`). 도구 렌더러는 도구 인자의 `query`만 넘긴다.
#[derive(Clone, Debug, Default)]
pub struct SearchRenderArgs {
    pub query: Option<String>,
    pub allow_long_answer: bool,
    pub max_answer_lines: Option<usize>,
}

fn non_blank_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !js_trim(s).is_empty())
}

/// 원본 `renderFallbackText`: `details.response`가 없을 때 응답 글을 줄 목록으로 보인다.
fn render_fallback_text(content_text: &str, expanded: bool, theme: &Theme) -> Box<dyn Component> {
    let lines: Vec<&str> = content_text.split('\n').filter(|l| !js_trim(l).is_empty()).collect();
    let max_lines = if expanded { lines.len() } else { lines.len().min(6) };
    let display: Vec<String> = lines[..max_lines].iter().map(|l| trunc(js_trim(l), 110)).collect();
    let remaining = lines.len() - display.len();
    let header_icon = format_status_icon(ToolUiStatus::Warning, theme, None);
    let expand_hint = format_expand_hint(theme, expanded, Some(remaining > 0));
    let mut text = format!("{header_icon} {}{expand_hint}", theme.fg(ThemeColor::Dim, "Response"));
    if display.is_empty() {
        text.push_str(&format!("\n {} {}", theme.fg(ThemeColor::Dim, theme.tree().last), theme.fg(ThemeColor::Muted, "No response data")));
        return Box::new(Text::new(text, 0, 0, None));
    }
    for (i, line) in display.iter().enumerate() {
        let is_last = i == display.len() - 1 && remaining == 0;
        let branch = if is_last { theme.tree().last } else { theme.tree().branch };
        text.push_str(&format!("\n {} {}", theme.fg(ThemeColor::Dim, branch), theme.fg(ThemeColor::Dim, line)));
    }
    if !expanded && remaining > 0 {
        text.push_str(&format!("\n {} {}", theme.fg(ThemeColor::Dim, theme.tree().last), theme.fg(ThemeColor::Muted, &format_more_items(remaining as f64, "line"))));
    }
    Box::new(Text::new(text, 0, 0, None))
}

/// 원본 `renderSearchResult`.
pub fn render_search_result(result: &ToolResultView, expanded: bool, theme: &Rc<Theme>, args: &SearchRenderArgs) -> Box<dyn Component> {
    let details = result.details.as_ref();
    if let Some(error) = details.and_then(|d| d.get("error")).filter(|e| super::truthy(Some(e))) {
        return Box::new(Text::new(theme.fg(ThemeColor::Error, &format!("Error: {}", super::js_to_string(error))), 0, 0, None));
    }
    let raw_text = result.first_text().map(js_trim).unwrap_or("").to_string();
    let Some(response) = details.and_then(|d| d.get("response")).filter(|r| super::truthy(Some(r))) else {
        return render_fallback_text(&raw_text, expanded, theme);
    };
    let sources: Vec<Value> = response.get("sources").and_then(Value::as_array).cloned().unwrap_or_default();
    let source_count = sources.len();
    let citation_count = response.get("citations").and_then(Value::as_array).map_or(0, Vec::len);
    let search_queries: Vec<String> = response.get("searchQueries").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    let provider = response.get("provider").and_then(Value::as_str).unwrap_or("");
    let answer_text = response.get("answer").and_then(Value::as_str).map(js_trim).unwrap_or("");
    let content_text = if answer_text.is_empty() { raw_text.clone() } else { answer_text.to_string() };
    let answer_lines: Vec<String> = content_text.split('\n').filter(|l| !js_trim(l).is_empty()).map(|l| js_trim(l).to_string()).collect();
    let total_answer_lines = answer_lines.len();
    let provider_label = if provider != "none" { gjc_tools::web_search::label_of(provider) } else { "None".to_string() };
    let query_preview = match args.query.as_deref().filter(|q| !q.is_empty()) {
        Some(q) => Some(trunc(q, 80)),
        None => search_queries.first().filter(|q| !q.is_empty()).map(|q| trunc(q, 80)),
    };
    let header = render_status_line(
        &StatusLineOptions {
            icon: Some(if source_count > 0 { ToolUiStatus::Success } else { ToolUiStatus::Warning }),
            title: "Web Search".into(),
            description: Some(provider_label.clone()),
            meta: vec![format_count("source", source_count as f64)],
            ..Default::default()
        },
        theme,
    );

    let label = |k: &str| theme.fg(ThemeColor::Muted, k);
    let text = |v: &str| theme.fg(ThemeColor::Text, v);
    let mut meta_lines = vec![format!("{} {}", label("Provider:"), text(&provider_label))];
    if let Some(warning) = details.and_then(|d| d.get("warning")).and_then(Value::as_str).filter(|s| !s.is_empty()) {
        meta_lines.push(format!("{} {}", label("Fallback:"), theme.fg(ThemeColor::Warning, &trunc(warning, 110))));
    }
    if let Some(auth) = response.get("authMode").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        let shown = match auth {
            "oauth" => "OAuth",
            "api_key" => "API key",
            other => other,
        };
        meta_lines.push(format!("{} {}", label("Auth:"), text(shown)));
    }
    if let Some(model) = response.get("model").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        meta_lines.push(format!("{} {}", label("Model:"), text(model)));
    }
    meta_lines.push(format!("{} {}", label("Sources:"), text(&source_count.to_string())));
    if citation_count > 0 {
        meta_lines.push(format!("{} {}", label("Citations:"), text(&citation_count.to_string())));
    }
    if let Some(usage) = response.get("usage").filter(|u| super::truthy(Some(u))) {
        let parts: Vec<String> = [
            ("inputTokens", "in"),
            ("outputTokens", "out"),
            ("totalTokens", "total"),
            ("searchRequests", "search"),
            ("xSearchRequests", "x"),
            ("imageSearchRequests", "image"),
            ("imageUnderstandingRequests", "view"),
            ("videoUnderstandingRequests", "video"),
        ]
        .iter()
        .filter_map(|(key, tag)| usage.get(*key).filter(|v| !v.is_null()).map(|v| format!("{tag} {}", super::js_to_string(v))))
        .collect();
        if !parts.is_empty() {
            meta_lines.push(format!("{} {}", label("Usage:"), text(&parts.join(theme.sep().dot))));
        }
    }
    if let Some(request_id) = response.get("requestId").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        meta_lines.push(format!("{} {}", label("Request:"), text(&trunc(request_id, MAX_REQUEST_ID_LEN))));
    }
    if !search_queries.is_empty() {
        let list: Vec<String> = search_queries.iter().take(MAX_QUERY_PREVIEW).map(|q| trunc(q, MAX_QUERY_LEN)).collect();
        let suffix = if search_queries.len() > MAX_QUERY_PREVIEW { "…" } else { "" };
        meta_lines.push(format!("{} {}{suffix}", label("Queries:"), text(&list.join("; "))));
    }

    let theme = theme.clone();
    let args = args.clone();
    Box::new(FnComponent(move |width| {
        let theme = &*theme;
        let answer_limit = if expanded { MAX_EXPANDED_ANSWER_LINES } else { MAX_COLLAPSED_ANSWER_LINES };
        let answer_preview: Vec<String> = if content_text.is_empty() {
            Vec::new()
        } else if args.allow_long_answer {
            answer_lines.iter().take(args.max_answer_lines.unwrap_or(answer_lines.len())).cloned().collect()
        } else {
            get_preview_lines(&content_text, answer_limit, MAX_ANSWER_LINE_LEN, Ellipsis::Unicode)
        };
        let remaining_answer = total_answer_lines.saturating_sub(answer_preview.len());

        let render_source = |src: &Value, _: &super::tui_blocks::TreeContext| -> Vec<String> {
            let title_text = non_blank_str(src, "title").or_else(|| non_blank_str(src, "url")).unwrap_or("Untitled");
            let title = trunc(title_text, MAX_SNIPPET_LINE_LEN);
            let url = src.get("url").and_then(Value::as_str).unwrap_or("");
            let domain = if url.is_empty() { String::new() } else { get_domain(url) };
            let mut age = format_age(src.get("ageSeconds").and_then(Value::as_f64));
            if age.is_empty() {
                age = src.get("publishedDate").and_then(Value::as_str).unwrap_or("").to_string();
            }
            let mut meta_parts: Vec<String> = Vec::new();
            if !domain.is_empty() {
                meta_parts.push(theme.fg(ThemeColor::Dim, &format!("({domain})")));
            }
            if let Some(author) = non_blank_str(src, "author") {
                meta_parts.push(theme.fg(ThemeColor::Muted, &trunc(js_trim(author), 40)));
            }
            if !age.is_empty() {
                meta_parts.push(theme.fg(ThemeColor::Muted, &age));
            }
            let meta_sep = theme.fg(ThemeColor::Dim, theme.sep().dot);
            let meta_suffix = if meta_parts.is_empty() { String::new() } else { format!(" {}", meta_parts.join(&meta_sep)) };
            let mut lines = vec![trunc(&format!("{}{meta_suffix}", theme.fg(ThemeColor::Accent, &title)), MAX_SNIPPET_LINE_LEN)];
            if let Some(snippet) = non_blank_str(src, "snippet") {
                for line in get_preview_lines(snippet, MAX_SNIPPET_LINES, MAX_SNIPPET_LINE_LEN, Ellipsis::Unicode) {
                    lines.push(theme.fg(ThemeColor::Muted, &format!("{} {line}", theme.format().dash)));
                }
            }
            if !url.is_empty() {
                lines.push(theme.fg(ThemeColor::MdLinkUrl, &trunc(url, MAX_SNIPPET_LINE_LEN)));
            }
            lines
        };
        let source_tree = render_tree_list(&TreeListOptions { items: &sources, expanded, max_collapsed: MAX_COLLAPSED_ITEMS, max_collapsed_lines: None, item_type: "source", render_item: &render_source }, theme);

        let border_color = if source_count > 0 { ThemeColor::Dim } else { ThemeColor::Warning };
        let content_prefix = theme.fg(border_color, &format!("{} ", theme.box_sharp().vertical));
        let content_suffix = theme.fg(border_color, theme.box_sharp().vertical);
        let content_width = width.saturating_sub(visible_width(&content_prefix) + visible_width(&content_suffix));
        let answer_items: Vec<String> = if answer_preview.is_empty() { vec![NO_ANSWER.to_string()] } else { answer_preview.iter().map(|l| sanitize_text(l)).collect() };
        let render_answer = |line: &String, _: &super::tui_blocks::TreeContext| -> Vec<String> {
            let colored = if line == NO_ANSWER { theme.fg(ThemeColor::Muted, line) } else { theme.fg(ThemeColor::Dim, line) };
            if !args.allow_long_answer {
                return vec![colored];
            }
            // 원본은 미리 그릴 때 `continuePrefix`가 빈 문자열이라 내용 폭 그대로 접는다.
            wrap_text_with_ansi(&colored, content_width.max(10))
        };
        let mut answer_tree = render_tree_list(&TreeListOptions { items: &answer_items, expanded: true, max_collapsed: answer_items.len(), max_collapsed_lines: None, item_type: "line", render_item: &render_answer }, theme);
        if remaining_answer > 0 {
            answer_tree.push(theme.fg(ThemeColor::Muted, &format_more_items(remaining_answer as f64, "line")));
        }

        let mut sections = Vec::new();
        if let Some(q) = &query_preview {
            sections.push(Section { label: None, lines: vec![format!("{} {}", theme.fg(ThemeColor::Muted, "Query:"), theme.fg(ThemeColor::Text, q))] });
        }
        sections.push(Section { label: Some(theme.fg(ThemeColor::ToolTitle, "Answer")), lines: answer_tree });
        sections.push(Section { label: Some(theme.fg(ThemeColor::ToolTitle, "Sources")), lines: if source_tree.is_empty() { vec![theme.fg(ThemeColor::Muted, "No sources returned")] } else { source_tree } });
        sections.push(Section { label: Some(theme.fg(ThemeColor::ToolTitle, "Metadata")), lines: meta_lines.clone() });
        let mut o = OutputBlockOptions::new(width);
        o.header = Some(header.clone());
        o.state = Some(if source_count > 0 { State::Success } else { State::Warning });
        o.sections = sections;
        render_output_block(&o, theme)
    }))
}

pub struct WebSearchRenderer;

impl ToolRenderer for WebSearchRenderer {
    fn render_call(&self, args: &Value, _o: &RenderOptions, theme: &Rc<Theme>) -> Box<dyn Component> {
        let query = trunc(args.get("query").and_then(Value::as_str).unwrap_or(""), 80);
        Box::new(Text::new(render_status_line(&StatusLineOptions { icon: Some(ToolUiStatus::Pending), title: "Web Search".into(), description: Some(query), ..Default::default() }, theme), 0, 0, None))
    }

    fn render_result(&self, result: &ToolResultView, o: &RenderOptions, theme: &Rc<Theme>, args: Option<&Value>) -> Box<dyn Component> {
        // 원본은 `renderResult`에 들어온 `args`를 그대로 세 번째 인자로 쓴다(`gjc q`는 `allowLongAnswer`·`maxAnswerLines`를 싣는다).
        let get = |k: &str| args.and_then(|a| a.get(k));
        let render_args = SearchRenderArgs {
            query: get("query").and_then(Value::as_str).map(str::to_string),
            allow_long_answer: super::truthy(get("allowLongAnswer")),
            max_answer_lines: get("maxAnswerLines").and_then(Value::as_u64).map(|n| n as usize),
        };
        render_search_result(result, o.expanded, theme, &render_args)
    }

    fn merge_call_and_result(&self) -> bool {
        true
    }
}

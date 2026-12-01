//! `ask` 렌더러(원본 `tools/ask.ts:1886-2176`).
//!
//! 심화 면접 질문(`deep-interview/render-middleware.ts`)은 `crate::deep_interview`가 구획으로 그리고 선택지에 번호를 붙인다.

use std::rc::Rc;

use gjc_tui::component::{Component, Container, component_ref};
use gjc_tui::components::{DefaultTextStyle, Markdown, Text, render_inline_markdown};
use gjc_tui::utils::{visible_width, wrap_text_with_ansi};
use serde_json::Value;

use super::render_utils::*;
use super::tui_blocks::{StatusLineOptions, render_status_line};
use super::{RenderOptions, ToolRenderer, ToolResultView, js_to_string, truthy};
use crate::deep_interview::{format_numbered_option_label, is_deep_ask_question, render_ask_question};
use crate::theme::Theme;
use crate::theme_keys::ThemeColor;
use crate::theme_tui::get_markdown_theme;

struct AskOptionList {
    entries: Vec<(String, String)>,
}

impl Component for AskOptionList {
    fn render(&mut self, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        for (prefix, label) in &self.entries {
            let prefix_width = visible_width(prefix);
            let available = width.saturating_sub(prefix_width).max(1);
            let wrapped = wrap_text_with_ansi(label, available);
            let continuation = " ".repeat(prefix_width);
            for (i, w) in wrapped.iter().enumerate() {
                lines.push(format!("{}{w}", if i == 0 { prefix } else { &continuation }));
            }
        }
        lines
    }
}

/// 원본 `renderCustomInput`.
fn render_custom_input(theme: &Theme, prefix: &str, custom_input: &str, is_last_entry: bool, include_leading_newline: bool) -> String {
    let lines: Vec<&str> = custom_input.split('\n').collect();
    let branch = if is_last_entry { theme.tree().last } else { theme.tree().branch };
    let mut text = format!(
        "{}{prefix}{} {} {}",
        if include_leading_newline { "\n" } else { "" },
        theme.fg(ThemeColor::Dim, branch),
        theme.styled_symbol("status.success", ThemeColor::Success),
        theme.fg(ThemeColor::ToolOutput, lines[0])
    );
    let continuation_indent = if is_last_entry { "   ".to_string() } else { format!("{}  ", theme.fg(ThemeColor::Dim, theme.tree().vertical)) };
    for line in &lines[1..] {
        text.push_str(&format!("\n{prefix}{continuation_indent}   {}", theme.fg(ThemeColor::ToolOutput, line)));
    }
    text
}

fn accent_style(theme: &Rc<Theme>) -> DefaultTextStyle {
    let t = theme.clone();
    DefaultTextStyle { color: Some(Rc::new(move |v| t.fg(ThemeColor::Accent, v))), ..Default::default() }
}

fn question_markdown(question: &str, padding_x: usize, theme: &Rc<Theme>) -> Markdown {
    Markdown::new(question, padding_x, 0, get_markdown_theme(), Some(accent_style(theme)), 2)
}

/// 원본 `renderDeepInterviewAskQuestion(q) ?? new Markdown(q, padding, 0, mdTheme, accentStyle)`: (구성 요소, 심화 면접 구획 여부).
fn question_component(question: &str, padding_x: usize, theme: &Rc<Theme>) -> (gjc_tui::component::ComponentRef, bool) {
    match render_ask_question(question, theme) {
        Some(c) => (component_ref(c), true),
        None => (component_ref(question_markdown(question, padding_x, theme)), false),
    }
}

fn inline_label(label: &str, theme: &Rc<Theme>, color: ThemeColor) -> String {
    let t = theme.clone();
    render_inline_markdown(label, &get_markdown_theme(), Some(Rc::new(move |v| t.fg(color, v))))
}

fn text(s: impl Into<String>) -> gjc_tui::component::ComponentRef {
    component_ref(Text::new(s, 0, 0, None))
}

fn option_labels(options: Option<&Value>) -> Vec<String> {
    options.and_then(Value::as_array).map(|a| a.iter().map(|o| o.get("label").map_or_else(|| "undefined".to_string(), js_to_string)).collect()).unwrap_or_default()
}

fn str_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).map(|a| a.iter().map(js_to_string).collect()).unwrap_or_default()
}

fn defined(v: Option<&Value>) -> bool {
    v.is_some()
}

fn fallback_text(result: &ToolResultView) -> String {
    // 원본 `content[0]`이 text이고 비어 있지 않을 때만.
    match result.content.first() {
        Some(gjc_core::message::UserContentBlock::Text(t)) if !t.text.is_empty() => t.text.clone(),
        _ => String::new(),
    }
}

pub struct AskRenderer;

impl ToolRenderer for AskRenderer {
    fn render_call(&self, args: &Value, _o: &RenderOptions, theme: &Rc<Theme>) -> Box<dyn Component> {
        let label = format_title("Ask", theme);

        if let Some(questions) = args.get("questions").and_then(Value::as_array).filter(|q| !q.is_empty()) {
            let mut container = Container::new();
            container.add_child(text(format!("{label} {}", theme.fg(ThemeColor::Muted, &format!("{} questions", questions.len())))));
            for (i, q) in questions.iter().enumerate() {
                let is_last_q = i == questions.len() - 1;
                let q_branch = if is_last_q { theme.tree().last } else { theme.tree().branch };
                let continuation = if is_last_q { " " } else { theme.tree().vertical };
                let q_options = q.get("options").and_then(Value::as_array).filter(|o| !o.is_empty());
                let mut meta: Vec<String> = Vec::new();
                if truthy(q.get("multi")) {
                    meta.push("multi".into());
                }
                if let Some(o) = q_options {
                    meta.push(format!("options:{}", o.len()));
                }
                let meta_str = if meta.is_empty() { String::new() } else { theme.fg(ThemeColor::Dim, &format!(" · {}", meta.join(" · "))) };
                let id = q.get("id").map_or_else(|| "undefined".to_string(), js_to_string);
                container.add_child(text(format!(" {} {}{meta_str}", theme.fg(ThemeColor::Dim, q_branch), theme.fg(ThemeColor::Dim, &format!("[{id}]")))));
                let q_text = q.get("question").map_or_else(|| "undefined".to_string(), js_to_string);
                let (q_component, rendered_deep) = question_component(&q_text, 3, theme);
                container.add_child(q_component);
                if q_options.is_some() {
                    let number = rendered_deep || is_deep_ask_question(&q_text);
                    let labels = option_labels(q.get("options"));
                    let entries = labels
                        .iter()
                        .enumerate()
                        .map(|(j, opt)| {
                            let opt_branch = if j == labels.len() - 1 { theme.tree().last } else { theme.tree().branch };
                            (
                                format!(" {}   {} {} ", theme.fg(ThemeColor::Dim, continuation), theme.fg(ThemeColor::Dim, opt_branch), theme.fg(ThemeColor::Dim, theme.checkbox().unchecked)),
                                inline_label(&if number { format_numbered_option_label(opt, j) } else { opt.clone() }, theme, ThemeColor::Muted),
                            )
                        })
                        .collect();
                    container.add_child(component_ref(AskOptionList { entries }));
                }
            }
            return Box::new(container);
        }

        let Some(question) = args.get("question").filter(|q| truthy(Some(q))).map(js_to_string) else {
            return Box::new(Text::new(format_error_message(Some("No question provided"), theme), 0, 0, None));
        };
        let mut container = Container::new();
        let options = args.get("options").and_then(Value::as_array).filter(|o| !o.is_empty());
        let mut meta: Vec<String> = Vec::new();
        if truthy(args.get("multi")) {
            meta.push("multi".into());
        }
        if let Some(o) = options {
            meta.push(format!("options:{}", o.len()));
        }
        container.add_child(text(format!("{label}{}", format_meta(&meta, theme))));
        let (q_component, rendered_deep) = question_component(&question, 1, theme);
        container.add_child(q_component);
        if options.is_some() {
            let number = rendered_deep || is_deep_ask_question(&question);
            let labels = option_labels(args.get("options"));
            let entries = labels
                .iter()
                .enumerate()
                .map(|(i, opt)| {
                    let branch = if i == labels.len() - 1 { theme.tree().last } else { theme.tree().branch };
                    (format!(" {} {} ", theme.fg(ThemeColor::Dim, branch), theme.fg(ThemeColor::Dim, theme.checkbox().unchecked)), inline_label(&if number { format_numbered_option_label(opt, i) } else { opt.clone() }, theme, ThemeColor::Muted))
                })
                .collect();
            container.add_child(component_ref(AskOptionList { entries }));
        }
        Box::new(container)
    }

    fn render_result(&self, result: &ToolResultView, _o: &RenderOptions, theme: &Rc<Theme>, _args: Option<&Value>) -> Box<dyn Component> {
        let Some(details) = result.details.as_ref() else {
            let header = render_status_line(&StatusLineOptions { icon: Some(ToolUiStatus::Warning), title: "Ask".into(), ..Default::default() }, theme);
            return Box::new(Text::new(format!("{header}\n{}", theme.fg(ThemeColor::Dim, &fallback_text(result))), 0, 0, None));
        };

        if let Some(results) = details.get("results").and_then(Value::as_array).filter(|r| !r.is_empty()) {
            let has_sel = |r: &Value| defined(r.get("clarificationQuestion")) || defined(r.get("customInput")) || !str_list(r.get("selectedOptions")).is_empty();
            let any = results.iter().any(has_sel);
            let header = render_status_line(&StatusLineOptions { icon: Some(if any { ToolUiStatus::Success } else { ToolUiStatus::Warning }), title: "Ask".into(), meta: vec![format!("{} questions", results.len())], ..Default::default() }, theme);
            let mut container = Container::new();
            container.add_child(text(header));
            for (i, r) in results.iter().enumerate() {
                let is_last_question = i == results.len() - 1;
                let branch = if is_last_question { theme.tree().last } else { theme.tree().branch };
                let continuation = if is_last_question { "   ".to_string() } else { format!("{}  ", theme.fg(ThemeColor::Dim, theme.tree().vertical)) };
                let status_icon = if has_sel(r) { theme.styled_symbol("status.success", ThemeColor::Success) } else { theme.styled_symbol("status.warning", ThemeColor::Warning) };
                let id = r.get("id").map_or_else(|| "undefined".to_string(), js_to_string);
                container.add_child(text(format!(" {} {status_icon} {}", theme.fg(ThemeColor::Dim, branch), theme.fg(ThemeColor::Dim, &format!("[{id}]")))));
                container.add_child(question_component(&r.get("question").map_or_else(|| "undefined".to_string(), js_to_string), 3, theme).0);

                let selected = str_list(r.get("selectedOptions"));
                let custom = r.get("customInput");
                let clar = r.get("clarificationQuestion");
                let answer_lines: Vec<String> = selected
                    .iter()
                    .enumerate()
                    .map(|(j, s)| {
                        let is_last = j == selected.len() - 1 && !defined(custom) && !defined(clar);
                        let opt_branch = if is_last { theme.tree().last } else { theme.tree().branch };
                        format!("{continuation}{} {} {}", theme.fg(ThemeColor::Dim, opt_branch), theme.fg(ThemeColor::Success, theme.checkbox().checked), inline_label(s, theme, ThemeColor::ToolOutput))
                    })
                    .collect();
                if !answer_lines.is_empty() {
                    container.add_child(text(answer_lines.join("\n")));
                }
                if let Some(c) = custom {
                    container.add_child(text(render_custom_input(theme, &continuation, &js_to_string(c), true, false)));
                } else if let Some(c) = clar {
                    container.add_child(text(render_custom_input(theme, &continuation, &format!("Clarification: {}", js_to_string(c)), true, false)));
                } else if selected.is_empty() {
                    container.add_child(text(format!("{continuation}{} {} {}", theme.fg(ThemeColor::Dim, theme.tree().last), theme.styled_symbol("status.warning", ThemeColor::Warning), theme.fg(ThemeColor::Warning, "Cancelled"))));
                }
            }
            return Box::new(container);
        }

        let Some(question) = details.get("question").filter(|q| truthy(Some(q))).map(js_to_string) else {
            return Box::new(Text::new(fallback_text(result), 0, 0, None));
        };
        let selected = str_list(details.get("selectedOptions"));
        let custom = details.get("customInput");
        let clar = details.get("clarificationQuestion");
        let has_selection = defined(clar) || defined(custom) || !selected.is_empty();
        let header = render_status_line(&StatusLineOptions { icon: Some(if has_selection { ToolUiStatus::Success } else { ToolUiStatus::Warning }), title: "Ask".into(), ..Default::default() }, theme);
        let mut container = Container::new();
        container.add_child(text(header));
        container.add_child(question_component(&question, 1, theme).0);
        let answer_lines: Vec<String> = selected
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let is_last = i == selected.len() - 1 && !defined(custom) && !defined(clar);
                let branch = if is_last { theme.tree().last } else { theme.tree().branch };
                format!(" {} {} {}", theme.fg(ThemeColor::Dim, branch), theme.fg(ThemeColor::Success, theme.checkbox().checked), inline_label(s, theme, ThemeColor::ToolOutput))
            })
            .collect();
        if !answer_lines.is_empty() {
            container.add_child(text(answer_lines.join("\n")));
        }
        if let Some(c) = custom {
            container.add_child(text(render_custom_input(theme, " ", &js_to_string(c), true, false)));
        } else if let Some(c) = clar {
            container.add_child(text(render_custom_input(theme, " ", &format!("Clarification: {}", js_to_string(c)), true, false)));
        } else if selected.is_empty() {
            container.add_child(text(format!(" {} {} {}", theme.fg(ThemeColor::Dim, theme.tree().last), theme.styled_symbol("status.warning", ThemeColor::Warning), theme.fg(ThemeColor::Warning, "Cancelled"))));
        }
        Box::new(container)
    }
}

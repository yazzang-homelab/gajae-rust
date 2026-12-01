//! `todo_write` 렌더러(원본 `tools/todo-write.ts:626-798`).

use std::rc::Rc;

use gjc_tui::component::Component;
use gjc_tui::components::Text;
use serde_json::Value;

use super::render_utils::*;
use super::tui_blocks::{StatusLineOptions, TreeListOptions, render_status_line, render_tree_list};
use super::{RenderOptions, ToolRenderer, ToolResultView, js_to_string, one, truthy};
use crate::theme::Theme;
use crate::theme_keys::ThemeColor;

fn to_superscript(n: usize) -> String {
    n.to_string()
        .chars()
        .map(|d| match d {
            '0' => '\u{2070}',
            '1' => '\u{00b9}',
            '2' => '\u{00b2}',
            '3' => '\u{00b3}',
            '4' => '\u{2074}',
            '5' => '\u{2075}',
            '6' => '\u{2076}',
            '7' => '\u{2077}',
            '8' => '\u{2078}',
            '9' => '\u{2079}',
            c => c,
        })
        .collect()
}

/// 원본 `phaseRomanNumeral`.
pub fn phase_roman_numeral(one_based: usize) -> String {
    const PAIRS: [(usize, &str); 13] = [(1000, "M"), (900, "CM"), (500, "D"), (400, "CD"), (100, "C"), (90, "XC"), (50, "L"), (40, "XL"), (10, "X"), (9, "IX"), (5, "V"), (4, "IV"), (1, "I")];
    let mut out = String::new();
    let mut rem = one_based;
    for (value, sym) in PAIRS {
        while rem >= value {
            out.push_str(sym);
            rem -= value;
        }
    }
    out
}

/// 원본 `formatPhaseDisplayName`.
pub fn format_phase_display_name(name: &str, one_based: usize) -> String {
    format!("{}. {name}", phase_roman_numeral(one_based))
}

/// 원본 `noteDisplayText`.
fn note_display_text(note: &Value) -> String {
    match note {
        Value::String(s) => s.clone(),
        Value::Object(_) | Value::Array(_) => serde_json::to_string(note).unwrap_or_else(|_| "[unrenderable note]".into()),
        other => js_to_string(other),
    }
}

fn notes_of(item: &Value) -> &[Value] {
    item.get("notes").and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn note_marker(count: usize, theme: &Theme) -> String {
    if count == 0 {
        return String::new();
    }
    theme.fg(ThemeColor::Dim, &theme.italic(&format!(" \u{207a}{}", to_superscript(count))))
}

fn format_todo_line(item: &Value, theme: &Theme, prefix: &str) -> String {
    let cb = theme.checkbox();
    let marker = note_marker(notes_of(item).len(), theme);
    let content = item.get("content").map_or_else(|| "undefined".to_string(), js_to_string);
    match item.get("status").and_then(Value::as_str) {
        Some("completed") => theme.fg(ThemeColor::Success, &format!("{prefix}{} {}", cb.checked, theme.strikethrough(&content))) + &marker,
        Some("in_progress") => theme.fg(ThemeColor::Accent, &format!("{prefix}{} {content}", cb.unchecked)) + &marker,
        Some("abandoned") => theme.fg(ThemeColor::Error, &format!("{prefix}{} {}", cb.unchecked, theme.strikethrough(&content))) + &marker,
        _ => theme.fg(ThemeColor::Dim, &format!("{prefix}{} {content}", cb.unchecked)) + &marker,
    }
}

fn render_note_attachments(phases: &[&Value], theme: &Theme) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for phase in phases {
        for task in tasks_of(phase) {
            let notes = notes_of(task);
            if task.get("status").and_then(Value::as_str) != Some("in_progress") || notes.is_empty() {
                continue;
            }
            let bar = theme.fg(ThemeColor::Dim, theme.tree().vertical);
            let content = task.get("content").map_or_else(|| "undefined".to_string(), js_to_string);
            let title = theme.fg(ThemeColor::Dim, &theme.italic(&format!("§ notes — {content}")));
            lines.push(String::new());
            lines.push(format!("  {title}"));
            for (j, note) in notes.iter().enumerate() {
                if j > 0 {
                    lines.push(format!("  {bar}"));
                }
                for note_line in note_display_text(note).split('\n') {
                    lines.push(format!("  {bar} {}", theme.fg(ThemeColor::Dim, note_line)));
                }
            }
        }
    }
    lines
}

fn tasks_of(phase: &Value) -> &[Value] {
    phase.get("tasks").and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

pub struct TodoWriteRenderer;

impl ToolRenderer for TodoWriteRenderer {
    fn render_call(&self, args: &Value, _o: &RenderOptions, theme: &Rc<Theme>) -> Box<dyn Component> {
        let ops: Vec<String> = match args.get("ops").and_then(Value::as_array) {
            Some(entries) => entries
                .iter()
                .map(|entry| {
                    let mut parts = vec![entry.get("op").filter(|v| !v.is_null()).map_or_else(|| "update".to_string(), js_to_string)];
                    if let Some(task) = entry.get("task").filter(|v| truthy(Some(v))) {
                        parts.push(js_to_string(task));
                    }
                    if let Some(phase) = entry.get("phase").filter(|v| truthy(Some(v))) {
                        parts.push(js_to_string(phase));
                    }
                    if let Some(n) = entry.get("items").and_then(Value::as_array).map(Vec::len).filter(|n| *n > 0) {
                        parts.push(format!("{n} item{}", if n == 1 { "" } else { "s" }));
                    }
                    parts.join(" ")
                })
                .collect(),
            None => vec!["update".to_string()],
        };
        Box::new(Text::new(render_status_line(&StatusLineOptions { icon: Some(ToolUiStatus::Pending), title: "Todo Write".into(), meta: ops, ..Default::default() }, theme), 0, 0, None))
    }

    fn render_result(&self, result: &ToolResultView, o: &RenderOptions, theme: &Rc<Theme>, _args: Option<&Value>) -> Box<dyn Component> {
        let phases: Vec<&Value> = result.details.as_ref().and_then(|d| d.get("phases")).and_then(Value::as_array).map(|p| p.iter().filter(|ph| !tasks_of(ph).is_empty()).collect()).unwrap_or_default();
        let all_tasks: usize = phases.iter().map(|p| tasks_of(p).len()).sum();
        let fallback = result.first_text().unwrap_or("No todos");
        if result.is_error {
            let header = render_status_line(&StatusLineOptions { icon: Some(ToolUiStatus::Error), title: "Todo Write".into(), ..Default::default() }, theme);
            return Box::new(Text::new(format!("{header}\n{}", theme.fg(ThemeColor::Error, fallback)), 0, 0, None));
        }
        let header = render_status_line(&StatusLineOptions { icon: Some(ToolUiStatus::Success), title: "Todo Write".into(), meta: vec![format!("{all_tasks} tasks")], ..Default::default() }, theme);
        if all_tasks == 0 {
            return Box::new(Text::new(format!("{header}\n{}", theme.fg(ThemeColor::Dim, fallback)), 0, 0, None));
        }
        let mut lines = vec![header];
        for (p, phase) in phases.iter().enumerate() {
            if phases.len() > 1 {
                let name = phase.get("name").map_or_else(|| "undefined".to_string(), js_to_string);
                lines.push(theme.fg(ThemeColor::Accent, &theme.bold(&format!("  {}", format_phase_display_name(&name, p + 1)))));
            }
            let tree = render_tree_list(
                &TreeListOptions { items: tasks_of(phase), expanded: o.expanded, max_collapsed: PREVIEW_COLLAPSED_ITEMS, max_collapsed_lines: None, item_type: "todo", render_item: &|todo, _| one(format_todo_line(todo, theme, "")) },
                theme,
            );
            lines.extend(tree.into_iter().map(|l| format!("  {l}")));
        }
        lines.extend(render_note_attachments(&phases, theme));
        Box::new(Text::new(lines.join("\n"), 0, 0, None))
    }

    fn merge_call_and_result(&self) -> bool {
        true
    }
}

//! `goal` 렌더러(원본 `goals/tools/goal-tool.ts:166-264`).

use std::rc::Rc;

use gjc_tui::component::Component;
use gjc_tui::components::Text;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::truncate_to_width;
use serde_json::Value;

use super::render_utils::*;
use super::tui_blocks::{StatusLineOptions, render_status_line};
use super::{RenderOptions, ToolRenderer, ToolResultView, arg_str};
use crate::js::{format_number, js_round, js_trim};
use crate::theme::Theme;
use crate::theme_keys::ThemeColor;

fn describe_op(op: Option<&str>) -> String {
    match op {
        Some("create") => "set".into(),
        Some("complete") => "complete".into(),
        Some("get") => "check".into(),
        Some("resume") => "resume".into(),
        Some("pause") => "pause".into(),
        Some("drop") => "drop".into(),
        Some(other) => other.into(),
        None => "?".into(),
    }
}

fn goal_badge_color(status: &str) -> ThemeColor {
    match status {
        "complete" => ThemeColor::Success,
        "paused" | "dropped" => ThemeColor::Muted,
        _ => ThemeColor::Accent,
    }
}

/// 원본 `slash-commands/helpers/format.ts`의 `formatDuration`(초·분·시·일 단위로 반올림).
fn format_duration_coarse(ms: f64) -> String {
    let seconds = js_round(ms / 1000.0).max(0.0);
    if seconds < 60.0 {
        return format!("{seconds}s");
    }
    let minutes = js_round(seconds / 60.0);
    if minutes < 60.0 {
        return format!("{minutes}m");
    }
    let hours = js_round(minutes / 60.0);
    if hours < 48.0 {
        return format!("{hours}h");
    }
    format!("{}d", js_round(hours / 24.0))
}

fn trunc(s: &str, w: usize) -> String {
    truncate_to_width(s, w, Ellipsis::Unicode, false)
}

pub struct GoalRenderer;

impl ToolRenderer for GoalRenderer {
    fn render_call(&self, args: &Value, _o: &RenderOptions, theme: &Rc<Theme>) -> Box<dyn Component> {
        let op = arg_str(args, "op");
        let mut meta: Vec<String> = Vec::new();
        let objective = arg_str(args, "objective").map(js_trim).filter(|o| !o.is_empty());
        if let (Some("create"), Some(objective)) = (op, objective) {
            meta.push(theme.italic(&theme.fg(ThemeColor::Muted, &format!("\"{}\"", trunc(objective, TRUNCATE_TITLE)))));
        }
        let text = render_status_line(&StatusLineOptions { icon: Some(ToolUiStatus::Pending), title: "Goal".into(), description: Some(describe_op(op)), meta, ..Default::default() }, theme);
        Box::new(Text::new(text, 0, 0, None))
    }

    fn render_result(&self, result: &ToolResultView, _o: &RenderOptions, theme: &Rc<Theme>, args: Option<&Value>) -> Box<dyn Component> {
        let fallback = result.first_text().unwrap_or("");
        let details = result.details.as_ref();
        let op = details.and_then(|d| arg_str(d, "op")).or_else(|| args.and_then(|a| arg_str(a, "op")));
        let description = describe_op(op);
        let status = |icon| StatusLineOptions { icon: Some(icon), title: "Goal".into(), description: Some(description.clone()), ..Default::default() };

        if result.is_error {
            let header = render_status_line(&status(ToolUiStatus::Error), theme);
            let body = format_error_message(Some(if fallback.is_empty() { "Goal tool failed" } else { fallback }), theme);
            return Box::new(Text::new([header, body].join("\n"), 0, 0, None));
        }
        let Some(goal) = details.and_then(|d| d.get("goal")).filter(|g| !g.is_null()) else {
            let header = render_status_line(&status(ToolUiStatus::Warning), theme);
            return Box::new(Text::new([header, theme.fg(ThemeColor::Muted, "No active goal.")].join("\n"), 0, 0, None));
        };
        let gs = |k: &str| goal.get(k).and_then(Value::as_str).unwrap_or("");
        let gn = |k: &str| goal.get(k).and_then(Value::as_f64).unwrap_or(f64::NAN);
        let mut lines = vec![render_status_line(
            &StatusLineOptions { icon: Some(ToolUiStatus::Success), title: "Goal".into(), description: Some(description.clone()), badge: Some((gs("status").to_string(), goal_badge_color(gs("status")))), ..Default::default() },
            theme,
        )];
        let objective = trunc(js_trim(gs("objective")), TRUNCATE_LONG);
        lines.push(format!("  {}", theme.italic(&theme.fg(ThemeColor::Muted, &format!("\"{objective}\"")))));
        lines.push(format!("  {}", theme.fg(ThemeColor::Dim, &format!("{} tokens used", format_number(gn("tokensUsed"))))));
        if gn("timeUsedSeconds") > 0.0 {
            lines.push(format!("  {}", theme.fg(ThemeColor::Dim, &format!("{} elapsed", format_duration_coarse(gn("timeUsedSeconds") * 1000.0)))));
        }
        Box::new(Text::new(lines.join("\n"), 0, 0, None))
    }

    fn merge_call_and_result(&self) -> bool {
        true
    }
}

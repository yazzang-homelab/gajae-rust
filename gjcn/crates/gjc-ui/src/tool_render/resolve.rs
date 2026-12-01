//! `resolve` 렌더러(원본 `tools/resolve.ts:292-353`).

use std::rc::Rc;

use gjc_tui::component::Component;
use gjc_tui::components::Text;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{replace_tabs, truncate_to_width};
use serde_json::Value;

use super::render_utils::ToolUiStatus;
use super::tui_blocks::{StatusLineOptions, pad_to_width, render_status_line};
use super::{RenderOptions, ToolRenderer, ToolResultView, arg_str};
use crate::js::js_trim;
use crate::theme::Theme;
use crate::theme_keys::ThemeColor;

pub struct ResolveRenderer;

impl ToolRenderer for ResolveRenderer {
    fn render_call(&self, args: &Value, _o: &RenderOptions, theme: &Rc<Theme>) -> Box<dyn Component> {
        let reason = arg_str(args, "reason").map(js_trim).filter(|r| !r.is_empty()).map(|r| truncate_to_width(r, 72, Ellipsis::Omit, false));
        let action = arg_str(args, "action");
        let apply = action == Some("apply");
        let text = render_status_line(
            &StatusLineOptions {
                icon: Some(ToolUiStatus::Pending),
                title: "Resolve".into(),
                description: action.map(str::to_string),
                badge: Some((if apply { "proposed -> resolved" } else { "proposed -> rejected" }.to_string(), if apply { ThemeColor::Success } else { ThemeColor::Warning })),
                meta: reason.map(|r| vec![theme.fg(ThemeColor::Muted, &r)]).unwrap_or_default(),
                ..Default::default()
            },
            theme,
        );
        Box::new(Text::new(text, 0, 0, None))
    }

    fn render_result(&self, result: &ToolResultView, _o: &RenderOptions, theme: &Rc<Theme>, _args: Option<&Value>) -> Box<dyn Component> {
        let details = result.details.as_ref();
        let ds = |k: &str| details.and_then(|d| d.get(k)).and_then(Value::as_str);
        let label = replace_tabs(ds("label").unwrap_or("pending action"));
        let reason = replace_tabs(ds("reason").map(js_trim).filter(|r| !r.is_empty()).unwrap_or("No reason provided"));
        let action = ds("action").unwrap_or("apply");
        let is_apply = action == "apply" && !result.is_error;
        let is_failed_apply = action == "apply" && result.is_error;
        let bg_color = if result.is_error { ThemeColor::Error } else if is_apply { ThemeColor::Success } else { ThemeColor::Warning };
        let icon = theme.symbol(if is_apply { "status.success" } else { "status.error" }).to_string();
        let verb = if is_apply { "Accept" } else if is_failed_apply { "Failed" } else { "Discard" };
        let separator = ": ";
        // JS `indexOf`는 UTF-16 오프셋이고 `slice`도 같은 단위라 바이트 오프셋과 결과가 같다.
        let sep_index = label.find(separator).filter(|i| *i > 0);
        let source_label = sep_index.map(|i| js_trim(&label[..i]).to_string());
        let summary_label = match sep_index {
            Some(i) => js_trim(&label[i + separator.len()..]).to_string(),
            None => label.clone(),
        };
        // 원본 `sourceLabel ?`는 빈 문자열도 거짓이다.
        let source_badge = source_label.filter(|l| !l.is_empty()).map(|l| theme.bold(&format!("{}{l}{}", theme.format().bracket_left, theme.format().bracket_right)));
        let header_line = format!("{icon} {} {summary_label}{}", theme.bold(&format!("{verb}:")), source_badge.map(|b| format!(" {b}")).unwrap_or_default());
        let lines = vec![String::new(), header_line, String::new(), theme.italic(&reason), String::new()];
        Box::new(OwnedFrame { lines, bg_color, theme: theme.clone() })
    }

    fn merge_call_and_result(&self) -> bool {
        true
    }
    fn inline(&self) -> bool {
        true
    }
}

/// 상태색 반전 띠.
struct OwnedFrame {
    lines: Vec<String>,
    bg_color: ThemeColor,
    theme: Rc<Theme>,
}

impl Component for OwnedFrame {
    fn render(&mut self, width: usize) -> Vec<String> {
        let line_width = width.max(3);
        let inner = line_width.saturating_sub(2).max(1);
        self.lines
            .iter()
            .map(|line| {
                let truncated = truncate_to_width(line, inner, Ellipsis::Omit, false);
                let framed = format!(" {} ", pad_to_width(&truncated, inner, None));
                let padded = pad_to_width(&framed, line_width, None);
                self.theme.inverse(&self.theme.fg(self.bg_color, &padded))
            })
            .collect()
    }
}

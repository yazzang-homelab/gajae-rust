//! `move_session` 렌더러(원본 `tools/move-session.ts:74`).

use std::rc::Rc;

use gjc_core::sanitize::sanitize_text;
use gjc_tui::component::Component;
use gjc_tui::components::Text;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{replace_tabs, truncate_to_width};
use serde_json::Value;

use super::render_utils::shorten_path;
use super::{RenderOptions, ToolRenderer, ToolResultView, arg_str};
use crate::theme::Theme;
use crate::theme_keys::ThemeColor;

const MOVE_SESSION_PREVIEW_WIDTH: usize = 120;

pub struct MoveSessionRenderer;

impl ToolRenderer for MoveSessionRenderer {
    fn render_call(&self, args: &Value, _o: &RenderOptions, _theme: &Rc<Theme>) -> Box<dyn Component> {
        let target = arg_str(args, "path").unwrap_or("");
        let text = truncate_to_width(&replace_tabs(&sanitize_text(&format!("move_session {target}"))), MOVE_SESSION_PREVIEW_WIDTH, Ellipsis::Omit, false);
        Box::new(Text::new(text, 1, 1, None))
    }

    fn render_result(&self, result: &ToolResultView, o: &RenderOptions, theme: &Rc<Theme>, _args: Option<&Value>) -> Box<dyn Component> {
        let get = |k: &str| result.details.as_ref().and_then(|d| d.get(k)).and_then(Value::as_str).unwrap_or("").to_string();
        let (from, to) = (get("from"), get("to"));
        let home = o.home.as_deref();
        let body = if result.is_error {
            "move_session failed".to_string()
        } else {
            format!("Session moved: {} → {}", shorten_path(&sanitize_text(&from), home), shorten_path(&sanitize_text(&to), home))
        };
        let color = if result.is_error { ThemeColor::Error } else { ThemeColor::Accent };
        Box::new(Text::new(theme.fg(color, &truncate_to_width(&replace_tabs(&sanitize_text(&body)), MOVE_SESSION_PREVIEW_WIDTH, Ellipsis::Omit, false)), 1, 1, None))
    }
}

//! 가로 스크롤하는 한 줄 입력(원본 `components/input.ts`).

use super::single_line_editor::{EditorEvent, SingleLineEditor};
use crate::component::{CURSOR_MARKER, Component};
use crate::unicode::graphemes_str;
use crate::utils::{padding, slice_with_width, visible_width};

/// 제출 콜백(값을 받는다).
pub type SubmitHook = Box<dyn FnMut(&str)>;

pub struct Input {
    editor: SingleLineEditor,
    pub on_submit: Option<SubmitHook>,
    pub on_escape: Option<Box<dyn FnMut()>>,
    pub on_edit: Option<Box<dyn FnMut()>>,
    pub focused: bool,
}

impl Default for Input {
    fn default() -> Self {
        Self::new()
    }
}

impl Input {
    pub fn new() -> Self {
        Self { editor: SingleLineEditor::new(false), on_submit: None, on_escape: None, on_edit: None, focused: false }
    }
    pub fn value(&self) -> &str {
        self.editor.value()
    }
    pub fn set_value(&mut self, value: &str) {
        self.editor.set_value(value);
    }
    /// 시각을 지정해 입력을 먹인다(붙여넣기 시간 초과 시험용).
    pub fn handle_input_at(&mut self, data: &str, now: u64) {
        self.editor.handle_input_at(data, now);
        self.dispatch();
    }
    fn dispatch(&mut self) {
        for ev in self.editor.take_events() {
            match ev {
                EditorEvent::Edit => {
                    if let Some(f) = self.on_edit.as_mut() {
                        f();
                    }
                }
                EditorEvent::Submit(v) => {
                    if let Some(f) = self.on_submit.as_mut() {
                        f(&v);
                    }
                }
                EditorEvent::Escape => {
                    if let Some(f) = self.on_escape.as_mut() {
                        f();
                    }
                }
            }
        }
    }
}

impl Component for Input {
    fn render(&mut self, width: usize) -> Vec<String> {
        let value = self.editor.value();
        let cursor = self.editor.cursor();
        let prompt = "> ";
        if width <= prompt.len() {
            return vec![prompt.to_string()];
        }
        let available = width - prompt.len();
        let display_value = if cursor >= value.len() { format!("{value} ") } else { value.to_string() };
        let total_cols = visible_width(&display_value);
        let cursor_cols = visible_width(&display_value[..cursor]);
        let cursor_g = graphemes_str(&display_value[cursor..]).next().unwrap_or(" ");
        let cursor_g_width = visible_width(cursor_g);

        let max_start = total_cols.saturating_sub(available);
        let mut start_col = 0usize;
        if total_cols > available {
            let half = available / 2;
            start_col = cursor_cols.saturating_sub(half).min(max_start);
            let max_cursor_rel = available.saturating_sub(cursor_g_width);
            let cursor_rel = cursor_cols as i64 - start_col as i64;
            if cursor_rel > max_cursor_rel as i64 {
                start_col = cursor_cols.saturating_sub(max_cursor_rel).min(max_start);
            }
        }
        let visible_text = slice_with_width(&display_value, start_col, available, true).text;
        let prefix_text = slice_with_width(&display_value, start_col, cursor_cols.saturating_sub(start_col), true).text;
        let cursor_display = prefix_text.len().min(visible_text.len());
        let at_cursor = graphemes_str(&visible_text[cursor_display..]).next().unwrap_or(" ");
        let before = &visible_text[..cursor_display];
        let after = &visible_text[(cursor_display + at_cursor.len()).min(visible_text.len())..];
        let marker = if self.focused { CURSOR_MARKER } else { "" };
        let cursor_char = format!("\x1b[7m{at_cursor}\x1b[27m");
        let remaining = available.saturating_sub(visible_width(before) + visible_width(at_cursor));
        let clamped_after = slice_with_width(after, 0, remaining, true).text;
        let rendered_no_marker = format!("{before}{cursor_char}{clamped_after}");
        let with_cursor = format!("{before}{marker}{cursor_char}{clamped_after}");
        let pad = padding(available.saturating_sub(visible_width(&rendered_no_marker)));
        vec![format!("{prompt}{with_cursor}{pad}")]
    }
    fn handle_input(&mut self, data: &str) -> bool {
        self.editor.handle_input(data);
        self.dispatch();
        true
    }
    fn is_focusable(&self) -> bool {
        true
    }
    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
    }
    fn name(&self) -> &'static str {
        "Input"
    }
}

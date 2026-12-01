//! 비밀 입력(원본 `components/secret-input.ts`): 값을 그리지 않고 글자 수만큼 `•`로 가리는 한 줄 입력.
//! 편집 동작은 `Input`과 같은 `SingleLineEditor`를 쓴다.

use super::single_line_editor::{EditorEvent, SingleLineEditor};
use crate::component::{CURSOR_MARKER, Component};
use crate::unicode::graphemes_str;
use crate::utils::{padding, slice_with_width, visible_width};

/// 한 번만 읽을 수 있는 비밀 전달 손잡이. 읽으면 값이 즉시 지워지고 다른 공개 경로로는 읽을 수 없다.
/// `SecretInput`만 만든다(필드가 비공개이고 생성자가 이 모듈 밖에 열려 있지 않다).
pub struct SecretValue {
    value: String,
    consumed: bool,
}

impl SecretValue {
    fn new(value: String) -> Self {
        Self { value, consumed: false }
    }

    pub fn consume(&mut self) -> String {
        if self.consumed {
            return String::new();
        }
        self.consumed = true;
        std::mem::take(&mut self.value)
    }
}

pub struct SecretInput {
    editor: SingleLineEditor,
    disposed: bool,
    pub placeholder: String,
    pub on_submit: Option<Box<dyn FnMut(SecretValue)>>,
    pub on_escape: Option<Box<dyn FnMut()>>,
    pub focused: bool,
}

impl SecretInput {
    pub fn new(placeholder: Option<&str>) -> Self {
        Self {
            editor: SingleLineEditor::new(true),
            disposed: false,
            placeholder: placeholder.unwrap_or("").to_string(),
            on_submit: None,
            on_escape: None,
            focused: false,
        }
    }

    pub fn clear(&mut self) {
        self.editor.clear();
    }

    fn dispatch(&mut self) {
        for ev in self.editor.take_events() {
            match ev {
                EditorEvent::Submit(value) => {
                    let secret = SecretValue::new(value);
                    self.editor.clear();
                    if let Some(f) = self.on_submit.as_mut() {
                        f(secret);
                    }
                }
                EditorEvent::Escape => {
                    if let Some(f) = self.on_escape.as_mut() {
                        f();
                    }
                }
                EditorEvent::Edit => {}
            }
        }
    }

    /// 가린 값(글자 수만큼 `•`)과 커서의 글자 번호.
    fn masked_value_and_cursor(&self) -> (usize, usize) {
        let value = self.editor.value();
        let cursor = self.editor.cursor();
        let before = graphemes_str(&value[..cursor]).count();
        let after = graphemes_str(&value[cursor..]).count();
        (before + after, before)
    }
}

impl Component for SecretInput {
    fn render(&mut self, width: usize) -> Vec<String> {
        if self.disposed {
            return Vec::new();
        }
        let prompt = "> ";
        if width <= prompt.len() {
            return vec![prompt.to_string()];
        }
        let available = width - prompt.len();

        let (count, cursor_chars) = self.masked_value_and_cursor();
        let use_placeholder = count == 0 && !self.placeholder.is_empty();
        let display_value = if use_placeholder { self.placeholder.clone() } else { "•".repeat(count) };
        // 가린 값은 글자마다 3바이트라 글자 번호를 바이트 위치로 바꾼다.
        let cursor = if use_placeholder { 0 } else { cursor_chars * '•'.len_utf8() };
        let cursor_display_value = if cursor >= display_value.len() { format!("{display_value} ") } else { display_value };
        let total_cols = visible_width(&cursor_display_value);
        let cursor_cols = visible_width(&cursor_display_value[..cursor]);
        let cursor_g = graphemes_str(&cursor_display_value[cursor..]).next().unwrap_or(" ");
        let cursor_g_width = visible_width(cursor_g);

        let max_start = total_cols.saturating_sub(available);
        let mut start_col = 0usize;
        if total_cols > available {
            let half = available / 2;
            start_col = cursor_cols.saturating_sub(half).min(max_start);
            let max_cursor_rel = available.saturating_sub(cursor_g_width);
            if cursor_cols as i64 - start_col as i64 > max_cursor_rel as i64 {
                start_col = cursor_cols.saturating_sub(max_cursor_rel).min(max_start);
            }
        }
        let visible_text = slice_with_width(&cursor_display_value, start_col, available, true).text;
        let prefix_text = slice_with_width(&cursor_display_value, start_col, cursor_cols.saturating_sub(start_col), true).text;
        let cursor_display = prefix_text.len().min(visible_text.len());
        let at_cursor = graphemes_str(&visible_text[cursor_display..]).next().unwrap_or(" ");
        let before = &visible_text[..cursor_display];
        let after = &visible_text[(cursor_display + at_cursor.len()).min(visible_text.len())..];
        let marker = if self.focused { CURSOR_MARKER } else { "" };
        let cursor_char = format!("\x1b[7m{at_cursor}\x1b[27m");
        let remaining = available.saturating_sub(visible_width(before) + visible_width(at_cursor));
        let clamped_after = slice_with_width(after, 0, remaining, true).text;
        let rendered_no_marker = format!("{before}{cursor_char}{clamped_after}");
        let line = format!("{prompt}{before}{marker}{cursor_char}{clamped_after}");
        vec![format!("{line}{}", padding(available.saturating_sub(visible_width(&rendered_no_marker))))]
    }

    fn handle_input(&mut self, data: &str) -> bool {
        if self.disposed {
            return true;
        }
        self.editor.handle_input(data);
        self.dispatch();
        true
    }

    fn dispose(&mut self) {
        if self.disposed {
            return;
        }
        self.clear();
        self.focused = false;
        self.on_submit = None;
        self.on_escape = None;
        self.disposed = true;
    }

    fn is_focusable(&self) -> bool {
        true
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
    }

    fn name(&self) -> &'static str {
        "SecretInput"
    }
}

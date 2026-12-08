//! 한 줄 입력 대화상자(원본 `modes/components/hook-input.ts`의 `HookInputComponent`).
//!
//! 입력창 자리에 테두리·제목(마크다운, 강조색)·입력 줄·도움말을 그린다. Enter는 지금 값을 내고(앞뒤 공백을 자르지 않는다),
//! `app.interrupt`(기본 Esc)는 취소한다. 이식하지 않은 것(이유): 제한 시간(`timeout`·`CountdownTimer`) — 이 이식에서 이 상자를 쓰는
//! 흐름(프리셋 이름 바꾸기)은 제한 시간을 주지 않는다. `placeholder`는 원본도 쓰지 않는다.

use gjc_tui::component::Component;
use gjc_tui::components::{DefaultTextStyle, Input, Markdown, Spacer, Text};
use gjc_tui::key_input::matches_key;

use super::dynamic_border::DynamicBorder;
use super::keybinding_matchers::matches_app_interrupt;
use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;
use crate::theme_tui::get_markdown_theme;

pub struct HookInput {
    title: String,
    input: Input,
    on_submit: Box<dyn FnMut(String)>,
    on_cancel: Box<dyn FnMut()>,
}

impl HookInput {
    /// `initial_value`가 비어 있지 않으면 입력 줄에 미리 채운다(원본 `if (opts?.initialValue)`).
    pub fn new(title: &str, initial_value: Option<&str>, on_submit: Box<dyn FnMut(String)>, on_cancel: Box<dyn FnMut()>) -> Self {
        let mut input = Input::new();
        if let Some(v) = initial_value.filter(|v| !v.is_empty()) {
            input.set_value(v);
        }
        Self { title: title.to_string(), input, on_submit, on_cancel }
    }
}

impl Component for HookInput {
    fn render(&mut self, width: usize) -> Vec<String> {
        let t = theme();
        let accent = t.clone();
        let style = DefaultTextStyle { color: Some(std::rc::Rc::new(move |s: &str| accent.fg(ThemeColor::Accent, s))), ..Default::default() };
        let mut out = DynamicBorder::new(None).render(width);
        out.extend(Spacer::new(1).render(width));
        out.extend(Markdown::new(&self.title, 1, 0, get_markdown_theme(), Some(style), 2).render(width));
        out.extend(Spacer::new(1).render(width));
        out.extend(self.input.render(width));
        out.extend(Spacer::new(1).render(width));
        out.extend(Text::new(t.fg(ThemeColor::Dim, "enter submit  esc cancel"), 1, 0, None).render(width));
        out.extend(Spacer::new(1).render(width));
        out.extend(DynamicBorder::new(None).render(width));
        out
    }

    fn handle_input(&mut self, data: &str) -> bool {
        // A bare LF is the newline chord (Ctrl+J, Shift+Enter→LF terminal mappings), not submit (#7812).
        if !gjc_tui::is_bare_line_feed(data) && (matches_key(data, "enter") || matches_key(data, "return")) {
            (self.on_submit)(self.input.value().to_string());
        } else if matches_app_interrupt(data) {
            (self.on_cancel)();
        } else if !gjc_tui::is_bare_line_feed(data) {
            self.input.handle_input(data);
        }
        true
    }

    fn is_focusable(&self) -> bool {
        true
    }

    fn set_focused(&mut self, focused: bool) {
        self.input.set_focused(focused);
    }

    fn name(&self) -> &'static str {
        "HookInputComponent"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    use crate::theme_state::{self, ThemeEnv};

    fn init() {
        theme_state::configure("/nonexistent-themes", ThemeEnv { get: Rc::new(|_| None), is_macos: false });
        theme_state::init_theme(false, None, Some(false), Some("red-claw"), Some("blue-crab"), false);
    }

    fn plain(lines: &[String]) -> Vec<String> {
        let re = regex::Regex::new("\x1b\\[[0-9;]*m|\x1b_[^\x07]*\x07").unwrap();
        lines.iter().map(|l| re.replace_all(l, "").trim_end().to_string()).collect()
    }

    #[test]
    fn 처음_값을_채우고_enter로_그대로_낸다() {
        init();
        let got: Rc<RefCell<Vec<String>>> = Rc::default();
        let sink = got.clone();
        let mut h = HookInput::new("Rename custom model preset: My Mock", Some("My Mock"), Box::new(move |v| sink.borrow_mut().push(v)), Box::new(|| {}));
        let lines = plain(&h.render(40));
        assert_eq!(lines[1..8], ["", " Rename custom model preset: My Mock", "", "> My Mock", "", " enter submit  esc cancel", ""]);
        h.handle_input(" ");
        h.handle_input("\r");
        assert_eq!(got.borrow().as_slice(), ["My Mock ".to_string()]);
    }

    #[test]
    fn esc는_취소한다() {
        init();
        let cancelled = Rc::new(RefCell::new(false));
        let flag = cancelled.clone();
        let mut h = HookInput::new("t", None, Box::new(|_| panic!("제출 안 됨")), Box::new(move || *flag.borrow_mut() = true));
        h.handle_input("\x1b");
        assert!(*cancelled.borrow());
    }
}

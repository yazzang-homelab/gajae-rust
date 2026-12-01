//! 사용자 프리셋 만들기 마법사(원본 `modes/components/custom-model-preset-wizard.ts`의 `CustomModelPresetWizardComponent`).
//!
//! 지금 배정(스냅샷)을 보여 주고 프리셋 id를 받는다. id가 비었거나 `MODEL_PROFILE_NAME_PATTERN`에 맞지 않으면 그 자리에서 오류 줄을
//! 띄운다. 맞으면 `on_submit`으로 id를 내고, 저장 실패는 호스트가 `set_submit_error`로 다시 띄운다.
//!
//! 원본처럼 화면을 다시 짤 때마다 입력 줄을 새로 만들고 마지막으로 낸 id(`#name`)로 채운다. 그래서 형식 오류 뒤에는 입력이 비고,
//! 저장 실패 뒤에는 낸 id가 남는다.

use gjc_tui::component::Component;
use gjc_tui::components::{Input, Spacer, Text, TruncatedText};
use gjc_tui::key_input::matches_key;

use super::dynamic_border::DynamicBorder;
use super::keybinding_matchers::matches_app_interrupt;
use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;

/// 원본 `sanitizeDisplayLine`: 줄바꿈 묶음을 공백 하나로, 제어 문자·ANSI·방향 서식 문자를 지운다.
fn display_line(text: &str) -> String {
    let mut flat = String::with_capacity(text.len());
    let mut in_break = false;
    for c in text.chars() {
        if c == '\r' || c == '\n' {
            if !in_break {
                flat.push(' ');
            }
            in_break = true;
        } else {
            flat.push(c);
            in_break = false;
        }
    }
    gjc_core::sanitize_text(&flat).chars().filter(|c| !matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')).collect()
}

/// 원본 `MODEL_PROFILE_NAME_PATTERN` (`/^[a-z0-9][a-z0-9._-]*$/`).
fn valid_id(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

pub struct CustomModelPresetWizard {
    /// 원본 `model_mapping`의 (역할, 선택자들) 차례.
    mapping: Vec<(String, Vec<String>)>,
    providers: Vec<String>,
    input: Input,
    focused: bool,
    last_error: Option<String>,
    name: String,
    on_submit: Box<dyn FnMut(String)>,
    on_cancel: Box<dyn FnMut()>,
}

impl CustomModelPresetWizard {
    pub fn new(mapping: Vec<(String, Vec<String>)>, providers: Vec<String>, on_submit: Box<dyn FnMut(String)>, on_cancel: Box<dyn FnMut()>) -> Self {
        Self { mapping, providers, input: Input::new(), focused: false, last_error: None, name: String::new(), on_submit, on_cancel }
    }

    /// 원본 `setSubmitError`: 오류 줄을 띄우고 입력 줄을 마지막으로 낸 id로 다시 채운다.
    pub fn set_submit_error(&mut self, error: &str) {
        self.last_error = Some(error.to_string());
        self.reset_input();
    }

    /// 원본 `#renderStep`의 입력 줄 재생성.
    fn reset_input(&mut self) {
        self.input = Input::new();
        self.input.set_value(&self.name);
        self.input.set_focused(self.focused);
    }

    /// 원본 `#saveInputAndSubmit`.
    fn submit(&mut self) {
        let value = self.input.value().trim().to_string();
        if value.is_empty() {
            self.last_error = Some("Preset id is required.".into());
            self.reset_input();
            return;
        }
        if !valid_id(&value) {
            self.last_error = Some("Preset id must use lowercase letters, numbers, dots, underscores, or hyphens.".into());
            self.reset_input();
            return;
        }
        self.name = value.clone();
        self.last_error = None;
        (self.on_submit)(value);
    }
}

impl Component for CustomModelPresetWizard {
    fn render(&mut self, width: usize) -> Vec<String> {
        let t = theme();
        let mut out = DynamicBorder::new(None).render(width);
        out.extend(Spacer::new(1).render(width));
        out.extend(TruncatedText::new(t.bold("Create custom model preset"), 0, 0).render(width));
        out.extend(TruncatedText::new(t.fg(ThemeColor::Muted, "  Save the current default and explicit role models as a selectable profile."), 0, 0).render(width));
        out.extend(Spacer::new(1).render(width));
        out.extend(Text::new(t.fg(ThemeColor::Accent, "Preset id"), 1, 1, None).render(width));
        out.extend(Spacer::new(1).render(width));
        if let Some(error) = &self.last_error {
            out.extend(Text::new(t.fg(ThemeColor::Error, error), 0, 0, None).render(width));
            out.extend(Spacer::new(1).render(width));
        }
        out.extend(Text::new("Enter a unique preset id:", 0, 0, None).render(width));
        out.extend(Spacer::new(1).render(width));
        out.extend(self.input.render(width));
        out.extend(Spacer::new(1).render(width));
        out.extend(Text::new(t.fg(ThemeColor::Muted, "Snapshot:"), 0, 0, None).render(width));
        for (role, selectors) in &self.mapping {
            let line = format!("  {}: {}", display_line(role), display_line(&selectors.join(",")));
            out.extend(Text::new(line, 0, 0, None).render(width));
        }
        let providers: Vec<String> = self.providers.iter().map(|p| display_line(p)).collect();
        out.extend(Text::new(format!("  providers: {}", providers.join(", ")), 0, 0, None).render(width));
        out.extend(Spacer::new(1).render(width));
        out.extend(Text::new(t.fg(ThemeColor::Muted, "e.g. my-fast-coder"), 0, 0, None).render(width));
        out.extend(Text::new(t.fg(ThemeColor::Muted, "[Enter to create, Esc to cancel]"), 0, 0, None).render(width));
        out.extend(Spacer::new(1).render(width));
        out.extend(DynamicBorder::new(None).render(width));
        out
    }

    fn handle_input(&mut self, data: &str) -> bool {
        if matches_app_interrupt(data) {
            (self.on_cancel)();
        } else if matches_key(data, "enter") || matches_key(data, "return") || data == "\n" {
            self.submit();
        } else {
            self.input.handle_input(data);
        }
        true
    }

    fn is_focusable(&self) -> bool {
        true
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
        self.input.set_focused(focused);
    }

    fn name(&self) -> &'static str {
        "CustomModelPresetWizardComponent"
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

    fn wizard(sink: Rc<RefCell<Vec<String>>>) -> CustomModelPresetWizard {
        CustomModelPresetWizard::new(
            vec![("default".into(), vec!["mock/m".into()]), ("executor".into(), vec!["mock/m".into(), "x/y:high".into()])],
            vec!["mock".into(), "x".into()],
            Box::new(move |v| sink.borrow_mut().push(v)),
            Box::new(|| {}),
        )
    }

    fn type_text(w: &mut CustomModelPresetWizard, text: &str) {
        for c in text.chars() {
            w.handle_input(&c.to_string());
        }
    }

    #[test]
    fn 원본_화면_모양() {
        init();
        let mut w = wizard(Rc::default());
        let lines = plain(&w.render(60));
        assert_eq!(
            lines[1..],
            [
                "",
                "Create custom model preset",
                "  Save the current default and explicit role models as a se…",
                "",
                "",
                " Preset id",
                "",
                "",
                "Enter a unique preset id:",
                "",
                ">",
                "",
                "Snapshot:",
                "  default: mock/m",
                "  executor: mock/m,x/y:high",
                "  providers: mock, x",
                "",
                "e.g. my-fast-coder",
                "[Enter to create, Esc to cancel]",
                "",
                &"─".repeat(60),
            ]
        );
    }

    #[test]
    fn 형식_오류는_입력을_비우고_저장_실패는_낸_id를_남긴다() {
        init();
        let got: Rc<RefCell<Vec<String>>> = Rc::default();
        let mut w = wizard(got.clone());
        w.handle_input("\r");
        assert!(plain(&w.render(80)).contains(&"Preset id is required.".to_string()));
        type_text(&mut w, "Bad Id");
        w.handle_input("\r");
        let lines = plain(&w.render(100));
        assert!(lines.contains(&"Preset id must use lowercase letters, numbers, dots, underscores, or hyphens.".to_string()));
        assert!(lines.contains(&">".to_string()), "{lines:?}");
        type_text(&mut w, " mine ");
        w.handle_input("\r");
        assert_eq!(got.borrow().as_slice(), ["mine".to_string()]);
        w.set_submit_error("Preset creation failed: Custom model profile already exists: mine. Choose a unique preset id.");
        let lines = plain(&w.render(120));
        assert!(lines.contains(&"> mine".to_string()), "{lines:?}");
        assert!(!lines.iter().any(|l| l.starts_with("Preset id must")));
    }

    #[test]
    fn 이름_패턴() {
        assert!(valid_id("my-fast.coder_1"));
        assert!(!valid_id("Bad"));
        assert!(!valid_id(".a"));
        assert_eq!(display_line("a\r\n\nb\u{202E}c"), "a bc");
    }
}

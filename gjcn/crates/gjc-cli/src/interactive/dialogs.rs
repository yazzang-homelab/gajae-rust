//! 입력창 자리에 끼우는 대화상자를 기다리는 길(원본 `extension-ui-controller.ts`의 `showHookSelector`·`showHookConfirm`와 `selector-controller.ts`
//! `#handleOAuthLogin`의 코드 입력창): 상자를 열고 사용자가 고를 때까지 화면을 구동한 뒤 결과를 돌려준다.
//!
//! 선택기 호스트(`selector.rs`)는 이벤트를 큐로 돌려 `pump`가 처리하지만, 여기서는 `async` 흐름이 결과를 곧장 받아야 해서 콜백이 칸(`Slot`)에 값을
//! 넣고 흐름이 그 칸을 기다린다. 기다리는 동안 입력·시계·렌더는 `pump`가 돈다. 종료 요청이 오면 `None`으로 풀려 난다.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use gjc_tui::component::{Component, ComponentRef};
use gjc_tui::components::editor::{Editor, EditorTheme};
use gjc_tui::components::{Input, Spacer, Text};
use gjc_tui::key_input::matches_key;
use gjc_ui::components::keybinding_matchers::{matches_app_clear, matches_app_interrupt};
use gjc_ui::components::dynamic_border::DynamicBorder;
use gjc_ui::components::hook_input::HookInput;
use gjc_ui::components::hook_selector::{HookSelector, HookSelectorOptions};
use gjc_ui::theme_keys::ThemeColor;
use gjc_ui::theme_state::theme;
use gjc_ui::theme_tui::{fg_fn, get_select_list_theme, get_symbol_theme};

use gjc_tui::terminal::Terminal;

use super::driver::{App, Flow};

type Slot<T> = Rc<RefCell<Option<T>>>;

impl App {
    /// 칸에 값이 들어오거나 종료 요청이 올 때까지 화면을 구동한다.
    pub(super) async fn wait_slot<T>(&mut self, slot: &Slot<T>) -> Option<T> {
        loop {
            if let Some(v) = slot.borrow_mut().take() {
                return Some(v);
            }
            if self.exiting {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(8)).await;
            let busy = self.shared.busy.get();
            if matches!(self.pump(0, busy), Flow::Exit) {
                self.exiting = true;
                self.cancel.cancel();
            }
        }
    }

    /// 원본 `showHookSelector`: 선택지 중 하나를 고른 글(Esc면 `None`).
    pub async fn hook_select(&mut self, title: &str, options: Vec<String>) -> Option<String> {
        let slot: Slot<Option<String>> = Rc::new(RefCell::new(None));
        let (chosen, cancelled) = (slot.clone(), slot.clone());
        let rows = self.term.rows();
        let opts = HookSelectorOptions { max_visible: rows.saturating_sub(12).clamp(4, 15), ..Default::default() };
        let selector = HookSelector::new(
            title,
            options,
            Box::new(move |o| *chosen.borrow_mut() = Some(Some(o.to_string()))),
            Box::new(move || *cancelled.borrow_mut() = Some(None)),
            opts,
        );
        let comp: ComponentRef = Rc::new(RefCell::new(selector));
        self.open_selector(comp.clone(), comp, Box::new(|_, _| {}));
        let result = self.wait_slot(&slot).await.flatten();
        self.close_selector();
        result
    }

    /// 원본 `showHookInput(title, undefined, undefined, { initialValue })`: 한 줄 입력(Esc면 `None`).
    pub async fn hook_input(&mut self, title: &str, initial_value: Option<&str>) -> Option<String> {
        let slot: Slot<Option<String>> = Rc::new(RefCell::new(None));
        let (submitted, cancelled) = (slot.clone(), slot.clone());
        let input = HookInput::new(title, initial_value, Box::new(move |v| *submitted.borrow_mut() = Some(Some(v))), Box::new(move || *cancelled.borrow_mut() = Some(None)));
        let comp: ComponentRef = Rc::new(RefCell::new(input));
        self.open_selector(comp.clone(), comp, Box::new(|_, _| {}));
        let result = self.wait_slot(&slot).await.flatten();
        self.close_selector();
        result
    }

    /// 원본 `showHookConfirm`: 제목과 설명 아래에 `Yes`·`No`.
    pub async fn hook_confirm(&mut self, title: &str, message: &str) -> bool {
        self.hook_select(&format!("{title}\n{message}"), vec!["Yes".into(), "No".into()]).await.as_deref() == Some("Yes")
    }

    /// 로그인 코드 입력창(원본 `#handleOAuthLogin`의 `onPrompt`): 입력창 자리에 한 줄 입력을 끼우고 Enter로 낸 값을 돌려준다(Esc는 받지 않는다).
    pub async fn read_code_line(&mut self) -> Option<String> {
        let slot: Slot<String> = Rc::new(RefCell::new(None));
        let submitted = slot.clone();
        let mut input = Input::new();
        input.on_submit = Some(Box::new(move |v| *submitted.borrow_mut() = Some(v.to_string())));
        let comp: ComponentRef = Rc::new(RefCell::new(input));
        self.open_selector(comp.clone(), comp, Box::new(|_, _| {}));
        let result = self.wait_slot(&slot).await;
        self.close_selector();
        result
    }
}

/// 원본 `HookEditorComponent`(`components/hook-editor.ts`). `promptStyle` 갈래는 Enter가 제출, Shift+Enter·Ctrl+J가 줄바꿈, Esc가 취소이고,
/// 기본(hook) 갈래는 테두리 있는 편집기에서 Enter가 줄바꿈, Ctrl+Enter가 제출이다. 외부 편집기(Ctrl+G)는 이식하지 않았다.
struct HookEditor {
    editor: Editor,
    on_submit: Box<dyn FnMut(String)>,
    on_cancel: Box<dyn FnMut()>,
    title: String,
    prompt_style: bool,
}

impl HookEditor {
    fn new(title: &str, prompt_style: bool, on_submit: Box<dyn FnMut(String)>, on_cancel: Box<dyn FnMut()>) -> Self {
        let theme_ = EditorTheme {
            border_color: Rc::new(|s: &str| theme().fg(ThemeColor::BorderMuted, s)),
            select_list: get_select_list_theme(),
            symbols: get_symbol_theme(),
            editor_padding_x: None,
            hint_style: Some(fg_fn(ThemeColor::Dim)),
        };
        let mut editor = Editor::new(theme_);
        if prompt_style {
            editor.set_border_visible(false);
            editor.set_prompt_gutter(Some("> "));
            editor.disable_submit = true;
        }
        Self { editor, on_submit, on_cancel, title: title.to_string(), prompt_style }
    }
}

impl Component for HookEditor {
    fn render(&mut self, width: usize) -> Vec<String> {
        let t = theme();
        let mut out = DynamicBorder::new(None).render(width);
        out.push(String::new());
        out.extend(Text::new(t.fg(ThemeColor::Accent, &self.title), 1, 0, None).render(width));
        out.push(String::new());
        out.extend(self.editor.render(width));
        out.push(String::new());
        let hint = if self.prompt_style { "enter submit  shift+enter/ctrl+j newline  esc cancel  ctrl+g external editor" } else { "ctrl+enter submit  esc cancel  ctrl+g external editor" };
        out.extend(Text::new(t.fg(ThemeColor::Dim, hint), 1, 0, None).render(width));
        out.extend(Spacer::new(1).render(width));
        out.extend(DynamicBorder::new(None).render(width));
        out
    }

    fn handle_input(&mut self, data: &str) -> bool {
        if !self.prompt_style {
            // 원본 `#handleHookStyleInput`.
            if matches_key(data, "ctrl+enter") {
                (self.on_submit)(self.editor.get_text());
            } else if matches_key(data, "enter") || matches_key(data, "return") || data == "\n" {
                self.editor.handle_input("\n");
            } else if matches_app_interrupt(data) {
                (self.on_cancel)();
            } else {
                self.editor.handle_input(data);
            }
            return true;
        }
        if matches_key(data, "escape") || matches_app_interrupt(data) || matches_app_clear(data) {
            (self.on_cancel)();
        } else if !gjc_tui::keys::is_bare_line_feed(data)
            && (matches_key(data, "enter") || matches_key(data, "return") || matches_key(data, "ctrl+enter"))
        {
            (self.on_submit)(self.editor.get_text());
        } else {
            self.editor.handle_input(data);
        }
        true
    }

    fn is_focusable(&self) -> bool {
        true
    }

    fn set_focused(&mut self, focused: bool) {
        self.editor.set_focused(focused);
    }

    fn name(&self) -> &'static str {
        "HookEditorComponent"
    }
}

impl App {
    /// 원본 `showHookEditor(title, { promptStyle: true })`: 여러 줄 입력(Esc면 `None`).
    pub async fn hook_editor(&mut self, title: &str) -> Option<String> {
        self.hook_editor_with(title, true).await
    }

    /// 원본 `showHookEditor(title)`(기본 hook 갈래): Ctrl+Enter로 내는 여러 줄 입력(Esc면 `None`).
    pub async fn hook_editor_plain(&mut self, title: &str) -> Option<String> {
        self.hook_editor_with(title, false).await
    }

    async fn hook_editor_with(&mut self, title: &str, prompt_style: bool) -> Option<String> {
        let slot: Slot<Option<String>> = Rc::new(RefCell::new(None));
        let (submitted, cancelled) = (slot.clone(), slot.clone());
        let editor = HookEditor::new(title, prompt_style, Box::new(move |v| *submitted.borrow_mut() = Some(Some(v))), Box::new(move || *cancelled.borrow_mut() = Some(None)));
        let comp: ComponentRef = Rc::new(RefCell::new(editor));
        self.open_selector(comp.clone(), comp, Box::new(|_, _| {}));
        let result = self.wait_slot(&slot).await.flatten();
        self.close_selector();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_editor_prompt_style_bare_lf_inserts_newline_instead_of_submitting() {
        gjc_ui::theme_state::init_theme(false, None, None, None, None, false);
        let submitted: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let sub_clone = submitted.clone();
        let mut editor = HookEditor::new(
            "Goal",
            true,
            Box::new(move |text| *sub_clone.borrow_mut() = Some(text)),
            Box::new(|| {}),
        );
        editor.handle_input("line1");
        // #7812: bare LF (\n / Ctrl+J) must insert a newline, NOT submit.
        editor.handle_input("\n");
        assert!(submitted.borrow().is_none(), "bare LF must not submit");
        editor.handle_input("line2");
        assert_eq!(editor.editor.get_text(), "line1\nline2");
        // Carriage return (\r / Enter) still submits.
        editor.handle_input("\r");
        assert_eq!(submitted.borrow().as_deref(), Some("line1\nline2"));
    }
}

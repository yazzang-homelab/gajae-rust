//! 사용자 입력창(원본 `modes/components/custom-editor.ts`의 `CustomEditor`). `gjc-tui`의 `Editor`를 감싸 앱 단축키를 먼저 가로채고,
//! 편집기가 내는 `Change`·`Submit`·`AltEnter` 이벤트를 앱 동작 큐에 싣는다(원본은 콜백 속성 `onEscape`·`onClear`·`onSubmit` 등).
//!
//! 앱 단축키는 하드코딩이 아니라 전역 바인딩 표(`gjc_ui::app_keybindings`: 기본값 + `keybindings.json`)의 키를 쓴다. 가로채는 차례는 원본
//! `handleInput`(붙여넣기 결정 뒤)의 순서 그대로이고, 그 뒤에 원본 `setupKeyHandlers`가 `setCustomKeyHandler`로 단 키들이 온다.
//!
//! 이식하지 않은 것(이유): 붙여넣기 결정 대기(`onPasteText`의 비동기 결정)와 이미지 붙여넣기·외부 편집기 같은 키는 이 실행기에 그 기능이 없어
//! `Action::Key(id)`로 알림만 낸다. macOS 옵션 키 전달 안내는 Linux에서 쓰이지 않는다.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

use gjc_tui::bracketed_paste::{BracketedPasteHandler, PasteResult};
use gjc_tui::component::Component;
use gjc_tui::components::editor::{Editor, EditorEvent};
use gjc_tui::key_input::is_kitty_protocol_active;
use gjc_tui::keybindings::with_keybindings;
use gjc_tui::keys::matches_key;

/// 입력창이 앱에 알리는 동작(원본 `CustomEditor`의 콜백 한 가지씩).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Escape,
    /// 모델이 도는 중의 Ctrl+C: 원본은 전역 입력 리스너가 어느 컴포넌트에 포커스가 있어도 먼저 받아 중단 갈래(Esc와 같다)로 보낸다.
    InterruptBusy,
    Clear,
    Exit,
    Queue,
    Dequeue,
    Submit(String),
    Change(String),
    /// Bracketed paste payload (`""` for empty paste -> triggers clipboard image read; otherwise
    /// inspected for pasted image paths before falling back to literal editor paste).
    PasteText(String),
    /// 그 밖의 앱 동작 하나(`app.*` 동작 ID): 선택기를 열거나 알림을 내는 갈래는 `input.rs`의 `on_key_action`이 가른다.
    Key(&'static str),
    ToolsExpand,
    /// 로그인 중인 인증 주소를 복사한다(`app.clipboard.copyOAuthUrl`, 전역 입력 리스너가 낸다).
    CopyOAuthUrl,
    /// 자동완성 목록이 바뀌었다(원본 `onAutocompleteUpdate`·`onAutocompleteCancel` → `ui.requestRender()`).
    /// PageUp/PageDown: 대화 기록 영역만 한 페이지 스크롤(원본 `onViewportPageScroll` → `ui.scrollViewportPages`).
    ViewportPageScroll(i8),
    /// PageUp/PageDown이 아닌 모든 키: 수동 뷰포트를 라이브로 되돌린다(원본 `onViewportFollowLive` → `ui.followLiveViewport`).
    ViewportFollowLive,
    Redraw,
}

pub type Actions = Rc<RefCell<VecDeque<Action>>>;

/// 원본 `CustomEditor.handleInput`이 `#matchesAction`으로 가로채는 동작의 차례(`CONFIGURABLE_EDITOR_ACTIONS` 중 이 순서로 검사한다).
const EDITOR_ORDER: [&str; 18] = [
    "app.clipboard.pasteImage",
    "app.editor.external",
    "app.model.selectTemporary",
    "app.suspend",
    "app.thinking.toggle",
    "app.model.select",
    "app.history.search",
    "app.tools.expand",
    "app.commandPalette.open",
    "app.model.cycleBackward",
    "app.model.cycleForward",
    "app.thinking.cycle",
    "app.interrupt",
    "app.clear",
    "app.exit",
    "app.message.dequeue",
    "app.message.queue",
    "app.clipboard.copyPrompt",
];

/// 원본 `InputController.setupKeyHandlers`가 `setCustomKeyHandler`로 다는 동작의 등록 차례. `true`는 가용성 확인이 붙은 것
/// (`actionRegistry.isAvailable`이 거짓이면 핸들러가 `false`를 돌려 키를 편집기로 넘긴다).
const CUSTOM_ORDER: [(&str, bool); 20] = [
    ("app.irc.sidebar.toggle", false),
    ("app.plan.toggle", false),
    ("app.session.new", false),
    ("app.session.tree", false),
    ("app.session.fork", false),
    ("app.session.resume", false),
    ("app.session.dashboard", true),
    ("app.transcript.browse", true),
    ("app.transcript.prevTurn", true),
    ("app.transcript.nextTurn", true),
    ("app.queue.togglePane", true),
    ("app.message.sendNow", true),
    ("app.message.followUp", true),
    ("app.stt.toggle", false),
    ("app.clipboard.copyLine", false),
    ("app.session.observe", false),
    ("app.jobs.open", false),
    ("app.tasks.toggle", false),
    ("app.todo.toggle", true),
    ("app.tool.backgroundFold", true),
];

/// 가용성 판정(원본 `#isActionAvailable`의 이 실행기 몫): 동작 ID → 지금 쓸 수 있는가.
pub type Availability = Rc<dyn Fn(&str) -> bool>;

pub struct CustomEditor {
    pub inner: Editor,
    /// 원본 `#actionKeys`: 입력창이 가로채는 동작과 그 키(생성 때 전역 바인딩 표에서 구한다).
    action_keys: Vec<(&'static str, Vec<String>)>,
    /// 원본 `#customKeyHandlers`: (키, 동작 ID, 가용성 확인 여부). 같은 키를 다시 달면 앞 것을 갈아 끼운다.
    custom: Vec<(String, &'static str, bool)>,
    availability: Availability,
    actions: Actions,
    /// 실행 중이면 자동완성이 열려 있어도 Esc가 중단으로 간다(원본 `shouldBypassAutocompleteOnEscape`).
    busy: Rc<Cell<bool>>,
    /// Bracketed paste reassembly (`1b19bd0d7d`): intercepts empty pastes (clipboard image fallback)
    /// and pasted image file paths while forwarding regular text pastes intact to `inner`.
    paste_handler: BracketedPasteHandler,
}

impl CustomEditor {
    pub fn new(inner: Editor, actions: Actions, busy: Rc<Cell<bool>>, availability: Availability) -> Self {
        let action_keys = EDITOR_ORDER.iter().map(|id| (*id, with_keybindings(|kb| kb.get_keys(id)))).collect();
        let mut custom: Vec<(String, &'static str, bool)> = Vec::new();
        for (id, gated) in CUSTOM_ORDER {
            for key in with_keybindings(|kb| kb.get_keys(id)) {
                match custom.iter_mut().find(|(k, _, _)| *k == key) {
                    Some(entry) => *entry = (key, id, gated),
                    None => custom.push((key, id, gated)),
                }
            }
        }
        Self { inner, action_keys, custom, availability, actions, busy, paste_handler: BracketedPasteHandler::new() }
    }

    /// Forward a raw paste payload directly into the underlying `Editor` as a bracketed paste
    /// frame so `[paste #N]` collapsing and multiline paste handling stay intact.
    pub fn insert_pasted_text_literally(&mut self, content: &str) {
        let wrapped = format!("\x1b[200~{content}\x1b[201~");
        self.inner.handle_input(&wrapped);
        self.drain_events();
    }

    /// 원본 `actionRegistry.isAvailable`의 이 실행기 몸(명령 팔레트가 가용성 확인이 붙은 동작을 거르는 데 쓴다).
    pub fn is_available(&self, id: &str) -> bool {
        (self.availability)(id)
    }

    fn push(&self, a: Action) {
        self.actions.borrow_mut().push_back(a);
    }

    /// 편집기가 쌓은 이벤트를 앱 동작으로 옮긴다.
    fn drain_events(&mut self) {
        for event in self.inner.take_events() {
            match event {
                EditorEvent::Change(text) => self.push(Action::Change(text)),
                EditorEvent::Submit(text) => self.push(Action::Submit(text)),
                EditorEvent::AltEnter(_) => self.push(Action::Queue),
                EditorEvent::AutocompleteUpdate | EditorEvent::AutocompleteCancel => self.push(Action::Redraw),
                _ => {}
            }
        }
    }

    /// 자동완성 지연 갱신 시각이 지났으면 처리한다.
    pub fn poll(&mut self, now: u64) {
        self.inner.poll(now);
        self.drain_events();
    }
}

fn matches(data: &str, key: &str) -> bool {
    matches_key(data, key, is_kitty_protocol_active())
}

impl Component for CustomEditor {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.inner.render(width)
    }

    fn handle_input(&mut self, data: &str) -> bool {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        let paste = if data == "\x1b" && !self.paste_handler.has_pending_frame() {
            PasteResult::NotHandled
        } else {
            self.paste_handler.process(data, now)
        };
        if let PasteResult::Handled { leading, paste_content, remaining } = paste {
            if !leading.is_empty() {
                self.handle_non_paste_input(&leading);
            }
            if let Some(content) = paste_content {
                self.push(Action::ViewportFollowLive);
                self.push(Action::PasteText(content));
            }
            if !remaining.is_empty() {
                self.handle_non_paste_input(&remaining);
            }
            return true;
        }
        self.handle_non_paste_input(data)
    }

    fn invalidate(&mut self) {
        self.inner.invalidate();
    }

    fn name(&self) -> &'static str {
        "CustomEditor"
    }

    fn is_focusable(&self) -> bool {
        true
    }

    fn set_focused(&mut self, focused: bool) {
        self.inner.focused = focused;
    }
}

impl CustomEditor {
    fn handle_non_paste_input(&mut self, data: &str) -> bool {
        // 원본 `handleInput`의 뷰포트 가로채기: 자동완성이 안 떠 있으면 PageUp/PageDown은 대화 스크롤로 먼저 간다.
        if !self.inner.is_showing_autocomplete() {
            if matches(data, "pageUp") {
                self.push(Action::ViewportPageScroll(-1));
                return true;
            }
            if matches(data, "pageDown") {
                self.push(Action::ViewportPageScroll(1));
                return true;
            }
        }
        // 원본: PageUp/PageDown이 아닌 모든 키는 수동 뷰포트를 라이브로 되돌린다("type to follow").
        if !matches(data, "pageUp") && !matches(data, "pageDown") {
            self.push(Action::ViewportFollowLive);
        }
        for (id, keys) in &self.action_keys {
            if !keys.iter().any(|k| matches(data, k)) {
                continue;
            }
            let action = match *id {
                // 자동완성이 열려 있으면 Esc는 그것을 닫는 편집기 몫으로 넘어간다(실행 중이면 중단이 먼저).
                "app.interrupt" if self.inner.is_showing_autocomplete() && !self.busy.get() => continue,
                "app.interrupt" => Action::Escape,
                "app.tools.expand" => Action::ToolsExpand,
                "app.clear" => Action::Clear,
                "app.exit" => Action::Exit,
                "app.message.dequeue" => Action::Dequeue,
                "app.message.queue" => Action::Queue,
                other => Action::Key(other),
            };
            self.push(action);
            return true;
        }
        for (key, id, gated) in &self.custom {
            if matches(data, key) {
                if *gated && !(self.availability)(id) {
                    continue;
                }
                self.push(Action::Key(id));
                return true;
            }
        }
        self.inner.handle_input(data);
        self.drain_events();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_tui::components::editor::EditorTheme;
    use gjc_ui::theme_tui::{get_select_list_theme, get_symbol_theme};

    fn make_editor() -> (CustomEditor, Actions) {
        gjc_ui::theme_state::init_theme(false, None, None, None, None, false);
        let tmp = tempfile::tempdir().unwrap();
        gjc_ui::app_keybindings::create(tmp.path());
        let actions: Actions = Rc::new(RefCell::new(VecDeque::new()));
        let theme = EditorTheme {
            border_color: Rc::new(|s: &str| s.to_string()),
            select_list: get_select_list_theme(),
            symbols: get_symbol_theme(),
            editor_padding_x: None,
            hint_style: None,
        };
        let editor = CustomEditor::new(
            Editor::new(theme),
            actions.clone(),
            Rc::new(Cell::new(false)),
            Rc::new(|_| false),
        );
        (editor, actions)
    }

    #[test]
    fn empty_bracketed_paste_emits_paste_text_empty() {
        let (mut editor, actions) = make_editor();
        editor.handle_input("\x1b[200~\x1b[201~");
        let list: Vec<Action> = actions.borrow().iter().cloned().collect();
        assert!(list.contains(&Action::PasteText(String::new())), "got {list:?}");
    }

    #[test]
    fn bare_escape_is_not_swallowed_by_bracketed_paste() {
        let (mut editor, actions) = make_editor();
        editor.handle_input("\x1b");
        let list: Vec<Action> = actions.borrow().iter().cloned().collect();
        assert!(list.contains(&Action::Escape), "got {list:?}");
    }
}

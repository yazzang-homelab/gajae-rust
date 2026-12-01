//! 대기 메시지 선택기(원본 `components/queued-message-selector.ts`의 `QueuedMessageSelectorComponent`).
//!
//! Alt+Up/Alt+Down으로 줄에 선 steer·follow-up을 고르고, Enter가 입력창으로 되돌려 고치고, Delete가 지우고, Ctrl+Up/Ctrl+Down이
//! 순서를 바꾼다. 원본 `QueuePaneComponent`(대기열 창, `app.queue.togglePane`)와 제목·닫기 낱말만 다른 같은 틀이라 `queue_pane.rs`가 `with_labels`로 쓴다.

use std::cell::RefCell;
use std::rc::Rc;

use gjc_tui::component::{Component, ComponentRef, Container, component_ref};
use gjc_tui::components::select_list::SelectListLayout;
use gjc_tui::components::select_list::SelectAction;
use gjc_tui::components::{SelectItem, SelectList, Spacer, Text};
use gjc_tui::key_input::matches_key;
use gjc_tui::keybindings::with_keybindings;

use super::dynamic_border::DynamicBorder;
use super::keybinding_hints::{KeyDisplayContext, format_key_hint};
use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;
use crate::theme_tui::get_select_list_theme;

/// 화면에 한 번에 보이는 항목 수(원본 `MAX_VISIBLE_QUEUED_MESSAGES`).
const MAX_VISIBLE_QUEUED_MESSAGES: usize = 8;
/// 항목을 받는 콜백.
type EntryHandler = Box<dyn FnMut(&QueuedMessageEditEntry)>;
/// 항목과 선택 위치를 받는 콜백.
type EntryIndexHandler = Box<dyn FnMut(&QueuedMessageEditEntry, usize)>;
/// 항목·선택 위치·방향(위로면 true)을 받는 콜백.
type EntryMoveHandler = Box<dyn FnMut(&QueuedMessageEditEntry, usize, bool)>;

const CTX: KeyDisplayContext = KeyDisplayContext { darwin: false };

/// 원본 `QueuedMessageEditEntry`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedMessageEditEntry {
    pub id: String,
    pub text: String,
    pub label: String,
}

pub struct QueuedMessageSelectorOptions {
    pub selected_index: usize,
    /// `tui.select.confirm`·`tui.select.cancel`의 표시 글(원본 `formatSelectAction`; 비면 `Disabled`).
    pub confirm_key: String,
    pub cancel_key: String,
    pub on_select: EntryHandler,
    pub on_delete: EntryIndexHandler,
    /// 둘째 인자는 선택 위치, 셋째는 위로(true)·아래로(false).
    pub on_move: EntryMoveHandler,
    pub on_cancel: Box<dyn FnMut()>,
}

pub struct QueuedMessageSelector {
    body: Container,
    select_list: Rc<RefCell<SelectList>>,
    entries: Vec<QueuedMessageEditEntry>,
    selected_index: usize,
    on_select: EntryHandler,
    on_delete: EntryIndexHandler,
    on_move: EntryMoveHandler,
    on_cancel: Box<dyn FnMut()>,
    name: &'static str,
}

fn is_action(data: &str, action: &str) -> bool {
    with_keybindings(|kb| kb.matches(data, action))
}

impl QueuedMessageSelector {
    pub fn new(entries: Vec<QueuedMessageEditEntry>, opts: QueuedMessageSelectorOptions) -> Self {
        Self::with_labels(entries, opts, "Queued messages", "cancel", "QueuedMessageSelector")
    }

    /// 제목·닫기 낱말만 다른 같은 틀(원본 `QueuePaneComponent`는 `Message queue`·`close`).
    pub fn with_labels(entries: Vec<QueuedMessageEditEntry>, opts: QueuedMessageSelectorOptions, title: &str, dismiss: &str, name: &'static str) -> Self {
        let selected_index = opts.selected_index.min(entries.len().saturating_sub(1));
        let key = |k: &str| format_key_hint(k, CTX);
        let select_keys = format!("{}/{}", key("alt+up"), key("alt+down"));
        let delete_key = key("delete");
        let move_keys = format!("{}/{}", key("ctrl+up"), key("ctrl+down"));
        let edit_key = if opts.confirm_key.is_empty() { "Disabled".to_string() } else { opts.confirm_key };
        let cancel_key = if opts.cancel_key.is_empty() { "Disabled".to_string() } else { opts.cancel_key };
        let item_hint = format!("{edit_key} edit · {delete_key} remove · {move_keys} move");
        let controls_hint = format!("{select_keys} select · {item_hint} · {cancel_key} {dismiss}");
        let items: Vec<SelectItem> = entries
            .iter()
            .enumerate()
            .map(|(i, e)| SelectItem { value: e.id.clone(), label: format!("{} {}", e.label, i + 1), description: Some(e.text.clone()), hint: Some(item_hint.clone()), disabled: false })
            .collect();

        let t = theme();
        let mut body = Container::new();
        body.add_child(component_ref(Spacer::new(1)));
        body.add_child(component_ref(Text::new(t.bold(title), 1, 0, None)));
        body.add_child(component_ref(Text::new(t.fg(ThemeColor::Muted, &controls_hint), 1, 0, None)));
        body.add_child(component_ref(Spacer::new(1)));
        body.add_child(component_ref(DynamicBorder::new(None)));
        let select_list = Rc::new(RefCell::new(SelectList::new(items, MAX_VISIBLE_QUEUED_MESSAGES, Rc::new(get_select_list_theme), SelectListLayout::default())));
        select_list.borrow_mut().set_selected_index(selected_index as i64);
        let list_ref: ComponentRef = select_list.clone();
        body.add_child(list_ref);
        body.add_child(component_ref(DynamicBorder::new(None)));
        Self { body, select_list, entries, selected_index, on_select: opts.on_select, on_delete: opts.on_delete, on_move: opts.on_move, on_cancel: opts.on_cancel, name }
    }

    /// 목록이 가진 선택 위치(원본은 `onSelectionChange`로 따라간다).
    fn sync_selected(&mut self) {
        let value = self.select_list.borrow().selected_item().map(|i| i.value.clone());
        if let Some(v) = value
            && let Some(i) = self.entries.iter().position(|e| e.id == v)
        {
            self.selected_index = i;
        }
    }

    fn selected(&self) -> Option<QueuedMessageEditEntry> {
        self.entries.get(self.selected_index).cloned()
    }
}

impl Component for QueuedMessageSelector {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.body.render(width)
    }

    fn handle_input(&mut self, data: &str) -> bool {
        if is_action(data, "tui.select.confirm") {
            if let Some(e) = self.selected() {
                (self.on_select)(&e);
            }
            return true;
        }
        if is_action(data, "tui.select.cancel") {
            (self.on_cancel)();
            return true;
        }
        let navigation = [("tui.select.up", SelectAction::Up), ("tui.select.down", SelectAction::Down), ("tui.select.pageUp", SelectAction::PageUp), ("tui.select.pageDown", SelectAction::PageDown)]
            .into_iter()
            .find(|(a, _)| is_action(data, a))
            .map(|(_, a)| a);
        if let Some(action) = navigation {
            self.select_list.borrow_mut().handle_navigation(action);
            self.sync_selected();
            return true;
        }
        if matches_key(data, "enter") || matches_key(data, "escape") {
            return true;
        }
        if matches_key(data, "alt+up") || matches_key(data, "alt+down") {
            let n = self.entries.len();
            self.selected_index = if matches_key(data, "alt+up") { (self.selected_index + n - 1) % n } else { (self.selected_index + 1) % n };
            self.select_list.borrow_mut().set_selected_index(self.selected_index as i64);
            return true;
        }
        if matches_key(data, "ctrl+up") || matches_key(data, "ctrl+shift+up") {
            if let Some(e) = self.selected() {
                (self.on_move)(&e, self.selected_index, true);
            }
            return true;
        }
        if matches_key(data, "ctrl+down") || matches_key(data, "ctrl+shift+down") {
            if let Some(e) = self.selected() {
                (self.on_move)(&e, self.selected_index, false);
            }
            return true;
        }
        if matches_key(data, "delete") {
            if let Some(e) = self.selected() {
                (self.on_delete)(&e, self.selected_index);
            }
            return true;
        }
        self.select_list.borrow_mut().handle_input(data);
        self.sync_selected();
        true
    }

    fn invalidate(&mut self) {
        self.body.invalidate();
    }

    fn name(&self) -> &'static str {
        self.name
    }
}

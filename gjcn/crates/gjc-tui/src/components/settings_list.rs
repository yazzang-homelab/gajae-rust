//! 설정 목록(원본 `components/settings-list.ts`): 값 순환·하위 메뉴·검색·스크롤·설명 영역.
//!
//! 원본의 `navigationLocked`(하위 메뉴가 방향키 잠금을 알리는 비공식 속성)는 `Component` 트레잇에 해당 항목이 없어 옮기지 않았다.

use std::cell::RefCell;
use std::rc::Rc;

use super::StyleFn;
use crate::component::Component;
use crate::key_input::{extract_printable_text, matches_key};
use crate::keybindings::with_keybindings;
use crate::text::Ellipsis;
use crate::unicode::graphemes_str;
use crate::utils::{padding, truncate_to_width, visible_width, wrap_text_with_ansi};

/// 하위 메뉴의 끝맺음 콜백: `(선택한 값, 편집 여부)`. 값이 `None`이면 저장하지 않고 닫기만 한다.
pub type SubmenuDone = Rc<dyn Fn(Option<String>, Option<bool>)>;
/// 하위 메뉴 생성기: `(표시용 값, done, 저장된 값) -> 컴포넌트`.
pub type SubmenuFactory = Rc<dyn Fn(&str, SubmenuDone, &str) -> Box<dyn Component>>;

#[derive(Clone, Default)]
pub struct SettingItem {
    pub id: String,
    pub label: String,
    pub description: Option<String>,
    pub current_value: String,
    /// 있으면 Enter/Space가 이 값들을 순환한다.
    pub values: Option<Vec<String>>,
    /// 있으면 Enter가 하위 메뉴를 연다.
    pub submenu: Option<SubmenuFactory>,
}

/// 선택 여부를 받아 글을 꾸미는 콜백.
pub type SelectionStyleFn = Rc<dyn Fn(&str, bool) -> String>;
/// 값 변경 콜백: `(id, 새 값)`.
type ChangeHandler = Box<dyn FnMut(&str, &str)>;
/// 선택 항목 변경 콜백(항목이 없으면 `None`).
type SelectionChangeHandler = Box<dyn FnMut(Option<&SettingItem>)>;

#[derive(Clone)]
pub struct SettingsListTheme {
    pub label: SelectionStyleFn,
    pub value: SelectionStyleFn,
    pub description: StyleFn,
    pub cursor: String,
    pub hint: StyleFn,
}

/// 하위 메뉴가 부른 `done`의 효과. 항목 객체를 붙잡고 있던 원본 클로저처럼 id와 항목 세대를 함께 들고 다닌다.
enum DoneEvent {
    Commit { id: String, generation: u64, value: String },
    Close,
}

pub struct SettingsList {
    all_items: Vec<SettingItem>,
    /// 검색으로 걸러진 항목의 `all_items` 번호(원본에서는 같은 객체를 가리키는 배열).
    items: Vec<usize>,
    search_query: String,
    theme: SettingsListTheme,
    selected_index: usize,
    max_visible: usize,
    on_change: ChangeHandler,
    on_cancel: Box<dyn FnMut()>,
    on_selection_change: Option<SelectionChangeHandler>,
    description_rows: usize,
    submenu: Option<Box<dyn Component>>,
    submenu_item_index: Option<usize>,
    /// 하위 메뉴가 부른 `done`이 쌓이는 곳(콜백 안에서는 목록을 바꿀 수 없다).
    done_events: Rc<RefCell<Vec<(usize, DoneEvent)>>>,
    /// `set_items`로 목록이 통째로 바뀔 때마다 늘어난다(이전 항목 객체와 새 항목 구분).
    generation: u64,
}

impl SettingsList {
    pub fn new(
        items: Vec<SettingItem>,
        max_visible: usize,
        theme: SettingsListTheme,
        on_change: ChangeHandler,
        on_cancel: Box<dyn FnMut()>,
        on_selection_change: Option<SelectionChangeHandler>,
        description_rows: usize,
    ) -> Self {
        let n = items.len();
        let mut s = Self {
            all_items: items,
            items: (0..n).collect(),
            search_query: String::new(),
            theme,
            selected_index: 0,
            max_visible,
            on_change,
            on_cancel,
            on_selection_change,
            description_rows,
            submenu: None,
            submenu_item_index: None,
            done_events: Rc::new(RefCell::new(Vec::new())),
            generation: 0,
        };
        s.notify_selection_change();
        s
    }

    fn clamp_selected_index(&mut self) {
        self.selected_index = if self.items.is_empty() { 0 } else { self.selected_index.min(self.items.len() - 1) };
    }

    /// 항목의 현재 값을 바꾼다.
    pub fn update_value(&mut self, id: &str, new_value: &str) {
        if let Some(item) = self.all_items.iter_mut().find(|i| i.id == id) {
            item.current_value = new_value.to_string();
        }
    }

    /// 항목 전체를 바꾼다. 이전 선택 번호가 유효하면 유지하고 아니면 끝으로 당긴다. 열린 하위 메뉴는 건드리지 않는다.
    pub fn set_items(&mut self, items: Vec<SettingItem>) {
        self.all_items = items;
        self.generation += 1;
        self.items = self.filter_items();
        self.clamp_selected_index();
        self.notify_selection_change();
    }

    fn filter_items(&self) -> Vec<usize> {
        let query = self.search_query.to_lowercase();
        (0..self.all_items.len()).filter(|&i| query.is_empty() || self.all_items[i].label.to_lowercase().contains(&query)).collect()
    }

    fn set_search_query(&mut self, query: &str) {
        use unicode_normalization::UnicodeNormalization;
        self.search_query = query.nfc().collect();
        self.items = self.filter_items();
        self.selected_index = 0;
        self.notify_selection_change();
    }

    fn notify_selection_change(&mut self) {
        let item = self.items.get(self.selected_index).map(|&i| &self.all_items[i]);
        if let Some(cb) = self.on_selection_change.as_mut() {
            cb(item);
        }
    }

    /// Flush any queued submenu completion/close callbacks immediately.
    pub fn flush_submenu_done(&mut self) {
        self.drain_done();
    }

    /// 하위 메뉴가 부른 `done`을 처리한다(원본 `done` 콜백 본문).
    fn drain_done(&mut self) {
        let events: Vec<(usize, DoneEvent)> = std::mem::take(&mut *self.done_events.borrow_mut());
        for (idx, ev) in events {
            match ev {
                DoneEvent::Commit { id, generation, value } => {
                    if generation == self.generation
                        && let Some(item) = self.all_items.get_mut(idx)
                    {
                        item.current_value = value.clone();
                    }
                    (self.on_change)(&id, &value);
                }
                DoneEvent::Close => self.close_submenu(),
            }
        }
    }

    fn close_submenu(&mut self) {
        self.submenu = None;
        if let Some(idx) = self.submenu_item_index.take() {
            self.selected_index = idx;
            self.clamp_selected_index();
            self.notify_selection_change();
        }
    }

    fn activate_item(&mut self) {
        let Some(&item_idx) = self.items.get(self.selected_index) else { return };
        if let Some(factory) = self.all_items[item_idx].submenu.clone() {
            self.submenu_item_index = Some(self.selected_index);
            let stored = self.all_items[item_idx].current_value.clone();
            let display = sanitize_display_line(&stored);
            let events = self.done_events.clone();
            let stored_for_done = stored.clone();
            let item_id = self.all_items[item_idx].id.clone();
            let generation = self.generation;
            let done: SubmenuDone = Rc::new(move |selected: Option<String>, edited: Option<bool>| {
                if let Some(value) = selected {
                    let committed = if edited == Some(false) { stored_for_done.clone() } else { value };
                    events.borrow_mut().push((item_idx, DoneEvent::Commit { id: item_id.clone(), generation, value: committed }));
                }
                events.borrow_mut().push((item_idx, DoneEvent::Close));
            });
            let component = factory(&display, done, &stored);
            // 만드는 도중에 `done`이 불렸으면 원본처럼 먼저 닫고, 그 뒤에 만든 컴포넌트를 건다.
            self.drain_done();
            self.submenu = Some(component);
        } else if let Some(values) = self.all_items[item_idx].values.clone().filter(|v| !v.is_empty()) {
            let current = values.iter().position(|v| *v == self.all_items[item_idx].current_value);
            let next = current.map_or(0, |i| (i + 1) % values.len());
            let new_value = values[next].clone();
            self.all_items[item_idx].current_value = new_value.clone();
            let id = self.all_items[item_idx].id.clone();
            (self.on_change)(&id, &new_value);
        }
    }

    fn render_main_list(&self, width: usize) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        let t = &self.theme;
        if !self.search_query.is_empty() {
            lines.push((t.hint)(&truncate_to_width(&format!("  Search: {}", self.search_query), width, Ellipsis::Unicode, false)));
            lines.push(String::new());
        }
        if self.items.is_empty() {
            lines.push((t.hint)(if self.search_query.is_empty() { "  No settings available" } else { "  No matching settings" }));
            if !self.search_query.is_empty() {
                lines.push(String::new());
                lines.push((t.hint)(&truncate_to_width("  Type to search · Backspace to edit · Esc to clear", width, Ellipsis::Unicode, false)));
            }
            return lines;
        }

        let len = self.items.len() as i64;
        let max_visible = self.max_visible as i64;
        let start = 0i64.max((self.selected_index as i64 - max_visible / 2).min(len - max_visible));
        let end = (start + max_visible).min(len);

        let longest = self.items.iter().map(|&i| visible_width(&self.all_items[i].label)).max().unwrap_or(0);
        let max_label_width = 30usize.min(width.saturating_sub(12)).min(longest);

        for i in start..end {
            let item = &self.all_items[self.items[i as usize]];
            let is_selected = i as usize == self.selected_index;
            let prefix = if is_selected { t.cursor.clone() } else { "  ".to_string() };
            let prefix_width = visible_width(&prefix);
            let label_padded = format!(
                "{}{}",
                truncate_to_width(&item.label, max_label_width, Ellipsis::Omit, false),
                padding(max_label_width.saturating_sub(visible_width(&item.label)))
            );
            let label_text = (t.label)(&label_padded, is_selected);
            let separator = "  ";
            let used = prefix_width + max_label_width + visible_width(separator);
            let value_max = width.saturating_sub(used + 2);
            let safe_value = sanitize_display_line(&item.current_value);
            let value_text = (t.value)(&truncate_to_width(&safe_value, value_max, Ellipsis::Omit, false), is_selected);
            lines.push(truncate_to_width(&format!("{prefix}{label_text}{separator}{value_text}"), width, Ellipsis::Unicode, false));
        }

        if start > 0 || end < len {
            let scroll_text = format!("  ({}/{})", self.selected_index + 1, self.items.len());
            lines.push((t.hint)(&truncate_to_width(&scroll_text, width.saturating_sub(2), Ellipsis::Omit, false)));
        }

        let selected = &self.all_items[self.items[self.selected_index]];
        if self.description_rows > 0 {
            lines.push(String::new());
            let wrapped = match &selected.description {
                Some(d) if !d.is_empty() => wrap_text_with_ansi(d, width.saturating_sub(4)),
                _ => Vec::new(),
            };
            for i in 0..self.description_rows {
                let line = wrapped.get(i).map_or("", String::as_str);
                lines.push(if line.is_empty() { String::new() } else { (t.description)(&format!("  {line}")) });
            }
        } else if let Some(d) = selected.description.as_ref().filter(|d| !d.is_empty()) {
            lines.push(String::new());
            for line in wrap_text_with_ansi(d, width.saturating_sub(4)) {
                lines.push((t.description)(&format!("  {line}")));
            }
        }

        lines.push(String::new());
        let hint = if self.search_query.is_empty() {
            "  Type to search · Enter/Space to change · Esc to cancel"
        } else {
            "  Type to search · Enter to change · Backspace to edit · Esc to clear"
        };
        lines.push(truncate_to_width(&(t.hint)(hint), width, Ellipsis::Unicode, false));
        lines
    }
}

/// 한 줄로 보여 줄 비신뢰 문자열 정리(원본 `sanitizeDisplayLine`).
fn sanitize_display_line(text: &str) -> String {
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
    gjc_core::sanitize::sanitize_text(&flat)
        .chars()
        .filter(|c| !matches!(*c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .collect()
}

impl Component for SettingsList {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.drain_done();
        if let Some(sub) = self.submenu.as_mut() {
            return sub.render(width);
        }
        self.render_main_list(width)
    }

    fn handle_input(&mut self, data: &str) -> bool {
        if let Some(sub) = self.submenu.as_mut() {
            sub.handle_input(data);
            self.drain_done();
            return true;
        }
        let m = |k: &str| with_keybindings(|kb| kb.matches(data, k));
        let n = self.items.len();
        if n > 0 && m("tui.select.up") {
            self.selected_index = if self.selected_index == 0 { n - 1 } else { self.selected_index - 1 };
            self.notify_selection_change();
            return true;
        }
        if n > 0 && m("tui.select.down") {
            self.selected_index = if self.selected_index == n - 1 { 0 } else { self.selected_index + 1 };
            self.notify_selection_change();
            return true;
        }
        if n > 0 && (m("tui.select.confirm") || data == "\n" || (data == " " && self.search_query.is_empty())) {
            self.activate_item();
            return true;
        }
        if m("tui.select.cancel") {
            if self.search_query.is_empty() {
                (self.on_cancel)();
            } else {
                self.set_search_query("");
            }
            return true;
        }
        if !self.search_query.is_empty() && matches_key(data, "backspace") {
            let mut graphemes: Vec<&str> = graphemes_str(&self.search_query).collect();
            graphemes.pop();
            let q = graphemes.concat();
            self.set_search_query(&q);
            return true;
        }
        if let Some(text) = extract_printable_text(data).filter(|t| !t.is_empty()) {
            let q = format!("{}{text}", self.search_query);
            self.set_search_query(&q);
        }
        true
    }

    fn invalidate(&mut self) {
        if let Some(sub) = self.submenu.as_mut() {
            sub.invalidate();
        }
    }

    fn name(&self) -> &'static str {
        "SettingsList"
    }
}

//! 선택 목록(원본 `components/select-list.ts`).

use std::rc::Rc;

use crate::component::Component;
use crate::keybindings::with_keybindings;
use crate::symbols::SymbolTheme;
use crate::text::Ellipsis;
use crate::utils::{padding, replace_tabs, truncate_to_width, visible_width};

const DEFAULT_PRIMARY_COLUMN_WIDTH: i64 = 32;
const PRIMARY_COLUMN_GAP: i64 = 2;
const MIN_DESCRIPTION_WIDTH: i64 = 10;

/// 자바스크립트 `\s`와 같은 공백 판정(U+0085는 제외, U+FEFF는 포함).
fn is_js_space(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

fn sanitize_single_line(text: &str) -> String {
    let t = replace_tabs(text);
    t.split(is_js_space).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ")
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectItem {
    pub value: String,
    pub label: String,
    pub description: Option<String>,
    pub hint: Option<String>,
    /// 흐리게 그려지고 선택될 수 없다.
    pub disabled: bool,
}

#[derive(Clone)]
pub struct SelectListTheme {
    pub selected_prefix: Rc<dyn Fn(&str) -> String>,
    pub selected_text: Rc<dyn Fn(&str) -> String>,
    pub description: Rc<dyn Fn(&str) -> String>,
    pub scroll_info: Rc<dyn Fn(&str) -> String>,
    pub no_match: Rc<dyn Fn(&str) -> String>,
    pub symbols: SymbolTheme,
}

pub struct TruncatePrimaryContext<'a> {
    pub text: &'a str,
    pub max_width: usize,
    pub column_width: usize,
    pub item: &'a SelectItem,
    pub is_selected: bool,
}

#[derive(Default)]
pub struct SelectListLayout {
    pub min_primary_column_width: Option<i64>,
    pub max_primary_column_width: Option<i64>,
    pub truncate_primary: Option<TruncatePrimary>,
}

/// 첫 열 글 자르기 함수.
pub type TruncatePrimary = Box<dyn Fn(&TruncatePrimaryContext) -> String>;
/// 테마를 그때그때 읽는 함수.
pub type ThemeSource = Rc<dyn Fn() -> SelectListTheme>;
/// 항목을 받는 콜백.
pub type ItemHook = Box<dyn FnMut(&SelectItem)>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SelectAction {
    Up,
    Down,
    PageUp,
    PageDown,
}

pub struct SelectList {
    items: Vec<SelectItem>,
    filtered: Vec<SelectItem>,
    max_visible: usize,
    theme: ThemeSource,
    layout: SelectListLayout,
    /// 선택된 활성 항목 위치. 없으면 -1.
    selected_index: i64,
    viewport_start: i64,
    pub on_select: Option<ItemHook>,
    pub on_cancel: Option<Box<dyn FnMut()>>,
    pub on_selection_change: Option<ItemHook>,
}

impl SelectList {
    pub fn new(items: Vec<SelectItem>, max_visible: usize, theme: Rc<dyn Fn() -> SelectListTheme>, layout: SelectListLayout) -> Self {
        let mut s = Self {
            filtered: items.clone(),
            items,
            max_visible,
            theme,
            layout,
            selected_index: 0,
            viewport_start: 0,
            on_select: None,
            on_cancel: None,
            on_selection_change: None,
        };
        s.selected_index = s.first_enabled_index();
        s.sync_viewport(s.selected_index.max(0));
        s
    }

    pub fn set_filter(&mut self, filter: &str) {
        let f = filter.to_lowercase();
        self.filtered = self.items.iter().filter(|i| i.value.to_lowercase().starts_with(&f)).cloned().collect();
        self.selected_index = self.first_enabled_index();
        self.sync_viewport(self.selected_index.max(0));
    }

    pub fn set_selected_index(&mut self, index: i64) {
        if self.filtered.is_empty() {
            self.selected_index = -1;
            self.viewport_start = 0;
            return;
        }
        let clamped = index.clamp(0, self.filtered.len() as i64 - 1);
        self.selected_index = self.find_enabled(clamped, 1, false).or_else(|| self.find_enabled(clamped, -1, false)).unwrap_or(-1);
        self.sync_viewport(if self.selected_index >= 0 { self.selected_index } else { clamped });
    }

    pub fn selected_item(&self) -> Option<&SelectItem> {
        usize::try_from(self.selected_index).ok().and_then(|i| self.filtered.get(i)).filter(|i| !i.disabled)
    }

    pub fn handle_navigation(&mut self, action: SelectAction) {
        match action {
            SelectAction::Up => self.move_selection(-1),
            SelectAction::Down => self.move_selection(1),
            SelectAction::PageUp => self.move_page(-1),
            SelectAction::PageDown => self.move_page(1),
        }
    }

    fn theme(&self) -> SelectListTheme {
        (self.theme)()
    }

    fn len(&self) -> i64 {
        self.filtered.len() as i64
    }

    fn first_enabled_index(&self) -> i64 {
        self.filtered.iter().position(|i| !i.disabled).map_or(-1, |i| i as i64)
    }

    fn find_enabled(&self, start: i64, direction: i64, wrap: bool) -> Option<i64> {
        let n = self.len();
        for step in 0..n {
            let mut index = start + step * direction;
            if index < 0 || index >= n {
                if !wrap {
                    return None;
                }
                index = (index + n).rem_euclid(n);
            }
            if !self.filtered[index as usize].disabled {
                return Some(index);
            }
        }
        None
    }

    fn all_enabled(&self) -> bool {
        self.filtered.iter().all(|i| !i.disabled)
    }

    fn max_viewport_start(&self) -> i64 {
        (self.len() - self.max_visible as i64).max(0)
    }

    fn clamped_viewport_start(&self) -> i64 {
        self.viewport_start.min(self.max_viewport_start()).max(0)
    }

    fn start_for_selection(&self, index: i64) -> i64 {
        (index - (self.max_visible as i64 / 2)).min(self.max_viewport_start()).max(0)
    }

    fn sync_viewport(&mut self, index: i64) {
        self.viewport_start = self.start_for_selection(index);
    }

    fn move_viewport(&mut self, delta: i64, wrap: bool) {
        let max_start = self.max_viewport_start();
        if max_start == 0 {
            return;
        }
        let next = self.viewport_start + delta;
        self.viewport_start = if wrap { (next + max_start + 1).rem_euclid(max_start + 1) } else { next.min(max_start).max(0) };
    }

    fn notify_selection_change(&mut self) {
        let item = usize::try_from(self.selected_index).ok().and_then(|i| self.filtered.get(i)).filter(|i| !i.disabled).cloned();
        if let (Some(item), Some(f)) = (item, self.on_selection_change.as_mut()) {
            f(&item);
        }
    }

    fn move_selection(&mut self, direction: i64) {
        if self.filtered.is_empty() {
            return;
        }
        if self.selected_index < 0 && self.first_enabled_index() < 0 {
            self.move_viewport(direction, true);
            return;
        }
        let n = self.len();
        let start = if self.selected_index < 0 {
            if direction == 1 { 0 } else { n - 1 }
        } else {
            (self.selected_index + direction + n).rem_euclid(n)
        };
        let Some(next) = self.find_enabled(start, direction, true) else { return };
        if next == self.selected_index {
            if self.all_enabled() {
                self.notify_selection_change();
            }
            return;
        }
        self.selected_index = next;
        self.sync_viewport(next);
        self.notify_selection_change();
    }

    fn move_page(&mut self, direction: i64) {
        if self.filtered.is_empty() {
            return;
        }
        let mv = self.max_visible as i64;
        if self.selected_index < 0 && self.first_enabled_index() < 0 {
            self.move_viewport(direction * mv, false);
            return;
        }
        let n = self.len();
        let from = if self.selected_index < 0 {
            if direction == 1 { -1 } else { n }
        } else {
            self.selected_index
        };
        let target = (from + direction * mv).min(n - 1).max(0);
        let Some(next) = self.find_enabled(target, direction, false).or_else(|| self.find_enabled(target, -direction, false)) else { return };
        if next == self.selected_index {
            if self.all_enabled() {
                self.notify_selection_change();
            }
            return;
        }
        self.selected_index = next;
        self.sync_viewport(next);
        self.notify_selection_change();
    }

    fn display_value(item: &SelectItem) -> String {
        sanitize_single_line(if item.label.is_empty() { &item.value } else { &item.label })
    }

    fn primary_bounds(&self) -> (i64, i64) {
        let l = &self.layout;
        let raw_min = l.min_primary_column_width.or(l.max_primary_column_width).unwrap_or(DEFAULT_PRIMARY_COLUMN_WIDTH);
        let raw_max = l.max_primary_column_width.or(l.min_primary_column_width).unwrap_or(DEFAULT_PRIMARY_COLUMN_WIDTH);
        (raw_min.min(raw_max).max(1), raw_min.max(raw_max).max(1))
    }

    fn primary_column_width(&self) -> i64 {
        let (min, max) = self.primary_bounds();
        if min == max {
            return min;
        }
        let mut widest = 0i64;
        for item in &self.filtered {
            widest = widest.max(visible_width(&Self::display_value(item)) as i64 + PRIMARY_COLUMN_GAP);
            if widest >= max {
                return max;
            }
        }
        widest.clamp(min, max)
    }

    fn truncate_primary(&self, item: &SelectItem, is_selected: bool, max_width: i64, column_width: i64) -> String {
        let display = Self::display_value(item);
        let mw = max_width.max(0) as usize;
        let truncated = match &self.layout.truncate_primary {
            Some(f) => f(&TruncatePrimaryContext { text: &display, max_width: mw, column_width: column_width.max(0) as usize, item, is_selected }),
            None => truncate_to_width(&display, mw, Ellipsis::Omit, false),
        };
        truncate_to_width(&truncated, mw, Ellipsis::Omit, false)
    }

    fn render_item(&self, item: &SelectItem, is_selected: bool, width: i64, description: Option<&str>, primary_column_width: i64) -> String {
        let theme = self.theme();
        let prefix = if is_selected { format!("{} ", theme.symbols.cursor) } else { padding(visible_width(&theme.symbols.cursor) + 1) };
        let prefix_width = visible_width(&prefix) as i64;
        if let Some(desc) = description.filter(|d| !d.is_empty())
            && width > 40
        {
            let eff = 1.max(primary_column_width.min(width - prefix_width - 4));
            let max_primary = 1.max(eff - PRIMARY_COLUMN_GAP);
            let value = self.truncate_primary(item, is_selected, max_primary, eff);
            let value_width = visible_width(&value) as i64;
            let spacing = padding(1.max(eff - value_width) as usize);
            let desc_start = prefix_width + value_width + spacing.len() as i64;
            let remaining = width - desc_start - 2;
            if remaining > MIN_DESCRIPTION_WIDTH {
                let d = truncate_to_width(desc, remaining as usize, Ellipsis::Omit, false);
                if item.disabled {
                    return (theme.description)(&format!("{prefix}{value}{spacing}{d}"));
                }
                if is_selected {
                    return (theme.selected_text)(&format!("{prefix}{value}{spacing}{d}"));
                }
                let desc_text = (theme.description)(&format!("{spacing}{d}"));
                return format!("{prefix}{value}{desc_text}");
            }
        }
        let max_width = width - prefix_width - 2;
        let value = self.truncate_primary(item, is_selected, max_width, max_width);
        if item.disabled {
            return (theme.description)(&format!("{prefix}{value}"));
        }
        if is_selected {
            return (theme.selected_text)(&format!("{prefix}{value}"));
        }
        format!("{prefix}{value}")
    }
}

impl Component for SelectList {
    fn render(&mut self, width: usize) -> Vec<String> {
        let theme = self.theme();
        let mut lines = Vec::new();
        if self.filtered.is_empty() {
            lines.push(truncate_to_width(&(theme.no_match)("  No matching commands"), width, Ellipsis::Omit, false));
            return lines;
        }
        let w = width as i64;
        let primary = self.primary_column_width();
        let start = if self.selected_index >= 0 { self.start_for_selection(self.selected_index) } else { self.clamped_viewport_start() };
        let end = (start + self.max_visible as i64).min(self.len());
        for i in start..end {
            let item = &self.filtered[i as usize];
            let is_selected = i == self.selected_index && !item.disabled;
            let desc = item.description.as_deref().filter(|d| !d.is_empty()).map(sanitize_single_line);
            lines.push(self.render_item(item, is_selected, w, desc.as_deref(), primary));
        }
        if start > 0 || end < self.len() {
            let position = if self.selected_index >= 0 { (self.selected_index + 1).to_string() } else { "-".to_string() };
            let scroll_text = format!("  ({position}/{})", self.len());
            lines.push((theme.scroll_info)(&truncate_to_width(&scroll_text, (w - 2).max(0) as usize, Ellipsis::Omit, false)));
        }
        lines
    }

    fn handle_input(&mut self, data: &str) -> bool {
        let m = |k: &str| with_keybindings(|kb| kb.matches(data, k));
        if self.filtered.is_empty() {
            if m("tui.select.cancel")
                && let Some(f) = self.on_cancel.as_mut()
            {
                f();
            }
            return true;
        }
        if m("tui.select.up") {
            self.move_selection(-1);
        } else if m("tui.select.down") {
            self.move_selection(1);
        } else if m("tui.select.pageUp") {
            self.move_page(-1);
        } else if m("tui.select.pageDown") {
            self.move_page(1);
        } else if m("tui.select.confirm") || data == "\n" {
            let item = usize::try_from(self.selected_index).ok().and_then(|i| self.filtered.get(i)).filter(|i| !i.disabled).cloned();
            if let (Some(item), Some(f)) = (item, self.on_select.as_mut()) {
                f(&item);
            }
        } else if m("tui.select.cancel")
            && let Some(f) = self.on_cancel.as_mut()
        {
            f();
        }
        true
    }

    fn name(&self) -> &'static str {
        "SelectList"
    }
}

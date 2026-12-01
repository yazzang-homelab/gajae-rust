//! 가로 탭 막대(원본 `components/tab-bar.ts`): `Label:  Tab1   Tab2  (tab to cycle)`. Tab/→ 다음, Shift+Tab/← 이전(순환).

use super::StyleFn;
use crate::component::Component;
use crate::key_input::matches_key;
use crate::utils::{truncate_to_width, visible_width};
use crate::text::Ellipsis;

/// 활성 탭 변경 콜백: `(탭, 번호)`.
pub type TabChangeHandler = Box<dyn FnMut(&Tab, usize)>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tab {
    pub id: String,
    pub label: String,
}

#[derive(Clone)]
pub struct TabBarTheme {
    pub label: StyleFn,
    pub active_tab: StyleFn,
    pub inactive_tab: StyleFn,
    pub hint: StyleFn,
}

pub struct TabBar {
    tabs: Vec<Tab>,
    active_index: i64,
    theme: TabBarTheme,
    label: String,
    navigation_hint: String,
    /// 활성 탭이 바뀔 때 부른다.
    pub on_tab_change: Option<TabChangeHandler>,
}

impl TabBar {
    pub fn new(label: &str, tabs: Vec<Tab>, theme: TabBarTheme, initial_index: i64, navigation_hint: Option<&str>) -> Self {
        Self {
            label: label.to_string(),
            tabs,
            theme,
            active_index: initial_index,
            navigation_hint: navigation_hint.unwrap_or("(tab to cycle)").to_string(),
            on_tab_change: None,
        }
    }

    pub fn active_tab(&self) -> Option<&Tab> {
        usize::try_from(self.active_index).ok().and_then(|i| self.tabs.get(i))
    }

    pub fn active_index(&self) -> i64 {
        self.active_index
    }

    /// 인덱스로 활성 탭을 정한다(유효 범위로 자른다).
    pub fn set_active_index(&mut self, index: i64) {
        let new_index = index.min(self.tabs.len() as i64 - 1).max(0);
        if new_index != self.active_index {
            self.active_index = new_index;
            if let Some(cb) = self.on_tab_change.as_mut() {
                cb(&self.tabs[new_index as usize], new_index as usize);
            }
        }
    }

    pub fn next_tab(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        let n = self.tabs.len() as i64;
        self.set_active_index((self.active_index + 1) % n);
    }

    pub fn prev_tab(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        let n = self.tabs.len() as i64;
        self.set_active_index((self.active_index - 1 + n) % n);
    }
}

impl Component for TabBar {
    fn render(&mut self, width: usize) -> Vec<String> {
        let max_width = width.max(1);
        let mut chunks: Vec<String> = vec![(self.theme.label)(&format!("{}:", self.label)), "  ".to_string()];
        for (i, tab) in self.tabs.iter().enumerate() {
            let text = format!(" {} ", tab.label);
            chunks.push(if i as i64 == self.active_index { (self.theme.active_tab)(&text) } else { (self.theme.inactive_tab)(&text) });
            if i + 1 < self.tabs.len() {
                chunks.push("  ".to_string());
            }
        }
        chunks.push("  ".to_string());
        chunks.push((self.theme.hint)(&self.navigation_hint));

        let mut lines: Vec<String> = Vec::new();
        let mut current = String::new();
        let mut current_width = 0usize;
        for chunk in &chunks {
            let cw = visible_width(chunk);
            if cw == 0 {
                continue;
            }
            if cw > max_width {
                if !current.is_empty() {
                    lines.push(std::mem::take(&mut current));
                    current_width = 0;
                }
                lines.push(truncate_to_width(chunk, max_width, Ellipsis::Unicode, false));
                continue;
            }
            if current_width > 0 && current_width + cw > max_width {
                lines.push(std::mem::take(&mut current));
                current_width = 0;
            }
            current.push_str(chunk);
            current_width += cw;
        }
        if !current.is_empty() {
            lines.push(current);
        }
        if lines.is_empty() { vec![String::new()] } else { lines }
    }

    fn handle_input(&mut self, data: &str) -> bool {
        if matches_key(data, "tab") || matches_key(data, "right") {
            self.next_tab();
            return true;
        }
        if matches_key(data, "shift+tab") || matches_key(data, "left") {
            self.prev_tab();
            return true;
        }
        false
    }

    fn name(&self) -> &'static str {
        "TabBar"
    }
}

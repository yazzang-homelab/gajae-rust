//! 포크할 프롬프트 선택기(원본 `components/user-message-selector.ts`의 `UserMessageSelectorComponent`와 `UserMessageList`).
//!
//! 이식한 것: 머리말(제목·안내 세 줄)·위/아래(처음↔끝 되돌아감)·Enter·취소 키·가운데 맞춤 스크롤과 `(n/m)` 표시·화면 줄 수에 맞춘 보이는 개수.
//! 이식하지 않은 것(이유): 메시지가 없을 때 100ms 뒤 자동 취소(호출 쪽이 메시지가 없으면 선택기를 열지 않는다).

use std::rc::Rc;

use gjc_tui::component::Component;
use gjc_tui::components::{Spacer, Text};
use gjc_tui::key_input::matches_key;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::truncate_to_width;

use super::keybinding_matchers::matches_select_cancel;
use super::dynamic_border::DynamicBorder;
use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;

/// 선택지 하나(원본 `UserMessageItem`).
pub struct UserMessageItem {
    pub id: String,
    pub text: String,
}

pub struct UserMessageSelector {
    messages: Vec<UserMessageItem>,
    selected: usize,
    selection_in_flight: bool,
    on_select: Box<dyn FnMut(&str)>,
    on_cancel: Box<dyn FnMut()>,
    /// 터미널 줄 수(원본 `getViewportRows`).
    viewport_rows: Rc<dyn Fn() -> usize>,
}

impl UserMessageSelector {
    /// 가장 최근 메시지를 처음 고른다.
    pub fn new(messages: Vec<UserMessageItem>, on_select: Box<dyn FnMut(&str)>, on_cancel: Box<dyn FnMut()>, viewport_rows: Rc<dyn Fn() -> usize>) -> Self {
        let selected = messages.len().saturating_sub(1);
        Self { messages, selected, selection_in_flight: false, on_select, on_cancel, viewport_rows }
    }

    fn header(width: usize) -> Vec<String> {
        let t = theme();
        let mut out = Spacer::new(1).render(width);
        out.extend(Text::new(t.bold("Fork from Prompt"), 1, 0, None).render(width));
        for line in [
            "Creates a new session with history before the prompt; shared files stay in the same cwd.",
            "The selected prompt is restored for editing, not submitted.",
            "↑/↓ move · Enter select · Esc cancel",
        ] {
            out.extend(Text::new(t.fg(ThemeColor::Muted, line), 1, 0, None).render(width));
        }
        out.extend(Spacer::new(1).render(width));
        out.extend(DynamicBorder::new(None).render(width));
        out.extend(Spacer::new(1).render(width));
        out
    }

    fn footer(width: usize) -> Vec<String> {
        let mut out = Spacer::new(1).render(width);
        out.extend(DynamicBorder::new(None).render(width));
        out
    }

    fn list_lines(&self, width: usize, available_rows: usize) -> Vec<String> {
        let t = theme();
        let n = self.messages.len();
        if n == 0 {
            return vec![t.fg(ThemeColor::Muted, "  No user messages found")];
        }
        let available = available_rows.max(3);
        let needs_indicator = n * 3 > available;
        let max_visible = ((available - usize::from(needs_indicator)) / 3).max(1);
        let start = (self.selected as i64 - (max_visible / 2) as i64).min(n as i64 - max_visible as i64).max(0) as usize;
        let end = (start + max_visible).min(n);
        let mut lines = Vec::new();
        for i in start..end {
            let selected = i == self.selected;
            let normalized = self.messages[i].text.replace('\n', " ");
            let normalized = normalized.trim();
            let cursor = if selected { t.fg(ThemeColor::Accent, "› ") } else { "  ".to_string() };
            let truncated = truncate_to_width(normalized, width.saturating_sub(2), Ellipsis::Unicode, false);
            lines.push(format!("{cursor}{}", if selected { t.bold(&truncated) } else { truncated }));
            lines.push(t.fg(ThemeColor::Muted, &format!("  Message {} of {n}", i + 1)));
            lines.push(String::new());
        }
        if start > 0 || end < n {
            lines.push(t.fg(ThemeColor::Muted, &format!("  ({}/{n})", self.selected + 1)));
        }
        lines
    }
}

impl Component for UserMessageSelector {
    fn render(&mut self, width: usize) -> Vec<String> {
        let width = width.max(1);
        let (header, footer) = (Self::header(width), Self::footer(width));
        // 합쳐진 화면 아래에 고정된 상태줄·입력창 줄을 비워 둔다.
        let available = (self.viewport_rows)().saturating_sub(header.len() + footer.len() + 2);
        let mut out = header;
        out.extend(self.list_lines(width, available));
        out.extend(footer);
        out
    }

    fn handle_input(&mut self, data: &str) -> bool {
        if self.selection_in_flight {
            return true;
        }
        let n = self.messages.len();
        if matches_key(data, "up") {
            self.selected = if self.selected == 0 { n.saturating_sub(1) } else { self.selected - 1 };
        } else if matches_key(data, "down") {
            self.selected = if self.selected + 1 >= n { 0 } else { self.selected + 1 };
        } else if matches_key(data, "enter") || matches_key(data, "return") || data == "\n" {
            if let Some(id) = self.messages.get(self.selected).map(|m| m.id.clone()) {
                self.selection_in_flight = true;
                (self.on_select)(&id);
            }
        } else if matches_select_cancel(data) {
            (self.on_cancel)();
        }
        true
    }

    fn invalidate(&mut self) {}

    fn name(&self) -> &'static str {
        "UserMessageSelectorComponent"
    }
}

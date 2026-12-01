//! 좌우 두 칸 본문(원본 `components/two-column-body.ts`).

use gjc_tui::component::{Component, ComponentRef};
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{padding, truncate_to_width, visible_width};

use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;

pub struct TwoColumnBody {
    left: ComponentRef,
    right: ComponentRef,
    max_height: usize,
}

impl TwoColumnBody {
    pub fn new(left: ComponentRef, right: ComponentRef, max_height: usize) -> Self {
        Self { left, right, max_height }
    }
}

impl Component for TwoColumnBody {
    fn render(&mut self, width: usize) -> Vec<String> {
        let left_width = width / 2;
        let t = theme();
        let separator_text = t.fg(ThemeColor::Dim, &format!(" {} ", t.box_sharp().vertical));
        let separator_width = if width - left_width > 3 { visible_width(&separator_text) } else { 0 };
        let separator = if separator_width > 0 { separator_text } else { String::new() };
        let right_width = width.saturating_sub(left_width + separator_width);
        let left_lines = self.left.borrow_mut().render(left_width);
        let right_lines = self.right.borrow_mut().render(right_width);
        let line_count = self.max_height.min(left_lines.len().max(right_lines.len()));
        let mut out = Vec::with_capacity(line_count);
        for i in 0..line_count {
            let left = truncate_to_width(left_lines.get(i).map(String::as_str).unwrap_or(""), left_width, Ellipsis::Unicode, false);
            let left_padded = format!("{left}{}", padding(left_width.saturating_sub(visible_width(&left))));
            let right = truncate_to_width(right_lines.get(i).map(String::as_str).unwrap_or(""), right_width, Ellipsis::Unicode, false);
            out.push(format!("{left_padded}{separator}{right}"));
        }
        out
    }
    fn invalidate(&mut self) {
        self.left.borrow_mut().invalidate();
        self.right.borrow_mut().invalidate();
    }
    fn name(&self) -> &'static str {
        "TwoColumnBody"
    }
}

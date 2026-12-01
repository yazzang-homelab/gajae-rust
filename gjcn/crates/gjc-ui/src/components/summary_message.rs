//! 압축·분기 요약 메시지(원본 `components/compaction-summary-message.ts`·`branch-summary-message.ts`).
//! 둘 다 훅 메시지와 같은 `customMessageBg` 상자를 쓰고, 접힘/펼침에 따라 내용이 바뀐다.

use std::rc::Rc;

use gjc_tui::component::{Component, component_ref};
use gjc_tui::components::{Box as TuiBox, DefaultTextStyle, Markdown, Spacer, Text};

use crate::theme_keys::{ThemeBg, ThemeColor};
use crate::theme_state::theme;
use crate::theme_tui::get_markdown_theme;

/// JS `Number.prototype.toLocaleString()`(en-US): 세 자리마다 쉼표.
pub fn to_locale_string(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn custom_bg() -> gjc_tui::components::StyleFn {
    Rc::new(|t| theme().bg(ThemeBg::CustomMessageBg, t))
}

fn body_markdown(text: &str) -> Markdown {
    let style = DefaultTextStyle { color: Some(Rc::new(|v| theme().fg(ThemeColor::CustomMessageText, v))), ..Default::default() };
    Markdown::new(text, 0, 0, get_markdown_theme(), Some(style), 2)
}

#[derive(Clone, Debug)]
pub struct CompactionSummaryMessage {
    pub summary: String,
    pub short_summary: Option<String>,
    pub tokens_before: u64,
}

/// 원본 `CompactionSummaryMessageComponent`(Box 상속).
pub struct CompactionSummaryMessageComponent {
    bx: TuiBox,
    message: CompactionSummaryMessage,
    expanded: bool,
}

impl CompactionSummaryMessageComponent {
    pub fn new(message: CompactionSummaryMessage) -> Self {
        let mut c = Self { bx: TuiBox::new(1, 1, Some(custom_bg())), message, expanded: false };
        c.update_display();
        c
    }

    pub fn set_expanded(&mut self, expanded: bool) {
        self.expanded = expanded;
        self.update_display();
    }

    fn update_display(&mut self) {
        self.bx.clear();
        let token_str = to_locale_string(self.message.tokens_before);
        let t = theme();
        let label = t.fg(ThemeColor::CustomMessageLabel, &t.bold("[compaction]"));
        self.bx.add_child(component_ref(Text::new(label, 0, 0, None)));
        self.bx.add_child(component_ref(Spacer::new(1)));
        if self.expanded {
            let header = format!("**Compacted from {token_str} tokens**\n\n");
            self.bx.add_child(component_ref(body_markdown(&format!("{header}{}", self.message.summary))));
        } else {
            self.bx.add_child(component_ref(Text::new(t.fg(ThemeColor::CustomMessageText, &format!("Compacted from {token_str} tokens (ctrl+o to expand)")), 0, 0, None)));
            // 원본은 `if (this.message.shortSummary)`라 빈 문자열도 거짓이다.
            if let Some(s) = self.message.short_summary.as_deref().filter(|s| !s.is_empty()) {
                self.bx.add_child(component_ref(Text::new(t.fg(ThemeColor::CustomMessageText, s), 0, 1, None)));
            }
        }
    }
}

impl Component for CompactionSummaryMessageComponent {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.bx.render(width)
    }
    fn invalidate(&mut self) {
        self.bx.invalidate();
        self.update_display();
    }
    fn dispose(&mut self) {
        self.bx.dispose();
    }
    fn name(&self) -> &'static str {
        "CompactionSummaryMessageComponent"
    }
}

#[derive(Clone, Debug)]
pub struct BranchSummaryMessage {
    pub summary: String,
}

/// 원본 `BranchSummaryMessageComponent`(Box 상속).
pub struct BranchSummaryMessageComponent {
    bx: TuiBox,
    message: BranchSummaryMessage,
    expanded: bool,
}

impl BranchSummaryMessageComponent {
    pub fn new(message: BranchSummaryMessage) -> Self {
        let mut c = Self { bx: TuiBox::new(1, 1, Some(custom_bg())), message, expanded: false };
        c.update_display();
        c
    }

    pub fn set_expanded(&mut self, expanded: bool) {
        self.expanded = expanded;
        self.update_display();
    }

    fn update_display(&mut self) {
        self.bx.clear();
        let t = theme();
        let label = t.fg(ThemeColor::CustomMessageLabel, &t.bold("[branch]"));
        self.bx.add_child(component_ref(Text::new(label, 0, 0, None)));
        self.bx.add_child(component_ref(Spacer::new(1)));
        if self.expanded {
            self.bx.add_child(component_ref(body_markdown(&format!("**Branch Summary**\n\n{}", self.message.summary))));
        } else {
            self.bx.add_child(component_ref(Text::new(t.fg(ThemeColor::CustomMessageText, "Branch summary (ctrl+o to expand)"), 0, 0, None)));
        }
    }
}

impl Component for BranchSummaryMessageComponent {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.bx.render(width)
    }
    fn invalidate(&mut self) {
        self.bx.invalidate();
        self.update_display();
    }
    fn dispose(&mut self) {
        self.bx.dispose();
    }
    fn name(&self) -> &'static str {
        "BranchSummaryMessageComponent"
    }
}

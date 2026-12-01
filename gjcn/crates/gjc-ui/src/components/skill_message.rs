//! `/skill:<이름>` 호출 메시지(원본 `components/skill-message.ts` `SkillMessageComponent`).
//! 접으면 `[skill] 이름`과 인자 미리보기(최대 6줄)만, 펴면 경로·줄 수·인자·프롬프트 본문까지 보인다.

use std::rc::Rc;

use gjc_tui::component::{Component, Container, component_ref};
use gjc_tui::components::{Box as TuiBox, DefaultTextStyle, Markdown, Spacer, Text};
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{replace_tabs, truncate_to_width, wrap_text_with_ansi};

use crate::theme_keys::{ThemeBg, ThemeColor};
use crate::theme_state::theme;
use crate::theme_tui::get_markdown_theme;

const DEFAULT_COLLAPSED_ARGS_PREVIEW_WIDTH: usize = 96;
const COLLAPSED_ARGS_PREVIEW_LINES: usize = 6;
const SKILL_BOX_HORIZONTAL_PADDING: usize = 1;

/// 원본 `SkillPromptDetails` 중 화면에 쓰는 것.
#[derive(Clone, Debug, Default)]
pub struct SkillPromptView {
    pub name: Option<String>,
    pub args: Option<String>,
    pub path: Option<String>,
    pub line_count: Option<f64>,
    /// 메시지 본문(글 블록을 `\n`으로 이은 것).
    pub text: String,
}

pub struct SkillMessageComponent {
    container: Container,
    view: SkillPromptView,
    expanded: bool,
    args_preview_width: usize,
}

fn text_style() -> DefaultTextStyle {
    DefaultTextStyle { color: Some(Rc::new(|v| theme().fg(ThemeColor::CustomMessageText, v))), ..Default::default() }
}

impl SkillMessageComponent {
    pub fn new(view: SkillPromptView) -> Self {
        let mut s = Self { container: Container::new(), view, expanded: false, args_preview_width: DEFAULT_COLLAPSED_ARGS_PREVIEW_WIDTH };
        s.rebuild();
        s
    }

    pub fn set_expanded(&mut self, expanded: bool) {
        if self.expanded != expanded {
            self.expanded = expanded;
            self.rebuild();
        }
    }

    fn rebuild(&mut self) {
        self.container.clear();
        self.container.add_child(component_ref(Spacer::new(1)));
        let t = theme();
        let mut bx = TuiBox::new(SKILL_BOX_HORIZONTAL_PADDING, 1, Some(Rc::new(|s| theme().bg(ThemeBg::CustomMessageBg, s))));
        let name = self.view.name.as_deref().unwrap_or("unknown");
        let args = self.view.args.as_deref().map(str::trim).filter(|a| !a.is_empty());
        let preview = args.map(|a| format_args_preview(a, self.args_preview_width)).unwrap_or_default();
        let header = format!("{} {}", t.fg(ThemeColor::CustomMessageLabel, &t.bold("[skill]")), t.fg(ThemeColor::CustomMessageText, name));
        bx.add_child(component_ref(Text::new(header, 0, 0, None)));
        if !preview.is_empty() {
            bx.add_child(component_ref(Spacer::new(1)));
            let body = preview.iter().map(|l| t.fg(ThemeColor::CustomMessageText, l)).collect::<Vec<_>>().join("\n");
            bx.add_child(component_ref(Text::new(body, 0, 0, None)));
        }
        if self.expanded {
            let mut detail = Vec::new();
            if let Some(p) = self.view.path.as_deref().filter(|p| !p.is_empty()) {
                detail.push(format!("Path: {p}"));
            }
            if let Some(n) = self.view.line_count {
                detail.push(format!("Prompt: {} lines", crate::js::js_num_to_string(n)));
            }
            if !detail.is_empty() {
                bx.add_child(component_ref(Spacer::new(1)));
                bx.add_child(component_ref(Markdown::new(&detail.join("\n"), 0, 0, get_markdown_theme(), Some(text_style()), 2)));
            }
            if let Some(a) = args {
                bx.add_child(component_ref(Spacer::new(1)));
                bx.add_child(component_ref(Text::new(t.fg(ThemeColor::CustomMessageLabel, &t.bold("Arguments")), 0, 0, None)));
                bx.add_child(component_ref(Spacer::new(1)));
                bx.add_child(component_ref(Markdown::new(&replace_tabs(a), 0, 0, get_markdown_theme(), Some(text_style()), 2)));
            }
            if !self.view.text.is_empty() {
                bx.add_child(component_ref(Spacer::new(1)));
                bx.add_child(component_ref(Text::new(t.fg(ThemeColor::CustomMessageLabel, &t.bold("Prompt")), 0, 0, None)));
                bx.add_child(component_ref(Spacer::new(1)));
                bx.add_child(component_ref(Markdown::new(&self.view.text, 0, 0, get_markdown_theme(), Some(text_style()), 2)));
            }
        }
        self.container.add_child(component_ref(bx));
    }
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// 원본 `#formatArgsPreview`: 줄마다 폭에 맞춰 감싸고 최대 6줄, 넘치면 마지막 줄 끝에 ` …`.
fn format_args_preview(args: &str, width: usize) -> Vec<String> {
    let mut preview: Vec<String> = Vec::new();
    let mut omitted = false;
    let replaced = replace_tabs(args);
    let source: Vec<&str> = replaced.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    'outer: for src in &source {
        let line = src.trim_end();
        let wrapped = wrap_text_with_ansi(if line.is_empty() { " " } else { line }, width);
        let wrapped = if wrapped.is_empty() { vec![String::new()] } else { wrapped };
        for l in wrapped {
            if preview.len() >= COLLAPSED_ARGS_PREVIEW_LINES {
                omitted = true;
                break 'outer;
            }
            preview.push(truncate_to_width(&l, width, Ellipsis::Unicode, false));
        }
    }
    if !source.is_empty() && preview.len() == COLLAPSED_ARGS_PREVIEW_LINES {
        let visible = preview.join("\n");
        omitted |= utf16_len(replaced.trim_end()) > utf16_len(visible.trim_end());
    }
    if omitted && let Some(last) = preview.last_mut() {
        *last = truncate_to_width(&format!("{last} …"), width, Ellipsis::Unicode, false);
    }
    preview
}

impl Component for SkillMessageComponent {
    fn render(&mut self, width: usize) -> Vec<String> {
        let content_width = width.saturating_sub(SKILL_BOX_HORIZONTAL_PADDING * 2).max(1);
        if self.args_preview_width != content_width {
            self.args_preview_width = content_width;
            self.rebuild();
        }
        self.container.render(width)
    }
    fn invalidate(&mut self) {
        self.container.invalidate_all();
        self.rebuild();
    }
    fn dispose(&mut self) {
        self.container.dispose_all();
    }
    fn name(&self) -> &'static str {
        "SkillMessageComponent"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_caps_six_lines_with_ellipsis() {
        let args = (1..=8).map(|i| format!("l{i}")).collect::<Vec<_>>().join("\n");
        let p = format_args_preview(&args, 20);
        assert_eq!(p.len(), 6);
        assert_eq!(p[5], "l6 …");
        assert_eq!(format_args_preview("a\n\nb", 20), vec!["a", " ", "b"]);
    }
}

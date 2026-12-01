//! 사용자 메시지 한 건(원본 `components/user-message.ts`). 프롬프트 구역은 OSC 133 표지로 감싼다.
//! `viewport_anchor_id`가 있으면 마크다운 줄에 뷰포트 앵커를 단다(원본 `setViewportAnchorSource(prompt, …)`):
//! 원본은 마크다운이 원문 그래핌 구간을 추적하지만, 여기서는 줄마다 떨어진 구간(줄 i → 그래핌·셀 [i, i+1))을 단다.
//! 같은 폭에서는 줄 단위로 정확하고, 다시 감기면 첫 줄(턴의 머리)로 풀린다.

use std::rc::Rc;

use gjc_tui::component::{Component, Container, component_ref};
use gjc_tui::components::{DefaultTextStyle, Markdown, Spacer, StyleFn, Text};
use gjc_tui::viewport_anchor::{ViewportAnchorRender, ViewportAnchorRow};

use crate::theme_keys::{ThemeBg, ThemeColor};
use crate::theme_state::theme;
use crate::theme_tui::get_markdown_theme;

const OSC133_ZONE_START: &str = "\x1b]133;A\x07";
const OSC133_ZONE_END: &str = "\x1b]133;B\x07";
const OSC133_ZONE_FINAL: &str = "\x1b]133;C\x07";

pub struct PromptZoneMarkdown {
    markdown: Markdown,
    /// 뷰포트 앵커 id(원본 `ViewportAnchorSource`). 있으면 렌더 줄마다 앵커를 단다.
    anchor_id: Option<String>,
}

impl PromptZoneMarkdown {
    pub fn new(text: &str, bg_color: StyleFn, color: StyleFn, anchor_id: Option<String>) -> Self {
        let style = DefaultTextStyle { color: Some(color), bg_color: Some(bg_color), ..Default::default() };
        Self { markdown: Markdown::new(text, 1, 1, get_markdown_theme(), Some(style), 2), anchor_id }
    }
}

fn with_prompt_zone(mut lines: Vec<String>) -> Vec<String> {
    if lines.is_empty() {
        return lines;
    }
    lines[0] = format!("{OSC133_ZONE_START}{}", lines[0]);
    let last = lines.len() - 1;
    lines[last] = format!("{}{OSC133_ZONE_END}{OSC133_ZONE_FINAL}", lines[last]);
    lines
}

impl Component for PromptZoneMarkdown {
    fn render(&mut self, width: usize) -> Vec<String> {
        with_prompt_zone(self.markdown.render(width))
    }
    /// 원본 `renderWithViewportAnchorSource`: 줄마다 앵커를 단다. 줄 i는 그래핌·셀 구간 [i, i+1)를 갖는다
    /// (원본은 원문 그래핌을 추적하지만, 줄 단위 의미만 필요한 이 포팅에서는 줄 번호 구간으로 충분하다).
    fn render_with_viewport_anchors(&mut self, width: usize) -> ViewportAnchorRender {
        let lines = with_prompt_zone(self.markdown.render(width));
        let anchors = lines
            .iter()
            .enumerate()
            .map(|(i, _)| {
                self.anchor_id.as_ref().map(|id| ViewportAnchorRow { id: id.clone(), grapheme_start: i, grapheme_end: i + 1, cell_start: i, cell_end: i + 1 })
            })
            .collect();
        ViewportAnchorRender { lines, anchors }
    }
    fn invalidate(&mut self) {
        self.markdown.invalidate();
    }
    fn name(&self) -> &'static str {
        "PromptZoneMarkdown"
    }
}

/// 원본 `UserMessageComponent`(Container 상속). `synthetic`이면 라벨 `replay`와 dim 색.
pub struct UserMessageComponent {
    container: Container,
}

impl UserMessageComponent {
    pub fn new(text: &str, synthetic: bool, viewport_anchor_id: Option<String>) -> Self {
        let bg_color: StyleFn = Rc::new(|v| theme().bg(ThemeBg::UserMessageBg, v));
        let color: StyleFn = if synthetic { Rc::new(|v| theme().fg(ThemeColor::Dim, v)) } else { Rc::new(|v| theme().fg(ThemeColor::UserMessageText, v)) };
        let mut container = Container::new();
        container.add_child(component_ref(Spacer::new(1)));
        let label = if synthetic { "replay" } else { "user" };
        let t = theme();
        container.add_child(component_ref(Text::new(t.bold(&t.fg(ThemeColor::Accent, label)), 1, 0, None)));
        container.add_child(component_ref(PromptZoneMarkdown::new(text, bg_color, color, viewport_anchor_id)));
        Self { container }
    }
}

impl Component for UserMessageComponent {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.container.render(width)
    }
    /// 앵커 렌더는 안쪽 컨테이너에 넘긴다: 마크다운 자식만 앵커를 달고 라벨·빈 줄은 앵커가 없다(원본과 같다).
    fn render_with_viewport_anchors(&mut self, width: usize) -> ViewportAnchorRender {
        self.container.render_with_viewport_anchors(width)
    }
    fn invalidate(&mut self) {
        self.container.invalidate();
    }
    fn dispose(&mut self) {
        self.container.dispose();
    }
    fn name(&self) -> &'static str {
        "UserMessageComponent"
    }
}

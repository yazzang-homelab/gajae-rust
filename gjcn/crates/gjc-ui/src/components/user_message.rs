//! 사용자 메시지 한 건(원본 `components/user-message.ts`).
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

/// Markdown body with viewport anchors attached per rendered line (no OSC 133 prompt zone, `#7881`).
struct AnchoredUserMarkdown {
    markdown: Markdown,
    anchor_id: Option<String>,
}

impl AnchoredUserMarkdown {
    fn new(text: &str, bg_color: StyleFn, color: StyleFn, anchor_id: Option<String>) -> Self {
        let style = DefaultTextStyle { color: Some(color), bg_color: Some(bg_color), ..Default::default() };
        Self { markdown: Markdown::new(text, 1, 1, get_markdown_theme(), Some(style), 2), anchor_id }
    }
}

impl Component for AnchoredUserMarkdown {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.markdown.render(width)
    }
    fn render_with_viewport_anchors(&mut self, width: usize) -> ViewportAnchorRender {
        let lines = self.markdown.render(width);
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
        "Markdown"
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
        container.add_child(component_ref(AnchoredUserMarkdown::new(text, bg_color, color, viewport_anchor_id)));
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

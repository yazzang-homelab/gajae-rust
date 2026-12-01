//! 확장·훅이 만든 커스텀 메시지 항목(원본 `components/custom-message.ts`·`hook-message.ts`).
//! 사용자 렌더러가 컴포넌트를 주면 그것을, 아니면 `customMessageBg` 상자 기본 틀을 쓴다. 훅은 접으면 본문 5줄까지만 보인다.

use std::rc::Rc;

use gjc_tui::component::{Component, ComponentRef, Container, component_ref};
use gjc_tui::components::{Box as TuiBox, Spacer};

use super::message_frame::{FramedMessage, FramedRenderer, RebuildFrameOptions, render_framed_message};
use crate::theme_keys::ThemeBg;
use crate::theme_state::theme;

/// 원본 `HOOK_COLLAPSED_LINES`: 접었을 때 기본 마크다운 본문을 "…" 앞까지 보여 줄 줄 수.
pub const HOOK_COLLAPSED_LINES: usize = 5;

/// 두 컴포넌트의 공통 본체. 원본 둘은 `collapseAfterLines`만 다르다.
struct FramedMessageContainer {
    container: Container,
    bx: ComponentRef,
    custom_component: Option<ComponentRef>,
    expanded: bool,
    message: FramedMessage,
    renderer: Option<FramedRenderer>,
    collapse_after_lines: Option<usize>,
}

impl FramedMessageContainer {
    fn new(message: FramedMessage, renderer: Option<FramedRenderer>, collapse_after_lines: Option<usize>) -> Self {
        let mut container = Container::new();
        container.add_child(component_ref(Spacer::new(1)));
        let bx = component_ref(TuiBox::new(1, 1, Some(Rc::new(|t| theme().bg(ThemeBg::CustomMessageBg, t)))));
        let mut s = Self { container, bx, custom_component: None, expanded: false, message, renderer, collapse_after_lines };
        s.rebuild();
        s
    }

    fn set_expanded(&mut self, expanded: bool) {
        if self.expanded != expanded {
            self.expanded = expanded;
            self.rebuild();
        }
    }

    fn rebuild(&mut self) {
        if let Some(c) = self.custom_component.take() {
            self.container.remove_child(&c);
        }
        self.container.remove_child(&self.bx);
        // 상자는 TuiBox 자체라 trait 객체로 꺼내 쓸 수 없어, 틀 채우기용 임시 상자를 만들어 내용을 넘긴다.
        let mut tmp = TuiBox::new(1, 1, Some(Rc::new(|t| theme().bg(ThemeBg::CustomMessageBg, t))));
        let custom = render_framed_message(RebuildFrameOptions { message: &self.message, r#box: &mut tmp, expanded: self.expanded, collapse_after_lines: self.collapse_after_lines, custom_renderer: self.renderer.as_ref() });
        match custom {
            Some(c) => {
                self.custom_component = Some(c.clone());
                self.container.add_child(c);
            }
            None => {
                self.bx = component_ref(tmp);
                self.container.add_child(self.bx.clone());
            }
        }
    }
}

macro_rules! framed_component {
    ($name:ident, $label:literal, $collapse:expr) => {
        pub struct $name(FramedMessageContainer);

        impl $name {
            pub fn new(message: FramedMessage, renderer: Option<FramedRenderer>) -> Self {
                Self(FramedMessageContainer::new(message, renderer, $collapse))
            }
            pub fn set_expanded(&mut self, expanded: bool) {
                self.0.set_expanded(expanded);
            }
        }

        impl Component for $name {
            fn render(&mut self, width: usize) -> Vec<String> {
                self.0.container.render(width)
            }
            fn invalidate(&mut self) {
                self.0.container.invalidate_all();
                self.0.rebuild();
            }
            fn dispose(&mut self) {
                self.0.container.dispose_all();
            }
            fn name(&self) -> &'static str {
                $label
            }
        }
    };
}

framed_component!(CustomMessageComponent, "CustomMessageComponent", None);
framed_component!(HookMessageComponent, "HookMessageComponent", Some(HOOK_COLLAPSED_LINES));

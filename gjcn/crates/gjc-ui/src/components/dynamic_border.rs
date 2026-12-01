//! 폭에 맞춰 늘어나는 가로선(원본 `components/dynamic-border.ts`).

use gjc_tui::component::Component;
use gjc_tui::components::StyleFn;
use std::rc::Rc;

use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;

pub struct DynamicBorder {
    color: StyleFn,
}

impl DynamicBorder {
    /// 색 함수를 주지 않으면 전역 테마의 `border` 색(원본 기본값).
    pub fn new(color: Option<StyleFn>) -> Self {
        Self { color: color.unwrap_or_else(|| Rc::new(|s| theme().fg(ThemeColor::Border, s))) }
    }
}

impl Component for DynamicBorder {
    fn render(&mut self, width: usize) -> Vec<String> {
        let t = theme();
        vec![(self.color)(&t.box_sharp().horizontal.repeat(width.max(1)))]
    }
    fn name(&self) -> &'static str {
        "DynamicBorder"
    }
}

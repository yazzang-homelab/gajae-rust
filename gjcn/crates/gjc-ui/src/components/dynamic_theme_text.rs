//! 렌더 때마다 글을 다시 구하는 텍스트(원본 `components/dynamic-theme-text.ts`). 테마 미리보기가 열린 오버레이를 다시 칠하게 한다.

use gjc_tui::component::Component;
use gjc_tui::components::Text;

pub struct DynamicThemeText {
    text: Text,
    rendered: String,
    get_text: Box<dyn Fn() -> String>,
}

impl DynamicThemeText {
    pub fn new(get_text: impl Fn() -> String + 'static) -> Self {
        Self { text: Text::new("", 0, 0, None), rendered: String::new(), get_text: Box::new(get_text) }
    }
}

impl Component for DynamicThemeText {
    fn render(&mut self, width: usize) -> Vec<String> {
        let rendered = (self.get_text)();
        if rendered != self.rendered {
            self.rendered = rendered.clone();
            self.text.set_text(rendered);
        }
        self.text.render(width)
    }
    fn invalidate(&mut self) {
        self.text.invalidate();
    }
    fn name(&self) -> &'static str {
        "DynamicThemeText"
    }
}

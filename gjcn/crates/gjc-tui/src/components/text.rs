//! 줄바꿈하는 여러 줄 텍스트(원본 `components/text.ts`). 뷰포트 앵커 메타데이터는 이식하지 않았다.

use super::StyleFn;
use crate::component::Component;
use crate::utils::{apply_background_to_line, padding, replace_tabs, slice_by_column, visible_width, wrap_text_with_ansi};

pub struct Text {
    text: String,
    padding_x: usize,
    padding_y: usize,
    custom_bg_fn: Option<StyleFn>,
    cached: Option<(String, usize, Vec<String>)>,
}

impl Text {
    pub fn new(text: impl Into<String>, padding_x: usize, padding_y: usize, custom_bg_fn: Option<StyleFn>) -> Self {
        Self { text: text.into(), padding_x, padding_y, custom_bg_fn, cached: None }
    }
    /// 원본 기본 인자(`paddingX=1, paddingY=1`).
    pub fn with_defaults(text: impl Into<String>) -> Self {
        Self::new(text, 1, 1, None)
    }
    pub fn text(&self) -> &str {
        &self.text
    }
    pub fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.cached = None;
    }
    pub fn set_custom_bg_fn(&mut self, f: Option<StyleFn>) {
        self.custom_bg_fn = f;
        self.cached = None;
    }
}

impl Component for Text {
    fn render(&mut self, width: usize) -> Vec<String> {
        if let Some((t, w, lines)) = &self.cached
            && *t == self.text
            && *w == width
        {
            return lines.clone();
        }
        if self.text.trim().is_empty() {
            self.cached = Some((self.text.clone(), width, Vec::new()));
            return Vec::new();
        }
        let normalized = replace_tabs(&self.text);
        let content_width = width.saturating_sub(self.padding_x * 2).max(1);
        let wrapped = wrap_text_with_ansi(&normalized, content_width);
        let (left, right) = (padding(self.padding_x), padding(self.padding_x));
        let mut content: Vec<String> = Vec::new();
        for line in &wrapped {
            let with_margins = format!("{left}{line}{right}");
            // 한 글자가 뷰포트보다 넓을 수도 있다: 한 번 재고 채우지 않고 자른다.
            let measured = visible_width(&with_margins);
            let fitted = if measured > width { slice_by_column(&with_margins, 0, width, true) } else { format!("{with_margins}{}", padding(width - measured)) };
            content.push(match &self.custom_bg_fn {
                Some(f) => f(&fitted),
                None => fitted,
            });
        }
        let empty_line = padding(width);
        let empty: Vec<String> = (0..self.padding_y)
            .map(|_| match &self.custom_bg_fn {
                Some(f) => apply_background_to_line(&empty_line, width, |s| f(s)),
                None => empty_line.clone(),
            })
            .collect();
        let mut result = empty.clone();
        result.extend(content);
        result.extend(empty);
        self.cached = Some((self.text.clone(), width, result.clone()));
        if result.is_empty() { vec![String::new()] } else { result }
    }
    fn invalidate(&mut self) {
        self.cached = None;
    }
    fn name(&self) -> &'static str {
        "Text"
    }
}

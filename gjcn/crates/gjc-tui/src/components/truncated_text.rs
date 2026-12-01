//! 폭에 맞춰 첫 줄만 자르는 텍스트(원본 `components/truncated-text.ts`).

use crate::component::Component;
use crate::text::Ellipsis;
use crate::utils::{padding, truncate_to_width};

pub struct TruncatedText {
    text: String,
    padding_x: i64,
    padding_y: usize,
}

impl TruncatedText {
    pub fn new(text: impl Into<String>, padding_x: i64, padding_y: usize) -> Self {
        Self { text: text.into(), padding_x, padding_y }
    }
}

impl Component for TruncatedText {
    fn render(&mut self, width: usize) -> Vec<String> {
        let safe_width = width;
        let empty_line = padding(safe_width);
        let mut result = vec![empty_line.clone(); self.padding_y];
        let horizontal = self.padding_x.min((safe_width.saturating_sub(1) / 2) as i64).max(0) as usize;
        let available = safe_width - horizontal * 2;
        // 첫 줄만(개행에서 멈춘다)
        let single = self.text.split('\n').next().unwrap_or("");
        // 줄임표는 원본 기본값(유니코드 "…")
        let display = truncate_to_width(single, available, Ellipsis::Unicode, false);
        // 복사할 때 끝 공백이 붙지 않도록 전체 폭까지 채우지 않는다.
        result.push(format!("{}{display}{}", padding(horizontal), padding(horizontal)));
        result.extend(std::iter::repeat_n(empty_line, self.padding_y));
        result
    }
    fn name(&self) -> &'static str {
        "TruncatedText"
    }
}

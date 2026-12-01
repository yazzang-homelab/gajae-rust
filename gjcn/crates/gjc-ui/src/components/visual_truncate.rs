//! 글을 시각 줄 기준으로 끝에서 자른다(원본 `components/visual-truncate.ts`).

use gjc_tui::component::Component;
use gjc_tui::components::Text;

#[derive(Debug, PartialEq, Eq)]
pub struct VisualTruncateResult {
    /// 보여 줄 시각 줄.
    pub visual_lines: Vec<String>,
    /// 가려진 시각 줄 수.
    pub skipped_count: usize,
}

/// 원본 `truncateToVisualLines`. 줄바꿈 폭을 `width`로 보고 마지막 `max_visual_lines`줄만 남긴다.
pub fn truncate_to_visual_lines(text: &str, max_visual_lines: usize, width: usize, padding_x: usize) -> VisualTruncateResult {
    if text.is_empty() {
        return VisualTruncateResult { visual_lines: Vec::new(), skipped_count: 0 };
    }
    let mut temp = Text::new(text, padding_x, 0, None);
    let all = temp.render(width);
    if all.len() <= max_visual_lines {
        return VisualTruncateResult { visual_lines: all, skipped_count: 0 };
    }
    let skipped = all.len() - max_visual_lines;
    // 원본 `slice(-max)`는 max가 0이면 `slice(0)`이라 전체를 돌려준다(건너뜀 수는 그대로 전체 줄 수).
    let visual_lines = if max_visual_lines == 0 { all } else { all[skipped..].to_vec() };
    VisualTruncateResult { visual_lines, skipped_count: skipped }
}

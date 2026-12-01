//! 그룹 파일 출력 트리(원본 `tools/grouped-file-tree.ts`). 하이퍼링크가 꺼진 상태만 다루므로 파일 경로 해석(`searchPath`)은 필요 없다.
//! 옵션 `diff`·`dimMeta`는 ast 도구용이라 이식하지 않았다.

use gjc_core::sanitize::sanitize_text;

use super::tui_blocks::{TreeListOptions, render_tree_list};
use crate::theme::Theme;
use crate::theme_keys::ThemeColor;

/// 원본 `renderGroupedFileTree`. `groups`는 호출자가 `sanitize_text`를 건 뒤 넘기지 않아도 된다(여기서 `sanitizeTreeItem`을 적용).
pub fn render_grouped_file_tree(groups: &[Vec<String>], expanded: bool, max_collapsed_lines: usize, item_type: &str, theme: &Theme) -> Vec<String> {
    let clean: Vec<Vec<String>> = groups.iter().map(|g| g.iter().map(|l| sanitize_text(l)).collect()).collect();
    render_tree_list(
        &TreeListOptions {
            items: &clean,
            expanded,
            max_collapsed: clean.len(),
            max_collapsed_lines: Some(max_collapsed_lines),
            item_type,
            render_item: &|group, _| {
                group
                    .iter()
                    .map(|line| {
                        if line.starts_with("## ") {
                            theme.fg(ThemeColor::Dim, line)
                        } else if line.starts_with("# ") {
                            theme.fg(ThemeColor::Accent, line)
                        } else {
                            theme.fg(ThemeColor::ToolOutput, line)
                        }
                    })
                    .collect()
            },
        },
        theme,
    )
}

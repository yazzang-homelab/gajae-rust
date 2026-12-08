//! 마우스 SGR 보고 해석과 선택 글자 계산(원본 `packages/tui/src/tui.ts`의 `parseSgrMouseEvent`·
//! `stripTerminalControls`·`#wordColumnRange`·`#mouseSelectionColumns`).
//!
//! 선택 상태와 화면 줄 대응은 [`crate::tui::Tui`]가 갖는다. 여기 있는 것은 상태가 없는 순수 함수다.

use crate::utils::{slice_by_column, visible_width};

/// 마우스 보고 종류(원본 `MouseEvent.kind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseKind {
    Wheel,
    Click,
    Drag,
    Release,
}

/// 터미널 마우스 사건(원본 `MouseEvent`). 좌표는 1부터 센다.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MouseEvent {
    pub kind: MouseKind,
    /// 휠 방향: 위 `-1`, 아래 `1`. 휠이 아니면 `0`.
    pub direction: i8,
    pub x: usize,
    pub y: usize,
    /// 포커스 오버레이 안의 칸 좌표(1부터). 오버레이로 보낼 때만 채운다.
    pub local_x: Option<usize>,
    pub local_y: Option<usize>,
}

/// 선택 끝점(원본 `MouseSelectionPoint`): 논리 프레임 줄 번호와 열(0부터, 끝 열 포함).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SelectionPoint {
    pub line: usize,
    pub column: usize,
}

/// 선택 단위(원본 `MouseSelectionMode`): 한 번·두 번·세 번 누름.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SelectionMode {
    #[default]
    Char,
    Word,
    Line,
}

/// 원본 `parseSgrMouseEvent`: xterm SGR 보고(`ESC [ < b ; x ; y M|m`)에서 휠·왼쪽 누름·끌기·놓기만 받는다.
pub fn parse_sgr_mouse_event(data: &str) -> Option<MouseEvent> {
    let bytes = data.as_bytes();
    if bytes.len() < 9 || bytes[0] != 0x1b || bytes[1] != b'[' || bytes[2] != b'<' {
        return None;
    }
    let body = &data[3..];
    let terminator = body.chars().last()?;
    if terminator != 'M' && terminator != 'm' {
        return None;
    }
    let mut parts = body[..body.len() - 1].split(';');
    let mut field = || -> Option<u64> {
        let s = parts.next()?;
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        // 원본 `Number.isSafeInteger` 경계.
        s.parse::<u64>().ok().filter(|v| *v <= (1u64 << 53) - 1)
    };
    let (button, x, y) = (field()?, field()?, field()?);
    if parts.next().is_some() || x < 1 || y < 1 {
        return None;
    }
    let (x, y) = (x as usize, y as usize);
    let base = button & 3;
    let event = |kind, direction| Some(MouseEvent { kind, direction, x, y, local_x: None, local_y: None });
    if button & 64 != 0 {
        if terminator != 'M' {
            return None;
        }
        return match base {
            0 => event(MouseKind::Wheel, -1),
            1 => event(MouseKind::Wheel, 1),
            _ => None,
        };
    }
    if base != 0 {
        return None;
    }
    if terminator == 'm' {
        return event(MouseKind::Release, 0);
    }
    if button & 32 != 0 {
        return event(MouseKind::Drag, 0);
    }
    event(MouseKind::Click, 0)
}

/// 원본 `stripTerminalControls`: ANSI·OSC·DCS/APC 제어열과 C0 제어 문자(탭·줄바꿈 제외)를 지운다.
pub fn strip_terminal_controls(text: &str) -> String {
    gjc_core::sanitize::strip_ansi(text)
        .chars()
        .filter(|&c| !(matches!(c, '\u{0}'..='\u{8}' | '\u{b}'..='\u{1f}') || c == '\u{7f}'))
        .collect()
}

/// 원본 `WORD_SEPARATORS`(xterm.js `wordSeparator` 기본값).
fn is_word_separator(g: &str) -> bool {
    matches!(g, " " | "\t" | "(" | ")" | "[" | "]" | "{" | "}" | "'" | "\"" | "`" | ",")
}

/// 글자 묶음별 (구분자인가, 시작 열, 끝 열). 폭 0 묶음도 한 칸을 차지한다(원본 `Math.max(1, visibleWidth)`).
fn grapheme_cells(text: &str) -> Vec<(bool, usize, usize)> {
    let mut cells = Vec::new();
    let mut cursor = 0;
    for g in gjc_unicode::graphemes_str(text) {
        let next = cursor + visible_width(g).max(1);
        cells.push((is_word_separator(g), cursor, next));
        cursor = next;
    }
    cells
}

/// 원본 `#wordColumnRange`: `column`을 덮는 낱말의 반열린 열 범위 `[start, end)`.
/// 구분자를 누르면 이웃한 구분자 묶음을 고른다.
pub fn word_column_range(text: &str, column: usize) -> Option<(usize, usize)> {
    let cells = grapheme_cells(text);
    let index = cells.iter().position(|&(_, start, end)| column >= start && column < end)?;
    let separator = cells[index].0;
    let mut first = index;
    let mut last = index;
    while first > 0 && cells[first - 1].0 == separator {
        first -= 1;
    }
    while last + 1 < cells.len() && cells[last + 1].0 == separator {
        last += 1;
    }
    Some((cells[first].1, cells[last].2))
}

/// 원본 `#mouseSelectionColumns`: 정렬된 선택에서 `line` 줄이 차지하는 반열린 열 범위.
/// 넓은 글자 묶음은 쪼개지 않고 통째로 넣는다.
pub fn selection_columns(start: SelectionPoint, end: SelectionPoint, line: usize, text: &str) -> Option<(usize, usize)> {
    if line < start.line || line > end.line {
        return None;
    }
    let width = visible_width(text);
    let mut s = if line == start.line { start.column } else { 0 };
    let mut e = if line == end.line { end.column + 1 } else { width };
    s = s.min(width);
    e = e.min(width);
    for (_, cs, ce) in grapheme_cells(text) {
        if cs < s && s < ce {
            s = cs;
        }
        if cs < e && e < ce {
            e = ce;
        }
    }
    Some((s, e))
}

/// 선택 줄을 반전으로 칠한다(원본 `#applyMouseSelection`의 한 줄 몫). 범위 안의 SGR 뒤마다 반전을 다시 켠다.
pub fn paint_selected_columns(rendered: &str, start: usize, end: usize) -> String {
    let width = visible_width(&strip_terminal_controls(rendered));
    let before = if start > 0 { slice_by_column(rendered, 0, start, false) } else { String::new() };
    let selected = reapply_reverse_after_sgr(&slice_by_column(rendered, start, end - start, false));
    let after = if end < width { slice_by_column(rendered, end, width - end, false) } else { String::new() };
    format!("{before}\x1b[7m{selected}\x1b[27m{after}")
}

/// `/\x1b\[[0-9;]*m/g` 뒤에 `\x1b[7m`을 붙인다(선택 안의 색 초기화가 반전을 끄지 않게).
fn reapply_reverse_after_sgr(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    let mut rest = s;
    while let Some(i) = rest.find("\x1b[") {
        out.push_str(&rest[..i]);
        let tail = &rest[i + 2..];
        let params = tail.bytes().take_while(|b| b.is_ascii_digit() || *b == b';').count();
        if tail.as_bytes().get(params) == Some(&b'm') {
            out.push_str(&rest[i..i + 2 + params + 1]);
            out.push_str("\x1b[7m");
            rest = &tail[params + 1..];
        } else {
            out.push_str("\x1b[");
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(line: usize, column: usize) -> SelectionPoint {
        SelectionPoint { line, column }
    }

    #[test]
    fn parses_sgr_reports() {
        let wheel = parse_sgr_mouse_event("\x1b[<64;10;5M").unwrap();
        assert_eq!((wheel.kind, wheel.direction, wheel.x, wheel.y), (MouseKind::Wheel, -1, 10, 5));
        assert_eq!(parse_sgr_mouse_event("\x1b[<65;1;1M").unwrap().direction, 1);
        assert_eq!(parse_sgr_mouse_event("\x1b[<64;1;1m"), None, "휠 놓기 보고는 없다");
        assert_eq!(parse_sgr_mouse_event("\x1b[<66;1;1M"), None);
        assert_eq!(parse_sgr_mouse_event("\x1b[<0;3;4M").unwrap().kind, MouseKind::Click);
        assert_eq!(parse_sgr_mouse_event("\x1b[<32;3;4M").unwrap().kind, MouseKind::Drag);
        assert_eq!(parse_sgr_mouse_event("\x1b[<0;3;4m").unwrap().kind, MouseKind::Release);
        assert_eq!(parse_sgr_mouse_event("\x1b[<2;3;4M"), None, "오른쪽 단추는 받지 않는다");
        assert_eq!(parse_sgr_mouse_event("\x1b[<0;0;4M"), None);
        assert_eq!(parse_sgr_mouse_event("\x1b[<0;3M"), None);
        assert_eq!(parse_sgr_mouse_event("\x1b[<0;3;4;5M"), None);
        assert_eq!(parse_sgr_mouse_event("\x1b[<0;-3;4M"), None);
    }

    #[test]
    fn strips_controls_but_keeps_tabs_and_newlines() {
        assert_eq!(strip_terminal_controls("\x1b[31ma\x1b[0m\tb\n\x07c\x1b]8;;u\x07d\x1b]8;;\x07"), "a\tb\ncd");
    }

    #[test]
    fn word_range_groups_separators_and_wide_graphemes() {
        assert_eq!(word_column_range("foo bar(baz)", 5), Some((4, 7)));
        assert_eq!(word_column_range("foo   bar", 4), Some((3, 6)));
        // 한글은 두 칸이다: "가나 다" → "가나"는 [0,4).
        assert_eq!(word_column_range("가나 다", 3), Some((0, 4)));
        assert_eq!(word_column_range("ab", 5), None);
    }

    #[test]
    fn selection_columns_widen_to_whole_graphemes() {
        // 둘째 칸(한글 "가"의 오른쪽 반)에서 시작해도 묶음 시작으로 넓힌다.
        assert_eq!(selection_columns(p(0, 1), p(0, 2), 0, "가나다"), Some((0, 4)));
        assert_eq!(selection_columns(p(0, 2), p(2, 1), 1, "abcdef"), Some((0, 6)));
        assert_eq!(selection_columns(p(0, 2), p(2, 1), 2, "abcdef"), Some((0, 2)));
        assert_eq!(selection_columns(p(1, 0), p(1, 3), 0, "abc"), None);
    }

    #[test]
    fn paints_reverse_and_reasserts_after_sgr() {
        // `slice_by_column`(원본 `sliceByColumn`)은 경계의 SGR을 양쪽 조각에 싣는다.
        assert_eq!(
            paint_selected_columns("ab\x1b[1mcd\x1b[0mef", 1, 5),
            "a\x1b[1m\x1b[7mb\x1b[1m\x1b[7mcd\x1b[0m\x1b[7me\x1b[27m\x1b[1m\x1b[0mf"
        );
        assert_eq!(strip_terminal_controls(&paint_selected_columns("가나다", 2, 4)), "가나다");
    }
}

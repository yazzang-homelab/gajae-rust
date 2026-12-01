//! 원본 `helpers.ts`와 JS 문자열 의미(trim·UTF-16 단위 자르기).

use super::re::Re;
use std::sync::OnceLock;

/// JS `String.prototype.trim`이 공백으로 보는 문자.
pub fn is_js_ws(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

pub fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_ws)
}

pub fn js_trim_end(s: &str) -> &str {
    s.trim_end_matches(is_js_ws)
}

/// UTF-16 단위 `n`개를 건너뛴 나머지(`s.slice(n)`). 한 글자 중간에서 끊기면 그 글자도 버린다.
pub fn slice_units(s: &str, n: usize) -> &str {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        if units >= n {
            return &s[i..];
        }
        units += c.len_utf16();
    }
    ""
}

/// 끝의 `c`를 모두 뗀다(원본 `rtrim`).
pub fn rtrim(s: &str, c: char) -> &str {
    s.trim_end_matches(c)
}

fn blank_line() -> &'static Re {
    static R: OnceLock<Re> = OnceLock::new();
    R.get_or_init(|| Re::new(r"^[ \t]*$"))
}

/// 끝의 빈 줄들을 줄인다(원본 `trimTrailingBlankLines`).
pub fn trim_trailing_blank_lines(s: &str) -> String {
    let lines: Vec<&str> = s.split('\n').collect();
    let mut end = lines.len() as isize - 1;
    while end >= 0 && blank_line().test(lines[end as usize]) {
        end -= 1;
    }
    if lines.len() as isize - end <= 2 {
        return s.to_string();
    }
    lines[..(end + 1) as usize].join("\n")
}

/// 짝이 맞는 닫는 괄호의 위치(원본 `findClosingBracket`). 없으면 -1, 열린 괄호가 더 많으면 -2.
pub fn find_closing_bracket(s: &str, open: char, close: char) -> isize {
    if !s.contains(close) {
        return -1;
    }
    let bytes: Vec<(usize, char)> = s.char_indices().collect();
    let mut level = 0i32;
    let mut i = 0;
    while i < bytes.len() {
        let (pos, c) = bytes[i];
        if c == '\\' {
            i += 1;
        } else if c == open {
            level += 1;
        } else if c == close {
            level -= 1;
            if level < 0 {
                return pos as isize;
            }
        }
        i += 1;
    }
    if level > 0 {
        return -2;
    }
    -1
}

/// 탭을 4칸 정렬로 펼친다(원본 `expandTabs`).
pub fn expand_tabs(line: &str, indent: usize) -> String {
    let mut col = indent;
    let mut out = String::new();
    for c in line.chars() {
        if c == '\t' {
            let added = 4 - (col % 4);
            out.extend(std::iter::repeat_n(' ', added));
            col += added;
        } else {
            out.push(c);
            col += 1;
        }
    }
    out
}

/// 표 행을 칸으로 나눈다(원본 `splitCells`).
pub fn split_cells(table_row: &str, count: Option<usize>) -> Vec<String> {
    // 이스케이프되지 않은 `|` 앞에 공백을 넣어 칸 구분자를 가려낸다.
    let bytes = table_row.as_bytes();
    let mut row = String::with_capacity(table_row.len() + 8);
    let mut last = 0;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'|' {
            let mut escaped = false;
            let mut cur = i;
            while cur > 0 && bytes[cur - 1] == b'\\' {
                escaped = !escaped;
                cur -= 1;
            }
            row.push_str(&table_row[last..i]);
            row.push_str(if escaped { "|" } else { " |" });
            last = i + 1;
        }
    }
    row.push_str(&table_row[last..]);
    let mut cells: Vec<String> = row.split(" |").map(str::to_string).collect();
    if js_trim(&cells[0]).is_empty() {
        cells.remove(0);
    }
    if let Some(l) = cells.last()
        && js_trim(l).is_empty()
    {
        cells.pop();
    }
    if let Some(count) = count
        && count > 0
    {
        if cells.len() > count {
            cells.truncate(count);
        } else {
            while cells.len() < count {
                cells.push(String::new());
            }
        }
    }
    for c in cells.iter_mut() {
        *c = js_trim(c).replace("\\|", "|");
    }
    cells
}

//! 원본 `packages/tui/src/utils.ts`의 JS 쪽 래퍼(NFC 정규화·기본 탭 폭·단어 이동 등).
//!
//! 본체인 폭 계산·자르기·줄바꿈은 `crate::text`(원본 pi-natives `text.rs`)에 있다.
//! 커서 위치는 JS의 UTF-16 인덱스 대신 문자열 바이트 오프셋이다.

use unicode_normalization::UnicodeNormalization;

use crate::text::{self, DEFAULT_TAB_WIDTH, Ellipsis};
use crate::unicode::{
    graphemes_str,
    ucd::{GeneralCategoryGroup, Script, general_category_group, script},
};

pub use crate::text::{ExtractSegmentsResult, SliceResult};

const TAB: u32 = DEFAULT_TAB_WIDTH as u32;

/// 모든 글자가 출력 가능한 ASCII(0x20..=0x7e)인가.
pub fn is_printable_ascii(text: &str) -> bool {
    text.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

/// `n`칸 공백.
pub fn padding(n: usize) -> String {
    " ".repeat(n)
}

/// 탭을 공백으로 바꾼다(원본 `replaceTabs`, 기본 탭 폭 3).
pub fn replace_tabs(text: &str) -> String {
    text.replace('\t', &" ".repeat(DEFAULT_TAB_WIDTH))
}

fn normalize_for_width(s: &str) -> std::borrow::Cow<'_, str> {
    let normalized: String = s.nfc().collect();
    if normalized == s { s.into() } else { normalized.into() }
}

/// 터미널 열 기준 보이는 폭(원본 `visibleWidthRaw`).
pub fn visible_width(s: &str) -> usize {
    if s.is_empty() {
        return 0;
    }
    if s.len() == 1 {
        let b = s.as_bytes()[0];
        if (0x20..=0x7e).contains(&b) {
            return 1;
        }
        if b == 9 {
            return DEFAULT_TAB_WIDTH;
        }
    }
    let mut tab_count = 0usize;
    let mut pure_ascii = true;
    for b in s.bytes() {
        if b == 9 {
            tab_count += 1;
        } else if !(0x20..=0x7e).contains(&b) {
            pure_ascii = false;
        }
    }
    if pure_ascii {
        return s.len() + tab_count * (DEFAULT_TAB_WIDTH - 1);
    }
    let normalized = normalize_for_width(s);
    let text = if tab_count == 0 {
        normalized.into_owned()
    } else {
        normalized.replace('\t', &" ".repeat(DEFAULT_TAB_WIDTH))
    };
    text::visible_width(&text, TAB) as usize
}

pub fn visible_widths<S: AsRef<str>>(lines: &[S]) -> Vec<usize> {
    lines.iter().map(|l| text::visible_width(l.as_ref(), TAB) as usize).collect()
}

/// 말줄임 방식을 원본 JS 래퍼처럼 해석한다(문자열 종류는 `""`이면 없음, 아니면 `…`).
pub fn truncate_to_width(s: &str, max_width: usize, ellipsis: Ellipsis, pad: bool) -> String {
    text::truncate_to_width(s, max_width.min(u32::MAX as usize) as u32, Some(ellipsis), Some(pad), TAB)
}

pub fn truncate_lines_to_width<S: AsRef<str>>(
    lines: &[S],
    max_width: usize,
    ellipsis: Ellipsis,
    pad: bool,
) -> Vec<String> {
    text::truncate_lines_to_width(lines, max_width.min(u32::MAX as usize) as u32, Some(ellipsis), Some(pad), TAB)
}

pub fn wrap_text_with_ansi(s: &str, width: usize) -> Vec<String> {
    text::wrap_text_with_ansi(s, width.min(u32::MAX as usize) as u32, TAB)
}

pub fn slice_with_width(line: &str, start_col: usize, length: usize, strict: bool) -> SliceResult {
    text::slice_with_width(line, start_col as u32, length as u32, Some(strict), TAB)
}

/// 보이는 열 범위를 잘라 낸다(ANSI·넓은 글자 인지).
pub fn slice_by_column(line: &str, start_col: usize, length: usize, strict: bool) -> String {
    slice_with_width(line, start_col, length, strict).text
}

pub fn extract_segments(
    line: &str,
    before_end: usize,
    after_start: usize,
    after_len: usize,
    strict_after: bool,
) -> ExtractSegmentsResult {
    text::extract_segments(line, before_end as u32, after_start as u32, after_len as u32, strict_after, TAB)
}

/// 줄에 배경을 입히고 `width`까지 공백으로 채운다.
pub fn apply_background_to_line(line: &str, width: usize, bg: impl Fn(&str) -> String) -> String {
    let need = width.saturating_sub(visible_width(line));
    bg(&format!("{line}{}", padding(need)))
}

/// 터미널 출력용 안정 형태로 바꾼다(한글 자모는 NFC, 태국·라오 AM 모음은 분해).
pub fn normalize_terminal_output(s: &str) -> String {
    let has_jamo = s.chars().any(|c| {
        matches!(c as u32, 0x1100..=0x11ff | 0xa960..=0xa97f | 0xd7b0..=0xd7ff)
    });
    let mut out: String = if has_jamo { s.nfc().collect() } else { s.to_string() };
    if out.contains(['\u{0e33}', '\u{0eb3}']) {
        out = out.replace('\u{0e33}', "\u{0e4d}\u{0e32}").replace('\u{0eb3}', "\u{0ecd}\u{0eb2}");
    }
    out
}

pub fn is_whitespace_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{0b}' | '\u{0c}' | '\r' | ' ')
}

pub fn is_punctuation_char(c: char) -> bool {
    "(){}[]<>.,;:'\"!?+-=*/\\|&%^$#@~`".contains(c)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WordNavKind {
    Whitespace,
    Delimiter,
    Cjk,
    Word,
    Other,
}

/// 단어 이동용 거친 글자 분류(첫 코드포인트 기준).
pub fn get_word_nav_kind(grapheme: &str) -> WordNavKind {
    let Some(ch) = grapheme.chars().next() else { return WordNavKind::Other };
    if ch.is_whitespace() {
        return WordNavKind::Whitespace;
    }
    let group = general_category_group(ch as u32);
    if matches!(group, GeneralCategoryGroup::Punctuation | GeneralCategoryGroup::Symbol) {
        return WordNavKind::Delimiter;
    }
    if matches!(script(ch as u32), Script::Han | Script::Hiragana | Script::Katakana | Script::Hangul) {
        return WordNavKind::Cjk;
    }
    if ch == '_' || matches!(group, GeneralCategoryGroup::Letter | GeneralCategoryGroup::Number) {
        return WordNavKind::Word;
    }
    WordNavKind::Other
}

pub fn is_word_nav_joiner(grapheme: &str) -> bool {
    matches!(grapheme.chars().next(), Some('\'' | '’' | '-' | '‐' | '‑'))
}

/// 커서(바이트 오프셋)를 한 단어 왼쪽으로.
pub fn move_word_left(text: &str, cursor: usize) -> usize {
    if text.is_empty() {
        return 0;
    }
    let mut i = cursor.min(text.len());
    while !text.is_char_boundary(i) {
        i -= 1;
    }
    if i == 0 {
        return 0;
    }
    let mut gs: Vec<&str> = graphemes_str(&text[..i]).collect();
    let kind_of = |gs: &[&str]| gs.last().map_or(WordNavKind::Other, |g| get_word_nav_kind(g));
    while !gs.is_empty() && kind_of(&gs) == WordNavKind::Whitespace {
        i -= gs.pop().map_or(0, str::len);
    }
    if i == 0 || gs.is_empty() {
        return i;
    }
    let kind = kind_of(&gs);
    if matches!(kind, WordNavKind::Delimiter | WordNavKind::Cjk) {
        while !gs.is_empty() && kind_of(&gs) == kind {
            i -= gs.pop().map_or(0, str::len);
        }
        return i;
    }
    if kind == WordNavKind::Word {
        let mut has_right_word = false;
        while let Some(&g) = gs.last() {
            let k = get_word_nav_kind(g);
            if k == WordNavKind::Word {
                has_right_word = true;
                i -= g.len();
                gs.pop();
                continue;
            }
            if has_right_word && k == WordNavKind::Delimiter && is_word_nav_joiner(g) {
                let left = if gs.len() >= 2 { gs[gs.len() - 2] } else { "" };
                if get_word_nav_kind(left) == WordNavKind::Word {
                    i -= g.len();
                    gs.pop();
                    continue;
                }
            }
            break;
        }
        return i;
    }
    i -= gs.pop().map_or(0, str::len);
    i
}

/// 커서(바이트 오프셋)를 한 단어 오른쪽으로.
pub fn move_word_right(text: &str, cursor: usize) -> usize {
    if text.is_empty() {
        return 0;
    }
    let mut i = cursor.min(text.len());
    while !text.is_char_boundary(i) {
        i -= 1;
    }
    if i == text.len() {
        return i;
    }
    let mut it = graphemes_str(&text[i..]).peekable();
    while let Some(&g) = it.peek() {
        if get_word_nav_kind(g) != WordNavKind::Whitespace {
            break;
        }
        i += g.len();
        it.next();
    }
    let Some(&first) = it.peek() else { return i };
    let first_kind = get_word_nav_kind(first);
    if matches!(first_kind, WordNavKind::Delimiter | WordNavKind::Cjk) {
        while let Some(&g) = it.peek() {
            if get_word_nav_kind(g) != first_kind {
                break;
            }
            i += g.len();
            it.next();
        }
        return i;
    }
    if first_kind == WordNavKind::Word {
        let mut has_left_word = false;
        while let Some(&g) = it.peek() {
            let k = get_word_nav_kind(g);
            if k == WordNavKind::Word {
                has_left_word = true;
                i += g.len();
                it.next();
                continue;
            }
            if has_left_word && k == WordNavKind::Delimiter && is_word_nav_joiner(g) {
                let mut look = it.clone();
                look.next();
                if look.peek().is_some_and(|n| get_word_nav_kind(n) == WordNavKind::Word) {
                    i += g.len();
                    it.next();
                    continue;
                }
            }
            break;
        }
        return i;
    }
    i + first.len()
}

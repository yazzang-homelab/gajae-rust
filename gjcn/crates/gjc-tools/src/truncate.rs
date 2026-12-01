//! 공통 truncation 유틸: 줄·바이트 한도로 head/tail 절단, 줄 인덱스, 바이트 표기.
//!
//! 줄 분할과 줄 수 계산은 `gjc_hot`(Zig 핫패스)를 쓰고, UTF-8 경계는 `gjc_hot::utf8_floor`와
//! 같은 계약으로 보정한다.

use gjc_hot::{count_newlines, find, newline_offsets, utf8_floor};

/// 원본 `DEFAULT_MAX_LINES`.
pub const DEFAULT_MAX_LINES: usize = 3000;
/// 원본 `DEFAULT_MAX_BYTES`.
pub const DEFAULT_MAX_BYTES: usize = 50 * 1024;

/// 절단 방향. 원본 `TruncationDirection`(`head` | `last` | `both`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Head,
    Last,
    Both,
}

impl Direction {
    /// 도구 인자 문자열을 해석한다.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "head" => Some(Self::Head),
            "last" => Some(Self::Last),
            "both" => Some(Self::Both),
            _ => None,
        }
    }
}

/// 절단을 일으킨 한도.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum By {
    Lines,
    Bytes,
}

/// 절단 결과.
#[derive(Debug, Clone)]
pub struct Truncated {
    pub text: String,
    pub truncated: bool,
    pub by: Option<By>,
    pub total_lines: usize,
    pub total_bytes: usize,
    pub output_lines: usize,
    pub output_bytes: usize,
    /// 결과 텍스트가 줄 경계가 아닌 곳(줄 중간)에서 시작/끝난다.
    pub partial: bool,
}

impl Truncated {
    fn full(s: &str, total_lines: usize) -> Self {
        Self {
            text: s.to_string(),
            truncated: false,
            by: None,
            total_lines,
            total_bytes: s.len(),
            output_lines: total_lines,
            output_bytes: s.len(),
            partial: false,
        }
    }
}

/// 바이트 수를 사람이 읽는 형태로. 원본 `formatBytes`(`gjc_core::dirtree::format_bytes`)와 같다.
pub fn format_bytes(n: usize) -> String {
    gjc_core::dirtree::format_bytes(n as u64)
}

/// 줄 수. 마지막 줄 끝의 `\n`은 새 줄을 만들지 않는다.
pub fn line_count_bytes(b: &[u8]) -> usize {
    if b.is_empty() {
        0
    } else {
        count_newlines(b) + usize::from(b.last() != Some(&b'\n'))
    }
}

/// [`line_count_bytes`]의 `&str` 버전.
pub fn line_count(s: &str) -> usize {
    line_count_bytes(s.as_bytes())
}

/// `i` 이상에서 처음 나오는 UTF-8 문자 경계.
pub fn ceil_char_boundary(s: &str, mut i: usize) -> usize {
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i.min(s.len())
}

/// 버퍼의 줄 경계 인덱스. 줄 `i`는 `[start(i), end(i))`이며 끝의 `\n`은 포함하지 않는다.
pub struct LineIndex {
    offs: Vec<usize>,
    len: usize,
    count: usize,
}

impl LineIndex {
    pub fn new(buf: &[u8]) -> Self {
        let offs = newline_offsets(buf);
        let last_start = offs.last().map_or(0, |o| o + 1);
        let count = offs.len() + usize::from(buf.len() > last_start);
        Self { offs, len: buf.len(), count }
    }

    /// 줄 수.
    pub fn count(&self) -> usize {
        self.count
    }

    /// 줄 `i`의 시작 오프셋.
    pub fn start(&self, i: usize) -> usize {
        if i == 0 { 0 } else { self.offs.get(i - 1).map_or(self.len, |o| o + 1) }
    }

    /// 줄 `i`의 끝 오프셋(개행 제외).
    pub fn end(&self, i: usize) -> usize {
        self.offs.get(i).copied().unwrap_or(self.len)
    }

    /// 바이트 오프셋이 속한 줄 번호(0 기반).
    pub fn line_of(&self, byte: usize) -> usize {
        self.offs.partition_point(|&o| o < byte)
    }
}

/// 마지막 `max_lines`줄·`max_bytes` 바이트만 남긴다(tail). 줄 경계를 우선하고,
/// 한 줄이 한도를 넘으면 그 줄의 끝부분만 UTF-8 경계로 남긴다(`partial`).
pub fn truncate_tail(s: &str, max_bytes: usize, max_lines: usize) -> Truncated {
    let b = s.as_bytes();
    let total_bytes = b.len();
    let total_lines = line_count_bytes(b);
    if total_lines <= max_lines && total_bytes <= max_bytes {
        return Truncated::full(s, total_lines);
    }
    let mut start = 0usize;
    let mut by = By::Lines;
    if total_lines > max_lines {
        if max_lines == 0 {
            start = total_bytes;
        } else {
            let offs = newline_offsets(b);
            let k = total_lines - max_lines;
            start = offs.get(k - 1).map_or(0, |o| o + 1);
        }
    }
    let mut partial = false;
    if total_bytes - start > max_bytes {
        by = By::Bytes;
        let mut s2 = ceil_char_boundary(s, total_bytes - max_bytes);
        if s2 > 0 && s2 < total_bytes && b.get(s2 - 1) != Some(&b'\n') {
            match find(b.get(s2..).unwrap_or_default(), b"\n") {
                Some(p) if s2 + p + 1 < total_bytes => s2 += p + 1,
                _ => partial = true,
            }
        }
        start = start.max(s2);
    }
    let text = s.get(start..).unwrap_or("").to_string();
    Truncated {
        truncated: true,
        by: Some(by),
        total_lines,
        total_bytes,
        output_lines: line_count(&text),
        output_bytes: text.len(),
        partial,
        text,
    }
}

/// 처음 `max_lines`줄·`max_bytes` 바이트만 남긴다(head). 결과는 마지막 줄의 개행을 포함하지 않는다.
pub fn truncate_head(s: &str, max_bytes: usize, max_lines: usize) -> Truncated {
    let b = s.as_bytes();
    let total_bytes = b.len();
    let total_lines = line_count_bytes(b);
    if total_lines <= max_lines && total_bytes <= max_bytes {
        return Truncated::full(s, total_lines);
    }
    let mut end = total_bytes;
    let mut by = By::Lines;
    if total_lines > max_lines {
        end = if max_lines == 0 {
            0
        } else {
            let offs = newline_offsets(b);
            offs.get(max_lines - 1).copied().unwrap_or(total_bytes)
        };
    }
    let mut partial = false;
    if end > max_bytes {
        by = By::Bytes;
        let e = utf8_floor(s, max_bytes);
        if b.get(e) == Some(&b'\n') {
            end = e;
        } else {
            match b.get(..e).and_then(|h| h.iter().rposition(|&c| c == b'\n')) {
                Some(p) => end = p,
                None => {
                    end = e;
                    partial = true;
                }
            }
        }
    }
    let text = s.get(..end).unwrap_or("").to_string();
    Truncated {
        truncated: true,
        by: Some(by),
        total_lines,
        total_bytes,
        output_lines: line_count(&text),
        output_bytes: text.len(),
        partial,
        text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_counting_ignores_trailing_newline() {
        assert_eq!(line_count(""), 0);
        assert_eq!(line_count("a"), 1);
        assert_eq!(line_count("a\n"), 1);
        assert_eq!(line_count("a\nb"), 2);
        assert_eq!(line_count("\n"), 1);
        assert_eq!(line_count("a\n\n"), 2);
    }

    #[test]
    fn line_index_spans() {
        let idx = LineIndex::new(b"ab\n\ncd");
        assert_eq!(idx.count(), 3);
        assert_eq!((idx.start(0), idx.end(0)), (0, 2));
        assert_eq!((idx.start(1), idx.end(1)), (3, 3));
        assert_eq!((idx.start(2), idx.end(2)), (4, 6));
        assert_eq!(idx.line_of(2), 0, "개행 바이트는 자기 줄에 속한다");
        assert_eq!(idx.line_of(4), 2);
    }

    #[test]
    fn tail_by_lines_keeps_last_lines() {
        let t = truncate_tail("1\n2\n3\n4\n5", 1000, 2);
        assert_eq!(t.text, "4\n5");
        assert!(t.truncated);
        assert_eq!(t.by, Some(By::Lines));
        assert_eq!((t.total_lines, t.output_lines), (5, 2));
    }

    #[test]
    fn tail_by_bytes_prefers_line_boundary() {
        let t = truncate_tail("aaaa\nbbbb\ncccc", 8, 100);
        assert_eq!(t.text, "cccc");
        assert_eq!(t.by, Some(By::Bytes));
        assert!(!t.partial);
    }

    #[test]
    fn tail_single_long_line_is_partial_and_utf8_safe() {
        let s = "가".repeat(10);
        let t = truncate_tail(&s, 10, 100);
        assert!(t.partial);
        assert!(t.text.len() <= 10);
        assert!(t.text.chars().all(|c| c == '가'));
    }

    #[test]
    fn head_by_lines_and_bytes() {
        let t = truncate_head("1\n2\n3\n4", 1000, 2);
        assert_eq!(t.text, "1\n2");
        let t = truncate_head("aaaa\nbbbb\ncccc", 7, 100);
        assert_eq!(t.text, "aaaa");
        assert_eq!(t.by, Some(By::Bytes));
        let t = truncate_head("aaaaaaaaaa", 4, 100);
        assert_eq!(t.text, "aaaa");
        assert!(t.partial);
    }

    #[test]
    fn untruncated_input_is_returned_whole() {
        let t = truncate_head("a\nb\n", 100, 100);
        assert!(!t.truncated);
        assert_eq!(t.text, "a\nb\n");
    }

    #[test]
    fn bytes_format() {
        assert_eq!(format_bytes(512), "512B");
        assert_eq!(format_bytes(50 * 1024), "50.0KB");
        assert_eq!(format_bytes(3 * 1024 * 1024), "3.0MB");
    }
}

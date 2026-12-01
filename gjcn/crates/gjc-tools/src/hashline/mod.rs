//! hashline 편집 모드의 공용 부분: 줄 해시(앵커), 접두 형식, 상수, 타입.
//!
//! 원본 이식 출처(실제 gjc 0.20.0 경로는 TS 구현이다. `packages/coding-agent/src/edit/index.ts`가
//! `../hashline`의 `executeHashlineSingle`을 호출하며, `crates/pi-edit`의 네이티브 hashline은 이 경로에서 쓰이지 않는다):
//! - 해시: `packages/coding-agent/src/hashline/hash.ts`의 `computeLineHash`
//!   (`xxHash32(줄, 시드 0) % 647`로 `bigrams.json`의 2글자를 고른다. 줄은 CR을 모두 지우고 `trimEnd` 한 뒤 UTF-8로 해시한다).
//! - 상수: `hashline/constants.ts`, `hashline/hash.ts` 상단.
//! - 표시 형식: `<줄번호><해시>|<내용>`(`formatHashLine`), 검색 결과는 `tools/match-line-format.ts`.

pub mod apply;
mod bigrams;
pub mod exec;
pub mod input;
pub mod parser;

use std::borrow::Cow;

use bigrams::HL_BIGRAMS;

/// 앞에 삽입(`«`), 뒤에 삽입(`»`), 범위 교체(`≔`) 연산 기호.
pub const HL_OP_INSERT_BEFORE: char = '«';
pub const HL_OP_INSERT_AFTER: char = '»';
pub const HL_OP_REPLACE: char = '≔';
/// 파일 섹션 머리 표식.
pub const HL_FILE_PREFIX: char = '§';
/// 앵커와 본문 사이 구분자. 설정할 수 없다.
pub const HL_BODY_SEP: char = '|';
/// 범위 내부 줄의 자리표시 해시(검증하지 않는다).
pub const RANGE_INTERIOR_HASH: &str = "**";
/// 선택적 패치 봉투 시작·끝 표식, 스트림 중단 표식.
pub const BEGIN_PATCH_MARKER: &str = "*** Begin Patch";
pub const END_PATCH_MARKER: &str = "*** End Patch";
pub const ABORT_MARKER: &str = "*** Abort";
/// `ABORT_MARKER`가 파싱을 끝냈을 때 결과에 붙는 경고.
pub const ABORT_WARNING: &str = "Tool stream truncated mid-call due to detected output corruption. Applied ops above are valid. Re-issue any remaining edits.";
/// 해시 불일치 때 보여 주는 앞뒤 문맥 줄 수.
pub const MISMATCH_CONTEXT: usize = 2;
/// 오래된 앵커의 내용이 옮겨 갔는지 찾는 앞뒤 창 크기.
pub const MISMATCH_RELOCATE_WINDOW: usize = 20;

/// 오류 문구용 대표 해시 접미.
const HL_HASH_EXAMPLES: [&str; 3] = ["sr", "ab", "th"];

/// 원본 `describeAnchorExamples`: `"160sr", "160ab", "160th"`.
pub fn describe_anchor_examples(line_prefix: &str) -> String {
    HL_HASH_EXAMPLES.iter().map(|e| format!("\"{line_prefix}{e}\"")).collect::<Vec<_>>().join(", ")
}

/// JS `\s`/`trim`이 공백으로 보는 문자(Rust `is_whitespace`와 U+0085, U+FEFF만 다르다).
pub fn is_js_whitespace(c: char) -> bool {
    c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}')
}

/// JS `trim()`.
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

/// JS `trimEnd()`.
pub fn js_trim_end(s: &str) -> &str {
    s.trim_end_matches(is_js_whitespace)
}

/// JS `trimStart()`.
pub fn js_trim_start(s: &str) -> &str {
    s.trim_start_matches(is_js_whitespace)
}

/// JS `JSON.stringify(문자열)`.
pub fn json_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
}

/// UTF-16 코드 유닛 기준 앞 `n`개까지 자른다(JS `slice(0, n)`; 서로게이트 쌍을 가르지 않는다).
pub fn slice_utf16_prefix(s: &str, n: usize) -> &str {
    let mut units = 0usize;
    for (i, c) in s.char_indices() {
        let w = c.len_utf16();
        if units + w > n {
            return s.get(..i).unwrap_or(s);
        }
        units += w;
    }
    s
}

const P1: u32 = 2_654_435_761;
const P2: u32 = 2_246_822_519;
const P3: u32 = 3_266_489_917;
const P4: u32 = 668_265_263;
const P5: u32 = 374_761_393;

fn le32(b: &[u8]) -> u32 {
    b.iter().take(4).enumerate().fold(0u32, |acc, (i, &x)| acc | (u32::from(x) << (8 * i)))
}

fn round(acc: u32, input: u32) -> u32 {
    acc.wrapping_add(input.wrapping_mul(P2)).rotate_left(13).wrapping_mul(P1)
}

/// 순수 Rust xxHash32. 원본은 `Bun.hash.xxHash32(문자열, 0)`(문자열의 UTF-8 바이트)이다.
pub fn xxh32(data: &[u8], seed: u32) -> u32 {
    let mut h: u32;
    let mut tail: &[u8] = data;
    if data.len() >= 16 {
        let mut v1 = seed.wrapping_add(P1).wrapping_add(P2);
        let mut v2 = seed.wrapping_add(P2);
        let mut v3 = seed;
        let mut v4 = seed.wrapping_sub(P1);
        let mut chunks = data.chunks_exact(16);
        for c in &mut chunks {
            v1 = round(v1, le32(c));
            v2 = round(v2, le32(c.get(4..).unwrap_or_default()));
            v3 = round(v3, le32(c.get(8..).unwrap_or_default()));
            v4 = round(v4, le32(c.get(12..).unwrap_or_default()));
        }
        tail = chunks.remainder();
        h = v1.rotate_left(1).wrapping_add(v2.rotate_left(7)).wrapping_add(v3.rotate_left(12)).wrapping_add(v4.rotate_left(18));
    } else {
        h = seed.wrapping_add(P5);
    }
    // 입력 길이는 32비트로 접힌다(원본 구현과 같다).
    h = h.wrapping_add(data.len() as u32);
    let mut words = tail.chunks_exact(4);
    for w in &mut words {
        h = h.wrapping_add(le32(w).wrapping_mul(P3)).rotate_left(17).wrapping_mul(P4);
    }
    for &b in words.remainder() {
        h = h.wrapping_add(u32::from(b).wrapping_mul(P5)).rotate_left(11).wrapping_mul(P1);
    }
    h ^= h >> 15;
    h = h.wrapping_mul(P2);
    h ^= h >> 13;
    h = h.wrapping_mul(P3);
    h ^= h >> 16;
    h
}

/// 한 줄의 2글자 해시(원본 `computeLineHash`). 줄 번호와 무관하고 내용만 본다:
/// CR을 모두 지우고 끝 공백을 자른 뒤 `xxHash32(…, 0) % 647`로 bigram을 고른다.
pub fn compute_line_hash(line: &str) -> &'static str {
    let cleaned: Cow<'_, str> = if line.contains('\r') { Cow::Owned(line.replace('\r', "")) } else { Cow::Borrowed(line) };
    let h = xxh32(js_trim_end(&cleaned).as_bytes(), 0);
    let n = HL_BIGRAMS.len() as u32;
    HL_BIGRAMS.get((h % n) as usize).copied().unwrap_or("aa")
}

/// `LINE+ID` 앵커 문자열(원본 `formatLineHash`).
pub fn format_line_hash(line_number: usize, line: &str) -> String {
    format!("{line_number}{}", compute_line_hash(line))
}

/// `LINE+ID|TEXT`(원본 `formatHashLine`).
pub fn format_hash_line(line_number: usize, line: &str) -> String {
    format!("{line_number}{}{HL_BODY_SEP}{line}", compute_line_hash(line))
}

/// grep/search 한 줄(원본 `formatMatchLine`): 일치 줄은 `*`, 문맥 줄은 공백 접두.
/// hashline 모드면 앵커는 `LINE+ID`, 아니면 줄 번호만이다. 줄 번호는 채우지 않는다.
pub fn format_match_line(line_number: usize, line: &str, is_match: bool, use_hash_lines: bool) -> String {
    let marker = if is_match { '*' } else { ' ' };
    if use_hash_lines {
        format!("{marker}{line_number}{}{HL_BODY_SEP}{line}", compute_line_hash(line))
    } else {
        format!("{marker}{line_number}{HL_BODY_SEP}{line}")
    }
}

/// 앵커(줄 번호 + 해시).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Anchor {
    pub line: usize,
    pub hash: String,
}

/// 삽입 위치.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cursor {
    Bof,
    Eof,
    BeforeAnchor(Anchor),
    AfterAnchor(Anchor),
}

/// 파싱된 편집 연산 하나. `line_num`은 패치 입력 안의 연산 줄 번호(1부터)다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HashlineEdit {
    Insert { cursor: Cursor, text: String, line_num: usize },
    Delete { anchor: Anchor, line_num: usize },
}

/// 해시 불일치 한 건.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HashMismatch {
    pub line: usize,
    pub expected: String,
    pub actual: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xxh32_known_vectors() {
        assert_eq!(xxh32(b"", 0), 0x02CC_5D05);
        assert_eq!(xxh32(b"a", 0), 0x550D_7456);
        assert_eq!(xxh32(b"abc", 0), 0x32D1_53FF);
        // 16바이트 이상(블록 경로) 표준 벡터.
        assert_eq!(xxh32(b"Nobody inspects the spammish repetition", 0), 0xE229_3B2F);
    }

    #[test]
    fn bigram_table_is_complete_and_two_letters() {
        assert_eq!(HL_BIGRAMS.len(), 647);
        assert!(HL_BIGRAMS.iter().all(|b| b.len() == 2 && b.bytes().all(|c| c.is_ascii_lowercase())));
        assert_eq!((HL_BIGRAMS.first().copied(), HL_BIGRAMS.last().copied()), (Some("aa"), Some("zz")));
    }

    #[test]
    fn hashes_match_measured_original_output() {
        // 원본 gjc 0.20.0 read 출력 실측(내용은 모두 `line N 한글`).
        for (n, want) in [(252, "gz"), (4, "as"), (5, "fr"), (6, "bm"), (7, "fx"), (8, "he"), (9, "yw"), (10, "dh"), (253, "vu"), (300, "sr")] {
            assert_eq!(compute_line_hash(&format!("line {n} 한글")), want, "line {n}");
        }
        // 빈 줄(끝 개행 뒤의 마지막 빈 줄)은 `yy`.
        assert_eq!(compute_line_hash(""), "yy");
        assert_eq!(format_hash_line(301, ""), "301yy|");
        assert_eq!(format_hash_line(252, "line 252 한글"), "252gz|line 252 한글");
    }

    #[test]
    fn hash_ignores_cr_and_trailing_whitespace_only() {
        assert_eq!(compute_line_hash("x = 1\r"), compute_line_hash("x = 1"));
        assert_eq!(compute_line_hash("x = 1  \t"), compute_line_hash("x = 1"));
        assert_ne!(compute_line_hash("  x = 1"), compute_line_hash("x = 1"));
    }

    #[test]
    fn match_line_format() {
        assert_eq!(format_match_line(5, "content", true, true), format!("*5{}|content", compute_line_hash("content")));
        assert_eq!(format_match_line(9, "}", false, true), format!(" 9{}|}}", compute_line_hash("}")));
        assert_eq!(format_match_line(5, "content", true, false), "*5|content");
        assert_eq!(format_match_line(9, "x", false, false), " 9|x");
    }

    #[test]
    fn utf16_slice_and_examples() {
        assert_eq!(slice_utf16_prefix("가나다", 2), "가나");
        assert_eq!(slice_utf16_prefix("a😀b", 2), "a");
        assert_eq!(slice_utf16_prefix("a😀b", 3), "a😀");
        assert_eq!(describe_anchor_examples("160"), "\"160sr\", \"160ab\", \"160th\"");
    }
}

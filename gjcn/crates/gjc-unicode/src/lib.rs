//! 확장 그래핌 클러스터 분할과 터미널 셀 폭 (원본 pi-natives가 쓰는 `xutf` 1.5.0의 UTF-8 경로, MIT).
//!
//! 속성 표(`props.rs`·`props_bmp.bin`)는 xutf 1.5.0(UCD 17.0.0) 생성물을 그대로 가져왔고
//! (`XUTF-LICENSE` 참고), 분할·폭 상태기계는 `grapheme.rs`의 `ClusterState`·`next_cluster`를
//! UTF-8 전용으로 옮겼다. SIMD 빠른 길은 같은 결과를 내는 최적화일 뿐이라 옮기지 않았다.

mod props;
pub mod ucd;

use props::{
    CB_CONTROL, CB_CR, CB_EXTEND, CB_EXTEND_INCB_LINKER, CB_L, CB_LF, CB_LV, CB_LVT, CB_MASK,
    CB_OTHER_INCB_CONSONANT, CB_PREPEND, CB_RI, CB_SPACING_MARK, CB_T, CB_V, CB_ZWJ, EPIC_BIT,
    INCB_EXTEND_BIT, WIDTH_EMOJI_TEXT, WIDTH_SHIFT, is_emoji_modifier_base, props,
};

/// props 바이트에 담긴 단독 셀 폭(등급 3은 1로 읽는다).
#[inline]
const fn width_value(p: u8) -> usize {
    let width = (p >> WIDTH_SHIFT) & 3;
    if width == WIDTH_EMOJI_TEXT { 1 } else { width as usize }
}

/// 클러스터 하나의 결합 상태(원본 `ClusterState`).
struct ClusterState {
    width: usize,
    prev: u8,
    prev_cp: u32,
    epic: u8,
    incb: u8,
    ri_odd: bool,
    after_zwj: bool,
    promotable: bool,
    promote: bool,
}

impl ClusterState {
    fn start(cp0: u32, p0: u8) -> Self {
        let c0 = p0 & CB_MASK;
        Self {
            width: width_value(p0),
            prev: c0,
            prev_cp: cp0,
            epic: u8::from(p0 & EPIC_BIT != 0),
            incb: u8::from(c0 == CB_OTHER_INCB_CONSONANT),
            ri_odd: c0 == CB_RI,
            after_zwj: false,
            promotable: (p0 >> WIDTH_SHIFT) & 3 == WIDTH_EMOJI_TEXT,
            promote: false,
        }
    }

    fn try_join(&mut self, cp: u32, p: u8) -> bool {
        let c = p & CB_MASK;
        if matches!(self.prev, CB_CR | CB_LF | CB_CONTROL) {
            // GB3/GB4: 제어 문자는 CR 뒤의 LF를 빼면 무엇과도 붙지 않는다.
            if self.prev != CB_CR || c != CB_LF {
                return false;
            }
        } else {
            let join = match c {
                CB_CR | CB_LF | CB_CONTROL => false,
                CB_EXTEND | CB_EXTEND_INCB_LINKER | CB_ZWJ => true,
                CB_SPACING_MARK => true,
                _ if self.prev == CB_PREPEND => true,
                CB_L => self.prev == CB_L,
                CB_V => matches!(self.prev, CB_L | CB_LV | CB_V),
                CB_T => matches!(self.prev, CB_LV | CB_V | CB_LVT | CB_T),
                CB_LV | CB_LVT => self.prev == CB_L,
                CB_RI => self.prev == CB_RI && self.ri_odd,
                CB_OTHER_INCB_CONSONANT => self.incb == 2,
                _ => self.prev == CB_ZWJ && self.epic == 2 && p & EPIC_BIT != 0,
            };
            if !join {
                return false;
            }
        }

        if c == CB_EXTEND || c == CB_EXTEND_INCB_LINKER {
            if self.epic != 1 {
                self.epic = 0;
            }
        } else if c == CB_ZWJ {
            self.epic = if self.epic == 1 { 2 } else { 0 };
        } else if p & EPIC_BIT != 0 {
            self.epic = 1;
        } else {
            self.epic = 0;
        }

        if c == CB_OTHER_INCB_CONSONANT {
            self.incb = 1;
        } else if c == CB_EXTEND_INCB_LINKER {
            self.incb = if self.incb != 0 { 2 } else { 0 };
        } else if p & INCB_EXTEND_BIT == 0 {
            self.incb = 0;
        }

        self.ri_odd = c == CB_RI && !self.ri_odd;

        if cp == 0xfe0f || cp == 0x20e3 {
            self.promote = true;
        }
        if c == CB_ZWJ {
            self.after_zwj = true;
        } else if !self.after_zwj {
            // 피부색 수정자는 바로 앞 Emoji_Modifier_Base에 흡수된다.
            let modifier = (c == CB_EXTEND || c == CB_EXTEND_INCB_LINKER)
                && width_value(p) == 2
                && is_emoji_modifier_base(self.prev_cp);
            if !modifier {
                self.width += width_value(p);
            }
        }
        self.prev_cp = cp;
        self.prev = c;
        true
    }

    fn finish(&self) -> usize {
        if self.promote && self.promotable { self.width.max(2) } else { self.width }
    }
}

/// 비어 있지 않은 문자열 머리의 클러스터 하나: (바이트 길이, 셀 폭).
fn next_cluster(input: &str) -> (usize, usize) {
    let bytes = input.as_bytes();
    let b0 = bytes[0];
    if b0 < 0x80 {
        if b0 == 0x0d {
            if bytes.len() > 1 && bytes[1] == 0x0a {
                return (2, 0);
            }
            return (1, 0);
        }
        if bytes.len() == 1 || bytes[1] < 0x80 {
            return (1, usize::from((0x20..=0x7e).contains(&b0)));
        }
    }
    let mut chars = input.chars();
    let c0 = chars.next().expect("비어 있지 않음") as u32;
    let mut state = ClusterState::start(c0, props(c0));
    let mut consumed = input.len() - chars.as_str().len();
    loop {
        let mut peek = chars.clone();
        let Some(c) = peek.next() else { break };
        let cp = c as u32;
        if !state.try_join(cp, props(cp)) {
            break;
        }
        chars = peek;
        consumed = input.len() - chars.as_str().len();
    }
    (consumed, state.finish())
}

/// 확장 그래핌 클러스터 반복자(원본 `xutf::graphemes_str`).
#[derive(Clone)]
pub struct Graphemes<'a> {
    rest: &'a str,
}

impl<'a> Iterator for Graphemes<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        if self.rest.is_empty() {
            return None;
        }
        let (len, _) = next_cluster(self.rest);
        let (head, rest) = self.rest.split_at(len);
        self.rest = rest;
        Some(head)
    }
}

pub fn graphemes_str(input: &str) -> Graphemes<'_> {
    Graphemes { rest: input }
}

/// 문자열의 보이는 폭(원본 `xutf::width_str`).
pub fn width_str(input: &str) -> usize {
    let mut rest = input;
    let mut total = 0;
    while !rest.is_empty() {
        let (len, width) = next_cluster(rest);
        total += width;
        rest = &rest[len..];
    }
    total
}

/// 글자 하나의 단독 폭(원본 `xutf::width_char`).
pub fn width_char(c: char) -> usize {
    width_value(props(c as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 기본_폭() {
        assert_eq!(width_str("abc"), 3);
        assert_eq!(width_str("한글"), 4);
        assert_eq!(width_str("a\u{301}"), 1);
        assert_eq!(width_str("\u{1f600}"), 2);
        assert_eq!(width_str("\r\n"), 0);
        assert_eq!(graphemes_str("e\u{301}x").count(), 2);
        assert_eq!(width_str("1\u{fe0f}\u{20e3}"), 2);
    }
}

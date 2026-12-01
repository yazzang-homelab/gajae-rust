//! 도구 인자 원문의 불필요한 `\uXXXX` 이스케이프 증거 수집(원본 `ai/src/utils/json-parse.ts`의
//! `findUnnecessaryUnicodeEscape`·`collectUnicodeEscapeEvidence`·`collectUnsafeUnicodeEscapeEvidence`·`captureUnicodeEscapeEvidence`).
//!
//! 모델이 출력 가능한 글자를 손으로 쓴 16진 이스케이프로 보내면 숫자 한 칸만 틀려도 다른, 똑같이 유효한 글자가 된다.
//! 그 인자는 깨끗하게 파싱되는데도 나중에 고칠 수 없으므로, 원문의 이스케이프 자체가 믿을 수 없다는 유일한 증거다.
//! 오프셋은 원본과 같게 UTF-16 코드 유닛 기준이다.
//!
//! 원본과 다른 점: 증거를 프로세스 키 HMAC으로 묶지 않는다(타입이 위조를 막는다). 글자·경로 태그는 프로세스마다 새로 뽑는
//! 키의 해시라서 태그에서 글자나 키 이름을 되살릴 수 없다는 성질은 같다. 짝 없는 서로게이트는 `&str`에 담길 수 없고
//! `serde_json`이 (값으로 디코드할 때) 거절하므로, 원본에서 "짝 없는 서로게이트 → 악성 증거"가 되는 경로는 "파싱 실패 → 악성 증거"로 같은 결과가 된다.

use gjc_core::{ToolCall, UnicodeEscapeEvidence, UnicodeEscapePosition};
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hash, Hasher, RandomState};
use std::sync::OnceLock;

/// 증거가 실을 수 있는 자리 수 상한(원본 `MAX_UNICODE_ESCAPE_POSITIONS`).
const MAX_UNICODE_ESCAPE_POSITIONS: usize = 32;
/// 값 중첩 깊이 상한(원본 `MAX_UNICODE_ESCAPE_DEPTH`).
const MAX_UNICODE_ESCAPE_DEPTH: usize = 64;

const QUOTE: u16 = 0x22;
const BACKSLASH: u16 = 0x5c;
const U: u16 = 0x75;
/// 범위 밖을 읽었을 때의 값(원본 `charCodeAt`의 `NaN`). 어떤 비교에도 걸리지 않는다.
const NONE: u32 = u32::MAX;

fn tag_hasher() -> impl Hasher {
    static KEY: OnceLock<RandomState> = OnceLock::new();
    KEY.get_or_init(RandomState::new).build_hasher()
}

/// 인자 경로의 태그(원본 `unicodeEscapePathTag`). 원문 키 이름은 담지 않는다.
pub fn path_tag(path: &[String]) -> u64 {
    let mut h = tag_hasher();
    path.len().hash(&mut h);
    for segment in path {
        segment.len().hash(&mut h);
        segment.hash(&mut h);
    }
    h.finish()
}

/// 디코드된 글자의 태그(원본 `unicodeEscapeScalarTag`).
pub fn scalar_tag(code_point: u32) -> u64 {
    let mut h = tag_hasher();
    "scalar:v1".hash(&mut h);
    code_point.hash(&mut h);
    h.finish()
}

fn is_hex(cp: u32) -> bool {
    (0x30..=0x39).contains(&cp) || ((cp | 0x20) >= 0x61 && (cp | 0x20) <= 0x66)
}

/// 출력 가능한 글자(ASCII 포함)면 의심스럽다. 제어 문자·DEL은 제외한다(원본 `isSuspiciousEscapedScalar`).
fn is_suspicious(cp: u32) -> bool {
    (0x20..0x7f).contains(&cp) || cp >= 0x80
}

fn malformed() -> UnicodeEscapeEvidence {
    UnicodeEscapeEvidence { positions: Vec::new(), total_positions: 0, truncated: false, malformed: true }
}

struct Units(Vec<u16>);

impl Units {
    fn at(&self, i: usize) -> u32 {
        self.0.get(i).map_or(NONE, |&u| u32::from(u))
    }

    /// `start`부터 4자리 16진수(원본 `hexAt`).
    fn hex_at(&self, start: usize) -> Option<u32> {
        if start + 3 >= self.0.len() {
            return None;
        }
        let mut v = 0u32;
        for k in start..start + 4 {
            let c = self.at(k);
            if !is_hex(c) {
                return None;
            }
            v = v * 16 + char::from_u32(c).and_then(|ch| ch.to_digit(16))?;
        }
        Some(v)
    }

    fn find(&self, needle: u16, from: usize) -> usize {
        self.0.get(from..).and_then(|s| s.iter().position(|&u| u == needle)).map_or(self.0.len(), |p| from + p)
    }
}

/// 불필요한 `\uXXXX`가 하나라도 있는가(원본 `findUnnecessaryUnicodeEscape`). 문자열 안의 `\\uXXXX`는 역슬래시 뒤에 `u`가
/// 오는 글이므로 건너뛴다.
pub fn has_unnecessary_unicode_escape(json: &str) -> bool {
    let u = Units(json.encode_utf16().collect());
    let len = u.0.len();
    let mut in_string = false;
    let mut i = 0;
    while i < len {
        if !in_string {
            let open = u.find(QUOTE, i);
            if open == len {
                return false;
            }
            in_string = true;
            i = open + 1;
            continue;
        }
        i = u.find(QUOTE, i).min(u.find(BACKSLASH, i));
        if i == len {
            return false;
        }
        if u.at(i) == u32::from(QUOTE) {
            in_string = false;
            i += 1;
            continue;
        }
        if u.at(i + 1) != u32::from(U) {
            i += 2;
            continue;
        }
        let Some(first) = u.hex_at(i + 2) else {
            i += 2;
            continue;
        };
        if (0xd800..=0xdbff).contains(&first) {
            let low = if u.at(i + 6) == u32::from(BACKSLASH) && u.at(i + 7) == u32::from(U) { u.hex_at(i + 8) } else { None };
            if low.is_some_and(|l| (0xdc00..=0xdfff).contains(&l)) {
                return true;
            }
            i += 6;
            continue;
        }
        if is_suspicious(first) && !(0xdc00..=0xdfff).contains(&first) {
            return true;
        }
        i += 6;
    }
    false
}

struct Collector {
    u: Units,
    i: usize,
    path: Vec<String>,
    value_ordinals: HashMap<u64, usize>,
    positions: Vec<UnicodeEscapePosition>,
    total_positions: usize,
    truncated: bool,
}

impl Collector {
    fn push(&mut self, offset: usize, code_point: u32, path_tag: u64, in_key: bool, value_ordinal: usize, value_offset: usize) {
        if !is_suspicious(code_point) {
            return;
        }
        self.total_positions += 1;
        if self.positions.len() >= MAX_UNICODE_ESCAPE_POSITIONS {
            self.truncated = true;
            return;
        }
        self.positions.push(UnicodeEscapePosition { offset, scalar_tag: scalar_tag(code_point), path_tag, in_key, value_ordinal, value_offset });
    }

    fn whitespace(&mut self) {
        while matches!(self.u.at(self.i), 0x20 | 0x09 | 0x0a | 0x0d) {
            self.i += 1;
        }
    }

    fn string(&mut self, in_key: bool) -> Result<String, ()> {
        let start = self.i;
        let tag = path_tag(&self.path);
        let ordinal = if in_key {
            0
        } else {
            let slot = self.value_ordinals.entry(tag).or_insert(0);
            let ordinal = *slot;
            *slot += 1;
            ordinal
        };
        let mut decoded_offset = 0usize;
        self.i += 1;
        while self.i < self.u.0.len() {
            let cp = self.u.at(self.i);
            if cp == u32::from(QUOTE) {
                self.i += 1;
                let text = String::from_utf16(self.u.0.get(start..self.i).ok_or(())?).map_err(|_| ())?;
                return serde_json::from_str::<String>(&text).map_err(|_| ());
            }
            if cp != u32::from(BACKSLASH) {
                self.i += 1;
                decoded_offset += 1;
                continue;
            }
            if self.u.at(self.i + 1) != u32::from(U) {
                self.i += 2;
                decoded_offset += 1;
                continue;
            }
            let offset = self.i;
            let first = self.u.hex_at(self.i + 2).ok_or(())?;
            if (0xd800..=0xdbff).contains(&first) {
                let low = self.u.hex_at(self.i + 8);
                if self.u.at(self.i + 6) == u32::from(BACKSLASH)
                    && self.u.at(self.i + 7) == u32::from(U)
                    && low.is_some_and(|l| (0xdc00..=0xdfff).contains(&l))
                {
                    let low = low.unwrap_or(0);
                    self.push(offset, 0x10000 + ((first - 0xd800) << 10) + (low - 0xdc00), tag, in_key, ordinal, decoded_offset);
                    self.i += 12;
                    decoded_offset += 2;
                    continue;
                }
            } else if !(0xdc00..=0xdfff).contains(&first) {
                self.push(offset, first, tag, in_key, ordinal, decoded_offset);
            }
            self.i += 6;
            decoded_offset += 1;
        }
        Err(())
    }

    fn value(&mut self, depth: usize) -> Result<(), ()> {
        if depth > MAX_UNICODE_ESCAPE_DEPTH {
            return Err(());
        }
        self.whitespace();
        let cp = self.u.at(self.i);
        if cp == u32::from(QUOTE) {
            self.string(false)?;
            return Ok(());
        }
        if cp == 0x7b {
            self.i += 1;
            let mut keys = HashSet::new();
            self.whitespace();
            if self.u.at(self.i) == 0x7d {
                self.i += 1;
                return Ok(());
            }
            while self.i < self.u.0.len() {
                self.whitespace();
                let key = self.string(true)?;
                if !keys.insert(key.clone()) {
                    return Err(());
                }
                self.whitespace();
                self.i += 1;
                self.path.push(key);
                self.value(depth + 1)?;
                self.path.pop();
                self.whitespace();
                if self.u.at(self.i) == 0x7d {
                    self.i += 1;
                    return Ok(());
                }
                self.i += 1;
            }
            return Ok(());
        }
        if cp == 0x5b {
            self.i += 1;
            self.whitespace();
            if self.u.at(self.i) == 0x5d {
                self.i += 1;
                return Ok(());
            }
            while self.i < self.u.0.len() {
                self.value(depth + 1)?;
                self.whitespace();
                if self.u.at(self.i) == 0x5d {
                    self.i += 1;
                    return Ok(());
                }
                self.i += 1;
            }
            return Ok(());
        }
        while self.i < self.u.0.len() {
            if matches!(self.u.at(self.i), 0x2c | 0x5d | 0x7d) {
                return Ok(());
            }
            self.i += 1;
        }
        Ok(())
    }
}

/// 의심스러운 모든 `\uXXXX`의 원문 위치·글자 증거(원본 `collectUnicodeEscapeEvidence`). 불필요한 이스케이프가 없으면 `None`.
/// JSON이 아니거나 키가 겹치거나 너무 깊으면 `malformed` 증거를 돌려준다.
pub fn collect_unicode_escape_evidence(json: &str) -> Option<UnicodeEscapeEvidence> {
    if !has_unnecessary_unicode_escape(json) {
        return None;
    }
    if serde_json::from_str::<serde_json::Value>(json).is_err() {
        return Some(malformed());
    }
    let mut c = Collector {
        u: Units(json.encode_utf16().collect()),
        i: 0,
        path: Vec::new(),
        value_ordinals: HashMap::new(),
        positions: Vec::new(),
        total_positions: 0,
        truncated: false,
    };
    if c.value(0).is_err() {
        return Some(malformed());
    }
    Some(UnicodeEscapeEvidence { positions: c.positions, total_positions: c.total_positions, truncated: c.truncated, malformed: false })
}

/// 디코드된 인자를 실행하기에 안전하지 않을 때만 증거를 돌려준다(원본 `collectUnsafeUnicodeEscapeEvidence`).
/// 유효한 이스케이프와 글자 그대로의 UTF-8은 같은 값으로 디코드되므로 정상이다. 이스케이프가 든 JSON이 깨졌거나 키가
/// 겹치거나 깊거나 짝 없는 서로게이트가 있으면 닫힌 쪽으로 실패한다.
pub fn collect_unsafe_unicode_escape_evidence(json: &str) -> Option<UnicodeEscapeEvidence> {
    if !json.contains("\\u") {
        return None;
    }
    let evidence = collect_unicode_escape_evidence(json);
    if evidence.as_ref().is_some_and(|e| e.malformed) {
        return evidence;
    }
    match serde_json::from_str::<serde_json::Value>(json) {
        Ok(_) => None,
        Err(_) => Some(malformed()),
    }
}

/// 안전하지 않은 증거를 호출에 붙인다(원본 `captureUnicodeEscapeEvidence`). 붙였으면 `true`.
pub fn capture_unicode_escape_evidence(call: &mut ToolCall, json: &str) -> bool {
    let Some(evidence) = collect_unsafe_unicode_escape_evidence(json) else { return false };
    call.escaped_non_ascii_arguments = Some(true);
    call.escaped_unicode_argument_evidence = Some(evidence);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_valid_escapes_are_not_unsafe() {
        let json = r#"{"question":"\ub9c8\uc9c0\ub9c9 \ubcd1\ubaa9"}"#;
        assert!(has_unnecessary_unicode_escape(json));
        assert!(collect_unsafe_unicode_escape_evidence(json).is_none());
        let mut call = ToolCall::default();
        assert!(!capture_unicode_escape_evidence(&mut call, json));
        assert_eq!(call.escaped_non_ascii_arguments, None);
    }

    #[test]
    fn literal_utf8_and_escaped_backslash_u_are_ignored() {
        assert!(!has_unnecessary_unicode_escape(r#"{"q":"한글 \\u0041"}"#));
        assert!(collect_unsafe_unicode_escape_evidence(r#"{"q":"한글"}"#).is_none());
    }

    #[test]
    fn control_escapes_are_not_suspicious() {
        assert!(!has_unnecessary_unicode_escape(r#"{"q":"\u0001\u007f"}"#));
        assert!(has_unnecessary_unicode_escape(r#"{"q":"\u0077"}"#));
    }

    #[test]
    fn evidence_records_utf16_positions_and_never_the_character() {
        let json = r#"{"a":"x\u2014y","b":["\ud83d\ude00"]}"#;
        let e = collect_unicode_escape_evidence(json).unwrap();
        assert!(!e.malformed && !e.truncated);
        assert_eq!(e.total_positions, 2);
        assert_eq!(e.positions[0].offset, 7);
        assert_eq!(e.positions[0].value_offset, 1);
        assert_eq!(e.positions[0].value_ordinal, 0);
        assert!(!e.positions[0].in_key);
        // 서로게이트 쌍은 한 글자로 센다.
        assert_eq!(e.positions[1].value_offset, 0);
        assert_ne!(e.positions[0].scalar_tag, e.positions[1].scalar_tag);
        assert_ne!(e.positions[0].path_tag, e.positions[1].path_tag);
    }

    #[test]
    fn escape_in_key_is_flagged_as_key() {
        let e = collect_unicode_escape_evidence(r#"{"\u0061":"x"}"#).unwrap();
        assert!(e.positions[0].in_key);
    }

    #[test]
    fn broken_or_ambiguous_json_with_escape_is_malformed() {
        for json in [r#"{"q":"\u2014"#, "{\"q\":\"\\u2014\n\"}", r#"{"a":"\u0041","a":"b"}"#, r#"{"q":"\ud800"}"#] {
            let e = collect_unsafe_unicode_escape_evidence(json).unwrap_or_else(|| panic!("증거 없음: {json}"));
            assert!(e.malformed, "입력: {json}");
            let mut call = ToolCall::default();
            assert!(capture_unicode_escape_evidence(&mut call, json));
            assert_eq!(call.escaped_non_ascii_arguments, Some(true));
        }
        // 이스케이프가 없으면 깨진 JSON도 여기서는 보지 않는다.
        assert!(collect_unsafe_unicode_escape_evidence(r#"{"q":"abc"#).is_none());
    }

    #[test]
    fn deep_nesting_beyond_the_cap_is_malformed() {
        let json = format!("{}\"\\u0041\"{}", "[".repeat(70), "]".repeat(70));
        assert!(collect_unicode_escape_evidence(&json).unwrap().malformed);
    }

    #[test]
    fn positions_are_capped_but_counted() {
        let body = "\\u0041".repeat(40);
        let e = collect_unicode_escape_evidence(&format!("{{\"q\":\"{body}\"}}")).unwrap();
        assert_eq!(e.positions.len(), MAX_UNICODE_ESCAPE_POSITIONS);
        assert_eq!(e.total_positions, 40);
        assert!(e.truncated);
    }
}

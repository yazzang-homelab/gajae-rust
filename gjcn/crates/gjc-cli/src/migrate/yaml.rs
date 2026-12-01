//! Bun `YAML.stringify(value)`(공백 인자 없음 = 한 줄 흐름 모양)의 포트.
//!
//! 원본 migrate가 스킬·서브에이전트 앞머리를 이 모양으로 쓴다(`{description: …,tools: [read,edit]}`).
//! 따옴표 판단(`string_needs_quotes`)·숫자 판단(`string_is_number`)·이스케이프는 Bun `src/runtime/api/YAMLObject.rs`를
//! UTF-16 단위 그대로 옮겼다. 객체 키 순서는 JS 객체 순서(정수 키 오름차순이 먼저)를 따른다.

use serde_json::{Map, Value};

/// Bun `YAML.stringify(value)`.
pub fn stringify(value: &Value) -> String {
    let mut out = String::new();
    emit(&mut out, value);
    out
}

fn emit(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&number(n)),
        Value::String(s) => append_string(out, s),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                emit(out, item);
            }
            out.push(']');
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (i, (k, v)) in js_key_order(map).into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                append_string(out, k);
                out.push_str(": ");
                emit(out, v);
            }
            out.push('}');
        }
    }
}

/// JS 객체 키 순서: 배열 색인 꼴(`0`..`2^32-2`, 앞 0 없음) 키가 오름차순으로 먼저, 나머지는 넣은 순서.
pub fn js_key_order(map: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut ints: Vec<(u32, &String, &Value)> = Vec::new();
    let mut rest = Vec::new();
    for (k, v) in map {
        match array_index(k) {
            Some(n) => ints.push((n, k, v)),
            None => rest.push((k, v)),
        }
    }
    ints.sort_by_key(|(n, _, _)| *n);
    ints.into_iter().map(|(_, k, v)| (k, v)).chain(rest).collect()
}

fn array_index(k: &str) -> Option<u32> {
    if k.is_empty() || (k.len() > 1 && k.starts_with('0')) || !k.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    k.parse::<u32>().ok().filter(|n| *n != u32::MAX)
}

/// Bun 숫자 출력: int32는 정수로, 그 밖은 JS `Number.prototype.toString` 모양.
fn number(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64()
        && i32::try_from(i).is_ok()
    {
        return i.to_string();
    }
    let f = n.as_f64().unwrap_or(0.0);
    if f == 0.0 {
        return if f.is_sign_negative() { "-0".into() } else { "+0".into() };
    }
    if f.fract() == 0.0 && f.abs() < 1e21 {
        return format!("{f:.0}");
    }
    if (1e-6..1e21).contains(&f.abs()) {
        return format!("{f}");
    }
    let s = format!("{f:e}");
    match s.split_once('e') {
        Some((m, e)) if !e.starts_with('-') => format!("{m}e+{e}"),
        _ => s,
    }
}

fn append_string(out: &mut String, s: &str) {
    let units: Vec<u16> = s.encode_utf16().collect();
    if !needs_quotes(&units) {
        out.push_str(s);
        return;
    }
    out.push('"');
    for c in s.chars() {
        match c as u32 {
            0x00 => out.push_str("\\0"),
            0x07 => out.push_str("\\a"),
            0x08 => out.push_str("\\b"),
            0x09 => out.push_str("\\t"),
            0x0a => out.push_str("\\n"),
            0x0b => out.push_str("\\v"),
            0x0c => out.push_str("\\f"),
            0x0d => out.push_str("\\r"),
            0x1b => out.push_str("\\e"),
            n @ (0x01..=0x1f | 0x7f) => out.push_str(&format!("\\x{n:02x}")),
            0x22 => out.push_str("\\\""),
            0x5c => out.push_str("\\\\"),
            0x85 => out.push_str("\\N"),
            0xa0 => out.push_str("\\_"),
            0x2028 => out.push_str("\\L"),
            0x2029 => out.push_str("\\P"),
            _ => out.push(c),
        }
    }
    out.push('"');
}

const KEYWORDS: [&str; 32] = [
    "true", "True", "TRUE", "false", "False", "FALSE", "yes", "Yes", "YES", "no", "No", "NO", "on", "On", "ON", "off", "Off", "OFF", "n", "N", "y", "Y", "null", "Null", "NULL", "~", ".inf", ".Inf", ".INF", ".nan", ".NaN", ".NAN",
];

fn is_break_after_marker(c: u16) -> bool {
    matches!(c, 0x20 | 0x09 | 0x0d | 0x0a | 0x5b | 0x5d | 0x7b | 0x7d | 0x2c)
}

/// Bun `string_needs_quotes`.
fn needs_quotes(s: &[u16]) -> bool {
    let Some(&last) = s.last() else { return true };
    if matches!(last, 0x20 | 0x09 | 0x0a | 0x0d | 0x3a) {
        return true;
    }
    if matches!(
        s[0],
        0x26 | 0x2a | 0x3f | 0x7c | 0x2d | 0x3c | 0x3e | 0x21 | 0x25 | 0x40 | 0x3a | 0x2c | 0x5b | 0x5d | 0x7b | 0x7d | 0x23 | 0x27 | 0x22 | 0x60 | 0x20 | 0x09 | 0x0a | 0x0d
    ) {
        return true;
    }
    if KEYWORDS.iter().any(|k| k.encode_utf16().eq(s.iter().copied())) {
        return true;
    }
    let len = s.len();
    let mut i = 0;
    while i < len {
        match s[i] {
            0x7b | 0x7d | 0x5b | 0x5d | 0x2c => return true,
            0x3a => {
                if i + 1 < len && matches!(s[i + 1], 0x20 | 0x09 | 0x0a | 0x0d) {
                    return true;
                }
            }
            0x23 | 0x60 | 0x27 => return true,
            c @ (0x2d | 0x2e) => {
                if i + 2 < len && s[i + 1] == c && s[i + 2] == c && (i + 3 >= len || is_break_after_marker(s[i + 3])) {
                    return true;
                }
                if i == 0 && is_number(s) {
                    return true;
                }
            }
            0x30..=0x39 | 0x2b => {
                if i == 0 && is_number(s) {
                    return true;
                }
            }
            0x00..=0x1f | 0x22 | 0x7f | 0x85 | 0xa0 | 0x2028 | 0x2029 => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

/// Bun `string_is_number`.
fn is_number(s: &[u16]) -> bool {
    let len = s.len();
    if len == 0 {
        return false;
    }
    let mut i = 0;
    if s[0] == 0x2b || s[0] == 0x2d {
        i = 1;
        if i >= len {
            return false;
        }
        if s[i] == 0x2e && is_inf_suffix(s, i) {
            return true;
        }
    }
    #[derive(PartialEq)]
    enum Base {
        Dec,
        Hex,
        Oct,
    }
    let mut base = Base::Dec;
    if i + 1 < len && s[i] == 0x30 {
        match s[i + 1] {
            0x78 | 0x58 => {
                base = Base::Hex;
                i += 2;
                if i >= len {
                    return false;
                }
            }
            0x6f | 0x4f => {
                base = Base::Oct;
                i += 2;
                if i >= len {
                    return false;
                }
            }
            _ => {}
        }
    }
    let mut saw_dot = false;
    let mut saw_exp = false;
    let mut saw_minus = false;
    while i < len {
        match s[i] {
            0x30..=0x39 => {}
            0x61..=0x64 | 0x66 | 0x41..=0x44 | 0x46 => {
                if base != Base::Hex {
                    return false;
                }
            }
            0x65 | 0x45 => {
                if base == Base::Dec {
                    if saw_exp {
                        return false;
                    }
                    saw_exp = true;
                }
            }
            0x2e => {
                if saw_dot || base != Base::Dec {
                    return false;
                }
                saw_dot = true;
            }
            0x2b => {
                if base == Base::Hex {
                    return false;
                }
            }
            0x2d => {
                if saw_minus {
                    return false;
                }
                saw_minus = true;
            }
            _ => return false,
        }
        i += 1;
    }
    true
}

fn is_inf_suffix(s: &[u16], i: usize) -> bool {
    if i + 4 > s.len() {
        return false;
    }
    let t = (s[i + 1], s[i + 2], s[i + 3]);
    t == (0x69, 0x6e, 0x66) || t == (0x49, 0x6e, 0x66) || t == (0x49, 0x4e, 0x46)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 기대값은 Bun 1.4.0 `YAML.stringify({k: s})` 실측.
    #[test]
    fn 따옴표_판단이_bun과_같다() {
        let cases: &[(&str, &str)] = &[
            ("Hello world", "Hello world"),
            ("a: b", "\"a: b\""),
            ("x:y", "x:y"),
            ("end:", "\"end:\""),
            ("it's", "\"it's\""),
            ("say \"hi\"", "\"say \\\"hi\\\"\""),
            ("-dash", "\"-dash\""),
            ("#hash", "\"#hash\""),
            ("a #b", "\"a #b\""),
            ("한글 설명", "한글 설명"),
            ("a\tb", "\"a\\tb\""),
            ("multi\nline", "\"multi\\nline\""),
            ("null", "\"null\""),
            ("yes", "\"yes\""),
            ("n", "\"n\""),
            ("1", "\"1\""),
            ("1.5", "\"1.5\""),
            ("-1", "\"-1\""),
            ("0x1f", "\"0x1f\""),
            ("1e5", "\"1e5\""),
            (".5", "\".5\""),
            ("+1", "\"+1\""),
            ("-.inf", "\"-.inf\""),
            ("1_000", "1_000"),
            ("0b101", "0b101"),
            ("12:30", "12:30"),
            ("2024-01-01", "2024-01-01"),
            ("inf", "inf"),
            ("NaN", "NaN"),
            ("", "\"\""),
            (" ", "\" \""),
            ("a b ", "\"a b \""),
            ("a...", "\"a...\""),
            ("a..b", "a..b"),
            ("a---b", "a---b"),
            ("a----", "\"a----\""),
            ("--a", "\"--a\""),
            ("1,000", "\"1,000\""),
            ("<<", "\"<<\""),
            ("=", "="),
            ("0.", "\"0.\""),
            ("\u{a0}", "\"\\_\""),
            ("a\u{2028}b", "\"a\\Lb\""),
            ("a\u{7f}b", "\"a\\x7fb\""),
            ("a\u{1}b", "\"a\\x01b\""),
            ("가\u{0}", "\"가\\0\""),
            // Bun 1.4.0은 앞 BOM을 따옴표로 감싸지 않는다(Bun 소스 최신판은 감싼다).
            ("\u{feff}a", "\u{feff}a"),
            ("a\u{3000}", "a\u{3000}"),
        ];
        for (input, want) in cases {
            assert_eq!(stringify(&json!(input)), *want, "{input:?}");
        }
    }

    /// `YAML_FUZZ=/tmp/yfuzz.json`(Bun 1.4.0으로 만든 `[입력, 출력]` 쌍, `#num:`은 숫자)이 있으면 전부 같은지 본다.
    #[test]
    fn bun_실측_말뭉치와_같다() {
        let Ok(path) = std::env::var("YAML_FUZZ") else { return };
        let pairs: Vec<(String, String)> = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let mut bad = Vec::new();
        for (input, want) in &pairs {
            let value = match input.strip_prefix("#num:") {
                Some(n) => serde_json::from_str::<Value>(n).unwrap_or_else(|_| json!(n.parse::<f64>().unwrap())),
                None => json!(input),
            };
            let got = stringify(&value);
            if &got != want {
                bad.push(format!("{input:?}: bun {want:?} / rust {got:?}"));
            }
        }
        assert!(bad.is_empty(), "{}/{} 다름:\n{}", bad.len(), pairs.len(), bad.iter().take(30).cloned().collect::<Vec<_>>().join("\n"));
    }

    #[test]
    fn 객체와_배열은_한_줄_흐름_모양이다() {
        let v = json!({"description": "multi\nline", "nested": {"a": 1, "b": [1, {"c": 2}]}, "empty": {}, "arr": [], "t": true, "n": null, "num": "123", "yes": "yes"});
        assert_eq!(stringify(&v), "{description: \"multi\\nline\",nested: {a: 1,b: [1,{c: 2}]},empty: {},arr: [],t: true,\"n\": null,num: \"123\",\"yes\": \"yes\"}");
        assert_eq!(stringify(&json!({"b": 1, "10": 2, "2": 3})), "{\"2\": 3,\"10\": 2,b: 1}");
    }
}

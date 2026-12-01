//! 스트리밍 중 부분 tool-call 인자 JSON 파싱(recon/02 §5.2).
//!
//! - `parse_streaming_json`: 델타마다 호출. 앞쪽 공백을 버리고, 빈 값이면 `{}`, 엄격 파싱을 먼저 시도하고
//!   실패하면 끊긴 꼬리를 정리해 닫은 뒤 다시 파싱한다. 어떤 경우에도 JSON 객체를 돌려준다.
//! - `is_complete_json`: 공백뿐이면 true(인자 없는 도구 호출 허용), 아니면 엄격 파싱 성공 여부.
//! - `finalize_tool_arguments`: 블록 종료 시 호출. 엄격 파싱이 실패하면 `incomplete` 사유를 돌려준다.

use serde_json::{Map, Value};

/// 종료된 도구 인자.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolArgs {
    pub arguments: Value,
    /// `Some("truncated" | "malformed")`이면 `incompleteArguments=true`로 표시해야 한다.
    pub incomplete: Option<&'static str>,
}

fn empty_object() -> Value {
    Value::Object(Map::new())
}

/// 짝 없는 UTF-16 서로게이트 이스케이프(`\ud800`)를 `\ufffd`로 바꾼 글. 바뀐 것이 없으면 `None`.
/// JS `JSON.parse`는 이런 글을 받아 짝 없는 서로게이트 문자열을 만들지만 `serde_json`은 거절한다. 원본에서는 완결된 JSON이고
/// 실행 거절은 이스케이프 증거(`collectUnsafeUnicodeEscapeEvidence`의 악성 증거)가 맡으므로, 완결 판정과 값은 이 글로 본다.
fn replace_lone_surrogates(t: &str) -> Option<String> {
    let b = t.as_bytes();
    let hex = |at: usize| -> Option<u32> { b.get(at..at + 4).filter(|h| h.iter().all(u8::is_ascii_hexdigit)).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u32::from_str_radix(h, 16).ok()) };
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut changed = false;
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'\\' {
            out.push(b[i]);
            i += 1;
            continue;
        }
        if b.get(i + 1) != Some(&b'u') {
            out.extend_from_slice(b.get(i..i + 2).unwrap_or(&b[i..]));
            i += 2;
            continue;
        }
        let Some(cp) = hex(i + 2) else {
            out.extend_from_slice(&b[i..i + 2]);
            i += 2;
            continue;
        };
        if (0xd800..=0xdbff).contains(&cp) && b.get(i + 6) == Some(&b'\\') && b.get(i + 7) == Some(&b'u') && hex(i + 8).is_some_and(|l| (0xdc00..=0xdfff).contains(&l)) {
            out.extend_from_slice(&b[i..i + 12]);
            i += 12;
        } else if (0xd800..=0xdfff).contains(&cp) {
            out.extend_from_slice(b"\\ufffd");
            changed = true;
            i += 6;
        } else {
            out.extend_from_slice(&b[i..i + 6]);
            i += 6;
        }
    }
    if changed { String::from_utf8(out).ok() } else { None }
}

/// 엄격 파싱. 실패하면 짝 없는 서로게이트만 바꿔 한 번 더 본다(JS `JSON.parse`와 같은 완결 판정).
fn parse_js(t: &str) -> Result<Value, serde_json::Error> {
    serde_json::from_str::<Value>(t).or_else(|e| match replace_lone_surrogates(t) {
        Some(fixed) => serde_json::from_str::<Value>(&fixed),
        None => Err(e),
    })
}

pub fn is_complete_json(text: &str) -> bool {
    let t = text.trim();
    t.is_empty() || parse_js(t).is_ok()
}

pub fn parse_streaming_json(partial: &str) -> Value {
    let t = partial.trim_start();
    if t.trim().is_empty() {
        return empty_object();
    }
    if let Ok(v) = parse_js(t) {
        return if v.is_object() { v } else { empty_object() };
    }
    match repair_partial(t) {
        Some(v) if v.is_object() => v,
        _ => empty_object(),
    }
}

/// 원본 `parseStreamingJson` 그대로: 객체로 바꾸지 않고 파싱한 값을 돌려준다(엄격 파싱 → 끊긴 꼬리 복구 → 실패면 `{}`).
/// 원본 Anthropic 디코더는 이 값을 그대로 `arguments`에 두고, 블록이 끝날 때 객체가 아니면 턴을 실패시킨다.
pub fn parse_streaming_value(partial: &str) -> Value {
    let t = partial.trim_start();
    if t.trim().is_empty() {
        return empty_object();
    }
    if let Ok(v) = parse_js(t) {
        return v;
    }
    match repair_partial(t) {
        Some(Value::Null) | None => empty_object(),
        Some(v) => v,
    }
}

pub fn finalize_tool_arguments(partial: &str) -> ToolArgs {
    let t = partial.trim();
    if t.is_empty() {
        return ToolArgs { arguments: empty_object(), incomplete: None };
    }
    match parse_js(t) {
        Ok(v @ Value::Object(_)) => ToolArgs { arguments: v, incomplete: None },
        Ok(_) => ToolArgs { arguments: empty_object(), incomplete: Some("malformed") },
        Err(_) => {
            if let Ok(v @ Value::Object(_)) = serde_json::from_str::<Value>(&escape_control_chars(t)) {
                return ToolArgs { arguments: v, incomplete: None };
            }
            ToolArgs { arguments: parse_streaming_json(t), incomplete: Some("truncated") }
        }
    }
}

enum StrEnd {
    Closed(usize),
    /// 문자열이 끝나지 않음. `cut`은 끝에 걸친 불완전 이스케이프가 시작하는 위치(없으면 입력 길이).
    Open { cut: usize },
}

fn scan_string(b: &[u8], start: usize) -> StrEnd {
    let mut j = start + 1;
    loop {
        match b.get(j) {
            None => return StrEnd::Open { cut: b.len() },
            Some(b'"') => return StrEnd::Closed(j + 1),
            Some(b'\\') => match b.get(j + 1) {
                None => return StrEnd::Open { cut: j },
                Some(b'u') => {
                    if j + 6 > b.len() {
                        return StrEnd::Open { cut: j };
                    }
                    j += 6;
                }
                Some(_) => j += 2,
            },
            Some(_) => j += 1,
        }
    }
}

fn is_delim(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | b',' | b']' | b'}' | b':')
}

/// 끊긴 JSON을 "마지막으로 완결된 값"까지 잘라 열린 괄호를 닫아 파싱한다.
fn repair_partial(t: &str) -> Option<Value> {
    let attempt = |text: &str| repair_once(text);
    attempt(t).or_else(|| {
        let escaped = escape_control_chars(t);
        if escaped.len() == t.len() { None } else { attempt(&escaped) }
    })
}

fn repair_once(t: &str) -> Option<Value> {
    let b = t.as_bytes();
    // (여는 괄호, 객체에서 키를 기다리는 중인가)
    let mut stack: Vec<(u8, bool)> = Vec::new();
    let mut safe_len = 0usize;
    let mut tail: Option<(usize, &'static str)> = None;
    let mut i = 0usize;
    while i < b.len() {
        let Some(&c) = b.get(i) else { break };
        match c {
            b' ' | b'\t' | b'\n' | b'\r' | b':' => i += 1,
            b'"' => {
                let is_key = matches!(stack.last(), Some((b'{', true)));
                match scan_string(b, i) {
                    StrEnd::Closed(end) => {
                        if is_key {
                            if let Some(top) = stack.last_mut() {
                                top.1 = false;
                            }
                        } else {
                            safe_len = end;
                        }
                        i = end;
                    }
                    StrEnd::Open { cut } => {
                        if !is_key {
                            tail = Some((cut, "\""));
                        }
                        i = b.len();
                    }
                }
            }
            b',' => {
                if let Some(top) = stack.last_mut()
                    && top.0 == b'{' {
                        top.1 = true;
                    }
                i += 1;
            }
            b'{' => {
                stack.push((b'{', true));
                i += 1;
                safe_len = i;
            }
            b'[' => {
                stack.push((b'[', false));
                i += 1;
                safe_len = i;
            }
            b'}' | b']' => {
                stack.pop();
                i += 1;
                safe_len = i;
            }
            _ => {
                let start = i;
                while i < b.len() && !b.get(i).is_some_and(|&x| is_delim(x)) {
                    i += 1;
                }
                if i < b.len() {
                    safe_len = i;
                } else {
                    let tok = t.get(start..)?;
                    if serde_json::from_str::<Value>(tok).is_ok() {
                        safe_len = i;
                    } else {
                        let trimmed = tok.trim_end_matches(['-', '+', '.', 'e', 'E']);
                        let numeric = trimmed.bytes().all(|x| x.is_ascii_digit() || x == b'-');
                        if !trimmed.is_empty() && numeric && serde_json::from_str::<Value>(trimmed).is_ok() {
                            safe_len = start + trimmed.len();
                        }
                    }
                }
            }
        }
    }
    let (end, suffix) = tail.unwrap_or((safe_len, ""));
    let mut s = String::with_capacity(end + 8);
    s.push_str(t.get(..end)?);
    s.push_str(suffix);
    for (open, _) in stack.iter().rev() {
        s.push(if *open == b'{' { '}' } else { ']' });
    }
    serde_json::from_str(&s).ok()
}

/// 문자열 리터럴 안의 제어 문자를 이스케이프한다(`repairJson`의 일부).
fn escape_control_chars(t: &str) -> String {
    let mut out = String::with_capacity(t.len() + 8);
    let mut in_str = false;
    let mut esc = false;
    for ch in t.chars() {
        if in_str {
            if esc {
                esc = false;
                out.push(ch);
                continue;
            }
            match ch {
                '\\' => {
                    esc = true;
                    out.push(ch);
                }
                '"' => {
                    in_str = false;
                    out.push(ch);
                }
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push(c),
            }
        } else {
            if ch == '"' {
                in_str = true;
            }
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 짝_없는_서로게이트_이스케이프는_js처럼_완결된_json이다() {
        let raw = r#"{"command":"echo \ud800","ok":"\ud83d\ude00","esc":"\\ud800"}"#;
        assert!(is_complete_json(raw));
        let ta = finalize_tool_arguments(raw);
        assert_eq!(ta.incomplete, None);
        assert_eq!(ta.arguments, json!({"command": "echo \u{fffd}", "ok": "😀", "esc": "\\ud800"}));
        // 짝이 맞거나 이스케이프된 역슬래시 뒤의 글은 건드리지 않는다.
        assert_eq!(replace_lone_surrogates(r#""\ud83d\ude00 \\ud800""#), None);
        // 정말 끊긴 글은 여전히 끊긴 것이다.
        assert_eq!(finalize_tool_arguments(r#"{"command":"echo \ud800"#).incomplete, Some("truncated"));
    }

    #[test]
    fn empty_and_whitespace_are_empty_object() {
        assert_eq!(parse_streaming_json(""), json!({}));
        assert_eq!(parse_streaming_json("  \n"), json!({}));
        assert!(is_complete_json(""));
        assert!(is_complete_json(" {\"a\":1} "));
        assert!(!is_complete_json("{\"a\":"));
    }

    #[test]
    fn partial_prefixes_recover_completed_parts() {
        let cases: &[(&str, Value)] = &[
            ("{", json!({})),
            ("{\"pa", json!({})),
            ("{\"path\"", json!({})),
            ("{\"path\":", json!({})),
            ("{\"path\":\"a.t", json!({"path": "a.t"})),
            ("{\"path\":\"a.ts\"", json!({"path": "a.ts"})),
            ("{\"path\":\"a.ts\",", json!({"path": "a.ts"})),
            ("{\"path\":\"a.ts\",\"n", json!({"path": "a.ts"})),
            ("{\"n\":12", json!({"n": 12})),
            ("{\"n\":-", json!({})),
            ("{\"n\":1.", json!({"n": 1})),
            ("{\"b\":tru", json!({})),
            ("{\"b\":true", json!({"b": true})),
            ("{\"a\":[1,2", json!({"a": [1, 2]})),
            ("{\"a\":[1,{\"x\":\"y", json!({"a": [1, {"x": "y"}]})),
            ("{\"s\":\"line\\", json!({"s": "line"})),
            ("{\"s\":\"\\u00", json!({"s": ""})),
            ("{\"s\":\"한글", json!({"s": "한글"})),
        ];
        for (input, want) in cases {
            assert_eq!(&parse_streaming_json(input), want, "입력: {input}");
        }
    }

    #[test]
    fn every_prefix_of_a_document_parses_to_an_object() {
        let doc = r#"{"a":"x\ny","b":[1,2.5,{"c":null}],"d":{"e":true},"f":"끝"}"#;
        for (i, _) in doc.char_indices() {
            let v = parse_streaming_json(&doc[..i]);
            assert!(v.is_object(), "접두 {i}: {v}");
        }
        assert_eq!(parse_streaming_json(doc), serde_json::from_str::<Value>(doc).unwrap());
    }

    #[test]
    fn raw_control_characters_in_strings_are_repaired() {
        let v = parse_streaming_json("{\"t\":\"a\nb");
        assert_eq!(v, json!({"t": "a\nb"}));
        let f = finalize_tool_arguments("{\"t\":\"a\nb\"}");
        assert_eq!(f, ToolArgs { arguments: json!({"t": "a\nb"}), incomplete: None });
    }

    #[test]
    fn finalize_flags_incomplete() {
        assert_eq!(finalize_tool_arguments("  ").incomplete, None);
        assert_eq!(finalize_tool_arguments("{\"a\":1}").arguments, json!({"a": 1}));
        let t = finalize_tool_arguments("{\"a\":1,\"b\":\"x");
        assert_eq!(t.incomplete, Some("truncated"));
        assert_eq!(t.arguments, json!({"a": 1, "b": "x"}));
        let m = finalize_tool_arguments("[1,2]");
        assert_eq!(m.incomplete, Some("malformed"));
        assert_eq!(m.arguments, json!({}));
    }
}

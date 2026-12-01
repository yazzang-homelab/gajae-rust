//! 표시 전용 필드의 `\uXXXX` 이스케이프 예외(원본 `agent-loop.ts`의 `isDisplaySafeEscapedArguments`·
//! `isDisplaySafeRawEscapeEvidence`·`allEscapedToolCallsDisplaySafe`).
//!
//! 도구가 사용자에게 글로만 보이는 인자 필드(`displaySafeEscapedArgFields`)를 밝혔고, 디코드한 인자의 비ASCII 글자가 모두 그 필드 안에 있으며,
//! 원문 이스케이프 자리마다 그 필드 안의 같은 자리에 같은 비ASCII 글자가 있을 때만 예외다. 16진 한 칸이 틀려도 화면 글만 바뀌므로
//! 재샘플·거절 대신 경고 한 번으로 실행한다. 증거가 없거나 망가졌거나 키·ASCII·다른 경로에 떨어지면 닫힌 쪽(거절)으로 간다.

use std::collections::{HashMap, HashSet};

use gjc_core::{ToolCall, UnicodeEscapeEvidence};
use serde_json::Value;

/// 증거 자리 수 상한(원본 `positions.length > 32`).
const MAX_POSITIONS: usize = 32;

fn is_display_path(fields: &[&str], path: &[String]) -> bool {
    fields.iter().any(|field| {
        let segments: Vec<&str> = field.split('.').collect();
        segments.len() <= path.len() && segments.iter().zip(path).all(|(a, b)| *a == b.as_str())
    })
}

/// 원본 `isDisplaySafeEscapedArguments`: 비ASCII 글자가 모두 표시 필드 안에 있는가. 키의 비ASCII는 언제나 안 된다.
pub(crate) fn display_safe_arguments(fields: &[&str], args: &Value) -> bool {
    fn walk(fields: &[&str], node: &Value, path: &mut Vec<String>) -> bool {
        match node {
            Value::String(s) => s.is_ascii() || is_display_path(fields, path),
            Value::Array(items) => items.iter().all(|item| walk(fields, item, path)),
            Value::Object(map) => map.iter().all(|(key, value)| {
                if !key.is_ascii() {
                    return false;
                }
                path.push(key.clone());
                let ok = walk(fields, value, path);
                path.pop();
                ok
            }),
            _ => true,
        }
    }
    !fields.is_empty() && walk(fields, args, &mut Vec::new())
}

/// 원본 `isDisplaySafeRawEscapeEvidence`: 원문 이스케이프 자리를 디코드된 표시 글과 하나하나 맞춘다.
pub(crate) fn display_safe_evidence(fields: &[&str], args: &Value, evidence: Option<&UnicodeEscapeEvidence>) -> bool {
    let Some(evidence) = evidence else { return false };
    if fields.is_empty() || evidence.malformed || evidence.truncated || evidence.positions.is_empty() || evidence.positions.len() > MAX_POSITIONS {
        return false;
    }
    // (경로 태그, 순번) → (UTF-16 오프셋 → 글자 태그)
    let mut allowed: HashMap<(u64, usize), HashMap<usize, u64>> = HashMap::new();
    let mut ordinals: HashMap<u64, usize> = HashMap::new();
    fn walk(fields: &[&str], node: &Value, path: &mut Vec<String>, allowed: &mut HashMap<(u64, usize), HashMap<usize, u64>>, ordinals: &mut HashMap<u64, usize>) {
        match node {
            Value::String(s) => {
                if !is_display_path(fields, path) {
                    return;
                }
                let tag = gjc_ai::unicode_escape::path_tag(path);
                let slot = ordinals.entry(tag).or_insert(0);
                let ordinal = *slot;
                *slot += 1;
                let mut offsets = HashMap::new();
                let mut offset = 0usize;
                for ch in s.chars() {
                    if u32::from(ch) >= 0x80 {
                        offsets.insert(offset, gjc_ai::unicode_escape::scalar_tag(u32::from(ch)));
                    }
                    offset += ch.len_utf16();
                }
                allowed.insert((tag, ordinal), offsets);
            }
            Value::Array(items) => items.iter().for_each(|item| walk(fields, item, path, allowed, ordinals)),
            Value::Object(map) => {
                for (key, value) in map {
                    path.push(key.clone());
                    walk(fields, value, path, allowed, ordinals);
                    path.pop();
                }
            }
            _ => {}
        }
    }
    walk(fields, args, &mut Vec::new(), &mut allowed, &mut ordinals);

    let mut matched: HashSet<(u64, usize, usize)> = HashSet::new();
    let mut previous: Option<usize> = None;
    for position in &evidence.positions {
        if position.in_key || previous.is_some_and(|p| position.offset <= p) {
            return false;
        }
        previous = Some(position.offset);
        // 이스케이프마다 표시 글 안 바로 그 자리의 비ASCII 글자와 맞아야 한다: ASCII에 떨어졌거나(16진 한 칸이 바뀐 비ASCII일 수 있다)
        // 실행에 쓰이는 필드거나 자리가 어긋나면 닫힌 쪽으로 간다.
        let Some(offsets) = allowed.get(&(position.path_tag, position.value_ordinal)) else { return false };
        if offsets.get(&position.value_offset) != Some(&position.scalar_tag) || !matched.insert((position.path_tag, position.value_ordinal, position.value_offset)) {
            return false;
        }
    }
    true
}

/// 한 호출이 표시 전용 예외에 드는가(두 검사 모두).
pub(crate) fn call_display_safe(fields: &[&str], args: &Value, call: &ToolCall) -> bool {
    display_safe_arguments(fields, args) && display_safe_evidence(fields, args, call.escaped_unicode_argument_evidence.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const FIELDS: &[&str] = &["questions.question", "questions.options.label"];

    fn call(raw: &str) -> ToolCall {
        // 0.20.0의 공급자는 망가진 증거만 붙인다(`collectUnsafeUnicodeEscapeEvidence`). 표시 전용 판정은 모의 공급자처럼 온전한 증거를 직접 붙여 본다.
        let evidence = gjc_ai::unicode_escape::collect_unicode_escape_evidence(raw);
        ToolCall { id: "c".into(), name: "ask".into(), arguments: serde_json::from_str(raw).unwrap(), escaped_non_ascii_arguments: Some(true), escaped_unicode_argument_evidence: evidence, ..Default::default() }
    }

    #[test]
    fn 표시_필드의_이스케이프만_예외이고_실행_필드나_키는_닫힌다() {
        let ok = call(r#"{"questions":[{"id":"q","question":"\uBB34\uC5C7","options":[{"label":"\uC608"}]}]}"#);
        assert!(call_display_safe(FIELDS, &ok.arguments, &ok));
        // 실행에 쓰이는 id에 비ASCII가 있으면 안 된다.
        let id = call(r#"{"questions":[{"id":"\uBB34","question":"q","options":[]}]}"#);
        assert!(!call_display_safe(FIELDS, &id.arguments, &id));
        // ASCII에 떨어진 이스케이프(\u0041)는 한 칸 바뀐 비ASCII일 수 있다.
        let ascii = call(r#"{"questions":[{"id":"q","question":"\u0041\uBB34","options":[]}]}"#);
        assert!(!call_display_safe(FIELDS, &ascii.arguments, &ascii));
        // 표시 필드를 밝히지 않은 도구는 늘 닫힌다.
        assert!(!call_display_safe(&[], &ok.arguments, &ok));
        // 증거가 없으면 닫힌다.
        assert!(!display_safe_evidence(FIELDS, &ok.arguments, None));
        // 표시 필드 밖의 문자 그대로인 비ASCII도 예외를 깬다.
        assert!(!display_safe_arguments(FIELDS, &json!({"questions": [{"id": "가", "question": "나"}]})));
    }
}

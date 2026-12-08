//! JSON 문자열 리터럴 안의 짝 없는 UTF-16 서로게이트 이스케이프(`\uD800`–`\uDFFF`)를 `\ufffd`로 바꾼다.
//!
//! 원본 `crates/gjc-sdk/src/server.rs` `replace_lone_surrogate_escapes`(#7867)와 바이트 길이를 보존하는 1:1 동등 구현이다.

/// JSON 문자열 리터럴 안의 짝 없는 `\uD800`–`\uDFFF` 이스케이프를 `\ufffd`로 바꾼다.
///
/// 올바른 서로게이트 쌍(`\uD800`–`\uDBFF` + `\uDC00`–`\uDFFF`)과 이스케이프된 역슬래시(`\\ud83e`)는 건드리지 않으며,
/// 4바이트 ASCII 16진수 4자를 `fffd` 4자로 교체하므로 바이트 길이가 변하지 않는다.
#[must_use]
pub fn replace_lone_surrogate_escapes(json: String) -> String {
    fn hex_escape(bytes: &[u8], at: usize) -> Option<u16> {
        bytes.get(at..at + 4)?.iter().try_fold(0u16, |unit, digit| {
            let value = char::from(*digit).to_digit(16)?;
            Some((unit << 4) | value as u16)
        })
    }

    let bytes = json.as_bytes();
    let mut lone = Vec::new();
    let mut in_string = false;
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        match byte {
            b'"' => {
                in_string = !in_string;
                index += 1;
            }
            b'\\' if in_string => {
                if bytes.get(index + 1) != Some(&b'u') {
                    index = index.saturating_add(2);
                    continue;
                }
                let Some(unit) = hex_escape(bytes, index + 2) else {
                    index = index.saturating_add(2);
                    continue;
                };
                if (0xd800..=0xdbff).contains(&unit)
                    && bytes.get(index + 6..index + 8) == Some(b"\\u".as_slice())
                    && hex_escape(bytes, index + 8).is_some_and(|low| (0xdc00..=0xdfff).contains(&low))
                {
                    index = index.saturating_add(12);
                    continue;
                }
                if (0xd800..=0xdfff).contains(&unit) {
                    lone.push(index + 2);
                }
                index = index.saturating_add(6);
            }
            _ => index += 1,
        }
    }
    if lone.is_empty() {
        return json;
    }
    let mut out = json.into_bytes();
    for at in lone {
        if let Some(slot) = out.get_mut(at..at + 4) {
            slot.copy_from_slice(b"fffd");
        }
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn lone_surrogate_escapes_become_replacement_without_changing_length() {
        let json = r#"{"type":"event","text":"한글 \ud83e","low":"\uDD9E!","pair":"\ud83e\udd9e","literal":"\\ud83e","key\ud800":1}"#;
        let normalized = replace_lone_surrogate_escapes(json.to_owned());
        assert_eq!(normalized.len(), json.len());
        assert_eq!(
            normalized,
            r#"{"type":"event","text":"한글 \ufffd","low":"\ufffd!","pair":"\ud83e\udd9e","literal":"\\ud83e","key\ufffd":1}"#
        );
        let value: Value = serde_json::from_str(&normalized).unwrap();
        assert_eq!(value["text"], "한글 \u{fffd}");
        assert_eq!(value["low"], "\u{fffd}!");
        assert_eq!(value["pair"], "\u{1f99e}");
        assert_eq!(value["literal"], "\\ud83e");
        let clean = r#"{"type":"event","text":"한글 \ud83e\udd9e"}"#;
        assert_eq!(replace_lone_surrogate_escapes(clean.to_owned()), clean);
    }

    #[test]
    fn handles_truncated_escape_and_multibyte_progress_frame() {
        let truncated = r#"{"a":"\u12"}"#;
        assert_eq!(replace_lone_surrogate_escapes(truncated.to_owned()), truncated);
        let text = "한국어 응답 ".repeat(500);
        let frame = format!(r#"{{"type":"event","kind":"message_update","payload":{{"text":"{text}\ud83e"}}}}"#);
        let fixed = replace_lone_surrogate_escapes(frame.clone());
        assert_eq!(fixed.len(), frame.len());
        let parsed: Value = serde_json::from_str(&fixed).unwrap();
        assert_eq!(parsed["payload"]["text"], format!("{text}\u{fffd}"));
    }
}

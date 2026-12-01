//! 모델 캐시가 쓰는 JS 호환 직렬화와 해시. 원본 `model-manager.ts`의 `JSON.stringify`·`Bun.hash`·`sanitizeModelDisplayName`.
//!
//! `models.db`의 `models` 열(JSON 문자열)과 `static_fingerprint`(`Bun.hash(JSON.stringify(models)).toString(36)`)는 원본과
//! 같은 바이트여야 두 실행 파일이 서로의 캐시를 신선도·지문까지 같게 읽는다. 그래서 숫자 표기(정수값 실수는 소수점 없이)와
//! 키 순서(삽입 순서)를 JS와 맞춘다.

use serde_json::{Map, Value};

/// 원본 `Model` 객체(키 삽입 순서 유지).
pub type ModelObj = Map<String, Value>;

/// JS `JSON.stringify(value)`와 같은 문자열. 값이 `Null`인 객체 속성은 JS의 `undefined`처럼 빠진다(모델 필드에 진짜 `null`은 없다).
pub fn js_stringify(v: &Value) -> String {
    let mut out = String::new();
    write_value(v, &mut out);
    out
}

fn write_value(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&js_number(n)),
        Value::String(s) => out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())),
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(x, out);
            }
            out.push(']');
        }
        Value::Object(m) => {
            out.push('{');
            let mut first = true;
            for (k, x) in m {
                if x.is_null() {
                    continue;
                }
                if !first {
                    out.push(',');
                }
                first = false;
                out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".into()));
                out.push(':');
                write_value(x, out);
            }
            out.push('}');
        }
    }
}

/// JS `Number.prototype.toString`: 정수값은 소수점 없이, 아니면 가장 짧은 왕복 표기.
fn js_number(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        return i.to_string();
    }
    if let Some(u) = n.as_u64() {
        return u.to_string();
    }
    let f = n.as_f64().unwrap_or(0.0);
    if f.fract() == 0.0 && f.abs() < 1e21 {
        return format!("{f:.0}");
    }
    let abs = f.abs();
    if (1e-6..1e21).contains(&abs) {
        return format!("{f}");
    }
    // 아주 작거나 큰 수는 JS가 지수 표기를 쓴다(`1e-7`, `1.5e+21`).
    let s = format!("{f:e}");
    match s.split_once('e') {
        Some((m, e)) if !e.starts_with('-') => format!("{m}e+{e}"),
        _ => s,
    }
}

/// 정수값 실수를 JSON 숫자로(JS의 `3`은 `3`으로 보이게 i64로 만든다).
pub fn num(f: f64) -> Value {
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 9.0e15 {
        Value::from(f as i64)
    } else {
        serde_json::Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null)
    }
}

/// 원본 `fingerprintStatic`: 빈 목록은 `"empty"`, 아니면 `Bun.hash(JSON.stringify(models)).toString(36)`.
pub fn fingerprint_static(models: &[ModelObj]) -> String {
    if models.is_empty() {
        return "empty".into();
    }
    let json = js_stringify(&Value::Array(models.iter().map(|m| Value::Object(m.clone())).collect()));
    gjc_ai::common::short_hash(&json)
}

/// JS `\s`·`String.prototype.trim`이 공백으로 보는 문자(Rust `is_whitespace`와 U+0085·U+FEFF가 다르다).
pub fn is_js_space(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{0b}' | '\u{0c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

/// 원본 `sanitizeText`(utils): ANSI 이스케이프 시퀀스를 걷어 내고 `\t`·`\n` 밖의 제어 문자(C0·DEL·C1)를 지운다.
/// ANSI는 CSI(`ESC [ … 종결자`)와 두 글자 이스케이프만 걷는다(`Bun.stripANSI`의 OSC 등 드문 갈래는 다루지 않는다).
pub fn sanitize_text(text: &str) -> String {
    let is_control = |c: char| matches!(c as u32, 0..=8 | 0x0b..=0x1f | 0x7f..=0x9f);
    if !text.chars().any(is_control) {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\u{1b}' {
            i += 1;
            if i < chars.len() && chars[i] == '[' {
                i += 1;
                while i < chars.len() && !('\u{40}'..='\u{7e}').contains(&chars[i]) {
                    i += 1;
                }
                i += 1;
            } else if i < chars.len() {
                i += 1;
            }
            continue;
        }
        if !is_control(c) {
            out.push(c);
        }
        i += 1;
    }
    out
}

const MODEL_DISPLAY_NAME_MAX_LENGTH: usize = 200;

fn collapse(text: &str) -> String {
    let mut out = String::new();
    let mut in_space = false;
    for c in sanitize_text(text).chars() {
        if is_js_space(c) {
            if !in_space {
                out.push(' ');
            }
            in_space = true;
        } else {
            out.push(c);
            in_space = false;
        }
    }
    let trimmed = out.trim_matches(is_js_space);
    // `slice(0, 200)`은 UTF-16 코드 유닛 기준이다.
    let mut units = 0;
    let mut end = trimmed.len();
    for (i, c) in trimmed.char_indices() {
        units += c.len_utf16();
        if units > MODEL_DISPLAY_NAME_MAX_LENGTH {
            end = i;
            break;
        }
    }
    trimmed[..end].to_string()
}

/// 원본 `sanitizeModelDisplayName`.
pub fn sanitize_model_display_name(name: &str, model_id: &str) -> String {
    let n = collapse(name);
    if !n.is_empty() {
        return n;
    }
    let id = collapse(model_id);
    if id.is_empty() { "Unnamed model".into() } else { id }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wyhash는_bun_hash와_같다() {
        // `Bun.hash(s)` 실측값(s는 길이 n의 `a + (i*7)%26` 문자열).
        let vectors: [(usize, u64); 12] = [
            (0, 290873116282709081),
            (1, 2941419223392617777),
            (3, 13521914051901988139),
            (16, 11068235027241737173),
            (17, 13391691295134139548),
            (47, 5332885638900562254),
            (48, 16826105463761020807),
            (49, 4779447401259918330),
            (96, 9640511223971876246),
            (97, 9032436538399999214),
            (200, 17893928201277086885),
            (500, 9279724711803082363),
        ];
        for (n, want) in vectors {
            let s: Vec<u8> = (0..n).map(|i| 97 + ((i * 7) % 26) as u8).collect();
            assert_eq!(gjc_ai::common::wyhash(0, &s), want, "길이 {n}");
        }
        assert_eq!(gjc_ai::common::wyhash(0, "한글".as_bytes()), 13555418061580154473);
        assert_eq!(gjc_ai::common::short_hash("abc"), "1g45uqqks6lu");
    }

    #[test]
    fn js_직렬화는_정수값_실수를_정수로_쓰고_null_속성을_뺀다() {
        let v: Value = serde_json::json!({"a": 3.0, "b": 0.3, "c": [1, 2.5], "d": null, "e": "x\n"});
        let mut m = v.as_object().unwrap().clone();
        m.insert("a".into(), num(3.0));
        assert_eq!(js_stringify(&Value::Object(m)), r#"{"a":3,"b":0.3,"c":[1,2.5],"e":"x\n"}"#);
        assert_eq!(js_stringify(&num(0.000001)), "0.000001");
        assert_eq!(js_stringify(&Value::from(1e-7)), "1e-7");
    }

    #[test]
    fn 표시_이름은_공백을_접고_200자로_자른다() {
        assert_eq!(sanitize_model_display_name("  a \u{a0}\t b\x07 ", "id"), "a b");
        assert_eq!(sanitize_model_display_name("\x07", "id"), "id");
        assert_eq!(sanitize_model_display_name("", " "), "Unnamed model");
        assert_eq!(sanitize_model_display_name(&"x".repeat(300), "id").len(), 200);
    }
}

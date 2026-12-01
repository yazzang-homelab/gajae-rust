//! 공개 응답 정리와 정규 JSON. 원본 `server.ts` `canonicalJson`(1400-1408), `sensitivePublicField`·`boundedPublicValue`·`boundedPublicResponse`(1410-1477),
//! `boundSummary`(1887-1893).

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::errors::{PUBLIC_ERROR_MESSAGES, public_message};

/// 원본 `COORDINATOR_IDEMPOTENCY_RESPONSE_BYTE_CAP`.
pub const RESPONSE_BYTE_CAP: i64 = 64 * 1024;
const STRING_BYTE_CAP: i64 = 8 * 1024;

pub fn sha256_hex(text: &str) -> String {
    Digest::finalize(Sha256::new().chain_update(text.as_bytes())).iter().map(|b| format!("{b:02x}")).collect()
}

/// `Buffer.byteLength(JSON.stringify(value))`.
pub fn stringify_len(value: &Value) -> usize {
    gjc_sdk_state::js::js_json(value, None).len()
}

/// 원본 `canonicalJson`: 키를 정렬해 `JSON.stringify`로 잇는다. 값이 `undefined`이면(여기서는 `None`) 글자 그대로 `undefined`가 들어간다.
pub fn canonical_json(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_string(),
        Some(Value::Array(items)) => format!("[{}]", items.iter().map(|item| canonical_json(Some(item))).collect::<Vec<_>>().join(",")),
        Some(Value::Object(map)) => canonical_object(map.iter().map(|(k, v)| (k.as_str(), Some(v)))),
        Some(other) => gjc_sdk_state::js::js_json(other, None),
    }
}

/// 키는 있으나 값이 `undefined`일 수 있는 객체(`None`)의 정규 JSON. 키는 UTF-16 순서가 아니라 글자 순서로 정렬한다(키가 ASCII인 곳에서만 쓴다).
pub fn canonical_object<'a>(entries: impl Iterator<Item = (&'a str, Option<&'a Value>)>) -> String {
    let mut sorted: Vec<_> = entries.collect();
    sorted.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
    let body: Vec<String> = sorted.into_iter().map(|(key, value)| format!("{}:{}", gjc_sdk_state::js::js_json(&json!(key), None), canonical_json(value))).collect();
    format!("{{{}}}", body.join(","))
}

fn sensitive_field(key: &str) -> bool {
    let lower = key.to_lowercase();
    matches!(lower.as_str(), "token" | "secret" | "credential" | "credentials" | "authorization" | "password" | "apikey" | "api_key" | "api-key" | "endpoint" | "url" | "uri")
}

/// 원본 `boundedPublicValue`. 숫자는 8·24바이트, 문자열은 바이트로 센다. `undefined`는 호출부가 `Null`로 넘긴다.
pub fn bounded_public_value(value: &Value, remaining: &mut i64, depth: usize) -> Value {
    if depth > 12 || *remaining <= 0 {
        return json!("[truncated]");
    }
    match value {
        Value::Null | Value::Bool(_) => {
            *remaining -= 8;
            value.clone()
        }
        Value::Number(n) => {
            *remaining -= 24;
            if n.as_f64().is_some_and(f64::is_finite) { value.clone() } else { Value::Null }
        }
        Value::String(text) => {
            let cap = (*remaining).clamp(0, STRING_BYTE_CAP) as usize;
            let mut end = text.len();
            if end > cap {
                end = cap;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
            }
            *remaining -= end as i64;
            if end == text.len() { json!(text) } else { json!(format!("{}[truncated]", &text[..end])) }
        }
        Value::Array(items) => {
            let mut out: Vec<Value> = items.iter().take(128).map(|item| bounded_public_value(item, remaining, depth + 1)).collect();
            if items.len() > 128 {
                out.push(json!("[truncated]"));
            }
            Value::Array(out)
        }
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, field) in map.iter().take(128) {
                if key == "error" && !field.is_null() {
                    let object = field.as_object();
                    let raw_code = object.and_then(|o| o.get("code")).and_then(Value::as_str);
                    let code = raw_code.filter(|c| PUBLIC_ERROR_MESSAGES.iter().any(|(known, _)| known == c)).unwrap_or("unavailable");
                    let diagnostic = object.and_then(|o| o.get("diagnostic")).and_then(Value::as_str).map(|d| bounded_public_value(&json!(d), remaining, depth + 1));
                    let raw_message = object.and_then(|o| o.get("message")).and_then(Value::as_str);
                    let message = match (code, raw_message, &diagnostic) {
                        ("spawn_failed", Some(raw), Some(_)) => bounded_public_value(&json!(raw), remaining, depth + 1),
                        _ => json!(public_message(code)),
                    };
                    let mut error = Map::new();
                    error.insert("code".into(), json!(code));
                    error.insert("message".into(), message);
                    if let Some(diagnostic) = diagnostic {
                        error.insert("diagnostic".into(), diagnostic);
                    }
                    out.insert(key.clone(), Value::Object(error));
                } else if sensitive_field(key) {
                    out.insert(key.clone(), json!("[redacted]"));
                } else {
                    out.insert(key.clone(), bounded_public_value(field, remaining, depth + 1));
                }
            }
            if map.len() > 128 {
                out.insert("truncated".into(), json!(true));
            }
            Value::Object(out)
        }
    }
}

/// 원본 `boundedPublicResponse`.
pub fn bounded_public_response(response: &Value) -> Value {
    let mut remaining = RESPONSE_BYTE_CAP;
    match bounded_public_value(response, &mut remaining, 0) {
        value @ Value::Object(_) => value,
        _ => json!({"ok": false, "error": {"code": "unavailable", "message": "Invalid coordinator response."}}),
    }
}

/// 원본 `boundSummary`: 줄바꿈·탭을 공백 하나로, 연속 공백을 하나로, 앞뒤를 떼고 240자(UTF-16)를 넘으면 237자 뒤에 `...`.
pub fn bound_summary(value: &str) -> String {
    let mut normalized = String::new();
    let mut pending_space = false;
    for c in value.chars() {
        if crate::util::is_js_space(c) {
            pending_space = true;
        } else {
            if pending_space && !normalized.is_empty() {
                normalized.push(' ');
            }
            pending_space = false;
            normalized.push(c);
        }
    }
    let units: Vec<u16> = normalized.encode_utf16().collect();
    if units.len() > 240 { format!("{}...", String::from_utf16_lossy(&units[..237])) } else { normalized }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_json_sorts_keys_and_prints_undefined() {
        let value = json!({"b": 1, "a": [null, "x"]});
        assert_eq!(canonical_json(Some(&value)), r#"{"a":[null,"x"],"b":1}"#);
        let args = json!({"turn_id": null});
        let text = canonical_object([("status", None), ("turn_id", args.get("turn_id"))].into_iter());
        assert_eq!(text, r#"{"status":undefined,"turn_id":null}"#);
    }

    #[test]
    fn bounded_value_redacts_truncates_and_rewrites_errors() {
        let long = "é".repeat(5000);
        let out = bounded_public_response(&json!({"ok": false, "token": "t", "error": {"code": "nope", "message": "raw"}, "text": long}));
        assert_eq!(out["token"], "[redacted]");
        assert_eq!(out["error"], json!({"code": "unavailable", "message": "Coordinator service is unavailable."}));
        let text = out["text"].as_str().unwrap();
        assert!(text.ends_with("[truncated]") && text.len() == 8192 + 11);
        assert_eq!(bounded_public_response(&json!({"a": vec![0; 130]}))["a"].as_array().unwrap().len(), 129);
    }

    #[test]
    fn summary_is_collapsed_and_cut() {
        assert_eq!(bound_summary("  a\n\tb   c "), "a b c");
        assert_eq!(bound_summary(&"x".repeat(300)).len(), 240);
        assert!(bound_summary(&"x".repeat(300)).ends_with("..."));
    }
}

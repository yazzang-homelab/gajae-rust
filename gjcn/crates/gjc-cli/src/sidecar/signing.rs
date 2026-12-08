//! 조정자 사이드카 서명(원본 `gjc-runtime/session-state-sidecar.ts` 46-121·1519-1560).
//!
//! 서명 키는 호스트가 뜰 때 환경에서 한 번 읽고 곧바로 지운다(원본은 모듈 초기화에서 `delete process.env[…]`). 키는 PKCS8 DER의
//! base64이고, 서명 대상은 `sidecar_signature`를 뺀 표지를 키 이름으로 재귀 정렬해 `JSON.stringify`한 바이트(Ed25519 순수 서명)다.

use std::sync::OnceLock;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring::digest::{SHA256, digest};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde_json::{Map, Value};

pub const SIGNING_KEY_ENV: &str = "GJC_COORDINATOR_SIDECAR_SIGNING_KEY";
pub const BOOTSTRAP_URL_ENV: &str = "GJC_COORDINATOR_SIDECAR_BOOTSTRAP_URL";
pub const KEY_ID_ENV: &str = "GJC_COORDINATOR_SIDECAR_KEY_ID";
pub const REQUIRED_ENV: &str = "GJC_COORDINATOR_SIDECAR_SIGNATURE_REQUIRED";

static KEY: OnceLock<Option<Ed25519KeyPair>> = OnceLock::new();

/// 환경의 서명 키를 읽어 보관하고 환경에서 지운다(키가 깨졌어도 지운다). 호스트·CLI가 자식 프로세스를 띄우기 전에 한 번 부른다.
pub fn capture_signing_key() {
    KEY.get_or_init(|| {
        let encoded = std::env::var(SIGNING_KEY_ENV).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        // SAFETY: 프로세스 시작 직후 단일 스레드에서 부른다(다른 스레드가 환경을 읽기 전).
        unsafe {
            std::env::remove_var(SIGNING_KEY_ENV);
            std::env::remove_var(BOOTSTRAP_URL_ENV);
        }
        let der = STANDARD.decode(encoded?).ok()?;
        Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der).ok()
    });
}

fn key() -> Option<&'static Ed25519KeyPair> {
    capture_signing_key();
    KEY.get().and_then(Option::as_ref)
}

/// 서명 키가 있는가.
pub fn has_key() -> bool {
    key().is_some()
}

/// 원본 `canonicalCoordinatorSidecarPayload`: 객체 키를 UTF-16 코드 단위 순으로 재귀 정렬해 직렬화한다.
pub fn canonical(map: &Map<String, Value>) -> String {
    fn sorted(value: &Value) -> Value {
        match value {
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
                Value::Object(keys.into_iter().filter_map(|k| map.get(k).map(|v| (k.clone(), sorted(v)))).collect())
            }
            other => other.clone(),
        }
    }
    sorted(&Value::Object(map.clone())).to_string()
}

/// 원본 `finalizeSidecarPayload`: 서명 칸을 걷어내고 `sidecar_key_id`를 붙인 뒤 서명을 덧붙인다. 키가 없으면 `None`.
pub fn finalize(payload: &Map<String, Value>, key_id: Option<&str>) -> Option<Map<String, Value>> {
    if key_id.is_none() {
        return finalize_with(None, payload, None);
    }
    finalize_with(Some(key()?), payload, key_id)
}

fn finalize_with(pair: Option<&Ed25519KeyPair>, payload: &Map<String, Value>, key_id: Option<&str>) -> Option<Map<String, Value>> {
    let mut unsigned = payload.clone();
    unsigned.shift_remove("sidecar_key_id");
    unsigned.shift_remove("sidecar_signature");
    let (Some(key_id), Some(pair)) = (key_id, pair) else { return Some(unsigned) };
    unsigned.insert("sidecar_key_id".into(), Value::String(key_id.to_string()));
    let signature = STANDARD.encode(pair.sign(canonical(&unsigned).as_bytes()).as_ref());
    unsigned.insert("sidecar_signature".into(), Value::String(signature));
    Some(unsigned)
}

/// 이전 표지의 서명이 이 세션 키로 검증되는가(원본 `verify(null, canonical(unsigned), publicKey(key), signature)`).
pub fn verifies(previous: &Map<String, Value>) -> bool {
    key().is_some_and(|pair| verifies_with(pair, previous))
}

fn verifies_with(pair: &Ed25519KeyPair, previous: &Map<String, Value>) -> bool {
    let Some(Value::String(signature)) = previous.get("sidecar_signature") else { return false };
    let Ok(signature) = STANDARD.decode(signature) else { return false };
    let mut unsigned = previous.clone();
    unsigned.shift_remove("sidecar_signature");
    UnparsedPublicKey::new(&ED25519, pair.public_key().as_ref()).verify(canonical(&unsigned).as_bytes(), &signature).is_ok()
}

/// 원본 `previousPayloadDigestOf`.
pub fn payload_digest(previous: &Map<String, Value>) -> String {
    format!("payload-content sha256 {}", super::lock::hex(digest(&SHA256, canonical(previous).as_bytes()).as_ref()))
}

/// 원본 `describePreviousPayloadValue`: 표지 안의 값을 그대로 옮기지 않고 모양만 말한다.
pub fn describe(value: Option<&Value>) -> String {
    match value {
        None => "absent".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => {
            let safe = !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'));
            if safe { serde_json::to_string(s).unwrap_or_default() } else { format!("a string ({} chars)", s.encode_utf16().count()) }
        }
        Some(Value::Array(a)) => format!("an array ({} entries)", a.len()),
        Some(Value::Object(_)) => "a non-array object".into(),
    }
}

/// 원본 `quotedDiagnosticText`: 제어·서식 문자를 `?`로 바꾸고 240 단위로 자른 뒤 따옴표를 씌운다.
pub fn quoted(value: &str) -> String {
    let cleaned: String = value.chars().map(|c| if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206f}' | '\u{feff}' | '\u{ad}') { '?' } else { c }).collect();
    let text = if cleaned.encode_utf16().count() > 240 {
        let mut units = 0;
        let head: String = cleaned.chars().take_while(|c| { units += c.len_utf16(); units <= 240 }).collect();
        format!("{head}...")
    } else {
        cleaned
    };
    serde_json::to_string(&text).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pair() -> Ed25519KeyPair {
        let rng = ring::rand::SystemRandom::new();
        Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&rng).unwrap().as_ref()).unwrap()
    }

    fn map(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn 정규화는_키를_재귀로_정렬하고_배열_순서는_지킨다() {
        let value = map(json!({"b": 1, "a": {"d": 2, "c": [{"z": 1, "y": 2}, 3]}, "é": null}));
        assert_eq!(canonical(&value), r#"{"a":{"c":[{"y":2,"z":1},3],"d":2},"b":1,"é":null}"#, "JSON.stringify(정렬)과 같아야 합니다");
    }

    #[test]
    fn 서명은_검증되고_내용이나_키_id가_바뀌면_거절된다() {
        let pair = pair();
        let id = "a".repeat(64);
        let signed = finalize_with(Some(&pair), &map(json!({"session_id": "s", "state": "running", "sidecar_signature": "stale", "sidecar_key_id": "old"})), Some(&id)).unwrap();
        assert_eq!(signed["sidecar_key_id"], json!(id), "검증자 id가 붙어야 합니다");
        assert!(verifies_with(&pair, &signed), "자기 서명은 검증돼야 합니다");
        let mut changed = signed.clone();
        changed.insert("state".into(), json!("completed"));
        assert!(!verifies_with(&pair, &changed), "내용이 바뀌면 거절해야 합니다");
        let mut other_id = signed.clone();
        other_id.insert("sidecar_key_id".into(), json!("b".repeat(64)));
        assert!(!verifies_with(&pair, &other_id), "서명 대상에 검증자 id가 들어 있어야 합니다");
        assert!(!verifies_with(&self::pair(), &signed), "다른 키로는 검증되지 않아야 합니다");
        let unsigned = finalize_with(Some(&pair), &signed, None).unwrap();
        assert!(!unsigned.contains_key("sidecar_signature") && !unsigned.contains_key("sidecar_key_id"), "키 id가 없으면 서명 칸을 걷어내야 합니다");
    }

    #[test]
    fn 진단_문구는_표지_값을_옮기지_않고_모양만_말한다() {
        assert_eq!(describe(Some(&json!("abc-1"))), "\"abc-1\"");
        assert_eq!(describe(Some(&json!("bad\nvalue"))), "a string (9 chars)");
        assert_eq!(describe(None), "absent");
        assert_eq!(describe(Some(&json!([1, 2]))), "an array (2 entries)");
        assert_eq!(quoted("a\u{7}b\u{200b}c"), "\"a?b?c\"");
    }
}

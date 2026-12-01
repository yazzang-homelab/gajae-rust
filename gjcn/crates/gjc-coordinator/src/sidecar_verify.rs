//! 사이드카 서명 검증. 원본 `server.ts` `hasExactRuntimeWriterIdentity`(278)·`isStrictTerminalRuntimeState`(297)·`isStrictRuntimeFinalResponse`(266)·
//! `reportableFinalResponse`(253), 서명 대상 직렬화 `canonicalCoordinatorSidecarPayload`(session-state-sidecar.ts 91).

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use gjc_sdk_state::js::js_json;
use ring::signature::{ED25519, UnparsedPublicKey};
use serde_json::{Map, Value};

/// 키를 UTF-16 코드 단위 순(JS 기본 `sort()`)으로 재귀 정렬해 직렬화한다.
pub fn canonical_sidecar_payload(map: &Map<String, Value>) -> String {
    fn sorted(value: &Value) -> Value {
        match value {
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
                Value::Object(keys.into_iter().map(|k| (k.clone(), sorted(&map[k]))).collect())
            }
            other => other.clone(),
        }
    }
    js_json(&sorted(&Value::Object(map.clone())), None)
}

const SPKI_PREFIX: [u8; 12] = [0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];

/// 원본 `hasExactRuntimeWriterIdentity(state, broker)`. `verifier`는 WAL 세션의 `broker.sidecar_verifier`.
pub fn has_exact_writer_identity(state: Option<&Value>, verifier: &Value) -> bool {
    let Some(state) = state.and_then(Value::as_object) else { return false };
    let Some(signature) = state.get("sidecar_signature").and_then(Value::as_str) else { return false };
    if state.get("sidecar_key_id") != verifier.get("key_id") || !verifier.get("key_id").is_some_and(Value::is_string) {
        return false;
    }
    let mut unsigned = state.clone();
    unsigned.shift_remove("sidecar_signature");
    let Some(public_key) = verifier.get("public_key").and_then(Value::as_str).and_then(|k| STANDARD.decode(k).ok()) else { return false };
    if public_key.len() != 44 || public_key[..12] != SPKI_PREFIX {
        return false;
    }
    let Ok(signature) = STANDARD.decode(signature) else { return false };
    UnparsedPublicKey::new(&ED25519, &public_key[12..]).verify(canonical_sidecar_payload(&unsigned).as_bytes(), &signature).is_ok()
}

/// 원본 `isStrictRuntimeFinalResponse`.
fn strict_final_response(value: &Value) -> bool {
    let Some(response) = value.as_object() else { return false };
    let text_or_null = |key: &str| matches!(response.get(key), Some(Value::Null | Value::String(_)));
    text_or_null("text") && response.get("format") == Some(&Value::String("markdown".into())) && text_or_null("source") && text_or_null("artifact_path") && response.get("truncated").is_some_and(Value::is_boolean)
}

/// 원본 `isStrictTerminalRuntimeState`.
pub fn is_strict_terminal_state(state: Option<&Value>) -> bool {
    let Some(state) = state else { return false };
    if !matches!(state["state"].as_str(), Some("completed" | "errored")) {
        return false;
    }
    state.get("final_response").is_none_or(strict_final_response)
}

/// 원본 `reportableFinalResponse`.
pub fn reportable_final_response(response: Option<&Value>) -> bool {
    let nonblank = |key: &str| response.and_then(|r| r.get(key)).and_then(Value::as_str).is_some_and(|t| !crate::util::js_trim(t).is_empty());
    response.is_some_and(|r| r.is_object()) && (nonblank("text") || nonblank("artifact_path"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sidecar_key::mint_sidecar_verifier;
    use ring::signature::Ed25519KeyPair;
    use serde_json::json;

    #[test]
    fn signed_state_verifies_and_tampering_fails() {
        let (verifier, private) = mint_sidecar_verifier().unwrap();
        let pair = Ed25519KeyPair::from_pkcs8_maybe_unchecked(&STANDARD.decode(private).unwrap()).unwrap();
        let mut state = json!({"b": 1, "a": {"z": [1, 2], "y": null}, "sidecar_key_id": verifier["key_id"]});
        let signature = STANDARD.encode(pair.sign(canonical_sidecar_payload(state.as_object().unwrap()).as_bytes()).as_ref());
        state["sidecar_signature"] = json!(signature);
        assert!(has_exact_writer_identity(Some(&state), &verifier));
        state["b"] = json!(2);
        assert!(!has_exact_writer_identity(Some(&state), &verifier));
        assert!(!has_exact_writer_identity(None, &verifier));
    }

    #[test]
    fn strict_terminal_requires_exact_final_response_shape() {
        let ok = json!({"state": "completed", "final_response": {"text": "x", "format": "markdown", "source": null, "artifact_path": null, "truncated": false}});
        assert!(is_strict_terminal_state(Some(&ok)));
        assert!(is_strict_terminal_state(Some(&json!({"state": "errored"}))));
        assert!(!is_strict_terminal_state(Some(&json!({"state": "running"}))));
        assert!(!is_strict_terminal_state(Some(&json!({"state": "completed", "final_response": {"text": 1}}))));
        assert!(reportable_final_response(ok.get("final_response")) && !reportable_final_response(Some(&json!({"text": "  ", "artifact_path": null}))));
    }
}

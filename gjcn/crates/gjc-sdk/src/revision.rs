//! 브로커 소유 프롬프트 수정(`session.revise`) 입력 검증과 정규화.
//!
//! 원본 `sdk/protocol/revision-contracts.ts`와 `utils/image-limits.ts`의 1:1 Rust 정본이다.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub const SDK_REVISION_MAX_BODY_CHARS: usize = 65_536;
pub const SDK_REVISION_MAX_ENTRY_ID_CHARS: usize = 128;
pub const MAX_IMAGE_INPUT_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_STAGED_PROMPT_IMAGES: usize = 16;
pub const MAX_PASTED_IMAGE_SOURCE_BYTES: usize = 64 * 1024 * 1024;

const ALLOWED_MIME_TYPES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];
const ALLOWED_FIELDS: &[&str] = &["sessionId", "entryId", "action", "body", "images"];
const ALLOWED_IMAGE_FIELDS: &[&str] = &["type", "data", "mimeType"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevisionImage {
    #[serde(rename = "type")]
    pub kind: String,
    pub data: String,
    pub mime_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NormalizedRevisionInput {
    Edit {
        session_id: String,
        entry_id: String,
        body: String,
        images: Option<Vec<RevisionImage>>,
    },
    Select {
        session_id: String,
        entry_id: String,
    },
}

impl NormalizedRevisionInput {
    pub fn session_id(&self) -> &str {
        match self {
            NormalizedRevisionInput::Edit { session_id, .. } | NormalizedRevisionInput::Select { session_id, .. } => session_id,
        }
    }

    pub fn entry_id(&self) -> &str {
        match self {
            NormalizedRevisionInput::Edit { entry_id, .. } | NormalizedRevisionInput::Select { entry_id, .. } => entry_id,
        }
    }

    pub fn to_value(&self) -> Value {
        match self {
            NormalizedRevisionInput::Select { session_id, entry_id } => {
                json!({
                    "sessionId": session_id,
                    "entryId": entry_id,
                    "action": "select",
                })
            }
            NormalizedRevisionInput::Edit { session_id, entry_id, body, images } => {
                let mut map = Map::new();
                map.insert("sessionId".into(), json!(session_id));
                map.insert("entryId".into(), json!(entry_id));
                map.insert("action".into(), json!("edit"));
                map.insert("body".into(), json!(body));
                if let Some(images) = images {
                    map.insert(
                        "images".into(),
                        Value::Array(
                            images
                                .iter()
                                .map(|img| json!({"type": "image", "data": img.data, "mimeType": img.mime_type}))
                                .collect(),
                        ),
                    );
                }
                Value::Object(map)
            }
        }
    }
}

/// 원본 `validRevisionEntryId`: 공백이 아닌 문자열, UTF-16 길이 ≤ 128, ASCII 제어문자(`0x00..=0x1f`, `0x7f`) 없음.
pub fn valid_revision_entry_id(value: &Value) -> Option<&str> {
    let text = value.as_str()?;
    let utf16_len = text.encode_utf16().count();
    if text.trim().is_empty() || utf16_len > SDK_REVISION_MAX_ENTRY_ID_CHARS {
        return None;
    }
    if text.chars().any(|c| matches!(c as u32, 0x00..=0x1f | 0x7f)) {
        return None;
    }
    Some(text)
}

fn valid_session_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    let Some(&first) = bytes.first() else { return false };
    first.is_ascii_alphanumeric()
        && bytes.len() <= 128
        && bytes.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn base64_index(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn canonical_base64_decoded_len(data: &str) -> Option<usize> {
    let bytes = data.as_bytes();
    let max_encoded = MAX_IMAGE_INPUT_BYTES.div_ceil(3) * 4;
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) || bytes.len() > max_encoded {
        return None;
    }
    let padding = if bytes.ends_with(b"==") {
        2usize
    } else if bytes.ends_with(b"=") {
        1usize
    } else {
        0usize
    };
    let payload_len = bytes.len().checked_sub(padding)?;
    if payload_len == 0 {
        return None;
    }
    for &b in bytes.get(..payload_len)? {
        base64_index(b)?;
    }
    if padding > 0 {
        let last = base64_index(*bytes.get(payload_len - 1)?)?;
        let mask = if padding == 2 { 15 } else { 3 };
        if (last & mask) != 0 {
            return None;
        }
    }
    let decoded = (bytes.len() / 4) * 3 - padding;
    if decoded == 0 || decoded > MAX_IMAGE_INPUT_BYTES {
        return None;
    }
    Some(decoded)
}

/// 원본 `normalizeSdkRevisionInput`: 순수 와이어 검증과 정규 지문 입력을 반환한다.
pub fn normalize_sdk_revision_input(input: &Map<String, Value>) -> Option<NormalizedRevisionInput> {
    if input.keys().any(|k| !ALLOWED_FIELDS.contains(&k.as_str())) {
        return None;
    }
    let session_id = valid_revision_entry_id(input.get("sessionId")?)?;
    if !valid_session_id(session_id) {
        return None;
    }
    let entry_id = valid_revision_entry_id(input.get("entryId")?)?;

    if input.get("action").and_then(Value::as_str) == Some("select") {
        if input.contains_key("body") || input.contains_key("images") {
            return None;
        }
        return Some(NormalizedRevisionInput::Select {
            session_id: session_id.to_string(),
            entry_id: entry_id.to_string(),
        });
    }
    if let Some(action) = input.get("action")
        && action.as_str() != Some("edit")
    {
        return None;
    }

    let body = match input.get("body") {
        None => None,
        Some(Value::String(text)) => {
            if text.encode_utf16().count() > SDK_REVISION_MAX_BODY_CHARS {
                return None;
            }
            Some(text.as_str())
        }
        Some(_) => return None,
    };

    let mut images: Option<Vec<RevisionImage>> = None;
    if let Some(raw_images) = input.get("images") {
        let arr = raw_images.as_array()?;
        if arr.is_empty() || arr.len() > MAX_STAGED_PROMPT_IMAGES {
            return None;
        }
        let mut parsed = Vec::with_capacity(arr.len());
        let mut total_bytes = 0usize;
        for candidate in arr {
            let obj = candidate.as_object()?;
            if obj.keys().any(|k| !ALLOWED_IMAGE_FIELDS.contains(&k.as_str())) {
                return None;
            }
            if obj.get("type").and_then(Value::as_str) != Some("image") {
                return None;
            }
            let data = obj.get("data").and_then(Value::as_str)?;
            let mime_type = obj.get("mimeType").and_then(Value::as_str)?;
            if !ALLOWED_MIME_TYPES.contains(&mime_type) {
                return None;
            }
            let decoded = canonical_base64_decoded_len(data)?;
            total_bytes = total_bytes.checked_add(decoded)?;
            if total_bytes > MAX_PASTED_IMAGE_SOURCE_BYTES {
                return None;
            }
            parsed.push(RevisionImage {
                kind: "image".to_string(),
                data: data.to_string(),
                mime_type: mime_type.to_string(),
            });
        }
        images = Some(parsed);
    }

    let has_body = body.is_some_and(|b| !b.trim().is_empty());
    let has_images = images.as_ref().is_some_and(|list| !list.is_empty());
    if !has_body && !has_images {
        return None;
    }

    Some(NormalizedRevisionInput::Edit {
        session_id: session_id.to_string(),
        entry_id: entry_id.to_string(),
        body: body.unwrap_or("").to_string(),
        images,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn normalizes_valid_edit_and_select_inputs() {
        let edit = normalize_sdk_revision_input(&obj(json!({
            "sessionId": "s-1",
            "entryId": "entry_01",
            "body": "revised prompt",
        })))
        .unwrap();
        assert_eq!(
            edit.to_value(),
            json!({"sessionId": "s-1", "entryId": "entry_01", "action": "edit", "body": "revised prompt"})
        );

        let select = normalize_sdk_revision_input(&obj(json!({
            "sessionId": "s-1",
            "entryId": "entry_01",
            "action": "select",
        })))
        .unwrap();
        assert_eq!(
            select.to_value(),
            json!({"sessionId": "s-1", "entryId": "entry_01", "action": "select"})
        );
    }

    #[test]
    fn rejects_invalid_fields_bounds_and_noncanonical_base64() {
        // Select cannot carry body or images
        assert!(normalize_sdk_revision_input(&obj(json!({"sessionId": "s-1", "entryId": "e1", "action": "select", "body": "x"}))).is_none());
        // Unknown field rejected
        assert!(normalize_sdk_revision_input(&obj(json!({"sessionId": "s-1", "entryId": "e1", "body": "x", "extra": 1}))).is_none());
        // Control chars in entryId rejected
        assert!(normalize_sdk_revision_input(&obj(json!({"sessionId": "s-1", "entryId": "e1\n", "body": "x"}))).is_none());
        // Empty body without images rejected
        assert!(normalize_sdk_revision_input(&obj(json!({"sessionId": "s-1", "entryId": "e1", "body": "   "}))).is_none());
        // Non-canonical base64 padding bits (`AB==` has low 4 bits = 1 != 0) rejected
        assert!(normalize_sdk_revision_input(&obj(json!({
            "sessionId": "s-1",
            "entryId": "e1",
            "images": [{"type": "image", "data": "AB==", "mimeType": "image/png"}]
        }))).is_none());
        // Canonical base64 (`AA==` decodes to 1 zero byte) accepted even without body
        let img_only = normalize_sdk_revision_input(&obj(json!({
            "sessionId": "s-1",
            "entryId": "e1",
            "images": [{"type": "image", "data": "AA==", "mimeType": "image/png"}]
        })))
        .unwrap();
        assert_eq!(img_only.to_value()["body"], json!(""));
        assert_eq!(img_only.to_value()["images"][0]["data"], json!("AA=="));
    }
}

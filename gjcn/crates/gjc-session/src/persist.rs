//! 세션 파일에 적을 줄 만들기와 읽은 줄 되살리기(원본 `session-manager.ts`의 `prepareEntryForPersistenceSync`,
//! `boundEditSnapshotFields`, `truncateForPersistenceSync`, `residentizePersistedBlobRefs`).
//!
//! 메모리의 엔트리는 그대로 두고 디스크에 적는 사본만 바꾼다:
//! - 편집 결과 `details`의 `oldText`·`newText`가 16K자를 넘으면 바이트 수·SHA-256 영수증(`oldTextDigest`·`newTextDigest`)과 표지로 바꾼다.
//! - 50만 자(UTF-16 단위)를 넘는 문자열은 잘라 끝에 표지를 붙인다. 서명 필드(`thinkingSignature` 등)는 빈 문자열로 둔다.
//! - `content` 배열의 큰 이미지 base64와 `image_url`의 이미지 data URL은 블롭으로 옮기고 `blob:sha256:<해시>`로 바꾼다.
//! - `partialJson`·`jsonlEvents` 필드는 적지 않는다. 글이 잘린 객체의 `lineCount`는 잘린 글로 다시 센다.

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;

/// 이미지 블록의 base64가 이 길이 이상이면 블롭으로 옮겨 적는다(원본 `BLOB_EXTERNALIZE_THRESHOLD`).
const BLOB_EXTERNALIZE_THRESHOLD: usize = 1024;
const BLOB_PREFIX: &str = "blob:sha256:";
/// 원본 `MAX_PERSIST_CHARS`·`TRUNCATION_NOTICE`.
const MAX_PERSIST_CHARS: usize = 500_000;
const TRUNCATION_NOTICE: &str = "\n\n[Session persistence truncated large content]";
/// 원본 `EDIT_SNAPSHOT_INLINE_MAX_CHARS`·`EDIT_SNAPSHOT_EXTERNALIZED_NOTICE`(`edit/renderer.ts`).
const EDIT_SNAPSHOT_INLINE_MAX_CHARS: usize = 16 * 1024;
const EDIT_SNAPSHOT_EXTERNALIZED_NOTICE: &str =
    "[edit snapshot externalized: see oldTextDigest/newTextDigest; full body omitted from transcript]";
const CONTENT_KEY: &str = "content";

/// `blob:sha256:` + 소문자 16진 64자의 해시 부분(원본 `parseBlobRef`).
pub(crate) fn blob_ref_hash(data: &str) -> Option<&str> {
    let hash = data.strip_prefix(BLOB_PREFIX)?;
    (hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))).then_some(hash)
}

/// 원본 JS 문자열 `length`(UTF-16 단위).
fn js_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// 원본 `isImageBlock`: `type: "image"`이고 `data`가 문자열인 객체.
fn is_image_block(value: &Map<String, Value>) -> bool {
    value.get("type").and_then(Value::as_str) == Some("image") && value.get("data").is_some_and(Value::is_string)
}

/// 원본 `isImageDataUrl`.
fn is_image_data_url(data: &str) -> bool {
    data.starts_with("data:image/") && data.contains(";base64,")
}

/// 디스크에 적을 줄. 바꿀 것이 없으면 `None`(그대로 적는다). 블롭 폴더가 없으면 이미지는 옮기지 않는다.
pub(crate) fn persisted_record(record: &Value, blobs: Option<&Path>) -> Option<Value> {
    let bounded = bound_edit_snapshots_for_entry(record);
    let source = bounded.as_ref().unwrap_or(record);
    truncate(source, None, blobs).or(bounded)
}

/// 원본 `boundEditSnapshotFieldsForEntry`: `toolResult` 메시지의 `details` 객체만 본다.
fn bound_edit_snapshots_for_entry(entry: &Value) -> Option<Value> {
    if entry.get("type").and_then(Value::as_str) != Some("message") {
        return None;
    }
    let message = entry.get("message")?;
    if message.get("role").and_then(Value::as_str) != Some("toolResult") {
        return None;
    }
    let details = message.get("details").filter(|d| d.is_object())?;
    let bounded = bound(details)?;
    let mut entry = entry.clone();
    entry["message"]["details"] = bounded;
    Some(entry)
}

/// 원본 `boundOne`: 이 객체의 `oldText`·`newText`가 크면 영수증과 표지로 바꾼다.
fn bound_one(entry: &Map<String, Value>) -> Option<Map<String, Value>> {
    let mut next: Option<Map<String, Value>> = None;
    for (body_key, digest_key) in [("oldText", "oldTextDigest"), ("newText", "newTextDigest")] {
        let Some(body) = entry.get(body_key).and_then(Value::as_str) else { continue };
        if js_len(body) <= EDIT_SNAPSHOT_INLINE_MAX_CHARS {
            continue;
        }
        let sha256: String = Sha256::digest(body.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
        let receipt = json!({"bytes": body.len(), "sha256": sha256});
        let next = next.get_or_insert_with(|| entry.clone());
        next.insert(digest_key.into(), receipt);
        next.insert(body_key.into(), json!(EDIT_SNAPSHOT_EXTERNALIZED_NOTICE));
    }
    next
}

/// 원본 `boundEditSnapshotFields`. 객체에서는 바뀐 첫 자식 하나만 고친다(원본과 같다).
fn bound(value: &Value) -> Option<Value> {
    match value {
        Value::Array(items) => {
            let mut result: Option<Vec<Value>> = None;
            for (i, item) in items.iter().enumerate() {
                let changed = match item {
                    Value::Object(o) => bound_one(o).map(Value::Object).or_else(|| bound(item)),
                    _ => bound(item),
                };
                if let Some(changed) = changed {
                    result.get_or_insert_with(|| items.clone())[i] = changed;
                }
            }
            result.map(Value::Array)
        }
        Value::Object(map) => {
            for (key, child) in map {
                if let Value::Object(o) = child
                    && let Some(bounded) = bound_one(o)
                {
                    let mut next = map.clone();
                    next.insert(key.clone(), Value::Object(bounded));
                    return Some(Value::Object(next));
                }
            }
            for (key, child) in map {
                if let Some(bounded) = bound(child) {
                    let mut next = map.clone();
                    next.insert(key.clone(), bounded);
                    return Some(Value::Object(next));
                }
            }
            bound_one(map).map(Value::Object)
        }
        _ => None,
    }
}

/// 원본 `truncateString`: UTF-16 단위로 자르고, 대리쌍 앞쪽만 남으면 그것도 뺀다.
fn truncate_string(value: &str, max_units: usize) -> &str {
    let mut units = 0usize;
    for (i, c) in value.char_indices() {
        let n = c.len_utf16();
        if units + n > max_units {
            return &value[..i];
        }
        units += n;
    }
    value
}

/// 원본 `truncateForPersistenceSync`. 바뀌었으면 새 값.
fn truncate(value: &Value, key: Option<&str>, blobs: Option<&Path>) -> Option<Value> {
    match value {
        Value::String(s) => {
            if matches!(key, Some("image_url" | "image_url.url")) && is_image_data_url(s) {
                return externalize(blobs?, s.as_bytes());
            }
            if js_len(s) <= MAX_PERSIST_CHARS {
                return None;
            }
            if matches!(key, Some("thinkingSignature" | "thoughtSignature" | "textSignature")) {
                return Some(json!(""));
            }
            let limit = MAX_PERSIST_CHARS.saturating_sub(js_len(TRUNCATION_NOTICE));
            Some(Value::String(format!("{}{TRUNCATION_NOTICE}", truncate_string(s, limit))))
        }
        Value::Array(items) => {
            let mut result: Option<Vec<Value>> = None;
            for (i, item) in items.iter().enumerate() {
                let changed = match item {
                    Value::Object(block) if key == Some(CONTENT_KEY) && is_image_block(block) && image_externalizable(block) => {
                        let data = block.get("data").and_then(Value::as_str).unwrap_or_default();
                        externalize_base64(blobs, data).map(|r| {
                            let mut block = block.clone();
                            block.insert("data".into(), r);
                            Value::Object(block)
                        })
                    }
                    _ => truncate(item, key, blobs),
                };
                if let Some(changed) = changed {
                    result.get_or_insert_with(|| items.clone())[i] = changed;
                }
            }
            result.map(Value::Array)
        }
        Value::Object(map) => {
            let mut changed = false;
            let mut entries = Map::with_capacity(map.len());
            for (child_key, child) in map {
                if child_key == "partialJson" || child_key == "jsonlEvents" {
                    changed = true;
                    continue;
                }
                if child_key == "image_url"
                    && let Value::Object(url_map) = child
                    && url_map.get("url").is_some_and(Value::is_string)
                {
                    let mut url_changed = false;
                    let mapped: Map<String, Value> = url_map
                        .iter()
                        .map(|(k, v)| {
                            let persistence_key = if k == "url" { "image_url.url" } else { k.as_str() };
                            match truncate(v, Some(persistence_key), blobs) {
                                Some(nv) => {
                                    url_changed = true;
                                    (k.clone(), nv)
                                }
                                None => (k.clone(), v.clone()),
                            }
                        })
                        .collect();
                    if url_changed {
                        changed = true;
                        entries.insert(child_key.clone(), Value::Object(mapped));
                        continue;
                    }
                }
                match truncate(child, Some(child_key), blobs) {
                    Some(next) => {
                        changed = true;
                        entries.insert(child_key.clone(), next);
                    }
                    None => {
                        entries.insert(child_key.clone(), child.clone());
                    }
                }
            }
            if !changed {
                return None;
            }
            if let Some(Value::String(content)) = entries.get(CONTENT_KEY)
                && entries.get("lineCount").is_some_and(Value::is_number)
            {
                let lines = content.split('\n').count();
                entries.insert("lineCount".into(), json!(lines));
            }
            Some(Value::Object(entries))
        }
        _ => None,
    }
}

/// 블롭으로 옮길 이미지인가: 이미 참조가 아니고 길이가 문턱 이상.
fn image_externalizable(block: &Map<String, Value>) -> bool {
    block.get("data").and_then(Value::as_str).is_some_and(|d| blob_ref_hash(d).is_none() && d.len() >= BLOB_EXTERNALIZE_THRESHOLD)
}

/// 이미지 base64를 풀어 블롭으로 적는다(원본 `externalizeImageDataSync`). 블롭 폴더가 없거나 base64가 아니거나 쓰지 못하면 `None`.
fn externalize_base64(blobs: Option<&Path>, data: &str) -> Option<Value> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD.decode(data).ok()?;
    externalize(blobs?, &bytes)
}

/// 바이트를 블롭으로 적고 참조를 돌려준다.
fn externalize(blobs: &Path, bytes: &[u8]) -> Option<Value> {
    let hash = crate::evict::write_blob(blobs, bytes).ok()?;
    Some(json!(format!("{BLOB_PREFIX}{hash}")))
}

/// 파일에서 읽은 줄의 블롭 참조를 되살린다(원본 `residentizePersistedBlobRefs` + 이미지 해석): 이미지 블록의 `data`는 base64로,
/// `image_url`(문자열 또는 `.url`)과 `content` 밖의 `data` 참조는 글(data URL)로. 블롭이 없으면 참조를 그대로 둔다.
pub(crate) fn restore_blob_refs(value: &mut Value, key: Option<&str>, blobs: &Path) {
    match value {
        Value::Array(items) => {
            for item in items {
                restore_blob_refs(item, key, blobs);
            }
        }
        Value::Object(map) => {
            if is_image_block(map)
                && let Some(Value::String(data)) = map.get_mut("data")
                && let Some(bytes) = read_blob(data, blobs)
            {
                use base64::Engine;
                *data = base64::engine::general_purpose::STANDARD.encode(bytes);
            }
            match map.get_mut("image_url") {
                Some(Value::String(url)) => restore_text(url, blobs),
                Some(Value::Object(url_map)) => {
                    if let Some(Value::String(url)) = url_map.get_mut("url") {
                        restore_text(url, blobs);
                    }
                }
                _ => {}
            }
            for (child_key, child) in map.iter_mut() {
                if child_key == "data"
                    && key != Some(CONTENT_KEY)
                    && let Value::String(data) = child
                {
                    restore_text(data, blobs);
                    continue;
                }
                restore_blob_refs(child, Some(child_key), blobs);
            }
        }
        _ => {}
    }
}

fn read_blob(data: &str, blobs: &Path) -> Option<Vec<u8>> {
    let hash = blob_ref_hash(data)?;
    std::fs::read(blobs.join(hash)).ok()
}

fn restore_text(data: &mut String, blobs: &Path) {
    if let Some(bytes) = read_blob(data, blobs)
        && let Ok(text) = String::from_utf8(bytes)
    {
        *data = text;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn long(c: char, n: usize) -> String {
        std::iter::repeat_n(c, n).collect()
    }

    #[test]
    fn 오십만_자를_넘는_글은_잘라_표지를_붙이고_서명은_비운다() {
        let entry = json!({"type": "message", "message": {"role": "user", "content": [{"type": "text", "text": long('a', 500_001), "textSignature": long('s', 500_001)}]}});
        let out = persisted_record(&entry, None).unwrap();
        let text = out["message"]["content"][0]["text"].as_str().unwrap();
        assert_eq!(js_len(text), MAX_PERSIST_CHARS);
        assert!(text.ends_with(TRUNCATION_NOTICE));
        assert_eq!(out["message"]["content"][0]["textSignature"], "");
        let fits = json!({"type": "message", "message": {"role": "user", "content": long('a', 500_000)}});
        assert!(persisted_record(&fits, None).is_none(), "50만 자까지는 그대로 적는다");
    }

    #[test]
    fn 자를_때_대리쌍을_가르지_않는다() {
        // 이모지(2단위)만 이어지면 한도(홀수 단위)에서 이모지 하나가 반만 들어갈 자리가 남는다.
        assert_eq!(js_len(TRUNCATION_NOTICE) % 2, 1);
        let s = "😀".repeat(300_000);
        let out = persisted_record(&json!({"type": "custom", "data": s}), None).unwrap();
        let data = out["data"].as_str().unwrap();
        let body = data.strip_suffix(TRUNCATION_NOTICE).unwrap();
        assert_eq!(js_len(body), MAX_PERSIST_CHARS - js_len(TRUNCATION_NOTICE) - 1);
    }

    #[test]
    fn 큰_편집_스냅숏은_영수증으로_바꾸고_줄_수를_다시_센다() {
        let body = long('x', EDIT_SNAPSHOT_INLINE_MAX_CHARS + 1);
        let entry = json!({"type": "message", "message": {"role": "toolResult", "content": [], "details": {"diff": "d", "oldText": body, "newText": "small"}}});
        let out = persisted_record(&entry, None).unwrap();
        let details = out["message"]["details"].as_object().unwrap();
        assert_eq!(details.keys().map(String::as_str).collect::<Vec<_>>(), ["diff", "oldText", "newText", "oldTextDigest"]);
        assert_eq!(details["oldText"], EDIT_SNAPSHOT_EXTERNALIZED_NOTICE);
        assert_eq!(details["oldTextDigest"]["bytes"], EDIT_SNAPSHOT_INLINE_MAX_CHARS + 1);
        assert_eq!(details["newText"], "small");
        // 사용자 메시지의 같은 이름 필드는 건드리지 않는다.
        let user = json!({"type": "message", "message": {"role": "user", "content": "x", "details": {"oldText": long('x', 20_000)}}});
        assert!(persisted_record(&user, None).is_none());
        let lines = json!({"type": "custom", "data": {"content": format!("a\nb\n{}", long('c', 500_001)), "lineCount": 99}});
        // 표지의 빈 줄까지 센다(원본 `content.split("\n").length`).
        assert_eq!(persisted_record(&lines, None).unwrap()["data"]["lineCount"], 5);
    }

    #[test]
    fn 부분_json_필드는_적지_않는다() {
        let entry = json!({"type": "message", "message": {"role": "assistant", "content": [{"type": "toolCall", "id": "t", "partialJson": "{", "arguments": {}}]}});
        let out = persisted_record(&entry, None).unwrap();
        assert!(out["message"]["content"][0].get("partialJson").is_none());
    }

    #[test]
    fn 이미지는_어느_깊이의_content든_블롭으로_옮기고_되살린다() {
        use base64::Engine;
        let dir = tempfile::tempdir().unwrap();
        let data = base64::engine::general_purpose::STANDARD.encode(vec![7u8; 2048]);
        let url = format!("data:image/png;base64,{data}");
        let entry = json!({"type": "message", "message": {"role": "toolResult", "content": [{"type": "image", "data": data, "mimeType": "image/png"}],
            "details": {"content": [{"type": "image", "data": data}], "image_url": {"url": url}}}});
        let mut out = persisted_record(&entry, Some(dir.path())).unwrap();
        assert!(out["message"]["content"][0]["data"].as_str().unwrap().starts_with(BLOB_PREFIX));
        assert!(out["message"]["details"]["content"][0]["data"].as_str().unwrap().starts_with(BLOB_PREFIX));
        assert!(out["message"]["details"]["image_url"]["url"].as_str().unwrap().starts_with(BLOB_PREFIX));
        restore_blob_refs(&mut out, None, dir.path());
        assert_eq!(out, entry);
        // 블롭 폴더가 없으면 옮기지 않는다.
        assert!(persisted_record(&entry, None).is_none());
    }
}

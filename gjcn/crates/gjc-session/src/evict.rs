//! 압축으로 요약된 구간의 본문 덜어 내기(원본 `SessionManager.evictCompactedContent`와 그 도우미 `coldSpill*`,
//! `session/session-manager.ts` 6050–6340·21087–21225).
//!
//! 요약으로 바뀐 구간의 메시지 엔트리에서 큰 본문(글 1024자 이상, 큰 `details`·도구 인자)을 블롭 저장소(`<agent>/blobs/<sha256>`)로
//! 옮기고, 엔트리에는 자리표시 글과 `evictedContent` 표지를 남긴다. 세션 파일은 통째로 다시 쓴다.
//!
//! 원본의 메모리 속 엔트리는 1024자 이상인 글(`id`·`role` 같은 몇 키 제외)을 이미 "상주 블롭 표지"로 바꿔 들고 있다. 덜어 낼 때는 그
//! 표지의 글이 바이트 수(`originalChars`가 UTF-8 바이트 길이다, 실측)로 적히고, 표지가 아닌 글은 UTF-16 길이로 적힌다. 이 구현은
//! 메모리에 표지를 두지 않으므로 같은 규칙으로 "표지였을 글"을 가려낸다.
//!
//! # 원본과 다른 점
//! - 블롭을 새로 쓸 때 임시 파일·`link` 대신 `create_new`로 쓰고 같은 내용이 이미 있으면 해시만 확인한다.

use serde_json::{Map, Value, json};

use crate::paths::sha256;

/// 덜어 낸 자리에 남는 글.
pub const COLD_SPILL_NOTICE: &str = "[Compacted history content evicted to durable cold storage]";
const ARGUMENTS_SENTINEL_KEY: &str = "__gjcColdSpillArguments";
const MIN_CHARS: usize = 1024;
/// 상주 블롭으로 바뀌지 않는 글 키(원본 `RESIDENT_EXTERNALIZE_STRING_EXCLUDED_KEYS`).
const EXCLUDED_KEYS: &[&str] = &[
    "id", "type", "parentId", "timestamp", "role", "provider", "model", "api", "customType", "mode", "mimeType", "stopReason", "toolName", "targetId",
    "firstKeptEntryId", "encrypted_content", "reasoning_encrypted_content",
];

/// 블롭 한 개로 옮길 내용(원본 `ColdSpillWrite`).
#[derive(Debug, Clone, PartialEq)]
pub struct Spill {
    pub path: String,
    /// `"utf8"` 또는 `"json"`.
    pub encoding: &'static str,
    pub data: Vec<u8>,
    pub original_chars: usize,
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// 경로 조각 잇기: 점으로 잇고 조각 안의 `\`와 `.`은 역슬래시로 막는다(원본 `coldSpillPathJoin`).
fn join(base: &str, segment: &str) -> String {
    let mut out = String::with_capacity(base.len() + segment.len() + 1);
    out.push_str(base);
    out.push('.');
    for c in segment.chars() {
        if c == '\\' || c == '.' {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// 메모리에서 상주 블롭 표지였을 글인가.
fn resident_text(s: &str, key: Option<&str>) -> bool {
    utf16_len(s) >= MIN_CHARS && key.is_none_or(|k| !EXCLUDED_KEYS.contains(&k))
}

/// 값 안에 표지였을 글이 있는가(원본 `containsResidentSentinel`). 배열 원소는 부모의 키를 이어받는다.
fn contains_resident(value: &Value, key: Option<&str>) -> bool {
    match value {
        Value::String(s) => resident_text(s, key),
        Value::Array(items) => items.iter().any(|v| contains_resident(v, key)),
        Value::Object(map) => map.iter().any(|(k, v)| contains_resident(v, Some(k))),
        _ => false,
    }
}

fn json_len(value: &Value) -> usize {
    utf16_len(&serde_json::to_string(value).unwrap_or_default())
}

fn is_arguments_sentinel(value: &Value) -> bool {
    value.get(ARGUMENTS_SENTINEL_KEY) == Some(&Value::Bool(true))
}

fn spill_json(value: &Value, path: &str, writes: &mut Vec<Spill>) -> Value {
    let json = serde_json::to_string(value).unwrap_or_default();
    writes.push(Spill { path: path.to_string(), encoding: "json", original_chars: utf16_len(&json), data: json.into_bytes() });
    json!({ ARGUMENTS_SENTINEL_KEY: true, "refPath": path, "notice": COLD_SPILL_NOTICE })
}

/// 원본 `coldSpillSubtreeValue`. `key`는 이 값이 놓인 키다.
fn subtree(value: &Value, path: &str, key: Option<&str>, writes: &mut Vec<Spill>) -> Value {
    match value {
        Value::String(s) if utf16_len(s) >= MIN_CHARS => {
            let original_chars = if resident_text(s, key) { s.len() } else { utf16_len(s) };
            writes.push(Spill { path: path.to_string(), encoding: "utf8", data: s.clone().into_bytes(), original_chars });
            Value::String(COLD_SPILL_NOTICE.into())
        }
        Value::Object(_) if is_arguments_sentinel(value) => value.clone(),
        Value::Array(items) => {
            if !contains_resident(value, key) {
                return if json_len(value) >= MIN_CHARS { spill_json(value, path, writes) } else { value.clone() };
            }
            Value::Array(items.iter().enumerate().map(|(i, v)| subtree(v, &join(path, &i.to_string()), key, writes)).collect())
        }
        Value::Object(map) => {
            if !contains_resident(value, key) {
                return if json_len(value) >= MIN_CHARS { spill_json(value, path, writes) } else { value.clone() };
            }
            Value::Object(map.iter().map(|(k, v)| (k.clone(), subtree(v, &join(path, k), Some(k), writes))).collect())
        }
        _ => value.clone(),
    }
}

/// 원본 `coldSpillContentBlock`.
fn block(value: &Value, path: &str, writes: &mut Vec<Spill>) -> Value {
    let Some(map) = value.as_object() else { return value.clone() };
    let Some(kind) = map.get("type").and_then(Value::as_str) else { return value.clone() };
    let replace = |map: &Map<String, Value>, changes: Vec<(&str, Value)>| {
        let mut next = map.clone();
        for (k, v) in changes {
            next.insert(k.to_string(), v);
        }
        Value::Object(next)
    };
    match kind {
        "image" => value.clone(),
        "text" => match map.get("text").and_then(Value::as_str) {
            Some(text) if resident_text(text, Some("text")) => {
                let text_path = join(path, "text");
                writes.push(Spill { path: text_path, encoding: "utf8", data: text.as_bytes().to_vec(), original_chars: text.len() });
                replace(map, vec![("text", Value::String(COLD_SPILL_NOTICE.into()))])
            }
            _ => value.clone(),
        },
        "thinking" => {
            let mut changes = Vec::new();
            for field in ["thinking", "thinkingSignature"] {
                if let Some(v) = map.get(field) {
                    let next = subtree(v, &join(path, field), Some(field), writes);
                    if &next != v {
                        changes.push((field, next));
                    }
                }
            }
            if changes.is_empty() { value.clone() } else { replace(map, changes) }
        }
        // 원본은 이 글이 메모리 속 표지(객체)라 글이 아니어서 그대로 둔다.
        "redactedThinking" => value.clone(),
        "toolCall" => match map.get("arguments") {
            Some(args) if !is_arguments_sentinel(args) => {
                let next = subtree(args, &join(path, "arguments"), Some("arguments"), writes);
                if &next == args { value.clone() } else { replace(map, vec![("arguments", next)]) }
            }
            _ => value.clone(),
        },
        _ => {
            let mut changed = false;
            let next: Map<String, Value> = map
                .iter()
                .map(|(k, child)| {
                    if k == "type" {
                        return (k.clone(), child.clone());
                    }
                    let replaced = subtree(child, &join(path, k), Some(k), writes);
                    changed |= &replaced != child;
                    (k.clone(), replaced)
                })
                .collect();
            if changed { Value::Object(next) } else { value.clone() }
        }
    }
}

/// 원본 `coldSpillContentBlocks`: 표지가 없는 배열에서는 이어진 글 블록을 한 덩어리로 보고 합친 길이로 가른다.
fn blocks(items: &[Value], path: &str, writes: &mut Vec<Spill>) -> Vec<Value> {
    let whole = Value::Array(items.to_vec());
    if !contains_resident(&whole, Some("content")) {
        let mut merged: Vec<Value> = Vec::new();
        let mut changed = false;
        let mut i = 0;
        while i < items.len() {
            let is_text = |v: &Value| v.get("type").and_then(Value::as_str) == Some("text") && v.get("text").is_some_and(Value::is_string);
            if is_text(&items[i]) {
                let start = i;
                let mut joined = String::new();
                while i < items.len() && is_text(&items[i]) {
                    joined.push_str(items[i].get("text").and_then(Value::as_str).unwrap_or_default());
                    i += 1;
                }
                if utf16_len(&joined) >= MIN_CHARS {
                    changed = true;
                    let text_path = join(&join(path, &start.to_string()), "text");
                    writes.push(Spill { path: text_path, encoding: "utf8", original_chars: utf16_len(&joined), data: joined.into_bytes() });
                    let mut first = items[start].as_object().cloned().unwrap_or_default();
                    first.insert("text".into(), Value::String(COLD_SPILL_NOTICE.into()));
                    merged.push(Value::Object(first));
                } else {
                    merged.extend(items[start..i].iter().cloned());
                }
                continue;
            }
            let replaced = block(&items[i], &join(path, &i.to_string()), writes);
            changed |= replaced != items[i];
            merged.push(replaced);
            i += 1;
        }
        if changed {
            return merged;
        }
    }
    items.iter().enumerate().map(|(i, b)| block(b, &join(path, &i.to_string()), writes)).collect()
}

/// 작업(`task`) 도구 결과의 `details`: `usage`는 이어 열 때 읽으므로 덜어 내지 않는다(원본 `preserveTaskUsageWhenColdSpilling`).
fn task_details(details: &Value, path: &str, writes: &mut Vec<Spill>) -> Value {
    let Some(map) = details.as_object() else { return subtree(details, path, Some("details"), writes) };
    Value::Object(map.iter().map(|(k, v)| if k == "usage" { (k.clone(), v.clone()) } else { (k.clone(), subtree(v, &join(path, k), Some(k), writes)) }).collect())
}

/// 엔트리 하나에서 덜어 낼 본문을 가려낸다(원본 `#coldSpillClone`). 덜어 낼 것이 없으면 `None`.
/// 돌려주는 값은 본문을 자리표시 글로 바꾼 엔트리(아직 `evictedContent` 표지는 없다)와 블롭으로 옮길 내용들이다.
pub fn cold_spill_entry(entry: &Value) -> Option<(Value, Vec<Spill>)> {
    let mut writes = Vec::new();
    let mut next = entry.as_object()?.clone();
    match entry.get("type").and_then(Value::as_str)? {
        "message" => {
            let message = entry.get("message")?.as_object()?;
            let mut changes: Vec<(&str, Value)> = Vec::new();
            if let Some(Value::Array(content)) = message.get("content") {
                let nc = Value::Array(blocks(content, "message.content", &mut writes));
                if message.get("content") != Some(&nc) {
                    changes.push(("content", nc));
                }
            }
            if let Some(details) = message.get("details") {
                let is_task = message.get("role").and_then(Value::as_str) == Some("toolResult") && message.get("toolName").and_then(Value::as_str) == Some("task");
                let nd = if is_task { task_details(details, "message.details", &mut writes) } else { subtree(details, "message.details", Some("details"), &mut writes) };
                if &nd != details {
                    changes.push(("details", nd));
                }
            }
            let mut message = message.clone();
            for (k, v) in changes {
                message.insert(k.to_string(), v);
            }
            next.insert("message".into(), Value::Object(message));
        }
        // 글 내용은 원본에서 메모리 속 표지라 덜어 내지 않는다. 블록 배열만 덜어 낸다.
        "custom_message" => {
            if let Some(Value::Array(content)) = entry.get("content") {
                next.insert("content".into(), Value::Array(blocks(content, "custom_message.content", &mut writes)));
            }
        }
        _ => return None,
    }
    if writes.is_empty() { None } else { Some((Value::Object(next), writes)) }
}

/// `evictedContent` 표지(원본 `EvictedContentMarker`). `payloads`는 `(경로, 블롭 정보)`를 적은 차례로 받는다.
pub fn marker(evicted_at_ms: u64, compaction_entry_id: &str, first_kept_entry_id: &str, payloads: Vec<(String, Value)>) -> Value {
    json!({
        "evictedAt": evicted_at_ms,
        "reason": "compacted_history",
        "compactionEntryId": compaction_entry_id,
        "firstKeptEntryId": first_kept_entry_id,
        "payloads": Value::Object(payloads.into_iter().collect()),
        "pathEncoding": "v1",
    })
}

/// 블롭 저장소(`<agent>/blobs`)에 내용을 두고 sha256(소문자 16진)을 돌려준다. 폴더는 0700, 파일은 0600이다.
/// 같은 해시의 파일이 이미 있으면 내용이 맞는지만 본다.
pub fn write_blob(dir: &std::path::Path, data: &[u8]) -> std::io::Result<String> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let hash: String = sha256(data).iter().map(|b| format!("{b:02x}")).collect();
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let file = dir.join(&hash);
    match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&file) {
        Ok(mut f) => {
            f.write_all(data)?;
            f.sync_all()?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            if std::fs::read(&file)? != data {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("블롭 {hash}의 내용이 해시와 맞지 않습니다")));
            }
        }
        Err(e) => return Err(e),
    }
    Ok(hash)
}

/// 블롭 한 개를 두고 `payloads`에 적을 `cold_spill` 참조를 돌려준다(원본 `ColdSpillRef`).
pub fn put_blob(dir: &std::path::Path, spill: &Spill) -> std::io::Result<Value> {
    let hash = write_blob(dir, &spill.data)?;
    Ok(json!({
        "kind": "cold_spill",
        "ref": format!("blob:sha256:{hash}"),
        "encoding": spill.encoding,
        "originalChars": spill.original_chars,
        "sha256": hash,
        "bytes": spill.data.len(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn long(c: char, n: usize) -> String {
        std::iter::repeat_n(c, n).collect()
    }

    #[test]
    fn 도구_결과의_긴_글은_바이트_길이로_옮기고_짧은_엔트리는_그대로다() {
        let text = format!("{}끝", long('a', 1100));
        let entry = json!({"type": "message", "id": "a", "message": {"role": "toolResult", "toolName": "read", "content": [{"type": "text", "text": text}], "details": {"truncation": {"content": text, "totalLines": 3}}}});
        let (next, writes) = cold_spill_entry(&entry).expect("옮길 것이 있다");
        assert_eq!(next["message"]["content"][0]["text"], COLD_SPILL_NOTICE);
        assert_eq!(next["message"]["details"]["truncation"]["content"], COLD_SPILL_NOTICE);
        assert_eq!(next["message"]["details"]["truncation"]["totalLines"], 3, "짧은 값은 그대로");
        let paths: Vec<&str> = writes.iter().map(|w| w.path.as_str()).collect();
        assert_eq!(paths, ["message.content.0.text", "message.details.truncation.content"]);
        // 표지였을 글은 UTF-8 바이트 수가 originalChars다(원본 실측: 글자 수와 다르다).
        assert_eq!(writes[0].original_chars, text.len());
        assert!(writes[0].original_chars > utf16_len(&text));
        let short = json!({"type": "message", "message": {"role": "user", "content": [{"type": "text", "text": "hi"}]}});
        assert!(cold_spill_entry(&short).is_none());
    }

    #[test]
    fn 글이_없는_큰_details는_json으로_옮긴다() {
        let details: Vec<Value> = (0..200).map(|i| json!({"line": i, "x": "short"})).collect();
        let entry = json!({"type": "message", "message": {"role": "toolResult", "toolName": "bash", "content": [], "details": {"rows": details}}});
        let (next, writes) = cold_spill_entry(&entry).unwrap();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].encoding, "json");
        assert_eq!(writes[0].path, "message.details");
        assert_eq!(next["message"]["details"][ARGUMENTS_SENTINEL_KEY], true);
        assert_eq!(next["message"]["details"]["refPath"], "message.details");
    }

    #[test]
    fn 작업_도구의_usage와_도구_호출_인자() {
        let entry = json!({"type": "message", "message": {"role": "toolResult", "toolName": "task", "content": [], "details": {"usage": {"input": 1}, "output": long('z', 1500)}}});
        let (next, writes) = cold_spill_entry(&entry).unwrap();
        assert_eq!(next["message"]["details"]["usage"], json!({"input": 1}), "usage는 덜어 내지 않는다");
        assert_eq!(writes[0].path, "message.details.output");
        let call = json!({"type": "message", "message": {"role": "assistant", "content": [{"type": "toolCall", "id": "t", "name": "write", "arguments": {"path": "a", "content": long('q', 1300)}}]}});
        let (next, writes) = cold_spill_entry(&call).unwrap();
        assert_eq!(writes[0].path, "message.content.0.arguments.content");
        assert_eq!(next["message"]["content"][0]["arguments"]["path"], "a");
    }

    #[test]
    fn 이어진_짧은_글_블록은_합친_길이로_가른다() {
        let content: Vec<Value> = (0..3).map(|_| json!({"type": "text", "text": long('m', 500)})).collect();
        let entry = json!({"type": "custom_message", "customType": "x", "content": content, "display": false});
        let (next, writes) = cold_spill_entry(&entry).unwrap();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].path, "custom_message.content.0.text");
        assert_eq!(writes[0].original_chars, 1500, "표지가 아닌 글은 UTF-16 길이");
        assert_eq!(next["content"].as_array().unwrap().len(), 1);
        // 글 내용(문자열)인 custom_message는 원본이 덜어 내지 않는다.
        assert!(cold_spill_entry(&json!({"type": "custom_message", "content": long('k', 3000)})).is_none());
    }

    #[test]
    fn 경로_조각의_점과_역슬래시는_막는다() {
        assert_eq!(join("message.details", "a.b"), "message.details.a\\.b");
        assert_eq!(join("m", "c\\d"), "m.c\\\\d");
    }

    #[test]
    fn 블롭은_해시_이름으로_두고_같은_내용은_다시_쓰지_않는다() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = dir.path().join("blobs");
        let spill = Spill { path: "p".into(), encoding: "utf8", data: b"abc".to_vec(), original_chars: 3 };
        let r = put_blob(&blobs, &spill).unwrap();
        assert_eq!(r["ref"], "blob:sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(r["bytes"], 3);
        assert_eq!(put_blob(&blobs, &spill).unwrap(), r);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&blobs).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(blobs.join("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")).unwrap().permissions().mode() & 0o777, 0o600);
    }
}

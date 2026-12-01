//! 저장된 세션 기록의 최신 recap 읽기(읽기 전용). 원본 `session/session-manager.ts`의 `readCurrentSessionRecap`·
//! `readSessionLinesReverse`·`classifyRecapScanLine`(7383-7660), `session/recap.ts`의 `classifyRecapRecord`·
//! `CurrentSessionRecapWalker`, `sdk/session-recap.ts`의 `validateSessionRecap`, `sdk/session-list.ts`의
//! `sessionListSavedSessionRecap`을 옮겼다.
//!
//! 쓰기·잠금·복구는 하지 않는다. 기록 끝에서 거꾸로 읽어 현재 가지의 마지막 대화 항목을 요약한 recap만 돌려주고,
//! 읽는 동안 기록 파일 신원이 바뀌었거나 모양이 정식 적재기와 다르면 아무것도 돌려주지 않는다(`None`).
//!
//! 원본과 다른 점: 줄 안의 짝 없는 서로게이트 이스케이프(`\ud800`)는 JS가 읽고 recap 검증에서 거르지만 여기서는 줄 전체가 틀린 것으로 본다(둘 다 recap 없음).

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::managed_scope::FileId;

const CURRENT_SESSION_VERSION: u64 = 5;
const TAIL_CHUNK_BYTES: usize = 64 * 1024;
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_SCANNED_LINES: usize = 100_000;
const MAX_CANDIDATES: usize = 256;
const RECAP_ENTRY: &str = "session_recap";

const NON_CONVERSATION: &[&str] = &["thinking_level_change", "model_change", "service_tier_change", "configured_model_chain", "compaction", "custom", "label", "ttsr_injection", "mcp_tool_selection", "discovered_builtin_tool_selection", "session_init", "mode_change"];
const OTHER_ENTRY_TYPES: &[&str] = &["message", "custom_message", "branch_summary"];
const NON_ENTRY_RECORDS: &[&str] = &["session", "header_patch", "entry_patch"];

// ---- recap 값 검증(sdk/session-recap.ts) ----

fn forbidden(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{200B}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}')
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn valid_text(text: &str) -> bool {
    !text.is_empty() && text == text.trim() && !text.chars().any(forbidden) && utf16_len(text) <= 720 && text.chars().count() <= 120 && text.len() <= 720
}

fn is_token(value: &Value) -> Option<&str> {
    let s = value.as_str()?;
    (!s.is_empty() && utf16_len(s) <= 200 && s == s.trim() && !s.chars().any(forbidden)).then_some(s)
}

/// `new Date(Date.parse(v)).toISOString() === v`: `YYYY-MM-DDTHH:MM:SS.mmmZ` 형식이고 달력상 올바른 시각.
fn canonical_iso_time(value: &str) -> bool {
    let b = value.as_bytes();
    if b.len() != 24 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' || b[19] != b'.' || b[23] != b'Z' {
        return false;
    }
    let num = |from: usize, to: usize| -> Option<u32> {
        let part = &value[from..to];
        part.bytes().all(|c| c.is_ascii_digit()).then(|| part.parse().ok()).flatten()
    };
    let (Some(year), Some(month), Some(day), Some(hour), Some(minute), Some(second), Some(_)) = (num(0, 4), num(5, 7), num(8, 10), num(11, 13), num(14, 16), num(17, 19), num(20, 23)) else { return false };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => 28 + u32::from(leap),
        _ => return false,
    };
    (1..=days).contains(&day) && hour < 24 && minute < 60 && second < 60
}

fn exact_keys(object: &Map<String, Value>, keys: &[&str]) -> bool {
    object.len() == keys.len() && keys.iter().all(|k| object.contains_key(*k))
}

/// 원본 `validateSessionRecap`. 통과하면 키 순서를 고정한 새 객체.
fn validate_recap(value: &Value) -> Option<Map<String, Value>> {
    let object = value.as_object()?;
    if !exact_keys(object, &["schemaVersion", "text", "sourceEntryId", "requestEntryId", "model", "generatedAt"]) || object.get("schemaVersion") != Some(&json!(1)) {
        return None;
    }
    let text = object.get("text")?.as_str().filter(|t| valid_text(t))?;
    let source = is_token(object.get("sourceEntryId")?)?;
    let request = is_token(object.get("requestEntryId")?)?;
    if source == request {
        return None;
    }
    let model = object.get("model")?.as_object().filter(|m| exact_keys(m, &["provider", "id"]))?;
    let (provider, id) = (is_token(model.get("provider")?)?, is_token(model.get("id")?)?);
    let generated = object.get("generatedAt")?.as_str().filter(|g| canonical_iso_time(g))?;
    let mut out = Map::new();
    out.insert("schemaVersion".into(), json!(1));
    out.insert("text".into(), json!(text));
    out.insert("sourceEntryId".into(), json!(source));
    out.insert("requestEntryId".into(), json!(request));
    out.insert("model".into(), json!({"provider": provider, "id": id}));
    out.insert("generatedAt".into(), json!(generated));
    Some(out)
}

fn recap_entry_id_ok(id: &str) -> bool {
    let b = id.as_bytes();
    !b.is_empty() && b.len() <= 128 && b[0].is_ascii_alphanumeric() && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

/// 원본 `sessionListSavedSessionRecap`: 읽어 온 recap을 다시 엄격히 검증해 `savedSession.recap`의 모양으로 만든다.
pub(crate) fn saved_session_recap(value: &Map<String, Value>) -> Option<Value> {
    if value.len() != 8 || !["schemaVersion", "text", "sourceEntryId", "requestEntryId", "model", "generatedAt", "source", "entryId"].iter().all(|k| value.contains_key(*k)) || value.get("source") != Some(&json!("model")) {
        return None;
    }
    let entry_id = value.get("entryId")?.as_str().filter(|id| recap_entry_id_ok(id))?;
    let payload: Map<String, Value> = value.iter().filter(|(k, _)| k.as_str() != "source" && k.as_str() != "entryId").map(|(k, v)| (k.clone(), v.clone())).collect();
    let mut recap = validate_recap(&Value::Object(payload))?;
    recap.insert("source".into(), json!("model"));
    recap.insert("entryId".into(), json!(entry_id));
    Some(Value::Object(recap))
}

// ---- 줄 분류(session/recap.ts, session-manager.ts) ----

#[derive(Clone)]
struct Lineage {
    id: String,
    kind: String,
    custom_type: Option<String>,
    data: Option<Value>,
    role: Option<String>,
    stop_reason: Option<String>,
}

enum Scan {
    Entry(Lineage, Option<String>),
    Patch(String, Option<(Value, Value)>),
    Skip,
    Invalid,
}

fn classify_record(record: &Value) -> Scan {
    let Some(value) = record.as_object() else { return Scan::Invalid };
    let Some(kind) = value.get("type").and_then(Value::as_str) else { return Scan::Invalid };
    if NON_ENTRY_RECORDS.contains(&kind) {
        return Scan::Skip;
    }
    if !NON_CONVERSATION.contains(&kind) && !OTHER_ENTRY_TYPES.contains(&kind) {
        return Scan::Invalid;
    }
    let Some(id) = value.get("id").and_then(Value::as_str).filter(|i| !i.is_empty()) else { return Scan::Invalid };
    let parent = match value.get("parentId") {
        Some(Value::Null) => None,
        Some(Value::String(p)) => Some(p.clone()),
        _ => return Scan::Invalid,
    };
    if !value.get("timestamp").is_some_and(Value::is_string) {
        return Scan::Invalid;
    }
    let mut entry = Lineage { id: id.to_string(), kind: kind.to_string(), custom_type: None, data: None, role: None, stop_reason: None };
    if kind == "custom" {
        let Some(custom_type) = value.get("customType").and_then(Value::as_str) else { return Scan::Invalid };
        entry.custom_type = Some(custom_type.to_string());
        entry.data = value.get("data").cloned();
    } else if kind == "message" {
        let Some(message) = value.get("message").and_then(Value::as_object) else { return Scan::Invalid };
        let Some(role) = message.get("role").and_then(Value::as_str) else { return Scan::Invalid };
        entry.role = Some(role.to_string());
        if role == "assistant" {
            entry.stop_reason = message.get("stopReason").and_then(Value::as_str).map(str::to_string);
        }
    }
    Scan::Entry(entry, parent)
}

/// 원본 `TextDecoder("utf-8", {fatal: true})`(BOM은 벗긴다) + `JSON.parse`.
fn strict_json(bytes: &[u8]) -> Option<Value> {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    serde_json::from_str(std::str::from_utf8(bytes).ok()?).ok()
}

fn classify_scan_line(bytes: &[u8]) -> Scan {
    let Some(value) = strict_json(bytes) else { return Scan::Invalid };
    if let Some(object) = value.as_object()
        && object.get("type").and_then(Value::as_str) == Some("entry_patch")
    {
        // 원본 `isEntryPatchRecord`.
        let patch = object.get("patch").and_then(Value::as_object);
        let well_formed = object.get("entryId").is_some_and(Value::is_string)
            && object.keys().all(|k| matches!(k.as_str(), "type" | "entryId" | "patch"))
            && patch.is_some_and(|p| p.keys().all(|k| k == "message") && p.get("message").is_none_or(Value::is_object));
        if !well_formed {
            return Scan::Invalid;
        }
        let entry_id = object["entryId"].as_str().unwrap_or_default().to_string();
        let message = patch.and_then(|p| p.get("message")).and_then(Value::as_object).map(|m| (m.get("role").cloned().unwrap_or(Value::Null), m.get("stopReason").cloned().unwrap_or(Value::Null)));
        return Scan::Patch(entry_id, message);
    }
    classify_record(&value)
}

// ---- 현재 recap 걷기(session/recap.ts `CurrentSessionRecapWalker`) ----

fn is_final_assistant(e: &Lineage) -> bool {
    e.kind == "message" && e.role.as_deref() == Some("assistant") && e.stop_reason.as_deref() == Some("stop")
}

#[derive(Default)]
struct Walker {
    request_phase: bool,
    candidates: Vec<(Map<String, Value>, String)>,
    user_ids: HashSet<String>,
    done: bool,
    result: Option<Value>,
}

impl Walker {
    fn push(&mut self, entry: &Lineage) {
        if self.done {
            return;
        }
        if !self.request_phase {
            if NON_CONVERSATION.contains(&entry.kind.as_str()) {
                if entry.kind == "custom" && entry.custom_type.as_deref() == Some(RECAP_ENTRY) {
                    if let Some(data) = entry.data.as_ref().and_then(validate_recap) {
                        self.candidates.push((data, entry.id.clone()));
                    }
                    if self.candidates.len() > MAX_CANDIDATES {
                        self.candidates.clear();
                        self.done = true;
                    }
                }
                return;
            }
            let anchor_id = entry.id.clone();
            let keep_final = is_final_assistant(entry);
            self.candidates.retain(|(data, _)| keep_final && data.get("sourceEntryId").and_then(Value::as_str) == Some(anchor_id.as_str()));
            self.request_phase = true;
            if self.candidates.is_empty() {
                self.done = true;
            }
            return;
        }
        if entry.kind == "message" && entry.role.as_deref() == Some("user") {
            if self.candidates.iter().any(|(data, _)| data.get("requestEntryId").and_then(Value::as_str) == Some(entry.id.as_str())) {
                self.user_ids.insert(entry.id.clone());
            }
            if let Some((first, _)) = self.candidates.first()
                && first.get("requestEntryId").and_then(Value::as_str).is_some_and(|r| self.user_ids.contains(r))
            {
                self.settle();
            }
        }
    }

    fn finish(mut self) -> Option<Value> {
        if !self.done {
            self.settle();
        }
        self.result
    }

    fn settle(&mut self) {
        let found = self.candidates.iter().find(|(data, _)| data.get("requestEntryId").and_then(Value::as_str).is_some_and(|r| self.user_ids.contains(r)));
        if let Some((data, entry_id)) = found {
            let mut out = data.clone();
            out.insert("entryId".into(), json!(entry_id));
            out.insert("source".into(), json!("model"));
            self.result = Some(Value::Object(out));
        }
        self.done = true;
    }
}

// ---- 거꾸로 줄 읽기 ----

enum TailLine {
    Text(Vec<u8>),
    Oversized,
}

/// 원본 `readSessionLinesReverse`: 빈 줄은 건너뛰고 새것부터 낸다. 읽는 도중 짧게 읽히면 `Err`(= 닫힌 채 실패).
fn lines_reverse(file: &std::fs::File, size: u64, mut each: impl FnMut(TailLine) -> bool) -> std::io::Result<()> {
    let mut buffer = vec![0u8; (size as usize).min(TAIL_CHUNK_BYTES)];
    let mut pieces: Vec<Vec<u8>> = Vec::new();
    let mut line_bytes = 0usize;
    let mut oversized = false;
    let add = |piece: &[u8], pieces: &mut Vec<Vec<u8>>, line_bytes: &mut usize, oversized: &mut bool| {
        if piece.is_empty() {
            return;
        }
        *line_bytes += piece.len();
        if *oversized {
            return;
        }
        if *line_bytes > MAX_LINE_BYTES {
            *oversized = true;
            pieces.clear();
            return;
        }
        pieces.push(piece.to_vec());
    };
    fn flush(pieces: &mut Vec<Vec<u8>>, line_bytes: &mut usize, oversized: &mut bool) -> Option<TailLine> {
        if *line_bytes == 0 {
            return None;
        }
        let line = if *oversized { TailLine::Oversized } else { TailLine::Text(pieces.iter().rev().flatten().copied().collect()) };
        pieces.clear();
        *line_bytes = 0;
        *oversized = false;
        Some(line)
    }
    let mut position = size;
    while position > 0 {
        let start = position.saturating_sub(buffer.len() as u64);
        let length = (position - start) as usize;
        file.read_exact_at(&mut buffer[..length], start).map_err(|_| std::io::Error::other("session_recap_short_read"))?;
        let mut end = length;
        while end > 0 {
            let Some(newline) = buffer[..end].iter().rposition(|b| *b == b'\n') else { break };
            add(&buffer[newline + 1..end], &mut pieces, &mut line_bytes, &mut oversized);
            if let Some(line) = flush(&mut pieces, &mut line_bytes, &mut oversized)
                && !each(line)
            {
                return Ok(());
            }
            end = newline;
        }
        add(&buffer[..end], &mut pieces, &mut line_bytes, &mut oversized);
        position = start;
    }
    if let Some(line) = flush(&mut pieces, &mut line_bytes, &mut oversized) {
        each(line);
    }
    Ok(())
}

/// 원본 `hasCurrentSessionHeader`: 열어 둔 서술자에서 첫 줄만 읽어 현재 버전의 세션 머리글인지 본다.
fn has_current_header(file: &std::fs::File, size: u64) -> bool {
    let mut collected: Vec<u8> = Vec::new();
    let mut position = 0u64;
    let mut chunk = vec![0u8; (size as usize).min(TAIL_CHUNK_BYTES)];
    while position < size {
        let length = (chunk.len() as u64).min(size - position) as usize;
        if file.read_exact_at(&mut chunk[..length], position).is_err() {
            return false;
        }
        let newline = chunk[..length].iter().position(|b| *b == b'\n');
        let used = newline.unwrap_or(length);
        if collected.len() + used > MAX_LINE_BYTES {
            return false;
        }
        collected.extend_from_slice(&chunk[..used]);
        position += length as u64;
        if newline.is_some() {
            break;
        }
    }
    strict_json(&collected).is_some_and(|h| h.get("type").and_then(Value::as_str) == Some("session") && h.get("version").and_then(Value::as_u64) == Some(CURRENT_SESSION_VERSION))
}

fn matches_identity(meta: &std::fs::Metadata, expected: &FileId) -> bool {
    meta.is_file() && FileId { dev: meta.dev(), ino: meta.ino(), nlink: meta.nlink(), size: meta.size(), mtime_ns: i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()), ctime_ns: i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()) } == *expected
}

/// 원본 `SessionManager.readSessionRecapReadOnly`(`readCurrentSessionRecap`): 신원이 같은 기록에서만 읽는다.
/// 돌려주는 값은 `saved_session_recap`에 넘기기 전의 걷기 결과(키 `entryId`·`source` 포함).
pub(crate) fn read_current_recap(path: &Path, expected: &FileId) -> Option<Map<String, Value>> {
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).ok()?;
    let initial = file.metadata().ok()?;
    if !initial.is_file() || !matches_identity(&initial, expected) || initial.size() == 0 {
        return None;
    }
    let size = initial.size();
    if !has_current_header(&file, size) {
        return None;
    }
    let mut wanted: Option<String> = None;
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut patches: HashMap<String, (Value, Value)> = HashMap::new();
    let mut scanned = 0usize;
    let mut walker = Walker::default();
    let mut failed = false;
    let read = lines_reverse(&file, size, |line| {
        let TailLine::Text(bytes) = line else {
            failed = true;
            return false;
        };
        scanned += 1;
        if scanned > MAX_SCANNED_LINES {
            failed = true;
            return false;
        }
        match classify_scan_line(&bytes) {
            Scan::Invalid => {
                failed = true;
                false
            }
            Scan::Skip => true,
            Scan::Patch(entry_id, message) => {
                if let Some(facts) = message
                    && !seen_ids.contains(&entry_id)
                    && !patches.contains_key(&entry_id)
                {
                    patches.insert(entry_id, facts);
                }
                true
            }
            Scan::Entry(mut entry, parent) => {
                if seen_ids.contains(&entry.id) || parent.as_ref().is_some_and(|p| seen_ids.contains(p)) {
                    failed = true;
                    return false;
                }
                seen_ids.insert(entry.id.clone());
                if let Some((role, stop_reason)) = patches.remove(&entry.id)
                    && entry.kind == "message"
                {
                    let Some(role) = role.as_str() else {
                        failed = true;
                        return false;
                    };
                    entry.role = Some(role.to_string());
                    entry.stop_reason = (role == "assistant").then(|| stop_reason.as_str().map(str::to_string)).flatten();
                }
                let target = wanted.get_or_insert_with(|| entry.id.clone()).clone();
                if entry.id != target {
                    return true;
                }
                walker.push(&entry);
                match parent {
                    Some(parent) if !walker.done => {
                        wanted = Some(parent);
                        true
                    }
                    _ => false,
                }
            }
        }
    });
    if read.is_err() || failed {
        return None;
    }
    if !matches_identity(&file.metadata().ok()?, expected) || !matches_identity(&std::fs::symlink_metadata(path).ok()?, expected) {
        return None;
    }
    walker.finish().and_then(|v| match v {
        Value::Object(o) => Some(o),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, parent: Option<&str>, body: Value) -> String {
        let mut o = json!({"id": id, "parentId": parent, "timestamp": "2026-01-01T00:00:00.000Z"});
        o.as_object_mut().unwrap().extend(body.as_object().unwrap().clone());
        o.to_string()
    }

    fn recap_data() -> Value {
        json!({"schemaVersion": 1, "text": "요약 한 줄", "sourceEntryId": "a1", "requestEntryId": "u1", "model": {"provider": "p", "id": "m"}, "generatedAt": "2026-01-01T00:00:00.000Z"})
    }

    fn write(dir: &Path, lines: &[String], version: u64) -> (std::path::PathBuf, FileId) {
        let path = dir.join("t.jsonl");
        let mut text = format!("{}\n", json!({"type": "session", "version": version, "id": "s", "cwd": "/x"}));
        for l in lines {
            text.push_str(l);
            text.push('\n');
        }
        std::fs::write(&path, text).unwrap();
        let m = std::fs::metadata(&path).unwrap();
        let id = FileId { dev: m.dev(), ino: m.ino(), nlink: m.nlink(), size: m.size(), mtime_ns: i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec()), ctime_ns: i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec()) };
        (path, id)
    }

    fn lines(extra: Vec<String>) -> Vec<String> {
        let mut out = vec![
            entry("u1", None, json!({"type": "message", "message": {"role": "user"}})),
            entry("a1", Some("u1"), json!({"type": "message", "message": {"role": "assistant", "stopReason": "stop"}})),
            entry("r1", Some("a1"), json!({"type": "custom", "customType": "session_recap", "data": recap_data()})),
        ];
        out.extend(extra);
        out
    }

    #[test]
    fn 현재_recap은_마지막_대화_항목을_요약할_때만_나온다() {
        let dir = tempfile::tempdir().unwrap();
        let (path, id) = write(dir.path(), &lines(vec![]), 5);
        let got = read_current_recap(&path, &id).expect("recap");
        assert_eq!(got["entryId"], "r1");
        let saved = saved_session_recap(&got).expect("saved");
        let keys: Vec<&str> = saved.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["schemaVersion", "text", "sourceEntryId", "requestEntryId", "model", "generatedAt", "source", "entryId"]);
        // 뒤에 대화가 더 이어지면 낡은 recap.
        let more = lines(vec![entry("u2", Some("r1"), json!({"type": "message", "message": {"role": "user"}}))]);
        let (path, id) = write(dir.path(), &more, 5);
        assert!(read_current_recap(&path, &id).is_none());
        // 비대화 항목(모델 변경)은 recap을 낡게 하지 않는다.
        let still = lines(vec![entry("m1", Some("r1"), json!({"type": "model_change", "model": "x"}))]);
        let (path, id) = write(dir.path(), &still, 5);
        assert!(read_current_recap(&path, &id).is_some());
    }

    #[test]
    fn 버전_신원_모양이_틀리면_없다() {
        let dir = tempfile::tempdir().unwrap();
        let (path, id) = write(dir.path(), &lines(vec![]), 4);
        assert!(read_current_recap(&path, &id).is_none(), "현재 버전이 아닌 머리글");
        let (path, mut id) = write(dir.path(), &lines(vec![]), 5);
        id.size += 1;
        assert!(read_current_recap(&path, &id).is_none(), "신원 불일치");
        let (path, id) = write(dir.path(), &lines(vec!["not json".into()]), 5);
        assert!(read_current_recap(&path, &id).is_none(), "깨진 줄");
        let bad = {
            let mut data = recap_data();
            data["text"] = json!(" 앞 공백");
            lines(vec![]).into_iter().take(2).chain([entry("r1", Some("a1"), json!({"type": "custom", "customType": "session_recap", "data": data}))]).collect::<Vec<_>>()
        };
        let (path, id) = write(dir.path(), &bad, 5);
        assert!(read_current_recap(&path, &id).is_none(), "검증 실패 recap");
    }

    #[test]
    fn 검증_경계() {
        assert!(canonical_iso_time("2026-02-28T23:59:59.999Z"));
        assert!(!canonical_iso_time("2026-02-30T00:00:00.000Z"));
        assert!(!canonical_iso_time("2026-01-01T00:00:00Z"));
        assert!(valid_text(&"가".repeat(120)));
        assert!(!valid_text(&"가".repeat(121)));
        assert!(!valid_text("줄\n바꿈"));
    }
}

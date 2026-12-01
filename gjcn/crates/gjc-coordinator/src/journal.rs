//! 이벤트 저널. 원본 `server.ts` 1836-1860(경로), 1948-2190(파싱·색인·스냅샷·꼬리 수리), 2535-2675(`appendCoordinatorEvent`).
//! 저널은 `<네임스페이스>/projections/events/` 아래에 있다(정식 WAL 쪽 `events/`와 다른 디렉터리다, 실측).
//! 원본 프로세스가 같은 파일을 같은 잠금(`event-journal.lock`)으로 쥐므로 형식과 쓰기 순서를 그대로 따른다.

use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use gjc_sdk_state::durability::{ensure_dir, write_atomic};
use gjc_sdk_state::file_lock::{FileLockOptions, with_file_lock};
use gjc_sdk_state::js::js_json;
use serde_json::{Map, Value, json};

use crate::errors::Failure;
use crate::public::{bound_summary, sha256_hex};

/// 원본 `Number.isSafeInteger` 상한.
const MAX_SAFE: u64 = (1 << 53) - 1;

pub fn events_dir(projections: &Path) -> PathBuf {
    projections.join("events")
}
fn journal_file(projections: &Path) -> PathBuf {
    events_dir(projections).join("event-journal.jsonl")
}
fn sequence_file(projections: &Path) -> PathBuf {
    events_dir(projections).join("latest-seq.json")
}
fn legacy_index_file(projections: &Path) -> PathBuf {
    events_dir(projections).join("event-journal-index.v1.json")
}
fn migration_file(projections: &Path) -> PathBuf {
    events_dir(projections).join("event-journal-index.v1.migrated.json")
}
fn stable_index_file(projections: &Path, event_id: &str) -> PathBuf {
    events_dir(projections).join("event-index").join(format!("{}.json", sha256_hex(event_id)))
}
fn lock_file(projections: &Path) -> PathBuf {
    events_dir(projections).join("event-journal.lock")
}

fn fail(error: impl std::fmt::Display) -> Failure {
    Failure::message(error.to_string())
}

/// 원본 `readJsonFile`: 없으면 `None`, 파싱 실패는 오류.
pub fn read_json(file: &Path) -> Result<Option<Value>, Failure> {
    match fs::read(file) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| fail(format!("invalid coordinator projection {}: {e}", file.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(fail(e)),
    }
}

/// 원본 `writeJournalJsonAtomic`: 한 줄 JSON과 개행.
fn write_json_atomic(file: &Path, value: &Value) -> Result<(), Failure> {
    write_atomic(file, &format!("{}\n", js_json(value, None))).map_err(fail)
}

fn safe_u64(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_u64).filter(|n| *n <= MAX_SAFE)
}

/// `Date.parse`가 유한한 값을 내는 ISO 8601 시각만 받는다(저널은 `toISOString()`으로만 쓰인다).
fn iso_timestamp_valid(text: &str) -> bool {
    let b = text.as_bytes();
    let digits = |range: std::ops::Range<usize>| b.get(range).is_some_and(|s| s.iter().all(u8::is_ascii_digit));
    if b.len() < 20 || !digits(0..4) || b[4] != b'-' || !digits(5..7) || b[7] != b'-' || !digits(8..10) || b[10] != b'T' || !digits(11..13) || b[13] != b':' || !digits(14..16) || b[16] != b':' || !digits(17..19) {
        return false;
    }
    let rest = &text[19..];
    let rest = match rest.strip_prefix('.') {
        Some(fraction) => {
            let n = fraction.bytes().take_while(u8::is_ascii_digit).count();
            if n == 0 {
                return false;
            }
            &fraction[n..]
        }
        None => rest,
    };
    let (month, day) = (text[5..7].parse::<u32>().unwrap_or(0), text[8..10].parse::<u32>().unwrap_or(0));
    let range_ok = (1..=12).contains(&month) && (1..=31).contains(&day) && text[11..13].parse::<u32>().unwrap_or(99) <= 24 && text[14..16].parse::<u32>().unwrap_or(99) <= 59 && text[17..19].parse::<u32>().unwrap_or(99) <= 59;
    range_ok && (rest == "Z" || (rest.len() == 6 && matches!(rest.as_bytes()[0], b'+' | b'-') && rest[1..3].bytes().all(|c| c.is_ascii_digit()) && &rest[3..4] == ":" && rest[4..6].bytes().all(|c| c.is_ascii_digit())))
}

pub struct Parsed {
    pub events: Vec<Value>,
    pub offsets: Vec<u64>,
    pub torn_tail: bool,
}

/// 원본 `parseJournalLines`: 개행으로 끝나지 않는 마지막 조각은 끊긴 추가로 보고 버린다. 완결된 깨진 줄은 닫힌 채 실패한다.
pub fn parse_lines(raw: &str) -> Result<Parsed, Failure> {
    let torn_tail = !raw.is_empty() && !raw.ends_with('\n');
    let mut lines: Vec<&str> = raw.split('\n').collect();
    if torn_tail {
        lines.pop();
    }
    let (mut events, mut offsets, mut offset, mut previous) = (Vec::new(), Vec::new(), 0u64, 0u64);
    for line in lines {
        let bytes = line.len() as u64 + 1;
        if crate::util::js_trim(line).is_empty() {
            offset += bytes;
            continue;
        }
        let value: Value = serde_json::from_str(line).map_err(|_| Failure::message("event_journal_corrupt"))?;
        let event = value.as_object();
        let schema_ok = event.is_some_and(|e| e.get("schema_version") == Some(&json!(1)));
        let Some(seq) = event.and_then(|e| safe_u64(e.get("seq"))).filter(|_| schema_ok) else { return Err(Failure::message("state_corrupt")) };
        let event = event.unwrap();
        let valid = seq > previous
            && event.get("id").and_then(Value::as_str).is_some_and(|id| !id.is_empty())
            && event.get("kind").is_some_and(Value::is_string)
            && event.get("timestamp").and_then(Value::as_str).is_some_and(iso_timestamp_valid)
            && event.get("summary").is_some_and(Value::is_string);
        if !valid {
            return Err(Failure::message("event_journal_corrupt"));
        }
        previous = seq;
        events.push(value);
        offsets.push(offset);
        offset += bytes;
    }
    Ok(Parsed { events, offsets, torn_tail })
}

pub struct Snapshot {
    pub events: Vec<Value>,
    pub watermark: u64,
}

fn event_id(event: &Value) -> &str {
    event.get("id").and_then(Value::as_str).unwrap_or("")
}

fn event_seq(event: &Value) -> u64 {
    event.get("seq").and_then(Value::as_u64).unwrap_or(0)
}

/// 원본 `migrateLegacyJournalIndexLocked`: 한 번만 옛 색인(또는 저널 전체)을 건별 색인으로 옮기고 표지를 남긴다.
fn migrate_legacy_index(projections: &Path, parsed: &Parsed) -> Result<(), Failure> {
    if read_json(&migration_file(projections))?.is_some_and(|m| m.get("schema_version") == Some(&json!(1))) {
        return Ok(());
    }
    let legacy = read_json(&legacy_index_file(projections))?;
    let legacy_by_id = legacy.as_ref().filter(|l| l.get("schema_version") == Some(&json!(1))).and_then(|l| l.get("by_id")).and_then(Value::as_object);
    let entries: Vec<(String, u64, u64)> = match legacy_by_id {
        Some(map) => map
            .iter()
            .filter_map(|(id, entry)| Some((id.clone(), safe_u64(entry.get("seq"))?, safe_u64(entry.get("offset"))?)))
            .collect(),
        None => parsed.events.iter().zip(&parsed.offsets).map(|(event, offset)| (event_id(event).to_string(), event_seq(event), *offset)).collect(),
    };
    for (id, seq, offset) in entries {
        let sidecar = stable_index_file(projections, &id);
        let existing = read_json(&sidecar)?;
        if existing.as_ref().is_some_and(|e| e.get("seq") == Some(&json!(seq)) && e.get("offset") == Some(&json!(offset))) {
            continue;
        }
        write_json_atomic(&sidecar, &json!({"seq": seq, "offset": offset}))?;
    }
    write_json_atomic(&migration_file(projections), &json!({"schema_version": 1, "migrated_at": now_iso()}))
}

/// `new Date().toISOString()`.
pub fn now_iso() -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let (secs, millis) = (now.as_secs() as i64, now.subsec_millis());
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant의 civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// 원본 `readJournalSnapshotLocked`: 잠금 안에서 읽고, 끊긴 꼬리를 자르고, 색인과 `latest-seq.json`을 바로잡는다.
pub fn snapshot_locked(projections: &Path, repair_tail: bool) -> Result<Snapshot, Failure> {
    let file = journal_file(projections);
    let raw = match fs::read(&file) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Snapshot { events: vec![], watermark: 0 }),
        Err(e) => return Err(fail(e)),
    };
    let parsed = parse_lines(&raw)?;
    if parsed.torn_tail && repair_tail {
        let keep = raw.rfind('\n').map_or(0, |i| i + 1) as u64;
        let handle = OpenOptions::new().write(true).open(&file).map_err(fail)?;
        handle.set_len(keep).and_then(|()| handle.sync_all()).map_err(fail)?;
    }
    let mut seen = std::collections::HashSet::new();
    for event in &parsed.events {
        if !seen.insert(event_id(event)) {
            return Err(Failure::message("event_journal_corrupt"));
        }
    }
    migrate_legacy_index(projections, &parsed)?;
    if let (Some(latest), Some(offset)) = (parsed.events.last(), parsed.offsets.last()) {
        let sidecar = stable_index_file(projections, event_id(latest));
        if read_json(&sidecar)?.is_none() {
            write_json_atomic(&sidecar, &json!({"seq": event_seq(latest), "offset": offset}))?;
        }
    }
    let watermark = parsed.events.last().map_or(0, event_seq);
    let cached = read_json(&sequence_file(projections))?;
    if cached.as_ref().and_then(|c| c.get("seq")) != Some(&json!(watermark)) {
        write_json_atomic(&sequence_file(projections), &json!({"seq": watermark, "updated_at": now_iso()}))?;
    }
    Ok(Snapshot { events: parsed.events, watermark })
}

fn locked<T>(projections: &Path, operation: impl FnOnce() -> Result<T, Failure>) -> Result<T, Failure> {
    ensure_dir(&events_dir(projections)).map_err(fail)?;
    with_file_lock(&lock_file(projections), &FileLockOptions::default(), operation).map_err(|e| fail(e.message))?
}

/// 원본 `readJournalSnapshot`.
pub fn read_snapshot(projections: &Path) -> Result<Snapshot, Failure> {
    locked(projections, || snapshot_locked(projections, true))
}

/// 원본 `readJournalTail`: 끝 256KiB에서 마지막 줄만 본다. 읽을 수 없으면 `None`.
fn read_tail(projections: &Path) -> Option<Value> {
    let mut file = fs::File::open(journal_file(projections)).ok()?;
    let size = file.metadata().ok()?.len();
    if size == 0 {
        return None;
    }
    let length = size.min(256 * 1024);
    let mut buffer = vec![0u8; length as usize];
    file.seek(SeekFrom::Start(size - length)).ok()?;
    file.read_exact(&mut buffer).ok()?;
    let text = String::from_utf8_lossy(&buffer).into_owned();
    let lines: Vec<&str> = text.split('\n').collect();
    let last = if lines.last() == Some(&"") { lines.get(lines.len().wrapping_sub(2)) } else { lines.last() }?;
    event_if_valid(serde_json::from_str(last).ok()?)
}

fn event_if_valid(value: Value) -> Option<Value> {
    (value.get("schema_version") == Some(&json!(1)) && value.get("seq").is_some_and(Value::is_number) && value.get("id").is_some_and(Value::is_string)).then_some(value)
}

/// 원본 `readJournalEventAtOffset`.
fn read_event_at(projections: &Path, offset: u64) -> Option<Value> {
    let mut file = fs::File::open(journal_file(projections)).ok()?;
    let size = file.metadata().ok()?.len();
    if offset >= size {
        return None;
    }
    let length = (256 * 1024).min(size - offset) as usize;
    let mut buffer = vec![0u8; length];
    file.seek(SeekFrom::Start(offset)).ok()?;
    file.read_exact(&mut buffer).ok()?;
    let newline = buffer.iter().position(|b| *b == b'\n')?;
    event_if_valid(serde_json::from_slice(&buffer[..newline]).ok()?)
}

/// 원본 `CoordinatorEventInput`.
#[derive(Default)]
pub struct EventInput {
    pub stable_id: Option<String>,
    pub kind: String,
    pub summary: String,
    pub session_id: Option<String>,
    pub turn_id: Option<String>,
    pub question_id: Option<String>,
    pub report_id: Option<String>,
    pub payload_ref: Option<String>,
    pub metadata: Option<Value>,
}

fn stable_lookup(projections: &Path, stable_id: &str) -> Result<Option<Value>, Failure> {
    let offset_of = |value: Option<Value>| value.and_then(|v| safe_u64(v.get("offset")));
    let sidecar = stable_index_file(projections, stable_id);
    if let Some(prior) = offset_of(read_json(&sidecar)?).and_then(|offset| read_event_at(projections, offset)).filter(|prior| event_id(prior) == stable_id) {
        return Ok(Some(prior));
    }
    if !read_json(&migration_file(projections))?.is_some_and(|m| m.get("schema_version") == Some(&json!(1))) {
        snapshot_locked(projections, true)?;
        if let Some(prior) = offset_of(read_json(&sidecar)?).and_then(|offset| read_event_at(projections, offset)).filter(|prior| event_id(prior) == stable_id) {
            return Ok(Some(prior));
        }
    }
    // 건별 색인이 없으면 검증된 저널 전체에서 찾아 색인을 되살린다.
    let snapshot = snapshot_locked(projections, true)?;
    let raw = match fs::read(journal_file(projections)) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(fail(e)),
    };
    let text = String::from_utf8_lossy(&raw);
    let parsed = parse_lines(&text)?;
    for (index, event) in snapshot.events.iter().enumerate() {
        if event_id(event) == stable_id {
            let offset = parsed.offsets.get(index).copied().unwrap_or(0);
            write_json_atomic(&sidecar, &json!({"seq": event_seq(event), "offset": offset}))?;
            return Ok(Some(event.clone()));
        }
    }
    Ok(None)
}

/// 원본 `appendCoordinatorEvent`(webhook·Codex 후속 발행 제외): 잠금 안에서 다음 seq로 한 줄을 붙이고 fsync, 건별 색인과 `latest-seq.json`을 쓴다.
pub fn append_event(projections: &Path, input: &EventInput) -> Result<Value, Failure> {
    locked(projections, || {
        let cached = read_json(&sequence_file(projections))?;
        let mut watermark = safe_u64(cached.as_ref().and_then(|c| c.get("seq")));
        let size = fs::metadata(journal_file(projections)).ok().map(|m| m.len());
        let stale = match (watermark, size) {
            (None, _) => true,
            (Some(w), Some(0)) => w > 0,
            (Some(w), Some(_)) => read_tail(projections).map(|t| event_seq(&t)) != Some(w),
            (Some(_), None) => false,
        };
        if stale {
            watermark = Some(snapshot_locked(projections, true)?.watermark);
        }
        let watermark = watermark.ok_or_else(|| Failure::message("event_journal_corrupt"))?;
        if let Some(prior) = input.stable_id.as_deref().map(|id| stable_lookup(projections, id)).transpose()?.flatten() {
            return Ok(prior);
        }
        let seq = watermark + 1;
        let timestamp = now_iso();
        let mut event = Map::new();
        event.insert("schema_version".into(), json!(1));
        event.insert("seq".into(), json!(seq));
        event.insert("id".into(), json!(input.stable_id.clone().unwrap_or_else(|| format!("event-{seq:012}"))));
        event.insert("timestamp".into(), json!(timestamp));
        event.insert("kind".into(), json!(input.kind));
        event.insert("summary".into(), json!(bound_summary(&input.summary)));
        for (key, value) in [("session_id", &input.session_id), ("turn_id", &input.turn_id), ("question_id", &input.question_id), ("report_id", &input.report_id), ("payload_ref", &input.payload_ref)] {
            if let Some(value) = value.as_ref().filter(|v| !v.is_empty()) {
                event.insert(key.into(), json!(value));
            }
        }
        if let Some(metadata) = &input.metadata {
            event.insert("metadata".into(), metadata.clone());
        }
        let current_size = size.unwrap_or(0);
        let event = Value::Object(event);
        let mut handle = OpenOptions::new().append(true).create(true).mode(0o600).open(journal_file(projections)).map_err(fail)?;
        handle.write_all(format!("{}\n", js_json(&event, None)).as_bytes()).and_then(|()| handle.sync_all()).map_err(fail)?;
        drop(handle);
        if let Some(stable_id) = &input.stable_id {
            write_json_atomic(&stable_index_file(projections, stable_id), &json!({"seq": seq, "offset": current_size}))?;
        }
        write_json_atomic(&sequence_file(projections), &json!({"seq": seq, "updated_at": timestamp}))?;
        Ok(event)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(stable: &str) -> EventInput {
        EventInput { stable_id: Some(stable.into()), kind: "report.written".into(), summary: "a\n b".into(), report_id: Some("r".into()), ..EventInput::default() }
    }

    #[test]
    fn append_assigns_sequence_and_dedupes_by_stable_id() {
        let dir = tempfile::tempdir().unwrap();
        let first = append_event(dir.path(), &input("x")).unwrap();
        let again = append_event(dir.path(), &input("x")).unwrap();
        let second = append_event(dir.path(), &input("y")).unwrap();
        assert_eq!((first["seq"].as_u64(), again["seq"].as_u64(), second["seq"].as_u64()), (Some(1), Some(1), Some(2)));
        assert_eq!(first["summary"], "a b");
        let snapshot = read_snapshot(dir.path()).unwrap();
        assert_eq!((snapshot.events.len(), snapshot.watermark), (2, 2));
        assert_eq!(read_json(&sequence_file(dir.path())).unwrap().unwrap()["seq"], 2);
        assert_eq!(read_json(&stable_index_file(dir.path(), "y")).unwrap().unwrap()["offset"], first_line_len(dir.path()));
    }

    fn first_line_len(projections: &Path) -> u64 {
        fs::read_to_string(journal_file(projections)).unwrap().find('\n').unwrap() as u64 + 1
    }

    #[test]
    fn torn_tail_is_cut_and_corrupt_lines_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        append_event(dir.path(), &input("x")).unwrap();
        let mut handle = OpenOptions::new().append(true).open(journal_file(dir.path())).unwrap();
        handle.write_all(br#"{"schema_version":1,"seq":2,"id":"to"#).unwrap();
        assert_eq!(read_snapshot(dir.path()).unwrap().watermark, 1);
        assert!(fs::read_to_string(journal_file(dir.path())).unwrap().ends_with('\n'));
        assert_eq!(append_event(dir.path(), &input("z")).unwrap()["seq"], 2);
        let mut handle = OpenOptions::new().append(true).open(journal_file(dir.path())).unwrap();
        handle.write_all(b"not json\n").unwrap();
        assert_eq!(read_snapshot(dir.path()).err(), Some(Failure::message("event_journal_corrupt")));
    }

    #[test]
    fn iso_timestamps_round_trip() {
        assert!(iso_timestamp_valid(&now_iso()));
        assert!(!iso_timestamp_valid("2026-13-01T00:00:00.000Z") && !iso_timestamp_valid("nope"));
    }
}

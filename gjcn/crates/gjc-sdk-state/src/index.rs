//! 세션 색인. 원본 `sdk/broker/session-index.ts`의 로그·스냅샷 읽기, append(잠금 아래), reduce(listSessions), 체크섬, compact, audit.
//!
//! 파일: `<agentDir>/sdk/sessions/index.jsonl`(로그), `index.snapshot.json`(스냅샷), `index-audit.jsonl`(거절 감사).
//! 이벤트 체크섬은 체크섬 키를 뺀 이벤트의 `JSON.stringify`(키 순서·JS 숫자 서식 그대로)의 sha256이다(원본 299-300행).
//!
//! 이 모듈의 상태 변경(append·compact·repair)은 모두 `<index.jsonl>.lock/` 파일 잠금 아래에서 한다. 원본의 프로세스 내 비동기 큐와
//! 변경 스탬프 기반 폴링 최적화, 브로커 전용 연산(`retireStaleIfCurrent`·`unregisterIfCurrent`·`generationStatus`)은 S3 몫이라 옮기지 않았다.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::file_lock::FileLockOptions;
use crate::generation::replace_atomically;
use crate::host_identity::broker_lock_host_identity;
use crate::js::{js_json, js_number};
use crate::process;
use crate::{Result, io, now_ms};

/// 이벤트 한 줄. 키 순서가 체크섬에 들어가므로 삽입 순서를 보존하는 맵이다.
pub type Event = Map<String, Value>;

pub const SDK_STATE_VERSION: f64 = 1.0;
pub const SESSION_INDEX_SNAPSHOT_VERSION: f64 = 4.0;
pub const SESSION_INDEX_EVENT_VERSION: f64 = 4.0;
/// 하트비트 체크포인트 주기(원본 `SESSION_HEARTBEAT_INTERVAL_MS`).
pub const SESSION_HEARTBEAT_INTERVAL_MS: f64 = 60_000.0;
/// 죽은 호스트 판정에 필요한 침묵(원본 `DEAD_HOST_HEARTBEAT_SILENCE_MS`).
pub const DEAD_HOST_HEARTBEAT_SILENCE_MS: f64 = 10.0 * SESSION_HEARTBEAT_INTERVAL_MS;
pub const DEFAULT_RETENTION_MAX_AGE_MS: f64 = 30.0 * 24.0 * 60.0 * 60.0 * 1000.0;
pub const DEFAULT_RETENTION_MAX_ROWS: usize = 25_000;
const ROTATE_BYTES: usize = 4 * 1024 * 1024;
/// 하트비트 체크포인트 한 번에 쓸 수 있는 전체 시간(원본 `SESSION_HEARTBEAT_CHECKPOINT_BUDGET_MS`).
const CHECKPOINT_BUDGET_MS: u64 = 15_000;
/// 낡은 관찰이면 처음부터 다시 조사하는 횟수(원본 `SESSION_HEARTBEAT_CHECKPOINT_ATTEMPTS`).
const CHECKPOINT_ATTEMPTS: usize = 4;
/// 조사 뒤 잠금을 얻기까지 허용하는 시간(원본 `SESSION_INDEX_PROBE_FRESHNESS_MS`).
const PROBE_FRESHNESS_MS: u64 = 50;
/// 조사 뒤 잠금 아래 재생까지 허용하는 시간(원본 `SESSION_INDEX_REPLAY_FRESHNESS_MS`).
const REPLAY_FRESHNESS_MS: u64 = 2_000;
/// 직접 세션 등록·해제 한 번에 허용하는 색인 잠금 재시도 횟수(원본 `DIRECT_SESSION_REGISTRATION_ATTEMPTS`).
pub const DIRECT_SESSION_REGISTRATION_ATTEMPTS: usize = 3;

/// 원본 `isTransientSessionIndexLockError`: 잠금 경합으로 실패해 짧은 재시도로 회복할 수 있는 오류인지.
pub fn is_transient_session_index_lock_io(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EBUSY | libc::EPERM | libc::EACCES | libc::ENOTEMPTY)
    ) || matches!(error.kind(), std::io::ErrorKind::PermissionDenied)
}

/// 문자열로 평탄화된 오류에서 색인 잠금 경합 코드를 가린다(원본 `isTransientSessionIndexLockError`).
pub fn is_transient_session_index_lock_error(message: &str) -> bool {
    const CODES: [&str; 7] = [
        "sharing_violation",
        "access_denied",
        "EBUSY",
        "EPERM",
        "EACCES",
        "ENOTEMPTY",
        "removal_record_busy",
    ];
    CODES.iter().any(|code| message.contains(code))
        || message.contains("(os error 16)")
        || message.contains("(os error 1)")
        || message.contains("(os error 13)")
        || message.contains("(os error 39)")
}

/// JS `JSON.stringify`가 정수로 찍는 값은 정수 JSON 수로 만든다(`1.0`이 아니라 `1`).
pub fn js_integer(n: f64) -> Value {
    if n.is_finite() && n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 { json!(n as i64) } else { json!(n) }
}

// ───────────────────────────── 경로 ─────────────────────────────

pub fn index_dir(agent_dir: &Path) -> PathBuf {
    agent_dir.join("sdk").join("sessions")
}
pub fn log_file(agent_dir: &Path) -> PathBuf {
    index_dir(agent_dir).join("index.jsonl")
}
pub fn snapshot_file(agent_dir: &Path) -> PathBuf {
    index_dir(agent_dir).join("index.snapshot.json")
}
pub fn audit_file(agent_dir: &Path) -> PathBuf {
    index_dir(agent_dir).join("index-audit.jsonl")
}

// ───────────────────────────── 체크섬 ─────────────────────────────

/// 원본 `sessionIndexChecksum`: 체크섬 키를 뺀 이벤트를 `JSON.stringify`한 바이트의 sha256(소문자 16진).
pub fn session_index_checksum(unsigned: &Event) -> String {
    let text = js_json(&Value::Object(unsigned.clone()), None);
    Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn is_safe_int(v: Option<&Value>) -> Option<f64> {
    let n = v?.as_f64()?;
    (n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0).then_some(n)
}

fn unsupported(file: &Path, version: f64, max: f64) -> String {
    format!("Unsupported SDK state version {} in {}; maximum supported version is {}.", js_number(version), file.display(), js_number(max))
}

fn versions(v: &Value) -> Vec<f64> {
    ["version", "stateVersion"].iter().filter_map(|k| v.get(k).and_then(Value::as_f64)).filter(|n| n.is_finite()).collect()
}

/// 원본 `assertSupportedSessionIndexEventVersion`.
fn check_event_version(file: &Path, v: &Value) -> std::result::Result<(), String> {
    if !v.is_object() {
        return Ok(());
    }
    for n in versions(v) {
        if n != SDK_STATE_VERSION && n != SESSION_INDEX_EVENT_VERSION {
            return Err(unsupported(file, n, SESSION_INDEX_EVENT_VERSION));
        }
    }
    Ok(())
}

/// 원본 `isValidSnapshot`.
fn valid_snapshot(snap: &Value) -> bool {
    let Some(obj) = snap.as_object() else { return false };
    let Some(seq) = is_safe_int(obj.get("indexSeq")).filter(|n| *n >= 0.0) else { return false };
    let Some(events) = obj.get("events").and_then(Value::as_array) else { return false };
    if events.is_empty() {
        return seq == 0.0;
    }
    let mut previous = 0.0;
    for e in events {
        let Some(o) = e.as_object() else { return false };
        let Some(s) = is_safe_int(o.get("indexSeq")) else { return false };
        if s <= previous {
            return false;
        }
        let mut unsigned = o.clone();
        let sum = unsigned.shift_remove("checksum");
        if sum.as_ref().and_then(Value::as_str) != Some(session_index_checksum(&unsigned).as_str()) {
            return false;
        }
        previous = s;
    }
    previous == seq
}

// ───────────────────────────── 스캔·진단·복구 ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Healthy,
    Corrupt,
    Unsupported,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Healthy => "healthy",
            Status::Corrupt => "corrupt",
            Status::Unsupported => "unsupported",
        }
    }
}

/// 원본 `SessionIndexDiagnosis`.
#[derive(Clone, Debug)]
pub struct Diagnosis {
    pub status: Status,
    pub valid_prefix_seq: f64,
    pub snapshot_seq: f64,
    pub reason: Option<String>,
}

/// 원본 `SessionIndexScan`.
pub struct Scan {
    pub diagnosis: Diagnosis,
    pub snapshot_events: Vec<Event>,
    pub valid_log_events: Vec<Event>,
    pub snapshot_contents: Option<Vec<u8>>,
    pub log_contents: Option<Vec<u8>>,
}

/// 로그를 읽다 난 입출력 오류(원본은 그대로 던진다). 호출부가 Node식 메시지를 만들 수 있게 원인을 보존한다.
pub struct ScanIoError {
    pub source: std::io::Error,
    pub operation: &'static str,
    pub path: PathBuf,
}

impl std::fmt::Display for ScanIoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({} {})", self.source, self.operation, self.path.display())
    }
}

fn to_events(values: &[Value]) -> Vec<Event> {
    values.iter().filter_map(|v| v.as_object().cloned()).collect()
}

/// 원본 `#scan`(1622-1757).
pub fn scan(agent_dir: &Path) -> std::result::Result<Scan, ScanIoError> {
    let (snap_file, log_path) = (snapshot_file(agent_dir), log_file(agent_dir));
    let mut snapshot_events: Vec<Event> = vec![];
    let (mut snapshot_seq, mut trusted) = (0.0f64, 0.0f64);
    let (mut invalid_snapshot, mut unsupported_msg): (bool, Option<String>) = (false, None);
    let snapshot_contents = match fs::read(&snap_file) {
        Ok(b) => Some(b),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => {
            invalid_snapshot = true;
            None
        }
    };
    if let Some(bytes) = &snapshot_contents {
        match serde_json::from_slice::<Value>(bytes) {
            Err(_) => invalid_snapshot = true,
            Ok(snap) if !snap.is_object() => invalid_snapshot = true,
            Ok(snap) => {
                if let Some(n) = is_safe_int(snap.get("indexSeq")).filter(|n| *n >= 0.0) {
                    snapshot_seq = n;
                }
                if let Some(n) = versions(&snap).into_iter().find(|n| *n > SESSION_INDEX_SNAPSHOT_VERSION) {
                    unsupported_msg = Some(unsupported(&snap_file, n, SESSION_INDEX_SNAPSHOT_VERSION));
                } else {
                    if let Some(list) = snap.get("events").and_then(Value::as_array) {
                        let mut supported = vec![];
                        for e in list {
                            match check_event_version(&snap_file, e) {
                                Ok(()) => supported.push(e.clone()),
                                Err(m) => {
                                    unsupported_msg = Some(m);
                                    snapshot_events = to_events(&supported);
                                    break;
                                }
                            }
                        }
                    }
                    if unsupported_msg.is_none() {
                        if !valid_snapshot(&snap) {
                            invalid_snapshot = true;
                        } else {
                            snapshot_events = to_events(snap["events"].as_array().map(Vec::as_slice).unwrap_or_default());
                            trusted = snap["indexSeq"].as_f64().unwrap_or(0.0);
                        }
                    }
                }
            }
        }
    }
    let log_contents = match fs::read(&log_path) {
        Ok(b) => Some(b),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(ScanIoError { source: e, operation: "open", path: log_path }),
    };
    let mut valid_log: Vec<Event> = vec![];
    let mut corrupt = invalid_snapshot;
    let mut log_corrupt = false;
    let mut tail_started = false;
    let mut historical_last: Option<f64> = None;
    let mut expected = trusted + 1.0;
    let finish = |status: Status, valid_log: Vec<Event>, snapshot_events: Vec<Event>, reason: Option<String>, snapshot_contents, log_contents| {
        let verified = snapshot_events.last().and_then(|e| e.get("indexSeq")).and_then(Value::as_f64).unwrap_or(trusted);
        let valid = valid_log.last().and_then(|e| e.get("indexSeq")).and_then(Value::as_f64).unwrap_or(verified);
        Scan { diagnosis: Diagnosis { status, valid_prefix_seq: valid, snapshot_seq, reason }, snapshot_events, valid_log_events: valid_log, snapshot_contents, log_contents }
    };
    if let Some(bytes) = &log_contents {
        let text = String::from_utf8_lossy(bytes).into_owned();
        let mut lines: Vec<&str> = text.split('\n').collect();
        let terminal = lines.pop().unwrap_or("");
        for line in lines {
            if line.is_empty() {
                continue;
            }
            let Ok(Value::Object(mut event)) = serde_json::from_str::<Value>(line) else {
                corrupt = true;
                log_corrupt = true;
                continue;
            };
            if let Err(m) = check_event_version(&log_path, &Value::Object(event.clone())) {
                return Ok(finish(Status::Unsupported, valid_log, snapshot_events, Some(m), snapshot_contents, log_contents));
            }
            let sum = event.shift_remove("checksum");
            if sum.as_ref().and_then(Value::as_str) != Some(session_index_checksum(&event).as_str()) {
                corrupt = true;
                log_corrupt = true;
                continue;
            }
            event.insert("checksum".into(), sum.unwrap_or(Value::Null));
            let seq = event.get("indexSeq").and_then(Value::as_f64).unwrap_or(f64::NAN);
            if !tail_started && !invalid_snapshot && seq <= trusted {
                if is_safe_int(event.get("indexSeq")).is_none() || seq <= 0.0 || historical_last.is_some_and(|h| seq != h + 1.0) {
                    corrupt = true;
                    log_corrupt = true;
                } else {
                    historical_last = Some(seq);
                }
                continue;
            }
            tail_started = true;
            if historical_last.is_some_and(|h| h != trusted) {
                corrupt = true;
                log_corrupt = true;
            }
            if seq != expected {
                corrupt = true;
                log_corrupt = true;
            } else if !log_corrupt {
                valid_log.push(event);
                expected += 1.0;
            }
        }
        if historical_last.is_some_and(|h| !tail_started && h != trusted) || !terminal.is_empty() {
            corrupt = true;
        }
    }
    let status = if unsupported_msg.is_some() {
        Status::Unsupported
    } else if corrupt {
        Status::Corrupt
    } else {
        Status::Healthy
    };
    let reason = unsupported_msg.or_else(|| if invalid_snapshot { Some("invalid snapshot".into()) } else if corrupt { Some("invalid log sequence".into()) } else { None });
    Ok(finish(status, valid_log, snapshot_events, reason, snapshot_contents, log_contents))
}

fn scan_error(e: ScanIoError) -> String {
    e.to_string()
}

fn write_synced(file: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut f = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(file)?;
    f.write_all(contents)?;
    f.sync_all()
}

fn sync_directory(file: &Path) -> std::io::Result<()> {
    match file.parent() {
        Some(p) => fs::File::open(p)?.sync_all(),
        None => Ok(()),
    }
}

/// 원본 `appendSync`: 0600으로 열어 한 줄을 쓰고 fsync.
fn append_sync(file: &Path, value: &str) -> Result<()> {
    let mut h = OpenOptions::new().append(true).create(true).mode(0o600).open(file).map_err(io)?;
    h.write_all(format!("{value}\n").as_bytes()).map_err(io)?;
    h.sync_all().map_err(io)
}

// ───────────────────────────── 보존 정책·compact ─────────────────────────────

/// 원본 `RetentionPolicy`(해석된 값). `clock`은 만료와 하트비트 신선도 판정의 현재 시각이다.
#[derive(Clone, Debug)]
pub struct RetentionPolicy {
    pub clock: fn() -> f64,
    pub max_age_ms: f64,
    pub max_rows: usize,
    /// `retain`(기본)이면 삭제된 세션을 나이·행 수로 쫓아내지 않는다. `false`는 `expire`.
    pub tombstone_retain: bool,
    pub audit_rotate_bytes: usize,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self { clock: now_ms, max_age_ms: DEFAULT_RETENTION_MAX_AGE_MS, max_rows: DEFAULT_RETENTION_MAX_ROWS, tombstone_retain: true, audit_rotate_bytes: ROTATE_BYTES }
    }
}

fn s_of<'a>(e: &'a Event, k: &str) -> Option<&'a str> {
    e.get(k).and_then(Value::as_str)
}

fn n_of(e: &Event, k: &str) -> Option<f64> {
    e.get(k).and_then(Value::as_f64)
}

fn seq_of(e: &Event) -> f64 {
    n_of(e, "indexSeq").unwrap_or(0.0)
}

/// JS 템플릿 문자열 속의 값(`${v}`).
fn js_str(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => js_number(n.as_f64().unwrap_or(0.0)),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Array(_)) => String::new(),
        Some(Value::Object(_)) => "[object Object]".into(),
    }
}

fn state_root_of(e: &Event) -> Option<&Value> {
    e.get("locator").and_then(|l| l.get("stateRoot"))
}

/// 원본 `tupleKey`: (sessionId, generation, stateRoot).
fn tuple_key(e: &Event) -> String {
    format!("{}\0{}\0{}", js_str(e.get("sessionId")), js_str(e.get("endpointGeneration")), js_str(state_root_of(e)))
}

/// 원본 `effectiveIncarnation`: `hostIncarnation ?? processIncarnation`.
fn effective_incarnation(e: &Event) -> Option<&Value> {
    e.get("hostIncarnation").filter(|v| !v.is_null()).or_else(|| e.get("processIncarnation").filter(|v| !v.is_null()))
}

/// 원본 `identityKey`: tuple + incarnation.
fn identity_key(e: &Event) -> String {
    format!("{}\0{}", tuple_key(e), effective_incarnation(e).map(|v| js_str(Some(v))).unwrap_or_default())
}

/// 원본 `compactEvents`(975-1040).
pub fn compact_events(events: Vec<Event>, policy: &RetentionPolicy) -> Vec<Event> {
    let Some(last) = events.last() else { return events };
    let max_seq = seq_of(last);
    let mut latest_hb: HashMap<String, f64> = HashMap::new();
    for e in &events {
        if s_of(e, "type") == Some("host_heartbeat") {
            let cur = latest_hb.get(&identity_key(e)).copied();
            if cur.is_none_or(|c| seq_of(e) > c) {
                latest_hb.insert(identity_key(e), seq_of(e));
            }
        }
    }
    let now = (policy.clock)();
    let mut session_latest: HashMap<String, &Event> = HashMap::new();
    for e in &events {
        let sid = js_str(e.get("sessionId"));
        if session_latest.get(&sid).is_none_or(|p| seq_of(e) > seq_of(p)) {
            session_latest.insert(sid, e);
        }
    }
    let mut expired: HashSet<String> = HashSet::new();
    for (sid, latest) in &session_latest {
        if seq_of(latest) == max_seq {
            continue;
        }
        if policy.tombstone_retain && s_of(latest, "type") == Some("session_deleted") {
            continue;
        }
        if n_of(latest, "ts").unwrap_or(0.0) < now - policy.max_age_ms {
            expired.insert(sid.clone());
        }
    }
    let kept: Vec<Event> = events
        .iter()
        .filter(|e| {
            if seq_of(e) == max_seq {
                return true;
            }
            if s_of(e, "type") == Some("host_heartbeat") && latest_hb.get(&identity_key(e)).copied() != Some(seq_of(e)) {
                return false;
            }
            !expired.contains(&js_str(e.get("sessionId")))
        })
        .cloned()
        .collect();
    if policy.max_rows < 1 || kept.len() <= policy.max_rows {
        return kept;
    }
    let mut kept_latest: IndexMap<String, &Event> = IndexMap::new();
    let mut rows: HashMap<String, usize> = HashMap::new();
    for e in &kept {
        let sid = js_str(e.get("sessionId"));
        if kept_latest.get(&sid).is_none_or(|p| seq_of(e) > seq_of(p)) {
            kept_latest.insert(sid.clone(), e);
        }
        *rows.entry(sid).or_insert(0) += 1;
    }
    let anchor = kept.iter().find(|e| seq_of(e) == max_seq).map(|e| js_str(e.get("sessionId")));
    let mut candidates: Vec<(&String, &&Event)> = kept_latest.iter().filter(|(sid, _)| Some(*sid) != anchor.as_ref()).filter(|(_, l)| !(policy.tombstone_retain && s_of(l, "type") == Some("session_deleted"))).collect();
    // JS의 안정 정렬(indexSeq 오름차순).
    candidates.sort_by(|a, b| seq_of(a.1).partial_cmp(&seq_of(b.1)).unwrap_or(std::cmp::Ordering::Equal));
    let mut remaining = kept.len();
    let mut evicted: HashSet<String> = HashSet::new();
    for (sid, _) in candidates {
        if remaining <= policy.max_rows {
            break;
        }
        evicted.insert(sid.clone());
        remaining -= rows[sid];
    }
    kept.into_iter().filter(|e| !evicted.contains(&js_str(e.get("sessionId")))).collect()
}

// ───────────────────────────── 입장 울타리·감사 ─────────────────────────────

/// 원본 `sessionLocatorV2`: 키가 정확히 cwd·worktreeRoot·stateRoot 셋이고 형이 맞는 객체.
fn has_locator_v2(e: &Event) -> bool {
    let Some(Value::Object(l)) = e.get("locator") else { return false };
    l.len() == 3
        && l.keys().all(|k| matches!(k.as_str(), "cwd" | "worktreeRoot" | "stateRoot"))
        && l.get("cwd").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
        && l.get("worktreeRoot").is_some_and(|v| v.is_string() || v.is_null())
        && l.get("stateRoot").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuditCode {
    SupersededIncarnation,
    AfterTombstone,
    LegacyLocator,
}

impl AuditCode {
    fn as_str(self) -> &'static str {
        match self {
            AuditCode::SupersededIncarnation => "rejected_superseded_incarnation",
            AuditCode::AfterTombstone => "rejected_after_tombstone",
            AuditCode::LegacyLocator => "rejected_legacy_locator",
        }
    }
}

struct Rejected<'a> {
    code: AuditCode,
    event: &'a Event,
    superseded_by_incarnation: Option<Value>,
    superseded_by_index_seq: f64,
}

struct Admission<'a> {
    admitted: Vec<&'a Event>,
    rejected: Vec<Rejected<'a>>,
}

/// 마지막 전체 감사 때의 입장 표(`admit_events`가 만드는 값과 같다). 그 뒤로 덧붙은 이벤트가 권한·묘비를 바꾸지 않는
/// 종류(`host_registered`·`session_deleted`가 아님)이고 이 표로 보아 입장되면, 거절 후보 집합은 그때와 같다.
/// 후보가 없었으면 원본도 감사 파일을 보지 않고 끝나고, 있었으면 그때 모두 적었으므로 감사 파일이 그 뒤로 그대로일 때
/// 원본이 다시 훑어도 새로 쓸 줄이 없다.
struct AdmissionCache {
    len: usize,
    authoritative: HashMap<String, Option<Value>>,
    tombstone_seq: HashMap<String, f64>,
    anchor_seq: HashMap<String, f64>,
    /// 거절 후보가 있었으면 그 후보를 다 적은 뒤의 감사 파일 모양.
    audit_after: Option<Option<FileStamp>>,
}

impl AdmissionCache {
    /// `admit_events`와 같은 차례로 권한(튜플별 최신 등록)·묘비(입장된 삭제)·닻(입장된 등록)을 만든다.
    fn build(events: &[Event]) -> Self {
        let mut authoritative: HashMap<String, (Option<Value>, f64)> = HashMap::new();
        for event in events {
            if !has_locator_v2(event) || s_of(event, "type") != Some("host_registered") {
                continue;
            }
            let key = tuple_key(event);
            if authoritative.get(&key).is_none_or(|c| seq_of(event) > c.1) {
                authoritative.insert(key, (event.get("hostIncarnation").filter(|v| !v.is_null()).cloned(), seq_of(event)));
            }
        }
        let authoritative: HashMap<String, Option<Value>> = authoritative.into_iter().map(|(k, (inc, _))| (k, inc)).collect();
        let mut tombstone_seq: HashMap<String, f64> = HashMap::new();
        let mut anchor_seq: HashMap<String, f64> = HashMap::new();
        for event in events {
            let ty = s_of(event, "type");
            if !matches!(ty, Some("host_registered" | "session_deleted")) || !has_locator_v2(event) || superseded(&authoritative, event) {
                continue;
            }
            if ty == Some("host_registered") {
                anchor_seq.insert(identity_key(event), seq_of(event));
            } else {
                let sid = js_str(event.get("sessionId"));
                if tombstone_seq.get(&sid).is_none_or(|p| seq_of(event) > *p) {
                    tombstone_seq.insert(sid, seq_of(event));
                }
            }
        }
        Self { len: events.len(), authoritative, tombstone_seq, anchor_seq, audit_after: None }
    }

    /// 표를 바꾸지 않는 종류의 새 이벤트가 `admit_events`에서 입장되는지(거절 사유 셋을 같은 차례로 본다).
    fn admits_neutral(&self, event: &Event) -> bool {
        if matches!(s_of(event, "type"), Some("host_registered" | "session_deleted")) || !has_locator_v2(event) || superseded(&self.authoritative, event) {
            return false;
        }
        if let Some(tombstone) = self.tombstone_seq.get(&js_str(event.get("sessionId"))).copied().filter(|t| seq_of(event) > *t) {
            return self.anchor_seq.get(&identity_key(event)).is_some_and(|a| *a > tombstone);
        }
        true
    }
}

/// `admit_events`의 incarnation 거절: 튜플의 권한 incarnation이 있고 이벤트의 것이 그와 다르다.
fn superseded(authoritative: &HashMap<String, Option<Value>>, event: &Event) -> bool {
    let Some(own) = event.get("hostIncarnation").filter(|v| !v.is_null()) else { return false };
    matches!(authoritative.get(&tuple_key(event)), Some(Some(auth)) if own != auth)
}

/// 원본 `admitEvents`(C5): 튜플별 최신 `host_registered`가 incarnation 권한이고, 삭제 묘비 뒤의 낡은 이벤트는 거절한다.
fn admit_events(events: &[Event]) -> Admission<'_> {
    let mut authoritative: HashMap<String, (Option<&Value>, f64)> = HashMap::new();
    let mut rejected: Vec<Rejected> = vec![];
    for event in events {
        if !has_locator_v2(event) {
            rejected.push(Rejected { code: AuditCode::LegacyLocator, event, superseded_by_incarnation: None, superseded_by_index_seq: seq_of(event) });
            continue;
        }
        if s_of(event, "type") != Some("host_registered") {
            continue;
        }
        let key = tuple_key(event);
        if authoritative.get(&key).is_none_or(|c| seq_of(event) > c.1) {
            authoritative.insert(key, (event.get("hostIncarnation").filter(|v| !v.is_null()), seq_of(event)));
        }
    }
    let mut admitted: Vec<&Event> = vec![];
    for event in events {
        if !has_locator_v2(event) {
            continue;
        }
        if let Some((Some(auth_inc), auth_seq)) = authoritative.get(&tuple_key(event))
            && let Some(own) = event.get("hostIncarnation").filter(|v| !v.is_null())
            && own != *auth_inc
        {
            rejected.push(Rejected { code: AuditCode::SupersededIncarnation, event, superseded_by_incarnation: Some((*auth_inc).clone()), superseded_by_index_seq: *auth_seq });
            continue;
        }
        admitted.push(event);
    }
    let mut tombstone_seq: HashMap<String, f64> = HashMap::new();
    for event in &admitted {
        if s_of(event, "type") != Some("session_deleted") {
            continue;
        }
        let sid = js_str(event.get("sessionId"));
        if tombstone_seq.get(&sid).is_none_or(|p| seq_of(event) > *p) {
            tombstone_seq.insert(sid, seq_of(event));
        }
    }
    if tombstone_seq.is_empty() {
        return Admission { admitted, rejected };
    }
    let mut anchor_seq: HashMap<String, f64> = HashMap::new();
    let mut post: Vec<&Event> = vec![];
    for event in admitted {
        let key = identity_key(event);
        let tombstone = tombstone_seq.get(&js_str(event.get("sessionId"))).copied();
        let registered = s_of(event, "type") == Some("host_registered");
        if registered {
            anchor_seq.insert(key.clone(), seq_of(event));
        }
        let Some(tombstone) = tombstone.filter(|t| seq_of(event) > *t) else {
            post.push(event);
            continue;
        };
        if registered {
            post.push(event);
            continue;
        }
        match anchor_seq.get(&key) {
            Some(a) if *a > tombstone => post.push(event),
            _ => rejected.push(Rejected { code: AuditCode::AfterTombstone, event, superseded_by_incarnation: None, superseded_by_index_seq: tombstone }),
        }
    }
    Admission { admitted: post, rejected }
}

/// 원본 `auditRecords`: 이벤트 흐름에서 파생한 거절 원장(indexSeq로 멱등).
pub fn audit_records(events: &[Event], ts: f64) -> Vec<Event> {
    let admission = admit_events(events);
    admission
        .rejected
        .iter()
        .map(|r| {
            let mut m = Event::new();
            m.insert("version".into(), json!(1));
            m.insert("code".into(), json!(r.code.as_str()));
            m.insert("indexSeq".into(), r.event.get("indexSeq").cloned().unwrap_or(Value::Null));
            m.insert("sessionId".into(), r.event.get("sessionId").cloned().unwrap_or(Value::Null));
            m.insert("endpointGeneration".into(), r.event.get("endpointGeneration").cloned().unwrap_or(Value::Null));
            let state_root = if has_locator_v2(r.event) { state_root_of(r.event).cloned().unwrap_or(Value::Null) } else { json!("unknown") };
            m.insert("stateRoot".into(), state_root);
            if let Some(h) = r.event.get("hostIncarnation").filter(|v| !v.is_null()) {
                m.insert("hostIncarnation".into(), h.clone());
            }
            if let Some(s) = &r.superseded_by_incarnation {
                m.insert("supersededByIncarnation".into(), s.clone());
            }
            m.insert("supersededByIndexSeq".into(), json!(r.superseded_by_index_seq));
            m.insert("ts".into(), json!(ts));
            m
        })
        .collect()
}

// ───────────────────────────── reduce (listSessions) ─────────────────────────────

fn is_terminal_event(e: &Event) -> bool {
    matches!(s_of(e, "type"), Some("host_unregistered" | "session_closed" | "session_deleted"))
}

/// 원본 `resolveEquivalentPath`: `path.resolve` 뒤 realpath, 실패하면 resolve 결과.
fn resolve_equivalent_path(input: &str) -> String {
    let resolved = std::path::absolute(input).map(normalize).unwrap_or_else(|_| PathBuf::from(input));
    fs::canonicalize(&resolved).unwrap_or(resolved).to_string_lossy().into_owned()
}

/// `path.resolve`처럼 `.`/`..`을 정리한다(`std::path::absolute`는 `..`을 남긴다).
fn normalize(path: PathBuf) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

struct IdentityState<'a> {
    latest: &'a Event,
    registration: Option<&'a Event>,
    ephemeral_launch: bool,
    heartbeat: Option<&'a Event>,
}

/// 원본 `IndexedSession`. 공개 필드는 원본 `listSessions` 행과 같은 뜻이다.
#[derive(Clone, Debug)]
pub struct IndexedSession {
    pub session_id: String,
    pub ephemeral: bool,
    pub locator: Value,
    pub endpoint_generation: f64,
    pub pid: f64,
    pub process_incarnation: Option<Value>,
    pub endpoint_mtime_ms: Option<Value>,
    pub endpoint_file_id: Option<Value>,
    pub live: bool,
    pub index_seq: f64,
    pub lifecycle_request_id: Option<Value>,
    pub abort_capability: Option<Value>,
    pub close_capability: Option<Value>,
    pub host_unregistered_reason: Option<&'static str>,
    pub terminal_uncertain: bool,
    pub forced_stale_release: bool,
    pub host_incarnation: Option<Value>,
    pub identity_provenance: &'static str,
    pub activity: Option<Value>,
    pub last_heartbeat_at: Option<Value>,
    pub master_role: Option<Value>,
    pub ambiguous: bool,
    pub terminal: bool,
}

impl IndexedSession {
    /// 권한을 줄 수 있는 행인가: 모호하지 않고 종료·종료 불확실이 아니다(원본 `isSessionAuthorityEligible` + 체크포인트 조건).
    fn eligible(&self) -> bool {
        !self.ambiguous && !self.terminal && !self.terminal_uncertain
    }

    /// 호스트가 기록한 incarnation(`hostIncarnation ?? processIncarnation`).
    fn recorded_incarnation(&self) -> Option<String> {
        self.host_incarnation.as_ref().or(self.process_incarnation.as_ref()).and_then(Value::as_str).map(str::to_string)
    }

    /// `reduce_events`의 `probed` 표 키.
    fn probe_key(&self) -> String {
        format!("{}\0{}\0{}", self.session_id, js_number(self.endpoint_generation), js_number(self.pid))
    }

    /// 원본 객체의 키 순서로 `JSON.stringify`에 해당하는 값을 만든다(`undefined`는 생략).
    pub fn to_value(&self) -> Value {
        let mut m = Map::new();
        m.insert("sessionId".into(), json!(self.session_id));
        m.insert("locator".into(), self.locator.clone());
        m.insert("endpointGeneration".into(), json!(self.endpoint_generation));
        m.insert("pid".into(), json!(self.pid));
        for (k, v) in [("processIncarnation", &self.process_incarnation), ("endpointMtimeMs", &self.endpoint_mtime_ms), ("endpointFileId", &self.endpoint_file_id), ("lifecycleRequestId", &self.lifecycle_request_id), ("abortCapability", &self.abort_capability), ("closeCapability", &self.close_capability)] {
            if let Some(v) = v {
                m.insert(k.into(), v.clone());
            }
        }
        if let Some(r) = self.host_unregistered_reason {
            m.insert("hostUnregisteredReason".into(), json!(r));
        }
        m.insert("terminalUncertain".into(), json!(self.terminal_uncertain));
        if self.forced_stale_release {
            m.insert("forcedStaleRelease".into(), json!(true));
        }
        m.insert("indexSeq".into(), json!(self.index_seq));
        if let Some(v) = &self.host_incarnation {
            m.insert("hostIncarnation".into(), v.clone());
        }
        if let Some(v) = &self.master_role {
            m.insert("masterRole".into(), v.clone());
        }
        m.insert("identityProvenance".into(), json!(self.identity_provenance));
        for (k, v) in [("activity", &self.activity), ("lastHeartbeatAt", &self.last_heartbeat_at)] {
            if let Some(v) = v {
                m.insert(k.into(), v.clone());
            }
        }
        if self.ephemeral {
            m.insert("ephemeral".into(), json!(true));
        }
        m.insert("ambiguous".into(), json!(self.ambiguous));
        m.insert("terminal".into(), json!(self.terminal));
        m.insert("live".into(), json!(self.live));
        Value::Object(m)
    }
}

/// 시험·호출부가 OS 조사를 대신 넣는 자리(원본 `probedIncarnations`). 키: `<sessionId>\0<generation>\0<pid>`.
pub type ProbedIncarnations = HashMap<String, Option<String>>;

fn preferred<'a, 'b>(states: &'b [&'b IdentityState<'a>]) -> Option<&'b IdentityState<'a>> {
    let mut best: Option<&IdentityState> = None;
    for s in states {
        let generation = |x: &IdentityState| n_of(x.latest, "endpointGeneration").unwrap_or(f64::NAN);
        if best.is_none_or(|b| generation(s) > generation(b) || (generation(s) == generation(b) && seq_of(s.latest) > seq_of(b.latest))) {
            best = Some(s);
        }
    }
    best
}

fn project_identity(state: &IdentityState<'_>, ambiguous: bool, now: f64, probed: Option<&ProbedIncarnations>) -> IndexedSession {
    let latest = state.latest;
    let terminal = is_terminal_event(latest);
    let terminal_uncertain = s_of(latest, "type") == Some("lifecycle_terminal") || latest.get("terminalUncertain") == Some(&json!(true));
    let reason = match s_of(latest, "hostUnregisteredReason") {
        Some("process_exited") => Some("process_exited"),
        Some("detached_idle") => Some("detached_idle"),
        _ => None,
    };
    let pid = n_of(latest, "pid").unwrap_or(f64::NAN);
    let pid_alive = process::pid_alive(pid);
    // 활성 증거는 호스트가 쓴 것: 체크포인트된 하트비트 또는 호스트가 직접 쓴 `host_registered`. 브로커가 쓴 이벤트는 증거가 아니다.
    let evidence_ts = state.heartbeat.and_then(|h| n_of(h, "ts")).unwrap_or(0.0).max(if s_of(latest, "type") == Some("host_registered") { n_of(latest, "ts").unwrap_or(0.0) } else { 0.0 });
    let heartbeat_fresh = evidence_ts > 0.0 && now - evidence_ts < 2.0 * SESSION_HEARTBEAT_INTERVAL_MS;
    let recorded = effective_incarnation(latest).and_then(Value::as_str).map(str::to_string);
    let probe_key = format!("{}\0{}\0{}", js_str(latest.get("sessionId")), js_str(latest.get("endpointGeneration")), js_number(pid));
    let current = if recorded.is_none() || !pid_alive {
        None
    } else {
        match probed {
            Some(map) => map.get(&probe_key).cloned().flatten(),
            None => process::process_incarnation(pid),
        }
    };
    let incarnation_matches = current.is_some() && current == recorded;
    let non_null = |k: &str| latest.get(k).filter(|v| !v.is_null()).cloned();
    let heartbeat_val = |k: &str| state.heartbeat.and_then(|h| h.get(k)).filter(|v| !v.is_null()).cloned();
    IndexedSession {
        session_id: js_str(latest.get("sessionId")),
        ephemeral: state.registration.is_some_and(|r| r.get("ephemeral") == Some(&json!(true))) || (state.registration.is_none() && state.ephemeral_launch),
        locator: latest.get("locator").cloned().unwrap_or(Value::Null),
        endpoint_generation: n_of(latest, "endpointGeneration").unwrap_or(f64::NAN),
        pid,
        process_incarnation: non_null("processIncarnation"),
        endpoint_mtime_ms: non_null("endpointMtimeMs"),
        endpoint_file_id: non_null("endpointFileId"),
        lifecycle_request_id: non_null("lifecycleRequestId"),
        abort_capability: non_null("abortCapability"),
        close_capability: non_null("closeCapability"),
        host_unregistered_reason: reason,
        terminal_uncertain,
        forced_stale_release: latest.get("forcedStaleRelease") == Some(&json!(true)),
        index_seq: seq_of(latest),
        host_incarnation: non_null("hostIncarnation"),
        master_role: non_null("masterRole"),
        identity_provenance: if recorded.is_none() { "legacy" } else { "composite" },
        activity: heartbeat_val("activity"),
        last_heartbeat_at: heartbeat_val("ts"),
        ambiguous,
        terminal,
        live: !ambiguous && !terminal && !terminal_uncertain && pid_alive && heartbeat_fresh && incarnation_matches,
    }
}

/// 원본 `isDirectSessionGcFenceRow`: 에이전트 디렉터리 자체를 상태 루트로 둔 세대 0 `host_registered`.
fn is_direct_gc_fence_row(e: &Event, agent_identity: &str, root_identity: &mut dyn FnMut(&str) -> String) -> bool {
    s_of(e, "type") == Some("host_registered") && n_of(e, "endpointGeneration") == Some(0.0) && state_root_of(e).and_then(Value::as_str).is_some_and(|r| root_identity(r) == agent_identity)
}

pub struct Projection {
    pub identities: Vec<IndexedSession>,
    pub sessions: Vec<IndexedSession>,
}

/// 원본 `reduceEvents`(C5/C6): 현재 identity 행을 모두 모은 뒤 세션마다 공개 행 하나를 고른다. 권한을 가진 상태 루트가 둘 이상이면 모호(ambiguous)하다.
pub fn reduce_events(events: &[Event], now: f64, agent_dir: &Path, probed: Option<&ProbedIncarnations>) -> Projection {
    reduce_events_for(events, now, agent_dir, probed, None)
}

/// `session_ids`가 주어지면 그 세션들의 투영과 OS 생사 조사만 수행한다(원본 `reduceEvents(..., sessionIds)`).
pub fn reduce_events_for(events: &[Event], now: f64, agent_dir: &Path, probed: Option<&ProbedIncarnations>, session_ids: Option<&HashSet<String>>) -> Projection {
    let agent_identity = resolve_equivalent_path(&agent_dir.to_string_lossy());
    let mut cache: HashMap<String, String> = HashMap::new();
    let mut root_identity = |root: &str| -> String { cache.entry(root.to_string()).or_insert_with(|| resolve_equivalent_path(root)).clone() };
    let admission = admit_events(events);
    let mut latest_by_identity: IndexMap<String, &Event> = IndexMap::new();
    let mut latest_hb: HashMap<String, &Event> = HashMap::new();
    let mut registration: HashMap<String, &Event> = HashMap::new();
    let mut ephemeral_launch: HashSet<String> = HashSet::new();
    for event in &admission.admitted {
        if let Some(filter) = session_ids
            && !filter.contains(&js_str(event.get("sessionId")))
        {
            continue;
        }
        let identity = identity_key(event);
        if s_of(event, "type") == Some("lifecycle_terminal") && n_of(event, "endpointGeneration") == Some(0.0) && event.get("ephemeral") == Some(&json!(true)) {
            ephemeral_launch.insert(identity.clone());
        }
        if s_of(event, "type") == Some("host_registered") {
            registration.insert(identity.clone(), event);
        }
        if s_of(event, "type") == Some("host_heartbeat") {
            latest_hb.insert(identity, event);
            continue;
        }
        if latest_by_identity.get(&identity).is_none_or(|p| seq_of(event) > seq_of(p)) {
            latest_by_identity.insert(identity, event);
        }
    }
    let mut states: Vec<IdentityState> = vec![];
    let mut by_session: IndexMap<String, Vec<usize>> = IndexMap::new();
    let mut roots_by_session: IndexMap<String, IndexMap<String, Vec<usize>>> = IndexMap::new();
    for (identity, latest) in &latest_by_identity {
        let idx = states.len();
        states.push(IdentityState { latest, registration: registration.get(identity).copied(), ephemeral_launch: ephemeral_launch.contains(identity), heartbeat: latest_hb.get(identity).copied() });
        let sid = js_str(latest.get("sessionId"));
        by_session.entry(sid.clone()).or_default().push(idx);
        roots_by_session.entry(sid).or_default().entry(js_str(state_root_of(latest))).or_default().push(idx);
    }
    let pick = |idxs: &[usize], states: &[IdentityState]| -> Option<usize> {
        let refs: Vec<&IdentityState> = idxs.iter().map(|i| &states[*i]).collect();
        let best = preferred(&refs)?;
        idxs.iter().copied().find(|i| std::ptr::eq(&states[*i], best))
    };
    let mut unresolved: HashMap<String, IndexMap<String, Vec<usize>>> = HashMap::new();
    let mut fencing: HashMap<String, IndexMap<String, Vec<usize>>> = HashMap::new();
    for (sid, roots) in &roots_by_session {
        for (root, idxs) in roots {
            let Some(cur) = pick(idxs, &states) else { continue };
            if is_terminal_event(states[cur].latest) {
                continue;
            }
            unresolved.entry(sid.clone()).or_default().insert(root.clone(), idxs.clone());
            if is_direct_gc_fence_row(states[cur].latest, &agent_identity, &mut root_identity) {
                continue;
            }
            fencing.entry(sid.clone()).or_default().insert(root.clone(), idxs.clone());
        }
    }
    let mut identities = vec![];
    let mut sessions = vec![];
    for (sid, idxs) in &by_session {
        let fence = fencing.get(sid);
        let unres = unresolved.get(sid);
        let ambiguous = fence.map_or(0, IndexMap::len) > 1;
        for i in idxs {
            identities.push(project_identity(&states[*i], ambiguous, now, probed));
        }
        let Some(default_auth) = pick(idxs, &states) else { continue };
        if s_of(states[default_auth].latest, "type") == Some("session_deleted") {
            continue;
        }
        let mut authority = default_auth;
        let surviving = if fence.map_or(0, IndexMap::len) == 1 {
            fence
        } else if fence.map_or(0, IndexMap::len) == 0 {
            unres
        } else {
            None
        };
        if let Some(surviving) = surviving.filter(|s| s.len() == 1)
            && let Some(only) = surviving.values().next()
            && let Some(a) = pick(only, &states)
        {
            authority = a;
        }
        sessions.push(project_identity(&states[authority], ambiguous, now, probed));
    }
    Projection { identities, sessions }
}

/// 원본 `SessionList`.
pub struct SessionList {
    pub index_seq: f64,
    pub sessions: Vec<IndexedSession>,
    pub warnings: Vec<String>,
}

// ───────────────────────────── 복구 ─────────────────────────────

/// 원본 `SessionIndexRepairResult`.
pub struct RepairResult {
    pub diagnosis: Diagnosis,
    pub repaired: bool,
    pub quarantine_path: Option<PathBuf>,
}

/// 원본 `#repairUnderLock`(1779-1808)의 파일 쪽 작업: 증거를 격리하고 유효 접두를 스냅샷으로 다시 게시하며 로그를 비운다. 잠금은 호출자가 쥔다.
pub fn repair_under_lock(agent_dir: &Path, policy: &RetentionPolicy) -> Result<RepairResult> {
    let scan = scan(agent_dir).map_err(scan_error)?;
    if scan.diagnosis.status != Status::Corrupt {
        return Ok(RepairResult { diagnosis: scan.diagnosis, repaired: false, quarantine_path: None });
    }
    let dir = index_dir(agent_dir);
    let base = dir.join("quarantine");
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&base).map_err(io)?;
    sync_directory(&base.join("x")).map_err(io)?;
    let quarantine = base.join(format!("repair-{}-{}-{}", js_number(now_ms()), std::process::id(), uuid::Uuid::new_v4()));
    fs::DirBuilder::new().mode(0o700).create(&quarantine).map_err(io)?;
    sync_directory(&quarantine.join("x")).map_err(io)?;
    if let Some(b) = &scan.snapshot_contents {
        write_synced(&quarantine.join("index.snapshot.json"), b).map_err(io)?;
    }
    if let Some(b) = &scan.log_contents {
        write_synced(&quarantine.join("index.jsonl"), b).map_err(io)?;
    }
    sync_directory(&quarantine.join("index.jsonl")).map_err(io)?;
    // 보존 정책을 적용해 스냅샷으로 다시 게시한다(그렇지 않으면 잠금 아래에서 매번 긴 이력을 다시 읽게 된다).
    let mut all = scan.snapshot_events.clone();
    all.extend(scan.valid_log_events.clone());
    let events = compact_events(all, policy);
    let snapshot = js_json(&json!({"version": 4, "indexSeq": scan.diagnosis.valid_prefix_seq, "events": events}), None);
    replace_atomically(&snapshot_file(agent_dir), snapshot.as_bytes())?;
    replace_atomically(&log_file(agent_dir), b"")?;
    Ok(RepairResult { diagnosis: scan.diagnosis, repaired: true, quarantine_path: Some(quarantine) })
}

// ───────────────────────────── SessionIndex ─────────────────────────────

/// 한 agent-dir의 세션 색인. 변경은 파일 잠금 아래에서 하고, 읽기는 `replay`로 메모리에 올린 이벤트에서 한다.
pub struct SessionIndex {
    agent_dir: PathBuf,
    policy: RetentionPolicy,
    lock_options: FileLockOptions,
    events: Vec<Event>,
    warnings: Vec<String>,
    log_offset: usize,
    corrupt_suffix: bool,
    /// 메모리 상태가 반영한 색인 파일(스냅샷·로그)의 모양. 잠금 아래에서 파일이 이것과 같으면 다시 읽어도 같은 상태라
    /// 재생을 건너뛴다(원본은 매번 전체를 다시 읽어 로그가 회전 크기 4 MB까지 자라는 동안 덧붙이기마다 비용이 늘었다).
    observed: Option<IndexFilesStamp>,
    /// 마지막 전체 감사의 입장 표(이벤트 목록이 그 뒤로 덧붙기만 했을 때만 쓴다).
    admission_cache: Option<AdmissionCache>,
}

/// 파일 하나의 모양(장치·inode·크기·mtime·ctime, ns). 덧붙이기·교체·잘라내기는 이 중 하나를 바꾼다.
type FileStamp = (u64, u64, u64, i64, i64, i64, i64);

#[derive(Clone, PartialEq, Debug)]
struct IndexFilesStamp {
    snapshot: Option<FileStamp>,
    log: Option<FileStamp>,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::metadata(path).ok()?;
    Some((m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec()))
}

fn index_files_stamp(agent_dir: &Path) -> IndexFilesStamp {
    IndexFilesStamp { snapshot: file_stamp(&snapshot_file(agent_dir)), log: file_stamp(&log_file(agent_dir)) }
}

impl SessionIndex {
    /// 호스트 id를 읽어 색인 잠금 옵션(원본 `sessionIndexLockOptions`)을 만든다.
    pub fn new(agent_dir: &Path) -> Result<Self> {
        let options = FileLockOptions::session_index(&broker_lock_host_identity(agent_dir)?);
        Ok(Self::with_lock_options(agent_dir, options, RetentionPolicy::default()))
    }

    pub fn with_lock_options(agent_dir: &Path, lock_options: FileLockOptions, policy: RetentionPolicy) -> Self {
        Self { agent_dir: agent_dir.to_path_buf(), policy, lock_options, events: vec![], warnings: vec![], log_offset: 0, corrupt_suffix: false, observed: None, admission_cache: None }
    }

    pub fn index_seq(&self) -> f64 {
        self.events.last().map(seq_of).unwrap_or(0.0)
    }

    pub fn events(&self) -> &[Event] {
        &self.events
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// 색인 잠금 아래에서 `operation`을 돌린다(원본 `withSessionIndexLock`).
    fn locked<T>(&mut self, operation: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let file = log_file(&self.agent_dir);
        let options = self.lock_options.clone();
        let guard = crate::file_lock::acquire(&file, &options).map_err(|e| e.to_string())?;
        let outcome = operation(self);
        let released = guard.release().map_err(|e| e.to_string());
        match (outcome, released) {
            (Ok(v), Ok(())) => Ok(v),
            (Err(e), _) => Err(e),
            (Ok(_), Err(e)) => Err(e),
        }
    }

    fn warn(&mut self, message: String) {
        if !self.warnings.contains(&message) {
            self.warnings.push(message);
        }
    }

    fn adopt_scan(&mut self, scan: Scan) -> Result<()> {
        if scan.diagnosis.status == Status::Unsupported {
            return Err(scan.diagnosis.reason.unwrap_or_else(|| "unsupported session index".into()));
        }
        self.events = scan.snapshot_events.into_iter().chain(scan.valid_log_events).collect();
        self.admission_cache = None;
        self.warnings.clear();
        for e in &self.events.clone() {
            if !has_locator_v2(e) {
                self.warn(legacy_locator_diagnostic(e));
            }
        }
        self.log_offset = scan.log_contents.as_ref().map_or(0, Vec::len);
        self.corrupt_suffix = scan.diagnosis.status == Status::Corrupt;
        if scan.diagnosis.reason.as_deref() == Some("invalid snapshot") {
            self.warnings.push("Invalid session index snapshot".into());
        }
        if self.corrupt_suffix {
            self.warnings.push("Corrupt session index entry; replay truncated".into());
        }
        Ok(())
    }

    fn replay_under_lock(&mut self) -> Result<()> {
        // 잠금 아래에서 파일 모양이 마지막으로 반영한 것과 같으면 다시 읽어도 같은 이벤트·경고·손상 판정이 나오고,
        // 감사 후보(거절된 이벤트)도 이미 적혀 있다. 읽기 전에 모양을 잡아 두므로 그 뒤의 변화는 다음 재생이 본다.
        let stamp = index_files_stamp(&self.agent_dir);
        if self.observed.as_ref() == Some(&stamp) {
            return Ok(());
        }
        self.observed = None;
        let scan = scan(&self.agent_dir).map_err(scan_error)?;
        self.adopt_scan(scan)?;
        self.write_audit_under_lock()?;
        self.observed = Some(stamp);
        Ok(())
    }

    /// 원본 `open`/`replay`: 잠금 아래에서 스냅샷과 로그를 다시 읽어 메모리에 올린다.
    pub fn replay(&mut self) -> Result<()> {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(index_dir(&self.agent_dir)).map_err(io)?;
        self.locked(|s| s.replay_under_lock())
    }

    /// 원본 `refresh({ readStartDeadlineAt })`: 잠금을 얻어 읽기를 시작하기까지의 대기만 `deadline_at`으로 제한한다.
    /// 마감 전에 읽기를 시작했으면 끝까지 완료한다.
    pub fn refresh_started_by(&mut self, deadline_at: std::time::Instant) -> Result<()> {
        let expired = "Session index read did not start before its deadline";
        let now = std::time::Instant::now();
        if now >= deadline_at {
            return Err(expired.into());
        }
        fs::DirBuilder::new().recursive(true).mode(0o700).create(index_dir(&self.agent_dir)).map_err(io)?;
        let file = log_file(&self.agent_dir);
        let mut options = self.lock_options.clone();
        let remaining_ms = deadline_at.saturating_duration_since(std::time::Instant::now()).as_millis() as u64;
        if remaining_ms == 0 {
            return Err(expired.into());
        }
        let step_ms = options.retry_delay_ms.max(1);
        options.retries = options.retries.min(remaining_ms.div_ceil(step_ms));
        let guard = crate::file_lock::acquire(&file, &options).map_err(|_| expired.to_string())?;
        let outcome = if std::time::Instant::now() >= deadline_at {
            Err(expired.into())
        } else {
            self.replay_under_lock()
        };
        let released = guard.release().map_err(|e| e.to_string());
        match (outcome, released) {
            (Ok(v), Ok(())) => Ok(v),
            (Err(e), _) => Err(e),
            (Ok(_), Err(e)) => Err(e),
        }
    }

    /// 원본 `#writeAuditUnderLock`: 새로 거절된 이벤트의 기록을 감사 파일에 덧붙인다(indexSeq로 중복 제거, 크면 `.1`로 회전).
    fn write_audit_under_lock(&mut self) -> Result<()> {
        let file = audit_file(&self.agent_dir);
        if let Some(cache) = &self.admission_cache
            && cache.len <= self.events.len()
            && cache.audit_after.as_ref().is_none_or(|stamp| *stamp == file_stamp(&file))
            && self.events[cache.len..].iter().all(|e| cache.admits_neutral(e))
        {
            // 거절 후보 집합이 마지막 전체 감사 때와 같고 그 후보는 이미 적혀 있다: 원본이 다시 훑어도 쓸 줄이 없다.
            let len = self.events.len();
            if let Some(cache) = self.admission_cache.as_mut() {
                cache.len = len;
            }
            return Ok(());
        }
        self.admission_cache = None;
        let candidates = audit_records(&self.events, (self.policy.clock)());
        if candidates.is_empty() {
            self.admission_cache = Some(AdmissionCache::build(&self.events));
            return Ok(());
        }
        self.write_audit_candidates(&file, candidates)?;
        let mut cache = AdmissionCache::build(&self.events);
        cache.audit_after = Some(file_stamp(&file));
        self.admission_cache = Some(cache);
        Ok(())
    }

    fn write_audit_candidates(&self, file: &Path, candidates: Vec<Event>) -> Result<()> {
        let candidate_bytes: usize = candidates.iter().map(|r| js_json(&Value::Object(r.clone()), None).len() + 1).sum();
        if let Ok(m) = fs::metadata(file)
            && m.len() as usize > self.policy.audit_rotate_bytes
            && m.len() as usize > 2 * candidate_bytes
        {
            // 회전 실패는 이후 읽기만 늦출 뿐이라 색인 연산을 실패시키지 않는다.
            let _ = fs::rename(file, format!("{}.1", file.display()));
        }
        let mut seqs: HashSet<u64> = HashSet::new();
        let mut tail = 0usize;
        match fs::read(file) {
            Ok(data) => {
                let complete = data.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
                tail = data.len() - complete;
                for line in String::from_utf8_lossy(&data).split('\n') {
                    if let Ok(v) = serde_json::from_str::<Value>(line)
                        && let Some(n) = v.get("indexSeq").and_then(Value::as_f64)
                    {
                        seqs.insert(n.to_bits());
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io(e)),
        }
        let pending: Vec<String> = candidates.iter().filter(|r| !seqs.contains(&n_of(r, "indexSeq").unwrap_or(f64::NAN).to_bits())).map(|r| js_json(&Value::Object(r.clone()), None)).collect();
        if pending.is_empty() {
            return Ok(());
        }
        let rows = pending.join("\n");
        // 중단된 쓰기가 남긴 꼬리 뒤에서 새 줄을 시작한다.
        append_sync(file, &if tail > 0 { format!("\n{rows}") } else { rows })
    }

    /// 원본 `append`(1901-1969). 잠금 아래에서 다시 읽고(손상된 꼬리는 격리 복구) 다음 indexSeq로 서명해 한 줄을 덧붙인다.
    ///
    /// 키 순서는 JS 객체 전개(`{...input, version, indexSeq, ts}`)와 같다: `input`의 키가 먼저, 없는 키는 version·indexSeq·ts 순으로 뒤에 붙고,
    /// 호스트 자신의 pid면 `hostIncarnation`이, 마지막에 `checksum`이 붙는다.
    pub fn append(&mut self, input: Event) -> Result<Event> {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(index_dir(&self.agent_dir)).map_err(io)?;
        // 자신의 pid의 incarnation은 잠금 밖에서 구한다(pid는 프로세스 수명 동안 고정이라 경합이 없다).
        let own_incarnation = if input.get("hostIncarnation").is_none_or(Value::is_null) && n_of(&input, "pid") == Some(std::process::id() as f64) {
            input.get("processIncarnation").and_then(Value::as_str).map(str::to_string).or_else(|| process::process_incarnation(std::process::id() as f64))
        } else {
            None
        };
        self.locked(|s| {
            s.replay_under_lock()?;
            if s.corrupt_suffix {
                // 손상된 로그를 쓰는 낡은 브로커가 다시 망가뜨려도 위임 세션이 영구히 막히지 않게, 증거를 격리하고 유효 접두를 다시 게시한 뒤 계속한다.
                repair_under_lock(&s.agent_dir, &s.policy)?;
                s.replay_under_lock()?;
                if s.corrupt_suffix {
                    return Err("Cannot append to corrupt session index log; automatic repair did not converge — run `gjc gc --repair-session-index` to quarantine evidence and retain the valid prefix".into());
                }
            }
            let mut unsigned = input;
            unsigned.insert("version".into(), json!(SESSION_INDEX_EVENT_VERSION as u64));
            unsigned.insert("indexSeq".into(), json!((s.index_seq() + 1.0) as u64));
            if unsigned.get("ts").is_none_or(Value::is_null) {
                unsigned.insert("ts".into(), json!((s.policy.clock)() as u64));
            }
            if let Some(inc) = own_incarnation
                && unsigned.get("hostIncarnation").is_none_or(Value::is_null)
            {
                unsigned.insert("hostIncarnation".into(), json!(inc));
            }
            // 소유자 내장(in-process owner) 세션은 closeCapability를 게시하고 processIncarnation을 비운다.
            // 어떤 버전의 브로커도 그 프로세스에 시그널을 보내 다른 세션을 함께 죽이지 못하도록 막기 위함이다.
            if s_of(&unsigned, "type") == Some("host_registered")
                && n_of(&unsigned, "endpointGeneration").is_some_and(|g| g > 0.0)
                && unsigned.get("lifecycleRequestId").is_none_or(Value::is_null)
                && unsigned.get("closeCapability").is_some_and(|v| !v.is_null())
            {
                unsigned.shift_remove("processIncarnation");
            }
            let event = s.append_signed_under_lock(unsigned)?;
            s.write_audit_under_lock()?;
            if s.log_offset >= ROTATE_BYTES {
                s.rotate()?;
            }
            Ok(event)
        })
    }

    /// 원본 `unregisterIfCurrent`(2061-2165): `expected`(이 호스트가 등록 때 받은 `host_registered` 이벤트)가 아직 그 세션의 현재 권한 행일 때만
    /// `host_unregistered`를 덧붙인다. 다른 세대·다른 호스트가 이어받았거나 이미 종료·해제됐으면 아무것도 쓰지 않고 `false`다.
    /// OS 조사는 잠금 밖에서 하고(원본 #4544), 잠금 아래에서는 조사 없이 판정한다.
    pub fn unregister_if_current(&mut self, expected: &Event, reason: Option<&str>) -> Result<bool> {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(index_dir(&self.agent_dir)).map_err(io)?;
        let mut probed: ProbedIncarnations = HashMap::new();
        for row in reduce_events(&self.events, (self.policy.clock)(), &self.agent_dir, None).identities {
            if row.recorded_incarnation().is_some() && process::pid_alive(row.pid) {
                probed.insert(row.probe_key(), process::process_incarnation(row.pid));
            }
        }
        let locator_of = |v: &Value| (v.get("cwd").and_then(Value::as_str).map(resolve_equivalent_path), v.get("stateRoot").and_then(Value::as_str).map(|r| normalize(std::path::absolute(r).unwrap_or_else(|_| PathBuf::from(r)))));
        let expected_locator = locator_of(expected.get("locator").unwrap_or(&Value::Null));
        let same_value = |a: Option<&Value>, b: Option<&Value>| a.filter(|v| !v.is_null()) == b.filter(|v| !v.is_null());
        self.locked(|s| {
            s.replay_under_lock()?;
            if s.corrupt_suffix {
                return Err("Cannot conditionally unregister from a corrupt session index".into());
            }
            let session_id = s_of(expected, "sessionId").unwrap_or_default();
            let generation = n_of(expected, "endpointGeneration");
            let identities = reduce_events(&s.events, (s.policy.clock)(), &s.agent_dir, Some(&probed)).identities;
            let expected_incarnation = expected.get("hostIncarnation").filter(|v| !v.is_null()).or_else(|| expected.get("processIncarnation").filter(|v| !v.is_null()));
            let current = identities.iter().find(|row| {
                row.session_id == session_id
                    && Some(row.endpoint_generation) == generation
                    && Some(row.pid) == n_of(expected, "pid")
                    && same_value(row.endpoint_mtime_ms.as_ref(), expected.get("endpointMtimeMs"))
                    && same_value(row.endpoint_file_id.as_ref(), expected.get("endpointFileId"))
                    && same_value(row.lifecycle_request_id.as_ref(), expected.get("lifecycleRequestId"))
                    && same_value(row.process_incarnation.as_ref(), expected.get("processIncarnation"))
                    && same_value(row.host_incarnation.as_ref().or(row.process_incarnation.as_ref()), expected_incarnation)
                    && locator_of(&row.locator) == expected_locator
            });
            // 같은 세션·같은 위치에서 종료되지 않은 행 가운데 세대, 같으면 indexSeq가 가장 큰 행이 현재 권한이다.
            let mut current_root: Option<&IndexedSession> = None;
            for row in &identities {
                if row.session_id != session_id || row.terminal || locator_of(&row.locator) != expected_locator {
                    continue;
                }
                if current_root.is_none_or(|c| row.endpoint_generation > c.endpoint_generation || (row.endpoint_generation == c.endpoint_generation && row.index_seq > c.index_seq)) {
                    current_root = Some(row);
                }
            }
            let Some(current) = current else { return Ok(false) };
            if !current_root.is_some_and(|c| std::ptr::eq(c, current)) || current.terminal || current.terminal_uncertain {
                return Ok(false);
            }
            // 원본 `hostUnregisteredAfter`: 이미 이 등록 뒤에 같은 신원의 해제가 있으면 또 쓰지 않는다.
            let registered_seq = seq_of(expected);
            let lifecycle = expected.get("lifecycleRequestId").filter(|v| !v.is_null());
            let after = s.events.iter().rev().any(|e| {
                s_of(e, "type") == Some("host_unregistered")
                    && seq_of(e) > registered_seq
                    && s_of(e, "sessionId") == Some(session_id)
                    && n_of(e, "endpointGeneration") == generation
                    && n_of(e, "pid") == n_of(expected, "pid")
                    && same_value(e.get("endpointFileId"), expected.get("endpointFileId"))
                    && locator_of(e.get("locator").unwrap_or(&Value::Null)) == expected_locator
                    && (lifecycle.is_none() || e.get("lifecycleRequestId") == lifecycle)
                    && (expected_incarnation.is_none() || same_value(e.get("hostIncarnation").or(e.get("processIncarnation")), expected_incarnation))
            });
            if after {
                return Ok(false);
            }
            let mut unsigned = Event::new();
            unsigned.insert("version".into(), json!(SESSION_INDEX_EVENT_VERSION as u64));
            unsigned.insert("indexSeq".into(), json!((s.index_seq() + 1.0) as u64));
            unsigned.insert("ts".into(), json!((s.policy.clock)() as u64));
            unsigned.insert("type".into(), json!("host_unregistered"));
            for key in ["sessionId", "locator", "endpointGeneration", "pid", "processIncarnation", "hostIncarnation", "endpointMtimeMs", "endpointFileId", "lifecycleRequestId"] {
                if let Some(v) = expected.get(key).filter(|v| !v.is_null()) {
                    unsigned.insert(key.into(), v.clone());
                }
            }
            if let Some(reason) = reason {
                unsigned.insert("hostUnregisteredReason".into(), json!(reason));
            }
            s.append_signed_under_lock(unsigned)?;
            s.write_audit_under_lock()?;
            if s.log_offset >= ROTATE_BYTES {
                s.rotate()?;
            }
            Ok(true)
        })
    }

    /// 서명하지 않은 이벤트(`indexSeq`까지 채워진 것)에 체크섬을 붙여 로그에 한 줄 덧붙이고 메모리에 올린다. 잠금 아래에서만 부른다.
    fn append_signed_under_lock(&mut self, unsigned: Event) -> Result<Event> {
        let mut event = unsigned.clone();
        event.insert("checksum".into(), json!(session_index_checksum(&unsigned)));
        let serialized = js_json(&Value::Object(event.clone()), None);
        let before = index_files_stamp(&self.agent_dir);
        // 전체 append와 fsync가 성공한 뒤에만 메모리에 올린다.
        if let Err(e) = append_sync(&log_file(&self.agent_dir), &serialized) {
            self.observed = None;
            return Err(e);
        }
        // 다시 읽었을 때와 같은 값이 되도록 쓴 줄을 다시 해석해 올린다(재생 생략 뒤에도 메모리가 파일과 같은 모양이다).
        let event = match serde_json::from_str::<Value>(&serialized) {
            Ok(Value::Object(parsed)) => parsed,
            _ => event,
        };
        self.events.push(event.clone());
        // 쓰기 직전 메모리가 파일과 같았을 때만 쓴 뒤의 모양을 반영한 것으로 본다.
        self.observed = if self.observed.as_ref() == Some(&before) { Some(index_files_stamp(&self.agent_dir)) } else { None };
        self.log_offset += serialized.len() + 1;
        if !has_locator_v2(&event) {
            self.warn(legacy_locator_diagnostic(&event));
        }
        Ok(event)
    }

    /// 원본 `checkpointLiveHeartbeats`(2633-2830): 호스트 프로세스가 살아 있고 기록된 OS incarnation과 같은 세션마다 `host_heartbeat`를
    /// 주기(`SESSION_HEARTBEAT_INTERVAL_MS`)당 최대 한 번 덧붙인다. 종료·모호·종료 불확실 행과 하트비트가 신선한 행은 건너뛴다.
    /// OS 조사는 잠금 밖에서 하고, 잠금을 얻기까지 [`PROBE_FRESHNESS_MS`]를 넘기면 그 관찰을 버린다(pid 재사용 방지, fail-closed).
    /// 낡은 관찰이면 처음부터 다시 조사하되 [`CHECKPOINT_ATTEMPTS`]번까지, 전체는 [`CHECKPOINT_BUDGET_MS`] 안에서만 한다. 쓴 줄 수를 돌려준다.
    pub fn checkpoint_live_heartbeats(&mut self, now: f64) -> Result<usize> {
        let started = std::time::Instant::now();
        let budget = std::time::Duration::from_millis(CHECKPOINT_BUDGET_MS);
        let mut now = now;
        for attempt in 0..CHECKPOINT_ATTEMPTS {
            if started.elapsed() >= budget || !index_dir(&self.agent_dir).exists() {
                return Ok(0);
            }
            match self.checkpoint_once(now, started, budget)? {
                Some(written) => return Ok(written),
                None if attempt + 1 >= CHECKPOINT_ATTEMPTS => return Ok(0),
                None => now = now_ms(),
            }
        }
        Ok(0)
    }

    /// 한 번의 관찰·기록. `None`이면 관찰이 낡았다(다시 조사해야 한다).
    fn checkpoint_once(&mut self, now: f64, started: std::time::Instant, budget: std::time::Duration) -> Result<Option<usize>> {
        // 후보 선별에는 OS 조사를 하지 않는다(빈 조사 표 = 원본 `skipOsProcessProbes`).
        let none: ProbedIncarnations = HashMap::new();
        let candidates = reduce_events(&self.events, now, &self.agent_dir, Some(&none)).sessions;
        let mut probed: ProbedIncarnations = HashMap::new();
        for row in &candidates {
            if started.elapsed() >= budget {
                return Ok(Some(0));
            }
            if !row.eligible() || row.last_heartbeat_at.as_ref().and_then(Value::as_f64).is_some_and(|at| now - at < SESSION_HEARTBEAT_INTERVAL_MS) {
                continue;
            }
            if row.recorded_incarnation().is_none() {
                continue;
            }
            if !process::pid_alive(row.pid) {
                continue;
            }
            probed.insert(row.probe_key(), process::process_incarnation(row.pid));
        }
        let probed_at = std::time::Instant::now();
        let mut options = self.lock_options.clone();
        let wait_ms = (budget.saturating_sub(started.elapsed()).as_millis() as u64).max(1);
        options.retries = options.retries.min(wait_ms.div_ceil(options.retry_delay_ms.max(1)).max(1));
        let file = log_file(&self.agent_dir);
        let guard = crate::file_lock::acquire(&file, &options).map_err(|e| e.to_string())?;
        let outcome = (|| -> Result<Option<usize>> {
            if probed_at.elapsed() > std::time::Duration::from_millis(PROBE_FRESHNESS_MS) {
                return Ok(None);
            }
            self.replay_under_lock()?;
            if probed_at.elapsed() > std::time::Duration::from_millis(REPLAY_FRESHNESS_MS) {
                return Ok(None);
            }
            if self.corrupt_suffix {
                return Ok(Some(0));
            }
            let rows = reduce_events(&self.events, now, &self.agent_dir, Some(&probed)).sessions;
            let mut events: Vec<Event> = vec![];
            for row in &rows {
                if !row.eligible() || row.last_heartbeat_at.as_ref().and_then(Value::as_f64).is_some_and(|at| now - at < SESSION_HEARTBEAT_INTERVAL_MS) {
                    continue;
                }
                if !process::pid_alive(row.pid) {
                    continue;
                }
                let Some(recorded) = row.recorded_incarnation() else { continue };
                let current = probed.get(&row.probe_key()).cloned().flatten();
                if current.as_deref() != Some(recorded.as_str()) {
                    continue;
                }
                let mut unsigned = Event::new();
                unsigned.insert("version".into(), json!(SESSION_INDEX_EVENT_VERSION as u64));
                unsigned.insert("indexSeq".into(), json!((self.index_seq() + events.len() as f64 + 1.0) as u64));
                unsigned.insert("type".into(), json!("host_heartbeat"));
                unsigned.insert("sessionId".into(), json!(row.session_id));
                unsigned.insert("locator".into(), row.locator.clone());
                unsigned.insert("endpointGeneration".into(), js_integer(row.endpoint_generation));
                unsigned.insert("pid".into(), js_integer(row.pid));
                if let Some(v) = &row.process_incarnation {
                    unsigned.insert("processIncarnation".into(), v.clone());
                }
                if let Some(v) = &row.host_incarnation {
                    unsigned.insert("hostIncarnation".into(), v.clone());
                }
                if let Some(v) = &row.master_role {
                    unsigned.insert("masterRole".into(), v.clone());
                }
                // 브로커가 쓰는 하트비트는 생존만 갱신한다. 호스트가 마지막으로 기록한 활동 상태를 그대로 둔다.
                unsigned.insert("activity".into(), row.activity.clone().unwrap_or_else(|| json!({"state": "active", "at": now as u64})));
                unsigned.insert("ts".into(), json!(now as u64));
                // 같은 시도에서 쓴 줄의 indexSeq가 이어지도록 메모리에 올리지 않고 아래에서 차례로 쓴다.
                events.push(unsigned);
            }
            if events.is_empty() {
                return Ok(Some(0));
            }
            if started.elapsed() >= budget {
                return Ok(Some(0));
            }
            let written = events.len();
            for unsigned in events {
                self.append_signed_under_lock(unsigned)?;
            }
            self.replay_under_lock()?;
            if fs::metadata(&file).map_err(io)?.len() as usize >= ROTATE_BYTES {
                self.rotate()?;
            }
            Ok(Some(written))
        })();
        let released = guard.release().map_err(|e| e.to_string());
        match (outcome, released) {
            (Ok(v), Ok(())) => Ok(v),
            (Err(e), _) => Err(e),
            (Ok(_), Err(e)) => Err(e),
        }
    }

    /// 원본 `#rotate`: 정책을 적용한 스냅샷을 게시하고 로그를 비운다.
    fn rotate(&mut self) -> Result<()> {
        // 회전 뒤의 메모리 이벤트는 스냅샷을 다시 읽은 값과 표현이 다를 수 있으니(드문 일이다) 다음 재생은 파일을 다시 읽는다.
        self.observed = None;
        let events = compact_events(self.events.clone(), &self.policy);
        let snapshot = js_json(&json!({"version": 4, "indexSeq": self.index_seq(), "events": events}), None);
        replace_atomically(&snapshot_file(&self.agent_dir), snapshot.as_bytes())?;
        replace_atomically(&log_file(&self.agent_dir), b"")?;
        self.events = events;
        self.admission_cache = None;
        self.log_offset = 0;
        self.corrupt_suffix = false;
        self.warnings.clear();
        for e in &self.events.clone() {
            if !has_locator_v2(e) {
                self.warn(legacy_locator_diagnostic(e));
            }
        }
        Ok(())
    }

    /// 원본 `compact`: 보존 정책을 적용해 새 스냅샷을 쓰고 로그를 비운다.
    pub fn compact(&mut self) -> Result<()> {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(index_dir(&self.agent_dir)).map_err(io)?;
        self.locked(|s| {
            s.replay_under_lock()?;
            s.rotate()
        })
    }

    /// 원본 `diagnose`.
    pub fn diagnose(&mut self) -> Result<Diagnosis> {
        if !snapshot_file(&self.agent_dir).exists() && !log_file(&self.agent_dir).exists() {
            return Ok(Diagnosis { status: Status::Healthy, valid_prefix_seq: 0.0, snapshot_seq: 0.0, reason: None });
        }
        self.locked(|s| Ok(scan(&s.agent_dir).map_err(scan_error)?.diagnosis))
    }

    /// 원본 `repair`.
    pub fn repair(&mut self) -> Result<RepairResult> {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(index_dir(&self.agent_dir)).map_err(io)?;
        self.locked(|s| {
            let result = repair_under_lock(&s.agent_dir, &s.policy)?;
            if result.repaired {
                s.replay_under_lock()?;
            }
            Ok(result)
        })
    }

    /// 원본 `listSessions`: 메모리에 올린 이벤트의 공개 세션 행. `probed`가 없으면 OS를 직접 조사한다.
    pub fn list_sessions(&self, probed: Option<&ProbedIncarnations>) -> SessionList {
        SessionList { index_seq: self.index_seq(), sessions: reduce_events(&self.events, (self.policy.clock)(), &self.agent_dir, probed).sessions, warnings: self.warnings.clone() }
    }

    /// identity별 행(원본 `listSessionIdentities`).
    pub fn list_session_identities(&self, probed: Option<&ProbedIncarnations>) -> Vec<IndexedSession> {
        reduce_events(&self.events, (self.policy.clock)(), &self.agent_dir, probed).identities
    }

    /// 지정한 세션들만 대상으로 투영·조사하는 identity별 행(원본 `listSessionIdentities(probed, sessionIds)`).
    pub fn list_session_identities_for(&self, probed: Option<&ProbedIncarnations>, session_ids: &HashSet<String>) -> Vec<IndexedSession> {
        reduce_events_for(&self.events, (self.policy.clock)(), &self.agent_dir, probed, Some(session_ids)).identities
    }
}

fn legacy_locator_diagnostic(e: &Event) -> String {
    format!("Session {} has a legacy locator row and must re-register.", js_str(e.get("sessionId")))
}

/// 잠금 없이 디스크의 색인을 읽어 공개 세션 목록을 만든다(읽기 전용 도구용: 골든 비교·진단). 손상·미지원이면 유효 접두만 쓴다.
pub fn read_sessions_readonly(agent_dir: &Path, now: f64) -> Result<(Diagnosis, SessionList)> {
    let scan = scan(agent_dir).map_err(scan_error)?;
    let diagnosis = scan.diagnosis.clone();
    let events: Vec<Event> = scan.snapshot_events.into_iter().chain(scan.valid_log_events).collect();
    let index_seq = events.last().map(seq_of).unwrap_or(0.0);
    let sessions = reduce_events(&events, now, agent_dir, None).sessions;
    Ok((diagnosis, SessionList { index_seq, sessions, warnings: vec![] }))
}

/// 파일을 읽어 문자열로(예제용).
pub fn read_text(path: &Path) -> Result<String> {
    let mut s = String::new();
    fs::File::open(path).map_err(io)?.read_to_string(&mut s).map_err(io)?;
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> FileLockOptions {
        FileLockOptions { retries: 200, retry_delay_ms: 10, ..FileLockOptions::default() }
    }

    fn index(dir: &Path) -> SessionIndex {
        SessionIndex::with_lock_options(dir, opts(), RetentionPolicy::default())
    }

    fn registration(session: &str, generation: u64, pid: u64) -> Event {
        let mut e = Event::new();
        e.insert("type".into(), json!("host_registered"));
        e.insert("sessionId".into(), json!(session));
        e.insert("locator".into(), json!({"cwd": "/work", "worktreeRoot": null, "stateRoot": "/work/.gjc"}));
        e.insert("endpointGeneration".into(), json!(generation));
        e.insert("pid".into(), json!(pid));
        e
    }

    #[test]
    fn unregister_if_current_only_ends_the_exact_current_registration_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut idx = index(dir.path());
        let me = std::process::id() as u64;
        let old = idx.append(registration("s", 100, me)).unwrap();
        let new = idx.append(registration("s", 200, me)).unwrap();
        // 낡은 세대의 해제는 현재 행을 건드리지 않는다.
        assert!(!idx.unregister_if_current(&old, None).unwrap());
        assert!(idx.list_sessions(None).sessions[0].live);
        // 현재 세대는 한 번만 해제되고, 이유가 있으면 행에 남는다.
        assert!(idx.unregister_if_current(&new, Some("detached_idle")).unwrap());
        assert!(!idx.unregister_if_current(&new, None).unwrap(), "이미 해제된 등록은 다시 쓰지 않는다");
        let rows = idx.list_sessions(None).sessions;
        assert!(rows[0].terminal && !rows[0].live);
        assert_eq!(rows[0].host_unregistered_reason, Some("detached_idle"));
        let last = idx.events().last().unwrap();
        assert_eq!(last["type"], "host_unregistered");
        assert_eq!(last["endpointGeneration"], 200);
        // 다른 호스트(다른 pid) 등록은 해제하지 못한다.
        let mut other = registration("t", 100, me);
        other.insert("hostIncarnation".into(), json!("linux:1"));
        let registered = idx.append(other).unwrap();
        let mut forged = registered.clone();
        forged.insert("pid".into(), json!(me + 1));
        assert!(!idx.unregister_if_current(&forged, None).unwrap());
    }

    #[test]
    fn checksum_depends_on_key_order_and_uses_js_numbers() {
        let a: Event = serde_json::from_str(r#"{"version":4,"indexSeq":1,"ts":1795149336910,"x":1.0}"#).unwrap();
        let b: Event = serde_json::from_str(r#"{"indexSeq":1,"version":4,"ts":1795149336910,"x":1}"#).unwrap();
        assert_ne!(session_index_checksum(&a), session_index_checksum(&b), "키 순서가 다르면 체크섬이 달라야 한다");
        // `1.0`은 JS에서 `1`이므로 `x:1`과 같은 바이트로 직렬화된다.
        let c: Event = serde_json::from_str(r#"{"version":4,"indexSeq":1,"ts":1795149336910,"x":1}"#).unwrap();
        assert_eq!(session_index_checksum(&a), session_index_checksum(&c));
        // 알려진 값: sha256('{"a":1}')
        let known: Event = serde_json::from_str(r#"{"a":1}"#).unwrap();
        assert_eq!(session_index_checksum(&known), "015abd7f5cc57a2dd94b7590f04ad8084273905ee33ec5cebeae62276a97f862");
        // 큰 정수와 지수 표기는 JS 서식이다.
        let big: Event = serde_json::from_str(r#"{"n":1e21,"m":0.000001,"k":1.5e-7}"#).unwrap();
        let expected: String = Sha256::digest(br#"{"n":1e+21,"m":0.000001,"k":1.5e-7}"#).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(session_index_checksum(&big), expected);
    }

    #[test]
    fn append_signs_chains_and_scan_accepts() {
        let dir = tempfile::tempdir().unwrap();
        let mut idx = index(dir.path());
        let me = std::process::id() as u64;
        let e1 = idx.append(registration("s1", 100, me)).unwrap();
        let e2 = idx.append(registration("s2", 200, me)).unwrap();
        assert_eq!(e1["indexSeq"], json!(1));
        assert_eq!(e2["indexSeq"], json!(2));
        let keys: Vec<&String> = e1.keys().collect();
        assert_eq!(keys, ["type", "sessionId", "locator", "endpointGeneration", "pid", "version", "indexSeq", "ts", "hostIncarnation", "checksum"]);
        assert_eq!(e1["version"], json!(4));
        let scanned = scan(dir.path()).ok().unwrap();
        assert_eq!(scanned.diagnosis.status, Status::Healthy);
        assert_eq!(scanned.valid_log_events.len(), 2);
        let mut unsigned = e1.clone();
        let sum = unsigned.shift_remove("checksum").unwrap();
        assert_eq!(sum, json!(session_index_checksum(&unsigned)));
        // 원본이 파일을 만들 때와 같은 권한.
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(log_file(dir.path())).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(index_dir(dir.path())).unwrap().permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn list_sessions_marks_live_only_with_fresh_matching_registration() {
        let dir = tempfile::tempdir().unwrap();
        let mut idx = index(dir.path());
        let me = std::process::id() as u64;
        idx.append(registration("alive", 100, me)).unwrap();
        // 죽은 pid.
        let mut dead = registration("dead", 100, 4_000_000);
        dead.insert("hostIncarnation".into(), json!("linux:1"));
        idx.append(dead).unwrap();
        let list = idx.list_sessions(None);
        let alive = list.sessions.iter().find(|s| s.session_id == "alive").unwrap();
        assert!(alive.live && !alive.terminal && !alive.ambiguous);
        assert_eq!(alive.identity_provenance, "composite");
        let dead = list.sessions.iter().find(|s| s.session_id == "dead").unwrap();
        assert!(!dead.live);
        // 해제하면 terminal.
        let mut un = registration("alive", 100, me);
        un.insert("type".into(), json!("host_unregistered"));
        idx.append(un).unwrap();
        let list = idx.list_sessions(None);
        let alive = list.sessions.iter().find(|s| s.session_id == "alive").unwrap();
        assert!(alive.terminal && !alive.live);
    }

    #[test]
    fn stale_heartbeat_is_not_live_and_two_roots_are_ambiguous() {
        let dir = tempfile::tempdir().unwrap();
        let mut idx = index(dir.path());
        let me = std::process::id() as u64;
        let mut old = registration("s", 100, me);
        old.insert("ts".into(), json!(1_000));
        idx.append(old).unwrap();
        assert!(!idx.list_sessions(None).sessions[0].live, "오래된 등록은 live가 아니다");
        let mut other = registration("s", 100, me);
        other.insert("locator".into(), json!({"cwd": "/work", "worktreeRoot": null, "stateRoot": "/elsewhere/.gjc"}));
        idx.append(other).unwrap();
        let rows = idx.list_sessions(None).sessions;
        assert_eq!(rows.len(), 1);
        assert!(rows[0].ambiguous && !rows[0].live, "상태 루트가 둘이면 모호하고 live가 아니다");
    }

    #[test]
    fn newer_registration_rejects_old_incarnation_and_audits_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut idx = index(dir.path());
        let me = std::process::id() as u64;
        let mut first = registration("s", 100, me);
        first.insert("hostIncarnation".into(), json!("linux:1"));
        idx.append(first).unwrap();
        let mut second = registration("s", 100, me);
        second.insert("hostIncarnation".into(), json!("linux:2"));
        idx.append(second).unwrap();
        let mut stale_hb = registration("s", 100, me);
        stale_hb.insert("type".into(), json!("host_heartbeat"));
        stale_hb.insert("hostIncarnation".into(), json!("linux:1"));
        idx.append(stale_hb).unwrap();
        let audit = fs::read_to_string(audit_file(dir.path())).unwrap();
        let rows: Vec<Value> = audit.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(rows.len(), 2, "첫 등록과 낡은 하트비트가 거절된다: {audit}");
        assert!(rows.iter().all(|r| r["code"] == "rejected_superseded_incarnation" && r["supersededByIncarnation"] == "linux:2" && r["supersededByIndexSeq"] == 2));
        // 재생해도 감사 행이 불어나지 않는다(indexSeq로 멱등).
        idx.replay().unwrap();
        assert_eq!(fs::read_to_string(audit_file(dir.path())).unwrap().lines().count(), 2);
    }

    #[test]
    fn corrupt_tail_is_quarantined_and_append_continues() {
        let dir = tempfile::tempdir().unwrap();
        let mut idx = index(dir.path());
        let me = std::process::id() as u64;
        idx.append(registration("s", 100, me)).unwrap();
        let mut f = OpenOptions::new().append(true).open(log_file(dir.path())).unwrap();
        f.write_all(b"{\"not\":\"valid checksum\"}\n").unwrap();
        drop(f);
        let diag = scan(dir.path()).ok().unwrap().diagnosis;
        assert_eq!(diag.status, Status::Corrupt);
        assert_eq!(diag.valid_prefix_seq, 1.0);
        let e = idx.append(registration("t", 200, me)).unwrap();
        assert_eq!(e["indexSeq"], json!(2), "복구된 접두 위에 이어 쓴다");
        assert_eq!(scan(dir.path()).ok().unwrap().diagnosis.status, Status::Healthy);
        assert_eq!(fs::read_dir(index_dir(dir.path()).join("quarantine")).unwrap().count(), 1);
    }

    #[test]
    fn clean_admission_shortcut_writes_the_same_audit_as_a_full_pass() {
        let dir = tempfile::tempdir().unwrap();
        let mut idx = index(dir.path());
        let with = |mut e: Event, ty: &str, inc: &str| {
            e.insert("type".into(), json!(ty));
            e.insert("hostIncarnation".into(), json!(inc));
            e
        };
        let audited = |dir: &Path| -> Vec<u64> {
            let mut v: Vec<u64> = fs::read_to_string(audit_file(dir))
                .unwrap_or_default()
                .lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok()?.get("indexSeq")?.as_u64())
                .collect();
            v.sort_unstable();
            v
        };
        let expected = |idx: &SessionIndex| -> Vec<u64> {
            let mut v: Vec<u64> = audit_records(idx.events(), 0.0).iter().filter_map(|r| r.get("indexSeq")?.as_u64()).collect();
            v.sort_unstable();
            v
        };
        // pid를 내 것과 다르게 두어 hostIncarnation을 직접 정한다.
        idx.append(with(registration("s1", 100, 999_999), "host_registered", "A")).unwrap();
        idx.append(with(registration("s2", 100, 999_999), "host_registered", "A")).unwrap();
        for _ in 0..3 {
            idx.append(with(registration("s1", 100, 999_999), "host_heartbeat", "A")).unwrap();
        }
        assert!(audited(dir.path()).is_empty(), "거절이 없으면 감사에 쓸 것이 없다");
        // 같은 튜플을 다른 incarnation이 이어받으면 A의 줄들이 거절된다.
        idx.append(with(registration("s1", 100, 999_999), "host_registered", "B")).unwrap();
        assert_eq!(audited(dir.path()), expected(&idx));
        // 거절된 incarnation의 새 하트비트도 감사에 더해진다.
        idx.append(with(registration("s1", 100, 999_999), "host_heartbeat", "A")).unwrap();
        assert_eq!(audited(dir.path()), expected(&idx));
        // 거절이 있는 상태에서 입장되는 하트비트는 감사 파일을 건드리지 않는다.
        let before = fs::read(audit_file(dir.path())).unwrap();
        idx.append(with(registration("s1", 100, 999_999), "host_heartbeat", "B")).unwrap();
        assert_eq!(fs::read(audit_file(dir.path())).unwrap(), before);
        // 감사 파일이 밖에서 지워지면 원본처럼 후보를 다시 적는다.
        fs::remove_file(audit_file(dir.path())).unwrap();
        idx.append(with(registration("s1", 100, 999_999), "host_heartbeat", "B")).unwrap();
        assert_eq!(audited(dir.path()), expected(&idx));
        // 묘비 뒤의 낡은 줄(새 등록 없이 온 하트비트)은 거절된다.
        idx.append(with(registration("s2", 100, 999_999), "session_deleted", "A")).unwrap();
        idx.append(with(registration("s2", 100, 999_999), "host_heartbeat", "A")).unwrap();
        let all = expected(&idx);
        assert_eq!(audited(dir.path()), all);
        assert!(all.contains(&(idx.index_seq() as u64)), "묘비 뒤 하트비트");
        // 거절이 없는 새 디렉터리에서 묘비 뒤 재등록은 입장되고, 그 뒤 하트비트도 입장된다.
        let dir2 = tempfile::tempdir().unwrap();
        let mut idx2 = index(dir2.path());
        idx2.append(with(registration("s3", 100, 999_999), "host_registered", "A")).unwrap();
        idx2.append(with(registration("s3", 100, 999_999), "session_deleted", "A")).unwrap();
        idx2.append(with(registration("s3", 100, 999_999), "host_registered", "A")).unwrap();
        idx2.append(with(registration("s3", 100, 999_999), "host_heartbeat", "A")).unwrap();
        assert_eq!(audited(dir2.path()), expected(&idx2));
        assert!(expected(&idx2).is_empty());
        // 거절이 없던 표에서 새 중립 이벤트가 거절될 때(다른 incarnation·묘비 뒤) 지름길을 타지 않고 감사한다.
        let dir3 = tempfile::tempdir().unwrap();
        let mut idx3 = index(dir3.path());
        idx3.append(with(registration("s5", 100, 999_999), "host_registered", "B")).unwrap();
        idx3.append(with(registration("s5", 100, 999_999), "host_heartbeat", "B")).unwrap();
        idx3.append(with(registration("s5", 100, 999_999), "host_heartbeat", "A")).unwrap();
        assert_eq!(audited(dir3.path()), vec![3]);
        let dir4 = tempfile::tempdir().unwrap();
        let mut idx4 = index(dir4.path());
        idx4.append(with(registration("s6", 100, 999_999), "host_registered", "A")).unwrap();
        idx4.append(with(registration("s6", 100, 999_999), "session_deleted", "A")).unwrap();
        idx4.append(with(registration("s6", 100, 999_999), "host_heartbeat", "A")).unwrap();
        assert_eq!(audited(dir4.path()), vec![3]);
        assert_eq!(expected(&idx4), vec![3]);
    }

    #[test]
    fn skipped_replay_matches_rescan_and_sees_other_writers() {
        let dir = tempfile::tempdir().unwrap();
        let me = std::process::id() as u64;
        let mut a = index(dir.path());
        let mut b = index(dir.path());
        a.append(registration("s1", 100, me)).unwrap();
        // 파일이 그대로면 a는 다시 읽지 않고 이어 쓴다.
        assert_eq!(a.append(registration("s2", 100, me)).unwrap()["indexSeq"], json!(2));
        // 다른 인스턴스(다른 프로세스와 같다)가 덧붙이면 a는 파일 모양이 바뀐 것을 보고 다시 읽는다.
        assert_eq!(b.append(registration("s3", 100, me)).unwrap()["indexSeq"], json!(3));
        assert_eq!(a.append(registration("s4", 100, me)).unwrap()["indexSeq"], json!(4));
        // 재생을 건너뛴 a의 메모리 이벤트는 새로 열어 다시 읽은 것과 같다.
        let mut fresh = index(dir.path());
        fresh.replay().unwrap();
        assert_eq!(a.events(), fresh.events());
        assert_eq!(a.warnings(), fresh.warnings());
    }

    #[test]
    fn compact_rotates_to_snapshot_and_keeps_indexseq() {
        let dir = tempfile::tempdir().unwrap();
        let mut idx = index(dir.path());
        let me = std::process::id() as u64;
        for i in 0..5 {
            idx.append(registration(&format!("s{i}"), 100, me)).unwrap();
        }
        let mut hb = registration("s0", 100, me);
        hb.insert("type".into(), json!("host_heartbeat"));
        idx.append(hb.clone()).unwrap();
        idx.append(hb).unwrap();
        idx.compact().unwrap();
        assert_eq!(fs::read(log_file(dir.path())).unwrap().len(), 0);
        let scanned = scan(dir.path()).ok().unwrap();
        assert_eq!(scanned.diagnosis.status, Status::Healthy);
        assert_eq!(scanned.diagnosis.valid_prefix_seq, 7.0);
        // 옛 하트비트는 접히고(6번 삭제) 마지막(7번)만 남는다. 번호는 다시 매기지 않는다.
        let seqs: Vec<f64> = scanned.snapshot_events.iter().map(seq_of).collect();
        assert_eq!(seqs, [1.0, 2.0, 3.0, 4.0, 5.0, 7.0]);
        let e = idx.append(registration("n", 1, me)).unwrap();
        assert_eq!(e["indexSeq"], json!(8));
    }

    #[test]
    fn retention_expires_old_sessions_but_keeps_tombstones_and_anchor() {
        let policy = RetentionPolicy { clock: || 10_000_000_000_000.0, ..RetentionPolicy::default() };
        let ev = |seq: u64, sid: &str, ty: &str, ts: f64| -> Event {
            let mut e = Event::new();
            e.insert("indexSeq".into(), json!(seq));
            e.insert("type".into(), json!(ty));
            e.insert("sessionId".into(), json!(sid));
            e.insert("endpointGeneration".into(), json!(1));
            e.insert("locator".into(), json!({"stateRoot": "/r"}));
            e.insert("ts".into(), json!(ts));
            e
        };
        let now = 10_000_000_000_000.0;
        let old = now - DEFAULT_RETENTION_MAX_AGE_MS - 1.0;
        let events = vec![ev(1, "old", "host_registered", old), ev(2, "gone", "session_deleted", old), ev(3, "fresh", "host_registered", now), ev(4, "anchor", "host_registered", old)];
        let kept: Vec<f64> = compact_events(events, &policy).iter().map(seq_of).collect();
        assert_eq!(kept, [2.0, 3.0, 4.0]);
    }

    #[test]
    fn concurrent_appends_from_threads_lose_nothing() {
        let dir = std::sync::Arc::new(tempfile::tempdir().unwrap());
        let me = std::process::id() as u64;
        let handles: Vec<_> = (0..4)
            .map(|t| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    let mut idx = SessionIndex::with_lock_options(dir.path(), FileLockOptions { retries: 600, retry_delay_ms: 10, ..FileLockOptions::default() }, RetentionPolicy::default());
                    for i in 0..15 {
                        idx.append(registration(&format!("t{t}-{i}"), 100, me)).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let scanned = scan(dir.path()).ok().unwrap();
        assert_eq!(scanned.diagnosis.status, Status::Healthy);
        assert_eq!(scanned.valid_log_events.len(), 60);
        let ids: HashSet<String> = scanned.valid_log_events.iter().map(|e| js_str(e.get("sessionId"))).collect();
        assert_eq!(ids.len(), 60);
    }

    #[test]
    fn owner_routed_close_capability_omits_process_incarnation_and_keeps_liveness() {
        let dir = tempfile::tempdir().unwrap();
        let mut idx = index(dir.path());
        let me = std::process::id() as u64;
        let mut reg = registration("owner-sess", 100, me);
        reg.insert("processIncarnation".into(), json!("linux:999"));
        reg.insert("closeCapability".into(), json!("close-cap-token-1"));
        let appended = idx.append(reg).unwrap();
        assert!(appended.get("processIncarnation").is_none(), "owner-routed row must omit processIncarnation");
        assert_eq!(appended.get("closeCapability"), Some(&json!("close-cap-token-1")));
        assert!(appended.get("hostIncarnation").is_some(), "hostIncarnation remains set for liveness");

        let rows = idx.list_sessions(None).sessions;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].close_capability, Some(json!("close-cap-token-1")));
        assert!(rows[0].process_incarnation.is_none());
        assert!(rows[0].host_incarnation.is_some());
        assert_eq!(rows[0].to_value().get("closeCapability"), Some(&json!("close-cap-token-1")));

        // Lifecycle-owned session keeps processIncarnation even if closeCapability was set.
        let mut lc = registration("lc-sess", 100, me);
        lc.insert("processIncarnation".into(), json!(process::own_incarnation().unwrap()));
        lc.insert("lifecycleRequestId".into(), json!("req-1"));
        lc.insert("closeCapability".into(), json!("ignored-cap"));
        let lc_appended = idx.append(lc).unwrap();
        assert!(lc_appended.get("processIncarnation").is_some());
    }

    #[test]
    fn scoped_identities_and_refresh_started_by_and_transient_lock_errors() {
        let dir = tempfile::tempdir().unwrap();
        let mut idx = index(dir.path());
        let me = std::process::id() as u64;
        idx.append(registration("s1", 100, me)).unwrap();
        idx.append(registration("s2", 100, me)).unwrap();

        let only_s1: HashSet<String> = ["s1".to_string()].into_iter().collect();
        let scoped = idx.list_session_identities_for(None, &only_s1);
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].session_id, "s1");

        let expired = std::time::Instant::now().checked_sub(std::time::Duration::from_millis(1)).unwrap_or_else(std::time::Instant::now);
        assert!(idx.refresh_started_by(expired).is_err());
        let future = std::time::Instant::now() + std::time::Duration::from_secs(5);
        idx.refresh_started_by(future).unwrap();

        assert_eq!(DIRECT_SESSION_REGISTRATION_ATTEMPTS, 3);
        assert!(is_transient_session_index_lock_error("EBUSY: busy"));
        assert!(is_transient_session_index_lock_error("removal_record_busy"));
        assert!(!is_transient_session_index_lock_error("refused_lock_release"));
    }
}

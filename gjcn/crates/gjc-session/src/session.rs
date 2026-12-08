//! 원본과 같은 JSONL 세션 파일을 읽고 쓰는 `SessionManager` (계약 §2·§3).
//!
//! 첫 줄은 헤더(`type:"session"`, `version:5`), 나머지는 `id`/`parentId` 트리를 이루는 엔트리 또는
//! 패치 레코드(`header_patch`, `entry_patch`)다. 모르는 엔트리 종류·필드는 `serde_json::Value`로 보존하고,
//! 손상된 줄은 건너뛰며 개수를 `skipped_lines()`로 보고한다. 쓰기는 append 전용이며 엔트리 한 줄을
//! 한 번의 `write`로 쓴다(`O_APPEND|O_NOFOLLOW`).
//!
//! 미구현:
//! - 세션 JSONL 자체의 파일 잠금(원본도 세션 파일 쓰기 락 사용처가 확인되지 않았다: 계약 §11-2).
//!   관리형 스토리지 락(`acquireExclusiveLockSync`)과 스필 빌드 락도 구현하지 않는다.
//! - `createBranchedSession` / `forkFrom`(`fork_from`은 captured 가지만 옮겼다), 세션 GC, 레거시→v2 디렉터리 복사 마이그레이션.
//! - v1→v5 파일 마이그레이션(`id`가 없는 레코드는 트리에 넣지 않고 `skipped_lines`로 센다).
//! - 콜드 스필의 읽기(`session_cold_ref`, 덜어 낸 본문 되살리기)와 컨텍스트 크기 예산 검사. 덜어 내기는 `evict`에 있다.
//! - `pythonExecution` 역할 메시지의 LLM 변환(`bashExecution`은 `bash_execution_to_llm`으로, `fileMention`은
//!   `gjc_tools::file_mention::to_llm_message`로 변환한다. 복원 시 제외하고 `SessionContext::dropped_messages`에 센다).
//! - 포인터 파일/터미널 breadcrumb 기반 이어하기(`readTerminalBreadcrumb`).

use crate::claim_set::{ResolvedSessionOwnership, SessionClaimSet, with_scoped_session_claim};
use crate::managed_storage::{
    ManagedAppendIdentityMismatchError, ManagedCommittedMutationError, ManagedFileIdentity,
    ManagedWriteError, append_managed_checked, capture_managed_identity, replace_managed_checked,
};
use crate::ownership::SessionOwnershipError;
use crate::ownership::holder::SessionHeldError;
use crate::ownership::operator_error::OperatorError;
use crate::paths::{self, Paths};
use crate::prompt;
use gjc_core::{Message, UserContent, UserContentBlock, UserMessage};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// 현재 세션 파일 버전.
pub const CURRENT_SESSION_VERSION: u64 = 5;
/// Maximum transcript size loaded eagerly into memory (128 MiB).
pub const EAGER_RESUME_TRANSCRIPT_MAX_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum transcript size admitted by bounded read-only snapshots (2 GiB + 1 MiB).
pub const BOUNDED_RESUME_TRANSCRIPT_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024 + 1024 * 1024;
const HEADER_MAX_BYTES: u64 = 64 * 1024;
const COMPACTION_SUMMARY_TEMPLATE: &str = include_str!("../prompts/compaction-summary-context.md");
const BRANCH_SUMMARY_TEMPLATE: &str = include_str!("../prompts/branch-summary-context.md");
/// 재개 시 합성하는 tool result 본문.
pub const SYNTHESIZED_TOOL_RESULT_TEXT: &str = "Tool result was not persisted before the previous turn ended; synthesized on resume to keep tool_use/tool_result pairing valid.";

/// 세션 오류.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("입출력 오류: {0}")]
    Io(#[from] io::Error),
    #[error("{0}")]
    Invalid(String),
    #[error("read_only_snapshot")]
    ReadOnlySnapshot,
    #[error("Session transcript exceeds maximum supported size ({size} bytes)")]
    TranscriptOversized { size: u64 },
    #[error("Bounded read-only open unsupported ({size} bytes): {reason}")]
    BoundedOpenUnsupported { size: u64, reason: String },
    #[error("Session transcript was replaced or truncated after the read-only snapshot opened")]
    SnapshotSourceChanged,
    #[error(transparent)]
    Held(#[from] SessionHeldError),
    #[error(transparent)]
    Ownership(#[from] SessionOwnershipError),
    #[error(transparent)]
    IdentityMismatch(#[from] ManagedAppendIdentityMismatchError),
    #[error(transparent)]
    CommittedUncertain(#[from] ManagedCommittedMutationError),
    #[error("transcript_busy")]
    TranscriptBusy,
}

impl SessionError {
    /// Operator-safe explanation when this error carries one.
    pub fn operator_message(&self) -> Option<&str> {
        match self {
            Self::Held(e) => e.operator_message(),
            Self::Ownership(e) => e.operator_message(),
            Self::IdentityMismatch(e) => e.operator_message(),
            _ => None,
        }
    }

    /// Retryable bounded transcript lock wait refusal (never latches).
    pub fn is_transcript_busy(&self) -> bool {
        matches!(self, Self::TranscriptBusy)
    }
}

impl From<ManagedWriteError> for SessionError {
    fn from(err: ManagedWriteError) -> Self {
        match err {
            ManagedWriteError::IdentityMismatch(e) => Self::IdentityMismatch(e),
            ManagedWriteError::TranscriptBusy => Self::TranscriptBusy,
            ManagedWriteError::CommittedUncertain(e) => Self::CommittedUncertain(e),
            ManagedWriteError::PreWriteRefusal { code, detail } => {
                if code == "transcript_busy" || code == "destination_busy" {
                    Self::TranscriptBusy
                } else {
                    Self::Invalid(format!("{code}: {detail}"))
                }
            }
            ManagedWriteError::Io(e) => Self::Io(e),
        }
    }
}

/// Event emitted after `/clear`, SDK/remote `context.clear`, or `ctx.clearContext()`.
///
/// Mirrors upstream `SessionContextClearEvent` (`type: "session_context_clear"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionContextClearEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    pub session_id: String,
}

impl SessionContextClearEvent {
    pub const TYPE: &'static str = "session_context_clear";

    pub fn new(session_id: impl Into<String>) -> Self {
        Self { event_type: Self::TYPE.to_string(), session_id: session_id.into() }
    }
}

/// Follow-up message bound to the prompt run (`run_id`) that queued it.
///
/// When the run ends, aborts, or context is cleared, follow-ups from stale runs
/// are discarded rather than firing across run boundaries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunBoundFollowUp {
    pub run_id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Value>,
    pub queued_at_ms: u64,
}

/// Queue of prompt-run-bound follow-ups.
#[derive(Debug, Default, Clone)]
pub struct RunBoundFollowUpQueue {
    items: VecDeque<RunBoundFollowUp>,
}

impl RunBoundFollowUpQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, item: RunBoundFollowUp) {
        self.items.push_back(item);
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Pop the next follow-up belonging to `run_id`, dropping any leading stale items from other runs.
    pub fn pop_for_run(&mut self, run_id: &str) -> Option<RunBoundFollowUp> {
        while let Some(front) = self.items.front() {
            if front.run_id == run_id {
                return self.items.pop_front();
            }
            self.items.pop_front();
        }
        None
    }

    /// Drop all follow-ups bound to `run_id`.
    pub fn discard_run(&mut self, run_id: &str) -> usize {
        let before = self.items.len();
        self.items.retain(|item| item.run_id != run_id);
        before - self.items.len()
    }

    /// Drop all queued follow-ups (e.g. on context clear / session switch).
    pub fn clear(&mut self) {
        self.items.clear();
    }
}

/// Extract persisted `credentialId` (SQLite row id, #8100) from an assistant message entry.
pub fn entry_assistant_credential_id(entry: &SessionEntry) -> Option<i64> {
    if entry.kind != "message" {
        return None;
    }
    let msg = entry.raw.get("message")?;
    if msg.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    msg.get("credentialId").and_then(Value::as_i64)
}

pub type Result<T> = std::result::Result<T, SessionError>;

fn invalid(msg: impl Into<String>) -> SessionError {
    SessionError::Invalid(msg.into())
}

/// 트리 엔트리 한 건. 원본 JSON 객체 전체를 `raw`에 보존한다.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub kind: String,
    /// 엔트리 본문. 세션 거울(`set_mirror`)과 나눠 쥐도록 `Arc`로 둔다(사본 없이 공유).
    pub raw: std::sync::Arc<Value>,
}

impl SessionEntry {
    pub fn timestamp(&self) -> Option<&str> {
        self.raw.get("timestamp").and_then(Value::as_str)
    }
    pub fn field(&self, key: &str) -> Option<&Value> {
        self.raw.get(key)
    }
}

/// 현재 leaf 경로에서 복원한 상태(원본 `buildSessionContext`의 일부).
#[derive(Debug, Clone, Default)]
pub struct SessionContext {
    /// LLM에 보낼 메시지(compaction·branch summary·custom 메시지는 user 메시지로 변환).
    pub messages: Vec<Message>,
    /// `thinking_level_change`의 마지막 값(초기값 `"off"`).
    pub thinking_level: String,
    pub service_tier: Option<String>,
    /// role → `"provider/id"`. 기본 role은 `"default"`.
    pub models: BTreeMap<String, String>,
    /// 이 구현이 LLM 메시지로 바꾸지 못해 제외한 메시지 수.
    pub dropped_messages: usize,
}

/// 목록용 세션 요약(헤더 줄만 읽는다).
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub path: PathBuf,
    pub id: String,
    pub cwd: Option<String>,
    pub title: Option<String>,
    pub timestamp: Option<String>,
    pub modified: SystemTime,
    pub size: u64,
}

/// compaction 엔트리 입력.
#[derive(Debug, Clone, Default)]
pub struct CompactionInput {
    pub summary: String,
    pub short_summary: Option<String>,
    pub first_kept_entry_id: String,
    pub tokens_before: u64,
    pub details: Option<Value>,
    /// 확장이 만든 압축인가. 원본은 늘 적는다(자체 압축은 `false`).
    pub from_extension: bool,
    pub preserve_data: Option<Value>,
}

struct Parsed {
    header: Value,
    entries: Vec<SessionEntry>,
    skipped: usize,
    ends_with_newline: bool,
    /// 헤더 버전이 현재보다 낮아 엔트리를 옮겼다(다음 쓰기 때 파일 전체를 다시 쓴다).
    migrated: bool,
}

fn is_object_with_keys(v: &Value, allowed: &[&str]) -> bool {
    v.as_object().is_some_and(|m| m.keys().all(|k| allowed.contains(&k.as_str())))
}

fn valid_header_patch(rec: &Value) -> bool {
    if !is_object_with_keys(rec, &["type", "patch"]) {
        return false;
    }
    let Some(patch) = rec.get("patch") else { return false };
    if !is_object_with_keys(patch, &["cwd", "title", "titleSource", "starred"]) {
        return false;
    }
    let ty = |k: &str, f: fn(&Value) -> bool| patch.get(k).is_none_or(f);
    ty("cwd", Value::is_string)
        && ty("title", Value::is_string)
        && ty("titleSource", |v| matches!(v.as_str(), Some("auto" | "user")))
        && ty("starred", Value::is_boolean)
}

fn apply_header_patch(header: &mut Value, patch: &Value) {
    let starred_ok = header.get("starredPatchVersion").and_then(Value::as_u64) == Some(1);
    let (Some(h), Some(p)) = (header.as_object_mut(), patch.as_object()) else { return };
    for (k, v) in p {
        if k == "starred" && !starred_ok {
            continue;
        }
        h.insert(k.clone(), v.clone());
    }
}

fn valid_entry_patch(rec: &Value) -> bool {
    if !is_object_with_keys(rec, &["type", "entryId", "patch"]) || !rec.get("entryId").is_some_and(Value::is_string) {
        return false;
    }
    let Some(patch) = rec.get("patch") else { return false };
    is_object_with_keys(patch, &["message"]) && patch.get("message").is_none_or(Value::is_object)
}

/// 바이트 → 헤더 + 엔트리. 줄 경계는 `gjc_hot::newline_offsets`로 찾는다.
/// 원본 `migrateToCurrentVersion`(`session-manager.ts` 3035–3095): 헤더 버전(없으면 1)이 현재보다 낮으면 v1→v2(`id`·`parentId` 부여,
/// 압축의 `firstKeptEntryIndex`→`firstKeptEntryId`)와 v2→v3(`hookMessage` 역할을 `custom`으로)를 거쳐 헤더 버전을 현재로 올린다.
/// 옮겼으면 `true`.
fn migrate_records(records: &mut [Value]) -> bool {
    let Some(pos) = records.iter().position(|r| r.get("type").and_then(Value::as_str) == Some("session")) else { return false };
    let version = records[pos].get("version").and_then(Value::as_u64).unwrap_or(1);
    if version >= CURRENT_SESSION_VERSION {
        return false;
    }
    if version < 2 {
        let mut ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut prev: Option<String> = None;
        for i in 0..records.len() {
            if records[i].get("type").and_then(Value::as_str) == Some("session") {
                records[i]["version"] = json!(2);
                continue;
            }
            let id = loop {
                let u = uuid::Uuid::new_v4().simple().to_string();
                let id = u.get(u.len().saturating_sub(8)..).unwrap_or(&u).to_string();
                if !ids.contains(&id) {
                    break id;
                }
            };
            ids.insert(id.clone());
            let compaction_target = (records[i].get("type").and_then(Value::as_str) == Some("compaction"))
                .then(|| records[i].get("firstKeptEntryIndex").and_then(Value::as_u64))
                .flatten();
            let target_id = compaction_target.and_then(|n| records.get(n as usize)).filter(|t| t.get("type").and_then(Value::as_str) != Some("session")).and_then(|t| t.get("id").and_then(Value::as_str)).map(str::to_string);
            if let Some(obj) = records[i].as_object_mut() {
                obj.insert("id".into(), json!(id));
                obj.insert("parentId".into(), prev.as_deref().map_or(Value::Null, |p| json!(p)));
                if compaction_target.is_some() {
                    if let Some(t) = target_id {
                        obj.insert("firstKeptEntryId".into(), json!(t));
                    }
                    obj.remove("firstKeptEntryIndex");
                }
            }
            prev = Some(id);
        }
    }
    if version < 3 {
        for r in records.iter_mut() {
            if r.get("type").and_then(Value::as_str) == Some("message")
                && let Some(m) = r.get_mut("message")
                && m.get("role").and_then(Value::as_str) == Some("hookMessage")
            {
                m["role"] = json!("custom");
            }
        }
    }
    records[pos]["version"] = json!(CURRENT_SESSION_VERSION);
    true
}

fn parse_session_bytes(bytes: &[u8]) -> Result<Parsed> {
    let offsets = gjc_hot::newline_offsets(bytes);
    let mut records: Vec<Value> = Vec::with_capacity(offsets.len() + 1);
    let mut skipped = 0usize;
    let mut handle = |line: &[u8]| {
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            return;
        }
        match serde_json::from_slice::<Value>(trimmed) {
            Ok(v) if v.is_object() => records.push(v),
            _ => skipped += 1,
        }
    };
    let mut start = 0usize;
    for &off in &offsets {
        handle(bytes.get(start..off).unwrap_or(&[]));
        start = off + 1;
    }
    if let Some(tail) = bytes.get(start..) {
        handle(tail);
    }
    let ends_with_newline = bytes.last() == Some(&b'\n') || bytes.is_empty();

    let raw_header = records
        .iter()
        .find(|r| r.get("type").and_then(Value::as_str) == Some("session"))
        .ok_or_else(|| invalid("세션 헤더가 없습니다"))?;
    if !raw_header.get("id").is_some_and(Value::is_string) {
        return Err(invalid("세션 헤더의 id가 문자열이 아닙니다"));
    }
    let version = raw_header.get("version");
    if let Some(v) = version {
        match v.as_u64() {
            Some(n) if n <= CURRENT_SESSION_VERSION => {}
            _ => return Err(invalid(format!("Unsupported session version: {}", display_json(v)))),
        }
    }

    let migrated = migrate_records(&mut records);
    let mut header: Option<Value> = None;
    let mut entries: Vec<SessionEntry> = Vec::with_capacity(records.len());
    let mut index: HashMap<String, usize> = HashMap::new();
    for rec in records {
        let ty = rec.get("type").and_then(Value::as_str).unwrap_or("").to_string();
        match ty.as_str() {
            "header_patch" => {
                let v4 = header.as_ref().and_then(|h| h.get("version")).and_then(Value::as_u64).is_some_and(|n| n >= 4);
                if v4 && valid_header_patch(&rec)
                    && let (Some(h), Some(p)) = (header.as_mut(), rec.get("patch")) {
                        apply_header_patch(h, p);
                    }
            }
            "entry_patch" => {
                let v4 = header.as_ref().and_then(|h| h.get("version")).and_then(Value::as_u64).is_some_and(|n| n >= 4);
                if v4 && valid_entry_patch(&rec) {
                    let target = rec.get("entryId").and_then(Value::as_str).and_then(|id| index.get(id)).copied();
                    let message = rec.get("patch").and_then(|p| p.get("message")).filter(|m| m.is_object());
                    if let (Some(i), Some(msg)) = (target, message)
                        && let Some(e) = entries.get_mut(i)
                            && e.kind == "message"
                                && let Some(obj) = std::sync::Arc::make_mut(&mut e.raw).as_object_mut() {
                                    obj.insert("message".to_string(), msg.clone());
                                }
                }
            }
            "session" => {
                if header.is_none() {
                    header = Some(rec);
                } else {
                    skipped += 1;
                }
            }
            _ => match rec.get("id").and_then(Value::as_str) {
                Some(id) if !ty.is_empty() => {
                    let parent_id = rec.get("parentId").and_then(Value::as_str).map(str::to_string);
                    let id = id.to_string();
                    index.insert(id.clone(), entries.len());
                    entries.push(SessionEntry { id, parent_id, kind: ty, raw: std::sync::Arc::new(rec) });
                }
                _ => skipped += 1,
            },
        }
    }
    let header = header.ok_or_else(|| invalid("세션 헤더가 없습니다"))?;
    Ok(Parsed { header, entries, skipped, ends_with_newline, migrated })
}

fn display_json(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn iso_to_ms(ts: &str) -> u64 {
    chrono::DateTime::parse_from_rfc3339(ts).map(|d| d.timestamp_millis().max(0) as u64).unwrap_or(0)
}

/// 선할당 세션 id 형식(`/^[A-Za-z0-9._-]{1,128}$/`).
pub fn is_valid_preallocated_session_id(id: &str) -> bool {
    (1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// 세션 파일 이름: `${timestamp.replace(/[:.]/g, "-")}_${sessionId}.jsonl`.
pub fn session_file_name(timestamp: &str, session_id: &str) -> String {
    format!("{}_{}.jsonl", timestamp.replace([':', '.'], "-"), session_id)
}

/// 원본은 세션 저장소가 소유자 전용(디렉터리 0700, 파일 0600)이 아니면 `Could not resolve managed session scope.`로 거부한다
/// (실측: 0755/0644로 쓴 세션은 원본 `-c`가 충돌, 0700/0600으로 바꾸면 재개됨).
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)
}

fn private_file_options() -> OpenOptions {
    let mut o = OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o
}

fn open_append(file: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(file)
}

/// Validated source identity for a bounded read-only snapshot (>128 MiB).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SnapshotScanIdentity {
    dev: u64,
    ino: u64,
    size: u64,
}

#[derive(Debug, Clone)]
enum LatchedPersistFailure {
    IdentityMismatch(ManagedAppendIdentityMismatchError),
    Other(String),
}

impl LatchedPersistFailure {
    fn to_session_error(&self) -> SessionError {
        match self {
            Self::IdentityMismatch(e) => SessionError::IdentityMismatch(e.clone()),
            Self::Other(msg) => SessionError::Invalid(msg.clone()),
        }
    }

    fn message(&self) -> &str {
        match self {
            Self::IdentityMismatch(e) => e.operator_message_text(),
            Self::Other(msg) => msg.as_str(),
        }
    }
}

/// 세션 한 개. 헤더, 엔트리 트리, leaf 포인터, 파일 핸들을 가진다.
#[derive(Debug)]
pub struct SessionManager {
    file: PathBuf,
    header: Value,
    entries: Vec<SessionEntry>,
    index: HashMap<String, usize>,
    leaf: Option<String>,
    /// 파일이 디스크에 존재하는가. 새 세션은 첫 assistant 메시지(또는 `flush()`)까지 메모리에만 있다.
    flushed: bool,
    writer: Option<File>,
    /// 마지막 줄이 개행으로 끝나지 않은 파일(잘린 줄)에 이어 쓸 때 앞에 개행을 붙인다.
    needs_leading_newline: bool,
    skipped: usize,
    /// 관리형 스코프 바인딩 파일에 쓸 정규화 cwd(관리형 디렉터리일 때만).
    binding_cwd: Option<String>,
    /// 엔트리 원본 JSON의 거울. 세션을 쥔 쪽과 다른 쪽(세션 호스트의 조회)이 같이 읽는다.
    mirror: Option<std::sync::Arc<std::sync::Mutex<Vec<std::sync::Arc<Value>>>>>,
    /// 큰 이미지의 본문을 두는 블롭 폴더(`<agent>/blobs`). 없으면 이미지를 줄 안에 그대로 적는다.
    blobs_dir: Option<PathBuf>,
    /// 옛 버전 파일을 옮겨 읽었다: 다음 쓰기에서 옮긴 내용 전체를 다시 쓴다(원본 `needsFullRewriteOnNextPersist`).
    needs_full_rewrite: bool,
    /// 임시 세션(원본 `SessionManager.inMemory`): 기록을 디스크에 쓰지 않는다. 파일 경로는 이름일 뿐이다.
    memory: bool,
    /// 임시 세션의 산출물 폴더(원본 `#ensureEphemeralArtifactManager`의 `<tmp>/gjc-session-artifacts-XXXXXX`). 첫 산출물을 쓸 때 생기고 세션을 버릴 때 지운다.
    ephemeral_artifacts: Option<PathBuf>,
    /// Set only by [`SessionManager::open_read_only_snapshot`]: refuses every mutation with `read_only_snapshot`.
    read_only_snapshot: bool,
    /// Validated source `(dev, ino, size)` for a bounded (>128 MiB) read-only snapshot.
    snapshot_scan_identity: Option<SnapshotScanIdentity>,
    /// Private temp cache directory for a bounded read-only snapshot (never beside the source; cleaned on Drop).
    snapshot_sidecar_dir: Option<PathBuf>,
    /// Compare-and-append / compare-and-replace expected file identity on disk.
    expected_identity: Option<ManagedFileIdentity>,
    /// Latched persistence failure rethrown before every subsequent write (retryable `TranscriptBusy` never latches).
    latched_failure: Option<LatchedPersistFailure>,
    /// Monotonic counter bumped whenever the active branch changes other than by appending a child of the leaf.
    branch_generation: u64,
    /// Single-owner claim-set tracking for this manager (defaults to `exempt`).
    claim_set: SessionClaimSet,
}

impl Drop for SessionManager {
    fn drop(&mut self) {
        if let Some(dir) = &self.ephemeral_artifacts {
            let _ = std::fs::remove_dir_all(dir);
        }
        if let Some(dir) = &self.snapshot_sidecar_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

impl SessionManager {
    /// 관리형 세션 디렉터리(`<sessions>/v2-<digest>`)에 새 세션을 만든다. 디스크에는 아직 쓰지 않는다.
    pub fn create(paths: &Paths, cwd: &Path) -> SessionManager {
        Self::new_inner(paths.session_dir(cwd), cwd, None, Some(paths::canonical_cwd(cwd)), None)
    }

    /// 부모 세션(원본 `prepareNewSession({parentSession})`, 핸드오프는 이전 세션 파일 경로)을 헤더에 적는 `create`.
    pub fn create_with_parent(paths: &Paths, cwd: &Path, parent: &str) -> SessionManager {
        Self::new_inner(paths.session_dir(cwd), cwd, None, Some(paths::canonical_cwd(cwd)), Some(parent))
    }

    /// 선할당 id를 쓰는 `create`. id 형식이 틀리면 오류.
    pub fn create_with_id(paths: &Paths, cwd: &Path, session_id: &str) -> Result<SessionManager> {
        if !is_valid_preallocated_session_id(session_id) {
            return Err(invalid(format!("잘못된 세션 id입니다: {session_id}")));
        }
        Ok(Self::new_inner(paths.session_dir(cwd), cwd, Some(session_id.to_string()), Some(paths::canonical_cwd(cwd)), None))
    }

    /// 선할당 id를 쓰는 임시(메모리) 세션. 원본 `SessionManager.inMemory(cwd)`에 선할당 id를 준 꼴이다: 디스크에 아무것도 쓰지 않는다.
    pub fn in_memory_with_id(paths: &Paths, cwd: &Path, session_id: Option<&str>) -> Result<SessionManager> {
        let mut session = match session_id {
            Some(id) => Self::create_with_id(paths, cwd, id)?,
            None => Self::create(paths, cwd),
        };
        session.memory = true;
        session.binding_cwd = None;
        let suffix: String = Self::new_session_id().chars().filter(char::is_ascii_alphanumeric).rev().take(6).collect();
        session.ephemeral_artifacts = Some(std::env::temp_dir().join(format!("gjc-session-artifacts-{suffix}")));
        Ok(session)
    }

    /// 임시(메모리) 세션인가.
    pub fn is_memory(&self) -> bool {
        self.memory
    }

    /// 명시 디렉터리(`--session-dir`)에 새 세션을 만든다.
    pub fn create_in(dir: &Path, cwd: &Path) -> SessionManager {
        Self::new_inner(dir.to_path_buf(), cwd, None, None, None)
    }

    /// 파일 이름까지 정해 새 세션을 만든다(하위 에이전트의 `<부모 세션 폴더>/<id>.jsonl`). 디스크에는 아직 쓰지 않는다.
    pub fn create_at(file: &Path, cwd: &Path) -> SessionManager {
        let mut session = Self::new_inner(file.parent().map(Path::to_path_buf).unwrap_or_default(), cwd, None, None, None);
        session.file = file.to_path_buf();
        session
    }

    /// 원본 `SessionManager.forkFromCaptured`(`session-manager.ts` 23985–24260): 새 id의 세션 파일을 `cwd`의 관리형 세션 폴더에 만들고
    /// 원본 세션의 헤더 아닌 엔트리를 그대로(id·부모·시각 포함) 옮겨 적는다. 새 헤더는 `parentSession`에 원본 id를 적고, 원본에
    /// 제목이 있으면 `title`·`titleSource`를 이어받는다. 만든 즉시 파일에 쓴다.
    pub fn fork_from(paths: &Paths, cwd: &Path, source: &SessionManager) -> Result<SessionManager> {
        Self::fork_inner(paths.session_dir(cwd), cwd, Some(paths::canonical_cwd(cwd)), source)
    }

    /// 명시 디렉터리(`--session-dir`)에 만드는 `fork_from`.
    pub fn fork_in(dir: &Path, cwd: &Path, source: &SessionManager) -> Result<SessionManager> {
        Self::fork_inner(dir.to_path_buf(), cwd, None, source)
    }

    /// 선할당 id를 쓰는 `fork_from`(원본 `forkFromCaptured`의 `lifecyclePreallocatedSessionId`). id 형식이 틀리면 오류.
    pub fn fork_from_with_id(paths: &Paths, cwd: &Path, source: &SessionManager, session_id: &str) -> Result<SessionManager> {
        if !is_valid_preallocated_session_id(session_id) {
            return Err(invalid(format!("잘못된 세션 id입니다: {session_id}")));
        }
        Self::fork_inner_with(paths.session_dir(cwd), cwd, Some(paths::canonical_cwd(cwd)), source, Some(session_id.to_string()))
    }

    fn fork_inner(dir: PathBuf, cwd: &Path, binding_cwd: Option<String>, source: &SessionManager) -> Result<SessionManager> {
        Self::fork_inner_with(dir, cwd, binding_cwd, source, None)
    }

    fn fork_inner_with(dir: PathBuf, cwd: &Path, binding_cwd: Option<String>, source: &SessionManager, session_id: Option<String>) -> Result<SessionManager> {
        let mut fork = Self::new_inner(dir, cwd, session_id, binding_cwd, Some(source.session_id()));
        if let Some(header) = fork.header.as_object_mut() {
            for key in ["title", "titleSource"] {
                if let Some(value) = source.header.get(key) {
                    header.insert(key.into(), value.clone());
                }
            }
        }
        for entry in &source.entries {
            fork.push_entry(entry.clone());
        }
        fork.write_initial()?;
        Ok(fork)
    }

    /// 원본 `SessionManager.prepareBranchedSession`(`session-manager.ts` 11601): `leaf_id`까지의 가지(`None`이면 빈 가지)를 새 id의 세션 파일에
    /// 옮겨 적는다. 라벨 엔트리는 가지에서 빼고, 가지에 있는 항목의 마지막 라벨만 끝에 새 id로 다시 적는다. 헤더 `parentSession`은 원본 세션 파일 경로다.
    /// 만든 즉시 파일에 쓴다.
    pub fn fork_branch(paths: &Paths, cwd: &Path, source: &SessionManager, leaf_id: Option<&str>) -> Result<SessionManager> {
        let source_file = source.file.to_string_lossy().into_owned();
        let mut fork = Self::new_inner(paths.session_dir(cwd), cwd, None, Some(paths::canonical_cwd(cwd)), Some(&source_file));
        let branch = source.get_branch(leaf_id);
        if leaf_id.is_some() && branch.is_empty() {
            return Err(invalid(format!("Entry {} not found", leaf_id.unwrap_or_default())));
        }
        let mut labels: Vec<(String, Option<String>)> = Vec::new();
        for e in &source.entries {
            if e.kind != "label" {
                continue;
            }
            let Some(target) = e.field("targetId").and_then(Value::as_str) else { continue };
            let label = e.field("label").and_then(Value::as_str).filter(|l| !l.is_empty()).map(str::to_string);
            match labels.iter_mut().find(|(t, _)| t == target) {
                Some(slot) => slot.1 = label,
                None => labels.push((target.to_string(), label)),
            }
        }
        for e in branch.iter().filter(|e| e.kind != "label") {
            fork.push_entry((*e).clone());
        }
        for (target, label) in labels {
            if let (Some(label), true) = (label, fork.index.contains_key(&target)) {
                fork.append_label(&target, Some(&label))?;
            }
        }
        fork.write_initial()?;
        Ok(fork)
    }

    /// Exact-entry fork (`forkAtEntry`): creates a new managed session in `cwd` containing
    /// the ancestor branch up to and including `entry_id`, preserving title/titleSource and
    /// applicable labels on that branch.
    pub fn fork_at_entry(paths: &Paths, cwd: &Path, source: &SessionManager, entry_id: &str) -> Result<SessionManager> {
        Self::fork_at_entry_inner(paths.session_dir(cwd), cwd, Some(paths::canonical_cwd(cwd)), source, entry_id)
    }

    /// Exact-entry fork into an explicit directory.
    pub fn fork_at_entry_in(dir: &Path, cwd: &Path, source: &SessionManager, entry_id: &str) -> Result<SessionManager> {
        Self::fork_at_entry_inner(dir.to_path_buf(), cwd, None, source, entry_id)
    }

    fn fork_at_entry_inner(
        dir: PathBuf,
        cwd: &Path,
        binding_cwd: Option<String>,
        source: &SessionManager,
        entry_id: &str,
    ) -> Result<SessionManager> {
        if !source.index.contains_key(entry_id) {
            return Err(invalid(format!("Entry {entry_id} not found")));
        }
        let branch = source.get_branch(Some(entry_id));
        if branch.is_empty() {
            return Err(invalid(format!("Entry {entry_id} not found")));
        }
        let mut fork = Self::new_inner(dir, cwd, None, binding_cwd, Some(source.session_id()));
        if let Some(header) = fork.header.as_object_mut() {
            for key in ["title", "titleSource"] {
                if let Some(value) = source.header.get(key) {
                    header.insert(key.into(), value.clone());
                }
            }
        }
        let mut labels: Vec<(String, Option<String>)> = Vec::new();
        for e in &source.entries {
            if e.kind != "label" {
                continue;
            }
            let Some(target) = e.field("targetId").and_then(Value::as_str) else { continue };
            let label = e.field("label").and_then(Value::as_str).filter(|l| !l.is_empty()).map(str::to_string);
            match labels.iter_mut().find(|(t, _)| t == target) {
                Some(slot) => slot.1 = label,
                None => labels.push((target.to_string(), label)),
            }
        }
        for e in branch.iter().filter(|e| e.kind != "label") {
            fork.push_entry((*e).clone());
        }
        for (target, label) in labels {
            if let (Some(label), true) = (label, fork.index.contains_key(&target)) {
                fork.append_label(&target, Some(&label))?;
            }
        }
        fork.write_initial()?;
        Ok(fork)
    }

    /// 새 세션 id(UUID v7). 세션 파일을 쓰지 않는 실행(`--no-session`)도 원본처럼 id를 하나 갖는다.
    /// 프로바이더 요청의 세션 표시(`metadata.user_id`, `prompt_cache_key`, `session_id` 헤더)에 쓰인다.
    pub fn new_session_id() -> String {
        uuid::Uuid::now_v7().to_string()
    }

    fn new_inner(dir: PathBuf, cwd: &Path, id: Option<String>, binding_cwd: Option<String>, parent: Option<&str>) -> Self {
        let session_id = id.unwrap_or_else(Self::new_session_id);
        let timestamp = now_iso();
        let mut header = Map::new();
        header.insert("type".into(), json!("session"));
        header.insert("version".into(), json!(CURRENT_SESSION_VERSION));
        header.insert("starredPatchVersion".into(), json!(1));
        header.insert("id".into(), json!(session_id));
        header.insert("timestamp".into(), json!(timestamp));
        header.insert("cwd".into(), json!(cwd.to_string_lossy()));
        if let Some(p) = parent {
            header.insert("parentSession".into(), json!(p));
        }
        let file = dir.join(session_file_name(&timestamp, &session_id));
        Self {
            file,
            header: Value::Object(header),
            entries: Vec::new(),
            index: HashMap::new(),
            leaf: None,
            flushed: false,
            writer: None,
            needs_leading_newline: false,
            skipped: 0,
            binding_cwd,
            mirror: None,
            blobs_dir: None,
            needs_full_rewrite: false,
            memory: false,
            ephemeral_artifacts: None,
            read_only_snapshot: false,
            snapshot_scan_identity: None,
            snapshot_sidecar_dir: None,
            expected_identity: None,
            latched_failure: None,
            branch_generation: 0,
            claim_set: SessionClaimSet::exempt(),
        }
    }

    /// 기존 세션 파일을 연다. 손상된 줄은 건너뛴다.
    pub fn open(file: &Path) -> Result<SessionManager> {
        let expected_identity = capture_managed_identity(file, false).ok();
        let bytes = fs::read(file)?;
        let parsed = parse_session_bytes(&bytes)?;
        let mut index = HashMap::with_capacity(parsed.entries.len());
        for (i, e) in parsed.entries.iter().enumerate() {
            index.insert(e.id.clone(), i);
        }
        let leaf = parsed.entries.last().map(|e| e.id.clone());
        Ok(Self {
            file: file.to_path_buf(),
            header: parsed.header,
            entries: parsed.entries,
            index,
            leaf,
            flushed: true,
            writer: None,
            needs_leading_newline: !parsed.ends_with_newline,
            skipped: parsed.skipped,
            binding_cwd: None,
            mirror: None,
            blobs_dir: None,
            needs_full_rewrite: parsed.migrated,
            memory: false,
            ephemeral_artifacts: None,
            read_only_snapshot: false,
            snapshot_scan_identity: None,
            snapshot_sidecar_dir: None,
            expected_identity,
            latched_failure: None,
            branch_generation: 0,
            claim_set: SessionClaimSet::exempt(),
        })
    }

    /// Open a read-only snapshot for export/inspection without acquiring ownership claims
    /// or creating sidecars beside the source transcript.
    ///
    /// - Transcripts `<= 128 MiB` load eagerly into memory.
    /// - Transcripts `> 128 MiB` and `<= 2 GiB + 1 MiB` open in bounded streaming mode
    ///   with a private temporary cache directory (cleaned on `Drop`) and export via
    ///   [`Self::visit_entries_for_export`].
    /// - Transcripts `> 2 GiB + 1 MiB` fail with [`SessionError::TranscriptOversized`].
    /// - Every mutating method fails with [`SessionError::ReadOnlySnapshot`].
    pub fn open_read_only_snapshot(file: &Path) -> Result<SessionManager> {
        Self::open_read_only_snapshot_with_eager_cap(file, EAGER_RESUME_TRANSCRIPT_MAX_BYTES)
    }

    /// Same as [`Self::open_read_only_snapshot`] with an explicit eager-load ceiling
    /// (allows deterministic tests of the bounded streaming path without multi-hundred-MiB fixtures).
    pub fn open_read_only_snapshot_with_eager_cap(file: &Path, eager_cap: u64) -> Result<SessionManager> {
        let canonical = fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
        let pre_id = capture_managed_identity(&canonical, false)?;
        let size = pre_id.size;
        if size > BOUNDED_RESUME_TRANSCRIPT_MAX_BYTES {
            return Err(SessionError::TranscriptOversized { size });
        }
        if size > eager_cap {
            return Self::open_bounded_read_only_snapshot(&canonical, pre_id);
        }
        let mut mgr = Self::open(&canonical)?;
        mgr.needs_full_rewrite = false;
        mgr.read_only_snapshot = true;
        mgr.claim_set = SessionClaimSet::exempt();
        Ok(mgr)
    }

    fn open_bounded_read_only_snapshot(file: &Path, pre_id: ManagedFileIdentity) -> Result<SessionManager> {
        let mut header = read_header_line(file)
            .ok_or_else(|| invalid("Could not open session: invalid header"))?;
        let version = header.get("version");
        if let Some(v) = version {
            match v.as_u64() {
                Some(n) if n <= CURRENT_SESSION_VERSION => {}
                _ => return Err(invalid(format!("Unsupported session version: {}", display_json(v)))),
            }
        }
        let overlay = list_header_overlay(file, &header);
        if let Some(obj) = header.as_object_mut() {
            if let Some(cwd) = overlay.cwd {
                obj.insert("cwd".into(), json!(cwd));
            }
            if let Some(title) = overlay.title {
                obj.insert("title".into(), json!(title));
            }
            if let Some(starred) = overlay.starred {
                obj.insert("starred".into(), json!(starred));
            }
        }

        // Private temp cache directory (never created beside the source transcript).
        let cache_dir = std::env::temp_dir().join(format!(
            "gjc-snapshot-cache-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        create_private_dir(&cache_dir)?;

        let post_id = match capture_managed_identity(file, false) {
            Ok(id) => id,
            Err(e) => {
                let _ = fs::remove_dir_all(&cache_dir);
                return Err(e.into());
            }
        };
        if post_id.dev != pre_id.dev || post_id.ino != pre_id.ino || post_id.size < pre_id.size {
            let _ = fs::remove_dir_all(&cache_dir);
            return Err(SessionError::BoundedOpenUnsupported {
                size: pre_id.size,
                reason: "bounded_first_open_descriptor_changed".to_string(),
            });
        }

        Ok(Self {
            file: file.to_path_buf(),
            header,
            entries: Vec::new(),
            index: HashMap::new(),
            leaf: None,
            flushed: true,
            writer: None,
            needs_leading_newline: false,
            skipped: 0,
            binding_cwd: None,
            mirror: None,
            blobs_dir: None,
            needs_full_rewrite: false,
            memory: false,
            ephemeral_artifacts: None,
            read_only_snapshot: true,
            snapshot_scan_identity: Some(SnapshotScanIdentity {
                dev: pre_id.dev,
                ino: pre_id.ino,
                size: pre_id.size,
            }),
            snapshot_sidecar_dir: Some(cache_dir),
            expected_identity: Some(post_id),
            latched_failure: None,
            branch_generation: 0,
            claim_set: SessionClaimSet::exempt(),
        })
    }

    /// True for a manager created by [`Self::open_read_only_snapshot`].
    pub fn is_read_only_snapshot(&self) -> bool {
        self.read_only_snapshot
    }

    /// True for a bounded (>128 MiB) read-only snapshot that streams its source lazily on export.
    pub fn is_bounded_read_only_snapshot(&self) -> bool {
        self.read_only_snapshot && self.snapshot_scan_identity.is_some()
    }

    /// Visit entries for export (streaming bounded snapshots without hydrating full history in RAM).
    ///
    /// For bounded snapshots, verifies source `(dev, ino, size >= validated_size)` before and
    /// after scanning and stops strictly at `validated_size`; throws [`SessionError::SnapshotSourceChanged`]
    /// if the source transcript was replaced or truncated.
    pub fn visit_entries_for_export<F>(&self, mut visitor: F) -> Result<()>
    where
        F: FnMut(&SessionEntry),
    {
        if let Some(scan_id) = self.snapshot_scan_identity {
            self.assert_snapshot_source_retained(scan_id)?;
            let f = File::open(&self.file)?;
            let mut limited = BufReader::new(f.take(scan_id.size));
            let mut line = Vec::new();
            loop {
                line.clear();
                let n = limited.read_until(b'\n', &mut line)?;
                if n == 0 {
                    break;
                }
                let trimmed = line.trim_ascii();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(rec) = serde_json::from_slice::<Value>(trimmed) else { continue };
                let Some(ty) = rec.get("type").and_then(Value::as_str) else { continue };
                if matches!(ty, "session" | "header_patch" | "entry_patch") {
                    continue;
                }
                let Some(id) = rec.get("id").and_then(Value::as_str) else { continue };
                let parent_id = rec.get("parentId").and_then(Value::as_str).map(str::to_string);
                let entry = SessionEntry {
                    id: id.to_string(),
                    parent_id,
                    kind: ty.to_string(),
                    raw: std::sync::Arc::new(rec),
                };
                visitor(&entry);
            }
            self.assert_snapshot_source_retained(scan_id)?;
            return Ok(());
        }

        for entry in &self.entries {
            visitor(entry);
        }
        Ok(())
    }

    fn assert_snapshot_source_retained(&self, expected: SnapshotScanIdentity) -> Result<()> {
        let current = capture_managed_identity(&self.file, false)
            .map_err(|_| SessionError::SnapshotSourceChanged)?;
        if current.dev != expected.dev || current.ino != expected.ino || current.size < expected.size {
            return Err(SessionError::SnapshotSourceChanged);
        }
        Ok(())
    }

    fn assert_writable(&self) -> Result<()> {
        if self.read_only_snapshot {
            return Err(SessionError::ReadOnlySnapshot);
        }
        Ok(())
    }

    /// Monotonic counter incremented on branch switches, resets, and context clears (not ordinary child appends).
    pub fn branch_generation(&self) -> u64 {
        self.branch_generation
    }

    /// Explicitly bump [`Self::branch_generation`] before an upcoming branch/session transition.
    pub fn invalidate_branch_generation(&mut self) {
        self.branch_generation = self.branch_generation.saturating_add(1);
    }

    /// Latched persistence error message if a non-retryable write error stopped saving.
    pub fn latched_persistence_failure(&self) -> Option<&str> {
        self.latched_failure.as_ref().map(LatchedPersistFailure::message)
    }

    /// Current expected on-disk identity of the transcript file (when persisted).
    pub fn expected_identity(&self) -> Option<&ManagedFileIdentity> {
        self.expected_identity.as_ref()
    }

    /// Attach a [`ResolvedSessionOwnership`] policy to this manager's [`SessionClaimSet`].
    pub fn set_ownership(&mut self, ownership: ResolvedSessionOwnership) {
        self.claim_set = SessionClaimSet::new(ownership, None);
    }

    pub fn claim_set(&self) -> &SessionClaimSet {
        &self.claim_set
    }

    pub fn claim_set_mut(&mut self) -> &mut SessionClaimSet {
        &mut self.claim_set
    }

    /// Drop (delete) a session file and its companion artifacts directory under a scoped
    /// ownership claim so a session held by another process is never touched.
    pub async fn drop_session_claimed(
        &mut self,
        ownership: &ResolvedSessionOwnership,
        session_path: &Path,
    ) -> Result<()> {
        self.assert_writable()?;
        let header = match read_header_line(session_path) {
            Some(h) => h,
            None => {
                if !session_path.exists() {
                    return Ok(());
                }
                return Err(invalid("Session header missing or unreadable"));
            }
        };
        let session_id = header
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("Session header missing id"))?
            .to_string();
        let target = session_path.to_path_buf();
        let is_self = fs::canonicalize(&self.file).ok() == fs::canonicalize(&target).ok()
            || self.file == target;
        let result = with_scoped_session_claim(*ownership, &session_id, "delete", || async {
            if is_self {
                self.writer = None;
                self.flushed = false;
                self.expected_identity = None;
            }
            match fs::remove_file(&target) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(SessionError::Io(e)),
            }
            let s = target.to_string_lossy();
            let artifacts = PathBuf::from(s.strip_suffix(".jsonl").unwrap_or(&s).to_string());
            if artifacts.is_dir() {
                let _ = fs::remove_dir_all(&artifacts);
            }
            Ok(())
        })
        .await;
        match result {
            Ok(inner) => inner,
            Err(e) => Err(match e.cause {
                crate::claim_set::ClaimRefusalError::Held(h) => SessionError::Held(h),
                crate::claim_set::ClaimRefusalError::Ownership(o) => SessionError::Ownership(o),
            }),
        }
    }

    /// Append a `context_clear` root marker (`parentId: null`) starting a fresh active branch
    /// without changing the session ID or deleting prior history.
    ///
    /// Preserves any `modelProfileOwnership` custom marker present on the active branch,
    /// bumps [`Self::branch_generation`], and rolls back cleanly on pre-write refusal.
    pub fn append_context_clear_entry(&mut self, data: Option<Value>) -> Result<String> {
        self.assert_writable()?;
        let ownership_marker = self
            .get_branch(None)
            .into_iter()
            .rev()
            .find(|e| {
                e.kind == "custom"
                    && e.field("customType").and_then(Value::as_str) == Some("modelProfileOwnership")
            })
            .and_then(|e| e.field("data").cloned());

        let prev_leaf = self.leaf.clone();
        let prev_gen = self.branch_generation;
        self.leaf = None;
        self.branch_generation = self.branch_generation.saturating_add(1);

        let mut fields = vec![("customType", json!("context_clear"))];
        if let Some(d) = data {
            fields.push(("data", d));
        }
        let id = match self.append_raw_entry("custom", fields) {
            Ok(id) => id,
            Err(e) => {
                // Only roll back leaf & branch_generation if the entry itself did not land.
                if self.leaf.is_none() {
                    self.leaf = prev_leaf;
                    self.branch_generation = prev_gen;
                }
                return Err(e);
            }
        };
        if let Some(marker) = ownership_marker {
            let _ = self.append_custom("modelProfileOwnership", Some(marker))?;
        }
        Ok(id)
    }

    /// 블롭 폴더를 정한다: 앞으로 적는 큰 이미지는 이 폴더로 옮겨 적고, 이미 읽은 엔트리의 블롭 참조는 base64로 되살린다.
    pub fn set_blobs_dir(&mut self, dir: PathBuf) {
        for entry in &mut self.entries {
            crate::persist::restore_blob_refs(std::sync::Arc::make_mut(&mut entry.raw), None, &dir);
        }
        self.blobs_dir = Some(dir);
    }

    /// cwd의 가장 최근 세션을 연다(mtime 기준). 열 수 있는 세션이 없으면 `None`.
    pub fn continue_recent(paths: &Paths, cwd: &Path) -> Option<SessionManager> {
        list(paths, cwd).into_iter().find_map(|info| Self::open(&info.path).ok())
    }

    /// 명시 디렉터리에서 가장 최근 세션을 연다.
    pub fn continue_recent_in(dir: &Path) -> Option<SessionManager> {
        list_dir(dir).into_iter().find_map(|info| Self::open(&info.path).ok())
    }

    pub fn session_id(&self) -> &str {
        self.header.get("id").and_then(Value::as_str).unwrap_or("")
    }
    pub fn file(&self) -> &Path {
        &self.file
    }
    /// 아티팩트 디렉터리(파일 경로에서 `.jsonl` 제거).
    pub fn artifacts_dir(&self) -> PathBuf {
        if let Some(dir) = &self.ephemeral_artifacts {
            return dir.clone();
        }
        let s = self.file.to_string_lossy();
        PathBuf::from(s.strip_suffix(".jsonl").unwrap_or(&s).to_string())
    }
    pub fn header(&self) -> &Value {
        &self.header
    }
    pub fn cwd(&self) -> Option<&str> {
        self.header.get("cwd").and_then(Value::as_str)
    }
    pub fn title(&self) -> Option<&str> {
        self.header.get("title").and_then(Value::as_str)
    }
    pub fn entries(&self) -> &[SessionEntry] {
        &self.entries
    }
    pub fn entry(&self, id: &str) -> Option<&SessionEntry> {
        self.index.get(id).and_then(|i| self.entries.get(*i))
    }
    pub fn leaf_id(&self) -> Option<&str> {
        self.leaf.as_deref()
    }
    /// 읽기에서 건너뛴 줄(손상·id 없음·중복 헤더) 수.
    pub fn skipped_lines(&self) -> usize {
        self.skipped
    }
    /// 디스크에 파일이 존재하는가.
    pub fn is_persisted(&self) -> bool {
        self.flushed
    }

    /// leaf(또는 `from`)에서 루트까지 따라간 뒤 뒤집은 루트→leaf 경로. 순환은 끊는다.
    pub fn get_branch(&self, from: Option<&str>) -> Vec<&SessionEntry> {
        let mut path = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        let mut cur = from.or(self.leaf.as_deref());
        while let Some(id) = cur {
            if !seen.insert(id) {
                break;
            }
            let Some(e) = self.entry(id) else { break };
            path.push(e);
            cur = e.parent_id.as_deref();
        }
        path.reverse();
        path
    }

    /// leaf 포인터만 옮긴다(파일은 바뀌지 않는다).
    pub fn branch(&mut self, id: &str) -> Result<()> {
        self.assert_writable()?;
        if !self.index.contains_key(id) {
            return Err(invalid(format!("Entry {id} not found")));
        }
        if self.leaf.as_deref() != Some(id) {
            self.branch_generation = self.branch_generation.saturating_add(1);
        }
        self.leaf = Some(id.to_string());
        Ok(())
    }

    /// leaf를 비운다. 다음 append는 루트의 자식이 된다.
    pub fn reset_leaf(&mut self) {
        if self.read_only_snapshot {
            return;
        }
        if self.leaf.is_some() {
            self.branch_generation = self.branch_generation.saturating_add(1);
        }
        self.leaf = None;
    }

    // ───────────── 쓰기 ─────────────

    fn new_entry_id(&self) -> String {
        for _ in 0..100 {
            let u = uuid::Uuid::new_v4().simple().to_string();
            let id = u.get(u.len().saturating_sub(8)..).unwrap_or(&u).to_string();
            if !self.index.contains_key(&id) {
                return id;
            }
        }
        uuid::Uuid::now_v7().simple().to_string()
    }

    fn check_write_preconditions(&self) -> Result<()> {
        self.assert_writable()?;
        if let Some(latched) = &self.latched_failure {
            return Err(latched.to_session_error());
        }
        if !self.memory {
            let sid = self.session_id();
            self.claim_set
                .check_write("session.write", Some(sid))
                .map_err(|e| match e {
                    crate::claim_set::WriteCheckError::Refused(
                        crate::claim_set::ClaimRefusalError::Held(h),
                    ) => SessionError::Held(h),
                    crate::claim_set::WriteCheckError::Refused(
                        crate::claim_set::ClaimRefusalError::Ownership(o),
                    ) => SessionError::Ownership(o),
                    crate::claim_set::WriteCheckError::StrictWithoutClaim(w) => {
                        invalid(w.to_string())
                    }
                })?;
        }
        Ok(())
    }

    fn latch_if_needed(&mut self, err: &SessionError) {
        if err.is_transcript_busy() || matches!(err, SessionError::ReadOnlySnapshot) {
            return;
        }
        if self.latched_failure.is_none() {
            self.latched_failure = Some(match err {
                SessionError::IdentityMismatch(e) => LatchedPersistFailure::IdentityMismatch(e.clone()),
                other => LatchedPersistFailure::Other(other.to_string()),
            });
        }
    }

    fn rollback_pushed_entry(&mut self, id: &str, prev_leaf: Option<String>, prev_mirror_len: Option<usize>) {
        self.entries.pop();
        self.index.remove(id);
        self.leaf = prev_leaf;
        if let (Some(mirror), Some(len)) = (&self.mirror, prev_mirror_len) {
            mirror
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .truncate(len);
        }
    }

    /// 임의 종류의 엔트리를 현재 leaf의 자식으로 추가한다. 새 엔트리 id를 돌려준다.
    /// `fields`는 `type/id/parentId/timestamp` 뒤에 이 순서로 붙는다. 단 `custom`·`custom_message`는 원본 객체 리터럴처럼
    /// `type` 바로 뒤에 붙고 `id/parentId/timestamp`가 맨 끝에 온다(`appendCustomEntry`·`appendCustomMessageEntry`).
    pub fn append_raw_entry(&mut self, kind: &str, fields: Vec<(&str, Value)>) -> Result<String> {
        self.check_write_preconditions()?;
        let id = self.new_entry_id();
        let payload_first = matches!(kind, "custom" | "custom_message");
        let mut obj = Map::new();
        obj.insert("type".into(), json!(kind));
        let mut fields = Some(fields);
        let mut put_fields = |obj: &mut Map<String, Value>| {
            for (k, v) in fields.take().unwrap_or_default() {
                obj.insert(k.to_string(), v);
            }
        };
        if payload_first {
            put_fields(&mut obj);
        }
        obj.insert("id".into(), json!(id));
        obj.insert("parentId".into(), self.leaf.as_deref().map_or(Value::Null, |l| json!(l)));
        obj.insert("timestamp".into(), json!(now_iso()));
        put_fields(&mut obj);
        let raw = Value::Object(obj);
        let triggers_persist = kind == "message"
            && raw.get("message").and_then(|m| m.get("role")).and_then(Value::as_str) == Some("assistant");
        let entry = SessionEntry {
            id: id.clone(),
            parent_id: self.leaf.clone(),
            kind: kind.to_string(),
            raw: std::sync::Arc::new(raw),
        };
        let prev_leaf = self.leaf.clone();
        let prev_mirror_len = self
            .mirror
            .as_ref()
            .map(|m| m.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len());
        if self.flushed && self.needs_full_rewrite {
            // 옛 버전에서 옮긴 파일: 새 엔트리를 더한 전체를 다시 쓴다.
            self.push_entry(entry);
            if let Err(e) = self.write_initial() {
                if !matches!(e, SessionError::CommittedUncertain(_)) {
                    self.rollback_pushed_entry(&id, prev_leaf, prev_mirror_len);
                }
                self.latch_if_needed(&e);
                return Err(e);
            }
            self.needs_full_rewrite = false;
        } else if self.flushed {
            if let Err(e) = self.write_line(&entry.raw) {
                self.latch_if_needed(&e);
                return Err(e);
            }
            self.push_entry(entry);
        } else {
            self.push_entry(entry);
            if triggers_persist {
                if let Err(e) = self.write_initial() {
                    if !matches!(e, SessionError::CommittedUncertain(_)) {
                        self.rollback_pushed_entry(&id, prev_leaf, prev_mirror_len);
                    }
                    self.latch_if_needed(&e);
                    return Err(e);
                }
            }
        }
        Ok(id)
    }

    /// 엔트리 거울을 건다: 지금까지의 엔트리로 채우고, 이후 추가하는 엔트리를 따라 넣는다.
    pub fn set_mirror(&mut self, mirror: std::sync::Arc<std::sync::Mutex<Vec<std::sync::Arc<Value>>>>) {
        *mirror.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = self.entries.iter().map(|e| e.raw.clone()).collect();
        self.mirror = Some(mirror);
    }

    fn push_entry(&mut self, entry: SessionEntry) {
        if let Some(mirror) = &self.mirror {
            mirror.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(entry.raw.clone());
        }
        self.index.insert(entry.id.clone(), self.entries.len());
        self.leaf = Some(entry.id.clone());
        self.entries.push(entry);
    }

    fn write_line(&mut self, record: &Value) -> Result<()> {
        if self.memory {
            return Ok(());
        }
        let mut buf = Vec::with_capacity(256);
        if self.needs_leading_newline {
            buf.push(b'\n');
        }
        let persisted = crate::persist::persisted_record(record, self.blobs_dir.as_deref());
        serde_json::to_writer(&mut buf, persisted.as_ref().unwrap_or(record)).map_err(|e| invalid(e.to_string()))?;
        buf.push(b'\n');
        if let Some(expected) = self.expected_identity.clone() {
            // Drop any cached open writer before fenced append so Linux flock + post-write stat observe a clean state.
            self.writer = None;
            let next_id = append_managed_checked(&self.file, &expected, &buf)?;
            self.expected_identity = Some(next_id);
        } else {
            if self.writer.is_none() {
                self.writer = Some(open_append(&self.file)?);
            }
            if let Some(w) = self.writer.as_mut() {
                w.write_all(&buf)?;
            }
            self.expected_identity = capture_managed_identity(&self.file, false).ok();
        }
        self.needs_leading_newline = false;
        Ok(())
    }

    /// 최초 기록: 임시 파일에 전체를 쓰고 fsync → 원자적 rename → 디렉터리 fsync.
    fn write_initial(&mut self) -> Result<()> {
        self.assert_writable()?;
        if self.memory {
            return Ok(());
        }
        let dir = self.file.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
        create_private_dir(&dir)?;
        if let Some(cwd) = &self.binding_cwd {
            let binding = dir.join(paths::MANAGED_SCOPE_BINDING_FILE);
            match private_file_options().write(true).create_new(true).open(&binding) {
                Ok(mut f) => {
                    f.write_all(paths::managed_scope_binding_line(cwd).as_bytes())?;
                    f.sync_all()?;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        let mut buf = Vec::with_capacity(512 + self.entries.len() * 256);
        serde_json::to_writer(&mut buf, &self.header).map_err(|e| invalid(e.to_string()))?;
        buf.push(b'\n');
        for e in &self.entries {
            let persisted = crate::persist::persisted_record(&e.raw, self.blobs_dir.as_deref());
            serde_json::to_writer(&mut buf, persisted.as_ref().unwrap_or(&e.raw)).map_err(|e| invalid(e.to_string()))?;
            buf.push(b'\n');
        }
        let expected = if self.flushed { self.expected_identity.clone() } else { None };
        let next_id = replace_managed_checked(&self.file, expected.as_ref(), &buf, false)?;
        self.flushed = true;
        self.needs_leading_newline = false;
        self.expected_identity = Some(next_id);
        self.writer = None;
        Ok(())
    }

    /// 디스크에 내린다. 새 세션이면 파일을 만들고, 이미 있으면 `fsync`한다.
    pub fn flush(&mut self) -> Result<()> {
        self.assert_writable()?;
        if !self.flushed {
            return self.write_initial();
        }
        if let Some(w) = self.writer.as_ref() {
            w.sync_all()?;
        }
        Ok(())
    }

    /// 원본 `SessionManager.flush()`: 이미 디스크에 있으면 `fsync`하고, 아직 없는 세션(첫 어시스턴트 메시지 전)은 파일을 만들지 않는다.
    pub fn flush_persisted(&mut self) -> Result<()> {
        self.assert_writable()?;
        if self.flushed { self.flush() } else { Ok(()) }
    }

    /// 세션을 새 작업 폴더로 옮긴다(원본 `SessionManager.moveTo`, `session/session-manager.ts` 12764–13250).
    /// 세션 파일과 아티팩트 폴더를 새 cwd의 관리형 세션 폴더로 옮기고 헤더의 `cwd`를 새 경로로 다시 쓴다.
    /// 디스크에 아직 없는 세션(첫 assistant 메시지 전)은 헤더와 파일 경로만 바꾼다(원본의 마지막 `else` 가지).
    /// `new_cwd`는 이미 정규화한 경로여야 한다. 실패하면 옮기기 전 상태로 되돌린다.
    pub fn move_to(&mut self, paths: &Paths, new_cwd: &Path) -> Result<()> {
        self.assert_writable()?;
        let name = self.file.file_name().map(|n| n.to_os_string()).ok_or_else(|| invalid("세션 파일 이름이 없습니다"))?;
        let new_file = paths.session_dir(new_cwd).join(name);
        let old_file = std::mem::replace(&mut self.file, new_file.clone());
        let old_artifacts = PathBuf::from(old_file.to_string_lossy().strip_suffix(".jsonl").unwrap_or(&old_file.to_string_lossy()).to_string());
        let old_header = self.header.clone();
        let old_binding = self.binding_cwd.replace(paths::canonical_cwd(new_cwd));
        let old_identity = self.expected_identity.clone();
        if let Some(h) = self.header.as_object_mut() {
            h.insert("cwd".into(), json!(new_cwd.to_string_lossy()));
        }
        if !self.flushed {
            return Ok(());
        }
        self.writer = None;
        if new_file != old_file {
            self.expected_identity = None;
        }
        if let Err(e) = self.write_initial() {
            self.file = old_file;
            self.header = old_header;
            self.binding_cwd = old_binding;
            self.expected_identity = old_identity;
            self.writer = open_append(&self.file).ok();
            return Err(e);
        }
        if new_file != old_file {
            match fs::remove_file(&old_file) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
            if old_artifacts.exists() {
                fs::rename(&old_artifacts, self.artifacts_dir())?;
            }
        }
        Ok(())
    }

    /// 메시지를 `message` 엔트리로 추가한다. 첫 assistant 메시지가 들어오면 파일이 만들어진다.
    pub fn append_message(&mut self, message: &Message) -> Result<String> {
        let value = serde_json::to_value(message).map_err(|e| invalid(e.to_string()))?;
        self.append_raw_entry("message", vec![("message", value)])
    }

    /// `thinking_level_change`. `None`이면 `null`.
    pub fn append_thinking_level_change(&mut self, level: Option<&str>) -> Result<String> {
        self.append_raw_entry("thinking_level_change", vec![("thinkingLevel", level.map_or(Value::Null, |l| json!(l)))])
    }

    /// `model_change`. `model`은 `"provider/modelId"`, `role`이 없으면 기본 role.
    pub fn append_model_change(&mut self, model: &str, role: Option<&str>) -> Result<String> {
        let mut fields = vec![("model", json!(model))];
        if let Some(r) = role {
            fields.push(("role", json!(r)));
        }
        self.append_raw_entry("model_change", fields)
    }

    pub fn append_service_tier_change(&mut self, tier: Option<&str>) -> Result<String> {
        self.append_raw_entry("service_tier_change", vec![("serviceTier", tier.map_or(Value::Null, |t| json!(t)))])
    }

    pub fn append_compaction(&mut self, c: CompactionInput) -> Result<String> {
        let mut fields = vec![("summary", json!(c.summary))];
        if let Some(s) = c.short_summary {
            fields.push(("shortSummary", json!(s)));
        }
        fields.push(("firstKeptEntryId", json!(c.first_kept_entry_id)));
        fields.push(("tokensBefore", json!(c.tokens_before)));
        if let Some(d) = c.details {
            fields.push(("details", d));
        }
        fields.push(("fromExtension", json!(c.from_extension)));
        if let Some(p) = c.preserve_data {
            fields.push(("preserveData", p));
        }
        self.append_raw_entry("compaction", fields)
    }

    /// 압축으로 요약된 구간(첫 엔트리부터 `first_kept_entry_id` 앞까지)의 큰 본문을 블롭 저장소로 옮기고 세션 파일을 다시 쓴다
    /// (원본 `evictCompactedContent`와 `rewriteEntries`). 덜어 낸 엔트리 수를 돌려준다. 디스크에 아직 없는 세션은 하지 않는다.
    pub fn evict_compacted_content(&mut self, first_kept_entry_id: &str, compaction_entry_id: &str, blobs_dir: &Path) -> Result<usize> {
        self.assert_writable()?;
        if !self.index.contains_key(first_kept_entry_id) {
            return Err(invalid(format!("Entry {first_kept_entry_id} not found")));
        }
        if self.entry(compaction_entry_id).is_none_or(|e| e.kind != "compaction") {
            return Err(invalid(format!("Compaction entry {compaction_entry_id} not found")));
        }
        if !self.flushed {
            return Ok(0);
        }
        let mut ids = Vec::new();
        let mut current = self.entry(compaction_entry_id);
        while let Some(e) = current {
            if ids.contains(&e.id) {
                break;
            }
            ids.push(e.id.clone());
            current = e.parent_id.as_deref().and_then(|p| self.entry(p));
        }
        ids.reverse();
        let mut replaced: Vec<(usize, std::sync::Arc<Value>)> = Vec::new();
        for id in ids {
            if id == first_kept_entry_id {
                break;
            }
            let Some(&at) = self.index.get(&id) else { continue };
            let entry = &self.entries[at];
            if entry.kind != "message" && entry.kind != "custom_message" {
                continue;
            }
            if entry.raw.get("evictedContent").and_then(|m| m.get("reason")).and_then(Value::as_str) == Some("compacted_history") {
                continue;
            }
            let Some((mut next, writes)) = crate::evict::cold_spill_entry(&entry.raw) else { continue };
            let mut payloads = Vec::with_capacity(writes.len());
            for write in &writes {
                payloads.push((write.path.clone(), crate::evict::put_blob(blobs_dir, write)?));
            }
            let evicted_at = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
            if let Some(obj) = next.as_object_mut() {
                obj.insert("evictedContent".into(), crate::evict::marker(evicted_at, compaction_entry_id, first_kept_entry_id, payloads));
            }
            replaced.push((at, std::mem::replace(&mut self.entries[at].raw, std::sync::Arc::new(next))));
        }
        if replaced.is_empty() {
            return Ok(0);
        }
        self.writer = None;
        if let Err(e) = self.write_initial() {
            for (at, raw) in replaced.iter().rev() {
                self.entries[*at].raw = raw.clone();
            }
            self.writer = open_append(&self.file).ok();
            return Err(e);
        }
        if let Some(mirror) = &self.mirror {
            *mirror.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = self.entries.iter().map(|e| e.raw.clone()).collect();
        }
        Ok(replaced.len())
    }

/// 원본 `applyEntryMessageUpdates` + `applyCustomMessageEntryUpdates` + `rewriteEntries`:
/// id로 찾은 엔트리의 본문(`raw`)을 바꾼 뒤 세션 파일을 통째로 다시 쓴다(도구 출력 가지치기가 엔트리를 고친 뒤 부른다).
/// 디스크에 아직 없는 세션은 메모리 속 엔트리만 바꾼다. 파일 다시 쓰기가 실패하면 원래 `raw`로 되돌린다.
/// 바뀐 엔트리 수를 돌려준다.
pub fn apply_entry_updates(&mut self, updates: &[SessionEntry]) -> Result<usize> {
    self.assert_writable()?;
    let mut replaced: Vec<(usize, std::sync::Arc<Value>)> = Vec::new();
    for updated in updates {
        let Some(&at) = self.index.get(&updated.id) else { continue };
        if self.entries[at].kind != updated.kind || self.entries[at].raw == updated.raw {
            continue;
        }
        replaced.push((at, std::mem::replace(&mut self.entries[at].raw, updated.raw.clone())));
    }
    if replaced.is_empty() {
        return Ok(0);
    }
    if let Some(mirror) = &self.mirror {
        *mirror.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = self.entries.iter().map(|e| e.raw.clone()).collect();
    }
    if !self.flushed {
        return Ok(replaced.len());
    }
    self.writer = None;
    if let Err(e) = self.write_initial() {
        for (at, raw) in replaced.iter().rev() {
            self.entries[*at].raw = raw.clone();
        }
        self.writer = open_append(&self.file).ok();
        return Err(e);
    }
    Ok(replaced.len())
}

    pub fn append_custom(&mut self, custom_type: &str, data: Option<Value>) -> Result<String> {
        let mut fields = vec![("customType", json!(custom_type))];
        if let Some(d) = data {
            fields.push(("data", d));
        }
        self.append_raw_entry("custom", fields)
    }

    /// `custom_message`. `content`는 문자열 또는 `(text|image)[]` JSON.
    pub fn append_custom_message(
        &mut self,
        custom_type: &str,
        content: Value,
        display: bool,
        attribution: Option<&str>,
    ) -> Result<String> {
        let mut fields = vec![("customType", json!(custom_type)), ("content", content), ("display", json!(display))];
        if let Some(a) = attribution {
            fields.push(("attribution", json!(a)));
        }
        self.append_raw_entry("custom_message", fields)
    }

    pub fn append_label(&mut self, target_id: &str, label: Option<&str>) -> Result<String> {
        let mut fields = vec![("targetId", json!(target_id))];
        if let Some(l) = label {
            fields.push(("label", json!(l)));
        }
        self.append_raw_entry("label", fields)
    }

    /// `branchWithSummary`: `from`에서 갈라져 나온 `branch_summary`를 `from`의 자식으로 추가한다(`details`가 없으면 그 필드를 쓰지 않는다).
    pub fn branch_with_summary(&mut self, from: Option<&str>, summary: &str, details: Option<Value>, from_extension: bool) -> Result<String> {
        if let Some(f) = from {
            self.branch(f)?;
        } else {
            self.reset_leaf();
        }
        let mut fields = vec![("fromId", json!(from.unwrap_or("root"))), ("summary", json!(summary))];
        if let Some(d) = details {
            fields.push(("details", d));
        }
        fields.push(("fromExtension", json!(from_extension)));
        self.append_raw_entry("branch_summary", fields)
    }

    /// 제목 설정. 디스크에 있으면 `header_patch` 줄을 append한다. 쓰기가 거절되면 헤더 필드를 원래 값으로 되돌린다.
    pub fn set_title(&mut self, title: &str, source: &str) -> Result<()> {
        self.check_write_preconditions()?;
        let patch = json!({ "title": title, "titleSource": source });
        let prev_title = self.header.get("title").cloned();
        let prev_source = self.header.get("titleSource").cloned();
        if let Some(h) = self.header.as_object_mut() {
            h.insert("title".into(), json!(title));
            h.insert("titleSource".into(), json!(source));
        }
        if self.flushed {
            let write_res = (|| -> Result<()> {
                // 원본 `#appendHeaderPatch`: 별 표시 패치 판(`starredPatchVersion: 1`)의 헤더면 별 표시 상태를 먼저 적는다.
                if self.header.get("starredPatchVersion").and_then(Value::as_u64) == Some(1) {
                    let starred = self.header.get("starred").and_then(Value::as_bool) == Some(true);
                    self.write_line(&json!({ "type": "header_patch", "patch": { "starred": starred } }))?;
                }
                self.write_line(&json!({ "type": "header_patch", "patch": patch }))
            })();
            if let Err(e) = write_res {
                if !matches!(e, SessionError::CommittedUncertain(_)) {
                    if let Some(h) = self.header.as_object_mut() {
                        match prev_title {
                            Some(v) => { h.insert("title".into(), v); }
                            None => { h.remove("title"); }
                        }
                        match prev_source {
                            Some(v) => { h.insert("titleSource".into(), v); }
                            None => { h.remove("titleSource"); }
                        }
                    }
                }
                self.latch_if_needed(&e);
                return Err(e);
            }
        }
        Ok(())
    }

    /// 지금 열린 세션의 별 표시(원본 `/star`·`/unstar`와 `#ensureStarPatchCapability`). 이미 그 상태면 아무것도 하지 않는다.
    /// `starredPatchVersion: 1`이 아닌 헤더는 먼저 올리고(디스크에 있으면 파일을 다시 쓴다) 패치를 붙인다.
    /// 쓰기가 거절되면 헤더 필드를 원래 값으로 되돌린다.
    /// 돌려주는 값은 원본 `setSessionStarred`처럼 실제로 바꿨는지다.
    pub fn set_starred(&mut self, starred: bool) -> Result<bool> {
        self.check_write_preconditions()?;
        let capable = self.header.get("starredPatchVersion").and_then(Value::as_u64) == Some(1);
        // 원본 `isSessionStarred`: 패치 판(1)인 헤더의 `starred === true`만 별이 붙은 것으로 본다.
        if (capable && self.header.get("starred").and_then(Value::as_bool) == Some(true)) == starred {
            return Ok(false);
        }
        let prev_header = self.header.clone();
        if !capable {
            if let Some(h) = self.header.as_object_mut() {
                h.insert("starredPatchVersion".into(), json!(1));
                h.remove("starred");
            }
            if self.flushed {
                self.writer = None;
                if let Err(e) = self.write_initial() {
                    if !matches!(e, SessionError::CommittedUncertain(_)) {
                        self.header = prev_header;
                    }
                    self.latch_if_needed(&e);
                    return Err(e);
                }
            }
        }
        let prev_starred = self.header.get("starred").cloned();
        if let Some(h) = self.header.as_object_mut() {
            h.insert("starred".into(), json!(starred));
        }
        if self.flushed {
            if let Err(e) = self.write_line(&json!({ "type": "header_patch", "patch": { "starred": starred } })) {
                if !matches!(e, SessionError::CommittedUncertain(_)) {
                    if let Some(h) = self.header.as_object_mut() {
                        match prev_starred {
                            Some(v) => { h.insert("starred".into(), v); }
                            None => { h.remove("starred"); }
                        }
                    }
                }
                self.latch_if_needed(&e);
                return Err(e);
            }
        }
        Ok(true)
    }

    // ───────────── 복원 ─────────────

    /// 현재 leaf 경로의 상태와 메시지를 복원한다(원본 `buildSessionContext`).
    pub fn context(&self) -> SessionContext {
        let path = self.get_branch(None);
        let mut ctx = SessionContext { thinking_level: "off".to_string(), ..Default::default() };
        if path.is_empty() {
            return ctx;
        }
        let mut has_explicit_default = false;
        let mut compaction_idx: Option<usize> = None;
        for (i, e) in path.iter().enumerate() {
            match e.kind.as_str() {
                "thinking_level_change" => {
                    ctx.thinking_level = e.field("thinkingLevel").and_then(Value::as_str).unwrap_or("off").to_string();
                }
                "model_change" => {
                    let role = e.field("role").and_then(Value::as_str).unwrap_or("default").to_string();
                    if e.field("cleared").and_then(Value::as_bool) == Some(true) {
                        ctx.models.remove(&role);
                    }
                    if let Some(m) = e.field("model").and_then(Value::as_str).filter(|m| !m.is_empty()) {
                        ctx.models.insert(role.clone(), m.to_string());
                    }
                    if role == "default" {
                        has_explicit_default = true;
                    }
                }
                "service_tier_change" => {
                    ctx.service_tier = e.field("serviceTier").and_then(Value::as_str).map(str::to_string);
                }
                "message" => {
                    if !has_explicit_default {
                        let m = e.field("message");
                        if m.and_then(|m| m.get("role")).and_then(Value::as_str) == Some("assistant") {
                            let provider = m.and_then(|m| m.get("provider")).and_then(Value::as_str);
                            let model = m.and_then(|m| m.get("model")).and_then(Value::as_str);
                            if let (Some(p), Some(md)) = (provider, model) {
                                ctx.models.insert("default".to_string(), format!("{p}/{md}"));
                            }
                        }
                    }
                }
                "compaction" => compaction_idx = Some(i),
                _ => {}
            }
        }

        let (compaction, entries) = context_entries(&path, compaction_idx);
        let kept_len = compaction.map_or(0, |(_, k)| k);
        let mut skip = 0usize;
        if let Some((comp, kept)) = compaction {
            let summary = comp.field("summary").and_then(Value::as_str).unwrap_or("");
            // 원본 `buildSessionContext`: 원격 압축의 `replacementHistory`가 있으면 그 항목들이 요약된 구간을 덮으므로
            // 압축 전의 보존 메시지는 내지 않고, 요약 메시지에 `providerPayload`로 싣는다.
            let provider_payload = comp
                .field("preserveData")
                .and_then(|p| p.get("openaiRemoteCompaction"))
                .filter(|r| r.is_object())
                .and_then(|r| {
                    let provider = r.get("provider").and_then(Value::as_str).filter(|p| !p.is_empty())?;
                    let items = r.get("replacementHistory").and_then(Value::as_array)?;
                    Some(json!({"type": "openaiResponsesHistory", "provider": provider, "items": items}))
                });
            ctx.messages.push(summary_message(COMPACTION_SUMMARY_TEMPLATE, summary, iso_to_ms(comp.timestamp().unwrap_or("")), provider_payload.clone()));
            if provider_payload.is_some() {
                skip = kept;
            }
        }
        for (idx, e) in entries.iter().enumerate().skip(skip) {
            match entry_to_message(*e) {
                Converted::Message(mut m) => {
                    if idx < kept_len {
                        crate::compaction::mark_kept_turn_thinking(&mut m);
                    }
                    ctx.messages.push(m);
                }
                Converted::Skip => {}
                Converted::Dropped => ctx.dropped_messages += 1,
            }
        }
        ctx
    }

    /// 화면에 다시 그릴 현재 leaf 경로의 메시지(원본 `buildSessionContext().messages`, LLM 변환 전의 AgentMessage).
    /// [`Self::context`]와 같은 엔트리를 같은 순서로 돌지만 `bashExecution`·`custom`·압축/가지 요약을 제 모양으로 남긴다
    /// (원본 `renderSessionContext`가 이것으로 `BashExecutionComponent`·`CustomMessageComponent`·요약 상자를 그린다).
    pub fn display_items(&self) -> Vec<DisplayItem> {
        let path = self.get_branch(None);
        let compaction_idx = path.iter().rposition(|e| e.kind == "compaction");
        let (compaction, entries) = context_entries(&path, compaction_idx);
        let mut out = Vec::new();
        if let Some((comp, _)) = compaction {
            out.push(DisplayItem::CompactionSummary {
                summary: comp.field("summary").and_then(Value::as_str).unwrap_or("").to_string(),
                short_summary: comp.field("shortSummary").and_then(Value::as_str).map(str::to_string),
                tokens_before: comp.field("tokensBefore").and_then(Value::as_u64).unwrap_or(0),
            });
        }
        out.extend(entries.into_iter().filter_map(display_item));
        out
    }

    /// 현재 leaf 경로의 마지막 `compaction` 엔트리가 적힌 때(ms). 없으면 0.
    pub fn latest_compaction_timestamp_ms(&self) -> u64 {
        // 잎에서 부모를 따라 올라가 처음 만나는 compaction에서 멈춘다(경로 전체를 만들지 않는다 — 매 턴 부르므로 세션 길이에 비례하지 않게).
        let mut seen: HashSet<&str> = HashSet::new();
        let mut cur = self.leaf.as_deref();
        while let Some(id) = cur {
            if !seen.insert(id) {
                break;
            }
            let Some(e) = self.entry(id) else { break };
            if e.kind == "compaction" {
                return iso_to_ms(e.timestamp().unwrap_or(""));
            }
            cur = e.parent_id.as_deref();
        }
        0
    }

    /// 이어받을 때 되살릴 기본 모델 후보(원본 `sdk/session.ts`의 `defaultModelEntries`): 현재 경로의 마지막
    /// `configured_model_chain`(role=default)의 `entries`, 없으면 컨텍스트의 `models.default` 하나.
    /// `cleared` 체인은 그 role의 체인을 지운다(원본 `buildSessionContext`).
    pub fn saved_default_models(&self) -> Vec<String> {
        let mut chain: Vec<String> = Vec::new();
        for e in self.get_branch(None) {
            if e.kind != "configured_model_chain" || e.field("role").and_then(Value::as_str).unwrap_or("default") != "default" {
                continue;
            }
            chain = match (e.field("cleared").and_then(Value::as_bool), e.field("entries").and_then(Value::as_array)) {
                (Some(true), _) | (_, None) => Vec::new(),
                (_, Some(entries)) => entries.iter().filter_map(Value::as_str).map(str::to_string).collect(),
            };
        }
        if chain.is_empty() {
            chain.extend(self.context().models.get("default").cloned());
        }
        chain
    }

    /// 현재 경로의 마지막 `thinking_level_change` 값. 그런 엔트리가 없으면 `None`.
    pub fn saved_thinking_level(&self) -> Option<String> {
        let path = self.get_branch(None);
        let last = path.iter().rev().find(|e| e.kind == "thinking_level_change")?;
        Some(last.field("thinkingLevel").and_then(Value::as_str).unwrap_or("off").to_string())
    }

    /// 가지의 마지막 `service_tier_change`. 엔트리가 없으면 None, `null`이면 `Some(None)`(원본 `hasServiceTierEntry` 갈래).
    pub fn saved_service_tier(&self) -> Option<Option<String>> {
        let path = self.get_branch(None);
        let last = path.iter().rev().find(|e| e.kind == "service_tier_change")?;
        Some(last.field("serviceTier").and_then(Value::as_str).map(str::to_string))
    }

    /// 현재 leaf 경로의 LLM 메시지.
    pub fn messages(&self) -> Vec<Message> {
        self.context().messages
    }
}

/// 엔트리들이 컨텍스트에 내는 LLM 메시지(원본 `getMessageFromEntry` 뒤 `convertToLlm`). 메시지를 내지 않거나 바꾸지 못한 엔트리는 건너뛴다.
pub fn entries_to_messages(entries: &[&SessionEntry]) -> Vec<Message> {
    entries.iter().filter_map(|e| if let Converted::Message(m) = entry_to_message(e) { Some(m) } else { None }).collect()
}

/// 가지 요약이 엔트리에서 읽는 LLM 메시지(원본 `branch-summarization.ts` `getMessageFromEntry` 뒤 `convertToLlm`):
/// 도구 결과는 건너뛰고(호출 쪽에 맥락이 있다), 압축 엔트리는 압축 요약 메시지가 된다.
pub fn branch_entry_message(e: &SessionEntry) -> Option<Message> {
    match e.kind.as_str() {
        "message" if e.field("message").and_then(|m| m.get("role")).and_then(Value::as_str) == Some("toolResult") => None,
        "compaction" => {
            let ts = e.timestamp().map(iso_to_ms).unwrap_or(0);
            Some(summary_message(COMPACTION_SUMMARY_TEMPLATE, e.field("summary").and_then(Value::as_str).unwrap_or(""), ts, None))
        }
        _ => match entry_to_message(e) {
            Converted::Message(m) => Some(m),
            _ => None,
        },
    }
}

/// 원본 `buildSessionContext`의 메시지 고르기: 압축이 있으면 그 압축 엔트리와 `firstKeptEntryId`부터 압축 앞까지·압축 뒤의
/// 엔트리, 없으면 경로 전체. 반환의 수는 `entries` 앞쪽에서 압축 전의 보존 구간이 차지하는 길이다(원격 압축 이력이 덮는 구간).
fn context_entries<'a>(path: &[&'a SessionEntry], compaction_idx: Option<usize>) -> (Option<(&'a SessionEntry, usize)>, Vec<&'a SessionEntry>) {
    let Some((ci, comp)) = compaction_idx.and_then(|i| path.get(i).map(|e| (i, *e))) else {
        return (None, path.to_vec());
    };
    let first_kept = comp.field("firstKeptEntryId").and_then(Value::as_str);
    let kept_from = path[..ci].iter().position(|e| Some(e.id.as_str()) == first_kept).unwrap_or(ci);
    let mut entries: Vec<&SessionEntry> = path[kept_from..ci].to_vec();
    let kept = entries.len();
    entries.extend_from_slice(&path[ci + 1..]);
    (Some((comp, kept)), entries)
}

/// 화면 재구성용 메시지([`SessionManager::display_items`]).
#[derive(Debug, Clone)]
pub enum DisplayItem {
    /// user·assistant·toolResult·developer 등 LLM 메시지와 모양이 같은 것.
    /// `entry_id`는 세션 엔트리 id다(화면의 뷰포트 앵커가 `user:entry:<id>`를 만들 때 쓴다; 세션 밖 메시지는 `None`).
    Message { message: Message, entry_id: Option<String> },
    /// 사용자 `!`/`!!` bash 실행 기록(원본 `BashExecutionMessage` JSON 그대로).
    BashExecution(Value),
    /// `custom`·`hookMessage` 역할 메시지나 `custom_message` 엔트리.
    Custom { custom_type: String, content: Value, display: bool, details: Option<Value> },
    CompactionSummary { summary: String, short_summary: Option<String>, tokens_before: u64 },
    BranchSummary { summary: String },
}

fn display_item(e: &SessionEntry) -> Option<DisplayItem> {
    let ts = e.timestamp().map(iso_to_ms).unwrap_or(0);
    let custom = |v: &dyn Fn(&str) -> Option<Value>| DisplayItem::Custom {
        custom_type: v("customType").and_then(|c| c.as_str().map(str::to_string)).unwrap_or_default(),
        content: v("content").unwrap_or(Value::Null),
        display: v("display").and_then(|d| d.as_bool()).unwrap_or(false),
        details: v("details").filter(|d| !d.is_null()),
    };
    match e.kind.as_str() {
        "message" => {
            let m = e.field("message")?;
            match m.get("role").and_then(Value::as_str) {
                Some("bashExecution") => Some(DisplayItem::BashExecution(m.clone())),
                Some("custom" | "hookMessage") => Some(custom(&|k| m.get(k).cloned())),
                Some("compactionSummary") => Some(DisplayItem::CompactionSummary {
                    summary: m.get("summary").and_then(Value::as_str).unwrap_or("").to_string(),
                    short_summary: m.get("shortSummary").and_then(Value::as_str).map(str::to_string),
                    tokens_before: m.get("tokensBefore").and_then(Value::as_u64).unwrap_or(0),
                }),
                Some("branchSummary") => Some(DisplayItem::BranchSummary { summary: m.get("summary").and_then(Value::as_str).unwrap_or("").to_string() }),
                _ => agent_message_to_llm(m, ts).map(|message| DisplayItem::Message { message, entry_id: Some(e.id.clone()) }),
            }
        }
        "custom_message" => Some(custom(&|k| e.field(k).cloned())),
        "branch_summary" => e.field("summary").and_then(Value::as_str).filter(|s| !s.is_empty()).map(|s| DisplayItem::BranchSummary { summary: s.to_string() }),
        _ => None,
    }
}

enum Converted {
    Message(Message),
    /// 메시지를 내지 않는 엔트리 종류.
    Skip,
    /// 메시지여야 하지만 변환하지 못한 것.
    Dropped,
}

fn summary_message(template: &str, summary: &str, timestamp: u64, provider_payload: Option<Value>) -> Message {
    // 원본 `renderFencedSummary`: 요약은 `<untrusted-content>` 울타리에 넣고 태그·제어 문자를 무력화한다.
    let text = prompt::render_template(template, &json!({ "summary": crate::compaction::fenced_summary(summary) })).unwrap_or_default();
    Message::User(UserMessage { provider_payload,
        content: UserContent::Blocks(vec![UserContentBlock::text(text)]),
        synthetic: None, custom: None,
        attribution: Some("agent".to_string()),
        timestamp,
    })
}

fn entry_to_message(e: &SessionEntry) -> Converted {
    let ts = e.timestamp().map(iso_to_ms).unwrap_or(0);
    match e.kind.as_str() {
        "message" => match e.field("message").and_then(|m| agent_message_to_llm(m, ts)) {
            Some(m) => Converted::Message(m),
            // 컨텍스트에서 뺀 사용자 bash는 메시지를 내지 않는 것이지 변환 실패가 아니다.
            None if e.field("message").is_some_and(is_excluded_bash_execution) => Converted::Skip,
            None => Converted::Dropped,
        },
        "custom_message" => {
            let Some(content) = e.field("content").and_then(|c| UserContent::deserialize(c).ok()) else {
                return Converted::Dropped;
            };
            Converted::Message(Message::User(UserMessage { provider_payload: None,
                content,
                synthetic: None, custom: None,
                attribution: e.field("attribution").and_then(Value::as_str).map(str::to_string),
                timestamp: ts,
            }))
        }
        "branch_summary" => match e.field("summary").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            Some(s) => Converted::Message(summary_message(BRANCH_SUMMARY_TEMPLATE, s, ts, None)),
            None => Converted::Skip,
        },
        _ => Converted::Skip,
    }
}

fn is_zero_usage_needed(v: &Value) -> bool {
    match v.get("usage") {
        Some(u) => u.get("cost").is_none(),
        None => true,
    }
}

/// `usage`/`usage.cost`가 없는 구버전 assistant 메시지를 0으로 채운다.
fn with_default_usage(v: &Value) -> Value {
    let mut v = v.clone();
    if let Some(obj) = v.as_object_mut() {
        let usage = obj.entry("usage").or_insert_with(|| json!({}));
        if let Some(u) = usage.as_object_mut() {
            for k in ["input", "output", "cacheRead", "cacheWrite", "totalTokens"] {
                u.entry(k).or_insert(json!(0));
            }
            u.entry("cost").or_insert_with(|| json!({"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}));
        }
    }
    v
}

/// 원본 `convertToLlm`의 한 메시지 변환. 변환할 수 없으면 `None`.
fn agent_message_to_llm(m: &Value, fallback_ts: u64) -> Option<Message> {
    let role = m.get("role")?.as_str()?;
    match role {
        "user" | "developer" => {
            let mut msg = Message::deserialize(m).ok()?;
            match &mut msg {
                Message::User(u) if u.attribution.is_none() => u.attribution = Some("user".to_string()),
                Message::Developer(d) if d.attribution.is_none() => d.attribution = Some("agent".to_string()),
                _ => {}
            }
            Some(msg)
        }
        "assistant" => {
            if is_zero_usage_needed(m) {
                Message::deserialize(&with_default_usage(m)).ok()
            } else {
                Message::deserialize(m).ok()
            }
        }
        "toolResult" => Message::deserialize(m).ok(),
        "bashExecution" => bash_execution_to_llm(m, fallback_ts),
        "custom" | "hookMessage" => {
            let content = UserContent::deserialize(m.get("content")?).ok()?;
            Some(Message::User(UserMessage { provider_payload: None,
                content,
                synthetic: None, custom: None,
                attribution: m.get("attribution").and_then(Value::as_str).map(str::to_string),
                timestamp: m.get("timestamp").and_then(Value::as_u64).unwrap_or(fallback_ts),
            }))
        }
        "branchSummary" => {
            let s = m.get("summary")?.as_str()?;
            Some(summary_message(BRANCH_SUMMARY_TEMPLATE, s, m.get("timestamp").and_then(Value::as_u64).unwrap_or(fallback_ts), None))
        }
        "fileMention" => gjc_tools::file_mention::to_llm_message(m, fallback_ts),
        "compactionSummary" => {
            let s = m.get("summary")?.as_str()?;
            Some(summary_message(COMPACTION_SUMMARY_TEMPLATE, s, m.get("timestamp").and_then(Value::as_u64).unwrap_or(fallback_ts), m.get("providerPayload").filter(|p| !p.is_null()).cloned()))
        }
        _ => None,
    }
}

/// 원본 `bashExecutionToText`(`session/messages.ts` 349).
fn bash_execution_to_text(m: &Value) -> String {
    let command = m.get("command").and_then(Value::as_str).unwrap_or("");
    let mut text = format!("Ran `{command}`\n");
    match m.get("output").and_then(Value::as_str).filter(|o| !o.is_empty()) {
        Some(output) => text.push_str(&format!("```\n{output}\n```")),
        None => text.push_str("(no output)"),
    }
    let exit_code = m.get("exitCode").and_then(Value::as_i64);
    if m.get("cancelled").and_then(Value::as_bool) == Some(true) {
        text.push_str("\n\n(command cancelled)");
    } else if let Some(signal) = m.get("signal").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        text.push_str(&format!("\n\nCommand terminated by {signal}"));
        if let Some(code) = exit_code {
            text.push_str(&format!(" (exit code {code})"));
        }
    } else if let Some(code) = exit_code.filter(|c| *c != 0) {
        text.push_str(&format!("\n\nCommand exited with code {code}"));
    }
    if let Some(meta) = m.get("meta").and_then(|meta| serde_json::from_value::<gjc_tools::meta::OutputMeta>(meta.clone()).ok()) {
        text.push_str(&gjc_tools::meta::format_output_notice(&meta));
    }
    text
}

/// 컨텍스트에서 빼는 `bashExecution`(`!!`, SDK `bash.execute`)인가(원본 `convertToLlm`의 `excludeFromContext`).
pub fn is_excluded_bash_execution(m: &Value) -> bool {
    m.get("role").and_then(Value::as_str) == Some("bashExecution") && m.get("excludeFromContext").and_then(Value::as_bool) == Some(true)
}

/// 원본 `convertToLlm`의 `bashExecution` 분기: 컨텍스트에서 뺀 것은 `None`, 아니면 `<untrusted-content>`로 감싼 user 메시지.
/// 세션 복원과 실행 중 이력(`gjc-cli`의 사용자 bash 기록)이 같이 쓴다.
pub fn bash_execution_to_llm(m: &Value, fallback_ts: u64) -> Option<Message> {
    if is_excluded_bash_execution(m) {
        return None;
    }
    Some(Message::User(UserMessage { provider_payload: None,
        content: UserContent::Blocks(vec![UserContentBlock::text(prompt::wrap_untrusted_content(&bash_execution_to_text(m)))]),
        synthetic: None,
        custom: None,
        attribution: Some("user".to_string()),
        timestamp: m.get("timestamp").and_then(Value::as_u64).unwrap_or(fallback_ts),
    }))
}

/// 재개 시 마지막 assistant의 `toolCall` 중 결과가 없는 것마다 합성 toolResult를 붙인다
/// (원본 `reconcileTrailingToolCalls`).
pub fn reconcile_trailing_tool_calls(mut messages: Vec<Message>) -> Vec<Message> {
    let Some(last_idx) = messages.iter().rposition(|m| matches!(m, Message::Assistant(_))) else { return messages };
    let Some(Message::Assistant(last)) = messages.get(last_idx) else { return messages };
    let calls: Vec<(String, String)> = last.tool_calls().map(|c| (c.id.clone(), c.name.clone())).collect();
    if calls.is_empty() {
        return messages;
    }
    let satisfied: HashSet<&str> = messages
        .iter()
        .skip(last_idx + 1)
        .filter_map(|m| if let Message::ToolResult(t) = m { Some(t.tool_call_id.as_str()) } else { None })
        .collect();
    let missing: Vec<(String, String)> = calls.into_iter().filter(|(id, _)| !satisfied.contains(id.as_str())).collect();
    drop(satisfied);
    let now = gjc_core::message::now_ms();
    for (id, name) in missing {
        messages.push(Message::ToolResult(gjc_core::message::ToolResultMessage {
            tool_call_id: id,
            tool_name: name,
            content: vec![UserContentBlock::text(SYNTHESIZED_TOOL_RESULT_TEXT)],
            details: Some(json!({})),
            is_error: false,
            timestamp: now,
        }));
    }
    messages
}

/// 마지막 메시지가 있고 assistant가 아니면 새 모델 턴을 이어갈 수 있다(원본 `canContinuePersistedHistory`).
pub fn can_continue_persisted_history(messages: &[Message]) -> bool {
    messages.last().is_some_and(|m| !matches!(m, Message::Assistant(_)))
}

// ───────────── 목록 ─────────────

fn read_header_line(path: &Path) -> Option<Value> {
    let mut f = File::open(path).ok()?;
    // 헤더는 보통 몇백 바이트다. 개행이 나올 때까지만 4KiB씩 읽어(상한 `HEADER_MAX_BYTES`) 수천 개 세션 목록을 열 때 파일마다 64KiB를 읽지 않는다.
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    while (buf.len() as u64) < HEADER_MAX_BYTES && gjc_hot::find(&buf, b"\n").is_none() {
        let want = chunk.len().min((HEADER_MAX_BYTES as usize) - buf.len());
        let n = f.read(&mut chunk[..want]).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let end = gjc_hot::find(&buf, b"\n").unwrap_or(buf.len());
    let v: Value = serde_json::from_slice(buf.get(..end)?).ok()?;
    (v.get("type").and_then(Value::as_str) == Some("session") && v.get("id").is_some_and(Value::is_string)).then_some(v)
}

/// 목록 한 줄이 헤더 뒤에 붙은 `header_patch`에서 읽는 값(원본 `applySessionListHeaderPatch`: cwd·title·starred).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ListHeaderOverlay {
    pub cwd: Option<String>,
    pub title: Option<String>,
    pub starred: Option<bool>,
}

/// 원본 `SESSION_LIST_PREFIX_BYTES`/`SESSION_LIST_TRAILING_PATCH_BYTES`.
const LIST_PREFIX_BYTES: u64 = 4096;
const LIST_TRAILING_PATCH_BYTES: u64 = 64 * 1024;

/// 원본 `readSessionListTrailingPatches`: 버전 4 이상 파일의 끝에서부터 64KiB씩 거슬러 올라가며 가장 나중의 cwd·title·starred 패치를
/// 찾는다(모두 찾으면 멈춘다). `starred`는 헤더가 `starredPatchVersion: 1`일 때만 본다. 앞 4KiB 안의 파일에는 패치가 헤더 뒤에
/// 이미 읽혀 있으므로 호출하는 쪽이 따로 다룬다.
pub fn list_header_overlay(path: &Path, header: &Value) -> ListHeaderOverlay {
    let Ok(mut f) = File::open(path) else { return ListHeaderOverlay::default() };
    let Ok(size) = f.metadata().map(|m| m.len()) else { return ListHeaderOverlay::default() };
    list_header_overlay_in(&mut f, size, header)
}

/// Whether `needle` occurs in `head` followed directly by `tail`, without concatenating them.
///
/// Mirrors upstream commit `b708998c57` (`adjacentBytesInclude`), avoiding copying entire
/// transcripts during `/resume` trailing-patch walks when chunks hold no `header_patch`.
pub(crate) fn adjacent_bytes_include(head: &[u8], tail: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if gjc_hot::find(head, needle).is_some() || gjc_hot::find(tail, needle).is_some() {
        return true;
    }
    let overlap = needle.len() - 1;
    if overlap == 0 || head.is_empty() || tail.is_empty() {
        return false;
    }
    let head_tail = &head[head.len().saturating_sub(overlap)..];
    let tail_head = &tail[..tail.len().min(overlap)];
    let mut seam = [0u8; 32];
    let seam_len = head_tail.len() + tail_head.len();
    if seam_len <= seam.len() {
        seam[..head_tail.len()].copy_from_slice(head_tail);
        seam[head_tail.len()..seam_len].copy_from_slice(tail_head);
        gjc_hot::find(&seam[..seam_len], needle).is_some()
    } else {
        let mut owned = Vec::with_capacity(seam_len);
        owned.extend_from_slice(head_tail);
        owned.extend_from_slice(tail_head);
        gjc_hot::find(&owned, needle).is_some()
    }
}

/// [`list_header_overlay`]와 같되 이미 연 파일과 그 크기를 받는다(목록이 파일마다 다시 열고 `stat`하지 않게 한다).
pub fn list_header_overlay_in(f: &mut File, size: u64, header: &Value) -> ListHeaderOverlay {
    const HEADER_PATCH_MARKER: &[u8] = b"header_patch";
    let mut out = ListHeaderOverlay::default();
    let version = header.get("version").and_then(Value::as_u64).unwrap_or(1);
    let include_starred = header.get("starredPatchVersion").and_then(Value::as_u64) == Some(1);
    if !(4..=CURRENT_SESSION_VERSION).contains(&version) || size <= LIST_PREFIX_BYTES {
        return out;
    }
    let chunk_cap = size.min(LIST_TRAILING_PATCH_BYTES) as usize;
    let mut buf = vec![0u8; chunk_cap];
    let mut position = size;
    let mut carry: Vec<u8> = Vec::new();
    while position > 0 && (out.cwd.is_none() || out.title.is_none() || (include_starred && out.starred.is_none())) {
        let start = position.saturating_sub(chunk_cap as u64);
        let len = (position - start) as usize;
        let chunk = &mut buf[..len];
        if f.seek(SeekFrom::Start(start)).and_then(|_| f.read_exact(chunk)).is_err() {
            break;
        }
        // `carry` directly follows `chunk` and never holds a newline, so the first newline
        // of `chunk + carry` is always inside `chunk`.
        let first_nl = if start > 0 {
            chunk.iter().position(|&b| b == b'\n')
        } else {
            None
        };
        if start > 0 && first_nl.is_none() {
            let mut next_carry = Vec::with_capacity(chunk.len() + carry.len());
            next_carry.extend_from_slice(chunk);
            next_carry.extend_from_slice(&carry);
            carry = next_carry;
            position = start;
            continue;
        }
        // Zero-copy gate: only concatenate & parse when `header_patch` appears in chunk, carry, or across the seam.
        if adjacent_bytes_include(chunk, &carry, HEADER_PATCH_MARKER) {
            let after_nl = match first_nl {
                Some(i) => &chunk[i + 1..],
                None => chunk,
            };
            let mut complete = Vec::with_capacity(after_nl.len() + carry.len());
            complete.extend_from_slice(after_nl);
            complete.extend_from_slice(&carry);
            for line in String::from_utf8_lossy(&complete).split('\n').rev() {
                if !line.contains("header_patch") {
                    continue;
                }
                let Ok(rec) = serde_json::from_str::<Value>(line) else { continue };
                if rec.get("type").and_then(Value::as_str) != Some("header_patch") || !valid_header_patch(&rec) {
                    continue;
                }
                let patch = &rec["patch"];
                if out.cwd.is_none() {
                    out.cwd = patch.get("cwd").and_then(Value::as_str).map(str::to_string);
                }
                if out.title.is_none() {
                    out.title = patch.get("title").and_then(Value::as_str).map(str::to_string);
                }
                if include_starred && out.starred.is_none() {
                    out.starred = patch.get("starred").and_then(Value::as_bool);
                }
            }
        }
        if let Some(i) = first_nl {
            carry.clear();
            carry.extend_from_slice(&chunk[..i]);
        } else {
            carry.clear();
        }
        position = start;
    }
    out
}

/// [`set_session_starred_on_disk`] guarded by a scoped single-owner session claim (`"star"`).
pub async fn set_session_starred_on_disk_claimed(
    ownership: &ResolvedSessionOwnership,
    path: &Path,
    session_id: &str,
    starred: bool,
) -> std::result::Result<(), SessionError> {
    let target = path.to_path_buf();
    let sid = session_id.to_string();
    let res = with_scoped_session_claim(*ownership, session_id, "star", || async move {
        set_session_starred_on_disk(&target, &sid, starred).map_err(SessionError::Invalid)
    })
    .await;
    match res {
        Ok(inner) => inner,
        Err(e) => Err(match e.cause {
            crate::claim_set::ClaimRefusalError::Held(h) => SessionError::Held(h),
            crate::claim_set::ClaimRefusalError::Ownership(o) => SessionError::Ownership(o),
        }),
    }
}

/// 원본 `SessionManager.setSessionStarredForPicker`(관리형 경로 검사는 목록이 이미 거른 파일이라 생략): 디스크의 다른 세션 파일의
/// 별 표시를 바꾼다. `starredPatchVersion: 1` 헤더면 `header_patch`만 덧붙이고, 아니면 헤더를 고쳐(`starredPatchVersion: 1`, `starred` 삭제)
/// 파일을 다시 쓴 뒤 패치를 붙인다. 이미 그 상태면 아무것도 하지 않는다.
pub fn set_session_starred_on_disk(path: &Path, session_id: &str, starred: bool) -> std::result::Result<(), String> {
    const MAX_BYTES: u64 = 128 * 1024 * 1024;
    let meta = fs::metadata(path).map_err(|_| "Selected session no longer exists.".to_string())?;
    if meta.len() > MAX_BYTES {
        return Err("Session is too large to star from the picker. Use /star or /unstar in the session.".into());
    }
    let content = fs::read_to_string(path).map_err(|_| "Selected session no longer exists.".to_string())?;
    let newline = content.find('\n');
    let mut header: Value = serde_json::from_str(newline.map_or(content.as_str(), |i| &content[..i])).map_err(|e| e.to_string())?;
    if header.get("type").and_then(Value::as_str) != Some("session") || header.get("id").and_then(Value::as_str) != Some(session_id) {
        return Err("Selected session identity changed. Reopen the session picker.".into());
    }
    let parsed = parse_session_bytes(content.as_bytes()).map_err(|e| e.to_string())?;
    let version = header.get("version").and_then(Value::as_u64).unwrap_or(1);
    if version < 4 {
        return Err("Session format requires an upgrade. Resume it before changing its star.".into());
    }
    let current = parsed.header.get("starredPatchVersion").and_then(Value::as_u64) == Some(1) && parsed.header.get("starred").and_then(Value::as_bool) == Some(true);
    if current == starred {
        return Ok(());
    }
    let patch = format!("{}\n", json!({ "type": "header_patch", "patch": { "starred": starred } }));
    let append_only = header.get("starredPatchVersion").and_then(Value::as_u64) == Some(1);
    if append_only {
        let mut f = OpenOptions::new().append(true).open(path).map_err(|e| e.to_string())?;
        let lead = if content.ends_with('\n') { "" } else { "\n" };
        f.write_all(format!("{lead}{patch}").as_bytes()).and_then(|()| f.sync_all()).map_err(|e| e.to_string())?;
        return Ok(());
    }
    if let Some(h) = header.as_object_mut() {
        h.insert("starredPatchVersion".into(), json!(1));
        h.remove("starred");
    }
    let body = newline.map_or("", |i| &content[i + 1..]);
    let sep = if !body.is_empty() && !body.ends_with('\n') { "\n" } else { "" };
    let bytes = format!("{header}\n{body}{sep}{patch}");
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    {
        let mut f = private_file_options().write(true).create_new(true).open(&tmp).map_err(|e| e.to_string())?;
        f.write_all(bytes.as_bytes()).and_then(|()| f.sync_all()).map_err(|e| e.to_string())?;
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })
}

/// 목록이 헤더를 읽기 전에 아는 세션 파일의 겉모습(디렉터리 항목의 수정 시각·크기).
#[derive(Debug, Clone)]
pub struct SessionFile {
    pub path: PathBuf,
    pub modified: SystemTime,
    pub size: u64,
}

/// [`list`]와 같은 파일을 같은 순서로(수정 시각 내림차순, 같으면 경로 내림차순) 돌려주되 헤더는 열지 않는다.
/// 호출자가 파일마다 한 번만 열어 헤더와 앞부분을 함께 읽게 하려는 것이다(헤더가 올바른지는 호출자가 가른다).
pub fn list_files(paths: &Paths, cwd: &Path) -> Vec<SessionFile> {
    let mut all = list_files_dir(&paths.session_dir(cwd));
    for legacy in paths.legacy_session_dirs(cwd) {
        all.extend(list_files_dir(&legacy));
    }
    all.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| b.path.cmp(&a.path)));
    all
}

/// 한 폴더의 세션 파일(`*.jsonl`)과 그 수정 시각·크기. 순서는 정하지 않는다.
pub fn list_files_dir(dir: &Path) -> Vec<SessionFile> {
    let Ok(rd) = fs::read_dir(dir) else { return Vec::new() };
    let mut out = Vec::new();
    for ent in rd.flatten() {
        let path = ent.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(meta) = ent.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        out.push(SessionFile { path, modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), size: meta.len() });
    }
    out
}

/// 디렉터리의 `*.jsonl` 세션을 최근 수정순으로 나열한다. 헤더가 올바르지 않은 파일은 제외한다.
pub fn list_dir(dir: &Path) -> Vec<SessionInfo> {
    let Ok(rd) = fs::read_dir(dir) else { return Vec::new() };
    let mut files: Vec<(PathBuf, fs::Metadata)> = Vec::new();
    for ent in rd.flatten() {
        let path = ent.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(meta) = ent.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        files.push((path, meta));
    }
    let info_of = |(path, meta): &(PathBuf, fs::Metadata)| -> Option<SessionInfo> {
        let h = read_header_line(path)?;
        Some(SessionInfo {
            path: path.clone(),
            id: h.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
            cwd: h.get("cwd").and_then(Value::as_str).map(str::to_string),
            title: h.get("title").and_then(Value::as_str).map(str::to_string),
            timestamp: h.get("timestamp").and_then(Value::as_str).map(str::to_string),
            modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            size: meta.len(),
        })
    };
    // 헤더를 파일마다 열어 읽는 일이라 세션이 수천 개면 한 스레드로 수백 ms가 든다. 순서를 지키며 나눠 읽는다(최종 정렬이 순서를 정한다).
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get()).min(8);
    let mut out: Vec<SessionInfo> = if files.len() < 64 || workers < 2 {
        files.iter().filter_map(info_of).collect()
    } else {
        let chunk = files.len().div_ceil(workers);
        std::thread::scope(|scope| {
            let handles: Vec<_> = files.chunks(chunk).map(|part| scope.spawn(|| part.iter().filter_map(info_of).collect::<Vec<_>>())).collect();
            handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
        })
    };
    out.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| b.path.cmp(&a.path)));
    out
}

/// cwd의 세션 목록: 관리형 `v2-<digest>` 디렉터리와 레거시 인코딩 디렉터리(읽기 전용 후보)를 합쳐
/// 최근 수정순으로 돌려준다.
pub fn list(paths: &Paths, cwd: &Path) -> Vec<SessionInfo> {
    let mut all = list_dir(&paths.session_dir(cwd));
    for legacy in paths.legacy_session_dirs(cwd) {
        all.extend(list_dir(&legacy));
    }
    all.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| b.path.cmp(&a.path)));
    all
}

/// 세션이 있는 작업 폴더들 `(cwd, 마지막으로 고친 때)`. 세션 디렉터리마다 가장 최근에 고친 세션의 헤더에서 `cwd`를 읽는다.
/// 최근 것부터 돌려주고 같은 폴더는 한 번만 넣는다(관리형과 레거시 디렉터리가 같은 폴더를 가리킬 수 있다).
pub fn folders(paths: &Paths) -> Vec<(String, SystemTime)> {
    let Ok(rd) = fs::read_dir(paths.sessions_root()) else { return Vec::new() };
    let mut out: Vec<(String, SystemTime)> = Vec::new();
    for dir in rd.flatten() {
        let Ok(inner) = fs::read_dir(dir.path()) else { continue };
        let mut files: Vec<(SystemTime, PathBuf)> = inner
            .flatten()
            .filter(|ent| ent.path().extension().and_then(|e| e.to_str()) == Some("jsonl"))
            .filter_map(|ent| {
                let meta = ent.metadata().ok().filter(|m| m.is_file())?;
                Some((meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), ent.path()))
            })
            .collect();
        files.sort_by(|a, b| b.cmp(a));
        // 헤더가 깨진 파일은 건너뛰고 그다음으로 최근 것을 본다.
        let found = files.iter().find_map(|(modified, path)| {
            let header = read_header_line(path)?;
            Some((header.get("cwd")?.as_str()?.to_string(), *modified))
        });
        let Some((cwd, modified)) = found else { continue };
        match out.iter_mut().find(|(known, _)| *known == cwd) {
            Some(entry) => entry.1 = entry.1.max(modified),
            None => out.push((cwd, modified)),
        }
    }
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

/// 모든 작업 폴더의 세션(원본 `SessionManager.listAll`): 세션 루트 아래 디렉터리마다 `*.jsonl`을 모아 최근 수정순으로 돌려준다.
pub fn list_all(paths: &Paths) -> Vec<SessionInfo> {
    let Ok(rd) = fs::read_dir(paths.sessions_root()) else { return Vec::new() };
    let mut out: Vec<SessionInfo> = rd.flatten().filter(|d| d.path().is_dir()).flat_map(|d| list_dir(&d.path())).collect();
    out.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| b.path.cmp(&a.path)));
    out
}

/// 원본 `sessionMatchesResumeArg`: 인자(소문자)가 세션 id의 접두사이거나, 파일 이름(확장자 뺀 `<시각>_<id>`)의 접두사이거나,
/// 파일 이름의 마지막 `_` 뒤(id 부분)의 접두사이면 맞다.
fn session_matches_resume_arg(info: &SessionInfo, arg: &str) -> bool {
    let arg = arg.to_lowercase();
    if info.id.to_lowercase().starts_with(&arg) {
        return true;
    }
    let name = info.path.file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
    if name.starts_with(&arg) {
        return true;
    }
    name.rfind('_').is_some_and(|i| name[i + 1..].starts_with(&arg))
}

/// 원본 `pickResumableSession`: id가 정확히 같은 세션이 먼저, 없으면 목록 순서로 첫 접두사 일치.
pub fn pick_resumable<'a>(sessions: &'a [SessionInfo], arg: &str) -> Option<&'a SessionInfo> {
    sessions.iter().find(|s| s.id == arg).or_else(|| sessions.iter().find(|s| session_matches_resume_arg(s, arg)))
}

/// 원본 `resolveResumableSession`: 현재 작업 폴더(또는 `--session-dir`)의 세션에서 먼저 찾고, `--session-dir`이 없으면 모든 작업 폴더에서 찾는다.
/// 돌려주는 `bool`은 전역에서 찾았는지(`scope: "global"`).
pub fn resolve_resumable(paths: &Paths, cwd: &Path, session_dir: Option<&Path>, arg: &str) -> Option<(SessionInfo, bool)> {
    let local = match session_dir {
        Some(d) => list_dir(d),
        None => list(paths, cwd),
    };
    if let Some(found) = pick_resumable(&local, arg) {
        return Some((found.clone(), false));
    }
    if session_dir.is_some() {
        return None;
    }
    pick_resumable(&list_all(paths), arg).map(|found| (found.clone(), true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_core::message::{AssistantContent, AssistantMessage, StopReason, TextContent, ToolCall};

    #[test]
    fn bash_execution은_원본_글로_user_메시지가_되고_제외한_것은_빠진다() {
        let m = serde_json::json!({"role": "bashExecution", "command": "ls", "output": "a\nb", "exitCode": 2, "cancelled": false, "truncated": false, "timestamp": 5});
        let Some(Message::User(u)) = bash_execution_to_llm(&m, 9) else { panic!("user 메시지여야 합니다") };
        assert_eq!(u.timestamp, 5);
        assert_eq!(u.attribution.as_deref(), Some("user"));
        let UserContent::Blocks(b) = &u.content else { panic!("블록이어야 합니다") };
        let UserContentBlock::Text(t) = &b[0] else { panic!("글이어야 합니다") };
        assert!(t.text.contains("Ran `ls`\n```\na\nb\n```\n\nCommand exited with code 2"), "{}", t.text);
        let mut hidden = m.clone();
        hidden["excludeFromContext"] = serde_json::json!(true);
        assert!(bash_execution_to_llm(&hidden, 9).is_none());
        let cancelled = serde_json::json!({"role": "bashExecution", "command": "x", "output": "", "cancelled": true});
        let Some(Message::User(c)) = bash_execution_to_llm(&cancelled, 1) else { panic!() };
        let UserContent::Blocks(b) = &c.content else { panic!() };
        let UserContentBlock::Text(t) = &b[0] else { panic!() };
        assert!(t.text.contains("(no output)\n\n(command cancelled)"), "{}", t.text);
    }

    /// 계약 §2.4의 원본 JSONL 예시 줄.
    const HEADER: &str = r#"{"type":"session","version":5,"starredPatchVersion":1,"id":"0198a1b2-3c4d-7e5f-8a9b-0c1d2e3f4a5b","timestamp":"2026-05-31T12:34:56.789Z","cwd":"/work/proj"}"#;
    const MODEL_CHANGE: &str = r#"{"type":"model_change","id":"a1b2c3d4","parentId":null,"timestamp":"2026-05-31T12:34:56.800Z","model":"anthropic/claude-sonnet-4-5"}"#;
    const THINKING: &str = r#"{"type":"thinking_level_change","id":"b2c3d4e5","parentId":"a1b2c3d4","timestamp":"2026-05-31T12:34:56.801Z","thinkingLevel":"inherit"}"#;
    const USER: &str = r#"{"type":"message","id":"c3d4e5f6","parentId":"b2c3d4e5","timestamp":"2026-05-31T12:35:01.000Z","message":{"role":"user","content":"안녕","attribution":"user","timestamp":1780230901000}}"#;
    const ASSISTANT: &str = r#"{"type":"message","id":"d4e5f6a7","parentId":"c3d4e5f6","timestamp":"2026-05-31T12:35:05.000Z","message":{"role":"assistant","content":[{"type":"text","text":"안녕하세요"}],"api":"anthropic-messages","provider":"anthropic","model":"claude-sonnet-4-5","usage":{"input":10,"output":5,"cacheRead":0,"cacheWrite":0,"totalTokens":15},"stopReason":"stop","timestamp":1780230905000}}"#;
    const COMPACTION: &str = r#"{"type":"compaction","id":"e5f6a7b8","parentId":"d4e5f6a7","timestamp":"2026-05-31T13:00:00.000Z","summary":"요약본","shortSummary":"…","firstKeptEntryId":"c3d4e5f6","tokensBefore":180000}"#;
    const BRANCH_SUMMARY: &str = r#"{"type":"branch_summary","id":"f6a7b8c9","parentId":"b2c3d4e5","timestamp":"2026-05-31T13:10:00.000Z","fromId":"d4e5f6a7","summary":"갈라진 가지 요약"}"#;
    const CUSTOM_MESSAGE: &str = r#"{"type":"custom_message","id":"a7b8c9d0","parentId":"e5f6a7b8","timestamp":"2026-05-31T13:11:00.000Z","customType":"volatile-project-context","content":"휘발 컨텍스트","display":false,"attribution":"agent"}"#;
    const LABEL: &str = r#"{"type":"label","id":"b8c9d0e1","parentId":"a7b8c9d0","timestamp":"2026-05-31T13:12:00.000Z","targetId":"c3d4e5f6","label":"체크포인트"}"#;
    const HEADER_PATCH: &str = r#"{"type":"header_patch","patch":{"title":"제목","titleSource":"user"}}"#;

    fn write_session(dir: &Path, lines: &[&str]) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let p = dir.join("2026-05-31T12-34-56-789Z_0198a1b2-3c4d-7e5f-8a9b-0c1d2e3f4a5b.jsonl");
        fs::write(&p, format!("{}\n", lines.join("\n"))).unwrap();
        p
    }

    fn texts(ms: &[Message]) -> Vec<String> {
        ms.iter()
            .map(|m| match m {
                Message::User(u) => format!("user:{}", u.content.joined_text()),
                Message::Developer(d) => format!("developer:{}", d.content.joined_text()),
                Message::Assistant(a) => format!("assistant:{}", a.text()),
                Message::ToolResult(t) => format!("toolResult:{}", t.tool_call_id),
            })
            .collect()
    }

    fn assistant_msg(text: &str) -> Message {
        let mut a = AssistantMessage::empty("anthropic-messages", "anthropic", "claude-sonnet-4-5");
        a.content = vec![AssistantContent::Text(TextContent { text: text.into(), text_signature: None })];
        a.timestamp = 1;
        Message::Assistant(a)
    }

    #[test]
    fn 압축으로_요약된_구간의_큰_본문만_블롭으로_덜어_내고_두_번째는_하지_않는다() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = dir.path().join("blobs");
        let mut s = SessionManager::create_in(dir.path(), dir.path());
        let big = "가".repeat(2000);
        // 글 내용(문자열)은 덜어 내지 않고 블록 배열만 덜어 낸다(원본 `#coldSpillClone`).
        s.append_message(&Message::User(gjc_core::UserMessage { provider_payload: None, content: gjc_core::UserContent::Blocks(vec![gjc_core::UserContentBlock::text(big)]), synthetic: None, custom: None, attribution: None, timestamp: 1 })).unwrap();
        s.append_message(&Message::user_text("가".repeat(2000))).unwrap();
        s.append_message(&assistant_msg("짧은 답")).unwrap();
        let kept = s.append_message(&Message::user_text("남길 질문")).unwrap();
        s.append_message(&assistant_msg(&"나".repeat(2000))).unwrap();
        let input = CompactionInput { summary: "요약".into(), short_summary: None, first_kept_entry_id: kept.clone(), tokens_before: 10, details: None, from_extension: false, preserve_data: None };
        let compaction = s.append_compaction(input).unwrap();
        s.flush().unwrap();
        assert!(s.evict_compacted_content("없는-엔트리", &compaction, &blobs).is_err(), "없는 엔트리는 오류");
        let n = s.evict_compacted_content(&kept, &compaction, &blobs).unwrap();
        assert_eq!(n, 1, "요약된 구간의 큰 본문이 있는 엔트리는 첫 사용자 메시지뿐이다");
        let text = fs::read_to_string(s.file()).unwrap();
        assert!(text.contains(crate::evict::COLD_SPILL_NOTICE) && text.contains("\"evictedContent\""));
        assert!(text.contains("남길 질문") && text.contains(&"나".repeat(2000)), "남긴 구간은 그대로");
        assert_eq!(fs::read_dir(&blobs).unwrap().count(), 1, "블롭 한 개");
        assert_eq!(s.evict_compacted_content(&kept, &compaction, &blobs).unwrap(), 0, "이미 덜어 낸 엔트리는 다시 하지 않는다");
    }

    #[test]
    fn latest_compaction_timestamp_follows_current_branch() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = SessionManager::create_in(dir.path(), dir.path());
        let first = s.append_message(&Message::user_text("처음")).unwrap();
        assert_eq!(s.latest_compaction_timestamp_ms(), 0, "압축이 없으면 0");
        let kept = s.append_message(&Message::user_text("남길 질문")).unwrap();
        let input = CompactionInput { summary: "요약1".into(), short_summary: None, first_kept_entry_id: kept.clone(), tokens_before: 10, details: None, from_extension: false, preserve_data: None };
        let c1 = s.append_compaction(input).unwrap();
        s.append_message(&Message::user_text("다음")).unwrap();
        let input = CompactionInput { summary: "요약2".into(), short_summary: None, first_kept_entry_id: kept.clone(), tokens_before: 10, details: None, from_extension: false, preserve_data: None };
        let c2 = s.append_compaction(input).unwrap();
        s.append_message(&Message::user_text("그 뒤")).unwrap();
        let ts = |s: &SessionManager, id: &str| iso_to_ms(s.entry(id).unwrap().timestamp().unwrap());
        assert_eq!(s.latest_compaction_timestamp_ms(), ts(&s, &c2), "경로의 마지막 압축");
        s.branch(&c1).unwrap();
        assert_eq!(s.latest_compaction_timestamp_ms(), ts(&s, &c1), "잎이 첫 압축이면 그것");
        s.branch(&first).unwrap();
        assert_eq!(s.latest_compaction_timestamp_ms(), 0, "압축 앞 가지에는 없다");
    }

    #[test]
    fn 이어받을_기본_모델은_체인이_있으면_체인이고_없으면_마지막_기본_모델이다() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = SessionManager::create_in(dir.path(), dir.path());
        assert!(s.saved_default_models().is_empty(), "빈 세션에는 후보가 없어야 한다");
        assert_eq!(s.saved_thinking_level(), None, "thinking 엔트리가 없으면 None이어야 한다");
        s.append_model_change("openai/gpt-5", None).unwrap();
        s.append_thinking_level_change(Some("inherit")).unwrap();
        s.append_model_change("openai/gpt-5", Some("smol")).unwrap();
        assert_eq!(s.saved_default_models(), vec!["openai/gpt-5".to_string()], "role 없는 model_change는 기본 모델이다");
        assert_eq!(s.saved_thinking_level().as_deref(), Some("inherit"));
        s.append_raw_entry("configured_model_chain", vec![("role", json!("default")), ("entries", json!(["a/x", "b/y"])), ("cleared", json!(false))]).unwrap();
        s.append_raw_entry("configured_model_chain", vec![("role", json!("smol")), ("entries", json!(["c/z"]))]).unwrap();
        assert_eq!(s.saved_default_models(), vec!["a/x".to_string(), "b/y".to_string()], "기본 role의 체인이 먼저다");
        s.append_raw_entry("configured_model_chain", vec![("role", json!("default")), ("entries", json!([])), ("cleared", json!(true))]).unwrap();
        assert_eq!(s.saved_default_models(), vec!["openai/gpt-5".to_string()], "지워진 체인 뒤에는 기본 모델로 돌아간다");
        s.append_thinking_level_change(Some("high")).unwrap();
        assert_eq!(s.saved_thinking_level().as_deref(), Some("high"));
    }

    #[test]
    fn 원본_예시로_leaf_경로와_상태를_복원한다() {
        let tmp = tempfile::tempdir().unwrap();
        let f = write_session(tmp.path(), &[HEADER, MODEL_CHANGE, THINKING, USER, ASSISTANT, HEADER_PATCH]);
        let s = SessionManager::open(&f).unwrap();
        assert_eq!(s.session_id(), "0198a1b2-3c4d-7e5f-8a9b-0c1d2e3f4a5b");
        assert_eq!(s.title(), Some("제목"), "header_patch는 헤더에 적용된다");
        assert_eq!(s.header()["titleSource"], "user");
        assert_eq!(s.leaf_id(), Some("d4e5f6a7"));
        assert_eq!(s.skipped_lines(), 0);
        let ctx = s.context();
        assert_eq!(ctx.thinking_level, "inherit");
        assert_eq!(ctx.models["default"], "anthropic/claude-sonnet-4-5");
        assert_eq!(texts(&ctx.messages), ["user:안녕", "assistant:안녕하세요"]);
        // usage.cost가 없는 원본 예시도 복원된다.
        let Message::Assistant(a) = &ctx.messages[1] else { panic!("assistant가 아님") };
        assert_eq!(a.usage.total_tokens, 15);
        assert_eq!(a.stop_reason, StopReason::Stop);
        let Message::User(u) = &ctx.messages[0] else { panic!("user가 아님") };
        assert_eq!(u.attribution.as_deref(), Some("user"));
    }

    #[test]
    fn compaction은_요약과_보존_구간과_이후_엔트리를_낸다() {
        let tmp = tempfile::tempdir().unwrap();
        // 경로: model → thinking → user(c3) → assistant(d4) → compaction(e5, firstKept=c3) → custom_message(a7) → label(b8)
        let f = write_session(tmp.path(), &[HEADER, MODEL_CHANGE, THINKING, USER, ASSISTANT, COMPACTION, CUSTOM_MESSAGE, LABEL]);
        let s = SessionManager::open(&f).unwrap();
        assert_eq!(s.leaf_id(), Some("b8c9d0e1"));
        let ms = s.messages();
        let t = texts(&ms);
        assert_eq!(t.len(), 4, "{t:?}");
        assert!(t[0].contains("<summary>\n<untrusted-content>\n요약본\n</untrusted-content>\n</summary>"), "{}", t[0]);
        assert_eq!(&t[1..], ["user:안녕", "assistant:안녕하세요", "user:휘발 컨텍스트"]);
        let Message::User(u) = &ms[0] else { panic!("user가 아님") };
        assert_eq!(u.attribution.as_deref(), Some("agent"));
    }

    #[test]
    fn display_items는_압축_구간을_context와_같이_고르되_원래_모양을_남긴다() {
        let tmp = tempfile::tempdir().unwrap();
        // 압축 뒤에 사용자 `!` bash 실행 기록(LLM에는 `Ran ...` 사용자 글로 가는 것)과 `!!`(컨텍스트 제외)를 붙인다.
        let bash = r#"{"type":"message","id":"c9d0e1f2","parentId":"b8c9d0e1","timestamp":"2026-05-31T13:13:00.000Z","message":{"role":"bashExecution","command":"seq 1 3","output":"1\n2\n3","exitCode":0,"cancelled":false,"truncated":false,"timestamp":1780233180000}}"#;
        let hidden = r#"{"type":"message","id":"d0e1f2a3","parentId":"c9d0e1f2","timestamp":"2026-05-31T13:14:00.000Z","message":{"role":"bashExecution","command":"echo x","output":"x","exitCode":3,"cancelled":false,"truncated":false,"excludeFromContext":true,"timestamp":1780233240000}}"#;
        let f = write_session(tmp.path(), &[HEADER, MODEL_CHANGE, THINKING, USER, ASSISTANT, COMPACTION, CUSTOM_MESSAGE, LABEL, bash, hidden]);
        let s = SessionManager::open(&f).unwrap();
        let items = s.display_items();
        let kinds: Vec<String> = items
            .iter()
            .map(|i| match i {
                DisplayItem::Message { message: m, .. } => format!("msg:{}", m.role()),
                DisplayItem::BashExecution(v) => format!("bash:{}", v["command"].as_str().unwrap()),
                DisplayItem::Custom { custom_type, display, .. } => format!("custom:{custom_type}:{display}"),
                DisplayItem::CompactionSummary { summary, short_summary, tokens_before } => format!("compaction:{summary}:{short_summary:?}:{tokens_before}"),
                DisplayItem::BranchSummary { summary } => format!("branch:{summary}"),
            })
            .collect();
        assert_eq!(kinds, [
            "compaction:요약본:Some(\"…\"):180000",
            "msg:user",
            "msg:assistant",
            "custom:volatile-project-context:false",
            "bash:seq 1 3",
            "bash:echo x",
        ]);
        // LLM 쪽은 `!!`를 빼고 `!`를 사용자 글로 바꾼다(같은 엔트리 고르기).
        let t = texts(&s.messages());
        assert_eq!(t.len(), 5, "{t:?}");
        assert!(t[4].starts_with("user:") && t[4].contains("Ran `seq 1 3`"), "{}", t[4]);
    }

    #[test]
    fn 분기_트리에서는_leaf_경로만_복원하고_branch_summary를_포함한다() {
        let tmp = tempfile::tempdir().unwrap();
        // d4(assistant)와 f6(branch_summary)은 모두 b2/c3 계열에서 갈라진 형제다.
        let f = write_session(tmp.path(), &[HEADER, MODEL_CHANGE, THINKING, USER, ASSISTANT, BRANCH_SUMMARY]);
        let mut s = SessionManager::open(&f).unwrap();
        assert_eq!(s.leaf_id(), Some("f6a7b8c9"));
        let t = texts(&s.messages());
        assert_eq!(t.len(), 1, "{t:?}");
        assert!(t[0].contains("갈라진 가지 요약"), "{}", t[0]);
        s.branch("d4e5f6a7").unwrap();
        assert_eq!(texts(&s.messages()), ["user:안녕", "assistant:안녕하세요"]);
        assert!(s.branch("zzzzzzzz").is_err());
    }

    #[test]
    fn 모르는_엔트리와_필드를_보존하고_손상된_줄은_건너뛴다() {
        let tmp = tempfile::tempdir().unwrap();
        let unknown = r#"{"type":"future_thing","id":"99999999","parentId":"d4e5f6a7","timestamp":"2026-05-31T14:00:00.000Z","extra":{"k":[1,2]}}"#;
        let f = write_session(tmp.path(), &[HEADER, MODEL_CHANGE, "{깨진 줄", USER, unknown, r#"{"type":"message"}"#]);
        let mut s = SessionManager::open(&f).unwrap();
        assert_eq!(s.skipped_lines(), 2);
        let e = s.entry("99999999").unwrap().clone();
        assert_eq!(e.kind, "future_thing");
        assert_eq!(e.field("extra").unwrap()["k"][1], 2);
        // 추가 후에도 기존 줄이 그대로 남는다(append 전용).
        s.append_model_change("openai/gpt-5", Some("smol")).unwrap();
        let text = fs::read_to_string(&f).unwrap();
        assert!(text.contains(unknown));
        assert!(text.contains("{깨진 줄"));
        let r = SessionManager::open(&f).unwrap();
        assert_eq!(r.entry("99999999").unwrap().raw, e.raw);
        assert_eq!(r.context().models["smol"], "openai/gpt-5");
    }

    #[test]
    fn 잘린_마지막_줄_뒤에_이어_써도_새_줄이_온전하다() {
        let tmp = tempfile::tempdir().unwrap();
        let f = write_session(tmp.path(), &[HEADER, MODEL_CHANGE, USER]);
        // 개행 없이 잘린 줄을 덧붙인다.
        let mut bytes = fs::read(&f).unwrap();
        bytes.extend_from_slice(br#"{"type":"message","id":"dead"#);
        fs::write(&f, bytes).unwrap();
        let mut s = SessionManager::open(&f).unwrap();
        assert_eq!(s.skipped_lines(), 1);
        assert_eq!(s.leaf_id(), Some("c3d4e5f6"));
        s.append_message(&Message::user_text("다음")).unwrap();
        let r = SessionManager::open(&f).unwrap();
        assert_eq!(r.skipped_lines(), 1, "잘린 줄은 그대로 한 줄로 남는다");
        assert_eq!(texts(&r.messages()), ["user:안녕", "user:다음"]);
    }

    #[test]
    fn 미래_버전과_헤더_없음은_오류다() {
        let tmp = tempfile::tempdir().unwrap();
        let f = write_session(tmp.path(), &[&HEADER.replace("\"version\":5", "\"version\":6")]);
        let e = SessionManager::open(&f).unwrap_err().to_string();
        assert!(e.contains("Unsupported session version: 6"), "{e}");
        let g = write_session(&tmp.path().join("b"), &[MODEL_CHANGE]);
        assert!(SessionManager::open(&g).is_err());
    }

    #[test]
    fn 쓰고_다시_열면_같은_메시지가_복원되고_첫_assistant_전에는_파일이_없다() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_agent_dir(tmp.path().join(".gjc").join("agent"));
        let cwd = tmp.path().join("proj");
        fs::create_dir_all(&cwd).unwrap();
        let mut s = SessionManager::create(&paths, &cwd);
        s.append_model_change("anthropic/claude-sonnet-4-5", None).unwrap();
        s.append_message(&Message::user_text("질문")).unwrap();
        assert!(!s.file().exists(), "assistant 전에는 디스크에 쓰지 않는다");
        s.append_message(&assistant_msg("답")).unwrap();
        assert!(s.file().exists());
        s.append_message(&Message::user_text("추가 질문")).unwrap();
        s.set_title("제목", "user").unwrap();
        let dir = s.file().parent().unwrap().to_path_buf();
        assert!(dir.join(paths::MANAGED_SCOPE_BINDING_FILE).exists());
        let r = SessionManager::open(s.file()).unwrap();
        assert_eq!(r.session_id(), s.session_id());
        assert_eq!(r.title(), Some("제목"));
        assert_eq!(r.messages(), s.messages());
        assert_eq!(texts(&r.messages()), ["user:질문", "assistant:답", "user:추가 질문"]);
        // 모든 줄이 개행으로 끝나고 한 줄 JSON이다.
        let raw = fs::read_to_string(s.file()).unwrap();
        assert!(raw.ends_with('\n'));
        assert_eq!(raw.lines().count(), 7);
        // 별 표시 패치 판 헤더의 제목 패치 앞에는 별 표시 상태가 먼저 적힌다(원본 `#appendHeaderPatch`).
        let patches: Vec<&str> = raw.lines().filter(|l| l.contains("header_patch")).collect();
        assert_eq!(patches, [r#"{"type":"header_patch","patch":{"starred":false}}"#, r#"{"type":"header_patch","patch":{"title":"제목","titleSource":"user"}}"#]);
        // 목록과 continue_recent가 같은 세션을 가리킨다.
        let infos = list(&paths, &cwd);
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].id, s.session_id());
        let c = SessionManager::continue_recent(&paths, &cwd).unwrap();
        assert_eq!(c.file(), s.file());
    }

    #[test]
    fn entry_patch는_v4_이상에서_메시지를_교체한다() {
        let tmp = tempfile::tempdir().unwrap();
        let patch = r#"{"type":"entry_patch","entryId":"c3d4e5f6","patch":{"message":{"role":"user","content":"패치됨","timestamp":1}}}"#;
        let f = write_session(tmp.path(), &[HEADER, USER, patch]);
        let s = SessionManager::open(&f).unwrap();
        // USER의 parentId가 없는 b2c3d4e5이므로 leaf는 c3d4e5f6, 경로는 그 한 건뿐이다.
        assert_eq!(texts(&s.messages()), ["user:패치됨"]);
    }

    #[test]
    fn 결과_없는_tool_call은_합성_결과가_붙는다() {
        let mut a = AssistantMessage::empty("anthropic-messages", "anthropic", "m");
        a.content = vec![AssistantContent::ToolCall(ToolCall {
            id: "call_1".into(),
            name: "read".into(),
            arguments: json!({}),
            ..Default::default()
        })];
        let msgs = reconcile_trailing_tool_calls(vec![Message::user_text("x"), Message::Assistant(a.clone())]);
        assert_eq!(msgs.len(), 3);
        let Message::ToolResult(t) = &msgs[2] else { panic!("toolResult가 아님") };
        assert_eq!(t.tool_call_id, "call_1");
        assert_eq!(t.content[0], UserContentBlock::text(SYNTHESIZED_TOOL_RESULT_TEXT));
        assert!(can_continue_persisted_history(&msgs));
        assert!(!can_continue_persisted_history(&[Message::Assistant(a)]));
    }

    #[test]
    fn 선할당_id_형식을_검사한다() {
        assert!(is_valid_preallocated_session_id("abc._-9"));
        assert!(!is_valid_preallocated_session_id(""));
        assert!(!is_valid_preallocated_session_id("a/b"));
        assert!(!is_valid_preallocated_session_id(&"a".repeat(129)));
    }

    #[test]
    fn 세션이_있는_폴더를_최근_것부터_한_번씩_나열한다() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_agent_dir(tmp.path().join(".gjc").join("agent"));
        assert!(folders(&paths).is_empty(), "세션 저장소가 없으면 빈 목록");
        let root = paths.sessions_root();
        let put = |dir: &str, file: &str, content: &str, age_secs: u64| {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            let path = root.join(dir).join(file);
            std::fs::write(&path, content).unwrap();
            let when = SystemTime::now() - std::time::Duration::from_secs(age_secs);
            File::options().write(true).open(&path).unwrap().set_modified(when).unwrap();
        };
        let header = |cwd: &str| format!("{{\"type\":\"session\",\"version\":5,\"id\":\"s\",\"cwd\":\"{cwd}\"}}\n");
        put("v2-aaa", "old.jsonl", &header("/work/a"), 500);
        put("v2-aaa", "new.jsonl", "깨진 헤더\n", 10);
        put("v2-bbb", "one.jsonl", &header("/work/b"), 100);
        // 같은 폴더를 가리키는 레거시 디렉터리: 더 최근 시각으로 합친다.
        put("--work-b--", "legacy.jsonl", &header("/work/b"), 50);
        put("v2-ccc", "notes.txt", &header("/work/c"), 1);
        put("v2-ddd", "nocwd.jsonl", "{\"type\":\"session\",\"id\":\"s\"}\n", 1);
        let found = folders(&paths);
        let names: Vec<&str> = found.iter().map(|(cwd, _)| cwd.as_str()).collect();
        assert_eq!(names, ["/work/b", "/work/a"], "헤더가 깨진 최근 파일은 건너뛰고, jsonl이 아니거나 cwd가 없는 것은 뺀다");
        let age = |i: usize| SystemTime::now().duration_since(found[i].1).unwrap().as_secs();
        assert!((45..=60).contains(&age(0)), "같은 폴더는 더 최근 시각을 쓴다: {}", age(0));
        assert!((495..=510).contains(&age(1)), "헤더를 읽은 파일의 시각을 쓴다: {}", age(1));
    }

    #[test]
    fn 큰_이미지는_블롭으로_옮겨_적고_다시_열면_되살린다() {
        use base64::Engine;
        let dir = tempfile::tempdir().unwrap();
        let blobs = dir.path().join("blobs");
        let bytes: Vec<u8> = (0..3000u32).map(|i| (i * 7 % 251) as u8).collect();
        let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let small = base64::engine::general_purpose::STANDARD.encode([1u8, 2, 3]);
        let mut s = SessionManager::create_in(dir.path(), dir.path());
        s.set_blobs_dir(blobs.clone());
        let user: Message = serde_json::from_value(json!({"role": "user", "content": [{"type": "text", "text": "그림"}, {"type": "image", "data": data, "mimeType": "image/png"}, {"type": "image", "data": small, "mimeType": "image/png"}], "attribution": "user", "timestamp": 1})).unwrap();
        s.append_message(&user).unwrap();
        let assistant: Message = serde_json::from_value(json!({"role": "assistant", "content": [{"type": "text", "text": "응"}], "api": "x", "provider": "p", "model": "m", "usage": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0, "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}}, "stopReason": "stop", "timestamp": 2})).unwrap();
        s.append_message(&assistant).unwrap();
        let file = s.file().to_path_buf();
        let text = fs::read_to_string(&file).unwrap();
        let hash: String = crate::paths::sha256(&bytes).iter().map(|b| format!("{b:02x}")).collect();
        assert!(text.contains(&format!("blob:sha256:{hash}")) && !text.contains(&data), "큰 이미지는 참조로 적힌다");
        assert!(text.contains(&small), "1024자보다 짧은 이미지는 그대로 적힌다");
        assert_eq!(fs::read(blobs.join(&hash)).unwrap(), bytes, "블롭 내용은 디코드한 바이트");
        assert_eq!(s.messages().len(), 2, "메모리 쪽은 그대로 base64");
        let mut reopened = SessionManager::open(&file).unwrap();
        reopened.set_blobs_dir(blobs);
        let again = serde_json::to_value(&reopened.messages()[0]).unwrap();
        assert_eq!(again["content"][1]["data"], json!(data), "다시 열면 base64로 되살아난다");
    }

    #[test]
    fn fork은_새_id의_파일에_엔트리를_그대로_옮기고_부모와_제목을_적는다() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_agent_dir(tmp.path().join(".gjc").join("agent"));
        let cwd = tmp.path().join("work");
        fs::create_dir_all(&cwd).unwrap();
        let f = write_session(&paths.session_dir(&cwd), &[HEADER, MODEL_CHANGE, THINKING, USER, ASSISTANT, HEADER_PATCH]);
        let source = SessionManager::open(&f).unwrap();
        let fork = SessionManager::fork_from(&paths, &cwd, &source).unwrap();
        assert_ne!(fork.session_id(), source.session_id(), "새 id여야 합니다");
        assert_eq!(fork.header()["parentSession"], source.session_id());
        assert_eq!((fork.title(), fork.header()["titleSource"].as_str()), (Some("제목"), Some("user")), "제목을 이어받아야 합니다");
        assert_eq!(fork.cwd(), Some(cwd.to_string_lossy().as_ref()));
        assert_eq!(fork.leaf_id(), source.leaf_id(), "엔트리 id와 leaf가 그대로여야 합니다");
        assert!(fork.file().exists() && fork.file() != source.file(), "만든 즉시 새 파일에 써야 합니다");
        let reopened = SessionManager::open(fork.file()).unwrap();
        assert_eq!(reopened.entries().len(), source.entries().len());
        assert_eq!(texts(&reopened.messages()), texts(&source.messages()));
        assert!(fs::read_to_string(source.file()).unwrap().contains("\"header_patch\""), "원본 파일은 건드리지 않습니다");
        // 제목 없는 원본은 제목 칸 없이 만든다.
        let untitled = write_session(&paths.session_dir(&cwd).join("sub"), &[HEADER, MODEL_CHANGE]);
        let fork2 = SessionManager::fork_from(&paths, &cwd, &SessionManager::open(&untitled).unwrap()).unwrap();
        assert!(fork2.header().get("title").is_none() && fork2.header().get("titleSource").is_none());
    }
    /// 앞 4KiB를 넘는 파일: 헤더와 본문 뒤에 `header_patch`를 붙여 만든다.
    fn 큰_세션(dir: &Path, header: &str, patches: &[&str]) -> PathBuf {
        let path = dir.join("s.jsonl");
        let mut text = format!("{header}\n");
        text.push_str(&format!("{{\"type\":\"message\",\"id\":\"a\",\"parentId\":null,\"message\":{{\"role\":\"user\",\"content\":\"{}\"}}}}\n", "x".repeat(5000)));
        for p in patches {
            text.push_str(p);
            text.push('\n');
        }
        fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn 목록_덮어쓰기는_꼬리의_가장_나중_패치를_읽고_별은_버전1일_때만_본다() {
        let dir = tempfile::tempdir().unwrap();
        let header = r#"{"type":"session","version":5,"starredPatchVersion":1,"id":"i","timestamp":"t","cwd":"/a"}"#;
        let path = 큰_세션(
            dir.path(),
            header,
            &[
                r#"{"type":"header_patch","patch":{"title":"처음","titleSource":"auto"}}"#,
                r#"{"type":"header_patch","patch":{"starred":true}}"#,
                r#"{"type":"header_patch","patch":{"title":"나중","titleSource":"user"}}"#,
            ],
        );
        let overlay = list_header_overlay(&path, &serde_json::from_str(header).unwrap());
        assert_eq!(overlay, ListHeaderOverlay { cwd: None, title: Some("나중".into()), starred: Some(true) });
        let old = r#"{"type":"session","version":5,"id":"i","timestamp":"t","cwd":"/a"}"#;
        let path = 큰_세션(dir.path(), old, &[r#"{"type":"header_patch","patch":{"starred":true}}"#]);
        assert_eq!(list_header_overlay(&path, &serde_json::from_str(old).unwrap()).starred, None, "버전 1 헤더가 아니면 별 패치는 무시");
    }

    #[test]
    fn 디스크_별_표시는_버전1이면_덧붙이고_아니면_헤더를_올려_다시_쓴다() {
        let dir = tempfile::tempdir().unwrap();
        let header = r#"{"type":"session","version":5,"starredPatchVersion":1,"id":"i","timestamp":"t","cwd":"/a"}"#;
        let path = 큰_세션(dir.path(), header, &[]);
        set_session_starred_on_disk(&path, "i", true).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(header), "헤더는 그대로");
        assert!(text.ends_with("{\"type\":\"header_patch\",\"patch\":{\"starred\":true}}\n"));
        let before = fs::read(&path).unwrap();
        set_session_starred_on_disk(&path, "i", true).unwrap();
        assert_eq!(fs::read(&path).unwrap(), before, "이미 그 상태면 쓰지 않는다");
        assert!(set_session_starred_on_disk(&path, "다른", false).is_err(), "id가 다르면 거절");

        let old = r#"{"type":"session","version":5,"starred":true,"id":"i","timestamp":"t","cwd":"/a"}"#;
        let path = 큰_세션(dir.path(), old, &[]);
        set_session_starred_on_disk(&path, "i", true).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let first: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(first["starredPatchVersion"], 1);
        assert!(first.get("starred").is_none(), "원본은 헤더의 starred를 지우고 패치로 옮긴다");
        assert!(text.ends_with("{\"type\":\"header_patch\",\"patch\":{\"starred\":true}}\n"));
    }

    #[test]
    fn 열린_세션의_별_표시는_디스크에_있을_때만_패치를_적는다() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_agent_dir(tmp.path().join(".gjc").join("agent"));
        let mut s = SessionManager::create(&paths, tmp.path());
        assert!(s.set_starred(true).unwrap());
        assert_eq!(s.header()["starred"], true, "아직 파일이 없으면 헤더에만");
        assert!(!s.set_starred(true).unwrap(), "이미 별");
        s.flush().unwrap();
        assert!(s.set_starred(false).unwrap());
        let raw = fs::read_to_string(s.file()).unwrap();
        assert!(raw.lines().last().unwrap().contains("\"starred\":false"));
        let n = raw.lines().count();
        assert!(!s.set_starred(false).unwrap());
        assert_eq!(fs::read_to_string(s.file()).unwrap().lines().count(), n, "같은 상태는 쓰지 않는다");
    }

    #[test]
    fn 옛_버전_세션은_옮겨_읽고_다음_쓰기에_전체를_다시_쓴다() {
        let tmp = tempfile::tempdir().unwrap();
        let v1 = [
            r#"{"type":"session","id":"s1","timestamp":"2026-05-31T12:34:56.789Z","cwd":"/a"}"#,
            r#"{"type":"message","timestamp":"t","message":{"role":"user","content":"하나","timestamp":1}}"#,
            r#"{"type":"message","timestamp":"t","message":{"role":"hookMessage","customType":"n","content":"훅","display":true,"timestamp":2}}"#,
            r#"{"type":"compaction","timestamp":"t","summary":"요약","firstKeptEntryIndex":2,"tokensBefore":5}"#,
        ];
        let path = write_session(tmp.path(), &v1);
        let mut s = SessionManager::open(&path).unwrap();
        assert_eq!(s.header()["version"], 5);
        let entries = s.entries();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].parent_id, None);
        assert_eq!(entries[1].parent_id.as_deref(), Some(entries[0].id.as_str()));
        assert_eq!(entries[2].parent_id.as_deref(), Some(entries[1].id.as_str()));
        assert_eq!(entries[2].field("firstKeptEntryId").and_then(Value::as_str), Some(entries[1].id.as_str()));
        assert!(entries[2].field("firstKeptEntryIndex").is_none());
        assert_eq!(entries[1].raw["message"]["role"], "custom", "v2→v3: hookMessage는 custom");
        // 읽기만 해서는 파일을 건드리지 않는다.
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 4);
        s.append_raw_entry("label", vec![("targetId", json!(entries[0].id.clone())), ("label", json!("x"))]).unwrap();
        let rewritten: Vec<Value> = fs::read_to_string(&path).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(rewritten.len(), 5);
        assert_eq!(rewritten[0]["version"], 5);
        assert!(rewritten[1..].iter().all(|r| r["id"].is_string()), "옮긴 엔트리가 모두 id를 가진다");
    }

    #[test]
    fn 분기_세션의_잎은_파일의_마지막_엔트리이고_부모_사슬만_맥락이_된다() {
        let tmp = tempfile::tempdir().unwrap();
        let side = r#"{"type":"message","id":"0b0b0b0b","parentId":"c3d4e5f6","timestamp":"t","message":{"role":"user","content":"가지","attribution":"user","timestamp":9}}"#;
        let path = write_session(tmp.path(), &[HEADER, MODEL_CHANGE, THINKING, USER, ASSISTANT, side]);
        let s = SessionManager::open(&path).unwrap();
        assert_eq!(s.leaf_id(), Some("0b0b0b0b"));
        assert_eq!(texts(&s.messages()), vec!["user:안녕".to_string(), "user:가지".to_string()]);
    }

    #[test]
    fn 이어받을_세션_선택은_id_정확_일치가_먼저이고_파일_이름_접두사도_된다() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("v2-x");
        fs::create_dir_all(&dir).unwrap();
        let mk = |name: &str, id: &str| {
            let p = dir.join(name);
            fs::write(&p, format!("{{\"type\":\"session\",\"version\":5,\"id\":\"{id}\",\"timestamp\":\"t\",\"cwd\":\"/a\"}}\n")).unwrap();
        };
        mk("2026-01-01T00-00-00-000Z_aaaa1111.jsonl", "aaaa1111");
        mk("2026-02-01T00-00-00-000Z_aaaa2222.jsonl", "aaaa2222");
        let list = list_dir(&dir);
        assert_eq!(pick_resumable(&list, "aaaa2222").unwrap().id, "aaaa2222");
        assert!(pick_resumable(&list, "aaaa").is_some(), "접두사는 목록 순서로 첫 일치");
        assert_eq!(pick_resumable(&list, "2026-02").unwrap().id, "aaaa2222", "파일 이름 접두사");
        assert_eq!(pick_resumable(&list, "AAAA2").unwrap().id, "aaaa2222", "대소문자 무시");
        assert!(pick_resumable(&list, "zzzz").is_none());
    }

    #[test]
    fn context_clear_starts_fresh_root_preserves_history_and_bumps_branch_generation() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = SessionManager::create_in(dir.path(), dir.path());
        assert_eq!(s.branch_generation(), 0);
        let u1 = s.append_message(&Message::user_text("before")).unwrap();
        assert_eq!(s.branch_generation(), 0, "ordinary child append does not bump branch_generation");
        s.append_custom("modelProfileOwnership", Some(json!({"profile": "work"}))).unwrap();
        let a1 = s.append_message(&assistant_msg("reply")).unwrap();
        assert_eq!(s.branch_generation(), 0);

        let clear_id = s.append_context_clear_entry(Some(json!({"reason": "user"}))).unwrap();
        assert_eq!(s.branch_generation(), 1);
        assert_eq!(s.entry(&clear_id).unwrap().parent_id, None);
        assert_eq!(s.entry(&clear_id).unwrap().field("customType").and_then(Value::as_str), Some("context_clear"));
        // Active branch starts after context_clear, so prior messages are no longer in LLM context.
        assert!(s.messages().is_empty());
        // History remains intact in entries!
        assert!(s.entry(&u1).is_some() && s.entry(&a1).is_some());
        // modelProfileOwnership marker was preserved onto the fresh branch!
        let branch_custom_types: Vec<_> = s
            .get_branch(None)
            .into_iter()
            .filter_map(|e| e.field("customType").and_then(Value::as_str))
            .collect();
        assert_eq!(branch_custom_types, vec!["context_clear", "modelProfileOwnership"]);
    }

    #[test]
    fn read_only_snapshot_refuses_all_mutations_and_supports_bounded_streaming() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_session(dir.path(), &[HEADER, MODEL_CHANGE, THINKING, USER, ASSISTANT, HEADER_PATCH]);

        // Eager snapshot
        let mut eager = SessionManager::open_read_only_snapshot(&path).unwrap();
        assert!(eager.is_read_only_snapshot());
        assert!(!eager.is_bounded_read_only_snapshot());
        assert!(matches!(eager.append_message(&Message::user_text("x")), Err(SessionError::ReadOnlySnapshot)));
        assert!(matches!(eager.set_title("t", "user"), Err(SessionError::ReadOnlySnapshot)));
        assert!(matches!(eager.set_starred(true), Err(SessionError::ReadOnlySnapshot)));
        assert!(matches!(eager.flush(), Err(SessionError::ReadOnlySnapshot)));
        assert!(matches!(eager.append_context_clear_entry(None), Err(SessionError::ReadOnlySnapshot)));
        assert!(matches!(eager.branch("c3d4e5f6"), Err(SessionError::ReadOnlySnapshot)));

        let mut eager_ids = Vec::new();
        eager.visit_entries_for_export(|e| eager_ids.push(e.id.clone())).unwrap();
        assert_eq!(eager_ids, vec!["a1b2c3d4", "b2c3d4e5", "c3d4e5f6", "d4e5f6a7"]);

        // Bounded streaming snapshot (using small eager_cap to exercise >128MiB path)
        let bounded = SessionManager::open_read_only_snapshot_with_eager_cap(&path, 16).unwrap();
        assert!(bounded.is_read_only_snapshot());
        assert!(bounded.is_bounded_read_only_snapshot());
        let mut bounded_ids = Vec::new();
        bounded.visit_entries_for_export(|e| bounded_ids.push(e.id.clone())).unwrap();
        assert_eq!(bounded_ids, eager_ids);

        // Replacing or truncating the source causes SnapshotSourceChanged!
        fs::write(&path, format!("{HEADER}\n")).unwrap();
        assert!(matches!(
            bounded.visit_entries_for_export(|_| {}),
            Err(SessionError::SnapshotSourceChanged)
        ));
    }

    #[test]
    fn external_modification_refuses_append_rolls_back_and_latches() {
        let dir = tempfile::tempdir().unwrap();
        let f = write_session(dir.path(), &[HEADER, MODEL_CHANGE, USER, ASSISTANT]);
        let mut s = SessionManager::open(&f).unwrap();
        let before_entries = s.entries().len();
        let before_leaf = s.leaf_id().map(str::to_string);
        let before_title = s.title().map(str::to_string);

        // External process appends behind our back.
        let mut other = OpenOptions::new().append(true).open(&f).unwrap();
        writeln!(other, "{THINKING}").unwrap();
        drop(other);

        let err = s.set_title("stolen", "user").unwrap_err();
        assert!(matches!(err, SessionError::IdentityMismatch(_)));
        assert!(err.operator_message().unwrap().contains("/resume"));
        assert_eq!(s.title().map(str::to_string), before_title, "header title must roll back");
        assert!(s.latched_persistence_failure().is_some());

        // Subsequent append must rethrow latched failure before touching entries.
        let err2 = s.append_message(&Message::user_text("after")).unwrap_err();
        assert!(matches!(err2, SessionError::IdentityMismatch(_)));
        assert_eq!(s.entries().len(), before_entries);
        assert_eq!(s.leaf_id().map(str::to_string), before_leaf);
    }

    #[test]
    fn list_header_overlay_finds_header_patch_split_across_64k_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let chunk_bytes = 64 * 1024usize;
        let marker = "header_patch";
        for bytes_before_edge in 1..marker.len() {
            let header = r#"{"type":"session","version":5,"id":"split","timestamp":"t","cwd":"/a","title":"orig"}"#;
            let padding = format!(r#"{{"type":"custom","id":"p","parentId":null,"customType":"pad","data":"{}"}}"#, "p".repeat(chunk_bytes));
            let patch = format!(r#"{{"type":"header_patch","patch":{{"title":"renamed-{bytes_before_edge}"}}}}"#);
            let marker_from_eof = chunk_bytes + bytes_before_edge;
            let patch_marker_idx = patch.find(marker).unwrap();
            let patch_bytes_from_marker = patch.len() - patch_marker_idx;
            let filler = "f".repeat(marker_from_eof - patch_bytes_from_marker - 2);
            let content = format!("{header}\n{padding}\n{patch}\n{filler}\n");
            assert_eq!(content.len() - content.rfind(marker).unwrap(), marker_from_eof);
            let path = dir.path().join(format!("split-{bytes_before_edge}.jsonl"));
            fs::write(&path, content).unwrap();
            let overlay = list_header_overlay(&path, &serde_json::from_str(header).unwrap());
            assert_eq!(overlay.title.as_deref(), Some(format!("renamed-{bytes_before_edge}").as_str()));
        }
    }

    #[test]
    fn fork_at_entry_copies_exact_branch_and_credential_id_extractor_works() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_agent_dir(dir.path().join(".gjc/agent"));
        let cwd = dir.path().join("proj");
        fs::create_dir_all(&cwd).unwrap();
        let assistant_with_cred = r#"{"type":"message","id":"d4e5f6a7","parentId":"c3d4e5f6","timestamp":"2026-05-31T12:35:05.000Z","message":{"role":"assistant","credentialId":42,"content":[{"type":"text","text":"hi"}],"api":"anthropic-messages","provider":"anthropic","model":"m","usage":{"input":1,"output":1,"cacheRead":0,"cacheWrite":0,"totalTokens":2},"stopReason":"stop","timestamp":1}}"#;
        let f = write_session(dir.path(), &[HEADER, MODEL_CHANGE, THINKING, USER, assistant_with_cred, LABEL]);
        let src = SessionManager::open(&f).unwrap();
        assert_eq!(entry_assistant_credential_id(src.entry("d4e5f6a7").unwrap()), Some(42));
        assert_eq!(entry_assistant_credential_id(src.entry("c3d4e5f6").unwrap()), None);

        let forked = SessionManager::fork_at_entry(&paths, &cwd, &src, "c3d4e5f6").unwrap();
        assert_ne!(forked.session_id(), src.session_id());
        assert_eq!(forked.header()["parentSession"], src.session_id());
        assert!(forked.entry("c3d4e5f6").is_some());
        assert!(forked.entry("d4e5f6a7").is_none(), "entries after fork point excluded");
        // Label targeting c3d4e5f6 is preserved!
        assert!(forked.entries().iter().any(|e| e.kind == "label" && e.field("targetId").and_then(Value::as_str) == Some("c3d4e5f6")));
    }

    #[test]
    fn run_bound_follow_up_queue_drops_stale_runs() {
        let mut q = RunBoundFollowUpQueue::new();
        q.push(RunBoundFollowUp { run_id: "r1".into(), text: "old".into(), images: vec![], queued_at_ms: 1 });
        q.push(RunBoundFollowUp { run_id: "r2".into(), text: "cur".into(), images: vec![], queued_at_ms: 2 });
        let popped = q.pop_for_run("r2").unwrap();
        assert_eq!(popped.text, "cur");
        assert!(q.is_empty());
    }
}

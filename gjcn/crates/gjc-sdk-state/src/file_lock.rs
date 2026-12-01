//! 원본 `config/file-lock.ts`의 `withFileLock`을 Linux 기준으로 옮긴 것. 원본 gjc와 같은 잠금을 서로 존중한다.
//!
//! 프로토콜(원본 줄 번호는 `PROGRESS.md`에 정리):
//! - 잠금은 디렉터리 `<file>.lock/`이고 안의 `info`(JSON)가 소유자다. 만들 때는 `<file>.lock.pending.<pid>.<…>`에
//!   디렉터리와 `info`를 모두 쓴 뒤 `renameat2(RENAME_NOREPLACE)`로 한 번에 게시한다(반쯤 쓴 잠금이 보이지 않는다).
//! - 풀 때는 `<file>.lock.removing.owner`(소유자 기록)를 먼저 게시하고, 잠금을 `<file>.lock.removing`으로 no-replace 이동한 뒤
//!   파일을 비우고(scrub) 지우고, 기록을 지운다. 이 중간 상태(removal transition)를 다른 획득자가 분류한다(활성·버려짐·고아).
//! - 죽은 소유자 판정: `kill(pid,0)`의 ESRCH, 또는 `process_incarnation`(`linux:<시작 틱>`)·`ps` 시작 시각이 달라진 pid 재사용.
//!   살아 있는 소유자는 시간이 지나도 빼앗지 않는다. 호스트 id가 다른(foreign) 기록은 건드리지 않는다.
//!
//! 원본과 다른 점: 원본은 네이티브 `exactRemoveDirectoryTree`(디스크립터 기준 트리 스냅샷)로 지우지만 POSIX 폴백은
//! "경로 이름 unlink를 디스크립터에 묶지 못한다"고 스스로 적고 있어(`path_identity.rs` 8995행) 같은 방식(스냅샷 검증 → no-replace 이동 →
//! 비우기 → 재검증 → 지우기)을 `std::fs` 기반 스냅샷으로 구현했다. Windows·darwin 갈래, 테스트 훅, 프로세스 내 비동기 큐, 중단 신호는 뺐다.

use std::collections::HashMap;
use std::ffi::CString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::host_identity::BrokerLockHostIdentity;
use crate::js::js_json;
use crate::process::{self, Liveness, owner_liveness};
use crate::{io, now_ms};

/// 원본 `FILE_LOCK_ORPHAN_TRANSITION_ADOPTION_AGE_MS`(`REMOVAL_TRANSITION_GRACE_MS` 10s + 버퍼 5s).
pub const ORPHAN_TRANSITION_ADOPTION_AGE_MS: u64 = 15_000;
const PROCESS_START_TIME_FORMAT: &str = "utc-v1";
const MAX_REMOVAL_RECORD_BYTES: u64 = 64 * 1024;
/// 원본 `FILE_LOCK_RELEASE_RETRY_ATTEMPTS`/`DELAY_MS`.
const RELEASE_RETRY_ATTEMPTS: usize = 20;
const RELEASE_RETRY_DELAY_MS: u64 = 25;
const STAGING_UNVERIFIED_GRACE_MS: f64 = 60_000.0;

// ───────────────────────────── 옵션·오류 ─────────────────────────────

/// 원본 `FileLockOptions`(중단 신호·콜백 제외).
#[derive(Clone, Debug)]
pub struct FileLockOptions {
    pub stale_ms: u64,
    /// 소유자 없는 removal transition을 가져갈 수 있는 나이. 없으면 `stale_ms`.
    pub orphan_transition_age_ms: Option<u64>,
    pub retries: u64,
    pub retry_delay_ms: u64,
    pub owner_host_id: Option<String>,
    pub previous_owner_host_ids: Vec<String>,
}

impl Default for FileLockOptions {
    /// 원본 `DEFAULT_OPTIONS`: staleMs 10_000, retries 50, retryDelayMs 100.
    fn default() -> Self {
        Self { stale_ms: 10_000, orphan_transition_age_ms: None, retries: 50, retry_delay_ms: 100, owner_host_id: None, previous_owner_host_ids: vec![] }
    }
}

impl FileLockOptions {
    /// 원본 `SESSION_INDEX_LOCK_OPTIONS` + `sessionIndexLockOptions`(호스트 id를 얹는다): 100ms 간격 600회, 고아 나이 15초.
    pub fn session_index(host: &BrokerLockHostIdentity) -> Self {
        Self {
            retries: 600,
            retry_delay_ms: 100,
            orphan_transition_age_ms: Some(ORPHAN_TRANSITION_ADOPTION_AGE_MS),
            owner_host_id: Some(host.owner_host_id.clone()),
            previous_owner_host_ids: host.previous_owner_host_ids.clone(),
            ..Self::default()
        }
    }

    fn orphan_age(&self) -> f64 {
        self.orphan_transition_age_ms.unwrap_or(self.stale_ms) as f64
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockErrorKind {
    AcquireTimeout,
    OrphanTransition,
    Other,
}

/// 원본 `FileLockAcquireError`에 해당(종류와 메시지만).
#[derive(Clone, Debug)]
pub struct LockError {
    pub kind: LockErrorKind,
    pub message: String,
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for LockError {}

fn other(message: impl Into<String>) -> LockError {
    LockError { kind: LockErrorKind::Other, message: message.into() }
}

// ───────────────────────────── 경로 ─────────────────────────────

fn lock_path_for(file: &Path) -> PathBuf {
    let mut s = file.as_os_str().to_os_string();
    s.push(".lock");
    PathBuf::from(s)
}

/// 원본 `derivedFileLockPath`: 이름이 255바이트를 넘으면 `.gjc-lock-<sha256(이름)>`로 줄인다.
fn derived(source: &Path, suffix: &str) -> PathBuf {
    let name = source.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let derived = format!("{name}{suffix}");
    let bounded = if derived.len() <= 255 { derived } else { format!(".gjc-lock-{}{suffix}", hex(&Sha256::digest(name.as_bytes()))) };
    source.parent().map(|p| p.join(&bounded)).unwrap_or_else(|| PathBuf::from(bounded))
}

fn transition_path(lock: &Path) -> PathBuf {
    derived(lock, ".removing")
}

fn record_path(transition: &Path) -> PathBuf {
    derived(transition, ".owner")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn b64url(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = (chunk[0] as u32) << 16 | (*chunk.get(1).unwrap_or(&0) as u32) << 8 | *chunk.get(2).unwrap_or(&0) as u32;
        out.push(T[(n >> 18 & 63) as usize] as char);
        out.push(T[(n >> 12 & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(T[(n >> 6 & 63) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(T[(n & 63) as usize] as char);
        }
    }
    out
}

fn random_b64(len_bytes: usize) -> String {
    let mut buf = vec![0u8; len_bytes];
    if File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut buf)).is_err() {
        buf = uuid::Uuid::new_v4().as_bytes()[..len_bytes.min(16)].to_vec();
    }
    b64url(&buf)
}

fn is_enoent(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound
}

// ───────────────────────────── 소유자 토큰 ─────────────────────────────

/// 원본 `FileLockOwnerToken`(`<lock>/info`의 내용).
#[derive(Clone, Debug, PartialEq)]
pub struct LockInfo {
    pub pid: i64,
    pub start_time: Option<String>,
    pub start_time_format: Option<String>,
    pub process_incarnation: Option<String>,
    pub timestamp: f64,
    pub owner_token: Option<String>,
    pub owner_host_id: Option<String>,
}

impl LockInfo {
    /// 원본 `lockInfo`가 만드는 키 순서: pid, start_time, start_time_format, process_incarnation?, timestamp, owner_token, owner_host_id?.
    fn to_value(&self) -> Value {
        let mut m = Map::new();
        m.insert("pid".into(), json!(self.pid));
        if let Some(v) = &self.start_time {
            m.insert("start_time".into(), json!(v));
        }
        if let Some(v) = &self.start_time_format {
            m.insert("start_time_format".into(), json!(v));
        }
        if let Some(v) = &self.process_incarnation {
            m.insert("process_incarnation".into(), json!(v));
        }
        m.insert("timestamp".into(), json!(self.timestamp));
        if let Some(v) = &self.owner_token {
            m.insert("owner_token".into(), json!(v));
        }
        if let Some(v) = &self.owner_host_id {
            m.insert("owner_host_id".into(), json!(v));
        }
        Value::Object(m)
    }

    fn to_json(&self) -> String {
        js_json(&self.to_value(), None)
    }
}

/// 원본 `lockInfo(ownerHostId, ownerToken)`.
fn new_lock_info(owner_host_id: Option<&str>, owner_token: &str) -> LockInfo {
    LockInfo {
        pid: std::process::id() as i64,
        start_time: Some(process::own_start_time().to_string()),
        start_time_format: Some(PROCESS_START_TIME_FORMAT.into()),
        process_incarnation: process::own_incarnation().map(str::to_string),
        timestamp: now_ms(),
        owner_token: Some(owner_token.to_string()),
        owner_host_id: owner_host_id.map(str::to_string),
    }
}

/// 원본 `parseLockInfoBytes`.
fn parse_lock_info(bytes: &str) -> Option<LockInfo> {
    let parsed: Value = serde_json::from_str(bytes).ok()?;
    let obj = parsed.as_object()?;
    let pid = obj.get("pid")?.as_f64()?;
    if pid.fract() != 0.0 || pid <= 0.0 || pid > 9_007_199_254_740_991.0 {
        return None;
    }
    let timestamp = obj.get("timestamp")?.as_f64().filter(|t| t.is_finite())?;
    let opt = |key: &str| -> Option<Option<String>> {
        match obj.get(key) {
            None | Some(Value::Null) => Some(None),
            Some(Value::String(s)) if !s.is_empty() => Some(Some(s.clone())),
            _ => None,
        }
    };
    Some(LockInfo {
        pid: pid as i64,
        start_time: opt("start_time")?,
        start_time_format: opt("start_time_format")?,
        process_incarnation: opt("process_incarnation")?,
        timestamp,
        owner_host_id: opt("owner_host_id")?,
        owner_token: opt("owner_token")?,
    })
}

/// 원본 `lockRecordIsForeignHost`.
fn is_foreign_host(info: &LockInfo, host: Option<&str>, previous: &[String]) -> bool {
    match host {
        None => info.owner_host_id.is_some(),
        Some(h) => info.owner_host_id.as_deref() != Some(h) && !previous.iter().any(|p| Some(p.as_str()) == Some(info.owner_host_id.as_deref().unwrap_or(""))),
    }
}

// ───────────────────────────── 생사 판정 ─────────────────────────────

/// 원본 `ownerIsAlive`.
fn owner_is_alive(owner: &LockInfo) -> bool {
    if owner_liveness(owner.pid as f64) != Liveness::Alive {
        return false;
    }
    if let Some(recorded) = &owner.process_incarnation {
        let current = process::process_incarnation(owner.pid as f64);
        return current.is_none_or(|c| &c == recorded);
    }
    let Some(start) = owner.start_time.as_deref().filter(|s| *s != "unknown") else { return true };
    match process::ps_start_time(owner.pid as f64) {
        None => true,
        Some(current) if current == start => true,
        // 시작 시각 불일치는 정규 UTC 형식을 밝힌 기록에서만 pid 재사용의 증거다.
        Some(_) => owner.start_time_format.as_deref() != Some(PROCESS_START_TIME_FORMAT),
    }
}

/// 원본 `ownerIncarnationChanged`.
fn owner_incarnation_changed(owner: &LockInfo) -> bool {
    if let Some(recorded) = &owner.process_incarnation {
        if owner_liveness(owner.pid as f64) != Liveness::Alive {
            return false;
        }
        return process::process_incarnation(owner.pid as f64).is_some_and(|c| &c != recorded);
    }
    let Some(start) = owner.start_time.as_deref().filter(|s| *s != "unknown") else { return false };
    if owner.start_time_format.as_deref() != Some(PROCESS_START_TIME_FORMAT) || owner_liveness(owner.pid as f64) != Liveness::Alive {
        return false;
    }
    process::ps_start_time(owner.pid as f64).is_some_and(|c| c != start)
}

// ───────────────────────────── 파일 상태 ─────────────────────────────

fn mtime_ns(m: &fs::Metadata) -> i128 {
    m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128
}

#[derive(Clone, Debug, PartialEq)]
struct FileState {
    dev: u64,
    ino: u64,
    mode: u32,
    size: u64,
    mtime_ns: i128,
    nlink: u64,
}

fn file_state(m: &fs::Metadata) -> Option<FileState> {
    if m.file_type().is_symlink() || !m.is_file() {
        return None;
    }
    Some(FileState { dev: m.dev(), ino: m.ino(), mode: m.mode(), size: m.size(), mtime_ns: mtime_ns(m), nlink: m.nlink() })
}

#[derive(Clone, Debug, PartialEq)]
struct PathState {
    root_dev: u64,
    root_ino: u64,
    root_mode: u32,
    file: FileState,
}

/// 원본 `lockInfoPathState`.
fn path_state(lock: &Path) -> Result<Option<PathState>, String> {
    let root = match fs::symlink_metadata(lock) {
        Ok(m) => m,
        Err(e) if is_enoent(&e) => return Ok(None),
        Err(e) => return Err(io(e)),
    };
    if root.file_type().is_symlink() || !root.is_dir() {
        return Ok(None);
    }
    let info = match fs::symlink_metadata(lock.join("info")) {
        Ok(m) => m,
        Err(e) if is_enoent(&e) => return Ok(None),
        Err(e) => return Err(io(e)),
    };
    Ok(file_state(&info).map(|file| PathState { root_dev: root.dev(), root_ino: root.ino(), root_mode: root.mode(), file }))
}

/// 원본 `readLockInfoObservation`: 검증한 바로 그 일반 파일의 디스크립터에서 읽고, 읽는 동안 바뀌지 않았음을 확인한다.
fn read_observation(lock: &Path) -> Result<Option<(String, PathState)>, String> {
    let Some(initial) = path_state(lock)? else { return Ok(None) };
    let mut handle = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(lock.join("info")) {
        Ok(h) => h,
        Err(e) if is_enoent(&e) => return Ok(None),
        Err(e) => return Err(io(e)),
    };
    let opened = handle.metadata().map_err(io)?;
    let Some(opened) = file_state(&opened) else { return Ok(None) };
    let Some(before) = path_state(lock)? else { return Ok(None) };
    if opened != initial.file || before != initial {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    handle.read_to_end(&mut bytes).map_err(io)?;
    let after_file = handle.metadata().map_err(io)?;
    let Some(after_file) = file_state(&after_file) else { return Ok(None) };
    let Some(after) = path_state(lock)? else { return Ok(None) };
    if after_file != initial.file || after != initial {
        return Ok(None);
    }
    Ok(Some((String::from_utf8_lossy(&bytes).into_owned(), after)))
}

fn read_lock_info(lock: &Path) -> Result<Option<LockInfo>, String> {
    Ok(read_observation(lock)?.and_then(|(bytes, _)| parse_lock_info(&bytes)))
}

/// 원본 `GenericFileLockDirIdentity`(birthtime은 Linux 일부 파일시스템에서 0이라 원본도 0이면 무시하므로 뺐다).
#[derive(Clone, Debug, PartialEq)]
struct DirIdentity {
    root_dev: u64,
    root_ino: u64,
    info_dev: u64,
    info_ino: u64,
    info_nlink: u64,
    info_size: u64,
    info_mtime_ns: i128,
    info_sha256: String,
}

impl DirIdentity {
    fn from_observation(bytes: &str, state: &PathState) -> Self {
        Self {
            root_dev: state.root_dev,
            root_ino: state.root_ino,
            info_dev: state.file.dev,
            info_ino: state.file.ino,
            info_nlink: state.file.nlink,
            info_size: state.file.size,
            info_mtime_ns: state.file.mtime_ns,
            info_sha256: hex(&Sha256::digest(bytes.as_bytes())),
        }
    }

    /// 원본 `sameStableFileLockIdentity`.
    fn same_stable(&self, other: &Self) -> bool {
        self.root_dev == other.root_dev && self.root_ino == other.root_ino && self.info_dev == other.info_dev && self.info_ino == other.info_ino
    }

    /// 원본 `sameGenericFileLockDirIdentity`.
    fn same_generic(&self, other: &Self) -> bool {
        self.same_stable(other) && self.info_nlink == other.info_nlink && self.info_size == other.info_size && self.info_mtime_ns == other.info_mtime_ns && self.info_sha256 == other.info_sha256
    }
}

fn capture_identity(lock: &Path) -> Result<Option<DirIdentity>, String> {
    Ok(read_observation(lock)?.map(|(bytes, state)| DirIdentity::from_observation(&bytes, &state)))
}

// ───────────────────────────── 트리 스냅샷 ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Dir,
    File,
}

#[derive(Clone, Debug)]
struct TreeEntry {
    rel: String,
    kind: Kind,
    dev: u64,
    ino: u64,
    nlink: u64,
    size: u64,
    mtime_ns: i128,
    sha256: Option<String>,
}

/// 원본 네이티브 `snapshotDirectoryTree`에 해당(디렉터리와 일반 파일만 허용, 심볼릭 링크 등은 거부).
#[derive(Clone, Debug)]
struct TreeSnapshot {
    root_dev: u64,
    root_ino: u64,
    entries: Vec<TreeEntry>,
}

fn snapshot_walk(dir: &Path, rel: &str, entries: &mut Vec<TreeEntry>) -> Result<(), &'static str> {
    let mut names: Vec<_> = fs::read_dir(dir).map_err(|_| "io_error")?.filter_map(|e| e.ok().map(|e| e.file_name())).collect();
    names.sort();
    for name in names {
        let path = dir.join(&name);
        let child_rel = if rel.is_empty() { name.to_string_lossy().into_owned() } else { format!("{rel}/{}", name.to_string_lossy()) };
        let meta = fs::symlink_metadata(&path).map_err(|e| if is_enoent(&e) { "not_found" } else { "io_error" })?;
        if meta.file_type().is_symlink() {
            return Err("reparse_point");
        }
        if meta.is_dir() {
            entries.push(TreeEntry { rel: child_rel.clone(), kind: Kind::Dir, dev: meta.dev(), ino: meta.ino(), nlink: meta.nlink(), size: 0, mtime_ns: mtime_ns(&meta), sha256: None });
            snapshot_walk(&path, &child_rel, entries)?;
        } else if meta.is_file() {
            let mut f = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&path).map_err(|_| "io_error")?;
            let opened = f.metadata().map_err(|_| "io_error")?;
            if opened.dev() != meta.dev() || opened.ino() != meta.ino() {
                return Err("identity_mismatch");
            }
            let mut bytes = Vec::new();
            f.read_to_end(&mut bytes).map_err(|_| "io_error")?;
            entries.push(TreeEntry { rel: child_rel, kind: Kind::File, dev: meta.dev(), ino: meta.ino(), nlink: meta.nlink(), size: bytes.len() as u64, mtime_ns: mtime_ns(&meta), sha256: Some(hex(&Sha256::digest(&bytes))) });
        } else {
            return Err("unsupported_entry");
        }
    }
    Ok(())
}

fn snapshot_tree(path: &Path) -> Result<TreeSnapshot, &'static str> {
    let meta = fs::symlink_metadata(path).map_err(|e| if is_enoent(&e) { "not_found" } else { "io_error" })?;
    if meta.file_type().is_symlink() {
        return Err("reparse_point");
    }
    if !meta.is_dir() {
        return Err("not_directory");
    }
    let mut entries = vec![TreeEntry { rel: String::new(), kind: Kind::Dir, dev: meta.dev(), ino: meta.ino(), nlink: meta.nlink(), size: 0, mtime_ns: mtime_ns(&meta), sha256: None }];
    snapshot_walk(path, "", &mut entries)?;
    Ok(TreeSnapshot { root_dev: meta.dev(), root_ino: meta.ino(), entries })
}

/// 원본 `sameFileLockTreeAfterPublication`(ctime 제외).
fn same_tree(a: &TreeSnapshot, b: &TreeSnapshot) -> bool {
    a.root_dev == b.root_dev
        && a.root_ino == b.root_ino
        && a.entries.len() == b.entries.len()
        && a.entries.iter().zip(&b.entries).all(|(x, y)| x.rel == y.rel && x.kind == y.kind && x.dev == y.dev && x.ino == y.ino && x.nlink == y.nlink && x.size == y.size && x.mtime_ns == y.mtime_ns && x.sha256 == y.sha256)
}

/// 같은 트리인지(파일은 원래 내용이거나 비워진 형태여도 된다). 원본 `validate_tree_fd`: 비운 뒤 재검증과 중단 뒤 재시도를 모두 받는다.
fn tree_matches_or_scrubbed(path: &Path, expected: &TreeSnapshot) -> bool {
    let Ok(now) = snapshot_tree(path) else { return false };
    now.root_dev == expected.root_dev
        && now.root_ino == expected.root_ino
        && now.entries.len() == expected.entries.len()
        && now.entries.iter().zip(&expected.entries).all(|(x, y)| {
            x.rel == y.rel && x.kind == y.kind && x.dev == y.dev && x.ino == y.ino && x.nlink == y.nlink && (x.kind == Kind::Dir || (x.size == y.size && x.sha256 == y.sha256) || x.size == 0)
        })
}

/// 원본 `fsync_root_parent`.
fn fsync_parent(path: &Path) {
    if let Some(parent) = path.parent()
        && let Ok(h) = File::open(parent)
    {
        let _ = h.sync_all();
    }
}

// ───────────────────────────── no-replace 이동 ─────────────────────────────

enum RenameFailure {
    DestinationExists,
    Other(std::io::Error),
}

fn cstr(p: &Path) -> Result<CString, std::io::Error> {
    CString::new(p.as_os_str().as_bytes()).map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))
}

/// `renameat2(RENAME_NOREPLACE)`. 이 플래그를 못 쓰는 파일시스템(EINVAL·ENOSYS·EOPNOTSUPP)에서는 원본 네이티브의
/// 디렉터리 대체 경로와 같이 `mkdir`로 목적지를 먼저 차지한 뒤 빈 디렉터리 위로 `rename`한다.
fn rename_noreplace(from: &Path, to: &Path) -> Result<(), RenameFailure> {
    let (f, t) = (cstr(from).map_err(RenameFailure::Other)?, cstr(to).map_err(RenameFailure::Other)?);
    // SAFETY: 두 경로는 NUL 종료 문자열이고 호출 동안 살아 있다.
    let rc = unsafe { libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, f.as_ptr(), libc::AT_FDCWD, t.as_ptr(), libc::RENAME_NOREPLACE) };
    if rc == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EEXIST | libc::ENOTEMPTY) => Err(RenameFailure::DestinationExists),
        Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP) => {
            let source_is_dir = fs::symlink_metadata(from).map(|m| m.is_dir()).unwrap_or(false);
            if !source_is_dir {
                // 일반 파일은 `link`+`unlink`가 no-replace 대체다.
                return match fs::hard_link(from, to) {
                    Ok(()) => fs::remove_file(from).map_err(RenameFailure::Other),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(RenameFailure::DestinationExists),
                    Err(e) => Err(RenameFailure::Other(e)),
                };
            }
            match fs::DirBuilder::new().mode(0o700).create(to) {
                Ok(()) => fs::rename(from, to).map_err(|e| {
                    let _ = fs::remove_dir(to);
                    RenameFailure::Other(e)
                }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(RenameFailure::DestinationExists),
                Err(e) => Err(RenameFailure::Other(e)),
            }
        }
        _ => Err(RenameFailure::Other(err)),
    }
}

// ───────────────────────────── 제거 기록 (`.removing.owner`) ─────────────────────────────

#[derive(Clone, Debug, PartialEq)]
struct RemovalRecord {
    owner: LockInfo,
    root_dev: String,
    root_ino: String,
}

impl RemovalRecord {
    fn to_json(&self) -> String {
        js_json(&json!({"owner": self.owner.to_value(), "rootDev": self.root_dev, "rootIno": self.root_ino}), None)
    }
}

fn parse_removal_record(bytes: &str) -> Option<RemovalRecord> {
    let v: Value = serde_json::from_str(bytes).ok()?;
    let owner = parse_lock_info(&js_json(v.get("owner")?, None))?;
    Some(RemovalRecord { owner, root_dev: v.get("rootDev")?.as_str()?.to_string(), root_ino: v.get("rootIno")?.as_str()?.to_string() })
}

/// 이 프로세스가 게시한 기록(원본 `localRemovalRecords`). 같은 프로세스의 중단된 제거만 스스로 이어받을 수 있다.
struct LocalRecord {
    record: RemovalRecord,
    resumable: bool,
    in_flight: bool,
}

fn local_records() -> &'static Mutex<HashMap<PathBuf, LocalRecord>> {
    static MAP: OnceLock<Mutex<HashMap<PathBuf, LocalRecord>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 원본 `readRemovalTransitionOwnerRecord`.
fn read_removal_record(transition: &Path) -> Option<RemovalRecord> {
    let path = record_path(transition);
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() || meta.nlink() != 1 || meta.size() > MAX_REMOVAL_RECORD_BYTES {
        return None;
    }
    let mut handle = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(&path).ok()?;
    let mut bytes = Vec::new();
    (&mut handle).take(MAX_REMOVAL_RECORD_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_REMOVAL_RECORD_BYTES {
        return None;
    }
    parse_removal_record(&String::from_utf8_lossy(&bytes))
}

/// 원본 `removeRemovalRecord`: 기대한 내용과 같을 때만 지운다.
fn remove_removal_record(record_file: &Path, expected: &RemovalRecord) -> bool {
    let Ok(meta) = fs::symlink_metadata(record_file) else { return true };
    if !meta.is_file() || meta.file_type().is_symlink() || meta.size() > MAX_REMOVAL_RECORD_BYTES {
        return false;
    }
    let Ok(text) = fs::read_to_string(record_file) else { return false };
    if parse_removal_record(&text).as_ref() != Some(expected) {
        return false;
    }
    match fs::remove_file(record_file) {
        Ok(()) => true,
        Err(e) => is_enoent(&e),
    }
}

/// 원본 `clearRemovalRecord`: 기록한 트리가 아직 남아 있으면 기록을 둔다.
fn clear_removal_record(transition: &Path) {
    let rpath = record_path(transition);
    let local_record = {
        let map = local_records().lock().unwrap();
        match map.get(&rpath) {
            Some(l) if !l.in_flight => Some(l.record.clone()),
            _ => None,
        }
    };
    let Some(record) = local_record else { return };
    if let Ok(meta) = fs::symlink_metadata(transition)
        && meta.is_dir()
        && meta.dev().to_string() == record.root_dev
        && meta.ino().to_string() == record.root_ino
    {
        return;
    }
    if remove_removal_record(&rpath, &record) {
        local_records().lock().unwrap().remove(&rpath);
    }
}

fn mark_local_completed(transition: &Path, expected: Option<&RemovalRecord>) {
    let rpath = record_path(transition);
    let mut map = local_records().lock().unwrap();
    if let Some(l) = map.get_mut(&rpath)
        && l.in_flight
        && expected.is_none_or(|e| &l.record == e)
    {
        l.in_flight = false;
    }
}

fn mark_local_resumable(transition: &Path, root_dev: &str, root_ino: &str) {
    let rpath = record_path(transition);
    let mut map = local_records().lock().unwrap();
    if let Some(l) = map.get_mut(&rpath)
        && l.record.root_dev == root_dev
        && l.record.root_ino == root_ino
    {
        l.resumable = true;
    }
}

fn is_resumable_local(transition: &Path, record: &RemovalRecord) -> bool {
    local_records().lock().unwrap().get(&record_path(transition)).is_some_and(|l| l.resumable && !l.in_flight && &l.record == record)
}

fn is_local_in_flight(transition: &Path, record: &RemovalRecord) -> bool {
    local_records().lock().unwrap().get(&record_path(transition)).is_some_and(|l| l.in_flight && &l.record == record)
}

/// 원본 `publishRemovalRecord`: 트리 밖의 형제 파일에 소유자와 기록한 루트 신원을 게시한다(스테이징 후 no-replace).
fn publish_removal_record(transition: &Path, snapshot: &TreeSnapshot, host: Option<&str>, resumable: bool) -> Result<bool, String> {
    let rpath = record_path(transition);
    clear_removal_record(transition);
    if local_records().lock().unwrap().contains_key(&rpath) {
        return Ok(false);
    }
    let record = RemovalRecord { owner: new_lock_info(host, &uuid::Uuid::new_v4().to_string()), root_dev: snapshot.root_dev.to_string(), root_ino: snapshot.root_ino.to_string() };
    let bytes = record.to_json();
    if bytes.len() as u64 > MAX_REMOVAL_RECORD_BYTES {
        return Ok(false);
    }
    let staged = derived(&rpath, &format!(".{}.{}", std::process::id(), random_b64(12)));
    let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&staged).map_err(io)?;
    f.write_all(bytes.as_bytes()).map_err(io)?;
    let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
    drop(f);
    let published = match rename_noreplace(&staged, &rpath) {
        Ok(()) => true,
        Err(RenameFailure::DestinationExists) => false,
        Err(RenameFailure::Other(e)) => {
            let _ = fs::remove_file(&staged);
            return Err(io(e));
        }
    };
    let _ = fs::remove_file(&staged);
    if published {
        local_records().lock().unwrap().insert(rpath, LocalRecord { record, resumable, in_flight: true });
    }
    Ok(published)
}

fn removal_transition_is_complete(lock: &Path, transition: &Path, record: &RemovalRecord) -> bool {
    if fs::symlink_metadata(transition).is_ok() {
        return false;
    }
    if let Ok(m) = fs::symlink_metadata(lock)
        && m.dev().to_string() == record.root_dev
        && m.ino().to_string() == record.root_ino
    {
        return false;
    }
    fs::symlink_metadata(transition).is_err()
}

fn clear_completed_local_record(lock: &Path, transition: &Path, record: &RemovalRecord) -> bool {
    let rpath = record_path(transition);
    {
        let map = local_records().lock().unwrap();
        match map.get(&rpath) {
            Some(l) if !l.in_flight && &l.record == record => {}
            _ => return false,
        }
    }
    if !removal_transition_is_complete(lock, transition, record) || !remove_removal_record(&rpath, record) {
        return false;
    }
    local_records().lock().unwrap().remove(&rpath);
    true
}

// ───────────────────────────── 트리 제거 ─────────────────────────────

enum RemoveResult {
    /// 잠금 트리를 비우고 `.removing` 이름으로 옮겼다. 호출자가 디스크에서 지운다(원본 `cleanup_pending`).
    CleanupPending(PathBuf),
    /// 이미 없다(원본 `not_found`).
    NotFound,
    Failed(&'static str),
}

/// 원본 네이티브 `exact_remove_directory_tree_with_mode`의 POSIX 흐름: 루트 신원 확인 → 트리 검증 → no-replace로 `.removing` 이동 →
/// 부모 fsync → 이동한 이름 재검증 → 파일 비우기 → 재검증 → fsync. 이미 `.removing`이면 이동 없이 이어받는다.
fn native_remove(path: &Path, expected: &TreeSnapshot) -> RemoveResult {
    let input_is_final = path.file_name().is_some_and(|n| n.as_bytes().ends_with(b".removing"));
    let final_path = if input_is_final { path.to_path_buf() } else { transition_path(path) };
    let open_dir = |p: &Path| OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC).open(p);
    let (root, already_final) = match open_dir(path) {
        Ok(f) => (f, input_is_final),
        Err(e) if is_enoent(&e) && !input_is_final => match open_dir(&final_path) {
            Ok(f) => (f, true),
            Err(e) if is_enoent(&e) => return RemoveResult::NotFound,
            Err(_) => return RemoveResult::Failed("io_error"),
        },
        Err(e) if is_enoent(&e) => return RemoveResult::NotFound,
        Err(_) => return RemoveResult::Failed("io_error"),
    };
    let Ok(root_meta) = root.metadata() else { return RemoveResult::Failed("io_error") };
    if root_meta.dev() != expected.root_dev || root_meta.ino() != expected.root_ino {
        return RemoveResult::Failed("identity_mismatch");
    }
    let live_path: &Path = if already_final { &final_path } else { path };
    if !tree_matches_or_scrubbed(live_path, expected) {
        return RemoveResult::Failed("identity_mismatch");
    }
    if !already_final {
        match fs::symlink_metadata(path) {
            Ok(m) if m.dev() == expected.root_dev && m.ino() == expected.root_ino => {}
            _ => return RemoveResult::Failed("identity_mismatch"),
        }
        match rename_noreplace(path, &final_path) {
            Ok(()) => {}
            Err(RenameFailure::DestinationExists) => return RemoveResult::Failed("quarantine_collision"),
            Err(RenameFailure::Other(_)) => return RemoveResult::Failed("io_error"),
        }
    }
    fsync_parent(&final_path);
    match fs::symlink_metadata(&final_path) {
        Ok(m) if m.is_dir() && m.dev() == expected.root_dev && m.ino() == expected.root_ino => {}
        _ => return RemoveResult::Failed("identity_mismatch"),
    }
    if !tree_matches_or_scrubbed(&final_path, expected) {
        return RemoveResult::Failed("identity_mismatch");
    }
    for entry in expected.entries.iter().filter(|e| e.kind == Kind::File) {
        let file = final_path.join(&entry.rel);
        let Ok(mut h) = OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&file) else { return RemoveResult::Failed("io_error") };
        let Ok(m) = h.metadata() else { return RemoveResult::Failed("io_error") };
        // 스냅샷 뒤에 하드링크가 생겼다면 별칭을 바꾸지 않는다.
        if m.dev() != entry.dev || m.ino() != entry.ino || m.nlink() != entry.nlink {
            return RemoveResult::Failed("identity_mismatch");
        }
        if m.size() != 0 && (h.set_len(0).is_err() || h.flush().is_err()) {
            return RemoveResult::Failed("io_error");
        }
        if h.sync_all().is_err() {
            return RemoveResult::Failed("io_error");
        }
    }
    if !tree_matches_or_scrubbed(&final_path, expected) {
        return RemoveResult::Failed("identity_mismatch");
    }
    fsync_parent(&final_path);
    RemoveResult::CleanupPending(final_path)
}

/// 원본 `removeDetachedLockQuarantineOnDisk`: 옮겨 둔 격리 트리의 루트 신원을 다시 확인하고 지운다.
fn remove_detached_quarantine(detached: &Path, root_dev: u64, root_ino: u64) -> bool {
    match fs::symlink_metadata(detached) {
        Err(e) => is_enoent(&e),
        Ok(m) if !m.is_dir() || m.dev() != root_dev || m.ino() != root_ino => false,
        Ok(_) => match fs::remove_dir_all(detached) {
            Ok(()) => true,
            Err(e) => is_enoent(&e),
        },
    }
}

/// 원본 `exactRemoveLockTree`: 네이티브 제거 전에 소유자 기록을 트리 밖에 게시한다.
fn exact_remove_lock_tree(lock: &Path, snapshot: &TreeSnapshot, host: Option<&str>) -> Result<RemoveResult, String> {
    if lock.file_name().is_some_and(|n| n.as_bytes().ends_with(b".removing")) {
        return Ok(native_remove(lock, snapshot));
    }
    let transition = transition_path(lock);
    let rpath = record_path(&transition);
    if let Some(prior) = read_removal_record(&transition) {
        if is_foreign_host(&prior.owner, host, &[]) {
            if !(removal_transition_is_complete(lock, &transition, &prior) && remove_removal_record(&rpath, &prior)) {
                return Ok(RemoveResult::Failed("removal_record_busy"));
            }
        } else if !owner_is_alive(&prior.owner) && owner_liveness(prior.owner.pid as f64) != Liveness::Unknown && (fs::symlink_metadata(&transition).is_ok() || !remove_removal_record(&rpath, &prior)) {
            return Ok(RemoveResult::Failed("identity_mismatch"));
        }
    }
    if !publish_removal_record(&transition, snapshot, host, false)? {
        return Ok(RemoveResult::Failed("removal_record_busy"));
    }
    let published = local_records().lock().unwrap().get(&rpath).map(|l| l.record.clone());
    let result = native_remove(lock, snapshot);
    mark_local_completed(&transition, published.as_ref());
    clear_removal_record(&transition);
    Ok(result)
}

// ───────────────────────────── stale 판정과 회수 ─────────────────────────────

/// 원본 `staleLockSnapshot`.
fn stale_lock_snapshot(lock: &Path, host: Option<&str>, previous: &[String], hostless_transition_is_local: bool) -> Result<Option<(LockInfo, DirIdentity)>, String> {
    let judged = capture_identity(lock)?;
    let Some(info) = read_lock_info(lock)? else { return Ok(None) };
    let check_host = if hostless_transition_is_local && info.owner_host_id.is_none() { None } else { host };
    if is_foreign_host(&info, check_host, previous) {
        return Ok(None);
    }
    let confirm = |judged: &Option<DirIdentity>| -> Result<Option<DirIdentity>, String> {
        let Some(judged) = judged else { return Ok(None) };
        let Some(current) = capture_identity(lock)? else { return Ok(None) };
        Ok(judged.same_generic(&current).then(|| judged.clone()))
    };
    if owner_incarnation_changed(&info) {
        return Ok(confirm(&judged)?.map(|id| (info, id)));
    }
    // 살아 있는 소유자는 경과 시간만으로 빼앗지 않는다. OS가 죽음을 증명할 때만 회수한다.
    if owner_is_alive(&info) {
        return Ok(None);
    }
    if owner_liveness(info.pid as f64) == Liveness::Dead {
        return Ok(confirm(&judged)?.map(|id| (info, id)));
    }
    Ok(None)
}

#[derive(Debug, PartialEq, Eq)]
enum GcRemoval {
    Removed,
    OwnerChanged,
    Missing,
    CleanupFailed,
}

/// 원본 `sameFileLockOwnerToken`.
fn same_owner_token(current: &LockInfo, expected: &LockInfo) -> bool {
    current.pid == expected.pid
        && (expected.process_incarnation.is_none() || current.process_incarnation == expected.process_incarnation)
        && (expected.start_time.is_none() || current.start_time == expected.start_time)
        && current.owner_host_id == expected.owner_host_id
        && (expected.owner_token.is_none() || current.owner_token == expected.owner_token)
        && current.timestamp == expected.timestamp
}

/// 원본 `removeFileLockDirForGc`: 판정한 바로 그 소유자·신원일 때만 잠금 트리를 지운다.
fn remove_lock_dir_for_gc(lock: &Path, expected: &LockInfo, identity: Option<&DirIdentity>) -> Result<GcRemoval, String> {
    let Some((bytes, _)) = read_observation(lock)? else { return Ok(GcRemoval::Missing) };
    let Some(current) = parse_lock_info(&bytes) else { return Ok(GcRemoval::Missing) };
    let Some(identity) = identity else { return Ok(GcRemoval::OwnerChanged) };
    if !same_owner_token(&current, expected) {
        return Ok(GcRemoval::OwnerChanged);
    }
    let capture_path = match (lock.parent().map(fs::canonicalize), lock.file_name()) {
        (Some(Ok(parent)), Some(name)) => parent.join(name),
        _ => lock.to_path_buf(),
    };
    let snapshot = match snapshot_tree(&capture_path) {
        Ok(s) => s,
        Err(_) => return Ok(GcRemoval::OwnerChanged),
    };
    let Some(info_entry) = snapshot.entries.iter().find(|e| e.rel == "info" && e.kind == Kind::File) else { return Ok(GcRemoval::OwnerChanged) };
    let judged_digest = hex(&Sha256::digest(bytes.as_bytes()));
    if info_entry.sha256.as_deref() != Some(judged_digest.as_str()) {
        return Ok(GcRemoval::OwnerChanged);
    }
    let Some(now) = capture_identity(&capture_path)? else { return Ok(GcRemoval::OwnerChanged) };
    if !now.same_stable(identity) || snapshot.root_dev != identity.root_dev || snapshot.root_ino != identity.root_ino || info_entry.dev != identity.info_dev || info_entry.ino != identity.info_ino {
        return Ok(GcRemoval::OwnerChanged);
    }
    if info_entry.nlink != identity.info_nlink || info_entry.size != identity.info_size || info_entry.mtime_ns != identity.info_mtime_ns || info_entry.sha256.as_deref() != Some(identity.info_sha256.as_str()) {
        return Ok(GcRemoval::OwnerChanged);
    }
    match exact_remove_lock_tree(&capture_path, &snapshot, expected.owner_host_id.as_deref())? {
        RemoveResult::NotFound => Ok(GcRemoval::Removed),
        RemoveResult::CleanupPending(detached) => {
            if remove_detached_quarantine(&detached, snapshot.root_dev, snapshot.root_ino) {
                clear_removal_record(&detached);
                Ok(GcRemoval::Removed)
            } else {
                mark_local_resumable(&detached, &snapshot.root_dev.to_string(), &snapshot.root_ino.to_string());
                Ok(GcRemoval::CleanupFailed)
            }
        }
        RemoveResult::Failed("identity_mismatch") => Ok(GcRemoval::OwnerChanged),
        RemoveResult::Failed(code) => Err(format!("Failed to remove file lock tree: {code}.")),
    }
}

// ───────────────────────────── removal transition 분류·채택 ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TransitionState {
    Active,
    Abandoned,
    Orphan,
}

/// 원본 `retainedRemovalRecordIsForeignHost`.
fn retained_record_is_foreign(transition: &Path, owner: &LockInfo, orphan_age: f64, host: Option<&str>, previous: &[String]) -> bool {
    if owner.owner_host_id.is_some() || host.is_none() {
        return is_foreign_host(owner, host, previous);
    }
    let Ok(rec_meta) = fs::symlink_metadata(record_path(transition)) else { return true };
    let Ok(snap) = snapshot_tree(transition) else { return true };
    if snap.entries.is_empty() {
        return true;
    }
    let now = now_ms();
    let quiescent = |ns: i128| {
        let age = now - (ns / 1_000_000) as f64;
        age.is_finite() && age >= orphan_age
    };
    if !quiescent(mtime_ns(&rec_meta)) {
        return true;
    }
    snap.entries.iter().any(|e| !quiescent(e.mtime_ns))
}

/// 원본 `classifyFileLockRemovalTransition`. `None`은 transition이 없다는 뜻.
fn classify_transition(lock: &Path, orphan_age: f64, host: Option<&str>, previous: &[String]) -> Result<Option<TransitionState>, String> {
    let transition = transition_path(lock);
    let tmeta = match fs::symlink_metadata(&transition) {
        Ok(m) => {
            if !m.is_dir() || m.file_type().is_symlink() {
                return Ok(Some(TransitionState::Active));
            }
            m
        }
        Err(e) if is_enoent(&e) => {
            let rpath = record_path(&transition);
            let Some(recorded) = read_removal_record(&transition) else {
                return Ok(match fs::symlink_metadata(&rpath) {
                    Ok(_) => Some(TransitionState::Active),
                    Err(e) if is_enoent(&e) => None,
                    Err(_) => Some(TransitionState::Active),
                });
            };
            let local = {
                let map = local_records().lock().unwrap();
                map.get(&rpath).map(|l| (l.record == recorded, l.in_flight))
            };
            if let Some((true, in_flight)) = local {
                if in_flight || !clear_completed_local_record(lock, &transition, &recorded) {
                    return Ok(Some(TransitionState::Active));
                }
                return Ok(None);
            }
            if is_foreign_host(&recorded.owner, host, previous) {
                // 외부 호스트의 pid는 조사하지 않는다. 두 이름이 모두 없으면 제거는 끝난 것이다.
                return Ok(if removal_transition_is_complete(lock, &transition, &recorded) && remove_removal_record(&rpath, &recorded) { None } else { Some(TransitionState::Active) });
            }
            if removal_transition_is_complete(lock, &transition, &recorded) {
                return Ok(if remove_removal_record(&rpath, &recorded) { None } else { Some(TransitionState::Active) });
            }
            if owner_is_alive(&recorded.owner) || owner_liveness(recorded.owner.pid as f64) == Liveness::Unknown {
                return Ok(Some(TransitionState::Active));
            }
            return Ok(if remove_removal_record(&rpath, &recorded) { None } else { Some(TransitionState::Active) });
        }
        Err(e) => return Err(io(e)),
    };
    if let Some(recorded) = read_removal_record(&transition) {
        if retained_record_is_foreign(&transition, &recorded.owner, orphan_age, host, previous) {
            return Ok(Some(TransitionState::Active));
        }
        if tmeta.dev().to_string() != recorded.root_dev || tmeta.ino().to_string() != recorded.root_ino {
            return Ok(Some(TransitionState::Active));
        }
        if is_local_in_flight(&transition, &recorded) {
            return Ok(Some(TransitionState::Active));
        }
        if is_resumable_local(&transition, &recorded) {
            return Ok(Some(TransitionState::Orphan));
        }
        return Ok(Some(if owner_is_alive(&recorded.owner) || owner_liveness(recorded.owner.pid as f64) == Liveness::Unknown { TransitionState::Active } else { TransitionState::Orphan }));
    }
    match fs::symlink_metadata(record_path(&transition)) {
        Ok(_) => return Ok(Some(TransitionState::Active)),
        Err(e) if !is_enoent(&e) => return Ok(Some(TransitionState::Active)),
        Err(_) => {}
    }
    let Some((bytes, state)) = read_observation(&transition)? else {
        return Ok(match fs::read_dir(&transition) {
            Ok(mut rd) => {
                let age = now_ms() - (mtime_ns(&tmeta) / 1_000_000) as f64;
                Some(if age >= orphan_age && rd.next().is_none() { TransitionState::Orphan } else { TransitionState::Active })
            }
            Err(e) if is_enoent(&e) => None,
            Err(e) => return Err(io(e)),
        });
    };
    if parse_lock_info(&bytes).is_some() {
        return Ok(Some(if stale_lock_snapshot(&transition, host, previous, true)?.is_some() { TransitionState::Abandoned } else { TransitionState::Active }));
    }
    let info_age = now_ms() - (state.file.mtime_ns / 1_000_000) as f64;
    Ok(Some(if info_age.is_finite() && info_age >= orphan_age { TransitionState::Orphan } else { TransitionState::Active }))
}

#[derive(PartialEq, Eq)]
enum Adopt {
    No,
    Yes,
}

/// 원본 `adoptOrphanedFileLockRemovalTransition`.
fn adopt_orphan_transition(lock: &Path, orphan_age: f64, host: Option<&str>, previous: &[String]) -> Result<Adopt, String> {
    let transition = transition_path(lock);
    let recorded = read_removal_record(&transition);
    if let Some(r) = &recorded
        && owner_is_alive(&r.owner)
        && !is_resumable_local(&transition, r)
    {
        return Ok(Adopt::No);
    }
    if classify_transition(lock, orphan_age, host, previous)? != Some(TransitionState::Orphan) {
        return Ok(Adopt::No);
    }
    let Ok(snapshot) = snapshot_tree(&transition) else { return Ok(Adopt::No) };
    if recorded.is_none() {
        // 소유자 기록이 없으면 오래된 완전히 빈 디렉터리만 가져간다.
        let root = &snapshot.entries[0];
        let meta = fs::symlink_metadata(&transition).map_err(io)?;
        let age = now_ms() - (mtime_ns(&meta) / 1_000_000) as f64;
        if snapshot.entries.len() != 1 || root.kind != Kind::Dir || !(age.is_finite() && age >= orphan_age) {
            return Ok(Adopt::No);
        }
    }
    let rpath = record_path(&transition);
    let published = if let Some(r) = &recorded {
        if snapshot.root_dev.to_string() != r.root_dev || snapshot.root_ino.to_string() != r.root_ino {
            return Ok(Adopt::No);
        }
        let mut map = local_records().lock().unwrap();
        if map.get(&rpath).is_some_and(|l| l.in_flight) {
            return Ok(Adopt::No);
        }
        map.insert(rpath.clone(), LocalRecord { record: r.clone(), resumable: true, in_flight: true });
        r.clone()
    } else {
        if !publish_removal_record(&transition, &snapshot, host, true)? {
            return Ok(Adopt::No);
        }
        let map = local_records().lock().unwrap();
        match map.get(&rpath) {
            Some(l) => l.record.clone(),
            None => return Ok(Adopt::No),
        }
    };
    let finish = || {
        mark_local_completed(&transition, Some(&published));
        clear_removal_record(&transition);
        true
    };
    let done = match native_remove(&transition, &snapshot) {
        RemoveResult::NotFound => finish(),
        RemoveResult::CleanupPending(detached) if detached == transition => remove_detached_quarantine(&transition, snapshot.root_dev, snapshot.root_ino) && finish(),
        _ => false,
    };
    mark_local_completed(&transition, Some(&published));
    Ok(if done { Adopt::Yes } else { Adopt::No })
}

/// 원본 `adoptAbandonedFileLockRemovalTransition`: `info`만 남은 옛 형식의 transition(소유자 죽음)을 가져가 지운다.
fn adopt_abandoned_transition(lock: &Path, host: Option<&str>, previous: &[String]) -> Result<bool, String> {
    let transition = transition_path(lock);
    if read_removal_record(&transition).is_some() {
        return Ok(false);
    }
    let Some((_, identity)) = stale_lock_snapshot(&transition, host, previous, true)? else { return Ok(false) };
    let Ok(snapshot) = snapshot_tree(&transition) else { return Ok(false) };
    // 원본 `abandonedTransitionPayloadIsAdoptable`: 루트 디렉터리, `info` 파일, 나머지는 디렉터리나 빈 파일만.
    let has_info = snapshot.entries.iter().any(|e| e.rel == "info" && e.kind == Kind::File);
    let payload_ok = snapshot.entries.iter().all(|e| e.rel.is_empty() || e.rel == "info" || e.kind == Kind::Dir || e.size == 0);
    if !has_info || !payload_ok {
        return Ok(false);
    }
    let Some(now) = capture_identity(&transition)? else { return Ok(false) };
    if !now.same_stable(&identity) || snapshot.root_dev != identity.root_dev || snapshot.root_ino != identity.root_ino {
        return Ok(false);
    }
    if !publish_removal_record(&transition, &snapshot, host, true)? {
        return Ok(false);
    }
    let published = local_records().lock().unwrap().get(&record_path(&transition)).map(|l| l.record.clone());
    let finished = match native_remove(&transition, &snapshot) {
        RemoveResult::CleanupPending(detached) if detached == transition => remove_detached_quarantine(&transition, snapshot.root_dev, snapshot.root_ino),
        RemoveResult::NotFound => true,
        _ => false,
    };
    if finished {
        mark_local_completed(&transition, published.as_ref());
        clear_removal_record(&transition);
    }
    mark_local_completed(&transition, published.as_ref());
    Ok(finished)
}

// ───────────────────────────── 스테이징 이름과 고아 스테이징 회수 ─────────────────────────────

/// 원본 `fileLockStagingIdentityHash`: sha256 → base64url 앞 16자.
fn staging_identity_hash(identity: &str) -> String {
    b64url(&Sha256::digest(identity.as_bytes()))[..16].to_string()
}

/// 원본 `currentFileLockStagingIdentity`: incarnation이 있으면 `i<해시>`, 없고 시작 시각을 알면 `s<해시>`, 둘 다 없으면 UUID 옛 이름.
fn current_staging_identity() -> Option<String> {
    if let Some(inc) = process::own_incarnation() {
        return Some(format!("i{}", staging_identity_hash(inc)));
    }
    let start = process::own_start_time();
    (start != "unknown").then(|| format!("s{}", staging_identity_hash(start)))
}

struct StagingName {
    pid: i64,
    host_hash: Option<String>,
    /// (`i` 이면 incarnation, `s` 이면 시작 시각, 해시)
    identity: Option<(bool, String)>,
}

fn is_b64_chars(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_uuid_text(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    let lens = [8, 4, 4, 4, 12];
    parts.len() == 5 && parts.iter().zip(lens).all(|(p, l)| p.len() == l && p.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

/// 원본 `fileLockStagingOwner`: `<이름>.lock.pending.<pid>.(h<16>.)?(<i|s><16>.<16> | <uuid>)`(끝의 `.removing`은 뗀다).
fn parse_staging_name(name: &str) -> Option<StagingName> {
    let name = name.strip_suffix(".removing").unwrap_or(name);
    let idx = name.find(".pending.")?;
    let head = &name[..idx];
    if !(head.ends_with(".lock") && head.len() > 5 || (head.starts_with(".gjc-lock-") && head.len() == 10 + 64 && head[10..].bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))) {
        return None;
    }
    let rest = &name[idx + ".pending.".len()..];
    let (pid_text, rest) = rest.split_once('.')?;
    if pid_text.is_empty() || pid_text.starts_with('0') || !pid_text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let pid: i64 = pid_text.parse().ok().filter(|p: &i64| *p <= 9_007_199_254_740_991)?;
    let (host_hash, rest) = match rest.strip_prefix('h').and_then(|r| r.split_once('.')) {
        Some((h, r)) if is_b64_chars(h, 16) => (Some(h.to_string()), r),
        _ => (None, rest),
    };
    if is_uuid_text(rest) {
        return Some(StagingName { pid, host_hash, identity: None });
    }
    let (ident, rand) = rest.split_once('.')?;
    if ident.len() == 17 && matches!(ident.as_bytes()[0], b'i' | b's') && is_b64_chars(&ident[1..], 16) && is_b64_chars(rand, 16) {
        return Some(StagingName { pid, host_hash, identity: Some((ident.starts_with('i'), ident[1..].to_string())) });
    }
    None
}

fn staging_host_is_local(hash: &Option<String>, host: Option<&str>, previous: &[String]) -> bool {
    let (Some(h), Some(host)) = (hash, host) else { return false };
    staging_identity_hash(host) == *h || previous.iter().any(|p| staging_identity_hash(p) == *h)
}

/// 원본 `fileLockStagingOwnerStatus`.
fn staging_owner_status(owner: &LockInfo, probed: Liveness) -> Liveness {
    if let Some(recorded) = &owner.process_incarnation
        && let Some(current) = process::process_incarnation(owner.pid as f64)
    {
        return if &current == recorded { Liveness::Alive } else { Liveness::Dead };
    }
    if owner.start_time_format.as_deref() == Some(PROCESS_START_TIME_FORMAT)
        && let Some(start) = owner.start_time.as_deref().filter(|s| *s != "unknown")
        && let Some(current) = process::ps_start_time(owner.pid as f64)
    {
        return if current == start { Liveness::Alive } else { Liveness::Dead };
    }
    probed
}

/// 원본 `fileLockStagingIsOldUnverifiedDirectory`.
fn staging_is_old_unverified(snapshot: &TreeSnapshot) -> bool {
    let root = &snapshot.entries[0];
    let info = snapshot.entries.iter().find(|e| e.rel == "info");
    if root.kind != Kind::Dir || snapshot.entries.len() != if info.is_some() { 2 } else { 1 } || info.is_some_and(|i| i.kind != Kind::File || i.size != 0 || i.nlink != 1) {
        return false;
    }
    let newest = snapshot.entries.iter().map(|e| e.mtime_ns).max().unwrap_or(0);
    let now_ns = now_ms() as i128 * 1_000_000;
    newest <= now_ns && (now_ns - newest) as f64 >= STAGING_UNVERIFIED_GRACE_MS * 1_000_000.0
}

/// 원본 `inspectFileLockStagingDir(…, remove=true)`: 죽은 소유자의 스테이징 디렉터리만 지운다. 살아 있거나 판정 불가면 그대로 둔다.
fn reap_staging_dir(path: &Path, host: Option<&str>, previous: &[String]) -> Result<bool, String> {
    let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else { return Ok(false) };
    let Some(owner) = parse_staging_name(&name) else { return Ok(false) };
    let name_host_local = staging_host_is_local(&owner.host_hash, host, previous);
    if owner.host_hash.is_some() && !name_host_local {
        return Ok(false);
    }
    let canonical = match path.parent().map(fs::canonicalize) {
        Some(Ok(p)) => p.join(&name),
        _ => path.to_path_buf(),
    };
    let root = match fs::symlink_metadata(&canonical) {
        Ok(m) => m,
        Err(e) if is_enoent(&e) => return Ok(false),
        Err(e) => return Err(io(e)),
    };
    if !root.is_dir() || root.file_type().is_symlink() {
        return Ok(false);
    }
    let pid = owner.pid;
    let name_status = if let Some((is_incarnation, value)) = &owner.identity {
        let current = if *is_incarnation { process::process_incarnation(pid as f64) } else { process::ps_start_time(pid as f64) };
        if current.as_deref().is_some_and(|c| staging_identity_hash(c) == *value) {
            return Ok(false);
        }
        let synthetic = !*is_incarnation && (*value == staging_identity_hash(&format!("{pid}:unknown")) || current.as_deref().is_some_and(|c| *value == staging_identity_hash(&format!("{pid}:{c}"))));
        if current.is_none() || synthetic { owner_liveness(pid as f64) } else { Liveness::Dead }
    } else {
        owner_liveness(pid as f64)
    };
    if name_status != Liveness::Dead {
        return Ok(false);
    }
    let Ok(snapshot) = snapshot_tree(&canonical) else { return Ok(false) };
    if snapshot.root_dev != root.dev() || snapshot.root_ino != root.ino() {
        return Ok(false);
    }
    let observation = read_observation(&canonical)?;
    let info = observation.as_ref().and_then(|(b, _)| parse_lock_info(b));
    let status;
    let mut judged: Option<(LockInfo, DirIdentity)> = None;
    if let Some((bytes, state)) = &observation
        && let Some(info) = info
    {
        let identity = DirIdentity::from_observation(bytes, state);
        if identity.root_dev != snapshot.root_dev || identity.root_ino != snapshot.root_ino {
            return Ok(false);
        }
        if owner.host_hash.as_ref().is_some_and(|h| info.owner_host_id.as_deref().is_none_or(|i| staging_identity_hash(i) != *h)) || is_foreign_host(&info, host, previous) {
            return Ok(false);
        }
        let mut s = staging_owner_status(&info, if info.pid == pid { name_status } else { owner_liveness(info.pid as f64) });
        if info.pid == std::process::id() as i64 && !owner_incarnation_changed(&info) {
            s = Liveness::Alive;
        }
        if s == Liveness::Alive && owner_incarnation_changed(&info) {
            s = Liveness::Dead;
        }
        status = s;
        judged = Some((info, identity));
    } else {
        // 소유자 신원이 없는(빈·없는 info) 디렉터리는 오래 안 바뀌었고 이름이 우리 호스트를 증명할 때만 거둔다.
        if !name_host_local || !staging_is_old_unverified(&snapshot) {
            return Ok(false);
        }
        status = name_status;
    }
    if status != Liveness::Dead {
        return Ok(false);
    }
    if name.ends_with(".removing") {
        return Ok(match exact_remove_lock_tree(&canonical, &snapshot, None)? {
            RemoveResult::NotFound => true,
            RemoveResult::CleanupPending(d) if d == canonical => remove_detached_quarantine(&canonical, snapshot.root_dev, snapshot.root_ino),
            _ => false,
        });
    }
    if let Some((info, identity)) = judged {
        return Ok(remove_lock_dir_for_gc(&canonical, &info, Some(&identity))? == GcRemoval::Removed);
    }
    // 빈 스테이징: 스냅샷과 같은 신원일 때만 지운다.
    if !tree_matches_or_scrubbed(&canonical, &snapshot) {
        return Ok(false);
    }
    Ok(fs::remove_dir_all(&canonical).is_ok())
}

/// 원본 `reapOrphanedLockStagingDirs`: 한 번에 최대 64개를 살핀다(오류는 진단용이라 삼킨다).
fn reap_orphan_staging(lock: &Path, host: Option<&str>, previous: &[String]) {
    let Some(parent) = lock.parent() else { return };
    let base = lock.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let prefix = format!("{base}.pending.");
    let bounded = format!(".gjc-lock-{}.pending.", hex(&Sha256::digest(base.as_bytes())));
    let Ok(rd) = fs::read_dir(parent) else { return };
    let mut candidates: Vec<String> = rd.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| (n.starts_with(&prefix) || n.starts_with(&bounded)) && parse_staging_name(n).is_some()).collect();
    candidates.sort();
    let n = candidates.len();
    if n == 0 {
        return;
    }
    let start = if n > 64 { (now_ms() as usize) % n } else { 0 };
    for i in 0..n.min(64) {
        let _ = reap_staging_dir(&parent.join(&candidates[(start + i) % n]), host, previous);
    }
}

// ───────────────────────────── 획득 ─────────────────────────────

/// 원본 `ensureLockParent`: 없는 구성 요소를 위에서부터 0700으로 만든다.
fn ensure_lock_parent(dir: &Path) -> Result<(), String> {
    let mut missing: Vec<PathBuf> = vec![];
    let mut current = std::path::absolute(dir).map_err(io)?;
    loop {
        match fs::symlink_metadata(&current) {
            Ok(_) => break,
            Err(e) if is_enoent(&e) => {
                missing.push(current.clone());
                match current.parent() {
                    Some(p) => current = p.to_path_buf(),
                    None => return Err(io(e)),
                }
            }
            Err(e) => return Err(io(e)),
        }
    }
    for created in missing.into_iter().rev() {
        match fs::DirBuilder::new().mode(0o700).create(&created) {
            Ok(()) => fs::set_permissions(&created, fs::Permissions::from_mode(0o700)).map_err(io)?,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(io(e)),
        }
    }
    Ok(())
}

enum TryOutcome {
    Acquired(LockInfo),
    Contended,
    Orphan(PathBuf),
}

/// 원본 `tryAcquireLock`.
fn try_acquire(lock: &Path, host: Option<&str>, orphan_age: f64, previous: &[String], token: &str) -> Result<TryOutcome, String> {
    ensure_lock_parent(lock.parent().ok_or("lock path has no parent")?)?;
    let host_part = host.map(|h| format!("h{}.", staging_identity_hash(h))).unwrap_or_default();
    let suffix = match current_staging_identity() {
        Some(identity) => format!(".pending.{}.{host_part}{identity}.{}", std::process::id(), random_b64(12)),
        None => format!(".pending.{}.{host_part}{}", std::process::id(), uuid::Uuid::new_v4()),
    };
    let pending = derived(lock, &suffix);
    let owner = new_lock_info(host, token);
    fs::DirBuilder::new().mode(0o700).create(&pending).map_err(io)?;
    let pending_meta = fs::symlink_metadata(&pending).map_err(io)?;
    let (pending_dev, pending_ino) = (pending_meta.dev(), pending_meta.ino());
    // 게시에 성공하지 못한 모든 경로에서 우리가 만든 스테이징만 지운다(신원이 같을 때만).
    let remove_pending = |pending: &Path| {
        if let Ok(m) = fs::symlink_metadata(pending)
            && m.is_dir()
            && m.dev() == pending_dev
            && m.ino() == pending_ino
        {
            let _ = fs::remove_dir_all(pending);
        }
    };
    let attempt = (|| -> Result<TryOutcome, String> {
        fs::set_permissions(&pending, fs::Permissions::from_mode(0o700)).map_err(io)?;
        {
            let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(pending.join("info")).map_err(io)?;
            f.write_all(owner.to_json().as_bytes()).map_err(io)?;
            f.set_permissions(fs::Permissions::from_mode(0o600)).map_err(io)?;
        }
        let canonical_parent = fs::canonicalize(lock.parent().ok_or("lock path has no parent")?).map_err(io)?;
        let lock_name = lock.file_name().ok_or("lock path has no name")?;
        let destination = canonical_parent.join(lock_name);
        let canonical_pending = canonical_parent.join(pending.file_name().ok_or("pending has no name")?);
        // 앞선 소유자가 남긴 `.removing`이 있으면 사라지거나 안전하게 가져올 때까지 게시하지 않는다.
        let mut state = classify_transition(&destination, orphan_age, host, previous)?;
        if state == Some(TransitionState::Orphan) {
            if adopt_orphan_transition(&destination, orphan_age, host, previous)? == Adopt::No {
                return Ok(TryOutcome::Orphan(transition_path(&destination)));
            }
            state = classify_transition(&destination, orphan_age, host, previous)?;
        }
        if state == Some(TransitionState::Orphan) {
            return Ok(TryOutcome::Orphan(transition_path(&destination)));
        }
        if state == Some(TransitionState::Abandoned) {
            if adopt_abandoned_transition(&destination, host, previous)? {
                state = classify_transition(&destination, orphan_age, host, previous)?;
            } else {
                return Ok(TryOutcome::Contended);
            }
        }
        if state.is_some() {
            return Ok(TryOutcome::Contended);
        }
        let staged = snapshot_tree(&canonical_pending).map_err(|c| format!("Failed to snapshot staged file lock: {c}."))?;
        match rename_noreplace(&canonical_pending, &destination) {
            Ok(()) => {}
            Err(RenameFailure::DestinationExists) => return Ok(TryOutcome::Contended),
            Err(RenameFailure::Other(e)) => return Err(format!("Failed to publish file lock: {e}")),
        }
        // 게시 직후에 predecessor의 transition이 나타났다면(그 소유자가 막 detach한 경우) 이 스테이징을 원래 이름으로 되돌린다.
        let after = classify_transition(&destination, orphan_age, host, previous);
        let after = match after {
            Ok(a) => a,
            Err(e) => {
                let _ = rename_noreplace(&destination, &canonical_pending);
                return Err(e);
            }
        };
        if let Some(st) = after {
            let published = snapshot_tree(&destination).map_err(|c| format!("Failed to verify published file lock before transition rollback: {c}."))?;
            if !same_tree(&staged, &published) {
                return Err("Failed to verify published file lock before transition rollback: identity_mismatch.".into());
            }
            match rename_noreplace(&destination, &canonical_pending) {
                Ok(()) => {}
                Err(RenameFailure::DestinationExists) => return Err("Failed to roll back file lock published during removal transition: destination_exists.".into()),
                Err(RenameFailure::Other(e)) => return Err(format!("Failed to roll back file lock published during removal transition: {e}.")),
            }
            return Ok(if st == TransitionState::Orphan { TryOutcome::Orphan(transition_path(&destination)) } else { TryOutcome::Contended });
        }
        Ok(TryOutcome::Acquired(owner.clone()))
    })();
    if !matches!(attempt, Ok(TryOutcome::Acquired(_))) {
        // 되돌린 경우 스테이징이 `canonical_pending` 이름으로 돌아와 있으므로 같은 신원이면 함께 지운다.
        remove_pending(&pending);
    }
    attempt
}

/// 잡고 있는 잠금. `release()`로 명시적으로 풀고, 풀지 않고 버리면 `Drop`이 최선을 다해 푼다.
pub struct FileLockGuard {
    lock: PathBuf,
    owner: LockInfo,
    released: bool,
}

impl FileLockGuard {
    pub fn lock_dir(&self) -> &Path {
        &self.lock
    }

    /// 원본 `releaseOwnedLock`: 획득 때의 소유자·신원일 때만 지운다. 일시 오류는 25ms 간격 20회 다시 시도한다.
    pub fn release(mut self) -> Result<(), LockError> {
        self.released = true;
        release_owned(&self.lock, &self.owner)
    }
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        if !self.released {
            let _ = release_owned(&self.lock, &self.owner);
        }
    }
}

fn release_owned(lock: &Path, owner: &LockInfo) -> Result<(), LockError> {
    let identity = capture_identity(lock).map_err(other)?;
    let mut last_transient: Option<String> = None;
    for attempt in 0..RELEASE_RETRY_ATTEMPTS {
        match remove_lock_dir_for_gc(lock, owner, identity.as_ref()) {
            Ok(GcRemoval::Removed) => return Ok(()),
            Ok(GcRemoval::Missing) => return Err(other("Failed to release file lock: missing.")),
            Ok(GcRemoval::OwnerChanged) => return Err(other("Failed to release file lock: owner_changed.")),
            Ok(GcRemoval::CleanupFailed) => last_transient = Some("Failed to release file lock: cleanup_failed.".into()),
            Err(e) => return Err(other(e)),
        }
        if attempt + 1 < RELEASE_RETRY_ATTEMPTS {
            std::thread::sleep(Duration::from_millis(RELEASE_RETRY_DELAY_MS));
        }
    }
    Err(other(last_transient.unwrap_or_else(|| "Failed to release file lock: transient removal failure.".into())))
}

/// JS `new Date(ms).toISOString()`.
fn iso_from_ms(ms: f64) -> String {
    let ms = ms.floor() as i64;
    let (days, rem) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    // Howard Hinnant `civil_from_days`.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let (h, m, sec, milli) = (rem / 3_600_000, rem / 60_000 % 60, rem / 1000 % 60, rem % 1000);
    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{sec:02}.{milli:03}Z")
}

/// 원본 `ownerIdentityIsProven`: 기록된 프로세스 신원이 지금 그 pid와 정확히 맞을 때만 참.
fn owner_identity_is_proven(owner: &LockInfo) -> bool {
    if let Some(recorded) = &owner.process_incarnation
        && let Some(current) = process::process_incarnation(owner.pid as f64)
    {
        return &current == recorded;
    }
    let Some(start) = owner.start_time.as_deref().filter(|s| *s != "unknown") else { return false };
    if owner.start_time_format.as_deref() != Some(PROCESS_START_TIME_FORMAT) {
        return false;
    }
    process::ps_start_time(owner.pid as f64).is_some_and(|c| c == start)
}

/// 원본 `manualLockCleanupCommand`(POSIX 갈래).
fn manual_cleanup_command(lock: &Path) -> String {
    format!("rm -rf -- '{}'", lock.display().to_string().replace('\'', "'\\''"))
}

/// 원본 `lockHolderDescription`: 만료 때 한 번 읽는 진단(가져갈 근거로 쓰지 않는다). 둘째 값은 같은 호스트의 살아 있는 소유자가 증명됐는지.
fn holder_description(lock: &Path, orphan_age: f64, host: Option<&str>, previous: &[String]) -> (String, bool) {
    let describe = || -> Result<(String, bool), String> {
        match classify_transition(lock, orphan_age, host, previous)? {
            Some(TransitionState::Orphan) => return Ok((format!("orphan_transition at {}", transition_path(lock).display()), false)),
            Some(TransitionState::Abandoned) => {
                return Ok((format!("blocked by abandoned removal transition at {}; inspect and remove the directory manually once no publisher remains", transition_path(lock).display()), false));
            }
            Some(TransitionState::Active) => {
                return Ok((
                    format!("blocked by retained removal transition {}; retry the owning process cleanup or inspect the exact orphan manually; unproven transition ownership is never removed", transition_path(lock).display()),
                    false,
                ));
            }
            None => {}
        }
        let bytes = read_observation(lock)?.map(|(bytes, _)| bytes);
        if let Some(info) = bytes.as_deref().and_then(parse_lock_info) {
            let since = iso_from_ms(info.timestamp);
            if is_foreign_host(&info, host, previous) {
                let provenance = info.owner_host_id.as_ref().map_or_else(|| "on an unrecorded host".to_string(), |h| format!("on host {h}"));
                return Ok((format!("held by pid {} {provenance} (liveness unknown from this host) since {since}", info.pid), false));
            }
            let liveness = owner_liveness(info.pid as f64);
            let alive = liveness == Liveness::Alive && owner_identity_is_proven(&info);
            let label = if alive {
                "live"
            } else if liveness == Liveness::Dead {
                "dead but not reaped"
            } else {
                "liveness unknown"
            };
            let on_host = if info.owner_host_id.is_some() { " on this host" } else { "" };
            return Ok((format!("held by pid {}{on_host} ({label}) since {since}", info.pid), alive));
        }
        if bytes.is_some() {
            return Ok((
                "held by an owner record that never became readable (empty, truncated, or non-JSON info); malformed records carry no liveness proof and are never reclaimed — inspect and remove the directory manually once no publisher remains".into(),
                false,
            ));
        }
        if lock.join("info").exists() {
            return Ok(("held by an owner whose metadata is not yet readable".into(), false));
        }
        if fs::read_dir(lock).is_ok_and(|mut d| d.next().is_none()) {
            return Ok((format!("held by an ownerless empty lock directory; inspect and remove this exact directory manually only after confirming no publisher remains: {}", manual_cleanup_command(lock)), false));
        }
        Ok(("held by an unrecognized owner record".into(), false))
    };
    describe().unwrap_or_else(|e| (format!("held by an unreadable owner ({e})"), false))
}

/// 원본 `FileLockAcquireError`의 문구(제거 실패·발행 실패 사유는 이 구현이 추적하지 않는다).
fn acquire_error(file: &Path, lock: &Path, attempts: u64, detail: &str, kind: LockErrorKind) -> LockError {
    let guidance = "; a live owner is never displaced — if this is an SDK broker (gjc sdk session list), it must finish or be stopped before retrying";
    LockError { kind, message: format!("Failed to acquire lock for {} after {attempts} attempts: {detail} ({}){guidance}", file.display(), lock.display()) }
}

/// 원본 `acquireFileLock`.
pub fn acquire(file: &Path, options: &FileLockOptions) -> Result<FileLockGuard, LockError> {
    if !file.is_absolute() {
        return Err(other("filePath must be a non-empty absolute path"));
    }
    if file.as_os_str().as_bytes().contains(&0) {
        return Err(other("filePath must not contain NUL bytes"));
    }
    if options.owner_host_id.as_deref() == Some("") {
        return Err(other("ownerHostId must be non-empty"));
    }
    if options.previous_owner_host_ids.iter().any(String::is_empty) {
        return Err(other("previousOwnerHostIds must contain only non-empty identities"));
    }
    if options.retries < 1 {
        return Err(other("retries must be a positive safe integer"));
    }
    let lock = lock_path_for(file);
    let host = options.owner_host_id.as_deref();
    let previous = &options.previous_owner_host_ids[..];
    let orphan_age = options.orphan_age();
    ensure_lock_parent(lock.parent().ok_or_else(|| other("lock path has no parent"))?).map_err(other)?;
    reap_orphan_staging(&lock, host, previous);
    let token = uuid::Uuid::new_v4().to_string();
    let mut remaining_delays = options.retries - 1;
    let mut attempt_budget = options.retries;
    let mut recovery_extensions = 0;
    let mut attempt = 0;
    let mut attempts_made = 0;
    while attempt < attempt_budget {
        attempts_made = attempt + 1;
        match try_acquire(&lock, host, orphan_age, previous, &token).map_err(other)? {
            TryOutcome::Acquired(owner) => return Ok(FileLockGuard { lock, owner, released: false }),
            TryOutcome::Orphan(path) => {
                if attempt + 1 == attempt_budget {
                    return Err(acquire_error(file, &lock, options.retries, &format!("blocked by retained removal transition {}", path.display()), LockErrorKind::OrphanTransition));
                }
            }
            TryOutcome::Contended => {}
        }
        // 죽은 소유자의 잠금이면 신원을 묶어 지우고 곧바로 다시 시도한다(회수는 진행이므로 예산을 한 번 늘린다).
        if let Some((owner, identity)) = stale_lock_snapshot(&lock, host, previous, false).map_err(other)? {
            let removed = matches!(remove_lock_dir_for_gc(&lock, &owner, Some(&identity)), Ok(GcRemoval::Removed));
            if removed {
                if recovery_extensions < options.retries {
                    recovery_extensions += 1;
                    attempt_budget += 1;
                }
                attempt += 1;
                continue;
            }
        }
        if remaining_delays > 0 {
            remaining_delays -= 1;
            std::thread::sleep(Duration::from_millis(options.retry_delay_ms));
        }
        attempt += 1;
    }
    let (holder, _live) = holder_description(&lock, orphan_age, host, previous);
    let transition = classify_transition(&lock, orphan_age, host, previous).ok().flatten();
    let (kind, detail) = match transition {
        Some(TransitionState::Orphan) => (LockErrorKind::OrphanTransition, format!("blocked by retained removal transition {}", transition_path(&lock).display())),
        _ => (LockErrorKind::AcquireTimeout, holder),
    };
    Err(acquire_error(file, &lock, attempts_made, &detail, kind))
}

/// 원본 `withFileLock`: 잠금을 잡고 `operation`을 돌린 뒤 푼다. 작업 결과와 해제 오류가 모두 있으면 둘 다 알린다.
pub fn with_file_lock<T>(file: &Path, options: &FileLockOptions, operation: impl FnOnce() -> T) -> Result<T, LockError> {
    let guard = acquire(file, options)?;
    let value = operation();
    guard.release()?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn quick() -> FileLockOptions {
        FileLockOptions { retries: 60, retry_delay_ms: 10, ..FileLockOptions::default() }
    }

    #[test]
    fn staging_name_roundtrip() {
        let suffix = format!(".pending.123.h{}.i{}.{}", staging_identity_hash("host"), staging_identity_hash("linux:1"), random_b64(12));
        let name = format!("index.jsonl.lock{suffix}");
        let parsed = parse_staging_name(&name).expect("현재 형식을 읽는다");
        assert_eq!(parsed.pid, 123);
        assert_eq!(parsed.host_hash.as_deref(), Some(staging_identity_hash("host").as_str()));
        assert!(matches!(parsed.identity, Some((true, _))));
        assert!(parse_staging_name(&format!("{name}.removing")).is_some());
        assert!(parse_staging_name("index.jsonl.lock.pending.0.abc").is_none());
        let legacy = format!("x.lock.pending.77.{}", uuid::Uuid::new_v4());
        assert_eq!(parse_staging_name(&legacy).map(|p| p.pid), Some(77));
    }

    #[test]
    fn lock_info_key_order_and_parse() {
        let info = new_lock_info(Some("hostid"), "tok");
        let json = info.to_json();
        let keys: Vec<String> = serde_json::from_str::<Value>(&json).unwrap().as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["pid", "start_time", "start_time_format", "process_incarnation", "timestamp", "owner_token", "owner_host_id"].iter().filter(|k| **k != "process_incarnation" || info.process_incarnation.is_some()).map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(parse_lock_info(&json), Some(info));
        assert!(parse_lock_info(r#"{"pid":0,"timestamp":1}"#).is_none());
        assert!(parse_lock_info(r#"{"pid":5,"timestamp":1,"owner_host_id":""}"#).is_none());
        assert!(parse_lock_info(r#"{"pid":5.5,"timestamp":1}"#).is_none());
    }

    #[test]
    fn acquire_publishes_lock_dir_with_info_and_release_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("index.jsonl");
        let guard = acquire(&file, &quick()).unwrap();
        let lock = dir.path().join("index.jsonl.lock");
        assert!(lock.is_dir());
        let info = parse_lock_info(&fs::read_to_string(lock.join("info")).unwrap()).unwrap();
        assert_eq!(info.pid, std::process::id() as i64);
        assert_eq!(info.start_time_format.as_deref(), Some("utc-v1"));
        assert_eq!(fs::metadata(lock.join("info")).unwrap().permissions().mode() & 0o777, 0o600);
        guard.release().unwrap();
        let leftovers: Vec<_> = fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert!(leftovers.is_empty(), "해제 뒤에는 아무것도 남지 않는다: {leftovers:?}");
    }

    #[test]
    fn second_acquirer_waits_while_live_owner_holds() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.json");
        let held = acquire(&file, &quick()).unwrap();
        let short = FileLockOptions { retries: 5, retry_delay_ms: 10, ..FileLockOptions::default() };
        let err = acquire(&file, &short).err().expect("살아 있는 소유자는 빼앗기지 않는다");
        assert_eq!(err.kind, LockErrorKind::AcquireTimeout);
        held.release().unwrap();
        acquire(&file, &short).unwrap().release().unwrap();
    }

    #[test]
    fn threads_are_mutually_exclusive() {
        let dir = tempfile::tempdir().unwrap();
        let file = Arc::new(dir.path().join("m.json"));
        let inside = Arc::new(AtomicUsize::new(0));
        let total = Arc::new(AtomicUsize::new(0));
        let handles: Vec<_> = (0..6)
            .map(|_| {
                let (file, inside, total) = (file.clone(), inside.clone(), total.clone());
                std::thread::spawn(move || {
                    for _ in 0..8 {
                        with_file_lock(&file, &FileLockOptions { retries: 1200, ..quick() }, || {
                            assert_eq!(inside.fetch_add(1, Ordering::SeqCst), 0, "임계 구역에 둘이 들어왔다");
                            std::thread::sleep(Duration::from_millis(1));
                            inside.fetch_sub(1, Ordering::SeqCst);
                            total.fetch_add(1, Ordering::SeqCst);
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(total.load(Ordering::SeqCst), 48);
    }

    /// 존재하지 않는 pid(죽은 소유자)가 남긴 잠금은 회수된다.
    #[test]
    fn dead_owner_lock_is_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("dead.json");
        let lock = dir.path().join("dead.json.lock");
        fs::create_dir(&lock).unwrap();
        // 아주 큰 pid는 없다(pid_max 이하). ESRCH가 나와야 한다.
        let dead = LockInfo { pid: 4_000_000, start_time: Some("Mon Jan  1 00:00:00 2024".into()), start_time_format: Some("utc-v1".into()), process_incarnation: Some("linux:1".into()), timestamp: now_ms(), owner_token: Some("dead-token".into()), owner_host_id: None };
        assert_eq!(owner_liveness(4_000_000.0), Liveness::Dead);
        fs::write(lock.join("info"), dead.to_json()).unwrap();
        let guard = acquire(&file, &quick()).expect("죽은 소유자의 잠금을 회수해야 한다");
        let info = read_lock_info(guard.lock_dir()).unwrap().unwrap();
        assert_eq!(info.pid, std::process::id() as i64);
        guard.release().unwrap();
        assert!(!lock.exists());
    }

    /// 호스트 id가 다른(foreign) 기록은 죽은 pid여도 건드리지 않는다.
    #[test]
    fn foreign_host_lock_is_never_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("foreign.json");
        let lock = dir.path().join("foreign.json.lock");
        fs::create_dir(&lock).unwrap();
        let foreign = LockInfo { pid: 4_000_000, start_time: None, start_time_format: None, process_incarnation: None, timestamp: now_ms(), owner_token: Some("t".into()), owner_host_id: Some("other-host".into()) };
        fs::write(lock.join("info"), foreign.to_json()).unwrap();
        let opts = FileLockOptions { retries: 4, retry_delay_ms: 5, owner_host_id: Some("my-host".into()), ..FileLockOptions::default() };
        assert_eq!(acquire(&file, &opts).err().map(|e| e.kind), Some(LockErrorKind::AcquireTimeout));
        assert!(lock.join("info").exists());
        // 호스트 id가 없는 획득자에게도 호스트 한정 기록은 외부 것이다.
        assert!(acquire(&file, &FileLockOptions { retries: 2, retry_delay_ms: 5, ..FileLockOptions::default() }).is_err());
    }

    /// 옛 호스트 id(previous)와 같은 기록은 우리 것으로 보고 죽은 소유자를 회수한다.
    #[test]
    fn previous_host_id_lock_is_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("prev.json");
        let lock = dir.path().join("prev.json.lock");
        fs::create_dir(&lock).unwrap();
        let old = LockInfo { pid: 4_000_000, start_time: None, start_time_format: None, process_incarnation: None, timestamp: now_ms(), owner_token: None, owner_host_id: Some("legacy-host".into()) };
        fs::write(lock.join("info"), old.to_json()).unwrap();
        let opts = FileLockOptions { retries: 20, retry_delay_ms: 5, owner_host_id: Some("my-host".into()), previous_owner_host_ids: vec!["legacy-host".into()], ..FileLockOptions::default() };
        acquire(&file, &opts).expect("옛 id의 죽은 소유자는 회수된다").release().unwrap();
    }

    /// pid 재사용: 같은 pid가 살아 있어도 incarnation이 다르면 죽은 소유자다.
    #[test]
    fn reused_pid_with_other_incarnation_is_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("reuse.json");
        let lock = dir.path().join("reuse.json.lock");
        fs::create_dir(&lock).unwrap();
        let stale = LockInfo { pid: std::process::id() as i64, start_time: None, start_time_format: None, process_incarnation: Some("linux:1".into()), timestamp: now_ms(), owner_token: Some("old".into()), owner_host_id: None };
        assert!(owner_incarnation_changed(&stale));
        fs::write(lock.join("info"), stale.to_json()).unwrap();
        acquire(&file, &quick()).expect("pid 재사용은 회수된다").release().unwrap();
    }

    /// 소유자 기록이 있는 removal transition은 소유자가 죽었으면 가져가 지우고 획득한다.
    #[test]
    fn orphan_transition_with_dead_owner_record_is_adopted() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("o.json");
        let lock = dir.path().join("o.json.lock");
        let transition = transition_path(&lock);
        fs::create_dir(&transition).unwrap();
        fs::write(transition.join("info"), b"").unwrap();
        let snap = snapshot_tree(&transition).unwrap();
        let record = RemovalRecord { owner: LockInfo { pid: 4_000_000, start_time: None, start_time_format: None, process_incarnation: None, timestamp: now_ms(), owner_token: Some("r".into()), owner_host_id: None }, root_dev: snap.root_dev.to_string(), root_ino: snap.root_ino.to_string() };
        fs::write(record_path(&transition), record.to_json()).unwrap();
        acquire(&file, &quick()).expect("죽은 제거자의 transition은 가져간다").release().unwrap();
        assert!(!transition.exists() && !record_path(&transition).exists());
    }

    /// 소유자도 기록도 없는 비어 있는 transition은 나이가 찬 뒤에만 가져간다.
    #[test]
    fn ownerless_empty_transition_waits_for_age() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("e.json");
        let transition = transition_path(&dir.path().join("e.json.lock"));
        fs::create_dir(&transition).unwrap();
        let young = FileLockOptions { retries: 3, retry_delay_ms: 5, orphan_transition_age_ms: Some(60_000), ..FileLockOptions::default() };
        assert!(acquire(&file, &young).is_err(), "젊은 빈 transition은 건드리지 않는다");
        assert!(transition.exists());
        let aged = FileLockOptions { orphan_transition_age_ms: Some(0), ..quick() };
        acquire(&file, &aged).expect("나이가 차면 가져간다").release().unwrap();
        assert!(!transition.exists());
    }

    /// 죽은 프로세스의 스테이징 디렉터리는 획득할 때 치워진다.
    #[test]
    fn dead_staging_dir_is_reaped() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("s.json");
        let lock = dir.path().join("s.json.lock");
        let staging = derived(&lock, &format!(".pending.4000000.{}", uuid::Uuid::new_v4()));
        fs::create_dir(&staging).unwrap();
        fs::write(staging.join("info"), b"").unwrap();
        // 옛 이름(UUID)은 pid가 죽었어도 info가 비었으면 60초 이상 지나야 거둔다.
        acquire(&file, &quick()).unwrap().release().unwrap();
        assert!(staging.exists(), "젊은 빈 스테이징은 건드리지 않는다");
        let with_owner = derived(&lock, &format!(".pending.4000001.{}", uuid::Uuid::new_v4()));
        fs::create_dir(&with_owner).unwrap();
        let dead = LockInfo { pid: 4_000_001, start_time: None, start_time_format: None, process_incarnation: None, timestamp: now_ms(), owner_token: None, owner_host_id: None };
        fs::write(with_owner.join("info"), dead.to_json()).unwrap();
        acquire(&file, &quick()).unwrap().release().unwrap();
        assert!(!with_owner.exists(), "죽은 소유자가 쓴 info가 있는 스테이징은 치워진다");
    }
}

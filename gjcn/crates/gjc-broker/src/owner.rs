//! 브로커 소유 잠금: `<agentDir>/sdk/broker.lock/`(mkdir 디렉터리 잠금)와 그 안의 `owner.json`.
//!
//! 원본 `sdk/broker/broker.ts`의 `#readLock`·`#createLockInsideGuard`·`#reclaimStaleLock`·`#releaseOwnedLock`·`isBrokerLockOwnerAlive`와
//! 기동 경합 루프(`start()` 4327-4420), 낡은 잠금 잔해 청소(`reapStaleBrokerLockArtifacts` 1409-1517)를 옮겼다.
//! 모두 동기(blocking) 함수다. 호출하는 쪽은 `spawn_blocking`에서 부른다.
//!
//! 안전 규칙(원본과 같다)
//! - 소유자 레코드에 host id가 없거나 이 호스트와 다르면 살아 있다고 보고 회수하지 않는다(다른 호스트의 pid 표는 믿을 수 없다).
//! - 회수는 `broker.lock.reclaim` 파일 잠금 안에서 신원(소유자 id, dev:ino)을 다시 확인한 뒤에만 한다.
//! - 회수한 잠금은 `.broker.lock.stale-<sha256(dev:ino)>-<무작위>` 이름으로 옆에 치워 두고, 24시간이 지난 죽은 소유자의 것만 청소한다.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gjc_sdk_state::file_lock::{FileLockOptions, with_file_lock};
use gjc_sdk_state::host_identity::{BrokerLockHostIdentity, broker_lock_host_identity};
use gjc_sdk_state::process::{pid_alive, process_incarnation};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::discovery::{BrokerDiscovery, read_discovery};
use crate::lock_refusal::{BrokerLockRefusalCode, BrokerLockRefusedError};
use crate::{hex, now_ms};

/// 잠금 안의 소유자 기록 파일 이름(원본 `BROKER_LOCK_RECORD`).
pub const LOCK_RECORD: &str = "owner.json";
/// 회수한 잠금을 치워 두는 이름의 접두(원본 `BROKER_LOCK_TOMBSTONE_PREFIX`).
pub const TOMBSTONE_PREFIX: &str = ".broker.lock.stale-";
/// 옛 수동·자동 재시작이 남긴 복구 디렉터리 접두(원본 `BROKER_LOCK_BACKUP_PREFIXES`).
pub const BACKUP_PREFIXES: [&str; 2] = ["broker-restart-backup-", "broker-stale-backup-"];
/// 치워 둔 잠금 잔해를 지우기 전 기다리는 나이(원본 `BROKER_LOCK_ARTIFACT_GRACE_MS`).
pub const ARTIFACT_GRACE_MS: u64 = 24 * 60 * 60 * 1000;
/// 다른 소유자가 막 시작했을 때 그 discovery를 기다리는 시간(원본 `BROKER_LOCK_STARTUP_WAIT_MS`).
const STARTUP_WAIT: Duration = Duration::from_millis(1_000);
/// 그 기다림의 확인 간격(원본 `BROKER_LOCK_RETRY_MS`).
const STARTUP_RETRY: Duration = Duration::from_millis(10);
/// 치워 둘 이름이 겹칠 때 다시 시도하는 횟수(원본 8).
const QUARANTINE_ATTEMPTS: usize = 8;

/// `<agentDir>/sdk/broker.lock`.
pub fn lock_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join("sdk").join("broker.lock")
}

/// 원본 `canonicalServiceRootDigest`: 실제 경로의 sha256(hex). 디렉터리가 있어야 한다.
pub fn root_digest(agent_dir: &Path) -> Result<String, String> {
    let absolute = std::path::absolute(agent_dir).map_err(|e| e.to_string())?;
    let canonical = fs::canonicalize(absolute).map_err(|e| e.to_string())?;
    Ok(hex(&Sha256::digest(canonical.as_os_str().as_encoded_bytes())))
}

/// 원본 `isProcessIncarnation`: `linux:<숫자>`, `darwin:<초>:<마이크로초>`, `windows:<숫자>`.
pub fn is_process_incarnation(value: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if let Some(rest) = value.strip_prefix("linux:") {
        return digits(rest);
    }
    if let Some(rest) = value.strip_prefix("darwin:") {
        return rest.split_once(':').is_some_and(|(sec, micro)| digits(sec) && !sec.starts_with('0') && digits(micro));
    }
    if let Some(rest) = value.strip_prefix("windows:") {
        return digits(rest) && (rest == "0" || !rest.starts_with('0')) && rest.parse::<u64>().is_ok();
    }
    false
}

/// 디스크에서 읽은 소유자 기록(원본 `BrokerLockSnapshot`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockSnapshot {
    pub owner_id: Option<String>,
    /// 0이면 읽을 수 없는 기록이다.
    pub pid: i64,
    pub incarnation: Option<String>,
    pub owner_host_id: Option<String>,
    /// `owner:<ownerId>` 또는 `contents:<sha256>`.
    pub identity: String,
    /// `<dev>:<ino>`.
    pub lock_identity: String,
}

fn snapshot_from(raw: &str, lock_identity: String) -> LockSnapshot {
    if let Ok(Value::Object(lock)) = serde_json::from_str::<Value>(raw) {
        let owner_id = lock.get("ownerId").and_then(Value::as_str).filter(|s| !s.is_empty());
        let pid = lock.get("pid").and_then(Value::as_f64).filter(|p| p.fract() == 0.0 && *p > 0.0 && *p <= i64::MAX as f64);
        if let (Some(owner_id), Some(pid)) = (owner_id, pid) {
            return LockSnapshot {
                owner_id: Some(owner_id.to_string()),
                pid: pid as i64,
                incarnation: lock.get("incarnation").and_then(Value::as_str).filter(|i| is_process_incarnation(i)).map(str::to_string),
                owner_host_id: lock.get("ownerHostId").and_then(Value::as_str).map(str::to_string),
                identity: format!("owner:{owner_id}"),
                lock_identity,
            };
        }
    }
    LockSnapshot { owner_id: None, pid: 0, incarnation: None, owner_host_id: None, identity: format!("contents:{}", hex(&Sha256::digest(raw.as_bytes()))), lock_identity }
}

/// 원본 `#readLock`: 잠금이 없으면 `None`. 읽는 사이에 바뀌었으면 `None`(호출부가 다시 본다).
pub fn read_lock(lock: &Path) -> Result<Option<LockSnapshot>, String> {
    let before = match fs::symlink_metadata(lock) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let lock_identity = format!("{}:{}", before.dev(), before.ino());
    let target = if before.is_dir() { lock.join(LOCK_RECORD) } else { lock.to_path_buf() };
    let raw = match fs::read(&target) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.to_string()),
    };
    match fs::symlink_metadata(lock) {
        Ok(now) if format!("{}:{}", now.dev(), now.ino()) == lock_identity && now.is_dir() == before.is_dir() => {}
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    }
    Ok(Some(snapshot_from(&raw, lock_identity)))
}

/// 원본 `isBrokerLockOwnerAlive`. 이 호스트의 기록이 아니면(host id 없음·다름) 지금 pid 표로 판단할 수 없으므로 살아 있다고 본다.
pub fn owner_alive_with(snapshot: &LockSnapshot, current_host_id: Option<&str>, alive: &dyn Fn(i64) -> bool, incarnation_of: &dyn Fn(i64) -> Option<String>) -> bool {
    if snapshot.pid <= 0 {
        return false;
    }
    if snapshot.owner_host_id.is_none() || snapshot.owner_host_id.as_deref() != current_host_id {
        return true;
    }
    if !alive(snapshot.pid) {
        return false;
    }
    let Some(recorded) = snapshot.incarnation.as_deref() else { return true };
    match incarnation_of(snapshot.pid) {
        None => true,
        Some(now) => now == recorded,
    }
}

/// [`owner_alive_with`]에 실제 프로세스 표를 쓴다.
pub fn owner_alive(snapshot: &LockSnapshot, current_host_id: Option<&str>) -> bool {
    owner_alive_with(snapshot, current_host_id, &|pid| pid_alive(pid as f64), &|pid| process_incarnation(pid as f64))
}

/// 내가 쥔 잠금.
#[derive(Clone, Debug)]
pub struct OwnedLock {
    pub path: PathBuf,
    pub owner_id: String,
    pub lock_identity: String,
    pub incarnation: String,
}

/// 기동 경합의 결과(원본 `start()`가 `discovery`를 돌려주는 두 갈래).
pub enum Acquired {
    /// 잠금을 얻었다. 이 프로세스가 브로커 소유자다.
    Owned(OwnedLock),
    /// 살아 있는 다른 브로커가 소유한다. 이 프로세스는 소유권 없이 물러난다.
    Yielded(BrokerDiscovery),
}

enum CreateError {
    Exists,
    Other(String),
}

fn host_lock_options(host: &BrokerLockHostIdentity) -> FileLockOptions {
    FileLockOptions { owner_host_id: Some(host.owner_host_id.clone()), previous_owner_host_ids: host.previous_owner_host_ids.clone(), ..FileLockOptions::default() }
}

/// 원본 `#withLockReclaimGuard`: `broker.lock.reclaim` 파일 잠금 안에서만 잠금을 만들거나 회수한다.
fn with_reclaim_guard<T>(agent_dir: &Path, operation: impl FnOnce() -> T) -> Result<T, String> {
    let host = broker_lock_host_identity(agent_dir)?;
    let mut guard_file = lock_path(agent_dir).into_os_string();
    guard_file.push(".reclaim");
    with_file_lock(Path::new(&guard_file), &host_lock_options(&host), operation).map_err(|e| e.to_string())
}

/// 만들다 실패한 잠금 세대를 치운다(원본 `#removeCreatedLockGeneration`): 내가 만든 빈 디렉터리와 내 기록만 지운다.
fn remove_created_generation(lock: &Path, created_identity: &str, owner_hash: Option<&str>) {
    let Ok(meta) = fs::symlink_metadata(lock) else { return };
    if !meta.is_dir() || format!("{}:{}", meta.dev(), meta.ino()) != created_identity {
        return;
    }
    let Ok(entries) = fs::read_dir(lock) else { return };
    let names: Vec<_> = entries.filter_map(Result::ok).collect();
    match names.as_slice() {
        [] => {}
        [only] if only.file_name() == LOCK_RECORD && owner_hash.is_some_and(|h| fs::read(only.path()).is_ok_and(|b| hex(&Sha256::digest(&b)) == h)) => {
            let _ = fs::remove_file(only.path());
        }
        _ => return,
    }
    let _ = fs::remove_dir(lock);
}

/// 원본 `#createLockInsideGuard`: 디렉터리를 만들고 소유자 기록을 `wx`로 쓴 뒤 다시 읽어 내 것인지 확인한다.
fn create_lock_inside_guard(agent_dir: &Path, lock: &Path, owner_id: &str) -> Result<OwnedLock, CreateError> {
    let other = |e: String| CreateError::Other(e);
    let root = root_digest(agent_dir).map_err(other)?;
    let host = broker_lock_host_identity(agent_dir).map_err(other)?;
    match fs::DirBuilder::new().mode(0o700).create(lock) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Err(CreateError::Exists),
        Err(e) => return Err(CreateError::Other(e.to_string())),
    }
    let mut created_identity: Option<String> = None;
    let mut created_hash: Option<String> = None;
    let attempt = (|| -> Result<OwnedLock, String> {
        let meta = fs::symlink_metadata(lock).map_err(|e| e.to_string())?;
        if !meta.is_dir() {
            return Err("SDK broker lock is not a directory.".into());
        }
        created_identity = Some(format!("{}:{}", meta.dev(), meta.ino()));
        let incarnation = process_incarnation(std::process::id() as f64).ok_or("Broker process incarnation is unavailable.")?;
        let record = json!({
            "version": 1,
            "ownerId": owner_id,
            "pid": std::process::id(),
            "acquiredAt": now_ms(),
            "incarnation": incarnation,
            "ownerHostId": host.owner_host_id,
            "rootDigest": root,
        })
        .to_string();
        created_hash = Some(hex(&Sha256::digest(record.as_bytes())));
        let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(lock.join(LOCK_RECORD)).map_err(|e| e.to_string())?;
        file.write_all(record.as_bytes()).map_err(|e| e.to_string())?;
        drop(file);
        let current = read_lock(lock)?;
        match current {
            Some(c) if c.owner_id.as_deref() == Some(owner_id) && c.pid == i64::from(std::process::id()) && c.incarnation.as_deref() == Some(incarnation.as_str()) => {
                Ok(OwnedLock { path: lock.to_path_buf(), owner_id: owner_id.to_string(), lock_identity: c.lock_identity, incarnation })
            }
            _ => Err("SDK broker lock ownership changed during startup.".into()),
        }
    })();
    attempt.map_err(|e| {
        if let Some(identity) = created_identity.as_deref() {
            remove_created_generation(lock, identity, created_hash.as_deref());
        }
        CreateError::Other(e)
    })
}

/// 원본 `#reclaimStaleLock`: 죽은 소유자의 잠금이라는 것을 가드 안에서 다시 확인한 뒤 옆으로 치우고 내 잠금을 만든다.
fn reclaim_stale_lock(agent_dir: &Path, lock: &Path, owner_id: &str, snapshot: &LockSnapshot) -> Result<Option<OwnedLock>, String> {
    with_reclaim_guard(agent_dir, || -> Result<Option<OwnedLock>, String> {
        let Some(current) = read_lock(lock)? else { return Ok(None) };
        let host = broker_lock_host_identity(agent_dir)?;
        if current.identity != snapshot.identity || current.lock_identity != snapshot.lock_identity || owner_alive(&current, Some(&host.owner_host_id)) {
            return Ok(None);
        }
        let parent = lock.parent().ok_or("broker lock has no parent")?;
        let digest = hex(&Sha256::digest(snapshot.lock_identity.as_bytes()));
        for _ in 0..QUARANTINE_ATTEMPTS {
            let tombstone = parent.join(format!("{TOMBSTONE_PREFIX}{digest}-{}", crate::rand_hex(8)));
            match fs::rename(lock, &tombstone) {
                Ok(()) => {}
                Err(e) => match e.raw_os_error() {
                    Some(libc::EEXIST) | Some(libc::ENOTEMPTY) => continue,
                    Some(libc::ENOENT) | Some(libc::EISDIR) | Some(libc::ENOTDIR) => return Ok(None),
                    Some(libc::EPERM) if fs::symlink_metadata(&tombstone).is_ok() => continue,
                    _ => return Err(e.to_string()),
                },
            }
            return match create_lock_inside_guard(agent_dir, lock, owner_id) {
                Ok(owned) => Ok(Some(owned)),
                Err(CreateError::Exists) => Ok(None),
                Err(CreateError::Other(e)) => Err(e),
            };
        }
        Err(format!("Broker lock quarantine namespace is saturated for {}", lock.display()))
    })?
}

fn wait_for_discovery(agent_dir: &Path, ttl_ms: u64) -> Result<Option<BrokerDiscovery>, String> {
    let deadline = Instant::now() + STARTUP_WAIT;
    while Instant::now() < deadline {
        if let Some(live) = read_discovery(agent_dir, ttl_ms)? {
            return Ok(Some(live));
        }
        std::thread::sleep(STARTUP_RETRY);
    }
    read_discovery(agent_dir, ttl_ms)
}

/// 소유 잠금 획득 실패 사유: 잠금 거절(`BrokerLockRefusedError`)과 일반 오류를 구분한다.
#[derive(Clone, Debug)]
pub enum AcquireError {
    LockRefused(BrokerLockRefusedError),
    Other(String),
}

impl AcquireError {
    pub fn message(&self) -> &str {
        match self {
            AcquireError::LockRefused(e) => &e.message,
            AcquireError::Other(m) => m,
        }
    }
}

/// 다른 소유자 때문에 기동을 거절할 때 쓰는 구조화 거절 오류(원본 4390-4411 + `lock-refusal.ts`).
fn refusal_error(lock: &Path, current: &LockSnapshot, host_id: &str) -> BrokerLockRefusedError {
    let (code, message) = match current.owner_host_id.as_deref() {
        None => (
            BrokerLockRefusalCode::HostUnqualified,
            format!(
                "Broker lock owner is host-unqualified (pid {}); refusing automatic recovery because its host cannot be verified. Stop every broker using this agent directory on all hosts and follow https://github.com/Yeachan-Heo/gajae-code/blob/dev/docs/sdk.md#recovering-legacy-broker-locks",
                current.pid
            ),
        ),
        Some(other) if other != host_id => (
            BrokerLockRefusalCode::ForeignHost,
            format!("Broker lock owner is attributed to a different host (pid {}); refusing automatic recovery because its liveness cannot be verified from this host.", current.pid),
        ),
        Some(_) => (
            BrokerLockRefusalCode::LiveOwner,
            format!("Broker lock is held by a live owner (pid {})", current.pid),
        ),
    };
    BrokerLockRefusedError {
        message,
        lock_path: lock.display().to_string(),
        code,
        owner_pid: current.pid,
    }
}

/// 원본 `start()`의 잠금 획득 루프(4352-4414): 잠금 거절 시 구조화된 [`BrokerLockRefusedError`]를 돌려준다.
pub fn acquire_ownership_detailed(agent_dir: &Path, owner_id: &str, ttl_ms: u64) -> Result<Acquired, AcquireError> {
    let lock = lock_path(agent_dir);
    let parent = lock.parent().ok_or_else(|| AcquireError::Other("broker lock has no parent".into()))?;
    fs::DirBuilder::new().recursive(true).mode(0o700).create(parent).map_err(|e| AcquireError::Other(e.to_string()))?;
    loop {
        match with_reclaim_guard(agent_dir, || create_lock_inside_guard(agent_dir, &lock, owner_id)).map_err(AcquireError::Other)? {
            Ok(owned) => return Ok(Acquired::Owned(owned)),
            Err(CreateError::Exists) => {}
            Err(CreateError::Other(e)) => return Err(AcquireError::Other(e)),
        }
        if let Some(live) = read_discovery(agent_dir, ttl_ms).map_err(AcquireError::Other)? {
            crate::log_info(&format!("sdk broker: lock contention, yielding to the live broker owner (ownerId={}, pid={}); this process exits without owning discovery", live.owner_id, live.pid));
            return Ok(Acquired::Yielded(live));
        }
        let Some(snapshot) = read_lock(&lock).map_err(AcquireError::Other)? else { continue };
        let host = broker_lock_host_identity(agent_dir).map_err(AcquireError::Other)?;
        if owner_alive(&snapshot, Some(&host.owner_host_id)) {
            if let Some(starting) = wait_for_discovery(agent_dir, ttl_ms).map_err(AcquireError::Other)? {
                crate::log_info(&format!("sdk broker: lock contention, yielding to the broker that just started (ownerId={}, pid={}); this process exits without owning discovery", starting.owner_id, starting.pid));
                return Ok(Acquired::Yielded(starting));
            }
            match read_lock(&lock).map_err(AcquireError::Other)? {
                Some(current) if current.identity == snapshot.identity && owner_alive(&current, Some(&host.owner_host_id)) => {
                    let err = refusal_error(&lock, &current, &host.owner_host_id);
                    crate::log_warn(&format!("sdk broker: lock contention, refusing to start because {} is held by pid {}", lock.display(), current.pid));
                    return Err(AcquireError::LockRefused(err));
                }
                _ => continue,
            }
        }
        if let Some(owned) = reclaim_stale_lock(agent_dir, &lock, owner_id, &snapshot).map_err(AcquireError::Other)? {
            return Ok(Acquired::Owned(owned));
        }
    }
}

/// 원본 `start()`의 잠금 획득 루프(문자열 오류 래퍼).
pub fn acquire_ownership(agent_dir: &Path, owner_id: &str, ttl_ms: u64) -> Result<Acquired, String> {
    acquire_ownership_detailed(agent_dir, owner_id, ttl_ms).map_err(|e| e.message().to_string())
}

/// 원본 `#hasCanonicalLockOwnership`: 내 잠금이 그대로 내 것인가.
pub fn has_canonical_ownership(owned: &OwnedLock) -> bool {
    match read_lock(&owned.path) {
        Ok(Some(current)) => {
            current.identity == format!("owner:{}", owned.owner_id) && current.lock_identity == owned.lock_identity && current.pid == i64::from(std::process::id()) && current.incarnation.as_deref() == Some(owned.incarnation.as_str())
        }
        _ => false,
    }
}

/// 원본 `#releaseOwnedLock`: 내 잠금일 때만 기록과 디렉터리를 지운다.
pub fn release_owned(owned: &OwnedLock) -> Result<(), String> {
    let Some(current) = read_lock(&owned.path)? else { return Ok(()) };
    if current.owner_id.as_deref() != Some(owned.owner_id.as_str()) || current.lock_identity != owned.lock_identity || current.incarnation.as_deref() != Some(owned.incarnation.as_str()) {
        return Ok(());
    }
    for step in [fs::remove_file(owned.path.join(LOCK_RECORD)), fs::remove_dir(&owned.path)] {
        match step {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

/// 잔해 하나를 지워도 되는지(원본 `classifyBrokerLockArtifact`의 판정 이름).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArtifactVerdict {
    Abandoned,
    WithinGrace,
    OwnerAlive,
    OwnerRecordUnreadable,
    OwnerRecordMissing,
    NotADirectory,
}

fn classify_artifact(directory: &Path, name: &str, now: f64, grace_ms: u64, current_host: Option<&str>, alive: &dyn Fn(i64) -> bool, incarnation_of: &dyn Fn(i64) -> Option<String>) -> std::io::Result<ArtifactVerdict> {
    let target = directory.join(name);
    let meta = fs::symlink_metadata(&target)?;
    if !meta.is_dir() {
        return Ok(ArtifactVerdict::NotADirectory);
    }
    let mtime_ms = meta.mtime() as f64 * 1000.0 + meta.mtime_nsec() as f64 / 1e6;
    if now - mtime_ms < grace_ms as f64 {
        return Ok(ArtifactVerdict::WithinGrace);
    }
    let raw = match fs::read_to_string(target.join(LOCK_RECORD)) {
        Ok(raw) => raw,
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound) || e.raw_os_error() == Some(libc::ENOTDIR) => {
            if !name.starts_with(TOMBSTONE_PREFIX) {
                return Ok(ArtifactVerdict::Abandoned);
            }
            return Ok(match fs::read_dir(&target) {
                Ok(mut entries) => {
                    if entries.next().is_none() {
                        ArtifactVerdict::Abandoned
                    } else {
                        ArtifactVerdict::OwnerRecordMissing
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(e),
                Err(_) => ArtifactVerdict::OwnerRecordUnreadable,
            });
        }
        Err(_) => return Ok(ArtifactVerdict::OwnerRecordUnreadable),
    };
    let Ok(Value::Object(owner)) = serde_json::from_str::<Value>(&raw) else { return Ok(ArtifactVerdict::OwnerRecordUnreadable) };
    let Some(pid) = owner.get("pid").and_then(Value::as_f64).filter(|p| p.fract() == 0.0 && *p > 0.0) else { return Ok(ArtifactVerdict::OwnerRecordUnreadable) };
    let snapshot = LockSnapshot {
        owner_id: None,
        pid: pid as i64,
        incarnation: owner.get("incarnation").and_then(Value::as_str).filter(|i| is_process_incarnation(i)).map(str::to_string),
        owner_host_id: owner.get("ownerHostId").and_then(Value::as_str).map(str::to_string),
        identity: String::new(),
        lock_identity: String::new(),
    };
    Ok(if owner_alive_with(&snapshot, current_host, alive, incarnation_of) { ArtifactVerdict::OwnerAlive } else { ArtifactVerdict::Abandoned })
}

/// 원본 `reapStaleBrokerLockArtifacts`: 증명된 죽은 소유자의 낡은 잔해만 지운다. 애매하면 남긴다. 지운 경로를 돌려준다.
pub fn reap_stale_artifacts(agent_dir: &Path, now: f64, grace_ms: u64) -> std::io::Result<Vec<PathBuf>> {
    let directory = agent_dir.join("sdk");
    let current_host = broker_lock_host_identity(agent_dir).ok().map(|h| h.owner_host_id);
    let names = match fs::read_dir(&directory) {
        Ok(entries) => entries.filter_map(Result::ok).map(|e| e.file_name().to_string_lossy().into_owned()).collect::<Vec<_>>(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ENOTDIR) => return Ok(vec![]),
        Err(e) => return Err(e),
    };
    let mut removed = vec![];
    for name in names {
        if !(name.starts_with(TOMBSTONE_PREFIX) || BACKUP_PREFIXES.iter().any(|p| name.starts_with(p))) {
            continue;
        }
        let verdict = match classify_artifact(&directory, &name, now, grace_ms, current_host.as_deref(), &|pid| pid_alive(pid as f64), &|pid| process_incarnation(pid as f64)) {
            Ok(v) => v,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => ArtifactVerdict::OwnerRecordUnreadable,
        };
        if verdict != ArtifactVerdict::Abandoned {
            continue;
        }
        let target = directory.join(&name);
        match fs::remove_dir_all(&target) {
            Ok(()) => removed.push(target),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {}
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(pid: i64, host: Option<&str>, incarnation: Option<&str>) -> LockSnapshot {
        LockSnapshot { owner_id: Some("o".into()), pid, incarnation: incarnation.map(str::to_string), owner_host_id: host.map(str::to_string), identity: "owner:o".into(), lock_identity: "1:1".into() }
    }

    #[test]
    fn foreign_and_unqualified_owners_are_never_reclaimed() {
        let dead = |_: i64| false;
        let none = |_: i64| None;
        assert!(owner_alive_with(&snap(5, None, None), Some("h"), &dead, &none), "host id 없는 기록은 살아 있다고 본다");
        assert!(owner_alive_with(&snap(5, Some("other"), None), Some("h"), &dead, &none), "다른 호스트 기록은 살아 있다고 본다");
        assert!(owner_alive_with(&snap(5, Some("h"), None), None, &dead, &none), "내 host id를 모르면 어떤 기록도 맞출 수 없다");
        assert!(!owner_alive_with(&snap(5, Some("h"), None), Some("h"), &dead, &none), "내 호스트의 죽은 pid는 회수 대상");
        assert!(!owner_alive_with(&snap(0, Some("h"), None), Some("h"), &|_| true, &none), "읽을 수 없는 기록(pid 0)은 회수 대상");
    }

    #[test]
    fn reused_pid_is_dead_but_unknown_incarnation_is_alive() {
        let alive = |_: i64| true;
        assert!(!owner_alive_with(&snap(5, Some("h"), Some("linux:1")), Some("h"), &alive, &|_| Some("linux:2".into())), "시작 틱이 다르면 pid 재사용");
        assert!(owner_alive_with(&snap(5, Some("h"), Some("linux:1")), Some("h"), &alive, &|_| Some("linux:1".into())));
        assert!(owner_alive_with(&snap(5, Some("h"), Some("linux:1")), Some("h"), &alive, &|_| None), "incarnation을 못 읽으면 살아 있다고 본다");
    }

    #[test]
    fn incarnation_grammar() {
        assert!(is_process_incarnation("linux:258584310"));
        assert!(is_process_incarnation("darwin:12:3"));
        assert!(is_process_incarnation("windows:0"));
        assert!(!is_process_incarnation("linux:"));
        assert!(!is_process_incarnation("darwin:0:1"));
        assert!(!is_process_incarnation("windows:01"));
        assert!(!is_process_incarnation("plan9:1"));
    }

    #[test]
    fn unreadable_record_gets_content_identity() {
        let a = snapshot_from("not json", "1:1".into());
        let b = snapshot_from("not json!", "1:1".into());
        assert_eq!(a.pid, 0);
        assert!(a.identity.starts_with("contents:"));
        assert_ne!(a.identity, b.identity);
    }
}

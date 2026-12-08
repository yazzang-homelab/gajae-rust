//! Session ownership core: one persisted session is open for writing in one live process.
//!
//! Ported 1:1 from upstream `packages/coding-agent/src/session/session-ownership.ts`.
//! A claim is a kernel lock on `<trusted home>/.gjc/runtime/session-owners/<key>.session-owner`
//! backed by `crate::file_lock`, with a small holder record (`<key>.owner.json`) beside it.

pub mod holder;
pub mod layout;
pub mod mode;
pub mod operator_error;
pub mod runtime_dir;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::file_lock::{
    FileLock, FileLockAcquireResult, FileLockAcquireStatus, FileLockFailure, FileLockProbeResult,
    FileLockProbeState, FileLockPruneResult, FileLockPruneStatus, probe_file_lock,
    prune_file_lock, try_acquire_file_lock,
};
use crate::ownership_stats::record_session_ownership_counts;
use crate::paths::Paths;

pub use holder::{
    ForkCommandOptions, SESSION_OWNER_SURFACES, SessionHeldError, SessionHeldWarning,
    SessionOwnerBaseSurface, SessionOwnerHolder, SessionOwnerHolderSummary, SessionOwnerSurface,
    is_safe_session_host, is_safe_session_id, is_session_owner_surface, session_held_fork_command,
    session_held_forked_notice, session_held_warning, session_owner_holder_marker,
    session_owner_holder_phrase, session_owner_holder_summary,
    session_owner_holder_summary_from_value,
};
pub use layout::{
    SESSION_OWNER_RECORD_SUFFIX, SESSION_OWNER_SIDECAR_SUFFIX, SESSION_OWNERS_RELATIVE_DIR,
    SessionOwnerEntryCounts, SessionOwnerEntryKind, classify_session_owner_entry,
    count_session_owner_entries, is_valid_session_owner_key_name, session_owners_relative_path,
};
pub use mode::{
    DEFAULT_SESSION_OWNERSHIP_MODE, ProjectDotenvSnapshot, SESSION_OWNERSHIP_ENV,
    SESSION_OWNERSHIP_MODES, SessionOwnershipMode, SessionOwnershipSettingSource,
    drop_project_supplied_session_ownership_override, live_session_ownership_mode,
    live_session_ownership_mode_for, reset_session_ownership_mode_for_tests,
    resolve_session_ownership_mode, session_ownership_mode, session_ownership_mode_for,
    session_ownership_override_was_read, set_session_ownership_setting_source,
    trusted_session_ownership_override,
};
pub use operator_error::{OperatorError, compose_operator_message, find_operator_message};
use runtime_dir::{
    RuntimeLockDirectory, assert_append_lock_home_not_shared_writable, assert_no_reparse_below,
    assert_runtime_lock_directory_unchanged, canonical_path_sync, errno_str, parse_encoded_errno,
    prepare_runtime_lock_directory,
};

const RECORD_VERSION: u64 = 1;
const RECORD_MAX_BYTES: u64 = 4096;
/// Every native call answers within this budget, or reports `timed_out`.
pub const NATIVE_BUDGET_MS: i64 = 2_000;
const PROBE_CONCURRENCY: usize = 16;
/// The claim protocol this gjc speaks (2: checks after locking that the sidecar is still at path).
pub const OWNER_PROTOCOL: u32 = 2;
/// Optional file in the owners directory naming the lowest claim protocol allowed.
pub const REQUIRED_PROTOCOL_FILE: &str = "required-protocol";
/// Free sidecar whose transcript is gone qualifies once untouched for 7 days.
pub const PRUNE_MIN_AGE_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// How long a sidecar stays marked before removal (24h).
pub const PRUNE_MARK_GRACE_MS: i64 = 24 * 60 * 60 * 1000;
const PRUNE_BATCH: usize = 16;
const PRUNE_START_DELAY_MS: u64 = 60_000;
const PRUNE_INTERVAL_MS: u64 = 24 * 60 * 60 * 1000;
const PRUNE_SWEEP_LIMIT: usize = 64;

/// Stable-unsafe `in_use` codes that latch pruning off for the rest of this process (#8224).
/// Transient codes (`file_server_running`, `process_list_unreadable`, `open_elsewhere`, etc.)
/// stop only the current sweep.
const PRUNE_BLIND_CODES: &[&str] =
    &["nested_pid_namespace", "non_local_filesystem", "proc_hides_processes"];

fn is_plain_key(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && !id.starts_with("h-")
        && id.bytes().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

fn is_safe_version(version: &str) -> bool {
    (1..=64).contains(&version.len())
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-'))
}

fn safe_instant(value: &str) -> Option<String> {
    if value.len() > 64 || !value.ends_with('Z') {
        return None;
    }
    let dt = DateTime::parse_from_rfc3339(value).ok()?;
    let utc = dt.with_timezone(&Utc);
    Some(utc.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn current_hostname() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: `buf` is a writable buffer of length 256.
        if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            if let Ok(s) = std::str::from_utf8(&buf[..end])
                && !s.is_empty()
            {
                return s.to_string();
            }
        }
    }
    std::env::var("HOSTNAME").unwrap_or_else(|_| "localhost".to_string())
}

/// Process liveness observation mirroring upstream `observeProcess(pid, expectedIncarnation)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessObservation {
    Alive,
    Exited,
    Uncertain,
}

/// Read Linux `/proc/<pid>/stat` state character and start time ticks.
#[cfg(target_os = "linux")]
fn read_linux_proc_state_and_start(pid: u32) -> Option<(char, String)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let start = gjc_sdk_state::process::parse_proc_start_time(&stat)?;
    let close = stat.rfind(')')?;
    let state = stat.get(close + 2..)?.chars().next()?;
    Some((state, start))
}

/// Only ESRCH, zombie matching incarnation, or a changed readable incarnation proves exit.
pub fn observe_process(pid: u32, expected_incarnation: Option<&str>) -> ProcessObservation {
    if pid == 0 || pid > i32::MAX as u32 {
        return ProcessObservation::Uncertain;
    }
    #[cfg(unix)]
    {
        // SAFETY: signal 0 checks process existence only.
        if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
            return match io::Error::last_os_error().raw_os_error() {
                Some(libc::ESRCH) => ProcessObservation::Exited,
                _ => ProcessObservation::Uncertain,
            };
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Some((state, start)) = read_linux_proc_state_and_start(pid)
            && state == 'Z'
            && expected_incarnation == Some(format!("linux:{start}").as_str())
        {
            return ProcessObservation::Exited;
        }
    }
    let Some(expected) = expected_incarnation else {
        return ProcessObservation::Uncertain;
    };
    let Some(actual) = gjc_sdk_state::process::process_incarnation(f64::from(pid)) else {
        return ProcessObservation::Uncertain;
    };
    if actual == expected { ProcessObservation::Alive } else { ProcessObservation::Exited }
}

/// Why a claim failed open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailOpenReason {
    Unavailable,
    TimedOut,
}

impl FailOpenReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::TimedOut => "timed_out",
        }
    }
}

/// A failure that refuses the session, as the append lock refuses it (fail-closed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionOwnershipError {
    pub code: String,
    pub errno: Option<String>,
    pub operator_message: String,
}

impl SessionOwnershipError {
    pub fn new(code: impl Into<String>, errno: Option<String>) -> Self {
        let code = code.into();
        let operator_message = match code.as_str() {
            "owners_protocol_newer" => "A newer version of GJC changed how it records which process has a session open, so this version did not open the session for writing. Update GJC to open it.",
            "owners_protocol_unreadable" => "GJC could not read .gjc/runtime/session-owners/required-protocol in your home directory, so the session was not opened for writing. Only a newer version of GJC writes that file: update GJC, or remove the file if no version of GJC wrote it.",
            _ => "gjc could not check safely whether another process has this session open, so it was not opened for writing. Check that .gjc/runtime in your home directory belongs to you and is writable.",
        }
        .to_string();
        Self { code, errno, operator_message }
    }
}

impl fmt::Display for SessionOwnershipError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "session_ownership_failed: {}", self.code)
    }
}

impl std::error::Error for SessionOwnershipError {}

impl OperatorError for SessionOwnershipError {
    fn machine_code(&self) -> &str {
        &self.code
    }
    fn operator_message(&self) -> Option<&str> {
        Some(&self.operator_message)
    }
}

impl OperatorError for SessionHeldError {
    fn machine_code(&self) -> &str {
        Self::CODE
    }
    fn operator_message(&self) -> Option<&str> {
        Some(&self.operator_message)
    }
}

fn directory_failure(err: &str) -> SessionOwnershipError {
    if let Some(errno) = parse_encoded_errno(err) {
        SessionOwnershipError::new("owners_directory_io", Some(errno.to_string()))
    } else {
        SessionOwnershipError::new("owners_directory_unsafe", None)
    }
}

// =============================================================================
// Process surface & version
// =============================================================================

static PROCESS_SURFACE: LazyLock<Mutex<SessionOwnerBaseSurface>> =
    LazyLock::new(|| Mutex::new(SessionOwnerBaseSurface::Sdk));
static PROCESS_VERSION: LazyLock<Mutex<String>> =
    LazyLock::new(|| Mutex::new(env!("CARGO_PKG_VERSION").to_string()));

pub fn set_session_owner_surface(surface: SessionOwnerBaseSurface) {
    *PROCESS_SURFACE.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = surface;
}

pub fn session_owner_surface() -> SessionOwnerBaseSurface {
    *PROCESS_SURFACE.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Set the GJC version string written into `.owner.json` records and stats reports.
pub fn set_session_owner_gjc_version(version: impl Into<String>) {
    *PROCESS_VERSION.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = version.into();
}

pub fn session_owner_gjc_version() -> String {
    PROCESS_VERSION.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

// =============================================================================
// Key and directory
// =============================================================================

/// Sidecar key for `session_id`: itself when plain lowercase `[a-z0-9_-]{1,128}` not starting
/// with `h-`, otherwise `h-<first 32 hex chars of sha256(session_id)>`.
pub fn session_owner_key(session_id: &str) -> Result<String, String> {
    if session_id.is_empty() {
        return Err("session id must not be empty".to_string());
    }
    if is_plain_key(session_id) {
        return Ok(session_id.to_string());
    }
    let hash = Sha256::digest(session_id.as_bytes());
    let hex: String = hash[..16].iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("h-{hex}"))
}

fn trusted_home() -> Result<PathBuf, String> {
    if let Some(home) = mode::test_home_override() {
        return Ok(canonical_path_sync(&home));
    }
    let paths = Paths::from_env()?;
    Ok(canonical_path_sync(paths.home()))
}

pub fn session_owners_directory() -> Result<PathBuf, String> {
    Ok(trusted_home()?.join(session_owners_relative_path()))
}

/// Append lock's checks without creating anything; `Ok(None)` when no claim was ever made here.
fn inspect_owners_directory() -> Result<Option<PathBuf>, String> {
    let home = trusted_home()?;
    assert_append_lock_home_not_shared_writable(&home)?;
    let owners = home.join(session_owners_relative_path());
    assert_no_reparse_below(&home, &owners)?;
    match fs::symlink_metadata(&owners) {
        Ok(meta) => {
            if !meta.is_dir() || meta.file_type().is_symlink() {
                return Err("session_owners_not_directory".to_string());
            }
            Ok(Some(owners))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("errno:{}:{}", errno_str(&e), e)),
    }
}

fn assert_owners_directory_unchanged(dir: &RuntimeLockDirectory) -> Result<(), SessionOwnershipError> {
    assert_runtime_lock_directory_unchanged(&dir.directories, "owners_directory_changed", &dir.label)
        .map_err(|_| SessionOwnershipError::new("owners_directory_changed", None))
}

// =============================================================================
// Required claim protocol file
// =============================================================================

/// Lowest claim protocol `owners` allows: `Some(1)` when absent, `None` when unreadable/invalid.
pub fn required_owner_protocol(owners: &Path) -> Option<u32> {
    let path = owners.join(REQUIRED_PROTOCOL_FILE);
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    let mut file = match opts.open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Some(1),
        Err(_) => return None,
    };
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut buf = [0u8; 17];
    let mut total = 0usize;
    loop {
        match file.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => {
                total += n;
                if total > 16 {
                    return None;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    let text = std::str::from_utf8(&buf[..total]).ok()?;
    let trimmed = text.trim_end();
    if trimmed.is_empty()
        || trimmed.len() > 9
        || trimmed.starts_with('0')
        || !trimmed.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    trimmed.parse::<u32>().ok()
}

fn assert_owner_protocol_allowed(owners: &Path) -> Result<(), SessionOwnershipError> {
    match required_owner_protocol(owners) {
        None => Err(SessionOwnershipError::new("owners_protocol_unreadable", None)),
        Some(req) if req > OWNER_PROTOCOL => {
            Err(SessionOwnershipError::new("owners_protocol_newer", None))
        }
        Some(_) => Ok(()),
    }
}

// =============================================================================
// Holder record (.owner.json)
// =============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OwnerRecord {
    v: u64,
    session_id: String,
    claim_nonce: String,
    pid: u32,
    process_incarnation: Option<String>,
    surface: SessionOwnerSurface,
    host: String,
    gjc_version: String,
    claimed_at: String,
}

fn parse_record(text: &str) -> Option<OwnerRecord> {
    let val: serde_json::Value = serde_json::from_str(text).ok()?;
    let obj = val.as_object()?;
    if obj.get("v")?.as_u64()? != RECORD_VERSION {
        return None;
    }
    let session_id = obj.get("sessionId")?.as_str()?.to_string();
    let claim_nonce = obj.get("claimNonce")?.as_str()?.to_string();
    let pid_u64 = obj.get("pid")?.as_u64()?;
    if pid_u64 == 0 || pid_u64 > u64::from(u32::MAX) {
        return None;
    }
    let process_incarnation = match obj.get("processIncarnation")? {
        serde_json::Value::Null => None,
        serde_json::Value::String(s) => Some(s.clone()),
        _ => return None,
    };
    let surface = SessionOwnerSurface::parse(obj.get("surface")?.as_str()?)?;
    let host = obj.get("host")?.as_str()?.to_string();
    if host.len() > 255 {
        return None;
    }
    let gjc_version = obj.get("gjcVersion")?.as_str()?.to_string();
    let claimed_at = obj.get("claimedAt")?.as_str()?.to_string();
    if claimed_at.len() > 64 {
        return None;
    }
    Some(OwnerRecord {
        v: RECORD_VERSION,
        session_id,
        claim_nonce,
        pid: pid_u64 as u32,
        process_incarnation,
        surface,
        host,
        gjc_version,
        claimed_at,
    })
}

fn read_record(record_path: &Path) -> Option<OwnerRecord> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    let file = opts.open(record_path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > RECORD_MAX_BYTES {
        return None;
    }
    #[cfg(unix)]
    {
        // SAFETY: getuid has no preconditions.
        if meta.uid() != unsafe { libc::getuid() } {
            return None;
        }
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(RECORD_MAX_BYTES + 1).read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > RECORD_MAX_BYTES {
        return None;
    }
    let text = std::str::from_utf8(&buf).ok()?;
    parse_record(text)
}

fn write_record(record_path: &Path, record: &OwnerRecord) -> io::Result<()> {
    let temp_name = format!(
        "{}.{}.tmp",
        record_path.file_name().unwrap_or_default().to_string_lossy(),
        record.claim_nonce
    );
    let temp = record_path.with_file_name(temp_name);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        opts.mode(0o600);
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut published = false;
    let res = (|| -> io::Result<()> {
        let mut f = opts.open(&temp)?;
        let bytes = serde_json::to_vec(record)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        f.write_all(&bytes)?;
        drop(f);
        fs::rename(&temp, record_path)?;
        published = true;
        Ok(())
    })();
    if !published {
        let _ = fs::remove_file(&temp);
    }
    res
}

fn verified_holder(record: Option<&OwnerRecord>, session_id: &str) -> Option<SessionOwnerHolder> {
    let record = record?;
    if record.session_id != session_id {
        return None;
    }
    let gjc_version = is_safe_version(&record.gjc_version).then(|| record.gjc_version.clone());
    let claimed_at = safe_instant(&record.claimed_at);
    let base = SessionOwnerHolder {
        surface: record.surface,
        pid: record.pid,
        host: None,
        gjc_version,
        claimed_at,
    };
    if observe_process(record.pid, record.process_incarnation.as_deref()) == ProcessObservation::Alive
    {
        return Some(base);
    }
    if record.host == current_hostname() || !is_safe_session_host(&record.host) {
        return None;
    }
    Some(SessionOwnerHolder { host: Some(record.host.clone()), ..base })
}

// =============================================================================
// Counters (18 upstream counters)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionOwnershipCounter {
    ClaimTaken,
    ClaimReleased,
    ClaimConflict,
    FailOpen,
    FailOpenUnsupportedPlatform,
    FailOpenEnolck,
    FailOpenEnotsup,
    FailOpenTimedOut,
    FailOpenOther,
    ClaimFailed,
    HeldAtExit,
    HeldAtSignalExit,
    ReleaseAfterDeferredTimeout,
    WriteWhileHeld,
    WriteWithoutClaim,
    ClaimsAbandoned,
    BindOutsideTransition,
    TargetStagedOutsideTransition,
}

impl SessionOwnershipCounter {
    pub const ALL: &'static [Self] = &[
        Self::ClaimTaken,
        Self::ClaimReleased,
        Self::ClaimConflict,
        Self::FailOpen,
        Self::FailOpenUnsupportedPlatform,
        Self::FailOpenEnolck,
        Self::FailOpenEnotsup,
        Self::FailOpenTimedOut,
        Self::FailOpenOther,
        Self::ClaimFailed,
        Self::HeldAtExit,
        Self::HeldAtSignalExit,
        Self::ReleaseAfterDeferredTimeout,
        Self::WriteWhileHeld,
        Self::WriteWithoutClaim,
        Self::ClaimsAbandoned,
        Self::BindOutsideTransition,
        Self::TargetStagedOutsideTransition,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClaimTaken => "claim_taken",
            Self::ClaimReleased => "claim_released",
            Self::ClaimConflict => "claim_conflict",
            Self::FailOpen => "fail_open",
            Self::FailOpenUnsupportedPlatform => "fail_open_unsupported_platform",
            Self::FailOpenEnolck => "fail_open_enolck",
            Self::FailOpenEnotsup => "fail_open_enotsup",
            Self::FailOpenTimedOut => "fail_open_timed_out",
            Self::FailOpenOther => "fail_open_other",
            Self::ClaimFailed => "claim_failed",
            Self::HeldAtExit => "held_at_exit",
            Self::HeldAtSignalExit => "held_at_signal_exit",
            Self::ReleaseAfterDeferredTimeout => "release_after_deferred_timeout",
            Self::WriteWhileHeld => "write_while_held",
            Self::WriteWithoutClaim => "write_without_claim",
            Self::ClaimsAbandoned => "claims_abandoned",
            Self::BindOutsideTransition => "bind_outside_transition",
            Self::TargetStagedOutsideTransition => "target_staged_outside_transition",
        }
    }
}

// =============================================================================
// Pluggable Lock Backend (for testing fail-open / timeout / prune paths)
// =============================================================================

pub trait SessionOwnerLockBackend: Send + Sync {
    fn try_acquire<'a>(
        &'a self,
        sidecar: PathBuf,
        timeout_ms: i64,
        record: Option<PathBuf>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = FileLockAcquireResult> + Send + 'a>>;

    fn probe<'a>(
        &'a self,
        sidecar: PathBuf,
        timeout_ms: i64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = FileLockProbeResult> + Send + 'a>>;

    fn prune<'a>(
        &'a self,
        sidecar: PathBuf,
        min_age_ms: i64,
        record: PathBuf,
        timeout_ms: i64,
        mark_grace_ms: i64,
    ) -> Option<std::pin::Pin<Box<dyn std::future::Future<Output = FileLockPruneResult> + Send + 'a>>>;
}

struct NativeLockBackend;

impl SessionOwnerLockBackend for NativeLockBackend {
    fn try_acquire<'a>(
        &'a self,
        sidecar: PathBuf,
        timeout_ms: i64,
        record: Option<PathBuf>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = FileLockAcquireResult> + Send + 'a>> {
        Box::pin(async move { try_acquire_file_lock(sidecar, Some(timeout_ms), record).await })
    }

    fn probe<'a>(
        &'a self,
        sidecar: PathBuf,
        timeout_ms: i64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = FileLockProbeResult> + Send + 'a>> {
        Box::pin(async move { probe_file_lock(sidecar, Some(timeout_ms)).await })
    }

    fn prune<'a>(
        &'a self,
        sidecar: PathBuf,
        min_age_ms: i64,
        record: PathBuf,
        timeout_ms: i64,
        mark_grace_ms: i64,
    ) -> Option<std::pin::Pin<Box<dyn std::future::Future<Output = FileLockPruneResult> + Send + 'a>>> {
        Some(Box::pin(async move {
            prune_file_lock(sidecar, min_age_ms, Some(record), Some(timeout_ms), Some(mark_grace_ms))
                .await
        }))
    }
}

static CUSTOM_BACKEND: LazyLock<Mutex<Option<Arc<dyn SessionOwnerLockBackend>>>> =
    LazyLock::new(|| Mutex::new(None));

/// Test-only: replace the native lock backend to exercise fail-open, timeout, and prune paths.
pub fn set_lock_backend_for_tests(backend: Option<Arc<dyn SessionOwnerLockBackend>>) {
    *CUSTOM_BACKEND.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = backend;
}

fn active_backend() -> Arc<dyn SessionOwnerLockBackend> {
    CUSTOM_BACKEND
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .unwrap_or_else(|| Arc::new(NativeLockBackend))
}

// =============================================================================
// Process-global registry
// =============================================================================

struct RegistryEntry {
    id: u64,
    session_id: String,
    surface: SessionOwnerSurface,
    nonce: String,
    claimed_at: String,
    record_path: PathBuf,
    lock: Option<FileLock>,
    holders: usize,
    admissions: HashSet<u64>,
    transcript: Option<PathBuf>,
}

struct FailOpenNoticeState {
    message: String,
    terminal: bool,
    delivered: bool,
}

/// Callback sink receiving one-shot session ownership fail-open notices.
pub type SessionOwnershipNoticeSink = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Default)]
struct SessionOwnerRegistry {
    next_id: u64,
    entries: HashMap<PathBuf, RegistryEntry>,
    pending: HashMap<PathBuf, Arc<tokio::sync::Notify>>,
    unavailable: Option<String>,
    counters: BTreeMap<SessionOwnershipCounter, u64>,
    persisted_counts: BTreeMap<SessionOwnershipCounter, u64>,
    exit_reason: Option<String>,
    fail_open_notice: Option<FailOpenNoticeState>,
    notice_sink: Option<SessionOwnershipNoticeSink>,
    prune_scheduled: bool,
    prune_generation: u64,
    prune_blind: bool,
}

static REGISTRY: LazyLock<Mutex<SessionOwnerRegistry>> =
    LazyLock::new(|| Mutex::new(SessionOwnerRegistry::default()));

/// Test-only: reset registry latches, counters, notice state, and release any leaked claims.
/// Returns `Err` if claims were leaked (after cleaning them up).
pub fn reset_session_ownership_for_tests() -> Result<(), String> {
    let leaked_count = {
        let mut reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        reg.unavailable = None;
        reg.exit_reason = None;
        reg.fail_open_notice = None;
        reg.notice_sink = None;
        reg.prune_scheduled = false;
        reg.prune_generation = reg.prune_generation.wrapping_add(1);
        reg.prune_blind = false;
        reg.counters.clear();
        reg.persisted_counts.clear();
        let leaked: Vec<RegistryEntry> = reg.entries.drain().map(|(_, v)| v).collect();
        let count = leaked.len();
        for mut entry in leaked {
            if let Some(mut lock) = entry.lock.take() {
                lock.release();
            }
        }
        count
    };
    if leaked_count > 0 {
        return Err(format!("{leaked_count} session claim(s) were never released"));
    }
    Ok(())
}

pub fn count_session_ownership_event(name: SessionOwnershipCounter, by: u64) {
    if by == 0 {
        return;
    }
    let mut reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    *reg.counters.entry(name).or_insert(0) += by;
}

pub fn session_ownership_counters() -> BTreeMap<SessionOwnershipCounter, u64> {
    let reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut snap = BTreeMap::new();
    for &name in SessionOwnershipCounter::ALL {
        snap.insert(name, reg.counters.get(&name).copied().unwrap_or(0));
    }
    snap
}

pub fn set_exit_reason(reason: &str) {
    let mut reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if reg.exit_reason.is_none() {
        reg.exit_reason = Some(reason.to_string());
    }
}

fn counters_db_path() -> Option<PathBuf> {
    if mode::test_home_override().is_some() {
        return mode::test_stats_db_path();
    }
    let paths = Paths::from_env().ok()?;
    Some(paths.data_dir().join("stats.db"))
}

/// Persist unwritten ownership counters to the local stats database.
/// When `at_exit` is true, any still-held claims are counted as `held_at_exit` or
/// `held_at_signal_exit` (for SIGINT/SIGTERM/SIGHUP).
pub fn persist_session_ownership_counters(at_exit: bool, gjc_version: &str) {
    let (delta, snapshot_after, notice_to_flush) = {
        let mut reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if at_exit && !reg.entries.is_empty() {
            let held_count = reg.entries.len() as u64;
            let signal_exit = matches!(
                reg.exit_reason.as_deref(),
                Some("SIGINT" | "SIGTERM" | "SIGHUP")
            );
            let counter = if signal_exit {
                SessionOwnershipCounter::HeldAtSignalExit
            } else {
                SessionOwnershipCounter::HeldAtExit
            };
            *reg.counters.entry(counter).or_insert(0) += held_count;
        }
        let notice = if at_exit {
            reg.fail_open_notice.as_mut().and_then(|n| {
                if !n.delivered {
                    n.delivered = true;
                    Some(n.message.clone())
                } else {
                    None
                }
            })
        } else {
            None
        };
        let mut delta: BTreeMap<String, u64> = BTreeMap::new();
        for (&name, &count) in &reg.counters {
            let prev = reg.persisted_counts.get(&name).copied().unwrap_or(0);
            if count > prev {
                delta.insert(name.as_str().to_string(), count - prev);
            }
        }
        (delta, reg.counters.clone(), notice)
    };
    if let Some(msg) = notice_to_flush {
        let _ = writeln!(io::stderr(), "warning: {msg}");
    }
    if delta.is_empty() {
        return;
    }
    let Some(db_path) = counters_db_path() else { return };
    let now_ms = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    if record_session_ownership_counts(&db_path, &delta, now_ms, gjc_version).is_ok() {
        let mut reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for (name, count) in snapshot_after {
            reg.persisted_counts.insert(name, count);
        }
    }
}

fn mark_unavailable(code: Option<String>) -> String {
    let mut reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(ref existing) = reg.unavailable {
        return existing.clone();
    }
    let latched = code.unwrap_or_else(|| "unavailable".to_string());
    reg.unavailable = Some(latched.clone());
    latched
}

// =============================================================================
// Claim Handle
// =============================================================================

#[derive(Debug)]
pub struct SessionOwnerClaim {
    handle_id: u64,
    entry_id: u64,
    sidecar: PathBuf,
    session_id: String,
    surface: SessionOwnerSurface,
    shared: bool,
    released: AtomicBool,
}

impl SessionOwnerClaim {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn surface(&self) -> SessionOwnerSurface {
        self.surface
    }

    pub fn shared(&self) -> bool {
        self.shared
    }

    pub fn is_released(&self) -> bool {
        self.released.load(Ordering::Acquire)
    }

    /// Drop this claim. Idempotent; the last claim of a session removes the holder record (if
    /// nonce matches), then unlocks.
    pub fn release(&self) {
        if self.released.swap(true, Ordering::AcqRel) {
            return;
        }
        let released_entry = {
            let mut reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(entry) = reg.entries.get_mut(&self.sidecar) else {
                return;
            };
            if entry.id != self.entry_id {
                return;
            }
            entry.admissions.remove(&self.handle_id);
            entry.holders = entry.holders.saturating_sub(1);
            if entry.holders > 0 {
                return;
            }
            let entry = reg.entries.remove(&self.sidecar);
            *reg.counters.entry(SessionOwnershipCounter::ClaimReleased).or_insert(0) += 1;
            entry
        };
        if let Some(mut entry) = released_entry {
            if read_record(&entry.record_path).is_some_and(|r| r.claim_nonce == entry.nonce) {
                let _ = fs::remove_file(&entry.record_path);
            }
            if let Some(mut lock) = entry.lock.take() {
                lock.release();
            }
        }
    }

    /// Release every admission claim sharing this lock except `self`.
    fn release_admissions(&self) {
        if self.is_released() {
            return;
        }
        let mut reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = reg.entries.get_mut(&self.sidecar) else { return };
        if entry.id != self.entry_id {
            return;
        }
        let to_drop: Vec<u64> =
            entry.admissions.iter().copied().filter(|&id| id != self.handle_id).collect();
        for id in to_drop {
            if entry.admissions.remove(&id) {
                entry.holders = entry.holders.saturating_sub(1);
            }
        }
    }

    /// Record `transcript` path in the sidecar if its first line names this session.
    fn record_transcript(&self, transcript: &Path) {
        if self.is_released() {
            return;
        }
        let should_check = {
            let reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            match reg.entries.get(&self.sidecar) {
                Some(entry) if entry.id == self.entry_id => {
                    entry.transcript.as_deref() != Some(transcript)
                }
                _ => false,
            }
        };
        if !should_check {
            return;
        }
        if !transcript_names_session(transcript, &self.session_id) {
            return;
        }
        {
            let mut reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(entry) = reg.entries.get_mut(&self.sidecar) else { return };
            if entry.id != self.entry_id || entry.transcript.as_deref() == Some(transcript) {
                return;
            }
            entry.transcript = Some(transcript.to_path_buf());
        }
        let _ = write_sidecar_transcript(&self.sidecar, transcript);
    }
}

/// Release admission cover claims for this session once the opener's own claim has landed.
pub fn release_session_admissions(claim: &SessionOwnerClaim) {
    claim.release_admissions();
}

/// Record the session's transcript path in the sidecar `claim` holds.
pub fn record_session_transcript(claim: &SessionOwnerClaim, transcript: &Path) {
    claim.record_transcript(transcript);
}

fn transcript_names_session(file: &Path, session_id: &str) -> bool {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    let mut f = match opts.open(file) {
        Ok(f) => f,
        Err(_) => return false,
    };
    let mut buf = vec![0u8; 64 * 1024];
    let n = match f.read(&mut buf) {
        Ok(n) => n,
        Err(_) => return false,
    };
    let slice = &buf[..n];
    let end = slice.iter().position(|&b| b == b'\n').unwrap_or(slice.len());
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&slice[..end]) else {
        return false;
    };
    val.get("type").and_then(serde_json::Value::as_str) == Some("session")
        && val.get("id").and_then(serde_json::Value::as_str) == Some(session_id)
}

fn write_sidecar_transcript(sidecar: &Path, transcript: &Path) -> io::Result<()> {
    if !transcript.is_absolute() {
        return Ok(());
    }
    #[cfg(unix)]
    let bytes = std::os::unix::ffi::OsStrExt::as_bytes(transcript.as_os_str());
    #[cfg(not(unix))]
    let owned = transcript.to_string_lossy().into_owned();
    #[cfg(not(unix))]
    let bytes = owned.as_bytes();
    if bytes.len() as u64 > RECORD_MAX_BYTES || bytes.contains(&0) {
        return Ok(());
    }
    let mut opts = OpenOptions::new();
    opts.write(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    let mut f = opts.open(sidecar)?;
    let meta = f.metadata()?;
    if !meta.is_file() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        // SAFETY: getuid has no preconditions.
        if meta.uid() != unsafe { libc::getuid() } {
            return Ok(());
        }
    }
    f.set_len(0)?;
    f.write_all(bytes)?;
    Ok(())
}

// =============================================================================
// Fail-open notices
// =============================================================================

fn fail_open_counter(reason: FailOpenReason, code: Option<&str>) -> SessionOwnershipCounter {
    if reason == FailOpenReason::TimedOut {
        return SessionOwnershipCounter::FailOpenTimedOut;
    }
    match code {
        Some("unsupported_platform") => SessionOwnershipCounter::FailOpenUnsupportedPlatform,
        Some("ENOLCK") => SessionOwnershipCounter::FailOpenEnolck,
        Some("ENOTSUP" | "EOPNOTSUPP") => SessionOwnershipCounter::FailOpenEnotsup,
        _ => SessionOwnershipCounter::FailOpenOther,
    }
}

fn fail_open(
    reason: FailOpenReason,
    code: Option<String>,
    counted: bool,
) -> SessionOwnerClaimResult {
    if counted {
        count_session_ownership_event(SessionOwnershipCounter::FailOpen, 1);
        count_session_ownership_event(fail_open_counter(reason, code.as_deref()), 1);
    }
    SessionOwnerClaimResult::Skipped { reason, code }
}

/// The fail-open notice of design §3.3, naming why the claim could not lock.
pub fn session_ownership_fail_open_notice(reason: FailOpenReason, code: Option<&str>) -> String {
    let why = match reason {
        FailOpenReason::TimedOut => "the lock timed out".to_string(),
        FailOpenReason::Unavailable => {
            if code == Some("unsupported_platform") {
                format!("session locks are not supported on {}", std::env::consts::OS)
            } else if let Some(c) = code {
                format!("the filesystem offers no usable lock: {c}")
            } else {
                "the filesystem offers no usable lock".to_string()
            }
        }
    };
    format!(
        "GJC can't check whether other processes have sessions open on this system ({why}). Sessions open as before."
    )
}

fn first_unsupported_platform_notice() -> bool {
    let Ok(owners) = session_owners_directory() else { return true };
    let Some(runtime_dir) = owners.parent() else { return true };
    let marker = runtime_dir.join("session-ownership-unsupported.notice");
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        opts.mode(0o600);
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    match opts.open(&marker) {
        Ok(_) => true,
        Err(e) => e.kind() != io::ErrorKind::AlreadyExists,
    }
}

/// Record a fail-open notice once per process (once per install for `unsupported_platform`)
/// when running under `enforce`.
pub fn note_session_ownership_fail_open(
    reason: FailOpenReason,
    code: Option<&str>,
    surface: SessionOwnerSurface,
    enforced: impl FnOnce() -> bool,
) {
    {
        let reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if reg.fail_open_notice.is_some() {
            return;
        }
    }
    if !enforced() {
        return;
    }
    let message = session_ownership_fail_open_notice(reason, code);
    let already_shown =
        code == Some("unsupported_platform") && !first_unsupported_platform_notice();
    let deliver_action = {
        let mut reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if reg.fail_open_notice.is_some() {
            return;
        }
        let terminal = surface.base == SessionOwnerBaseSurface::Terminal && !surface.subagent;
        reg.fail_open_notice = Some(FailOpenNoticeState {
            message: message.clone(),
            terminal,
            delivered: already_shown,
        });
        take_delivery_action(&mut reg)
    };
    run_delivery_action(deliver_action);
}

enum DeliveryAction {
    None,
    Sink(Arc<dyn Fn(&str) + Send + Sync>, String),
    Stderr(String),
}

fn take_delivery_action(reg: &mut SessionOwnerRegistry) -> DeliveryAction {
    let Some(ref mut notice) = reg.fail_open_notice else {
        return DeliveryAction::None;
    };
    if notice.delivered {
        return DeliveryAction::None;
    }
    if let Some(ref sink) = reg.notice_sink {
        notice.delivered = true;
        return DeliveryAction::Sink(sink.clone(), notice.message.clone());
    }
    if !notice.terminal {
        notice.delivered = true;
        return DeliveryAction::Stderr(notice.message.clone());
    }
    DeliveryAction::None
}

fn run_delivery_action(action: DeliveryAction) {
    match action {
        DeliveryAction::None => {}
        DeliveryAction::Sink(sink, msg) => sink(&msg),
        DeliveryAction::Stderr(msg) => {
            let _ = writeln!(io::stderr(), "warning: {msg}");
        }
    }
}

/// Register where the TUI shows the fail-open notice; delivers any pending notice immediately.
pub fn set_session_ownership_notice_sink(sink: Option<SessionOwnershipNoticeSink>) {
    let action = {
        let mut reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        reg.notice_sink = sink;
        take_delivery_action(&mut reg)
    };
    run_delivery_action(action);
}

// =============================================================================
// Claim and Probe
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimRepeat {
    Held,
    TimedOut,
}

#[derive(Debug, Clone, Copy)]
pub struct ClaimRequest {
    pub surface: SessionOwnerSurface,
    pub repeat: Option<ClaimRepeat>,
    pub admission: bool,
}

impl ClaimRequest {
    pub fn new(surface: impl Into<SessionOwnerSurface>) -> Self {
        Self { surface: surface.into(), repeat: None, admission: false }
    }
}

#[derive(Debug)]
pub enum SessionOwnerClaimResult {
    Claimed(SessionOwnerClaim),
    Held { holder: Option<SessionOwnerHolder> },
    Skipped { reason: FailOpenReason, code: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionOwnerProbe {
    Free,
    Held { self_held: bool, holder: Option<SessionOwnerHolder> },
    Unknown { reason: FileLockFailure, code: Option<String> },
}

fn self_holder(entry: &RegistryEntry) -> SessionOwnerHolder {
    SessionOwnerHolder {
        surface: entry.surface,
        pid: std::process::id(),
        host: None,
        gjc_version: Some(session_owner_gjc_version()),
        claimed_at: Some(entry.claimed_at.clone()),
    }
}

/// Claim `session_id` for this process. A session already held by this process is shared.
/// Throws `SessionOwnershipError` when the owners directory, protocol file, or lock fails closed;
/// only `unavailable` and `timed_out` fail open.
pub async fn claim_session_owner(
    session_id: &str,
    request: ClaimRequest,
) -> Result<SessionOwnerClaimResult, SessionOwnershipError> {
    let key = session_owner_key(session_id)
        .map_err(|_| SessionOwnershipError::new("invalid_session_id", None))?;
    {
        let reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ref code) = reg.unavailable {
            return Ok(fail_open(FailOpenReason::Unavailable, Some(code.clone()), true));
        }
    }
    let home = trusted_home().map_err(|e| directory_failure(&e))?;
    let directory =
        prepare_runtime_lock_directory("session-owners", &home).map_err(|e| directory_failure(&e))?;
    let owners = directory.path.clone();
    let sidecar = owners.join(format!("{key}{SESSION_OWNER_SIDECAR_SUFFIX}"));

    // Coalesce concurrent acquires / share existing process-held lock.
    let notify = loop {
        let maybe_wait = {
            let mut reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(ref code) = reg.unavailable {
                return Ok(fail_open(FailOpenReason::Unavailable, Some(code.clone()), true));
            }
            if let Some(held) = reg.entries.get_mut(&sidecar) {
                held.holders += 1;
                let entry_id = held.id;
                let surface = held.surface;
                let sid = held.session_id.clone();
                reg.next_id += 1;
                let handle_id = reg.next_id;
                if request.admission
                    && let Some(e) = reg.entries.get_mut(&sidecar)
                {
                    e.admissions.insert(handle_id);
                }
                return Ok(SessionOwnerClaimResult::Claimed(SessionOwnerClaim {
                    handle_id,
                    entry_id,
                    sidecar,
                    session_id: sid,
                    surface,
                    shared: true,
                    released: AtomicBool::new(false),
                }));
            }
            if let Some(pending) = reg.pending.get(&sidecar) {
                Some(pending.clone())
            } else {
                let n = Arc::new(tokio::sync::Notify::new());
                reg.pending.insert(sidecar.clone(), n.clone());
                None
            }
        };
        match maybe_wait {
            Some(waiter) => waiter.notified().await,
            None => break {
                let reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                reg.pending.get(&sidecar).cloned()
            },
        }
    };

    struct PendingGuard {
        sidecar: PathBuf,
        notify: Option<Arc<tokio::sync::Notify>>,
    }
    impl Drop for PendingGuard {
        fn drop(&mut self) {
            let mut reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            reg.pending.remove(&self.sidecar);
            if let Some(ref n) = self.notify {
                n.notify_waiters();
            }
        }
    }
    let _guard = PendingGuard { sidecar: sidecar.clone(), notify };

    assert_owners_directory_unchanged(&directory)?;
    assert_owner_protocol_allowed(&owners)?;
    let record_path = owners.join(format!("{key}{SESSION_OWNER_RECORD_SUFFIX}"));
    let result = active_backend()
        .try_acquire(sidecar.clone(), NATIVE_BUDGET_MS, Some(record_path.clone()))
        .await;

    match result.status {
        FileLockAcquireStatus::Acquired => {
            let Some(mut lock) = result.lock else {
                return Err(SessionOwnershipError::new("acquired_without_lock", None));
            };
            if let Err(err) = assert_owners_directory_unchanged(&directory)
                .and_then(|()| assert_owner_protocol_allowed(&owners))
            {
                lock.release();
                return Err(err);
            }
            let nonce = uuid::Uuid::new_v4().to_string();
            let claimed_at = now_iso();
            let record = OwnerRecord {
                v: RECORD_VERSION,
                session_id: session_id.to_string(),
                claim_nonce: nonce.clone(),
                pid: std::process::id(),
                process_incarnation: gjc_sdk_state::process::own_incarnation().map(str::to_string),
                surface: request.surface,
                host: current_hostname(),
                gjc_version: session_owner_gjc_version(),
                claimed_at: claimed_at.clone(),
            };
            if write_record(&record_path, &record).is_err() {
                let _ = fs::remove_file(&record_path);
            }

            let (entry_id, handle_id) = {
                let mut reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                reg.next_id += 1;
                let entry_id = reg.next_id;
                reg.next_id += 1;
                let handle_id = reg.next_id;
                let mut admissions = HashSet::new();
                if request.admission {
                    admissions.insert(handle_id);
                }
                reg.entries.insert(
                    sidecar.clone(),
                    RegistryEntry {
                        id: entry_id,
                        session_id: session_id.to_string(),
                        surface: request.surface,
                        nonce,
                        claimed_at,
                        record_path,
                        lock: Some(lock),
                        holders: 1,
                        admissions,
                        transcript: None,
                    },
                );
                *reg.counters.entry(SessionOwnershipCounter::ClaimTaken).or_insert(0) += 1;
                (entry_id, handle_id)
            };
            schedule_prune();
            Ok(SessionOwnerClaimResult::Claimed(SessionOwnerClaim {
                handle_id,
                entry_id,
                sidecar,
                session_id: session_id.to_string(),
                surface: request.surface,
                shared: false,
                released: AtomicBool::new(false),
            }))
        }
        FileLockAcquireStatus::Held => {
            if request.repeat != Some(ClaimRepeat::Held) {
                count_session_ownership_event(SessionOwnershipCounter::ClaimConflict, 1);
            }
            let holder = verified_holder(read_record(&record_path).as_ref(), session_id);
            Ok(SessionOwnerClaimResult::Held { holder })
        }
        FileLockAcquireStatus::Unavailable => {
            let latched = mark_unavailable(result.code);
            Ok(fail_open(FailOpenReason::Unavailable, Some(latched), true))
        }
        FileLockAcquireStatus::TimedOut => {
            let counted = request.repeat != Some(ClaimRepeat::TimedOut);
            Ok(fail_open(
                FailOpenReason::TimedOut,
                Some(result.code.unwrap_or_else(|| "timed_out".to_string())),
                counted,
            ))
        }
        FileLockAcquireStatus::Failed => Err(SessionOwnershipError::new(
            result.code.unwrap_or_else(|| "lock_failed".to_string()),
            None,
        )),
    }
}

enum OwnersDirState {
    Present,
    Missing,
    Failed(String),
}

async fn probe_one(owners: &Path, state: &OwnersDirState, session_id: &str) -> SessionOwnerProbe {
    let Ok(key) = session_owner_key(session_id) else {
        return SessionOwnerProbe::Unknown {
            reason: FileLockFailure::Failed,
            code: Some("invalid_session_id".to_string()),
        };
    };
    let sidecar = owners.join(format!("{key}{SESSION_OWNER_SIDECAR_SUFFIX}"));
    // This process's own claims come first.
    loop {
        let maybe_wait = {
            let reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            reg.pending.get(&sidecar).cloned()
        };
        match maybe_wait {
            Some(waiter) => waiter.notified().await,
            None => break,
        }
    }
    let unavailable = {
        let reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(own) = reg.entries.get(&sidecar) {
            return SessionOwnerProbe::Held { self_held: true, holder: Some(self_holder(own)) };
        }
        reg.unavailable.clone()
    };
    match state {
        OwnersDirState::Missing => return SessionOwnerProbe::Free,
        OwnersDirState::Failed(code) => {
            return SessionOwnerProbe::Unknown {
                reason: FileLockFailure::Failed,
                code: Some(code.clone()),
            };
        }
        OwnersDirState::Present => {}
    }
    if let Some(code) = unavailable {
        return SessionOwnerProbe::Unknown {
            reason: FileLockFailure::Unavailable,
            code: Some(code),
        };
    }
    let result = active_backend().probe(sidecar.clone(), NATIVE_BUDGET_MS).await;
    match result.state {
        FileLockProbeState::Free => SessionOwnerProbe::Free,
        FileLockProbeState::Held => {
            let record_path = owners.join(format!("{key}{SESSION_OWNER_RECORD_SUFFIX}"));
            let holder = verified_holder(read_record(&record_path).as_ref(), session_id);
            SessionOwnerProbe::Held { self_held: false, holder }
        }
        FileLockProbeState::Unknown => {
            let reason = result.reason.unwrap_or(FileLockFailure::Failed);
            if reason == FileLockFailure::Unavailable
                && result.code.as_deref() == Some("unsupported_platform")
            {
                mark_unavailable(result.code.clone());
            }
            SessionOwnerProbe::Unknown { reason, code: result.code }
        }
    }
}

/// Probe multiple session IDs without taking any lock or creating the owners directory.
pub async fn probe_session_owners(
    session_ids: &[String],
) -> Result<HashMap<String, SessionOwnerProbe>, String> {
    let mut unique: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for id in session_ids {
        session_owner_key(id)?;
        if seen.insert(id.clone()) {
            unique.push(id.clone());
        }
    }
    let owners = session_owners_directory()?;
    let state = match inspect_owners_directory() {
        Ok(None) => OwnersDirState::Missing,
        Ok(Some(_)) => OwnersDirState::Present,
        Err(err) => OwnersDirState::Failed(directory_failure(&err).code),
    };
    let mut results = HashMap::with_capacity(unique.len());
    for batch in unique.chunks(PROBE_CONCURRENCY) {
        let futs = batch.iter().map(|id| probe_one(&owners, &state, id));
        let probes = futures::future::join_all(futs).await;
        for (id, probe) in batch.iter().zip(probes) {
            results.insert(id.clone(), probe);
        }
    }
    Ok(results)
}

pub async fn probe_session_owner(session_id: &str) -> Result<SessionOwnerProbe, String> {
    let mut map = probe_session_owners(&[session_id.to_string()]).await?;
    map.remove(session_id).ok_or_else(|| "probe returned no result".to_string())
}

// =============================================================================
// Two-pass sidecar pruning (design §2.8 + #8224 stable-unsafe latch)
// =============================================================================

#[derive(Debug, Clone, Copy, Default)]
pub struct PruneOptions {
    pub min_age_ms: Option<i64>,
    pub limit: Option<usize>,
    pub mark_grace_ms: Option<i64>,
}

/// Remove free sidecars whose recorded transcript is gone, in two passes.
/// Returns how many sidecars were removed in this sweep.
pub async fn prune_session_owner_sidecars(options: PruneOptions) -> usize {
    {
        let reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if reg.unavailable.is_some() || reg.prune_blind {
            return 0;
        }
    }
    let owners = match inspect_owners_directory() {
        Ok(Some(dir)) => dir,
        _ => return 0,
    };
    let Ok(rd) = fs::read_dir(&owners) else { return 0 };
    let mut keys: Vec<String> = Vec::new();
    for entry in rd.flatten() {
        let is_file = entry.file_type().map(|t| t.is_file()).unwrap_or(false);
        if let SessionOwnerEntryKind::Sidecar { key } =
            classify_session_owner_entry(&entry.file_name().to_string_lossy(), is_file)
        {
            keys.push(key);
        }
    }
    if keys.is_empty() {
        return 0;
    }
    let allowed = || -> bool {
        required_owner_protocol(&owners).is_some_and(|req| req <= OWNER_PROTOCOL)
    };
    if !allowed() {
        return 0;
    }
    let count = options.limit.unwrap_or(PRUNE_SWEEP_LIMIT).min(keys.len());
    let start = {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos() as usize);
        nanos % keys.len()
    };
    let min_age_ms = options.min_age_ms.unwrap_or(PRUNE_MIN_AGE_MS);
    let mark_grace_ms = options.mark_grace_ms.unwrap_or(PRUNE_MARK_GRACE_MS);
    let backend = active_backend();

    let mut removed = 0usize;
    let mut first = 0usize;
    while first < count {
        let end = (first + PRUNE_BATCH).min(count);
        let batch_keys: Vec<String> =
            (first..end).map(|i| keys[(start + i) % keys.len()].clone()).collect();
        let futs = batch_keys.into_iter().map(|key| {
            let owners = owners.clone();
            let backend = backend.clone();
            async move {
                let sidecar = owners.join(format!("{key}{SESSION_OWNER_SIDECAR_SUFFIX}"));
                if !required_owner_protocol(&owners).is_some_and(|req| req <= OWNER_PROTOCOL) {
                    return None;
                }
                let notify = {
                    let mut reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    if reg.entries.contains_key(&sidecar) || reg.pending.contains_key(&sidecar) {
                        return None;
                    }
                    let n = Arc::new(tokio::sync::Notify::new());
                    reg.pending.insert(sidecar.clone(), n.clone());
                    n
                };
                struct Guard(PathBuf, Arc<tokio::sync::Notify>);
                impl Drop for Guard {
                    fn drop(&mut self) {
                        let mut reg =
                            REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        reg.pending.remove(&self.0);
                        self.1.notify_waiters();
                    }
                }
                let _g = Guard(sidecar.clone(), notify);
                let record = owners.join(format!("{key}{SESSION_OWNER_RECORD_SUFFIX}"));
                let fut = backend.prune(sidecar, min_age_ms, record, NATIVE_BUDGET_MS, mark_grace_ms)?;
                Some(fut.await)
            }
        });
        let results = futures::future::join_all(futs).await;
        removed += results
            .iter()
            .filter(|r| matches!(r, Some(res) if res.status == FileLockPruneStatus::Removed))
            .count();

        // Only stable-unsafe conditions (#8224) latch prune_blind for the rest of this process.
        let blind = results.iter().flatten().any(|res| {
            res.code.as_deref().is_some_and(|c| PRUNE_BLIND_CODES.contains(&c))
        });
        if blind {
            let mut reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            reg.prune_blind = true;
            break;
        }
        // Transient failures (or non-blind in_use like file_server_running/process_list_unreadable)
        // stop only this sweep, not future sweeps.
        let stop_sweep = results.iter().flatten().any(|res| {
            matches!(
                res.status,
                FileLockPruneStatus::Unavailable
                    | FileLockPruneStatus::TimedOut
                    | FileLockPruneStatus::Failed
            ) || matches!(
                res.code.as_deref(),
                Some("file_server_running" | "process_list_unreadable")
            )
        });
        if stop_sweep {
            break;
        }
        first = end;
    }
    removed
}

fn schedule_prune() {
    let delay_ms = match mode::test_prune_delay_ms() {
        Some(d) => d,
        None if mode::test_home_override().is_none() => PRUNE_START_DELAY_MS,
        None => return,
    };
    let generation = {
        let mut reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if reg.prune_scheduled {
            return;
        }
        reg.prune_scheduled = true;
        reg.prune_generation
    };
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            let mut wait = Duration::from_millis(delay_ms);
            loop {
                tokio::time::sleep(wait).await;
                let still_active = {
                    let reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    reg.prune_scheduled && reg.prune_generation == generation && !reg.prune_blind
                };
                if !still_active {
                    break;
                }
                let _ = prune_session_owner_sidecars(PruneOptions::default()).await;
                wait = Duration::from_millis(PRUNE_INTERVAL_MS);
            }
        });
    }
}

// =============================================================================
// Read-only inventory (design §2.9)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionOwnerRecordState {
    Verified,
    HolderGone,
    Unverified,
    Absent,
    Invalid,
}

impl SessionOwnerRecordState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::HolderGone => "holder_gone",
            Self::Unverified => "unverified",
            Self::Absent => "absent",
            Self::Invalid => "invalid",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionOwnerSidecarState {
    Held,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionOwnerSidecar {
    pub key: String,
    pub state: SessionOwnerSidecarState,
    pub self_held: bool,
    pub record: SessionOwnerRecordState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<SessionOwnerHolder>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gone_pid: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnersDirectoryPresence {
    Missing,
    Present,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionOwnersInventory {
    pub directory: OwnersDirectoryPresence,
    pub sidecars: usize,
    pub records: usize,
    pub unrecognized: usize,
    pub disk_bytes: u64,
    pub held: Vec<SessionOwnerSidecar>,
}

fn describe_record(
    record: Option<&OwnerRecord>,
    key: &str,
) -> (SessionOwnerRecordState, Option<String>, Option<SessionOwnerHolder>, Option<u32>) {
    let Some(record) = record else {
        return (SessionOwnerRecordState::Absent, None, None, None);
    };
    if record.session_id.is_empty()
        || session_owner_key(&record.session_id).ok().as_deref() != Some(key)
    {
        return (SessionOwnerRecordState::Invalid, None, None, None);
    }
    let session_id = is_safe_session_id(&record.session_id).then(|| record.session_id.clone());
    if let Some(holder) = verified_holder(Some(record), &record.session_id) {
        return (SessionOwnerRecordState::Verified, session_id, Some(holder), None);
    }
    let gone = record.host == current_hostname()
        && observe_process(record.pid, record.process_incarnation.as_deref())
            == ProcessObservation::Exited;
    if gone {
        (SessionOwnerRecordState::HolderGone, session_id, None, Some(record.pid))
    } else {
        (SessionOwnerRecordState::Unverified, session_id, None, None)
    }
}

/// Read-only inspection of every held sidecar under the owners directory plus directory counts.
pub async fn inspect_session_owners(
    keys_filter: Option<&[String]>,
) -> Result<SessionOwnersInventory, SessionOwnershipError> {
    let owners = inspect_owners_directory().map_err(|e| directory_failure(&e))?;
    let (self_keys, mut held, unavailable) = {
        let reg = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut self_keys = HashSet::new();
        let mut held = Vec::new();
        for (sidecar, entry) in &reg.entries {
            let key = sidecar
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(SESSION_OWNER_SIDECAR_SUFFIX))
                .unwrap_or_default()
                .to_string();
            self_keys.insert(key.clone());
            held.push(SessionOwnerSidecar {
                key,
                state: SessionOwnerSidecarState::Held,
                self_held: true,
                record: SessionOwnerRecordState::Verified,
                session_id: is_safe_session_id(&entry.session_id)
                    .then(|| entry.session_id.clone()),
                holder: Some(self_holder(entry)),
                gone_pid: None,
            });
        }
        (self_keys, held, reg.unavailable.is_some())
    };
    let Some(owners) = owners else {
        held.sort_by(|a, b| a.key.cmp(&b.key));
        return Ok(SessionOwnersInventory {
            directory: OwnersDirectoryPresence::Missing,
            sidecars: 0,
            records: 0,
            unrecognized: 0,
            disk_bytes: 0,
            held,
        });
    };

    let mut sidecars = 0usize;
    let mut records = 0usize;
    let mut unrecognized = 0usize;
    let mut disk_bytes = 0u64;
    let mut to_probe: Vec<String> = Vec::new();

    let names: Vec<String> = match keys_filter {
        Some(ks) => ks.iter().map(|k| format!("{k}{SESSION_OWNER_SIDECAR_SUFFIX}")).collect(),
        None => {
            let mut list = vec![".".to_string()];
            let rd = fs::read_dir(&owners)
                .map_err(|e| SessionOwnershipError::new("owners_directory_io", Some(errno_str(&e).to_string())))?;
            for ent in rd.flatten() {
                list.push(ent.file_name().to_string_lossy().into_owned());
            }
            list
        }
    };

    for name in names {
        let p = owners.join(&name);
        let mut is_file = false;
        if let Ok(meta) = fs::symlink_metadata(&p) {
            #[cfg(unix)]
            {
                let blocks = meta.blocks();
                disk_bytes += if blocks > 0 { blocks * 512 } else { meta.len() };
            }
            #[cfg(not(unix))]
            {
                disk_bytes += meta.len();
            }
            is_file = meta.is_file();
        }
        if name == "." {
            continue;
        }
        match classify_session_owner_entry(&name, is_file) {
            SessionOwnerEntryKind::Sidecar { key } => {
                sidecars += 1;
                if !self_keys.contains(&key) {
                    to_probe.push(key);
                }
            }
            SessionOwnerEntryKind::Record { .. } => records += 1,
            SessionOwnerEntryKind::Unrecognized => unrecognized += 1,
        }
    }

    let backend = active_backend();
    for batch in to_probe.chunks(PROBE_CONCURRENCY) {
        let futs = batch.iter().map(|key| {
            let owners = owners.clone();
            let backend = backend.clone();
            let key = key.clone();
            async move {
                let mut state = SessionOwnerSidecarState::Unknown;
                if !unavailable {
                    let probe = backend
                        .probe(
                            owners.join(format!("{key}{SESSION_OWNER_SIDECAR_SUFFIX}")),
                            NATIVE_BUDGET_MS,
                        )
                        .await;
                    match probe.state {
                        FileLockProbeState::Free => return None,
                        FileLockProbeState::Held => state = SessionOwnerSidecarState::Held,
                        FileLockProbeState::Unknown => {}
                    }
                }
                let rec = read_record(&owners.join(format!("{key}{SESSION_OWNER_RECORD_SUFFIX}")));
                let (record, session_id, holder, gone_pid) = describe_record(rec.as_ref(), &key);
                Some(SessionOwnerSidecar {
                    key,
                    state,
                    self_held: false,
                    record,
                    session_id,
                    holder,
                    gone_pid,
                })
            }
        });
        for found in futures::future::join_all(futs).await.into_iter().flatten() {
            held.push(found);
        }
    }
    held.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(SessionOwnersInventory {
        directory: OwnersDirectoryPresence::Present,
        sidecars,
        records,
        unrecognized,
        disk_bytes,
        held,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex as StdMutex;

    /// Serialize ownership tests because they share the process-global test hook slot & registry.
    pub(crate) static TEST_SERIAL: LazyLock<StdMutex<()>> = LazyLock::new(|| StdMutex::new(()));

    fn setup_home() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        mode::with_test_hooks(|h| {
            h.home_override = Some(dir.path().to_path_buf());
            h.mode = None;
            h.strict_write_detection = false;
            h.stats_db_path = None;
            h.prune_delay_ms = None;
        });
        set_lock_backend_for_tests(None);
        let _ = reset_session_ownership_for_tests();
        dir
    }

    #[test]
    fn key_hashes_uppercase_and_h_prefix() {
        assert_eq!(session_owner_key("abc-123_def").unwrap(), "abc-123_def");
        let upper = session_owner_key("Abc-123").unwrap();
        assert!(upper.starts_with("h-") && upper.len() == 34);
        let h_prefixed = session_owner_key("h-0123456789abcdef0123456789abcdef").unwrap();
        assert!(h_prefixed.starts_with("h-") && h_prefixed != "h-0123456789abcdef0123456789abcdef");
        assert!(session_owner_key("").is_err());
    }

    #[tokio::test]
    async fn claim_share_probe_record_transcript_and_release() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = setup_home();

        // Missing owners dir probes free without creating it.
        let p = probe_session_owner("sess-1").await.unwrap();
        assert_eq!(p, SessionOwnerProbe::Free);
        assert!(!session_owners_directory().unwrap().exists());

        // Claim takes lock and writes holder record.
        let SessionOwnerClaimResult::Claimed(c1) =
            claim_session_owner("sess-1", ClaimRequest::new(SessionOwnerBaseSurface::Terminal))
                .await
                .unwrap()
        else {
            panic!("expected Claimed");
        };
        assert!(!c1.shared());
        assert_eq!(session_ownership_counters()[&SessionOwnershipCounter::ClaimTaken], 1);

        // Second claim in same process shares it without extra ClaimTaken.
        let SessionOwnerClaimResult::Claimed(c2) =
            claim_session_owner("sess-1", ClaimRequest::new(SessionOwnerBaseSurface::Terminal))
                .await
                .unwrap()
        else {
            panic!("expected shared Claimed");
        };
        assert!(c2.shared());
        assert_eq!(session_ownership_counters()[&SessionOwnershipCounter::ClaimTaken], 1);

        // Probe reports self-held.
        let p = probe_session_owner("sess-1").await.unwrap();
        assert!(matches!(p, SessionOwnerProbe::Held { self_held: true, .. }));

        // Record transcript only when header names session id.
        let tx = dir.path().join("t.jsonl");
        fs::write(&tx, "{\"type\":\"session\",\"id\":\"sess-1\"}\n").unwrap();
        record_session_transcript(&c1, &tx);
        let sidecar = session_owners_directory().unwrap().join("sess-1.session-owner");
        assert_eq!(fs::read_to_string(&sidecar).unwrap(), tx.to_string_lossy());

        c1.release();
        assert_eq!(session_ownership_counters()[&SessionOwnershipCounter::ClaimReleased], 0);
        c2.release();
        assert_eq!(session_ownership_counters()[&SessionOwnershipCounter::ClaimReleased], 1);
        assert_eq!(probe_session_owner("sess-1").await.unwrap(), SessionOwnerProbe::Free);
        reset_session_ownership_for_tests().unwrap();
    }

    #[tokio::test]
    async fn required_protocol_file_refuses_newer_and_unreadable() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _dir = setup_home();
        let owners = session_owners_directory().unwrap();
        fs::create_dir_all(&owners).unwrap();
        #[cfg(unix)]
        {
            fs::set_permissions(owners.parent().unwrap().parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
            fs::set_permissions(owners.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
            fs::set_permissions(&owners, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let proto = owners.join(REQUIRED_PROTOCOL_FILE);

        fs::write(&proto, "3\n").unwrap();
        let err = claim_session_owner("sess-p", ClaimRequest::new(SessionOwnerBaseSurface::Sdk))
            .await
            .unwrap_err();
        assert_eq!(err.code, "owners_protocol_newer");
        assert!(err.operator_message.contains("Update GJC"));

        fs::write(&proto, "bad-data").unwrap();
        let err = claim_session_owner("sess-p", ClaimRequest::new(SessionOwnerBaseSurface::Sdk))
            .await
            .unwrap_err();
        assert_eq!(err.code, "owners_protocol_unreadable");

        fs::write(&proto, "22222222222222222").unwrap(); // 17 bytes (>16)
        let err = claim_session_owner("sess-p", ClaimRequest::new(SessionOwnerBaseSurface::Sdk))
            .await
            .unwrap_err();
        assert_eq!(err.code, "owners_protocol_unreadable");

        fs::write(&proto, "2\n").unwrap();
        let SessionOwnerClaimResult::Claimed(c) =
            claim_session_owner("sess-p", ClaimRequest::new(SessionOwnerBaseSurface::Sdk))
                .await
                .unwrap()
        else {
            panic!("protocol 2 should be allowed");
        };
        c.release();
        reset_session_ownership_for_tests().unwrap();
    }

    #[tokio::test]
    async fn fail_open_notice_delivers_once_and_counts_reason() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _dir = setup_home();

        struct EnolckBackend;
        impl SessionOwnerLockBackend for EnolckBackend {
            fn try_acquire<'a>(
                &'a self,
                _: PathBuf,
                _: i64,
                _: Option<PathBuf>,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = FileLockAcquireResult> + Send + 'a>> {
                Box::pin(async {
                    FileLockAcquireResult {
                        status: FileLockAcquireStatus::Unavailable,
                        lock: None,
                        code: Some("ENOLCK".into()),
                        message: None,
                    }
                })
            }
            fn probe<'a>(
                &'a self,
                _: PathBuf,
                _: i64,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = FileLockProbeResult> + Send + 'a>> {
                Box::pin(async {
                    FileLockProbeResult {
                        state: FileLockProbeState::Unknown,
                        reason: Some(FileLockFailure::Unavailable),
                        code: Some("ENOLCK".into()),
                        message: None,
                    }
                })
            }
            fn prune<'a>(
                &'a self,
                _: PathBuf,
                _: i64,
                _: PathBuf,
                _: i64,
                _: i64,
            ) -> Option<std::pin::Pin<Box<dyn std::future::Future<Output = FileLockPruneResult> + Send + 'a>>> {
                None
            }
        }
        set_lock_backend_for_tests(Some(Arc::new(EnolckBackend)));
        let res = claim_session_owner("sess-fo", ClaimRequest::new(SessionOwnerBaseSurface::Terminal))
            .await
            .unwrap();
        assert!(matches!(
            res,
            SessionOwnerClaimResult::Skipped { reason: FailOpenReason::Unavailable, .. }
        ));
        let counters = session_ownership_counters();
        assert_eq!(counters[&SessionOwnershipCounter::FailOpen], 1);
        assert_eq!(counters[&SessionOwnershipCounter::FailOpenEnolck], 1);

        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let cap_clone = captured.clone();
        note_session_ownership_fail_open(
            FailOpenReason::Unavailable,
            Some("ENOLCK"),
            SessionOwnerBaseSurface::Terminal.into(),
            || true,
        );
        // Terminal notice waits until TUI sink registers.
        set_session_ownership_notice_sink(Some(Arc::new(move |msg| {
            cap_clone.lock().unwrap().push(msg.to_string());
        })));
        note_session_ownership_fail_open(
            FailOpenReason::Unavailable,
            Some("ENOLCK"),
            SessionOwnerBaseSurface::Terminal.into(),
            || true,
        );
        assert_eq!(captured.lock().unwrap().len(), 1);
        assert!(captured.lock().unwrap()[0].contains("ENOLCK"));
        set_lock_backend_for_tests(None);
        reset_session_ownership_for_tests().unwrap();
    }

    #[tokio::test]
    async fn prune_latches_only_on_stable_unsafe_not_transient_file_server() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _dir = setup_home();
        let owners = session_owners_directory().unwrap();
        fs::create_dir_all(&owners).unwrap();
        #[cfg(unix)]
        {
            fs::set_permissions(owners.parent().unwrap().parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
            fs::set_permissions(owners.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
            fs::set_permissions(&owners, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(owners.join("s1.session-owner"), "/nonexistent").unwrap();

        struct SequencedPruneBackend {
            codes: Mutex<Vec<&'static str>>,
            calls: Mutex<usize>,
        }
        impl SessionOwnerLockBackend for SequencedPruneBackend {
            fn try_acquire<'a>(
                &'a self,
                _: PathBuf,
                _: i64,
                _: Option<PathBuf>,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = FileLockAcquireResult> + Send + 'a>> {
                Box::pin(async {
                    FileLockAcquireResult {
                        status: FileLockAcquireStatus::Held,
                        lock: None,
                        code: None,
                        message: None,
                    }
                })
            }
            fn probe<'a>(
                &'a self,
                _: PathBuf,
                _: i64,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = FileLockProbeResult> + Send + 'a>> {
                Box::pin(async {
                    FileLockProbeResult {
                        state: FileLockProbeState::Free,
                        reason: None,
                        code: None,
                        message: None,
                    }
                })
            }
            fn prune<'a>(
                &'a self,
                _: PathBuf,
                _: i64,
                _: PathBuf,
                _: i64,
                _: i64,
            ) -> Option<std::pin::Pin<Box<dyn std::future::Future<Output = FileLockPruneResult> + Send + 'a>>> {
                let mut calls = self.calls.lock().unwrap();
                *calls += 1;
                let code = self.codes.lock().unwrap().remove(0);
                Some(Box::pin(async move {
                    FileLockPruneResult {
                        status: FileLockPruneStatus::InUse,
                        code: Some(code.to_string()),
                        message: None,
                    }
                }))
            }
        }

        let backend = Arc::new(SequencedPruneBackend {
            codes: Mutex::new(vec!["file_server_running", "nested_pid_namespace", "file_server_running"]),
            calls: Mutex::new(0),
        });
        set_lock_backend_for_tests(Some(backend.clone()));
        // 1st sweep: transient file_server_running -> does NOT latch.
        assert_eq!(prune_session_owner_sidecars(PruneOptions::default()).await, 0);
        assert_eq!(*backend.calls.lock().unwrap(), 1);
        // 2nd sweep: runs again, sees stable-unsafe nested_pid_namespace -> latches.
        assert_eq!(prune_session_owner_sidecars(PruneOptions::default()).await, 0);
        assert_eq!(*backend.calls.lock().unwrap(), 2);
        // 3rd sweep: latched blind -> does NOT invoke backend!
        assert_eq!(prune_session_owner_sidecars(PruneOptions::default()).await, 0);
        assert_eq!(*backend.calls.lock().unwrap(), 2);

        set_lock_backend_for_tests(None);
        reset_session_ownership_for_tests().unwrap();
    }
}

//! Non-blocking, kernel-backed cross-process file locks.
//!
//! Ported 1:1 from upstream `crates/pi-natives/src/file_lock/mod.rs`:
//! - Open-file-description record locks (`F_OFD_SETLK`/`F_OFD_GETLK`) on Linux,
//!   `flock(2)` / `F_GETLK` on macOS, `unavailable` (`unsupported_platform`) elsewhere.
//! - Post-lock recheck (claim protocol 2) so a pruned sidecar can never split a lock.
//! - Two-pass sidecar pruning (0640 mark + 24h grace + `/proc` / `libproc` open-descriptor
//!   barrier + local-filesystem / initial-PID-namespace / file-server checks).
//! - Narrow fail-open classification: ONLY `ENOLCK`, `ENOTSUP`/`EOPNOTSUPP`, and unsupported
//!   platform report `Unavailable`; everything else fails closed (`Failed`).

use serde::{Deserialize, Serialize};
use std::ffi::CString;
use std::path::PathBuf;
use std::time::Duration;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "unix.rs"]
pub(crate) mod platform;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod open_descriptors;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) mod platform {
    use std::ffi::CStr;

    use super::{Fault, FileLockFailure, Pruned};

    /// No lock can exist on this target.
    pub enum PlatformLock {}

    fn unsupported() -> Fault {
        let message = format!("native file locks are not supported on {}", std::env::consts::OS);
        Fault::new(FileLockFailure::Unavailable, "unsupported_platform", message)
    }

    pub fn try_acquire_with(
        _path: &CStr,
        _companion: Option<&CStr>,
    ) -> Result<Option<PlatformLock>, Fault> {
        Err(unsupported())
    }

    pub fn probe(_path: &CStr) -> Result<bool, Fault> {
        Err(unsupported())
    }

    pub fn prune(
        _path: &CStr,
        _companion: Option<&CStr>,
        _min_age: std::time::Duration,
        _mark_grace: std::time::Duration,
    ) -> Result<Pruned, Fault> {
        Err(unsupported())
    }
}

pub const DEFAULT_BUDGET_MS: i64 = 2_000;
pub const MAX_BUDGET_MS: i64 = 60_000;
/// How long a sidecar stays marked before a prune removes it, by default (24h).
pub const DEFAULT_MARK_GRACE_MS: i64 = 24 * 60 * 60 * 1000;

/// Why a call has no answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileLockFailure {
    /// No lock is possible here; callers may fail open.
    Unavailable,
    /// The call exceeded its time budget; no lock is held.
    TimedOut,
    /// Any other error, including permission, ownership and symlink refusals;
    /// callers must fail closed.
    Failed,
}

impl FileLockFailure {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::TimedOut => "timed_out",
            Self::Failed => "failed",
        }
    }
}

/// Outcome of `try_acquire_file_lock`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileLockAcquireStatus {
    Acquired,
    /// Another lock handle holds it, in this process or another one.
    Held,
    Unavailable,
    TimedOut,
    Failed,
}

impl From<FileLockFailure> for FileLockAcquireStatus {
    fn from(failure: FileLockFailure) -> Self {
        match failure {
            FileLockFailure::Unavailable => Self::Unavailable,
            FileLockFailure::TimedOut => Self::TimedOut,
            FileLockFailure::Failed => Self::Failed,
        }
    }
}

/// State reported by `probe_file_lock`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileLockProbeState {
    Free,
    /// A lock handle holds it, in this process or another one.
    Held,
    /// The probe has no answer; see `reason`.
    Unknown,
}

/// Outcome of `prune_file_lock`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileLockPruneStatus {
    /// Free, old enough, and marked at least `mark_grace_ms` ago: removed, after
    /// its companion, under its lock.
    Removed,
    /// Free and old enough, and not yet marked: marked for removal under its
    /// lock, which a later prune finishes once the mark has aged.
    Marked,
    /// A lock handle holds it, in this process or another one.
    Held,
    /// Nothing to prune: the path names no sidecar, or another prune removed it.
    Absent,
    /// Claimed within the minimum age, or marked within the mark grace; it was
    /// not removed. A mark on a sidecar claimed within the minimum age is cleared.
    Recent,
    /// It records no file, or the recorded file still exists; a mark on it is cleared.
    Kept,
    /// Ready for removal, but another process of this user may hold it open (a
    /// descriptor was seen, or a process's descriptors could not be read): not
    /// removed, and the mark stays.
    InUse,
    Unavailable,
    TimedOut,
    Failed,
}

impl From<FileLockFailure> for FileLockPruneStatus {
    fn from(failure: FileLockFailure) -> Self {
        match failure {
            FileLockFailure::Unavailable => Self::Unavailable,
            FileLockFailure::TimedOut => Self::TimedOut,
            FileLockFailure::Failed => Self::Failed,
        }
    }
}

/// A prune's answer: its status, and a fixed code for `in_use`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pruned {
    pub status: FileLockPruneStatus,
    pub code: Option<&'static str>,
}

impl From<FileLockPruneStatus> for Pruned {
    fn from(status: FileLockPruneStatus) -> Self {
        Self { status, code: None }
    }
}

impl PartialEq<FileLockPruneStatus> for Pruned {
    fn eq(&self, status: &FileLockPruneStatus) -> bool {
        self.status == *status
    }
}

/// A call that produced no answer.
#[derive(Debug)]
pub struct Fault {
    pub kind: FileLockFailure,
    pub code: String,
    pub message: String,
}

impl Fault {
    pub(crate) fn new(
        kind: FileLockFailure,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self { kind, code: code.into(), message: message.into() }
    }
}

/// A held kernel lock. It ends on `release()`, when dropped, or when the process exits.
/// Release closes the descriptor synchronously, with no time budget.
pub struct FileLock {
    inner: Option<platform::PlatformLock>,
}

impl std::fmt::Debug for FileLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileLock").field("held", &self.held()).finish()
    }
}

impl FileLock {
    /// Create a synthetic/test lock handle holding no kernel descriptor (used by mock backends).
    pub fn synthetic_for_test() -> Self {
        Self { inner: None }
    }

    /// Whether this handle still holds its kernel lock.
    pub fn held(&self) -> bool {
        self.inner.is_some()
    }

    /// Release the lock synchronously. Idempotent.
    pub fn release(&mut self) {
        self.inner = None;
    }
}

/// Result of `try_acquire_file_lock`.
#[derive(Debug)]
pub struct FileLockAcquireResult {
    pub status: FileLockAcquireStatus,
    /// Present only when `status` is `Acquired`.
    pub lock: Option<FileLock>,
    /// Stable failure code: an errno name such as `EACCES`, or one of
    /// `not_regular_file`, `foreign_owner`, `not_owner_only`, `multiple_links`,
    /// `unsupported_platform`, `timed_out`, `invalid_path`, `panic`.
    pub code: Option<String>,
    pub message: Option<String>,
}

/// Result of `probe_file_lock`.
#[derive(Debug, Clone)]
pub struct FileLockProbeResult {
    pub state: FileLockProbeState,
    /// Present only when `state` is `Unknown`.
    pub reason: Option<FileLockFailure>,
    pub code: Option<String>,
    pub message: Option<String>,
}

/// Result of `prune_file_lock`.
#[derive(Debug, Clone)]
pub struct FileLockPruneResult {
    pub status: FileLockPruneStatus,
    pub code: Option<String>,
    pub message: Option<String>,
}

/// The caller's wait: `timeout_ms` clamped to `1..=60000`.
pub(crate) fn budget(timeout_ms: Option<i64>) -> Duration {
    let millis = timeout_ms.unwrap_or(DEFAULT_BUDGET_MS).clamp(1, MAX_BUDGET_MS);
    Duration::from_millis(millis.unsigned_abs())
}

async fn bounded<T, F>(budget: Duration, work: F) -> Result<T, Fault>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, Fault> + Send + 'static,
{
    match tokio::time::timeout(budget, tokio::task::spawn_blocking(work)).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err(Fault::new(
            FileLockFailure::Failed,
            "panic",
            "native file lock call panicked",
        )),
        Err(_) => Err(Fault::new(
            FileLockFailure::TimedOut,
            "timed_out",
            format!("native file lock call exceeded its {} ms budget", budget.as_millis()),
        )),
    }
}

fn lock_path(path: &std::path::Path) -> Result<CString, Fault> {
    #[cfg(unix)]
    let bytes = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str());
    #[cfg(not(unix))]
    let bytes = path.to_string_lossy().into_owned().into_bytes();
    CString::new(bytes).map_err(|_| {
        Fault::new(FileLockFailure::Failed, "invalid_path", "lock path contains a NUL byte")
    })
}

/// Try to take an exclusive lock on the sidecar at `path` without waiting.
pub async fn try_acquire_file_lock(
    path: impl Into<PathBuf>,
    timeout_ms: Option<i64>,
    companion_path: Option<PathBuf>,
) -> FileLockAcquireResult {
    let path = path.into();
    let outcome = bounded(budget(timeout_ms), move || {
        let companion = companion_path.as_deref().map(lock_path).transpose()?;
        platform::try_acquire_with(&lock_path(&path)?, companion.as_deref())
    })
    .await;
    let (status, lock) = match outcome {
        Ok(Some(inner)) => (FileLockAcquireStatus::Acquired, Some(FileLock { inner: Some(inner) })),
        Ok(None) => (FileLockAcquireStatus::Held, None),
        Err(fault) => {
            return FileLockAcquireResult {
                status: fault.kind.into(),
                lock: None,
                code: Some(fault.code),
                message: Some(fault.message),
            };
        }
    };
    FileLockAcquireResult { status, lock, code: None, message: None }
}

/// Report whether any lock handle, in any process including this one, holds
/// the lock at `path`, without taking it.
pub async fn probe_file_lock(
    path: impl Into<PathBuf>,
    timeout_ms: Option<i64>,
) -> FileLockProbeResult {
    let path = path.into();
    match bounded(budget(timeout_ms), move || platform::probe(&lock_path(&path)?)).await {
        Ok(held) => FileLockProbeResult {
            state: if held { FileLockProbeState::Held } else { FileLockProbeState::Free },
            reason: None,
            code: None,
            message: None,
        },
        Err(fault) => FileLockProbeResult {
            state: FileLockProbeState::Unknown,
            reason: Some(fault.kind),
            code: Some(fault.code),
            message: Some(fault.message),
        },
    }
}

/// Remove a free lock sidecar whose recorded file is gone, with its companion,
/// in two calls: the first marks it (0640), a later one removes it once aged.
pub async fn prune_file_lock(
    path: impl Into<PathBuf>,
    min_age_ms: i64,
    companion_path: Option<PathBuf>,
    timeout_ms: Option<i64>,
    mark_grace_ms: Option<i64>,
) -> FileLockPruneResult {
    let path = path.into();
    let min_age = Duration::from_millis(min_age_ms.max(0).unsigned_abs());
    let mark_grace = Duration::from_millis(
        mark_grace_ms.unwrap_or(DEFAULT_MARK_GRACE_MS).max(0).unsigned_abs(),
    );
    let outcome = bounded(budget(timeout_ms), move || {
        let companion = companion_path.as_deref().map(lock_path).transpose()?;
        platform::prune(&lock_path(&path)?, companion.as_deref(), min_age, mark_grace)
    })
    .await;
    match outcome {
        Ok(Pruned { status, code }) => {
            FileLockPruneResult { status, code: code.map(str::to_owned), message: None }
        }
        Err(fault) => FileLockPruneResult {
            status: fault.kind.into(),
            code: Some(fault.code),
            message: Some(fault.message),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::{FileLockFailure, bounded, budget};

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("test runtime")
    }

    #[test]
    fn budget_defaults_truncates_and_clamps() {
        assert_eq!(budget(None), Duration::from_secs(2));
        assert_eq!(budget(Some(0)), Duration::from_millis(1));
        assert_eq!(budget(Some(-5)), Duration::from_millis(1));
        assert_eq!(budget(Some(i64::MIN)), Duration::from_millis(1));
        assert_eq!(budget(Some(250)), Duration::from_millis(250));
        assert_eq!(budget(Some(i64::MAX)), Duration::from_secs(60));
    }

    struct DropSignal(mpsc::Sender<()>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    #[test]
    fn a_call_past_its_budget_times_out_and_its_late_output_is_dropped() {
        let runtime = runtime();
        let (sender, dropped) = mpsc::channel();
        let outcome = runtime.block_on(bounded(Duration::from_millis(20), move || {
            std::thread::sleep(Duration::from_millis(200));
            Ok(DropSignal(sender))
        }));
        assert_eq!(outcome.map(|_| ()).expect_err("times out").kind, FileLockFailure::TimedOut);
        dropped
            .recv_timeout(Duration::from_secs(10))
            .expect("the late output is dropped once the call finishes");
        drop(runtime);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_lock_acquired_past_its_budget_is_released() {
        let _window = super::platform::tests::spawn_window();
        let dir = super::platform::tests::TempDir::new("late");
        let path = dir.path("s.session-owner");
        let runtime = runtime();
        let (sender, dropped) = mpsc::channel();
        let late = path.clone();
        let outcome = runtime.block_on(bounded(Duration::from_millis(20), move || {
            std::thread::sleep(Duration::from_millis(200));
            let lock = super::platform::try_acquire(&late)?;
            Ok((lock.expect("free"), DropSignal(sender)))
        }));
        assert_eq!(outcome.map(|_| ()).expect_err("times out").kind, FileLockFailure::TimedOut);
        dropped
            .recv_timeout(Duration::from_secs(10))
            .expect("the late lock is dropped once the call finishes");
        let probe = super::platform::probe(&path);
        assert!(!probe.expect("probe"), "a lock taken past its budget stays held");
        drop(runtime);
    }

    #[test]
    fn a_call_within_its_budget_returns_its_value() {
        assert_eq!(
            runtime().block_on(bounded(Duration::from_secs(5), || Ok(7))).expect("value"),
            7
        );
    }
}

//! Managed-store compare-and-append / compare-and-replace protections.
//!
//! 1:1 Rust port of the transcript identity-fence and Linux `flock` writer
//! serialization from upstream `crates/pi-natives/src/recovery_fs.rs` and
//! `packages/coding-agent/src/session/internal/managed-session-storage.ts`.
//!
//! Design properties:
//! - Before writing bytes to an existing managed transcript, the writer takes a
//!   bounded exclusive `flock` on Linux (`MANAGED_TRANSCRIPT_LOCK_BUDGET = 2s`),
//!   re-verifies the open descriptor and directory entry against the expected
//!   [`ManagedFileIdentity`], and refuses with [`ManagedAppendIdentityMismatchError`]
//!   if another process modified or replaced the transcript.
//! - A bounded wait timeout returns [`ManagedWriteError::TranscriptBusy`]
//!   (`"transcript_busy"`), which is a retryable pre-write refusal that does NOT
//!   latch a persistence failure.
//! - Any failure or identity change *after* bytes have been written is reported
//!   as [`ManagedCommittedMutationError`] (`"identity_changed_after_write"` or
//!   I/O uncertainty) rather than a clean pre-write refusal.

use crate::ownership::operator_error::OperatorError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

/// How long a managed append or rewrite waits for another writer's `flock` hold
/// on the same transcript before failing closed with retryable `transcript_busy`.
pub const MANAGED_TRANSCRIPT_LOCK_BUDGET: Duration = Duration::from_secs(2);

/// Operator text for a fence rejection during startup, before this process ran
/// anything in the session: the resume itself did not happen.
pub const RESUME_REJECTED_OPERATOR_MESSAGE: &str =
    "Session was resumed by another process; this resume did not run. Retry, or resume a different session.";

/// Exact operator stop message when an append fence detects an external change
/// to the live transcript before writing.
pub const MANAGED_APPEND_IDENTITY_MISMATCH_OPERATOR_MESSAGE: &str =
    "Another process changed this session's transcript, so this process stopped saving to it. To continue, reopen the session with /resume (or gjc --resume), or fork it with gjc --fork.";

/// Pre-mutation codes that guarantee no bytes reached the transcript.
pub const MANAGED_APPEND_PRE_WRITE_CODES: &[&str] = &[
    "content_too_large",
    "too_large",
    "header_patch_write_failed",
    "identity_mismatch",
    "transcript_busy",
    "destination_busy",
];

/// Snapshot of a regular transcript file's identity used to fence appends and rewrites.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedFileIdentity {
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    pub size: u64,
    pub mtime_ns: i128,
    pub ctime_ns: i128,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

impl ManagedFileIdentity {
    /// Whether filesystem metadata matches (ignoring optional SHA-256).
    pub fn matches_metadata(&self, other: &Self) -> bool {
        self.dev == other.dev
            && self.ino == other.ino
            && self.nlink == other.nlink
            && self.size == other.size
            && self.mtime_ns == other.mtime_ns
            && self.ctime_ns == other.ctime_ns
    }

    /// Strict match including SHA-256 whenever `self.sha256` is populated.
    pub fn matches_expected(&self, current: &Self) -> bool {
        if !self.matches_metadata(current) {
            return false;
        }
        match (&self.sha256, &current.sha256) {
            (Some(expected), Some(actual)) => expected == actual,
            (Some(_), None) => false,
            (None, _) => true,
        }
    }
}

/// A pre-mutation append fence rejection: no bytes from this append were written.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("managed_append_identity_mismatch")]
pub struct ManagedAppendIdentityMismatchError {
    pub relative_path: String,
}

impl ManagedAppendIdentityMismatchError {
    pub fn new(relative_path: impl Into<String>) -> Self {
        Self { relative_path: relative_path.into() }
    }

    pub fn code(&self) -> &'static str {
        "managed_append_identity_mismatch"
    }

    pub fn operator_message_text(&self) -> &'static str {
        MANAGED_APPEND_IDENTITY_MISMATCH_OPERATOR_MESSAGE
    }
}

impl OperatorError for ManagedAppendIdentityMismatchError {
    fn machine_code(&self) -> &str {
        self.code()
    }

    fn operator_message(&self) -> Option<&str> {
        Some(MANAGED_APPEND_IDENTITY_MISMATCH_OPERATOR_MESSAGE)
    }
}

/// Mutation error after bytes may already have reached disk (outcome uncertain).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("managed_{operation}_committed_outcome_uncertain: {detail}")]
pub struct ManagedCommittedMutationError {
    pub operation: &'static str,
    pub detail: String,
}

impl ManagedCommittedMutationError {
    pub fn append(detail: impl Into<String>) -> Self {
        Self { operation: "append", detail: detail.into() }
    }

    pub fn replace(detail: impl Into<String>) -> Self {
        Self { operation: "replace", detail: detail.into() }
    }
}

/// Outcome error from managed compare-and-append / compare-and-replace writes.
#[derive(Debug, thiserror::Error)]
pub enum ManagedWriteError {
    #[error(transparent)]
    IdentityMismatch(#[from] ManagedAppendIdentityMismatchError),
    #[error("transcript_busy")]
    TranscriptBusy,
    #[error(transparent)]
    CommittedUncertain(#[from] ManagedCommittedMutationError),
    #[error("{code}: {detail}")]
    PreWriteRefusal { code: &'static str, detail: String },
    #[error("io error: {0}")]
    Io(#[from] io::Error),
}

impl ManagedWriteError {
    /// Retryable bounded lock contention: neither latches persistence failure nor stops the writer.
    pub fn is_transcript_busy(&self) -> bool {
        matches!(self, Self::TranscriptBusy)
            || matches!(self, Self::PreWriteRefusal { code, .. } if *code == "transcript_busy" || *code == "destination_busy")
    }

    /// Whether the failure is guaranteed to have happened before any byte was written.
    pub fn is_pre_write_refusal(&self) -> bool {
        match self {
            Self::IdentityMismatch(_) | Self::TranscriptBusy => true,
            Self::PreWriteRefusal { code, .. } => MANAGED_APPEND_PRE_WRITE_CODES.contains(code),
            Self::CommittedUncertain(_) | Self::Io(_) => false,
        }
    }

    /// Operator-facing text when available (specifically for `IdentityMismatch`).
    pub fn operator_message_opt(&self) -> Option<&str> {
        match self {
            Self::IdentityMismatch(err) => err.operator_message(),
            _ => None,
        }
    }
}

/// Compute SHA-256 hex digest of an open file descriptor from byte 0 (restoring seek position).
fn hash_open_file(file: &mut File) -> io::Result<String> {
    let saved = file.stream_position().unwrap_or(0);
    file.seek(SeekFrom::Start(0))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let _ = file.seek(SeekFrom::Start(saved));
    Ok(hex_lower(&hasher.finalize()))
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Build a [`ManagedFileIdentity`] from `Metadata` (Unix-exact `dev`/`ino`/`nlink`/`mtime_ns`/`ctime_ns`).
pub fn identity_from_metadata(meta: &fs::Metadata, sha256: Option<String>) -> ManagedFileIdentity {
    #[cfg(unix)]
    {
        let mtime_ns = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
        let ctime_ns = i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec());
        ManagedFileIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
            nlink: meta.nlink(),
            size: meta.size(),
            mtime_ns,
            ctime_ns,
            sha256,
        }
    }
    #[cfg(not(unix))]
    {
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos() as i128);
        ManagedFileIdentity {
            dev: 0,
            ino: 0,
            nlink: 1,
            size: meta.len(),
            mtime_ns,
            ctime_ns: mtime_ns,
            sha256,
        }
    }
}

/// Capture identity of an already-open regular file descriptor.
pub fn capture_file_identity(file: &mut File, with_hash: bool) -> io::Result<ManagedFileIdentity> {
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let sha256 = if with_hash { Some(hash_open_file(file)?) } else { None };
    Ok(identity_from_metadata(&meta, sha256))
}

/// Capture identity of a file path without following a symlink at the final component.
pub fn capture_managed_identity(path: &Path, with_hash: bool) -> io::Result<ManagedFileIdentity> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW);
    let mut file = opts.open(path)?;
    capture_file_identity(&mut file, with_hash)
}

/// Exclusive bounded `flock` on Linux matching upstream `recovery_fs::lock_managed_transcript`.
///
/// - Retries `EWOULDBLOCK` every 5ms and `EINTR` up to `budget`, then returns `Err("transcript_busy")`.
/// - Gracefully degrades (no-op `Ok(())`) on filesystems without usable `flock`:
///   `ENOLCK`, `EOPNOTSUPP`, `ENOSYS`, `EBADF`.
#[cfg(target_os = "linux")]
pub(crate) fn lock_managed_transcript_with_budget(file: &File, budget: Duration) -> Result<(), &'static str> {
    use std::os::unix::io::AsRawFd;
    let deadline = Instant::now() + budget;
    loop {
        // SAFETY: `file` owns a live descriptor; the lock releases automatically on close.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(());
        }
        match io::Error::last_os_error().raw_os_error() {
            Some(libc::EINTR) => {
                if Instant::now() >= deadline {
                    return Err("transcript_busy");
                }
            }
            Some(libc::EWOULDBLOCK) => {
                if Instant::now() >= deadline {
                    return Err("transcript_busy");
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Some(libc::ENOLCK | libc::EOPNOTSUPP | libc::ENOSYS | libc::EBADF) => return Ok(()),
            _ => return Err("io_error"),
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn lock_managed_transcript_with_budget(_file: &File, _budget: Duration) -> Result<(), &'static str> {
    Ok(())
}

fn path_dev_ino_matches(path: &Path, dev: u64, ino: u64) -> io::Result<bool> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Ok(false);
    }
    let named = identity_from_metadata(&meta, None);
    Ok(named.dev == dev && named.ino == ino)
}

fn relative_label(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

/// Compare-and-append bytes to a managed transcript, fenced on `expected`.
///
/// Uses [`MANAGED_TRANSCRIPT_LOCK_BUDGET`] (2s) for Linux `flock` serialization.
pub fn append_managed_checked(
    path: &Path,
    expected: &ManagedFileIdentity,
    bytes: &[u8],
) -> Result<ManagedFileIdentity, ManagedWriteError> {
    append_managed_checked_with_budget(path, expected, bytes, MANAGED_TRANSCRIPT_LOCK_BUDGET)
}

/// Same as [`append_managed_checked`] with an explicit lock wait budget (useful for tests).
pub fn append_managed_checked_with_budget(
    path: &Path,
    expected: &ManagedFileIdentity,
    bytes: &[u8],
    lock_budget: Duration,
) -> Result<ManagedFileIdentity, ManagedWriteError> {
    let mut opts = OpenOptions::new();
    opts.read(true).append(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW);
    let mut file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(ManagedWriteError::IdentityMismatch(ManagedAppendIdentityMismatchError::new(
                relative_label(path),
            )));
        }
        Err(e) => return Err(ManagedWriteError::Io(e)),
    };

    if let Err(code) = lock_managed_transcript_with_budget(&file, lock_budget) {
        return match code {
            "transcript_busy" => Err(ManagedWriteError::TranscriptBusy),
            other => Err(ManagedWriteError::PreWriteRefusal { code: other, detail: other.to_string() }),
        };
    }

    let need_hash = expected.sha256.is_some();
    let current = capture_file_identity(&mut file, need_hash)?;
    if !expected.matches_expected(&current) {
        return Err(ManagedWriteError::IdentityMismatch(ManagedAppendIdentityMismatchError::new(
            relative_label(path),
        )));
    }

    // A replacement that swapped the name while this append waited for the lock
    // left `file` displaced: writing it would land outside the live transcript.
    let named_matches = match path_dev_ino_matches(path, expected.dev, expected.ino) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(ManagedWriteError::Io(e)),
    };
    if !named_matches {
        return Err(ManagedWriteError::IdentityMismatch(ManagedAppendIdentityMismatchError::new(
            relative_label(path),
        )));
    }

    let expected_after_size = expected
        .size
        .checked_add(bytes.len() as u64)
        .ok_or_else(|| ManagedWriteError::PreWriteRefusal {
            code: "too_large",
            detail: "append size overflow".into(),
        })?;

    // Commit phase: from here bytes may have reached disk, so failures are uncertain.
    file.write_all(bytes)
        .map_err(|e| ManagedWriteError::CommittedUncertain(ManagedCommittedMutationError::append(e.to_string())))?;
    file.sync_all()
        .map_err(|e| ManagedWriteError::CommittedUncertain(ManagedCommittedMutationError::append(format!("fsync_failed: {e}"))))?;

    let post = capture_file_identity(&mut file, need_hash).map_err(|e| {
        ManagedWriteError::CommittedUncertain(ManagedCommittedMutationError::append(e.to_string()))
    })?;
    if post.dev != expected.dev || post.ino != expected.ino || post.size != expected_after_size {
        return Err(ManagedWriteError::CommittedUncertain(ManagedCommittedMutationError::append(
            "identity_changed_after_write",
        )));
    }
    let named_post = fs::symlink_metadata(path).map_err(|e| {
        ManagedWriteError::CommittedUncertain(ManagedCommittedMutationError::append(format!(
            "identity_changed_after_write: {e}"
        )))
    })?;
    let named_id = identity_from_metadata(&named_post, None);
    if named_id.dev != post.dev || named_id.ino != post.ino || named_id.size != post.size {
        return Err(ManagedWriteError::CommittedUncertain(ManagedCommittedMutationError::append(
            "identity_changed_after_write",
        )));
    }

    Ok(post)
}

/// Compare-and-replace a managed transcript atomically via `0600` staged temp file + rename.
///
/// When `expected` is `Some`, acquires the Linux `flock` on the destination inode and
/// verifies its identity + directory entry before swapping, returning
/// [`ManagedWriteError::TranscriptBusy`] or [`ManagedWriteError::IdentityMismatch`]
/// without mutating the destination.
pub fn replace_managed_checked(
    path: &Path,
    expected: Option<&ManagedFileIdentity>,
    bytes: &[u8],
    with_hash: bool,
) -> Result<ManagedFileIdentity, ManagedWriteError> {
    replace_managed_checked_with_budget(path, expected, bytes, with_hash, MANAGED_TRANSCRIPT_LOCK_BUDGET)
}

pub fn replace_managed_checked_with_budget(
    path: &Path,
    expected: Option<&ManagedFileIdentity>,
    bytes: &[u8],
    with_hash: bool,
    lock_budget: Duration,
) -> Result<ManagedFileIdentity, ManagedWriteError> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let name = relative_label(path);
    let attempt_id = uuid::Uuid::new_v4().to_string();
    let staging = dir.join(format!(".{name}.{attempt_id}.replacement"));

    let mut stage_opts = OpenOptions::new();
    stage_opts.write(true).create_new(true);
    #[cfg(unix)]
    stage_opts.mode(0o600);
    let mut staged_file = stage_opts.open(&staging)?;
    let write_res = staged_file.write_all(bytes).and_then(|()| staged_file.sync_all());
    drop(staged_file);
    if let Err(e) = write_res {
        let _ = fs::remove_file(&staging);
        return Err(ManagedWriteError::Io(e));
    }

    let _held_lock: Option<File> = if let Some(exp) = expected {
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        opts.custom_flags(libc::O_NOFOLLOW);
        let mut dest_file = match opts.open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let _ = fs::remove_file(&staging);
                return Err(ManagedWriteError::IdentityMismatch(ManagedAppendIdentityMismatchError::new(name)));
            }
            Err(e) => {
                let _ = fs::remove_file(&staging);
                return Err(ManagedWriteError::Io(e));
            }
        };
        if let Err(code) = lock_managed_transcript_with_budget(&dest_file, lock_budget) {
            let _ = fs::remove_file(&staging);
            return match code {
                "transcript_busy" => Err(ManagedWriteError::TranscriptBusy),
                other => Err(ManagedWriteError::PreWriteRefusal { code: other, detail: other.to_string() }),
            };
        }
        let current = match capture_file_identity(&mut dest_file, exp.sha256.is_some()) {
            Ok(id) => id,
            Err(e) => {
                let _ = fs::remove_file(&staging);
                return Err(ManagedWriteError::Io(e));
            }
        };
        let named_matches = path_dev_ino_matches(path, exp.dev, exp.ino).unwrap_or(false);
        if !exp.matches_expected(&current) || !named_matches {
            let _ = fs::remove_file(&staging);
            return Err(ManagedWriteError::IdentityMismatch(ManagedAppendIdentityMismatchError::new(name)));
        }
        Some(dest_file)
    } else {
        None
    };

    if let Err(e) = fs::rename(&staging, path) {
        let _ = fs::remove_file(&staging);
        return Err(ManagedWriteError::Io(e));
    }
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    let post = capture_managed_identity(path, with_hash).map_err(|e| {
        ManagedWriteError::CommittedUncertain(ManagedCommittedMutationError::replace(e.to_string()))
    })?;
    Ok(post)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_managed_checked_succeeds_and_advances_identity() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("s.jsonl");
        fs::write(&file, "line1\n").unwrap();

        let id0 = capture_managed_identity(&file, true).unwrap();
        let id1 = append_managed_checked(&file, &id0, b"line2\n").unwrap();
        assert_eq!(id1.dev, id0.dev);
        assert_eq!(id1.ino, id0.ino);
        assert_eq!(id1.size, id0.size + 6);
        assert_ne!(id1.sha256, id0.sha256);
        assert_eq!(fs::read_to_string(&file).unwrap(), "line1\nline2\n");
    }

    #[test]
    fn append_managed_checked_rejects_external_modification_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("s.jsonl");
        fs::write(&file, "line1\n").unwrap();
        let stale = capture_managed_identity(&file, true).unwrap();

        // Another writer appends concurrently.
        let mut other = OpenOptions::new().append(true).open(&file).unwrap();
        other.write_all(b"external\n").unwrap();
        drop(other);

        let err = append_managed_checked(&file, &stale, b"mine\n").unwrap_err();
        assert!(matches!(err, ManagedWriteError::IdentityMismatch(_)));
        assert!(err.is_pre_write_refusal());
        assert_eq!(
            err.operator_message_opt(),
            Some(MANAGED_APPEND_IDENTITY_MISMATCH_OPERATOR_MESSAGE)
        );
        // No bytes from the refused append landed on disk.
        assert_eq!(fs::read_to_string(&file).unwrap(), "line1\nexternal\n");
    }

    #[test]
    fn append_managed_checked_rejects_external_inode_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("s.jsonl");
        fs::write(&file, "line1\n").unwrap();
        let stale = capture_managed_identity(&file, false).unwrap();

        let replacement = dir.path().join("replacement.jsonl");
        fs::write(&replacement, "line1\n").unwrap();
        fs::rename(&replacement, &file).unwrap();

        let err = append_managed_checked(&file, &stale, b"mine\n").unwrap_err();
        assert!(matches!(err, ManagedWriteError::IdentityMismatch(_)));
        assert_eq!(fs::read_to_string(&file).unwrap(), "line1\n");
    }

    #[test]
    fn replace_managed_checked_fences_and_swaps_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("s.jsonl");
        fs::write(&file, "v1\n").unwrap();
        let id0 = capture_managed_identity(&file, true).unwrap();

        let id1 = replace_managed_checked(&file, Some(&id0), b"v2-longer\n", true).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "v2-longer\n");
        assert_eq!(id1.size, 10);

        // Stale identity must be rejected without clobbering v2.
        let err = replace_managed_checked(&file, Some(&id0), b"stale\n", true).unwrap_err();
        assert!(matches!(err, ManagedWriteError::IdentityMismatch(_)));
        assert_eq!(fs::read_to_string(&file).unwrap(), "v2-longer\n");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_flock_contention_returns_retryable_transcript_busy() {
        use std::os::unix::io::AsRawFd;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("s.jsonl");
        fs::write(&file, "line1\n").unwrap();
        let id0 = capture_managed_identity(&file, false).unwrap();

        let holder = OpenOptions::new().read(true).write(true).open(&file).unwrap();
        assert_eq!(unsafe { libc::flock(holder.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);

        let err = append_managed_checked_with_budget(&file, &id0, b"line2\n", Duration::from_millis(40))
            .unwrap_err();
        assert!(err.is_transcript_busy());
        assert!(err.is_pre_write_refusal());
        assert_eq!(fs::read_to_string(&file).unwrap(), "line1\n");

        // Releasing the lock lets the retry succeed cleanly.
        drop(holder);
        let id1 = append_managed_checked_with_budget(&file, &id0, b"line2\n", Duration::from_millis(200))
            .unwrap();
        assert_eq!(id1.size, id0.size + 6);
        assert_eq!(fs::read_to_string(&file).unwrap(), "line1\nline2\n");
    }
}

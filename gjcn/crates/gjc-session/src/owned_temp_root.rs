//! Per-process owned temp-root naming and `gjc gc` collection/pruning.
//!
//! 1:1 Rust port of upstream:
//! - `packages/coding-agent/src/gjc-runtime/owned-temp-root.ts`
//! - `packages/coding-agent/src/gjc-runtime/owned-temp-root-gc.ts`
//!
//! Each root is named `<prefix><owner pid>[.<scope>]-<random>` where on Linux
//! `<scope>` is the first 16 hex chars of `sha256("<boot_id>\0<pid_ns_ino>")`.
//! A root is removable only when its owner PID probes dead (`ESRCH`) and, on
//! Linux, the root carries the collector's own owner scope.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

/// Bound the scan so a pathological temp directory cannot stall `gjc gc`.
pub const OWNED_TEMP_ROOT_MAX_ENTRIES: usize = 50_000;

/// Kind of per-process owned temporary root managed by `gjc gc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnedTempRootKind {
    ShellSnapshots,
    SdkSnapshots,
    PythonRunners,
}

impl OwnedTempRootKind {
    pub const ALL: [Self; 3] = [Self::ShellSnapshots, Self::SdkSnapshots, Self::PythonRunners];

    pub const fn store_name(self) -> &'static str {
        match self {
            Self::ShellSnapshots => "shell_snapshots",
            Self::SdkSnapshots => "sdk_snapshots",
            Self::PythonRunners => "python_runners",
        }
    }

    pub const fn prefix(self) -> &'static str {
        match self {
            Self::ShellSnapshots => "gjc-shell-snapshots-",
            Self::SdkSnapshots => "gjc-sdk-snapshots-",
            Self::PythonRunners => "gjc-python-runner-",
        }
    }

    /// Kinds still reclaimed by PID alone off Linux (upstream `PID_ONLY_OFF_LINUX`).
    pub const fn allows_pid_only_off_linux(self) -> bool {
        matches!(self, Self::ShellSnapshots)
    }
}

/// Owner identity parsed from an owned temp root directory name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerIdentity {
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

/// Compute owner scope for a kernel boot ID and PID-namespace inode:
/// first 16 lowercase hex chars of `sha256("{boot_id}\0{pid_namespace}")`.
pub fn owner_scope_of(boot_id: &str, pid_namespace: u64) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("{boot_id}\0{pid_namespace}").as_bytes());
    let digest = hasher.finalize();
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(16);
    for &b in &digest[..8] {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Host-and-PID-namespace identity of this process on Linux, or `None` elsewhere / unreadable.
pub fn current_owner_scope() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()?
            .trim()
            .to_string();
        if boot_id.is_empty() {
            return None;
        }
        let pid_ns_ino = fs::metadata("/proc/self/ns/pid").ok()?.ino();
        Some(owner_scope_of(&boot_id, pid_ns_ino))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// `mkdtemp`-style prefix template for a root of `kind` owned by this process.
pub fn owned_temp_root_template(temp_root: &Path, kind: OwnedTempRootKind) -> PathBuf {
    let pid = std::process::id();
    let pid_part = match current_owner_scope() {
        Some(scope) => format!("{pid}.{scope}"),
        None => pid.to_string(),
    };
    temp_root.join(format!("{}{pid_part}-", kind.prefix()))
}

/// Parse owner PID and optional 16-hex Linux scope from a temp root basename.
pub fn parse_owned_temp_root_owner(kind: OwnedTempRootKind, name: &str) -> Option<OwnerIdentity> {
    let rest = name.strip_prefix(kind.prefix())?;
    let dash = rest.find('-')?;
    let (owner_part, random_part) = (&rest[..dash], &rest[dash + 1..]);
    if random_part.is_empty() || random_part.contains('-') {
        return None;
    }
    let (pid_str, scope) = match owner_part.split_once('.') {
        Some((p, s)) => {
            if s.len() != 16 || !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                return None;
            }
            (p, Some(s.to_string()))
        }
        None => (owner_part, None),
    };
    if pid_str.is_empty() || pid_str.starts_with('0') || !pid_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let pid: u32 = pid_str.parse().ok()?;
    if pid == 0 {
        return None;
    }
    Some(OwnerIdentity { pid, scope })
}

/// Resolve the temp root directory using the same precedence as upstream `resolveTempRoot`.
pub fn resolve_temp_root(env: Option<&[(String, String)]>, is_windows: bool) -> PathBuf {
    let lookup = |k: &str| -> Option<String> {
        if let Some(pairs) = env {
            pairs.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone())
        } else {
            std::env::var(k).ok()
        }
    };
    if is_windows {
        if let Some(v) = lookup("TEMP").filter(|s| !s.is_empty()) {
            return PathBuf::from(v);
        }
        if let Some(v) = lookup("TMP").filter(|s| !s.is_empty()) {
            return PathBuf::from(v);
        }
        return std::env::temp_dir();
    }
    if let Some(v) = lookup("TMPDIR").filter(|s| !s.is_empty()) {
        return PathBuf::from(v);
    }
    std::env::temp_dir()
}

/// PID liveness classification used by GC adapters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PidProbeStatus {
    Alive,
    Dead,
    Unknown,
}

impl PidProbeStatus {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Alive => "alive",
            Self::Dead => "dead",
            Self::Unknown => "unknown",
        }
    }
}

/// Default local PID probe using `kill(pid, 0)`.
pub fn probe_pid_default(pid: u32) -> PidProbeStatus {
    #[cfg(unix)]
    {
        let Ok(raw) = libc::pid_t::try_from(pid) else {
            return PidProbeStatus::Unknown;
        };
        if raw <= 0 {
            return PidProbeStatus::Dead;
        }
        // SAFETY: `kill(pid, 0)` only checks existence and permissions.
        if unsafe { libc::kill(raw, 0) } == 0 {
            return PidProbeStatus::Alive;
        }
        match io::Error::last_os_error().raw_os_error() {
            Some(libc::ESRCH) => PidProbeStatus::Dead,
            Some(libc::EPERM) => PidProbeStatus::Alive,
            _ => PidProbeStatus::Unknown,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        PidProbeStatus::Unknown
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnedTempRootRecord {
    pub store: String,
    pub id: String,
    pub path: PathBuf,
    pub status: String,
    pub stale: bool,
    pub removable: bool,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_status: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnedTempRootDiagnostic {
    pub store: String,
    pub scope: String,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OwnedTempRootCollectResult {
    pub records: Vec<OwnedTempRootRecord>,
    pub warnings: Vec<OwnedTempRootDiagnostic>,
    pub errors: Vec<OwnedTempRootDiagnostic>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnedTempRootPruneOutcome {
    Removed,
    Skipped(String),
    Error(String),
}

struct Classified {
    status: String,
    stale: bool,
    pid: Option<u32>,
    pid_status: Option<String>,
    reason: String,
}

fn owned_by_current_user(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: `getuid` is always safe on Unix.
        meta.uid() == unsafe { libc::getuid() }
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

fn classify_inner(
    kind: OwnedTempRootKind,
    dir: &Path,
    is_linux: bool,
    collector_scope: Option<&str>,
    probe: &dyn Fn(u32) -> PidProbeStatus,
) -> io::Result<Option<Classified>> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !meta.is_dir() {
        return Ok(Some(Classified {
            status: "not_directory".into(),
            stale: false,
            pid: None,
            pid_status: None,
            reason: "Not a real directory (symlink or file)".into(),
        }));
    }
    if !owned_by_current_user(&meta) {
        return Ok(Some(Classified {
            status: "foreign_owner".into(),
            stale: false,
            pid: None,
            pid_status: None,
            reason: "Owned by another user".into(),
        }));
    }
    let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let Some(owner) = parse_owned_temp_root_owner(kind, name) else {
        return Ok(Some(Classified {
            status: "unowned".into(),
            stale: false,
            pid: None,
            pid_status: Some("none".into()),
            reason: "Created before temp roots recorded their owner; no owner to prove dead".into(),
        }));
    };

    if is_linux {
        let Some(host_scope) = collector_scope else {
            return Ok(Some(Classified {
                status: "unowned".into(),
                stale: false,
                pid: None,
                pid_status: Some("none".into()),
                reason: "Cannot determine this host's owner scope; keeping the root".into(),
            }));
        };
        let Some(owner_scope) = owner.scope.as_deref() else {
            return Ok(Some(Classified {
                status: "unowned".into(),
                stale: false,
                pid: None,
                pid_status: Some("none".into()),
                reason: "Created before temp roots recorded their host and PID namespace; no owner scope to verify".into(),
            }));
        };
        if owner_scope != host_scope {
            return Ok(Some(Classified {
                status: "foreign_scope".into(),
                stale: false,
                pid: None,
                pid_status: Some("none".into()),
                reason: "Owned by a process on another host or in another PID namespace".into(),
            }));
        }
    } else if !kind.allows_pid_only_off_linux() {
        return Ok(Some(Classified {
            status: "unowned".into(),
            stale: false,
            pid: None,
            pid_status: Some("none".into()),
            reason: "No host identity on this platform; another host sharing the temp directory may own it".into(),
        }));
    }

    let status = probe(owner.pid);
    let label = status.label().to_string();
    if status == PidProbeStatus::Dead {
        Ok(Some(Classified {
            status: "dead".into(),
            stale: true,
            pid: Some(owner.pid),
            pid_status: Some(label),
            reason: "Owner process is gone".into(),
        }))
    } else {
        Ok(Some(Classified {
            status: label.clone(),
            stale: false,
            pid: Some(owner.pid),
            pid_status: Some(label),
            reason: "Owner process may still use it".into(),
        }))
    }
}

/// Collect owned temp roots for `kind` under `temp_root`.
pub fn collect_owned_temp_roots(
    kind: OwnedTempRootKind,
    temp_root: &Path,
    probe: &dyn Fn(u32) -> PidProbeStatus,
) -> OwnedTempRootCollectResult {
    collect_owned_temp_roots_with_scope(
        kind,
        temp_root,
        cfg!(target_os = "linux"),
        current_owner_scope().as_deref(),
        probe,
    )
}

pub fn collect_owned_temp_roots_with_scope(
    kind: OwnedTempRootKind,
    temp_root: &Path,
    is_linux: bool,
    collector_scope: Option<&str>,
    probe: &dyn Fn(u32) -> PidProbeStatus,
) -> OwnedTempRootCollectResult {
    let mut result = OwnedTempRootCollectResult::default();
    let prefix = kind.prefix();
    let rd = match fs::read_dir(temp_root) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return result,
        Err(e) => {
            result.errors.push(OwnedTempRootDiagnostic {
                store: kind.store_name().into(),
                scope: temp_root.to_string_lossy().into_owned(),
                message: e.to_string(),
            });
            return result;
        }
    };
    let mut names: Vec<String> = rd
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .filter(|name| name.starts_with(prefix))
        .collect();
    if names.len() > OWNED_TEMP_ROOT_MAX_ENTRIES {
        result.warnings.push(OwnedTempRootDiagnostic {
            store: kind.store_name().into(),
            scope: temp_root.to_string_lossy().into_owned(),
            message: format!("Scan truncated at {OWNED_TEMP_ROOT_MAX_ENTRIES} entries"),
        });
        names.truncate(OWNED_TEMP_ROOT_MAX_ENTRIES);
    }

    for name in names {
        let dir = temp_root.join(&name);
        match classify_inner(kind, &dir, is_linux, collector_scope, probe) {
            Ok(Some(c)) => {
                result.records.push(OwnedTempRootRecord {
                    store: kind.store_name().into(),
                    id: name,
                    path: dir,
                    status: c.status,
                    stale: c.stale,
                    removable: c.stale,
                    action: if c.stale { "would_remove".into() } else { "none".into() },
                    pid: c.pid,
                    pid_status: c.pid_status,
                    reason: c.reason,
                });
            }
            Ok(None) => {}
            Err(e) => {
                result.errors.push(OwnedTempRootDiagnostic {
                    store: kind.store_name().into(),
                    scope: dir.to_string_lossy().into_owned(),
                    message: e.to_string(),
                });
            }
        }
    }
    result
}

/// Re-validate and remove a stale owned temp root directory.
pub fn prune_owned_temp_root(
    kind: OwnedTempRootKind,
    dir: &Path,
    probe: &dyn Fn(u32) -> PidProbeStatus,
) -> OwnedTempRootPruneOutcome {
    prune_owned_temp_root_with_scope(
        kind,
        dir,
        cfg!(target_os = "linux"),
        current_owner_scope().as_deref(),
        probe,
    )
}

pub fn prune_owned_temp_root_with_scope(
    kind: OwnedTempRootKind,
    dir: &Path,
    is_linux: bool,
    collector_scope: Option<&str>,
    probe: &dyn Fn(u32) -> PidProbeStatus,
) -> OwnedTempRootPruneOutcome {
    let classified = match classify_inner(kind, dir, is_linux, collector_scope, probe) {
        Ok(Some(c)) => c,
        Ok(None) => return OwnedTempRootPruneOutcome::Skipped("Temp root disappeared".into()),
        Err(e) => return OwnedTempRootPruneOutcome::Error(e.to_string()),
    };
    if !classified.stale {
        return OwnedTempRootPruneOutcome::Skipped(format!(
            "Temp root no longer eligible ({})",
            classified.status
        ));
    }
    match fs::remove_dir_all(dir) {
        Ok(()) => OwnedTempRootPruneOutcome::Removed,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            OwnedTempRootPruneOutcome::Skipped("Temp root disappeared".into())
        }
        Err(e) => OwnedTempRootPruneOutcome::Error(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_owned_temp_root_owner_validates_pid_and_scope() {
        let scope = owner_scope_of("boot-123", 4026531836);
        assert_eq!(scope.len(), 16);

        let name = format!("gjc-sdk-snapshots-4242.{scope}-abcdef");
        let parsed = parse_owned_temp_root_owner(OwnedTempRootKind::SdkSnapshots, &name).unwrap();
        assert_eq!(parsed.pid, 4242);
        assert_eq!(parsed.scope.as_deref(), Some(scope.as_str()));

        let legacy = "gjc-shell-snapshots-4242-abcdef";
        let parsed_legacy =
            parse_owned_temp_root_owner(OwnedTempRootKind::ShellSnapshots, legacy).unwrap();
        assert_eq!(parsed_legacy.pid, 4242);
        assert_eq!(parsed_legacy.scope, None);

        // Invalid names rejected
        assert!(parse_owned_temp_root_owner(OwnedTempRootKind::SdkSnapshots, "gjc-sdk-snapshots-0-abc").is_none());
        assert!(parse_owned_temp_root_owner(OwnedTempRootKind::SdkSnapshots, "gjc-sdk-snapshots-12.short-abc").is_none());
        assert!(parse_owned_temp_root_owner(OwnedTempRootKind::SdkSnapshots, "gjc-sdk-snapshots-12-a-b").is_none());
    }

    #[test]
    fn linux_gc_prunes_dead_same_scope_and_keeps_foreign_unowned_or_live() {
        let tmp = tempfile::tempdir().unwrap();
        let my_scope = owner_scope_of("boot-a", 100);
        let other_scope = owner_scope_of("boot-b", 100);

        let dead_mine = tmp.path().join(format!("gjc-sdk-snapshots-1001.{my_scope}-aaa"));
        let alive_mine = tmp.path().join(format!("gjc-sdk-snapshots-1002.{my_scope}-bbb"));
        let foreign = tmp.path().join(format!("gjc-sdk-snapshots-1001.{other_scope}-ccc"));
        let unowned = tmp.path().join("gjc-sdk-snapshots-1001-ddd");
        for d in [&dead_mine, &alive_mine, &foreign, &unowned] {
            fs::create_dir_all(d).unwrap();
        }

        let probe = |pid: u32| {
            if pid == 1001 {
                PidProbeStatus::Dead
            } else {
                PidProbeStatus::Alive
            }
        };

        let collected = collect_owned_temp_roots_with_scope(
            OwnedTempRootKind::SdkSnapshots,
            tmp.path(),
            true,
            Some(&my_scope),
            &probe,
        );
        assert_eq!(collected.records.len(), 4);
        let by_id = |suffix: &str| {
            collected
                .records
                .iter()
                .find(|r| r.id.ends_with(suffix))
                .unwrap()
        };
        assert!(by_id("-aaa").stale && by_id("-aaa").status == "dead");
        assert!(!by_id("-bbb").stale && by_id("-bbb").status == "alive");
        assert!(!by_id("-ccc").stale && by_id("-ccc").status == "foreign_scope");
        assert!(!by_id("-ddd").stale && by_id("-ddd").status == "unowned");

        assert_eq!(
            prune_owned_temp_root_with_scope(
                OwnedTempRootKind::SdkSnapshots,
                &dead_mine,
                true,
                Some(&my_scope),
                &probe
            ),
            OwnedTempRootPruneOutcome::Removed
        );
        assert!(!dead_mine.exists());

        assert!(matches!(
            prune_owned_temp_root_with_scope(
                OwnedTempRootKind::SdkSnapshots,
                &foreign,
                true,
                Some(&my_scope),
                &probe
            ),
            OwnedTempRootPruneOutcome::Skipped(_)
        ));
        assert!(foreign.exists());
    }
}

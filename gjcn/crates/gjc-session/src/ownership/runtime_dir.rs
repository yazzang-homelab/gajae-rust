//! Shared runtime lock directory security checks.
//!
//! Ported 1:1 from upstream `packages/coding-agent/src/session/session-storage.ts`
//! (`canonicalPathSync`, `assertAppendLockHomeNotSharedWritable`, `assertNoReparsePath`,
//! `prepareRuntimeLockDirectory`, `assertRuntimeLockDirectoryUnchanged`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

/// Canonicalize `value` if reachable, otherwise resolve lexically.
pub fn canonical_path_sync(value: &Path) -> PathBuf {
    fs::canonicalize(value).unwrap_or_else(|_| std::path::absolute(value).unwrap_or_else(|_| value.to_path_buf()))
}

/// Refuse a home directory that another POSIX user can write: foreign-owned (not uid or root),
/// world-writable without sticky bit, or group-writable through a group other than primary gid
/// without sticky bit.
pub fn assert_append_lock_home_not_shared_writable(home: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        let meta = fs::metadata(home).map_err(|e| format!("errno:{}:{}", errno_str(&e), e))?;
        let mode = meta.mode();
        // SAFETY: getuid/getgid have no preconditions.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        let sticky = (mode & 0o1000) != 0;
        let foreign_owner = meta.uid() != uid && meta.uid() != 0;
        let world_writable = (mode & 0o002) != 0 && !sticky;
        let group_writable = (mode & 0o020) != 0 && !sticky && meta.gid() != gid;
        if foreign_owner || world_writable || group_writable {
            return Err(format!("append_lock_home_shared_writable: {}", home.display()));
        }
    }
    let _ = home;
    Ok(())
}

/// Verify that no component below `home` up to `target` is a symlink/reparse point.
pub fn assert_no_reparse_below(home: &Path, target: &Path) -> Result<(), String> {
    let rel = target
        .strip_prefix(home)
        .map_err(|_| format!("path_outside_trusted_home: {}", target.display()))?;
    let mut cur = home.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(format!("reparse_path_refused: {}", cur.display()));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) => return Err(format!("errno:{}:{}", errno_str(&e), e)),
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryIdentity {
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
}

#[derive(Debug, Clone)]
pub struct RuntimeLockDirectory {
    pub path: PathBuf,
    pub directories: Vec<DirectoryIdentity>,
    pub label: String,
}

fn is_valid_lock_dir_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=64).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes[1..].iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

fn runtime_lock_directory_label(name: &str) -> String {
    name.strip_suffix('s').unwrap_or(name).to_string()
}

fn real_directory_identity(pathname: &Path, label: &str) -> Result<DirectoryIdentity, String> {
    let meta = fs::symlink_metadata(pathname).map_err(|e| format!("errno:{}:{}", errno_str(&e), e))?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(format!("Unsafe {label} directory: {}", pathname.display()));
    }
    #[cfg(unix)]
    let (dev, ino) = (meta.dev(), meta.ino());
    #[cfg(not(unix))]
    let (dev, ino) = (0u64, 0u64);
    Ok(DirectoryIdentity { path: pathname.to_path_buf(), dev, ino })
}

/// Ensure a single directory exists with owner-only mode `0o700`, owned by current euid, not a symlink.
fn ensure_owner_only_dir(dir: &Path, label: &str) -> Result<(), String> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!("Unsafe {label} directory: {}", dir.display()));
            }
            #[cfg(unix)]
            {
                // SAFETY: geteuid has no preconditions.
                let euid = unsafe { libc::geteuid() };
                if meta.uid() != euid {
                    return Err(format!("Unsafe {label} directory owner: {}", dir.display()));
                }
                if meta.mode() & 0o077 != 0 {
                    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                        .map_err(|e| format!("errno:{}:{}", errno_str(&e), e))?;
                    let after = fs::symlink_metadata(dir)
                        .map_err(|e| format!("errno:{}:{}", errno_str(&e), e))?;
                    if after.mode() & 0o077 != 0 {
                        return Err(format!("Unsafe {label} directory mode: {}", dir.display()));
                    }
                }
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut b = fs::DirBuilder::new();
            #[cfg(unix)]
            b.mode(0o700);
            match b.create(dir) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(format!("errno:{}:{}", errno_str(&err), err)),
            }
            #[cfg(unix)]
            {
                // Re-apply 0o700 to overcome restrictive/permissive umask and verify.
                let meta = fs::symlink_metadata(dir)
                    .map_err(|e| format!("errno:{}:{}", errno_str(&e), e))?;
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(format!("Unsafe {label} directory: {}", dir.display()));
                }
                // SAFETY: geteuid has no preconditions.
                if meta.uid() != unsafe { libc::geteuid() } {
                    return Err(format!("Unsafe {label} directory owner: {}", dir.display()));
                }
                if meta.mode() & 0o777 != 0o700 {
                    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                        .map_err(|e| format!("errno:{}:{}", errno_str(&e), e))?;
                }
            }
            Ok(())
        }
        Err(e) => Err(format!("errno:{}:{}", errno_str(&e), e)),
    }
}

/// Fail closed when any directory in the prepared lock namespace was replaced after setup.
pub fn assert_runtime_lock_directory_unchanged(
    directories: &[DirectoryIdentity],
    code: &str,
    label: &str,
) -> Result<(), String> {
    for expected in directories {
        let current = real_directory_identity(&expected.path, label)
            .map_err(|_| format!("{code}: {}", expected.path.display()))?;
        if current.dev != expected.dev || current.ino != expected.ino {
            return Err(format!("{code}: {}", expected.path.display()));
        }
    }
    Ok(())
}

/// Create `<trusted_home>/.gjc/runtime/<name>` with shared security checks and capture its
/// directory identities for `assert_runtime_lock_directory_unchanged`.
pub fn prepare_runtime_lock_directory(
    name: &str,
    trusted_home: &Path,
) -> Result<RuntimeLockDirectory, String> {
    if !is_valid_lock_dir_name(name) {
        return Err(format!("Invalid runtime lock directory name: {name}"));
    }
    let home = canonical_path_sync(trusted_home);
    assert_append_lock_home_not_shared_writable(&home)?;
    let gjc_root = home.join(".gjc");
    let runtime_root = gjc_root.join("runtime");
    let lock_root = runtime_root.join(name);
    assert_no_reparse_below(&home, &lock_root)?;
    let label = runtime_lock_directory_label(name);
    ensure_owner_only_dir(&gjc_root, &label)?;
    ensure_owner_only_dir(&runtime_root, &label)?;
    ensure_owner_only_dir(&lock_root, &label)?;
    let directories = vec![
        real_directory_identity(&gjc_root, &label)?,
        real_directory_identity(&runtime_root, &label)?,
        real_directory_identity(&lock_root, &label)?,
    ];
    Ok(RuntimeLockDirectory { path: lock_root, directories, label })
}

/// Extract an uppercase POSIX errno name from a `std::io::Error`, if recognized.
pub fn errno_str(err: &io::Error) -> &'static str {
    #[cfg(unix)]
    if let Some(code) = err.raw_os_error() {
        return match code {
            libc::EACCES => "EACCES",
            libc::EAGAIN => "EAGAIN",
            libc::EBADF => "EBADF",
            libc::EDQUOT => "EDQUOT",
            libc::EEXIST => "EEXIST",
            libc::EINVAL => "EINVAL",
            libc::EIO => "EIO",
            libc::EISDIR => "EISDIR",
            libc::ELOOP => "ELOOP",
            libc::EMFILE => "EMFILE",
            libc::ENAMETOOLONG => "ENAMETOOLONG",
            libc::ENFILE => "ENFILE",
            libc::ENOENT => "ENOENT",
            libc::ENOLCK => "ENOLCK",
            libc::ENOMEM => "ENOMEM",
            libc::ENOSPC => "ENOSPC",
            libc::ENOTDIR => "ENOTDIR",
            libc::ENXIO => "ENXIO",
            libc::EPERM => "EPERM",
            libc::EROFS => "EROFS",
            libc::ESTALE => "ESTALE",
            libc::ETXTBSY => "ETXTBSY",
            _ => "EIO",
        };
    }
    let _ = err;
    "EIO"
}

/// Parse an encoded `errno:<CODE>:...` prefix from internal runtime-dir errors.
pub fn parse_encoded_errno(message: &str) -> Option<&str> {
    let rest = message.strip_prefix("errno:")?;
    let (code, _) = rest.split_once(':')?;
    let valid = code.starts_with('E')
        && code.len() >= 2
        && code.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
    valid.then_some(code)
}

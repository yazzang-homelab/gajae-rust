//! 사이드카 파일 입출력: 설치 호스트 id, 상태 파일 잠금, 원자 쓰기, 폴더 만들기.
//!
//! 원본 근거: `config/machine-identity.ts`(호스트 id), `gjc-runtime/session-state-lock.ts`(상태 파일 잠금 프로토콜),
//! `coordinator-mcp/durability.ts`(`writeCoordinatorAtomic`·`ensureCoordinatorDirectory`), `sidecar`의 `coordinatorTransactionLockFile`(`../locks/mutation.lock`).
//! 같은 잠금 파일을 원본 프로세스도 쥐므로 파일 모양(소유자 JSON, 풀린 뒤의 묘비)을 원본과 같게 둔다.

use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;
use std::time::{Duration, Instant};

/// 잠금이 낡았다고 보는 나이(원본 `LOCK_STALE_MS`).
const STALE: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_millis(5);

pub type Result<T> = std::result::Result<T, String>;

pub fn io(error: std::io::Error) -> String {
    error.to_string()
}

/// 원본 `config/machine-identity.ts`의 `ConfigDirectoryError.operatorMessage` (#8074):
/// 경로를 노출하지 않고 `GJC_CONFIG_DIR` 환경 변수 우회를 안내한다.
pub fn config_directory_operator_error(error: &io::Error) -> String {
    let reason = if error.kind() == io::ErrorKind::PermissionDenied || matches!(error.raw_os_error(), Some(libc::EPERM | libc::EACCES)) {
        "Permission denied".to_string()
    } else {
        error.to_string()
    };
    format!(
        "gjc could not create or write to the configuration directory. Check that your home directory is writable, or set the GJC_CONFIG_DIR environment variable to override the default location. Error: {reason}"
    )
}

/// 원본 `session-state-lock.ts`의 `TRANSIENT_LOCK_ERROR_CODES` (`EBUSY`/`ENOTEMPTY`/`EPERM`/`EACCES` 및
/// Windows `access_denied`/`sharing_violation` 경합 분류).
#[allow(dead_code)]
pub fn is_transient_lock_contention(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EBUSY | libc::ENOTEMPTY | libc::EPERM | libc::EACCES))
}

// ───────────────────────────── 호스트 id ─────────────────────────────

// 설치 호스트 id는 SDK 공유 상태층 크레이트가 한 곳에서 만든다(원본 `loadInstallationHostId`).
// 설정 루트 생성·권한 설정 실패는 #8074 경로 비노출 운영자 오류 문구로 감싼다.
pub use gjc_sdk_state::host_identity::hex;

pub fn installation_host_id(config_root: &Path) -> Result<String> {
    if let Err(err) = fs::DirBuilder::new().recursive(true).mode(0o700).create(config_root).and_then(|()| fs::set_permissions(config_root, fs::Permissions::from_mode(0o700))) {
        return Err(config_directory_operator_error(&err));
    }
    gjc_sdk_state::host_identity::installation_host_id(config_root)
}

// ───────────────────────────── 폴더·원자 쓰기 ─────────────────────────────

// 원본 `durability.ts`의 구현은 SDK 공유 상태층 크레이트가 한 곳에서 가진다.
pub use gjc_sdk_state::durability::{ensure_dir, write_atomic};

pub use gjc_sdk_state::state_lock::{age, with_state_lock};

/// 세션 폴더의 `locks/mutation.lock`: 상태 파일 잠금 바깥의 이름공간 전체 트랜잭션 잠금(원본 `withCoordinatorTransactionLock`).
/// 원본은 일반 폴더식 잠금이라 쓰는 동안만 폴더가 있고, 끝나면 `locks/`만 빈 채로 남는다(실측).
pub fn with_transaction_lock<T>(state_file: &Path, operation: impl FnOnce() -> Result<T>) -> Result<T> {
    let locks = state_file.parent().and_then(Path::parent).ok_or("state file has no session root")?.join("locks");
    ensure_dir(&locks)?;
    let guard = locks.join("mutation.lock");
    let started = Instant::now();
    loop {
        match fs::DirBuilder::new().mode(0o700).create(&guard) {
            Ok(()) => break,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists || matches!(e.raw_os_error(), Some(libc::EBUSY | libc::ENOTEMPTY)) => {
                if started.elapsed() > Duration::from_secs(60) {
                    return Err(format!("transaction lock is unavailable: {}", guard.display()));
                }
                if e.kind() == io::ErrorKind::AlreadyExists && age(&guard) > STALE {
                    let _ = fs::remove_dir(&guard);
                }
                std::thread::sleep(RETRY);
            }
            Err(e) => return Err(io(e)),
        }
    }
    let result = operation();
    let _ = fs::remove_dir(&guard);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_directory_error_is_path_free_and_mentions_override() {
        let err = io::Error::from_raw_os_error(libc::EACCES);
        let msg = config_directory_operator_error(&err);
        assert!(msg.contains("GJC_CONFIG_DIR"), "{msg}");
        assert!(msg.contains("Permission denied"), "{msg}");
        assert!(!msg.contains("/home/"), "{msg}");
    }

    #[test]
    fn transient_lock_contention_codes_match_upstream() {
        assert!(is_transient_lock_contention(&io::Error::from_raw_os_error(libc::EBUSY)));
        assert!(is_transient_lock_contention(&io::Error::from_raw_os_error(libc::ENOTEMPTY)));
        assert!(is_transient_lock_contention(&io::Error::from_raw_os_error(libc::EPERM)));
        assert!(is_transient_lock_contention(&io::Error::from_raw_os_error(libc::EACCES)));
        assert!(!is_transient_lock_contention(&io::Error::from_raw_os_error(libc::ENOENT)));
    }

    #[test]
    fn installation_host_id_reports_operator_error_on_unwritable_config_root() {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("readonly");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
        let err = installation_host_id(&locked.join("cfg")).unwrap_err();
        let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o700));
        assert!(err.contains("GJC_CONFIG_DIR"), "{err}");
        assert!(err.contains("Permission denied"), "{err}");
        assert!(!err.contains(&locked.display().to_string()), "error must stay path-free: {err}");
    }
}

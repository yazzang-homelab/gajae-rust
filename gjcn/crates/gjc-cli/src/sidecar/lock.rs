//! 사이드카 파일 입출력: 설치 호스트 id, 상태 파일 잠금, 원자 쓰기, 폴더 만들기.
//!
//! 원본 근거: `config/machine-identity.ts`(호스트 id), `gjc-runtime/session-state-lock.ts`(상태 파일 잠금 프로토콜),
//! `coordinator-mcp/durability.ts`(`writeCoordinatorAtomic`·`ensureCoordinatorDirectory`), `sidecar`의 `coordinatorTransactionLockFile`(`../locks/mutation.lock`).
//! 같은 잠금 파일을 원본 프로세스도 쥐므로 파일 모양(소유자 JSON, 풀린 뒤의 묘비)을 원본과 같게 둔다.

use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::time::{Duration, Instant};

/// 잠금이 낡았다고 보는 나이(원본 `LOCK_STALE_MS`).
const STALE: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_millis(5);

pub type Result<T> = std::result::Result<T, String>;

pub fn io(error: std::io::Error) -> String {
    error.to_string()
}

// ───────────────────────────── 호스트 id ─────────────────────────────

// 설치 호스트 id는 SDK 공유 상태층 크레이트가 한 곳에서 만든다(원본 `loadInstallationHostId`).
pub use gjc_sdk_state::host_identity::{hex, installation_host_id};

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
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if age(&guard) > STALE {
                    let _ = fs::remove_dir(&guard);
                } else if started.elapsed() > Duration::from_secs(60) {
                    return Err(format!("transaction lock is unavailable: {}", guard.display()));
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

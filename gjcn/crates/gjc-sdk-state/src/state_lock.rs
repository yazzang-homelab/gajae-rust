//! 상태 파일 잠금. 원본 `gjc-runtime/session-state-lock.ts`의 `withSessionStateFileLock` 프로토콜(소유자 JSON, 풀린 뒤의 묘비).
//! sidecar(`gjc-cli`)와 coordinator MCP(`gjc-coordinator`)가 같은 구현을 쓴다. 같은 잠금 파일을 원본 프로세스도 쥔다.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};

use crate::durability::ensure_dir;
use crate::{Result, io};

/// 잠금이 낡았다고 보는 나이(원본 `LOCK_STALE_MS`).
const STALE: Duration = Duration::from_secs(30);
/// 경합을 기다리는 가장 긴 시간.
const WAIT: Duration = Duration::from_secs(15);
const RETRY: Duration = Duration::from_millis(5);
/// 원본 `LINUX_PROC_START_TIME_FORMAT`.
const LINUX_PROC: &str = "linux-proc-v1";

// ───────────────────────────── 소유자 기록 ─────────────────────────────

/// `/proc/<pid>/stat`의 22번째 칸(시작 시각). 원본 `parseLinuxProcIdentity`.
fn proc_start_time(pid: u32) -> Option<String> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    stat[close + 1..].split_whitespace().nth(19).map(str::to_string)
}

fn live_owner(host_id: &str) -> Value {
    let pid = std::process::id();
    match proc_start_time(pid) {
        Some(start) => json!({"pid": pid, "start_time": start, "start_time_format": LINUX_PROC, "token": uuid::Uuid::new_v4().to_string(), "owner_host_id": host_id}),
        None => json!({"pid": pid, "start_time": "unknown", "token": uuid::Uuid::new_v4().to_string(), "owner_host_id": host_id}),
    }
}

/// 풀린 소유자 묘비. pid 1은 모든 pid 이름공간에 있어, `released`를 모르는 옛 읽기 쪽이 이 파일을 지우지 않게 한다.
fn released_owner(host_id: &str) -> Value {
    json!({"pid": 1, "start_time": "unknown", "token": uuid::Uuid::new_v4().to_string(), "owner_host_id": host_id, "released": true})
}

/// 소유자 파일이 가리키는 프로세스가 아직 그 프로세스인가(원본 `ownerProcessAlive`의 Linux 경로).
fn owner_alive(owner: &Value) -> bool {
    if owner.get("released") == Some(&Value::Bool(true)) {
        return false;
    }
    let Some(pid) = owner.get("pid").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok()) else { return false };
    let Some(now) = proc_start_time(pid) else { return false };
    match owner.get("start_time").and_then(Value::as_str) {
        Some("unknown") | None => true,
        Some(start) => start == now,
    }
}

fn read_owner(file: &Path) -> Option<Value> {
    serde_json::from_str(fs::read_to_string(file).ok()?.trim()).ok()
}

/// 소유자 기록을 파일 자리에서 다시 쓴다. 이전보다 짧으면 공백으로 채운다(원본: 풀린 묘비 뒤에 공백이 남는다).
fn rewrite_owner(file: &Path, owner: &Value) -> Result<()> {
    let text = owner.to_string();
    let previous = fs::metadata(file).map(|m| m.len() as usize).unwrap_or(0);
    let mut handle = OpenOptions::new().write(true).custom_flags(libc::O_NOFOLLOW).open(file).map_err(io)?;
    let padded = format!("{text:<width$}", width = previous.max(text.len()));
    handle.write_all(padded.as_bytes()).and_then(|()| handle.sync_all()).map_err(io)?;
    Ok(())
}

/// 소유자 파일을 새로 만들거나(없을 때 배타 생성) 풀린 묘비 자리에 쓴다. 이미 있으면 `false`.
fn create_owner(file: &Path, owner: &Value) -> Result<bool> {
    match OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(file) {
        Ok(mut handle) => {
            handle.write_all(owner.to_string().as_bytes()).and_then(|()| handle.sync_all()).map_err(io)?;
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(io(e)),
    }
}

pub fn age(path: &Path) -> Duration {
    fs::metadata(path).and_then(|m| m.modified()).ok().and_then(|t| SystemTime::now().duration_since(t).ok()).unwrap_or_default()
}

// ───────────────────────────── 상태 파일 잠금 ─────────────────────────────

/// 상태 파일 `<파일>.lock` 아래의 임계 구역(원본 `withSessionStateFileLock`).
///
/// 순서: ① `<잠금>.transition` 폴더를 `mkdir`로 쥔다(소유자는 `.transition.owner`) → ② `<잠금>` 파일에 소유자 JSON → ③ 전이 폴더를
/// 풀고(소유자를 묘비로 고쳐 쓰고 `rmdir`) → 작업 → ④ `<잠금>`을 묘비로 고쳐 쓴다. 풀린 파일은 지우지 않고 남긴다(실측).
pub fn with_state_lock<T>(state_file: &Path, host_id: &str, operation: impl FnOnce() -> Result<T>) -> Result<T> {
    let lock = PathBuf::from(format!("{}.lock", state_file.display()));
    let transition = PathBuf::from(format!("{}.transition", lock.display()));
    let transition_owner = PathBuf::from(format!("{}.transition.owner", lock.display()));
    ensure_dir(state_file.parent().ok_or("state file has no parent")?)?;
    let started = Instant::now();
    loop {
        if started.elapsed() > WAIT {
            return Err(format!("session state lock is unavailable: {}", lock.display()));
        }
        // ① 전이 폴더.
        match fs::DirBuilder::new().mode(0o700).create(&transition) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let owner = read_owner(&transition_owner);
                let dead = owner.as_ref().is_none_or(|o| !owner_alive(o));
                // 죽은 소유자나 풀린 묘비가 남긴 폴더는 잠시 둔 뒤(방금 풀리는 중일 수 있다) 거둔다.
                if (dead && age(&transition) > Duration::from_secs(2)) || age(&transition) > STALE {
                    let _ = fs::remove_dir(&transition);
                }
                std::thread::sleep(RETRY);
                continue;
            }
            Err(e) => return Err(io(e)),
        }
        let claim = live_owner(host_id);
        let claimed = match create_owner(&transition_owner, &claim) {
            Ok(true) => Ok(()),
            Ok(false) => rewrite_owner(&transition_owner, &claim),
            Err(e) => Err(e),
        };
        let release_transition = |host: &str| {
            let _ = rewrite_owner(&transition_owner, &released_owner(host));
            let _ = fs::remove_dir(&transition);
        };
        if let Err(e) = claimed {
            release_transition(host_id);
            return Err(e);
        }
        // ② 잠금 파일.
        let mine = live_owner(host_id);
        let held = match create_owner(&lock, &mine) {
            Ok(true) => Ok(true),
            Ok(false) => match read_owner(&lock) {
                Some(owner) if owner_alive(&owner) && age(&lock) <= STALE => Ok(false),
                _ => rewrite_owner(&lock, &mine).map(|()| true),
            },
            Err(e) => Err(e),
        };
        release_transition(host_id);
        match held {
            Ok(true) => {}
            Ok(false) => {
                std::thread::sleep(RETRY);
                continue;
            }
            Err(e) => return Err(e),
        }
        let result = operation();
        let released = rewrite_owner(&lock, &released_owner(host_id));
        return match (result, released) {
            (Ok(value), Ok(())) => Ok(value),
            (Ok(_), Err(e)) => Err(format!("Session state operation failed and its owner record could not be released: {e}")),
            (Err(e), _) => Err(e),
        };
    }
}


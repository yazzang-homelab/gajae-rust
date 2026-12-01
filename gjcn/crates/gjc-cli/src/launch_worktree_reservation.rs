//! 결정적 시작 worktree 경로에 대한 프로세스 간 예약. 원본 `gjc-runtime/launch-worktree-reservation.ts`.
//!
//! 세션 색인은 오래 가는 소유 기록이지만 갓 계획한 worktree에는 아직 색인 행이 없다. 이 예약이 그 사이를 메운다:
//! 준비 전에 잡고, `host_registered`가 색인에 덧붙은 뒤(또는 시작이 끝날 때) 푼다.
//! 예약은 `<agentDir>/sdk/sessions/launch-worktree-reservations/<sha256(정규 경로)>.lock/info`(JSON)다.
//! 차이: 원본은 제거 전에 네이티브 식별자(`removeFileLockDirForGc`)로 같은 객체인지 묶어 확인하지만, 여기서는 `info` 내용
//! (예약 id·pid·타임스탬프·경로)이 같을 때만 지운다.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

const RESERVATION_VERSION: u64 = 1;
const RESERVATION_DIRECTORY: &str = "launch-worktree-reservations";

#[derive(Clone, Debug)]
struct Record {
    worktree_path: String,
    pid: u64,
    start_time: Option<String>,
    process_incarnation: Option<String>,
    timestamp: u64,
    reservation_id: String,
}

impl Record {
    /// 원본 `JSON.stringify(record)`의 키 순서.
    fn to_json(&self) -> String {
        let mut m = serde_json::Map::new();
        m.insert("version".into(), json!(RESERVATION_VERSION));
        m.insert("worktreePath".into(), json!(self.worktree_path));
        m.insert("pid".into(), json!(self.pid));
        if let Some(t) = &self.start_time {
            m.insert("start_time".into(), json!(t));
        }
        m.insert("processIncarnation".into(), json!(self.process_incarnation));
        m.insert("timestamp".into(), json!(self.timestamp));
        m.insert("reservationId".into(), json!(self.reservation_id));
        Value::Object(m).to_string()
    }

    /// 원본 `isReservationRecord`.
    fn parse(text: &str) -> Option<Self> {
        let v: Value = serde_json::from_str(text).ok()?;
        let obj = v.as_object()?;
        if obj.get("version")?.as_u64()? != RESERVATION_VERSION {
            return None;
        }
        let worktree_path = obj.get("worktreePath")?.as_str().filter(|s| !s.is_empty())?.to_string();
        let pid = obj.get("pid")?.as_u64().filter(|p| *p > 0)?;
        let start_time = match obj.get("start_time") {
            None => None,
            Some(t) => Some(t.as_str().filter(|s| !s.is_empty())?.to_string()),
        };
        let process_incarnation = match obj.get("processIncarnation")? {
            Value::Null => None,
            t => Some(t.as_str().filter(|s| !s.is_empty())?.to_string()),
        };
        let timestamp = obj.get("timestamp")?.as_f64().filter(|t| t.is_finite())? as u64;
        let reservation_id = obj.get("reservationId")?.as_str().filter(|s| !s.is_empty())?.to_string();
        Some(Self { worktree_path, pid, start_time, process_incarnation, timestamp, reservation_id })
    }
}

/// 원본 `resolveEquivalentPath(path.resolve(p))`: 절대·정리한 뒤 실제 경로(실패하면 정리한 경로).
pub fn canonical_worktree_path(worktree_path: &Path) -> String {
    let resolved = crate::launch_worktree::js_resolve(&std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")), &worktree_path.to_string_lossy());
    fs::canonicalize(&resolved).unwrap_or(resolved).to_string_lossy().into_owned()
}

fn reservation_root(agent_dir: &Path) -> PathBuf {
    agent_dir.join("sdk").join("sessions").join(RESERVATION_DIRECTORY)
}

fn reservation_directory(agent_dir: &Path, canonical: &str) -> PathBuf {
    let digest: String = Sha256::digest(canonical.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    reservation_root(agent_dir).join(format!("{digest}.lock"))
}

fn read_reservation(lock_dir: &Path) -> Option<Record> {
    Record::parse(&fs::read_to_string(lock_dir.join("info")).ok()?)
}

/// 원본 `ownerDefinitelyExited`: 프로세스가 없거나, 같은 pid의 다른 인스턴스임이 증명될 때만 참.
fn owner_definitely_exited(record: &Record) -> bool {
    // SAFETY: 신호 0은 프로세스 존재만 확인한다.
    let rc = unsafe { libc::kill(record.pid as libc::pid_t, 0) };
    if rc != 0 {
        return std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
    }
    if let Some(recorded) = &record.process_incarnation
        && let Some(actual) = gjc_sdk_state::process::process_incarnation(record.pid as f64)
    {
        return &actual != recorded;
    }
    if let Some(recorded) = &record.start_time
        && let Some(actual) = gjc_sdk_state::process::ps_start_time(record.pid as f64)
    {
        return &actual != recorded;
    }
    false
}

/// 원본 `removeReservation`: 디스크의 기록이 넘겨받은 기록과 같을 때만 지운다.
fn remove_reservation(lock_dir: &Path, record: &Record) -> bool {
    let Some(on_disk) = fs::read_to_string(lock_dir.join("info")).ok().and_then(|t| Record::parse(&t)) else { return false };
    if on_disk.reservation_id != record.reservation_id
        || on_disk.pid != record.pid
        || on_disk.timestamp != record.timestamp
        || canonical_worktree_path(Path::new(&on_disk.worktree_path)) != canonical_worktree_path(Path::new(&record.worktree_path))
    {
        return false;
    }
    fs::remove_dir_all(lock_dir).is_ok()
}

/// 원본 `tryPublishReservation`: 임시 폴더에 쓰고 이름을 바꿔 한 번에 공개한다. 이미 있으면 `false`.
fn try_publish(lock_dir: &Path, record: &Record) -> Result<bool, String> {
    let pending = PathBuf::from(format!("{}.pending.{}.{}", lock_dir.display(), std::process::id(), uuid::Uuid::new_v4()));
    fs::DirBuilder::new().mode(0o700).create(&pending).map_err(|e| e.to_string())?;
    let outcome = (|| {
        if let Err(e) = fs::write(pending.join("info"), record.to_json()) {
            return Err(e.to_string());
        }
        match fs::rename(&pending, lock_dir) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists || e.raw_os_error() == Some(libc::ENOTEMPTY) => Ok(false),
            Err(e) => Err(e.to_string()),
        }
    })();
    let _ = fs::remove_dir_all(&pending);
    outcome
}

/// 원본 `LaunchWorktreeReservation`: 지워질 때(또는 `release`) 풀린다.
pub struct Reservation {
    lock_dir: PathBuf,
    record: Record,
    released: bool,
}

impl Reservation {
    pub fn release(&mut self) {
        if !std::mem::replace(&mut self.released, true) {
            remove_reservation(&self.lock_dir, &self.record);
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.release();
    }
}

/// 원본 `reserveLaunchWorktree`: 같은 결정적 대상을 다른 살아 있는(또는 확인 안 된) 시작이 쥐고 있으면 `None`.
/// 죽은 소유자·pid 재사용 소유자의 예약은 걷어내고 한 번 더 시도한다.
pub fn reserve(agent_dir: &Path, worktree_path: &Path) -> Result<Option<Reservation>, String> {
    let canonical = canonical_worktree_path(worktree_path);
    let lock_dir = reservation_directory(agent_dir, &canonical);
    fs::DirBuilder::new().recursive(true).mode(0o700).create(lock_dir.parent().unwrap_or(Path::new("/"))).map_err(|e| e.to_string())?;
    let own_start = gjc_sdk_state::process::ps_start_time(std::process::id() as f64);
    let own_incarnation = gjc_sdk_state::process::process_incarnation(std::process::id() as f64);
    for _ in 0..2 {
        let record = Record {
            worktree_path: canonical.clone(),
            pid: u64::from(std::process::id()),
            start_time: own_start.clone(),
            process_incarnation: own_incarnation.clone(),
            timestamp: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64),
            reservation_id: uuid::Uuid::new_v4().to_string(),
        };
        if try_publish(&lock_dir, &record)? {
            return Ok(Some(Reservation { lock_dir, record, released: false }));
        }
        let existing = read_reservation(&lock_dir);
        let Some(existing) = existing.filter(|e| canonical_worktree_path(Path::new(&e.worktree_path)) == canonical && owner_definitely_exited(e)) else { return Ok(None) };
        if !remove_reservation(&lock_dir, &existing) {
            return Ok(None);
        }
    }
    Ok(None)
}

/// 원본 `releaseLaunchWorktreeReservationAfterRegistration`: 해당 worktree가 색인된 뒤에만 임시 예약을 지운다.
pub fn release_after_registration(agent_dir: &Path, worktree_path: &Path) -> Result<(), String> {
    let canonical = canonical_worktree_path(worktree_path);
    let root = reservation_root(agent_dir);
    let entries = match fs::read_dir(&root) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !entry.file_type().is_ok_and(|t| t.is_dir()) || !name.ends_with(".lock") {
            continue;
        }
        let lock_dir = root.join(&name);
        let Some(record) = read_reservation(&lock_dir) else { continue };
        if canonical_worktree_path(Path::new(&record.worktree_path)) != canonical {
            continue;
        }
        remove_reservation(&lock_dir, &record);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_reservation_is_refused_until_the_first_releases() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("wt");
        let mut first = reserve(dir.path(), &target).unwrap().expect("처음은 잡힌다");
        assert!(reserve(dir.path(), &target).unwrap().is_none(), "살아 있는 소유자의 예약은 넘겨받지 못한다");
        first.release();
        assert!(reserve(dir.path(), &target).unwrap().is_some(), "풀린 뒤에는 다시 잡힌다");
    }

    #[test]
    fn a_dead_owner_reservation_is_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("wt");
        let canonical = canonical_worktree_path(&target);
        let lock = reservation_directory(dir.path(), &canonical);
        fs::create_dir_all(&lock).unwrap();
        let dead = Record { worktree_path: canonical, pid: 0x7fff_fff0, start_time: None, process_incarnation: None, timestamp: 1, reservation_id: "old".into() };
        fs::write(lock.join("info"), dead.to_json()).unwrap();
        assert!(reserve(dir.path(), &target).unwrap().is_some());
    }

    #[test]
    fn release_after_registration_removes_only_the_matching_path() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        let mut ra = reserve(dir.path(), &a).unwrap().unwrap();
        let mut rb = reserve(dir.path(), &b).unwrap().unwrap();
        release_after_registration(dir.path(), &a).unwrap();
        assert!(!ra.lock_dir.exists() && rb.lock_dir.exists());
        ra.released = true;
        rb.release();
    }

    #[test]
    fn record_round_trips_in_the_original_key_order() {
        let r = Record { worktree_path: "/w".into(), pid: 3, start_time: Some("t".into()), process_incarnation: None, timestamp: 9, reservation_id: "i".into() };
        assert_eq!(r.to_json(), r#"{"version":1,"worktreePath":"/w","pid":3,"start_time":"t","processIncarnation":null,"timestamp":9,"reservationId":"i"}"#);
        assert_eq!(Record::parse(&r.to_json()).unwrap().reservation_id, "i");
        assert!(Record::parse(r#"{"version":2}"#).is_none());
    }
}

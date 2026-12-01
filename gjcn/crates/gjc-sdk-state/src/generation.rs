//! 세션별 이벤트 세대 할당. 원본 `sdk/broker/session-index.ts`의 `allocateSessionEventGeneration`(1174-1240).
//!
//! 호스트가 시작할 때마다 새 이벤트 스트림이 열리고, 색인은 세션의 identity를 등록 순서보다 먼저 엔드포인트 세대로 줄 세운다.
//! 벽시계 시각만 쓰면 시계가 뒤로 가거나 같은 ms에 두 번 시작할 때 세대가 앞선 행보다 작아진다. 그래서 세션마다 내구성 있는
//! 상한값(`sdk/event-generations/<sha256(sessionId)>.json`)을 프로세스 간 파일 잠금 아래에서 읽고 올려, 결과가 항상 이전에
//! 할당된 모든 세대보다 크도록 한다. 결과는 `floor` 이상(호스트 시작은 현재 시각을 넘긴다)이다.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::file_lock::{FileLockOptions, with_file_lock};
use crate::host_identity::broker_lock_host_identity;
use crate::js::js_json;
use crate::{Result, io};

const RECORD_VERSION: f64 = 1.0;
const MAX_SAFE: f64 = 9_007_199_254_740_991.0;

/// `<agentDir>/sdk/event-generations/<sha256(sessionId)>.json`.
pub fn generation_file(agent_dir: &Path, session_id: &str) -> PathBuf {
    let digest: String = Sha256::digest(session_id.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    agent_dir.join("sdk").join("event-generations").join(format!("{digest}.json"))
}

/// 원본 `replaceAtomically`: 임시 파일에 쓰고 fsync, rename, 디렉터리 fsync.
pub(crate) fn replace_atomically(file: &Path, contents: &[u8]) -> Result<()> {
    let temporary = PathBuf::from(format!("{}.{}.{}.tmp", file.display(), std::process::id(), uuid::Uuid::new_v4()));
    let outcome = (|| -> Result<()> {
        let mut f = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&temporary).map_err(io)?;
        f.write_all(contents).map_err(io)?;
        f.sync_all().map_err(io)?;
        drop(f);
        fs::rename(&temporary, file).map_err(io)?;
        if let Some(parent) = file.parent() {
            fs::File::open(parent).map_err(io)?.sync_all().map_err(io)?;
        }
        Ok(())
    })();
    let _ = fs::remove_file(&temporary);
    outcome
}

/// 원본 `readEventGenerationHighWater`: 기록이 없을 때만 0. 읽었는데 모양이 다르면 0으로 보지 않고 오류다(시계 역행을 다시 열지 않으려고).
fn read_high_water(file: &Path, session_id: &str) -> Result<f64> {
    let source = match fs::read_to_string(file) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0.0),
        Err(e) => return Err(io(e)),
    };
    let record: Value = serde_json::from_str(&source).unwrap_or(Value::Null);
    let unreadable = || format!("SDK event generation record is unreadable: {}", file.display());
    let version = record.get("version").and_then(Value::as_f64);
    let recorded = record.get("sessionId").and_then(Value::as_str);
    let generation = record.get("generation").and_then(Value::as_f64);
    match (version, recorded, generation) {
        (Some(v), Some(r), Some(g)) if v == RECORD_VERSION && r == session_id && g.fract() == 0.0 && (1.0..=MAX_SAFE).contains(&g) => Ok(g),
        _ => Err(unreadable()),
    }
}

/// 원본 `allocateSessionEventGeneration`. 색인과 같은 잠금 옵션(호스트 id 포함)으로 잠근다.
pub fn allocate_session_event_generation(agent_dir: &Path, session_id: &str, floor: f64) -> Result<f64> {
    let options = FileLockOptions::session_index(&broker_lock_host_identity(agent_dir)?);
    allocate_with_options(agent_dir, session_id, floor, &options)
}

/// 잠금 옵션을 직접 정하는 형태(시험·호스트 id를 이미 가진 호출부용).
pub fn allocate_with_options(agent_dir: &Path, session_id: &str, floor: f64, options: &FileLockOptions) -> Result<f64> {
    if session_id.is_empty() {
        return Err("SDK event generation allocation requires a session id.".into());
    }
    if !floor.is_finite() || floor < 0.0 || floor.fract() != 0.0 || floor > MAX_SAFE {
        return Err("SDK event generation floor must be a non-negative safe integer.".into());
    }
    let file = generation_file(agent_dir, session_id);
    fs::DirBuilder::new().recursive(true).mode(0o700).create(file.parent().ok_or("generation file has no parent")?).map_err(io)?;
    with_file_lock(&file, options, || -> Result<f64> {
        // 세대 0은 직접 세션 GC 울타리 행이 쓴다.
        let next = (read_high_water(&file, session_id)? + 1.0).max(floor).max(1.0);
        if next > MAX_SAFE {
            return Err("SDK event generation is exhausted.".into());
        }
        let body = js_json(&json!({"version": 1, "sessionId": session_id, "generation": next}), None);
        replace_atomically(&file, format!("{body}\n").as_bytes())?;
        Ok(next)
    })
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> FileLockOptions {
        // 동시 할당 시험은 잠금 대기 시간이 아니라 세대가 겹치지 않는지를 본다. 부하가 큰 호스트(전체 회귀 중 CPU 제한)에서
        // 100회×10ms(1초)로는 잠금을 못 잡아 실패한 적이 있어(2026-11-23 h3w9) 10초까지 기다린다.
        FileLockOptions { retries: 1000, retry_delay_ms: 10, ..FileLockOptions::default() }
    }

    #[test]
    fn file_name_is_sha256_of_session_id() {
        let f = generation_file(Path::new("/a"), "abc");
        assert_eq!(f, Path::new("/a/sdk/event-generations/ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad.json"));
    }

    #[test]
    fn strictly_monotonic_when_clock_steps_back_and_repeats() {
        let dir = tempfile::tempdir().unwrap();
        let a = allocate_with_options(dir.path(), "s1", 1_000.0, &opts()).unwrap();
        assert_eq!(a, 1_000.0);
        // 시계가 역행(floor가 더 작음): 상한 위로만 간다.
        let b = allocate_with_options(dir.path(), "s1", 500.0, &opts()).unwrap();
        assert_eq!(b, 1_001.0);
        // 같은 ms를 floor로 두 번: 두 번째가 더 크다.
        let c = allocate_with_options(dir.path(), "s1", 1_001.0, &opts()).unwrap();
        let d = allocate_with_options(dir.path(), "s1", 1_001.0, &opts()).unwrap();
        assert!(d > c && c > b);
        // 다른 세션은 독립이다.
        assert_eq!(allocate_with_options(dir.path(), "s2", 7.0, &opts()).unwrap(), 7.0);
        // floor 0이어도 세대 0은 쓰지 않는다.
        assert_eq!(allocate_with_options(dir.path(), "s3", 0.0, &opts()).unwrap(), 1.0);
    }

    #[test]
    fn record_shape_matches_original() {
        let dir = tempfile::tempdir().unwrap();
        allocate_with_options(dir.path(), "sess", 42.0, &opts()).unwrap();
        let text = fs::read_to_string(generation_file(dir.path(), "sess")).unwrap();
        assert_eq!(text, "{\"version\":1,\"sessionId\":\"sess\",\"generation\":42}\n");
    }

    #[test]
    fn unreadable_record_is_an_error_not_zero() {
        let dir = tempfile::tempdir().unwrap();
        let file = generation_file(dir.path(), "s");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "garbage").unwrap();
        assert!(allocate_with_options(dir.path(), "s", 5.0, &opts()).unwrap_err().contains("unreadable"));
        fs::write(&file, "{\"version\":1,\"sessionId\":\"other\",\"generation\":9}\n").unwrap();
        assert!(allocate_with_options(dir.path(), "s", 5.0, &opts()).is_err());
        assert!(allocate_with_options(dir.path(), "", 5.0, &opts()).is_err());
        assert!(allocate_with_options(dir.path(), "x", -1.0, &opts()).is_err());
    }

    #[test]
    fn concurrent_allocations_never_repeat() {
        let dir = std::sync::Arc::new(tempfile::tempdir().unwrap());
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let dir = dir.clone();
                std::thread::spawn(move || (0..10).map(|_| allocate_with_options(dir.path(), "same", 100.0, &opts()).unwrap() as u64).collect::<Vec<_>>())
            })
            .collect();
        let mut all: Vec<u64> = handles.into_iter().flat_map(|h| h.join().unwrap()).collect();
        let n = all.len();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), n, "세대가 겹쳤다");
        assert_eq!(*all.last().unwrap(), 139);
    }
}

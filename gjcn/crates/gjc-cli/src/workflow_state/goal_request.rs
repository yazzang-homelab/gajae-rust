//! 원본 `gjc-runtime/goal-mode-request.ts`의 소비 쪽(`consumePendingGoalModeRequest`).
//!
//! `gjc ultragoal create-goals`(같은 세션의 bash 안에서 돈 CLI)가 `state/goal-mode-request.json`을 남기면
//! 세션은 성공한 bash가 끝난 뒤 이 요청을 꺼내 목표 모드를 켠다(원본 `#activatePendingGjcGoalModeRequest`, 실행기 `runtime.rs`).
//! 세션 파일에 직접 목표를 적는 `writeCurrentSessionGoalModeState`는 옮기지 않았다: 원본 bash 도구·사용자 bash 모두
//! `GJC_SESSION_FILE`을 넘기지 않아(`buildGjcRuntimeSessionEnv({sessionFile: null})`) 세션 안에서는 늘 `unavailable`이다.

use std::fs;

use serde_json::Value;

use super::Store;
use crate::goal::Provenance;

const REQUEST_VERSION: u64 = 1;

/// 꺼낸 요청(원본 `PendingGoalModeRequest`에서 실행기가 쓰는 두 값).
#[derive(Debug, Clone, PartialEq)]
pub struct Pending {
    pub objective: String,
    /// 요청의 `provenance`. 모양이 틀렸으면 원본 `createGoal`의 기본값처럼 사용자 출처다.
    pub provenance: Provenance,
}

/// 원본 `consumePendingGoalModeRequest`. 파일이 없거나 모양이 틀렸거나 다른 세션의 요청이면 `None`이다
/// (다른 세션의 요청은 지우지 않는다). 꺼낸 요청은 지우고 감사 줄(`prune`/`remove`)을 남긴다.
pub fn consume(store: &Store) -> Result<Option<Pending>, String> {
    let path = store.state_dir().join("goal-mode-request.json");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{e}")),
    };
    let raw: Value = serde_json::from_str(&text).map_err(|e| format!("{e}"))?;
    let objective = raw.get("objective").and_then(Value::as_str).map(str::trim).unwrap_or("");
    if raw.get("version").and_then(Value::as_f64) != Some(REQUEST_VERSION as f64)
        || raw.get("kind").and_then(Value::as_str) != Some("goal_mode_request")
        || raw.get("source").and_then(Value::as_str) != Some("ultragoal")
        || objective.is_empty()
    {
        return Ok(None);
    }
    // 세션 격리: 주인 세션이 찍힌 요청은 그 세션만 꺼낸다. 주인이 없는 옛 요청은 이 cwd의 어느 세션이든 꺼낸다.
    let owner = raw.get("sessionId").and_then(Value::as_str).map(str::trim).unwrap_or("");
    if !owner.is_empty() && owner != store.session_id {
        return Ok(None);
    }
    match fs::remove_file(&path) {
        Ok(()) => super::ug_cli::audit(store, "prune", "remove", &path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{e}")),
    }
    let provenance = raw.get("provenance").and_then(Provenance::from_json).unwrap_or(Provenance::User);
    Ok(Some(Pending { objective: objective.to_string(), provenance }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(tag: &str) -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().expect("임시 폴더");
        let store = Store::new(dir.path(), &format!("sess-{tag}"));
        fs::create_dir_all(store.state_dir()).expect("상태 폴더");
        (dir, store)
    }

    fn write(store: &Store, value: Value) {
        fs::write(store.state_dir().join("goal-mode-request.json"), value.to_string()).expect("요청 쓰기");
    }

    #[test]
    fn 자기_세션_요청은_꺼내고_지운다() {
        let (_dir, s) = store("a");
        write(&s, serde_json::json!({"version": 1, "kind": "goal_mode_request", "source": "ultragoal", "objective": "  끝내기  ", "provenance": {"source": "ultragoal", "runId": "sess-a", "goalId": "G001"}, "sessionId": "sess-a"}));
        let got = consume(&s).expect("소비").expect("요청");
        assert_eq!(got.objective, "끝내기");
        assert_eq!(got.provenance, Provenance::Ultragoal { run_id: "sess-a".into(), goal_id: "G001".into() });
        assert!(!s.state_dir().join("goal-mode-request.json").exists());
        assert_eq!(consume(&s).expect("두 번째"), None);
    }

    #[test]
    fn 다른_세션_요청은_남기고_모양이_틀리면_무시한다() {
        let (_dir, s) = store("b");
        write(&s, serde_json::json!({"version": 1, "kind": "goal_mode_request", "source": "ultragoal", "objective": "x", "sessionId": "other"}));
        assert_eq!(consume(&s).expect("소비"), None);
        assert!(s.state_dir().join("goal-mode-request.json").exists());
        write(&s, serde_json::json!({"version": 2, "kind": "goal_mode_request", "source": "ultragoal", "objective": "x"}));
        assert_eq!(consume(&s).expect("소비"), None);
        write(&s, serde_json::json!({"version": 1, "kind": "goal_mode_request", "source": "ultragoal", "objective": "x"}));
        let got = consume(&s).expect("소비").expect("주인 없는 요청");
        assert_eq!(got.provenance, Provenance::User);
    }
}

//! 세션 정지·회수. 원본 `server.ts` `reapSession`(6351-6735)·`completeDeletionCleanup`(6223-6270)·`recoverIntentDeletion`(6306-6349)·
//! `forcedStaleReleaseProven`(6272-6303)·`isSupersededDeletionIntent`(548-563)·`drainSessionRetainedDeliveries`(6175-6221)·
//! `removeReapedProjection`(6157-6173)·`withSessionTransition`(5028)·`gjc_coordinator_stop_session`(9920-9941).
//! 삭제 장부는 `deletions[deletion_id]`가 `intent → broker_closed → cleanup_pending → completed`로 나아가며, 재시도는 장부가 어디까지 갔는지 보고 이어 간다.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Value, json};

use crate::broker_call::{canonical_workspace, list_workspace, row_endpoint_generation, row_endpoint_incarnation, strict_session_close};
use crate::broker_read::broker_session_id;
use crate::delivery::{acknowledge_public_delivery, claim_public_delivery, recover_expired_public_delivery};
use crate::errors::Failure;
use crate::journal::{EventInput, append_event};
use crate::projection::*;
use crate::txn::{advance_deletion, read_session_transaction, remove_session_transaction};
use crate::wal::*;

pub const TOOL: &str = "gjc_coordinator_stop_session";

// ───────── 세션별 전이 직렬화 ─────────

static TRANSITIONS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();

/// 원본 `withSessionTransition`: 같은 세션의 전이를 한 번에 하나씩만 돌린다.
pub fn with_session_transition<T>(session_id: &str, operation: impl FnOnce() -> T) -> T {
    let table = TRANSITIONS.get_or_init(|| Mutex::new(HashMap::new()));
    let lock = table.lock().unwrap_or_else(|e| e.into_inner()).entry(session_id.to_string()).or_default().clone();
    let result = {
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        operation()
    };
    let mut map = table.lock().unwrap_or_else(|e| e.into_inner());
    // 기다리는 쪽이 없으면(표와 이 손잡이만 남으면) 항목을 치운다.
    if Arc::strong_count(&lock) == 2 {
        map.remove(session_id);
    }
    result
}

// ───────── 결과 ─────────

/// 원본 `reapSession`의 반환.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReapResult {
    pub ok: bool,
    pub reason: Option<String>,
    pub closed: bool,
    pub active_turn_id: Option<String>,
    pub detail: Option<String>,
}

impl ReapResult {
    pub fn done() -> ReapResult {
        ReapResult { ok: true, closed: true, ..ReapResult::default() }
    }
}

pub struct ReapOptions<'a> {
    pub force: bool,
    pub reason: Option<&'a str>,
}

fn is_gone(error: &Failure) -> bool {
    matches!(error, Failure::Message(message) if message == "resource_gone")
}

fn positive_generation(value: Option<&Value>) -> Option<i64> {
    value.and_then(Value::as_i64).filter(|g| *g > 0)
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    str_of(value, key).unwrap_or("")
}

/// 원본 `isSupersededDeletionIntent`: 같은 세션·incarnation의 다른 삭제가 끝났으면 이 intent는 낡았다.
pub fn is_superseded_deletion_intent(entry: &Value, deletions: &[&Value]) -> bool {
    text(entry, "phase") == "intent"
        && deletions.iter().any(|other| text(other, "deletion_id") != text(entry, "deletion_id") && text(other, "session_id") == text(entry, "session_id") && other.get("endpoint_incarnation") == entry.get("endpoint_incarnation") && text(other, "phase") == "completed")
}

// ───────── 투영 정리 ─────────

/// 원본 `removeReapedProjection`: `fs.rm(force)`라 없는 파일은 넘기고 부모 디렉터리는 동기화하지 않는다.
fn remove_quiet(file: &Path) -> Result<(), Failure> {
    match std::fs::remove_file(file) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(failure(e)),
    }
}

fn is_report_id(id: &str) -> bool {
    id.strip_prefix("report-").is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

pub fn remove_reaped_projection(ctx: &Ctx, session_id: &str, turn_ids: &[String], report_ids: &[String]) -> Result<(), Failure> {
    for turn_id in turn_ids {
        remove_quiet(&crate::turns::turn_file(ctx, turn_id))?;
    }
    for report_id in report_ids {
        if is_report_id(report_id) {
            remove_quiet(&ctx.paths.projections.join("reports").join(format!("{report_id}.json")))?;
        }
    }
    for file in report_projection_files(ctx, session_id) {
        remove_quiet(&file)?;
    }
    remove_quiet(&session_file(ctx.paths, session_id))?;
    remove_quiet(&state_file(ctx.paths, session_id))?;
    remove_quiet(&crate::turns::active_turn_file(ctx, session_id))
}

// ───────── 보존 전달 비우기 ─────────

/// 원본 `drainSessionRetainedDeliveries`: 남은 공개 전달을 저널로 내보내고 모두 확인됐으면 true.
fn drain_retained_deliveries(ctx: &Ctx, session_id: &str, endpoint_incarnation: Option<&str>) -> Result<bool, Failure> {
    loop {
        let claims = match claim_public_delivery(ctx.paths, session_id, 128, None) {
            Ok(claims) => claims,
            Err(error) if is_gone(&error) => return Ok(true),
            Err(error) => return Err(error),
        };
        if claims.is_empty() {
            let recovered = match recover_expired_public_delivery(ctx.paths, session_id) {
                Ok(count) => count,
                Err(error) if is_gone(&error) => return Ok(true),
                Err(error) => return Err(error),
            };
            if recovered > 0 {
                continue;
            }
            let transaction = read_session_transaction(ctx.paths, session_id)?;
            return Ok(transaction.is_none_or(|t| t["outbox"].as_object().is_none_or(|o| o.values().all(|e| e["public_delivery"]["state"] == "acknowledged"))));
        }
        for (event, fence) in claims {
            let payload = &event["payload"];
            let field = |key: &str| payload.get(key).and_then(Value::as_str).map(String::from);
            let public_id = text(&event, "public_event_id").to_string();
            let appended = append_event(
                &ctx.paths.projections,
                &EventInput {
                    stable_id: Some(public_id.clone()),
                    kind: text(&event, "kind").to_string(),
                    summary: "Coordinator event recorded.".into(),
                    session_id: Some(session_id.to_string()),
                    turn_id: field("turn_id"),
                    question_id: field("question_id"),
                    report_id: field("report_id"),
                    payload_ref: None,
                    metadata: endpoint_incarnation.map(|i| json!({"endpoint_incarnation": i})),
                },
            )?;
            acknowledge_public_delivery(ctx.paths, session_id, &public_id, fence, appended["seq"].as_i64().unwrap_or(0))?;
        }
    }
}

fn cleanup_flag(entry: &Value, key: &str) -> bool {
    entry["cleanup"][key] == true
}

fn id_list(entry: &Value, key: &str) -> Vec<String> {
    entry["cleanup"][key].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default()
}

/// 원본 `completeDeletionCleanup`. 전달이 아직 남았으면 false.
pub fn complete_deletion_cleanup(ctx: &Ctx, entry: &mut Value, reason: Option<&str>, force: bool) -> Result<bool, Failure> {
    let session_id = text(entry, "session_id").to_string();
    let deletion_id = text(entry, "deletion_id").to_string();
    let incarnation = text(entry, "endpoint_incarnation").to_string();
    if !cleanup_flag(entry, "wal") {
        if !drain_retained_deliveries(ctx, &session_id, Some(&incarnation))? {
            return Ok(false);
        }
        let removed = remove_session_transaction(ctx.paths, &session_id, &incarnation)?;
        if !removed && read_session_transaction(ctx.paths, &session_id)?.is_some() {
            return Ok(false);
        }
        entry["cleanup"]["wal"] = json!(true);
        advance_deletion(ctx.paths, &deletion_id, "cleanup_pending", Some(json!({"wal": true})), None)?;
    }
    if !cleanup_flag(entry, "turns") || !cleanup_flag(entry, "reports") || !cleanup_flag(entry, "session") {
        remove_reaped_projection(ctx, &session_id, &id_list(entry, "turn_ids"), &id_list(entry, "report_ids"))?;
        for key in ["turns", "reports", "session"] {
            entry["cleanup"][key] = json!(true);
        }
        advance_deletion(ctx.paths, &deletion_id, "cleanup_pending", Some(json!({"turns": true, "reports": true, "session": true})), None)?;
    }
    if !cleanup_flag(entry, "events") {
        append_event(
            &ctx.paths.projections,
            &EventInput {
                stable_id: Some(format!("reap:{deletion_id}")),
                kind: "session.reaped".into(),
                summary: format!("Session {session_id} closed and reaped{}", reason.filter(|r| !r.is_empty()).map(|r| format!(" ({r})")).unwrap_or_default()),
                session_id: Some(session_id.clone()),
                metadata: Some(json!({"reason": reason, "force": force, "closed": true, "endpoint_incarnation": incarnation})),
                ..EventInput::default()
            },
        )?;
        entry["cleanup"]["events"] = json!(true);
        advance_deletion(ctx.paths, &deletion_id, "cleanup_pending", Some(json!({"events": true})), None)?;
    }
    advance_deletion(ctx.paths, &deletion_id, "completed", Some(json!({"wal": true, "turns": true, "reports": true, "session": true, "events": true})), Some(&json!({"ok": true, "closed": true})))?;
    Ok(true)
}

// ───────── 의도 복구 ─────────

/// 원본 `forcedStaleReleaseProven`: 강제 해제가 이 권한에 대해 남긴 terminal-uncertain 행이면 닫힘의 증거로 쓴다.
fn forced_stale_release_proven(ctx: &Ctx, session_id: &str, workspace: Option<&str>, generation: i64, incarnation: &str) -> bool {
    let Some(workspace) = workspace else { return false };
    let Ok(canonical) = canonical_workspace(workspace) else { return false };
    let Ok(rows) = list_workspace(ctx.access, &canonical) else { return false };
    let matches: Vec<_> = rows.iter().filter(|row| broker_session_id(row) == Some(session_id)).collect();
    if matches.len() != 1 {
        return false;
    }
    let row = matches[0];
    let flag = |a: &str, b: &str| row.get(a) == Some(&json!(true)) || row.get(b) == Some(&json!(true));
    row.get("ambiguous") != Some(&json!(true))
        && flag("terminalUncertain", "terminal_uncertain")
        && flag("forcedStaleRelease", "forced_stale_release")
        && row_endpoint_generation(row) == Some(generation)
        && row_endpoint_incarnation(row, session_id).as_deref() == Some(incarnation)
}

/// 원본 `recoverIntentDeletion`: `intent`에서 멈춘 삭제의 브로커 닫기를 이어 하고 `broker_closed`로 올린다.
pub fn recover_intent_deletion(ctx: &Ctx, entry: &Value) -> Result<(), Failure> {
    let session_id = text(entry, "session_id");
    let incarnation = text(entry, "endpoint_incarnation");
    let Some(session) = read_projection(&session_file(ctx.paths, session_id))?.filter(Value::is_object) else {
        return Err(Failure::coded("state_corrupt", "Close intent has no session authority record."));
    };
    let generation = positive_generation(session.get("endpoint_generation"));
    let (Some(_), Some(generation)) = (optional_string(session.get("cwd")), generation) else { return Err(Failure::coded("state_corrupt", "Close intent authority is incomplete.")) };
    if !forced_stale_release_proven(ctx, session_id, optional_string(session.get("broker_workspace")).as_deref(), generation, incarnation) {
        strict_session_close(ctx.access, json!({"sessionId": session_id, "endpointGeneration": generation, "endpointIncarnation": incarnation}), &format!("coordinator-reap:{session_id}:{incarnation}"), session_id)?;
    }
    advance_deletion(ctx.paths, text(entry, "deletion_id"), "broker_closed", None, Some(&json!({"ok": true, "closed": true, "session_id": session_id})))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, phase: &str) -> Value {
        json!({"deletion_id": id, "session_id": "s", "endpoint_incarnation": "i", "phase": phase})
    }

    #[test]
    fn superseded_intent_needs_another_completed_deletion_of_the_same_incarnation() {
        let intent = entry("a", "intent");
        let done = entry("b", "completed");
        assert!(is_superseded_deletion_intent(&intent, &[&intent, &done]));
        assert!(!is_superseded_deletion_intent(&intent, &[&intent]));
        let mut other = entry("c", "completed");
        other["endpoint_incarnation"] = json!("j");
        assert!(!is_superseded_deletion_intent(&intent, &[&intent, &other]));
        assert!(!is_superseded_deletion_intent(&done, &[&done, &entry("d", "completed")]), "intent가 아니면 낡은 것이 아니다");
    }

    #[test]
    fn report_ids_are_sha256_hex() {
        assert!(is_report_id(&format!("report-{}", "a".repeat(64))));
        assert!(!is_report_id(&format!("report-{}", "A".repeat(64))));
        assert!(!is_report_id("report-abc"));
    }

    #[test]
    fn transition_lock_serialises_one_session_and_cleans_up() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let handles: Vec<_> = (0..4)
            .map(|n| {
                let seen = seen.clone();
                std::thread::spawn(move || {
                    with_session_transition("t-session", || {
                        seen.lock().unwrap().push((n, "in"));
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        seen.lock().unwrap().push((n, "out"));
                    })
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        let seen = seen.lock().unwrap();
        for pair in seen.chunks(2) {
            assert_eq!(pair[0].0, pair[1].0, "한 전이가 끝나기 전에 다른 전이가 들어왔다");
        }
        assert!(TRANSITIONS.get().unwrap().lock().unwrap().is_empty());
    }
}

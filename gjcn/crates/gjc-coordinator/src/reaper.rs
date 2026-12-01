//! 세션 reaper. 원본 `session-reaper.ts`(컨트롤러)와 `server.ts` `createSessionReaper` 배선(6954-7049)·`forceEvictStaleSession`(6845-6952)·
//! `isSessionEndpointStale`(6777-6812)·`brokerEndpointIdentityStale`(6737-6775)·`sessionHasActiveTurn`(6814-6823).
//! 유휴 TTL·점검 주기는 `GJC_COORDINATOR_MCP_SESSION_IDLE_TTL_MS`·`..._SWEEP_INTERVAL_MS`(하한 60초·30초)이다.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Value, json};

use crate::broker_call::{canonical_workspace, exact_authority, strict_session_close};
use crate::errors::Failure;
use crate::policy::{MIN_SESSION_IDLE_TTL_MS, MIN_SESSION_SWEEP_INTERVAL_MS};
use crate::projection::*;
use crate::reads::scan_json_dir;
use crate::reap::{deletion_entry, reap_session};
use crate::stop::{ReapOptions, complete_deletion_cleanup, remove_reaped_projection, with_session_transition};
use crate::turns::read_active_turn;
use crate::txn::{read_session_transaction, record_deletion_intent};
use crate::util::path_resolve;
use crate::wal::*;

/// 원본 session-reaper.ts: 연속 `endpoint_stale` 회수 실패가 이 횟수에 닿으면 강제로 색인에서 치운다.
pub const MAX_REAP_FAILURES: u32 = 3;
/// 원본 session-index.ts `DEAD_HOST_HEARTBEAT_SILENCE_MS`(= 10 × 60초).
const DEAD_HOST_HEARTBEAT_SILENCE_MS: i64 = 600_000;
/// `setTimeout`이 받는 가장 긴 지연.
const MAX_SWEEP_INTERVAL_MS: u64 = (1 << 31) - 1;

/// 원본 `ReapableSession`.
#[derive(Debug, Clone)]
pub struct Reapable {
    pub session_id: String,
    pub ephemeral: bool,
    pub last_activity_ms: i64,
    pub has_active_turn: bool,
}

/// 원본 `selectReapableSessions`.
pub fn select_reapable(sessions: &[Reapable], now: i64, idle_ttl_ms: u64) -> Vec<&Reapable> {
    let ttl = idle_ttl_ms.max(MIN_SESSION_IDLE_TTL_MS) as i64;
    sessions.iter().filter(|s| s.ephemeral && !s.has_active_turn && now - s.last_activity_ms >= ttl).collect()
}

/// 컨트롤러가 기대는 부수 효과(원본 `SessionReaperDeps`).
pub trait ReaperDeps: Send + Sync {
    fn list_sessions(&self) -> Result<Vec<Reapable>, Failure>;
    /// 실패는 이유 글자다. 끝점이 낡아 닫을 수 없으면 `endpoint_stale`.
    fn reap_session(&self, session_id: &str) -> Result<(), String>;
    fn mark_session_dead(&self, session_id: &str) -> Result<(), String>;
    fn now(&self) -> i64;
    fn warn(&self, message: &str);
}

/// 원본 `createSessionReaper`의 상태(연속 실패 수와 겹침 방지).
pub struct Reaper {
    idle_ttl_ms: u64,
    sweep_interval_ms: u64,
    failure_counts: Mutex<HashMap<String, u32>>,
    in_progress: AtomicBool,
}

impl Reaper {
    pub fn new(idle_ttl_ms: u64, sweep_interval_ms: u64) -> Reaper {
        Reaper { idle_ttl_ms: idle_ttl_ms.max(MIN_SESSION_IDLE_TTL_MS), sweep_interval_ms: sweep_interval_ms.clamp(MIN_SESSION_SWEEP_INTERVAL_MS, MAX_SWEEP_INTERVAL_MS), failure_counts: Mutex::new(HashMap::new()), in_progress: AtomicBool::new(false) }
    }

    pub fn sweep_interval(&self) -> Duration {
        Duration::from_millis(self.sweep_interval_ms)
    }

    /// 한 번 훑고 회수한 수를 낸다. 이미 훑는 중이면 0.
    pub fn sweep_once(&self, deps: &dyn ReaperDeps) -> Result<usize, Failure> {
        if self.in_progress.swap(true, Ordering::SeqCst) {
            return Ok(0);
        }
        let result = self.sweep(deps);
        self.in_progress.store(false, Ordering::SeqCst);
        result
    }

    fn sweep(&self, deps: &dyn ReaperDeps) -> Result<usize, Failure> {
        let sessions = deps.list_sessions()?;
        let mut reaped = 0;
        for session in select_reapable(&sessions, deps.now(), self.idle_ttl_ms) {
            let id = session.session_id.as_str();
            match deps.reap_session(id) {
                Ok(()) => {
                    self.failure_counts.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
                    reaped += 1;
                }
                Err(message) => {
                    // 낡은 끝점만 강제 퇴출로 이어진다. 그 밖의 실패는 일시적이라 연속 기록을 끊고 다음에 다시 시도한다.
                    if message != "endpoint_stale" {
                        deps.warn(&format!("session-reaper: failed to reap {id}: {message}"));
                        self.failure_counts.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
                        continue;
                    }
                    let count = self.failure_counts.lock().unwrap_or_else(|e| e.into_inner()).get(id).copied().unwrap_or(0) + 1;
                    if count < MAX_REAP_FAILURES {
                        deps.warn(&format!("session-reaper: failed to reap {id}: {message}"));
                        self.failure_counts.lock().unwrap_or_else(|e| e.into_inner()).insert(id.to_string(), count);
                    } else {
                        deps.warn(&format!("session-reaper: session {id} evicted after {count} consecutive failures ({message})"));
                        self.failure_counts.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
                        if let Err(error) = deps.mark_session_dead(id) {
                            deps.warn(&format!("session-reaper: markSessionDead failed for {id}: {error}"));
                        }
                    }
                }
            }
        }
        Ok(reaped)
    }
}

/// 원본 `isSessionAuthorityError`.
fn is_session_authority_error(error: &Failure) -> bool {
    matches!(error, Failure::Message(m) if matches!(m.as_str(), "coordinator_workdir_outside_allowed_roots" | "coordinator_workdir_roots_required" | "coordinator_workspace_required"))
}

fn is_gone(error: &Failure) -> bool {
    matches!(error, Failure::Message(m) if m == "resource_gone")
}

/// 원본 `listSessions` 배선: 임시 세션의 마지막 활동을 구한다.
pub fn list_reapable(ctx: &Ctx) -> Result<Vec<Reapable>, Failure> {
    let mut out = Vec::new();
    for raw in scan_json_dir(&ctx.paths.projections.join("sessions"))? {
        let session_id = optional_string(raw.get("session_id"));
        let Some(session_id) = session_id.filter(|_| raw.is_object() && raw.get("ephemeral") == Some(&json!(true))) else { continue };
        match ensure_question_transaction(ctx, &session_id) {
            Ok(()) => {}
            // 현재 정책이 더는 허가하지 않는 위치의 세션은 건드리지 않되 훑기 전체를 막지도 않는다(빈 루트 목록만 훑기를 거절).
            Err(error) if is_session_authority_error(&error) && !matches!(&error, Failure::Message(m) if m == "coordinator_workdir_roots_required") => {
                (ctx.diagnostics)(&format!("gjcn: coordinator: session reaper skipped an unauthorized session {session_id}: {error:?}"));
                continue;
            }
            Err(error) if is_gone(&error) => {}
            Err(error) => return Err(error),
        }
        match recover_session_projection(ctx, &session_id) {
            Ok(()) => {}
            Err(error) if is_gone(&error) => {}
            Err(error) => return Err(error),
        }
        // 유휴 판정은 투영 상태 파일이 아니라 내구 WAL(마지막 프롬프트 워터마크, 턴 없는 세션은 생성 시각)로 한다.
        let wal = read_session_transaction(ctx.paths, &session_id)?;
        let wal_stamp = wal.as_ref().and_then(|t| optional_string(t["recovery"].get("prompt_watermark_at")).or_else(|| optional_string(t["canonical"]["session"].get("updated_at"))));
        let state = read_session_state(ctx, &session_id)?;
        let stamp = wal_stamp.or_else(|| optional_string(state.as_ref().and_then(|s| s.get("updated_at")))).or_else(|| optional_string(raw.get("created_at")));
        let last = stamp.as_deref().and_then(parse_iso_ms);
        out.push(Reapable { session_id: session_id.clone(), ephemeral: true, has_active_turn: read_active_turn(ctx, &session_id)?.is_some(), last_activity_ms: last.unwrap_or_else(now_ms) });
    }
    Ok(out)
}

/// 원본 `reaper.reapSession`: 일반 회수 결과를 컨트롤러가 읽는 이유 글자로 바꾼다.
pub fn reap_for_reaper(ctx: &Ctx, session_id: &str) -> Result<(), String> {
    let result = reap_session(ctx, Some(&json!(session_id)), &ReapOptions { force: false, reason: Some("idle_reaper") }).map_err(|e| format!("{e:?}"))?;
    if result.ok {
        return Ok(());
    }
    let stale_close = result.reason.as_deref() == Some("close_failed") && matches!(result.detail.as_deref(), Some("endpoint_stale" | "not_found"));
    Err(if stale_close { "endpoint_stale".to_string() } else { result.reason.unwrap_or_else(|| "session_reap_failed".to_string()) })
}

fn same_path(ctx: &Ctx, left: &str, right: &str) -> bool {
    path_resolve(left, ctx.process_cwd) == path_resolve(right, ctx.process_cwd)
}

/// 원본 `brokerEndpointIdentityStale`: 저장한 끝점 신원이 더는 현재가 아님이 증명될 때만 true. 일시적 읽기 실패는 false.
fn broker_endpoint_identity_stale(ctx: &Ctx, id: &str, workspace: &str, generation: i64, incarnation: &str) -> bool {
    let attempt = (|| -> Result<bool, Failure> {
        let canonical = canonical_workspace(workspace)?;
        let authority = exact_authority(ctx.access, id, &canonical)?;
        // 색인이 같은 신원을 쥐고 있어도 호스트가 죽었을 수 있다. 하트비트가 훨씬 오래 끊겼을 때만 죽은 것으로 본다.
        let dead_host = authority.ambiguous != Some(true) && authority.terminal_uncertain != Some(true) && authority.live == Some(false) && authority.last_heartbeat_at.is_some_and(|at| now_ms() - at >= DEAD_HOST_HEARTBEAT_SILENCE_MS);
        Ok(dead_host || !same_path(ctx, &authority.workspace, workspace) || authority.endpoint_generation != generation || authority.endpoint_incarnation != incarnation)
    })();
    match attempt {
        Ok(stale) => stale,
        Err(Failure::Coded { code, .. }) => code == "endpoint_stale" || code == "not_found",
        Err(_) => false,
    }
}

fn positive_generation(value: Option<&Value>) -> Option<i64> {
    value.and_then(Value::as_i64).filter(|g| *g > 0)
}

/// 원본 `isSessionEndpointStale`: 투영에 신원이 없으면 WAL의 브로커 신원으로 증명한다. 둘 다 없으면 false(지우지 않는다).
fn is_session_endpoint_stale(ctx: &Ctx, session: Option<&Value>, id: &str) -> Result<bool, Failure> {
    let workspace = optional_string(session.and_then(|s| s.get("broker_workspace")));
    let generation = positive_generation(session.and_then(|s| s.get("endpoint_generation")));
    let incarnation = optional_string(session.and_then(|s| s.get("endpoint_incarnation")));
    if let (Some(workspace), Some(generation), Some(incarnation)) = (&workspace, generation, &incarnation) {
        return Ok(broker_endpoint_identity_stale(ctx, id, workspace, generation, incarnation));
    }
    let Some(transaction) = read_session_transaction(ctx.paths, id)? else { return Ok(false) };
    let broker = &transaction["canonical"]["session"]["broker"];
    let (Some(workspace), Some(generation), Some(incarnation)) = (optional_string(broker.get("workspace")), positive_generation(broker.get("endpoint_generation")), optional_string(broker.get("endpoint_incarnation"))) else { return Ok(false) };
    Ok(broker_endpoint_identity_stale(ctx, id, &workspace, generation, &incarnation))
}

/// 원본 `sessionHasActiveTurn`: 후보를 고른 뒤 턴이 시작됐을 수 있으니 잠금 안에서 다시 본다.
fn session_has_active_turn(ctx: &Ctx, id: &str) -> Result<bool, Failure> {
    let transaction = read_session_transaction(ctx.paths, id)?;
    let canonical = transaction.is_some_and(|t| t["canonical"]["turns"].as_object().is_some_and(|turns| turns.values().any(|turn| str_of(turn, "status").is_some_and(|s| ACTIVE_TURN_STATUSES.contains(&s)))));
    Ok(canonical || read_active_turn(ctx, id)?.is_some())
}

/// 원본 `forceEvictStaleSession`: 끝점이 낡은 세션의 내구 흔적(WAL·보존 전달·로스터)을 삭제 장부를 거쳐 정리한다.
fn force_evict_stale_session(ctx: &Ctx, session_id: &str) -> Result<(), Failure> {
    let Some(transaction) = read_session_transaction(ctx.paths, session_id)? else {
        // 정식 상태가 없으면 남은 흔적은 투영뿐이다.
        return remove_reaped_projection(ctx, session_id, &[], &[]);
    };
    // 퇴역의 끝점 권위는 투영이 아니라 WAL에서 온다: WAL 삭제가 그 incarnation으로 울타리를 치기 때문이다.
    let Some(incarnation) = optional_string(transaction["endpoint"].get("incarnation")) else { return Ok(()) };
    let broker = &transaction["canonical"]["session"]["broker"];
    let workspace = optional_string(broker.get("workspace"));
    let generation = positive_generation(broker.get("endpoint_generation"));
    let (Some(workspace), Some(generation)) = (workspace, generation) else { return Ok(()) };
    if broker.get("endpoint_incarnation").and_then(Value::as_str) != Some(incarnation.as_str()) {
        return Ok(());
    }
    // 낡음 증명은 읽기다. 지우기 전에 브로커에게 정확한 세대·incarnation을 색인 잠금 아래에서 원자적으로 울타리 치게 한다.
    let fence = strict_session_close(
        ctx.access,
        json!({"cwd": workspace, "sessionId": session_id, "endpointGeneration": generation, "endpointIncarnation": incarnation, "forceRetireStale": true}),
        &format!("coordinator-reaper-fence:{session_id}:{incarnation}"),
        session_id,
    );
    match fence {
        Ok(result) => {
            if result.get("retired") != Some(&json!(true)) {
                return Ok(());
            }
        }
        Err(Failure::Coded { code, .. }) if code == "not_found" => {}
        Err(_) => return Ok(()),
    }
    let deletion_id = format!("force-evict:{session_id}:{incarnation}");
    let turn_ids: Vec<String> = transaction["canonical"]["turns"].as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
    let mut report_ids: Vec<String> = transaction["canonical"]["reports"].as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
    for file in report_projection_files(ctx, session_id) {
        if let Some(name) = file.file_stem().map(|s| s.to_string_lossy().into_owned())
            && !report_ids.contains(&name)
        {
            report_ids.push(name);
        }
    }
    let mut entry = deletion_entry(&deletion_id, session_id, &incarnation, "cleanup_pending", turn_ids, report_ids);
    record_deletion_intent(ctx.paths, &entry)?;
    complete_deletion_cleanup(ctx, &mut entry, Some("idle_reaper_force_evict"), true)?;
    Ok(())
}

/// 원본 `markSessionDead`: 후보 선정 뒤 상태가 바뀌었을 수 있으니 세션 잠금 안에서 내구 권위를 다시 확인한 뒤에만 퇴출한다.
pub fn mark_session_dead(ctx: &Ctx, session_id: &str) -> Result<(), Failure> {
    with_session_transition(session_id, || {
        if session_has_active_turn(ctx, session_id)? {
            return Ok(());
        }
        let session = read_projection(&session_file(ctx.paths, session_id))?.filter(Value::is_object);
        if !is_session_endpoint_stale(ctx, session.as_ref(), session_id)? {
            return Ok(());
        }
        force_evict_stale_session(ctx, session_id)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicI64;

    struct Fake {
        sessions: Vec<Reapable>,
        outcome: Mutex<HashMap<String, Result<(), String>>>,
        dead: Mutex<Vec<String>>,
        warnings: Mutex<Vec<String>>,
        now: AtomicI64,
    }

    impl ReaperDeps for Fake {
        fn list_sessions(&self) -> Result<Vec<Reapable>, Failure> {
            Ok(self.sessions.clone())
        }
        fn reap_session(&self, id: &str) -> Result<(), String> {
            self.outcome.lock().unwrap().get(id).cloned().unwrap_or(Ok(()))
        }
        fn mark_session_dead(&self, id: &str) -> Result<(), String> {
            self.dead.lock().unwrap().push(id.to_string());
            Ok(())
        }
        fn now(&self) -> i64 {
            self.now.load(Ordering::SeqCst)
        }
        fn warn(&self, message: &str) {
            self.warnings.lock().unwrap().push(message.to_string());
        }
    }

    fn session(id: &str, ephemeral: bool, active: bool, last: i64) -> Reapable {
        Reapable { session_id: id.into(), ephemeral, last_activity_ms: last, has_active_turn: active }
    }

    #[test]
    fn selection_requires_ephemeral_idle_and_no_active_turn_and_clamps_the_ttl() {
        let sessions = [session("a", true, false, 0), session("b", false, false, 0), session("c", true, true, 0), session("d", true, false, 100_000)];
        // TTL 1ms는 하한 60초로 올라간다.
        let picked: Vec<_> = select_reapable(&sessions, 100_000, 1).iter().map(|s| s.session_id.clone()).collect();
        assert_eq!(picked, ["a"]);
        assert_eq!(select_reapable(&sessions, 160_000, 1).len(), 2);
    }

    #[test]
    fn only_consecutive_endpoint_stale_failures_escalate_to_eviction() {
        let reaper = Reaper::new(60_000, 30_000);
        let fake = Fake { sessions: vec![session("a", true, false, 0)], outcome: Mutex::new(HashMap::new()), dead: Mutex::new(vec![]), warnings: Mutex::new(vec![]), now: AtomicI64::new(1_000_000) };
        let set = |outcome: Result<(), String>| {
            fake.outcome.lock().unwrap().insert("a".into(), outcome);
        };
        set(Err("endpoint_stale".into()));
        reaper.sweep_once(&fake).unwrap();
        reaper.sweep_once(&fake).unwrap();
        assert!(fake.dead.lock().unwrap().is_empty());
        // 다른 실패가 끼면 연속 기록이 끊긴다.
        set(Err("close_failed".into()));
        reaper.sweep_once(&fake).unwrap();
        set(Err("endpoint_stale".into()));
        reaper.sweep_once(&fake).unwrap();
        reaper.sweep_once(&fake).unwrap();
        assert!(fake.dead.lock().unwrap().is_empty());
        reaper.sweep_once(&fake).unwrap();
        assert_eq!(*fake.dead.lock().unwrap(), ["a"]);
        // 성공하면 센 값을 지운다.
        set(Ok(()));
        assert_eq!(reaper.sweep_once(&fake).unwrap(), 1);
    }

    #[test]
    fn interval_and_ttl_follow_the_floors() {
        assert_eq!(Reaper::new(1, 1).sweep_interval(), Duration::from_millis(30_000));
        assert_eq!(Reaper::new(1, u64::MAX).sweep_interval(), Duration::from_millis((1 << 31) - 1));
    }
}

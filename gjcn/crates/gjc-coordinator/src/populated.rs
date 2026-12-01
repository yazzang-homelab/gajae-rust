//! 등록·턴 세션이 있는 이름공간에서의 읽기 도구. 원본 `server.ts` `watch_events` 9091-9340·`read_coordination_status` 8948-9090·
//! `listQuestions` 7051·`reconcileWatchAdmissions` 8349·`reconcileWatchEventSessions` 8404·`reconcileWatchQuestions` 8434·
//! `reconcileActiveTurnAcknowledgements` 8473·`authorizedCanonicalSessionIds` 3987·`authorizedCoordinatorEvents` 4037.

use std::time::{Duration, Instant};

use crate::broker_read::{broker_session_id, list_sessions, public_broker_session};
use crate::journal::read_snapshot;
use crate::reads::{STATUS_EVENT_LIMIT, bounded, bounded_event_limit, bounded_watch_timeout, capability_free, event_cursor, first_string, mkdirs, nullish, public_event, scan_json_dir, snapshot_unavailable};

use serde_json::{Map, Value, json};

use crate::errors::Failure;
use crate::projection::*;
use crate::questions::reconcile_questions;
use crate::reconcile::{reconcile_runtime_ack, reconcile_session_runtime};
use crate::turn_commit::{Terminal, project_terminal_transition};
use crate::turns::{is_active, read_active_turn, status_of};
use crate::txn::read_session_transaction;
use crate::util::valid_session_id;
use crate::wal::*;

const MAX_RUNTIME_SESSIONS_PER_WATCH_PASS: usize = 4;
const MAX_Q12_ATTEMPTS_PER_WATCH_PASS: usize = 2;

pub fn code_of(error: &Failure) -> &str {
    match error {
        Failure::Message(m) => m,
        Failure::Coded { code, .. } => code,
    }
}

/// 원본 `isSessionAuthorityError`.
fn is_authority_error(error: &Failure) -> bool {
    matches!(code_of(error), "coordinator_workdir_outside_allowed_roots" | "coordinator_workdir_roots_required" | "coordinator_workspace_required")
}

/// 원본 감시 순회의 `degradable`: 이 오류는 그 세션만 건너뛴다.
fn degradable(error: &Failure, priority: Option<&str>) -> bool {
    code_of(error) == "resource_gone" || is_authority_error(error) || (code_of(error) == "state_corrupt" && priority.is_none())
}

fn expired(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|d| Instant::now() >= d)
}

/// 원본 `readSchedulerRoster`: session_id 순 명단과 순회 커서.
fn read_roster(ctx: &Ctx) -> Result<(Vec<Value>, String), Failure> {
    read_registry_locked(ctx.paths, |registry| {
        let mut roster: Vec<Value> = registry["roster"].as_object().map(|r| r.values().cloned().collect()).unwrap_or_default();
        roster.sort_by(|a, b| str_of(a, "session_id").unwrap_or("").cmp(str_of(b, "session_id").unwrap_or("")));
        (roster, registry["scheduler_cursor"].as_str().unwrap_or("").to_string())
    })
}

/// 원본 `advanceSchedulerCursor`.
fn advance_cursor(ctx: &Ctx, cursor: &str) -> Result<(), Failure> {
    with_namespace_registry(ctx.paths, |registry| {
        registry["scheduler_cursor"] = json!(cursor);
        Ok(())
    })
}

/// 우선 세션을 앞에 세우고, 커서보다 큰 첫 항목부터 한 바퀴 돌린 순서.
fn rotate(entries: Vec<Value>, cursor: &str, priority: Option<&str>) -> Vec<Value> {
    let id = |e: &Value| str_of(e, "session_id").unwrap_or("").to_string();
    let prioritized: Vec<Value> = match priority {
        Some(p) => entries.iter().filter(|e| id(e) == p).chain(entries.iter().filter(|e| id(e) != p)).cloned().collect(),
        None => entries,
    };
    let start = prioritized.iter().position(|e| id(e).as_str() > cursor).unwrap_or(0);
    prioritized[start..].iter().chain(prioritized[..start].iter()).cloned().collect()
}

/// 원본 `listCanonicalActiveSessions`.
fn list_active_sessions(ctx: &Ctx) -> Result<Vec<String>, Failure> {
    let ids: Vec<String> = read_registry_locked(ctx.paths, |registry| {
        let mut ids: Vec<String> = registry["roster"].as_object().map(|r| r.values().filter(|e| e["active"] == true || e["dirty"] == true).filter_map(|e| str_of(e, "session_id").map(String::from)).collect()).unwrap_or_default();
        ids.sort();
        ids
    })?;
    let mut active = Vec::new();
    for id in ids {
        let transaction = match read_session_transaction(ctx.paths, &id) {
            Ok(Some(t)) => t,
            Ok(None) => continue,
            Err(error) if code_of(&error) == "state_corrupt" => continue,
            Err(error) => return Err(error),
        };
        let has_active = transaction["canonical"]["turns"].as_object().is_some_and(|t| t.values().any(|t| matches!(status_of(t), "queued" | "delivering" | "active" | "waiting_for_answer" | "completing")));
        if has_active || !transaction["canonical"]["queue"]["active_turn_id"].is_null() || transaction["canonical"]["desired_session_state"] == "needs_user_input" {
            active.push(id);
        }
    }
    Ok(active)
}

/// 원본 `reconcileWatchAdmissions`.
pub fn reconcile_watch_admissions(ctx: &Ctx, priority: Option<&str>, deadline: Option<Instant>) -> Result<(), Failure> {
    let (mut roster, cursor) = read_roster(ctx)?;
    for id in list_active_sessions(ctx)? {
        if !roster.iter().any(|e| str_of(e, "session_id") == Some(id.as_str())) {
            roster.push(json!({"session_id": id, "revision": 0, "digest": "", "active": true, "dirty": true, "updated_at": ""}));
        }
    }
    roster.sort_by(|a, b| str_of(a, "session_id").unwrap_or("").cmp(str_of(b, "session_id").unwrap_or("")));
    let mut processed: Option<String> = None;
    for entry in rotate(roster, &cursor, priority).into_iter().take(MAX_RUNTIME_SESSIONS_PER_WATCH_PASS) {
        if expired(deadline) {
            break;
        }
        let id = str_of(&entry, "session_id").unwrap_or("").to_string();
        processed = Some(id.clone());
        if let Err(error) = reconcile_session_runtime(ctx, &id, deadline)
            && !degradable(&error, priority)
        {
            return Err(error);
        }
    }
    if let Some(cursor) = processed {
        advance_cursor(ctx, &cursor)?;
    }
    Ok(())
}

/// 원본 `reconcileActiveTurnAcknowledgements`.
pub fn reconcile_active_turn_acks(ctx: &Ctx, max_sessions: usize, priority: Option<&str>, deadline: Option<Instant>) -> Result<(), Failure> {
    let (roster, cursor) = read_roster(ctx)?;
    let mut processed: Option<String> = None;
    for entry in rotate(roster, &cursor, priority).into_iter().take(max_sessions.max(1)) {
        if expired(deadline) {
            break;
        }
        let id = str_of(&entry, "session_id").unwrap_or("").to_string();
        let found = (|| -> Result<Option<Value>, Failure> {
            let Some(transaction) = read_session_transaction(ctx.paths, &id)? else { return Ok(None) };
            assert_persisted_authority(ctx, &transaction["canonical"]["session"])?;
            read_active_turn(ctx, &id)
        })();
        let turn = match found {
            Ok(turn) => turn,
            Err(error) if degradable(&error, priority) => None,
            Err(error) => return Err(error),
        };
        processed = Some(id.clone());
        let Some(turn) = turn else { continue };
        let stale = |ctx: &Ctx, turn: &Value| project_terminal_transition(ctx, turn, &Terminal { desired_state: "stale", reason: Some("terminal_uncertain"), report: None, promote_queued: true });
        let state = read_session_state(ctx, str_of(&turn, "session_id").unwrap_or(""))?;
        let mut resolved = reconcile_runtime_ack(ctx, &turn, state.as_ref())?;
        if !is_active(status_of(&resolved)) {
            stale(ctx, &resolved)?;
            continue;
        }
        if resolved != turn {
            let _ = read_session_state(ctx, str_of(&resolved, "session_id").unwrap_or(""))?;
        }
        if read_projection(&session_file(ctx.paths, str_of(&resolved, "session_id").unwrap_or(".")))?.filter(Value::is_object).is_none() {
            let failed = crate::turn_read::failed_for_unavailable_session(&resolved, "session_record_missing");
            project_terminal_transition(ctx, &failed, &Terminal { desired_state: "stale", reason: Some("session_unavailable"), report: None, promote_queued: true })?;
            continue;
        }
        let state = read_session_state(ctx, str_of(&resolved, "session_id").unwrap_or(""))?;
        resolved = reconcile_runtime_ack(ctx, &resolved, state.as_ref())?;
        if !is_active(status_of(&resolved)) {
            stale(ctx, &resolved)?;
        }
    }
    if let Some(cursor) = processed {
        advance_cursor(ctx, &cursor)?;
    }
    Ok(())
}

/// 원본 `reconcileWatchQuestions`(우선 세션 없는 호출): 라운드로빈 두 세션의 Q12를 재조정한다.
pub fn reconcile_watch_questions(ctx: &Ctx, deadline: Option<Instant>) -> Result<(), Failure> {
    let (roster, cursor) = read_roster(ctx)?;
    let mut processed: Option<String> = None;
    for entry in rotate(roster, &cursor, None).into_iter().take(MAX_Q12_ATTEMPTS_PER_WATCH_PASS) {
        if expired(deadline) {
            break;
        }
        let id = str_of(&entry, "session_id").unwrap_or("").to_string();
        processed = Some(id.clone());
        if let Err(error) = reconcile_questions(ctx, &id, deadline)
            && !degradable(&error, None)
        {
            return Err(error);
        }
    }
    if let Some(cursor) = processed {
        advance_cursor(ctx, &cursor)?;
    }
    Ok(())
}

/// 원본 `reconcileWatchEventSessions`: 커서 뒤 이벤트의 세션(최대 4)을 런타임·질문 재조정한다.
pub fn reconcile_watch_event_sessions(ctx: &Ctx, events: &[Value], after: u64, deadline: Option<Instant>) -> Result<(), Failure> {
    let mut ids: Vec<String> = Vec::new();
    for event in events.iter().filter(|e| e["seq"].as_u64().unwrap_or(0) > after) {
        if let Some(id) = event["session_id"].as_str()
            && !ids.iter().any(|seen| seen == id)
        {
            ids.push(id.to_string());
        }
    }
    for id in ids.into_iter().take(MAX_RUNTIME_SESSIONS_PER_WATCH_PASS) {
        if expired(deadline) {
            break;
        }
        let outcome = reconcile_session_runtime(ctx, &id, deadline).and_then(|_| reconcile_questions(ctx, &id, deadline));
        if let Err(error) = outcome
            && !matches!(code_of(&error), "resource_gone" | "state_corrupt")
            && !is_authority_error(&error)
        {
            return Err(error);
        }
    }
    Ok(())
}

/// 원본 `listQuestions`: 재조정 뒤에 상태·턴 필터를 건다(`status` 기본값은 `pending`).
pub fn list_questions_for(ctx: &Ctx, session_id: &str, status: Option<&Value>, turn_id: Option<&Value>, deadline: Option<Instant>) -> Result<Value, Failure> {
    let reconciled = reconcile_questions(ctx, session_id, deadline)?;
    let status = status.and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("pending");
    let turn_filter = match turn_id.filter(|v| !v.is_null()) {
        None => None,
        Some(id) if id.as_str().is_some_and(crate::reports::valid_turn_id) => id.as_str(),
        Some(_) => return Err(Failure::message("invalid_turn_id")),
    };
    let questions: Vec<Value> = reconciled
        .questions
        .iter()
        .filter(|q| status == "all" || q["status"] == status || (status == "open" && q["status"] == "pending"))
        .filter(|q| turn_filter.is_none_or(|t| q["turn_id"] == t))
        .cloned()
        .collect();
    Ok(json!({"ok": true, "schema_version": 1, "questions": questions, "diagnostics": reconciled.diagnostics, "reconciliation": reconciled.reconciliation}))
}

/// 원본 `gjc_coordinator_list_questions`.
pub fn list_questions(ctx: &Ctx, args: &Value) -> Result<Value, Failure> {
    let session_id = safe_session_id(args.get("session_id"))?;
    list_questions_for(ctx, &session_id, args.get("status"), args.get("turn_id"), None)
}

// ───────────────────────────── 권한 확인 ─────────────────────────────

/// 원본 `authorizedCanonicalSessionIds`의 `Map`(삽입 순서 유지): 세션 id → 끝점 incarnation.
pub struct Authorized(Vec<(String, String)>);

impl Authorized {
    pub fn get(&self, id: &str) -> Option<&str> {
        self.0.iter().find(|(k, _)| k == id).map(|(_, v)| v.as_str())
    }
    pub fn has(&self, id: &str) -> bool {
        self.get(id).is_some()
    }
    pub fn ids(&self) -> Vec<&str> {
        self.0.iter().map(|(k, _)| k.as_str()).collect()
    }
}

pub fn authorized_session_ids(ctx: &Ctx, session_ids: &[String], scoped: Option<&str>, allow_missing: &[String]) -> Result<Authorized, Failure> {
    let mut authorized: Vec<(String, String)> = Vec::new();
    let mut seen: Vec<&String> = Vec::new();
    for id in session_ids {
        if seen.contains(&id) {
            continue;
        }
        seen.push(id);
        let transaction = match read_session_transaction(ctx.paths, id) {
            Ok(t) => t,
            Err(error) => {
                (ctx.diagnostics)(&format!("gjcn: coordinator authorization skipped unreadable session {id}: {error:?}"));
                if scoped == Some(id.as_str()) || code_of(&error) != "state_corrupt" {
                    return Err(error);
                }
                continue;
            }
        };
        let Some(transaction) = transaction else {
            if scoped == Some(id.as_str()) && !allow_missing.contains(id) {
                return Err(Failure::message("resource_gone"));
            }
            continue;
        };
        match assert_persisted_authority(ctx, &transaction["canonical"]["session"]) {
            Ok(()) => authorized.push((id.clone(), transaction["canonical"]["session"]["broker"]["endpoint_incarnation"].as_str().unwrap_or("").to_string())),
            Err(error) if scoped == Some(id.as_str()) => return Err(error),
            Err(_) => {}
        }
    }
    Ok(Authorized(authorized))
}

/// 원본 `authorizedCoordinatorEvents`.
pub fn authorized_events(ctx: &Ctx, events: &[Value], scoped: Option<&str>) -> Result<Vec<Value>, Failure> {
    let deletions: Vec<Value> = read_registry_locked(ctx.paths, |registry| registry["deletions"].as_object().map(|d| d.values().cloned().collect()).unwrap_or_default())?;
    let reaped_event_deletion = |event: &Value| -> Option<&Value> { deletions.iter().find(|d| str_of(event, "id").is_some_and(|id| id == format!("reap:{}", str_of(d, "deletion_id").unwrap_or("")))) };
    let reaped_session_ids: Vec<&str> = deletions.iter().filter(|d| d["cleanup"]["events"] == true || d["phase"] == "completed").filter_map(|d| str_of(d, "session_id")).collect();
    let deletion_session_ids: Vec<String> = deletions.iter().filter_map(|d| str_of(d, "session_id").map(String::from)).collect();
    let is_reaped = |event: &Value| -> bool {
        if str_of(event, "kind") != Some("session.reaped") || !event["session_id"].is_string() {
            return false;
        }
        let Some(deletion) = reaped_event_deletion(event) else { return false };
        let incarnation = event["metadata"]["endpoint_incarnation"].as_str();
        str_of(deletion, "session_id") == str_of(event, "session_id") && incarnation.is_some_and(|i| Some(i) == str_of(deletion, "endpoint_incarnation"))
    };
    let mut ids: Vec<String> = events.iter().filter(|e| str_of(e, "kind") != Some("session.reaped") && !is_reaped(e)).filter_map(|e| str_of(e, "session_id").map(String::from)).collect();
    if let Some(scoped) = scoped {
        ids.push(scoped.to_string());
    }
    let authorized = authorized_session_ids(ctx, &ids, scoped, &deletion_session_ids)?;
    let is_authorized = |event: &Value| -> bool {
        let Some(session) = str_of(event, "session_id") else { return scoped.is_none() };
        let Some(incarnation) = authorized.get(session) else { return false };
        match event["metadata"]["endpoint_incarnation"].as_str() {
            None => !reaped_session_ids.contains(&session),
            Some(event_incarnation) => event_incarnation == incarnation,
        }
    };
    Ok(events
        .iter()
        .filter(|event| match str_of(event, "session_id") {
            Some(session) => is_authorized(event) || (str_of(event, "kind") == Some("session.reaped") && is_reaped(event) && (scoped.is_none() || (scoped == Some(session) && !authorized.has(session)))),
            None => scoped.is_none(),
        })
        .cloned()
        .collect())
}

// ───────────────────────────── read_coordination_status ─────────────────────────────

fn event_time(record: &Value) -> Value {
    first_string(record, &["updated_at", "completed_at", "answered_at", "created_at", "registered_at"])
}

fn canonical_event(kind: &str, record: &Value) -> Value {
    json!({
        "schema_version": 1,
        "event_type": kind,
        "session_id": first_string(record, &["session_id", "sessionId"]),
        "turn_id": first_string(record, &["turn_id", "turnId", "current_turn_id", "last_turn_id"]),
        "question_id": if kind == "question_state" { first_string(record, &["id", "question_id"]) } else { Value::Null },
        "status": first_string(record, &["status", "state"]),
        "source": first_string(record, &["source"]),
        "updated_at": event_time(record),
    })
}

/// 원본 `({ answer_binding: _, ...question }) => question`.
fn without_binding(question: &Value) -> Value {
    let mut out = question.clone();
    if let Some(map) = out.as_object_mut() {
        map.shift_remove("answer_binding");
    }
    out
}

fn is_record(value: &&Value) -> bool {
    value.is_object()
}

fn session_matches(record: &Value, scoped: Option<&str>) -> bool {
    scoped.is_none_or(|s| record["session_id"].as_str() == Some(s))
}

/// 원본 `gjc_coordinator_read_coordination_status`(세션이 있는 이름공간).
pub fn read_coordination_status(ctx: &Ctx, args: &Value) -> Result<Value, Failure> {
    let scoped: Option<String> = if nullish(args.get("session_id")) { None } else { Some(safe_session_id(args.get("session_id"))?) };
    let scoped = scoped.as_deref();
    if let Some(scoped) = scoped {
        ensure_question_transaction(ctx, scoped)?;
    }
    recover_namespace_projections(ctx, scoped)?;
    reconcile_active_turn_acks(ctx, MAX_RUNTIME_SESSIONS_PER_WATCH_PASS, None, None)?;
    let all_broker = list_sessions(ctx.access, ctx.config, None, ctx.process_cwd)?;
    let broker_sessions: Vec<&Map<String, Value>> = all_broker.iter().filter(|s| scoped.is_none_or(|id| broker_session_id(s) == Some(id))).collect();
    let projections = &ctx.paths.projections;
    let states: Vec<Value> = scan_json_dir(&projections.join("session-states"))?.into_iter().filter(|v| is_record(&v)).filter(|s| session_matches(s, scoped)).collect();
    let turns: Vec<Value> = scan_json_dir(&projections.join("turns"))?.into_iter().filter(|v| is_record(&v)).filter(|t| session_matches(t, scoped)).collect();
    let report_records: Vec<Value> = scan_json_dir(&projections.join("reports"))?.into_iter().filter(|v| is_record(&v)).filter(|r| session_matches(r, scoped)).collect();
    let mut represented: Vec<String> = std::fs::read_dir(&ctx.paths.sessions).map(|read| read.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| valid_session_id(n)).collect()).unwrap_or_default();
    represented.extend(all_broker.iter().filter_map(|s| broker_session_id(s).map(String::from)));
    for records in [&states, &turns, &report_records] {
        represented.extend(records.iter().filter_map(|r| optional_string(r.get("session_id"))));
    }
    represented.retain(|id| !id.is_empty());
    let authorized = authorized_session_ids(ctx, &represented, scoped, &[])?;
    let authorized_broker: Vec<&Map<String, Value>> = broker_sessions.into_iter().filter(|s| broker_session_id(s).is_some_and(|id| authorized.has(id))).collect();
    let authorized_states: Vec<&Value> = states.iter().filter(|s| s["session_id"].as_str().is_some_and(|id| authorized.has(id))).collect();
    let authorized_turns: Vec<&Value> = turns.iter().filter(|t| t["session_id"].as_str().is_some_and(|id| authorized.has(id))).collect();
    let mut snapshots: Vec<Value> = Vec::new();
    let mut questions: Vec<Value> = Vec::new();
    let mut complete_all = true;
    let mut diagnostics: Vec<Value> = Vec::new();
    for id in authorized.ids() {
        let result = match list_questions_for(ctx, id, Some(&json!("all")), None, None) {
            Ok(result) => result,
            Err(_) => {
                let at = crate::journal::now_iso();
                json!({"ok": true, "schema_version": 1, "questions": [],
                    "diagnostics": [{"schema_version": 1, "session_id": id, "turn_id": null, "gate_id": null, "reason": "query_unavailable", "observed_at": at}],
                    "reconciliation": {"attempted": true, "complete": false, "revision": null, "observed_at": at, "reason": "query_unavailable"}})
            }
        };
        complete_all &= result["reconciliation"]["complete"] == true;
        diagnostics.extend(result["diagnostics"].as_array().cloned().unwrap_or_default());
        let public: Vec<Value> = result["questions"].as_array().into_iter().flatten().map(without_binding).collect();
        questions.extend(public.iter().cloned());
        snapshots.push(json!({"session_id": id, "questions": public, "diagnostics": result["diagnostics"], "reconciliation": result["reconciliation"]}));
    }
    let reports: Vec<&Value> = report_records.iter().filter(|r| r["session_id"].as_str().is_some_and(|id| authorized.has(id)) || (scoped.is_none() && r["session_id"].is_null())).collect();
    crate::delivery::export_retained_deliveries(ctx.paths)?;
    let journal = read_snapshot(projections)?;
    let scoped_events: Vec<Value> = authorized_events(ctx, &journal.events, scoped)?.into_iter().filter(|e| scoped.is_none() || e["session_id"].as_str() == scoped).collect();
    let mut canonical: Vec<Value> = Vec::new();
    canonical.extend(authorized_states.iter().map(|r| canonical_event("session_state", r)));
    canonical.extend(authorized_turns.iter().map(|r| canonical_event("turn_state", r)));
    canonical.extend(questions.iter().map(|r| canonical_event("question_state", r)));
    canonical.extend(reports.iter().map(|r| canonical_event("coordination_report", r)));
    let time = |event: &Value| event["updated_at"].as_str().unwrap_or("").to_string();
    canonical.sort_by(|left, right| time(right).encode_utf16().cmp(time(left).encode_utf16()));
    canonical.truncate(STATUS_EVENT_LIMIT);
    let recent: Vec<Value> = scoped_events[scoped_events.len().saturating_sub(10)..]
        .iter()
        .map(|event| {
            let public = public_event(event);
            let mut row = Map::new();
            for key in ["seq", "id", "timestamp", "kind", "session_id", "turn_id", "question_id", "report_id", "summary"] {
                if let Some(value) = public.get(key) {
                    row.insert(key.into(), value.clone());
                }
            }
            Value::Object(row)
        })
        .collect();
    let mut namespace = Map::new();
    if let Some(profile) = &ctx.config.namespace.profile {
        namespace.insert("profile".into(), json!(profile));
    }
    if let Some(repo) = &ctx.config.namespace.repo {
        namespace.insert("repo".into(), json!(repo));
    }
    namespace.insert("identity".into(), json!(ctx.config.namespace.identity));
    let active_state = |s: &Value| matches!(s["state"].as_str(), Some("booting" | "running" | "needs_user_input" | "stale"));
    let count_turns = |pred: &dyn Fn(&str) -> bool| authorized_turns.iter().filter(|t| pred(status_of(t))).count();
    let session_states: Vec<Value> = authorized_states.iter().map(|s| public_session_state(ctx, Some(s))).collect::<Result<_, _>>()?;
    Ok(capability_free(json!({
        "ok": true,
        "schema_version": 1,
        "namespace": namespace,
        "scope": {"session_id": scoped},
        "transport": {"mcp": "long_poll", "push_subscriptions": false},
        "summary": {
            "sessions": authorized_broker.len(),
            "active_sessions": authorized_states.iter().filter(|s| active_state(s)).count(),
            "turns": authorized_turns.len(),
            "active_turns": count_turns(&is_active),
            "queued_turns": count_turns(&|s| s == "queued"),
            "terminal_turns": count_turns(&crate::turns::is_terminal),
            "questions": if complete_all { json!(questions.len()) } else { Value::Null },
            "open_questions": if complete_all { json!(questions.iter().filter(|q| q["status"] == "pending").count()) } else { Value::Null },
            "reports": reports.len(),
            "questions_complete": complete_all,
            "question_diagnostics": diagnostics,
        },
        "sessions": authorized_broker.iter().map(|s| Value::Object(public_broker_session(s))).collect::<Vec<_>>(),
        "session_states": session_states,
        "turns": authorized_turns.iter().map(|t| bounded(t)).collect::<Vec<_>>(),
        "questions": questions.iter().map(bounded).collect::<Vec<_>>(),
        "question_snapshots": snapshots.iter().map(bounded).collect::<Vec<_>>(),
        "reports": reports.iter().map(|r| bounded(r)).collect::<Vec<_>>(),
        "events": canonical,
        "latest_event_seq": journal.watermark,
        "recent_events": recent,
    })))
}

// ───────────────────────────── watch_events ─────────────────────────────

fn aborted(timed: bool, deadline: Instant) -> bool {
    timed && Instant::now() >= deadline
}

/// 원본 `catch (error) { if (!aborted && !resource_gone) throw error }`.
fn tolerate(result: Result<(), Failure>, timed: bool, deadline: Instant) -> Result<(), Failure> {
    match result {
        Err(error) if !aborted(timed, deadline) && code_of(&error) != "resource_gone" => Err(error),
        _ => Ok(()),
    }
}

fn export(ctx: &Ctx) -> Result<(), Failure> {
    crate::delivery::export_retained_deliveries(ctx.paths)
}

fn matching(ctx: &Ctx, events: &[Value], priority: Option<&str>, after: u64, args: &Value, limit: usize) -> Result<Vec<Value>, Failure> {
    let types: Option<Vec<&str>> = args.get("event_types").and_then(Value::as_array).map(|items| items.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).collect()).filter(|v: &Vec<&str>| !v.is_empty());
    Ok(authorized_events(ctx, events, priority)?
        .into_iter()
        .filter(|event| event["seq"].as_u64().unwrap_or(0) > after)
        .filter(|event| types.as_ref().is_none_or(|types| types.contains(&event["kind"].as_str().unwrap_or(""))))
        .take(limit)
        .collect())
}

fn watch_success(events: &[Value], watermark: u64, next_after: u64, timed_out: bool) -> Value {
    let public: Vec<Value> = events.iter().map(public_event).collect();
    let next = public.last().and_then(|e| e["seq"].as_u64()).unwrap_or(next_after);
    if next > watermark {
        return snapshot_unavailable();
    }
    json!({"ok": true, "events": public, "latest_seq": watermark, "next_after_seq": next, "timed_out": timed_out, "transport": {"mcp": "long_poll", "push_subscriptions": false}})
}

fn cursor_ahead(watermark: u64) -> Value {
    json!({"ok": false, "reason": "cursor_ahead", "snapshot_watermark": watermark, "transport": {"mcp": "long_poll", "push_subscriptions": false}})
}

/// 원본 `gjc_coordinator_watch_events`(세션이 있는 이름공간).
pub fn watch_events(ctx: &Ctx, args: &Value) -> Result<Value, Failure> {
    let timeout_ms = bounded_watch_timeout(args.get("timeout_ms"));
    let timed = timeout_ms > 0.0;
    let deadline = Instant::now() + Duration::from_secs_f64(timeout_ms / 1000.0);
    let limit = bounded_event_limit(args.get("limit"));
    let after = event_cursor(args.get("after_seq"))?;
    let priority: Option<String> = if nullish(args.get("session_id")) { None } else { Some(safe_session_id(args.get("session_id"))?) };
    let priority = priority.as_deref();
    if let Some(id) = priority
        && let Err(error) = ensure_question_transaction(ctx, id)
    {
        if code_of(&error) != "resource_gone" {
            return Err(error);
        }
        let reaped = read_registry_locked(ctx.paths, |registry| registry["deletions"].as_object().is_some_and(|d| d.values().any(|e| str_of(e, "session_id") == Some(id) && e["phase"] == "completed")))?;
        if !reaped {
            return Err(error);
        }
    }
    let options = timed.then_some(deadline);
    if !timed {
        let outcome = (|| -> Result<(), Failure> {
            reconcile_watch_admissions(ctx, priority, None)?;
            reconcile_active_turn_acks(ctx, MAX_RUNTIME_SESSIONS_PER_WATCH_PASS, priority, None)?;
            match priority {
                Some(id) => {
                    reconcile_questions(ctx, id, None)?;
                }
                None => reconcile_watch_questions(ctx, None)?,
            }
            // 런타임 관찰이 정식 projection 복구보다 먼저여야 종료 관찰이 지워지지 않는다.
            recover_namespace_projections(ctx, priority)?;
            export(ctx)
        })();
        if let Err(error) = outcome
            && code_of(&error) != "resource_gone"
        {
            return Err(error);
        }
    } else if !aborted(timed, deadline) && Instant::now() < deadline {
        let outcome = (|| -> Result<(), Failure> {
            recover_namespace_projections(ctx, priority)?;
            export(ctx)?;
            reconcile_watch_admissions(ctx, priority, options)?;
            reconcile_active_turn_acks(ctx, MAX_RUNTIME_SESSIONS_PER_WATCH_PASS, priority, options)?;
            export(ctx)?;
            match priority {
                Some(id) => {
                    reconcile_questions(ctx, id, options)?;
                }
                None => reconcile_watch_questions(ctx, options)?,
            }
            Ok(())
        })();
        tolerate(outcome, timed, deadline)?;
    }
    let Ok(mut snapshot) = read_snapshot(&ctx.paths.projections) else { return Ok(snapshot_unavailable()) };
    let initial = snapshot.watermark;
    if after > initial {
        return Ok(cursor_ahead(initial));
    }
    if aborted(timed, deadline) || Instant::now() >= deadline {
        let events = matching(ctx, &snapshot.events, priority, after, args, limit)?;
        return Ok(watch_success(&events, initial, after.max(initial), timed));
    }
    if priority.is_none() {
        let outcome = (|| -> Result<(), Failure> {
            reconcile_watch_event_sessions(ctx, &snapshot.events, after, options)?;
            export(ctx)?;
            snapshot = read_snapshot(&ctx.paths.projections)?;
            Ok(())
        })();
        tolerate(outcome, timed, deadline)?;
    }
    if after > snapshot.watermark {
        return Ok(cursor_ahead(snapshot.watermark));
    }
    let mut matched = matching(ctx, &snapshot.events, priority, after, args, limit)?;
    let mut timed_out = false;
    if matched.is_empty() && timed {
        while matched.is_empty() && Instant::now() < deadline && !aborted(timed, deadline) {
            // 원본 `waitForCoordinatorEvents`는 감시할 디렉터리를 먼저 만든다. 감시 대신 짧게 쉬며 다시 읽는다.
            mkdirs(ctx.paths)?;
            std::thread::sleep(Duration::from_millis(20).min(deadline.saturating_duration_since(Instant::now())));
            if Instant::now() >= deadline {
                break;
            }
            tolerate(export(ctx), timed, deadline)?;
            let pass = (|| -> Result<(), Failure> {
                reconcile_watch_admissions(ctx, priority, options)?;
                reconcile_active_turn_acks(ctx, MAX_RUNTIME_SESSIONS_PER_WATCH_PASS, priority, options)?;
                if let Some(id) = priority {
                    reconcile_questions(ctx, id, options)?;
                }
                Ok(())
            })();
            tolerate(pass, timed, deadline)?;
            tolerate(export(ctx), timed, deadline)?;
            if aborted(timed, deadline) {
                break;
            }
            match read_snapshot(&ctx.paths.projections) {
                Ok(fresh) => snapshot = fresh,
                Err(error) => tolerate(Err(error), timed, deadline)?,
            }
            if after > snapshot.watermark {
                break;
            }
            if priority.is_none() {
                let outcome = (|| -> Result<(), Failure> {
                    reconcile_watch_event_sessions(ctx, &snapshot.events, after, options)?;
                    export(ctx)?;
                    snapshot = read_snapshot(&ctx.paths.projections)?;
                    Ok(())
                })();
                tolerate(outcome, timed, deadline)?;
                reconcile_watch_questions(ctx, options)?;
            }
            matched = matching(ctx, &snapshot.events, priority, after, args, limit)?;
        }
        timed_out = matched.is_empty();
    }
    Ok(watch_success(&matched, snapshot.watermark, after.max(snapshot.watermark), timed_out))
}

//! `reapSession`(원본 `server.ts` 6351-6735)과 `gjc_coordinator_stop_session`(9920-9941).
//! 삭제 장부 보조(`completeDeletionCleanup`·`recoverIntentDeletion` 등)는 `stop.rs`에 있다.

use serde_json::{Value, json};

use crate::broker_call::{broker_result, canonical_workspace, exact_authority, list_workspace, row_endpoint_generation, row_endpoint_incarnation, row_scope, strict_session_close};
use crate::broker_read::broker_session_id;
use crate::errors::Failure;
use crate::journal::now_iso;
use crate::projection::*;
use crate::public::sha256_hex;
use crate::stop::*;
use crate::turns::read_active_turn;
use crate::txn::{admit_session_close, advance_deletion, read_session_transaction, with_session_transaction};
use crate::util::path_resolve;
use crate::wal::*;

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    str_of(value, key).unwrap_or("")
}

pub(crate) fn same_path(ctx: &Ctx, left: &str, right: &str) -> bool {
    path_resolve(left, ctx.process_cwd) == path_resolve(right, ctx.process_cwd)
}

fn is_stale_code(error: &Failure) -> bool {
    matches!(error, Failure::Coded { code, .. } if code == "endpoint_stale" || code == "not_found")
}

fn detail_code(error: &Failure) -> String {
    match error {
        Failure::Coded { code, .. } => crate::errors::public_error_code(code).to_string(),
        Failure::Message(_) => "unavailable".to_string(),
    }
}

fn stale() -> ReapResult {
    ReapResult { reason: Some("endpoint_stale".into()), ..ReapResult::default() }
}

fn refused(reason: &str) -> ReapResult {
    ReapResult { reason: Some(reason.into()), ..ReapResult::default() }
}

fn close_failed(detail: String) -> ReapResult {
    ReapResult { reason: Some("close_failed".into()), detail: Some(detail), ..ReapResult::default() }
}

fn active_status(turn: &Value) -> bool {
    str_of(turn, "status").is_some_and(|s| ACTIVE_TURN_STATUSES.contains(&s))
}

fn canonical_active_turn(transaction: Option<&Value>) -> Option<Value> {
    transaction?["canonical"]["turns"].as_object()?.values().find(|turn| active_status(turn)).cloned()
}

fn keys_of(value: &Value) -> Vec<String> {
    value.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default()
}

fn names(ctx: &Ctx, session_id: &str) -> Vec<String> {
    report_projection_files(ctx, session_id).iter().filter_map(|f| f.file_stem().map(|s| s.to_string_lossy().into_owned())).collect()
}

/// 삭제 장부 항목의 첫 모양(원본 `deletionEntry`/`entry`).
pub fn deletion_entry(deletion_id: &str, session_id: &str, incarnation: &str, phase: &str, turn_ids: Vec<String>, report_ids: Vec<String>) -> Value {
    let key = sha256_hex(deletion_id);
    json!({
        "deletion_id": deletion_id,
        "session_id": session_id,
        "endpoint_incarnation": incarnation,
        "operation_id": deletion_id,
        "key_digest": key,
        "request_digest": key,
        "close_key": deletion_id,
        "phase": phase,
        "cleanup": {"wal": false, "turns": false, "reports": false, "session": false, "events": false, "turn_ids": turn_ids, "report_ids": report_ids},
        "authority_digest": key,
        "created_at": now_iso(),
        "updated_at": now_iso(),
    })
}

fn pending_deletion(ctx: &Ctx, id: &str) -> Result<Option<Value>, Failure> {
    with_namespace_registry(ctx.paths, |registry| {
        let deletions: Vec<&Value> = registry["deletions"].as_object().map(|o| o.values().collect()).unwrap_or_default();
        let mut matching: Vec<&Value> = deletions.iter().copied().filter(|e| text(e, "session_id") == id && matches!(text(e, "phase"), "intent" | "broker_closed" | "cleanup_pending") && !is_superseded_deletion_intent(e, &deletions)).collect();
        matching.sort_by(|left, right| text(right, "updated_at").cmp(text(left, "updated_at")));
        Ok(matching.first().map(|e| (*e).clone()))
    })
}

fn deletion_by_id(ctx: &Ctx, deletion_id: &str) -> Result<Option<Value>, Failure> {
    with_namespace_registry(ctx.paths, |registry| Ok(registry["deletions"].get(deletion_id).cloned()))
}

fn from_safe_response(response: &Value) -> ReapResult {
    ReapResult { ok: response["ok"] == true, closed: response["closed"] == true, ..ReapResult::default() }
}

/// 원본 `reapSession`.
pub fn reap_session(ctx: &Ctx, raw_id: Option<&Value>, opts: &ReapOptions) -> Result<ReapResult, Failure> {
    let id = safe_session_id(raw_id)?;
    with_session_transition(&id, || reap_locked(ctx, &id, opts))
}

fn reap_locked(ctx: &Ctx, id: &str, opts: &ReapOptions) -> Result<ReapResult, Failure> {
    // 브로커 닫기가 증명된 장부를 먼저 이어 간다: 검증이 불확실한 재시도가 브로커 닫기에 다시 닿으면 안 된다.
    let mut pending = pending_deletion(ctx, id)?;
    if pending.as_ref().is_some_and(|p| text(p, "phase") == "intent") {
        let entry = pending.clone().expect("pending");
        if let Err(error) = recover_intent_deletion(ctx, &entry) {
            return Ok(close_failed(detail_code(&error)));
        }
        pending = deletion_by_id(ctx, text(&entry, "deletion_id"))?;
    }
    if let Some(mut entry) = pending {
        let complete = complete_deletion_cleanup(ctx, &mut entry, opts.reason, opts.force)?;
        return Ok(if complete { ReapResult::done() } else { refused("delivery_pending") });
    }
    let session = read_projection(&session_file(ctx.paths, id))?.filter(Value::is_object);
    let Some(session) = session else {
        let deletion = with_namespace_registry(ctx.paths, |registry| {
            let matching: Vec<&Value> = registry["deletions"].as_object().map(|o| o.values().filter(|e| text(e, "session_id") == id).collect()).unwrap_or_default();
            let found = matching.iter().find(|e| text(e, "phase") != "completed" && !is_superseded_deletion_intent(e, &matching)).or_else(|| matching.iter().find(|e| e.get("safe_response").is_some()));
            Ok(found.map(|e| (*e).clone()))
        })?;
        let Some(mut deletion) = deletion else { return Ok(refused("unknown_session")) };
        if text(&deletion, "phase") == "completed" && deletion.get("safe_response").is_some_and(|r| !r.is_null()) {
            return Ok(from_safe_response(&deletion["safe_response"]));
        }
        if matches!(text(&deletion, "phase"), "broker_closed" | "cleanup_pending") {
            let complete = complete_deletion_cleanup(ctx, &mut deletion, None, false)?;
            return Ok(if complete { ReapResult::done() } else { refused("delivery_pending") });
        }
        if let Some(response) = deletion.get("safe_response").filter(|r| r.is_object()) {
            let safe_id = optional_string(response.get("session_id").or_else(|| response.get("sessionId")));
            if response["ok"] == true && response["closed"] == true && safe_id.as_deref().is_none_or(|s| s == id) {
                return Ok(from_safe_response(response));
            }
        }
        return Err(Failure::coded("state_corrupt", "Persisted reap response does not prove completed cleanup."));
    };

    ensure_question_transaction(ctx, id)?;
    // 정식 터미널 커밋 뒤 죽었다면 낡은 활성 턴 표지가 남을 수 있다 — 적격 검사 전에 투영을 되살린다.
    recover_session_projection(ctx, id)?;
    let cwd = optional_string(session.get("cwd"));
    let persisted_workspace = optional_string(session.get("broker_workspace"));
    let persisted_generation = session.get("endpoint_generation").and_then(Value::as_i64).filter(|g| *g > 0);
    let persisted_incarnation = optional_string(session.get("endpoint_incarnation"));
    let (Some(_cwd), Some(persisted_workspace), Some(persisted_generation), Some(persisted_incarnation)) = (cwd, persisted_workspace, persisted_generation, persisted_incarnation) else {
        return Ok(stale());
    };
    // #5581: 끊긴 끝점의 강제 정지는 닫힘을 증명할 수 없지만 워크트리는 먼저 풀어 둔다(조언성).
    let release_stale_worktree_on_force = || {
        if !opts.force {
            return;
        }
        let input = json!({"sessionId": id, "endpointGeneration": persisted_generation, "endpointIncarnation": persisted_incarnation, "forceReleaseStaleWorktree": true});
        let _ = broker_result(ctx.access, "session.close", input, None);
    };
    // 끝점 신원이 모든 수명 변경의 권한이다. 낡은 활성 턴 투영보다 먼저 본다.
    let preflight = (|| -> Result<bool, Failure> {
        let workspace = canonical_workspace(&persisted_workspace)?;
        let authority = exact_authority(ctx.access, id, &workspace)?;
        Ok(!same_path(ctx, &authority.workspace, &persisted_workspace) || authority.endpoint_generation != persisted_generation || authority.endpoint_incarnation != persisted_incarnation)
    })();
    match preflight {
        Ok(false) => {}
        Ok(true) => {
            release_stale_worktree_on_force();
            return Ok(stale());
        }
        Err(error) if is_stale_code(&error) => {
            release_stale_worktree_on_force();
            return Ok(stale());
        }
        Err(error) => return Err(error),
    }
    if session.get("ephemeral") != Some(&json!(true)) && !opts.force {
        return Ok(refused("not_ephemeral"));
    }
    let mut transaction = read_session_transaction(ctx.paths, id)?;
    let canonical_active = canonical_active_turn(transaction.as_ref());
    let active = read_active_turn(ctx, id)?;
    if active.is_some() || canonical_active.is_some() {
        let turn_id = active.as_ref().or(canonical_active.as_ref()).and_then(|t| str_of(t, "turn_id")).map(String::from);
        return Ok(ReapResult { reason: Some("active_turn".into()), active_turn_id: turn_id, ..ReapResult::default() });
    }
    let idle_reaper = opts.reason == Some("idle_reaper");
    let ttl = ctx.config.session_idle_ttl_ms as i64;
    // 후보 선정과 이 잠금 사이에 턴이 끝났을 수 있다 — 되돌릴 수 없는 닫기 직전에 다시 읽는다.
    if idle_reaper {
        transaction = read_session_transaction(ctx.paths, id)?;
        if let Some(latest) = canonical_active_turn(transaction.as_ref()) {
            return Ok(ReapResult { reason: Some("active_turn".into()), active_turn_id: str_of(&latest, "turn_id").map(String::from), ..ReapResult::default() });
        }
        let stamp = transaction.as_ref().and_then(|t| optional_string(t["recovery"].get("prompt_watermark_at")).or_else(|| optional_string(t["canonical"]["session"].get("updated_at")))).or_else(|| optional_string(session.get("created_at")));
        match stamp.as_deref().and_then(parse_iso_ms) {
            Some(ms) if now_ms() - ms >= ttl => {}
            _ => return Ok(refused("not_idle")),
        }
    }
    let deletion_id = format!("delete:{id}:{persisted_incarnation}");
    let mut turn_ids: Vec<String> = transaction.as_ref().map(|t| keys_of(&t["canonical"]["turns"])).unwrap_or_default();
    let mut report_ids: Vec<String> = transaction.as_ref().map(|t| keys_of(&t["canonical"]["reports"])).unwrap_or_default();
    for name in names(ctx, id) {
        if !report_ids.contains(&name) {
            report_ids.push(name);
        }
    }
    let entry = deletion_entry(&deletion_id, id, &persisted_incarnation, "intent", std::mem::take(&mut turn_ids), report_ids);
    let admitted = match admit_session_close(ctx.paths, &entry, idle_reaper.then(|| now_ms() - ttl)) {
        Ok(admitted) => admitted,
        Err(Failure::Message(m)) if m == "active_turn_exists" => return Ok(refused("active_turn")),
        Err(Failure::Message(m)) if m == "session_not_idle" => return Ok(refused("not_idle")),
        Err(error) => return Err(error),
    };
    let projection_turns = keys_of(&admitted["canonical"]["turns"]);
    let mut projection_reports = keys_of(&admitted["canonical"]["reports"]);
    for name in names(ctx, id) {
        if !projection_reports.contains(&name) {
            projection_reports.push(name);
        }
    }
    let phase = deletion_by_id(ctx, &deletion_id)?.map(|e| text(&e, "phase").to_string());
    let close_already_proven = matches!(phase.as_deref(), Some("broker_closed" | "cleanup_pending"));
    let key = sha256_hex(&deletion_id);
    let closing = (|| -> Result<Result<String, ReapResult>, Failure> {
        let workspace = canonical_workspace(&persisted_workspace)?;
        let mut authority = None;
        if !close_already_proven {
            let found = exact_authority(ctx.access, id, &workspace)?;
            if !same_path(ctx, &found.workspace, &persisted_workspace) || found.endpoint_generation != persisted_generation || found.endpoint_incarnation != persisted_incarnation {
                release_stale_worktree_on_force();
                return Ok(Err(stale()));
            }
            authority = Some(found);
        }
        ensure_question_transaction(ctx, id)?;
        with_session_transaction(ctx.paths, id, |transaction| {
            let now = now_iso();
            map_mut(&mut transaction["requests"], "operations").insert(
                deletion_id.clone(),
                json!({
                    "operation_id": deletion_id, "tool": TOOL, "key_digest": key, "request_digest": key, "local_id": id, "phase": "remote_started",
                    "intent": {"kind": "reap", "endpoint_incarnation": persisted_incarnation}, "created_at": now, "updated_at": now,
                }),
            );
            Ok(())
        })?;
        if !close_already_proven {
            let Some(authority) = authority else { return Err(Failure::message("state_corrupt")) };
            strict_session_close(
                ctx.access,
                json!({"sessionId": id, "endpointGeneration": authority.endpoint_generation, "endpointIncarnation": authority.endpoint_incarnation}),
                &format!("coordinator-reap:{id}:{}", authority.endpoint_incarnation),
                id,
            )?;
            advance_deletion(ctx.paths, &deletion_id, "broker_closed", None, Some(&json!({"ok": true, "closed": true, "session_id": id})))?;
        }
        Ok(Ok(workspace))
    })();
    let workspace = match closing {
        Ok(Ok(workspace)) => workspace,
        Ok(Err(result)) => return Ok(result),
        Err(error) => {
            // #5581: 닫기 요청이 도달하기 전에 끝점을 잃은 강제 정지도 같은 terminal-uncertain 표지로 워크트리를 풀어 준다.
            if is_stale_code(&error) {
                release_stale_worktree_on_force();
            }
            return Ok(close_failed(detail_code(&error)));
        }
    };
    advance_deletion(ctx.paths, &deletion_id, "broker_closed", Some(json!({"turn_ids": projection_turns, "report_ids": projection_reports})), None)?;
    let verification = (|| -> Result<Option<ReapResult>, Failure> {
        let rows = list_workspace(ctx.access, &workspace)?;
        let mut candidates = Vec::new();
        for row in &rows {
            if broker_session_id(row) != Some(id) {
                continue;
            }
            let Some(declared) = row_scope(row) else { continue };
            let Ok(canonical) = canonical_workspace(declared) else { continue };
            if same_path(ctx, &canonical, &workspace) {
                candidates.push(row);
            }
        }
        match candidates.len() {
            0 => Ok(None),
            1 => {
                let row = candidates[0];
                let generation_matches = row_endpoint_generation(row) == Some(persisted_generation);
                let incarnation_matches = row_endpoint_incarnation(row, id).as_deref() == Some(persisted_incarnation.as_str());
                if !generation_matches || !incarnation_matches {
                    return Ok(Some(stale()));
                }
                let flag = |a: &str, b: &str| row.get(a) == Some(&json!(true)) || row.get(b) == Some(&json!(true));
                if row.get("ambiguous") == Some(&json!(true)) || flag("terminalUncertain", "terminal_uncertain") {
                    return Ok(Some(close_failed("endpoint_stale".into())));
                }
                if row.get("terminal") != Some(&json!(true)) || row.get("live") == Some(&json!(true)) {
                    return Ok(Some(stale()));
                }
                Ok(None)
            }
            _ => Ok(Some(close_failed("endpoint_stale".into()))),
        }
    })();
    match verification {
        Ok(None) => {}
        Ok(Some(result)) => return Ok(result),
        Err(error) => return Ok(close_failed(detail_code(&error))),
    }
    advance_deletion(ctx.paths, &deletion_id, "cleanup_pending", Some(json!({"turn_ids": projection_turns, "report_ids": projection_reports})), None)?;
    let mut pending_entry = deletion_entry(&deletion_id, id, &persisted_incarnation, "cleanup_pending", projection_turns, projection_reports);
    // 원본은 앞서 만든 `deletionEntry`의 생성 시각을 쓰지만 이 값은 장부에 다시 쓰이지 않는다(진행 기록은 `advance_deletion`이 한다).
    pending_entry["created_at"] = entry["created_at"].clone();
    pending_entry["updated_at"] = entry["updated_at"].clone();
    let complete = complete_deletion_cleanup(ctx, &mut pending_entry, opts.reason, opts.force)?;
    Ok(if complete { ReapResult::done() } else { refused("delivery_pending") })
}

/// 원본 `gjc_coordinator_stop_session`. 게이트(`requireCoordinatorMutation`)는 호출부가 먼저 본다.
pub fn stop_session(ctx: &Ctx, args: &Value) -> Result<Value, Failure> {
    let session_id = safe_session_id(args.get("session_id"))?;
    let force = args.get("force") == Some(&json!(true));
    // force는 allow_mutation과 따로인 능력이다: 사용자 등록(비임시) 세션 정지는 FORCE_STOP이 켜져야 한다.
    if force && !ctx.config.force_stop_enabled {
        return Ok(json!({"ok": false, "reason": "force_not_authorized", "session_id": session_id, "closed": false}));
    }
    let reason = optional_string(args.get("reason")).unwrap_or_else(|| "stop_session".to_string());
    let result = reap_session(ctx, args.get("session_id"), &ReapOptions { force, reason: Some(&reason) })?;
    let mut out = serde_json::Map::new();
    out.insert("ok".into(), json!(result.ok));
    out.insert("session_id".into(), json!(session_id));
    out.insert("closed".into(), json!(result.closed));
    if let Some(reason) = result.reason.filter(|r| !r.is_empty()) {
        out.insert("reason".into(), json!(reason));
    }
    if let Some(turn_id) = result.active_turn_id.filter(|r| !r.is_empty()) {
        out.insert("active_turn_id".into(), json!(turn_id));
    }
    if let Some(detail) = result.detail.filter(|r| !r.is_empty()) {
        out.insert("detail".into(), json!(detail));
    }
    Ok(Value::Object(out))
}

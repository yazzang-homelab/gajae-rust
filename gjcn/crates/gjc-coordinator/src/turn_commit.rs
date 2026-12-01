//! 턴의 정식 커밋. 원본 `server.ts` `commitTerminalTransition`(7710)·`projectTerminalTransition`(8058)·`commitCanonicalTurn`(8084)·
//! `recordAcceptedPrompt`(8252)·`publishAcknowledgedTurnIntent`(4399)·`publishCanonicalLifecycleIntent`(4414)·`markTurnTerminalFromSessionState`(3030).

use serde_json::{Value, json};

use crate::creation::deterministic_outbox_id;
use crate::errors::Failure;
use crate::journal::now_iso;
use crate::projection::*;
use crate::prompt::Ack;
use crate::sidecar_verify::reportable_final_response;
use crate::turns::*;
use crate::txn::{with_admitted_session_transaction, with_session_transaction};
use crate::wal::*;

/// 원본 `TerminalTransitionInput`.
pub struct Terminal<'a> {
    pub desired_state: &'a str,
    pub reason: Option<&'a str>,
    pub report: Option<Value>,
    pub promote_queued: bool,
}

pub struct TerminalResult {
    pub transitioned: bool,
}

fn question_ids_of(tx: &Value, turn_id: &str) -> Value {
    Value::Array(tx["canonical"]["questions"].as_object().into_iter().flat_map(|q| q.values()).filter(|q| str_of(q, "turn_id") == Some(turn_id)).map(|q| q["question_id"].clone()).collect())
}

fn stale_questions(tx: &mut Value, turn_id: &str, epoch: i64, at: &Value, reason: &str) {
    for question in tx["canonical"]["questions"].as_object_mut().into_iter().flat_map(|q| q.values_mut()) {
        if str_of(question, "turn_id") != Some(turn_id) || str_of(question, "status") == Some("answered") {
            continue;
        }
        question["status"] = json!("stale");
        question["claim_fence_epoch"] = json!(epoch);
        question["updated_at"] = at.clone();
        if let Some(history) = question["history"].as_array_mut() {
            history.push(json!({"at": at, "status": "stale", "reason": reason}));
        }
    }
}

fn report_event(tx: &mut Value, turn: &Value, report: &Value, revision: i64) {
    let report_id = str_of(report, "report_id").unwrap_or("").to_string();
    let payload = json!({"session_id": turn["session_id"], "turn_id": turn["turn_id"], "report_id": report_id, "status": report["status"], "created_at": report["created_at"]});
    outbox_insert(tx, "report.written", "report", &report_id, revision, payload);
}

/// 원본 `commitTerminalTransition`.
pub fn commit_terminal_transition(ctx: &Ctx, turn: &Value, input: &Terminal) -> Result<TerminalResult, Failure> {
    let session_id = str_of(turn, "session_id").unwrap_or("").to_string();
    let turn_id = str_of(turn, "turn_id").unwrap_or("").to_string();
    ensure_question_transaction(ctx, &session_id)?;
    with_admitted_session_transaction(ctx.paths, &session_id, |tx| {
        let revision = tx["revision"].as_i64().unwrap_or(0);
        if tx["canonical"]["turns"].get(&turn_id).is_some_and(|t| t["terminal_fence"].is_object()) {
            // 처음 종료가 울타리를 쥔다. 뒤의 보고는 증거로만 남는다.
            if let Some(report) = &input.report {
                map_mut(&mut tx["canonical"], "reports").insert(str_of(report, "report_id").unwrap_or("").to_string(), report.clone());
                report_event(tx, turn, report, revision + 1);
            }
            return Ok(TerminalResult { transitioned: false });
        }
        let epoch = revision + 1;
        let active_turn_id = tx["canonical"]["queue"]["active_turn_id"].clone();
        let is_active_turn = active_turn_id.as_str() == Some(turn_id.as_str());
        let at = if turn["completed_at"].is_null() { turn["updated_at"].clone() } else { turn["completed_at"].clone() };
        let fence = json!({"epoch": epoch, "status": turn["status"], "reason": input.reason, "at": at});
        let snapshot = canonical_turn(ctx, turn, question_ids_of(tx, &turn_id), Value::Null, fence);
        map_mut(&mut tx["canonical"], "turns").insert(turn_id.clone(), snapshot);
        stale_questions(tx, &turn_id, epoch, &turn["updated_at"], input.reason.unwrap_or("terminal_uncertain"));
        if let Some(report) = &input.report {
            map_mut(&mut tx["canonical"], "reports").insert(str_of(report, "report_id").unwrap_or("").to_string(), report.clone());
        }
        let next_id = if is_active_turn && input.promote_queued {
            let mut queued: Vec<(String, String)> = tx["canonical"]["turns"].as_object().into_iter().flat_map(|t| t.values()).filter(|t| status_of(t) == "queued").map(|t| (str_of(t, "created_at").unwrap_or("").to_string(), str_of(t, "turn_id").unwrap_or("").to_string())).collect();
            queued.sort_by(|a, b| a.0.cmp(&b.0));
            queued.into_iter().next().map(|(_, id)| id)
        } else {
            None
        };
        if let Some(next_id) = &next_id {
            let timestamp = now_iso();
            let next = &mut tx["canonical"]["turns"][next_id];
            next["status"] = json!("active");
            next["started_at"] = json!(timestamp);
            next["updated_at"] = json!(timestamp);
        }
        let queued_ids: Vec<Value> = tx["canonical"]["turns"].as_object().into_iter().flat_map(|t| t.values()).filter(|t| status_of(t) == "queued").map(|t| t["turn_id"].clone()).collect();
        tx["canonical"]["queue"]["ordered_turn_ids"] = Value::Array(queued_ids);
        tx["canonical"]["queue"]["active_turn_id"] = if is_active_turn { next_id.as_ref().map_or(Value::Null, |id| json!(id)) } else { active_turn_id };
        tx["canonical"]["queue"]["selected_promotion"] = match (&next_id, is_active_turn) {
            (Some(next), true) => json!({"from_turn_id": turn_id, "to_turn_id": next, "revision": epoch}),
            _ => Value::Null,
        };
        if is_active_turn {
            tx["canonical"]["desired_session_state"] = if next_id.is_some() { json!("running") } else { json!(input.desired_state) };
        }
        let kind = turn_event_kind(status_of(turn)).unwrap_or("turn.terminal");
        let payload = json!({"session_id": turn["session_id"], "turn_id": turn["turn_id"], "status": turn["status"], "created_at": turn["updated_at"]});
        outbox_insert(tx, kind, "turn", &turn_id, epoch, payload);
        if let Some(report) = &input.report {
            report_event(tx, turn, report, epoch);
        }
        Ok(TerminalResult { transitioned: true })
    })
}

/// 원본 `projectTerminalTransition`.
pub fn project_terminal_transition(ctx: &Ctx, turn: &Value, input: &Terminal) -> Result<TerminalResult, Failure> {
    let result = commit_terminal_transition(ctx, turn, input)?;
    repair_canonical_projections(ctx, str_of(turn, "session_id").unwrap_or(""))?;
    Ok(result)
}

/// 원본 `markTurnTerminalFromSessionState`.
pub fn mark_turn_terminal_from_session_state(turn: &Value, state: &Value) -> Value {
    let errored = state["state"] == "errored";
    let reportable = reportable_final_response(state.get("final_response"));
    let missing = !errored && !reportable;
    let status = if missing || errored { "failed" } else { "completed" };
    let final_response = state.get("final_response").filter(|f| !f.is_null()).cloned().unwrap_or_else(|| json!({"text": null, "format": "markdown", "source": "runtime_state", "artifact_path": null, "truncated": false}));
    let timestamp = now_iso();
    let mut resolved = turn.clone();
    resolved["status"] = json!(status);
    resolved["delivery"]["prompt_acknowledged"] = json!(true);
    resolved["delivery"]["state"] = json!("acknowledged");
    resolved["final_response"] = final_response;
    resolved["error"] = if missing {
        json!({"code": "receipt_missing", "message": "Runtime completed without reportable final_response text or artifact_path.", "recoverable": true})
    } else if status == "failed" {
        json!({"code": "runtime_errored", "message": "Runtime turn failed.", "recoverable": true})
    } else {
        Value::Null
    };
    resolved["updated_at"] = json!(timestamp);
    resolved["completed_at"] = json!(timestamp);
    resolved
}

/// 원본 `publishCanonicalLifecycleIntent`의 `turn.acknowledged` 길(`publishAcknowledgedTurnIntent`).
pub fn publish_acknowledged_turn_intent(ctx: &Ctx, turn: &Value) -> Result<(), Failure> {
    let session_id = str_of(turn, "session_id").unwrap_or("").to_string();
    let turn_id = str_of(turn, "turn_id").unwrap_or("").to_string();
    ensure_question_transaction(ctx, &session_id)?;
    with_admitted_session_transaction(ctx.paths, &session_id, |tx| {
        let existing_edge = tx["outbox"].as_object().into_iter().flat_map(|o| o.values()).find(|e| str_of(e, "kind") == Some("turn.acknowledged") && str_of(e, "entity") == Some("turn") && str_of(e, "entity_id") == Some(turn_id.as_str())).cloned();
        let has_delivery = tx["canonical"]["turns"].get(&turn_id).is_some_and(|t| t["delivery"].is_object());
        if has_delivery && tx["canonical"]["turns"][&turn_id]["delivery"]["acknowledgement_intent_id"].is_string() {
            return Ok(());
        }
        let incarnation = tx["canonical"]["session"]["broker"]["endpoint_incarnation"].as_str().map(String::from);
        let event_id = existing_edge.as_ref().and_then(|e| str_of(e, "public_event_id").map(String::from)).unwrap_or_else(|| deterministic_outbox_id(&session_id, tx["revision"].as_i64().unwrap_or(0) + 1, "turn.acknowledged", "turn", &turn_id, incarnation.as_deref()));
        if has_delivery {
            tx["canonical"]["turns"][&turn_id]["delivery"]["acknowledgement_intent_id"] = json!(event_id);
        }
        if existing_edge.is_some() {
            return Ok(());
        }
        let revision = tx["revision"].as_i64().unwrap_or(0) + 1;
        let payload = json!({"session_id": session_id, "turn_id": turn_id, "status": turn["status"], "created_at": turn["updated_at"]});
        map_mut(tx, "outbox").insert(event_id.clone(), outbox_event(&event_id, revision, "turn.acknowledged", "turn", &turn_id, payload));
        Ok(())
    })?;
    crate::delivery::export_retained_deliveries(ctx.paths)
}

/// 원본 `commitCanonicalTurn`. `(턴, 영수증 연결 여부)`.
pub fn commit_canonical_turn(ctx: &Ctx, session_id: &str, turn: &Value, prompt_key: Option<&str>) -> Result<(Value, bool), Failure> {
    ensure_question_transaction(ctx, session_id)?;
    let turn_id = str_of(turn, "turn_id").unwrap_or("").to_string();
    with_admitted_session_transaction(ctx.paths, session_id, |tx| {
        let revision = tx["revision"].as_i64().unwrap_or(0);
        if let Some(existing) = tx["canonical"]["turns"].get(&turn_id).filter(|t| t["terminal_fence"].is_object()).cloned() {
            // 사이드카 종료 관측이 이 턴을 쥐고 있다: 예약과 런타임 신원이 아직 맞을 때만 영수증을 잇는다.
            let mut linked = false;
            if let Some(key) = prompt_key {
                let request = tx["requests"]["prompts"].get(key).cloned();
                let command = &turn["delivery"]["runtime_command_id"];
                let runtime = &turn["delivery"]["runtime_turn_id"];
                let receipt = request.as_ref().and_then(|r| r.get("runtime_receipt")).filter(|r| !r.is_null());
                let owns = request.as_ref().is_some_and(|r| r["coordinator_turn_id"] == existing["turn_id"]);
                let receipt_matches = receipt.is_none_or(|r| r["command_id"] == *command && r["turn_id"] == *runtime);
                let existing_command = existing["delivery"]["runtime_command_id"].as_str();
                let existing_runtime = existing["delivery"]["runtime_turn_id"].as_str();
                let delivery_matches = existing_command.is_none_or(|c| Some(c) == command.as_str()) && existing_runtime.is_none_or(|r| Some(r) == runtime.as_str());
                let present = |v: &Value| v.as_str().is_some_and(|s| !s.is_empty());
                if request.is_some() && owns && receipt_matches && delivery_matches && present(command) && present(runtime) {
                    let attempts = existing["delivery"]["attempts"].as_array().cloned().unwrap_or_default();
                    let has_ack = attempts.iter().any(|a| a["channel"] == "runtime_ack" && a["reason"] == "runtime_acknowledged");
                    let attempts = if has_ack { attempts } else { attempts.into_iter().chain([json!({"delivered": true, "created_at": turn["updated_at"], "channel": "runtime_ack", "reason": "runtime_acknowledged"})]).collect() };
                    let delivery = &mut tx["canonical"]["turns"][&turn_id]["delivery"];
                    delivery["delivered"] = json!(true);
                    delivery["prompt_acknowledged"] = json!(true);
                    delivery["runtime_command_id"] = command.clone();
                    delivery["runtime_turn_id"] = runtime.clone();
                    delivery["state"] = json!("acknowledged");
                    delivery["attempts"] = Value::Array(attempts);
                    let request = &mut tx["requests"]["prompts"][key];
                    request["phase"] = json!("completed");
                    request["runtime_receipt"] = json!({"accepted": true, "command_id": command, "turn_id": runtime});
                    request["updated_at"] = turn["updated_at"].clone();
                    linked = true;
                }
            }
            return Ok((turn_from_canonical(ctx, &tx["canonical"]["turns"][&turn_id]), linked));
        }
        let terminal = is_terminal(status_of(turn));
        let fence = if terminal { json!({"epoch": revision + 1, "status": turn["status"], "reason": null, "at": if turn["completed_at"].is_null() { &turn["updated_at"] } else { &turn["completed_at"] }}) } else { Value::Null };
        let snapshot = canonical_turn(ctx, turn, question_ids_of(tx, &turn_id), Value::Null, fence);
        map_mut(&mut tx["canonical"], "turns").insert(turn_id.clone(), snapshot);
        let queued_ids: Vec<Value> = tx["canonical"]["turns"].as_object().into_iter().flat_map(|t| t.values()).filter(|t| status_of(t) == "queued").map(|t| t["turn_id"].clone()).collect();
        tx["canonical"]["queue"]["ordered_turn_ids"] = Value::Array(queued_ids);
        let queued = turn["delivery"]["queued"] == true;
        if terminal {
            tx["canonical"]["queue"]["active_turn_id"] = Value::Null;
        } else if !queued {
            tx["canonical"]["queue"]["active_turn_id"] = json!(turn_id);
        }
        if !terminal && !queued {
            tx["canonical"]["desired_session_state"] = json!("running");
        }
        tx["recovery"]["prompt_watermark_at"] = turn["updated_at"].clone();
        if let Some(kind) = turn_event_kind(status_of(turn)) {
            let payload = json!({"session_id": session_id, "turn_id": turn_id, "status": turn["status"], "created_at": turn["updated_at"]});
            outbox_insert(tx, kind, "turn", &turn_id, revision + 1, payload);
        }
        if terminal {
            stale_questions(tx, &turn_id, revision + 1, &turn["updated_at"], "terminal_uncertain");
        }
        if let Some(key) = prompt_key {
            let Some(request) = tx["requests"]["prompts"].get_mut(key) else { return Err(Failure::message("state_corrupt")) };
            request["phase"] = json!("completed");
            request["coordinator_turn_id"] = json!(turn_id);
            request["runtime_receipt"] = json!({"accepted": true, "command_id": turn["delivery"]["runtime_command_id"].as_str().unwrap_or("undefined"), "turn_id": turn["delivery"]["runtime_turn_id"].as_str().unwrap_or("undefined")});
            request["updated_at"] = turn["updated_at"].clone();
        }
        Ok((turn_from_canonical(ctx, &tx["canonical"]["turns"][&turn_id]), true))
    })
}

/// 원본 `recordAcceptedPrompt`.
pub fn record_accepted_prompt(ctx: &Ctx, session_id: &str, prompt: &str, operation: &str, previous_active: Option<&Value>, ack: &Ack, prompt_key: Option<&str>) -> Result<Value, Failure> {
    if let Some(key) = prompt_key {
        let recovered = with_session_transaction(ctx.paths, session_id, |tx| {
            let request = tx["requests"]["prompts"].get(key);
            let canonical = request.and_then(|r| r["coordinator_turn_id"].as_str()).and_then(|id| tx["canonical"]["turns"].get(id));
            Ok(if request.is_some_and(|r| str_of(r, "phase") == Some("completed")) { canonical.cloned() } else { None })
        })?;
        if let Some(recovered) = recovered {
            repair_canonical_projections(ctx, session_id)?;
            return Ok(turn_from_canonical(ctx, &recovered));
        }
    }
    let timestamp = now_iso();
    if operation == "turn.abort_and_prompt"
        && let Some(previous) = previous_active
    {
        let mut superseded = previous.clone();
        superseded["status"] = json!("superseded");
        superseded["updated_at"] = json!(timestamp);
        superseded["completed_at"] = json!(timestamp);
        project_terminal_transition(ctx, &superseded, &Terminal { desired_state: "running", reason: None, report: None, promote_queued: false })?;
    }
    let queued = operation == "turn.follow_up";
    let mut turn: Option<Value> = None;
    if let Some(key) = prompt_key {
        turn = with_session_transaction(ctx.paths, session_id, |tx| {
            let request = tx["requests"]["prompts"].get(key);
            let canonical = request.and_then(|r| r["coordinator_turn_id"].as_str()).and_then(|id| tx["canonical"]["turns"].get(id));
            Ok(if request.is_some_and(|r| str_of(r, "phase") == Some("accepted")) { canonical.map(|c| turn_from_canonical(ctx, c)) } else { None })
        })?;
    }
    let mut turn = turn.unwrap_or_else(|| make_turn_record(ctx, session_id, prompt, if queued { "queued" } else { "active" }));
    turn["status"] = json!(if queued { "queued" } else { "active" });
    if turn["started_at"].is_null() {
        turn["started_at"] = if queued { Value::Null } else { json!(timestamp) };
    }
    turn["updated_at"] = json!(timestamp);
    turn["delivery"] = json!({
        "delivered": true, "queued": queued, "target": null, "prompt_acknowledged": true,
        "runtime_command_id": ack.command_id, "runtime_turn_id": ack.turn_id, "state": "acknowledged",
        "attempts": [{"delivered": true, "channel": "runtime_ack", "created_at": timestamp, "reason": null}],
    });
    let (committed, linked) = commit_canonical_turn(ctx, session_id, &turn, prompt_key)?;
    if is_terminal(status_of(&committed)) {
        if linked {
            publish_acknowledged_turn_intent(ctx, &committed)?;
        }
        repair_canonical_projections(ctx, session_id)?;
        crate::delivery::export_retained_deliveries(ctx.paths)?;
        return Ok(committed);
    }
    let accepted_id = str_of(&committed, "turn_id").unwrap_or("").to_string();
    repair_canonical_projections(ctx, session_id)?;
    let projected = with_session_transaction(ctx.paths, session_id, |tx| Ok(tx["canonical"]["turns"].get(&accepted_id).cloned()))?;
    let latest = projected.map_or(committed, |t| turn_from_canonical(ctx, &t));
    publish_acknowledged_turn_intent(ctx, &latest)?;
    crate::delivery::export_retained_deliveries(ctx.paths)?;
    Ok(latest)
}

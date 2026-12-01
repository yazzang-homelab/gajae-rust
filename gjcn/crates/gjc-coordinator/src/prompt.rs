//! 프롬프트 예약·전달·영수증. 원본 `server.ts` `claimCanonicalPrompt`(7358)·`settleSteerDisposition`(7459)·`discardUnacceptedPromptReservation`(7539)·
//! `promptReceipt`(7577)·`persistPromptReceipt`(7600)·`dispatchOrRecoverPrompt`(7628)·`normalizeRuntimePromptAcknowledgement`(1618).
//! 위임(`delegate_*`) 응답 핀과 초기 위임 요청 권한(`initial_delegate_request`)은 이 길에 없다.

use serde_json::{Value, json};

use crate::errors::Failure;
use crate::journal::now_iso;
use crate::projection::*;
use crate::public::sha256_hex;
use crate::session_call::control_session;
use crate::turns::*;
use crate::txn::{with_admitted_session_transaction, with_session_transaction};
use crate::wal::*;

/// 원본 `RuntimePromptAcknowledgement`.
#[derive(Debug, Clone, PartialEq)]
pub struct Ack {
    pub command_id: String,
    pub turn_id: String,
    pub steer: bool,
}

impl Ack {
    /// 원본 `publicSdkAcknowledgement`.
    pub fn public(&self) -> Value {
        if self.steer {
            json!({"accepted": true, "command_id": self.command_id, "turn_id": self.turn_id, "aborted": false, "queued_as": "steer"})
        } else {
            json!({"accepted": true, "command_id": self.command_id, "turn_id": self.turn_id})
        }
    }
}

fn identity(ack: &Value, camel: &str, snake: &str) -> Result<String, Failure> {
    let values: Vec<&Value> = [camel, snake].iter().filter_map(|k| ack.get(*k)).collect();
    if values.is_empty() {
        return Err(Failure::coded("unavailable", format!("SDK prompt acknowledgement omitted {snake}.")));
    }
    let ok = values.iter().all(|v| v.as_str().is_some_and(safe_external_id)) && values.windows(2).all(|w| w[0] == w[1]);
    if !ok {
        return Err(Failure::coded("unavailable", format!("SDK prompt acknowledgement has invalid {snake}.")));
    }
    Ok(values[0].as_str().unwrap_or("").to_string())
}

/// 원본 `sdkResultPayload` + `normalizeRuntimePromptAcknowledgement`.
pub fn normalize_ack(result: &Value) -> Result<Ack, Failure> {
    let object = result.as_object();
    let envelope = object.is_some_and(|o| ["ok", "result", "error"].iter().any(|k| o.contains_key(*k)));
    let payload = match object {
        None => None,
        Some(_) if !envelope => Some(result),
        Some(o) if o.get("ok") != Some(&json!(true)) || !o.contains_key("result") || o.contains_key("error") => None,
        Some(o) => o.get("result").filter(|r| r.is_object()),
    };
    if let Some(ack) = payload
        && ack.get("accepted") == Some(&json!(false))
        && ack.get("queuedAs") == Some(&json!("steer"))
        && ack.get("status") == Some(&json!("uncertain"))
    {
        return Err(Failure::coded("ambiguous", "SDK steer delivery outcome is uncertain."));
    }
    let Some(ack) = payload.filter(|a| a.get("accepted") == Some(&json!(true))) else { return Err(Failure::coded("unavailable", "SDK did not acknowledge prompt delivery.")) };
    let queued_as = ack.get("queuedAs");
    if queued_as.is_some() && (queued_as != Some(&json!("steer")) || ack.get("aborted") != Some(&json!(false))) {
        return Err(Failure::coded("unavailable", "SDK prompt acknowledgement has an invalid queuedAs disposition."));
    }
    Ok(Ack { command_id: identity(ack, "commandId", "command_id")?, turn_id: identity(ack, "turnId", "turn_id")?, steer: queued_as.is_some() })
}

/// 턴을 정식 상태에서 지우고 큐를 정리한다(원본의 `delete turns[id]` + 큐 보정).
fn drop_turn(tx: &mut Value, turn_id: &str, restore_active: Option<Value>) {
    if let Some(turns) = tx["canonical"]["turns"].as_object_mut() {
        turns.shift_remove(turn_id);
    }
    let queue = &mut tx["canonical"]["queue"];
    if let Some(ids) = queue["ordered_turn_ids"].as_array_mut() {
        ids.retain(|id| id.as_str() != Some(turn_id));
    }
    if queue["active_turn_id"].as_str() == Some(turn_id) {
        queue["active_turn_id"] = restore_active.unwrap_or(Value::Null);
    }
    let promo = &queue["selected_promotion"];
    if promo.is_object() && (promo["from_turn_id"].as_str() == Some(turn_id) || promo["to_turn_id"].as_str() == Some(turn_id)) {
        queue["selected_promotion"] = Value::Null;
    }
}

fn other_active_turn(tx: &Value, except: Option<&str>) -> Value {
    tx["canonical"]["turns"].as_object().into_iter().flat_map(|t| t.values()).find(|t| except != str_of(t, "turn_id") && is_active(status_of(t))).map_or(Value::Null, |t| t["turn_id"].clone())
}

/// 원본 `claimCanonicalPrompt`. 프롬프트 요청 키 다이제스트를 돌려준다.
pub fn claim_canonical_prompt(ctx: &Ctx, session_id: &str, prompt: &str, operation: &str, key: &str) -> Result<String, Failure> {
    ensure_question_transaction(ctx, session_id)?;
    let key_digest = sha256_hex(&format!("{key}\0{operation}"));
    let request_digest = sha256_hex(&format!("{operation}\0{prompt}"));
    with_admitted_session_transaction(ctx.paths, session_id, |tx| {
        if let Some(existing) = tx["requests"]["prompts"].get(&key_digest).cloned() {
            if existing["request_digest"] != json!(request_digest) {
                return Err(Failure::message("idempotency_conflict"));
            }
            let phase = str_of(&existing, "phase").unwrap_or("");
            if phase == "uncertain" {
                return Err(Failure::message("terminal_uncertain"));
            }
            if existing.get("steer_disposition").is_some_and(|d| !d.is_null()) || matches!(phase, "accepted" | "completed" | "claimed") {
                return Ok(());
            }
            if phase == "remote_started" {
                tx["requests"]["prompts"][&key_digest]["updated_at"] = json!(now_iso());
                return Ok(());
            }
        }
        let active_turn = !tx["canonical"]["queue"]["active_turn_id"].is_null();
        let another_active = tx["canonical"]["turns"].as_object().is_some_and(|t| t.values().any(|turn| is_active(status_of(turn))));
        let reserved_prompt = tx["requests"]["prompts"].as_object().is_some_and(|p| p.values().any(|r| str_of(r, "operation") != Some("turn.follow_up") && matches!(str_of(r, "phase"), Some("claimed" | "remote_started" | "accepted"))));
        if operation == "turn.prompt" && (active_turn || another_active || reserved_prompt) {
            return Err(Failure::message("active_turn_exists"));
        }
        if operation == "turn.abort_and_prompt" && reserved_prompt {
            return Err(Failure::message("active_turn_exists"));
        }
        let now = now_iso();
        let follow_up = operation == "turn.follow_up";
        let mut reserved = make_turn_record(ctx, session_id, prompt, if follow_up { "queued" } else { "delivering" });
        reserved["delivery"]["state"] = json!("queued");
        reserved["delivery"]["queued"] = json!(follow_up);
        let turn_id = str_of(&reserved, "turn_id").unwrap_or("").to_string();
        let snapshot = canonical_turn(ctx, &reserved, json!([]), Value::Null, Value::Null);
        map_mut(&mut tx["canonical"], "turns").insert(turn_id.clone(), snapshot);
        if follow_up {
            if let Some(ids) = tx["canonical"]["queue"]["ordered_turn_ids"].as_array_mut() {
                ids.push(json!(turn_id));
            }
        } else {
            tx["canonical"]["queue"]["active_turn_id"] = json!(turn_id);
        }
        map_mut(&mut tx["requests"], "prompts").insert(
            key_digest.clone(),
            json!({
                "request_id": format!("prompt:{key_digest}"), "key_digest": key_digest, "request_digest": request_digest, "operation": operation,
                "canonical_prompt": {"text": prompt}, "sdk_idempotency_key": key, "phase": "claimed", "coordinator_turn_id": turn_id,
                "created_at": now, "updated_at": now,
            }),
        );
        Ok(())
    })?;
    Ok(key_digest)
}

/// 원본 `settleSteerDisposition`.
pub fn settle_steer_disposition(ctx: &Ctx, session_id: &str, prompt_key: &str, ack: Option<&Ack>) -> Result<Option<Ack>, Failure> {
    let mut removed: Option<String> = None;
    let settled = with_admitted_session_transaction(ctx.paths, session_id, |tx| -> Result<Option<Ack>, Failure> {
        if tx["requests"]["prompts"].get(prompt_key).is_none() {
            return Err(Failure::message("state_corrupt"));
        }
        let now = now_iso();
        if let Some(ack) = ack
            && tx["requests"]["prompts"][prompt_key].get("steer_disposition").is_none_or(Value::is_null)
        {
            let request = &mut tx["requests"]["prompts"][prompt_key];
            request["steer_disposition"] = json!({"accepted": true, "command_id": ack.command_id, "turn_id": ack.turn_id, "queued_as": "steer"});
            request["updated_at"] = json!(now);
        }
        let disposition = tx["requests"]["prompts"][prompt_key].get("steer_disposition").filter(|d| !d.is_null()).cloned();
        let Some(disposition) = disposition else { return Ok(None) };
        let valid = disposition["accepted"] == true && disposition["queued_as"] == "steer" && disposition["command_id"].as_str().is_some_and(safe_external_id) && disposition["turn_id"].as_str().is_some_and(safe_external_id);
        if !valid {
            return Err(Failure::message("terminal_uncertain"));
        }
        let turn_id = tx["requests"]["prompts"][prompt_key]["coordinator_turn_id"].as_str().filter(|s| !s.is_empty()).map(String::from);
        if let Some(turn_id) = turn_id {
            tx["requests"]["prompts"][prompt_key]["steer_disposition"]["removed_turn_id"] = json!(turn_id);
            let active_is_it = tx["canonical"]["queue"]["active_turn_id"].as_str() == Some(turn_id.as_str());
            let replacement = if active_is_it {
                tx["canonical"]["turns"].as_object().into_iter().flat_map(|t| t.values()).find(|t| str_of(t, "turn_id") != Some(turn_id.as_str()) && is_active(status_of(t))).map_or(Value::Null, |t| t["turn_id"].clone())
            } else {
                Value::Null
            };
            drop_turn(tx, &turn_id, Some(replacement));
            tx["requests"]["prompts"][prompt_key].as_object_mut().expect("object").shift_remove("coordinator_turn_id");
        }
        tx["requests"]["prompts"][prompt_key].as_object_mut().expect("object").shift_remove("delegate_response_pending");
        if str_of(&tx["requests"]["prompts"][prompt_key], "phase") != Some("completed") {
            tx["requests"]["prompts"][prompt_key]["phase"] = json!("completed");
            tx["requests"]["prompts"][prompt_key]["updated_at"] = json!(now);
        }
        removed = tx["requests"]["prompts"][prompt_key]["steer_disposition"]["removed_turn_id"].as_str().map(String::from);
        Ok(Some(Ack { command_id: disposition["command_id"].as_str().unwrap_or("").to_string(), turn_id: disposition["turn_id"].as_str().unwrap_or("").to_string(), steer: true }))
    })?;
    if settled.is_none() {
        return Ok(None);
    }
    repair_canonical_projections_with(ctx, session_id, &removed.into_iter().collect::<Vec<_>>())?;
    Ok(settled)
}

/// 원본 `discardUnacceptedPromptReservation`.
pub fn discard_unaccepted_reservation(ctx: &Ctx, session_id: &str, prompt_key: &str) -> Result<(), Failure> {
    let mut removed: Vec<String> = Vec::new();
    with_admitted_session_transaction(ctx.paths, session_id, |tx| {
        let Some(request) = tx["requests"]["prompts"].get(prompt_key).cloned() else { return Ok(()) };
        if matches!(str_of(&request, "phase"), Some("accepted" | "completed")) {
            return Ok(());
        }
        if let Some(turn_id) = request["coordinator_turn_id"].as_str().filter(|s| !s.is_empty()) {
            removed.push(turn_id.to_string());
            let restore = if tx["canonical"]["queue"]["active_turn_id"].as_str() == Some(turn_id) { other_active_turn(tx, Some(turn_id)) } else { tx["canonical"]["queue"]["active_turn_id"].clone() };
            drop_turn(tx, turn_id, Some(restore));
        }
        tx["requests"]["prompts"].as_object_mut().expect("object").shift_remove(prompt_key);
        Ok(())
    })?;
    repair_canonical_projections_with(ctx, session_id, &removed)
}

/// 원본 `promptReceipt`.
pub fn prompt_receipt(ctx: &Ctx, session_id: &str, prompt_key: &str) -> Result<Option<Ack>, Failure> {
    with_session_transaction(ctx.paths, session_id, |tx| {
        let Some(request) = tx["requests"]["prompts"].get(prompt_key) else { return Ok(None) };
        if !matches!(str_of(request, "phase"), Some("accepted" | "completed")) || request["runtime_receipt"]["accepted"] != true {
            return Ok(None);
        }
        let receipt = &request["runtime_receipt"];
        let (command, turn) = (receipt["command_id"].as_str().unwrap_or(""), receipt["turn_id"].as_str().unwrap_or(""));
        if !safe_external_id(command) || !safe_external_id(turn) {
            return Err(Failure::message("terminal_uncertain"));
        }
        if str_of(request, "phase") == Some("completed") {
            let record = request["coordinator_turn_id"].as_str().and_then(|id| tx["canonical"]["turns"].get(id));
            if !record.is_some_and(|t| t["delivery"]["runtime_command_id"] == receipt["command_id"] && t["delivery"]["runtime_turn_id"] == receipt["turn_id"]) {
                return Err(Failure::message("terminal_uncertain"));
            }
        }
        Ok(Some(Ack { command_id: command.to_string(), turn_id: turn.to_string(), steer: false }))
    })
}

/// 원본 `persistPromptReceipt`.
fn persist_prompt_receipt(ctx: &Ctx, session_id: &str, prompt_key: &str, ack: &Ack) -> Result<(), Failure> {
    with_admitted_session_transaction(ctx.paths, session_id, |tx| {
        let Some(request) = tx["requests"]["prompts"].get_mut(prompt_key) else { return Err(Failure::message("state_corrupt")) };
        if str_of(request, "phase") == Some("completed") && request.get("runtime_receipt").is_some_and(|r| !r.is_null()) {
            return Ok(());
        }
        if !matches!(str_of(request, "phase"), Some("remote_started" | "accepted")) {
            return Err(Failure::message("terminal_uncertain"));
        }
        request["phase"] = json!("accepted");
        request["runtime_receipt"] = json!({"accepted": true, "command_id": ack.command_id, "turn_id": ack.turn_id});
        request["updated_at"] = json!(now_iso());
        Ok(())
    })
}

/// 원본 `dispatchOrRecoverPrompt`.
pub fn dispatch_or_recover_prompt(ctx: &Ctx, session: &Value, session_id: &str, operation: &str, prompt: &str, key: &str, prompt_key: &str) -> Result<Ack, Failure> {
    if let Some(steer) = settle_steer_disposition(ctx, session_id, prompt_key, None)? {
        return Ok(steer);
    }
    if let Some(recovered) = prompt_receipt(ctx, session_id, prompt_key)? {
        return Ok(recovered);
    }
    let mut turn_id: Option<String> = None;
    with_admitted_session_transaction(ctx.paths, session_id, |tx| {
        let Some(request) = tx["requests"]["prompts"].get_mut(prompt_key) else { return Err(Failure::message("state_corrupt")) };
        if str_of(request, "phase") == Some("claimed") {
            request["phase"] = json!("remote_started");
        }
        if str_of(request, "phase") != Some("remote_started") {
            return Err(Failure::message("terminal_uncertain"));
        }
        turn_id = request["coordinator_turn_id"].as_str().map(String::from);
        request["updated_at"] = json!(now_iso());
        Ok(())
    })?;
    if let Some(turn_id) = turn_id.filter(|_| operation != "turn.follow_up") {
        write_session_state(
            ctx,
            session_id,
            "running",
            &StateOptions { current_turn_id: Some(json!(turn_id)), last_turn_id: Some(json!(turn_id)), live: Some(Value::Null), reason: Some(json!("prompt_reserved")), source: Some("coordinator".into()), emit_event: Some(false), ..StateOptions::default() },
        )?;
    }
    let outcome = control_session(ctx, session, operation, json!({"text": prompt}), key).and_then(|frame| normalize_ack(&frame));
    let ack = match outcome {
        Ok(ack) => ack,
        Err(error) => {
            if !matches!(&error, Failure::Coded { code, .. } if code == "ambiguous") {
                discard_unaccepted_reservation(ctx, session_id, prompt_key)?;
            }
            return Err(error);
        }
    };
    if ack.steer {
        return Ok(settle_steer_disposition(ctx, session_id, prompt_key, Some(&ack))?.unwrap_or(ack));
    }
    persist_prompt_receipt(ctx, session_id, prompt_key, &ack)?;
    Ok(ack)
}

//! 런타임 재조정. 원본 `server.ts` `reconcileSessionRuntime`(4184-4380)·`reconcileRuntimeAcknowledgement`(3118)·
//! `markTurnAcknowledgedFromRuntimeState`(3104). 질문 재조정(`reconcileQuestions`)은 `questions.rs`다.

use serde_json::{Value, json};

use crate::errors::Failure;
use crate::projection::*;
use crate::sidecar_verify::{has_exact_writer_identity, is_strict_terminal_state};
use crate::turn_commit::{Terminal, mark_turn_terminal_from_session_state, project_terminal_transition};
use crate::turns::*;
use crate::txn::with_session_transaction;
use crate::wal::*;

pub struct Runtime {
    pub session_state: Option<Value>,
    pub terminal: bool,
    pub active_turn_id: Option<String>,
    /// 원본 `waiting_token`: 사이드카가 `needs_user_input`을 알리고 턴이 `waiting_for_answer`로 넘어간 증거.
    pub waiting_token: Option<Value>,
}

fn verifier_of(tx: &Value) -> &Value {
    &tx["canonical"]["session"]["broker"]["sidecar_verifier"]
}

/// 원본 `reconcileSessionRuntime`. `deadline`은 원본 `absoluteDeadline`.
pub fn reconcile_session_runtime(ctx: &Ctx, session_id: &str, deadline: Option<std::time::Instant>) -> Result<Runtime, Failure> {
    let expired = || deadline.is_some_and(|d| std::time::Instant::now() >= d);
    ensure_question_transaction(ctx, session_id)?;
    let mut state = read_session_state(ctx, session_id)?;
    let tx = with_session_transaction(ctx.paths, session_id, |tx| Ok(tx.clone()))?;
    let turns = &tx["canonical"]["turns"];
    let active: Vec<&Value> = turns.as_object().into_iter().flat_map(|t| t.values()).filter(|t| is_active(status_of(t))).collect();
    if expired() {
        return Ok(Runtime {
            session_state: state,
            terminal: matches!(tx["canonical"]["desired_session_state"].as_str(), Some("completed" | "errored")),
            active_turn_id: active.first().and_then(|t| str_of(t, "turn_id")).map(String::from),
            waiting_token: None,
        });
    }
    let current = state.as_ref().and_then(|s| s["current_turn_id"].as_str()).filter(|c| !c.is_empty());
    let candidate: Option<&Value> = match current {
        Some(current) => turns.get(current),
        None => match state.as_ref() {
            Some(s) if s["state"] == "errored" && s["last_turn_id"].as_str().is_some_and(|l| !l.is_empty()) => turns.get(s["last_turn_id"].as_str().unwrap_or("")),
            _ if active.len() == 1 => Some(active[0]),
            _ => None,
        },
    };
    let observation = state.as_ref().is_some_and(|s| {
        s["schema_version"] == 1
            && s["source"] == "agent_session_event"
            && s["session_id"] == json!(session_id)
            && s["updated_at"].as_str().is_some_and(|u| parse_iso_ms(u).is_some())
            && matches!(s["state"].as_str(), Some("completed" | "errored"))
            && is_strict_terminal_state(Some(s))
            && has_exact_writer_identity(Some(s), verifier_of(&tx))
    });
    if observation
        && let (Some(candidate), Some(sidecar)) = (candidate, state.clone())
        && candidate["terminal_fence"].is_null()
        && current.is_none_or(|c| str_of(candidate, "turn_id") == Some(c))
        && has_accepted_receipt(&turn_from_canonical(ctx, candidate))
        && !expired()
    {
        let terminal_turn = mark_turn_terminal_from_session_state(&turn_from_canonical(ctx, candidate), &sidecar);
        let desired = sidecar["state"].as_str().unwrap_or("completed").to_string();
        let reason = if sidecar["reason"].as_str().is_some_and(|r| !r.is_empty()) { Some("terminal_uncertain") } else { None };
        project_terminal_transition(ctx, &terminal_turn, &Terminal { desired_state: &desired, reason, report: None, promote_queued: true })?;
        state = read_session_state(ctx, session_id)?;
    }
    if !expired()
        && let Some(s) = &state
        && s["schema_version"] == 1
        && s["session_id"] == json!(session_id)
        && s["source"] == "agent_session_event"
        && has_exact_writer_identity(Some(s), verifier_of(&tx))
        && s["live"] == true
        && s["updated_at"].as_str().is_some_and(|u| parse_iso_ms(u).is_some())
        && s["state"] == "needs_user_input"
        && let Some(waiting_id) = s["current_turn_id"].as_str().filter(|c| !c.is_empty())
    {
        let observed_at = s["updated_at"].clone();
        let transitioned = crate::txn::with_admitted_session_transaction(ctx.paths, session_id, |tx| {
            let Some(waiting) = tx["canonical"]["turns"].get(waiting_id) else { return Ok(false) };
            if !has_accepted_receipt(waiting) || !waiting["terminal_fence"].is_null() || !is_active(status_of(waiting)) || status_of(waiting) == "waiting_for_answer" {
                return Ok(false);
            }
            let revision = tx["revision"].as_i64().unwrap_or(0) + 1;
            tx["canonical"]["turns"][waiting_id]["status"] = json!("waiting_for_answer");
            tx["canonical"]["turns"][waiting_id]["updated_at"] = observed_at.clone();
            tx["canonical"]["desired_session_state"] = json!("needs_user_input");
            let payload = json!({"session_id": session_id, "turn_id": waiting_id, "status": "waiting_for_answer", "created_at": observed_at});
            outbox_insert(tx, "turn.waiting_for_answer", "turn", waiting_id, revision, payload);
            Ok(true)
        })?;
        if transitioned {
            // 대기 커밋 뒤에 이긴 종료 전이를 낡은 옛 형식 projection이 덮어쓰지 않도록 최신 정식 스냅샷에서 고친다.
            repair_canonical_projections(ctx, session_id)?;
            state = read_session_state(ctx, session_id)?;
        }
    }
    let refreshed = with_session_transaction(ctx.paths, session_id, |tx| Ok(tx.clone()))?;
    let active_turn = refreshed["canonical"]["turns"].as_object().and_then(|t| t.values().find(|t| is_active(status_of(t))));
    let waiting_id = state.as_ref().filter(|s| s["state"] == "needs_user_input").map(|s| s["current_turn_id"].clone());
    let waiting_turn = waiting_id.as_ref().and_then(Value::as_str).and_then(|id| refreshed["canonical"]["turns"].get(id));
    let runtime_turn_id = waiting_turn.and_then(|t| t["delivery"]["runtime_turn_id"].as_str()).filter(|r| !r.is_empty());
    let waiting_token = match (&state, waiting_turn, runtime_turn_id) {
        (Some(s), Some(turn), Some(runtime_turn_id))
            if s["schema_version"] == 1
                && s["live"] == true
                && s["source"] == "agent_session_event"
                && has_exact_writer_identity(Some(s), verifier_of(&refreshed))
                && s["state"] == "needs_user_input"
                && waiting_id.as_ref() == Some(&s["current_turn_id"])
                && s["session_id"].as_str() == Some(session_id)
                && s["updated_at"].as_str().is_some_and(|u| parse_iso_ms(u).is_some())
                && status_of(turn) == "waiting_for_answer"
                && has_accepted_receipt(turn) =>
        {
            Some(json!({
                "session_id": session_id,
                "coordinator_turn_id": turn["turn_id"],
                "runtime_turn_id": runtime_turn_id,
                "transaction_revision": refreshed["revision"],
                "sidecar_schema_version": 1,
                "sidecar_session_id": s["session_id"],
                "sidecar_observed_at": s["updated_at"],
                "accepted_delivery": true,
            }))
        }
        _ => None,
    };
    Ok(Runtime {
        session_state: state,
        terminal: matches!(refreshed["canonical"]["desired_session_state"].as_str(), Some("completed" | "errored")),
        active_turn_id: active_turn.and_then(|t| str_of(t, "turn_id").map(String::from)),
        waiting_token,
    })
}

/// 원본 `markTurnAcknowledgedFromRuntimeState`: 이미 확인된 턴이면 그대로. 아니면 쓰기 길이 따로라 거절한다.
fn acknowledge_from_runtime(ctx: &Ctx, turn: &Value) -> Result<Value, Failure> {
    if turn["delivery"]["prompt_acknowledged"] == true && turn["delivery"]["state"] == "acknowledged" {
        return Ok(turn.clone());
    }
    Err(not_ported(ctx, "acknowledging a turn that was delivered without a runtime receipt"))
}

/// 원본 `reconcileRuntimeAcknowledgement`(`failOnTimeout`은 tmux 키 전달 턴에만 걸린다: 이 구현은 그 전달을 만들지 않는다).
pub fn reconcile_runtime_ack(ctx: &Ctx, turn: &Value, state: Option<&Value>) -> Result<Value, Failure> {
    if let Some(state) = state
        && has_accepted_receipt(turn)
        && state["source"] == "agent_session_event"
        && state["current_turn_id"] == turn["turn_id"]
        && matches!(state["state"].as_str(), Some("running" | "needs_user_input" | "completed" | "errored"))
    {
        // 원본 `onAcknowledged`: 이미 확인된 턴이어도 매번 확인 의도를 게시한다(승인 트랜잭션이라 로스터가 더러워진다).
        let acknowledged = acknowledge_from_runtime(ctx, turn)?;
        crate::turn_commit::publish_acknowledged_turn_intent(ctx, &acknowledged)?;
        return Ok(acknowledged);
    }
    if is_active(status_of(turn)) && turn["delivery"]["tmux_keys_sent"] == true && turn["delivery"]["prompt_acknowledged"] != true && turn["delivery"]["state"] == "tmux_keys_sent" {
        return Err(not_ported(ctx, "a tmux key delivery acknowledgement timeout"));
    }
    Ok(turn.clone())
}

//! `gjc_coordinator_submit_question_answer`. 원본 `server.ts` 10850-11450.
//! 답 요청 장부(WAL `requests.answers`)로 한 번만 보내고(claimed → remote_started → completed/rejected/uncertain),
//! 원격 호출 직전에 Q12와 정식 상태를 다시 증명해 불확실하면 보내지 않는다.

use serde_json::{Value, json};

use crate::errors::{Failure, public_error};
use crate::gate_codec::{answer_binding_matches, translate_coordinator_ask_answer, validate_coordinator_ask_answer};
use crate::idempotency::with_tool_idempotency_nonterminal;
use crate::journal::now_iso;
use crate::projection::*;
use crate::public::{canonical_json, canonical_object, sha256_hex};
use crate::questions::{reconcile_questions, runtime_provenance_token};
use crate::reconcile::reconcile_session_runtime;
use crate::session_call::{control_session, read_complete_q12};
use crate::sidecar_verify::has_exact_writer_identity;
use crate::turns::*;
use crate::txn::{with_admitted_session_transaction, with_session_transaction};
use crate::wal::*;

pub const TOOL: &str = "gjc_coordinator_submit_question_answer";

fn fail(code: &str, message: &str) -> Value {
    json!({"ok": false, "error": {"code": code, "message": message}})
}

fn rejected(session_id: &str, turn_id: &str, question_id: &str, message: &str) -> Value {
    json!({"ok": false, "schema_version": 1, "session_id": session_id, "turn_id": turn_id, "question_id": question_id, "error": {"code": "validation_rejected", "message": message}, "question_status": "pending"})
}

fn canon(value: &Value) -> String {
    canonical_json(Some(value))
}

/// 원본 `isRouterRequestAmbiguous` 또는 발송 전 승인 상실 응답: 봉인하지 않는다.
fn nonterminal(response: &Value) -> bool {
    response["ok"] == false
        && (response.pointer("/error/code") == Some(&json!("ambiguous"))
            || (response.pointer("/error/code") == Some(&json!("terminal_uncertain")) && response.pointer("/error/message") == Some(&json!("Turn became non-answerable before answer dispatch."))))
}

/// 원본 `sdkResultPayload`.
fn result_payload(result: &Value) -> Option<&Value> {
    let object = result.as_object()?;
    if !["ok", "result", "error"].iter().any(|k| object.contains_key(*k)) {
        return Some(result);
    }
    if object.get("ok") != Some(&json!(true)) || !object.contains_key("result") || object.contains_key("error") {
        return None;
    }
    object.get("result").filter(|r| r.is_object())
}

pub fn submit_question_answer(ctx: &Ctx, args: &Value) -> Result<Value, Failure> {
    let key = crate::lifecycle::required_idempotency_key(args)?;
    let session_id = safe_session_id(args.get("session_id"))?;
    let turn_id = match args.get("turn_id") {
        Some(Value::String(id)) if crate::reports::valid_turn_id(id) => id.clone(),
        _ => return Err(Failure::message("invalid_turn_id")),
    };
    let question_id = args.get("question_id").and_then(Value::as_str).unwrap_or("").to_string();
    let binding = args.get("answer_binding").and_then(Value::as_str).unwrap_or("").to_string();
    let (session_v, turn_v, question_v, binding_v) = (json!(session_id), json!(turn_id), json!(question_id), json!(binding));
    let answer = args.get("answer");
    let canonical = canonical_object(
        [("session_id", Some(&session_v)), ("turn_id", Some(&turn_v)), ("question_id", Some(&question_v)), ("answer_binding", Some(&binding_v)), ("answer", answer), ("allow_mutation", Some(&json!(true)))].into_iter(),
    );
    with_tool_idempotency_nonterminal(&ctx.paths.projections, ctx.host_id, TOOL, &key, &canonical, &nonterminal, || run(ctx, &key, &session_id, &turn_id, &question_id, &binding, answer))
}

fn run(ctx: &Ctx, key: &str, session_id: &str, turn_id: &str, question_id: &str, binding: &str, answer: Option<&Value>) -> Result<Value, Failure> {
    let key_digest = sha256_hex(key);
    let request_digest = {
        let (s, t, q, b) = (json!(session_id), json!(turn_id), json!(question_id), json!(binding));
        sha256_hex(&canonical_object([("session_id", Some(&s)), ("turn_id", Some(&t)), ("question_id", Some(&q)), ("answer_binding", Some(&b)), ("answer", answer)].into_iter()))
    };
    ensure_question_transaction(ctx, session_id)?;
    if let Some(replay) = replay_of(ctx, session_id, turn_id, question_id, &key_digest, &request_digest)? {
        return Ok(replay);
    }
    let admission = reconcile_session_runtime(ctx, session_id, None)?;
    let token = admission.waiting_token.clone();
    let agent_runtime_required = admission.session_state.as_ref().is_some_and(|s| s["source"] == "agent_session_event" && s["live"] == true);
    if admission.session_state.as_ref().is_some_and(|s| s["state"] == "needs_user_input") && token.is_none() {
        return Ok(fail("terminal_uncertain", "Runtime waiting provenance is not admitted."));
    }
    if reconcile_questions(ctx, session_id, None)?.reconciliation["complete"] != true {
        return Ok(fail("terminal_uncertain", "Workflow gate snapshot is incomplete."));
    }
    let claim = claim_answer(ctx, session_id, turn_id, question_id, binding, answer, &key_digest, &request_digest, token.as_ref())?;
    let claimed = match claim {
        Claim::Response(response) => return Ok(response),
        Claim::Go(claimed) => claimed,
    };
    // 원격 호출 직전: 요청을 remote_started로 올린다.
    with_admitted_session_transaction(ctx.paths, session_id, |tx| {
        let guarded = &tx["canonical"]["questions"][question_id];
        let request = &tx["requests"]["answers"][&key_digest];
        if request.is_null()
            || request["claim_fence_epoch"].as_i64() != Some(claimed.fence)
            || guarded.is_null()
            || guarded["status"] != "resolving"
            || guarded["claim_fence_epoch"].as_i64() != Some(claimed.fence)
            || !tx["canonical"]["turns"][turn_id]["terminal_fence"].is_null()
        {
            return Err(Failure::message("terminal_uncertain"));
        }
        let request = &mut tx["requests"]["answers"][&key_digest];
        if request["phase"] == "claimed" {
            request["phase"] = json!("remote_started");
        }
        if request["phase"] != "remote_started" && request["phase"] != "accepted" {
            return Err(Failure::message("terminal_uncertain"));
        }
        request["updated_at"] = json!(now_iso());
        Ok(())
    })?;
    if !dispatch_admitted(ctx, session_id, turn_id, question_id, &claimed, agent_runtime_required)? {
        // 원격 호출은 아직 없었다. 이 바깥 요청이 재시도 가능하도록 발송 점유를 되돌린다.
        with_admitted_session_transaction(ctx.paths, session_id, |tx| {
            let owned = tx["requests"]["answers"][&key_digest]["claim_fence_epoch"].as_i64() == Some(claimed.fence)
                && tx["requests"]["answers"][&key_digest]["phase"] == "remote_started"
                && tx["canonical"]["questions"][question_id]["status"] == "resolving"
                && tx["canonical"]["questions"][question_id]["claim_fence_epoch"].as_i64() == Some(claimed.fence);
            if owned {
                let at = now_iso();
                let question = &mut tx["canonical"]["questions"][question_id];
                question["status"] = json!("pending");
                question["claim_fence_epoch"] = Value::Null;
                question["answer_request_id"] = Value::Null;
                question["updated_at"] = json!(at);
                if let Some(h) = question["history"].as_array_mut() {
                    h.push(json!({"at": at, "status": "pending", "reason": "dispatch_admission_lost"}));
                }
                map_mut(&mut tx["requests"], "answers").shift_remove(&key_digest);
            }
            Ok(())
        })?;
        return Ok(fail("terminal_uncertain", "Turn became non-answerable before answer dispatch."));
    }
    match send_answer(ctx, session_id, turn_id, question_id, &key_digest, &claimed) {
        Ok(response) => Ok(response),
        Err(error) => {
            with_admitted_session_transaction(ctx.paths, session_id, |tx| {
                let at = now_iso();
                let resolving = tx["canonical"]["questions"][question_id]["status"] == "resolving" && tx["canonical"]["questions"][question_id]["claim_fence_epoch"].as_i64() == Some(claimed.fence);
                if resolving {
                    let question = &mut tx["canonical"]["questions"][question_id];
                    question["status"] = json!("uncertain");
                    question["updated_at"] = json!(at);
                    if let Some(h) = question["history"].as_array_mut() {
                        h.push(json!({"at": at, "status": "uncertain", "reason": "terminal_uncertain"}));
                    }
                }
                if !tx["requests"]["answers"][&key_digest].is_null() && !tx["canonical"]["questions"][question_id].is_null() {
                    let at = tx["canonical"]["questions"][question_id]["updated_at"].clone();
                    let request = &mut tx["requests"]["answers"][&key_digest];
                    request["phase"] = json!("uncertain");
                    request["error_code"] = json!("terminal_uncertain");
                    request["updated_at"] = at;
                }
                Ok(())
            })?;
            Ok(public_error(&error))
        }
    }
}

/// 같은 키의 이전 요청 결과를 되돌린다(없으면 `None`).
fn replay_of(ctx: &Ctx, session_id: &str, turn_id: &str, question_id: &str, key_digest: &str, request_digest: &str) -> Result<Option<Value>, Failure> {
    with_session_transaction(ctx.paths, session_id, |tx| {
        let request = &tx["requests"]["answers"][key_digest];
        if request.is_null() {
            return Ok(None);
        }
        if request["request_digest"] != request_digest {
            return Ok(Some(fail("idempotency_conflict", "Idempotency key was reused with a different answer request.")));
        }
        if request["phase"] == "completed" && request["safe_receipt"].is_object() {
            let receipt = &request["safe_receipt"];
            let consistent = receipt["answer_hash"] == request["answer_hash"]
                && receipt["answer_binding_sha256"] == request["answer_binding_sha256"]
                && receipt["authority_id"] == request["authority_id"]
                && receipt["turn_id"] == request["turn_id"]
                && receipt["endpoint_incarnation"] == request["endpoint_incarnation"]
                && receipt["claim_fence_epoch"] == request["claim_fence_epoch"];
            if !consistent {
                return Ok(Some(fail("terminal_uncertain", "The stored answer receipt is incomplete.")));
            }
            return Ok(Some(json!({
                "ok": true, "schema_version": 1, "session_id": session_id, "turn_id": turn_id, "question_id": question_id,
                "operation": "workflow.gate_answer", "status": receipt["status"], "replayed": true, "resolved_at": receipt["resolved_at"],
            })));
        }
        if request["phase"] == "uncertain" {
            return Ok(Some(fail("terminal_uncertain", "The previous answer outcome is uncertain.")));
        }
        if request["phase"] == "rejected" && request["safe_receipt"].is_object() {
            return Ok(Some(rejected(session_id, turn_id, question_id, "Answer was rejected by the workflow gate.")));
        }
        Ok(None)
    })
}

struct Claimed {
    fence: i64,
    gate_id: String,
    request_id: String,
    translated: Value,
    session: Value,
    live_in_flight_answer: bool,
}

enum Claim {
    Response(Value),
    Go(Claimed),
}

fn runtime_state_owned(live: Option<&Value>, session_id: &str, turn_id: &str, state: &str, verifier: &Value) -> bool {
    live.is_some_and(|l| {
        l["schema_version"] == 1
            && l["session_id"] == json!(session_id)
            && l["source"] == "agent_session_event"
            && l["live"] == true
            && l["state"] == state
            && l["current_turn_id"].as_str() == Some(turn_id)
            && l["updated_at"].as_str().is_some_and(|u| parse_iso_ms(u).is_some())
            && has_exact_writer_identity(Some(l), verifier)
    })
}

/// 원본 승인 클로저(10918-11160): 질문·게이트·턴·런타임이 같은 소유를 가리키는지 증명하고 점유를 만든다.
#[allow(clippy::too_many_arguments)]
fn claim_answer(ctx: &Ctx, session_id: &str, turn_id: &str, question_id: &str, binding: &str, answer: Option<&Value>, key_digest: &str, request_digest: &str, token: Option<&Value>) -> Result<Claim, Failure> {
    with_admitted_session_transaction(ctx.paths, session_id, |tx| {
        let live_state = read_session_state(ctx, session_id)?;
        let question = tx["canonical"]["questions"].get(question_id).filter(|q| q.is_object()).cloned();
        let Some(question) = question else { return Ok(Claim::Response(fail("not_found", "Question was not found."))) };
        let incarnation = tx["canonical"]["session"]["broker"]["endpoint_incarnation"].clone();
        if question["session_id"] != json!(session_id) || question["turn_id"] != json!(turn_id) || question["endpoint_incarnation"] != incarnation {
            return Ok(Claim::Response(fail("ownership_mismatch", "Question ownership does not match this answer.")));
        }
        let existing = tx["requests"]["answers"].get(key_digest).filter(|r| r.is_object()).cloned();
        let recovering = existing.as_ref().is_some_and(|r| {
            matches!(r["phase"].as_str(), Some("remote_started" | "accepted"))
                && r["request_digest"] == request_digest
                && r["question_id"] == question["question_id"]
                && r["authority_id"] == question["authority_id"]
                && r["turn_id"] == question["turn_id"]
                && r["endpoint_incarnation"] == question["endpoint_incarnation"]
                && r["answer_binding_sha256"] == question["binding_sha256"]
                && r["claim_fence_epoch"] == question["claim_fence_epoch"]
                && question["answer_request_id"] == r["request_id"]
        });
        if question["status"] == "answered" && !recovering {
            return Ok(Claim::Response(fail("idempotency_conflict", "Question has already been answered by a different request.")));
        }
        if question["status"] != "pending" && !recovering {
            return Ok(Claim::Response(fail("resource_gone", "Question is no longer answerable.")));
        }
        if !answer_binding_matches(binding, question["binding_plaintext"].as_str().unwrap_or("")) {
            return Ok(Claim::Response(fail("ownership_mismatch", "Question binding does not match.")));
        }
        let Some(valid) = answer.and_then(|a| validate_coordinator_ask_answer(&question["codec"], a)) else {
            return Ok(Claim::Response(rejected(session_id, turn_id, question_id, "Answer does not match the question schema.")));
        };
        let turn = crate::turn_read::read_turn_record(ctx, Some(&json!(turn_id)))?;
        let canonical_turn = tx["canonical"]["turns"].get(turn_id).filter(|t| t.is_object()).cloned();
        let authority = tx["canonical"]["gate_authorities"].get(question["authority_id"].as_str().unwrap_or("")).filter(|a| a.is_object()).cloned();
        let observation_valid = authority.as_ref().is_some_and(|a| a["observation"]["kind"] == "valid");
        let runtime_turn_id = if observation_valid { authority.as_ref().map_or(Value::Null, |a| a["observation"]["first_provenance"]["runtime_turn_id"].clone()) } else { Value::Null };
        let verifier = tx["canonical"]["session"]["broker"]["sidecar_verifier"].clone();
        let in_flight_owned = canonical_turn.as_ref().zip(authority.as_ref()).is_some_and(|(t, a)| {
            runtime_state_owned(live_state.as_ref(), session_id, turn_id, "running", &verifier)
                && is_active(status_of(t))
                && has_accepted_receipt(t)
                && a["outcome"]["state"] == "pending"
                && a["outcome"]["turn_id"] == json!(turn_id)
                && a["observation"]["kind"] == "valid"
                && runtime_turn_id == t["delivery"]["runtime_turn_id"]
        });
        let agent_live = live_state.as_ref().is_some_and(|l| l["source"] == "agent_session_event");
        let live_waiting_owned = !agent_live || live_state.as_ref().is_some_and(|l| l["live"] == true && ((l["state"] == "needs_user_input" && l["current_turn_id"].as_str() == Some(turn_id)) || in_flight_owned));
        let provenance_matches = token.is_none_or(|tk| {
            canonical_turn.as_ref().is_some_and(|t| t["runtime_provenance"].is_object())
                && tx["revision"].as_i64().unwrap_or(0) >= tk["transaction_revision"].as_i64().unwrap_or(0)
                && canon(&authority.as_ref().filter(|_| observation_valid).map_or(Value::Null, |a| a["observation"]["first_provenance"].clone())) == canon(&canonical_turn.as_ref().map_or(Value::Null, |t| t["runtime_provenance"].clone()))
        });
        let token_mismatch = token.is_some_and(|tk| {
            let Some(a) = authority.as_ref() else { return true };
            let first = &a["observation"]["first_provenance"];
            let expected = json!({
                "namespace_id": if tk["session_id"] == json!(session_id) { json!(ctx.config.namespace.identity) } else { json!("") },
                "session_id": tk["session_id"], "endpoint_incarnation": incarnation, "coordinator_turn_id": tk["coordinator_turn_id"], "runtime_turn_id": tk["runtime_turn_id"],
                "gate_created_at": first["gate_created_at"], "schema_hash": first["schema_hash"], "stage": first["stage"], "kind": first["kind"],
            });
            canon(&canonical_turn.as_ref().map_or(Value::Null, |t| t["runtime_provenance"].clone())) != canon(&expected)
        });
        let live_agent_not_waiting = live_state.as_ref().is_some_and(|l| l["source"] == "agent_session_event" && l["live"] == true) && canonical_turn.as_ref().is_none_or(|t| status_of(t) != "waiting_for_answer") && !in_flight_owned;
        let blocked = !live_waiting_owned
            || live_agent_not_waiting
            || authority.is_none()
            || !observation_valid
            || canonical_turn.is_none()
            || !provenance_matches
            || token_mismatch
            || turn.is_none()
            || canonical_turn.as_ref().is_some_and(|t| !t["terminal_fence"].is_null() || is_terminal(status_of(t)))
            || turn.as_ref().is_some_and(|t| is_terminal(status_of(t)) || t["delivery"]["runtime_turn_id"] != runtime_turn_id);
        if blocked {
            if recovering {
                let request = &mut tx["requests"]["answers"][key_digest];
                request["phase"] = json!("uncertain");
                request["error_code"] = json!("terminal_uncertain");
                request["updated_at"] = json!(now_iso());
            }
            return Ok(Claim::Response(if recovering { fail("terminal_uncertain", "The previous answer outcome is uncertain.") } else { fail("resource_gone", "Turn is no longer answerable.") }));
        }
        let translated = translate_coordinator_ask_answer(&question["codec"], &valid);
        let Some(session) = read_projection(&session_file(ctx.paths, session_id))?.filter(Value::is_object) else {
            return Ok(Claim::Response(fail("not_found", "Coordinator session was not found.")));
        };
        let gate_id = authority.as_ref().and_then(|a| a["authority"]["gate_id"].as_str()).unwrap_or("").to_string();
        if let (true, Some(existing)) = (recovering, existing.as_ref()) {
            return Ok(Claim::Go(Claimed {
                fence: existing["claim_fence_epoch"].as_i64().unwrap_or(0),
                gate_id,
                request_id: existing["sdk_idempotency_key"].as_str().unwrap_or("").to_string(),
                translated,
                session,
                live_in_flight_answer: in_flight_owned,
            }));
        }
        let request_id = format!("c07:{}", sha256_hex(&format!("coordinator-question-v1{}{key_digest}{request_digest}", question["authority_id"].as_str().unwrap_or(""))));
        let fence = tx["revision"].as_i64().unwrap_or(0) + 1;
        let at = now_iso();
        let q = &mut tx["canonical"]["questions"][question_id];
        q["status"] = json!("resolving");
        q["claim_fence_epoch"] = json!(fence);
        q["answer_request_id"] = json!(request_id);
        q["updated_at"] = json!(at);
        let answer_hash = sha256_hex(&canonical_json(answer));
        map_mut(&mut tx["requests"], "answers").insert(
            key_digest.to_string(),
            json!({
                "request_id": request_id, "key_digest": key_digest, "request_digest": request_digest, "answer_hash": answer_hash,
                "answer_binding_sha256": question["binding_sha256"], "authority_id": question["authority_id"], "question_id": question["question_id"],
                "turn_id": question["turn_id"], "endpoint_incarnation": question["endpoint_incarnation"], "sdk_idempotency_key": request_id,
                "claim_fence_epoch": fence, "phase": "claimed", "created_at": at, "updated_at": at,
            }),
        );
        Ok(Claim::Go(Claimed { fence, gate_id, request_id, translated, session, live_in_flight_answer: in_flight_owned }))
    })
}

/// 원격 호출 직전의 마지막 증명(11190-11290). 거짓이면 보내지 않는다.
fn dispatch_admitted(ctx: &Ctx, session_id: &str, turn_id: &str, question_id: &str, claimed: &Claimed, agent_runtime_required: bool) -> Result<bool, Failure> {
    let latest = reconcile_session_runtime(ctx, session_id, None)?;
    let latest_questions = reconcile_questions(ctx, session_id, None)?;
    let latest_session = read_projection(&session_file(ctx.paths, session_id))?.filter(Value::is_object);
    let snapshot = latest_session.as_ref().map(|s| read_complete_q12(ctx, s));
    let fresh_gate = snapshot.as_ref().filter(|s| s.complete).and_then(|s| s.items.iter().find(|row| row["tag"] == "pending" && row["gate_id"].as_str() == Some(claimed.gate_id.as_str())).cloned());
    let proof = latest_questions.reconciliation["complete"] == true
        && snapshot.as_ref().is_some_and(|s| s.complete)
        && fresh_gate.as_ref().is_some_and(|gate| {
            with_session_transaction(ctx.paths, session_id, |tx| {
                let question = tx["canonical"]["questions"].get(question_id).filter(|q| q.is_object());
                let turn = tx["canonical"]["turns"].get(turn_id).filter(|t| t.is_object());
                let authority = question.and_then(|q| tx["canonical"]["gate_authorities"].get(q["authority_id"].as_str().unwrap_or("")));
                let (Some(question), Some(turn), Some(authority)) = (question, turn, authority.filter(|a| a.is_object())) else { return Ok(false) };
                let fresh = runtime_provenance_token(ctx, session_id, &tx["canonical"]["session"]["broker"]["endpoint_incarnation"], str_of(turn, "turn_id"), gate);
                Ok(question["session_id"] == json!(session_id)
                    && question["turn_id"] == json!(turn_id)
                    && matches!(question["status"].as_str(), Some("pending" | "resolving"))
                    && is_active(status_of(turn))
                    && has_accepted_receipt(turn)
                    && gate["gate_id"] == authority["authority"]["gate_id"]
                    && gate["runtime_turn_id"] == turn["delivery"]["runtime_turn_id"]
                    && authority["outcome"]["state"] == "pending"
                    && authority["outcome"]["turn_id"] == json!(turn_id)
                    && authority["outcome"]["question_id"] == json!(question_id)
                    && authority["observation"]["kind"] == "valid"
                    && turn["runtime_provenance"].is_object()
                    && canon(&authority["observation"]["first_provenance"]) == canon(&fresh)
                    && canon(&turn["runtime_provenance"]) == canon(&fresh)
                    && turn["terminal_fence"].is_null())
            })
            .unwrap_or(false)
        });
    let in_flight_ask = !latest.terminal
        && latest.active_turn_id.as_deref() == Some(turn_id)
        && proof
        && with_session_transaction(ctx.paths, session_id, |tx| {
            let runtime = read_session_state(ctx, session_id)?;
            let question = tx["canonical"]["questions"].get(question_id).filter(|q| q.is_object());
            let turn = tx["canonical"]["turns"].get(turn_id).filter(|t| t.is_object());
            let authority = question.and_then(|q| tx["canonical"]["gate_authorities"].get(q["authority_id"].as_str().unwrap_or(""))).filter(|a| a.is_object());
            let authority_runtime = authority.filter(|a| a["observation"]["kind"] == "valid").map_or(Value::Null, |a| a["observation"]["first_provenance"]["runtime_turn_id"].clone());
            let verifier = &tx["canonical"]["session"]["broker"]["sidecar_verifier"];
            Ok(runtime_state_owned(runtime.as_ref(), session_id, turn_id, "running", verifier)
                && turn.is_some_and(|t| is_active(status_of(t)) && has_accepted_receipt(t) && t["delivery"]["runtime_turn_id"] == authority_runtime && t["runtime_provenance"] == authority.map_or(Value::Null, |a| a["observation"]["first_provenance"].clone()) && t["terminal_fence"].is_null())
                && question.is_some_and(|q| matches!(q["status"].as_str(), Some("pending" | "resolving")))
                && authority.is_some_and(|a| a["outcome"]["state"] == "pending" && a["outcome"]["turn_id"] == json!(turn_id) && a["observation"]["kind"] == "valid"))
        })
        .unwrap_or(false);
    let runtime_admitted = !agent_runtime_required
        || latest.session_state.as_ref().is_some_and(|s| {
            s["source"] == "agent_session_event"
                && s["live"] == true
                && s["current_turn_id"].as_str() == Some(turn_id)
                && ((claimed.live_in_flight_answer && s["state"] == "running" && in_flight_ask)
                    || (!claimed.live_in_flight_answer && s["state"] == "needs_user_input" && latest.waiting_token.as_ref().is_some_and(|t| t["coordinator_turn_id"].as_str() == Some(turn_id)) && proof))
        });
    Ok(!latest.terminal && proof && runtime_admitted)
}

/// 원격 호출과 결과 기록(11300-11420).
fn send_answer(ctx: &Ctx, session_id: &str, turn_id: &str, question_id: &str, key_digest: &str, claimed: &Claimed) -> Result<Value, Failure> {
    let result = control_session(ctx, &claimed.session, "workflow.gate_answer", json!({"id": claimed.gate_id, "response": claimed.translated, "expectedSessionId": session_id}), &claimed.request_id)?;
    let resolution = result_payload(&result);
    let status = resolution.and_then(|r| r["status"].as_str());
    if status == Some("rejected") {
        with_admitted_session_transaction(ctx.paths, session_id, |tx| {
            let at = now_iso();
            let mine = tx["canonical"]["questions"][question_id]["status"] == "resolving" && tx["canonical"]["questions"][question_id]["claim_fence_epoch"].as_i64() == Some(claimed.fence);
            let has_question = tx["canonical"]["questions"].get(question_id).is_some_and(Value::is_object);
            if mine {
                let q = &mut tx["canonical"]["questions"][question_id];
                q["status"] = json!("pending");
                q["claim_fence_epoch"] = Value::Null;
                q["answer_request_id"] = Value::Null;
                q["updated_at"] = json!(at);
                if let Some(h) = q["history"].as_array_mut() {
                    h.push(json!({"at": at, "status": "pending", "reason": "validation_rejected"}));
                }
            }
            if has_question && tx["requests"]["answers"][key_digest].is_object() {
                let updated = tx["canonical"]["questions"][question_id]["updated_at"].clone();
                let request = &mut tx["requests"]["answers"][key_digest];
                request["phase"] = json!("rejected");
                request["safe_receipt"] = json!({
                    "status": "rejected", "answer_hash": request["answer_hash"], "answer_binding_sha256": request["answer_binding_sha256"], "authority_id": request["authority_id"],
                    "turn_id": request["turn_id"], "endpoint_incarnation": request["endpoint_incarnation"], "claim_fence_epoch": request["claim_fence_epoch"], "resolved_at": updated,
                });
                request["updated_at"] = updated;
            }
            Ok(())
        })?;
        return Ok(rejected(session_id, turn_id, question_id, "Answer was rejected by the workflow gate."));
    }
    if status != Some("accepted") {
        return Err(Failure::coded("terminal_uncertain", "Workflow gate answer was not accepted."));
    }
    // 게이트 시각은 원격 메타데이터다. 보존 기한은 이 쪽 저장 시각에서 센다.
    let persisted_at = now_iso();
    let resolved_at = resolution.and_then(|r| r["resolved_at"].as_str()).filter(|t| parse_iso_ms(t).is_some()).map_or_else(|| persisted_at.clone(), String::from);
    with_admitted_session_transaction(ctx.paths, session_id, |tx| {
        if tx["canonical"]["questions"][question_id]["claim_fence_epoch"].as_i64() != Some(claimed.fence) {
            return Err(Failure::message("terminal_uncertain"));
        }
        let q = &mut tx["canonical"]["questions"][question_id];
        q["status"] = json!("answered");
        q["answered_at"] = json!(persisted_at);
        q["updated_at"] = json!(persisted_at);
        if let Some(h) = q["history"].as_array_mut() {
            h.push(json!({"at": persisted_at, "status": "answered", "reason": null}));
        }
        let authority_id = q["authority_id"].as_str().unwrap_or("").to_string();
        if tx["canonical"]["gate_authorities"][authority_id.as_str()].is_object() {
            tx["canonical"]["gate_authorities"][authority_id.as_str()]["outcome"] = json!({"state": "answered", "turn_id": turn_id, "question_id": question_id});
        }
        if !tx["requests"]["answers"][key_digest].is_object() {
            return Err(Failure::message("terminal_uncertain"));
        }
        let request = &mut tx["requests"]["answers"][key_digest];
        request["safe_receipt"] = json!({
            "status": "accepted", "answer_hash": request["answer_hash"], "answer_binding_sha256": request["answer_binding_sha256"], "authority_id": request["authority_id"],
            "turn_id": request["turn_id"], "endpoint_incarnation": request["endpoint_incarnation"], "claim_fence_epoch": request["claim_fence_epoch"], "resolved_at": resolved_at,
        });
        request["phase"] = json!("completed");
        request["updated_at"] = json!(persisted_at);
        Ok(())
    })?;
    Ok(json!({"ok": true, "schema_version": 1, "session_id": session_id, "turn_id": turn_id, "question_id": question_id, "operation": "workflow.gate_answer", "status": "accepted", "replayed": false, "resolved_at": resolved_at}))
}

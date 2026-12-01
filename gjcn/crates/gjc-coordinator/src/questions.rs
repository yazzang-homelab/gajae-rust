//! 질문 재조정과 공개 질문. 원본 `server.ts` `publicQuestions`(4466)·`reconcileQuestions`(4504-5025)·`runtimeProvenanceToken`(4377).
//! Q12(워크플로 게이트 조회) 스냅샷의 대기 게이트를 정식 WAL의 `gate_authorities`·`questions`로 옮기고 `question.opened` 사건을 낸다.

use std::time::Instant;

use serde_json::{Value, json};

use crate::creation::deterministic_outbox_id;
use crate::errors::Failure;
use crate::gate_codec::{ProjectedQuestion, create_answer_binding, decode_ask_gate, project_ask_gate_question};
use crate::journal::{EventInput, append_event, now_iso};
use crate::projection::*;
use crate::public::{canonical_json, sha256_hex};
use crate::reconcile::reconcile_session_runtime;
use crate::session_call::read_complete_q12;
use crate::sidecar_verify::has_exact_writer_identity;
use crate::turns::*;
use crate::txn::{with_admitted_session_transaction, with_session_transaction};
use crate::wal::*;

/// 원본 `ListQuestionsSuccessV1` 중 재조정이 정하는 부분(`questions`는 공개 질문 목록).
pub struct Reconciled {
    pub questions: Vec<Value>,
    pub diagnostics: Vec<Value>,
    pub reconciliation: Value,
}

fn reconciliation(observed_at: &str, attempted: bool, complete: bool, revision: Option<&str>, reason: Option<&str>) -> Value {
    json!({"attempted": attempted, "complete": complete, "revision": revision, "observed_at": observed_at, "reason": reason})
}

/// 원본 `publicQuestions(transaction, status)`.
pub fn public_questions(tx: &Value, status: Option<&str>) -> Vec<Value> {
    tx["canonical"]["questions"]
        .as_object()
        .into_iter()
        .flat_map(|q| q.values())
        .filter(|q| match status {
            None | Some("") => true,
            Some(s) => q["status"] == s || (s == "open" && q["status"] == "pending"),
        })
        .map(|question| {
            let status = if question["status"] == "resolving" { "pending" } else { question["status"].as_str().unwrap_or("") };
            let reason = question["history"].as_array().and_then(|h| h.last()).map_or(Value::Null, |h| h["reason"].clone());
            let binding = question["binding_plaintext"].as_str().filter(|_| question["status"] == "pending");
            project_ask_gate_question(&ProjectedQuestion { question, status, reason, answer_binding: binding })
        })
        .collect()
}

fn read_public(ctx: &Ctx, session_id: &str) -> Result<Vec<Value>, Failure> {
    with_session_transaction(ctx.paths, session_id, |tx| Ok(public_questions(tx, None)))
}

/// 원본 `runtimeProvenanceToken`.
pub fn runtime_provenance_token(ctx: &Ctx, session_id: &str, incarnation: &Value, coordinator_turn_id: Option<&str>, gate: &Value) -> Value {
    let mut token = serde_json::Map::new();
    token.insert("namespace_id".into(), json!(ctx.config.namespace.identity));
    token.insert("session_id".into(), json!(session_id));
    token.insert("endpoint_incarnation".into(), incarnation.clone());
    token.insert("coordinator_turn_id".into(), json!(coordinator_turn_id.unwrap_or("")));
    token.insert("runtime_turn_id".into(), gate.get("runtime_turn_id").filter(|r| !r.is_null() && *r != "").cloned().unwrap_or_else(|| json!("")));
    for key in ["created_at", "schema_hash", "stage", "kind"] {
        if let Some(v) = gate.get(key) {
            token.insert(if key == "created_at" { "gate_created_at".into() } else { key.into() }, v.clone());
        }
    }
    Value::Object(token)
}

fn push_diagnostic(diagnostics: &mut Vec<Value>, session_id: &str, observed_at: &str, reason: &str, turn_id: Option<&str>, gate_id: Option<&str>) {
    if diagnostics.len() < 64 {
        diagnostics.push(json!({"schema_version": 1, "session_id": session_id, "turn_id": turn_id, "gate_id": gate_id, "reason": reason, "observed_at": observed_at}));
    }
}

/// 한 게이트 행 처리의 결과: 다음 행으로, 또는 Q12 결과를 받아들이지 않고 멈춘다.
enum Step {
    Next,
    Abort,
}

/// `reconcileQuestions`가 승인 클로저 안에서 읽고 쓰는 가변 상태.
#[derive(Default)]
struct Pass {
    opened: Vec<(String, String, String)>,
    pending_gate_count: usize,
    q12_admitted: bool,
    live_in_flight_ask_admitted: bool,
    live_in_flight_candidate: bool,
}

/// 원본 `reconcileQuestions`. `deadline`은 원본 `absoluteDeadline`.
pub fn reconcile_questions(ctx: &Ctx, session_id: &str, deadline: Option<Instant>) -> Result<Reconciled, Failure> {
    let observed_at = now_iso();
    let mut diagnostics: Vec<Value> = Vec::new();
    let outcome = reconcile_inner(ctx, session_id, deadline, &observed_at, &mut diagnostics);
    match outcome {
        Err(Failure::Message(m)) if m == "state_corrupt" || m == "resource_gone" || m == "not_ported" => Err(Failure::Message(m)),
        Err(_) => {
            push_diagnostic(&mut diagnostics, session_id, &observed_at, "query_unavailable", None, None);
            ensure_question_transaction(ctx, session_id)?;
            Ok(Reconciled { questions: read_public(ctx, session_id)?, diagnostics, reconciliation: reconciliation(&observed_at, true, false, None, Some("query_unavailable")) })
        }
        Ok(done) => Ok(Reconciled { diagnostics, ..done }),
    }
}

fn reconcile_inner(ctx: &Ctx, session_id: &str, deadline: Option<Instant>, observed_at: &str, diagnostics: &mut Vec<Value>) -> Result<Reconciled, Failure> {
    let done = |questions: Vec<Value>, reconciliation: Value| Reconciled { questions, diagnostics: Vec::new(), reconciliation };
    ensure_question_transaction(ctx, session_id)?;
    if deadline.is_some_and(|d| Instant::now() >= d) {
        push_diagnostic(diagnostics, session_id, observed_at, "query_unavailable", None, None);
        return Ok(done(read_public(ctx, session_id)?, reconciliation(observed_at, false, false, None, Some("query_unavailable"))));
    }
    let admission = reconcile_session_runtime(ctx, session_id, deadline)?;
    let admission_token = admission.waiting_token.clone();
    let sidecar_waiting = admission.session_state.as_ref().is_some_and(|s| s["source"] == "agent_session_event" && s["live"] == true && s["state"] == "needs_user_input");
    if sidecar_waiting && admission_token.is_none() {
        return Ok(done(vec![], reconciliation(observed_at, false, false, None, Some("terminal_uncertain"))));
    }
    if admission.terminal {
        return Ok(done(read_public(ctx, session_id)?, reconciliation(observed_at, false, true, None, None)));
    }
    let Some(session) = read_projection(&session_file(ctx.paths, session_id))?.filter(Value::is_object) else { return Err(Failure::message("resource_gone")) };
    let snapshot = read_complete_q12(ctx, &session);
    if !snapshot.complete {
        let reason = snapshot.reason.unwrap_or("query_unavailable");
        push_diagnostic(diagnostics, session_id, observed_at, reason, None, None);
        return Ok(done(read_public(ctx, session_id)?, reconciliation(observed_at, true, false, snapshot.revision.as_deref(), Some(reason))));
    }
    let mut pass = Pass { q12_admitted: true, ..Pass::default() };
    with_admitted_session_transaction(ctx.paths, session_id, |tx| admit_gates(ctx, session_id, observed_at, &admission, admission_token.as_ref(), &snapshot.items, tx, &mut pass, diagnostics))?;
    // 완전한 빈 Q12 스냅샷은 인증·확인된 턴이 도는 중에도 대기 게이트가 없음을 증명한다. 비어 있지 않은 스냅샷은 승인된 ask가 있어야 한다.
    if !pass.q12_admitted || (pass.live_in_flight_candidate && pass.pending_gate_count > 0 && !pass.live_in_flight_ask_admitted) {
        return Ok(done(read_public(ctx, session_id)?, reconciliation(observed_at, false, false, snapshot.revision.as_deref(), Some("terminal_uncertain"))));
    }
    // Q12 커밋이 정식 권위다. 낡은 부분 턴을 쓰지 않도록 모든 옛 형식 projection을 같은 복구 잠금으로 다시 만든다.
    repair_canonical_projections(ctx, session_id)?;
    crate::delivery::export_retained_deliveries(ctx.paths)?;
    for (turn_id, question_id, event_id) in &pass.opened {
        append_event(
            &ctx.paths.projections,
            &EventInput {
                stable_id: Some(event_id.clone()),
                kind: "question.opened".into(),
                summary: "A coordinator question is awaiting an answer.".into(),
                session_id: Some(session_id.to_string()),
                turn_id: Some(turn_id.clone()),
                question_id: Some(question_id.clone()),
                ..EventInput::default()
            },
        )?;
    }
    Ok(done(read_public(ctx, session_id)?, reconciliation(observed_at, true, true, snapshot.revision.as_deref(), None)))
}

/// 승인 클로저의 앞부분: 지금 Q12 결과를 받아들여도 되는지 다시 확인한다.
#[allow(clippy::too_many_arguments)]
fn admit_gates(ctx: &Ctx, session_id: &str, observed_at: &str, admission: &crate::reconcile::Runtime, token: Option<&Value>, items: &[Value], tx: &mut Value, pass: &mut Pass, diagnostics: &mut Vec<Value>) -> Result<(), Failure> {
    let live_state = read_session_state(ctx, session_id)?;
    let verifier = tx["canonical"]["session"]["broker"]["sidecar_verifier"].clone();
    let turns = &tx["canonical"]["turns"];
    let waiting_turn = token.and_then(|t| t["coordinator_turn_id"].as_str()).and_then(|id| turns.get(id));
    let live_turn = admission.active_turn_id.as_deref().and_then(|id| turns.get(id));
    // Q12 조회는 이 트랜잭션 밖에서 돈다. 취소나 종료 재조정이 비어 있는 스냅샷을 건강한 실행으로 보이게 하지 않도록 관찰한 턴을 다시 확인한다.
    if admission.active_turn_id.is_some() && live_turn.is_none_or(|t| is_terminal(status_of(t))) {
        pass.q12_admitted = false;
        return Ok(());
    }
    // 헤드리스 ask는 런타임에 `needs_user_input` 표지가 생기기 전에 영속 Q12 게이트를 연다. 사이드카·활성 턴·수락된 런타임 영수증이 같은 턴을 가리킬 때만 받아들인다.
    pass.live_in_flight_candidate = live_state.as_ref().is_some_and(|l| {
        l["schema_version"] == 1
            && l["session_id"] == json!(session_id)
            && l["source"] == "agent_session_event"
            && l["live"] == true
            && l["state"] == "running"
            && !l["current_turn_id"].is_null()
            && l["updated_at"].as_str().is_some_and(|u| parse_iso_ms(u).is_some())
            && has_exact_writer_identity(Some(l), &verifier)
            && l["current_turn_id"].as_str() == admission.active_turn_id.as_deref()
            && live_turn.is_some_and(|t| is_active(status_of(t)) && has_accepted_receipt(t))
    });
    if let Some(token) = token {
        let revision = tx["revision"].as_i64().unwrap_or(0);
        let mismatch = match &live_state {
            None => true,
            Some(l) => {
                l["schema_version"] != token["sidecar_schema_version"]
                    || l["session_id"] != token["sidecar_session_id"]
                    || l["source"] != "agent_session_event"
                    || l["state"] != "needs_user_input"
                    || l["current_turn_id"] != token["coordinator_turn_id"]
                    || l["updated_at"] != token["sidecar_observed_at"]
                    || waiting_turn.is_none_or(|t| status_of(t) != "waiting_for_answer" || !has_accepted_receipt(t) || t["delivery"]["runtime_turn_id"] != token["runtime_turn_id"])
                    || !has_exact_writer_identity(Some(l), &verifier)
                    || token["transaction_revision"].as_i64().is_some_and(|r| revision < r)
            }
        };
        if mismatch {
            pass.q12_admitted = false;
            return Ok(());
        }
    }
    if let Some(l) = &live_state
        && l["source"] == "agent_session_event"
        && matches!(l["state"].as_str(), Some("completed" | "errored"))
        && !admission.terminal
    {
        pass.q12_admitted = false;
        return Ok(());
    }
    if let Some(l) = &live_state
        && l["source"] == "agent_session_event"
        && l["live"] == true
        && (l["state"] != "needs_user_input" || l["current_turn_id"].as_str() != admission.active_turn_id.as_deref())
        && !pass.live_in_flight_candidate
    {
        pass.q12_admitted = false;
        return Ok(());
    }
    let incarnation = tx["canonical"]["session"]["broker"]["endpoint_incarnation"].clone();
    let mut seen: Vec<String> = Vec::new();
    let mut by_runtime_turn: Vec<(String, Vec<String>)> = Vec::new();
    for turn in tx["canonical"]["turns"].as_object().into_iter().flat_map(|t| t.values()) {
        let Some(runtime_turn_id) = turn["delivery"]["runtime_turn_id"].as_str() else { continue };
        let id = str_of(turn, "turn_id").unwrap_or("").to_string();
        match by_runtime_turn.iter_mut().find(|(r, _)| r == runtime_turn_id) {
            Some((_, owners)) => owners.push(id),
            None => by_runtime_turn.push((runtime_turn_id.to_string(), vec![id])),
        }
    }
    for row in items {
        let Some(gate_id) = row.as_object().and_then(|r| r.get("gate_id")).and_then(Value::as_str) else {
            push_diagnostic(diagnostics, session_id, observed_at, "invalid_gate_row", None, None);
            continue;
        };
        // 수락·격리된 행은 완료·유실된 게이트를 설명하는 영속 진단일 뿐 질문이 아니고, 잘못된 행으로도 치지 않는다.
        if matches!(row["tag"].as_str(), Some("accepted" | "quarantined")) {
            continue;
        }
        if row["tag"] != "pending" {
            push_diagnostic(diagnostics, session_id, observed_at, "invalid_gate_row", None, None);
            continue;
        }
        pass.pending_gate_count += 1;
        let authority_id = sha256_hex(&format!("{}\0{session_id}\0{}\0{gate_id}", ctx.config.namespace.identity, incarnation.as_str().unwrap_or("")));
        seen.push(authority_id.clone());
        let existing = tx["canonical"]["gate_authorities"].get(&authority_id).cloned();
        let runtime_turn_id = row.get("runtime_turn_id").and_then(Value::as_str).filter(|r| !r.is_empty());
        let owners: Vec<String> = runtime_turn_id.and_then(|r| by_runtime_turn.iter().find(|(id, _)| id == r)).map(|(_, o)| o.clone()).unwrap_or_default();
        let mut authority = existing.clone().unwrap_or_else(|| {
            let observation = match runtime_turn_id {
                Some(_) => json!({"kind": "valid", "first_provenance": runtime_provenance_token(ctx, session_id, &incarnation, owners.first().map(String::as_str), row)}),
                None => json!({"kind": "malformed", "immutable_observation_digest": sha256_hex(&canonical_json(Some(row))), "malformed": "missing_runtime_turn"}),
            };
            json!({
                "authority": {"namespace_id": ctx.config.namespace.identity, "session_id": session_id, "endpoint_incarnation": incarnation, "gate_id": gate_id},
                "observation": observation,
                "outcome": {"state": "deferred_link", "first_seen_at": observed_at},
                "first_seen_at": observed_at,
                "updated_at": observed_at,
            })
        });
        let step = 'row: {
            let Some(runtime_turn_id) = runtime_turn_id else {
                authority["outcome"] = json!({"state": "stale", "reason": "missing_runtime_turn"});
                authority["updated_at"] = json!(observed_at);
                push_diagnostic(diagnostics, session_id, observed_at, "missing_runtime_turn", None, Some(gate_id));
                break 'row Step::Next;
            };
            if let Some(token) = token
                && (owners.len() != 1 || Some(owners[0].as_str()) != token["coordinator_turn_id"].as_str() || Some(runtime_turn_id) != token["runtime_turn_id"].as_str() || token["transaction_revision"].as_i64().is_some_and(|r| tx["revision"].as_i64().unwrap_or(0) < r))
            {
                pass.q12_admitted = false;
                break 'row Step::Abort;
            }
            let expected = runtime_provenance_token(ctx, session_id, &incarnation, if owners.len() == 1 { Some(owners[0].as_str()) } else { None }, row);
            let observation = existing.as_ref().map(|e| &e["observation"]);
            if observation.is_some_and(|o| o["kind"] == "malformed" || (o["kind"] == "valid" && owners.len() == 1 && canonical_json(Some(&o["first_provenance"])) != canonical_json(Some(&expected)))) {
                authority["outcome"] = json!({"state": "stale", "reason": "gate_provenance_changed"});
                authority["updated_at"] = json!(observed_at);
                push_diagnostic(diagnostics, session_id, observed_at, "gate_provenance_changed", None, Some(gate_id));
                break 'row Step::Next;
            }
            if owners.len() != 1 {
                if token.is_some() {
                    pass.q12_admitted = false;
                    break 'row Step::Abort;
                }
                let gate_created = row["created_at"].as_str().and_then(parse_iso_ms);
                let watermark = tx["recovery"]["prompt_watermark_at"].as_str().and_then(parse_iso_ms);
                let beyond = matches!((watermark, gate_created), (Some(w), Some(g)) if w > g);
                let proved = beyond && gate_created.is_some_and(|g| now_ms() - g >= 5 * 60 * 1000);
                if owners.is_empty() && !proved {
                    authority["observation"] = json!({"kind": "valid", "first_provenance": runtime_provenance_token(ctx, session_id, &incarnation, None, row)});
                    authority["outcome"] = json!({"state": "deferred_link", "first_seen_at": authority["first_seen_at"]});
                    authority["updated_at"] = json!(observed_at);
                    // 게이트는 런타임이 이미 열었지만 소유 턴이 아직 없어 질문으로 구체화되지 않았다. 침묵하면 막힌 에이전트와 놀고 있는 에이전트를 가를 수 없다(#5475).
                    push_diagnostic(diagnostics, session_id, observed_at, "pending_registration", None, Some(gate_id));
                    break 'row Step::Next;
                }
                let (reason, label) = if owners.is_empty() { ("ownership_unavailable", "ownership_unavailable") } else { ("ownership_conflict", "ownership_conflict") };
                authority["outcome"] = json!({"state": label, "reason": reason});
                authority["updated_at"] = json!(observed_at);
                push_diagnostic(diagnostics, session_id, observed_at, reason, None, Some(gate_id));
                break 'row Step::Next;
            }
            let turn_id = owners[0].clone();
            if pass.live_in_flight_candidate && Some(turn_id.as_str()) != admission.active_turn_id.as_deref() {
                authority["outcome"] = json!({"state": "ownership_conflict", "reason": "ownership_conflict"});
                authority["updated_at"] = json!(observed_at);
                push_diagnostic(diagnostics, session_id, observed_at, "ownership_conflict", Some(&turn_id), Some(gate_id));
                break 'row Step::Next;
            }
            let provenance = runtime_provenance_token(ctx, session_id, &incarnation, Some(&turn_id), row);
            let turn = &mut tx["canonical"]["turns"][turn_id.as_str()];
            if turn.get("runtime_provenance").is_none_or(Value::is_null) || canonical_json(Some(&turn["runtime_provenance"])) != canonical_json(Some(&provenance)) {
                turn["runtime_provenance"] = provenance.clone();
            }
            if is_terminal(status_of(turn)) {
                authority["outcome"] = json!({"state": "stale", "reason": "turn_terminal", "turn_id": turn_id});
                authority["updated_at"] = json!(observed_at);
                push_diagnostic(diagnostics, session_id, observed_at, "turn_terminal", Some(&turn_id), Some(gate_id));
                break 'row Step::Next;
            }
            let Some(codec) = decode_ask_gate(row) else {
                authority["outcome"] = json!({"state": "stale", "reason": "unsupported_gate", "turn_id": turn_id});
                authority["updated_at"] = json!(observed_at);
                push_diagnostic(diagnostics, session_id, observed_at, "unsupported_gate", Some(&turn_id), Some(gate_id));
                break 'row Step::Next;
            };
            let prior_state = existing.as_ref().and_then(|e| e["outcome"]["state"].as_str());
            if existing.is_some() && !matches!(prior_state, Some("pending" | "answered" | "deferred_link")) {
                break 'row Step::Next;
            }
            let question_id = match (&existing, prior_state) {
                (Some(e), Some("pending" | "answered")) => e["outcome"]["question_id"].as_str().unwrap_or(gate_id).to_string(),
                _ => gate_id.to_string(),
            };
            if existing.is_none() || authority["outcome"]["state"] == "deferred_link" {
                authority["observation"] = json!({"kind": "valid", "first_provenance": provenance});
                turn["runtime_provenance"] = provenance;
                authority["outcome"] = json!({"state": "pending", "turn_id": turn_id, "question_id": question_id});
            }
            authority["updated_at"] = json!(observed_at);
            if tx["canonical"]["questions"].get(&question_id).is_none() {
                let binding = create_answer_binding();
                let prompt = row["context"]["prompt"].as_str().unwrap_or("");
                tx["canonical"]["questions"][question_id.as_str()] = json!({
                    "question_id": question_id,
                    "authority_id": authority_id,
                    "session_id": session_id,
                    "turn_id": turn_id,
                    "endpoint_incarnation": incarnation,
                    "stage": row["stage"],
                    "kind": row["kind"],
                    "prompt": prompt,
                    "status": "pending",
                    "binding_plaintext": binding,
                    "binding_sha256": sha256_hex(&binding),
                    "codec": codec,
                    "claim_fence_epoch": null,
                    "answer_request_id": null,
                    "created_at": observed_at,
                    "updated_at": observed_at,
                    "answered_at": null,
                    "history": [{"at": observed_at, "status": "pending", "reason": null}],
                });
                let turn = &mut tx["canonical"]["turns"][turn_id.as_str()];
                let mut ids: Vec<Value> = turn["question_ids"].as_array().cloned().unwrap_or_default();
                if !ids.iter().any(|i| i == &json!(question_id)) {
                    ids.push(json!(question_id));
                }
                turn["question_ids"] = Value::Array(ids);
                let revision = tx["revision"].as_i64().unwrap_or(0) + 1;
                let event_id = deterministic_outbox_id(session_id, revision, "question.opened", "question", &question_id, incarnation.as_str());
                pass.opened.push((turn_id.clone(), question_id.clone(), event_id));
                let payload = json!({"session_id": session_id, "turn_id": turn_id, "question_id": question_id, "created_at": observed_at});
                outbox_insert(tx, "question.opened", "question", &question_id, revision, payload);
            }
            if pass.live_in_flight_candidate && Some(turn_id.as_str()) == admission.active_turn_id.as_deref() {
                pass.live_in_flight_ask_admitted = true;
            }
            Step::Next
        };
        tx["canonical"]["gate_authorities"][authority_id.as_str()] = authority;
        if matches!(step, Step::Abort) {
            return Ok(());
        }
    }
    // 완전한 스냅샷에서 사라진 대기 게이트의 질문은 낡은 것으로 만든다.
    let stale: Vec<(String, String)> = tx["canonical"]["gate_authorities"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(id, a)| !seen.contains(id) && a["outcome"]["state"] == "pending")
        .map(|(id, a)| (id.clone(), a["outcome"]["question_id"].as_str().unwrap_or("").to_string()))
        .collect();
    for (authority_id, question_id) in stale {
        let question = &mut tx["canonical"]["questions"][question_id.as_str()];
        if question["status"] != "pending" {
            continue;
        }
        question["status"] = json!("stale");
        question["updated_at"] = json!(observed_at);
        let turn_id = question["turn_id"].clone();
        if let Some(history) = question["history"].as_array_mut() {
            history.push(json!({"at": observed_at, "status": "stale", "reason": "terminal_uncertain"}));
        }
        let authority = &mut tx["canonical"]["gate_authorities"][authority_id.as_str()];
        authority["outcome"] = json!({"state": "stale", "reason": "terminal_uncertain", "turn_id": turn_id, "question_id": question_id});
        authority["updated_at"] = json!(observed_at);
    }
    Ok(())
}

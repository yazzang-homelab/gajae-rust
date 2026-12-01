//! 세션 수명 도구 중 프롬프트 없는 길: `start_session`. 원본 `server.ts` 9942-10228·`withRemoteSessionCompensation`(5716)·
//! `claimProductionCreation`·`prepareCreationBrokerCall`·`reconcileCreationBrokerCall`(3730-3777)·`resolveModelPin`(5691)·
//! `resolveCoordinatorWorktree`(1159).
//!
//! 프롬프트·모델 프리셋·기존 스레드 준비·워크트리·`GJC_COORDINATOR_MCP_SESSION_COMMAND`는 턴 길/프리셋 길이라 이 조각에 없다.
//! 상태를 건드리기 전에 `not_ported`로 거절한다.

use std::cell::{Cell, RefCell};

use serde_json::{Map, Value, json};

use crate::broker_call::{assert_workdir, broker_result, canonical_workspace, exact_authority, list_workspace, strict_session_close};
use crate::creation::{advance_creation_receipt, bind_creation_request, claim_creation_request, commit_creation_wal, deterministic_outbox_id, digest_text, reconcile_creation_remote_verifier, rotate_claimed_creation_verifier, start_creation_remote};
use crate::errors::Failure;
use crate::idempotency::with_tool_idempotency_nonterminal;
use crate::journal::{EventInput, append_event, now_iso};
use crate::projection::*;
use crate::public::{canonical_json, sha256_hex};
use crate::prompt::{claim_canonical_prompt, dispatch_or_recover_prompt};
use crate::send::prompt_response;
use crate::sidecar_key::mint_sidecar_verifier;
use crate::turn_commit::record_accepted_prompt;

pub const START_TOOL: &str = "gjc_coordinator_start_session";

/// 원본 `OBSERVED_BROKER_FAILURE_CODES`(511).
const OBSERVED_BROKER_FAILURE_CODES: [&str; 10] = [
    "worktree_preparation_timeout",
    "dependency_preparation_timeout",
    "readiness_timeout",
    "spawn_failed",
    "worktree_in_use",
    "startup_admission_timeout",
    "startup_admission_refused",
    "incarnation_unavailable",
    "invalid_input",
    "broker_request_unavailable",
];
const UNOBSERVED: &str = "broker_compensation_unobserved";

fn invalid_input(message: impl Into<String>) -> Value {
    json!({"ok": false, "error": {"code": "invalid_input", "message": message.into()}})
}

/// 원본 `requiredIdempotencyKey`.
pub fn required_idempotency_key(args: &Value) -> Result<String, Failure> {
    optional_string(args.get("idempotency_key")).ok_or_else(|| Failure::coded("invalid_request", "idempotency_key is required."))
}

/// 원본 `resolveCoordinatorWorktree`의 명령 없는 길. 이유 글자(없으면 통과). 명령이 있으면 거절한다.
fn worktree_refusal(ctx: &Ctx, requested: Option<&Value>) -> Result<Option<&'static str>, Failure> {
    if requested.is_some_and(|v| !v.is_string()) {
        return Ok(Some("invalid_worktree_name"));
    }
    if ctx.config.session_command.is_some() {
        return Err(not_ported(ctx, "a coordinator session command / worktree mode"));
    }
    let name = optional_string(requested);
    if ctx.config.require_worktree {
        return Ok(Some("worktree_required_without_worktree_mode"));
    }
    Ok(name.map(|_| "worktree_not_enabled"))
}

/// 원본 `resolveModelPin`. `Ok(Err(응답))`은 `unknown_model` 거절이다.
fn resolve_model_pin(ctx: &Ctx, raw: Option<&Value>, cwd: &str) -> Result<Result<Option<String>, Value>, Failure> {
    let Some(raw) = raw.filter(|v| !v.is_null()) else { return Ok(Ok(None)) };
    let result = broker_result(ctx.access, "model.resolve", json!({"model": raw, "cwd": cwd, "target": {"path": cwd}}), None)?;
    let model = result.get("model");
    if result.get("ok") == Some(&json!(true)) && model.is_some_and(|m| m.is_null() || m.is_string()) {
        return Ok(Ok(model.and_then(Value::as_str).map(String::from)));
    }
    if result.get("ok") == Some(&json!(false))
        && result.get("reason") == Some(&json!("unknown_model"))
        && let (Some(model), Some(error)) = (model.and_then(Value::as_str), result.get("error").and_then(Value::as_str))
    {
        return Ok(Err(json!({"ok": false, "reason": "unknown_model", "model": model, "error": {"code": "unknown_model", "message": error}})));
    }
    Err(Failure::coded("unavailable", "SDK host returned an invalid model resolution."))
}

/// 원본 `withRemoteSessionCompensation`: 원격 세션이 만들어진 뒤 실패하면 닫아 보상한다.
fn with_remote_session_compensation(ctx: &Ctx, cwd: &str, remote_session: &RefCell<Option<String>>, operation: impl FnOnce() -> Result<Value, Failure>) -> Result<Value, Failure> {
    let error = match operation() {
        Ok(value) => return Ok(value),
        Err(error) => error,
    };
    let Some(session_id) = remote_session.borrow().clone() else {
        if matches!(&error, Failure::Coded { code, .. } if OBSERVED_BROKER_FAILURE_CODES.contains(&code.as_str())) {
            return Err(error);
        }
        return Err(Failure::coded(UNOBSERVED, "Coordinator creation outcome could not be identified for cleanup."));
    };
    let unobserved = |why: &str| Failure::coded(UNOBSERVED, format!("Coordinator creation failed after remote session {session_id} was created, and {why}."));
    if strict_session_close(ctx.access, json!({"sessionId": session_id}), &format!("{session_id}:compensate-create"), &session_id).is_err() {
        let Ok(rows) = list_workspace(ctx.access, cwd) else { return Err(unobserved("compensation failed")) };
        let dead_uncertain = rows.iter().any(|row| {
            crate::broker_read::broker_session_id(row) == Some(session_id.as_str()) && row.get("live") != Some(&json!(true)) && (row.get("terminalUncertain") == Some(&json!(true)) || row.get("terminal_uncertain") == Some(&json!(true)))
        });
        if !dead_uncertain {
            return Err(unobserved("compensation failed"));
        }
    }
    Err(error)
}

pub(crate) fn is_unobserved(response: &Value) -> bool {
    response.pointer("/error/code") == Some(&json!(UNOBSERVED))
}

fn is_ambiguous(response: &Value) -> bool {
    response.get("ok") == Some(&json!(false)) && response.pointer("/error/code") == Some(&json!("ambiguous"))
}

/// 원본 `gjc_coordinator_start_session`(프롬프트·프리셋·준비·워크트리 없는 길).
pub fn start_session(ctx: &Ctx, args: &Value) -> Result<Value, Failure> {
    let supplied_prompt = args.get("prompt").is_some();
    if supplied_prompt && !args.get("prompt").and_then(Value::as_str).is_some_and(|p| !crate::util::js_trim(p).is_empty()) {
        return Ok(json!({"ok": false, "error": {"code": "invalid_input", "message": "Prompt must not be empty."}}));
    }
    let idempotency_key = required_idempotency_key(args)?;
    let cwd = canonical_workspace(&assert_workdir(ctx.config, args.get("cwd"), ctx.process_cwd)?)?;
    if args.get("mpreset").is_some_and(|v| !v.is_null()) {
        return Err(not_ported(ctx, "a model preset (mpreset)"));
    }
    let model = match resolve_model_pin(ctx, args.get("model"), &cwd)? {
        Ok(model) => model,
        Err(refusal) => return Ok(refusal),
    };
    if let Some(prepare) = args.get("prepare_existing_thread") {
        match prepare {
            Value::Bool(true) => {
                if supplied_prompt {
                    return Ok(invalid_input("prepare_existing_thread cannot carry an initial prompt; activate the session first, then send_prompt."));
                }
                return Err(not_ported(ctx, "prepare_existing_thread"));
            }
            Value::Bool(false) => {}
            other => {
                let kind = match other {
                    Value::Null => "object",
                    Value::String(_) => "string",
                    Value::Number(_) => "number",
                    _ => "object",
                };
                return Ok(invalid_input(format!("prepare_existing_thread must be a boolean; received {kind}.")));
            }
        }
    }
    if let Some(reason) = worktree_refusal(ctx, args.get("worktree"))? {
        return Ok(json!({"ok": false, "reason": reason}));
    }
    let prompt: Option<String> = args.get("prompt").and_then(Value::as_str).map(String::from);
    let mut canonical = Map::new();
    canonical.insert("allow_mutation".into(), json!(true));
    canonical.insert("cwd".into(), json!(cwd));
    canonical.insert("mpreset".into(), Value::Null);
    canonical.insert("model".into(), model.as_ref().map_or(Value::Null, |m| json!(m)));
    if let Some(prompt) = &prompt {
        canonical.insert("prompt".into(), json!(prompt));
    }
    let canonical_args = Value::Object(canonical);
    let canonical_text = canonical_json(Some(&canonical_args));
    let remote_started = Cell::new(false);
    let remote_session: RefCell<Option<String>> = RefCell::new(None);
    with_tool_idempotency_nonterminal(
        &ctx.paths.projections,
        ctx.host_id,
        START_TOOL,
        &idempotency_key,
        &canonical_text,
        &|response| is_unobserved(response) || remote_started.get() || is_ambiguous(response),
        || {
            with_remote_session_compensation(ctx, &cwd, &remote_session, || {
                create_session(ctx, &idempotency_key, &canonical_text, &cwd, model.as_deref(), prompt.as_deref(), (&remote_started, &remote_session))
            })
        },
    )
}

/// 원본 `claimProductionCreation`: 생성 장부 항목을 잡고(키 중복이면 같은 항목), 봉인 서명키가 이 프로세스에 없으면 새 키로 바꾼다.
pub fn claim_production_creation(ctx: &Ctx, tool: &str, idempotency_key: &str, canonical_text: &str) -> Result<(String, Value), Failure> {
    let key_digest = digest_text(&format!("{tool}\0{idempotency_key}"));
    let request_digest = sha256_hex(&format!("{{\"args\":{canonical_text},\"tool\":\"{tool}\"}}"));
    let (verifier, private) = mint_sidecar_verifier()?;
    ctx.keys.lock().unwrap_or_else(|e| e.into_inner()).insert(verifier["key_id"].as_str().unwrap_or("").to_string(), private);
    let mut request = claim_creation_request(ctx.paths, &key_digest, &request_digest, tool, &verifier)?;
    let claimed_key_id = request["sidecar_verifier"]["key_id"].as_str().unwrap_or("").to_string();
    if request["phase"] == "claimed" && !ctx.keys.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&claimed_key_id) {
        let (rotated, private) = mint_sidecar_verifier()?;
        ctx.keys.lock().unwrap_or_else(|e| e.into_inner()).insert(rotated["key_id"].as_str().unwrap_or("").to_string(), private);
        request = rotate_claimed_creation_verifier(ctx.paths, &key_digest, &claimed_key_id, &rotated)?;
    }
    Ok((key_digest, request))
}

fn create_session(ctx: &Ctx, idempotency_key: &str, canonical_text: &str, cwd: &str, model: Option<&str>, prompt: Option<&str>, (remote_started, remote_session): (&Cell<bool>, &RefCell<Option<String>>)) -> Result<Value, Failure> {
    let (key_digest, request) = claim_production_creation(ctx, START_TOOL, idempotency_key, canonical_text)?;
    if request["phase"] == "completed" && request.get("safe_response").is_some_and(|r| !r.is_null()) {
        return Ok(request["safe_response"].clone());
    }
    let (session, session_id, created): (Value, String, Value) = if request.get("canonical_create_intent").is_some_and(|i| !i.is_null()) {
        let snapshot = &request["canonical_create_intent"]["session"];
        let session_id = snapshot["session_id"].as_str().unwrap_or("").to_string();
        (session_from_snapshot(snapshot), session_id.clone(), json!({"session_id": session_id}))
    } else {
        // 원본 `prepareCreationBrokerCall`.
        if !request.get("sidecar_verifier").is_some_and(Value::is_object) {
            return Err(Failure::message("state_corrupt"));
        }
        let retry = request["phase"] == "remote_started";
        let persisted = start_creation_remote(ctx.paths, &key_digest, &request["sidecar_verifier"])?;
        if !persisted.get("sidecar_verifier").is_some_and(Value::is_object) {
            return Err(Failure::message("state_corrupt"));
        }
        let candidate = if retry {
            let (minted, private) = mint_sidecar_verifier()?;
            ctx.keys.lock().unwrap_or_else(|e| e.into_inner()).insert(minted["key_id"].as_str().unwrap_or("").to_string(), private);
            minted
        } else {
            persisted["sidecar_verifier"].clone()
        };
        remote_started.set(true);
        let candidate_id = candidate["key_id"].as_str().unwrap_or("").to_string();
        let signing_key = ctx.keys.lock().unwrap_or_else(|e| e.into_inner()).get(&candidate_id).cloned().ok_or_else(|| Failure::message("sidecar_signing_key_unavailable"))?;
        let mut input = Map::new();
        input.insert("cwd".into(), json!(cwd));
        input.insert("target".into(), json!({"path": cwd}));
        if let Some(model) = model {
            input.insert("modelId".into(), json!(model));
        }
        input.insert("coordinatorStateDir".into(), json!(ctx.paths.projections.display().to_string()));
        input.insert("coordinatorSidecarSigningKey".into(), json!(signing_key));
        input.insert("coordinatorSidecarKeyId".into(), json!(candidate_id));
        let remote_key = persisted["remote_create_key"].as_str().unwrap_or("").to_string();
        let created = Value::Object(broker_result(ctx.access, "session.create", Value::Object(input), Some(&remote_key))?);
        *remote_session.borrow_mut() = optional_string(created.get("sessionId").or_else(|| created.get("session_id")));
        let Some(used_key_id) = optional_string(created.get("coordinatorSidecarKeyId")) else { return Err(Failure::message("terminal_uncertain")) };
        let reconciled = reconcile_creation_remote_verifier(ctx.paths, &key_digest, &candidate, &used_key_id)?;
        let session_id = safe_session_id(created.get("sessionId").or_else(|| created.get("session_id")))?;
        let session_cwd = canonical_workspace(&optional_string(created.get("cwd")).unwrap_or_else(|| cwd.to_string()))?;
        let binding = exact_authority(ctx.access, &session_id, &session_cwd)?;
        let mut fields = Map::new();
        fields.insert("session_id".into(), json!(session_id));
        fields.insert("cwd".into(), json!(session_cwd));
        fields.insert("ephemeral".into(), json!(true));
        if let Some(model) = model {
            fields.insert("model".into(), json!(model));
        }
        fields.insert("broker_workspace".into(), json!(binding.workspace));
        fields.insert("endpoint_generation".into(), json!(binding.endpoint_generation));
        fields.insert("endpoint_incarnation".into(), json!(binding.endpoint_incarnation));
        fields.insert("sidecar_verifier".into(), reconciled["sidecar_verifier"].clone());
        (normalize_session(&Value::Object(fields)), session_id, created)
    };
    let intent = json!({
        "kind": "start",
        "session": canonical_creation_snapshot(ctx, &session)?,
        "remote_create_key": request["remote_create_key"],
        "initial_state": if prompt.is_some() { "running" } else { "ready_for_input" },
        "initial_prompt": prompt.map_or(Value::Null, |text| json!({"text": text, "caller_key_digest": sha256_hex(idempotency_key)})),
        "initial_events": [{"kind": "session.started", "entity": "session", "entity_id": session_id, "created_at": now_iso()}],
    });
    bind_creation_request(ctx.paths, &key_digest, &intent)?;
    commit_creation_wal(ctx.paths, &key_digest, &intent)?;
    write_json_file(&session_file(ctx.paths, &session_id), &session)?;
    let lifecycle = json!({"session_id": session_id});
    let _ = created;
    if let Some(prompt) = prompt {
        let prompt_key = claim_canonical_prompt(ctx, &session_id, prompt, "turn.prompt", idempotency_key)?;
        let ack = dispatch_or_recover_prompt(ctx, &session, &session_id, "turn.prompt", prompt, idempotency_key, &prompt_key)?;
        let turn = record_accepted_prompt(ctx, &session_id, prompt, "turn.prompt", None, &ack, Some(&prompt_key))?;
        let response = prompt_response(ctx, &session, &lifecycle, &turn, "turn.prompt", &ack, true)?;
        advance_creation_receipt(ctx.paths, &key_digest, "projected", Some(&response))?;
        advance_creation_receipt(ctx.paths, &key_digest, "completed", Some(&response))?;
        return Ok(response);
    }
    let incarnation = optional_string(session.get("endpoint_incarnation"));
    let state = write_session_state(ctx, &session_id, "ready_for_input", &StateOptions { live: Some(Value::Null), reason: Some(Value::Null), endpoint_incarnation: incarnation.clone(), ..StateOptions::default() })?;
    append_event(
        &ctx.paths.projections,
        &EventInput {
            stable_id: Some(deterministic_outbox_id(&session_id, 1, "session.started", "session", &session_id, incarnation.as_deref())),
            kind: "session.started".into(),
            session_id: Some(session_id.clone()),
            summary: format!("Session {session_id} started through SDK lifecycle control"),
            payload_ref: Some(format!("sessions/{session_id}.json")),
            metadata: Some(json!({"endpoint_incarnation": session.get("endpoint_incarnation").cloned().unwrap_or(Value::Null)})),
            ..EventInput::default()
        },
    )?;
    let response = json!({"ok": true, "session": public_session(&session), "session_state": public_session_state(ctx, Some(&state))?, "lifecycle": lifecycle});
    advance_creation_receipt(ctx.paths, &key_digest, "projected", Some(&response))?;
    advance_creation_receipt(ctx.paths, &key_digest, "completed", Some(&response))?;
    Ok(response)
}

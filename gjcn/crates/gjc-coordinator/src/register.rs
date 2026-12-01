//! `gjc_coordinator_register_session`. 원본 `server.ts` 8581-8696.
//! 이미 사이드카 권한(서명 검증키)을 확립한 실행 중 세션만 등록한다. 새 키를 줄 수 없으므로 권한이 없으면 `runtime_authority_unavailable`.

use serde_json::{Map, Value, json};

use crate::broker_call::{assert_workdir, canonical_workspace, exact_authority};
use crate::creation::{advance_creation_receipt, bind_creation_request, commit_creation_wal, deterministic_outbox_id};
use crate::errors::Failure;
use crate::idempotency::with_tool_idempotency_nonterminal;
use crate::journal::{EventInput, append_event, now_iso};
use crate::lifecycle::{claim_production_creation, is_unobserved, required_idempotency_key};
use crate::projection::*;
use crate::public::canonical_json;
use crate::reap::same_path;

pub const TOOL: &str = "gjc_coordinator_register_session";

fn tmux_valid(text: &str, extra: &[char], max: usize) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric()) && text.chars().count() <= max + 1 && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-' || extra.contains(&c))
}

/// 원본 `safeTmuxSessionName`.
fn safe_tmux_session(value: &Value) -> Result<String, Failure> {
    match value.as_str() {
        Some(text) if tmux_valid(text, &[], 127) => Ok(text.to_string()),
        _ => Err(Failure::message("invalid_tmux_session")),
    }
}

/// 원본 `safeTmuxTarget`.
fn safe_tmux_target(value: &Value) -> Result<String, Failure> {
    match value.as_str() {
        Some(text) if tmux_valid(text, &[':'], 160) => Ok(text.to_string()),
        _ => Err(Failure::message("invalid_tmux_target")),
    }
}

pub fn register_session(ctx: &Ctx, args: &Value) -> Result<Value, Failure> {
    let idempotency_key = required_idempotency_key(args)?;
    let session_id = safe_session_id(args.get("session_id"))?;
    let cwd = canonical_workspace(&assert_workdir(ctx.config, args.get("cwd"), ctx.process_cwd)?)?;
    let tmux_session = match optional_string(args.get("tmux_session")) {
        Some(_) => Some(safe_tmux_session(&args["tmux_session"])?),
        None => None,
    };
    let tmux_target = match optional_string(args.get("tmux_target")) {
        Some(_) => Some(safe_tmux_target(&args["tmux_target"])?),
        None => None,
    };
    let visible = args.get("visible") != Some(&json!(false));
    let source = optional_string(args.get("source")).unwrap_or_else(|| "register_session".to_string());
    let model = optional_string(args.get("model"));
    let mut canonical = Map::new();
    canonical.insert("session_id".into(), json!(session_id));
    canonical.insert("cwd".into(), json!(cwd));
    if let Some(tmux) = &tmux_session {
        canonical.insert("tmux_session".into(), json!(tmux));
    }
    if let Some(tmux) = &tmux_target {
        canonical.insert("tmux_target".into(), json!(tmux));
    }
    canonical.insert("visible".into(), json!(visible));
    canonical.insert("source".into(), json!(source));
    canonical.insert("model".into(), model.as_ref().map_or(Value::Null, |m| json!(m)));
    canonical.insert("allow_mutation".into(), json!(true));
    let canonical_text = canonical_json(Some(&Value::Object(canonical)));
    let binding = exact_authority(ctx.access, &session_id, &cwd)?;
    let prior = read_projection(&session_file(ctx.paths, &session_id))?.filter(Value::is_object);
    let prior_authority = prior.as_ref().and_then(|prior| {
        let workspace = optional_string(prior.get("broker_workspace"))?;
        let same = same_path(ctx, &workspace, &binding.workspace)
            && prior.get("endpoint_generation").and_then(Value::as_i64) == Some(binding.endpoint_generation)
            && optional_string(prior.get("endpoint_incarnation")).as_deref() == Some(binding.endpoint_incarnation.as_str());
        if !same {
            return None;
        }
        prior.get("sidecar_verifier").filter(|v| v.is_object()).cloned()
    });
    // 이미 실행 중인 SDK 프로세스는 새로 만든 개인키를 받을 수 없다. 사이드카 갱신에 쓸 권한을 이미 증명한 런타임만 등록한다.
    let Some(prior_authority) = prior_authority else {
        return Ok(json!({"ok": false, "error": {"code": "runtime_authority_unavailable", "message": "The running session has no established sidecar authority. Start a new coordinator session."}}));
    };
    with_tool_idempotency_nonterminal(&ctx.paths.projections, ctx.host_id, TOOL, &idempotency_key, &canonical_text, &is_unobserved, || {
        let (key_digest, request) = claim_production_creation(ctx, TOOL, &idempotency_key, &canonical_text)?;
        if request["phase"] == "completed" && request.get("safe_response").is_some_and(|r| !r.is_null()) {
            return Ok(request["safe_response"].clone());
        }
        let mut fields = Map::new();
        fields.insert("session_id".into(), json!(session_id));
        fields.insert("cwd".into(), json!(cwd));
        if let Some(tmux) = &tmux_session {
            fields.insert("tmux_session".into(), json!(tmux));
        }
        if let Some(tmux) = &tmux_target {
            fields.insert("tmux_target".into(), json!(tmux));
        }
        fields.insert("visible".into(), json!(visible));
        fields.insert("source".into(), json!(source));
        fields.insert("model".into(), model.as_ref().map_or(Value::Null, |m| json!(m)));
        fields.insert("broker_workspace".into(), json!(binding.workspace));
        fields.insert("endpoint_generation".into(), json!(binding.endpoint_generation));
        fields.insert("endpoint_incarnation".into(), json!(binding.endpoint_incarnation));
        fields.insert("sidecar_verifier".into(), prior_authority.clone());
        let session = normalize_session(&Value::Object(fields));
        let intent = json!({
            "kind": "register",
            "session": canonical_creation_snapshot(ctx, &session)?,
            "initial_state": "ready_for_input",
            "initial_events": [{"kind": "session.registered", "entity": "session", "entity_id": session_id, "created_at": now_iso()}],
        });
        bind_creation_request(ctx.paths, &key_digest, &intent)?;
        commit_creation_wal(ctx.paths, &key_digest, &intent)?;
        write_json_file(&session_file(ctx.paths, &session_id), &session)?;
        let incarnation = optional_string(session.get("endpoint_incarnation"));
        let state = write_session_state(ctx, &session_id, "ready_for_input", &StateOptions { live: Some(Value::Null), reason: Some(Value::Null), endpoint_incarnation: incarnation.clone(), ..StateOptions::default() })?;
        append_event(
            &ctx.paths.projections,
            &EventInput {
                stable_id: Some(deterministic_outbox_id(&session_id, 1, "session.registered", "session", &session_id, incarnation.as_deref())),
                kind: "session.registered".into(),
                session_id: Some(session_id.clone()),
                summary: format!("Session {session_id} registered for coordinator control"),
                payload_ref: Some(format!("sessions/{session_id}.json")),
                metadata: Some(json!({"source": source, "visible": visible, "endpoint_incarnation": session.get("endpoint_incarnation").cloned().unwrap_or(Value::Null)})),
                ..EventInput::default()
            },
        )?;
        let response = json!({"ok": true, "session": public_session(&session), "session_state": public_session_state(ctx, Some(&state))?, "registered": true});
        advance_creation_receipt(ctx.paths, &key_digest, "projected", Some(&response))?;
        advance_creation_receipt(ctx.paths, &key_digest, "completed", Some(&response))?;
        Ok(response)
    })
}

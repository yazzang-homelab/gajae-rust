//! 세션 projection: 세션 파일·세션 상태 파일·이벤트 알림과 정식 WAL에서의 복구. 원본 `server.ts`
//! `normalizeSession`(1099)·`publicCoordinatorSession`(1724)·`publicCoordinatorSessionState`(1768)·`writeSessionState*`(2838-2985)·
//! `canonicalCreationSnapshot`·`sessionFromCreationSnapshot`(3669-3728)·`repairCanonicalProjections`(7932-)·`recoverCanonical*`(8000-)·
//! `ensureQuestionTransaction`(4094).
//!
//! 턴·질문·보고가 있는 세션의 projection(턴 파일, 활성 턴 표지, 보고 파일 쓰기)은 이 조각에 없다. 그런 WAL을 만나면 `not_ported`로 거절한다.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use gjc_sdk_state::durability::write_atomic;
use gjc_sdk_state::js::js_json;
use gjc_sdk_state::state_lock::with_state_lock;
use serde_json::{Map, Value, json};

use crate::broker_call::assert_session_locations;
use crate::broker_read::BrokerAccess;
use crate::delivery::export_retained_deliveries;
use crate::errors::Failure;
use crate::journal::{EventInput, append_event, now_iso};
use crate::policy::Config;
use crate::state::StatePaths;
use crate::txn::{read_session_transaction, with_session_transaction};
use crate::util::{js_trim, valid_session_id};
use crate::wal::*;

/// 도구 하나가 쓰는 환경. 서버가 호출마다 만든다.
pub struct Ctx<'a> {
    pub config: &'a Config,
    pub paths: &'a StatePaths,
    pub access: &'a dyn BrokerAccess,
    pub process_cwd: &'a std::path::Path,
    pub host_id: &'a str,
    /// 사이드카 서명 개인키(key_id → PKCS8 base64). 프로세스 메모리에만 있다.
    pub keys: &'a Mutex<HashMap<String, String>>,
    pub diagnostics: &'a (dyn Fn(&str) + Send + Sync),
}

pub fn not_ported(ctx: &Ctx, what: &str) -> Failure {
    (ctx.diagnostics)(&format!("gjcn: coordinator: {what} is not ported yet (S3 turn path)"));
    Failure::message("not_ported")
}

/// 원본 `optionalString`: 자른 글자(비면 없음).
pub fn optional_string(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(js_trim).filter(|s| !s.is_empty()).map(String::from)
}

fn first_string(record: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| record.get(*key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from))
}

pub fn session_file(paths: &StatePaths, session_id: &str) -> PathBuf {
    paths.projections.join("sessions").join(format!("{session_id}.json"))
}

pub fn state_file(paths: &StatePaths, session_id: &str) -> PathBuf {
    paths.projections.join("session-states").join(format!("{session_id}.json"))
}

/// 원본 `safeExternalId("session", value)`.
pub fn safe_session_id(value: Option<&Value>) -> Result<String, Failure> {
    match value {
        Some(Value::String(id)) if valid_session_id(id) => Ok(id.clone()),
        _ => Err(Failure::message("invalid_session_id")),
    }
}

/// 원본 `readJsonFile`: 없으면 `None`, 깨졌으면 오류.
pub fn read_projection(file: &std::path::Path) -> Result<Option<Value>, Failure> {
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(failure(e)),
    };
    serde_json::from_slice(&bytes).map(Some).map_err(|e| Failure::message(format!("invalid coordinator projection {}: {e}", file.display())))
}

/// 원본 `writeJsonFile`: 2칸 들여쓰기 + 끝 줄바꿈.
pub fn write_json_file(file: &std::path::Path, value: &Value) -> Result<(), Failure> {
    write_atomic(file, &format!("{}\n", js_json(value, Some(2)))).map_err(failure)
}

/// 원본 `normalizeSession`.
pub fn normalize_session(session: &Value) -> Value {
    let mut out = Map::new();
    out.insert("session_id".into(), json!(first_string(session, &["sessionId", "session_id", "name"]).unwrap_or_else(|| "unknown".into())));
    for (output, keys) in [
        ("cwd", &["cwd"][..]),
        ("created_at", &["created_at", "createdAt"]),
        ("mpreset", &["mpreset"]),
        ("source", &["source"]),
        ("model", &["model"]),
        ("tmux_session", &["tmux_session", "tmuxSession"]),
        ("tmux_target", &["tmux_target", "tmuxTarget"]),
        ("broker_workspace", &["broker_workspace"]),
        ("endpoint_incarnation", &["endpoint_incarnation"]),
        ("sidecar_key_id", &["sidecar_key_id"]),
        ("sidecar_signature", &["sidecar_signature"]),
    ] {
        if let Some(value) = first_string(session, keys) {
            out.insert(output.into(), json!(value));
        }
    }
    for key in ["ephemeral", "visible"] {
        if let Some(Value::Bool(b)) = session.get(key) {
            out.insert(key.into(), json!(b));
        }
    }
    if let Some(generation) = session.get("endpoint_generation").and_then(Value::as_f64).filter(|f| f.fract() == 0.0 && *f > 0.0 && *f <= 9_007_199_254_740_991.0) {
        out.insert("endpoint_generation".into(), json!(generation as i64));
    }
    if let Some(verifier) = session.get("sidecar_verifier").filter(|v| v.get("key_id").is_some_and(Value::is_string) && v.get("public_key").is_some_and(Value::is_string)) {
        out.insert("sidecar_verifier".into(), json!({"key_id": verifier["key_id"], "public_key": verifier["public_key"]}));
    }
    Value::Object(out)
}

/// 원본 `publicCoordinatorSession`.
pub fn public_session(session: &Value) -> Value {
    let mut out = Map::new();
    out.insert("session_id".into(), json!(first_string(session, &["session_id", "sessionId"]).unwrap_or_else(|| "unknown".into())));
    for key in ["cwd", "created_at", "mpreset", "model"] {
        if let Some(Value::String(s)) = session.get(key) {
            out.insert(key.into(), json!(s));
        }
    }
    for key in ["ephemeral", "visible"] {
        if let Some(Value::Bool(b)) = session.get(key) {
            out.insert(key.into(), json!(b));
        }
    }
    Value::Object(out)
}

/// 원본 `publicCoordinatorStatusSession`: `cwd`를 뺀다.
pub fn public_status_session(session: &Value) -> Value {
    let mut value = public_session(session);
    value.as_object_mut().expect("object").shift_remove("cwd");
    value
}

/// 원본 `publicCoordinatorSessionState`.
pub fn public_session_state(_ctx: &Ctx, state: Option<&Value>) -> Result<Value, Failure> {
    let Some(state) = state else { return Ok(Value::Null) };
    let mut out = Map::new();
    for key in ["session_id", "state", "ready_for_input", "current_turn_id", "last_turn_id", "updated_at"] {
        out.insert(key.into(), state.get(key).cloned().unwrap_or(Value::Null));
    }
    if let Some(Value::Bool(live)) = state.get("live") {
        out.insert("live".into(), json!(live));
    }
    if let Some(activity) = crate::activity::public_activity(state.get("activity"), state.get("state").and_then(Value::as_str)) {
        out.insert("activity".into(), activity);
    }
    if let Some(ended) = state.get("ended_at").and_then(Value::as_str).filter(|e| parse_iso_ms(e).is_some()) {
        out.insert("ended_at".into(), json!(ended));
    }
    Ok(Value::Object(out))
}

/// 원본 `canonicalCreationSnapshot`.
pub fn canonical_creation_snapshot(ctx: &Ctx, session: &Value) -> Result<Value, Failure> {
    let session_id = safe_session_id(session.get("session_id").or_else(|| session.get("sessionId")))?;
    let (Some(cwd), Some(workspace), Some(incarnation)) = (optional_string(session.get("cwd")), optional_string(session.get("broker_workspace")), optional_string(session.get("endpoint_incarnation"))) else {
        return Err(Failure::message("state_corrupt"));
    };
    let Some(verifier) = session.get("sidecar_verifier").filter(|v| v.is_object()) else { return Err(Failure::message("state_corrupt")) };
    let now = now_iso();
    let text = |key: &str| optional_string(session.get(key)).map_or(Value::Null, |s| json!(s));
    Ok(json!({
        "schema_version": 1,
        "namespace_id": ctx.config.namespace.identity,
        "session_id": session_id,
        "cwd": cwd,
        "created_at": optional_string(session.get("created_at")).unwrap_or_else(|| now.clone()),
        "updated_at": now,
        "mpreset": text("mpreset"),
        "source": text("source"),
        "model": text("model"),
        "tmux": {"session": text("tmux_session"), "window": null, "pane": text("tmux_target")},
        "broker": {
            "workspace": workspace,
            "endpoint_url": "",
            "endpoint_generation": session.get("endpoint_generation").filter(|v| v.is_number()).cloned().unwrap_or(json!(0)),
            "endpoint_incarnation": incarnation,
            "sidecar_verifier": verifier,
        },
        "ephemeral": session.get("ephemeral") == Some(&json!(true)),
        "visible": session.get("visible") != Some(&json!(false)),
    }))
}

/// 원본 `sessionFromCreationSnapshot`.
pub fn session_from_snapshot(snapshot: &Value) -> Value {
    let mut input = Map::new();
    for (key, source) in [("session_id", &snapshot["session_id"]), ("cwd", &snapshot["cwd"]), ("created_at", &snapshot["created_at"])] {
        input.insert(key.into(), source.clone());
    }
    for key in ["mpreset", "source", "model"] {
        if snapshot[key].as_str().is_some_and(|s| !s.is_empty()) {
            input.insert(key.into(), snapshot[key].clone());
        }
    }
    input.insert("tmux_session".into(), snapshot["tmux"]["session"].clone());
    input.insert("tmux_target".into(), snapshot["tmux"]["pane"].clone());
    input.insert("ephemeral".into(), snapshot["ephemeral"].clone());
    input.insert("visible".into(), snapshot["visible"].clone());
    input.insert("broker_workspace".into(), snapshot["broker"]["workspace"].clone());
    input.insert("endpoint_generation".into(), snapshot["broker"]["endpoint_generation"].clone());
    input.insert("endpoint_incarnation".into(), snapshot["broker"]["endpoint_incarnation"].clone());
    input.insert("sidecar_verifier".into(), snapshot["broker"]["sidecar_verifier"].clone());
    normalize_session(&Value::Object(input))
}

/// 원본 `assertPersistedSessionAuthority`.
pub fn assert_persisted_authority(ctx: &Ctx, session: &Value) -> Result<(), Failure> {
    let workspace = session["broker"]["workspace"].as_str().unwrap_or("");
    if workspace.is_empty() {
        return Err(Failure::message("coordinator_workspace_required"));
    }
    assert_session_locations(ctx.config, session["cwd"].as_str().unwrap_or(""), workspace, ctx.process_cwd)
}

pub fn read_session_state(ctx: &Ctx, session_id: &str) -> Result<Option<Value>, Failure> {
    read_projection(&state_file(ctx.paths, session_id))
}

#[derive(Default)]
pub struct StateOptions {
    pub current_turn_id: Option<Value>,
    pub last_turn_id: Option<Value>,
    pub live: Option<Value>,
    pub reason: Option<Value>,
    pub source: Option<String>,
    pub overwrite: bool,
    pub emit_event: Option<bool>,
    pub endpoint_incarnation: Option<String>,
}

/// 원본 `writeSessionState`(+`Unlocked`): 런타임 사이드카와 같은 `<파일>.lock`으로 직렬화하고, 바뀌었으면 `session.state_changed`를 낸다.
pub fn write_session_state(ctx: &Ctx, session_id: &str, state: &str, options: &StateOptions) -> Result<Value, Failure> {
    let file = state_file(ctx.paths, session_id);
    let mut changed = false;
    let payload = with_state_lock(&file, ctx.host_id, || {
        let persisted = read_projection(&file).map_err(|f| format!("{f:?}"))?;
        let previous_state = persisted.clone();
        let previous = if options.overwrite { None } else { persisted.clone() };
        let next = write_state_unlocked(ctx, session_id, state, options, persisted.as_ref(), previous.as_ref()).map_err(|f| format!("{f:?}"))?;
        changed = previous_state.as_ref().is_none_or(|p| {
            p.get("state") != next.get("state") || p.get("current_turn_id") != next.get("current_turn_id") || p.get("last_turn_id") != next.get("last_turn_id") || p.get("live") != next.get("live") || p.get("reason") != next.get("reason")
        });
        Ok(next)
    })
    .map_err(|_| Failure::message("coordinator_state_unreadable"))?;
    if options.emit_event != Some(false) && changed {
        let mut metadata = Map::new();
        for key in ["state", "ready_for_input", "live", "reason"] {
            metadata.insert(key.into(), payload.get(key).cloned().unwrap_or(Value::Null));
        }
        if let Some(incarnation) = &options.endpoint_incarnation {
            metadata.insert("endpoint_incarnation".into(), json!(incarnation));
        }
        let turn = payload.get("current_turn_id").filter(|v| !v.is_null()).or_else(|| payload.get("last_turn_id")).and_then(Value::as_str).map(String::from);
        append_event(
            &ctx.paths.projections,
            &EventInput {
                kind: "session.state_changed".into(),
                session_id: Some(session_id.to_string()),
                turn_id: turn,
                summary: format!("Session {session_id} state changed to {}", payload["state"].as_str().unwrap_or("")),
                metadata: Some(Value::Object(metadata)),
                ..EventInput::default()
            },
        )?;
    }
    Ok(payload)
}

fn write_state_unlocked(ctx: &Ctx, session_id: &str, state: &str, options: &StateOptions, persisted: Option<&Value>, previous: Option<&Value>) -> Result<Value, Failure> {
    let has_live = options.live.is_some();
    if let Some(previous) = previous
        && previous["source"] == "agent_session_event"
        && previous["sidecar_signature"].is_string()
        && options.source.as_deref() == Some("agent_session_event")
        && Some(state) == previous["state"].as_str()
        && options.current_turn_id.as_ref().is_none_or(|v| *v == previous["current_turn_id"])
        && options.last_turn_id.as_ref().is_none_or(|v| *v == previous["last_turn_id"])
        && options.live.as_ref().is_none_or(|v| *v == previous["live"])
        && options.reason.clone().unwrap_or(Value::Null) == previous.get("reason").cloned().unwrap_or(Value::Null)
    {
        return Ok(previous.clone());
    }
    let updated_at = now_iso();
    let terminal = matches!(state, "completed" | "errored");
    // 끝난 상태는 남은 호출을 취소로 정리하고, 그 밖의 경로는 스냅샷과 번호를 그대로 잇는다. 망가진 스냅샷은 낮은 번호로 덮지 않고 그대로 둔다.
    let persisted_raw = persisted.and_then(|p| p.get("activity"));
    let readout = if terminal { crate::activity::settle_terminal(persisted_raw, &updated_at) } else { crate::activity::classify(persisted_raw) };
    let persisted_activity: Option<Value> = match readout {
        crate::activity::Readout::Absent => None,
        crate::activity::Readout::Valid(activity) => Some(activity),
        crate::activity::Readout::Malformed => persisted_raw.cloned(),
    };
    // 원본 `preserveTerminalSidecar`: 사이드카가 쓴 종료 표지의 영수증 칸은 정식 종료 울타리가 쓸 때까지 이어 받는다.
    let preserve_terminal_sidecar = terminal && persisted.is_some_and(|p| p["source"] == "agent_session_event" && matches!(p["state"].as_str(), Some("completed" | "errored")));
    let ended_at = if matches!(state, "completed" | "errored" | "stale") {
        Some(json!(updated_at))
    } else {
        persisted.and_then(|p| p.get("ended_at")).filter(|e| e.as_str().is_some_and(|s| parse_iso_ms(s).is_some())).cloned()
    };
    let current = match &options.current_turn_id {
        Some(v) => v.clone(),
        None if state == "running" => previous.and_then(|p| p.get("current_turn_id")).cloned().unwrap_or(Value::Null),
        None => Value::Null,
    };
    let last = match &options.last_turn_id {
        Some(v) => v.clone(),
        None => previous.and_then(|p| p.get("last_turn_id")).cloned().unwrap_or(Value::Null),
    };
    let live = if has_live { options.live.clone().unwrap_or(Value::Null) } else { previous.and_then(|p| p.get("live")).cloned().unwrap_or(Value::Null) };
    let mut payload = Map::new();
    payload.insert("schema_version".into(), json!(1));
    payload.insert("session_id".into(), json!(session_id));
    payload.insert("state".into(), json!(state));
    payload.insert("ready_for_input".into(), json!(state == "ready_for_input"));
    payload.insert("current_turn_id".into(), current);
    payload.insert("last_turn_id".into(), last);
    payload.insert("updated_at".into(), json!(updated_at));
    payload.insert("source".into(), json!(options.source.clone().unwrap_or_else(|| "coordinator".into())));
    payload.insert("live".into(), live);
    payload.insert("reason".into(), options.reason.clone().unwrap_or(Value::Null));
    if let Some(ended) = ended_at {
        payload.insert("ended_at".into(), ended);
    }
    if let Some(activity) = persisted_activity {
        payload.insert("activity".into(), activity);
    }
    if preserve_terminal_sidecar && let Some(persisted) = persisted {
        for key in ["final_response", "error", "execution_state", "receipt_state"] {
            if let Some(value) = persisted.get(key) {
                payload.insert(key.into(), value.clone());
            }
        }
    }
    let payload = Value::Object(payload);
    write_json_file(&state_file(ctx.paths, session_id), &payload)?;
    Ok(payload)
}

/// 원본 `removeCoordinatorFile`: 없어도 부모 디렉터리를 동기화한다.
pub fn remove_projection_file(file: &std::path::Path) -> Result<(), Failure> {
    crate::txn::remove_file(file)
}

/// 원본 `removeStaleReportProjections`·`reportProjectionFilesForSession`: 이 세션의 보고 파일 이름(확장자 뺀 것)들.
pub fn report_projection_files(ctx: &Ctx, session_id: &str) -> Vec<PathBuf> {
    let dir = ctx.paths.projections.join("reports");
    let mut files = Vec::new();
    let Ok(read) = std::fs::read_dir(&dir) else { return files };
    for entry in read.filter_map(|e| e.ok()) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".json") || !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let file = dir.join(&name);
        if let Ok(Some(report)) = read_projection(&file)
            && report.get("session_id").and_then(Value::as_str) == Some(session_id)
        {
            files.push(file);
        }
    }
    files
}

/// 원본 `repairCanonicalProjections`.
pub fn repair_canonical_projections(ctx: &Ctx, session_id: &str) -> Result<(), Failure> {
    repair_canonical_projections_with(ctx, session_id, &[])
}

/// `removed`는 정식 상태에서 지워진 턴 id: 스냅샷에 없으면 턴 projection 파일을 지운다.
pub fn repair_canonical_projections_with(ctx: &Ctx, session_id: &str, removed: &[String]) -> Result<(), Failure> {
    let mut repaired_revision = 0i64;
    let mut repaired_digest = String::new();
    let mut repaired_active = false;
    with_session_transaction(ctx.paths, session_id, |tx| {
        let canonical = tx["canonical"].clone();
        write_json_file(&session_file(ctx.paths, session_id), &session_from_snapshot(&canonical["session"]))?;
        for turn in canonical["turns"].as_object().into_iter().flat_map(|t| t.values()) {
            crate::turns::write_turn_record(ctx, &crate::turns::turn_from_canonical(ctx, turn))?;
        }
        for turn_id in removed {
            if canonical["turns"].get(turn_id).is_none() {
                remove_projection_file(&crate::turns::turn_file(ctx, turn_id))?;
            }
        }
        let mut retained: Vec<String> = Vec::new();
        for (report_id, report) in canonical["reports"].as_object().into_iter().flatten() {
            let valid = report_id.strip_prefix("report-").is_some_and(|h| h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
            if !valid {
                return Err(Failure::message("state_corrupt"));
            }
            write_json_file(&ctx.paths.projections.join("reports").join(format!("{report_id}.json")), report)?;
            retained.push(report_id.clone());
        }
        for file in report_projection_files(ctx, session_id) {
            let name = file.file_stem().and_then(|n| n.to_str()).unwrap_or("").to_string();
            if !retained.contains(&name) {
                std::fs::remove_file(&file).map_err(failure)?;
            }
        }
        let active_id = canonical["queue"]["selected_promotion"].get("to_turn_id").filter(|v| !v.is_null()).or_else(|| canonical["queue"].get("active_turn_id").filter(|v| !v.is_null())).and_then(Value::as_str).map(String::from);
        let active = active_id.as_ref().and_then(|id| canonical["turns"].get(id)).filter(|t| !t.is_null()).cloned();
        match &active {
            Some(turn) => crate::turns::write_active_turn(ctx, &crate::turns::turn_from_canonical(ctx, turn))?,
            None => remove_projection_file(&crate::turns::active_turn_file(ctx, session_id))?,
        }
        let runtime = read_session_state(ctx, session_id)?;
        let desired = canonical["desired_session_state"].as_str().unwrap_or("unknown").to_string();
        let canonical_terminal = matches!(desired.as_str(), "completed" | "errored");
        let runtime_turn = runtime.as_ref().and_then(|r| r.get("current_turn_id").filter(|v| !v.is_null()).or_else(|| r.get("last_turn_id").filter(|v| !v.is_null()))).and_then(Value::as_str).and_then(|id| canonical["turns"].get(id));
        let terminal_receipt = runtime.as_ref().is_some_and(|r| {
            r["source"] == "agent_session_event" && r["live"].is_boolean() && matches!(r["state"].as_str(), Some("completed" | "errored")) && runtime_turn.is_some_and(crate::turns::has_accepted_receipt)
        });
        let terminal_state = terminal_receipt && runtime_turn.is_some_and(|t| crate::turns::is_active(crate::turns::status_of(t)));
        let terminal_projection = terminal_receipt && canonical_terminal && runtime_turn.is_some_and(|t| t["terminal_fence"].is_object()) && runtime.as_ref().is_some_and(|r| r["state"] == canonical["desired_session_state"]);
        let preserve = runtime.as_ref().filter(|r| {
            !canonical_terminal && r["source"] == "agent_session_event" && ((r["live"] == true && matches!(r["state"].as_str(), Some("ready_for_input" | "running" | "needs_user_input"))) || terminal_state)
        });
        let last_turn = canonical["queue"]["selected_promotion"].get("from_turn_id").cloned().unwrap_or(Value::Null);
        let options = StateOptions {
            current_turn_id: Some(match preserve {
                Some(r) => r["current_turn_id"].clone(),
                None => active.as_ref().map_or(Value::Null, |t| t["turn_id"].clone()),
            }),
            last_turn_id: Some(match preserve {
                Some(r) => r["last_turn_id"].clone(),
                None if terminal_projection => runtime.as_ref().map_or(Value::Null, |r| r["last_turn_id"].clone()),
                None => last_turn,
            }),
            live: Some(preserve.map_or(Value::Null, |r| r["live"].clone())),
            reason: Some(preserve.map_or(Value::Null, |r| r["reason"].clone())),
            source: match preserve {
                Some(r) => r["source"].as_str().map(String::from),
                None if terminal_projection => runtime.as_ref().and_then(|r| r["source"].as_str().map(String::from)),
                None => None,
            },
            overwrite: preserve.is_none(),
            emit_event: Some(false),
            endpoint_incarnation: None,
        };
        let state = preserve.and_then(|r| r["state"].as_str().map(String::from)).unwrap_or(desired);
        write_session_state(ctx, session_id, &state, &options)?;
        normalize_outbox(tx);
        for event in tx["outbox"].as_object_mut().into_iter().flat_map(|o| o.values_mut()) {
            event["emitted"] = json!(true);
        }
        let revision = tx["revision"].as_i64().unwrap_or(0) + 1;
        tx["projection"]["applied_events_revision"] = json!(revision);
        for key in ["applied_turns_revision", "applied_reports_revision", "applied_session_revision", "applied_active_revision", "scheduler_applied_revision"] {
            tx["projection"][key] = json!(revision);
        }
        tx["recovery"]["last_repaired_at"] = json!(now_iso());
        repaired_revision = revision;
        repaired_digest = tx["projection"]["scheduler_digest"].as_str().map(String::from).unwrap_or_else(|| digest_of(&tx["canonical"]["queue"]));
        repaired_active = !tx["canonical"]["queue"]["active_turn_id"].is_null();
        Ok(())
    })?;
    with_namespace_registry(ctx.paths, |registry| {
        let current = registry["scheduler_revision"].as_i64().unwrap_or(0);
        registry["scheduler_revision"] = json!(current.max(repaired_revision));
        map_mut(registry, "roster").insert(session_id.to_string(), json!({"session_id": session_id, "revision": repaired_revision, "digest": repaired_digest, "active": repaired_active, "dirty": false, "updated_at": now_iso()}));
        Ok(())
    })?;
    export_retained_deliveries(ctx.paths)
}

/// 원본 `recoverCanonicalSessionProjection`.
pub fn recover_session_projection(ctx: &Ctx, session_id: &str) -> Result<(), Failure> {
    let Some(transaction) = read_session_transaction(ctx.paths, session_id)? else { return Ok(()) };
    let applied = ["applied_turns_revision", "applied_reports_revision", "applied_session_revision", "applied_active_revision", "applied_events_revision"].iter().map(|k| transaction["projection"][*k].as_i64().unwrap_or(0)).min().unwrap_or(0);
    if applied < transaction["revision"].as_i64().unwrap_or(0) {
        repair_canonical_projections(ctx, session_id)?;
    }
    Ok(())
}

/// 원본 `recoverCanonicalNamespaceProjections`.
pub fn recover_namespace_projections(ctx: &Ctx, scoped: Option<&str>) -> Result<(), Failure> {
    let mut sessions = read_roster_ids(ctx.paths)?;
    if let Ok(read) = std::fs::read_dir(&ctx.paths.sessions) {
        for name in read.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()) {
            if valid_session_id(&name) && !sessions.contains(&name) {
                sessions.push(name);
            }
        }
    }
    for session_id in sessions.into_iter().filter(|s| scoped.is_none_or(|only| only == s)) {
        let outcome = (|| -> Result<(), Failure> {
            let Some(transaction) = read_session_transaction(ctx.paths, &session_id)? else { return Ok(()) };
            assert_persisted_authority(ctx, &transaction["canonical"]["session"])?;
            recover_session_projection(ctx, &session_id)
        })();
        if let Err(error) = outcome {
            (ctx.diagnostics)(&format!("gjcn: coordinator projection recovery skipped session {session_id}: {error:?}"));
            let message = match &error {
                Failure::Message(m) => m.as_str(),
                Failure::Coded { code, .. } => code.as_str(),
            };
            let corrupt = message == "state_corrupt";
            let authority = matches!(message, "coordinator_workdir_outside_allowed_roots" | "coordinator_workdir_roots_required" | "coordinator_workspace_required");
            let lock_timeout = message.contains("lock");
            if !corrupt && !authority && !lock_timeout {
                return Err(error);
            }
            if scoped == Some(session_id.as_str()) && !corrupt {
                return Err(error);
            }
        }
    }
    Ok(())
}

/// 원본 `ensureQuestionTransaction`: 정식 WAL이 있어야 한다(이전 형식 프로젝션 가져오기는 없다 → `resource_gone`).
pub fn ensure_question_transaction(ctx: &Ctx, session_id: &str) -> Result<(), Failure> {
    let Some(transaction) = read_session_transaction(ctx.paths, session_id)? else { return Err(Failure::message("resource_gone")) };
    assert_persisted_authority(ctx, &transaction["canonical"]["session"])?;
    ensure_scheduler_roster(ctx.paths, session_id)
}

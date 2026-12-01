//! 소유자 종료 의도(intent)·판정(verdict) 기록과 정확한 소유자 닫기. 원본 `tmux-owner-isolation.ts`의 `createOwnerIntent`·
//! `observeOwnerTerminal`·`isValidOwnerIntent`·`isValidOwnerVerdict`·`closeExactTmuxOwner`(커널 신호 경로).
//!
//! 원본에서 감독자 색인(`supervisor-*.json`)이 있는 세대는 협동 종료(macOS)를 쓴다. Linux에서 감독자 색인이 있는 세대를 닫는 경로는 원본도
//! 색인을 "기대한 종료인가" 판정에서 `false`로 취급하므로(`isExpectedOwnerTerminal`의 `ENOENT`가 아닌 분기) 여기서도 같게 `false`다.

use super::owner::{self, Paths, is_canonical_utc, lifecycle_paths, parse_ms};
use serde_json::{Map, Value, json};
use std::fs;

const ALLOWED_EXIT_KINDS: [&str; 4] = ["owner_lost", "cleanup", "process_postmortem", "exit"];
const ALLOWED_REASONS: [&str; 8] = ["tmux_session_missing", "process_postmortem", "owner_exit", "sidecar", "integration", "test", "raw_terminal", "terminal_observation"];
const SIGNALS: [&str; 7] = ["SIGTERM", "SIGHUP", "SIGINT", "SIGKILL", "EXIT", "MANUAL", "UNKNOWN"];

/// 원본 `ObserveTerminalRequest`.
#[derive(Clone, Debug)]
pub struct Observe {
    pub session_id: String,
    pub owner_generation: String,
    pub state_dir: String,
    pub socket_key: String,
    pub observer: &'static str,
    pub observed_at: String,
    pub signal: &'static str,
    pub exit_code: Option<i64>,
    pub exit_kind: String,
    pub reason: String,
    pub operator_dispatch_id: Option<String>,
}

fn has_only_keys(o: &Map<String, Value>, allowed: &[&str]) -> bool {
    o.keys().all(|k| allowed.contains(&k.as_str()))
}

fn str_of<'a>(o: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    o.get(k).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// 원본 `isValidOwnerIntent`.
pub fn is_valid_intent(intent: &Value, request: Option<&Observe>) -> bool {
    let Some(o) = intent.as_object() else { return false };
    const KEYS: [&str; 10] = ["schema_version", "intent_id", "generation", "session_id", "server_key", "expected_terminal", "dispatch_id", "created_at", "expires_at", "state"];
    if !has_only_keys(o, &KEYS) || o.get("schema_version").and_then(Value::as_i64) != Some(1) {
        return false;
    }
    let terminal_ok = o.get("expected_terminal").and_then(Value::as_object).is_some_and(|t| {
        has_only_keys(t, &["signal", "result"]) && t.get("signal").and_then(Value::as_str) == Some("SIGTERM") && t.get("result").and_then(Value::as_str) == Some("owner_term_then_session_cleanup")
    });
    let (Some(created), Some(expires)) = (str_of(o, "created_at"), str_of(o, "expires_at")) else { return false };
    if ["intent_id", "generation", "session_id", "server_key", "dispatch_id"].iter().any(|k| str_of(o, k).is_none()) || !terminal_ok || str_of(o, "state") != Some("pending") {
        return false;
    }
    let (Some(created_at), Some(expires_at)) = (parse_ms(created), parse_ms(expires)) else { return false };
    if created_at > expires_at {
        return false;
    }
    let Some(r) = request else { return true };
    let Some(observed) = parse_ms(&r.observed_at) else { return false };
    created_at <= observed
        && observed < expires_at
        && str_of(o, "generation") == Some(&r.owner_generation)
        && str_of(o, "session_id") == Some(&r.session_id)
        && str_of(o, "server_key") == Some(&r.socket_key)
        && r.operator_dispatch_id.is_some()
        && str_of(o, "dispatch_id") == r.operator_dispatch_id.as_deref()
        && r.signal == "SIGTERM"
}

/// 원본 `isValidOwnerVerdict`.
pub fn is_valid_verdict(verdict: &Value, request: Option<&Observe>) -> bool {
    let Some(o) = verdict.as_object() else { return false };
    const KEYS: [&str; 13] = ["schema_version", "generation", "session_id", "server_key", "observed_at", "signal", "exit_code", "result", "observer", "classification", "reason", "intent_id", "dedupe_key"];
    if !has_only_keys(o, &KEYS) || o.get("schema_version").and_then(Value::as_i64) != Some(1) {
        return false;
    }
    let (Some(generation), Some(session_id), Some(_), Some(observed), Some(signal), Some(result), Some(observer), Some(class), Some(reason)) =
        (str_of(o, "generation"), str_of(o, "session_id"), str_of(o, "server_key"), str_of(o, "observed_at"), str_of(o, "signal"), str_of(o, "result"), str_of(o, "observer"), str_of(o, "classification"), str_of(o, "reason"))
    else {
        return false;
    };
    let exit_ok = match o.get("exit_code") {
        Some(Value::Null) => true,
        Some(v) => v.as_i64().is_some(),
        None => false,
    };
    let intent_id = o.get("intent_id");
    if !is_canonical_utc(observed)
        || !SIGNALS.contains(&signal)
        || !exit_ok
        || result.len() > 64
        || !["sidecar", "raw_monitor"].contains(&observer)
        || !["expected_operator_shutdown", "unexpected_owner_loss", "non_operator_cleanup"].contains(&class)
        || !ALLOWED_REASONS.contains(&reason)
        || intent_id.is_some_and(|v| v.as_str().is_none_or(str::is_empty))
        || str_of(o, "dedupe_key") != Some(&format!("owner-loss:{session_id}:{generation}"))
    {
        return false;
    }
    let expected = class == "expected_operator_shutdown";
    if (expected && (signal != "SIGTERM" || result != "owner_term_then_session_cleanup" || intent_id.is_none()))
        || (!expected && intent_id.is_some())
        || (class == "non_operator_cleanup" && result != "cleanup")
        || (class == "unexpected_owner_loss" && !ALLOWED_EXIT_KINDS.contains(&result) && result != "unknown_terminal")
    {
        return false;
    }
    request.is_none_or(|r| generation == r.owner_generation && session_id == r.session_id && str_of(o, "server_key") == Some(&r.socket_key))
}

/// 원본 `isExpectedOwnerTerminal`(감독자 색인이 없는 Linux 세대).
fn is_expected_terminal(paths: &Paths, intent: Option<&Value>, request: &Observe) -> bool {
    match fs::symlink_metadata(&paths.supervisor_index_file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => intent.is_some_and(|i| is_valid_intent(i, Some(request))),
        _ => false,
    }
}

fn normalize(request: &Observe) -> Observe {
    let mut r = request.clone();
    if !ALLOWED_EXIT_KINDS.contains(&r.exit_kind.as_str()) {
        r.exit_kind = "unknown_terminal".into();
    }
    if !ALLOWED_REASONS.contains(&r.reason.as_str()) {
        r.reason = "terminal_observation".into();
    }
    r
}

fn observation_json(o: &Observe) -> Value {
    let mut m = Map::new();
    m.insert("schema_version".into(), json!(1));
    m.insert("op".into(), json!("observe_terminal"));
    m.insert("session_id".into(), json!(o.session_id));
    m.insert("owner_generation".into(), json!(o.owner_generation));
    m.insert("state_dir".into(), json!(o.state_dir));
    m.insert("socket_key".into(), json!(o.socket_key));
    m.insert("observer".into(), json!(o.observer));
    m.insert("observed_at".into(), json!(o.observed_at));
    m.insert("signal".into(), json!(o.signal));
    m.insert("exit_code".into(), json!(o.exit_code));
    m.insert("exit_kind".into(), json!(o.exit_kind));
    m.insert("reason".into(), json!(o.reason));
    if let Some(d) = &o.operator_dispatch_id {
        m.insert("operator_dispatch_id".into(), json!(d));
    }
    Value::Object(m)
}

fn observation_from_json(v: &Value) -> Option<Observe> {
    let o = v.as_object()?;
    let signal = SIGNALS.iter().find(|s| Some(**s) == o.get("signal").and_then(Value::as_str))?;
    let observer = ["sidecar", "raw_monitor"].into_iter().find(|s| Some(*s) == o.get("observer").and_then(Value::as_str))?;
    Some(Observe {
        session_id: str_of(o, "session_id")?.into(),
        owner_generation: str_of(o, "owner_generation")?.into(),
        state_dir: str_of(o, "state_dir")?.into(),
        socket_key: str_of(o, "socket_key")?.into(),
        observer,
        observed_at: str_of(o, "observed_at").filter(|t| is_canonical_utc(t))?.into(),
        signal,
        exit_code: match o.get("exit_code")? {
            Value::Null => None,
            v => Some(v.as_i64()?),
        },
        exit_kind: str_of(o, "exit_kind")?.into(),
        reason: str_of(o, "reason")?.into(),
        operator_dispatch_id: match o.get("operator_dispatch_id") {
            None => None,
            Some(v) => Some(v.as_str().filter(|s| !s.is_empty())?.to_string()),
        },
    })
}

fn publish_incident(file: &str, incident: &Value) -> Result<(), String> {
    match owner::create_new_json(file, incident, true) {
        Ok(()) => owner::fsync_dir(&parent(file)).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let existing = owner::read_json(file).ok_or("immutable_record_corrupt")?;
            if serde_json::to_string(&existing).ok() != serde_json::to_string(incident).ok() { Err("immutable_record_conflict".into()) } else { Ok(()) }
        }
        Err(e) => Err(e.to_string()),
    }
}

fn parent(file: &str) -> String {
    std::path::Path::new(file).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| ".".into())
}

fn incident_for(v: &Value) -> Value {
    json!({"schema_version": 1, "generation": v["generation"], "session_id": v["session_id"], "dedupe_key": v["dedupe_key"], "created_at": v["observed_at"], "classification": "unexpected_owner_loss"})
}

/// 원본 `publishCurrentVerdictAlias`.
fn publish_alias(paths: &Paths, verdict: &Value) -> Result<(), String> {
    let current = owner::read_json(&paths.generation_file);
    let ok = current.as_ref().is_some_and(|c| c["schema_version"] == json!(1) && c["session_id"] == verdict["session_id"] && c["generation"] == verdict["generation"]);
    if !ok {
        return Err("generation_mismatch".into());
    }
    let mut alias = verdict.as_object().cloned().unwrap_or_default();
    alias.insert("owner_generation".into(), verdict["generation"].clone());
    owner::atomic_write(&paths.verdict_alias_file, &Value::Object(alias)).map_err(|e| e.to_string())
}

/// 원본 `reconcileTerminalArtifacts`.
fn reconcile(paths: &Paths, verdict: &Value) -> Result<Value, String> {
    if verdict["classification"] == json!("expected_operator_shutdown") && verdict.get("intent_id").is_some()
        && let Some(intent) = owner::read_json(&paths.intent_file)
            && intent["intent_id"] == verdict["intent_id"] {
                fs::rename(&paths.intent_file, format!("{}.consumed", paths.intent_file)).map_err(|_| "owner_intent_consumption_failed".to_string())?;
            }
    if verdict["classification"] == json!("unexpected_owner_loss") {
        publish_incident(&paths.incident_file, &incident_for(verdict))?;
    }
    publish_alias(paths, verdict)?;
    let _ = fs::remove_file(&paths.journal_file);
    Ok(verdict.clone())
}

/// 원본 `publishImmutableVerdict`: 이미 있으면 유효한 기존 판정이 이긴다.
fn publish_verdict(file: &str, verdict: &Value, request: &Observe) -> Result<Value, String> {
    match owner::create_new_json(file, verdict, true) {
        Ok(()) => {
            owner::fsync_dir(&parent(file)).map_err(|e| e.to_string())?;
            Ok(verdict.clone())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let existing = owner::read_json(file).ok_or("immutable_record_corrupt")?;
            if !is_valid_verdict(&existing, Some(request)) {
                return Err("immutable_record_conflict".into());
            }
            Ok(existing)
        }
        Err(e) => Err(e.to_string()),
    }
}

/// 원본 `observeOwnerTerminal`: 판정을 정확히 하나 발행한다. 이미 유효한 판정이 있으면 그것이 이긴다.
pub fn observe_terminal(request: &Observe) -> Result<Value, String> {
    let paths = lifecycle_paths(&request.state_dir, &request.session_id, &request.owner_generation);
    let mut observation = normalize(request);
    let started = std::time::Instant::now();
    let mut deadline = std::time::Duration::from_millis(250);
    let lock = loop {
        let current = owner::read_json(&paths.generation_file);
        if current.as_ref().and_then(|c| c.get("generation")).and_then(Value::as_str) != Some(&request.owner_generation) {
            return Err("generation_mismatch".into());
        }
        if let Some(l) = owner::acquire_lock(&paths, 0, false) {
            break l;
        }
        // 원본 `relayInFlight`(릴레이 기록이 보이면 대기 한도를 3초로 늘린다).
        if started.elapsed() >= deadline && (fs::symlink_metadata(&paths.relay_pending_file).is_ok() || fs::symlink_metadata(&paths.relay_file).is_ok()) {
            deadline = std::time::Duration::from_millis(3_000);
        }
        if started.elapsed() >= deadline {
            return Err("verdict_lock_contended".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let result = (|| -> Result<Value, String> {
        let current = owner::read_json(&paths.generation_file);
        if current.as_ref().and_then(|c| c.get("generation")).and_then(Value::as_str) != Some(&request.owner_generation) {
            return Err("generation_mismatch".into());
        }
        if let Some(published) = owner::read_json(&paths.verdict_file)
            && is_valid_verdict(&published, Some(request)) {
                return reconcile(&paths, &published);
            }
        if let Some(journal) = owner::read_json(&paths.journal_file)
            && journal.get("schema_version") == Some(&json!(1))
                && let Some(rec) = journal.get("observation").and_then(observation_from_json)
                    && rec.session_id == request.session_id && rec.owner_generation == request.owner_generation && rec.state_dir == request.state_dir && rec.socket_key == request.socket_key {
                        observation = normalize(&rec);
                    }
        owner::atomic_write(&paths.journal_file, &json!({"schema_version": 1, "observation": observation_json(&observation), "token": uuid::Uuid::new_v4().to_string()})).map_err(|e| e.to_string())?;
        let intent = owner::read_json(&paths.intent_file);
        let expected = is_expected_terminal(&paths, intent.as_ref(), &observation);
        let class = if expected {
            "expected_operator_shutdown"
        } else if observation.exit_kind == "cleanup" {
            "non_operator_cleanup"
        } else {
            "unexpected_owner_loss"
        };
        let mut v = Map::new();
        v.insert("schema_version".into(), json!(1));
        v.insert("generation".into(), json!(observation.owner_generation));
        v.insert("session_id".into(), json!(observation.session_id));
        v.insert("server_key".into(), json!(observation.socket_key));
        v.insert("observed_at".into(), json!(observation.observed_at));
        v.insert("signal".into(), json!(observation.signal));
        v.insert("exit_code".into(), json!(observation.exit_code));
        v.insert("result".into(), json!(if expected { "owner_term_then_session_cleanup".to_string() } else { observation.exit_kind.clone() }));
        v.insert("observer".into(), json!(observation.observer));
        v.insert("classification".into(), json!(class));
        v.insert("reason".into(), json!(observation.reason));
        if let (true, Some(i)) = (expected, &intent) {
            v.insert("intent_id".into(), i["intent_id"].clone());
        }
        v.insert("dedupe_key".into(), json!(format!("owner-loss:{}:{}", observation.session_id, observation.owner_generation)));
        let verdict = Value::Object(v);
        let winner = match publish_verdict(&paths.verdict_file, &verdict, &observation) {
            Ok(w) => w,
            Err(e) => {
                if class == "unexpected_owner_loss" {
                    publish_incident(&paths.incident_file, &incident_for(&verdict))?;
                }
                return Err(e);
            }
        };
        if winner != verdict {
            return reconcile(&paths, &winner);
        }
        if let (true, Some(_)) = (expected, &intent)
            && let Err(e) = fs::rename(&paths.intent_file, format!("{}.consumed", paths.intent_file)) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    return Err("owner_intent_consumption_failed".into());
                }
                let consumed = owner::read_json(&format!("{}.consumed", paths.intent_file));
                if !consumed.is_some_and(|c| is_valid_intent(&c, Some(&observation))) {
                    return Err("owner_intent_consumption_failed".into());
                }
            }
        if class == "unexpected_owner_loss" {
            publish_incident(&paths.incident_file, &incident_for(&verdict))?;
        }
        publish_alias(&paths, &verdict)?;
        let _ = fs::remove_file(&paths.journal_file);
        Ok(verdict)
    })();
    drop(lock);
    result
}

/// 원본 `ExactOwnerCloseRequest`.
pub struct CloseRequest {
    pub state_dir: String,
    pub session_id: String,
    pub generation: String,
    pub server_key: String,
    pub pid: i64,
    pub start_time: String,
    pub dispatch_id: String,
    pub created_at: String,
    pub expires_at: String,
}

fn is_current_generation(state_dir: &str, session_id: &str, generation: &str) -> bool {
    owner::read_json(&lifecycle_paths(state_dir, session_id, generation).generation_file).and_then(|c| c.get("generation").and_then(Value::as_str).map(str::to_string)).as_deref() == Some(generation)
}

/// 원본 `createOwnerIntent`.
fn create_intent(r: &CloseRequest) -> Result<Value, String> {
    let intent = json!({
        "schema_version": 1, "intent_id": uuid::Uuid::new_v4().to_string(), "state": "pending",
        "generation": r.generation, "session_id": r.session_id, "server_key": r.server_key,
        "expected_terminal": {"signal": "SIGTERM", "result": "owner_term_then_session_cleanup"},
        "dispatch_id": r.dispatch_id, "created_at": r.created_at, "expires_at": r.expires_at,
    });
    if !is_valid_intent(&intent, None) {
        return Err("owner_intent_invalid".into());
    }
    let paths = lifecycle_paths(&r.state_dir, &r.session_id, &r.generation);
    if !owner::ensure_dir(&paths.root) {
        return Err("owner_lifecycle_root_unsafe".into());
    }
    for suffix in ["", ".consumed", ".cancelled", ".expired", ".invalidated"] {
        if fs::metadata(format!("{}{suffix}", paths.intent_file)).is_ok() {
            return Err("owner_intent_replay".into());
        }
    }
    match owner::create_new_json(&paths.intent_file, &intent, true) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Err("owner_intent_replay".into()),
        Err(e) => return Err(e.to_string()),
    }
    owner::fsync_dir(&paths.root).map_err(|e| e.to_string())?;
    Ok(intent)
}

/// 원본 `closeExactTmuxOwner`(커널 신호 경로). `read_start_time`은 소유자 pid의 현재 시작 시각, `send_sigterm`은 정확한 소유자에게
/// SIGTERM을 보내고 그 종료를 기다려 `observe_terminal`로 판정을 내는 쪽, `wait_verdict`는 판정을 기다리는 쪽, `cleanup_session`은 보호된 세션 정리.
pub struct CloseDeps<'a> {
    pub read_start_time: &'a dyn Fn(i64) -> Option<String>,
    pub send_sigterm: &'a mut dyn FnMut(i64) -> Result<(), String>,
    pub wait_verdict: &'a mut dyn FnMut(&Value) -> Option<Value>,
    pub cleanup_session: &'a mut dyn FnMut() -> Result<(), String>,
}

pub fn close_exact_owner(request: &CloseRequest, deps: CloseDeps) -> Result<Value, String> {
    let paths = lifecycle_paths(&request.state_dir, &request.session_id, &request.generation);
    let lock = owner::acquire_lock(&paths, 7_000, false).ok_or_else(|| "generation_lock_contended".to_string())?;
    let rename_to = |suffix: &str| {
        let _ = fs::rename(&paths.intent_file, format!("{}{suffix}", paths.intent_file));
    };
    let intent = (|| -> Result<Value, String> {
        if (deps.read_start_time)(request.pid).as_deref() != Some(&request.start_time) {
            return Err("owner_pid_identity_mismatch".into());
        }
        if !is_current_generation(&request.state_dir, &request.session_id, &request.generation) {
            return Err("owner_generation_mismatch".into());
        }
        let intent = create_intent(request)?;
        if !is_current_generation(&request.state_dir, &request.session_id, &request.generation) {
            rename_to(".cancelled");
            return Err("owner_generation_mismatch".into());
        }
        if intent["expires_at"].as_str().and_then(parse_ms).is_none_or(|e| e <= chrono::Utc::now().timestamp_millis()) {
            rename_to(".expired");
            return Err("owner_term_verdict_timeout".into());
        }
        let sent = (|| -> Result<(), String> {
            if (deps.read_start_time)(request.pid).as_deref() != Some(&request.start_time) {
                return Err("owner_pid_identity_mismatch".into());
            }
            if !is_current_generation(&request.state_dir, &request.session_id, &request.generation) {
                return Err("owner_generation_mismatch".into());
            }
            (deps.send_sigterm)(request.pid)
        })();
        if let Err(e) = sent {
            rename_to(".cancelled");
            return Err(e);
        }
        Ok(intent)
    })();
    drop(lock);
    let intent = intent?;
    let verdict = (deps.wait_verdict)(&intent);
    match verdict {
        Some(v) if v.get("intent_id") == intent.get("intent_id") && v["classification"] == json!("expected_operator_shutdown") => {
            (deps.cleanup_session)()?;
            Ok(v)
        }
        _ => {
            rename_to(".expired");
            Err("owner_term_verdict_timeout".into())
        }
    }
}

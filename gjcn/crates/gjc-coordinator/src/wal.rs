//! 정식(canonical) 상태: 네임스페이스 레지스트리와 세션 WAL(`sessions/<id>/transaction.v1.json`). 원본 `question-state.ts`.
//!
//! 모든 값은 `serde_json::Value`(키 순서 보존)로 다룬다. 원본의 `JSON.stringify` 다이제스트와 파일 바이트가 키 삽입 순서에 달려 있기 때문이다.
//! 전사 검증(`assertTransaction`)은 형태·식별자·상태 어휘와 요청·턴 연결의 핵심 불변식만 옮겼다(원본 708-1300의 전수 검증은 아님; PROGRESS S3 '남은 차이').

use std::path::{Path, PathBuf};

use gjc_sdk_state::durability::{ensure_dir, write_atomic};
use gjc_sdk_state::file_lock::{FileLockOptions, with_file_lock};
use gjc_sdk_state::js::js_json;
use serde_json::{Map, Value, json};

use crate::errors::Failure;
use crate::journal::now_iso;
use crate::public::sha256_hex;
use crate::state::StatePaths;
use crate::util::valid_session_id;

pub const MAX_NORMAL_BYTES: usize = 1024 * 1024;
pub const EMERGENCY_BYTES: usize = 128 * 1024;
pub const RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;
pub const ACTIVE_TURN_STATUSES: [&str; 4] = ["delivering", "active", "waiting_for_answer", "completing"];
pub const TERMINAL_TURN_STATUSES: [&str; 4] = ["completed", "failed", "cancelled", "superseded"];
pub const LIVE_OR_QUEUED: [&str; 5] = ["queued", "delivering", "active", "waiting_for_answer", "completing"];

pub fn failure(error: impl std::fmt::Display) -> Failure {
    Failure::message(error.to_string())
}

pub fn stringify(value: &Value) -> String {
    js_json(value, None)
}

pub fn digest_of(value: &Value) -> String {
    sha256_hex(&stringify(value))
}

/// JS `Date.parse`의 ISO 문자열 부분집합(`Z`로 끝나는 `YYYY-MM-DDTHH:MM:SS(.mmm)Z`). 실패는 `None`(NaN).
pub fn parse_iso_ms(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() < 20 || !text.ends_with('Z') || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' || bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let num = |a: usize, b: usize| text.get(a..b)?.parse::<i64>().ok();
    let (year, month, day) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (hour, minute, second) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    let millis = if bytes[19] == b'.' {
        let frac = text.get(20..text.len() - 1)?;
        if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let mut padded = frac.to_string();
        padded.truncate(3);
        while padded.len() < 3 {
            padded.push('0');
        }
        padded.parse::<i64>().ok()?
    } else if bytes.len() == 20 {
        0
    } else {
        return None;
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    // civil → days (Howard Hinnant).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 24 + hour) * 60 + minute) * 60_000 + second * 1000 + millis)
}

/// `Date.now()`.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// `new Date(ms).toISOString()`.
pub fn iso_of_ms(ms: i64) -> String {
    let (secs, millis) = (ms.div_euclid(1000), ms.rem_euclid(1000));
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

pub fn namespace_id(paths: &StatePaths) -> String {
    paths.root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

pub fn transaction_path(paths: &StatePaths, session_id: &str) -> Result<PathBuf, Failure> {
    if !valid_session_id(session_id) {
        return Err(Failure::message("state_corrupt"));
    }
    Ok(paths.sessions.join(session_id).join("transaction.v1.json"))
}

pub fn transaction_lock_path(paths: &StatePaths, session_id: &str) -> Result<PathBuf, Failure> {
    if !valid_session_id(session_id) {
        return Err(Failure::message("state_corrupt"));
    }
    Ok(paths.sessions.join(session_id).join("transaction.lock"))
}

fn lock<T>(file: &Path, operation: impl FnOnce() -> Result<T, Failure>) -> Result<T, Failure> {
    with_file_lock(file, &FileLockOptions::default(), operation).map_err(failure)?
}

pub fn write_json(file: &Path, value: &Value) -> Result<(), Failure> {
    write_atomic(file, &stringify(value)).map_err(failure)
}

/// 원본 `readJson`(registry·history): 없으면 `None`, 깨졌으면 `state_corrupt`.
pub fn read_json_strict(file: &Path) -> Result<Option<Value>, Failure> {
    match std::fs::read(file) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|_| Failure::message("state_corrupt")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(failure(e)),
    }
}

/// 원본 `readTransactionJson`: 객체가 아닌 뿌리도 `state_corrupt`.
pub fn read_transaction_json(file: &Path) -> Result<Option<Value>, Failure> {
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(failure(e)),
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(value) if value.is_object() => Ok(Some(value)),
        _ => Err(Failure::message("state_corrupt")),
    }
}

pub fn str_of<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

pub fn map_mut<'a>(value: &'a mut Value, key: &str) -> &'a mut Map<String, Value> {
    let slot = value.as_object_mut().expect("object").entry(key.to_string()).or_insert_with(|| json!({}));
    if !slot.is_object() {
        *slot = json!({});
    }
    slot.as_object_mut().expect("object")
}

// ───────── 레지스트리 ─────────

fn registry_checked(paths: &StatePaths) -> Result<Value, Failure> {
    let registry = read_json_strict(&paths.registry)?;
    match registry {
        Some(registry) if registry.get("schema_version") == Some(&json!(1)) && str_of(&registry, "namespace_id") == Some(namespace_id(paths).as_str()) => Ok(registry),
        _ => Err(Failure::message("state_corrupt")),
    }
}

/// 원본 `withNamespaceRegistry`: 잠금 안에서 읽고(누락 칸은 채우고) 연산한 뒤 원자적으로 다시 쓴다. 연산이 실패하면 쓰지 않는다.
pub fn with_namespace_registry<T>(paths: &StatePaths, operation: impl FnOnce(&mut Value) -> Result<T, Failure>) -> Result<T, Failure> {
    ensure_dir(&paths.root).map_err(failure)?;
    lock(&paths.registry_lock, || {
        let mut registry = registry_checked(paths)?;
        {
            let object = registry.as_object_mut().expect("object");
            object.entry("roster").or_insert_with(|| json!({}));
            object.entry("scheduler_revision").or_insert_with(|| json!(0));
            object.entry("scheduler_cursor").or_insert_with(|| json!(""));
            object.entry("retained_sessions").or_insert_with(|| json!({}));
            object.entry("delivery_discovery_cursor").or_insert_with(|| json!("@session:"));
        }
        let result = operation(&mut registry)?;
        write_json(&paths.registry, &registry)?;
        Ok(result)
    })
}

/// 레지스트리를 잠금 안에서 읽기만 한다(원본 `readSchedulerRoster`·`readDeliveryDiscoveryCursor` 등).
pub fn read_registry_locked<T>(paths: &StatePaths, project: impl FnOnce(&Value) -> T) -> Result<T, Failure> {
    ensure_dir(&paths.root).map_err(failure)?;
    lock(&paths.registry_lock, || Ok(project(&registry_checked(paths)?)))
}

fn roster_active(transaction: &Value) -> bool {
    let canonical = &transaction["canonical"];
    !canonical["queue"]["active_turn_id"].is_null()
        || canonical["turns"].as_object().is_some_and(|turns| turns.values().any(|turn| turn["status"].as_str().is_some_and(|s| LIVE_OR_QUEUED.contains(&s))))
        || canonical["desired_session_state"] == "needs_user_input"
}

fn roster_entry(session_id: &str, transaction: &Value, active: bool, dirty: bool) -> Value {
    json!({
        "session_id": session_id,
        "revision": transaction["revision"],
        "digest": digest_of(&transaction["canonical"]["queue"]),
        "active": active,
        "dirty": dirty,
        "updated_at": now_iso(),
    })
}

/// 원본 `ensureSchedulerRoster`.
pub fn ensure_scheduler_roster(paths: &StatePaths, session_id: &str) -> Result<(), Failure> {
    let Some(transaction) = read_transaction_json(&transaction_path(paths, session_id)?)? else { return Ok(()) };
    with_namespace_registry(paths, |registry| {
        let existing_dirty = registry["roster"].get(session_id).and_then(|e| e.get("dirty")).and_then(Value::as_bool);
        let revision = transaction["revision"].as_i64().unwrap_or(0);
        let current = registry["scheduler_revision"].as_i64().unwrap_or(0);
        registry["scheduler_revision"] = json!(current.max(revision));
        let entry = roster_entry(session_id, &transaction, roster_active(&transaction), existing_dirty.unwrap_or(false));
        map_mut(registry, "roster").insert(session_id.to_string(), entry);
        Ok(())
    })
}

/// 원본 `readSchedulerRoster`의 roster 쪽: session_id 순.
pub fn read_roster_ids(paths: &StatePaths) -> Result<Vec<String>, Failure> {
    read_registry_locked(paths, |registry| {
        let mut ids: Vec<String> = registry["roster"].as_object().map(|r| r.values().filter_map(|e| str_of(e, "session_id").map(String::from)).collect()).unwrap_or_default();
        ids.sort();
        ids
    })
}

pub fn advance_delivery_cursor(paths: &StatePaths, cursor: &str) -> Result<(), Failure> {
    with_namespace_registry(paths, |registry| {
        registry["delivery_discovery_cursor"] = json!(cursor);
        Ok(())
    })
}

// ───────── 정규화·검증 ─────────

fn public_delivery_for(event: &Value) -> Value {
    let id = |event: &Value| str_of(event, "public_event_id").filter(|s| !s.is_empty()).or_else(|| str_of(event, "id")).unwrap_or("").to_string();
    if let Some(candidate) = event.get("public_delivery").filter(|c| c.is_object()) {
        let state = str_of(candidate, "state");
        let candidate_id = str_of(candidate, "public_event_id").filter(|s| !s.is_empty());
        let top_id = str_of(event, "public_event_id").filter(|s| !s.is_empty());
        if matches!(state, Some("pending" | "claimed" | "acknowledged")) && (candidate_id.is_some() || top_id.is_some()) {
            let safe_int = |v: Option<&Value>| v.and_then(Value::as_i64).map(|n| json!(n)).unwrap_or(Value::Null);
            let text = |key: &str| candidate.get(key).filter(|v| v.is_string()).cloned().unwrap_or(Value::Null);
            return json!({
                "public_event_id": candidate_id.map(String::from).or_else(|| top_id.map(String::from)).unwrap_or_else(|| id(event)),
                "state": state.unwrap_or("pending"),
                "claim_fence": safe_int(candidate.get("claim_fence")),
                "claim_expires_at": text("claim_expires_at"),
                "journal_seq": safe_int(candidate.get("journal_seq")),
                "acknowledged_at": text("acknowledged_at"),
            });
        }
    }
    json!({"public_event_id": id(event), "state": "pending", "claim_fence": null, "claim_expires_at": null, "journal_seq": null, "acknowledged_at": null})
}

/// 원본 `normalizeOutbox`.
pub fn normalize_outbox(transaction: &mut Value) {
    let Some(outbox) = transaction.get_mut("outbox").and_then(Value::as_object_mut) else { return };
    for event in outbox.values_mut() {
        if str_of(event, "public_event_id").is_none_or(str::is_empty) {
            let id = str_of(event, "id").unwrap_or("").to_string();
            event["public_event_id"] = json!(id);
        }
        let delivery = public_delivery_for(event);
        event["public_delivery"] = delivery;
    }
}

/// 전사 검증의 핵심 불변식(원본 `assertTransaction`의 부분집합). 어긋나면 `state_corrupt`.
pub fn assert_transaction(transaction: &Value, namespace: &str, session_id: &str) -> Result<(), Failure> {
    let corrupt = || Failure::message("state_corrupt");
    let record = |v: &Value| v.is_object();
    let safe_id = |v: Option<&str>| v.is_some_and(|s| !s.is_empty() && s.len() <= 128 && s.as_bytes()[0].is_ascii_alphanumeric() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-')));
    if transaction.get("schema_version") != Some(&json!(1)) || str_of(transaction, "namespace_id") != Some(namespace) || str_of(transaction, "session_id") != Some(session_id) {
        return Err(corrupt());
    }
    if !transaction["revision"].as_i64().is_some_and(|r| r >= 1) || !str_of(transaction, "creation_intent_digest").is_some_and(|d| d.len() == 64) {
        return Err(corrupt());
    }
    let canonical = &transaction["canonical"];
    let (session, turns) = (&canonical["session"], &canonical["turns"]);
    if !record(session) || !record(turns) || !record(&canonical["queue"]) || !record(&canonical["reports"]) || !record(&canonical["questions"]) || !record(&canonical["gate_authorities"]) {
        return Err(corrupt());
    }
    if str_of(session, "session_id") != Some(session_id) || str_of(session, "namespace_id") != Some(namespace) || !record(&session["broker"]) {
        return Err(corrupt());
    }
    if !matches!(str_of(canonical, "desired_session_state"), Some("booting" | "prepared" | "ready_for_input" | "running" | "needs_user_input" | "completed" | "errored" | "stale" | "unknown")) {
        return Err(corrupt());
    }
    let statuses = ["queued", "delivering", "active", "waiting_for_answer", "completing", "completed", "failed", "cancelled", "superseded"];
    for (turn_id, turn) in turns.as_object().into_iter().flatten() {
        if !safe_id(Some(turn_id)) || str_of(turn, "turn_id") != Some(turn_id) || str_of(turn, "session_id") != Some(session_id) || !str_of(turn, "status").is_some_and(|s| statuses.contains(&s)) {
            return Err(corrupt());
        }
        if !record(&turn["delivery"]) || !record(&turn["prompt"]) || !turn["question_ids"].is_array() || !turn["evidence"].is_array() {
            return Err(corrupt());
        }
    }
    let queue = &canonical["queue"];
    if !queue["ordered_turn_ids"].is_array() {
        return Err(corrupt());
    }
    if let Some(active) = queue["active_turn_id"].as_str()
        && turns.get(active).is_none()
    {
        return Err(corrupt());
    }
    let requests = &transaction["requests"];
    if !record(&requests["prompts"]) || !record(&requests["answers"]) || !record(&requests["operations"]) || !record(&transaction["outbox"]) || !record(&transaction["projection"]) || !record(&transaction["recovery"]) {
        return Err(corrupt());
    }
    let phases = ["claimed", "remote_started", "accepted", "linked", "terminal", "completed", "uncertain"];
    for request in requests["prompts"].as_object().into_iter().flat_map(|p| p.values()) {
        if !str_of(request, "phase").is_some_and(|p| phases.contains(&p)) {
            return Err(corrupt());
        }
    }
    Ok(())
}

//! 정식 WAL이 없는(등록 세션이 없는) 이름공간에서의 읽기 도구. 원본 `server.ts` 8938-9342(list_questions·read_coordination_status·watch_events),
//! 7086-7260(read_turn·await_turn), 1651-1670(`listJsonFiles`), 1742-1760(`capabilityFreeStatusValue`), 1816-1885(공개 이벤트).
//! 세션이 있으면 원본은 WAL 복구·재조정을 거치므로 이 모듈에 오지 못한다(호출부가 `nonempty_reason`으로 거절한다).

use std::path::Path;
use std::time::{Duration, Instant};

use gjc_sdk_state::durability::ensure_dir;
use serde_json::{Map, Value, json};

use crate::broker_read::{BrokerAccess, list_sessions};
use crate::errors::Failure;
use crate::journal::{read_snapshot, Snapshot};
use crate::policy::Config;
use crate::public::{bounded_public_value, RESPONSE_BYTE_CAP};
use crate::reports::{turn_file_exists, valid_turn_id};
use crate::state::StatePaths;
use crate::util::{js_trim, valid_session_id};

pub struct ReadCtx<'a> {
    pub config: &'a Config,
    pub paths: &'a StatePaths,
    pub access: &'a dyn BrokerAccess,
    pub cwd: &'a Path,
}

const WATCH_TIMEOUT_MAX_MS: f64 = 30_000.0;
const SCAN_CAP: usize = 10_000;
pub(crate) const STATUS_EVENT_LIMIT: usize = 100;

pub(crate) fn nullish(value: Option<&Value>) -> bool {
    matches!(value, None | Some(Value::Null))
}

/// 원본 `safeExternalId("session", value)`.
pub fn safe_session(value: Option<&Value>) -> Result<&str, Failure> {
    match value {
        Some(Value::String(id)) if valid_session_id(id) => Ok(id),
        _ => Err(Failure::message("invalid_session_id")),
    }
}

/// 원본 `integerArg`: 숫자는 그대로, 문자열은 십진 숫자만, 그 밖은 NaN.
pub fn integer_arg(value: Option<&Value>) -> f64 {
    match value {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(text)) => {
            let trimmed = js_trim(text);
            if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) { trimmed.parse().unwrap_or(f64::NAN) } else { f64::NAN }
        }
        _ => f64::NAN,
    }
}

fn positive_or(value: f64, fallback: f64) -> f64 {
    if value.is_finite() && value > 0.0 { value } else { fallback }
}

pub fn bounded_watch_timeout(value: Option<&Value>) -> f64 {
    let parsed = integer_arg(value);
    if parsed == 0.0 { 0.0 } else { positive_or(parsed, 1000.0).min(WATCH_TIMEOUT_MAX_MS) }
}

pub(crate) fn bounded_event_limit(value: Option<&Value>) -> usize {
    let parsed = integer_arg(value);
    if !parsed.is_finite() || parsed <= 0.0 { 100 } else { parsed.min(100.0) as usize }
}

/// 원본 `eventCursor`.
pub(crate) fn event_cursor(value: Option<&Value>) -> Result<u64, Failure> {
    match value {
        None | Some(Value::Null) => Ok(0),
        Some(Value::Number(n)) => match n.as_f64() {
            Some(f) if f >= 0.0 && f.fract() == 0.0 && f <= 9_007_199_254_740_991.0 => Ok(f as u64),
            _ => Err(Failure::coded("invalid_input", "after_seq must be a non-negative integer.")),
        },
        Some(_) => Err(Failure::coded("invalid_input", "after_seq must be a non-negative integer.")),
    }
}

pub(crate) fn snapshot_unavailable() -> Value {
    json!({"ok": false, "error": {"code": "event_snapshot_unavailable", "message": "Coordinator event snapshot is unavailable."}})
}

/// 원본 `fixedEventSummary`.
fn fixed_summary(kind: &str) -> &'static str {
    if kind.starts_with("session.") {
        "Coordinator session lifecycle changed."
    } else if kind.starts_with("turn.") {
        "Coordinator turn lifecycle changed."
    } else if kind == "question.opened" {
        "A coordinator question is awaiting an answer."
    } else if kind == "question.answered" {
        "A coordinator question was answered."
    } else if kind == "report.written" {
        "A coordination report was recorded."
    } else if kind.starts_with("delegation.") {
        "A coordinator delegation was admitted."
    } else {
        "Coordinator event recorded."
    }
}

/// 원본 `publicCoordinatorEvent`.
pub(crate) fn public_event(event: &Value) -> Value {
    let mut out = Map::new();
    for key in ["schema_version", "seq", "id", "timestamp", "kind"] {
        out.insert(key.into(), event.get(key).cloned().unwrap_or(Value::Null));
    }
    for key in ["session_id", "turn_id", "question_id", "report_id"] {
        if let Some(value) = event.get(key).filter(|v| v.as_str().is_some_and(|s| !s.is_empty())) {
            out.insert(key.into(), value.clone());
        }
    }
    out.insert("summary".into(), json!(fixed_summary(event.get("kind").and_then(Value::as_str).unwrap_or(""))));
    Value::Object(out)
}

/// 이 이름공간에서 권한이 확인되는 이벤트: 정식 WAL이 없으므로 세션이 없는 이벤트뿐이다(원본 `authorizedCoordinatorEvents`).
fn authorized_events(snapshot: &Snapshot) -> Vec<&Value> {
    snapshot.events.iter().filter(|event| !event.get("session_id").is_some_and(Value::is_string)).collect()
}

pub(crate) fn mkdirs(paths: &StatePaths) -> Result<(), Failure> {
    for dir in ["events", "turns", "active-turns", "session-states"] {
        ensure_dir(&paths.projections.join(dir)).map_err(Failure::message)?;
    }
    Ok(())
}

/// 원본 `gjc_coordinator_watch_events`.
pub fn watch_events(ctx: &ReadCtx, args: &Value) -> Result<Value, Failure> {
    let timeout_ms = bounded_watch_timeout(args.get("timeout_ms"));
    let deadline = Instant::now() + Duration::from_secs_f64(timeout_ms / 1000.0);
    let limit = bounded_event_limit(args.get("limit"));
    let after = event_cursor(args.get("after_seq"))?;
    if !nullish(args.get("session_id")) {
        safe_session(args.get("session_id"))?;
        // 정식 WAL이 없으면 `ensureQuestionTransaction`이 `resource_gone`을 던지고, 삭제 기록도 없어 그대로 나간다.
        return Err(Failure::message("resource_gone"));
    }
    let event_types: Option<Vec<&str>> = args.get("event_types").and_then(Value::as_array).map(|items| items.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).collect()).filter(|v: &Vec<&str>| !v.is_empty());
    let matching = |snapshot: &Snapshot| -> Vec<Value> {
        authorized_events(snapshot)
            .into_iter()
            .filter(|event| event.get("seq").and_then(Value::as_u64).unwrap_or(0) > after)
            .filter(|event| event_types.as_ref().is_none_or(|types| types.contains(&event.get("kind").and_then(Value::as_str).unwrap_or(""))))
            .take(limit)
            .map(public_event)
            .collect()
    };
    let success = |events: Vec<Value>, watermark: u64, timed_out: bool| -> Value {
        let next = events.last().and_then(|e| e.get("seq").and_then(Value::as_u64)).unwrap_or_else(|| after.max(watermark));
        if next > watermark {
            return snapshot_unavailable();
        }
        json!({"ok": true, "events": events, "latest_seq": watermark, "next_after_seq": next, "timed_out": timed_out, "transport": {"mcp": "long_poll", "push_subscriptions": false}})
    };
    let Ok(mut snapshot) = read_snapshot(&ctx.paths.projections) else { return Ok(snapshot_unavailable()) };
    let cursor_ahead = |watermark: u64| json!({"ok": false, "reason": "cursor_ahead", "snapshot_watermark": watermark, "transport": {"mcp": "long_poll", "push_subscriptions": false}});
    if after > snapshot.watermark {
        return Ok(cursor_ahead(snapshot.watermark));
    }
    if Instant::now() >= deadline {
        return Ok(success(matching(&snapshot), snapshot.watermark, timeout_ms > 0.0));
    }
    snapshot = read_snapshot(&ctx.paths.projections)?;
    if after > snapshot.watermark {
        return Ok(cursor_ahead(snapshot.watermark));
    }
    let mut matched = matching(&snapshot);
    let mut timed_out = false;
    if matched.is_empty() && timeout_ms > 0.0 {
        while matched.is_empty() && Instant::now() < deadline {
            // 원본 `waitForCoordinatorEvents`는 감시할 디렉터리를 먼저 만든다. 감시 대신 짧게 쉬며 다시 읽는다.
            mkdirs(ctx.paths)?;
            std::thread::sleep(Duration::from_millis(20).min(deadline.saturating_duration_since(Instant::now())));
            if Instant::now() >= deadline {
                break;
            }
            snapshot = read_snapshot(&ctx.paths.projections)?;
            if after > snapshot.watermark {
                break;
            }
            matched = matching(&snapshot);
        }
        timed_out = matched.is_empty();
    }
    Ok(success(matched, snapshot.watermark, timed_out))
}

/// 원본 `listQuestions`: 이 이름공간에는 세션이 없어 `reconcileQuestions`가 `resource_gone`을 던진다.
pub fn list_questions(args: &Value) -> Result<Value, Failure> {
    safe_session(args.get("session_id"))?;
    Err(Failure::message("resource_gone"))
}

/// 원본 `readTurnPayload`의 이 이름공간 경로. 턴 projection이 있으면 `None`(S2b 길).
pub fn read_turn(ctx: &ReadCtx, args: &Value) -> Result<Option<Value>, Failure> {
    if !nullish(args.get("session_id")) {
        safe_session(args.get("session_id"))?;
    }
    match args.get("turn_id") {
        Some(Value::String(id)) if valid_turn_id(id) => {
            if turn_file_exists(&ctx.paths.projections, id) {
                return Ok(None);
            }
            Ok(Some(json!({"ok": false, "reason": "unknown_turn"})))
        }
        _ => Err(Failure::message("invalid_turn_id")),
    }
}

// ───────────────────────────── 투영 폴더 스캔 ─────────────────────────────

/// 원본 `listJsonFiles`(`listCoordinatorJsonFilesWithRetry`): 폴더가 없으면 빈 목록, 스캔이 불완전하면 실패한다.
pub fn scan_json_dir(dir: &Path) -> Result<Vec<Value>, Failure> {
    let incomplete = || Failure::message("coordinator_projection_scan_incomplete");
    let meta = match std::fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(Failure::message(e.to_string())),
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(incomplete());
    }
    let mut names: Vec<String> = std::fs::read_dir(dir).map_err(|e| Failure::message(e.to_string()))?.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    let mut candidates = Vec::new();
    for name in names {
        if !name.ends_with(".json") || name.starts_with('.') {
            continue;
        }
        match std::fs::symlink_metadata(dir.join(&name)) {
            Ok(meta) if meta.file_type().is_file() => candidates.push(name),
            _ => return Err(incomplete()),
        }
    }
    if candidates.len() > SCAN_CAP {
        return Err(incomplete());
    }
    let mut values = Vec::new();
    for name in candidates {
        let file = dir.join(&name);
        let bytes = std::fs::read(&file).map_err(|_| incomplete())?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|e| Failure::message(format!("invalid coordinator projection {}: {e}", file.display())))?;
        if !value.is_null() {
            values.push(value);
        }
    }
    Ok(values)
}

pub(crate) fn first_string(record: &Value, keys: &[&str]) -> Value {
    keys.iter().find_map(|key| record.get(*key).and_then(Value::as_str).filter(|s| !s.is_empty())).map_or(Value::Null, |s| json!(s))
}

/// 원본 `capabilityFreeStatusValue`.
pub(crate) fn capability_free(value: Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.into_iter().map(capability_free).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(key, _)| !matches!(key.to_lowercase().as_str(), "answer_binding" | "cwd" | "path" | "payload_ref" | "state_root"))
                .map(|(key, child)| (key, capability_free(child)))
                .collect(),
        ),
        other => other,
    }
}

pub(crate) fn bounded(value: &Value) -> Value {
    let mut remaining = RESPONSE_BYTE_CAP;
    bounded_public_value(value, &mut remaining, 0)
}

/// 원본 `gjc_coordinator_read_coordination_status`. 권한이 확인되는 세션이 없으므로 세션 관련 칸은 모두 비고, 세션 없는 보고와 이벤트만 나온다.
pub fn read_coordination_status(ctx: &ReadCtx, args: &Value) -> Result<Value, Failure> {
    if !nullish(args.get("session_id")) {
        safe_session(args.get("session_id"))?;
        return Err(Failure::message("resource_gone"));
    }
    // 브로커 목록은 결과에 쓰이지 않지만 원본은 먼저 읽고, 실패하면 그 오류가 나간다.
    list_sessions(ctx.access, ctx.config, None, ctx.cwd)?;
    let projections = &ctx.paths.projections;
    scan_json_dir(&projections.join("session-states"))?;
    scan_json_dir(&projections.join("turns"))?;
    let reports: Vec<Value> = scan_json_dir(&projections.join("reports"))?.into_iter().filter(|r| r.is_object() && r.get("session_id") == Some(&Value::Null)).collect();
    let snapshot = read_snapshot(projections)?;
    let journal: Vec<&Value> = authorized_events(&snapshot);
    let mut canonical: Vec<Value> = reports
        .iter()
        .map(|record| {
            json!({
                "schema_version": 1,
                "event_type": "coordination_report",
                "session_id": first_string(record, &["session_id", "sessionId"]),
                "turn_id": first_string(record, &["turn_id", "turnId", "current_turn_id", "last_turn_id"]),
                "question_id": null,
                "status": first_string(record, &["status", "state"]),
                "source": first_string(record, &["source"]),
                "updated_at": first_string(record, &["updated_at", "completed_at", "answered_at", "created_at", "registered_at"]),
            })
        })
        .collect();
    let time = |event: &Value| event.get("updated_at").and_then(Value::as_str).unwrap_or("").to_string();
    canonical.sort_by(|left, right| time(right).encode_utf16().cmp(time(left).encode_utf16()));
    canonical.truncate(STATUS_EVENT_LIMIT);
    let recent: Vec<Value> = journal[journal.len().saturating_sub(10)..]
        .iter()
        .map(|event| {
            let public = public_event(event);
            let mut row = Map::new();
            for key in ["seq", "id", "timestamp", "kind", "session_id", "turn_id", "question_id", "report_id", "summary"] {
                if let Some(value) = public.get(key) {
                    row.insert(key.into(), value.clone());
                }
            }
            Value::Object(row)
        })
        .collect();
    let mut namespace = Map::new();
    if let Some(profile) = &ctx.config.namespace.profile {
        namespace.insert("profile".into(), json!(profile));
    }
    if let Some(repo) = &ctx.config.namespace.repo {
        namespace.insert("repo".into(), json!(repo));
    }
    namespace.insert("identity".into(), json!(ctx.config.namespace.identity));
    Ok(capability_free(json!({
        "ok": true,
        "schema_version": 1,
        "namespace": namespace,
        "scope": {"session_id": null},
        "transport": {"mcp": "long_poll", "push_subscriptions": false},
        "summary": {
            "sessions": 0, "active_sessions": 0, "turns": 0, "active_turns": 0, "queued_turns": 0, "terminal_turns": 0,
            "questions": 0, "open_questions": 0, "reports": reports.len(), "questions_complete": true, "question_diagnostics": [],
        },
        "sessions": [],
        "session_states": [],
        "turns": [],
        "questions": [],
        "question_snapshots": [],
        "reports": reports.iter().map(bounded).collect::<Vec<_>>(),
        "events": canonical,
        "latest_event_seq": snapshot.watermark,
        "recent_events": recent,
    })))
}

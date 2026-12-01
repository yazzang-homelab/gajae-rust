//! `gjcn deep-interview <단계 동사>`: 심화 면접 상태의 단계적 JSON 전이(원본 `gjc-runtime/deep-interview-stage.ts`).
//!
//! - `stage --for <전이> --input '<json>'|@file`: 세션마다 하나뿐인 초안(`deep-interview-draft.json`)을 둔다.
//! - `check`: `apply`와 같은 병합을 미리 돌려 본다. 초안이 낡았으면 `ok=false`(종료 3).
//! - `apply`: 초안의 리비전·내용 해시가 지금 상태와 같을 때만 병합해 적는다(어긋나면 초안을 지우고 거절).
//! - `discard`·`read`·`write [--reset]`: 초안 지우기·상태 읽기·즉시 병합 쓰기.
//!
//! 병합은 원본 `mergeDeepInterviewEnvelope`(라운드는 지속 키로 무손실 병합, 사실은 id로 병합)와
//! `applyAmbiguityFloorToEnvelope`(결정적 모호도 하한)를 그대로 옮겼다. 모호도는 런타임이 정한다:
//! 최근 채점 라운드에서 끌어오고, 근거가 없으면 앞 값을 지킨다.
//!

use std::fs;
use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{AuditLine, CliOutcome, Store, approval, content_hash, now_iso, plus_fresh, write_json};

/// 원본 `DEEP_INTERVIEW_STAGE_VERBS`.
pub const VERBS: [&str; 8] = ["stage", "check", "apply", "discard", "read", "write", "clear", "handoff"];
const TRANSITIONS: [&str; 4] = ["initialize-context", "record-round", "update-facts", "merge-state"];
const SKILL: &str = "deep-interview";
const DRAFT_FILE: &str = "deep-interview-draft.json";
const MAX_INPUT_FILE_BYTES: u64 = 1_000_000;
const MAX_INITIAL_CONTEXT_LENGTH: usize = 50_000;
const MAX_USER_RESPONSE_LENGTH: usize = 10_000;
const MAX_STRUCTURED_RESPONSE_LENGTH: usize = 100_000;

/// 런타임만 쓰는 봉투 키(원본 `RUNTIME_OWNED_ENVELOPE_KEYS`).
const RUNTIME_OWNED_ENVELOPE_KEYS: [&str; 9] = ["current_phase", "active", "skill", "version", "state_revision", "source_state_revision", "receipt", "updated_at", "last_applied_draft_id"];
/// Round 0 기록기만 쓰는 `state.*` 키(원본 `RUNTIME_OWNED_STATE_KEYS`).
const RUNTIME_OWNED_STATE_KEYS: [&str; 4] = ["intent_contract", "intent_review", "execution_approval", "execution_approval_receipt"];
/// `state` 안에 있으면 안 되는 봉투 키(원본 `ENVELOPE_RESERVED_STATE_KEYS`).
const ENVELOPE_RESERVED_STATE_KEYS: [&str; 11] = ["state", "receipt", "skill", "version", "updated_at", "active", "current_phase", "state_revision", "source_state_revision", "last_applied_draft_id", "session_id"];
/// 위로 올라가 있으면 `state`로 옮기고 위에서는 지우는 필드(원본 `TRANSCRIPT_STATE_FIELDS`).
const TRANSCRIPT_STATE_FIELDS: [&str; 9] = ["rounds", "established_facts", "current_ambiguity", "ambiguity_floor", "topology", "ontology_snapshots", "auto_researched_rounds", "auto_answered_rounds", "architect_failures"];
/// `state`에 없을 때만 위에서 복사하는 필드(원본 `HOISTED_STATE_FIELDS`).
const HOISTED_STATE_FIELDS: [&str; 9] = ["initial_idea", "initial_context_summary", "codebase_context", "challenge_modes_used", "interview_id", "type", "language", "threshold", "threshold_source"];

const DISCARD_RESTAGE: &str = "fix the payload and re-stage (`gjc deep-interview discard` then `stage`)";
const RESTAGE: &str = "re-stage against current state: `gjc deep-interview stage --for <transition> --input '<json>'`";

/// 원본 `DeepInterviewStageError`: 종료 코드는 늘 2다.
struct StageError {
    code: &'static str,
    message: String,
    recovery: Option<&'static str>,
}

/// 원본 `withWorkflowStateLock(statePath, …)`: 단계·적용·버리기·직접 쓰기는 상태 파일 잠금 안에서 한다.
/// 잠금 오류는 단계 오류가 아니라 일반 오류다(원본: 코드 없는 문구만, 종료 1). 빈 `code`로 나타낸다.
fn lock(store: &Store) -> Result<super::state_lock::Held, StageError> {
    super::state_lock::hold(&store.mode_path(SKILL)).map_err(|e| err("", e, None))
}

fn err(code: &'static str, message: impl Into<String>, recovery: Option<&'static str>) -> StageError {
    StageError { code, message: message.into(), recovery }
}

type Summary = Map<String, Value>;

// ───────────────────────────── 인자 ─────────────────────────────

/// 원본 `flagValue`: 플래그 바로 뒤 인자(없으면 `None`).
fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let i = args.iter().position(|a| a == flag)?;
    args.get(i + 1).map(String::as_str)
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

/// `path.resolve(cwd, rel)`: 이어 붙이고 `.`·`..`를 글자 그대로 정리한다.
fn resolve(cwd: &Path, rel: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for c in cwd.join(rel).components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// 정수로 떨어지는 실수를 정수로 바꾼다(JS `JSON.parse`→`JSON.stringify` 왕복과 같은 숫자 표기).
fn js_numbers(v: &mut Value) {
    match v {
        Value::Number(n) if n.is_f64() => {
            if let Some(f) = n.as_f64().filter(|f| f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0) {
                *v = json!(f as i64);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(js_numbers),
        Value::Object(m) => m.values_mut().for_each(js_numbers),
        _ => {}
    }
}

/// JS 숫자 값(정수면 정수로).
pub(super) fn num(f: f64) -> Value {
    let mut v = json!(f);
    js_numbers(&mut v);
    v
}

/// 원본 `JSON.parse` 결과와 같은 값. 거절 문구는 JSC 문구다.
pub(super) fn parse_js_json(text: &str) -> Result<Value, String> {
    if let Some(e) = gjc_ai::jsc_parse_error(text) {
        return Err(e);
    }
    let mut v: Value = serde_json::from_str(text).map_err(|e| format!("JSON Parse error: {e}"))?;
    js_numbers(&mut v);
    Ok(v)
}

/// 원본 `parseJsonInput`.
fn parse_input(raw: &str, cwd: &Path) -> Result<Map<String, Value>, StageError> {
    let invalid = |m: String| err("DI_STAGE_INPUT_INVALID", m, None);
    let text = match raw.strip_prefix('@') {
        Some(rel) => {
            let path = resolve(cwd, rel);
            let shown = path.display();
            let meta = fs::metadata(&path).map_err(|e| invalid(format!("failed to read --input file {shown}: {}", errno_text(&e, "stat", &path))))?;
            if !meta.is_file() {
                return Err(invalid(format!("--input file is not a regular file: {shown}")));
            }
            if meta.len() > MAX_INPUT_FILE_BYTES {
                return Err(invalid(format!("--input file exceeds {MAX_INPUT_FILE_BYTES} bytes ({}); staged payloads are bounded", meta.len())));
            }
            fs::read_to_string(&path).map_err(|e| invalid(format!("failed to read --input file {shown}: {}", errno_text(&e, "open", &path))))?
        }
        None => raw.to_string(),
    };
    match parse_js_json(&text) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err(invalid("--input must be a JSON object".into())),
        Err(e) => Err(invalid(format!("--input is not valid JSON: {e}"))),
    }
}

/// Node 파일 오류 문구(`ENOENT: no such file or directory, stat '<경로>'`).
pub(super) fn errno_text(e: &std::io::Error, syscall: &str, path: &Path) -> String {
    let code = match e.kind() {
        std::io::ErrorKind::NotFound => "ENOENT: no such file or directory",
        std::io::ErrorKind::PermissionDenied => "EACCES: permission denied",
        std::io::ErrorKind::IsADirectory => "EISDIR: illegal operation on a directory",
        _ => return e.to_string(),
    };
    format!("{code}, {syscall} '{}'", path.display())
}

/// 원본 `resolveStageSession`(`resolveGjcSessionForWrite`): 플래그 → 페이로드 `session_id` → `GJC_SESSION_ID`.
fn resolve_session(args: &[String], payload_session: Option<&Value>, env_session: Option<&str>) -> Result<String, StageError> {
    let session_err = |m: &str| err("DI_STAGE_SESSION_REQUIRED", m, Some("pass --session-id, set GJC_SESSION_ID, or include session_id in the staged payload, then retry"));
    let checked = |id: &str| -> Result<String, StageError> {
        if id == "." || id == ".." || id.contains('/') || id.contains('\\') {
            return Err(session_err("session id must be a single path component (no separators or traversal)"));
        }
        Ok(id.to_string())
    };
    if let Some(flag) = flag_value(args, "--session-id") {
        let trimmed = flag.trim();
        if trimmed.is_empty() {
            return Err(session_err("--session-id was provided but blank; pass a non-empty session id or omit the flag"));
        }
        return checked(trimmed);
    }
    if let Some(p) = payload_session.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        return checked(p);
    }
    if let Some(e) = env_session.map(str::trim).filter(|s| !s.is_empty()) {
        return checked(e);
    }
    Err(session_err("a session id is required to write state: pass --session-id, payload session_id, or set GJC_SESSION_ID"))
}

// ───────────────────────────── 정규화·병합 ─────────────────────────────

fn plain(v: Option<&Value>) -> Option<&Map<String, Value>> {
    v.and_then(Value::as_object)
}

fn non_empty_str(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str).filter(|s| !s.trim().is_empty())
}

/// 원본 `normalizeDeepInterviewEnvelope`.
pub(super) fn normalize(value: &Map<String, Value>) -> Map<String, Value> {
    let mut envelope = value.clone();
    let mut inner = plain(envelope.get("state")).cloned().unwrap_or_default();
    for field in TRANSCRIPT_STATE_FIELDS {
        if !inner.contains_key(field)
            && let Some(v) = envelope.get(field)
        {
            inner.insert(field.into(), v.clone());
        }
        envelope.shift_remove(field);
    }
    for field in HOISTED_STATE_FIELDS {
        if !inner.contains_key(field)
            && let Some(v) = envelope.get(field)
        {
            inner.insert(field.into(), v.clone());
        }
    }
    for field in ENVELOPE_RESERVED_STATE_KEYS {
        inner.shift_remove(field);
    }
    for field in ["rounds", "established_facts"] {
        if !inner.get(field).is_some_and(Value::is_array) {
            inner.insert(field.into(), json!([]));
        }
    }
    envelope.insert("state".into(), Value::Object(inner));
    envelope
}

/// JS 숫자 표기(`String(n)`).
fn js_number_text(v: &Value) -> String {
    match v.as_f64() {
        Some(f) if f.fract() == 0.0 && f.abs() < 1e21 => format!("{}", f as i64),
        Some(f) => format!("{f}"),
        None => "0".into(),
    }
}

/// 라운드의 지속 병합 키(원본 `durableRoundKey`·`deriveRoundKey`).
fn durable_round_key(record: &Map<String, Value>) -> Option<String> {
    if let Some(k) = non_empty_str(record.get("round_key")) {
        return Some(k.to_string());
    }
    let round_id = non_empty_str(record.get("round_id"));
    let question_id = non_empty_str(record.get("question_id"));
    if round_id.is_none() && question_id.is_none() {
        return None;
    }
    if let Some(rid) = round_id {
        return Some(format!("nointerview::rid:{rid}"));
    }
    let round = record.get("round").filter(|v| v.is_number()).map_or_else(|| "0".to_string(), js_number_text);
    Some(format!("nointerview::r:{round}::q:{}", question_id.unwrap_or("noqid")))
}

/// 원본 `mergeRoundPair`.
fn merge_round_pair(existing: &Map<String, Value>, incoming: &Map<String, Value>) -> Map<String, Value> {
    let mut merged = existing.clone();
    for (k, v) in incoming {
        merged.insert(k.clone(), v.clone());
    }
    if existing.get("lifecycle").and_then(Value::as_str) == Some("scored") && incoming.get("lifecycle").and_then(Value::as_str) != Some("scored") {
        merged.insert("lifecycle".into(), json!("scored"));
    }
    for field in ["question_hash", "answer_hash", "question_text"] {
        if non_empty_str(incoming.get(field)).is_none()
            && let Some(old) = existing.get(field).filter(|v| non_empty_str(Some(v)).is_some())
        {
            merged.insert(field.into(), old.clone());
        }
    }
    merged
}

/// 원본 `deepEqual`(키 순서는 보지 않는다).
fn deep_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| deep_equal(p, q)),
        (Value::Object(x), Value::Object(y)) => x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| deep_equal(v, w))),
        _ => a == b,
    }
}

/// 원본 `mergeDeepInterviewRounds`: 지속 키가 같으면 하나로 합치고, 키 없는 기록은 똑같은 사본만 거른다.
fn merge_rounds(existing: &[Map<String, Value>], incoming: &[Map<String, Value>]) -> Vec<Value> {
    let mut result: Vec<Map<String, Value>> = Vec::new();
    let mut index: Vec<(String, usize)> = Vec::new();
    for record in existing.iter().chain(incoming) {
        if let Some(key) = durable_round_key(record) {
            match index.iter().find(|(k, _)| *k == key) {
                None => {
                    let mut stored = record.clone();
                    if non_empty_str(record.get("round_key")).is_none() {
                        stored.insert("round_key".into(), json!(key));
                    }
                    index.push((key, result.len()));
                    result.push(stored);
                }
                Some((_, i)) => result[*i] = merge_round_pair(&result[*i], record),
            }
            continue;
        }
        let as_value = Value::Object(record.clone());
        if result.iter().any(|r| deep_equal(&Value::Object(r.clone()), &as_value)) {
            continue;
        }
        result.push(record.clone());
    }
    result.into_iter().map(Value::Object).collect()
}

pub(super) fn record_array(v: Option<&Value>) -> Vec<Map<String, Value>> {
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_object).cloned().collect()).unwrap_or_default()
}

/// 원본 `mergeDeepInterviewEnvelope`(덮어쓰기 없는 증분 병합).
fn merge_envelope(existing: &Map<String, Value>, incoming: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let incoming_nested = plain(incoming.get("state"));
    let incoming_has_facts = incoming_nested.is_some_and(|s| s.contains_key("established_facts")) || incoming.contains_key("established_facts");
    let normalized_incoming = normalize(incoming);
    let normalized_existing = normalize(existing);
    let existing_state = plain(normalized_existing.get("state")).cloned().unwrap_or_default();
    let mut incoming_state = plain(normalized_incoming.get("state")).cloned().unwrap_or_default();
    if let Some(locked) = existing_state.get("intent_contract") {
        approval::intent_manifest_check(locked)?;
        match incoming_state.get("intent_contract") {
            Some(Value::Null) => return Err("locked intent contract cannot be deleted".into()),
            Some(next) => {
                approval::intent_manifest_check(next)?;
                if next.get("digest") != locked.get("digest") || next.get("confirmation_answer_hash") != locked.get("confirmation_answer_hash") {
                    return Err("locked intent contract cannot be replaced".into());
                }
            }
            None => {
                incoming_state.insert("intent_contract".into(), locked.clone());
            }
        }
    }
    if existing_state.get("intent_contract_required") == Some(&Value::Bool(true)) {
        incoming_state.insert("intent_contract_required".into(), json!(true));
    }
    let mut merged = Map::new();
    for (k, v) in &normalized_existing {
        if k != "state" {
            merged.insert(k.clone(), v.clone());
        }
    }
    for (k, v) in &normalized_incoming {
        if k == "state" {
            continue;
        }
        if v.is_null() {
            merged.shift_remove(k);
        } else {
            merged.insert(k.clone(), v.clone());
        }
    }
    let mut merged_state = existing_state.clone();
    for (k, v) in &incoming_state {
        if k == "rounds" || (k == "established_facts" && !incoming_has_facts) {
            continue;
        }
        if v.is_null() {
            merged_state.shift_remove(k);
        } else {
            merged_state.insert(k.clone(), v.clone());
        }
    }
    let rounds = merge_rounds(&record_array(existing_state.get("rounds")), &record_array(incoming_state.get("rounds")));
    merged_state.insert("rounds".into(), Value::Array(rounds));
    merged.insert("state".into(), Value::Object(merged_state));
    Ok(merged)
}

/// 단계 병합의 사실 재병합(원본 `mergeEstablishedFacts`): id가 같으면 필드 단위로 합치고, id가 없으면 똑같은 사본만 거른다.
fn merge_facts(existing: &[Value], incoming: &[Value]) -> Vec<Value> {
    let mut result: Vec<Map<String, Value>> = Vec::new();
    let mut index: Vec<(String, usize)> = Vec::new();
    for fact in existing.iter().chain(incoming) {
        let Some(fact) = fact.as_object() else { continue };
        if let Some(id) = fact.get("id").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
            match index.iter().find(|(k, _)| k == id) {
                None => {
                    index.push((id.to_string(), result.len()));
                    result.push(fact.clone());
                }
                Some((_, i)) => {
                    for (k, v) in fact {
                        result[*i].insert(k.clone(), v.clone());
                    }
                }
            }
            continue;
        }
        let text = serde_json::to_string(fact).unwrap_or_default();
        if result.iter().any(|r| serde_json::to_string(r).unwrap_or_default() == text) {
            continue;
        }
        result.push(fact.clone());
    }
    result.into_iter().map(Value::Object).collect()
}

// ───────────────────────────── 모호도 하한(`deep-interview-ambiguity.ts`) ─────────────────────────────

fn round2(v: f64) -> f64 {
    (v * 100.0 + 0.5).floor() / 100.0
}

/// 원본 `computeAmbiguityFloor`: (하한, 다툼 사실 수, 미채점 활성 구성 요소 수, 자동 답변 비율).
pub(super) fn ambiguity_floor(inner: &Map<String, Value>) -> (f64, usize, usize, f64) {
    let disputed = inner
        .get("established_facts")
        .and_then(Value::as_array)
        .map_or(0, |facts| facts.iter().filter_map(Value::as_object).filter(|f| f.get("disputed") == Some(&Value::Bool(true)) && non_empty_str(f.get("superseded_by")).is_none()).count());
    let unscored = plain(inner.get("topology")).filter(|t| t.get("status").and_then(Value::as_str) == Some("confirmed")).map_or(0, |t| {
        t.get("components").and_then(Value::as_array).map_or(0, |cs| {
            cs.iter()
                .filter_map(Value::as_object)
                .filter(|c| c.get("status").and_then(Value::as_str) != Some("deferred"))
                .filter(|c| {
                    let clarity = plain(c.get("clarity_scores"));
                    ["goal", "constraints", "criteria"].iter().any(|d| !clarity.and_then(|s| s.get(*d)).is_some_and(Value::is_number))
                })
                .count()
        })
    });
    let auto = inner.get("auto_answered_rounds").and_then(Value::as_array).map_or(0, Vec::len);
    let ratio = if auto == 0 {
        0.0
    } else {
        let scored = record_array(inner.get("rounds")).iter().filter(|r| r.get("lifecycle").and_then(Value::as_str) == Some("scored")).count();
        (auto as f64 / scored.max(1) as f64).min(1.0)
    };
    let floor = 0.1 * disputed as f64 + 0.05 * unscored as f64 + 0.05 * ratio;
    (round2(floor.clamp(0.0, 1.0)), disputed, unscored, round2(ratio))
}

/// 원본 `clampReportedAmbiguity`: 하한보다 낮으면 하한으로 올린 값.
pub(super) fn clamp_reported(reported: f64, floor: f64) -> Option<f64> {
    let bounded = reported.clamp(0.0, 1.0);
    (floor > bounded).then(|| floor.min(1.0))
}

fn finite_number(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|f| f.is_finite())
}

/// 원본 `applyAmbiguityFloorToEnvelope`: 하한을 다시 셈해 최근 채점 라운드와 `current_ambiguity`를 하한 아래로 내려가지 않게 한다.
fn apply_ambiguity_floor(envelope: &Map<String, Value>) -> Map<String, Value> {
    let mut envelope = normalize(envelope);
    let mut inner = plain(envelope.get("state")).cloned().unwrap_or_default();
    let (floor, disputed, unscored, ratio) = ambiguity_floor(&inner);
    let mut rounds: Vec<Map<String, Value>> = record_array(inner.get("rounds"));
    let mut latest: Option<usize> = None;
    for (i, r) in rounds.iter().enumerate() {
        if r.get("lifecycle").and_then(Value::as_str) != Some("scored") {
            continue;
        }
        let Some(round) = finite_number(r.get("round")) else { continue };
        if latest.is_none_or(|l| round >= finite_number(rounds[l].get("round")).unwrap_or(f64::NAN)) {
            latest = Some(i);
        }
    }
    if let Some(i) = latest
        && let Some(reported) = rounds[i].get("ambiguity").and_then(Value::as_f64)
        && let Some(effective) = clamp_reported(reported, floor)
    {
        let r = &mut rounds[i];
        let original = r.get("reported_ambiguity").filter(|v| !v.is_null()).cloned().or_else(|| r.get("ambiguity").cloned()).unwrap_or(Value::Null);
        r.insert("reported_ambiguity".into(), original);
        r.insert("ambiguity".into(), num(effective));
        r.insert("ambiguity_floor".into(), num(floor));
        inner.insert("rounds".into(), Value::Array(rounds.into_iter().map(Value::Object).collect()));
    }
    if let Some(current) = inner.get("current_ambiguity").and_then(Value::as_f64)
        && let Some(effective) = clamp_reported(current, floor)
    {
        inner.insert("current_ambiguity".into(), num(effective));
    }
    inner.insert("ambiguity_floor".into(), json!({"floor": num(floor), "disputed_fact_count": disputed, "unscored_active_component_count": unscored, "auto_answer_ratio": num(ratio)}));
    envelope.insert("state".into(), Value::Object(inner));
    envelope
}

/// 원본 `deriveRuntimeAmbiguity`: 유효한 최근 채점 라운드가 있으면 그 값, 없으면 앞 상태의 값을 쓰고 하한을 다시 건다.
fn derive_runtime_ambiguity(mut merged: Map<String, Value>, previous: &Map<String, Value>) -> Map<String, Value> {
    if let Some(state) = merged.get_mut("state").and_then(Value::as_object_mut) {
        let rounds = record_array(state.get("rounds"));
        let mut latest: Option<&Map<String, Value>> = None;
        for r in &rounds {
            if r.get("lifecycle").and_then(Value::as_str) != Some("scored") || finite_number(r.get("ambiguity")).is_none() {
                continue;
            }
            let Some(round) = finite_number(r.get("round")) else { continue };
            if latest.is_none_or(|l| round >= finite_number(l.get("round")).unwrap_or(f64::NAN)) {
                latest = Some(r);
            }
        }
        match latest {
            Some(l) => {
                let v = l.get("ambiguity").cloned().unwrap_or(Value::Null);
                state.insert("current_ambiguity".into(), v);
            }
            None => match plain(previous.get("state")).and_then(|s| s.get("current_ambiguity")).filter(|v| v.is_number()) {
                Some(prior) => {
                    state.insert("current_ambiguity".into(), prior.clone());
                }
                None => {
                    state.shift_remove("current_ambiguity");
                }
            },
        }
    }
    apply_ambiguity_floor(&merged)
}

// ───────────────────────────── 입력 한도 ─────────────────────────────

pub(super) fn assert_text_limit(value: &Value, max: usize, field: &str) -> Result<(), String> {
    use unicode_normalization::UnicodeNormalization;
    let Some(s) = value.as_str() else { return Err(format!("{field} must be a string")) };
    if s.nfc().count() > max {
        return Err(format!("{field} exceeds max length {max}"));
    }
    Ok(())
}

/// 원본 `assertDeepInterviewEnvelopeInputLimits`.
fn assert_input_limits(envelope: &Map<String, Value>) -> Result<(), String> {
    let empty = Map::new();
    let state = plain(envelope.get("state")).unwrap_or(&empty);
    for (fields, max) in [(&["initial_idea", "initial_context", "initial_context_summary"][..], MAX_INITIAL_CONTEXT_LENGTH), (&["user_response", "answer"][..], MAX_USER_RESPONSE_LENGTH)] {
        for field in fields {
            if let Some(v) = state.get(*field).filter(|v| !v.is_null()) {
                assert_text_limit(v, max, &format!("state.{field}"))?;
            }
            if let Some(v) = envelope.get(*field).filter(|v| !v.is_null()) {
                assert_text_limit(v, max, field)?;
            }
        }
    }
    let Some(rounds) = state.get("rounds").and_then(Value::as_array) else { return Ok(()) };
    for (i, round) in rounds.iter().enumerate() {
        let Some(record) = round.as_object() else { continue };
        for field in ["custom_input", "customInput", "user_response", "answer"] {
            let Some(v) = record.get(field).filter(|v| !v.is_null()) else { continue };
            if field == "answer" && !v.is_string() {
                continue;
            }
            assert_text_limit(v, MAX_USER_RESPONSE_LENGTH, &format!("state.rounds[{i}].{field}"))?;
        }
    }
    Ok(())
}

/// 원본 `assertCorePayloadSchema`: 직렬화 길이와 산문 필드 길이만 본다.
fn assert_core_payload(payload: &Map<String, Value>) -> Result<(), StageError> {
    let serialized = serde_json::to_string(payload).unwrap_or_default();
    if serialized.chars().count() > MAX_STRUCTURED_RESPONSE_LENGTH {
        return Err(err("DI_STAGE_INPUT_INVALID", format!("structured deep-interview response exceeds max length {MAX_STRUCTURED_RESPONSE_LENGTH}"), None));
    }
    assert_input_limits(&normalize(payload)).map_err(|e| err("DI_STAGE_INPUT_INVALID", e, None))
}

/// 원본 `sanitizeStagedPayload`: 런타임 소유 키를 지우고 무시한 키 이름을 돌려준다.
fn sanitize(mut payload: Map<String, Value>) -> (Map<String, Value>, Vec<String>) {
    let mut ignored = Vec::new();
    for key in RUNTIME_OWNED_ENVELOPE_KEYS {
        if payload.shift_remove(key).is_some() {
            ignored.push(key.to_string());
        }
    }
    if let Some(Value::Object(state)) = payload.get_mut("state") {
        for key in RUNTIME_OWNED_STATE_KEYS {
            if state.shift_remove(key).is_some() {
                ignored.push(format!("state.{key}"));
            }
        }
        // 이름만 알린다: 지우는 것은 정규화가 한다(원본과 같이 길이 검사 전에는 내용을 남긴다).
        for key in ENVELOPE_RESERVED_STATE_KEYS {
            if state.contains_key(key) {
                ignored.push(format!("state.{key}"));
            }
        }
    }
    (payload, ignored)
}

// ───────────────────────────── 상태·초안 ─────────────────────────────

struct Current {
    value: Map<String, Value>,
    revision: u64,
    sha256: String,
    exists: bool,
}

struct Draft {
    draft_id: String,
    transition: String,
    staged_against_revision: u64,
    staged_against_sha256: String,
    payload: Map<String, Value>,
    created_at: String,
}

enum DraftRead {
    Absent,
    Corrupt(String),
    Valid(Draft),
}

fn draft_path(store: &Store) -> PathBuf {
    store.state_dir().join(DRAFT_FILE)
}

/// 원본 `readCurrentState`.
fn read_current(store: &Store) -> Result<Current, StageError> {
    let path = store.mode_path(SKILL);
    let corrupt = |e: String| err("DI_STAGE_STATE_CORRUPT", format!("deep-interview state is corrupt or tampered: {e}"), Some("repair or clear it with `gjc state clear --force --mode deep-interview`, then re-seed with `gjc deep-interview \"<idea>\"`"));
    let raw = match fs::read_to_string(&path) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Current { value: Map::new(), revision: 0, sha256: content_hash(&json!({})), exists: false });
        }
        Err(e) => return Err(corrupt(errno_text(&e, "open", &path))),
    };
    match parse_js_json(&raw).map_err(corrupt)? {
        Value::Object(m) => {
            let revision = m.get("state_revision").and_then(Value::as_f64).filter(|f| f.is_finite()).map_or(0, |f| f as u64);
            let sha256 = content_hash(&Value::Object(m.clone()));
            // 원본: 판·해시는 읽은 그대로, 값은 `migrateWorkflowState`를 거친 것(미래 판은 일반 오류).
            let value = super::maint::migrate_workflow_state(m, SKILL).map_err(|e| err("", e, None))?;
            Ok(Current { value, revision, sha256, exists: true })
        }
        _ => Err(corrupt("state file must contain a JSON object".into())),
    }
}

/// 기록기(`di_record`)용 `readCurrentState`: 이주를 거친 값·읽은 리비전·파일이 있었는지. 오류는 문구만 돌려준다.
pub(super) fn read_state(store: &Store) -> Result<(Map<String, Value>, u64, bool), String> {
    read_current(store).map(|c| (c.value, c.revision, c.exists)).map_err(|e| e.message)
}

/// 기록기용 `writeGuardedWorkflowEnvelopeAtomic`(정책 `source`). 영수증의 `mutation_id`는 원본 `buildWorkflowReceipt` 기본값
/// `<스킬>:<시각>`, 감사 줄은 무작위 UUID다.
pub(super) fn write_state(store: &Store, merged: Map<String, Value>, expected_revision: u64, command: &str, now: &str) -> Result<u64, String> {
    let audit_id = uuid::Uuid::new_v4().to_string();
    write_guarded_with(store, merged, expected_revision, command, &format!("{SKILL}:{now}"), Some(&audit_id), "write", now).map_err(|e| e.message)
}

/// 원본 `readDraft`.
fn read_draft(store: &Store) -> DraftRead {
    let raw = match fs::read_to_string(draft_path(store)) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return DraftRead::Absent,
        Err(e) => return DraftRead::Corrupt(errno_text(&e, "open", &draft_path(store))),
    };
    let v = match parse_js_json(&raw) {
        Ok(v) => v,
        Err(e) => return DraftRead::Corrupt(e),
    };
    let shape = || -> Option<Draft> {
        let m = v.as_object()?;
        if m.get("version") != Some(&json!(1)) || !m.get("session_id").is_some_and(Value::is_string) {
            return None;
        }
        let transition = m.get("transition").and_then(Value::as_str).filter(|t| TRANSITIONS.contains(t))?;
        Some(Draft {
            draft_id: m.get("draft_id")?.as_str()?.to_string(),
            transition: transition.to_string(),
            staged_against_revision: m.get("staged_against_revision")?.as_f64()? as u64,
            staged_against_sha256: m.get("staged_against_sha256")?.as_str()?.to_string(),
            payload: m.get("payload")?.as_object()?.clone(),
            created_at: m.get("created_at").and_then(Value::as_str).unwrap_or_default().to_string(),
        })
    };
    match shape() {
        Some(d) => DraftRead::Valid(d),
        None => DraftRead::Corrupt("draft file does not match the staged-draft shape".into()),
    }
}

/// 원본 `removeDraftIfMatches`.
fn remove_draft_if_matches(store: &Store, draft_id: Option<&str>) -> bool {
    if let Some(id) = draft_id {
        match read_draft(store) {
            DraftRead::Valid(d) if d.draft_id != id => return false,
            DraftRead::Absent => return false,
            _ => {}
        }
    }
    fs::remove_file(draft_path(store)).is_ok()
}

fn require_draft(read: DraftRead, session: &str) -> Result<Draft, StageError> {
    match read {
        DraftRead::Absent => Err(err("DI_STAGE_NO_DRAFT", format!("no staged draft exists for session {session}"), Some("stage one first: `gjc deep-interview stage --for <transition> --input '<json>'`"))),
        DraftRead::Corrupt(e) => Err(err("DI_STAGE_DRAFT_CORRUPT", format!("the staged draft is unreadable: {e}"), Some("discard it (`gjc deep-interview discard`) and re-stage"))),
        DraftRead::Valid(d) => Ok(d),
    }
}

fn draft_is_stale(draft: &Draft, current: &Current) -> bool {
    draft.staged_against_revision != current.revision || draft.staged_against_sha256 != current.sha256
}

fn rejected(message: impl Into<String>) -> StageError {
    err("DI_STAGE_MERGE_REJECTED", message, None)
}

fn js_text(v: Option<&Value>) -> Option<String> {
    v.map(|v| serde_json::to_string(v).unwrap_or_default())
}

/// 원본 `computeMergedEnvelope`: `check`와 `apply`(그리고 `write`)가 함께 쓰는 하나의 병합.
fn compute_merged(current: &Map<String, Value>, payload: &Map<String, Value>, session: &str, now: &str) -> Result<Map<String, Value>, StageError> {
    if current.get("active") == Some(&Value::Bool(false)) {
        return Err(rejected("cannot stage after deep-interview handoff or completion"));
    }
    // 검증되지 않는 의도 계약은 잠긴 것(`intent_contract_required`)이 아니면 지우고 이어 간다(원본 `healPoisonedIntentContract`).
    let mut base = current.clone();
    let mut healed = false;
    if let Some(Value::Object(state)) = current.get("state")
        && let Some(contract) = state.get("intent_contract")
        && let Err(e) = approval::intent_manifest_check(contract)
    {
        if state.get("intent_contract_required") == Some(&Value::Bool(true)) {
            return Err(err("DI_STAGE_STATE_CORRUPT", format!("locked intent contract is malformed or tampered: {e}"), Some("preserve the state for recovery; contact support with the session state for audit")));
        }
        let mut next = state.clone();
        next.shift_remove("intent_contract");
        next.shift_remove("intent_review");
        base.insert("state".into(), Value::Object(next));
        healed = true;
    }
    let mut merged = merge_envelope(&base, payload).map_err(|e| err("DI_STAGE_MERGE_REJECTED", format!("staged payload violates a core invariant: {e}"), Some(DISCARD_RESTAGE)))?;
    if healed {
        merged.insert("intent_contract_healed_at".into(), json!(now));
    }
    merged.insert("skill".into(), json!(SKILL));
    merged.insert("active".into(), json!(true));
    merged.insert("updated_at".into(), json!(now));
    merged.insert("version".into(), json!(2));
    if !merged.get("current_phase").and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
        merged.insert("current_phase".into(), json!("interviewing"));
    }
    merged.insert("session_id".into(), json!(session));
    let prior_state = plain(current.get("state")).cloned();
    let prior_crystal = prior_state.as_ref().and_then(|s| s.get("crystal")).cloned();
    {
        let merged_state = plain(merged.get("state"));
        let merged_crystal = merged_state.and_then(|s| s.get("crystal"));
        if prior_crystal.is_none() && merged_crystal.is_some() {
            return Err(rejected("staged apply cannot introduce canonical Crystal state"));
        }
        if let (Some(prior), Some(prior_state)) = (&prior_crystal, &prior_state) {
            if merged_state.is_none() || js_text(merged_crystal) != js_text(Some(prior)) {
                return Err(rejected("canonical crystallized state cannot be replaced or deleted through staged apply"));
            }
            if merged_state.and_then(|s| s.get("execution_approval")) != prior_state.get("execution_approval") {
                return Err(rejected("crystallized execution approval is immutable through staged apply"));
            }
            if js_text(merged_state.and_then(|s| s.get("execution_approval_receipt"))) != js_text(prior_state.get("execution_approval_receipt")) {
                return Err(rejected("crystallized execution approval provenance is immutable through staged apply"));
            }
            for field in ["spec_path", "spec_sha256", "spec_slug", "spec_stage"] {
                if merged.get(field) != current.get(field) {
                    return Err(rejected(format!("crystallized {field} is immutable through staged apply")));
                }
            }
        }
        if let Some(c) = merged_crystal.and_then(Value::as_object)
            && c.get("lifecycle").and_then(Value::as_str) != Some("ready")
        {
            merged.insert("current_phase".into(), json!("interviewing"));
        }
    }
    if let (Some(Value::Object(state)), Some(prior)) = (merged.get_mut("state"), prior_state.as_ref())
        && let Some(prior_facts) = prior.get("established_facts").and_then(Value::as_array)
    {
        let incoming = state.get("established_facts").and_then(Value::as_array).cloned().unwrap_or_default();
        state.insert("established_facts".into(), Value::Array(merge_facts(prior_facts, &incoming)));
    }
    let merged = derive_runtime_ambiguity(merged, current);
    if let Some(prior) = &prior_state
        && plain(prior.get("crystal")).is_some_and(|c| c.get("lifecycle").and_then(Value::as_str) == Some("ready"))
    {
        let merged_state = plain(merged.get("state"));
        for field in ["rounds", "established_facts", "intent_review", "current_ambiguity", "topology", "auto_answered_rounds"] {
            if js_text(merged_state.and_then(|s| s.get(field))) != js_text(prior.get(field)) {
                return Err(rejected("ready Crystal evidence is immutable through staged apply"));
            }
        }
    }
    assert_input_limits(&merged).map_err(|e| err("DI_STAGE_MERGE_REJECTED", format!("merged state violates a bounded-input invariant: {e}"), Some(DISCARD_RESTAGE)))?;
    Ok(merged)
}

// ───────────────────────────── 기록 ─────────────────────────────

/// 원본 `writeGuardedWorkflowEnvelopeAtomic`(정책 `source`): 영수증·리비전·내용 해시를 달아 적고 감사 한 줄을 남긴다.
/// `audit_mutation_id`가 있으면 감사 줄에는 그 값을 쓴다(원본: 영수증과 감사의 `mutation_id`를 따로 정할 수 있다).
fn write_guarded(store: &Store, merged: Map<String, Value>, expected_revision: u64, command: &str, mutation_id: &str, verb: &str, now: &str) -> Result<u64, StageError> {
    write_guarded_with(store, merged, expected_revision, command, mutation_id, None, verb, now)
}

#[allow(clippy::too_many_arguments)]
fn write_guarded_with(store: &Store, mut merged: Map<String, Value>, expected_revision: u64, command: &str, mutation_id: &str, audit_mutation_id: Option<&str>, verb: &str, now: &str) -> Result<u64, StageError> {
    let path = store.mode_path(SKILL);
    let mut receipt = Map::new();
    receipt.insert("version".into(), json!(1));
    receipt.insert("skill".into(), json!(SKILL));
    receipt.insert("owner".into(), json!("gjc-runtime"));
    receipt.insert("command".into(), json!(command));
    receipt.insert("state_path".into(), json!(Store::display(&store.snapshot_path())));
    receipt.insert("storage_path".into(), json!(Store::display(&path)));
    receipt.insert("mutated_at".into(), json!(now));
    receipt.insert("fresh_until".into(), json!(plus_fresh(now)));
    receipt.insert("status".into(), json!("fresh"));
    receipt.insert("mutation_id".into(), json!(mutation_id));
    merged.insert("receipt".into(), Value::Object(receipt));
    let revision = expected_revision + 1;
    merged.insert("state_revision".into(), json!(revision));
    let mut value = Value::Object(merged);
    let sha = json!({"algorithm": "sha256", "value": content_hash(&value), "covered_path": Store::display(&path), "computed_at": now_iso()});
    if let Some(r) = value.get_mut("receipt").and_then(Value::as_object_mut) {
        r.insert("content_sha256".into(), sha);
    }
    write_json(&path, &value).map_err(|e| err("DI_STAGE_STATE_CORRUPT", format!("failed to write {}: {e}", path.display()), None))?;
    store.audit_line(AuditLine { skill: Some(SKILL), category: "state", verb, owner: "gjc-runtime", mutation_id: audit_mutation_id.unwrap_or(mutation_id), extra: Map::new(), forced: false, paths: &[path] });
    Ok(revision)
}

/// 원본 `writeSessionActivityMarker`(작성자는 `deep-interview-stage`나 `deep-interview-recorder`).
pub(super) fn touch_activity(store: &Store, path: Option<&Path>, writer: &str) {
    let mut marker = Map::new();
    marker.insert("session_id".into(), json!(store.session_id));
    marker.insert("updated_at".into(), json!(now_iso()));
    marker.insert("writer".into(), json!(writer));
    if let Some(p) = path {
        marker.insert("path".into(), json!(Store::display(p)));
    }
    if let Some(dir) = store.state_dir().parent() {
        let _ = fs::create_dir_all(dir);
        let _ = fs::write(dir.join(".session-activity.json"), format!("{}\n", serde_json::to_string_pretty(&Value::Object(marker)).unwrap_or_default()));
    }
}

fn percent(v: Option<f64>) -> Option<String> {
    v.filter(|f| f.is_finite()).map(|f| format!("{}%", (f * 100.0 + 0.5).floor() as i64))
}

/// 원본 `deriveDeepInterviewHud`.
pub(super) fn derive_hud(envelope: &Map<String, Value>, phase: Option<&str>) -> Value {
    let empty = Map::new();
    let state = plain(envelope.get("state")).unwrap_or(&empty);
    let pick = |key: &str| state.get(key).filter(|v| !v.is_null()).or_else(|| envelope.get(key));
    let rounds = pick("rounds").and_then(Value::as_array);
    let latest_scored = || rounds?.iter().rev().filter_map(Value::as_object).find(|r| r.get("lifecycle").and_then(Value::as_str) == Some("scored") && r.get("ambiguity").is_some_and(Value::is_number)).and_then(|r| r.get("ambiguity")?.as_f64());
    let ambiguity = finite_number(pick("current_ambiguity")).or_else(latest_scored);
    let threshold = finite_number(pick("threshold"));
    let topology = plain(state.get("topology")).or_else(|| plain(envelope.get("topology"))).filter(|t| t.get("status").and_then(Value::as_str) != Some("legacy_missing"));
    let target = topology.and_then(|t| t.get("last_targeted_component_id")).and_then(Value::as_str);
    let weakest = topology.and_then(|t| {
        let components: Vec<&Map<String, Value>> = t.get("components")?.as_array()?.iter().filter_map(Value::as_object).collect();
        let dim = |c: &Map<String, Value>| c.get("weakest_dimension").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_string);
        target
            .and_then(|id| components.iter().find(|c| c.get("id").and_then(Value::as_str) == Some(id) && dim(c).is_some()).and_then(|c| dim(c)))
            .or_else(|| components.iter().find(|c| c.get("status").and_then(Value::as_str) != Some("deferred") && dim(c).is_some()).and_then(|c| dim(c)))
            .or_else(|| components.iter().find_map(|c| dim(c)))
    });
    let phase = phase.map(str::to_string).or_else(|| envelope.get("current_phase").and_then(Value::as_str).map(str::to_string));
    let spec = envelope.get("spec_status").and_then(Value::as_str).map(str::to_string);
    let ambiguity_text = [percent(ambiguity), percent(threshold)].into_iter().flatten().collect::<Vec<_>>().join("/");
    let chips: Vec<Value> = [
        ("phase", phase, 10),
        ("ambiguity", Some(ambiguity_text), 20),
        ("round", rounds.map(|r| r.len().to_string()), 30),
        ("target", target.map(str::to_string), 40),
        ("weakest", weakest, 50),
        ("spec", spec, 60),
    ]
    .into_iter()
    .filter_map(|(label, value, priority)| value.filter(|v| !v.is_empty()).map(|v| json!({"label": label, "value": v, "priority": priority})))
    .collect();
    json!({"version": 1, "chips": chips, "updated_at": now_iso()})
}

/// 원본 `syncStageHud`: 진행 항목과 스냅숏을 다시 적는다(실패해도 명령 결과는 그대로).
/// 기록기(`syncRecorderHud`)는 `source_revision`을 넘겨, 그 판이 이미 반영된 항목 위에는 쓰지 않게 한다.
pub(super) fn sync_hud(store: &Store, merged: &Map<String, Value>, now: &str, source_revision: Option<u64>) {
    let phase = merged.get("current_phase").and_then(Value::as_str).unwrap_or("interviewing").to_string();
    let active = merged.get("active") != Some(&Value::Bool(false)) && phase != "complete";
    let mut extra = Map::new();
    extra.insert("hud".into(), derive_hud(merged, Some(&phase)));
    if let Some(revision) = source_revision {
        extra.insert("source_state_revision".into(), json!(revision));
    }
    if store.upsert_entry(SKILL, &phase, active, now, extra).is_err() {
        return;
    }
    store.audit(None, "write-active-entry", "gjc-runtime", false, &[store.entry_path(SKILL)]);
    if store.rebuild_snapshot(Some(SKILL), None, false).is_ok() {
        store.audit(None, "rebuild-active-snapshot", "gjc-runtime", false, &[store.snapshot_path()]);
    }
}

// ───────────────────────────── 동사 ─────────────────────────────

fn summary(pairs: Vec<(&str, Value)>) -> Summary {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

fn required_input<'a>(args: &'a [String], verb: &str) -> Result<&'a str, StageError> {
    flag_value(args, "--input").filter(|s| !s.is_empty()).ok_or_else(|| err("DI_STAGE_USAGE", format!("--input '<json>' (or @file) is required for {verb}"), None))
}

fn handle_stage(args: &[String], cwd: &Path, env_session: Option<&str>) -> Result<Summary, StageError> {
    let raw = parse_input(required_input(args, "stage")?, cwd)?;
    let transition = flag_value(args, "--for").filter(|t| TRANSITIONS.contains(t)).ok_or_else(|| err("DI_STAGE_USAGE", format!("--for must be one of: {}", TRANSITIONS.join(", ")), None))?;
    let session = resolve_session(args, raw.get("session_id"), env_session)?;
    let (payload, ignored) = sanitize(raw);
    assert_core_payload(&payload)?;
    let store = Store::new(cwd, &session);
    let _lock = lock(&store)?;
    if let DraftRead::Valid(d) = read_draft(&store) {
        return Err(err("DI_STAGE_DRAFT_EXISTS", format!("a staged draft already exists (draft_id={}, transition={}, created_at={})", d.draft_id, d.transition, d.created_at), Some("apply it (`gjc deep-interview apply`) or discard it (`gjc deep-interview discard`) before staging again")));
    }
    let current = read_current(&store)?;
    if !current.exists && transition != "initialize-context" {
        return Err(err("DI_STAGE_STATE_MISSING", format!("no deep-interview state exists for session {session}; only --for initialize-context may stage against absent state"), Some("seed the interview first with `gjc deep-interview \"<idea>\"` or stage --for initialize-context")));
    }
    let now = now_iso();
    // 단계 때 미리 병합해 본다: 끝내 적용할 수 없는 초안은 받지 않는다.
    compute_merged(&current.value, &payload, &session, &now)?;
    let draft_id = uuid::Uuid::new_v4().to_string();
    let draft = json!({"version": 1, "draft_id": draft_id, "session_id": session, "transition": transition, "staged_against_revision": current.revision, "staged_against_sha256": current.sha256, "payload": payload, "created_at": now});
    let path = draft_path(&store);
    write_json(&path, &draft).map_err(|e| err("DI_STAGE_STATE_CORRUPT", format!("failed to write {}: {e}", path.display()), None))?;
    store.audit_line(AuditLine { skill: Some(SKILL), category: "state", verb: "stage-draft", owner: "gjc-runtime", mutation_id: &uuid::Uuid::new_v4().to_string(), extra: Map::new(), forced: false, paths: std::slice::from_ref(&path) });
    touch_activity(&store, None, "deep-interview-stage");
    let mut out = summary(vec![("ok", json!(true)), ("verb", json!("stage")), ("draft_id", json!(draft_id)), ("transition", json!(transition)), ("session_id", json!(session)), ("staged_against_revision", json!(current.revision)), ("draft_path", json!(Store::display(&path)))]);
    if !ignored.is_empty() {
        out.insert("ignored_runtime_owned_keys".into(), json!(ignored));
    }
    Ok(out)
}

fn handle_check(args: &[String], cwd: &Path, env_session: Option<&str>) -> Result<Summary, StageError> {
    let session = resolve_session(args, None, env_session)?;
    let store = Store::new(cwd, &session);
    let draft = require_draft(read_draft(&store), &session)?;
    let current = read_current(&store)?;
    let mut out = summary(vec![("verb", json!("check")), ("draft_id", json!(draft.draft_id)), ("transition", json!(draft.transition)), ("session_id", json!(session)), ("staged_against_revision", json!(draft.staged_against_revision)), ("current_revision", json!(current.revision))]);
    if draft_is_stale(&draft, &current) {
        out.insert("ok".into(), json!(false));
        out.insert("code".into(), json!("DI_STAGE_REVISION_CONFLICT"));
        out.insert("recovery".into(), json!("state moved since staging; discard and re-stage against current state"));
        return Ok(out);
    }
    let merged = compute_merged(&current.value, &draft.payload, &session, &now_iso())?;
    let state = plain(merged.get("state"));
    let count = |k: &str| state.and_then(|s| s.get(k)).and_then(Value::as_array).map_or(0, Vec::len);
    out.insert("ok".into(), json!(true));
    out.insert("would_apply".into(), json!(true));
    out.insert("result_phase".into(), merged.get("current_phase").cloned().unwrap_or(Value::Null));
    out.insert("result_round_count".into(), json!(count("rounds")));
    out.insert("result_fact_count".into(), json!(count("established_facts")));
    if let Some(a) = state.and_then(|s| s.get("current_ambiguity")).filter(|v| v.is_number()) {
        out.insert("result_ambiguity".into(), a.clone());
    }
    Ok(out)
}

fn handle_apply(args: &[String], cwd: &Path, env_session: Option<&str>) -> Result<Summary, StageError> {
    let session = resolve_session(args, None, env_session)?;
    let store = Store::new(cwd, &session);
    let _lock = lock(&store)?;
    let state_path = Store::display(&store.mode_path(SKILL));
    let draft = require_draft(read_draft(&store), &session)?;
    let current = read_current(&store)?;
    let head = |revision: u64| summary(vec![("ok", json!(true)), ("verb", json!("apply")), ("draft_id", json!(draft.draft_id)), ("transition", json!(draft.transition)), ("session_id", json!(session)), ("applied_revision", json!(revision)), ("state_path", json!(state_path))]);
    // 커밋 뒤 초안을 지우지 못하고 멈춘 적용은 `last_applied_draft_id`로 알아보고 정리만 한다.
    if current.value.get("last_applied_draft_id").and_then(Value::as_str) == Some(draft.draft_id.as_str()) {
        remove_draft_if_matches(&store, Some(&draft.draft_id));
        let mut out = head(current.revision);
        out.insert("already_applied".into(), json!(true));
        return Ok(out);
    }
    if draft_is_stale(&draft, &current) {
        remove_draft_if_matches(&store, Some(&draft.draft_id));
        return Err(err("DI_STAGE_REVISION_CONFLICT", format!("state moved since staging (revision {} -> {} or content changed); the draft was invalidated", draft.staged_against_revision, current.revision), Some(RESTAGE)));
    }
    let now = now_iso();
    let mut merged = compute_merged(&current.value, &draft.payload, &session, &now)?;
    merged.insert("last_applied_draft_id".into(), json!(draft.draft_id));
    let digest: String = Sha256::digest(serde_json::to_string(&merged).unwrap_or_default().as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    let revision = write_guarded(&store, merged.clone(), current.revision, &format!("gjc deep-interview apply ({})", draft.transition), &draft.draft_id, "apply-staged-transition", &now)?;
    remove_draft_if_matches(&store, Some(&draft.draft_id));
    touch_activity(&store, Some(&store.mode_path(SKILL)), "deep-interview-stage");
    sync_hud(&store, &merged, &now, None);
    let mut out = head(revision);
    if let Some(a) = plain(merged.get("state")).and_then(|s| s.get("current_ambiguity")).filter(|v| v.is_number()) {
        out.insert("current_ambiguity".into(), a.clone());
    }
    out.insert("content_sha256".into(), json!(digest[..32]));
    Ok(out)
}

fn handle_discard(args: &[String], cwd: &Path, env_session: Option<&str>) -> Result<Summary, StageError> {
    let session = resolve_session(args, None, env_session)?;
    let store = Store::new(cwd, &session);
    let _lock = lock(&store)?;
    let read = read_draft(&store);
    let valid = match &read {
        DraftRead::Valid(d) => Some((d.draft_id.clone(), d.transition.clone())),
        _ => None,
    };
    let removed = remove_draft_if_matches(&store, valid.as_ref().map(|(id, _)| id.as_str()));
    let mut out = summary(vec![("ok", json!(true)), ("verb", json!("discard")), ("session_id", json!(session)), ("removed", json!(removed))]);
    if let Some((id, transition)) = valid {
        out.insert("draft_id".into(), json!(id));
        out.insert("transition".into(), json!(transition));
    }
    Ok(out)
}

fn handle_read(args: &[String], cwd: &Path, env_session: Option<&str>) -> Result<Summary, StageError> {
    let session = resolve_session(args, None, env_session)?;
    let store = Store::new(cwd, &session);
    let current = read_current(&store)?;
    let state_path = Store::display(&store.mode_path(SKILL));
    if !current.exists {
        return Ok(summary(vec![("ok", json!(true)), ("verb", json!("read")), ("session_id", json!(session)), ("exists", json!(false)), ("state_path", json!(state_path))]));
    }
    let mut out = summary(vec![("ok", json!(true)), ("verb", json!("read")), ("session_id", json!(session)), ("exists", json!(true)), ("state_path", json!(state_path)), ("revision", json!(current.revision)), ("content_sha256", json!(current.sha256)), ("envelope", Value::Object(current.value))]);
    if let DraftRead::Valid(d) = read_draft(&store) {
        out.insert("pending_draft".into(), json!({"draft_id": d.draft_id, "transition": d.transition, "created_at": d.created_at}));
    }
    Ok(out)
}

fn handle_write(args: &[String], cwd: &Path, env_session: Option<&str>) -> Result<Summary, StageError> {
    let raw = parse_input(required_input(args, "write")?, cwd)?;
    let session = resolve_session(args, raw.get("session_id"), env_session)?;
    let reset = has_flag(args, "--reset");
    let (payload, ignored) = sanitize(raw);
    assert_core_payload(&payload)?;
    let store = Store::new(cwd, &session);
    let _lock = lock(&store)?;
    if let DraftRead::Valid(d) = read_draft(&store) {
        return Err(err("DI_STAGE_DRAFT_EXISTS", format!("a staged draft is pending (draft_id={}); direct write would race it", d.draft_id), Some("apply it (`gjc deep-interview apply`) or discard it (`gjc deep-interview discard`) first")));
    }
    let current = read_current(&store)?;
    let inner = plain(current.value.get("state")).cloned().unwrap_or_default();
    if reset && inner.contains_key("crystal") {
        return Err(err("DI_STAGE_MERGE_REJECTED", "reset cannot rewrite canonical Crystal state", Some("clear the workflow explicitly or continue through the approval and handoff lifecycle")));
    }
    let now = now_iso();
    let draft_id = uuid::Uuid::new_v4().to_string();
    // 초기화는 잠긴 의도 계약만 남긴다(원본: 정의되지 않은 값은 키도 없다).
    let base = if reset {
        let mut kept = Map::new();
        for key in ["intent_contract", "intent_contract_required"] {
            if let Some(v) = inner.get(key) {
                kept.insert(key.into(), v.clone());
            }
        }
        let mut b = Map::new();
        b.insert("state".into(), Value::Object(kept));
        b
    } else {
        current.value.clone()
    };
    let mut merged = compute_merged(&base, &payload, &session, &now)?;
    merged.insert("last_applied_draft_id".into(), json!(draft_id));
    let command = if reset { "gjc deep-interview write --reset" } else { "gjc deep-interview write" };
    let revision = write_guarded(&store, merged.clone(), current.revision, command, &draft_id, if reset { "write-reset" } else { "write-incremental" }, &now)?;
    touch_activity(&store, Some(&store.mode_path(SKILL)), "deep-interview-stage");
    sync_hud(&store, &merged, &now, None);
    let mut out = summary(vec![("ok", json!(true)), ("verb", json!("write")), ("mode", json!(if reset { "reset" } else { "incremental" })), ("session_id", json!(session)), ("applied_revision", json!(revision)), ("state_path", json!(Store::display(&store.mode_path(SKILL))))]);
    if let Some(a) = plain(merged.get("state")).and_then(|s| s.get("current_ambiguity")).filter(|v| v.is_number()) {
        out.insert("current_ambiguity".into(), a.clone());
    }
    if !ignored.is_empty() {
        out.insert("ignored_runtime_owned_keys".into(), json!(ignored));
    }
    Ok(out)
}

/// 단계 동사 하나를 돈다(원본 `runDeepInterviewStageCommand`). `clear`·`handoff`는 부르는 쪽이 `gjc state`로 넘긴다.
pub fn run(verb: &str, args: &[String], cwd: &Path, env_session: Option<&str>) -> CliOutcome {
    let json_out = has_flag(args, "--json");
    let result = match verb {
        "stage" => handle_stage(args, cwd, env_session),
        "check" => handle_check(args, cwd, env_session),
        "apply" => handle_apply(args, cwd, env_session),
        "discard" => handle_discard(args, cwd, env_session),
        "read" => handle_read(args, cwd, env_session),
        _ => handle_write(args, cwd, env_session),
    };
    match result {
        Ok(s) => {
            let code = if s.get("ok") == Some(&Value::Bool(false)) { 3 } else { 0 };
            let stdout = if json_out {
                format!("{}\n", Value::Object(s))
            } else {
                let parts: Vec<String> = s.iter().map(|(k, v)| format!("{k}={}", v.as_str().map_or_else(|| v.to_string(), str::to_string))).collect();
                format!("{}\n", parts.join(" "))
            };
            CliOutcome { code, stdout, stderr: String::new() }
        }
        Err(e) if e.code.is_empty() => CliOutcome { code: 1, stdout: String::new(), stderr: e.message },
        Err(e) => {
            let stderr = if json_out {
                let mut body = summary(vec![("ok", json!(false)), ("code", json!(e.code)), ("message", json!(e.message))]);
                if let Some(r) = e.recovery {
                    body.insert("recovery".into(), json!(r));
                }
                Value::Object(body).to_string()
            } else {
                match e.recovery {
                    Some(r) => format!("{}: {}\nrecovery: {r}", e.code, e.message),
                    None => format!("{}: {}", e.code, e.message),
                }
            };
            CliOutcome { code: 2, stdout: String::new(), stderr }
        }
    }
}

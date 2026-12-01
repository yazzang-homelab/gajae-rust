//! 결정화 계보(Crystal)의 사용자 실행 승인(원본 `state-runtime.ts`의 `recordDeepInterviewExecutionApproval`·
//! `revokeDeepInterviewExecutionApproval`·`readDeepInterviewExecutionApprovalRecord`·`assertExecutionApprovalRecordMatchesCurrentState`·
//! `handleApproveExecutionRecordLocked`·`assertSanctionedExecutionApprovalAudit`·`assertRalplanApprovalRecordCurrent`·
//! `assertDeepInterviewExecutionLineage`, `assertDeepInterviewHandoffReady`의 결정화 구간,
//! `deep-interview-runtime.ts`의 `assertDeepInterviewCrystalCoversLiveTranscript`).
//!
//! 질문 도구가 결정화된 명세의 실행 승인 게이트에서 ultragoal 실행 답을 받으면 `deep-interview-execution-approval.json`을 남긴다.
//! 기록은 게시된 결정(판·근거 다이제스트·정규 렌더링 해시)·상태 판·대화 기록 경계에 묶인다.
//! `gjc state deep-interview approve-execution`이 이를 소비해 상태에 승인 영수증을 적고(트랜잭션 기록으로 중단을 복구),
//! ultragoal로 넘기는 핸드오프는 영수증·대화 기록 경계·승인 감사 줄을 다시 확인한다.

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::approval::{self, LINEAGE, Lineage};
use super::di_crystal_core::{self as core, Message};
use super::exec_approval::{self as ea, ApprovalAnswer, MAX_AGE_MS, Status};
use super::ralplan::normalize;
use super::{AuditLine, Store, di_crystal, di_spec, di_stage, encode_session, maint, now_iso, plus_fresh, state_lock, text};

const SKILL: &str = "deep-interview";
const RECORD_FILE: &str = "deep-interview-execution-approval.json";
const INDEX_FILE: &str = "deep-interview-approval-audit.json";
const RECORD_MAX_BYTES: u64 = 16 * 1024;
const SPEC_MAX_BYTES: u64 = 100_000;
const MAX_SAFE: f64 = 9_007_199_254_740_991.0;
const CRYSTALLIZE_COMMAND: &str = "gjc deep-interview crystallize";
const RALPLAN_HANDOFF_COMMAND: &str = "gjc state deep-interview handoff --to ralplan";
const APPROVE_COMMAND: &str = "gjc state deep-interview approve-execution";
const INVALID: &str = "deep-interview execution approval record is invalid";
const STALE: &str = "deep-interview execution approval record is stale or consumed";
const MISMATCH: &str = "deep-interview execution approval record does not match current Crystal";
const NO_PROVENANCE: &str = "deep-interview execution approval lacks explicit provenance";
const NO_TRANSITION: &str = "deep-interview execution approval lacks sanctioned transition provenance";
const NO_AUDIT: &str = "deep-interview execution approval lacks sanctioned approval audit record";

type Rec = Map<String, Value>;

pub(super) fn record_path(store: &Store) -> PathBuf {
    store.state_dir().join(RECORD_FILE)
}

fn audit_path(store: &Store) -> PathBuf {
    store.state_dir().join("audit.jsonl")
}

fn index_path(store: &Store) -> PathBuf {
    store.state_dir().join(INDEX_FILE)
}

fn plain(v: Option<&Value>) -> Option<&Rec> {
    v.and_then(Value::as_object)
}

fn str_of<'a>(m: &'a Rec, key: &str) -> Option<&'a str> {
    m.get(key).and_then(Value::as_str)
}

/// `Number.isSafeInteger`.
fn safe_int(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|n| n.fract() == 0.0 && n.abs() <= MAX_SAFE)
}

fn is_sha(v: Option<&Value>) -> bool {
    ea::is_hex64(v)
}

fn id_ok(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str).is_some_and(ea::id_ok)
}

fn abs_path(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str).is_some_and(|p| Path::new(p).is_absolute())
}

/// 원본 `isSamePathIdentity`(값이 글이 아니면 거짓).
fn same(v: Option<&Value>, expected: &Path) -> bool {
    ea::same_identity(v, expected)
}

/// `samePathIdentityOrBothAbsent`.
fn same_or_absent(left: Option<&Value>, right: Option<&Value>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(_), Some(r)) => r.as_str().is_some_and(|r| same(left, Path::new(r))),
        _ => false,
    }
}

/// 원본 `existingStateRevision`: 유한한 수면 그 값, 아니면 0.
fn existing_revision(envelope: &Rec) -> f64 {
    envelope.get("state_revision").and_then(Value::as_f64).unwrap_or(0.0)
}

fn json_text(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

fn ms(ts: Option<&str>) -> Option<i64> {
    ts.and_then(ea::iso_ms)
}

/// 원본 `crystalCanonicalDigest`.
fn crystal_digest(crystal: &Value) -> String {
    ea::sha256_hex(core::crystal_markdown(crystal).as_bytes())
}

// ───────────────────────────── 결정 검사 ─────────────────────────────

/// 원본 `requireReadyCanonicalCrystal`.
pub(super) fn ready_crystal(value: Option<&Value>) -> Result<&Rec, String> {
    let Some(c) = plain(value).filter(|c| str_of(c, "lifecycle") == Some("ready")) else { return Err("approve-execution requires a ready canonical Crystal".into()) };
    if c.get("schema_version").and_then(Value::as_f64) != Some(1.0) || safe_int(c.get("spec_version")).is_none_or(|v| v < 1.0) {
        return Err("approve-execution requires a versioned canonical Crystal".into());
    }
    let source_err = || "approve-execution requires canonical Crystal source evidence".to_string();
    let Some(source) = plain(c.get("source")) else { return Err(source_err()) };
    let Some(raw) = source.get("messages").and_then(Value::as_array) else { return Err(source_err()) };
    let (Some(revision), Some(start), Some(end)) = (safe_int(source.get("revision")), safe_int(source.get("start")), safe_int(source.get("end"))) else { return Err(source_err()) };
    if !is_sha(source.get("digest")) {
        return Err(source_err());
    }
    let authentic = || "approve-execution requires authentic Crystal source evidence".to_string();
    let mut messages = Vec::with_capacity(raw.len());
    for m in raw {
        let m = m.as_object().ok_or_else(authentic)?;
        let (Some(index), Some(role), Some(content)) = (m.get("index").and_then(Value::as_f64), str_of(m, "role"), str_of(m, "content")) else { return Err(authentic()) };
        messages.push(Message { index: index as u64, role: role.to_string(), content: content.to_string() });
    }
    if revision < 0.0 || start < 0.0 || end < 0.0 || core::snapshot_digest(revision as u64, start as u64, end as u64, &messages) != str_of(source, "digest").unwrap_or("") {
        return Err(authentic());
    }
    let complete = c.get("items").and_then(Value::as_array).is_some_and(|i| !i.is_empty()) && c.get("delta").is_some_and(Value::is_object);
    if !complete {
        return Err("approve-execution requires complete canonical Crystal evidence".into());
    }
    let safe_id = |v: &Value| v.as_str().is_some_and(|s| s.chars().next().is_some_and(|f| f.is_ascii_alphanumeric()) && s.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | ':' | '-')));
    let items = c["items"].as_array().map(Vec::as_slice).unwrap_or_default();
    let unsafe_ids = items.iter().any(|i| i.as_object().is_none_or(|o| !o.get("id").is_some_and(safe_id)))
        || ["removed_ids", "pending_removals"].iter().any(|f| c.get(*f).is_some_and(|v| v.as_array().is_none_or(|a| a.iter().any(|id| !safe_id(id)))))
        || c.get("removed_item_anchors").is_some_and(|v| v.as_array().is_none_or(|a| a.iter().any(|x| x.as_object().is_none_or(|o| !o.get("item").is_some_and(safe_id)))));
    if unsafe_ids {
        return Err("approve-execution requires safe canonical Crystal identifiers".into());
    }
    if str_of(c, "execution_approval") != Some("not-approved") {
        return Err("canonical Crystal must remain execution_approval: not-approved".into());
    }
    Ok(c)
}

/// 상태 영수증이 결정 게시(`crystallize`) 또는 ralplan 핸드오프의 정규 영수증인가.
fn publication_receipt_ok(envelope: &Rec, ralplan_approval: bool, state_path: &Path) -> bool {
    let Some(receipt) = plain(envelope.get("receipt")) else { return false };
    let checksum = plain(receipt.get("content_sha256"));
    let (owner, command) = if ralplan_approval { ("gjc-state-cli", RALPLAN_HANDOFF_COMMAND) } else { ("gjc-runtime", CRYSTALLIZE_COMMAND) };
    str_of(receipt, "owner") == Some(owner)
        && str_of(receipt, "command") == Some(command)
        && checksum.is_some_and(|c| str_of(c, "algorithm") == Some("sha256") && is_sha(c.get("value")) && same(c.get("covered_path"), state_path))
}

// ───────────────────────────── 승인 기록 ─────────────────────────────

/// 원본 `assertExecutionApprovalRecordShape`.
fn assert_shape(value: &Value) -> Result<&Rec, String> {
    const ALLOWED: [&str; 27] = [
        "schema_version", "status", "session_id", "target", "state_path", "state_revision", "spec_path", "spec_sha256", "crystal_spec_version", "crystal_source_digest", "crystal_digest", "question_id", "gate_id", "answer_hash", "transcript_path", "transcript_sha256", "transcript_boundary", "approval_stage", "ralplan_state_path", "ralplan_state_revision", "ralplan_run_id", "ralplan_final_path", "ralplan_final_sha256", "created_at", "expires_at", "consumed_at", "consumed_mutation_id",
    ];
    let Some(v) = value.as_object() else { return Err(INVALID.into()) };
    if v.keys().any(|k| !ALLOWED.contains(&k.as_str())) {
        return Err(INVALID.into());
    }
    let valid = v.get("schema_version").and_then(Value::as_f64) == Some(1.0)
        && matches!(str_of(v, "status"), Some("pending" | "consumed"))
        && id_ok(v.get("session_id"))
        && str_of(v, "target") == Some("ultragoal")
        && abs_path(v.get("state_path"))
        && safe_int(v.get("state_revision")).is_some_and(|r| r >= 0.0)
        && abs_path(v.get("spec_path"))
        && is_sha(v.get("spec_sha256"))
        && safe_int(v.get("crystal_spec_version")).is_some_and(|r| r >= 1.0)
        && is_sha(v.get("crystal_source_digest"))
        && is_sha(v.get("crystal_digest"))
        && id_ok(v.get("question_id"))
        && id_ok(v.get("gate_id"))
        && is_sha(v.get("answer_hash"))
        && abs_path(v.get("transcript_path"))
        && is_sha(v.get("transcript_sha256"))
        && v.get("transcript_boundary").is_some_and(ea::boundary_ok)
        && v.get("created_at").is_some_and(Value::is_string)
        && v.get("expires_at").is_some_and(Value::is_string);
    if !valid {
        return Err(INVALID.into());
    }
    let (created, expires) = (ms(str_of(v, "created_at")), ms(str_of(v, "expires_at")));
    if !matches!((created, expires), (Some(c), Some(e)) if e > c && e - c <= MAX_AGE_MS) {
        return Err("deep-interview execution approval record timestamp is invalid".into());
    }
    if str_of(v, "status") == Some("pending") {
        if v.contains_key("consumed_at") || v.contains_key("consumed_mutation_id") {
            return Err(INVALID.into());
        }
    } else if ms(str_of(v, "consumed_at")).is_none() || !id_ok(v.get("consumed_mutation_id")) {
        return Err(INVALID.into());
    }
    let stage = v.get("approval_stage");
    if stage.is_some_and(|s| !matches!(s.as_str(), Some("deep-interview" | "ralplan"))) {
        return Err(INVALID.into());
    }
    let ralplan_fields = ["ralplan_state_path", "ralplan_state_revision", "ralplan_run_id", "ralplan_final_path", "ralplan_final_sha256"];
    if stage.and_then(Value::as_str) == Some("ralplan") {
        let ok = abs_path(v.get("ralplan_state_path")) && safe_int(v.get("ralplan_state_revision")).is_some_and(|r| r >= 0.0) && id_ok(v.get("ralplan_run_id")) && abs_path(v.get("ralplan_final_path")) && is_sha(v.get("ralplan_final_sha256"));
        if !ok {
            return Err(INVALID.into());
        }
    } else if ralplan_fields.iter().any(|f| v.contains_key(*f)) {
        return Err(INVALID.into());
    }
    Ok(v)
}

/// 원본 `readDeepInterviewExecutionApprovalRecord`.
fn read_record(store: &Store) -> Result<Option<Rec>, String> {
    let Some(raw) = ea::read_bounded(&record_path(store), RECORD_MAX_BYTES, "deep-interview execution approval record")? else { return Ok(None) };
    let parsed: Value = serde_json::from_str(&raw).map_err(|_| INVALID.to_string())?;
    assert_shape(&parsed).map(|r| Some(r.clone()))
}

/// 원본 `assertExecutionApprovalSpecIdentity`.
fn assert_spec_identity(record: &Rec) -> Result<(), String> {
    let content = ea::read_bounded(Path::new(str_of(record, "spec_path").unwrap_or("")), SPEC_MAX_BYTES, "deep-interview execution approval spec")?;
    if content.is_none_or(|c| ea::sha256_hex(c.as_bytes()) != str_of(record, "spec_sha256").unwrap_or("")) {
        return Err("deep-interview execution approval spec identity mismatch".into());
    }
    Ok(())
}

/// 산출물을 원자적으로 쓰고 산출물 쓰기 감사 줄을 남긴다(원본 `writeArtifact`).
fn write_artifact(store: &Store, path: &Path, content: &str, owner: &str, mutation_id: Option<&str>) -> Result<(), String> {
    di_spec::write_text_atomic(path, content).map_err(|f| f.message)?;
    let random = uuid::Uuid::new_v4().to_string();
    store.audit_line(AuditLine { skill: Some(SKILL), category: "artifact", verb: "write", owner, mutation_id: mutation_id.unwrap_or(&random), extra: Map::new(), forced: false, paths: &[path.to_path_buf()] });
    Ok(())
}

/// 원본 `writeDeepInterviewExecutionApprovalRecord`.
fn write_record(store: &Store, record: &Rec) -> Result<(), String> {
    write_artifact(store, &record_path(store), &format!("{}\n", Value::Object(record.clone())), "gjc-runtime", None)
}

struct MatchOptions<'a> {
    state_path: &'a Path,
    envelope: &'a Rec,
    crystal: &'a Rec,
    record_revision: Option<f64>,
    allow_consumed: bool,
}

/// 원본 `assertExecutionApprovalRecordMatchesCurrentState`.
fn assert_matches(store: &Store, record: &Rec, o: &MatchOptions) -> Result<(), String> {
    let now = chrono::Utc::now().timestamp_millis();
    let (created, expires) = (ms(str_of(record, "created_at")), ms(str_of(record, "expires_at")));
    let consumed = str_of(record, "status") == Some("consumed");
    let (Some(created), Some(expires)) = (created, expires) else { return Err(STALE.into()) };
    if (consumed && !o.allow_consumed) || (!o.allow_consumed && (created > now + 30_000 || expires <= now)) {
        return Err(STALE.into());
    }
    if consumed && ms(str_of(record, "consumed_at")).is_none_or(|c| c < created || c > now + 30_000) {
        return Err("deep-interview execution approval record provenance is invalid".into());
    }
    let expected_sha = str_of(o.envelope, "spec_sha256").unwrap_or("");
    let revision = o.record_revision.unwrap_or_else(|| existing_revision(o.envelope));
    let spec_matches = str_of(o.envelope, "spec_path").is_some_and(|p| same(record.get("spec_path"), Path::new(p)));
    let crystal = Value::Object(o.crystal.clone());
    let source_digest = o.crystal.get("source").and_then(|s| s.get("digest"));
    let matches = str_of(record, "session_id") == Some(store.session_id.as_str())
        && same(record.get("state_path"), o.state_path)
        && record.get("state_revision").and_then(Value::as_f64) == Some(revision)
        && spec_matches
        && str_of(record, "spec_sha256") == Some(expected_sha)
        && record.get("crystal_spec_version").and_then(Value::as_f64) == o.crystal.get("spec_version").and_then(Value::as_f64)
        && record.get("crystal_source_digest") == source_digest
        && str_of(record, "crystal_digest") == Some(crystal_digest(&crystal).as_str());
    if !matches {
        return Err(MISMATCH.into());
    }
    Ok(())
}

/// 원본 `assertRalplanApprovalRecordCurrent`.
fn assert_ralplan_record_current(store: &Store, record: &Rec, state: Option<&Value>) -> Result<(), String> {
    if str_of(record, "approval_stage") != Some("ralplan") {
        return Ok(());
    }
    let owned;
    let state = match state {
        Some(s) => s,
        None => {
            let read = store.read_mode("ralplan").and_then(|v| v.as_object().cloned()).ok_or("Ralplan execution approval final state is unavailable")?;
            owned = Value::Object(maint::migrate_workflow_state(read, "ralplan").map_err(|_| "Ralplan execution approval final state is unavailable")?);
            &owned
        }
    };
    let evidence = approval::final_evidence(store, state).ok_or("Ralplan execution approval final evidence is unavailable")?;
    let ok = same(record.get("ralplan_state_path"), &store.mode_path("ralplan"))
        && str_of(record, "ralplan_run_id") == Some(evidence.run_id.as_str())
        && same(record.get("ralplan_final_path"), &evidence.final_path)
        && str_of(record, "ralplan_final_sha256") == Some(evidence.final_sha256.as_str())
        && (record.get("ralplan_state_revision").and_then(Value::as_f64) == Some(evidence.state_revision) || text(state, "current_phase") == "handoff");
    if !ok {
        return Err("Ralplan execution approval does not match current final plan".into());
    }
    Ok(())
}

// ───────────────────────────── 질문 도구 쪽 ─────────────────────────────

/// 원본 `assertDeepInterviewCrystalCoversLiveTranscript`: 저장된 결정의 근거가 살아 있는 대화 기록과 맞는가.
/// `require_tail`이면 결정 뒤에는 어시스턴트·도구 결과만 와야 한다. 대화 기록 경로와 해시를 돌려준다.
pub(super) fn covers_live_transcript(store: &Store, require_tail: bool) -> Result<(PathBuf, String), String> {
    let parsed = fs::read_to_string(store.mode_path(SKILL)).ok().and_then(|t| di_stage::parse_js_json(&t).ok()).ok_or("execution approval requires valid Deep Interview state")?;
    let Some(inner) = plain(parsed.get("state")).filter(|_| parsed.is_object()) else { return Err("execution approval requires canonical Crystal state".into()) };
    let crystal = inner.get("crystal").cloned().unwrap_or(Value::Null);
    di_crystal::parse_stored(&crystal).map_err(|f| f.message)?;
    let live = di_crystal::live_snapshot(&store.cwd, &store.session_id, &store.cwd, None).map_err(|f| f.message)?;
    let source = di_crystal::verify_source(&crystal, &live).map_err(|f| f.message)?;
    if require_tail && live.messages[(source.end as usize + 1)..].iter().any(|m| !matches!(m.role.as_str(), "assistant" | "toolResult")) {
        return Err("execution approval requires re-crystallization after transcript changes".into());
    }
    Ok((live.path, live.sha256))
}

/// 원본 `recordDeepInterviewExecutionApproval`.
#[allow(clippy::too_many_lines)]
pub(super) fn record(store: &Store, answer: &ApprovalAnswer, transcript_path: &Path, transcript_sha: &str) -> Result<(), String> {
    if !ea::id_ok(&store.session_id) || !ea::id_ok(answer.question_id) || !ea::id_ok(answer.tool_call_id) {
        return Err("deep-interview execution approval descriptor is invalid".into());
    }
    if answer.selected.len() != 1 {
        return Err("deep-interview execution approval answer is invalid".into());
    }
    let ralplan_stage = answer.stage == "ralplan";
    let state_path = store.mode_path(SKILL);
    let _state_lock = state_lock::hold(&state_path)?;
    let current = store.read_mode(SKILL).and_then(|v| v.as_object().cloned()).ok_or("deep-interview execution approval requires valid current state")?;
    let envelope = di_stage::normalize(&current);
    let ralplan_approval = ralplan_stage
        && envelope.get("active") == Some(&Value::Bool(false))
        && str_of(&envelope, "handoff_to") == Some("ralplan")
        && str_of(&envelope, "handoff_at").is_some_and(|at| approval::audited_handoff(store, "ralplan", at));
    let mut ralplan_final = None;
    if ralplan_approval {
        let read = store.read_mode("ralplan").and_then(|v| v.as_object().cloned()).ok_or("Ralplan execution approval requires valid final state")?;
        let ralplan = Value::Object(maint::migrate_workflow_state(read, "ralplan").map_err(|_| "Ralplan execution approval requires valid final state")?);
        if ralplan.get("active") != Some(&Value::Bool(true)) || text(&ralplan, "current_phase") != "final" {
            return Err("Ralplan execution approval requires current final plan".into());
        }
        ralplan_final = Some(approval::final_evidence(store, &ralplan).ok_or("Ralplan execution approval requires verified final plan evidence")?);
    }
    if envelope.get("version") != Some(&json!(2)) || (envelope.get("active") != Some(&Value::Bool(true)) && !ralplan_approval) || str_of(&envelope, "current_phase") != Some("handoff") {
        return Err("deep-interview execution approval requires active handoff state".into());
    }
    let empty = Map::new();
    let inner = plain(envelope.get("state")).unwrap_or(&empty);
    let crystal = ready_crystal(inner.get("crystal"))?;
    if str_of(inner, "execution_approval") == Some("approved") {
        return Err("deep-interview execution approval is already consumed".into());
    }
    if !publication_receipt_ok(&envelope, ralplan_approval, &state_path) {
        return Err("deep-interview execution approval requires a published Crystal".into());
    }
    if let Some(w) = maint::warn_out_of_band(store, SKILL, &state_path, false) {
        return Err(format!("{w}; execution approval refuses tampered mode-state"));
    }
    let envelope_value = Value::Object(envelope.clone());
    ea::handoff_ready(store, &envelope_value, false)?;
    let spec_path = str_of(&envelope, "spec_path").map(|p| normalize(&store.cwd.join(p))).unwrap_or_default();
    let crystal_value = Value::Object(crystal.clone());
    let spec_content = ea::read_bounded(&spec_path, SPEC_MAX_BYTES, "canonical Crystal spec")?;
    let Some(spec_content) = spec_content.filter(|c| *c == core::crystal_markdown(&crystal_value)) else {
        return Err("deep-interview execution approval requires canonical Crystal spec identity".into());
    };
    let current_revision = safe_int(Some(&json!(existing_revision(&envelope)))).filter(|r| *r >= 0.0).ok_or("deep-interview execution approval requires a valid state revision")?;
    let current_presentation = match &ralplan_final {
        Some(f) => ea::presentation(&state_path, current_revision, &f.final_path, &f.final_sha256, Some(&f.run_id)),
        None => ea::presentation(&state_path, current_revision, &spec_path, str_of(&envelope, "spec_sha256").unwrap_or(""), None),
    };
    if json_text(answer.presentation) != json_text(&Value::Object(current_presentation)) {
        return Err("deep-interview execution approval publication changed while awaiting consent".into());
    }
    if !ea::id_ok(answer.gate_id) {
        return Err("deep-interview execution approval descriptor is invalid".into());
    }
    let now = chrono::Utc::now().timestamp_millis();
    let mut record = Map::new();
    record.insert("schema_version".into(), json!(1));
    record.insert("status".into(), json!("pending"));
    record.insert("session_id".into(), json!(store.session_id));
    record.insert("target".into(), json!("ultragoal"));
    record.insert("state_path".into(), json!(ea::display(&state_path)));
    record.insert("state_revision".into(), json!(current_revision as u64));
    record.insert("spec_path".into(), json!(ea::display(&spec_path)));
    record.insert("spec_sha256".into(), json!(ea::sha256_hex(spec_content.as_bytes())));
    record.insert("crystal_spec_version".into(), crystal.get("spec_version").cloned().unwrap_or(Value::Null));
    record.insert("crystal_source_digest".into(), crystal.get("source").and_then(|s| s.get("digest")).cloned().unwrap_or(Value::Null));
    record.insert("crystal_digest".into(), json!(crystal_digest(&crystal_value)));
    record.insert("question_id".into(), json!(answer.question_id));
    record.insert("gate_id".into(), json!(answer.gate_id));
    record.insert("answer_hash".into(), json!(super::di_record::answer_hash(answer.selected, None)));
    record.insert("transcript_path".into(), json!(ea::display(transcript_path)));
    record.insert("transcript_sha256".into(), json!(transcript_sha));
    record.insert("transcript_boundary".into(), ea::capture_boundary(&store.cwd, &store.session_id, transcript_path, transcript_sha, answer.tool_call_id)?);
    record.insert("approval_stage".into(), json!(answer.stage));
    if let Some(f) = &ralplan_final {
        record.insert("ralplan_state_path".into(), json!(ea::display(&store.mode_path("ralplan"))));
        record.insert("ralplan_state_revision".into(), json!(f.state_revision as u64));
        record.insert("ralplan_run_id".into(), json!(f.run_id));
        record.insert("ralplan_final_path".into(), json!(ea::display(&f.final_path)));
        record.insert("ralplan_final_sha256".into(), json!(f.final_sha256));
    }
    record.insert("created_at".into(), json!(ea::iso_at(now)));
    record.insert("expires_at".into(), json!(ea::iso_at(now + MAX_AGE_MS)));
    let _record_lock = state_lock::hold(&record_path(store))?;
    let existing = read_record(store)?;
    let field = |m: &Rec, k: &str| m.get(k).cloned();
    if let Some(existing) = existing.as_ref().filter(|e| str_of(e, "status") == Some("consumed")) {
        if field(&record, "gate_id") == field(existing, "gate_id") {
            return Err("deep-interview execution approval record is already consumed".into());
        }
        let num = |m: &Rec, k: &str| m.get(k).and_then(Value::as_f64).unwrap_or(0.0);
        let new_publication = str_of(inner, "execution_approval") == Some("not-approved")
            && !inner.contains_key("execution_approval_receipt")
            && (ralplan_approval || plain(envelope.get("receipt")).and_then(|r| str_of(r, "command")) == Some(CRYSTALLIZE_COMMAND))
            && num(&record, "crystal_spec_version") > num(existing, "crystal_spec_version")
            && field(&record, "crystal_source_digest") != field(existing, "crystal_source_digest")
            && field(&record, "spec_sha256") != field(existing, "spec_sha256")
            && crystal.get("delta").and_then(|d| d.get("approval_invalidated")) == Some(&Value::Bool(true));
        if !new_publication && !str_of(existing, "consumed_mutation_id").unwrap_or("").starts_with("deep-interview:approval-revoked:") {
            return Err("deep-interview execution approval record is already consumed".into());
        }
        if new_publication {
            let version = existing.get("crystal_spec_version").map(|v| v.to_string()).unwrap_or_default();
            let archive = PathBuf::from(format!("{}.{version}.{}.consumed", ea::display(&record_path(store)), str_of(existing, "spec_sha256").unwrap_or("")));
            write_artifact(store, &archive, &format!("{}\n", Value::Object(existing.clone())), "gjc-runtime", None)?;
        }
    }
    if let Some(existing) = existing.as_ref().filter(|e| str_of(e, "status") == Some("pending")) {
        assert_spec_identity(existing)?;
        let opts = MatchOptions { state_path: &state_path, envelope: &envelope, crystal, record_revision: None, allow_consumed: false };
        match assert_matches(store, existing, &opts) {
            Ok(()) => {
                if ["question_id", "gate_id", "answer_hash", "target"].iter().all(|k| field(existing, k) == field(&record, k)) {
                    return Ok(());
                }
            }
            Err(e) if e == STALE || e == MISMATCH => {}
            Err(e) => return Err(e),
        }
        if field(&record, "gate_id") == field(existing, "gate_id") {
            return Err("deep-interview execution approval consent replay refused".into());
        }
    }
    write_record(store, &record)
}

/// 원본 `revokeDeepInterviewExecutionApproval`: 대기 중인 결정화 승인을 소비된 것으로 거둔다.
pub(super) fn revoke(store: &Store) -> Result<(), String> {
    let _lock = state_lock::hold(&record_path(store))?;
    let Some(mut existing) = read_record(store)?.filter(|e| str_of(e, "status") == Some("pending")) else { return Ok(()) };
    let revoked_at = now_iso();
    existing.insert("status".into(), json!("consumed"));
    existing.insert("consumed_at".into(), json!(revoked_at));
    existing.insert("consumed_mutation_id".into(), json!(format!("deep-interview:approval-revoked:{revoked_at}")));
    write_record(store, &existing)
}

// ───────────────────────────── 트랜잭션 기록 ─────────────────────────────

fn journal_path(store: &Store, mutation_id: &str) -> PathBuf {
    store.state_dir().join("transactions").join(format!("{}.json", encode_session(mutation_id)))
}

fn pretty(v: &Value) -> String {
    format!("{}\n", serde_json::to_string_pretty(v).unwrap_or_default())
}

/// 원본 `readWorkflowTransactionJournal`.
fn read_journal(store: &Store, mutation_id: &str) -> Result<Option<Rec>, String> {
    match fs::read_to_string(journal_path(store, mutation_id)) {
        Ok(t) => serde_json::from_str::<Value>(&t).map(|v| v.as_object().cloned()).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// 원본 `beginWorkflowTransactionJournal`(이미 있으면 그대로 둔다).
fn begin_journal(store: &Store, mutation_id: &str, paths: &[&Path]) -> Result<(), String> {
    let path = journal_path(store, mutation_id);
    let now = now_iso();
    let doc = json!({"version": 1, "mutation_id": mutation_id, "status": "pending", "created_at": now, "updated_at": now, "caller": SKILL, "paths": paths.iter().map(|p| ea::display(p)).collect::<Vec<_>>(), "steps": []});
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(mut f) => f.write_all(pretty(&doc).as_bytes()).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// 원본 `updateWorkflowTransactionJournal`.
fn update_journal(store: &Store, mutation_id: &str, steps: &[&str], offset: Option<Option<u64>>) -> Result<(), String> {
    let path = journal_path(store, mutation_id);
    let mut current = fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default();
    current.insert("steps".into(), json!(steps));
    if let Some(offset) = offset {
        match offset {
            Some(o) => current.insert("approval_audit_offset".into(), json!(o)),
            None => current.shift_remove("approval_audit_offset"),
        };
    }
    current.insert("updated_at".into(), json!(now_iso()));
    di_spec::write_text_atomic(&path, &pretty(&Value::Object(current))).map_err(|f| f.message)
}

/// 원본 `completeWorkflowTransactionJournal`.
fn complete_journal(store: &Store, mutation_id: &str) -> Result<(), String> {
    let path = journal_path(store, mutation_id);
    let mut current = fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default();
    current.insert("status".into(), json!("committed"));
    current.insert("updated_at".into(), json!(now_iso()));
    di_spec::write_text_atomic(&path, &pretty(&Value::Object(current))).map_err(|f| f.message)?;
    let _ = fs::remove_file(path);
    Ok(())
}

// ───────────────────────────── 승인 감사 ─────────────────────────────

struct AuditOptions<'a> {
    state_path: &'a Path,
    record: &'a Rec,
    approved_at: &'a str,
    mutation_id: &'a str,
    revision: f64,
    receipt: &'a Value,
}

/// 원본 `buildExecutionApprovalAuditEntry`.
fn audit_entry(store: &Store, o: &AuditOptions) -> Value {
    let state = ea::display(o.state_path);
    let mut e = Map::new();
    e.insert("ts".into(), json!(o.approved_at));
    e.insert("skill".into(), json!(SKILL));
    e.insert("category".into(), json!("state"));
    e.insert("verb".into(), json!("approve-execution"));
    e.insert("owner".into(), json!("gjc-state-cli"));
    e.insert("mutation_id".into(), json!(o.mutation_id));
    e.insert("from_phase".into(), json!("handoff"));
    e.insert("to_phase".into(), json!("handoff"));
    e.insert("forced".into(), json!(false));
    e.insert("paths".into(), json!([state]));
    e.insert("approval_record_path".into(), json!(ea::display(&record_path(store))));
    for key in ["question_id", "gate_id", "target", "answer_hash"] {
        if let Some(v) = o.record.get(key).filter(|v| v.as_str().is_some_and(|s| !s.is_empty())) {
            e.insert(key.into(), v.clone());
        }
    }
    e.insert("approved_at".into(), json!(o.approved_at));
    e.insert("state_path".into(), json!(state));
    e.insert("state_revision".into(), json!(o.revision as u64));
    e.insert("receipt_state_revision".into(), json!(o.revision as u64));
    e.insert("receipt".into(), o.receipt.clone());
    Value::Object(e)
}

/// 원본 `isSpecializedApprovalAuditLine`.
fn specialized_line(line: &str, mutation_id: &str) -> bool {
    if !line.contains(mutation_id) || !line.contains("\"approve-execution\"") {
        return false;
    }
    serde_json::from_str::<Value>(line).ok().and_then(|v| v.as_object().cloned()).is_some_and(|p| {
        str_of(&p, "skill") == Some(SKILL) && str_of(&p, "category") == Some("state") && str_of(&p, "verb") == Some("approve-execution") && str_of(&p, "mutation_id") == Some(mutation_id) && p.get("approved_at").is_some_and(Value::is_string) && safe_int(p.get("receipt_state_revision")).is_some()
    })
}

/// 파일 끝 `max`바이트(시작이 잘렸으면 첫 줄을 버린다).
fn read_tail(path: &Path, max: u64) -> Result<Option<String>, std::io::Error> {
    let mut file = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let size = file.metadata()?.len();
    let start = size.saturating_sub(max);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if start > 0 {
        text = text.find('\n').map(|i| text[i + 1..].to_string()).unwrap_or_default();
    }
    Ok(Some(text))
}

/// 원본 `appendExecutionApprovalAuditIdempotent`: 이미 붙은 줄이면 그대로 두고, 아니면 붙인 위치를 돌려준다.
fn append_audit_idempotent(store: &Store, mutation_id: &str, entry: &Value, known_offset: Option<u64>, steps: &[&str]) -> Result<Option<u64>, String> {
    let path = audit_path(store);
    let _lock = state_lock::hold(&path)?;
    if let Some(offset) = known_offset {
        let mut first = String::new();
        if let Ok(mut f) = fs::File::open(&path)
            && f.seek(SeekFrom::Start(offset)).is_ok()
        {
            let mut buf = vec![0u8; 128 * 1024];
            let n = f.read(&mut buf).unwrap_or(0);
            first = String::from_utf8_lossy(&buf[..n]).split(['\r', '\n']).next().unwrap_or("").to_string();
        }
        if specialized_line(&first, mutation_id) {
            return Ok(Some(offset));
        }
    } else if read_tail(&path, 8 * 1024 * 1024).ok().flatten().is_some_and(|raw| raw.split('\n').any(|l| specialized_line(l.trim_end_matches('\r'), mutation_id))) {
        return Ok(None);
    }
    let offset = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    update_journal(store, mutation_id, steps, Some(Some(offset)))?;
    store.append_audit(entry);
    Ok(Some(offset))
}

/// 원본 `writeExecutionApprovalIndex`.
fn write_index(store: &Store, mutation_id: &str, entry: &Value) -> Result<(), String> {
    write_artifact(store, &index_path(store), &format!("{entry}\n"), "gjc-state-cli", Some(mutation_id))
}

/// 원본 `assertSanctionedExecutionApprovalAudit`: 승인 영수증이 상태 명령이 남긴 승인 감사 줄과 정확히 묶이는가.
fn assert_sanctioned_audit(store: &Store, state_path: &Path, approval: &Rec, envelope: &Rec) -> Result<(), String> {
    let mutation_id = str_of(approval, "mutation_id");
    let approved_at = str_of(approval, "approved_at");
    let revision = safe_int(approval.get("state_revision"));
    let stamp_ok = |s: &str| {
        let b = s.as_bytes();
        b.len() == 24 && b.iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b'-',
            10 => *c == b'T',
            13 | 16 => *c == b':',
            19 => *c == b'.',
            23 => *c == b'Z',
            _ => c.is_ascii_digit(),
        })
    };
    let (Some(mutation_id), Some(approved_at), Some(revision)) = (mutation_id, approved_at, revision) else { return Err(NO_TRANSITION.into()) };
    if !stamp_ok(approved_at) || revision < 1.0 || !same(approval.get("state_path"), state_path) || mutation_id != format!("deep-interview:approve-execution:{approved_at}") {
        return Err(NO_TRANSITION.into());
    }
    let journal = read_journal(store, mutation_id).map_err(|e| format!("failed to read execution approval journal: {e}"))?;
    if journal.is_some_and(|j| str_of(&j, "status") == Some("pending")) {
        return Err("deep-interview execution approval journal is incomplete".into());
    }
    let index_invalid = || "deep-interview execution approval index is invalid".to_string();
    let indexed = match fs::symlink_metadata(index_path(store)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("failed to read execution approval index: {e}")),
        Ok(m) if m.file_type().is_symlink() || !m.is_file() => return Err(index_invalid()),
        Ok(_) => {
            let raw = ea::read_bounded(&index_path(store), 64 * 1024, "deep-interview execution approval index").map_err(|_| index_invalid())?.unwrap_or_default();
            match serde_json::from_str::<Value>(&raw) {
                Ok(v @ Value::Object(_)) => format!("{v}\n"),
                Ok(_) => return Err(index_invalid()),
                Err(e) => return Err(format!("failed to read execution approval index: {e}")),
            }
        }
    };
    let audit = match read_tail(&audit_path(store), 1024 * 1024) {
        Ok(Some(t)) => t,
        Ok(None) if indexed.is_empty() => return Err(NO_AUDIT.into()),
        Ok(None) => String::new(),
        Err(e) => return Err(format!("failed to read execution approval audit: {e}")),
    };
    let raw = format!("{indexed}{audit}");
    let active = store.snapshot_path();
    let lines: Vec<Rec> = raw.split('\n').map(|l| l.trim_end_matches('\r')).filter(|l| !l.trim().is_empty()).filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter_map(|v| v.as_object().cloned()).collect();
    let found = lines.iter().any(|p| {
        let paths: Vec<&Value> = p.get("paths").and_then(Value::as_array).map(|a| a.iter().filter(|v| v.is_string()).collect()).unwrap_or_default();
        let receipt = plain(p.get("receipt"));
        let checksum = receipt.and_then(|r| plain(r.get("content_sha256")));
        let receipt_ok = receipt.is_some_and(|r| {
            r.get("version").and_then(Value::as_f64) == Some(1.0)
                && str_of(r, "skill") == Some(SKILL)
                && str_of(r, "owner") == Some("gjc-state-cli")
                && str_of(r, "command") == Some(APPROVE_COMMAND)
                && str_of(r, "verb") == Some("approve-execution")
                && str_of(r, "from_phase") == Some("handoff")
                && str_of(r, "to_phase") == Some("handoff")
                && r.get("forced") == Some(&Value::Bool(false))
                && str_of(r, "mutation_id") == Some(mutation_id)
                && str_of(r, "mutated_at") == Some(approved_at)
        }) && checksum.is_some_and(|c| str_of(c, "algorithm") == Some("sha256") && str_of(c, "value").is_some_and(|v| v.encode_utf16().count() == 64));
        let exact = str_of(p, "ts") == Some(approved_at)
            && str_of(p, "approved_at") == Some(approved_at)
            && str_of(p, "from_phase") == Some("handoff")
            && str_of(p, "to_phase") == Some("handoff")
            && p.get("state_revision").and_then(Value::as_f64) == Some(revision)
            && p.get("receipt_state_revision").and_then(Value::as_f64) == Some(revision)
            && receipt_ok;
        str_of(p, "skill") == Some(SKILL)
            && str_of(p, "category") == Some("state")
            && str_of(p, "verb") == Some("approve-execution")
            && str_of(p, "owner") == Some("gjc-state-cli")
            && str_of(p, "mutation_id") == Some(mutation_id)
            && p.get("forced") == Some(&Value::Bool(false))
            && paths.len() == 1
            && exact
            && same(paths.first().copied(), state_path)
            && same(p.get("state_path"), state_path)
            && same(receipt.and_then(|r| r.get("storage_path")), state_path)
            && same(receipt.and_then(|r| r.get("state_path")), &active)
            && same(checksum.and_then(|c| c.get("covered_path")), state_path)
    });
    if !found {
        return Err(NO_AUDIT.into());
    }
    if let Some(current) = plain(envelope.get("receipt")).filter(|r| str_of(r, "mutation_id") == Some(mutation_id)) {
        let audited = lines.iter().find(|p| str_of(p, "mutation_id") == Some(mutation_id) && p.get("receipt").is_some_and(Value::is_object)).and_then(|p| p.get("receipt"));
        if audited.is_none_or(|a| json_text(a) != json_text(&Value::Object(current.clone()))) {
            return Err("deep-interview execution approval receipt binding mismatch".into());
        }
    }
    Ok(())
}

// ───────────────────────────── 핸드오프 준비 ─────────────────────────────

/// `assertDeepInterviewHandoffReady`의 결정화 구간. `locked_intent`는 잠긴 의도 계약 검사다.
pub(super) fn crystal_handoff_ready(store: &Store, state: &Value, inner: &Rec, content: Option<&str>, require_approval: bool, locked_intent: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    let crystal = ready_crystal(inner.get("crystal"))?;
    let spec_path = state.get("spec_path").and_then(Value::as_str);
    let expected = state.get("spec_sha256").and_then(Value::as_str);
    let (Some(spec_path), Some(expected), Some(content)) = (spec_path, expected, content) else {
        return Err("deep-interview crystallized handoff requires a persisted spec".into());
    };
    let specs_root = store.state_dir().parent().unwrap_or(&store.cwd).join("specs");
    if !ea::within(&normalize(&store.cwd.join(spec_path)), &specs_root) {
        return Err("deep-interview crystallized handoff requires a session-scoped spec".into());
    }
    if ea::sha256_hex(content.as_bytes()) != expected {
        return Err("deep-interview crystallized handoff spec hash mismatch".into());
    }
    if core::crystal_markdown(&Value::Object(crystal.clone())) != content {
        return Err("deep-interview crystallized handoff spec is not the canonical Crystal rendering".into());
    }
    locked_intent()?;
    if !require_approval {
        return Ok(());
    }
    if str_of(inner, "execution_approval") != Some("approved") {
        return Err("deep-interview crystallization never grants execution approval".into());
    }
    let Some(approval) = plain(inner.get("execution_approval_receipt")) else { return Err(NO_PROVENANCE.into()) };
    let provenance = approval.get("schema_version").and_then(Value::as_f64) == Some(1.0)
        && str_of(approval, "method") == Some("explicit-state-action")
        && approval.get("approved_at").is_some_and(Value::is_string)
        && approval.get("mutation_id").is_some_and(Value::is_string)
        && str_of(approval, "spec_sha256") == Some(expected)
        && approval.get("crystal_spec_version").and_then(Value::as_f64) == crystal.get("spec_version").and_then(Value::as_f64)
        && approval.get("crystal_source_digest") == crystal.get("source").and_then(|s| s.get("digest"))
        && abs_path(approval.get("transcript_path"))
        && is_sha(approval.get("transcript_sha256"));
    if !provenance {
        return Err(NO_PROVENANCE.into());
    }
    ea::assert_boundary(&store.cwd, &store.session_id, str_of(approval, "transcript_path").unwrap_or(""), str_of(approval, "transcript_sha256").unwrap_or(""), approval.get("transcript_boundary").unwrap_or(&Value::Null))?;
    let envelope = state.as_object().map(di_stage::normalize).unwrap_or_default();
    assert_sanctioned_audit(store, &store.mode_path(SKILL), approval, &envelope)
}

// ───────────────────────────── approve-execution ─────────────────────────────

/// 상태 명령의 기록기(`writeGuardedWorkflowEnvelopeAtomic`, 정책 `source`): 승인 영수증을 달아 쓰고 상태 감사 줄을 남긴다.
fn write_state(store: &Store, mut envelope: Rec, revision: f64, mutation_id: &str, now: &str) -> Result<Value, String> {
    let path = store.mode_path(SKILL);
    let mut receipt = Map::new();
    receipt.insert("version".into(), json!(1));
    receipt.insert("skill".into(), json!(SKILL));
    receipt.insert("owner".into(), json!("gjc-state-cli"));
    receipt.insert("command".into(), json!(APPROVE_COMMAND));
    receipt.insert("state_path".into(), json!(ea::display(&store.snapshot_path())));
    receipt.insert("storage_path".into(), json!(ea::display(&path)));
    receipt.insert("mutated_at".into(), json!(now));
    receipt.insert("fresh_until".into(), json!(plus_fresh(now)));
    receipt.insert("status".into(), json!("fresh"));
    receipt.insert("mutation_id".into(), json!(mutation_id));
    receipt.insert("verb".into(), json!("approve-execution"));
    receipt.insert("from_phase".into(), json!("handoff"));
    receipt.insert("to_phase".into(), json!("handoff"));
    receipt.insert("forced".into(), json!(false));
    envelope.insert("receipt".into(), Value::Object(receipt));
    envelope.insert("state_revision".into(), json!(revision as u64));
    let mut value = Value::Object(envelope);
    let sha = json!({"algorithm": "sha256", "value": super::content_hash(&value), "covered_path": ea::display(&path), "computed_at": now_iso()});
    if let Some(r) = value.get_mut("receipt").and_then(Value::as_object_mut) {
        r.insert("content_sha256".into(), sha);
    }
    super::write_json(&path, &value).map_err(|e| format!("failed to write {}: {e}", path.display()))?;
    let mut extra = Map::new();
    extra.insert("from_phase".into(), json!("handoff"));
    extra.insert("to_phase".into(), json!("handoff"));
    store.audit_line(AuditLine::state(SKILL, "approve-execution", mutation_id, extra, false, &[path]));
    Ok(value)
}

/// 원본 `handleApproveExecutionRecordLocked`(결정화 계보). 호출자가 상태 잠금을 쥐고, 계보·판·활성·단계 검사를 마쳤다.
#[allow(clippy::too_many_lines)]
pub(super) fn approve(store: &Store, envelope: Rec, ralplan_approval: bool) -> Result<String, String> {
    let _record_lock = state_lock::hold(&record_path(store))?;
    let state_path = store.mode_path(SKILL);
    let state_display = ea::display(&state_path);
    let mut envelope = envelope;
    let mut inner = plain(envelope.get("state")).cloned().unwrap_or_default();
    let crystal = ready_crystal(inner.get("crystal"))?.clone();
    let approved_at = now_iso();
    let mutation_id = format!("deep-interview:approve-execution:{approved_at}");
    let current_revision = safe_int(Some(&json!(existing_revision(&envelope)))).filter(|r| *r >= 0.0).ok_or("approve-execution requires a valid deep-interview state revision")?;
    let approved = str_of(&inner, "execution_approval") == Some("approved");
    if !approved && !publication_receipt_ok(&envelope, ralplan_approval, &state_path) {
        return Err("approve-execution requires a canonically published Crystal receipt".into());
    }
    if let Some(w) = maint::warn_out_of_band(store, SKILL, &state_path, false) {
        return Err(format!("{w}; approval refuses tampered mode-state"));
    }
    ea::handoff_ready(store, &Value::Object(envelope.clone()), false)?;
    let existing_receipt = plain(inner.get("execution_approval_receipt")).cloned();
    if approved && existing_receipt.as_ref().is_none_or(|r| r.get("schema_version").and_then(Value::as_f64) != Some(1.0) || str_of(r, "method") != Some("explicit-state-action") || !r.get("mutation_id").is_some_and(Value::is_string)) {
        return Err(NO_PROVENANCE.into());
    }
    let record = read_record(store)?.ok_or("approve-execution requires a user-origin execution approval record")?;
    assert_spec_identity(&record)?;
    let field = |k: &str| str_of(&record, k).unwrap_or("").to_string();
    ea::assert_boundary(&store.cwd, &store.session_id, &field("transcript_path"), &field("transcript_sha256"), record.get("transcript_boundary").unwrap_or(&Value::Null))?;
    assert_ralplan_record_current(store, &record, None)?;
    let opts = MatchOptions { state_path: &state_path, envelope: &envelope, crystal: &crystal, record_revision: Some(if approved { current_revision - 1.0 } else { current_revision }), allow_consumed: approved };
    assert_matches(store, &record, &opts)?;
    if !approved && str_of(&record, "status") != Some("pending") {
        return Err("approve-execution requires an unconsumed execution approval record".into());
    }
    let stage = str_of(&record, "approval_stage").unwrap_or(SKILL).to_string();
    if approved {
        return recover(store, &envelope, &record, existing_receipt.unwrap_or_default(), &stage);
    }
    let approval_revision = current_revision + 1.0;
    let mut receipt = Map::new();
    receipt.insert("schema_version".into(), json!(1));
    receipt.insert("method".into(), json!("explicit-state-action"));
    receipt.insert("approved_at".into(), json!(approved_at));
    receipt.insert("mutation_id".into(), json!(mutation_id));
    receipt.insert("state_revision".into(), json!(approval_revision as u64));
    receipt.insert("state_path".into(), json!(state_display));
    if let Some(sha) = envelope.get("spec_sha256") {
        receipt.insert("spec_sha256".into(), sha.clone());
    }
    receipt.insert("crystal_spec_version".into(), crystal.get("spec_version").cloned().unwrap_or(Value::Null));
    receipt.insert("crystal_source_digest".into(), crystal.get("source").and_then(|s| s.get("digest")).cloned().unwrap_or(Value::Null));
    receipt.insert("approval_record_path".into(), json!(ea::display(&record_path(store))));
    for key in ["question_id", "gate_id", "answer_hash", "transcript_path", "transcript_sha256", "transcript_boundary", "target"] {
        receipt.insert(key.into(), record.get(key).cloned().unwrap_or(Value::Null));
    }
    receipt.insert("approval_stage".into(), json!(stage));
    if stage == "ralplan" {
        for key in ["ralplan_state_path", "ralplan_state_revision", "ralplan_run_id", "ralplan_final_path", "ralplan_final_sha256"] {
            if let Some(v) = record.get(key) {
                receipt.insert(key.into(), v.clone());
            }
        }
    }
    inner.insert("execution_approval".into(), json!("approved"));
    inner.insert("execution_approval_receipt".into(), Value::Object(receipt));
    envelope.insert("state".into(), Value::Object(inner));
    envelope.insert("updated_at".into(), json!(approved_at));
    let record_file = record_path(store);
    let audit_file = audit_path(store);
    begin_journal(store, &mutation_id, &[&state_path, &record_file, &audit_file])?;
    let stamped = write_state(store, envelope, approval_revision, &mutation_id, &approved_at)?;
    update_journal(store, &mutation_id, &["approval-state"], None)?;
    let mut consumed = record.clone();
    consumed.insert("status".into(), json!("consumed"));
    consumed.insert("consumed_at".into(), json!(approved_at));
    consumed.insert("consumed_mutation_id".into(), json!(mutation_id));
    write_record(store, &consumed)?;
    update_journal(store, &mutation_id, &["approval-state", "approval-record"], None)?;
    let receipt_value = stamped.get("receipt").cloned().unwrap_or(Value::Null);
    let entry = audit_entry(store, &AuditOptions { state_path: &state_path, record: &record, approved_at: &approved_at, mutation_id: &mutation_id, revision: approval_revision, receipt: &receipt_value });
    {
        let _audit_lock = state_lock::hold(&audit_file)?;
        let offset = fs::metadata(&audit_file).map(|m| m.len()).unwrap_or(0);
        update_journal(store, &mutation_id, &["approval-state", "approval-record", "approval-index"], Some(Some(offset)))?;
        store.append_audit(&entry);
    }
    write_index(store, &mutation_id, &entry)?;
    update_journal(store, &mutation_id, &["approval-state", "approval-record", "approval-index"], None)?;
    update_journal(store, &mutation_id, &["approval-state", "approval-record", "approval-index", "approval-audit"], None)?;
    complete_journal(store, &mutation_id)?;
    let stamped_map = stamped.as_object().cloned().unwrap_or_default();
    let phase = str_of(&stamped_map, "current_phase").unwrap_or("handoff").to_string();
    let mut extra = Map::new();
    extra.insert("hud".into(), di_stage::derive_hud(&stamped_map, Some(&phase)));
    extra.insert("source_state_revision".into(), json!(approval_revision as u64));
    if store.upsert_entry(SKILL, &phase, true, &approved_at, extra).is_ok() {
        store.audit(None, "write-active-entry", "gjc-runtime", false, &[store.entry_path(SKILL)]);
        if store.rebuild_snapshot(Some(SKILL), None, false).is_ok() {
            store.audit(None, "rebuild-active-snapshot", "gjc-runtime", false, &[store.snapshot_path()]);
        }
    }
    store.touch_activity(&state_path);
    Ok(format!("{}\n", json!({"skill": SKILL, "execution_approval": "approved", "state_path": state_display, "mutation_id": mutation_id})))
}

/// `handleApproveExecutionRecordLocked`의 복구 구간: 승인 상태는 적혔지만 기록·감사·색인 쓰기가 멈춘 트랜잭션을 마저 끝낸다.
fn recover(store: &Store, envelope: &Rec, record: &Rec, existing: Rec, stage: &str) -> Result<String, String> {
    let state_path = store.mode_path(SKILL);
    let (Some(mutation_id), Some(approved_at), Some(receipt_revision)) = (str_of(&existing, "mutation_id"), str_of(&existing, "approved_at"), existing.get("state_revision").and_then(Value::as_f64)) else {
        return Err(NO_PROVENANCE.into());
    };
    let path_field = |k: &str| existing.get(k);
    let identity = ["question_id", "gate_id", "answer_hash", "transcript_sha256", "target", "ralplan_state_revision", "ralplan_run_id", "ralplan_final_sha256"].iter().all(|k| existing.get(*k) == record.get(*k))
        && str_of(record, "transcript_path").is_some_and(|p| same(path_field("transcript_path"), Path::new(p)))
        && json_text(existing.get("transcript_boundary").unwrap_or(&Value::Null)) == json_text(record.get("transcript_boundary").unwrap_or(&Value::Null))
        && str_of(&existing, "approval_stage") == Some(stage)
        && same_or_absent(existing.get("ralplan_state_path"), record.get("ralplan_state_path"))
        && same_or_absent(existing.get("ralplan_final_path"), record.get("ralplan_final_path"));
    if !identity {
        return Err("deep-interview execution approval recovery receipt identity mismatch".into());
    }
    if str_of(record, "status") == Some("consumed") && (str_of(record, "consumed_mutation_id") != Some(mutation_id) || str_of(record, "consumed_at") != Some(approved_at)) {
        return Err("deep-interview execution approval record provenance mismatch".into());
    }
    let journal = read_journal(store, mutation_id).ok().flatten().filter(|j| str_of(j, "status") == Some("pending")).ok_or("deep-interview execution approval record is already consumed")?;
    let receipt = plain(envelope.get("receipt")).filter(|r| matches!(str_of(r, "owner"), Some("gjc-state-cli" | "gjc-runtime" | "gjc-hook")) && str_of(r, "skill") == Some(SKILL));
    let persisted_revision = existing_revision(envelope);
    let expected_paths = [state_path.clone(), record_path(store), audit_path(store)];
    let journal_paths = journal.get("paths").and_then(Value::as_array).cloned().unwrap_or_default();
    let paths_match = journal_paths.len() == expected_paths.len() && journal_paths.iter().zip(&expected_paths).all(|(v, p)| same(Some(v), p));
    let receipt_ok = receipt.is_some_and(|r| str_of(r, "mutation_id") == Some(mutation_id) && str_of(r, "mutated_at") == Some(approved_at));
    if !receipt_ok || persisted_revision != receipt_revision || str_of(&journal, "mutation_id") != Some(mutation_id) || !paths_match {
        return Err("pending execution approval recovery journal identity mismatch".into());
    }
    let mut steps: Vec<String> = journal.get("steps").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    let add = |steps: &mut Vec<String>, s: &str| {
        if !steps.iter().any(|x| x == s) {
            steps.push(s.to_string());
        }
    };
    if str_of(record, "status") == Some("pending") {
        let mut consumed = record.clone();
        consumed.insert("status".into(), json!("consumed"));
        consumed.insert("consumed_at".into(), json!(approved_at));
        consumed.insert("consumed_mutation_id".into(), json!(mutation_id));
        write_record(store, &consumed)?;
        add(&mut steps, "approval-record");
    }
    let receipt_value = Value::Object(receipt.cloned().unwrap_or_default());
    let entry = audit_entry(store, &AuditOptions { state_path: &state_path, record, approved_at, mutation_id, revision: persisted_revision, receipt: &receipt_value });
    let indexed = ea::read_bounded(&index_path(store), 64 * 1024, "deep-interview execution approval index")?;
    let indexed_matches = indexed.and_then(|raw| serde_json::from_str::<Value>(&raw).ok()).is_some_and(|v| v.is_object() && json_text(&v) == json_text(&entry));
    let mut offset = journal.get("approval_audit_offset").and_then(Value::as_u64);
    if !steps.iter().any(|s| s == "approval-audit") {
        let refs: Vec<&str> = steps.iter().map(String::as_str).collect();
        offset = append_audit_idempotent(store, mutation_id, &entry, offset, &refs)?;
        add(&mut steps, "approval-audit");
    }
    if !indexed_matches {
        write_index(store, mutation_id, &entry)?;
    }
    add(&mut steps, "approval-index");
    let refs: Vec<&str> = steps.iter().map(String::as_str).collect();
    update_journal(store, mutation_id, &refs, Some(offset))?;
    complete_journal(store, mutation_id)?;
    ea::handoff_ready(store, &Value::Object(envelope.clone()), true)?;
    Ok(format!("{}\n", json!({"skill": SKILL, "execution_approval": "approved", "state_path": ea::display(&state_path)})))
}

// ───────────────────────────── 실행 계보 ─────────────────────────────

/// 원본 `assertDeepInterviewExecutionLineage`: ultragoal로 넘기는 호출자(심화 면접 제외)의 상류를 따라가, 심화 면접 계보가 있으면
/// 그 핸드오프 감사·정규 상태·승인 증거를 확인한다.
pub(super) fn execution_lineage(store: &Store, caller: &str, existing: &Value) -> Result<(), String> {
    let mut upstream_raw = text(existing, "handoff_from").trim().to_string();
    let handoff_from_given = existing.get("handoff_from").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty());
    if upstream_raw.is_empty() {
        if !approval::current_di_handoff(store, caller, existing)? {
            return Ok(());
        }
        upstream_raw = SKILL.to_string();
    } else if upstream_raw == SKILL && !approval::current_di_handoff(store, caller, existing)? {
        return Err(LINEAGE.into());
    }
    let mut seen: Vec<String> = Vec::new();
    let mut current_skill = caller.to_string();
    let mut current_state = existing.clone();
    if !handoff_from_given && let Some(m) = current_state.as_object_mut() {
        m.insert("handoff_from".into(), json!(upstream_raw));
    }
    loop {
        if seen.contains(&current_skill) {
            return Err(LINEAGE.into());
        }
        seen.push(current_skill.clone());
        let mut upstream_value = current_state.get("handoff_from").and_then(Value::as_str).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        if upstream_value.is_none() && approval::current_di_handoff(store, &current_skill, &current_state)? {
            upstream_value = Some(SKILL.to_string());
        }
        let Some(upstream) = upstream_value else { return Ok(()) };
        if !super::SKILLS.contains(&upstream.as_str()) {
            return Err(LINEAGE.into());
        }
        let upstream_path = store.mode_path(&upstream);
        let raw = store.read_mode(&upstream).and_then(|v| v.as_object().cloned()).ok_or(LINEAGE)?;
        super::di_seed::assert_no_future(&raw, &format!("execution handoff upstream {upstream}")).map_err(|f| f.message)?;
        let upstream_state = Value::Object(maint::migrate_workflow_state(raw, &upstream).map_err(|_| LINEAGE.to_string())?);
        if upstream_state.get("version") != Some(&json!(2)) {
            return Err("execution handoff requires current upstream workflow state version".into());
        }
        if upstream == "ralplan" && approval::final_evidence(store, &upstream_state).is_none() {
            return Err("execution handoff cannot traverse a stuck or unverifiable Ralplan final".into());
        }
        if upstream == SKILL {
            let lineage_at = current_state.get("upstream_handoff_at").and_then(Value::as_str).or_else(|| current_state.get("handoff_at").and_then(Value::as_str));
            let handoff_at = upstream_state.get("handoff_at").and_then(Value::as_str);
            if upstream_state.get("active") != Some(&Value::Bool(false)) || text(&upstream_state, "current_phase") != "handoff" || upstream_state.get("handoff_to").and_then(Value::as_str) != Some(current_skill.as_str()) || handoff_at.is_none() || lineage_at.is_none() || handoff_at != lineage_at {
                return Err(LINEAGE.into());
            }
            let handoff_at = handoff_at.unwrap_or("");
            if !approval::audited_handoff(store, &current_skill, handoff_at) {
                return Err(format!("{LINEAGE}: no handoff audit record for deep-interview:handoff:{current_skill}:{handoff_at}"));
            }
            let checksum = upstream_state.pointer("/receipt/content_sha256").and_then(Value::as_object);
            if !checksum.is_some_and(|c| str_of(c, "algorithm") == Some("sha256") && str_of(c, "value").is_some_and(|v| v.encode_utf16().count() == 64) && same(c.get("covered_path"), &upstream_path)) {
                return Err("execution handoff requires checksummed canonical state".into());
            }
            if let Some(w) = maint::warn_out_of_band(store, SKILL, &upstream_path, false) {
                return Err(format!("{w}; execution handoff refuses tampered mode-state"));
            }
            let ralplan_admission = current_skill == "ralplan" && approval::sanctioned_admission(store);
            let ordinary_ralplan = current_skill == "ralplan" && upstream_state.get("state").and_then(Value::as_object).is_some_and(|s| !s.contains_key("crystal"));
            if ordinary_ralplan && !ralplan_admission {
                ea::assert_current(store, "ralplan", Status::Consumed)?;
            }
            ea::handoff_ready(store, &upstream_state, !ralplan_admission && !ordinary_ralplan).map_err(|e| format!("{LINEAGE}: {e}"))?;
            let approval_receipt = upstream_state.pointer("/state/execution_approval_receipt").and_then(Value::as_object);
            if let Some(receipt) = approval_receipt.filter(|r| str_of(r, "approval_stage") == Some("ralplan")) {
                let record = read_record(store)?.filter(|r| str_of(r, "status") == Some("consumed")).ok_or("execution handoff requires consumed Ralplan approval evidence")?;
                let same_value = |k: &str| receipt.get(k) == record.get(k);
                let path_same = |k: &str| str_of(&record, k).is_some_and(|p| same(receipt.get(k), Path::new(p)));
                let ok = str_of(&record, "approval_stage") == Some("ralplan")
                    && ["approval_stage", "ralplan_state_revision", "ralplan_run_id", "ralplan_final_sha256", "question_id", "gate_id", "answer_hash", "transcript_sha256"].iter().all(|k| same_value(k))
                    && ["ralplan_state_path", "ralplan_final_path", "transcript_path"].iter().all(|k| path_same(k))
                    && json_text(receipt.get("transcript_boundary").unwrap_or(&Value::Null)) == json_text(record.get("transcript_boundary").unwrap_or(&Value::Null));
                if !ok {
                    return Err("execution handoff Ralplan approval receipt identity mismatch".into());
                }
                assert_ralplan_record_current(store, &record, Some(&current_state))?;
            }
            return Ok(());
        }
        current_skill = upstream;
        current_state = upstream_state;
    }
}

/// 계보가 결정화인지(질문 도구가 어느 기록기를 쓸지 고를 때).
pub(super) fn is_crystal(store: &Store, stage: &str) -> Result<bool, String> {
    Ok(approval::approval_lineage(store, stage)? == Lineage::Crystal)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready() -> Value {
        let messages = vec![Message { index: 0, role: "user".into(), content: "Build a CLI tool in Rust.".into() }];
        let digest = core::snapshot_digest(1, 0, 0, &messages);
        json!({"schema_version": 1, "spec_version": 1, "lifecycle": "ready", "execution_approval": "not-approved",
            "source": {"revision": 1, "start": 0, "end": 0, "digest": digest, "messages": [{"index": 0, "role": "user", "content": "Build a CLI tool in Rust."}]},
            "items": [{"id": "g1"}], "delta": {"kind": "none"}})
    }

    #[test]
    fn 준비된_결정은_판과_근거_다이제스트와_안전한_식별자와_미승인을_요구한다() {
        let c = ready();
        assert!(ready_crystal(Some(&c)).is_ok());
        let mut bad = c.clone();
        bad["source"]["messages"][0]["content"] = json!("Build a CLI tool in Go.");
        assert_eq!(ready_crystal(Some(&bad)).unwrap_err(), "approve-execution requires authentic Crystal source evidence");
        let mut bad = c.clone();
        bad["items"][0]["id"] = json!("-x");
        assert_eq!(ready_crystal(Some(&bad)).unwrap_err(), "approve-execution requires safe canonical Crystal identifiers");
        let mut bad = c.clone();
        bad["execution_approval"] = json!("approved");
        assert_eq!(ready_crystal(Some(&bad)).unwrap_err(), "canonical Crystal must remain execution_approval: not-approved");
        let mut bad = c;
        bad["lifecycle"] = json!("stale");
        assert_eq!(ready_crystal(Some(&bad)).unwrap_err(), "approve-execution requires a ready canonical Crystal");
    }

    #[test]
    fn 승인_기록_모양은_허용_키와_기한과_ralplan_필드_짝을_본다() {
        let sha = "a".repeat(64);
        let mut r = json!({"schema_version": 1, "status": "pending", "session_id": "s", "target": "ultragoal", "state_path": "/x/s.json", "state_revision": 3,
            "spec_path": "/x/spec.md", "spec_sha256": sha, "crystal_spec_version": 1, "crystal_source_digest": sha, "crystal_digest": sha,
            "question_id": "q", "gate_id": "g", "answer_hash": sha, "transcript_path": "/x/t.jsonl", "transcript_sha256": sha,
            "transcript_boundary": {"byte_length": 10, "leaf_id": "a1", "approval_tool_call_id": "c1"},
            "approval_stage": "deep-interview", "created_at": "2026-01-01T00:00:00.000Z", "expires_at": "2026-01-01T00:15:00.000Z"});
        assert!(assert_shape(&r).is_ok());
        r["expires_at"] = json!("2026-01-01T00:15:00.001Z");
        assert_eq!(assert_shape(&r).unwrap_err(), "deep-interview execution approval record timestamp is invalid");
        r["expires_at"] = json!("2026-01-01T00:15:00.000Z");
        r["ralplan_run_id"] = json!("run");
        assert_eq!(assert_shape(&r).unwrap_err(), INVALID);
        r.as_object_mut().unwrap().remove("ralplan_run_id");
        r["status"] = json!("consumed");
        assert_eq!(assert_shape(&r).unwrap_err(), INVALID);
        r["consumed_at"] = json!("2026-01-01T00:01:00.000Z");
        r["consumed_mutation_id"] = json!("m");
        assert!(assert_shape(&r).is_ok());
        r["extra"] = json!(1);
        assert_eq!(assert_shape(&r).unwrap_err(), INVALID);
    }
}

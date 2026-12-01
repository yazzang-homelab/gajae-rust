//! 일반 계보(결정화가 아닌)의 사용자 실행 승인 기록(원본 `state-runtime.ts`의
//! `recordNonCrystalExecutionApproval`·`readNonCrystalApproval`·`assertNonCrystalApprovalCurrent`·
//! `consumeNonCrystalApprovalUnlocked`·`revokeNonCrystalExecutionApproval`·`nonCrystalApprovalPublication`·
//! `captureExecutionApprovalPresentation`·`captureExecutionApprovalTranscriptBoundary`·
//! `assertExecutionApprovalTranscriptBoundary`, 그리고 `assertDeepInterviewHandoffReady`의 일반 계보 구간).
//!
//! 질문 도구가 실행 승인 게이트(`workflowGate` deep-interview/execution, ralplan/approval)에서 사용자가 ultragoal 실행을 고르면
//! 승인 기록 `<stage>-ordinary-execution-approval.json`을 남긴다. 기록은 보여 준 게시물(상태 판·산출물 해시)과
//! 대화 기록의 경계(앞부분 길이·해시·잎 id·질문 호출 id)에 묶인다. `gjc state <stage> approve-execution`이 이를 소비하고,
//! ultragoal로 넘기는 핸드오프는 소비된 기록을 다시 확인한다.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::approval::{self, Lineage};
use super::maint::physical;
use super::ralplan::normalize;
use super::{AuditLine, Store, di_approval, di_crystal, di_spec, now_iso, state_lock, text};

pub(super) const MAX_AGE_MS: i64 = 15 * 60 * 1000;
const TRANSCRIPT_MAX_BYTES: u64 = 128 * 1024 * 1024;
const RECORD_MAX_BYTES: u64 = 16 * 1024;
const AUDIT_MAX_BYTES: u64 = 16 * 1024 * 1024;
const ID_MAX_LENGTH: usize = 256;
const SPEC_MAX_LENGTH: usize = 100_000;
const MAX_SAFE: f64 = 9_007_199_254_740_991.0;
pub(super) const NO_APPROVAL: &str = "ordinary execution approval is missing, expired or consumed";
const STALE: &str = "ordinary execution approval publication is stale";

/// 승인 기록의 상태.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Status {
    Pending,
    Consumed,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Pending => "pending",
            Status::Consumed => "consumed",
        }
    }
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

pub(super) fn is_hex64(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str).is_some_and(|s| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// 원본 `isExecutionApprovalId`: 공백이 아닌 글이고 UTF-16 길이 256 이하.
pub(super) fn id_ok(s: &str) -> bool {
    !s.trim().is_empty() && s.encode_utf16().count() <= ID_MAX_LENGTH
}

fn id_value_ok(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str).is_some_and(id_ok)
}

/// 원본 `isSamePathIdentity`.
pub(super) fn same_identity(recorded: Option<&Value>, expected: &Path) -> bool {
    let Some(recorded) = recorded.and_then(Value::as_str).filter(|s| !s.is_empty()) else { return false };
    let recorded = normalize(Path::new(recorded));
    recorded == normalize(expected) || physical(&recorded) == physical(expected)
}

/// 원본 `isPathIdentityWithin`: 실제 경로가 `root` 아래(자신 제외)인가.
pub(super) fn within(target: &Path, root: &Path) -> bool {
    physical(target).strip_prefix(physical(root)).is_ok_and(|rest| !rest.as_os_str().is_empty())
}

pub(super) fn display(path: &Path) -> String {
    path.display().to_string()
}

/// 실제 경로로 바꾼 저장소(원본 `physicalPathIdentity(cwd)`).
pub(super) fn physical_store(store: &Store) -> Store {
    Store::new(&physical(&store.cwd), &store.session_id)
}

pub(super) fn record_path(store: &Store, stage: &str) -> PathBuf {
    store.state_dir().join(format!("{stage}-ordinary-execution-approval.json"))
}

pub(super) fn iso_at(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()).unwrap_or_else(now_iso)
}

pub(super) fn iso_ms(ts: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(ts).ok().map(|d| d.timestamp_millis())
}

/// 파일 정체(원본 `sameBoundedFileIdentity`의 dev·ino·mode·size·mtime·ctime·nlink).
fn identity(m: &fs::Metadata) -> (u64, u64, u32, u64, i64, i64, i64, i64, u64) {
    (m.dev(), m.ino(), m.mode(), m.size(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec(), m.nlink())
}

/// 원본 `readBoundedIdentityText`: 없으면 `None`, 심링크·일반 파일 아님·상한 초과·읽는 사이 바뀜이면 오류.
pub(super) fn read_bounded(path: &Path, max: u64, label: &str) -> Result<Option<String>, String> {
    let initial = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("failed to read {label}: {e}")),
    };
    let invalid = || format!("{label} is invalid");
    if initial.file_type().is_symlink() || !initial.is_file() {
        return Err(invalid());
    }
    let mut file = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path).map_err(|_| invalid())?;
    let opened = file.metadata().map_err(|_| invalid())?;
    let before = fs::symlink_metadata(path).map_err(|_| invalid())?;
    if !opened.is_file() || before.file_type().is_symlink() || identity(&initial) != identity(&opened) || identity(&initial) != identity(&before) {
        return Err(invalid());
    }
    if opened.len() > max {
        return Err(invalid());
    }
    let mut bytes = Vec::with_capacity(opened.len() as usize);
    file.read_to_end(&mut bytes).map_err(|e| format!("failed to read {label}: {e}"))?;
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

// ───────────────────────────── 대화 기록 경계 ─────────────────────────────

/// 원본 `Bun.JSONL.parse`: 값을 차례로 읽고, 첫 값 뒤의 오류에서는 읽은 데까지만 쓴다. 객체가 아닌 값은 거절한다.
fn transcript_records(text: &str) -> Result<Vec<Map<String, Value>>, String> {
    let malformed = || "execution approval transcript is malformed".to_string();
    let mut out = Vec::new();
    for item in serde_json::Deserializer::from_str(text).into_iter::<Value>() {
        match item {
            Ok(Value::Object(m)) => out.push(m),
            Ok(_) => return Err(malformed()),
            Err(_) if !out.is_empty() => break,
            Err(_) => return Err(malformed()),
        }
    }
    Ok(out)
}

fn is_message(record: &Map<String, Value>) -> Option<&Map<String, Value>> {
    if record.get("type").and_then(Value::as_str) != Some("message") {
        return None;
    }
    record.get("message").and_then(Value::as_object)
}

fn role(message: &Map<String, Value>) -> &str {
    message.get("role").and_then(Value::as_str).unwrap_or("")
}

/// 어시스턴트 메시지의 `ask` 도구 호출 id들.
fn ask_call_ids(message: &Map<String, Value>) -> Vec<String> {
    if role(message) != "assistant" {
        return Vec::new();
    }
    let Some(content) = message.get("content").and_then(Value::as_array) else { return Vec::new() };
    content
        .iter()
        .filter_map(Value::as_object)
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("toolCall") && b.get("name").and_then(Value::as_str) == Some("ask"))
        .filter_map(|b| b.get("id").and_then(Value::as_str).map(str::to_string))
        .collect()
}

fn has_ask_call(message: &Map<String, Value>) -> bool {
    role(message) == "assistant"
        && message.get("content").and_then(Value::as_array).is_some_and(|c| c.iter().filter_map(Value::as_object).any(|b| b.get("type").and_then(Value::as_str) == Some("toolCall") && b.get("name").and_then(Value::as_str) == Some("ask")))
}

/// 대화 기록 앞부분에서 읽은 가지(원본 `approvalTranscriptPrefix`의 결과).
struct Prefix {
    leaf: Option<String>,
    ids: HashSet<String>,
    ask_counts: HashMap<String, u32>,
    leaf_ask: HashSet<String>,
}

/// 원본 `approvalTranscriptPrefix`. `cwd`는 이미 실제 경로다.
fn transcript_prefix(cwd: &Path, session_id: &str, text: &str) -> Result<Prefix, String> {
    let mut records = transcript_records(text)?.into_iter();
    let header = records.next();
    let identity_ok = header.as_ref().is_some_and(|h| {
        h.get("type").and_then(Value::as_str) == Some("session") && h.get("id").and_then(Value::as_str) == Some(session_id) && h.get("cwd").and_then(Value::as_str).is_some_and(|c| physical(Path::new(c)) == cwd)
    });
    if !identity_ok {
        return Err("execution approval transcript identity mismatch".into());
    }
    let mut p = Prefix { leaf: None, ids: HashSet::new(), ask_counts: HashMap::new(), leaf_ask: HashSet::new() };
    for record in records {
        let kind = record.get("type").and_then(Value::as_str);
        if kind == Some("header_patch") {
            let patch = record.get("patch").and_then(Value::as_object);
            if !patch.is_some_and(|patch| ["id", "cwd", "version"].iter().all(|k| !patch.contains_key(*k))) {
                return Err("execution approval transcript identity patch is invalid".into());
            }
            continue;
        }
        if kind == Some("entry_patch") {
            let patch = record.get("patch").and_then(Value::as_object);
            let target_ok = record.get("entryId").and_then(Value::as_str).is_some_and(|id| p.ids.contains(id));
            if !target_ok || !patch.is_some_and(|patch| ["id", "parentId", "type"].iter().all(|k| !patch.contains_key(*k))) {
                return Err("execution approval transcript branch patch is invalid".into());
            }
            continue;
        }
        let id = record.get("id").and_then(Value::as_str).filter(|id| id_ok(id) && !p.ids.contains(*id));
        let parent_ok = match record.get("parentId") {
            Some(Value::Null) => true,
            Some(Value::String(parent)) => p.ids.contains(parent),
            _ => false,
        };
        let Some(id) = id.filter(|_| parent_ok) else { return Err("execution approval transcript branch is invalid".into()) };
        let id = id.to_string();
        let mut leaf_ask = HashSet::new();
        if let Some(message) = is_message(&record) {
            if role(message) == "toolResult"
                && message.get("toolName").and_then(Value::as_str) == Some("ask")
                && let Some(call) = message.get("toolCallId").and_then(Value::as_str)
            {
                *p.ask_counts.entry(call.to_string()).or_default() += 1;
            }
            for call in ask_call_ids(message) {
                *p.ask_counts.entry(call.clone()).or_default() += 1;
                leaf_ask.insert(call);
            }
        }
        p.leaf_ask = leaf_ask;
        p.ids.insert(id.clone());
        p.leaf = Some(id);
    }
    Ok(p)
}

/// 대화 기록을 읽는다: 읽는 앞뒤의 파일 정체가 같은지와 경로가 실제 경로인지를 함께 본다.
fn read_transcript(path: &Path) -> Result<(Option<String>, bool), String> {
    let before = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    let text = read_bounded(path, TRANSCRIPT_MAX_BYTES, "execution approval transcript")?;
    let after = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if fs::canonicalize(path).map_err(|e| e.to_string())? != normalize(path) {
        return Err("execution approval transcript path is not canonical".into());
    }
    Ok((text, identity(&before) == identity(&after)))
}

/// 원본 `captureExecutionApprovalTranscriptBoundary`.
pub(super) fn capture_boundary(cwd: &Path, session_id: &str, path: &Path, sha: &str, tool_call_id: &str) -> Result<Value, String> {
    if !id_ok(tool_call_id) {
        return Err("execution approval transcript tool-call identity is invalid".into());
    }
    let (text, same) = read_transcript(path)?;
    let Some(text) = text.filter(|t| same && t.ends_with('\n') && sha256_hex(t.as_bytes()) == sha) else {
        return Err("execution approval transcript changed before recording consent".into());
    };
    let prefix = transcript_prefix(cwd, session_id, &text)?;
    if prefix.ask_counts.get(tool_call_id) != Some(&1) || !prefix.leaf_ask.contains(tool_call_id) {
        return Err("execution approval transcript boundary lacks the current Ask call".into());
    }
    Ok(json!({"byte_length": text.len(), "leaf_id": prefix.leaf, "approval_tool_call_id": tool_call_id}))
}

pub(super) fn boundary_ok(v: &Value) -> bool {
    let Some(o) = v.as_object() else { return false };
    let length_ok = o.get("byte_length").and_then(Value::as_f64).is_some_and(|n| n.fract() == 0.0 && n > 0.0 && n <= MAX_SAFE);
    let leaf_ok = matches!(o.get("leaf_id"), Some(Value::Null)) || id_value_ok(o.get("leaf_id"));
    length_ok && leaf_ok && id_value_ok(o.get("approval_tool_call_id"))
}

/// 원본 `assertExecutionApprovalTranscriptBoundary`: 승인 뒤 대화 기록에는 승인 질문의 결과와
/// 어시스턴트·도구 결과만 이어질 수 있다(새 사용자 입력·새 질문·가지 바꿈이 있으면 거절).
pub(super) fn assert_boundary(cwd: &Path, session_id: &str, path: &str, sha: &str, boundary: &Value) -> Result<(), String> {
    if !boundary_ok(boundary) {
        return Err("execution approval transcript boundary is invalid".into());
    }
    let (text, same) = read_transcript(Path::new(path))?;
    let Some(text) = text.filter(|_| same) else { return Err("execution approval transcript changed while it was read".into()) };
    let bytes = text.as_bytes();
    let length = boundary["byte_length"].as_f64().unwrap_or(0.0) as usize;
    let call = boundary["approval_tool_call_id"].as_str().unwrap_or("");
    if bytes.len() < length || sha256_hex(&bytes[..length]) != sha {
        return Err("execution approval transcript prefix changed after user approval".into());
    }
    let branch = transcript_prefix(cwd, session_id, &String::from_utf8_lossy(&bytes[..length]))?;
    if branch.leaf.as_deref() != boundary["leaf_id"].as_str() {
        return Err("execution approval transcript branch identity changed".into());
    }
    if branch.ask_counts.get(call) != Some(&1) || !branch.leaf_ask.contains(call) {
        return Err("execution approval Ask tool-call identity was reused from the captured prefix".into());
    }
    let suffix = String::from_utf8_lossy(&bytes[length..]).into_owned();
    if !suffix.is_empty() && !suffix.ends_with('\n') {
        return Err("execution approval transcript continuation is incomplete".into());
    }
    let (mut ids, mut leaf) = (branch.ids, branch.leaf);
    let mut seen = false;
    for record in transcript_records(&suffix)? {
        let message = is_message(&record);
        if message.is_some_and(has_ask_call) {
            return Err("execution approval transcript continuation contains a new Ask call".into());
        }
        let ask_result = message.filter(|m| role(m) == "toolResult" && m.get("toolName").and_then(Value::as_str) == Some("ask"));
        let result_call = ask_result.and_then(|m| m.get("toolCallId")).and_then(Value::as_str);
        let recorded = ask_result.is_some() && !seen && result_call == Some(call) && branch.leaf_ask.contains(call);
        if result_call == Some(call) && !branch.leaf_ask.contains(call) {
            return Err("execution approval Ask tool-call identity was reused from the captured prefix".into());
        }
        let id = record.get("id").and_then(Value::as_str).filter(|id| id_ok(id) && !ids.contains(*id));
        let parent_ok = match (&leaf, record.get("parentId")) {
            (None, Some(Value::Null)) => true,
            (Some(l), Some(Value::String(p))) => p == l,
            _ => false,
        };
        let role_ok = message.is_some_and(|m| matches!(role(m), "assistant" | "toolResult"));
        let Some(id) = id.filter(|_| parent_ok && role_ok && (ask_result.is_none() || recorded)) else {
            return Err(if ask_result.is_some() {
                "execution approval transcript continuation contains a user-bearing Ask result".into()
            } else {
                "execution approval transcript continuation changed user evidence or branch".into()
            });
        };
        if recorded {
            seen = true;
        }
        ids.insert(id.to_string());
        leaf = Some(id.to_string());
    }
    if !seen {
        return Err("execution approval transcript continuation lacks the recorded Ask result".into());
    }
    Ok(())
}

// ───────────────────────────── 게시물 ─────────────────────────────

/// 원본 `assertDeepInterviewHandoffReady`: 게시한 명세를 읽는다. 결정이 있으면 결정화 구간(`di_approval`)으로 넘기고,
/// 아니면 승인이 필요할 때 소비된 일반 승인을 확인한 뒤 잠긴 의도 계약을 명세와 맞춘다.
pub(super) fn handoff_ready(store: &Store, state: &Value, require_approval: bool) -> Result<(), String> {
    let spec_path = state.get("spec_path").and_then(Value::as_str);
    let expected = state.get("spec_sha256").and_then(Value::as_str);
    let mut content: Option<String> = None;
    if let Some(spec) = spec_path {
        let read = read_bounded(Path::new(spec), (SPEC_MAX_LENGTH * 4 + 1) as u64, "persisted deep-interview spec").and_then(|c| c.ok_or_else(|| "persisted spec is unavailable".to_string()));
        let text = read.map_err(|e| format!("deep-interview handoff cannot read persisted spec: {e}"))?;
        let bounded = text.strip_suffix('\n').unwrap_or(&text);
        if bounded.chars().count() > SPEC_MAX_LENGTH {
            return Err(format!("persisted deep-interview spec exceeds max length {SPEC_MAX_LENGTH}"));
        }
        content = Some(text);
    }
    let raw_inner = state.get("state").and_then(Value::as_object);
    if raw_inner.is_none() && require_approval {
        return Err("deep-interview execution handoff requires normalized inner state".into());
    }
    let Some(inner) = raw_inner else { return Ok(()) };
    let locked_intent = || locked_intent(inner, spec_path, expected, content.as_deref());
    if inner.contains_key("crystal") {
        return di_approval::crystal_handoff_ready(store, state, inner, content.as_deref(), require_approval, locked_intent);
    }
    if require_approval {
        assert_current(store, "deep-interview", Status::Consumed)?;
    }
    locked_intent()
}

/// 원본 `assertLockedIntentContract`: 잠긴 Round 0 의도 계약이 있으면 게시한 명세와 의도 검토가 그 계약에 맞는가.
fn locked_intent(inner: &Map<String, Value>, spec_path: Option<&str>, expected: Option<&str>, content: Option<&str>) -> Result<(), String> {
    let Some(locked) = inner.get("intent_contract") else {
        if inner.get("intent_contract_required") == Some(&Value::Bool(true)) {
            return Err("deep-interview handoff requires a locked Round 0 intent contract".into());
        }
        return Ok(());
    };
    approval::intent_manifest_check(locked)?;
    let (Some(_), Some(expected), Some(content)) = (spec_path, expected, content) else {
        return Err("deep-interview handoff requires a persisted intent-validated spec".into());
    };
    if sha256_hex(content.as_bytes()) != expected {
        return Err("deep-interview handoff spec hash mismatch".into());
    }
    let observed = di_spec::intent_ids(content);
    let answers: Vec<(Value, Value)> = inner
        .get("rounds")
        .and_then(Value::as_array)
        .map(|r| r.iter().filter_map(Value::as_object).map(|o| (o.get("round").cloned().unwrap_or(Value::Null), o.get("answer_hash").cloned().unwrap_or(Value::Null))).collect())
        .unwrap_or_default();
    di_spec::assert_review(inner.get("intent_review").unwrap_or(&Value::Null), locked, &observed, &answers).map_err(|e| format!("deep-interview handoff intent validation failed: {e}"))
}

/// 원본 `existingStateRevision`.
pub(super) fn state_revision(state: &Value) -> f64 {
    state.get("state_revision").and_then(Value::as_f64).unwrap_or(0.0)
}

pub(super) fn presentation(state_path: &Path, revision: f64, artifact_path: &Path, artifact_sha: &str, run_id: Option<&str>) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("state_path".into(), json!(display(state_path)));
    m.insert("state_revision".into(), json!(revision as u64));
    m.insert("artifact_path".into(), json!(display(artifact_path)));
    m.insert("artifact_sha256".into(), json!(artifact_sha));
    m.insert("run_id".into(), run_id.map_or(Value::Null, |r| json!(r)));
    m
}

/// 원본 `nonCrystalApprovalPublication`: 일반 계보의 지금 게시물.
fn publication(store: &Store, stage: &str) -> Result<Map<String, Value>, String> {
    if approval::approval_lineage(store, stage)? != Lineage::Ordinary {
        return Err("ordinary execution approval cannot authorize Crystal lineage".into());
    }
    let state_path = store.mode_path(stage);
    let state = store.read_mode(stage).filter(Value::is_object).ok_or("execution approval state is unavailable")?;
    if state.get("active") != Some(&Value::Bool(true)) || !matches!(text(&state, "current_phase"), "final" | "handoff") {
        return Err("execution approval requires an active final publication".into());
    }
    if stage == "ralplan" {
        let fin = approval::final_evidence(store, &state).ok_or("execution approval requires verified Ralplan final evidence")?;
        return Ok(presentation(&state_path, fin.state_revision, &fin.final_path, &fin.final_sha256, Some(&fin.run_id)));
    }
    handoff_ready(store, &state, false)?;
    let receipt = state.get("receipt").filter(|r| {
        r.get("version") == Some(&json!(1))
            && r.get("skill").and_then(Value::as_str) == Some("deep-interview")
            && ["command", "state_path", "storage_path", "mutated_at", "fresh_until", "mutation_id"].iter().all(|k| r.get(*k).is_some_and(Value::is_string))
            && matches!(r.get("status").and_then(Value::as_str), Some("fresh" | "stale"))
    });
    let spec = state.get("spec_path").and_then(Value::as_str);
    let published = text(&state, "spec_stage") == "final"
        && spec.is_some()
        && is_hex64(state.get("spec_sha256"))
        && receipt.is_some_and(|r| r.get("owner").and_then(Value::as_str) == Some("gjc-runtime") && r.get("command").and_then(Value::as_str) == Some("gjc deep-interview persist-spec-state") && same_identity(r.pointer("/content_sha256/covered_path"), &state_path));
    let (true, Some(spec)) = (published, spec) else { return Err("execution approval requires a canonically published final spec".into()) };
    let sha = state["spec_sha256"].as_str().unwrap_or("");
    let specs_root = store.state_dir().parent().unwrap_or(&store.cwd).join("specs");
    let spec_path = normalize(&store.cwd.join(spec));
    if !within(&spec_path, &specs_root) || fs::read(&spec_path).map(|b| sha256_hex(&b)).ok().as_deref() != Some(sha) {
        return Err("execution approval final spec identity mismatch".into());
    }
    let revision = state_revision(&state);
    if revision.fract() != 0.0 || !(0.0..=MAX_SAFE).contains(&revision) {
        return Err("execution approval state revision is invalid".into());
    }
    Ok(presentation(&state_path, revision, &spec_path, sha, None))
}

// ───────────────────────────── 승인 기록 ─────────────────────────────

/// 원본 `nonCrystalApprovalAuditRows`: 이 기록 파일을 가리키는 승인 감사 줄들.
fn audit_rows(store: &Store, stage: &str) -> Result<Vec<Map<String, Value>>, String> {
    let record = record_path(store, stage);
    let audit = read_bounded(&store.state_dir().join("audit.jsonl"), AUDIT_MAX_BYTES, "execution approval audit")?.unwrap_or_default();
    let mut rows = Vec::new();
    for line in audit.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).filter(|l| !l.is_empty()) {
        let Ok(Value::Object(row)) = serde_json::from_str::<Value>(line) else { return Err("execution approval audit is invalid".into()) };
        let sanctioned = row.get("owner").and_then(Value::as_str) == Some("gjc-runtime")
            && row.get("verb").and_then(Value::as_str) == Some("approve-execution")
            && row.get("skill").and_then(Value::as_str) == Some(stage)
            && row.get("ordinary_approval_sha256").is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false)) && v.as_str() != Some("") && v.as_f64() != Some(0.0));
        let points_here = row.get("paths").and_then(Value::as_array).is_some_and(|paths| paths.iter().any(|p| same_identity(Some(p), &record)));
        if sanctioned && points_here {
            rows.push(row);
        }
    }
    Ok(rows)
}

/// 원본 `readNonCrystalApproval`: 기록의 모양을 검사하고, 마지막 승인 감사 줄의 해시와 맞아야 한다.
fn read_record(store: &Store, stage: &str) -> Result<Option<Map<String, Value>>, String> {
    let Some(content) = read_bounded(&record_path(store, stage), RECORD_MAX_BYTES, "ordinary execution approval")? else { return Ok(None) };
    let invalid = || "ordinary execution approval record is invalid".to_string();
    let Ok(Value::Object(value)) = serde_json::from_str::<Value>(&content) else { return Err(invalid()) };
    let str_of = |k: &str| value.get(k).and_then(Value::as_str);
    let valid = value.get("schema_version") == Some(&json!(1))
        && str_of("session_id") == Some(store.session_id.as_str())
        && str_of("stage") == Some(stage)
        && str_of("target") == Some("ultragoal")
        && matches!(str_of("status"), Some("pending" | "consumed" | "revoked"))
        && id_value_ok(value.get("question_id"))
        && id_value_ok(value.get("gate_id"))
        && is_hex64(value.get("answer_hash"))
        && str_of("transcript_path").is_some_and(|p| Path::new(p).is_absolute())
        && is_hex64(value.get("transcript_sha256"))
        && value.get("transcript_boundary").is_some_and(boundary_ok)
        && str_of("expires_at").and_then(iso_ms).is_some();
    if !valid {
        return Err(invalid());
    }
    let digest = sha256_hex(content.as_bytes());
    let latest = audit_rows(store, stage)?.pop();
    if latest.and_then(|row| row.get("ordinary_approval_sha256").and_then(Value::as_str).map(str::to_string)).as_deref() != Some(digest.as_str()) {
        return Err("ordinary execution approval lacks sanctioned audit provenance".into());
    }
    Ok(Some(value))
}

/// 원본 `writeNonCrystalApproval`: 기록을 원자적으로 쓰고(산출물 쓰기 감사 줄), 승인 감사 줄을 붙인다.
fn write_record(store: &Store, record: Map<String, Value>) -> Result<(), String> {
    let stage = record.get("stage").and_then(Value::as_str).unwrap_or("").to_string();
    let path = record_path(store, &stage);
    let content = format!("{}\n", Value::Object(record.clone()));
    let digest = sha256_hex(content.as_bytes());
    di_spec::write_text_atomic(&path, &content).map_err(|f| f.message)?;
    store.audit_line(AuditLine { skill: Some(&stage), category: "artifact", verb: "write", owner: "gjc-runtime", mutation_id: &uuid::Uuid::new_v4().to_string(), extra: Map::new(), forced: false, paths: std::slice::from_ref(&path) });
    let status = record.get("status").and_then(Value::as_str).unwrap_or("");
    let mut entry = Map::new();
    entry.insert("ts".into(), json!(now_iso()));
    entry.insert("category".into(), json!("state"));
    entry.insert("verb".into(), json!("approve-execution"));
    entry.insert("owner".into(), json!("gjc-runtime"));
    entry.insert("skill".into(), json!(stage));
    entry.insert("mutation_id".into(), json!(format!("{stage}:ordinary-execution-approval:{status}:{digest}")));
    entry.insert("forced".into(), json!(false));
    entry.insert("paths".into(), json!([Store::display(&path)]));
    entry.insert("ordinary_approval_status".into(), json!(status));
    for key in ["question_id", "gate_id", "artifact_sha256", "run_id"] {
        entry.insert(key.into(), record.get(key).cloned().unwrap_or(Value::Null));
    }
    entry.insert("ordinary_approval_sha256".into(), json!(digest));
    store.append_audit(&Value::Object(entry));
    Ok(())
}

/// 원본 `assertNonCrystalApprovalCurrent`: 기록이 `status`이고(대기 중이면 기한 안), 지금 게시물과 대화 기록 경계가 맞는가.
pub(super) fn assert_current(store: &Store, stage: &str, status: Status) -> Result<Map<String, Value>, String> {
    let store = &physical_store(store);
    let record = read_record(store, stage)?;
    let Some(record) = record.filter(|r| r.get("status").and_then(Value::as_str) == Some(status.as_str())) else { return Err(NO_APPROVAL.into()) };
    let expires = record.get("expires_at").and_then(Value::as_str).and_then(iso_ms).unwrap_or(0);
    if status == Status::Pending && expires <= chrono::Utc::now().timestamp_millis() {
        return Err(NO_APPROVAL.into());
    }
    let publication = publication(store, stage)?;
    let path_of = |m: &Map<String, Value>, k: &str| PathBuf::from(m.get(k).and_then(Value::as_str).unwrap_or(""));
    if !same_identity(record.get("state_path"), &path_of(&publication, "state_path")) || !same_identity(record.get("artifact_path"), &path_of(&publication, "artifact_path")) {
        return Err(STALE.into());
    }
    if ["artifact_sha256", "run_id"].iter().any(|k| record.get(*k) != publication.get(*k)) {
        return Err(STALE.into());
    }
    let recorded_revision = record.get("state_revision").and_then(Value::as_f64);
    let current_revision = publication.get("state_revision").and_then(Value::as_f64);
    if recorded_revision != current_revision {
        let state = store.read_mode(stage).unwrap_or(Value::Null);
        let sanctioned = stage == "ralplan" && text(&state, "current_phase") == "handoff" && state.get("final_admission_phase_transition").is_some_and(Value::is_object) && recorded_revision.zip(current_revision).is_some_and(|(r, c)| c == r + 1.0);
        if !sanctioned {
            return Err(STALE.into());
        }
    }
    let field = |k: &str| record.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    assert_boundary(&store.cwd, &store.session_id, &field("transcript_path"), &field("transcript_sha256"), record.get("transcript_boundary").unwrap_or(&Value::Null))?;
    Ok(record)
}

/// 원본 `consumeNonCrystalApprovalUnlocked`(`gjc state <stage> approve-execution`의 일반 계보).
pub(super) fn consume(store: &Store, stage: &str) -> Result<String, String> {
    let store = &physical_store(store);
    let _lock = state_lock::hold(&record_path(store, stage))?;
    let mut record = assert_current(store, stage, Status::Pending)?;
    record.insert("status".into(), json!("consumed"));
    write_record(store, record)?;
    Ok(format!("{}\n", json!({"skill": stage, "execution_approval": "approved"})))
}

// ───────────────────────────── 질문 도구 쪽 ─────────────────────────────

/// 질문 하나의 실행 승인 답.
pub struct ApprovalAnswer<'a> {
    pub stage: &'a str,
    pub question_id: &'a str,
    pub gate_id: &'a str,
    pub tool_call_id: &'a str,
    pub selected: &'a [String],
    pub presentation: &'a Value,
}

/// 실행 승인 게이트의 단계(`deep-interview`/`execution` 또는 `ralplan`/`approval`).
pub fn gate_stage(stage: &str, kind: &str) -> Option<&'static str> {
    match (stage, kind) {
        ("deep-interview", "execution") => Some("deep-interview"),
        ("ralplan", "approval") => Some("ralplan"),
        _ => None,
    }
}

/// 원본 `deepInterviewExecutionTarget`: 하나만 고른 답이 ultragoal 실행을 뜻하는가.
pub fn is_execution_target(selected: &[String]) -> bool {
    let [only] = selected else { return false };
    let trimmed = only.trim();
    let lower = trimmed.to_lowercase();
    // `\s*\(Recommended\)\s*$`(대소문자 무시)를 뗀다.
    let normalized = match lower.trim_end().strip_suffix("(recommended)") {
        Some(rest) => rest.trim_end().to_string(),
        None => lower,
    };
    matches!(
        normalized.as_str(),
        "approve execution via ultragoal" | "execute with ultragoal" | "execute with ultragoal (only when spec is already implementation-ready and really simple)" | "ultragoal" | "/skill:ultragoal" | "gjc ultragoal"
    )
}

/// 원본 `captureExecutionApprovalPresentation`: 승인 질문을 보이기 전에 그 게시물을 붙잡는다.
pub fn capture_presentation(store: &Store, stage: &str) -> Result<Value, String> {
    let store = &physical_store(store);
    if approval::approval_lineage(store, stage)? == Lineage::Ordinary {
        return publication(store, stage).map(Value::Object);
    }
    let state_path = store.mode_path("deep-interview");
    let envelope = store.read_mode("deep-interview").filter(Value::is_object).ok_or("execution approval state is unavailable")?;
    if stage == "ralplan" {
        let ralplan = store.read_mode("ralplan").filter(Value::is_object).ok_or("Ralplan execution approval requires valid final state")?;
        let fin = approval::final_evidence(store, &ralplan).ok_or("execution approval requires verified Ralplan final evidence")?;
        return Ok(Value::Object(presentation(&state_path, state_revision(&envelope), &fin.final_path, &fin.final_sha256, Some(&fin.run_id))));
    }
    let (Some(spec), true) = (envelope.get("spec_path").and_then(Value::as_str), is_hex64(envelope.get("spec_sha256"))) else {
        return Err("execution approval requires a canonically published final spec".into());
    };
    Ok(Value::Object(presentation(&state_path, state_revision(&envelope), &normalize(&store.cwd.join(spec)), envelope["spec_sha256"].as_str().unwrap_or(""), None)))
}

/// 원본 `#recordDeepInterviewExecutionApproval`의 기록 단계: 결정화 계보면 `recordDeepInterviewExecutionApproval`(`di_approval`),
/// 아니면 `recordNonCrystalExecutionApproval`.
pub fn record(store: &Store, answer: &ApprovalAnswer) -> Result<(), String> {
    let store = &physical_store(store);
    if di_approval::is_crystal(store, answer.stage)? {
        let (path, sha) = di_approval::covers_live_transcript(store, answer.stage == "deep-interview")?;
        return di_approval::record(store, answer, &path, &sha);
    }
    let live = di_crystal::live_snapshot(&store.cwd, &store.session_id, &store.cwd, None).map_err(|f| f.message)?;
    if !id_ok(answer.question_id) || !id_ok(answer.gate_id) || !id_ok(answer.tool_call_id) || answer.selected.len() != 1 {
        return Err("ordinary execution approval descriptor is invalid".into());
    }
    let stage = answer.stage;
    let _state_lock = state_lock::hold(&store.mode_path(stage))?;
    let publication = publication(store, stage)?;
    if serde_json::to_string(answer.presentation).ok() != serde_json::to_string(&publication).ok() {
        return Err("ordinary execution approval publication changed while awaiting consent".into());
    }
    let _record_lock = state_lock::hold(&record_path(store, stage))?;
    read_record(store, stage)?;
    let replay = audit_rows(store, stage)?.iter().any(|row| {
        row.get("gate_id").and_then(Value::as_str) == Some(answer.gate_id)
            || (row.get("ordinary_approval_status").and_then(Value::as_str) == Some("consumed") && row.get("artifact_sha256") == publication.get("artifact_sha256") && row.get("run_id") == publication.get("run_id"))
    });
    if replay {
        return Err("ordinary execution approval consent replay refused".into());
    }
    let transcript_path = display(&live.path);
    let boundary = capture_boundary(&store.cwd, &store.session_id, &live.path, &live.sha256, answer.tool_call_id)?;
    let now = chrono::Utc::now().timestamp_millis();
    let mut record = Map::new();
    record.insert("schema_version".into(), json!(1));
    record.insert("status".into(), json!("pending"));
    record.insert("session_id".into(), json!(store.session_id));
    record.insert("stage".into(), json!(stage));
    record.insert("target".into(), json!("ultragoal"));
    for (k, v) in publication {
        record.insert(k, v);
    }
    record.insert("question_id".into(), json!(answer.question_id));
    record.insert("gate_id".into(), json!(answer.gate_id));
    record.insert("answer_hash".into(), json!(super::di_record::answer_hash(answer.selected, None)));
    record.insert("transcript_path".into(), json!(transcript_path));
    record.insert("transcript_sha256".into(), json!(live.sha256));
    record.insert("transcript_boundary".into(), boundary);
    record.insert("created_at".into(), json!(iso_at(now)));
    record.insert("expires_at".into(), json!(iso_at(now + MAX_AGE_MS)));
    write_record(store, record)
}

/// 원본 `revokeDeepInterviewExecutionApproval`·`revokeNonCrystalExecutionApproval`: 대기 중인 승인을 거둔다(실행이 아닌 답을 고른 경우).
pub fn revoke(store: &Store, stage: &str) -> Result<(), String> {
    let store = &physical_store(store);
    di_approval::revoke(store)?;
    let _lock = state_lock::hold(&record_path(store, stage))?;
    if let Some(mut record) = read_record(store, stage)?
        && record.get("status").and_then(Value::as_str) == Some("pending")
    {
        record.insert("status".into(), json!("revoked"));
        write_record(store, record)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 실행_대상_답은_권장_꼬리표를_떼고_대소문자를_무시한다() {
        let one = |s: &str| vec![s.to_string()];
        assert!(is_execution_target(&one("Approve execution via ultragoal (Recommended)")));
        assert!(is_execution_target(&one("  Execute with ultragoal  ")));
        assert!(is_execution_target(&one("/skill:ultragoal")));
        assert!(!is_execution_target(&one("Execute with ralplan")));
        assert!(!is_execution_target(&["ultragoal".to_string(), "ralplan".to_string()]));
    }

    fn line(v: Value) -> String {
        format!("{v}\n")
    }

    #[test]
    fn 경계는_지금_질문_호출로_끝나고_뒤에는_그_결과와_어시스턴트_줄만_올_수_있다() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = physical(dir.path());
        let path = cwd.join("s.jsonl");
        let header = line(json!({"type": "session", "id": "s1", "cwd": cwd.display().to_string()}));
        let user = line(json!({"type": "message", "id": "u1", "parentId": null, "message": {"role": "user", "content": "hi"}}));
        let call = line(json!({"type": "message", "id": "a1", "parentId": "u1", "message": {"role": "assistant", "content": [{"type": "toolCall", "id": "call-1", "name": "ask", "arguments": {}}]}}));
        let prefix = format!("{header}{user}{call}");
        fs::write(&path, &prefix).unwrap();
        let sha = sha256_hex(prefix.as_bytes());
        let boundary = capture_boundary(&cwd, "s1", &path, &sha, "call-1").unwrap();
        assert_eq!(boundary, json!({"byte_length": prefix.len(), "leaf_id": "a1", "approval_tool_call_id": "call-1"}));
        assert_eq!(capture_boundary(&cwd, "s1", &path, &sha, "call-2").unwrap_err(), "execution approval transcript boundary lacks the current Ask call");
        let p = path.display().to_string();
        assert_eq!(assert_boundary(&cwd, "s1", &p, &sha, &boundary).unwrap_err(), "execution approval transcript continuation lacks the recorded Ask result");
        let result = line(json!({"type": "message", "id": "t1", "parentId": "a1", "message": {"role": "toolResult", "toolCallId": "call-1", "toolName": "ask", "content": []}}));
        let reply = line(json!({"type": "message", "id": "a2", "parentId": "t1", "message": {"role": "assistant", "content": [{"type": "text", "text": "ok"}]}}));
        fs::write(&path, format!("{prefix}{result}{reply}")).unwrap();
        assert_boundary(&cwd, "s1", &p, &sha, &boundary).unwrap();
        let next_user = line(json!({"type": "message", "id": "u2", "parentId": "a2", "message": {"role": "user", "content": "go"}}));
        fs::write(&path, format!("{prefix}{result}{reply}{next_user}")).unwrap();
        assert_eq!(assert_boundary(&cwd, "s1", &p, &sha, &boundary).unwrap_err(), "execution approval transcript continuation changed user evidence or branch");
        fs::write(&path, format!("x{}", &prefix[1..])).unwrap();
        assert_eq!(assert_boundary(&cwd, "s1", &p, &sha, &boundary).unwrap_err(), "execution approval transcript prefix changed after user approval");
    }
}

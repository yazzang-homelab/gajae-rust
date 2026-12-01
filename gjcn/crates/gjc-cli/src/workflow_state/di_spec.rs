//! `gjcn deep-interview --write --spec <글|파일>`: 심화 면접 명세를 바로 게시한다(원본 `deep-interview-runtime.ts`의
//! `resolveSpecWriteArgs`·`persistDeepInterviewSpecUnlocked`·`handleSpecWrite`).
//!
//! - 명세를 `specs/deep-interview-<slug>.md`에 쓰고, 색인 `specs/deep-interview-index.jsonl`에 한 줄을 붙인다(1 MB를 넘으면 경로별 최신만 남기고 줄인다).
//! - 모드 상태를 `handoff` 단계로 옮기며 `spec_*` 필드를 적는다. 잠긴 의도 계약이 있으면 명세에 든 의도 id로 검토(`intent_review`)를 맞춘다.
//! - `--deliberate`나 `--handoff ralplan`이면 명세 경로로 ralplan을 심고 `state handoff --to ralplan`까지 한다.
//!
//! 명세 게시는 상태 파일 잠금, 색인 줄 붙이기는 색인 잠금(`state_lock`) 안에서 한다. 아직 없는 것: 색인 읽기의 파일 동일성(inode) 재확인.

use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::ralplan::{self, Existing, Res, assert_safe_component, fail, flag_value, has_flag, normalize, read_existing, resolve_session};
use super::{AuditLine, CliOutcome, ReceiptSpec, Store, approval, di_stage, now_iso, ralplan_write};

const SKILL: &str = "deep-interview";
const MAX_SPEC_LENGTH: usize = 100_000;
const MAX_INDEX_BYTES: usize = 1_000_000;
const INDEX_RECOVERY_BYTES: u64 = (MAX_INDEX_BYTES + 64 * 1024) as u64;
const VALUE_FLAGS: [&str; 5] = ["--stage", "--slug", "--spec", "--session-id", "--handoff"];
const ALLOWED_FLAGS: [&str; 9] = ["--write", "--stage", "--slug", "--spec", "--session-id", "--handoff", "--deliberate", "--json", "--force"];

struct Resolved {
    slug: String,
    spec: String,
    session_id: String,
    json: bool,
    force: bool,
    handoff: bool,
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn display(path: &Path) -> String {
    path.display().to_string()
}

// ───────────────────────────── 인자 ─────────────────────────────

/// 원본 `defaultSpecSlug`: `YYYY-MM-DD-HHMM-<무작위 4자>`(UTC).
fn default_slug() -> String {
    let now = now_iso();
    let random = &uuid::Uuid::new_v4().simple().to_string()[..4];
    format!("{}-{}{}-{random}", &now[..10], &now[11..13], &now[14..16])
}

/// 원본 `resolveSpecContent`: 있는 파일이면 그 내용, 아니면 글 그대로.
fn spec_content(raw: &str, invocation_cwd: &Path) -> Res<String> {
    let candidate = normalize(&invocation_cwd.join(raw));
    match fs::metadata(&candidate) {
        Ok(m) if m.is_file() => fs::read_to_string(&candidate).map_err(|e| fail(2, format!("failed to read --spec {}: {e}", display(&candidate)))),
        Ok(_) => Ok(raw.to_string()),
        Err(e) => match e.raw_os_error() {
            Some(libc::ENOENT | libc::ENOTDIR | libc::ENAMETOOLONG) => Ok(raw.to_string()),
            _ => Err(fail(2, format!("failed to read --spec {}: {e}", display(&candidate)))),
        },
    }
}

/// 원본 `resolveSpecWriteArgs`.
fn resolve_args(args: &[String], invocation_cwd: &Path, env_session: Option<&str>) -> Res<Resolved> {
    let stage = flag_value(args, "--stage").map(str::trim).filter(|s| !s.is_empty()).unwrap_or("final");
    if stage != "final" {
        return Err(fail(2, "unknown --stage for deep-interview --write: expected \"final\""));
    }
    let slug = flag_value(args, "--slug").map(str::trim).filter(|s| !s.is_empty()).map_or_else(default_slug, str::to_string);
    assert_safe_component(&slug, "slug")?;
    let Some(raw_spec) = flag_value(args, "--spec").filter(|s| !s.is_empty()) else {
        return Err(fail(2, "--spec is required for deep-interview --write"));
    };
    let session_id = resolve_session(args, env_session)?;
    assert_safe_component(&session_id, "session-id")?;
    let handoff = flag_value(args, "--handoff").map(str::trim).filter(|s| !s.is_empty());
    if handoff.is_some_and(|h| h != "ralplan") {
        return Err(fail(2, "unknown --handoff target: expected \"ralplan\""));
    }
    let mut skip = false;
    for arg in args {
        if skip {
            skip = false;
            continue;
        }
        if VALUE_FLAGS.contains(&arg.as_str()) {
            skip = true;
            continue;
        }
        if arg.starts_with('-') && !ALLOWED_FLAGS.contains(&arg.as_str()) {
            return Err(fail(2, format!("unknown flag for gjc deep-interview --write: {arg}")));
        }
    }
    let handoff = has_flag(args, "--deliberate") || handoff.is_some();
    Ok(Resolved { slug, spec: spec_content(raw_spec, invocation_cwd)?, session_id, json: has_flag(args, "--json"), force: has_flag(args, "--force"), handoff })
}

// ───────────────────────────── 의도 검토 ─────────────────────────────

/// 원본 `intentIdsInSpec`: 명세에 나온 의도 id(겹침 없이 정렬).
pub(super) fn intent_ids(content: &str) -> Vec<String> {
    let re = Regex::new(r"(?:artifact|surface|integration|constraint):[a-z0-9][a-z0-9._/-]{0,127}").expect("정규식");
    let mut ids: Vec<String> = re.find_iter(content).map(|m| m.as_str().to_string()).collect();
    ids.sort();
    ids.dedup();
    ids
}

/// 원본 `deepInterviewObservedIntentDigest`.
fn observed_digest(ids: &[String]) -> String {
    let mut sorted = ids.to_vec();
    sorted.sort();
    sorted.dedup();
    sha256_hex(serde_json::to_string(&sorted).unwrap_or_default().as_bytes())
}

fn is_hex64(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str).is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

fn locked_ids(locked: &Value) -> Vec<String> {
    locked.get("items").and_then(Value::as_array).map(|items| items.iter().filter_map(|i| i.get("id").and_then(Value::as_str).map(str::to_string)).collect()).unwrap_or_default()
}

/// 원본 `reviewDeepInterviewIntent(locked, observed, {status: "not_required"})`: 잠긴 항목이 모두 명세에 있을 때의 검토.
fn not_required_review(locked: &Value, observed: &[String]) -> Result<Value, String> {
    approval::intent_manifest_check(locked)?;
    let answer = locked.get("confirmation_answer_hash").cloned().unwrap_or(Value::Null);
    // 원본 `createDeepInterviewIntentManifest(observedItems, …)`: 관측 항목도 같은 규칙으로 검증한다.
    let items: Vec<Value> = observed
        .iter()
        .map(|id| {
            locked.get("items").and_then(Value::as_array).and_then(|items| items.iter().find(|i| i.get("id").and_then(Value::as_str) == Some(id.as_str())).cloned()).unwrap_or_else(|| {
                let category = id.split_once(':').map_or("", |(c, _)| c);
                json!({"id": id, "category": category, "statement": id})
            })
        })
        .collect();
    let digest_items: Vec<Value> = items.iter().map(|i| json!({"id": i.get("id").and_then(Value::as_str).map(str::trim), "category": i.get("category"), "statement": i.get("statement").and_then(Value::as_str).map(str::trim)})).collect();
    let probe = json!({"version": 1, "items": digest_items, "digest": "", "confirmation_round": 0, "confirmation_answer_hash": answer, "confirmation_evidence": format!("answer_hash:{}", answer.as_str().unwrap_or(""))});
    // 다이제스트만 다른 매니페스트로 검증해 항목 오류만 걸러낸다.
    match approval::intent_manifest_check(&probe) {
        Err(e) if e != "intent contract integrity mismatch" => return Err(e),
        _ => {}
    }
    Ok(json!({
        "status": "not_required",
        "supporting_substitutions": [],
        "version": 1,
        "locked_digest": locked.get("digest").cloned().unwrap_or(Value::Null),
        "observed_digest": observed_digest(observed),
        "removed_locked_ids": [],
    }))
}

/// 원본 `assertDeepInterviewIntentReview`.
pub(super) fn assert_review(value: &Value, locked: &Value, observed: &[String], answers: &[(Value, Value)]) -> Result<(), String> {
    approval::intent_manifest_check(locked)?;
    let Some(review) = value.as_object() else { return Err("missing or invalid intent review".into()) };
    const ALLOWED: [&str; 9] = ["version", "status", "locked_digest", "observed_digest", "removed_locked_ids", "supporting_substitutions", "approval_round", "answer_hash", "user_answer_evidence"];
    if review.keys().any(|k| !ALLOWED.contains(&k.as_str())) || review.get("version") != Some(&json!(1)) {
        return Err("invalid intent review".into());
    }
    if review.get("locked_digest") != locked.get("digest") || review.get("observed_digest").and_then(Value::as_str) != Some(observed_digest(observed).as_str()) {
        return Err("stale intent review".into());
    }
    let mut removed: Vec<String> = locked_ids(locked).into_iter().filter(|id| !observed.contains(id)).collect();
    removed.sort();
    let recorded = review.get("removed_locked_ids").and_then(Value::as_array);
    let recorded_sorted = recorded.map(|r| {
        let mut v = r.clone();
        // JS 기본 정렬: 글자로 바꿔 코드 단위 순.
        v.sort_by_key(super::di_seed::js_string);
        v
    });
    if recorded_sorted.map(|v| serde_json::to_string(&v).unwrap_or_default()) != Some(serde_json::to_string(&removed).unwrap_or_default()) {
        return Err("intent review removed IDs mismatch".into());
    }
    let Some(substitutions) = review.get("supporting_substitutions").and_then(Value::as_array) else { return Err("invalid intent substitutions".into()) };
    let rationale_ref = Regex::new(r"^sha256:[a-f0-9]{64}$").expect("정규식");
    let mut seen: Vec<&str> = Vec::new();
    for s in substitutions {
        let invalid = || "invalid intent substitution".to_string();
        let o = s.as_object().filter(|o| o.len() == 3).ok_or_else(invalid)?;
        let removed_id = o.get("removed_id").and_then(Value::as_str).ok_or_else(invalid)?;
        let replacements = o.get("replacement_ids").and_then(Value::as_array).filter(|r| !r.is_empty()).ok_or_else(invalid)?;
        let replacements_ok = replacements.iter().all(|id| id.as_str().is_some_and(|id| approval::intent_id_ok(id) && observed.iter().any(|o| o == id)));
        let rationale_ok = o.get("rationale").and_then(Value::as_str).is_some_and(|r| rationale_ref.is_match(r));
        if !removed.iter().any(|r| r == removed_id) || seen.contains(&removed_id) || !replacements_ok || !rationale_ok {
            return Err(invalid());
        }
        seen.push(removed_id);
    }
    let carries_evidence = ["approval_round", "answer_hash", "user_answer_evidence"].iter().any(|k| review.contains_key(*k));
    match review.get("status").and_then(Value::as_str) {
        Some("not_required") => {
            if !removed.is_empty() || !substitutions.is_empty() || carries_evidence {
                return Err("not_required intent review cannot carry reduction evidence".into());
            }
            return Ok(());
        }
        Some("approved") => {}
        Some("pending") => return Err("intent reduction is pending or unapproved".into()),
        _ => return Err("invalid intent review status".into()),
    }
    if removed.iter().any(|id| !seen.contains(&id.as_str())) {
        return Err("approved intent reduction requires every substitution".into());
    }
    let round = review.get("approval_round").and_then(Value::as_f64).filter(|f| f.is_finite() && f.fract() == 0.0 && *f > 0.0);
    let hash_ok = is_hex64(review.get("answer_hash"));
    let evidence_ok = hash_ok && review.get("user_answer_evidence").and_then(Value::as_str) == Some(format!("answer_hash:{}", review["answer_hash"].as_str().unwrap_or("")).as_str());
    let recorded_ok = round.is_some_and(|r| answers.iter().any(|(ar, ah)| ar.as_f64() == Some(r) && Some(ah) == review.get("answer_hash")));
    if round.is_none() || !hash_ok || !evidence_ok || !recorded_ok {
        return Err("intent review approval evidence is invalid".into());
    }
    Ok(())
}

/// 원본 `resolveLockedIntentReview`: 붙일 검토(없으면 `None`). 막히면 종료 2.
fn locked_intent_review(state: &Map<String, Value>, content: &str) -> Res<Option<Value>> {
    let blocked = |m: String| fail(2, format!("deep-interview locked intent blocks spec persistence: {m}"));
    let Some(locked) = state.get("intent_contract") else {
        if state.get("intent_contract_required") == Some(&Value::Bool(true)) {
            return Err(blocked("missing Round 0 intent contract".into()));
        }
        return Ok(None);
    };
    let observed = intent_ids(content);
    let answers: Vec<(Value, Value)> = state.get("rounds").and_then(Value::as_array).map(|r| r.iter().filter_map(Value::as_object).map(|o| (o.get("round").cloned().unwrap_or(Value::Null), o.get("answer_hash").cloned().unwrap_or(Value::Null))).collect()).unwrap_or_default();
    match state.get("intent_review") {
        None => {
            if locked_ids(locked).iter().any(|id| !observed.contains(id)) {
                return Err(blocked("missing intent review".into()));
            }
            not_required_review(locked, &observed).map(Some).map_err(blocked)
        }
        Some(review) => {
            assert_review(review, locked, &observed, &answers).map_err(blocked)?;
            Ok(Some(review.clone()))
        }
    }
}

// ───────────────────────────── 색인 ─────────────────────────────

/// 원본 `physicalPathIdentity`: 있는 가장 긴 조상을 실제 경로로 바꾸고 나머지를 붙인다.
pub(super) fn physical_identity(target: &Path) -> PathBuf {
    let resolved = normalize(target);
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut current = resolved.clone();
    loop {
        if let Ok(physical) = fs::canonicalize(&current) {
            return tail.into_iter().rev().fold(physical, |p, t| p.join(t));
        }
        let Some(name) = current.file_name().map(|n| n.to_os_string()) else { return resolved };
        tail.push(name);
        if !current.pop() {
            return resolved;
        }
    }
}

/// 원본 `canonicalPublicationPath`: 기록된 경로를 세션 specs 뿌리 아래 표기로 바꾼다(밖이면 거절).
pub(super) fn canonical_publication_path(specs_root: &Path, value: &Path, cwd: &Path) -> Res<PathBuf> {
    let resolved = normalize(&cwd.join(value));
    let root_identity = physical_identity(specs_root);
    let dir_identity = physical_identity(resolved.parent().unwrap_or(&resolved));
    let identity = resolved.file_name().map_or(dir_identity.clone(), |n| dir_identity.join(n));
    match identity.strip_prefix(&root_identity) {
        Ok(rel) => Ok(specs_root.join(rel)),
        Err(_) => Err(fail(2, "Crystal publication path escapes the session specs directory")),
    }
}

pub(super) struct Row {
    pub(super) value: Value,
    pub(super) canonical: PathBuf,
}

/// 원본 `readBoundedFileBytes(…, "Crystal index", {allowMissing})`.
fn read_index_bytes(path: &Path) -> Res<Option<Vec<u8>>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(fail(2, "failed to read Crystal index")),
    };
    if meta.file_type().is_symlink() {
        return Err(fail(2, "Crystal index must not be a symlink"));
    }
    if !meta.is_file() {
        return Err(fail(2, "Crystal index is not a regular file"));
    }
    if meta.len() > INDEX_RECOVERY_BYTES {
        return Err(fail(2, "Crystal index exceeds the bounded read limit"));
    }
    fs::read(path).map(Some).map_err(|_| fail(2, "failed to read Crystal index"))
}

/// 원본 `serializeCrystalIndexRows`.
fn serialize_rows(rows: &[Row]) -> String {
    rows.iter().map(|r| format!("{}\n", r.value)).collect()
}

/// 원본 `compactCrystalIndexRows`: 경로별 최신 줄만 남기고, 그래도 크면 보호되지 않은 앞줄부터 지운다.
fn compact_rows(rows: Vec<Row>, protected: &[PathBuf]) -> Res<Vec<Row>> {
    let mut retained: Vec<Row> = Vec::new();
    for row in rows {
        retained.retain(|r| r.canonical != row.canonical);
        retained.push(row);
    }
    while serialize_rows(&retained).len() > MAX_INDEX_BYTES {
        let Some(i) = retained.iter().position(|r| !protected.contains(&r.canonical)) else {
            return Err(fail(2, "Crystal index live publication set exceeds its bound"));
        };
        retained.remove(i);
    }
    Ok(retained)
}

fn ledger_audit(store: &Store, path: &Path, verb: &str) {
    let id = uuid::Uuid::new_v4().to_string();
    store.audit_line(AuditLine { skill: Some(SKILL), category: "ledger", verb, owner: "gjc-runtime", mutation_id: &id, extra: Map::new(), forced: false, paths: &[path.to_path_buf()] });
}

pub(super) fn write_text_atomic(path: &Path, text: &str) -> Res<()> {
    let io = |e: std::io::Error| fail(1, e.to_string());
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(io)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
    fs::write(&tmp, text).map_err(io)?;
    fs::rename(&tmp, path).map_err(io)
}

/// 원본 `readCrystalIndexCatalog`: 줄마다 모양을 검사하고, 1 MB를 넘으면 지금 명세 경로를 지키며 줄여 다시 쓴다.
pub(super) fn read_catalog(store: &Store, specs_root: &Path, index: &Path) -> Res<Vec<Row>> {
    let Some(bytes) = read_index_bytes(index)? else { return Ok(Vec::new()) };
    let text = String::from_utf8(bytes).map_err(|_| fail(2, "Crystal index is not valid UTF-8"))?;
    let versioned = Regex::new(r"-v[0-9]+\.md$").expect("정규식");
    let mut rows: Vec<Row> = Vec::new();
    for line in text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)) {
        if line.trim().is_empty() {
            continue;
        }
        let parsed = di_stage::parse_js_json(line).map_err(|_| fail(2, "Crystal index contains malformed JSON"))?;
        let malformed = || fail(2, "Crystal index contains a malformed row");
        let o = parsed.as_object().ok_or_else(malformed)?;
        let text_of = |k: &str| o.get(k).and_then(Value::as_str);
        let (Some(slug), Some(row_path), Some(created_at)) = (text_of("slug"), text_of("path"), text_of("created_at")) else { return Err(malformed()) };
        if slug.trim().is_empty() || text_of("stage") != Some("final") || created_at.trim().is_empty() || !is_hex64(o.get("sha256")) {
            return Err(malformed());
        }
        assert_safe_component(slug, "Crystal index slug").map_err(|_| fail(2, "Crystal index contains an unsafe slug"))?;
        let canonical = canonical_publication_path(specs_root, Path::new(row_path), &store.cwd)?;
        let sha = text_of("sha256").unwrap_or_default();
        let base = canonical.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if rows.iter().rev().find(|r| r.canonical == canonical).is_some_and(|prev| prev.value["sha256"].as_str() != Some(sha)) && versioned.is_match(&base) {
            return Err(fail(2, "Crystal index contains conflicting rows"));
        }
        let value = json!({"slug": slug.trim(), "stage": "final", "path": row_path, "created_at": created_at, "sha256": sha});
        rows.push(Row { value, canonical });
    }
    if text.len() > MAX_INDEX_BYTES {
        let mut protected = Vec::new();
        if let Existing::Valid(state) = read_existing(&store.mode_path(SKILL))
            && let Some(spec) = state.get("spec_path").and_then(Value::as_str)
        {
            let spec = Path::new(spec);
            protected.push(canonical_publication_path(specs_root, spec, &store.cwd).unwrap_or_else(|_| normalize(&store.cwd.join(spec))));
        }
        let compacted = compact_rows(rows, &protected)?;
        write_text_atomic(index, &serialize_rows(&compacted))?;
        ledger_audit(store, index, "write");
        return Ok(compacted);
    }
    Ok(rows)
}

/// 원본 `appendCrystalIndexRow`(`protected`: 줄일 때 지킬 명세 경로).
pub(super) fn append_index_row(store: &Store, specs_root: &Path, index: &Path, row: Value, protected: &[PathBuf]) -> Res<()> {
    let _lock = super::state_lock::hold(index)?;
    let catalog = read_catalog(store, specs_root, index)?;
    let canonical = canonical_publication_path(specs_root, Path::new(row["path"].as_str().unwrap_or("")), &store.cwd)?;
    let line = format!("{row}\n");
    let current = fs::metadata(index).map(|m| m.len() as usize).unwrap_or(0);
    if current + line.len() <= MAX_INDEX_BYTES {
        use std::io::Write;
        let io = |e: std::io::Error| fail(1, e.to_string());
        if let Some(dir) = index.parent() {
            fs::create_dir_all(dir).map_err(io)?;
        }
        let mut f = fs::OpenOptions::new().create(true).append(true).open(index).map_err(io)?;
        f.write_all(line.as_bytes()).map_err(io)?;
        ledger_audit(store, index, "append");
        return Ok(());
    }
    let mut protected: Vec<PathBuf> = protected.iter().map(|p| canonical_publication_path(specs_root, p, &store.cwd).unwrap_or_else(|_| normalize(&store.cwd.join(p)))).collect();
    protected.push(canonical.clone());
    let mut all = catalog;
    all.push(Row { value: row, canonical });
    let compacted = compact_rows(all, &protected)?;
    write_text_atomic(index, &serialize_rows(&compacted))?;
    ledger_audit(store, index, "write");
    Ok(())
}

// ───────────────────────────── 게시 ─────────────────────────────

struct Persisted {
    path: PathBuf,
    sha256: String,
    created_at: String,
    state_path: PathBuf,
}

/// 원본 `persistDeepInterviewSpecUnlocked`.
fn persist(store: &Store, r: &Resolved) -> Res<Persisted> {
    di_stage::assert_text_limit(&json!(r.spec), MAX_SPEC_LENGTH, "structured deep-interview response").map_err(|e| fail(1, e))?;
    let state_path = store.mode_path(SKILL);
    let existing = match read_existing(&state_path) {
        Existing::Corrupt(e) if !r.force => {
            return Err(fail(2, format!("existing deep-interview state is corrupt or tampered ({e}); use --force to overwrite {}", display(&state_path))));
        }
        Existing::Valid(m) => {
            super::di_seed::assert_no_future(&m, "spec publication state")?;
            m
        }
        _ => Map::new(),
    };
    if existing.get("state").and_then(Value::as_object).is_some_and(|s| s.contains_key("crystal")) {
        return Err(fail(2, "direct spec write is unavailable while canonical Crystal state exists"));
    }
    let content = if r.spec.ends_with('\n') { r.spec.clone() } else { format!("{}\n", r.spec) };
    let normalized = di_stage::normalize(&existing);
    let empty = Map::new();
    let review = locked_intent_review(normalized.get("state").and_then(Value::as_object).unwrap_or(&empty), &content)?;
    let specs_root = store.state_dir().parent().unwrap_or(&store.cwd).join("specs");
    let spec_path = specs_root.join(format!("deep-interview-{}.md", r.slug));
    write_text_atomic(&spec_path, &content)?;
    let id = uuid::Uuid::new_v4().to_string();
    store.audit_line(AuditLine { skill: Some(SKILL), category: "artifact", verb: "write", owner: "gjc-runtime", mutation_id: &id, extra: Map::new(), forced: false, paths: std::slice::from_ref(&spec_path) });
    let sha256 = sha256_hex(content.as_bytes());
    let created_at = now_iso();
    let row = json!({"slug": r.slug, "stage": "final", "path": display(&spec_path), "created_at": created_at, "sha256": sha256});
    append_index_row(store, &specs_root, &specs_root.join("deep-interview-index.jsonl"), row, &[])?;
    let mut merged = existing;
    for (k, v) in [
        ("active", json!(true)),
        ("current_phase", json!("handoff")),
        ("skill", json!(SKILL)),
        ("version", json!(2)),
        ("spec_slug", json!(r.slug)),
        ("spec_path", json!(display(&spec_path))),
        ("spec_sha256", json!(sha256)),
        ("spec_stage", json!("final")),
        ("spec_persisted_at", json!(created_at)),
        ("updated_at", json!(created_at)),
    ] {
        merged.insert(k.into(), v);
    }
    let mut payload = di_stage::normalize(&merged);
    if let Some(review) = review
        && let Some(state) = payload.get_mut("state").and_then(Value::as_object_mut)
    {
        state.insert("intent_review".into(), review);
    }
    payload.insert("session_id".into(), json!(r.session_id));
    ralplan_write::note_invalid_transition(store, SKILL, &payload);
    let mutation_id = format!("{SKILL}:{created_at}");
    let spec = ReceiptSpec { owner: "gjc-runtime", command: "gjc deep-interview persist-spec-state", mutation_id: &mutation_id, now: &created_at, forced: None };
    store.write_mode(SKILL, payload.clone(), &spec).map_err(|e| fail(1, e))?;
    store.audit(Some(SKILL), "write", "gjc-runtime", r.force, std::slice::from_ref(&state_path));
    super::di_seed::touch_activity(store, &state_path);
    let mut hud_source = payload;
    hud_source.insert("spec_status".into(), json!("persisted"));
    super::di_seed::sync_hud(store, &hud_source, "handoff");
    Ok(Persisted { path: spec_path, sha256, created_at, state_path })
}

/// 원본 `handleSpecWrite`.
fn handle(args: &[String], cwd: &Path, invocation_cwd: &Path, env_session: Option<&str>) -> Res<String> {
    let r = resolve_args(args, invocation_cwd, env_session)?;
    let store = Store::new(cwd, &r.session_id);
    let p = {
        let _lock = super::state_lock::hold(&store.mode_path(SKILL))?;
        persist(&store, &r)?
    };
    let mut summary = Map::new();
    for (k, v) in [
        ("skill", json!(SKILL)),
        ("stage", json!("final")),
        ("slug", json!(r.slug)),
        ("path", json!(display(&p.path))),
        ("sha256", json!(p.sha256)),
        ("spec_path", json!(display(&p.path))),
        ("sha", json!(p.sha256)),
        ("created_at", json!(p.created_at)),
        ("state_path", json!(display(&p.state_path))),
    ] {
        summary.insert(k.into(), v);
    }
    let mut handoff_line = None;
    if r.handoff {
        let ralplan_args: Vec<String> = ["--deliberate", "--json", "--session-id", r.session_id.as_str(), display(&p.path).as_str()].iter().map(|s| s.to_string()).collect();
        let seeded = ralplan::run(&ralplan_args, cwd, Some(&r.session_id));
        if seeded.code != 0 {
            let message = seeded.stderr.trim();
            return Err(fail(seeded.code, if message.is_empty() { "failed to seed ralplan" } else { message }));
        }
        let handoff_args: Vec<String> = ["handoff", "--mode", SKILL, "--to", "ralplan", "--json", "--session-id", r.session_id.as_str()].iter().map(|s| s.to_string()).collect();
        let handed = super::run_cli(&handoff_args, cwd, &r.session_id);
        if handed.code != 0 {
            let message = handed.stderr.trim();
            return Err(fail(handed.code, if message.is_empty() { "failed to hand off deep-interview to ralplan" } else { message }));
        }
        let payload: Value = serde_json::from_str(&seeded.stdout).unwrap_or(Value::Null);
        let text = |k: &str| payload.get(k).and_then(Value::as_str).map(str::to_string);
        let (state_path, run_id) = (text("state_path"), text("run_id"));
        handoff_line = Some(format!("handoff=ralplan run_id={} state_path={}", run_id.as_deref().unwrap_or(""), state_path.as_deref().unwrap_or("")));
        let mut h = Map::new();
        h.insert("to".into(), json!("ralplan"));
        h.insert("mode".into(), json!("deliberate"));
        if let Some(s) = state_path {
            h.insert("state_path".into(), json!(s));
        }
        if let Some(id) = run_id {
            h.insert("run_id".into(), json!(id));
        }
        summary.insert("handoff".into(), Value::Object(h));
    }
    if r.json {
        return Ok(format!("{}\n", Value::Object(summary)));
    }
    // 원본은 빈 줄을 걸러 낸 뒤 이어 붙여 끝 줄바꿈이 없다.
    let mut lines = vec![format!("deep-interview spec_path={}", display(&p.path)), format!("sha={}", p.sha256), format!("state_path={}", display(&p.state_path))];
    lines.extend(handoff_line);
    Ok(lines.join("\n"))
}

/// `gjcn deep-interview --write --spec <글|파일> [--slug S] [--session-id ID] [--deliberate|--handoff ralplan] [--json] [--force]`.
pub fn run(args: &[String], cwd: &Path, env_session: Option<&str>) -> CliOutcome {
    let root = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    match handle(args, &root, cwd, env_session) {
        Ok(stdout) => CliOutcome::ok(stdout),
        Err(f) => CliOutcome::fail_with(f.code, f.message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn 의도_id는_겹치지_않게_정렬된다() {
        assert_eq!(intent_ids("artifact:b surface:a artifact:b constraint:x-1/y"), vec!["artifact:b", "constraint:x-1/y", "surface:a"]);
    }

    #[test]
    fn 씨앗_뒤_명세는_의도_계약이_없으면_막힌다() {
        let t = tempfile::tempdir().unwrap();
        let cwd = fs::canonicalize(t.path()).unwrap();
        assert_eq!(super::super::di_seed::run(&argv(&["아이디어"]), &cwd, Some("s1")).code, 0);
        let out = run(&argv(&["--write", "--spec", "# 명세"]), &cwd, Some("s1"));
        assert_eq!((out.code, out.stderr.as_str()), (2, "deep-interview locked intent blocks spec persistence: missing Round 0 intent contract"));
    }

    #[test]
    fn 명세_게시는_파일_색인_상태를_적고_ralplan으로_넘긴다() {
        let t = tempfile::tempdir().unwrap();
        let cwd = fs::canonicalize(t.path()).unwrap();
        let out = run(&argv(&["--write", "--spec", "# 명세", "--slug", "s", "--deliberate", "--json"]), &cwd, Some("s1"));
        assert_eq!(out.code, 0, "{}", out.stderr);
        let v: Value = serde_json::from_str(&out.stdout).unwrap();
        let path = PathBuf::from(v["path"].as_str().unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), "# 명세\n");
        assert_eq!(v["handoff"]["run_id"], "s1");
        let index = fs::read_to_string(path.parent().unwrap().join("deep-interview-index.jsonl")).unwrap();
        assert_eq!(index.lines().count(), 1);
        let store = Store::new(&cwd, "s1");
        let state = store.read_mode(SKILL).unwrap();
        assert_eq!(state["spec_slug"], "s");
        assert_eq!(state["state"]["rounds"], json!([]));
        // 텍스트 출력은 끝 줄바꿈이 없다.
        let again = run(&argv(&["--write", "--spec", "# 둘", "--slug", "s"]), &cwd, Some("s1"));
        assert_eq!(again.code, 0, "{}", again.stderr);
        assert!(!again.stdout.ends_with('\n') && again.stdout.starts_with("deep-interview spec_path="));
    }
}

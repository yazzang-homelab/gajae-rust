//! `gjcn state`의 보수 동사 `gc`·`prune`·`migrate`·`doctor`(원본 `state-runtime.ts` 5613~5925줄·667~900줄, `state-migrations.ts`, `workflow-manifest.ts` 보존 정책).

use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::{Map, Value, json};

use super::{AuditLine, CliOutcome, Parsed, ReceiptSpec, SKILLS, Store, content_hash, is_plain, manifest, now_iso, pretty, write_json};

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

// ───────────────────────────── 정렬(`String.prototype.localeCompare`) ─────────────────────────────

/// ICU 정렬의 근사: 구두점 < 숫자 < 글자, 글자는 대소문자를 무시해 비교하고 같으면 소문자가 먼저.
fn char_rank(c: char) -> (u8, u32) {
    const PUNCT: &str = " _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";
    if let Some(i) = PUNCT.chars().position(|p| p == c) {
        return (0, i as u32);
    }
    if c.is_ascii_digit() {
        return (1, c as u32);
    }
    (2, c.to_lowercase().next().unwrap_or(c) as u32)
}

pub(super) fn locale_cmp(a: &str, b: &str) -> Ordering {
    let primary = a.chars().map(char_rank).cmp(b.chars().map(char_rank));
    primary.then_with(|| {
        // 같은 글자면 소문자가 대문자보다 앞.
        a.chars().zip(b.chars()).find(|(x, y)| x != y).map_or(Ordering::Equal, |(x, y)| y.is_uppercase().cmp(&x.is_uppercase()).reverse())
    })
}

fn mtime_ms(path: &Path) -> Option<i64> {
    let m = fs::metadata(path).ok()?.modified().ok()?;
    Some(m.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64))
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// `fs.rename` 뒤 `fs.rm`: 지운 경우만 참(`atomicRemove`).
fn atomic_remove(path: &Path) -> bool {
    let tmp = PathBuf::from(format!("{}.tmp.{}.{}.{}", path.display(), std::process::id(), now_ms(), uuid::Uuid::new_v4()));
    if fs::rename(path, &tmp).is_err() {
        return false;
    }
    let _ = fs::remove_file(&tmp);
    true
}

/// 지운 파일이 있으면 감사 기록 한 줄(`hardPrune`).
fn audit_removed(store: &Store, skill: &str, verb: &str, removed: &[PathBuf]) {
    if removed.is_empty() {
        return;
    }
    let id = uuid::Uuid::new_v4().to_string();
    store.audit_line(AuditLine { skill: Some(skill), category: "prune", verb, owner: "gjc-state-cli", mutation_id: &id, extra: Map::new(), forced: false, paths: removed });
}

// ───────────────────────────── gc ─────────────────────────────

/// 범주별 보존 정책(`workflow-manifest.ts`의 `*_RETENTION`을 스킬들에 걸쳐 합친 것). 값은 최대 보존 일수.
fn retention_days(skills: &[&str], category: &str) -> Option<i64> {
    // 모든 스킬: prune/delete 30일, force 90일. 로그·보고서는 autoresearch만 30일. 나머지 범주는 보존 기간이 없다.
    match category {
        "prune/delete" => Some(30),
        "force" => Some(90),
        "log" | "report" if skills.contains(&"autoresearch") => Some(30),
        _ => None,
    }
}

/// 상태 폴더 기준 상대 경로의 보존 범주(`categoryForStateRelativePath`).
fn category_for(rel: &str) -> Option<&'static str> {
    let has = |dir: &str| rel.starts_with(&format!("{dir}/")) || rel.contains(&format!("/{dir}/"));
    if rel == "audit.jsonl" || rel == "skill-active-state.json" || rel.ends_with("/skill-active-state.json") || has("active") {
        return None;
    }
    if !rel.contains('/') && rel.ends_with("-state.json") {
        return None;
    }
    if has("artifacts") {
        return Some("artifact");
    }
    if has("logs") || rel.ends_with(".log") || rel.ends_with(".jsonl") {
        return Some("log");
    }
    if has("reports") {
        return Some("report");
    }
    if has("ledgers") {
        return Some("ledger");
    }
    if has("agents") {
        return Some("agents");
    }
    if has("force") {
        return Some("force");
    }
    if has("prune") || has("delete") || has("transactions") {
        return Some("prune/delete");
    }
    None
}

struct Candidate {
    path: PathBuf,
    rel: String,
    category: &'static str,
    mtime: i64,
}

fn visit(root: &Path, dir: &Path, skills: &[&str], out: &mut Vec<Candidate>) {
    let Ok(read) = fs::read_dir(dir) else { return };
    for entry in read.filter_map(Result::ok) {
        let path = entry.path();
        let Ok(meta) = fs::metadata(&path) else { continue };
        if meta.is_dir() {
            visit(root, &path, skills, out);
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let rel = path.strip_prefix(root).map(|r| r.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/")).unwrap_or_default();
        let Some(category) = category_for(&rel) else { continue };
        if retention_days(skills, category).is_none() {
            continue;
        }
        let mtime = mtime_ms(&path).unwrap_or(0);
        out.push(Candidate { path, rel, category, mtime });
    }
}

/// 보존 기간이 지난 후보(`selectRetentionEligible`), 상대 경로순.
fn eligible(cands: Vec<Candidate>, skills: &[&str]) -> Vec<Candidate> {
    let now = now_ms();
    let mut out: Vec<Candidate> = cands.into_iter().filter(|c| retention_days(skills, c.category).is_some_and(|d| now - c.mtime >= d * DAY_MS)).collect();
    out.sort_by(|a, b| locale_cmp(&a.rel, &b.rel));
    out
}

/// `--skill`·`--mode`·위치 인자 가운데 첫 값(비어 있지 않은 것).
fn raw_skill(p: &Parsed, positional: Option<&str>) -> Option<String> {
    [p.value("--skill"), p.value("--mode"), positional].into_iter().flatten().map(str::trim).find(|s| !s.is_empty()).map(str::to_string)
}

pub(super) fn gc(store: &Store, p: &Parsed, positional: Option<&str>) -> CliOutcome {
    let raw = raw_skill(p, positional).unwrap_or_else(|| "all".to_string());
    if raw != "all" && !SKILLS.contains(&raw.as_str()) {
        return CliOutcome::fail(super::unknown_mode(&raw));
    }
    let skills: Vec<&str> = if raw == "all" { SKILLS.to_vec() } else { vec![SKILLS.iter().find(|s| **s == raw).copied().unwrap_or("")] };
    let root = store.state_dir();
    let mut cands = Vec::new();
    visit(&root, &root, &skills, &mut cands);
    let eligible = eligible(cands, &skills);
    let mut counts = Map::new();
    for c in &eligible {
        let n = counts.get(c.category).and_then(Value::as_u64).unwrap_or(0) + 1;
        counts.insert(c.category.to_string(), json!(n));
    }
    let dry_run = p.flag("--dry-run");
    let mut pruned: Vec<PathBuf> = Vec::new();
    if !dry_run {
        for c in &eligible {
            if fs::metadata(&c.path).is_ok() && atomic_remove(&c.path) {
                pruned.push(c.path.clone());
            }
        }
        audit_removed(store, &raw, "gc", &pruned);
    }
    let rel = |p: &PathBuf| p.strip_prefix(&root).map(|r| r.to_string_lossy().into_owned()).unwrap_or_default();
    CliOutcome::ok(pretty(&json!({"skill": raw, "dry_run": dry_run, "eligible": eligible.iter().map(|c| c.rel.clone()).collect::<Vec<_>>(), "pruned": pruned.iter().map(rel).collect::<Vec<_>>(), "counts": counts})))
}

// ───────────────────────────── prune ─────────────────────────────

/// `--older-than`: 0 이상의 정수(`parseNonNegativeIntegerFlag`).
fn older_than(p: &Parsed) -> Result<Option<i64>, String> {
    let Some(v) = p.value("--older-than") else { return Ok(None) };
    let n: f64 = if v.trim().is_empty() { 0.0 } else { v.trim().parse().map_err(|_| "gjc state --older-than requires a non-negative integer value".to_string())? };
    if !n.is_finite() || n.fract() != 0.0 || n < 0.0 {
        return Err("gjc state --older-than requires a non-negative integer value".into());
    }
    Ok(Some(n as i64))
}

/// 파일 값의 상태 문자열: 최상위 `status`, 없으면 `receipt.status`(`statusFromFile`).
fn status_of(v: &Value) -> Option<String> {
    if !is_plain(v) {
        return None;
    }
    v.get("status").and_then(Value::as_str).or_else(|| v.pointer("/receipt/status").and_then(Value::as_str)).map(str::to_string)
}

pub(super) fn prune(store: &Store, p: &Parsed, skill: &str) -> CliOutcome {
    let older = match older_than(p) {
        Ok(o) => o,
        Err(e) => return CliOutcome::fail(e),
    };
    let status = p.value("--status").map(str::trim).filter(|s| !s.is_empty());
    let path = store.mode_path(skill);
    let hard = p.flag("--hard");
    let Some(mtime) = mtime_ms(&path) else {
        let key = if hard { "pruned" } else { "soft_deleted" };
        return CliOutcome::ok(pretty(&json!({"skill": skill, "hard": hard, key: []})));
    };
    if older.is_some_and(|d| now_ms() - mtime < d * DAY_MS) {
        let key = if hard { "pruned" } else { "soft_deleted" };
        return CliOutcome::ok(pretty(&json!({"skill": skill, "hard": hard, key: []})));
    }
    let raw = fs::read_to_string(&path).map_err(|e| e.to_string());
    let parsed: Result<Value, String> = raw.and_then(|r| serde_json::from_str(&r).map_err(|e| e.to_string()));
    if let Some(want) = status {
        match &parsed {
            Ok(v) if status_of(v).as_deref() == Some(want) => {}
            Ok(_) => {
                let key = if hard { "pruned" } else { "soft_deleted" };
                return CliOutcome::ok(pretty(&json!({"skill": skill, "hard": hard, key: []})));
            }
            Err(e) => return CliOutcome::fail_with(1, e.clone()),
        }
    }
    if hard {
        let removed = if atomic_remove(&path) { vec![path] } else { Vec::new() };
        audit_removed(store, skill, "hard-prune", &removed);
        return CliOutcome::ok(pretty(&json!({"skill": skill, "hard": true, "pruned": removed.iter().map(|p| Store::display(p)).collect::<Vec<_>>()})));
    }
    // 무덤 표지를 달아 그대로 둔다(`softDelete`): 받은 영수증은 건드리지 않는다.
    let mut value = match parsed {
        Ok(Value::Object(m)) => m,
        Ok(_) => Map::new(),
        Err(e) => return CliOutcome::fail_with(1, e),
    };
    value.insert("archived".into(), json!(true));
    value.insert("active".into(), json!(false));
    value.insert("tombstone".into(), json!({"skill": skill, "reason": "gjc state prune", "status": status, "older_than_days": older, "archived_at": now_iso()}));
    if let Err(e) = write_json(&path, &Value::Object(value)) {
        return CliOutcome::fail_with(1, e.to_string());
    }
    let id = uuid::Uuid::new_v4().to_string();
    store.audit_line(AuditLine { skill: Some(skill), category: "prune", verb: "soft-delete", owner: "gjc-state-cli", mutation_id: &id, extra: Map::new(), forced: false, paths: std::slice::from_ref(&path) });
    CliOutcome::ok(pretty(&json!({"skill": skill, "hard": false, "soft_deleted": [Store::display(&path)]})))
}

// ───────────────────────────── 무결성(`state-writer.ts` 체크섬) ─────────────────────────────

/// 파일에 적힌 `receipt.content_sha256.value`와 다시 계산한 값: 다르면 `(적힌 값, 계산한 값)`. 읽지 못하거나 해시가 없으면 `None`.
pub(super) fn integrity_mismatch(path: &Path) -> Option<(String, String)> {
    let v: Value = serde_json::from_str(&fs::read_to_string(path).ok()?).ok()?;
    let expected = v.pointer("/receipt/content_sha256/value").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    if !v.get("receipt").is_some_and(is_plain) || !v.pointer("/receipt/content_sha256").is_some_and(is_plain) {
        return None;
    }
    let actual = content_hash(&v);
    (actual != expected).then(|| (expected.to_string(), actual))
}

/// 어긋남을 감사 기록에 남기고 경고 문구를 돌려준다(`warnAndAuditOutOfBandIfNeeded`).
pub(super) fn warn_out_of_band(store: &Store, skill: &str, path: &Path, forced: bool) -> Option<String> {
    let (expected, actual) = integrity_mismatch(path)?;
    let message = format!("WARNING: workflow mode-state out-of-band edit detected for {skill}: {} expected sha256 {expected} but found {actual}", path.display());
    let now = now_iso();
    let mut line = Map::new();
    line.insert("ts".into(), json!(now));
    line.insert("skill".into(), json!(skill));
    line.insert("category".into(), json!("state"));
    line.insert("verb".into(), json!("out_of_band_detected"));
    line.insert("owner".into(), json!("gjc-state-cli"));
    line.insert("mutation_id".into(), json!(format!("{skill}:out-of-band:{now}")));
    line.insert("forced".into(), json!(forced));
    line.insert("paths".into(), json!([Store::display(path)]));
    line.insert("expected_sha256".into(), json!(expected));
    line.insert("actual_sha256".into(), json!(actual));
    store.append_audit(&Value::Object(line));
    Some(message)
}

// ───────────────────────────── migrate ─────────────────────────────

/// 원본 `normalizePhase`: 옛 `planning`은 초기 단계로, 모르는 단계는 초기 단계로.
pub(super) fn normalize_phase(skill: &str, value: &str) -> String {
    let m = manifest(skill);
    let initial = m.map_or("", |m| m.initial);
    let phase = if value.trim() == "planning" { initial } else { value.trim() };
    if m.is_some_and(|m| m.states.contains(&phase)) { phase.to_string() } else { initial.to_string() }
}

/// 원본 `migrateWorkflowState`: 미래 판은 거절하고, v1은 v2로 올린다(심화 면접은 옮겨진 권한도 거둔다).
pub(super) fn migrate_workflow_state(raw: Map<String, Value>, skill: &str) -> Result<Map<String, Value>, String> {
    let version = match raw.get("version") {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(1.0),
        _ => 1.0,
    };
    if version > 2.0 {
        return Err(format!("workflow state for {skill} has unsupported future version {}; refusing downgrade", super::ralplan_write::js_number(version)));
    }
    if version >= 2.0 {
        return Ok(raw);
    }
    let mut s = raw;
    // 원본 MIGRATIONS에는 1 → 2만 있다. 다른 옛 판은 그대로 둔다.
    if version == 1.0 {
        s.insert("version".into(), json!(2));
        s.insert("skill".into(), json!(skill));
        let source = match s.get("current_phase") {
            Some(Value::String(p)) => p.clone(),
            _ => s.get("phase").and_then(Value::as_str).unwrap_or("").to_string(),
        };
        let phase = normalize_phase(skill, &source);
        s.insert("current_phase".into(), json!(phase));
        if s.get("phase").is_some_and(Value::is_string) {
            s.insert("phase".into(), json!(phase));
        }
    }
    Ok(if skill == "deep-interview" { revoke_deep_interview(s) } else { s })
}

/// 심화 면접의 옮겨진 승인·결정화 증거를 거둔다(`revokeMigratedDeepInterviewAuthority`).
fn revoke_deep_interview(mut state: Map<String, Value>) -> Map<String, Value> {
    if let Some(Value::Object(inner)) = state.get_mut("state") {
        inner.shift_remove("crystal");
        inner.shift_remove("execution_approval_receipt");
        inner.insert("execution_approval".into(), json!("not-approved"));
    }
    for k in ["spec_path", "spec_sha256", "spec_slug", "spec_stage"] {
        state.shift_remove(k);
    }
    state.insert("current_phase".into(), json!("interviewing"));
    if state.contains_key("phase") {
        state.insert("phase".into(), json!("interviewing"));
    }
    state
}

/// 영수증의 필수 필드를 채운다(`receiptWithRequiredFields`).
fn receipt_with_required(raw: Option<&Value>, skill: &str) -> Value {
    let mut r = raw.and_then(Value::as_object).cloned().unwrap_or_default();
    r.insert("version".into(), json!(1));
    r.insert("skill".into(), json!(skill));
    if !matches!(r.get("owner").and_then(Value::as_str), Some("gjc-state-cli" | "gjc-runtime" | "gjc-hook")) {
        r.insert("owner".into(), json!("gjc-state-cli"));
    }
    if !matches!(r.get("status").and_then(Value::as_str), Some("fresh" | "stale")) {
        r.insert("status".into(), json!("stale"));
    }
    for f in ["command", "state_path", "storage_path", "mutated_at", "fresh_until", "mutation_id"] {
        if !r.get(f).is_some_and(Value::is_string) {
            r.insert(f.into(), json!(""));
        }
    }
    Value::Object(r)
}

/// 오래된 형식을 현재로 옮긴다(`normalizeLegacyState`). 키 순서까지 같아야 "바뀌지 않음"으로 본다.
pub(super) fn normalize_legacy(raw: &Map<String, Value>, skill: &str) -> Map<String, Value> {
    let mut s = raw.clone();
    s.insert("skill".into(), json!(skill));
    if !s.get("version").is_some_and(Value::is_number) {
        s.insert("version".into(), json!(1));
    }
    if !s.get("active").is_some_and(Value::is_boolean) {
        s.insert("active".into(), json!(true));
    }
    if !s.get("updated_at").is_some_and(Value::is_string) {
        s.insert("updated_at".into(), json!(now_iso()));
    }
    let receipt = receipt_with_required(s.get("receipt"), skill);
    s.insert("receipt".into(), receipt);
    let from = s.get("version").and_then(Value::as_f64).unwrap_or(1.0);
    if from >= 2.0 {
        return s;
    }
    // v1 → v2
    s.insert("version".into(), json!(2));
    s.insert("skill".into(), json!(skill));
    let source = s.get("current_phase").and_then(Value::as_str).or_else(|| s.get("phase").and_then(Value::as_str)).unwrap_or("").to_string();
    let phase = normalize_phase(skill, &source);
    s.insert("current_phase".into(), json!(phase));
    if s.get("phase").is_some_and(Value::is_string) {
        s.insert("phase".into(), json!(phase));
    }
    if skill == "deep-interview" { revoke_deep_interview(s) } else { s }
}

pub(super) fn migrate(store: &Store, skill: &str, forced: bool) -> CliOutcome {
    let path = store.mode_path(skill);
    let warning = warn_out_of_band(store, skill, &path, forced);
    if let (Some(w), false) = (&warning, forced) {
        return CliOutcome::fail(format!("{w}; use --force to migrate tampered mode-state"));
    }
    let raw_text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return CliOutcome::fail_with(1, format!("ENOENT: no such file or directory, open '{}'", path.display())),
        Err(e) => return CliOutcome::fail_with(1, e.to_string()),
    };
    let raw: Value = match serde_json::from_str(&raw_text) {
        Ok(v) => v,
        Err(e) => return CliOutcome::fail_with(1, e.to_string()),
    };
    let Value::Object(raw) = raw else { return CliOutcome::fail_with(1, format!("Workflow state file must contain a JSON object: {}", path.display())) };
    if let Some(v) = raw.get("version").and_then(Value::as_f64).filter(|v| *v > 2.0) {
        return CliOutcome::fail(format!("migration of {skill} for {skill} has unsupported future version {v}; refusing downgrade"));
    }
    let mut state = normalize_legacy(&raw, skill);
    let changed = serde_json::to_string(&Value::Object(raw.clone())).ok() != serde_json::to_string(&Value::Object(state.clone())).ok();
    let mut migrated = false;
    if changed {
        let current = raw.get("state_revision").and_then(Value::as_u64).unwrap_or(0);
        state.shift_remove("state_revision");
        state.insert("state_revision".into(), json!(current + 1));
        let now = now_iso();
        let spec = ReceiptSpec { owner: "gjc-state-cli", command: &format!("gjc state {skill} migrate"), mutation_id: &format!("{skill}:{now}"), now: &now, forced: None };
        if let Err(e) = store.write_mode(skill, state, &spec) {
            return CliOutcome::fail_with(1, e);
        }
        let id = uuid::Uuid::new_v4().to_string();
        store.audit_line(AuditLine { skill: Some(skill), category: "state", verb: "migrate", owner: "gjc-state-cli", mutation_id: &id, extra: Map::new(), forced: false, paths: std::slice::from_ref(&path) });
        migrated = true;
    }
    let out = pretty(&json!({"skill": skill, "migrated": migrated, "path": Store::display(&path), "integrity_mismatch": warning.is_some()}));
    CliOutcome { code: 0, stdout: out, stderr: warning.unwrap_or_default() }
}

// ───────────────────────────── doctor ─────────────────────────────

const KINDS: [&str; 4] = ["orphan_journal", "checksum_mismatch", "schema_violation", "stale_active_state"];

struct Problem {
    kind: &'static str,
    skill: Option<String>,
    path: String,
    message: String,
    fix: String,
}

impl Problem {
    fn new(kind: &'static str, path: &Path, message: impl Into<String>, fix: impl Into<String>, skill: Option<&str>) -> Problem {
        Problem { kind, skill: skill.map(str::to_string), path: Store::display(path), message: message.into(), fix: fix.into() }
    }
    fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("type".into(), json!(self.kind));
        if let Some(s) = &self.skill {
            m.insert("skill".into(), json!(s));
        }
        m.insert("path".into(), json!(self.path));
        m.insert("message".into(), json!(self.message));
        m.insert("fixCommand".into(), json!(self.fix));
        Value::Object(m)
    }
}

/// 원본 `readRawJson`: 없으면 `None`, 있으면 값 또는 오류 문구.
fn read_raw(path: &Path) -> Option<Result<Value, String>> {
    let text = fs::read_to_string(path).ok()?;
    Some(serde_json::from_str(&text).map_err(|_| parse_error_text(&text)))
}

/// Bun `JSON.parse` 오류 문구의 근사: 끝에서 끊기면 `Unexpected EOF`, 여는 괄호는 닫는 괄호 기대, 그 밖은 첫 낱말.
fn parse_error_text(text: &str) -> String {
    let t = text.trim_start();
    let msg = if t.is_empty() {
        "Unexpected EOF".to_string()
    } else if t.starts_with('{') {
        "Expected '}'".to_string()
    } else if t.starts_with('[') {
        "Expected ']'".to_string()
    } else {
        let word: String = t.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
        if word.is_empty() { format!("Unexpected character \"{}\"", t.chars().next().unwrap_or(' ')) } else { format!("Unexpected identifier \"{word}\"") }
    };
    format!("JSON Parse error: {msg}")
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Array(_) => "array",
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Object(_) => "object",
    }
}

/// 원본 `validateWorkflowStateEnvelope`: 어긋나면 오류 문구.
fn validate_envelope(skill: &str, state: &Value) -> Option<String> {
    let Value::Object(m) = state else { return Some(format!("state for {skill} must be a JSON object, got {}", type_name(state))) };
    if m.get("skill").is_some_and(|v| v.as_str() != Some(skill)) {
        return Some(format!("state skill must match selected mode {skill}"));
    }
    for (key, ok) in [("active", Value::is_boolean as fn(&Value) -> bool), ("current_phase", Value::is_string), ("version", Value::is_number), ("updated_at", Value::is_string)] {
        if let Some(v) = m.get(key).filter(|v| !ok(v)) {
            return Some(format!("state.{key} must be a {} when present, got {}", match key { "active" => "boolean", "version" => "number", _ => "string" }, type_name(v)));
        }
    }
    if let Some(v) = m.get("receipt").filter(|v| !v.is_object()) {
        return Some(format!("state.receipt must be an object when present, got {}", type_name(v)));
    }
    None
}

fn active_flag(v: &Value) -> bool {
    v.is_object() && v.get("active").and_then(Value::as_bool) != Some(false)
}

fn trimmed(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

/// 모드 상태의 단계(`modeStatePhase`): 내려간 상태는 ralplan의 종결 단계만 그대로 인정한다.
fn mode_phase(v: &Value) -> Option<String> {
    let phase = trimmed(v, "current_phase")?;
    const OVERRIDES: [&str; 8] = ["final", "handoff", "complete", "completed", "failed", "cancelled", "canceled", "inactive"];
    if v.get("active").and_then(Value::as_bool) == Some(false) && !OVERRIDES.contains(&phase.as_str()) {
        return None;
    }
    Some(phase)
}

fn drift(problems: &mut Vec<Problem>, path: &Path, skill: &str, kind: &str, entry_skill: &str, entry_phase: Option<String>, state_phase: Option<String>) {
    let (Some(e), Some(s)) = (entry_phase, state_phase) else { return };
    if e != s {
        problems.push(Problem::new("stale_active_state", path, format!("{kind} for {entry_skill} phase {e} differs from canonical mode-state phase {s}"), format!("gjc state {skill} clear"), Some(skill)));
    }
}

/// `physicalPathIdentity`: 있는 가장 깊은 조상을 실경로로 풀고 나머지를 붙인다.
pub(super) fn physical(path: &Path) -> PathBuf {
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(path) };
    loop {
        if let Ok(real) = fs::canonicalize(&cur) {
            return tail.iter().rev().fold(real, |acc, t| acc.join(t));
        }
        let Some(parent) = cur.parent().map(Path::to_path_buf) else { return path.to_path_buf() };
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        cur = parent;
    }
}

fn within(recorded: &str, dir: &Path) -> bool {
    !recorded.is_empty() && physical(Path::new(recorded)).strip_prefix(physical(dir)).is_ok_and(|rel| !rel.as_os_str().is_empty())
}

fn json_files(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir).map(|r| r.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect()).unwrap_or_default();
    v.sort();
    v
}

struct Summary {
    root: PathBuf,
    skills: usize,
    files: usize,
    journals: usize,
    problems: Vec<Problem>,
}

fn collect(store: &Store, only: Option<&str>) -> Summary {
    let root = store.state_dir();
    let skills: Vec<&str> = only.map_or_else(|| SKILLS.to_vec(), |s| SKILLS.iter().filter(|k| **k == s).copied().collect());
    let (mut problems, mut files, mut journals) = (Vec::new(), 0, 0);
    let mut invalid: Vec<&str> = Vec::new();
    for skill in &skills {
        let path = store.mode_path(skill);
        let Some(raw) = read_raw(&path) else { continue };
        files += 1;
        let value = match raw {
            Err(e) => {
                problems.push(Problem::new("schema_violation", &path, format!("mode-state JSON is unreadable: {e}"), format!("gjc state {skill} migrate"), Some(skill)));
                invalid.push(skill);
                continue;
            }
            Ok(v) => v,
        };
        if let Some(e) = validate_envelope(skill, &value) {
            problems.push(Problem::new("schema_violation", &path, e, format!("gjc state {skill} migrate"), Some(skill)));
            invalid.push(skill);
        }
        if let Some((expected, actual)) = integrity_mismatch(&path) {
            problems.push(Problem::new("checksum_mismatch", &path, format!("expected sha256 {expected} but found {actual}"), format!("gjc state {skill} migrate"), Some(skill)));
            invalid.push(skill);
        }
    }
    for journal in json_files(&root.join("transactions")) {
        journals += 1;
        let value = read_raw(&journal).and_then(Result::ok).unwrap_or(Value::Null);
        let pending = value.get("status").and_then(Value::as_str) == Some("pending");
        let live = pending && value.get("paths").and_then(Value::as_array).is_some_and(|a| a.iter().filter_map(Value::as_str).any(|p| within(p, &root)));
        if !live {
            problems.push(Problem::new("orphan_journal", &journal, "transaction journal has no matching live mutation", "gjc state prune --hard", None));
        }
    }
    // 진행 항목·스냅숏이 모드 상태와 맞는지.
    let snapshot_path = store.snapshot_path();
    let snapshot = read_raw(&snapshot_path);
    if snapshot.is_some() {
        files += 1;
    }
    let mut entry_skills: Vec<String> = Vec::new();
    for entry_path in json_files(&root.join("active")) {
        files += 1;
        let entry = read_raw(&entry_path).and_then(Result::ok);
        let name = entry.as_ref().and_then(|e| e.get("skill")).and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| entry_path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default());
        entry_skills.push(name.clone());
        let canonical = SKILLS.iter().find(|s| **s == name).copied();
        if canonical.is_some_and(|c| !skills.contains(&c)) {
            continue;
        }
        let state_path = canonical.map_or_else(|| root.join(format!("{name}-state.json")), |c| store.mode_path(c));
        let state = read_raw(&state_path).and_then(Result::ok);
        let entry_active = entry.as_ref().is_some_and(active_flag);
        if entry_active && !state.as_ref().is_some_and(active_flag) {
            problems.push(Problem::new("stale_active_state", &entry_path, format!("active entry for {name} does not match a live active mode-state"), canonical.map_or_else(|| "gjc state prune --hard".to_string(), |c| format!("gjc state {c} clear")), canonical));
        }
        if let (Some(c), true) = (canonical, entry_active && !canonical.is_some_and(|c| invalid.contains(&c))) {
            let e = entry.as_ref().and_then(|e| trimmed(e, "phase"));
            drift(&mut problems, &entry_path, c, "active entry", &name, e, state.as_ref().and_then(mode_phase));
        }
    }
    if let Some(Ok(snap)) = &snapshot {
        for entry in snap.get("active_skills").and_then(Value::as_array).into_iter().flatten() {
            let Some(name) = entry.get("skill").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
            let canonical = SKILLS.iter().find(|s| **s == name).copied();
            if canonical.is_some_and(|c| !skills.contains(&c)) {
                continue;
            }
            if active_flag(entry) && !entry_skills.iter().any(|s| s == name) {
                problems.push(Problem::new("stale_active_state", &snapshot_path, format!("active snapshot lists {name} but no raw per-skill active entry exists"), canonical.map_or_else(|| "gjc state prune --hard".to_string(), |c| format!("gjc state {c} clear")), canonical));
            }
            if let (Some(c), true) = (canonical, active_flag(entry) && !canonical.is_some_and(|c| invalid.contains(&c))) {
                let state = read_raw(&store.mode_path(c)).and_then(Result::ok);
                drift(&mut problems, &snapshot_path, c, "active snapshot", name, trimmed(entry, "phase"), state.as_ref().and_then(mode_phase));
            }
        }
    }
    problems.sort_by(|a, b| a.kind.cmp(b.kind).then_with(|| locale_cmp(a.skill.as_deref().unwrap_or(""), b.skill.as_deref().unwrap_or(""))).then_with(|| locale_cmp(&a.path, &b.path)));
    Summary { root, skills: skills.len(), files, journals, problems }
}

pub(super) fn doctor(store: &Store, p: &Parsed, positional: Option<&str>, json_out: bool) -> CliOutcome {
    let raw = raw_skill(p, positional);
    if let Some(r) = raw.as_deref().filter(|r| !SKILLS.contains(r)) {
        return CliOutcome::fail(super::unknown_mode(r));
    }
    let sum = collect(store, raw.as_deref());
    let mut by_kind = Map::new();
    for k in KINDS {
        by_kind.insert(k.into(), json!(sum.problems.iter().filter(|p| p.kind == k).count()));
    }
    let code = i32::from(!sum.problems.is_empty());
    let out = if json_out {
        pretty(&json!({"ok": sum.problems.is_empty(), "root": Store::display(&sum.root), "summary": {"skills_scanned": sum.skills, "files_scanned": sum.files, "journals_scanned": sum.journals, "findings_total": sum.problems.len(), "by_kind": by_kind}, "problems": sum.problems.iter().map(Problem::to_json).collect::<Vec<_>>()}))
    } else {
        let counts: Vec<String> = KINDS.iter().map(|k| format!("{k}={}", by_kind[*k])).collect();
        let mut lines = vec![format!("ok: {}", sum.problems.is_empty()), format!("root: {}", sum.root.display()), format!("skills_scanned: {}", sum.skills), format!("files_scanned: {}", sum.files), format!("journals_scanned: {}", sum.journals), format!("findings_total: {}", sum.problems.len()), format!("counts: {}", counts.join(", "))];
        for p in &sum.problems {
            lines.push(format!("finding: kind={} skill={} path={} message={} fix={}", p.kind, p.skill.as_deref().unwrap_or("-"), p.path, p.message, p.fix));
        }
        format!("{}\n", lines.join("\n"))
    };
    CliOutcome { code, stdout: out, stderr: String::new() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cli(dir: &Path, args: &[&str]) -> CliOutcome {
        super::super::run_cli(&args.iter().map(|s| (*s).to_string()).collect::<Vec<_>>(), dir, "s-1")
    }

    fn state_dir(dir: &Path) -> PathBuf {
        Store::new(dir, "s-1").state_dir()
    }

    fn age(path: &Path, days: u64) {
        let old = SystemTime::now() - std::time::Duration::from_secs(days * 86400);
        fs::File::options().write(true).open(path).unwrap().set_modified(old).unwrap();
    }

    fn put(dir: &Path, rel: &str, days: u64) {
        let path = state_dir(dir).join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{}").unwrap();
        age(&path, days);
    }

    #[test]
    fn 정렬은_구두점_숫자_글자_순이고_대소문자는_같은_글자에서만_가른다() {
        let mut v = vec!["ab", "a.b", "a/b", "aB", "a0", "a-b", "Ab", "a_b"];
        v.sort_by(|a, b| locale_cmp(a, b));
        assert_eq!(v, ["a_b", "a-b", "a.b", "a/b", "a0", "ab", "aB", "Ab"]);
    }

    #[test]
    fn gc는_보존_기간이_지난_파일만_범주별로_센다() {
        let t = tempfile::tempdir().unwrap();
        cli(t.path(), &["autoresearch", "write", "--input", r#"{"current_phase":"intake"}"#]);
        for (rel, days) in [("logs/a.log", 40), ("logs/b.jsonl", 10), ("force/f1.json", 100), ("prune/p1.json", 40), ("agents/a1.json", 40)] {
            put(t.path(), rel, days);
        }
        let out = cli(t.path(), &["gc", "--dry-run"]);
        let v: Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(v["eligible"], json!(["force/f1.json", "logs/a.log", "prune/p1.json"]));
        assert_eq!(v["counts"], json!({"force": 1, "log": 1, "prune/delete": 1}));
        assert_eq!(v["pruned"], json!([]));
        assert!(state_dir(t.path()).join("logs/a.log").exists(), "dry-run은 지우지 않는다");
        // ralplan에는 로그 보존 정책이 없다.
        let only: Value = serde_json::from_str(&cli(t.path(), &["gc", "ralplan", "--dry-run"]).stdout).unwrap();
        assert_eq!(only["eligible"], json!(["force/f1.json", "prune/p1.json"]));
        let real: Value = serde_json::from_str(&cli(t.path(), &["gc"]).stdout).unwrap();
        assert_eq!(real["pruned"], real["eligible"]);
        assert!(!state_dir(t.path()).join("force/f1.json").exists());
        assert!(state_dir(t.path()).join("logs/b.jsonl").exists());
        assert!(state_dir(t.path()).join("agents/a1.json").exists(), "agents 범주는 보존 기간이 없다");
        assert_eq!(cli(t.path(), &["gc", "bogus"]).code, 2);
    }

    #[test]
    fn prune은_무덤_표지를_남기고_hard는_지운다() {
        let t = tempfile::tempdir().unwrap();
        cli(t.path(), &["ralplan", "write", "--input", r#"{"current_phase":"planner"}"#]);
        let path = state_dir(t.path()).join("ralplan-state.json");
        assert_eq!(cli(t.path(), &["ralplan", "prune", "--older-than", "x"]).stderr, "gjc state --older-than requires a non-negative integer value");
        let none: Value = serde_json::from_str(&cli(t.path(), &["ralplan", "prune", "--older-than", "1"]).stdout).unwrap();
        assert_eq!(none["soft_deleted"], json!([]));
        let none: Value = serde_json::from_str(&cli(t.path(), &["ralplan", "prune", "--status", "stale"]).stdout).unwrap();
        assert_eq!(none["soft_deleted"], json!([]));
        let soft: Value = serde_json::from_str(&cli(t.path(), &["ralplan", "prune", "--status", "fresh"]).stdout).unwrap();
        assert_eq!(soft["soft_deleted"], json!([Store::display(&path)]));
        let file: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!((file["archived"].clone(), file["active"].clone(), file["tombstone"]["reason"].clone()), (json!(true), json!(false), json!("gjc state prune")));
        let hard: Value = serde_json::from_str(&cli(t.path(), &["ralplan", "prune", "--hard"]).stdout).unwrap();
        assert_eq!(hard["pruned"], json!([Store::display(&path)]));
        assert!(!path.exists());
        let again: Value = serde_json::from_str(&cli(t.path(), &["ralplan", "prune", "--hard"]).stdout).unwrap();
        assert_eq!(again["pruned"], json!([]));
    }

    #[test]
    fn migrate는_옛_형식을_올리고_변조는_force가_있어야_한다() {
        let t = tempfile::tempdir().unwrap();
        let dir = state_dir(t.path());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("deep-interview-state.json"), r#"{"skill":"deep-interview","version":1,"phase":"planning","current_phase":"planning","active":true,"spec_path":"x.md","state":{"crystal":{"a":1},"rounds":[]}}"#).unwrap();
        let out: Value = serde_json::from_str(&cli(t.path(), &["deep-interview", "migrate"]).stdout).unwrap();
        assert_eq!(out["migrated"], json!(true));
        let state: Value = serde_json::from_str(&fs::read_to_string(dir.join("deep-interview-state.json")).unwrap()).unwrap();
        assert_eq!((state["version"].clone(), state["current_phase"].clone(), state["state_revision"].clone()), (json!(2), json!("interviewing"), json!(1)));
        assert!(state.get("spec_path").is_none() && state["state"].get("crystal").is_none(), "승인·결정화 증거는 거둔다");
        assert_eq!(state["state"]["execution_approval"], json!("not-approved"));
        let again: Value = serde_json::from_str(&cli(t.path(), &["deep-interview", "migrate"]).stdout).unwrap();
        assert_eq!(again["migrated"], json!(false));
        // 변조.
        cli(t.path(), &["ralplan", "write", "--input", r#"{"current_phase":"planner"}"#]);
        let path = dir.join("ralplan-state.json");
        let mut doc: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        doc["tamper"] = json!("x");
        fs::write(&path, doc.to_string()).unwrap();
        let refused = cli(t.path(), &["ralplan", "migrate"]);
        assert_eq!(refused.code, 2);
        assert!(refused.stderr.ends_with("use --force to migrate tampered mode-state"), "{}", refused.stderr);
        let forced = cli(t.path(), &["ralplan", "migrate", "--force"]);
        assert_eq!(forced.code, 0);
        assert!(forced.stdout.contains("\"integrity_mismatch\": true"));
        assert_eq!(cli(t.path(), &["ultragoal", "migrate"]).code, 1, "파일이 없으면 ENOENT");
    }

    #[test]
    fn doctor는_형식_위반과_체크섬과_고아_저널과_낡은_항목을_찾는다() {
        let t = tempfile::tempdir().unwrap();
        cli(t.path(), &["ralplan", "write", "--input", r#"{"current_phase":"planner"}"#]);
        let dir = state_dir(t.path());
        let clean = cli(t.path(), &["doctor", "--json"]);
        assert_eq!(clean.code, 0);
        assert!(clean.stdout.contains("\"findings_total\": 0"));
        fs::write(dir.join("ultragoal-state.json"), r#"{"skill":"ultragoal","active":"y"}"#).unwrap();
        fs::write(dir.join("autoresearch-state.json"), "{bad").unwrap();
        fs::create_dir_all(dir.join("transactions")).unwrap();
        fs::write(dir.join("transactions/t1.json"), r#"{"status":"done","paths":[]}"#).unwrap();
        let path = dir.join("ralplan-state.json");
        let mut doc: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        doc["tamper"] = json!("x");
        fs::write(&path, doc.to_string()).unwrap();
        let out = cli(t.path(), &["doctor", "--json"]);
        assert_eq!(out.code, 1);
        let v: Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(v["summary"]["by_kind"], json!({"orphan_journal": 1, "checksum_mismatch": 1, "schema_violation": 2, "stale_active_state": 0}));
        let messages: Vec<&str> = v["problems"].as_array().unwrap().iter().map(|p| p["message"].as_str().unwrap()).collect();
        assert!(messages.contains(&"state.active must be a boolean when present, got string") || messages.contains(&"state skill must match selected mode ultragoal") || messages.iter().any(|m| m.starts_with("mode-state JSON is unreadable: JSON Parse error")), "{messages:?}");
        assert_eq!(cli(t.path(), &["doctor", "bogus"]).code, 2);
    }
}

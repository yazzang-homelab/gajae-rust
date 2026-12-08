//! `gjcn ralplan --write`: 합의 계획 단계 산출물 기록(원본 `ralplan-runtime.ts`의 `handleArtifactWrite`).
//!
//! - 산출물을 `.gjc/_session-<id>/plans/ralplan/<run>/stage-NN-<stage>.md`에 적고 `index.jsonl` 원장에 한 줄을 붙인다.
//! - 같은 (단계, 번호)를 같은 내용으로 다시 적으면 중복 영수증을 돌려주고, 내용이 다르면 거절한다.
//!   산출물만 있고 원장 줄이 없으면(적기와 붙이기 사이 중단) 원장을 고친다.
//! - 반복 상한(`gjc.ralplan.maxIterations`)과 검토 차선 상한(`gjc.ralplan.maxReviewPassesPerLane`)을 넘으면
//!   `PLANNING-STUCK`(종료 3)으로 멈추고 원장·상태에 표지를 남긴다.
//! - 역할 에이전트 메타(`--planner-id` 등)와 차선 판정(`--lane-verdict`)을 실행 상태에 합친다.
//! - HUD 진행 항목(단계·반복·차선 횟수·판정)을 맞춘다.
//! - `final`은 승인 대기 사본(`pending-approval.md`)을 함께 적고 자동 인계 판정(`gjc.ralplan.autoHandoff`)을 원장·상태에 남긴다.
//! - `disposition`은 검토 충돌 문서(`ralplan_conflicts.rs`)를 검증·정규화하고 출처 영수증을 원장과 맞춘다.
//!
//! 원본과 다른 점: 상태·원장·final 게시 잠금, 원장 읽기의 신원 경합 검사, 옛 `settings.json` 설정 층은 옮기지 않았다.

use std::fs;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::ralplan::{self as rp, Fail, Res, fail, flag_value, has_flag};
use super::ralplan_conflicts as conflicts;
use super::{AuditLine, CliOutcome, ReceiptSpec, Store, di_stage, maint, now_iso};
use crate::session_import::redact::redact_imported_text;

const SKILL: &str = "ralplan";
/// 원본 `KNOWN_STAGES`.
const KNOWN_STAGES: [&str; 9] = ["planner", "intent", "architect", "critic", "disposition", "revision", "post-interview", "adr", "final"];
/// 반복을 여는 단계(원본 `RALPLAN_ITERATION_OPENER_STAGES`).
const OPENERS: [&str; 2] = ["planner", "revision"];
/// ralplan 매니페스트의 `phaseLock`.
const PHASE_LOCK: [&str; 8] = ["final", "handoff", "complete", "completed", "failed", "cancelled", "canceled", "inactive"];
const DEFAULT_MAX_ITERATIONS: u64 = 5;
const MAX_ITERATIONS_LIMIT: u64 = 20;
const DEFAULT_MAX_REVIEW_PASSES: u64 = 1;
const MAX_REVIEW_PASSES_LIMIT: u64 = 10;
const MARKER: &str = "PLANNING-STUCK";
const MAX_INDEX_BYTES: usize = 1024 * 1024;
const MAX_INDEX_RECOVERY_BYTES: u64 = 8 * 1024 * 1024;
const ARTIFACT_ENV: &str = "GJC_RALPLAN_ARTIFACT";
const RESTRICTED_ENV: &str = "GJC_RESTRICTED_ROLE_AGENT_BASH";
const FALLBACK_REASONS: [&str; 6] = ["context_unavailable", "not_found", "no_runner", "resume_failed", "process_restart", "missing_record"];

fn restricted_role_bash() -> bool {
    std::env::var(RESTRICTED_ENV).ok().as_deref() == Some("1")
}

fn display(path: &Path) -> String {
    path.display().to_string()
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn plans_dir(store: &Store) -> PathBuf {
    store.state_dir().parent().map(|p| p.join("plans")).unwrap_or_default()
}

fn run_dir(store: &Store, run_id: &str) -> PathBuf {
    plans_dir(store).join("ralplan").join(run_id)
}

fn stage_file(store: &Store, run_id: &str, stage: &str, stage_n: u64) -> PathBuf {
    run_dir(store, run_id).join(format!("stage-{stage_n:02}-{stage}.md"))
}

/// 원본 `parseStageN`.
fn parse_stage_n(raw: Option<&str>) -> Res<u64> {
    let Some(raw) = raw.filter(|r| !r.is_empty()) else { return Err(fail(2, "--stage_n is required")) };
    let ok = raw.len() <= 3 && raw.bytes().all(|b| b.is_ascii_digit()) && !raw.starts_with('0');
    if !ok {
        return Err(fail(2, format!("invalid --stage_n: {raw}. Expected integer 1..999.")));
    }
    Ok(raw.parse().unwrap_or(0))
}

/// JS `String(number)`(정수는 소수점 없이).
pub(super) fn js_number(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e21 { format!("{}", v as i64) } else { format!("{v}") }
}

// ───────────────────────────── 원장 ─────────────────────────────

/// 원본 `RalplanIndexRow`.
#[derive(Clone)]
struct Row {
    stage: String,
    stage_n: Option<f64>,
}

/// 원본 `parseRalplanIndexLine`.
fn parse_row(line: &str) -> Option<Row> {
    let v: Value = serde_json::from_str(line.trim()).ok()?;
    let o = v.as_object()?;
    Some(Row { stage: o.get("stage")?.as_str()?.to_string(), stage_n: o.get("stage_n").and_then(Value::as_f64) })
}

/// 원본 `summarizeRalplanIndex`: (반복 수, 지금 반복의 단계들).
fn summarize(rows: &[Row]) -> (u64, Vec<String>) {
    let mut iteration = 0;
    let mut current: Vec<String> = Vec::new();
    for row in rows {
        if OPENERS.contains(&row.stage.as_str()) {
            iteration += 1;
            current = vec![row.stage.clone()];
        } else {
            if iteration == 0 {
                iteration = 1;
            }
            current.push(row.stage.clone());
        }
    }
    (iteration, current)
}

/// 원본 `formatRalplanStagePresence`(상한 6).
fn stage_presence(stages: &[String]) -> Option<String> {
    if stages.is_empty() {
        return None;
    }
    let codes: Vec<String> = stages
        .iter()
        .map(|s| {
            let code = match s.as_str() {
                "planner" => "P",
                "revision" => "R",
                "architect" => "A",
                "critic" => "C",
                "disposition" => "X",
                "adr" => "D",
                "post-interview" => "I",
                "final" => "F",
                _ => return s.chars().next().map(|c| c.to_uppercase().collect()).unwrap_or_default(),
            };
            code.to_string()
        })
        .collect();
    if codes.len() <= 6 {
        return Some(codes.join("·"));
    }
    let remaining = codes.len() - 6;
    Some(format!("{} … {remaining} more {}", codes[..6].join("·"), if remaining == 1 { "stage" } else { "stages" }))
}

/// 원본 `readRalplanIndexBounded`: 없으면 `None`. 심링크·일반 파일 아님·8MiB 초과는 거절한다.
fn read_index_bounded(path: &Path) -> Res<Option<String>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(fail(1, e.to_string())),
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_INDEX_RECOVERY_BYTES {
        return Err(fail(2, "ralplan index exceeds its bounded recovery limit"));
    }
    let mut file = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path).map_err(|e| fail(1, e.to_string()))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|e| fail(1, e.to_string()))?;
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

/// 원본 `loadRalplanIndexForCap`의 결과.
struct IndexLoad {
    rows: Vec<Row>,
    present: bool,
    parseable: usize,
    raw_lines: usize,
    raw: Option<String>,
}

fn load_index(store: &Store, run_id: &str) -> IndexLoad {
    match read_index_bounded(&run_dir(store, run_id).join("index.jsonl")) {
        Ok(None) => IndexLoad { rows: Vec::new(), present: false, parseable: 0, raw_lines: 0, raw: None },
        Ok(Some(text)) => {
            let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
            let rows: Vec<Row> = lines.iter().filter_map(|l| parse_row(l)).collect();
            IndexLoad { parseable: rows.len(), raw_lines: lines.len(), rows, present: true, raw: Some(text.clone()) }
        }
        // 읽을 수 없는 원장: 있으나 믿을 수 없는 빈 원장으로 본다.
        Err(_) => IndexLoad { rows: Vec::new(), present: true, parseable: 0, raw_lines: 0, raw: None },
    }
}

fn json_lines(text: &str) -> impl Iterator<Item = Result<Value, ()>> + '_ {
    text.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str::<Value>(l.trim()).map_err(|_| ()))
}

/// 원본 `ralplanIndexKey`: (단계, 번호, 해시)가 같은 줄은 한 번만 붙인다.
fn index_key(entry: &Value) -> Option<String> {
    let o = entry.as_object()?;
    Some(format!("{}\0{}\0{}", o.get("stage")?.as_str()?, js_number(o.get("stage_n")?.as_f64()?), o.get("sha256")?.as_str()?))
}

/// 원본 `ralplanPlanningStuckIndexKey`.
fn stuck_key(entry: &Value) -> Option<String> {
    (entry.get("planning_stuck") == Some(&Value::Bool(true))).then(|| "planning_stuck".to_string())
}

fn ledger_audit(store: &Store, path: &Path) {
    let id = uuid::Uuid::new_v4().to_string();
    store.audit_line(AuditLine { skill: Some(SKILL), category: "ledger", verb: "append", owner: "gjc-runtime", mutation_id: &id, extra: Map::new(), forced: false, paths: &[path.to_path_buf()] });
}

fn artifact_audit(store: &Store, path: &Path) {
    let id = uuid::Uuid::new_v4().to_string();
    store.audit_line(AuditLine { skill: Some(SKILL), category: "artifact", verb: "write", owner: "gjc-runtime", mutation_id: &id, extra: Map::new(), forced: false, paths: &[path.to_path_buf()] });
}

fn write_text_atomic(path: &Path, text: &str) -> Res<()> {
    let io = |e: std::io::Error| fail(1, e.to_string());
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(io)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
    fs::write(&tmp, text).map_err(io)?;
    fs::rename(&tmp, path).map_err(io)
}

/// 원본 `compactRalplanIndexEntries`: 1MiB를 넘으면 오래된 줄부터 지우되 마지막 줄·최신 final·최신 막힘 표지는 남긴다.
fn compact_index(entries: Vec<Value>) -> Res<Vec<Value>> {
    let latest = |pred: &dyn Fn(&Value) -> bool| entries.iter().rposition(pred);
    let latest_final = latest(&|e| e.get("stage").and_then(Value::as_str) == Some("final"));
    let latest_stuck = latest(&|e| e.get("planning_stuck") == Some(&Value::Bool(true)));
    let last = entries.len().checked_sub(1);
    let mut retained: Vec<(Value, usize, bool)> = entries.into_iter().enumerate().map(|(i, e)| {
        let bytes = e.to_string().len() + 1;
        let protected = Some(i) == last || Some(i) == latest_final || Some(i) == latest_stuck;
        (e, bytes, protected)
    }).collect();
    let mut total: usize = retained.iter().map(|r| r.1).sum();
    while total > MAX_INDEX_BYTES {
        let Some(i) = retained.iter().position(|r| !r.2) else { return Err(fail(2, "ralplan index live receipt set exceeds the 1 MiB bound")) };
        total -= retained[i].1;
        retained.remove(i);
    }
    Ok(retained.into_iter().map(|r| r.0).collect())
}

/// 원본 `appendRalplanIndexIdempotent`: 같은 열쇠의 줄이 있으면 붙이지 않고 그 줄을 돌려준다.
fn append_index(store: &Store, path: &Path, entry: &Value, key: fn(&Value) -> Option<String>) -> Res<Option<Value>> {
    let _lock = super::state_lock::hold(path)?;
    let raw = read_index_bounded(path)?.unwrap_or_default();
    let mut existing: Vec<Value> = Vec::new();
    let mut malformed = false;
    for v in json_lines(&raw) {
        match v {
            Ok(v) => existing.push(v),
            Err(()) => malformed = true,
        }
    }
    let duplicate = key(entry).and_then(|k| existing.iter().find(|item| key(item).as_deref() == Some(k.as_str())).cloned());
    let line = format!("{entry}\n");
    if raw.len() + line.len() <= MAX_INDEX_BYTES {
        if duplicate.is_some() {
            return Ok(duplicate);
        }
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| fail(1, e.to_string()))?;
        }
        use std::io::Write;
        let mut f = fs::OpenOptions::new().create(true).append(true).open(path).map_err(|e| fail(1, e.to_string()))?;
        f.write_all(line.as_bytes()).map_err(|e| fail(1, e.to_string()))?;
        ledger_audit(store, path);
        return Ok(None);
    }
    if malformed {
        return Err(fail(2, "oversized ralplan index contains malformed JSON"));
    }
    let serialize = |entries: &[Value]| entries.iter().map(|e| format!("{e}\n")).collect::<String>();
    let before = serialize(&existing);
    let mut next = existing;
    if duplicate.is_none() {
        next.push(entry.clone());
    }
    let after = serialize(&compact_index(next)?);
    if after != before {
        write_text_atomic(path, &after)?;
        ledger_audit(store, path);
    }
    Ok(duplicate)
}

/// 원장에 기록된 (단계, 번호)의 산출물(원본 `ExistingStageArtifact`).
struct Existing {
    path: String,
    sha: String,
    created_at: String,
    /// final 줄의 자동 인계 판정(없거나 깨졌으면 `None`).
    auto_handoff: Option<Value>,
}

/// 원본 `findExistingStageArtifact`: 원장에서 그 (단계, 번호)의 마지막 완전한 줄.
fn find_existing(raw: Option<&str>, stage: &str, stage_n: u64) -> Option<Existing> {
    let mut found = None;
    for v in json_lines(raw?).flatten() {
        let Some(o) = v.as_object() else { continue };
        if o.get("stage").and_then(Value::as_str) != Some(stage) || o.get("stage_n").and_then(Value::as_f64) != Some(stage_n as f64) {
            continue;
        }
        let (Some(path), Some(sha)) = (o.get("path").and_then(Value::as_str), o.get("sha256").and_then(Value::as_str)) else { continue };
        let created_at = o.get("created_at").and_then(Value::as_str).unwrap_or("").to_string();
        let auto_handoff = if stage == "final" { parse_admission(o.get("auto_handoff")) } else { None };
        found = Some(Existing { path: path.to_string(), sha: sha.to_string(), created_at, auto_handoff });
    }
    found
}

/// 원본 `readRalplanPlanningStuck`.
fn read_planning_stuck(store: &Store, run_id: &str) -> bool {
    let load = load_index(store, run_id);
    let Some(raw) = load.raw else { return load.present };
    if load.present && load.raw_lines > 0 && load.parseable == 0 {
        return true;
    }
    json_lines(&raw).any(|v| v.map_or(true, |v| v.get("planning_stuck") == Some(&Value::Bool(true))))
}

/// 원본 `parseRalplanFinalAdmission`.
fn parse_admission(v: Option<&Value>) -> Option<Value> {
    let o = v?.as_object()?;
    let target = |k: &str| o.get(k).and_then(Value::as_str).filter(|t| matches!(*t, "off" | "ultragoal" | "autoresearch")).map(str::to_string);
    let (configured, effective) = (target("configuredTarget")?, target("effectiveTarget")?);
    let reason = match o.get("degradationReason") {
        Some(Value::String(s)) => json!(s),
        Some(Value::Null) => Value::Null,
        _ => return None,
    };
    let source = o.get("source")?.as_str()?;
    Some(json!({"configuredTarget": configured, "effectiveTarget": effective, "degradationReason": reason, "source": source}))
}

/// 원본 `unavailableRalplanFinalAdmission`.
fn unavailable_admission() -> Value {
    json!({"configuredTarget": "off", "effectiveTarget": "off", "degradationReason": "admission_unavailable", "source": "ledger"})
}

/// 원본 `readRalplanFinalAdmission`: 원장의 마지막 final 줄의 자동 인계 판정.
fn read_final_admission(store: &Store, run_id: &str) -> Option<Value> {
    let raw = load_index(store, run_id).raw?;
    let mut found = None;
    for v in json_lines(&raw).flatten() {
        if v.get("stage").and_then(Value::as_str) == Some("final") && v.get("path").is_some_and(Value::is_string) && v.get("sha256").is_some_and(Value::is_string) {
            found = Some(parse_admission(v.get("auto_handoff")).unwrap_or_else(unavailable_admission));
        }
    }
    found
}

// ───────────────────────────── HUD ─────────────────────────────

/// `syncRalplanHud`의 입력.
pub(super) struct HudSync<'a> {
    pub stage: &'a str,
    pub pending_approval: bool,
    pub iteration: Option<u64>,
    pub run_id: Option<&'a str>,
    pub review_pass_budget: Option<u64>,
    pub summary: String,
}

fn chip(label: &str, value: Option<String>, priority: u64, severity: Option<&str>) -> Option<Value> {
    let value = value.filter(|v| !v.is_empty())?;
    let mut c = json!({"label": label, "value": value, "priority": priority});
    if let (Some(s), Some(m)) = (severity, c.as_object_mut()) {
        m.insert("severity".into(), json!(s));
    }
    Some(c)
}

/// 원본 `buildRalplanHud` + `buildRalplanHudSummary`.
fn build_hud(store: &Store, h: &HudSync) -> Value {
    let (mut iteration_from_index, mut stages, mut arch, mut crit) = (None, None, None, None);
    let (mut verdict, mut admission, mut stuck) = (None, None, false);
    if let Some(run_id) = h.run_id {
        let rows: Vec<Row> = fs::read_to_string(run_dir(store, run_id).join("index.jsonl")).map(|t| t.lines().filter_map(parse_row).collect()).unwrap_or_default();
        verdict = store.read_mode(SKILL).and_then(|s| s.get("last_review_verdict").and_then(Value::as_str).map(str::to_string));
        admission = read_final_admission(store, run_id);
        stuck = read_planning_stuck(store, run_id);
        if !rows.is_empty() {
            let (iteration, current) = summarize(&rows);
            iteration_from_index = Some(iteration);
            stages = stage_presence(&current);
            arch = Some(current.iter().filter(|s| *s == "architect").count() as u64);
            crit = Some(current.iter().filter(|s| *s == "critic").count() as u64);
        }
    }
    let verdict = verdict.map(|v| v.to_uppercase());
    let severity = match verdict.as_deref() {
        Some("BLOCK" | "REJECT") => Some("blocked"),
        Some("ITERATE" | "WATCH") => Some("warning"),
        Some("APPROVE" | "CLEAR" | "OKAY") => Some("success"),
        _ => None,
    };
    let review = |label: &str, passes: Option<u64>, priority: u64| match (h.pending_approval, passes, h.review_pass_budget) {
        (false, Some(p), Some(b)) if p > 0 && b > 0 => chip(label, Some(format!("{p}/{b}")), priority, None),
        _ => None,
    };
    let text = |k: &str| admission.as_ref().and_then(|a| a.get(k)).and_then(Value::as_str).unwrap_or("").to_string();
    let reason = admission.as_ref().and_then(|a| a.get("degradationReason")).and_then(Value::as_str).map(str::to_string);
    let handoff = admission.as_ref().map(|_| format!("{}→{}{}", text("configuredTarget"), text("effectiveTarget"), reason.as_ref().map(|r| format!(":{r}")).unwrap_or_default()));
    let handoff_severity = if stuck { Some("blocked") } else if reason.is_some() { Some("warning") } else { None };
    let chips: Vec<Value> = [
        h.pending_approval.then(|| json!({"label": "pending", "value": "approval", "priority": 5, "severity": "warning"})),
        chip("stage", Some(h.stage.to_string()), 10, None),
        chip("iter", iteration_from_index.or(h.iteration).map(|n| n.to_string()), 30, None),
        chip("stages", stages, 35, None),
        review("arch", arch, 36),
        review("crit", crit, 38),
        chip("verdict", verdict, 40, severity),
        chip("handoff", handoff, 45, handoff_severity),
    ]
    .into_iter()
    .flatten()
    .collect();
    json!({"version": 1, "summary": h.summary, "chips": chips, "updated_at": now_iso()})
}

/// 원본 `syncRalplanHud` → `syncSkillActiveState`: 상류 파이프라인 항목을 지우고 진행 항목·스냅숏을 다시 적는다(실패해도 결과는 그대로).
pub(super) fn sync_hud(store: &Store, h: &HudSync) {
    let hud = build_hud(store, h);
    let now = now_iso();
    let active = !h.pending_approval || h.stage == "final";
    if active {
        store.supersede_upstream(SKILL);
    }
    let mut extra = Map::new();
    extra.insert("hud".into(), hud);
    if store.upsert_entry(SKILL, h.stage, active, &now, extra).is_err() {
        return;
    }
    store.audit(None, "write-active-entry", "gjc-runtime", false, &[store.entry_path(SKILL)]);
    if store.rebuild_snapshot(Some(SKILL), None, false).is_ok() {
        store.audit(None, "rebuild-active-snapshot", "gjc-runtime", false, &[store.snapshot_path()]);
    }
}

// ───────────────────────────── 상태 ─────────────────────────────

/// 원본 `migrateWorkflowState(…, "ralplan")`.
fn migrate(s: Map<String, Value>) -> Res<Map<String, Value>> {
    maint::migrate_workflow_state(s, SKILL).map_err(|e| fail(1, e))
}

fn read_state_for_mutation(store: &Store) -> Res<Map<String, Value>> {
    let path = store.mode_path(SKILL);
    match rp::read_existing(&path) {
        rp::Existing::Corrupt(e) => Err(fail(2, format!("existing ralplan state is corrupt or tampered ({e}); refusing to overwrite {}", display(&path)))),
        rp::Existing::Absent => Ok(Map::new()),
        rp::Existing::Valid(m) => Ok(m),
    }
}

/// 원본 `writeWorkflowEnvelopeAtomic`의 전이 검사(진단 전용): 활성 상태의 단계가 매니페스트에 없는 간선으로 움직이면 감사에 남긴다.
pub(super) fn note_invalid_transition(store: &Store, skill: &str, s: &Map<String, Value>) {
    if s.get("active") != Some(&Value::Bool(true)) {
        return;
    }
    let to = s.get("current_phase").and_then(Value::as_str).map(str::trim).unwrap_or("");
    let from = match rp::read_existing(&store.mode_path(skill)) {
        rp::Existing::Valid(m) if m.get("active") == Some(&Value::Bool(true)) => m.get("current_phase").and_then(Value::as_str).map(|p| p.trim().to_string()),
        _ => None,
    };
    let Some(from) = from.filter(|f| !f.is_empty() && !to.is_empty()) else { return };
    if super::transition_error(skill, &from, to).is_none() {
        return;
    }
    let mut extra = Map::new();
    extra.insert("from_phase".into(), json!(from));
    extra.insert("to_phase".into(), json!(to));
    let id = format!("{skill}:invalid-transition:{}", now_iso());
    store.audit_line(AuditLine { skill: Some(skill), category: "state", verb: "invalid_transition_detected", owner: "gjc-runtime", mutation_id: &id, extra, forced: false, paths: &[store.mode_path(skill)] });
}

/// 원본 `writeWorkflowEnvelopeAtomic`(소유 `gjc-runtime`) + 감사 한 줄.
fn write_state(store: &Store, mut s: Map<String, Value>, command: &str) -> Res<()> {
    note_invalid_transition(store, SKILL, &s);
    s.insert("updated_at".into(), json!(now_iso()));
    let now = now_iso();
    let mutation_id = format!("{SKILL}:{now}");
    let spec = ReceiptSpec { owner: "gjc-runtime", command, mutation_id: &mutation_id, now: &now, forced: None };
    store.write_mode(SKILL, s, &spec).map_err(|e| fail(1, e))?;
    store.audit(Some(SKILL), "write", "gjc-runtime", false, &[store.mode_path(SKILL)]);
    Ok(())
}

/// 원본 `persistActiveRunId`: 실행 상태의 `run_id`·`current_phase`를 지금 적는 단계에 맞춘다.
fn persist_active_run_id(store: &Store, run_id: &str, stage: &str) -> Res<()> {
    let _lock = super::state_lock::hold(&store.mode_path(SKILL))?;
    let mut s = read_state_for_mutation(store)?;
    let is_new = s.get("run_id").and_then(Value::as_str) != Some(run_id);
    let next = if is_new {
        stage.to_string()
    } else {
        let current = s.get("current_phase").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !current.is_empty() && PHASE_LOCK.contains(&current) { current.to_string() } else { stage.to_string() }
    };
    if is_new {
        s.shift_remove("verdict");
        s.retain(|k, _| !k.starts_with("last_review_verdict"));
        s.shift_remove("planning_stuck");
        s.shift_remove("auto_handoff");
        if s.contains_key("run_id") {
            for k in ["handoff_from", "handoff_at", "upstream_handoff_at"] {
                s.shift_remove(k);
            }
        }
        s.shift_remove("final_admission_phase_transition");
    }
    let unchanged = !is_new
        && s.get("version").and_then(Value::as_f64) == Some(2.0)
        && s.get("current_phase").and_then(Value::as_str) == Some(next.as_str())
        && (s.get("active") == Some(&Value::Bool(true)) || PHASE_LOCK.contains(&next.as_str()));
    if unchanged {
        return Ok(());
    }
    s.insert("run_id".into(), json!(run_id));
    if !s.get("skill").is_some_and(Value::is_string) {
        s.insert("skill".into(), json!(SKILL));
    }
    s.insert("active".into(), json!(true));
    s.insert("current_phase".into(), json!(next));
    let s = migrate(s)?;
    write_state(store, s, "gjc ralplan persist-run-id")
}

/// 원본 `recordRalplanPlanningStuck`: 원장에 막힘 표지를 한 번 붙이고, 같은 실행이면 상태에도 적는다.
fn record_planning_stuck(store: &Store, run_id: &str, reason: &str) -> Res<()> {
    let entry = json!({"event": "planning_stuck", "planning_stuck": true, "marker": MARKER, "reason": reason, "created_at": now_iso()});
    append_index(store, &run_dir(store, run_id).join("index.jsonl"), &entry, stuck_key)?;
    let _lock = super::state_lock::hold(&store.mode_path(SKILL))?;
    let mut s = match rp::read_existing(&store.mode_path(SKILL)) {
        rp::Existing::Corrupt(_) => return Ok(()),
        rp::Existing::Absent => Map::new(),
        rp::Existing::Valid(m) => m,
    };
    if s.get("run_id").and_then(Value::as_str) != Some(run_id) {
        return Ok(());
    }
    s.insert("planning_stuck".into(), json!({"marker": MARKER, "reason": reason}));
    let s = migrate(s)?;
    write_state(store, s, "gjc ralplan planning-stuck")
}

// ───────────────────────────── final 게시 ─────────────────────────────

/// 활성 final은 승인 대기일 뿐 끝난 단계가 아니다(원본 `phaseLock` 판정).
fn phase_locked(s: &Map<String, Value>) -> bool {
    let phase = s.get("current_phase").and_then(Value::as_str).map(str::trim).unwrap_or("");
    PHASE_LOCK.contains(&phase) && (phase != "final" || s.get("active") == Some(&Value::Bool(false)))
}

/// 원장의 마지막 final 줄의 해시.
fn last_final_sha(store: &Store, run_id: &str) -> Res<Option<String>> {
    let Some(raw) = load_index(store, run_id).raw else { return Ok(None) };
    let mut last = None;
    for v in json_lines(&raw) {
        let v = v.map_err(|()| fail(2, "final publication index is malformed"))?;
        if v.get("stage").and_then(Value::as_str) == Some("final")
            && let Some(sha) = v.get("sha256").and_then(Value::as_str)
        {
            last = Some(sha.to_string());
        }
    }
    Ok(last)
}

/// 원본 `markRalplanFinalPublicationPending`: final 게시를 시작했다는 표지를 상태에 남긴다.
/// `recovery`(중복 영수증의 복구)는 지금 실행의 투영만 고치며, 고칠 수 없으면 `false`.
fn mark_final_pending(store: &Store, session_id: &str, run_id: &str, publication_id: &str, sha: &str, recovery: bool) -> Res<bool> {
    let _lock = super::state_lock::hold(&store.mode_path(SKILL))?;
    let (mut s, valid) = match rp::read_existing(&store.mode_path(SKILL)) {
        rp::Existing::Corrupt(e) => return Err(fail(2, format!("existing ralplan state is corrupt or tampered ({e})"))),
        rp::Existing::Absent => (Map::new(), false),
        rp::Existing::Valid(m) => (m, true),
    };
    let locked = phase_locked(&s);
    let same_run = s.get("run_id").and_then(Value::as_str) == Some(run_id);
    if recovery {
        if locked || (valid && !same_run) {
            return Ok(false);
        }
        if let Some(pending) = s.get("final_publication_pending") {
            let matches = pending.as_object().is_some_and(|p| p.get("run_id").and_then(Value::as_str) == Some(run_id) && p.get("final_sha256").and_then(Value::as_str) == Some(sha));
            if !matches {
                return Ok(false);
            }
        }
        if last_final_sha(store, run_id)?.as_deref() != Some(sha) {
            return Ok(false);
        }
    } else if same_run && locked {
        return Err(fail(2, "cannot publish a new final after the Ralplan run reached a locked phase"));
    }
    if !same_run {
        s.shift_remove("planning_stuck");
        s.shift_remove("auto_handoff");
        if s.contains_key("run_id") {
            for k in ["handoff_from", "handoff_at", "upstream_handoff_at"] {
                s.shift_remove(k);
            }
        }
        s.shift_remove("final_admission_phase_transition");
    }
    s.insert("skill".into(), json!(SKILL));
    s.insert("version".into(), json!(2));
    s.insert("session_id".into(), json!(session_id));
    s.insert("run_id".into(), json!(run_id));
    s.insert("active".into(), json!(true));
    s.insert("current_phase".into(), json!("final"));
    let started_at = now_iso();
    s.insert("updated_at".into(), json!(started_at));
    s.insert("final_publication_pending".into(), json!({"run_id": run_id, "publication_id": publication_id, "final_sha256": sha, "started_at": started_at}));
    let s = migrate(s)?;
    write_state(store, s, "gjc ralplan final-pending")?;
    Ok(true)
}

/// 원본 `persistRalplanFinalAdmission`: 게시 표지를 지우고 자동 인계 판정을 상태에 적는다.
/// (원본의 "이미 같은 판정이면 쓰지 않음" 분기는 게시 표지가 있는 동안 닿을 수 없어 옮기지 않았다.)
fn persist_final_admission(store: &Store, run_id: &str, admission: Value, publication_id: &str, sha: &str) -> Res<()> {
    let _lock = super::state_lock::hold(&store.mode_path(SKILL))?;
    let mut s = match rp::read_existing(&store.mode_path(SKILL)) {
        rp::Existing::Corrupt(e) => return Err(fail(2, format!("existing ralplan state is corrupt or tampered ({e}); refusing to record final admission"))),
        rp::Existing::Absent => Map::new(),
        rp::Existing::Valid(m) => m,
    };
    if s.get("run_id").and_then(Value::as_str) != Some(run_id) || phase_locked(&s) {
        return Ok(());
    }
    let pending = s.get("final_publication_pending").and_then(Value::as_object);
    let ours = pending.is_some_and(|p| {
        p.get("publication_id").and_then(Value::as_str) == Some(publication_id) && p.get("final_sha256").and_then(Value::as_str) == Some(sha) && p.get("run_id").and_then(Value::as_str) == Some(run_id)
    });
    if !ours {
        return Err(fail(2, "final publication was superseded by a concurrent writer"));
    }
    if last_final_sha(store, run_id)?.as_deref() != Some(sha) {
        return Err(fail(2, "final publication index does not match the active writer"));
    }
    s.insert("auto_handoff".into(), admission);
    s.shift_remove("final_publication_pending");
    let s = migrate(s)?;
    write_state(store, s, "gjc ralplan final-admission")
}

fn pending_approval_path(store: &Store, run_id: &str) -> PathBuf {
    run_dir(store, run_id).join("pending-approval.md")
}

/// 원본 `ensureFinalPendingApproval`: 중복 final도 바이트가 같은 승인 대기 사본을 갖게 한다.
fn ensure_pending_approval(store: &Store, r: &Resolved, stage_path: &str, stage_sha: &str) -> Res<()> {
    let pending = pending_approval_path(store, &r.run_id);
    let stage_bytes = fs::read(stage_path).map_err(|e| fail(1, di_stage::errno_text(&e, "open", Path::new(stage_path))))?;
    let actual = sha256_hex(&stage_bytes);
    if actual != stage_sha {
        return Err(fail(2, format!("refusing to deduplicate ralplan final stage {}: stage artifact sha256 mismatch at {stage_path} (ledger sha256={stage_sha}, artifact sha256={actual}).", r.stage_n)));
    }
    match fs::read(&pending) {
        Ok(bytes) if bytes == stage_bytes => Ok(()),
        Ok(bytes) => Err(fail(2, format!("refusing to deduplicate ralplan final stage {}: pending approval content mismatch at {} (stage sha256={actual}, pending sha256={}).", r.stage_n, display(&pending), sha256_hex(&bytes)))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            write_text_atomic(&pending, &String::from_utf8_lossy(&stage_bytes))?;
            artifact_audit(store, &pending);
            Ok(())
        }
        Err(e) => Err(fail(1, di_stage::errno_text(&e, "open", &pending))),
    }
}

// ───────────────────────────── 역할 메타·차선 판정 ─────────────────────────────

/// 원본 `PersistedRoleStateUpdate`.
struct RoleState {
    role: &'static str,
    subagent_id: Option<String>,
    resumable: Option<bool>,
    fallback: Option<(String, String, u64, Option<String>)>,
}

/// 원본 `LaneVerdictUpdate`.
struct LaneVerdict {
    lane: &'static str,
    verdict: String,
    stage_n: u64,
}

fn role_flags(role: &str) -> (&'static str, &'static str) {
    match role {
        "planner" => ("--planner-id", "--planner-resumable"),
        "architect" => ("--architect-id", "--architect-resumable"),
        _ => ("--critic-id", "--critic-resumable"),
    }
}

/// 원본 `roleStateFlagValue`: 플래그만 있고 값이 없으면 거절한다.
fn role_flag_value<'a>(args: &'a [String], flag: &str) -> Res<Option<&'a str>> {
    let value = flag_value(args, flag);
    if value.is_none() && has_flag(args, flag) {
        return Err(fail(2, format!("missing value for {flag}.")));
    }
    Ok(value)
}

/// 원본 `SUBAGENT_ID_RE` = `^[A-Za-z0-9][A-Za-z0-9._-]{0,79}$`.
fn assert_subagent_id(value: &str, label: &str) -> Res<()> {
    let mut chars = value.chars();
    let ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric()) && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) && value.len() <= 80;
    if ok { Ok(()) } else { Err(fail(2, format!("invalid {label}: {value}"))) }
}

/// 원본 `parsePersistedRoleStateArgs`.
fn parse_role_state(args: &[String], stage: &str) -> Res<Option<RoleState>> {
    let role: Option<&'static str> = match stage {
        "planner" | "revision" => Some("planner"),
        "architect" => Some("architect"),
        "critic" => Some("critic"),
        _ => None,
    };
    for candidate in ["planner", "architect", "critic"] {
        let (id, resumable) = role_flags(candidate);
        let supplied = if has_flag(args, id) { Some(id) } else if has_flag(args, resumable) { Some(resumable) } else { None };
        if let Some(flag) = supplied.filter(|_| Some(candidate) != role) {
            let expected = if candidate == "planner" { "planner or revision" } else { candidate };
            return Err(fail(2, format!("{flag} is only valid with --stage {expected} (received {stage}).")));
        }
    }
    let fallback_flags = ["--fallback-reason", "--fallback-attempted-id", "--fallback-stage-n", "--fallback-receipt-path"];
    let Some(role) = role else {
        if fallback_flags.iter().any(|f| has_flag(args, f)) {
            return Err(fail(2, format!("--fallback-reason is only valid with --stage planner, revision, architect, or critic (received {stage}).")));
        }
        return Ok(None);
    };
    let (id_flag, resumable_flag) = role_flags(role);
    let subagent = role_flag_value(args, id_flag)?;
    let resumable = role_flag_value(args, resumable_flag)?;
    let reason = role_flag_value(args, "--fallback-reason")?;
    let attempted = role_flag_value(args, "--fallback-attempted-id")?;
    let stage_n = role_flag_value(args, "--fallback-stage-n")?;
    let receipt = role_flag_value(args, "--fallback-receipt-path")?;
    if [subagent, resumable, reason, attempted, stage_n, receipt].iter().all(Option::is_none) {
        return Ok(None);
    }
    let mut update = RoleState { role, subagent_id: None, resumable: None, fallback: None };
    if let Some(id) = subagent {
        assert_subagent_id(id, id_flag)?;
        update.subagent_id = Some(id.to_string());
    }
    if let Some(raw) = resumable {
        update.resumable = Some(match raw {
            "true" => true,
            "false" => false,
            _ => return Err(fail(2, format!("invalid {resumable_flag}: {raw}. Expected \"true\" or \"false\"."))),
        });
    }
    if [reason, attempted, stage_n, receipt].iter().any(Option::is_some) {
        let Some(reason) = reason.filter(|r| !r.is_empty()) else {
            return Err(fail(2, format!("--fallback-reason is required when recording {role} fallback metadata.")));
        };
        if !FALLBACK_REASONS.contains(&reason) {
            return Err(fail(2, format!("invalid --fallback-reason: {reason}. Expected one of: {}.", FALLBACK_REASONS.join(", "))));
        }
        let Some(attempted) = attempted else {
            return Err(fail(2, format!("--fallback-attempted-id is required when recording {role} fallback metadata.")));
        };
        assert_subagent_id(attempted, "--fallback-attempted-id")?;
        let Some(stage_n) = stage_n else {
            return Err(fail(2, format!("--fallback-stage-n is required when recording {role} fallback metadata.")));
        };
        let n = parse_stage_n(Some(stage_n))?;
        let receipt = match receipt {
            Some(r) if r.trim().is_empty() => return Err(fail(2, "--fallback-receipt-path must not be empty.")),
            r => r.map(str::to_string),
        };
        update.fallback = Some((reason.to_string(), attempted.to_string(), n, receipt));
    }
    Ok(Some(update))
}

/// 원본 `parseLaneVerdictArgs`.
fn parse_lane_verdict(args: &[String], stage: &str, stage_n: u64) -> Res<Option<LaneVerdict>> {
    let Some(raw) = role_flag_value(args, "--lane-verdict")? else { return Ok(None) };
    let (lane, allowed): (&'static str, [&str; 3]) = match stage {
        "architect" => ("architect", ["CLEAR", "WATCH", "BLOCK"]),
        "critic" => ("critic", ["OKAY", "ITERATE", "REJECT"]),
        _ => return Err(fail(2, format!("--lane-verdict is only valid with --stage architect or critic (received {stage})."))),
    };
    let verdict = raw.trim().to_uppercase();
    if !allowed.contains(&verdict.as_str()) {
        return Err(fail(2, format!("invalid --lane-verdict for {stage}: {raw}. Expected one of: {}.", allowed.join(", "))));
    }
    Ok(Some(LaneVerdict { lane, verdict, stage_n }))
}

/// 원본 `persistedRoleStatePayload`.
fn role_payload(u: &RoleState) -> Map<String, Value> {
    let p = u.role;
    let mut m = Map::new();
    if let Some(id) = &u.subagent_id {
        m.insert(if p == "planner" { "planner_subagent_id".into() } else { format!("{p}_id") }, json!(id));
    }
    if let Some(r) = u.resumable {
        m.insert(format!("{p}_resumable"), json!(r));
    }
    if let Some((reason, attempted, n, receipt)) = &u.fallback {
        m.insert(format!("{p}_fallback_reason"), json!(reason));
        m.insert(format!("{p}_fallback_attempted_id"), json!(attempted));
        m.insert(format!("{p}_fallback_stage_n"), json!(n));
        if let Some(r) = receipt {
            m.insert(format!("{p}_fallback_receipt_path"), json!(r));
        }
    }
    m
}

/// 원본 `applyPersistedRoleStateUpdate`·`applyLaneVerdictUpdate`의 공통 몸통.
fn merge_into_state(store: &Store, fields: Map<String, Value>, command: &str, expected_run: Option<&str>) -> Res<bool> {
    let _lock = super::state_lock::hold(&store.mode_path(SKILL))?;
    let mut s = read_state_for_mutation(store)?;
    if let Some(run) = expected_run.filter(|r| s.get("run_id").and_then(Value::as_str) != Some(*r)) {
        let _ = run;
        return Ok(false);
    }
    for (k, v) in fields {
        s.insert(k, v);
    }
    if !s.get("skill").is_some_and(Value::is_string) {
        s.insert("skill".into(), json!(SKILL));
    }
    if !s.get("active").is_some_and(Value::is_boolean) {
        s.insert("active".into(), json!(true));
    }
    if !s.get("current_phase").is_some_and(Value::is_string) {
        s.insert("current_phase".into(), json!("planner"));
    }
    let s = migrate(s)?;
    write_state(store, s, command)?;
    Ok(true)
}

fn apply_role_state(store: &Store, u: &RoleState, expected_run: Option<&str>) -> Res<bool> {
    merge_into_state(store, role_payload(u), &format!("gjc ralplan {}-state", u.role), expected_run)
}

fn apply_lane_verdict(store: &Store, u: &LaneVerdict, expected_run: Option<&str>) -> Res<bool> {
    let mut m = Map::new();
    m.insert("last_review_verdict".into(), json!(u.verdict));
    m.insert("last_review_verdict_lane".into(), json!(u.lane));
    m.insert("last_review_verdict_stage_n".into(), json!(u.stage_n));
    merge_into_state(store, m, "gjc ralplan lane-verdict", expected_run)
}

// ───────────────────────────── 설정 ─────────────────────────────

/// 원본 `resolveWorkflowSetting`(엄격 정책): 프로젝트 `.gjc/config.yml` → 에이전트 `config.yml` → 기본값.
/// 잘못된 명시값은 아래 층으로 넘어가지 않고 종료 2로 거절한다.
fn resolve_setting<T>(root: &Path, key: &str, parse: impl Fn(&Value) -> Option<T>, expected: &str, default: T) -> Res<(T, String)> {
    resolve_setting_with_agent_dir(root, None, key, parse, expected, default)
}

fn resolve_setting_with_agent_dir<T>(root: &Path, agent_dir: Option<&Path>, key: &str, parse: impl Fn(&Value) -> Option<T>, expected: &str, default: T) -> Res<(T, String)> {
    let invalid = |path: &Path, reason: String| fail(2, format!("invalid ralplan settings at {}: {reason}", display(path)));
    // 엄격 정책은 키가 있거나 잘못된 첫 층에서 끝난다.
    match setting_layers(root, agent_dir, key).into_iter().next() {
        Some(Layer::Value(path, value)) => match parse(&value) {
            Some(v) => Ok((v, display(&fs::canonicalize(&path).unwrap_or(path)))),
            None => Err(invalid(&path, expected.to_string())),
        },
        Some(Layer::Invalid(path, reason)) => Err(invalid(&path, reason)),
        None => Ok((default, "default".into())),
    }
}

/// 원본 `resolveWorkflowSetting`(기본 `continue` 정책, 세션별 `agent_dir` 지원):
/// 읽을 수 없거나 잘못된 층은 건너뛰고 아래 층·기본값으로 간다.
/// 출처는 쓰인 파일의 실제 경로, 기본값이면 `"default"`.
pub(super) fn resolve_setting_lenient_with_agent_dir<T>(root: &Path, agent_dir: Option<&Path>, key: &str, parse: impl Fn(&Value) -> Option<T>) -> Option<(T, String)> {
    setting_layers(root, agent_dir, key).into_iter().find_map(|layer| match layer {
        Layer::Value(path, value) => parse(&value).map(|v| (v, display(&fs::canonicalize(&path).unwrap_or(path)))),
        Layer::Invalid(..) => None,
    })
}

/// 설정 한 층의 결과: 키가 있는 층(숫자 글은 원본처럼 숫자로 바꿔 둔다)이나 잘못된 층. 키가 없는 층은 빠진다.
enum Layer {
    Value(PathBuf, Value),
    Invalid(PathBuf, String),
}

/// 원본 `resolveWorkflowSetting`의 층 읽기(`extractWorkflowSetting` 중첩 형식만).
fn setting_layers(root: &Path, agent_dir: Option<&Path>, key: &str) -> Vec<Layer> {
    let agent_dir = agent_dir.map(Path::to_path_buf).or_else(|| gjc_session::paths::Paths::from_env().ok().map(|p| p.agent_dir().to_path_buf()));
    let mut candidates = vec![root.join(".gjc").join("config.yml")];
    if let Some(dir) = agent_dir {
        candidates.push(dir.join("config.yml"));
    }
    let mut layers = Vec::new();
    for path in candidates {
        let raw = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                let reason = e.to_string();
                layers.push(Layer::Invalid(path, reason));
                continue;
            }
        };
        if raw.trim().is_empty() {
            continue;
        }
        let Ok(parsed) = serde_yaml_ng::from_str::<Value>(&raw) else {
            layers.push(Layer::Invalid(path, "malformed YAML".into()));
            continue;
        };
        let Some(doc) = parsed.as_object() else {
            let kind = match &parsed {
                Value::Null => "null",
                Value::Array(_) => "an array",
                Value::String(_) => "string",
                Value::Number(_) => "number",
                Value::Bool(_) => "boolean",
                Value::Object(_) => "object",
            };
            layers.push(Layer::Invalid(path, format!("expected a settings mapping, got {kind}")));
            continue;
        };
        let mut current: Option<&Value> = None;
        let mut malformed = false;
        let segments: Vec<&str> = key.split('.').collect();
        if let Some(gjc) = doc.get("gjc") {
            if gjc.is_object() {
                current = Some(gjc);
                for (i, seg) in segments.iter().enumerate().skip(1) {
                    match current.and_then(|c| c.get(*seg)) {
                        None => {
                            current = None;
                            break;
                        }
                        Some(next) => {
                            if i < segments.len() - 1 && !next.is_object() {
                                malformed = true;
                                current = None;
                                break;
                            }
                            current = Some(next);
                        }
                    }
                }
            } else {
                malformed = true;
            }
        }
        if malformed {
            layers.push(Layer::Invalid(path, format!("expected a settings mapping for {key}, got a non-mapping parent")));
            continue;
        }
        let Some(value) = current else { continue };
        // 원본: 숫자 키의 따옴표 숫자 글(`"7"`)은 파서 앞에서 숫자로 바꾼다(열거 키에는 영향 없음).
        let coerced = match value {
            Value::String(t) if !t.trim().is_empty() => crate::subcmd::config::js_to_number(t).filter(|f| f.is_finite()).map(js_value).unwrap_or_else(|| value.clone()),
            other => other.clone(),
        };
        layers.push(Layer::Value(path, coerced));
    }
    layers
}

/// JS 숫자를 JSON 값으로: 정수면 정수로 적어 `1`이 `1.0`이 되지 않게 한다.
pub(super) fn js_value(f: f64) -> Value {
    if f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0 { json!(f as i64) } else { json!(f) }
}

/// 원본 `parseBoundedPositiveInteger`를 쓰는 횟수 설정(숫자 글 변환은 `setting_layers`가 한다).
fn resolve_count(root: &Path, key: &str, limit: u64, default: u64) -> Res<(u64, String)> {
    let parse = |value: &Value| value.as_f64().filter(|f| f.fract() == 0.0 && *f >= 1.0 && *f <= limit as f64).map(|f| f as u64);
    resolve_setting(root, key, parse, &format!("expected {key} to be an integer between 1 and {limit}"), default)
}

/// 원본 `resolveRalplanAutoHandoff`: 설정 `gjc.ralplan.autoHandoff`와 막힘 여부로 자동 인계 판정을 만든다.
fn resolve_auto_handoff(root: &Path, planning_stuck: bool) -> Res<Value> {
    resolve_auto_handoff_for_session(root, None, planning_stuck)
}

pub(super) fn resolve_auto_handoff_for_session(root: &Path, agent_dir: Option<&Path>, planning_stuck: bool) -> Res<Value> {
    let parse = |v: &Value| v.as_str().filter(|t| matches!(*t, "off" | "ultragoal" | "autoresearch")).map(str::to_string);
    let (target, source) = resolve_setting_with_agent_dir(root, agent_dir, "gjc.ralplan.autoHandoff", parse, "expected gjc.ralplan.autoHandoff to be one of off, ultragoal, autoresearch", "off".to_string())?;
    let admission = json!({"configuredTarget": target, "effectiveTarget": target, "degradationReason": null, "source": source});
    Ok(stuck_override(admission, planning_stuck))
}

/// 원본 `applyRalplanPlanningStuckOverride`(+ `resolveRalplanAutoHandoffTarget`의 막힘 처리).
fn stuck_override(mut admission: Value, planning_stuck: bool) -> Value {
    if planning_stuck && let Some(m) = admission.as_object_mut() {
        m.insert("effectiveTarget".into(), json!("off"));
        m.insert("degradationReason".into(), json!("planning_stuck"));
    }
    admission
}

// ───────────────────────────── 상한 ─────────────────────────────

fn count_on_disk(store: &Store, run_id: &str, stages: &[&str]) -> Res<Vec<u64>> {
    let entries = match fs::read_dir(run_dir(store, run_id)) {
        Ok(d) => d,
        Err(_) => return Ok(vec![0; stages.len()]),
    };
    let mut counts = vec![0; stages.len()];
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(rest) = name.strip_prefix("stage-").and_then(|r| r.strip_suffix(".md")) else { continue };
        let Some((digits, stage)) = rest.split_once('-') else { continue };
        if digits.len() < 2 || !digits.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Some(i) = stages.iter().position(|s| *s == stage) {
            counts[i] += 1;
        }
    }
    Ok(counts)
}

/// 원본 `evaluateRalplanIterationCap`: 막히면 이유.
fn iteration_cap(rows: &[Row], stage: &str, max: u64, floor: u64) -> Result<(), (u64, u64, String)> {
    let from_index = summarize(rows).0;
    let current = from_index.max(floor);
    if !OPENERS.contains(&stage) {
        return Ok(());
    }
    let projected = current + 1;
    if projected > max {
        let note = if floor > from_index { format!(" (ledger under-count: index={from_index}, on-disk openers={floor})") } else { String::new() };
        return Err((current, projected, format!("ralplan consensus iteration cap exceeded: opening {stage} would start iteration {projected} (max {max}){note}")));
    }
    Ok(())
}

/// 원본 `evaluateRalplanReviewLaneBudget`의 판정.
struct LaneDecision {
    lane: Option<&'static str>,
    current: u64,
    projected: u64,
    final_slot: bool,
    rejected: Option<String>,
}

fn lane_budget(rows: &[Row], stage: &str, max: u64, on_disk: (u64, u64)) -> LaneDecision {
    let lane: &'static str = match stage {
        "architect" => "architect",
        "critic" => "critic",
        _ => return LaneDecision { lane: None, current: 0, projected: 0, final_slot: false, rejected: None },
    };
    let mut seen = std::collections::HashSet::new();
    let deduped: Vec<Row> = rows.iter().filter(|r| r.stage_n.is_none_or(|n| seen.insert(format!("{}\0{}", r.stage, js_number(n))))).cloned().collect();
    let (iteration, current_stages) = summarize(&deduped);
    let index_current = current_stages.iter().filter(|s| *s == lane).count() as u64;
    let parsed_total = deduped.iter().filter(|r| r.stage == lane).count() as u64;
    let disk_total = if lane == "architect" { on_disk.0 } else { on_disk.1 };
    let excess = disk_total.saturating_sub(parsed_total);
    let current = index_current + excess;
    let projected = current + 1;
    let note = if excess > 0 { format!(" (ledger under-count: parsed {lane} rows={parsed_total}, on-disk {lane} artifacts={disk_total})") } else { String::new() };
    let rejected = (projected > max).then(|| format!("ralplan review lane budget exceeded: {lane} pass {projected} of max {max} in consensus iteration {}{note}", iteration.max(1)));
    LaneDecision { lane: Some(lane), current, projected, final_slot: rejected.is_none() && projected == max, rejected }
}

fn stuck_outcome(json_out: bool, payload: Value, detail: String) -> CliOutcome {
    let stdout = if json_out { format!("{}\n", serde_json::to_string_pretty(&payload).unwrap_or_default()) } else { format!("{MARKER}\n") };
    CliOutcome { code: 3, stdout, stderr: detail }
}

// ───────────────────────────── 인자 ─────────────────────────────

/// 원본 `ResolvedArtifactArgs`.
struct Resolved {
    stage: &'static str,
    stage_n: u64,
    run_id: String,
    artifact: String,
    session_id: String,
    json: bool,
}

/// 원본 `decodeSessionSegment`(퍼센트 해독).
fn decode_session(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = segment.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// 원본 `findExistingRalplanRunOwners`: 그 실행을 가진 세션들(이름순).
fn run_owners(root: &Path, run_id: &str) -> Vec<String> {
    let Ok(entries) = fs::read_dir(root.join(".gjc")) else { return Vec::new() };
    let mut owners: Vec<String> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let id = decode_session(name.strip_prefix("_session-").filter(|s| !s.is_empty())?)?;
            if id.trim().is_empty() {
                return None;
            }
            let store = Store::new(root, &id);
            let owns_state = matches!(rp::read_existing(&store.mode_path(SKILL)), rp::Existing::Valid(m) if m.get("run_id").and_then(Value::as_str).map(str::trim) == Some(run_id));
            (owns_state || run_dir(&store, run_id).is_dir()).then_some(id)
        })
        .collect();
    owners.sort();
    owners
}

/// 원본 `resolveArtifactSessionId`.
fn resolve_artifact_session(args: &[String], root: &Path, env_session: Option<&str>, explicit_run: Option<&str>) -> Res<String> {
    let current = rp::resolve_session(args, env_session)?;
    let Some(run) = explicit_run else { return Ok(current) };
    let owners = run_owners(root, run);
    match owners.as_slice() {
        [] => Ok(current),
        [owner] => {
            if flag_value(args, "--session-id").is_some() && current != *owner {
                return Err(fail(2, format!("ralplan run {run} is owned by session {owner}, not {current}")));
            }
            Ok(owner.clone())
        }
        _ => Err(fail(2, format!("ralplan run {run} has multiple owner sessions ({}); repair the fragmented run before writing", owners.join(", ")))),
    }
}

/// 원본 `readConfinedArtifactFile`: 심링크를 따르지 않고 열어, 실제 파일이 호출 폴더 안인지 본다.
fn read_confined(candidate: &Path, confine: &Path) -> Res<String> {
    let shown = display(candidate);
    let real_root = fs::canonicalize(confine).map_err(|e| fail(2, format!("failed to read --artifact {shown}: {}", di_stage::errno_text(&e, "realpath", confine))))?;
    let mut file = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(candidate).map_err(|e| fail(2, format!("failed to read --artifact {shown}: {}", di_stage::errno_text(&e, "open", candidate))))?;
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Err(fail(2, format!("ralplan --artifact is not a regular file: {shown}")));
    }
    let identity = fs::canonicalize(candidate).map_err(|_| fail(2, format!("ralplan --artifact identity could not be established: {shown}")))?;
    if !identity.starts_with(&real_root) {
        return Err(fail(2, format!("ralplan --artifact path escapes the invoking cwd: {shown}")));
    }
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(|e| fail(2, format!("failed to read --artifact {shown}: {e}")))?;
    Ok(text)
}

/// 원본 `resolveArtifactContent`: 파일이면 그 내용, 아니면 인자 글 그대로.
fn artifact_content(raw: &str, cwd: &Path, confine: Option<&Path>) -> Res<String> {
    if restricted_role_bash() {
        return Ok(raw.to_string());
    }
    let candidate = rp::normalize(&cwd.join(raw));
    match fs::metadata(&candidate) {
        Ok(m) if m.is_file() => match confine {
            Some(root) => read_confined(&candidate, root),
            None => fs::read_to_string(&candidate).map_err(|e| fail(2, format!("failed to read --artifact {}: {e}", display(&candidate)))),
        },
        Ok(_) => Ok(raw.to_string()),
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Ok(raw.to_string()),
        Err(e) => Err(fail(2, format!("failed to read --artifact {}: {}", display(&candidate), di_stage::errno_text(&e, "stat", &candidate)))),
    }
}

/// 원본 `resolveArtifactArgs`.
fn resolve_args(args: &[String], root: &Path, cwd: &Path, confine: Option<&Path>, env_session: Option<&str>) -> Res<Resolved> {
    let Some(stage) = flag_value(args, "--stage").filter(|s| !s.is_empty()) else { return Err(fail(2, "--stage is required for ralplan --write")) };
    let Some(stage) = KNOWN_STAGES.iter().find(|s| **s == stage).copied() else {
        return Err(fail(2, format!("unknown --stage: {stage}. Expected one of: {}.", KNOWN_STAGES.join(", "))));
    };
    let stage_n = parse_stage_n(flag_value(args, "--stage_n"))?;
    let raw_artifact = flag_value(args, "--artifact");
    let env_name = flag_value(args, "--artifact-env");
    let sources: Vec<&str> = [raw_artifact, env_name].into_iter().flatten().collect();
    if sources.is_empty() || sources.contains(&"") {
        return Err(fail(2, "--artifact or --artifact-env is required for ralplan --write"));
    }
    if sources.len() > 1 {
        return Err(fail(2, "--artifact and --artifact-env are mutually exclusive"));
    }
    if env_name.is_some_and(|n| n != ARTIFACT_ENV) {
        return Err(fail(2, format!("--artifact-env must be {ARTIFACT_ENV}")));
    }
    let explicit_run = flag_value(args, "--run-id").map(str::trim).filter(|s| !s.is_empty());
    if let Some(run) = explicit_run {
        rp::assert_safe_component(run, "run-id")?;
    }
    let session_id = resolve_artifact_session(args, root, env_session, explicit_run)?;
    rp::assert_safe_component(&session_id, "session-id")?;
    let store = Store::new(root, &session_id);
    let active_run = match rp::read_existing(&store.mode_path(SKILL)) {
        rp::Existing::Valid(m) => match m.get("run_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            Some(r) => {
                rp::assert_safe_component(r, "run-id")?;
                Some(r.to_string())
            }
            None => None,
        },
        _ => None,
    };
    let run_id = explicit_run.map(str::to_string).or(active_run).unwrap_or_else(|| session_id.clone());
    rp::assert_safe_component(&run_id, "run-id")?;
    let artifact = match (env_name, raw_artifact) {
        (Some(_), _) => std::env::var(ARTIFACT_ENV).unwrap_or_default(),
        (None, Some(raw)) => artifact_content(raw, cwd, confine)?,
        (None, None) => String::new(),
    };
    if artifact.is_empty() {
        return Err(fail(2, "artifact content is empty"));
    }
    Ok(Resolved { stage, stage_n, run_id, artifact, session_id, json: has_flag(args, "--json") })
}

/// 원본 `assertPathUnderRepositoryBinding`.
fn assert_under_binding(binding: &Map<String, Value>, target: &str, cwd: &Path) -> Res<()> {
    let root_raw = binding.get("worktreeRoot").and_then(Value::as_str).unwrap_or("");
    let root = fs::canonicalize(root_raw).unwrap_or_else(|_| rp::normalize(Path::new(root_raw)));
    let base = match binding.get("relativeSubdir").and_then(Value::as_str) {
        Some(sub) => fs::canonicalize(root.join(sub)).unwrap_or_else(|_| rp::normalize(&root.join(sub))),
        None => root.clone(),
    };
    let candidate = if Path::new(target).is_absolute() { rp::normalize(Path::new(target)) } else { rp::normalize(&base.join(target)) };
    let resolved = fs::canonicalize(&candidate).unwrap_or(candidate);
    let _ = cwd;
    if !resolved.starts_with(&root) {
        return Err(fail(2, format!("ralplan repository binding rejected: Path escapes bound repository root: {target} (root={})", display(&root))));
    }
    Ok(())
}

/// 원본 `scrubRalplanPersistedBody`: 줄바꿈으로 끝나게 하고 자격 증명 모양을 가린다. 처분 문서는 구조를 지키며 가린다.
fn scrub_body(stage: &str, content: &str) -> Res<String> {
    let normalized = if content.ends_with('\n') { content.to_string() } else { format!("{content}\n") };
    if stage == "disposition" {
        return scrub_disposition(&normalized);
    }
    let scrubbed = redact_imported_text(&normalized).value;
    Ok(if scrubbed.ends_with('\n') { scrubbed } else { format!("{scrubbed}\n") })
}

/// 원본 `normalizeDispositionArtifact`: 처분 문서를 검증하고 원장과 같은 회차 출처를 확인해 정규 형태로 바꾼다.
fn normalize_disposition(raw: &str, stage_n: u64, index_raw: Option<&str>) -> Res<String> {
    let mut indexed = conflicts::IndexedArtifacts::new();
    for v in index_raw.map(json_lines).into_iter().flatten().flatten() {
        let Some(o) = v.as_object() else { continue };
        let (Some(stage), Some(n), Some(path), Some(sha)) = (o.get("stage").and_then(Value::as_str), o.get("stage_n").and_then(Value::as_f64), o.get("path").and_then(Value::as_str), o.get("sha256").and_then(Value::as_str)) else { continue };
        if n.fract() != 0.0 || n < 0.0 {
            continue;
        }
        indexed.insert((stage.to_string(), n as u64), (path.to_string(), sha.to_string()));
    }
    let provenance = conflicts::Provenance { expected_stage_n: stage_n, indexed: &indexed };
    conflicts::parse(raw, Some(&provenance)).map(|doc| conflicts::serialize(&doc)).map_err(|e| fail(2, format!("invalid ralplan disposition artifact: {e}")))
}

fn scrub_text(value: &str) -> String {
    redact_imported_text(value).value
}

/// 원본 `canonicalDispositionId`: 가린 뒤 다듬은 값. 비면 식별자가 아니다.
fn canonical_id(value: &str) -> Res<String> {
    let canonical = scrub_text(value).trim().to_string();
    if canonical.is_empty() {
        return Err(fail(2, "refusing to persist ralplan disposition: credential scrub removed an identifier"));
    }
    Ok(canonical)
}

/// 원본 `scrubDispositionDocument`: 글을 가리고 충돌 id를 가린 지적·대상 id로 다시 만든다. 다시 읽히지 않으면 거절한다.
fn scrub_disposition(normalized: &str) -> Res<String> {
    let mut doc = conflicts::parse(normalized, None).map_err(|e| fail(1, e))?;
    let mut finding_ids = std::collections::HashMap::new();
    for f in &doc.findings {
        finding_ids.insert(f.finding_id.clone(), canonical_id(&f.finding_id)?);
    }
    let mut target_ids = std::collections::HashMap::new();
    let mut originals: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for f in &doc.findings {
        let canonical = canonical_id(&f.target_id)?;
        if originals.get(&canonical).is_some_and(|prior| *prior != f.target_id) {
            return Err(fail(2, "refusing to persist ralplan disposition: distinct target ids collapse after credential scrub"));
        }
        originals.insert(canonical.clone(), f.target_id.clone());
        target_ids.insert(f.target_id.clone(), canonical);
    }
    let prior: Vec<(String, String, [String; 2])> = doc.conflicts.iter().map(|c| (c.conflict_id.clone(), c.target_id.clone(), c.finding_ids.clone())).collect();
    for f in &mut doc.findings {
        if let Some(id) = finding_ids.get(&f.finding_id) {
            f.finding_id = id.clone();
        }
        if let Some(id) = target_ids.get(&f.target_id) {
            f.target_id = id.clone();
        }
        f.evidence = scrub_text(&f.evidence);
        if let Some(owner) = &f.proposed_owner {
            f.proposed_owner = Some(scrub_text(owner));
        }
    }
    for d in &mut doc.dispositions {
        let Some((_, target, ids)) = prior.iter().find(|(id, _, _)| *id == d.conflict_id) else {
            return Err(fail(2, "refusing to persist ralplan disposition: conflict id did not survive scrub"));
        };
        let target = match target_ids.get(target) {
            Some(t) => t.clone(),
            None => canonical_id(target)?,
        };
        let mut mapped = Vec::with_capacity(2);
        for id in ids {
            mapped.push(match finding_ids.get(id) {
                Some(m) => m.clone(),
                None => canonical_id(id)?,
            });
        }
        mapped.sort();
        d.conflict_id = format!("conflict:{target}:{}:{}", mapped[0], mapped[1]);
        d.rationale = scrub_text(&d.rationale);
        d.decision_owner = scrub_text(&d.decision_owner);
        d.affected_sections = d.affected_sections.iter().map(|s| scrub_text(s)).collect();
        if let Some(at) = &d.dispositioned_at {
            d.dispositioned_at = Some(scrub_text(at));
        }
    }
    let rewritten = conflicts::reparse_without_conflicts(&doc).map_err(|e| fail(2, format!("refusing to persist ralplan disposition: credential scrub broke the document ({e})")))?;
    Ok(conflicts::serialize(&rewritten))
}

// ───────────────────────────── 명령 ─────────────────────────────

fn receipt_payload(r: &Resolved, path: &str, sha: &str, binding: &Map<String, Value>, created_at: &str) -> Map<String, Value> {
    let mut p = Map::new();
    p.insert("session_id".into(), json!(r.session_id));
    p.insert("run_id".into(), json!(r.run_id));
    p.insert("path".into(), json!(path));
    p.insert("stage".into(), json!(r.stage));
    p.insert("stage_n".into(), json!(r.stage_n));
    p.insert("sha256".into(), json!(sha));
    p.insert("repository_binding".into(), Value::Object(binding.clone()));
    p.insert("created_at".into(), json!(created_at));
    p
}

/// 원본 `buildDeduplicatedResult`.
#[allow(clippy::too_many_arguments)]
fn deduplicated(store: &Store, r: &Resolved, existing: &Existing, sha: &str, binding: &Map<String, Value>, lane: Option<&LaneVerdict>, role: Option<&RoleState>) -> CliOutcome {
    let mut p = receipt_payload(r, &existing.path, sha, binding, &existing.created_at);
    p.insert("deduplicated".into(), json!(true));
    if let Some(l) = lane {
        p.insert("lane_verdict".into(), json!({"lane": l.lane, "verdict": l.verdict}));
    }
    if let Some(u) = role {
        p.insert(format!("{}_state", u.role), Value::Object(role_payload(u)));
    }
    if r.stage == "final" {
        p.insert("pending_approval_path".into(), json!(display(&pending_approval_path(store, &r.run_id))));
        let stuck = read_planning_stuck(store, &r.run_id);
        p.insert("auto_handoff".into(), stuck_override(existing.auto_handoff.clone().unwrap_or_else(unavailable_admission), stuck));
    }
    let stdout = if r.json {
        format!("{}\n", serde_json::to_string_pretty(&Value::Object(p)).unwrap_or_default())
    } else {
        format!("ralplan {} stage {} already persisted at {} (identical content; no changes written).\n", r.stage, r.stage_n, existing.path)
    };
    CliOutcome { code: 0, stdout, stderr: String::new() }
}

fn index_path(store: &Store, run_id: &str) -> PathBuf {
    run_dir(store, run_id).join("index.jsonl")
}

/// 원본 `handleArtifactWrite`.
fn handle(args: &[String], cwd: &Path, env_session: Option<&str>) -> Res<CliOutcome> {
    let (root, explicit) = rp::resolve_target_root(args, cwd)?;
    if explicit {
        rp::assert_gjc_not_symlinked(&root)?;
    }
    let r = resolve_args(args, &root, cwd, explicit.then_some(cwd), env_session)?;
    let store = Store::new(&root, &r.session_id);
    // 원본: final 게시는 실행별 `final-publication` 잠금 안에서 처음부터 끝까지 한다.
    let _publication = if r.stage == "final" { Some(super::state_lock::hold(&run_dir(&store, &r.run_id).join("final-publication"))?) } else { None };
    let role = parse_role_state(args, r.stage)?;
    let lane = parse_lane_verdict(args, r.stage, r.stage_n)?;
    let binding = rp::enforce_binding(&root, &r.session_id, explicit)?;
    if let Some(raw) = flag_value(args, "--artifact").filter(|_| !restricted_role_bash() && !explicit) {
        let candidate = rp::normalize(&cwd.join(raw));
        if fs::metadata(&candidate).is_ok_and(|m| m.is_file()) {
            assert_under_binding(&binding, &display(&candidate), cwd)?;
        }
    }

    let index = load_index(&store, &r.run_id);
    let normalized = if r.stage == "disposition" { normalize_disposition(&r.artifact, r.stage_n, index.raw.as_deref())? } else { r.artifact.clone() };
    let content = scrub_body(r.stage, &normalized)?;
    let sha = sha256_hex(content.as_bytes());
    let is_final = r.stage == "final";

    if let Some(existing) = find_existing(index.raw.as_deref(), r.stage, r.stage_n) {
        if existing.sha != sha {
            return Err(overwrite_refusal(&r, &existing.path, &existing.sha, &sha));
        }
        if is_final {
            ensure_pending_approval(&store, &r, &existing.path, &existing.sha)?;
            let mut entry = json!({"stage": "final", "stage_n": r.stage_n, "path": existing.path, "created_at": existing.created_at, "sha256": existing.sha});
            if let (Some(auto), Some(m)) = (&existing.auto_handoff, entry.as_object_mut()) {
                m.insert("auto_handoff".into(), auto.clone());
            }
            append_index(&store, &index_path(&store, &r.run_id), &entry, index_key)?;
            // 산출물·원장 뒤, 상태 투영 앞에서 멈췄으면 투영을 고친다.
            if let Some(auto) = &existing.auto_handoff {
                let stuck = read_planning_stuck(&store, &r.run_id);
                let id = uuid::Uuid::new_v4().to_string();
                if mark_final_pending(&store, &r.session_id, &r.run_id, &id, &existing.sha, true)? {
                    persist_final_admission(&store, &r.run_id, stuck_override(auto.clone(), stuck), &id, &existing.sha)?;
                }
            }
        }
        return Ok(deduplicated(&store, &r, &existing, &sha, &binding, None, None));
    }

    let file = stage_file(&store, &r.run_id, r.stage, r.stage_n);
    match fs::read(&file) {
        Ok(bytes) => {
            let on_disk_sha = sha256_hex(&bytes);
            if on_disk_sha != sha {
                return Err(overwrite_refusal(&r, &display(&file), &on_disk_sha, &sha));
            }
            if is_final {
                ensure_pending_approval(&store, &r, &display(&file), &on_disk_sha)?;
            }
            // 원본 `repairMissingStageArtifactLedger`.
            let created_at = now_iso();
            let mut entry = json!({"stage": r.stage, "stage_n": r.stage_n, "path": display(&file), "created_at": created_at, "sha256": on_disk_sha});
            if let (true, Some(m)) = (is_final, entry.as_object_mut()) {
                m.insert("auto_handoff".into(), unavailable_admission());
            }
            let duplicate = append_index(&store, &index_path(&store, &r.run_id), &entry, index_key)?;
            let repaired = match duplicate.as_ref().and_then(Value::as_object).filter(|d| d.get("path").is_some_and(Value::is_string) && d.get("sha256").is_some_and(Value::is_string)) {
                Some(d) => Existing {
                    path: d["path"].as_str().unwrap_or("").to_string(),
                    sha: d["sha256"].as_str().unwrap_or("").to_string(),
                    created_at: d.get("created_at").and_then(Value::as_str).map(str::to_string).unwrap_or(created_at),
                    auto_handoff: is_final.then(|| parse_admission(d.get("auto_handoff")).unwrap_or_else(unavailable_admission)),
                },
                None => Existing { path: display(&file), sha: on_disk_sha.clone(), created_at, auto_handoff: is_final.then(unavailable_admission) },
            };
            if is_final {
                let id = uuid::Uuid::new_v4().to_string();
                if mark_final_pending(&store, &r.session_id, &r.run_id, &id, &sha, true)? {
                    persist_final_admission(&store, &r.run_id, unavailable_admission(), &id, &sha)?;
                }
            }
            let applied_role = match &role {
                Some(u) if apply_role_state(&store, u, Some(&r.run_id))? => Some(u),
                _ => None,
            };
            let applied_lane = match &lane {
                Some(l) if apply_lane_verdict(&store, l, Some(&r.run_id))? => Some(l),
                _ => None,
            };
            return Ok(deduplicated(&store, &r, &repaired, &sha, &binding, applied_lane, applied_role));
        }
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {}
        Err(e) => return Err(fail(1, e.to_string())),
    }

    let openers = count_on_disk(&store, &r.run_id, &OPENERS)?.iter().sum::<u64>();
    let lanes = count_on_disk(&store, &r.run_id, &["architect", "critic"])?;
    let (max_iterations, iterations_source) = resolve_count(&root, "gjc.ralplan.maxIterations", MAX_ITERATIONS_LIMIT, DEFAULT_MAX_ITERATIONS)?;
    let (max_passes, passes_source) = resolve_count(&root, "gjc.ralplan.maxReviewPassesPerLane", MAX_REVIEW_PASSES_LIMIT, DEFAULT_MAX_REVIEW_PASSES)?;
    if let Err((current, projected, reason)) = iteration_cap(&index.rows, r.stage, max_iterations, openers) {
        record_planning_stuck(&store, &r.run_id, &reason)?;
        let detail = format!(
            "{MARKER}: {reason} (run_id={}, stage={}, stage_n={}, source={iterations_source}). Stop opening planner/revision passes; escalate the best existing plan via final/pending-approval without auto-implementation.",
            r.run_id, r.stage, r.stage_n
        );
        let payload = json!({"ok": false, "planning_stuck": true, "marker": MARKER, "run_id": r.run_id, "stage": r.stage, "stage_n": r.stage_n, "iteration": current, "projected_iteration": projected, "max_iterations": max_iterations, "max_iterations_source": iterations_source, "reason": reason});
        return Ok(stuck_outcome(r.json, payload, detail));
    }
    let decision = lane_budget(&index.rows, r.stage, max_passes, (lanes[0], lanes[1]));
    if let Some(reason) = &decision.rejected {
        record_planning_stuck(&store, &r.run_id, reason)?;
        let lane_name = decision.lane.unwrap_or("");
        let detail = format!(
            "{MARKER}: {reason} (run_id={}, stage={}, stage_n={}, source={passes_source}). Stop re-invoking the {lane_name} review lane in this consensus iteration; route a rule-2-justified blocker through a Planner revision opener (fresh lane budget) while opener budget remains, or escalate the best existing plan via post-interview/adr/final without auto-implementation.",
            r.run_id, r.stage, r.stage_n
        );
        let payload = json!({"ok": false, "planning_stuck": true, "marker": MARKER, "run_id": r.run_id, "stage": r.stage, "stage_n": r.stage_n, "lane": lane_name, "passes": decision.current, "projected_passes": decision.projected, "max_review_passes_per_lane": max_passes, "max_review_passes_source": passes_source, "reason": reason});
        return Ok(stuck_outcome(r.json, payload, detail));
    }

    // final은 산출물·상태를 쓰기 전에 자동 인계 설정을 확인하고 게시 표지를 남긴다.
    let publication = if is_final {
        let admission = resolve_auto_handoff(&root, read_planning_stuck(&store, &r.run_id))?;
        let id = uuid::Uuid::new_v4().to_string();
        mark_final_pending(&store, &r.session_id, &r.run_id, &id, &sha, false)?;
        Some((admission, id))
    } else {
        None
    };
    persist_active_run_id(&store, &r.run_id, r.stage)?;
    // 원본 `persistArtifact`: 산출물을 먼저 적고 원장 줄을 붙인다.
    write_text_atomic(&file, &content)?;
    artifact_audit(&store, &file);
    let created_at = now_iso();
    let mut entry = json!({"stage": r.stage, "stage_n": r.stage_n, "path": display(&file), "created_at": created_at, "sha256": sha});
    if let (Some((admission, _)), Some(m)) = (&publication, entry.as_object_mut()) {
        m.insert("auto_handoff".into(), admission.clone());
    }
    append_index(&store, &index_path(&store, &r.run_id), &entry, index_key)?;
    let pending = pending_approval_path(&store, &r.run_id);
    if is_final {
        write_text_atomic(&pending, &content)?;
        artifact_audit(&store, &pending);
    }
    if let Some(u) = &role {
        apply_role_state(&store, u, None)?;
    }
    if let Some(l) = &lane {
        apply_lane_verdict(&store, l, None)?;
    }
    if let Some((admission, id)) = &publication {
        persist_final_admission(&store, &r.run_id, admission.clone(), id, &sha)?;
    }
    rp::touch_activity(&store, &file);
    sync_hud(&store, &HudSync { stage: r.stage, pending_approval: is_final, iteration: Some(r.stage_n), run_id: Some(&r.run_id), review_pass_budget: Some(max_passes), summary: format!("persisted {} stage {}", r.stage, r.stage_n) });

    let warning = (decision.lane.is_some() && decision.final_slot && max_passes > 1).then(|| (decision.lane.unwrap_or(""), decision.projected, max_passes));
    let mut p = receipt_payload(&r, &display(&file), &sha, &binding, &created_at);
    if is_final {
        p.insert("pending_approval_path".into(), json!(display(&pending)));
    }
    if let Some(u) = &role {
        p.insert(format!("{}_state", u.role), Value::Object(role_payload(u)));
    }
    if let Some((lane_name, passes, max)) = warning {
        p.insert("review_budget_warning".into(), json!({"lane": lane_name, "passes": passes, "max": max}));
    }
    if let Some(l) = &lane {
        p.insert("lane_verdict".into(), json!({"lane": l.lane, "verdict": l.verdict}));
    }
    if let Some((admission, _)) = &publication {
        p.insert("auto_handoff".into(), admission.clone());
    }
    let stdout = if r.json {
        format!("{}\n", serde_json::to_string_pretty(&Value::Object(p)).unwrap_or_default())
    } else {
        let prefix = warning.map(|(l, passes, max)| format!("Warning: ralplan {l} review budget final slot used ({passes}/{max}).\n")).unwrap_or_default();
        format!("{prefix}Persisted ralplan {} stage {} at {}.\n", r.stage, r.stage_n, display(&file))
    };
    Ok(CliOutcome { code: 0, stdout, stderr: String::new() })
}

fn overwrite_refusal(r: &Resolved, path: &str, existing: &str, new: &str) -> Fail {
    fail(2, format!("refusing to overwrite ralplan {} stage {} at {path}: an artifact with different content already exists (existing sha256={existing}, new sha256={new}). Use a new --stage_n to record another pass.", r.stage, r.stage_n))
}

/// `gjcn ralplan --write …` 진입점.
pub(super) fn run(args: &[String], cwd: &Path, env_session: Option<&str>) -> CliOutcome {
    match handle(args, cwd, env_session) {
        Ok(out) => out,
        Err(f) => CliOutcome::fail_with(f.code, f.message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    fn row(stage: &str, n: f64) -> Row {
        Row { stage: stage.into(), stage_n: Some(n) }
    }

    #[test]
    fn 반복_요약은_planner_revision이_새_반복을_연다() {
        let rows = [row("architect", 1.0), row("planner", 2.0), row("architect", 3.0), row("critic", 4.0)];
        assert_eq!(summarize(&rows), (2, vec!["planner".to_string(), "architect".into(), "critic".into()]));
        assert_eq!(stage_presence(&["planner".into(), "architect".into(), "zeta".into()]).as_deref(), Some("P·A·Z"));
        let many: Vec<String> = (0..8).map(|_| "critic".to_string()).collect();
        assert_eq!(stage_presence(&many).as_deref(), Some("C·C·C·C·C·C … 2 more stages"));
    }

    #[test]
    fn 차선_상한은_같은_단계_번호_중복을_한_번만_센다() {
        let rows = [row("planner", 1.0), row("architect", 2.0), row("architect", 2.0)];
        let d = lane_budget(&rows, "architect", 2, (0, 0));
        assert_eq!((d.current, d.projected, d.final_slot, d.rejected.is_none()), (1, 2, true, true));
        let over = lane_budget(&rows, "architect", 1, (3, 0));
        assert_eq!(over.rejected.as_deref(), Some("ralplan review lane budget exceeded: architect pass 4 of max 1 in consensus iteration 1 (ledger under-count: parsed architect rows=1, on-disk architect artifacts=3)"));
    }

    #[test]
    fn 반복_상한은_디스크_산출물을_바닥으로_삼는다() {
        let err = iteration_cap(&[], "revision", 2, 2).unwrap_err();
        assert_eq!(err.2, "ralplan consensus iteration cap exceeded: opening revision would start iteration 3 (max 2) (ledger under-count: index=0, on-disk openers=2)");
        assert!(iteration_cap(&[], "critic", 1, 9).is_ok());
    }

    #[test]
    fn 단계를_적고_같은_내용은_중복_영수증_다른_내용은_거절한다() {
        let t = tempfile::tempdir().unwrap();
        let cwd = fs::canonicalize(t.path()).unwrap();
        assert_eq!(rp::run(&argv(&["작업"]), &cwd, Some("s1")).code, 0);
        let first = run(&argv(&["--write", "--stage", "planner", "--stage_n", "1", "--artifact", "계획", "--planner-id", "p-1"]), &cwd, Some("s1"));
        assert_eq!(first.code, 0, "{}", first.stderr);
        let store = Store::new(&cwd, "s1");
        let file = stage_file(&store, "s1", "planner", 1);
        assert_eq!(fs::read_to_string(&file).unwrap(), "계획\n");
        assert_eq!(store.read_mode(SKILL).unwrap()["planner_subagent_id"], "p-1");
        let again = run(&argv(&["--write", "--stage", "planner", "--stage_n", "1", "--artifact", "계획", "--json"]), &cwd, Some("s1"));
        assert_eq!(serde_json::from_str::<Value>(&again.stdout).unwrap()["deduplicated"], true);
        let other = run(&argv(&["--write", "--stage", "planner", "--stage_n", "1", "--artifact", "다름"]), &cwd, Some("s1"));
        assert_eq!(other.code, 2);
        assert!(other.stderr.starts_with("refusing to overwrite ralplan planner stage 1"));
        // 원장 줄이 사라져도 같은 내용이면 원장을 고친다.
        fs::remove_file(run_dir(&store, "s1").join("index.jsonl")).unwrap();
        let repaired = run(&argv(&["--write", "--stage", "planner", "--stage_n", "1", "--artifact", "계획"]), &cwd, Some("s1"));
        assert!(repaired.stdout.contains("already persisted"), "{}", repaired.stdout);
        assert_eq!(fs::read_to_string(run_dir(&store, "s1").join("index.jsonl")).unwrap().lines().count(), 1);
    }

    #[test]
    fn 차선_상한을_넘으면_막힘_표지를_남기고_종료_3() {
        let t = tempfile::tempdir().unwrap();
        let cwd = fs::canonicalize(t.path()).unwrap();
        assert_eq!(rp::run(&argv(&["작업"]), &cwd, Some("s1")).code, 0);
        assert_eq!(run(&argv(&["--write", "--stage", "planner", "--stage_n", "1", "--artifact", "p"]), &cwd, Some("s1")).code, 0);
        let arch = run(&argv(&["--write", "--stage", "architect", "--stage_n", "2", "--artifact", "a", "--lane-verdict", "watch"]), &cwd, Some("s1"));
        assert_eq!(arch.code, 0, "{}", arch.stderr);
        let store = Store::new(&cwd, "s1");
        assert_eq!(store.read_mode(SKILL).unwrap()["last_review_verdict"], "WATCH");
        let stuck = run(&argv(&["--write", "--stage", "architect", "--stage_n", "3", "--artifact", "x"]), &cwd, Some("s1"));
        assert_eq!((stuck.code, stuck.stdout.as_str()), (3, "PLANNING-STUCK\n"));
        assert_eq!(store.read_mode(SKILL).unwrap()["planning_stuck"]["marker"], MARKER);
        let hud = &store.snapshot().unwrap()["active_skills"][0]["hud"];
        assert_eq!(hud["chips"][4]["label"], "verdict");
    }

    #[test]
    fn 설정의_잘못된_값은_아래_층으로_넘어가지_않는다() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir_all(t.path().join(".gjc")).unwrap();
        fs::write(t.path().join(".gjc/config.yml"), "gjc:\n  ralplan:\n    maxIterations: \"7\"\n").unwrap();
        assert_eq!(resolve_count(t.path(), "gjc.ralplan.maxIterations", 20, 5).ok().map(|v| v.0), Some(7));
        fs::write(t.path().join(".gjc/config.yml"), "gjc:\n  ralplan: []\n").unwrap();
        assert!(resolve_count(t.path(), "gjc.ralplan.maxIterations", 20, 5).err().unwrap().message.ends_with("expected a settings mapping for gjc.ralplan.maxIterations, got a non-mapping parent"));
        fs::write(t.path().join(".gjc/config.yml"), "gjc:\n  ralplan:\n    maxIterations: 21\n").unwrap();
        assert!(resolve_count(t.path(), "gjc.ralplan.maxIterations", 20, 5).is_err());
    }
}

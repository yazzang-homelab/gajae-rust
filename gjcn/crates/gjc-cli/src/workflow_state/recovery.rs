//! 압축 복구용 워크플로 계약 투영(원본 `gjc-runtime/workflow-recovery-projection.ts`, #4560)과
//! 그것을 압축 문맥·이어가기 프롬프트로 그리는 부분(`agent-session.ts`의 `renderWorkflowRecoveryContext`·
//! `buildWorkflowRecoveryContinuationPrompt`), 이어가기 비활성 판정(`skill-state/active-state.ts`의 `isWorkflowContinuationInert`).
//!
//! 투영은 읽기만 한다. 영속 상태가 깨졌거나 낡았거나 바뀌었으면 `None`으로 물러나 압축은 얇은 상태 줄만 쓴다.

use std::fs;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{Store, manifest, ultragoal};

const MAX_OBJECTIVE_CHARS: usize = 600;
const MAX_ITEM_CHARS: usize = 240;
const MAX_SCOPE_ITEMS: usize = 12;
const MAX_CRITERIA_ITEMS: usize = 12;
const MAX_UNRESOLVED_ITEMS: usize = 8;
/// 같은 진행 지문이 이만큼 이어지면 멈춘 것으로 본다(원본 `ZERO_PROGRESS_STALL_THRESHOLD`).
const ZERO_PROGRESS_STALL_THRESHOLD: u32 = 2;
/// 원본 `RECOVERY_GOAL_ID_MAX`·`RECOVERY_SOURCE_HASH_MAX`.
const RECOVERY_FIELD_MAX: usize = 240;

/// 압축 스냅숏의 활성 스킬 한 줄(원본 `{ skill, phase }`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveSkill {
    pub skill: String,
    pub phase: String,
}

/// 원본 `WorkflowRecoveryScopeItem`.
#[derive(Clone, Debug, PartialEq)]
struct ScopeItem {
    non_goal: bool,
    text: String,
}

/// 원본 `WorkflowRecoveryProjection`.
#[derive(Clone, Debug, PartialEq)]
pub struct Projection {
    skill: &'static str,
    source: &'static str,
    objective: String,
    scope: Vec<ScopeItem>,
    acceptance: Vec<String>,
    unresolved: Vec<String>,
    /// `planPath`·`runId`·`stage`·`sha256` 차례(없는 것은 빠진다).
    provenance: Map<String, Value>,
    /// `(goalId, status, objective)`.
    current_goal: Option<(String, String, String)>,
    total_goals: Option<usize>,
    completed_goals: Option<usize>,
    outstanding_goals: Option<usize>,
    latest_cohort_source_hash: Option<String>,
    action_class: &'static str,
    action_goal_id: Option<String>,
    action_detail: Option<String>,
    fingerprint: String,
    unchanged_observations: u32,
    stalled: bool,
}

/// 압축 관찰 사이의 무진전 기억(원본 `WorkflowRecoveryZeroProgressMemory`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ZeroProgressMemory {
    last_fingerprint: String,
    unchanged_observations: u32,
}

impl Projection {
    /// 원본 `trackWorkflowRecoveryZeroProgress`.
    pub fn track(&self, memory: Option<&ZeroProgressMemory>) -> ZeroProgressMemory {
        let unchanged = match memory {
            None => 0,
            Some(m) if m.last_fingerprint == self.fingerprint => m.unchanged_observations + 1,
            Some(_) => 0,
        };
        ZeroProgressMemory { last_fingerprint: self.fingerprint.clone(), unchanged_observations: unchanged }
    }

    /// 원본 스냅숏의 덧씌우기: 기억이 있으면 그 관찰 횟수와 멈춤 여부를 싣는다.
    pub fn with_memory(mut self, memory: &ZeroProgressMemory) -> Self {
        self.unchanged_observations = memory.unchanged_observations;
        self.stalled = memory.unchanged_observations >= ZERO_PROGRESS_STALL_THRESHOLD;
        self
    }
}

// ───────────────────────────── 활성 스킬 ─────────────────────────────

/// 원본 `#compactionStateSnapshot`의 활성 스킬: 보이는 활성 상태에서 꺼지지 않은 항목 앞 5개.
/// 읽기에 실패하면 빈 목록(원본은 경고만 남긴다).
pub fn compaction_active_skills(store: &Store) -> Vec<ActiveSkill> {
    let Ok(Some(state)) = gjc_tools::workflow_guard::read_visible_skill_active_state_fresh(&store.cwd, &store.session_id) else { return Vec::new() };
    let Some(entries) = state.get("active_skills").and_then(Value::as_array) else { return Vec::new() };
    entries
        .iter()
        .filter(|e| e.get("active") != Some(&Value::Bool(false)))
        .take(5)
        .map(|e| ActiveSkill {
            skill: e.get("skill").and_then(Value::as_str).unwrap_or("").to_string(),
            phase: match e.get("phase") {
                Some(Value::String(p)) => p.clone(),
                Some(Value::Null) | None => "unknown".into(),
                Some(other) => other.to_string(),
            },
        })
        .collect()
}

/// 원본 `isWorkflowContinuationInert`: 모르는 스킬·종료 단계·명시한 비활성 단계·매니페스트에 없는 단계는 이어가기를 깨우지 않는다.
pub fn continuation_inert(skill: &str, phase: &str) -> bool {
    let phase = phase.trim().to_lowercase();
    let Some(m) = manifest(skill) else { return true };
    if m.terminal.iter().any(|t| t.to_lowercase() == phase) {
        return true;
    }
    if skill == "autoresearch" && phase == "verdict" {
        return true;
    }
    !m.states.iter().any(|s| s.to_lowercase() == phase)
}

/// 원본 `#projectWorkflowRecovery`: ultragoal이 활성이면 그 계획을 먼저, 아니면 ralplan 실행을 투영한다.
pub fn project(store: &Store, active: &[ActiveSkill]) -> Option<Projection> {
    let live: Vec<&ActiveSkill> = active.iter().filter(|e| !continuation_inert(&e.skill, &e.phase)).collect();
    if live.iter().any(|e| e.skill == "ultragoal")
        && let Some(p) = project_ultragoal(store)
    {
        return Some(p);
    }
    if live.iter().any(|e| e.skill == "ralplan") {
        return project_latest_ralplan(store);
    }
    None
}

// ───────────────────────────── 글 다듬기 ─────────────────────────────

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// JS `s.slice(0, n)`(UTF-16 단위). 대리쌍 가운데서 끊기면 그 글자 앞에서 멈춘다.
fn utf16_prefix(s: &str, n: usize) -> &str {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        units += c.len_utf16();
        if units > n {
            return &s[..i];
        }
    }
    s
}

/// 원본 `boundText`.
fn bound_text(value: Option<&Value>, max: usize) -> Option<String> {
    let trimmed = value?.as_str()?.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(if utf16_len(trimmed) > max { format!("{}…", utf16_prefix(trimmed, max - 1)) } else { trimmed.to_string() })
}

fn bound_str(value: &str, max: usize) -> Option<String> {
    bound_text(Some(&Value::String(value.to_string())), max)
}

fn sanitize(value: &str, max: usize) -> String {
    gjc_session::compaction::sanitize_state_text(value, max)
}

/// 원본 `fenceClippedCompactionText`: 날 글을 자른 뒤 이스케이프하고 울타리를 씌운다.
fn fence_clipped(value: &str, max: usize) -> String {
    let mut out = String::new();
    let mut units = 0;
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        if units >= max {
            break;
        }
        let piece = match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                ' '
            }
            '\n' => ' ',
            other => other,
        };
        out.push(piece);
        units += piece.len_utf16();
    }
    let escaped = out.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    format!("<untrusted-content>\n{escaped}\n</untrusted-content>")
}

// ───────────────────────────── 지문 ─────────────────────────────

/// 원본 `hashWorkflowRecoveryProjection`: 계약에 닿는 필드만 `JSON.stringify` 차례로 해시한다.
fn fingerprint(p: &Projection) -> String {
    let mut basis = Map::new();
    basis.insert("skill".into(), json!(p.skill));
    basis.insert("source".into(), json!(p.source));
    basis.insert("objective".into(), json!(p.objective));
    basis.insert("scope".into(), Value::Array(p.scope.iter().map(|s| json!({"kind": if s.non_goal { "non_goal" } else { "accepted" }, "text": s.text})).collect()));
    basis.insert("acceptanceCriteria".into(), json!(p.acceptance));
    basis.insert("unresolved".into(), json!(p.unresolved));
    basis.insert("provenance".into(), Value::Object(p.provenance.clone()));
    if let Some((id, status, objective)) = &p.current_goal {
        basis.insert("currentGoal".into(), json!({"goalId": id, "status": status, "objective": objective}));
    }
    let mut progress = Map::new();
    if let Some(n) = p.total_goals {
        progress.insert("totalGoals".into(), json!(n));
    }
    if let Some(n) = p.completed_goals {
        progress.insert("completedGoals".into(), json!(n));
    }
    if let Some(n) = p.outstanding_goals {
        progress.insert("outstandingGoals".into(), json!(n));
    }
    if let Some(h) = &p.latest_cohort_source_hash {
        progress.insert("latestCohortSourceHash".into(), json!(h));
    }
    basis.insert("progressBasis".into(), Value::Object(progress));
    let mut action = Map::new();
    action.insert("actionClass".into(), json!(p.action_class));
    if let Some(g) = &p.action_goal_id {
        action.insert("goalId".into(), json!(g));
    }
    if let Some(d) = &p.action_detail {
        action.insert("detail".into(), json!(d));
    }
    basis.insert("nextAction".into(), Value::Object(action));
    let text = serde_json::to_string(&Value::Object(basis)).unwrap_or_default();
    format!("sha256:{:x}", Sha256::digest(text.as_bytes()))
}

fn finish(mut p: Projection) -> Projection {
    p.fingerprint = fingerprint(&p);
    p
}

fn empty(skill: &'static str, source: &'static str, objective: String) -> Projection {
    Projection {
        skill,
        source,
        objective,
        scope: Vec::new(),
        acceptance: Vec::new(),
        unresolved: Vec::new(),
        provenance: Map::new(),
        current_goal: None,
        total_goals: None,
        completed_goals: None,
        outstanding_goals: None,
        latest_cohort_source_hash: None,
        action_class: "unknown",
        action_goal_id: None,
        action_detail: None,
        fingerprint: String::new(),
        unchanged_observations: 0,
        stalled: false,
    }
}

// ───────────────────────────── ultragoal ─────────────────────────────

fn ultragoal_dir(store: &Store) -> PathBuf {
    store.state_dir().parent().map_or_else(|| store.cwd.join(".gjc"), Path::to_path_buf).join("ultragoal")
}

fn gstr<'a>(g: &'a Value, key: &str) -> &'a str {
    g.get(key).and_then(Value::as_str).unwrap_or("")
}

/// 원본 `projectUltragoalRun`: `goals.json`과 원장으로 계약·진행·다음 행동을 만든다.
fn project_ultragoal(store: &Store) -> Option<Projection> {
    let dir = ultragoal_dir(store);
    let goals_path = dir.join("goals.json");
    let raw: Value = serde_json::from_str(&fs::read_to_string(&goals_path).ok()?).ok()?;
    let plan = ultragoal::normalize_plan(&raw).ok()?;
    if plan.goals.is_empty() {
        return None;
    }
    let ledger: Vec<Value> = match fs::read_to_string(dir.join("ledger.jsonl")) {
        Ok(text) => text.lines().map(str::trim).filter(|l| !l.is_empty()).map(serde_json::from_str).collect::<Result<_, _>>().ok()?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(_) => return None,
    };
    let goals = &plan.goals;
    let schedulable: Vec<&Value> = goals.iter().filter(|g| !matches!(gstr(g, "status"), "complete" | "superseded")).collect();
    let current = goals.iter().find(|g| matches!(gstr(g, "status"), "active" | "failed")).or(schedulable.first().copied());
    let review_blocked = goals.iter().find(|g| gstr(g, "status") == "review_blocked");
    let is_complete_checkpoint = |e: &&Value| e.get("event").and_then(Value::as_str) == Some("goal_checkpointed") && e.get("status").and_then(Value::as_str) == Some("complete");
    let mut latest_generation: Option<f64> = None;
    let mut latest_source_hash = None;
    for event in ledger.iter().filter(is_complete_checkpoint) {
        let cohort = event.get("qualityGateJson").filter(|v| v.is_object()).and_then(|g| g.get("iteration")).filter(|v| v.is_object()).and_then(|i| i.get("reviewCohort")).filter(|v| v.is_object());
        let Some(cohort) = cohort else { continue };
        let (Some(generation), Some(hash)) = (cohort.get("reviewGeneration").and_then(Value::as_f64), cohort.get("sourceHash").and_then(Value::as_str)) else { continue };
        if latest_generation.is_none_or(|g| generation >= g) {
            latest_generation = Some(generation);
            latest_source_hash = Some(hash.to_string());
        }
    }
    let objective_value = Value::String(plan.objective.clone());
    let objective = bound_text(Some(&objective_value), MAX_OBJECTIVE_CHARS).unwrap_or_else(|| "Ultragoal aggregate run".into());
    let mut p = empty("ultragoal", "ultragoal-plan", objective.clone());
    p.scope.push(ScopeItem { non_goal: false, text: objective });
    for g in goals.iter().take(MAX_SCOPE_ITEMS - 1) {
        let title = gstr(g, "title");
        let pick = if title.is_empty() { g.get("objective") } else { g.get("title") };
        if let Some(text) = bound_text(pick, MAX_ITEM_CHARS) {
            p.scope.push(ScopeItem { non_goal: false, text: format!("goal {}: {text}", gstr(g, "id")) });
        }
    }
    for g in goals.iter().take(MAX_CRITERIA_ITEMS) {
        if gstr(g, "status") == "complete"
            && let Some(evidence) = bound_text(g.get("evidence"), MAX_ITEM_CHARS)
        {
            p.acceptance.push(format!("{} complete: {evidence}", gstr(g, "id")));
        }
    }
    if let Some(rb) = review_blocked {
        p.action_class = "resolve-review-blockers";
        p.action_goal_id = Some(gstr(rb, "id").to_string());
        p.action_detail = bound_text(rb.get("objective"), MAX_ITEM_CHARS);
        p.unresolved = vec![format!("review blockers open on {}", gstr(rb, "id"))];
    } else {
        if schedulable.is_empty() {
            p.action_class = "final-aggregate-checkpoint";
        } else if let Some(c) = current {
            p.action_class = if gstr(c, "status") == "active" { "continue-current-goal" } else { "start-next-goal" };
            p.action_goal_id = Some(gstr(c, "id").to_string());
            p.action_detail = bound_text(c.get("objective"), MAX_ITEM_CHARS);
        }
        p.unresolved = schedulable
            .iter()
            .filter(|g| matches!(gstr(g, "status"), "blocked" | "failed"))
            .take(MAX_UNRESOLVED_ITEMS)
            .map(|g| {
                let evidence = bound_str(g.get("evidence").and_then(Value::as_str).unwrap_or(""), MAX_ITEM_CHARS).unwrap_or_default();
                format!("{} {}: {evidence}", gstr(g, "id"), gstr(g, "status")).trim().to_string()
            })
            .collect();
    }
    p.provenance.insert("planPath".into(), json!(goals_path.display().to_string()));
    p.current_goal = current.map(|c| (gstr(c, "id").to_string(), gstr(c, "status").to_string(), bound_text(c.get("objective"), MAX_OBJECTIVE_CHARS).unwrap_or_default()));
    p.total_goals = Some(goals.len());
    p.completed_goals = Some(goals.iter().filter(|g| gstr(g, "status") == "complete").count());
    p.outstanding_goals = Some(schedulable.len());
    p.latest_cohort_source_hash = latest_source_hash;
    Some(finish(p))
}

// ───────────────────────────── ralplan ─────────────────────────────

/// 원본 `isSafeRunId`.
fn safe_run_id(value: &str) -> bool {
    !value.trim().is_empty() && value == value.trim() && !value.contains('/') && value != "." && value != ".."
}

/// 원본 `projectLatestRalplanRun`: 모드 상태의 실행을 투영하고, 실행 id가 없으면 색인이 새로운 차례로 쓸 만한 실행을 찾는다.
fn project_latest_ralplan(store: &Store) -> Option<Projection> {
    let plans = store.state_dir().parent()?.join("plans");
    let root = plans.join("ralplan");
    match fs::read_to_string(store.mode_path("ralplan")) {
        Ok(text) => {
            let state: Value = serde_json::from_str(&text).ok()?;
            match state.get("run_id") {
                None => {}
                Some(Value::String(id)) if safe_run_id(id) => {
                    let verdict = state.get("last_review_verdict").and_then(Value::as_str);
                    let lane = state.get("last_review_verdict_lane").and_then(Value::as_str);
                    return project_ralplan_run(&plans, id, verdict, lane);
                }
                Some(_) => return None,
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    let mut candidates: Vec<(String, f64)> = fs::read_dir(&root)
        .ok()?
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| safe_run_id(name))
        .map(|name| {
            let mtime = fs::metadata(root.join(&name).join("index.jsonl"))
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(-1.0, |d| d.as_secs_f64() * 1000.0);
            (name, mtime)
        })
        .collect();
    candidates.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal).then_with(|| super::maint::locale_cmp(&a.0, &b.0)));
    candidates.into_iter().find_map(|(id, _)| project_ralplan_run(&plans, &id, None, None))
}

/// `path.resolve` 꼴의 어휘 정규화.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// `path.relative(root, child)`가 `..`로 시작하지 않고 절대 경로도 아닌가(같은 경로 포함).
fn inside(root: &Path, child: &Path) -> bool {
    child.starts_with(root)
}

/// 원본 `isSymlinkFreeDescent`: `root` 밑 `child`까지 거치는 모든 성분이 심링크가 아니다.
fn symlink_free_descent(root: &Path, child: &Path) -> Option<bool> {
    if !inside(root, child) {
        return Some(false);
    }
    let mut current = root.to_path_buf();
    for segment in child.strip_prefix(root).ok()?.components() {
        current.push(segment);
        if fs::symlink_metadata(&current).ok()?.file_type().is_symlink() {
            return Some(false);
        }
    }
    Some(true)
}

/// 원본 `resolveRalplanArtifactPath`: 실행 폴더 밑의 심링크 없는 실제 파일만 받는다.
fn resolve_artifact(run_dir: &Path, recorded: &str, plans_root: &Path) -> Option<PathBuf> {
    let run_dir = lexical(run_dir);
    let candidate = lexical(&if Path::new(recorded).is_absolute() { PathBuf::from(recorded) } else { run_dir.join(recorded) });
    let plans_real = fs::canonicalize(plans_root).ok()?;
    if !symlink_free_descent(&plans_real, &run_dir)? {
        return None;
    }
    let run_meta = fs::symlink_metadata(&run_dir).ok()?;
    if !run_meta.is_dir() || run_meta.file_type().is_symlink() {
        return None;
    }
    if !symlink_free_descent(&run_dir, &candidate)? {
        return None;
    }
    let run_real = fs::canonicalize(&run_dir).ok()?;
    let artifact_real = fs::canonicalize(&candidate).ok()?;
    if !inside(&run_real, &artifact_real) {
        return None;
    }
    fs::symlink_metadata(&artifact_real).ok()?.is_file().then_some(artifact_real)
}

/// 원본 `readArtifactWithDigest`: 한 번 연 같은 바이트에서 글과 해시를 함께 낸다.
fn read_with_digest(path: &Path) -> Option<(String, String)> {
    let mut file = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some((String::from_utf8_lossy(&bytes).into_owned(), format!("sha256:{:x}", Sha256::digest(&bytes))))
}

struct Section {
    title: String,
    lines: Vec<String>,
}

static HEADING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^##\s+(.*)$").expect("정규식"));
static BULLET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*(?:[-*+]|[0-9]+[.)])\s+(.*)$").expect("정규식"));

fn split_lines(text: &str) -> Vec<&str> {
    text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect()
}

/// 원본 `parseMarkdownSections`: `## ` 단 마디(앞 24개).
fn sections(markdown: &str) -> Vec<Section> {
    let mut out: Vec<Section> = Vec::new();
    for line in split_lines(markdown) {
        if let Some(c) = HEADING.captures(line) {
            out.push(Section { title: c[1].trim().to_string(), lines: Vec::new() });
        } else if let Some(last) = out.last_mut() {
            last.lines.push(line.to_string());
        }
    }
    out.truncate(24);
    out
}

/// 원본 `sectionListItems`.
fn list_items(section: Option<&Section>, max: usize) -> Vec<String> {
    let Some(section) = section else { return Vec::new() };
    let mut items = Vec::new();
    for line in &section.lines {
        let picked = match BULLET.captures(line) {
            Some(c) => Some(c[1].to_string()),
            None => (!line.trim().is_empty()).then(|| line.clone()),
        };
        if let Some(text) = picked.and_then(|t| bound_str(&t, MAX_ITEM_CHARS)) {
            items.push(text);
        }
        if items.len() >= max {
            break;
        }
    }
    items
}

fn find_section<'a>(sections: &'a [Section], needles: &[&str]) -> Option<&'a Section> {
    sections.iter().find(|s| {
        let title = s.title.to_lowercase();
        needles.iter().any(|n| title.contains(n))
    })
}

fn find_exact<'a>(sections: &'a [Section], titles: &[&str]) -> Option<&'a Section> {
    sections.iter().find(|s| titles.contains(&s.title.to_lowercase().as_str()))
}

/// 원본 `objectiveFromMarkdown`: 제목이 아닌 첫 글 줄.
fn objective_from_markdown(markdown: &str) -> Option<String> {
    split_lines(markdown).into_iter().map(str::trim).find(|l| !l.starts_with('#') && !l.is_empty()).and_then(|l| bound_str(l, MAX_OBJECTIVE_CHARS))
}

/// 원본 `projectRalplanRunInternal(…, finalOnly = false)`.
fn project_ralplan_run(plans_root: &Path, run_id: &str, verdict: Option<&str>, lane: Option<&str>) -> Option<Projection> {
    let run_dir = plans_root.join("ralplan").join(run_id);
    let text = fs::read_to_string(run_dir.join("index.jsonl")).ok()?;
    let mut rows: Vec<Map<String, Value>> = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        match serde_json::from_str::<Value>(line).ok()? {
            Value::Object(m) => rows.push(m),
            _ => return None,
        }
    }
    let stage_of = |r: &Map<String, Value>| r.get("stage").and_then(Value::as_str).map(str::to_string);
    let final_row = rows.iter().rev().find(|r| stage_of(r).as_deref() == Some("final"));
    let plan_row = rows.iter().rev().find(|r| matches!(stage_of(r).as_deref(), Some("revision" | "planner")));
    let row = final_row.or(plan_row)?;
    let recorded_path = row.get("path").and_then(Value::as_str).filter(|p| !p.trim().is_empty())?;
    let recorded_sha = row.get("sha256").and_then(Value::as_str)?;
    let artifact_path = resolve_artifact(&run_dir, recorded_path, plans_root)?;
    let (markdown, sha256) = read_with_digest(&artifact_path)?;
    let objective = objective_from_markdown(&markdown)?;
    let secs = sections(&markdown);
    let primary = list_items(find_section(&secs, &["acceptance criteria", "verification", "test plan"]), MAX_CRITERIA_ITEMS);
    let acceptance = if primary.is_empty() { list_items(find_exact(&secs, &["acceptance"]), MAX_CRITERIA_ITEMS) } else { primary };
    let non_goals = list_items(find_exact(&secs, &["non-goals", "non goals", "non-goal", "out of scope"]), MAX_SCOPE_ITEMS);
    let unresolved = list_items(find_section(&secs, &["intent reconciliation", "open confirmation", "unresolved"]), MAX_UNRESOLVED_ITEMS);
    let mut scope: Vec<ScopeItem> = list_items(find_exact(&secs, &["scope", "accepted scope"]), MAX_SCOPE_ITEMS).into_iter().map(|text| ScopeItem { non_goal: false, text }).collect();
    scope.extend(non_goals.into_iter().map(|text| ScopeItem { non_goal: true, text }));
    let recorded = if recorded_sha.starts_with("sha256:") { recorded_sha.to_string() } else { format!("sha256:{recorded_sha}") };
    let well_formed = recorded.len() == 71 && recorded[7..].bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !well_formed || recorded != sha256 {
        return None;
    }
    let stage = stage_of(row).unwrap_or_else(|| "unknown".into());
    let latest_stage = rows.last().and_then(stage_of);
    let stuck = rows.iter().any(|r| r.get("event").and_then(Value::as_str) == Some("planning_stuck") && r.get("planning_stuck") == Some(&Value::Bool(true)));
    let (action_class, detail): (&'static str, Option<String>) = if stuck {
        ("awaiting-approval", Some("planning-stuck".into()))
    } else if stage == "final" {
        ("awaiting-approval", None)
    } else if latest_stage.as_deref() == Some("critic") {
        (if lane == Some("critic") && verdict == Some("OKAY") { "reconcile-intent" } else { "revise-plan" }, None)
    } else if let Some(s @ ("planner" | "revision")) = latest_stage.as_deref() {
        ("reconcile-intent", Some(format!("{s}-without-intent-receipt")))
    } else {
        ("run-plan-review", None)
    };
    let mut p = empty("ralplan", if stage == "final" { "ralplan-final" } else { "ralplan-run" }, objective);
    p.scope = scope;
    p.acceptance = acceptance;
    p.unresolved = unresolved;
    p.provenance.insert("planPath".into(), json!(artifact_path.display().to_string()));
    p.provenance.insert("runId".into(), json!(run_id));
    p.provenance.insert("stage".into(), json!(stage));
    p.provenance.insert("sha256".into(), json!(sha256));
    p.action_class = action_class;
    p.action_detail = detail;
    Some(finish(p))
}

// ───────────────────────────── 그리기 ─────────────────────────────

/// 원본 `renderWorkflowRecoveryContext`: 압축 문맥 줄.
pub fn render_context(p: &Projection) -> Vec<String> {
    let mut lines = vec![format!("Workflow contract ({}): {}", p.skill, sanitize(&p.objective, 200))];
    let accepted: Vec<String> = p.scope.iter().filter(|s| !s.non_goal).take(8).map(|s| sanitize(&s.text, 120)).collect();
    if !accepted.is_empty() {
        lines.push(format!("Accepted scope: {}", accepted.join("; ")));
    }
    let non_goals: Vec<String> = p.scope.iter().filter(|s| s.non_goal).take(6).map(|s| sanitize(&s.text, 120)).collect();
    if !non_goals.is_empty() {
        lines.push(format!("Non-goals: {}", non_goals.join("; ")));
    }
    if !p.acceptance.is_empty() {
        lines.push(format!("Acceptance criteria: {}", p.acceptance.iter().map(|a| sanitize(a, 120)).collect::<Vec<_>>().join("; ")));
    }
    if let Some((id, status, objective)) = &p.current_goal {
        lines.push(format!("Current goal: {} status={} {}", sanitize(id, 40), sanitize(status, 40), sanitize(objective, 120)));
    }
    let mut parts = Vec::new();
    if let Some(total) = p.total_goals {
        parts.push(format!("goals {}/{total}", p.completed_goals.unwrap_or(0)));
    }
    if let Some(n) = p.outstanding_goals {
        parts.push(format!("outstanding {n}"));
    }
    if let Some(h) = p.latest_cohort_source_hash.as_deref().filter(|h| !h.is_empty()) {
        parts.push(format!("sourceHash {}", fence_clipped(h, RECOVERY_FIELD_MAX)));
    }
    if !parts.is_empty() {
        lines.push(format!("Progress: {}", parts.join(", ")));
    }
    let goal = p.action_goal_id.as_deref().filter(|g| !g.is_empty()).map(|g| format!(" ({})", fence_clipped(g, RECOVERY_FIELD_MAX))).unwrap_or_default();
    lines.push(format!("Next action: {}{goal}", p.action_class));
    if let Some(sha) = p.provenance.get("sha256").and_then(Value::as_str) {
        lines.push(format!("Contract digest: {sha}"));
    }
    lines
}

/// 원본 `buildWorkflowRecoveryContinuationPrompt`: 투영한 스킬이 이어 갈 수 있는 활성 스킬일 때만 계약 이어가기 프롬프트를 낸다.
pub fn continuation_prompt(recovery: Option<&Projection>, active: &[ActiveSkill]) -> Option<String> {
    let p = recovery?;
    if !active.iter().any(|e| e.skill == p.skill && !continuation_inert(&e.skill, &e.phase)) {
        return None;
    }
    let mut lines = vec![
        "Compaction removed earlier conversation history. Resume the active workflow from its durable contract below — do not re-derive or expand scope from the summary.".to_string(),
        String::new(),
        "<workflow-recovery>".into(),
    ];
    lines.extend(render_context(p));
    lines.extend(
        [
            "</workflow-recovery>",
            "",
            "Rules:",
            "- Reload this contract before acting; the durable workflow state (.gjc session state, plans, goals, ledger receipts) is authoritative over any summary prose.",
            "- Resume the stated next action class unless the user's latest message supersedes it; user intent always wins.",
            "- Do not expand accepted scope. Work beyond the accepted scope/non-goals must be classified as new scope and explicitly recorded (durable blocker or steering), never silently accepted.",
            "- Do not repeat already-verified review generations when the recorded source hash and evidence basis are unchanged; continue from recorded progress instead.",
            "- If the same next action has already been attempted with no measurable progress (same source hash, no completed obligations, same blocker state), record a durable blocker/escalation note instead of looping.",
        ]
        .map(str::to_string),
    );
    if p.stalled {
        lines.push(format!(
            "STALLED: durable progress has not changed across {} compaction recoveries. Do not repeat the same next action again. Record a durable blocker or escalate to the operator now.",
            p.unchanged_observations + 1
        ));
    }
    Some(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(dir: &Path) -> Store {
        Store::new(dir, "s1")
    }

    #[test]
    fn 이어가기_비활성은_모르는_스킬_종료_단계_명시_단계_모르는_단계() {
        assert!(continuation_inert("bogus", "planner"));
        assert!(continuation_inert("autoresearch", " Verdict "));
        assert!(continuation_inert("ralplan", "nope"));
        assert!(!continuation_inert("ralplan", "planner"));
        let m = manifest("ralplan").expect("매니페스트");
        assert!(continuation_inert("ralplan", m.terminal[0]));
    }

    #[test]
    fn 울트라골_계획에서_현재_목표와_다음_행동을_낸다() {
        let tmp = tempfile::tempdir().expect("임시");
        let s = store(tmp.path());
        let dir = ultragoal_dir(&s);
        fs::create_dir_all(&dir).expect("폴더");
        let plan = json!({"version": 1, "brief": "b", "gjcGoalMode": "aggregate", "gjcObjective": "  모두 끝내기  ", "goals": [
            {"id": "G001", "title": "", "objective": "첫 일", "status": "complete", "evidence": "됨"},
            {"id": "G002", "title": "둘째", "objective": "둘째 일", "status": "blocked", "evidence": "막힘"},
            {"id": "G003", "title": "셋째", "objective": "셋째 일", "status": "pending"}
        ], "createdAt": "t", "updatedAt": "t"});
        fs::write(dir.join("goals.json"), plan.to_string()).expect("계획");
        let p = project_ultragoal(&s).expect("투영");
        assert_eq!(p.objective, "모두 끝내기");
        assert_eq!(p.action_class, "start-next-goal");
        assert_eq!(p.action_goal_id.as_deref(), Some("G002"));
        assert_eq!(p.unresolved, vec!["G002 blocked: 막힘".to_string()]);
        let lines = render_context(&p);
        assert_eq!(lines[1], "Accepted scope: 모두 끝내기; goal G001: G001; goal G002: 둘째; goal G003: 셋째");
        assert_eq!(lines[2], "Acceptance criteria: G001 complete: 됨");
        assert_eq!(lines[4], "Progress: goals 1/3, outstanding 2");
        assert_eq!(lines[5], "Next action: start-next-goal (<untrusted-content>\nG002\n</untrusted-content>)");
        // 같은 지문이 두 번 더 이어지면 멈춘 것으로 본다.
        let m1 = p.track(None);
        let m2 = p.track(Some(&m1));
        let m3 = p.track(Some(&m2));
        assert!(!p.clone().with_memory(&m2).stalled);
        assert!(p.clone().with_memory(&m3).stalled);
        // 원장이 깨졌으면 물러난다.
        fs::write(dir.join("ledger.jsonl"), "{x\n").expect("원장");
        assert!(project_ultragoal(&s).is_none());
    }

    #[test]
    fn 랄플랜_실행은_해시가_맞는_산출물만_투영한다() {
        let tmp = tempfile::tempdir().expect("임시");
        let s = store(tmp.path());
        let run = s.state_dir().parent().expect("부모").join("plans").join("ralplan").join("r1");
        fs::create_dir_all(&run).expect("폴더");
        let md = "# 계획\n\n목표 문장\n\n## Scope\n- 하나\n\n## Non-goals\n* 둘\n\n## Acceptance Criteria\n1. 셋\n";
        fs::write(run.join("planner-1.md"), md).expect("산출물");
        let sha = format!("{:x}", Sha256::digest(md.as_bytes()));
        fs::write(run.join("index.jsonl"), format!("{}\n", json!({"stage": "planner", "stage_n": 1, "path": "planner-1.md", "sha256": sha}))).expect("색인");
        let active = vec![ActiveSkill { skill: "ralplan".into(), phase: "planner".into() }];
        let p = project(&s, &active).expect("투영");
        assert_eq!((p.source, p.action_class, p.action_detail.as_deref()), ("ralplan-run", "reconcile-intent", Some("planner-without-intent-receipt")));
        let lines = render_context(&p);
        assert_eq!(lines[0], "Workflow contract (ralplan): 목표 문장");
        assert_eq!(lines[1..4], ["Accepted scope: 하나".to_string(), "Non-goals: 둘".into(), "Acceptance criteria: 셋".into()]);
        assert!(continuation_prompt(Some(&p), &active).expect("프롬프트").contains("<workflow-recovery>\nWorkflow contract (ralplan): 목표 문장"));
        assert!(continuation_prompt(Some(&p), &[ActiveSkill { skill: "ralplan".into(), phase: "nope".into() }]).is_none());
        // 기록한 해시와 다르면 투영하지 않는다.
        fs::write(run.join("planner-1.md"), "# 바뀜\n다른 글\n").expect("변조");
        assert!(project(&s, &active).is_none());
    }
}

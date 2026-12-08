//! `gjcn ultragoal …`: 원본 `gjc-runtime/ultragoal-runtime.ts`의 `runNativeUltragoalCommand`와 `commands/ultragoal.ts`.
//!
//! - `status`·`create-goals`(`create`)·`complete-goals`·`checkpoint`(완료 아닌 상태)를 다루고, 성공하면 계획·장부에서
//!   모드 상태·진행 항목·HUD를 다시 맞춘다(`reconcileUltragoalState`).
//! - `create-goals`가 성공하면 목표 모드 요청(`state/goal-mode-request.json`)을 남긴다.
//!
//! 조향(`steer`)·검토 막힘·막힘 분류·종단 비평 기록은 `steer` 하위 모듈에 있다.
//!
//! 저장소를 건너는 계승(`succession`)과 원천 울타리·입양 발행 검사는 `succession` 하위 모듈에 있다.
//!
//! 아직 없는 것: 세션 파일의 목표 모드 기록(`GJC_SESSION_FILE`, 세션 안에서는 원본도 늘 `unavailable` — `goal_request.rs`).

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::{Map, Value, json};

use super::ultragoal::{self, Plan};
use super::{AuditLine, CliOutcome, DEFAULT_ULTRAGOAL_OBJECTIVE, Store, content_hash, now_iso, plus_fresh, ralplan, ralplan_write, read_json, revision, ug_help, write_json};

const SKILL: &str = "ultragoal";
const STATUSES: [&str; 7] = ["pending", "active", "complete", "failed", "blocked", "review_blocked", "superseded"];
const DEFAULT_NUDGE_BUDGET: u64 = 10;
const PLACEHOLDER_CORRECTION: &str = "provide a specific, non-placeholder question or objective instead of empty, whitespace, unused, TODO, TBD, N/A, N-A, NA, none, placeholder, or stub";
const NO_PLAN: &str = "No ultragoal plan found. Run `gjc ultragoal create-goals --brief ...` first.";

/// 원본 `FLAGS_WITH_VALUES`: 명령 이름을 찾을 때 값과 함께 건너뛴다.
const FLAGS_WITH_VALUES: [&str; 27] = [
    "--brief",
    "--brief-file",
    "--gjc-goal-mode",
    "--goal-id",
    "--status",
    "--evidence",
    "--quality-gate-json",
    "--executor-qa-json",
    "--executor-qa",
    "--pr",
    "--branch",
    "--spec",
    "--mode",
    "--kind",
    "--title",
    "--objective",
    "--rationale",
    "--replacements-json",
    "--order-json",
    "--classification",
    "--validation-batch-json",
    "--out",
    "--surface",
    "--target-repo",
    "--authorize",
    "--authorized-by",
    "--offer",
];

/// 성공하면 상태를 다시 맞추는 명령(원본 `RECONCILE_COMMANDS` 중 여기서 다루는 것, `review`는 아직 없다).
const RECONCILE_COMMANDS: [&str; 11] = ["status", "create", "create-goals", "complete-goals", "checkpoint", "steer", "record-review-blockers", "review", "classify-blocker", "record-critic-verdict", "record-critic-gate-override"];

type Res<T> = Result<T, String>;

// ───────────────────────────── 인자 ─────────────────────────────

fn is_help(arg: &str) -> bool {
    arg == "--help" || arg == "-h"
}

/// 원본 `flagValue`: 첫 플래그 바로 뒤 인자.
fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let i = args.iter().position(|a| a == flag)?;
    args.get(i + 1).map(String::as_str)
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

/// 원본 `commandName`: 값 플래그와 도움말을 건너뛴 첫 위치 인자, 없으면 `status`.
fn command_name(args: &[String]) -> String {
    let mut skip = false;
    for arg in args {
        if skip {
            skip = false;
            continue;
        }
        if FLAGS_WITH_VALUES.contains(&arg.as_str()) {
            skip = true;
            continue;
        }
        if is_help(arg) {
            continue;
        }
        if !arg.starts_with('-') {
            return arg.clone();
        }
    }
    "status".into()
}

/// 원본 `renderUltragoalHelp`.
fn render_help(args: &[String]) -> Option<String> {
    let first_is_help = args.first().map(String::as_str) == Some("help");
    if !args.iter().any(|a| is_help(a)) && !first_is_help {
        return None;
    }
    let subject = if first_is_help { args.iter().skip(1).find(|a| !a.starts_with('-')).cloned() } else { Some(command_name(args)) };
    let text = ug_help::VERB_HELP.iter().find(|(name, _)| Some(*name) == subject.as_deref()).map_or(ug_help::GENERAL_HELP, |(_, t)| *t);
    Some(text.to_string())
}

mod complete;
mod qg_evidence;
mod qgate;
mod review;
mod steer;
mod succession;

// ───────────────────────────── 경로·쓰기 ─────────────────────────────

/// 원본 `UltragoalPaths`.
struct Paths {
    dir: PathBuf,
    brief: PathBuf,
    goals: PathBuf,
    ledger: PathBuf,
}

impl Paths {
    fn new(store: &Store) -> Paths {
        let dir = store.state_dir().parent().map_or_else(|| store.cwd.join(".gjc"), Path::to_path_buf).join("ultragoal");
        Paths { brief: dir.join("brief.md"), goals: dir.join("goals.json"), ledger: dir.join("ledger.jsonl"), dir }
    }
}

fn display(path: &Path) -> String {
    path.display().to_string()
}

/// 원본 `writeSessionActivityMarker`: 실패를 그대로 돌려준다(6138da9691).
fn touch_activity(store: &Store, writer: &str, path: &Path) -> Res<()> {
    let marker = json!({"session_id": store.session_id, "updated_at": now_iso(), "writer": writer, "path": display(path)});
    let state_dir = store.state_dir();
    let Some(dir) = state_dir.parent() else { return Ok(()) };
    fs::create_dir_all(dir).map_err(|e| io_err(e, dir))?;
    let marker_path = dir.join(".session-activity.json");
    let text = serde_json::to_string_pretty(&marker).map_err(|e| format!("failed to serialize activity marker: {e}"))?;
    fs::write(&marker_path, format!("{text}\n")).map_err(|e| io_err(e, &marker_path))
}

/// `gjc-runtime`이 남기는 감사 한 줄(스킬 없음).
pub(super) fn audit(store: &Store, category: &str, verb: &str, path: &Path) {
    let id = uuid::Uuid::new_v4().to_string();
    store.audit_line(AuditLine { skill: None, category, verb, owner: "gjc-runtime", mutation_id: &id, extra: Map::new(), forced: false, paths: &[path.to_path_buf()] });
}

fn io_err(e: std::io::Error, path: &Path) -> String {
    format!("failed to write {}: {e}", display(path))
}

/// `JSON.stringify(value)` 꼴의 한 줄.
fn compact(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

/// 원본 `renderCliWriteReceipt`.
fn receipt_line(v: Value) -> String {
    format!("{}\n", compact(&v))
}

// ───────────────────────────── 계획 ─────────────────────────────

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn gid(g: &Value) -> &str {
    str_of(g, "id").unwrap_or("")
}

fn gstatus(g: &Value) -> &str {
    str_of(g, "status").unwrap_or("pending")
}

fn terminal_or_skipped(status: &str) -> bool {
    status == "complete" || status == "superseded"
}

fn schedulable(status: &str) -> bool {
    matches!(status, "pending" | "active" | "failed")
}

/// 원본 `readUltragoalPlan`: 없으면 `None`.
fn read_plan(paths: &Paths) -> Res<Option<Plan>> {
    let text = match fs::read_to_string(&paths.goals) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let raw: Value = serde_json::from_str(&text).map_err(|_| js_parse_error(&text))?;
    ultragoal::normalize_plan(&raw).map(Some)
}

/// 원본 `readUltragoalLedger`.
fn read_ledger(paths: &Paths) -> Res<Vec<Value>> {
    let text = match fs::read_to_string(&paths.ledger) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    };
    text.lines().map(str::trim).filter(|l| !l.is_empty()).map(|l| serde_json::from_str(l).map_err(|_| js_parse_error(l))).collect()
}

/// 계획의 저장 꼴(`state_revision`은 쓰는 쪽이 붙인다).
fn plan_json(plan: &Plan) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("version".into(), json!(1));
    m.insert("brief".into(), json!(plan.brief));
    m.insert("gjcGoalMode".into(), json!(plan.mode));
    m.insert("gjcObjective".into(), json!(plan.objective));
    if let Some(a) = &plan.aliases {
        m.insert("gjcObjectiveAliases".into(), a.clone());
    }
    m.insert("goals".into(), Value::Array(plan.goals.clone()));
    m.insert("createdAt".into(), json!(plan.created_at));
    m.insert("updatedAt".into(), json!(plan.updated_at));
    if let Some(b) = &plan.binding {
        m.insert("repositoryBinding".into(), Value::Object(b.clone()));
    }
    m
}

fn js_number(f: f64) -> String {
    if f.fract() == 0.0 && f.abs() < 1e21 { format!("{}", f as i64) } else { f.to_string() }
}

/// 원본 `writePlan`: 개요 글과 `goals.json`(쓸 때마다 `state_revision`을 하나 올린다, 원본 `policy: "source"`).
fn write_plan(store: &Store, paths: &Paths, plan: &mut Plan) -> Res<()> {
    fs::create_dir_all(&paths.dir).map_err(|e| io_err(e, &paths.dir))?;
    fs::write(&paths.brief, format!("{}\n", plan.brief.trim())).map_err(|e| io_err(e, &paths.brief))?;
    audit(store, "artifact", "write", &paths.brief);
    let _lock = super::state_lock::hold(&paths.goals)?;
    let current = read_json(&paths.goals).and_then(|v| v.get("state_revision").and_then(Value::as_f64)).filter(|f| f.is_finite()).unwrap_or(0.0);
    if let Some(expected) = plan.revision
        && expected != current
    {
        return Err(format!("state write conflict at {}: expected revision {}, persisted revision {}", display(&paths.goals), js_number(expected), js_number(current)));
    }
    let next = current + 1.0;
    let mut m = plan_json(plan);
    m.insert("state_revision".into(), if next.fract() == 0.0 { json!(next as i64) } else { json!(next) });
    write_json(&paths.goals, &Value::Object(m)).map_err(|e| io_err(e, &paths.goals))?;
    audit(store, "state", "write", &paths.goals);
    plan.revision = Some(next);
    touch_activity(store, "ultragoal-runtime", &paths.goals)?;
    Ok(())
}

/// 원본 `appendLedger`: `eventId`가 앞, `timestamp`가 뒤에 붙는다.
fn append_ledger(store: &Store, paths: &Paths, event: Map<String, Value>) -> Res<Map<String, Value>> {
    let mut entry = Map::new();
    let id = event.get("eventId").and_then(Value::as_str).map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_string);
    entry.insert("eventId".into(), json!(id));
    for (k, v) in event {
        entry.insert(k, v);
    }
    entry.insert("timestamp".into(), json!(now_iso()));
    fs::create_dir_all(&paths.dir).map_err(|e| io_err(e, &paths.dir))?;
    let mut f = fs::OpenOptions::new().create(true).append(true).open(&paths.ledger).map_err(|e| io_err(e, &paths.ledger))?;
    use std::io::Write;
    writeln!(f, "{}", compact(&Value::Object(entry.clone()))).map_err(|e| io_err(e, &paths.ledger))?;
    audit(store, "ledger", "append", &paths.ledger);
    touch_activity(store, "ultragoal-runtime", &paths.ledger)?;
    Ok(entry)
}

/// `ultragoal` 가드·예약 모듈용 경로 `(dir, goals, ledger)`.
pub(super) fn ultragoal_paths_for(store: &Store) -> (PathBuf, PathBuf, PathBuf) {
    let p = Paths::new(store);
    (p.dir, p.goals, p.ledger)
}

/// `ultragoal` 가드·예약 모듈용 `appendLedger`.
pub(super) fn append_ledger_for_store(store: &Store, event: Map<String, Value>) -> Res<Map<String, Value>> {
    let paths = Paths::new(store);
    append_ledger(store, &paths, event)
}

/// `ultragoal` 가드용: 계승 울타리에 든 목표 id 목록.
pub(super) fn read_fence_goal_ids_for_store(store: &Store) -> Res<Vec<String>> {
    let paths = Paths::new(store);
    succession::read_fence_goal_ids(&paths)
}

fn event(pairs: Vec<(&str, Value)>) -> Map<String, Value> {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

/// Bun `JSON.parse`의 오류 문구.
fn js_parse_error(text: &str) -> String {
    gjc_ai::jsc_parse_error(text).unwrap_or_else(|| "JSON Parse error: Unable to parse JSON string".into())
}

/// 원본 `readStructuredValue`: `{`·`[`로 시작하면 JSON, 아니면 파일(없으면 글 그대로).
fn read_structured(cwd: &Path, value: &str) -> Res<Value> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(json!(""));
    }
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return serde_json::from_str(trimmed).map_err(|_| js_parse_error(trimmed));
    }
    let path = cwd.join(trimmed);
    match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).map_err(|_| js_parse_error(&text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!(value)),
        Err(e) => Err(e.to_string()),
    }
}

// ───────────────────────────── 진행 판단 ─────────────────────────────

/// 원본 `selectNextSchedulableGoal`: 진행 중 → 대기 → (재시도면) 실패.
fn next_goal(goals: &[Value], retry_failed: bool) -> Option<usize> {
    goals.iter().position(|g| gstatus(g) == "active").or_else(|| goals.iter().position(|g| gstatus(g) == "pending")).or_else(|| if retry_failed { goals.iter().position(|g| gstatus(g) == "failed") } else { None })
}

/// 원본 `getUltragoalRunCompletionState`.
struct Completion {
    incomplete: Vec<usize>,
    next: Option<usize>,
    all_complete: bool,
    needs_final_aggregate: bool,
}

fn completion(plan: &Plan, retry_failed: bool) -> Completion {
    let required: Vec<usize> = (0..plan.goals.len()).filter(|i| gstatus(&plan.goals[*i]) != "superseded").collect();
    let incomplete: Vec<usize> = required.iter().copied().filter(|i| !terminal_or_skipped(gstatus(&plan.goals[*i]))).collect();
    Completion {
        all_complete: !required.is_empty() && incomplete.is_empty(),
        needs_final_aggregate: plan.mode == "aggregate" && incomplete.is_empty(),
        next: next_goal(&plan.goals, retry_failed),
        incomplete,
    }
}

/// 원본 `UltragoalCompleteNextAction`.
enum NextAction {
    None,
    Execute(usize),
    ResolveBlockers(Vec<usize>),
    RetryFailed(Vec<usize>),
}

/// 원본 `resolveUltragoalCompleteNextAction`.
fn resolve_next_action(plan: &Plan, retry_failed: bool, selected: Option<usize>) -> NextAction {
    let state = completion(plan, retry_failed);
    if state.all_complete {
        return NextAction::None;
    }
    if let Some(i) = selected.or(state.next) {
        return NextAction::Execute(i);
    }
    let blocked: Vec<usize> = state.incomplete.iter().copied().filter(|i| matches!(gstatus(&plan.goals[*i]), "blocked" | "review_blocked")).collect();
    if !blocked.is_empty() {
        return NextAction::ResolveBlockers(blocked);
    }
    let failed: Vec<usize> = state.incomplete.iter().copied().filter(|i| gstatus(&plan.goals[*i]) == "failed").collect();
    if !failed.is_empty() {
        return NextAction::RetryFailed(failed);
    }
    NextAction::ResolveBlockers(state.incomplete)
}

// ───────────────────────────── 상태 요약 ─────────────────────────────

/// 원본 `UltragoalStatusSummary`.
struct Summary {
    exists: bool,
    status: &'static str,
    objective: Option<String>,
    current: Option<Value>,
    counts: Vec<(&'static str, u64)>,
    goals: Vec<Value>,
    /// `(예산, 쓴 횟수, 목표 id, 대상 종류)`.
    nudge: Option<(u64, u64, String, &'static str)>,
}

/// 원본 `resolveUltragoalNudgeBudget`(관대한 정책: 잘못된 층은 건너뛴다).
fn nudge_budget(cwd: &Path) -> u64 {
    nudge_budget_for(cwd, None)
}

/// 세션별 `agent_dir`를 받는 `resolveUltragoalNudgeBudget`.
pub(super) fn nudge_budget_for(cwd: &Path, agent_dir: Option<&Path>) -> u64 {
    ralplan_write::resolve_setting_lenient_with_agent_dir(cwd, agent_dir, "gjc.ultragoal.nudgeBudget", |v| v.as_f64().filter(|f| f.is_finite() && f.fract() == 0.0 && *f >= 0.0).map(|f| f as u64)).map_or(DEFAULT_NUDGE_BUDGET, |(b, _)| b)
}

/// 원본 `selectUltragoalNudgeTarget`(계승 울타리 제외 지원).
pub(super) fn nudge_target_with_exclusions(plan: &Plan, current_objective: Option<&str>, excluded: &[String]) -> Option<(String, &'static str)> {
    let is_excluded = |id: &str| excluded.iter().any(|e| e == id);
    if let Some(objective) = current_objective.map(str::trim).filter(|o| !o.is_empty())
        && let Some(g) = plan.goals.iter().find(|g| str_of(g, "objective").map(str::trim) == Some(objective) && schedulable(gstatus(g)) && !is_excluded(gid(g)))
    {
        return Some((gid(g).to_string(), "story"));
    }
    let filtered: Vec<Value> = if excluded.is_empty() { plan.goals.clone() } else { plan.goals.iter().filter(|g| !is_excluded(gid(g))).cloned().collect() };
    if let Some(i) = next_goal(&filtered, false)
        && let Some(g) = filtered.get(i)
    {
        return Some((gid(g).to_string(), "story"));
    }
    if completion(plan, false).needs_final_aggregate {
        let last = plan.goals.iter().rev().find(|g| gstatus(g) != "superseded")?;
        if !is_excluded(gid(last)) {
            return Some((gid(last).to_string(), "final_aggregate_receipt"));
        }
    }
    None
}

/// 원본 `recordUltragoalNudgeIfBudgetRemaining`: 장부 잠금 안에서 넛지 횟수를 세고 예산이 남으면 한 건 기록한다.
pub(super) fn record_nudge_if_budget_remaining(
    store: &Store,
    goal_id: &str,
    target_kind: &str,
    surface: &str,
    budget: u64,
    reason: &str,
    current_goal_objective: Option<&str>,
) -> Res<Option<(u64, u64, String)>> {
    if budget == 0 {
        return Ok(None);
    }
    let paths = Paths::new(store);
    let _lock = super::state_lock::hold(&paths.ledger)?;
    let ledger = read_ledger(&paths)?;
    let count = ledger.iter().filter(|e| str_of(e, "event") == Some("nudge") && str_of(e, "goalId") == Some(goal_id)).count() as u64;
    if count >= budget {
        return Ok(None);
    }
    let attempt = count + 1;
    let mut e = event(vec![
        ("event", json!("nudge")),
        ("goalId", json!(goal_id)),
        ("targetKind", json!(target_kind)),
        ("surface", json!(surface)),
        ("attempt", json!(attempt)),
        ("budget", json!(budget)),
        ("reason", json!(reason)),
    ]);
    if let Some(obj) = current_goal_objective.map(str::trim).filter(|o| !o.is_empty()) {
        e.insert("currentGoalObjective".into(), json!(obj));
    }
    append_ledger(store, &paths, e)?;
    Ok(Some((attempt, budget, goal_id.to_string())))
}

/// 원본 `getUltragoalStatus`.
fn summarize(cwd: &Path, paths: &Paths) -> Res<Summary> {
    let mut counts: Vec<(&'static str, u64)> = STATUSES.iter().map(|s| (*s, 0)).collect();
    let Some(plan) = read_plan(paths)? else {
        return Ok(Summary { exists: false, status: "missing", objective: None, current: None, counts, goals: Vec::new(), nudge: None });
    };
    for g in &plan.goals {
        if let Some(c) = counts.iter_mut().find(|(s, _)| *s == gstatus(g)) {
            c.1 += 1;
        }
    }
    let count = |name: &str| counts.iter().find(|(s, _)| *s == name).map_or(0, |c| c.1);
    let current = plan.goals.iter().find(|g| schedulable(gstatus(g))).cloned();
    let status = if !plan.goals.is_empty() && plan.goals.iter().all(|g| terminal_or_skipped(gstatus(g))) {
        "complete"
    } else if count("active") > 0 {
        "active"
    } else if count("failed") > 0 {
        "failed"
    } else if count("blocked") > 0 || count("review_blocked") > 0 {
        "blocked"
    } else {
        "pending"
    };
    let excluded = succession::read_fence_goal_ids(paths).unwrap_or_default();
    let nudge = match nudge_target_with_exclusions(&plan, current.as_ref().and_then(|g| str_of(g, "objective")), &excluded) {
        Some((goal_id, kind)) => {
            let budget = nudge_budget(cwd);
            let ledger = read_ledger(paths)?;
            let used = ledger.iter().filter(|e| str_of(e, "event") == Some("nudge") && str_of(e, "goalId") == Some(goal_id.as_str())).count() as u64;
            Some((budget, used, goal_id, kind))
        }
        None => None,
    };
    Ok(Summary { exists: true, status, objective: Some(plan.objective.clone()), current, counts, goals: plan.goals, nudge })
}

fn paths_json(paths: &Paths) -> Value {
    json!({"dir": display(&paths.dir), "briefPath": display(&paths.brief), "goalsPath": display(&paths.goals), "ledgerPath": display(&paths.ledger)})
}

fn counts_json(counts: &[(&str, u64)]) -> Value {
    Value::Object(counts.iter().map(|(k, v)| (k.to_string(), json!(v))).collect())
}

fn summary_json(s: &Summary, paths: &Paths) -> Value {
    let mut m = Map::new();
    m.insert("exists".into(), json!(s.exists));
    m.insert("status".into(), json!(s.status));
    m.insert("paths".into(), paths_json(paths));
    if let Some(o) = &s.objective {
        m.insert("gjcObjective".into(), json!(o));
    }
    if let Some(c) = &s.current {
        m.insert("currentGoal".into(), c.clone());
    }
    m.insert("counts".into(), counts_json(&s.counts));
    m.insert("goals".into(), Value::Array(s.goals.clone()));
    if let Some((budget, used, goal_id, kind)) = &s.nudge {
        m.insert("nudgeBudget".into(), json!(budget));
        m.insert("nudgeCount".into(), json!(used));
        m.insert("nudgeRemaining".into(), json!(budget.saturating_sub(*used)));
        m.insert("nudgeGoalId".into(), json!(goal_id));
        m.insert("nudgeTargetKind".into(), json!(kind));
    }
    Value::Object(m)
}

fn line(text: &str) -> String {
    gjc_tui::autocomplete::sanitize_display_line(text)
}

/// 원본 `renderUltragoalStatusMarkdown`.
fn render_status(s: &Summary, paths: &Paths) -> String {
    let goals_path = line(&display(&paths.goals));
    if !s.exists {
        return format!("# ultragoal status\n\n- status: missing\n- No ultragoal plan found at {goals_path}. Run `gjc ultragoal create-goals --brief \"...\"` first.\n");
    }
    let counts: Vec<String> = s.counts.iter().map(|(k, v)| format!("{}={v}", line(k))).collect();
    let mut lines = vec!["# ultragoal status".to_string(), String::new(), format!("- status: {}", line(s.status)), format!("- goals: {} ({})", s.goals.len(), counts.join(" "))];
    if let Some(o) = s.objective.as_deref().filter(|o| !o.is_empty()) {
        lines.push(format!("- objective: {}", gjc_core::sanitize::sanitize_text(o)));
    }
    if let Some(c) = &s.current {
        lines.push(format!("- current: {} ({})", line(gid(c)), line(gstatus(c))));
    }
    if let Some((budget, used, goal_id, kind)) = s.nudge.as_ref().filter(|n| !n.2.is_empty()) {
        lines.push(format!("- nudge: {} {used}/{budget} used ({} remaining) target={}", line(goal_id), budget.saturating_sub(*used), line(kind)));
    }
    lines.push(format!("- goals_path: {goals_path}"));
    lines.push(format!("- ledger_path: {}", line(&display(&paths.ledger))));
    format!("{}\n", lines.join("\n"))
}

// ───────────────────────────── create-goals ─────────────────────────────

fn is_placeholder(text: &str) -> bool {
    gjc_ui::deep_interview::is_workflow_placeholder(text)
}

/// 원본 `clampTitle`(UTF-16 길이로 잰다).
fn clamp_title(title: &str) -> String {
    let units: Vec<u16> = title.encode_utf16().collect();
    if units.len() > 80 { format!("{}...", String::from_utf16_lossy(&units[..77])) } else { title.to_string() }
}

fn first_non_empty_line(text: &str) -> Option<String> {
    split_lines(text).into_iter().map(str::trim).find(|l| !l.is_empty()).map(str::to_string)
}

/// `split(/\r?\n/)`.
fn split_lines(text: &str) -> Vec<&str> {
    text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect()
}

/// 원본 `parseGoalsFromBrief`: 0열의 `@goal` 줄이 이야기를 연다. 하나도 없으면 개요 전체가 목표 하나다.
fn parse_goals(brief: &str) -> Res<Vec<(String, String)>> {
    let delimiter = Regex::new(r"^@goal(?::|[ \t]+|$)[ \t]*([^\n\r\u{2028}\u{2029}]*)$").expect("정규식");
    let mut sections: Vec<(String, Vec<&str>)> = Vec::new();
    for l in split_lines(brief) {
        if let Some(c) = delimiter.captures(l) {
            sections.push((c[1].trim().to_string(), Vec::new()));
            continue;
        }
        if let Some(s) = sections.last_mut() {
            s.1.push(l);
        }
    }
    if sections.is_empty() {
        let title = first_non_empty_line(brief).map_or_else(|| "Complete ultragoal brief".to_string(), |l| clamp_title(&l));
        return Ok(vec![(title, brief.trim().to_string())]);
    }
    sections
        .into_iter()
        .enumerate()
        .map(|(i, (title, body))| {
            let body = body.join("\n").trim().to_string();
            let title = if title.is_empty() { first_non_empty_line(&body).unwrap_or_default() } else { title };
            if title.is_empty() && body.is_empty() {
                return Err(format!("ultragoal @goal block {} has no title or objective", i + 1));
            }
            if is_placeholder(if body.is_empty() { &title } else { &body }) {
                return Err(format!("ultragoal @goal block {} requires {PLACEHOLDER_CORRECTION}", i + 1));
            }
            let objective = if body.is_empty() { title.clone() } else { body };
            Ok((clamp_title(&title), objective))
        })
        .collect()
}

/// 원본 `stringArray`: 모두 글이면 다듬은 목록.
fn string_array(v: Option<&Value>) -> Option<Vec<String>> {
    let a = v?.as_array()?;
    a.iter().map(|x| x.as_str().map(|s| s.trim().to_string())).collect()
}

fn non_empty_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

/// 원본 `parseValidationBatchInput`: 묶음 메타데이터(멤버는 목표 차례로 정렬하고 해시를 단다).
fn parse_batches(value: &Value, goal_ids: &[String], mode: &str) -> Res<Vec<Value>> {
    let Some(rows) = value.as_array() else { return Err("validation batch JSON must be an array".into()) };
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    if mode != "aggregate" {
        return Err("validation batches require aggregate ultragoal mode".into());
    }
    let order = |id: &str| goal_ids.iter().position(|g| g == id).unwrap_or(0);
    let mut assigned: Vec<String> = Vec::new();
    let mut batches = Vec::new();
    for row in rows {
        if !row.is_object() {
            return Err("validation batch rows must be objects".into());
        }
        if row.get("schemaVersion") != Some(&json!(1)) && row.get("schemaVersion").and_then(Value::as_f64) != Some(1.0) {
            return Err("validation batch schemaVersion must be 1".into());
        }
        let Some(batch_id) = non_empty_str(row.get("batchId")) else { return Err("validation batch batchId is required".into()) };
        let final_id = non_empty_str(row.get("finalGoalId"));
        let Some(final_id) = final_id.filter(|f| goal_ids.contains(f)) else {
            return Err(format!("validation batch {batch_id} references unknown finalGoalId {}", non_empty_str(row.get("finalGoalId")).unwrap_or_default()));
        };
        let members = string_array(row.get("memberIds")).filter(|m| !m.is_empty()).ok_or_else(|| format!("validation batch {batch_id} memberIds must be non-empty"))?;
        if members.iter().any(String::is_empty) {
            return Err(format!("validation batch {batch_id} memberIds must contain only non-empty strings"));
        }
        let unique: std::collections::HashSet<&String> = members.iter().collect();
        if unique.len() != members.len() {
            return Err(format!("validation batch {batch_id} contains duplicate memberIds"));
        }
        for m in &members {
            if !goal_ids.contains(m) {
                return Err(format!("validation batch {batch_id} references unknown member {m}"));
            }
            if assigned.contains(m) {
                return Err(format!("Goal {m} belongs to more than one validation batch"));
            }
        }
        if !members.contains(&final_id) {
            return Err(format!("validation batch {batch_id} memberIds must contain finalGoalId {final_id}"));
        }
        assigned.extend(members.iter().cloned());
        let mut sorted = members.clone();
        sorted.sort_by_key(|m| order(m));
        let basis = json!({"schemaVersion": 1, "batchId": batch_id, "memberIds": sorted, "finalGoalId": final_id, "mode": "aggregate-only"});
        let mut meta = basis.as_object().cloned().unwrap_or_default();
        meta.insert("metadataHash".into(), json!(ultragoal::validation_batch_hash(&basis)));
        batches.push(Value::Object(meta));
    }
    Ok(batches)
}

/// 원본 `readBrief`.
fn read_brief(cwd: &Path, args: &[String]) -> Res<String> {
    if let Some(inline) = flag_value(args, "--brief") {
        return Ok(inline.to_string());
    }
    if let Some(file) = flag_value(args, "--brief-file") {
        let path = cwd.join(file);
        return fs::read_to_string(&path).map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { format!("ENOENT: no such file or directory, open '{}'", display(&path)) } else { e.to_string() });
    }
    if has_flag(args, "--from-stdin") {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s).map_err(|e| e.to_string())?;
        return Ok(s);
    }
    Err("create-goals requires --brief, --brief-file, or --from-stdin".into())
}

/// 원본 `createUltragoalPlan`.
fn create_plan(store: &Store, paths: &Paths, args: &[String]) -> Res<Plan> {
    let mode = if flag_value(args, "--gjc-goal-mode") == Some("per-story") { "per-story" } else { "aggregate" };
    let raw_brief = read_brief(&store.cwd, args)?;
    let brief = raw_brief.trim();
    if brief.is_empty() {
        return Err("ultragoal brief is required".into());
    }
    if is_placeholder(brief) {
        return Err(format!("ultragoal brief requires {PLACEHOLDER_CORRECTION}"));
    }
    let now = now_iso();
    let parsed = parse_goals(&raw_brief)?;
    let ids: Vec<String> = (1..=parsed.len()).map(|i| format!("G{i:03}")).collect();
    let batches = match flag_value(args, "--validation-batch-json").filter(|v| !v.is_empty()) {
        Some(v) => parse_batches(&read_structured(&store.cwd, v)?, &ids, mode)?,
        None => Vec::new(),
    };
    let goals = parsed
        .into_iter()
        .zip(&ids)
        .map(|((title, objective), id)| {
            let mut g = event(vec![("id", json!(id)), ("title", json!(title)), ("objective", json!(objective)), ("status", json!("pending")), ("createdAt", json!(now)), ("updatedAt", json!(now))]);
            if let Some(b) = batches.iter().rev().find(|b| b.get("memberIds").and_then(Value::as_array).is_some_and(|m| m.iter().any(|x| x.as_str() == Some(id)))) {
                g.insert("validationBatch".into(), b.clone());
            }
            Value::Object(g)
        })
        .collect();
    let mut plan = Plan {
        brief: brief.to_string(),
        mode: mode.to_string(),
        objective: DEFAULT_ULTRAGOAL_OBJECTIVE.to_string(),
        aliases: None,
        created_at: now.clone(),
        updated_at: now,
        goals,
        binding: Some(ralplan::capture_binding(&store.cwd, Some(&store.cwd))),
        revision: None,
    };
    write_plan(store, paths, &mut plan)?;
    let ids: Vec<Value> = plan.goals.iter().map(|g| json!(gid(g))).collect();
    append_ledger(store, paths, event(vec![("event", json!("plan_created")), ("goalIds", Value::Array(ids))]))?;
    Ok(plan)
}

/// 원본 `writePendingGoalModeRequest`(`commands/ultragoal.ts`가 계획을 만든 뒤 부른다).
fn write_goal_mode_request(store: &Store, paths: &Paths) {
    let plan = read_json(&paths.goals);
    let objective = plan.as_ref().and_then(|p| str_of(p, "gjcObjective")).map(str::trim).filter(|o| !o.is_empty()).unwrap_or(DEFAULT_ULTRAGOAL_OBJECTIVE).to_string();
    let goal_id = plan.as_ref().and_then(|p| p.pointer("/goals/0/id")).and_then(Value::as_str).unwrap_or("aggregate").to_string();
    let request = json!({
        "version": 1, "kind": "goal_mode_request", "source": "ultragoal", "objective": objective, "createdAt": now_iso(),
        "goalsPath": display(&paths.goals), "provenance": {"source": "ultragoal", "runId": store.session_id, "goalId": goal_id}, "sessionId": store.session_id,
    });
    let path = store.state_dir().join("goal-mode-request.json");
    if write_json(&path, &request).is_ok() {
        audit(store, "state", "write", &path);
        let _ = touch_activity(store, "goal-mode-request", &path);
    }
}

// ───────────────────────────── complete-goals ─────────────────────────────

/// 원본 `startNextUltragoalGoal`의 결과.
struct Started {
    plan: Plan,
    goal: Option<usize>,
    all_complete: bool,
    action: NextAction,
}

/// 원본 `assertCwdMatchesRepositoryBinding`.
fn assert_binding(cwd: &Path, bound: &Map<String, Value>) -> Res<()> {
    let active = ralplan::capture_binding(cwd, None);
    if ralplan::bindings_match(&active, bound) {
        return Ok(());
    }
    let s = |b: &Map<String, Value>, k: &str| b.get(k).and_then(Value::as_str).unwrap_or("none").to_string();
    Err(format!(
        "Active worktree does not match plan/task repository binding. A task cannot authorize a foreign repository by changing tasks[].repositoryBinding; start a new session in the approved worktree (for example, gjc --cwd <approved-worktree>) to establish task authority. active={} (commonDir={}) bound={} (commonDir={}).",
        s(&active, "worktreeRoot"),
        s(&active, "commonDir"),
        s(bound, "worktreeRoot"),
        s(bound, "commonDir")
    ))
}

/// 원본 `startNextUltragoalGoal`: 다음 목표를 진행 중으로 만들고 `goal_started`를 남긴다.
fn start_next(store: &Store, paths: &Paths, retry_failed: bool) -> Res<Started> {
    let mut plan = read_plan(paths)?.ok_or(NO_PLAN)?;
    let Some(binding) = &plan.binding else {
        return Err("Ultragoal plan is missing repositoryBinding; recreate goals so the plan is bound to an authoritative repository identity.".into());
    };
    assert_binding(&store.cwd, binding)?;
    succession::assert_adoption_published(paths)?;
    let next = next_goal(&plan.goals, retry_failed);
    if let Some(i) = next {
        succession::assert_not_fenced(paths, gid(&plan.goals[i]))?;
    }
    let Some(i) = next else {
        let all_complete = completion(&plan, retry_failed).all_complete;
        let action = resolve_next_action(&plan, retry_failed, None);
        return Ok(Started { plan, goal: None, all_complete, action });
    };
    if gstatus(&plan.goals[i]) != "active" {
        let now = now_iso();
        if let Some(g) = plan.goals[i].as_object_mut() {
            g.insert("status".into(), json!("active"));
            if !g.get("startedAt").is_some_and(Value::is_string) {
                g.insert("startedAt".into(), json!(now));
            }
            g.insert("updatedAt".into(), json!(now));
        }
        plan.updated_at = now;
        write_plan(store, paths, &mut plan)?;
        let id = gid(&plan.goals[i]).to_string();
        append_ledger(store, paths, event(vec![("event", json!("goal_started")), ("goalId", json!(id))]))?;
    }
    Ok(Started { plan, goal: Some(i), all_complete: false, action: NextAction::Execute(i) })
}

/// 원본 `renderCompleteHandoff`.
fn render_handoff(r: &Started, json_out: bool, paths: &Paths) -> String {
    let plan = &r.plan;
    let ids = |v: &[usize]| v.iter().map(|i| gid(&plan.goals[*i]).to_string()).collect::<Vec<_>>();
    if json_out {
        let kind = match &r.action {
            NextAction::None => "none",
            NextAction::Execute(_) => "execute-goal",
            NextAction::ResolveBlockers(_) => "resolve-blockers",
            NextAction::RetryFailed(_) => "retry-failed",
        };
        let mut m = event(vec![("ok", json!(true)), ("all_complete", json!(r.all_complete)), ("next_action", json!(kind)), ("gjc_objective", json!(plan.objective)), ("goals_path", json!(display(&paths.goals)))]);
        match &r.action {
            NextAction::Execute(i) => {
                m.insert("goal_id".into(), json!(gid(&plan.goals[*i])));
                m.insert("goal_status".into(), json!(gstatus(&plan.goals[*i])));
            }
            NextAction::ResolveBlockers(blocked) => {
                let rows: Vec<Value> = blocked
                    .iter()
                    .map(|i| {
                        let g = &plan.goals[*i];
                        let mut row = event(vec![("id", json!(gid(g))), ("status", json!(gstatus(g)))]);
                        if let Some(e) = non_empty_str(g.get("evidence")) {
                            row.insert("evidence".into(), json!(e));
                        }
                        Value::Object(row)
                    })
                    .collect();
                m.insert("blocked_goals".into(), Value::Array(rows));
                m.insert("blocked_goal_ids".into(), json!(ids(blocked)));
                m.insert("recovery_hints".into(), json!(["gjc ultragoal classify-blocker --help", "gjc ultragoal record-review-blockers --help", "gjc ultragoal steer --kind add_subgoal --help", "gjc ultragoal steer --kind mark_blocked_superseded --help"]));
            }
            NextAction::RetryFailed(failed) => {
                m.insert("failed_goal_ids".into(), json!(ids(failed)));
                m.insert("recovery_hints".into(), json!(["gjc ultragoal complete-goals --retry-failed"]));
            }
            NextAction::None => {}
        }
        return receipt_line(Value::Object(m));
    }
    match &r.action {
        NextAction::None => "ultragoal complete all=true\n".into(),
        _ if r.all_complete => "ultragoal complete all=true\n".into(),
        NextAction::Execute(i) => {
            let g = &plan.goals[*i];
            format!("ultragoal next-action=execute-goal goal-id={}\nobjective={}\ngjc-objective={}\ncheckpoint requires=architectReview:CLEAR+APPROVE,executorQa:passed\n", gid(g), str_of(g, "objective").unwrap_or(""), plan.objective)
        }
        NextAction::ResolveBlockers(blocked) if !blocked.is_empty() => {
            let statuses: Vec<String> = blocked.iter().map(|i| format!("{}:{}", gid(&plan.goals[*i]), gstatus(&plan.goals[*i]))).collect();
            format!(
                "ultragoal next-action=resolve-blockers\nblocked-goal-ids={}\nblocked-statuses={}\nhint=resolve blockers via classify-blocker / record-review-blockers / steer --kind add_subgoal (or audited mark_blocked_superseded); blocked goals stay unschedulable\n",
                ids(blocked).join(","),
                statuses.join(",")
            )
        }
        NextAction::RetryFailed(failed) if !failed.is_empty() => {
            format!("ultragoal next-action=retry-failed\nfailed-goal-ids={}\nhint=run `gjc ultragoal complete-goals --retry-failed` after the failure is addressed\n", ids(failed).join(","))
        }
        _ => "ultragoal next-action=resolve-blockers\nhint=no schedulable goal; inspect goals.json and ledger\n".into(),
    }
}

// ───────────────────────────── checkpoint ─────────────────────────────

/// 원본 `parseGoalStatus`.
fn parse_goal_status(value: Option<&str>) -> Res<&'static str> {
    value.and_then(|v| STATUSES.iter().find(|s| **s == v).copied()).ok_or_else(|| "checkpoint --status must be pending, active, complete, failed, blocked, review_blocked, or superseded".to_string())
}

/// 원본 `checkpointUltragoalGoalForSession`(완료가 아닌 상태).
fn checkpoint(store: &Store, paths: &Paths, goal_id: &str, status: &str, evidence: &str, quality_gate: Option<&str>) -> Res<Plan> {
    let mut plan = read_plan(paths)?.ok_or(NO_PLAN)?;
    let i = plan.goals.iter().position(|g| gid(g) == goal_id).ok_or_else(|| format!("No ultragoal goal found for {goal_id}."))?;
    succession::assert_adoption_published(paths)?;
    succession::assert_not_fenced(paths, goal_id)?;
    let evidence = evidence.trim();
    if evidence.is_empty() {
        return Err("checkpoint evidence is required".into());
    }
    let ledger = read_ledger(paths)?;
    let goal = &plan.goals[i];
    let matching = ledger.iter().any(|e| str_of(e, "event") == Some("goal_checkpointed") && str_of(e, "goalId") == Some(goal_id) && str_of(e, "status") == Some(status) && str_of(e, "evidence") == Some(evidence));
    if gstatus(goal) == status && str_of(goal, "evidence") == Some(evidence) && matching {
        return Ok(plan);
    }
    let quality = match quality_gate.filter(|q| !q.is_empty()) {
        Some(q) => Some(read_structured(&store.cwd, q)?),
        None => None,
    };
    let now = now_iso();
    let verification = plan.goals[i].get("completionVerification").cloned();
    if let Some(g) = plan.goals[i].as_object_mut() {
        g.insert("status".into(), json!(status));
        g.insert("evidence".into(), json!(evidence));
        g.insert("updatedAt".into(), json!(now));
    }
    plan.updated_at = now;
    // 원본: 검증은 잠금 밖에서 하고, 입양 발행·울타리 재확인과 계획 쓰기만 계획 소유 잠금 안에서 한다.
    let lock = super::state_lock::hold(&paths.goals)?;
    succession::assert_adoption_published(paths)?;
    succession::assert_not_fenced(paths, goal_id)?;
    write_plan(store, paths, &mut plan)?;
    drop(lock);
    let mut e = event(vec![("event", json!("goal_checkpointed")), ("goalId", json!(goal_id)), ("status", json!(status)), ("evidence", json!(evidence))]);
    if let Some(q) = quality {
        e.insert("qualityGateJson".into(), q);
    }
    if let Some(v) = verification {
        e.insert("completionVerification".into(), v);
    }
    append_ledger(store, paths, e)?;
    Ok(plan)
}

// ───────────────────────────── 상태 맞추기 ─────────────────────────────

/// 원본 `buildHudForMode("ultragoal", …)` → `buildUltragoalHudSummary`.
fn build_hud(merged: &Map<String, Value>, phase: &str) -> Value {
    let goals: Vec<&Value> = merged.get("goals").and_then(Value::as_array).map(|a| a.iter().filter(|g| ["id", "title", "status"].iter().all(|k| g.get(*k).is_some_and(Value::is_string))).collect()).unwrap_or_default();
    let count = |s: &str| goals.iter().filter(|g| gstatus(g) == s).count();
    let current = goals.iter().find(|g| gstatus(g) == "active").or_else(|| goals.iter().find(|g| gstatus(g) == "pending"));
    let status = merged.get("status").and_then(Value::as_str).unwrap_or(phase);
    let blockers = count("blocked") + count("review_blocked") + count("failed");
    let chip = |label: &str, value: String, priority: u64| (!value.is_empty()).then(|| json!({"label": label, "value": value, "priority": priority}));
    let ledger = merged.get("latestLedgerEvent").filter(|v| v.is_object()).and_then(|l| {
        let event = str_of(l, "event").filter(|e| !e.is_empty())?;
        Some([Some(event), str_of(l, "kind"), str_of(l, "goalId")].into_iter().flatten().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(":"))
    });
    let mut status_chip = chip("status", status.to_string(), 30);
    if let (Some(c), true) = (status_chip.as_mut().and_then(Value::as_object_mut), status == "complete") {
        c.insert("severity".into(), json!("success"));
    }
    let chips: Vec<Value> = [
        (blockers > 0).then(|| json!({"label": "blocked", "value": blockers.to_string(), "priority": 5, "severity": "blocked"})),
        chip("goals", format!("{}/{}", count("complete"), goals.len()), 10),
        chip("current", current.map_or_else(|| status.to_string(), |g| format!("{}:{}", gid(g), str_of(g, "title").unwrap_or(""))), 20),
        status_chip,
        ledger.and_then(|l| chip("ledger", l, 35)),
    ]
    .into_iter()
    .flatten()
    .collect();
    json!({"version": 1, "chips": chips, "updated_at": now_iso()})
}

/// 원본 `reconcileUltragoalState` → `reconcileWorkflowSkillState`: 계획·장부에서 모드 상태·진행 항목·스냅숏을 다시 만든다.
fn reconcile(store: &Store, paths: &Paths) -> Res<()> {
    let summary = summarize(&store.cwd, paths)?;
    let status = summary.status;
    let active = summary.exists && status != "complete";
    let mut payload = event(vec![
        ("skill", json!(SKILL)),
        ("status", json!(status)),
        ("current_phase", json!(status)),
        ("active", json!(active)),
        ("goals", Value::Array(summary.goals.iter().map(|g| json!({"id": gid(g), "title": str_of(g, "title").unwrap_or(""), "status": gstatus(g)})).collect())),
        ("counts", counts_json(&summary.counts)),
        ("active_goal_id", summary.current.as_ref().map_or(Value::Null, |g| json!(gid(g)))),
        ("ledger_path", json!(display(&paths.ledger))),
        ("brief_path", json!(display(&paths.brief))),
        ("goals_path", json!(display(&paths.goals))),
    ]);
    if let Some(o) = &summary.objective {
        payload.insert("gjc_objective".into(), json!(o));
    }
    if let Some((budget, used, goal_id, kind)) = &summary.nudge {
        payload.insert("nudge_budget".into(), json!(budget));
        payload.insert("nudge_count".into(), json!(used));
        payload.insert("nudge_remaining".into(), json!(budget.saturating_sub(*used)));
        payload.insert("nudge_goal_id".into(), json!(goal_id));
        payload.insert("nudge_target_kind".into(), json!(kind));
    }
    let ledger_text = fs::read_to_string(&paths.ledger).unwrap_or_default();
    let latest = ledger_text.lines().map(str::trim).filter(|l| !l.is_empty()).rev().find_map(|l| {
        let row: Value = serde_json::from_str(l).ok()?;
        let event = str_of(&row, "event").or_else(|| str_of(&row, "type"))?.to_string();
        Some((row, event))
    });
    if let Some((row, ev)) = latest {
        let truthy = |v: &Value| !matches!(v, Value::Null | Value::Bool(false)) && v.as_str() != Some("") && v.as_f64() != Some(0.0);
        let mut l = event(vec![("event", json!(ev))]);
        for key in ["goalId", "timestamp"] {
            if let Some(v) = row.get(key).filter(|v| truthy(v)) {
                l.insert(key.into(), v.clone());
            }
        }
        for key in ["kind", "evidence"] {
            if let Some(v) = row.get(key).filter(|v| v.is_string()) {
                l.insert(key.into(), v.clone());
            }
        }
        payload.insert("latestLedgerEvent".into(), Value::Object(l));
    }
    let plan_rev = read_plan(paths)?.and_then(|p| p.revision).unwrap_or(0.0);
    let ledger_lines = ledger_text.split('\n').filter(|l| !l.trim().is_empty()).count() as f64;
    let source = plan_rev.max(ledger_lines);
    write_reconciled(store, status, active, payload, (source > 0.0).then_some(source as u64))
}

/// 원본 `reconcileWorkflowSkillStateUnlocked`: 영수증(`verb: reconcile`, 강제)을 달아 모드 상태를 쓰고 진행 항목·스냅숏을 맞춘다.
fn write_reconciled(store: &Store, phase: &str, active: bool, payload: Map<String, Value>, source: Option<u64>) -> Res<()> {
    let path = store.mode_path(SKILL);
    let existing = read_json(&path).and_then(|v| v.as_object().cloned()).unwrap_or_default();
    let now = now_iso();
    let mutation = format!("{SKILL}:reconcile:{now}");
    let from = existing.get("current_phase").and_then(Value::as_str).map(|s| s.trim().to_string());
    let mut receipt = event(vec![
        ("version", json!(1)),
        ("skill", json!(SKILL)),
        ("owner", json!("gjc-runtime")),
        ("command", json!(format!("gjc {SKILL} (reconcile)"))),
        ("state_path", json!(display(&store.snapshot_path()))),
        ("storage_path", json!(display(&path))),
        ("mutated_at", json!(now)),
        ("fresh_until", json!(plus_fresh(&now))),
        ("status", json!("fresh")),
        ("mutation_id", json!(mutation)),
        ("verb", json!("reconcile")),
        ("forced", json!(true)),
    ]);
    if let Some(f) = &from {
        receipt.insert("from_phase".into(), json!(f));
    }
    receipt.insert("to_phase".into(), json!(phase));
    let mut merged = existing.clone();
    for (k, v) in payload {
        if v.is_null() {
            merged.shift_remove(&k);
        } else {
            merged.insert(k, v);
        }
    }
    merged.insert("skill".into(), json!(SKILL));
    merged.insert("current_phase".into(), json!(phase));
    merged.insert("active".into(), json!(active));
    merged.insert("version".into(), json!(2));
    merged.insert("updated_at".into(), json!(now));
    merged.insert("receipt".into(), Value::Object(receipt.clone()));
    if !merged.get("session_id").is_some_and(Value::is_string) {
        merged.insert("session_id".into(), json!(store.session_id));
    }
    let hud = build_hud(&merged, phase);
    let rev = revision(&Value::Object(existing)) + 1;
    merged.shift_remove("state_revision");
    merged.insert("state_revision".into(), json!(rev));
    let mut value = Value::Object(merged);
    let sha = json!({"algorithm": "sha256", "value": content_hash(&value), "covered_path": display(&path), "computed_at": now_iso()});
    if let Some(r) = value.get_mut("receipt").and_then(Value::as_object_mut) {
        r.insert("content_sha256".into(), sha);
    }
    write_json(&path, &value).map_err(|e| io_err(e, &path))?;
    let mut extra = Map::new();
    if let Some(f) = &from {
        extra.insert("from_phase".into(), json!(f));
    }
    extra.insert("to_phase".into(), json!(phase));
    store.audit_line(AuditLine { skill: Some(SKILL), category: "state", verb: "reconcile", owner: "gjc-runtime", mutation_id: &mutation, extra, forced: true, paths: std::slice::from_ref(&path) });
    if active {
        store.supersede_upstream(SKILL);
        let entry = event(vec![("hud", hud), ("receipt", Value::Object(receipt)), ("source_state_revision", json!(source.unwrap_or(rev)))]);
        if store.upsert_entry(SKILL, phase, true, &now, entry)? {
            store.audit(None, "write-active-entry", "gjc-runtime", false, &[store.entry_path(SKILL)]);
        }
    } else {
        store.remove_entry(SKILL, "gjc-runtime");
    }
    store.rebuild_snapshot(Some(SKILL), None, false)?;
    store.audit(None, "rebuild-active-snapshot", "gjc-runtime", false, &[store.snapshot_path()]);
    store.touch_activity(&path);
    Ok(())
}

// ───────────────────────────── 진입점 ─────────────────────────────

/// 원본 `dispatchUltragoalCommand`.
fn dispatch(command: &str, args: &[String], store: &Store, paths: &Paths, goal_mode: &std::cell::Cell<bool>) -> Result<String, Stop> {
    let json_out = has_flag(args, "--json");
    // 원본 `startNextUltragoalGoal`: 다음 목표 고르기와 기록 전체가 계획 소유 잠금(`withUltragoalPlanOwnership`) 안이다.
    let _lock = if command == "complete-goals" { Some(super::state_lock::hold(&paths.goals)?) } else { None };
    match command {
        "status" => {
            let s = summarize(&store.cwd, paths)?;
            Ok(if json_out { format!("{}\n", serde_json::to_string_pretty(&summary_json(&s, paths)).unwrap_or_default()) } else { render_status(&s, paths) })
        }
        "create" | "create-goals" => {
            let plan = create_plan(store, paths, args)?;
            let n = plan.goals.len();
            Ok(if json_out {
                receipt_line(json!({"ok": true, "goals_count": n, "goal_ids": plan.goals.iter().map(gid).collect::<Vec<_>>(), "goals_path": display(&paths.goals)}))
            } else {
                format!("Created ultragoal plan with {n} goal{} at {}.\n", if n == 1 { "" } else { "s" }, display(&paths.goals))
            })
        }
        "complete-goals" => {
            let started = start_next(store, paths, has_flag(args, "--retry-failed"))?;
            let _ = started.goal;
            Ok(render_handoff(&started, json_out, paths))
        }
        "checkpoint" => {
            let goal_id = flag_value(args, "--goal-id").unwrap_or("");
            let status = parse_goal_status(flag_value(args, "--status"))?;
            let evidence = flag_value(args, "--evidence").unwrap_or("");
            let quality_gate = flag_value(args, "--quality-gate-json");
            if status == "complete" {
                return Ok(complete::checkpoint_and_continue(store, paths, goal_id, evidence, quality_gate, json_out)?);
            }
            let plan = checkpoint(store, paths, goal_id, status, evidence, quality_gate)?;
            let goal = plan.goals.iter().find(|g| gid(g) == goal_id).cloned().ok_or_else(|| format!("No ultragoal goal found for {goal_id}."))?;
            let next = completion(&plan, false).next;
            Ok(complete::render(&plan, &goal, status, next, false, json_out, paths))
        }
        "steer" => Ok(steer::steer(store, paths, args, json_out)?),
        "record-review-blockers" => Ok(steer::record_review_blockers(store, paths, args, json_out)?),
        "classify-blocker" => Ok(steer::classify_blocker(store, paths, args, json_out)?),
        "record-critic-verdict" => Ok(steer::record_critic_verdict(store, paths, args, json_out)?),
        "record-critic-gate-override" => Ok(steer::record_critic_gate_override(store, paths, args, json_out)?),
        "quality-gate" => qgate::run(store, paths, args, json_out),
        "review" => {
            let (out, blockers) = review::review(store, paths, args, json_out)?;
            goal_mode.set(blockers);
            Ok(out)
        }
        "succession" => succession::run(store, paths, args),
        other => Err(Stop::Fail(format!("Unknown gjc ultragoal command: {other}"))),
    }
}

/// 명령이 끝나지 못한 까닭: 원본과 같은 오류.
enum Stop {
    Fail(String),
    /// 표준 출력과 함께 끝나는 실패(`quality-gate validate --json`).
    Exit(i32, String),
}

impl From<String> for Stop {
    fn from(s: String) -> Self {
        Stop::Fail(s)
    }
}

impl From<&str> for Stop {
    fn from(s: &str) -> Self {
        Stop::Fail(s.to_string())
    }
}

/// `gjcn ultragoal …`(원본 `runNativeUltragoalCommand` + `commands/ultragoal.ts`). 모든 동사를 다루므로 늘 `Some`.
pub fn run(args: &[String], cwd: &Path, env_session: Option<&str>) -> Option<CliOutcome> {
    if let Some(help) = render_help(args) {
        return Some(CliOutcome::ok(help));
    }
    let session = match ralplan::resolve_session(&[], env_session) {
        Ok(s) => s,
        Err(f) => return Some(CliOutcome::fail_with(1, f.message)),
    };
    let store = Store::new(cwd, &session);
    let paths = Paths::new(&store);
    let command = command_name(args);
    let goal_mode = std::cell::Cell::new(false);
    let stdout = match dispatch(&command, args, &store, &paths, &goal_mode) {
        Ok(out) => out,
        Err(Stop::Fail(e)) => return Some(CliOutcome::fail_with(1, e)),
        Err(Stop::Exit(code, stdout)) => return Some(CliOutcome { code, stdout, stderr: String::new() }),
    };
    let mut out = CliOutcome::ok(stdout);
    if RECONCILE_COMMANDS.contains(&command.as_str())
        && let Err(e) = reconcile(&store, &paths)
    {
        out.stderr = format!("ultragoal state reconciliation failed: {e}");
        let _ = append_ledger(&store, &paths, event(vec![("type", json!("reconcile_failed")), ("error", json!(e))]));
    }
    // 원본 `commands/ultragoal.ts`: `create`·`create-goals`가 성공하면 목표 모드 요청을 남긴다(첫 위치 인자로 가린다).
    // `review --mode review-start`가 막힘 목표를 남겼을 때도 같다.
    if args.iter().find(|a| !a.starts_with('-')).is_some_and(|a| a == "create" || a == "create-goals") || goal_mode.get() {
        write_goal_mode_request(&store, &paths);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn 명령_이름은_값_플래그를_건너뛴다() {
        assert_eq!(command_name(&args(&["--brief", "checkpoint", "create-goals"])), "create-goals");
        assert_eq!(command_name(&args(&["--json"])), "status");
        assert_eq!(command_name(&args(&["--help", "steer"])), "steer");
    }

    #[test]
    fn 도움말은_동사별_또는_일반() {
        assert!(render_help(&args(&["status"])).is_none());
        let verb = render_help(&args(&["help", "checkpoint"])).unwrap();
        assert_ne!(verb, ug_help::GENERAL_HELP);
        assert_eq!(render_help(&args(&["steer", "--help"])).unwrap(), ug_help::GENERAL_HELP);
    }

    #[test]
    fn 목표_구획은_0열_goal_줄만_연다() {
        let goals = parse_goals("intro\n@goal: 하나\n본문1\n  @goal: 들여쓴 줄\n@goalish x\n@goal\n둘째 첫 줄\n").unwrap();
        assert_eq!(goals.len(), 2);
        assert_eq!(goals[0].0, "하나");
        assert_eq!(goals[0].1, "본문1\n  @goal: 들여쓴 줄\n@goalish x");
        assert_eq!(goals[1], ("둘째 첫 줄".to_string(), "둘째 첫 줄".to_string()));
        assert!(parse_goals("@goal: TODO\n").unwrap_err().contains("block 1 requires"));
        assert!(parse_goals("@goal:\n\n").unwrap_err().contains("has no title or objective"));
    }

    #[test]
    fn 구획이_없으면_개요_전체가_목표_하나() {
        let long = "가".repeat(90);
        let goals = parse_goals(&format!("\n{long}\n더\n")).unwrap();
        assert_eq!(goals.len(), 1);
        assert_eq!(goals[0].0.chars().count(), 80);
        assert!(goals[0].0.ends_with("..."));
    }

    #[test]
    fn 다음_행동은_막힘과_실패를_가른다() {
        let plan = |statuses: &[&str]| Plan {
            brief: "b".into(),
            mode: "aggregate".into(),
            objective: "o".into(),
            aliases: None,
            created_at: String::new(),
            updated_at: String::new(),
            goals: statuses.iter().enumerate().map(|(i, s)| json!({"id": format!("G{i}"), "status": s})).collect(),
            binding: None,
            revision: None,
        };
        assert!(matches!(resolve_next_action(&plan(&["complete", "superseded"]), false, None), NextAction::None));
        assert!(matches!(resolve_next_action(&plan(&["complete", "pending"]), false, None), NextAction::Execute(1)));
        assert!(matches!(resolve_next_action(&plan(&["blocked", "failed"]), false, None), NextAction::ResolveBlockers(v) if v == vec![0]));
        assert!(matches!(resolve_next_action(&plan(&["complete", "failed"]), false, None), NextAction::RetryFailed(v) if v == vec![1]));
        assert!(matches!(resolve_next_action(&plan(&["complete", "failed"]), true, None), NextAction::Execute(1)));
    }
}

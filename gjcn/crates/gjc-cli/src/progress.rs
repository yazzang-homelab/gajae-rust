//! 호스트 조회 `session.progress`(Q32)의 프로젝트 진행 스냅샷 `gjc.project_progress.v1`
//! (0.20.0 `upstream/packages/coding-agent/src/progress/`).
//!
//! - 입력 수집: `collect-project-progress.ts`(`collectProjectProgressInput`·`readWorkflows`·`readUltragoal`). 목표·할 일은 세션이 쥔 상태,
//!   워크플로 항목·ultragoal 계획은 `.gjc/_session-<id>` 아래 파일이다. 읽다 실패한 출처는 어림하지 않고 `unreadable`로 알리고 뺀다.
//! - 계산: `project-progress.ts`(`computeProjectProgress`: 이야기·할 일·에이전트 셈, 진행률 기준, 주의 신호, 머리말).
//! - 모양: `progress-snapshot.ts`(`toProjectProgressSnapshot`)와 `progress-contract.ts`(상한 `PROGRESS_SNAPSHOT_LIMITS`, `boundSnapshotText`).
//!
//! 이 구현과 원본의 차이
//! - 하위 에이전트가 없어 `agents`는 늘 0이다.
//! - 워크플로 상태 판독(`readVisibleSkillActiveStateWithStatus`, `skill-state/active-state.ts` 905–946)은 항목 파일(권위)과 스냅숏의 정합 판정
//!   (`read`·`recovered`·`discarded`·`unresolved`·`failed`)을 그대로 따른다. 같은 계열의 파이프라인 정리(`collapsePlanningPipeline`)와
//!   순서(`comparePipelineEntry`)도 따르되, 파이프라인 밖 항목끼리의 최근순(`entryRecency`)은 파일 이름 차례로 갈음한다.
//! - 할 일은 세션이 쥔 현재 목록이다(원본은 저장된 가지의 마지막 목록을 먼저 읽는다).

use serde_json::{Map, Value, json};
use std::path::Path;

use crate::workflow_state::{Store, read_ultragoal_stories};

/// `PROGRESS_SNAPSHOT_LIMITS`.
const MAX_STORIES: usize = 100;
const MAX_TODOS: usize = 100;
const MAX_WORKFLOWS: usize = 16;
const MAX_ATTENTION: usize = 50;
const MAX_TEXT: usize = 300;
/// `HUD_TEXT_LIMIT`·`HUD_CHIP_LIMIT`.
const HUD_TEXT: usize = 80;
const HUD_CHIPS: usize = 6;
const SEVERITIES: [&str; 5] = ["info", "warning", "blocked", "error", "success"];

pub struct GoalIn {
    pub objective: String,
    pub status: String,
    pub time_used_seconds: u64,
}

pub struct TodoIn {
    pub content: String,
    pub status: String,
}

struct Chip {
    label: String,
    value: Option<String>,
    severity: Option<String>,
}

struct Workflow {
    skill: String,
    phase: String,
    summary: Option<String>,
    chips: Vec<Chip>,
}

struct Story {
    id: String,
    title: String,
    status: String,
    receipt: bool,
}

/// 세션이 쥔 상태. 워크플로·계획은 `cwd`·`session_id`로 파일에서 읽는다.
pub struct View<'a> {
    pub cwd: &'a Path,
    pub session_id: &'a str,
    pub goal: Option<GoalIn>,
    pub todos: Vec<TodoIn>,
}

/// 원본 `sanitizeDisplayLine`: 줄바꿈 묶음은 공백 하나로, 제어열을 지우고, 글 방향 제어 글자를 뺀다.
fn display_line(text: &str) -> String {
    let mut flat = String::with_capacity(text.len());
    let mut in_break = false;
    for c in text.chars() {
        if c == '\r' || c == '\n' {
            if !in_break {
                flat.push(' ');
            }
            in_break = true;
        } else {
            in_break = false;
            flat.push(c);
        }
    }
    gjc_core::sanitize_text(&flat).chars().filter(|c| !matches!(*c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')).collect()
}

/// 앞 `max` UTF-16 단위까지(글자 경계에서 자른다).
fn take_units(text: &str, max: usize) -> &str {
    let mut units = 0;
    for (index, c) in text.char_indices() {
        units += c.len_utf16();
        if units > max {
            return &text[..index];
        }
    }
    text
}

fn units(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// 원본 `boundSnapshotText`: 제어열을 지우고 공백을 하나로 줄이고 길이를 묶는다.
pub fn bound_text(text: &str, max: usize) -> String {
    let clean = display_line(text).split_whitespace().collect::<Vec<_>>().join(" ");
    if units(&clean) > max { format!("{}…", take_units(&clean, max - 1)) } else { clean }
}

fn bound(text: &str) -> String {
    bound_text(text, MAX_TEXT)
}

/// 원본 `sanitizeHudString`.
fn hud_string(value: Option<&Value>, limit: usize) -> Option<String> {
    let text = value?.as_str()?;
    let cleaned = gjc_core::sanitize_text(text);
    let flat: String = cleaned.chars().map(|c| if matches!(c, '\r' | '\n' | '\t') { ' ' } else { c }).collect();
    let trimmed = flat.trim();
    (!trimmed.is_empty()).then(|| take_units(trimmed, limit).to_string())
}

/// 원본 `normalizeWorkflowHudSummary`: 요약과 칩.
fn hud(raw: Option<&Value>) -> (Option<String>, Vec<Chip>) {
    let Some(record) = raw.filter(|r| r.is_object() && r.get("version") == Some(&json!(1))) else { return (None, Vec::new()) };
    let chips = record
        .get("chips")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|chip| {
            let object = chip.as_object()?;
            let label = hud_string(object.get("label"), 32)?;
            let severity = object.get("severity").and_then(Value::as_str).filter(|s| SEVERITIES.contains(s)).map(str::to_string);
            Some(Chip { label, value: hud_string(object.get("value"), HUD_TEXT), severity })
        })
        .take(HUD_CHIPS)
        .collect();
    (hud_string(record.get("summary"), HUD_TEXT), chips)
}

fn trimmed(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or("").trim().to_string()
}

fn pipeline_rank(skill: &str) -> Option<i32> {
    ["deep-interview", "ralplan", "ultragoal"].iter().position(|s| *s == skill).map(|i| i as i32)
}

/// 워크플로 상태 판독 결과(원본 `VisibleSkillActiveStateReadStatus` 중 실패가 아닌 것).
#[derive(PartialEq)]
enum Read {
    Absent,
    Loaded,
    Recovered,
    Discarded,
    Unresolved,
}

/// 원본 `readVisibleSkillActiveStateWithStatus` + `readWorkflows`. 판독 불능이면 `Err`.
fn read_workflows(store: &Store) -> Result<(Read, Vec<Workflow>), ()> {
    let snapshot_path = store.snapshot_path();
    let (snapshot, snapshot_unreadable) = match std::fs::read_to_string(&snapshot_path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(v) if v.is_object() => (Some(v), false),
            _ => (None, true),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, false),
        Err(_) => (None, true),
    };
    let entries = read_entries_strict(store)?;
    let visible = |rows: &[Value]| -> Vec<Workflow> { workflows(rows) };
    if snapshot_unreadable {
        if entries.is_empty() {
            return Err(());
        }
        return Ok((Read::Recovered, visible(&entries)));
    }
    let Some(snapshot) = snapshot else {
        return Ok(if entries.is_empty() { (Read::Absent, Vec::new()) } else { (Read::Loaded, visible(&entries)) });
    };
    let rows = snapshot_rows(&snapshot);
    let Some(_) = snapshot.get("active_skills").and_then(Value::as_array) else {
        // 옛 최상위 기록: 자기 행이 그대로 보인다(항목 파일이 같은 스킬이면 그쪽이 이긴다).
        let mut merged: Vec<Value> = rows.into_iter().filter(|r| !entries.iter().any(|e| trimmed(e, "skill") == trimmed(r, "skill"))).collect();
        merged.extend(entries);
        return Ok((Read::Loaded, visible(&merged)));
    };
    let derived = snapshot.get("state_revision").and_then(Value::as_f64).is_some_and(|r| r > 0.0);
    let backed: Vec<String> = entries.iter().filter(|e| e.get("active") != Some(&json!(false))).map(|e| trimmed(e, "skill")).collect();
    let unbacked = rows.iter().any(|r| r.get("active") != Some(&json!(false)) && !backed.contains(&trimmed(r, "skill")));
    let state = visible(&entries);
    Ok(if !unbacked { (Read::Loaded, state) } else if derived { (Read::Discarded, state) } else { (Read::Unresolved, state) })
}

/// 원본 `rawActiveEntries`: 스냅숏의 `active_skills` 행(스킬 이름이 있는 객체), 없으면 옛 최상위 행.
fn snapshot_rows(snapshot: &Value) -> Vec<Value> {
    let mut rows: Vec<Value> = snapshot
        .get("active_skills")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|r| r.is_object() && !trimmed(r, "skill").is_empty())
        .cloned()
        .collect();
    if rows.is_empty() && snapshot.get("active") == Some(&json!(true)) && !trimmed(snapshot, "skill").is_empty() {
        rows.push(json!({"skill": trimmed(snapshot, "skill"), "phase": snapshot.get("phase").cloned().unwrap_or(Value::Null), "active": true}));
    }
    rows
}

/// 원본 `readActiveEntriesStrict`: `active/*.json`을 이름순으로. 스킬 이름이 없거나 읽을 수 없으면 `Err`.
fn read_entries_strict(store: &Store) -> Result<Vec<Value>, ()> {
    let dir = store.state_dir().join("active");
    let mut names: Vec<std::path::PathBuf> = match std::fs::read_dir(&dir) {
        Ok(d) => d.filter_map(Result::ok).map(|e| e.path()).collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(()),
    };
    names.sort();
    let mut out = Vec::new();
    for path in names.iter().filter(|p| p.extension().is_some_and(|e| e == "json")) {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(()),
        };
        let value: Value = serde_json::from_str(&text).map_err(|_| ())?;
        if !value.is_object() || trimmed(&value, "skill").is_empty() {
            return Err(());
        }
        out.push(value);
    }
    Ok(out)
}

/// 보이는 활성 항목(`mergeVisibleEntries`의 뒷부분): 켜진 것만, 같은 스킬은 뒤가 이기고, 기획 파이프라인은 가장 앞선 하나만 남기고,
/// 파이프라인 항목을 앞세운다(깊을수록 앞).
fn workflows(rows: &[Value]) -> Vec<Workflow> {
    let mut winners: Vec<&Value> = Vec::new();
    for row in rows {
        let skill = trimmed(row, "skill");
        match winners.iter().position(|w| trimmed(w, "skill") == skill) {
            Some(i) => winners[i] = row,
            None => winners.push(row),
        }
    }
    winners.retain(|w| w.get("active") != Some(&json!(false)));
    let top = winners.iter().filter_map(|w| pipeline_rank(&trimmed(w, "skill"))).max();
    winners.retain(|w| match pipeline_rank(&trimmed(w, "skill")) {
        Some(rank) => Some(rank) == top,
        None => true,
    });
    winners.sort_by_key(|w| std::cmp::Reverse(pipeline_rank(&trimmed(w, "skill")).unwrap_or(-1)));
    winners
        .into_iter()
        .map(|entry| {
            let (summary, chips) = hud(entry.get("hud"));
            Workflow {
                skill: trimmed(entry, "skill"),
                phase: Some(trimmed(entry, "phase")).filter(|p| !p.is_empty()).unwrap_or_else(|| "unknown".into()),
                summary,
                chips,
            }
        })
        .collect()
}

/// 원본 `displayPercent`.
fn display_percent(done: usize, total: usize) -> Option<u64> {
    if total == 0 {
        return None;
    }
    if done >= total {
        return Some(100);
    }
    if done == 0 {
        return Some(0);
    }
    Some(((done as f64 / total as f64) * 100.0).round().clamp(1.0, 99.0) as u64)
}

struct Signal {
    kind: &'static str,
    source: &'static str,
    reference: Option<String>,
    text: String,
}

fn source_label(source: &str) -> &'static str {
    if source == "workflow-state" { "Workflow state" } else { "Ultragoal plan" }
}

/// 입력 수집과 계산(원본 `buildSessionProjectProgress`).
pub fn snapshot(view: &View) -> Value {
    let store = Store::new(view.cwd, view.session_id);
    let (mut unreadable, mut recovered, mut discarded, mut unresolved) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut flows = Vec::new();
    let mut ultragoal: Option<(String, Vec<Story>)> = None;
    let session_state_read = !view.session_id.trim().is_empty();
    if session_state_read {
        match read_workflows(&store) {
            Err(()) => unreadable.push("workflow-state"),
            Ok((status, found)) => {
                flows = found;
                match status {
                    Read::Recovered => recovered.push("workflow-state"),
                    Read::Discarded => discarded.push("workflow-state"),
                    Read::Unresolved => unresolved.push("workflow-state"),
                    Read::Absent | Read::Loaded => {}
                }
            }
        }
        match read_ultragoal_stories(store.state_dir().parent().unwrap_or(view.cwd)) {
            Ok(Some((objective, stories))) => {
                ultragoal = Some((objective, stories.into_iter().map(|(id, title, status, receipt)| Story { id, title, status, receipt }).collect()));
            }
            Ok(None) => {}
            Err(_) => unreadable.push("ultragoal-plan"),
        }
    }
    compute(view, flows, ultragoal, session_state_read, [unreadable, recovered, discarded, unresolved])
}

fn compute(view: &View, flows: Vec<Workflow>, ultragoal: Option<(String, Vec<Story>)>, session_state_read: bool, sources: [Vec<&'static str>; 4]) -> Value {
    let [unreadable, recovered, discarded, unresolved] = sources;
    let blocking = |s: &str| matches!(s, "failed" | "blocked" | "review_blocked");

    // 이야기 셈(`countStories`).
    let stories = ultragoal.as_ref().map(|(_, list)| {
        let mut c = [0usize; 7]; // total, complete, active, pending, blocked, superseded, verified
        for story in list {
            if story.status == "superseded" {
                c[5] += 1;
                continue;
            }
            c[0] += 1;
            match story.status.as_str() {
                "complete" => {
                    c[1] += 1;
                    c[6] += usize::from(story.receipt);
                }
                "active" => c[2] += 1,
                "pending" => c[3] += 1,
                s if blocking(s) => c[4] += 1,
                _ => {}
            }
        }
        // `selectNextSchedulableGoal(stories, false)`: 활성, 없으면 대기. 실패는 다시 시도하지 않는다.
        let current = list.iter().find(|s| s.status == "active").or_else(|| list.iter().find(|s| s.status == "pending"));
        (c, current.map(|s| (s.id.clone(), s.title.clone())))
    });
    // 할 일 셈(`countTodos`).
    let todo_counts = (!view.todos.is_empty()).then(|| {
        let mut c = [0usize; 5]; // total, completed, inProgress, pending, abandoned
        for todo in &view.todos {
            if todo.status == "abandoned" {
                c[4] += 1;
                continue;
            }
            c[0] += 1;
            match todo.status.as_str() {
                "completed" => c[1] += 1,
                "in_progress" => c[2] += 1,
                _ => c[3] += 1,
            }
        }
        let current = view.todos.iter().find(|t| t.status == "in_progress").or_else(|| view.todos.iter().find(|t| t.status == "pending"));
        (c, current.map(|t| t.content.clone()))
    });
    let goal_status = view.goal.as_ref().map(|g| g.status.as_str());

    // 진행률 기준(`selectCompletion`).
    let (basis, done, total, percent, explanation) = if let Some((c, _)) = stories.as_ref().filter(|(c, _)| c[0] > 0) {
        ("ultragoal-stories", c[1], c[0], display_percent(c[1], c[0]), "Ultragoal stories marked complete in the durable plan (goals.json). Every story counts equally regardless of size; superseded stories are excluded; open stories earn no partial credit.")
    } else if let Some((c, _)) = todo_counts.as_ref().filter(|(c, _)| c[0] > 0) {
        ("todos", c[1], c[0], display_percent(c[1], c[0]), "Session todo items marked completed. Every item counts equally regardless of size; abandoned items are excluded; in-progress items earn no partial credit.")
    } else if goal_status == Some("complete") {
        ("goal-status", 1, 1, Some(100), "The session goal is marked complete; no finer-grained plan or todo list was recorded.")
    } else {
        ("none", 0, 0, None, "No ultragoal plan or todo list is recorded, so there is nothing countable to measure. Create a plan (/skill:ultragoal) or a todo list to get a completion estimate.")
    };

    // 주의 신호(`computeProjectProgress`).
    let mut signals: Vec<Signal> = Vec::new();
    if let Some((_, list)) = &ultragoal {
        for story in list.iter().filter(|s| blocking(&s.status)) {
            signals.push(Signal { kind: "blocker", source: "ultragoal", reference: Some(story.id.clone()), text: format!("Story {} is {}: {}", story.id, story.status.replacen('_', " ", 1), story.title) });
        }
    }
    for flow in flows.iter().filter(|f| ultragoal.is_none() || f.skill != "ultragoal") {
        for chip in &flow.chips {
            let text = format!("{}: {}{}", flow.skill, chip.label, chip.value.as_ref().map(|v| format!(" {v}")).unwrap_or_default());
            let kind = match chip.severity.as_deref() {
                Some("blocked" | "error") => "blocker",
                Some("warning") => "pending",
                _ => continue,
            };
            signals.push(Signal { kind, source: "workflow", reference: Some(flow.skill.clone()), text });
        }
    }
    if let Some((c, _)) = &todo_counts
        && basis == "ultragoal-stories"
        && c[2] + c[3] > 0
    {
        signals.push(Signal { kind: "note", source: "todos", reference: None, text: format!("Open todos ({}) are tracked separately; the estimate follows the ultragoal plan.", c[2] + c[3]) });
    }
    let notes: [(&Vec<&str>, &str); 4] = [
        (&unreadable, " could not be read and is excluded from the estimate."),
        (&recovered, " snapshot could not be read; its contents were recovered from authoritative per-entry records."),
        (&discarded, " snapshot is stale; workflows it lists without an authoritative per-entry record were discarded, not reported as active."),
        (&unresolved, " lists workflows whose authority cannot be established; they are not reported as active, and their absence is unconfirmed."),
    ];
    for (list, suffix) in notes {
        for source in list {
            signals.push(Signal { kind: "note", source: "state", reference: Some((*source).to_string()), text: format!("{}{suffix}", source_label(source)) });
        }
    }

    // 머리말(`selectHeadline`). 하위 에이전트가 없어 실행 중·대기는 0이다.
    let all_done = total > 0 && done >= total;
    let moving = done > 0 || stories.as_ref().is_some_and(|(c, _)| c[2] > 0) || todo_counts.as_ref().is_some_and(|(c, _)| c[2] > 0) || goal_status == Some("active");
    let headline = if goal_status == Some("dropped") {
        "dropped"
    } else if signals.iter().any(|s| s.kind == "blocker") {
        "blocked"
    } else if all_done {
        if goal_status.is_some_and(|s| s != "complete") { "awaiting-completion" } else { "complete" }
    } else if goal_status == Some("paused") {
        "paused"
    } else if moving {
        "in-progress"
    } else if total > 0 {
        "not-started"
    } else if !flows.is_empty() {
        "in-progress"
    } else {
        "no-tracked-work"
    };
    if headline == "awaiting-completion" && goal_status.is_some_and(|s| s != "complete") {
        signals.push(Signal { kind: "pending", source: "goal", reference: None, text: "All tracked units are done, but the session goal is not marked complete yet.".into() });
    }

    // 스냅숏 모양(`toProjectProgressSnapshot`).
    let ultragoal_value = match (&ultragoal, &stories) {
        (Some((objective, list)), Some((c, _))) => json!({
            "objective": bound(objective),
            "counts": {"total": c[0], "complete": c[1], "active": c[2], "pending": c[3], "blocked": c[4], "superseded": c[5]},
            "stories": list.iter().take(MAX_STORIES).map(|s| json!({"id": bound_text(&s.id, 64), "title": bound(&s.title), "status": s.status, "verificationReceipt": s.receipt})).collect::<Vec<_>>(),
            "omittedStories": list.len().saturating_sub(MAX_STORIES),
        }),
        _ => Value::Null,
    };
    let todos_value = match &todo_counts {
        Some((c, _)) => json!({
            "counts": {"total": c[0], "completed": c[1], "inProgress": c[2], "pending": c[3], "abandoned": c[4]},
            "items": view.todos.iter().take(MAX_TODOS).map(|t| json!({"content": bound(&t.content), "status": t.status})).collect::<Vec<_>>(),
            "omittedItems": view.todos.len().saturating_sub(MAX_TODOS),
        }),
        None => Value::Null,
    };
    let workflows_value: Vec<Value> = flows
        .iter()
        .take(MAX_WORKFLOWS)
        .map(|w| {
            json!({
                "skill": bound_text(&w.skill, 64),
                "phase": bound_text(&w.phase, 64),
                "summary": w.summary.as_ref().map(|s| bound(s)),
                "chips": w.chips.iter().map(|c| json!({"label": bound_text(&c.label, 64), "value": c.value.as_ref().map(|v| bound(v)), "severity": c.severity})).collect::<Vec<_>>(),
            })
        })
        .collect();
    let receipts = stories.as_ref().filter(|(c, _)| c[1] > 0).map(|(c, _)| json!({"complete": c[1], "withReceipt": c[6], "withoutReceipt": c[1] - c[6]}));
    let verdicts: Vec<Value> = flows
        .iter()
        .filter_map(|w| w.chips.iter().find(|c| c.label == "verdict" && c.value.is_some()).map(|c| json!({"skill": bound_text(&w.skill, 64), "verdict": bound_text(c.value.as_deref().unwrap_or(""), 64)})))
        .collect();
    let attention: Vec<Value> = signals.iter().take(MAX_ATTENTION).map(|s| json!({"kind": s.kind, "source": s.source, "ref": s.reference.as_ref().map(|r| bound_text(r, 64)), "text": bound(&s.text)})).collect();
    let mut agents = Map::new();
    for key in ["total", "running", "waiting", "completed", "failed", "cancelled"] {
        agents.insert(key.into(), json!(0));
    }
    json!({
        "schema": "gjc.project_progress.v1",
        "state": headline,
        "completion": {"basis": basis, "done": done, "total": total, "percent": percent, "allUnitsDone": all_done, "complete": headline == "complete", "explanation": explanation},
        "execution": {
            "goal": view.goal.as_ref().map(|g| json!({"objective": bound(&g.objective), "status": g.status, "timeUsedSeconds": g.time_used_seconds})),
            "ultragoal": ultragoal_value,
            "todos": todos_value,
        },
        "activeWork": {
            "story": stories.as_ref().and_then(|(_, current)| current.as_ref()).map(|(id, title)| json!({"id": bound_text(id, 64), "title": bound(title)})),
            "todo": todo_counts.as_ref().and_then(|(_, current)| current.as_ref()).map(|c| bound(c)),
            "workflows": workflows_value,
            "omittedWorkflows": flows.len().saturating_sub(MAX_WORKFLOWS),
            "agents": agents,
        },
        "verification": {"storyReceipts": receipts, "reviewVerdicts": verdicts},
        "attention": attention,
        "omittedAttention": signals.len().saturating_sub(MAX_ATTENTION),
        "sources": {"sessionStateRead": session_state_read, "unreadable": unreadable, "recovered": recovered, "discarded": discarded, "unresolved": unresolved},
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn view<'a>(cwd: &'a Path, goal: Option<GoalIn>, todos: &[(&str, &str)]) -> View<'a> {
        View { cwd, session_id: "s1", goal, todos: todos.iter().map(|(c, s)| TodoIn { content: (*c).into(), status: (*s).into() }).collect() }
    }

    #[test]
    fn 아무것도_없으면_추적할_일이_없다는_빈_스냅숏이다() {
        let dir = tempfile::tempdir().unwrap();
        let s = snapshot(&view(dir.path(), None, &[]));
        assert_eq!(s["state"], "no-tracked-work");
        assert_eq!(s["completion"]["basis"], "none");
        assert_eq!(s["completion"]["percent"], Value::Null);
        assert_eq!(s["activeWork"]["agents"]["total"], 0);
        assert_eq!(s["sources"]["sessionStateRead"], true);
        assert_eq!(s["attention"], json!([]));
    }

    #[test]
    fn 할_일은_포기한_것을_빼고_세며_백을_채우지_않는다() {
        let dir = tempfile::tempdir().unwrap();
        let s = snapshot(&view(dir.path(), None, &[("a", "completed"), ("b", "in_progress"), ("c", "pending"), ("d", "abandoned")]));
        assert_eq!(s["completion"]["basis"], "todos");
        assert_eq!((s["completion"]["done"].clone(), s["completion"]["total"].clone()), (json!(1), json!(3)));
        assert_eq!(s["completion"]["percent"], 33);
        assert_eq!(s["activeWork"]["todo"], "b");
        assert_eq!(s["state"], "in-progress");
        assert_eq!(s["execution"]["todos"]["counts"]["abandoned"], 1);
    }

    #[test]
    fn 목표가_끝났고_할_일이_모두_끝나면_완료다_열린_목표는_완료_대기다() {
        let dir = tempfile::tempdir().unwrap();
        let goal = |status: &str| Some(GoalIn { objective: "목표".into(), status: status.into(), time_used_seconds: 5 });
        assert_eq!(snapshot(&view(dir.path(), goal("complete"), &[("a", "completed")]))["state"], "complete");
        let open = snapshot(&view(dir.path(), goal("active"), &[("a", "completed")]));
        assert_eq!(open["state"], "awaiting-completion");
        assert_eq!(open["attention"][0]["source"], "goal");
        assert_eq!(snapshot(&view(dir.path(), goal("dropped"), &[("a", "pending")]))["state"], "dropped");
        assert_eq!(snapshot(&view(dir.path(), goal("complete"), &[]))["completion"]["basis"], "goal-status");
    }

    #[test]
    fn 계획의_막힌_이야기는_차단이고_다음_이야기는_활성_다음_대기다() {
        let dir = tempfile::tempdir().unwrap();
        let root = Store::new(dir.path(), "s1").state_dir().parent().unwrap().join("ultragoal");
        fs::create_dir_all(&root).unwrap();
        let goals = json!({"gjcObjective": "목적", "goals": [
            {"id": "G001", "title": "하나", "status": "complete", "completionVerification": {"receiptId": "r"}},
            {"id": "G002", "title": "둘", "status": "blocked"},
            {"id": "G003", "title": "셋", "status": "pending"},
            {"id": "G004", "title": "넷", "status": "superseded"}]});
        fs::write(root.join("goals.json"), goals.to_string()).unwrap();
        let s = snapshot(&view(dir.path(), None, &[]));
        assert_eq!(s["completion"]["basis"], "ultragoal-stories");
        assert_eq!((s["completion"]["done"].clone(), s["completion"]["total"].clone()), (json!(1), json!(3)));
        assert_eq!(s["state"], "blocked");
        assert_eq!(s["attention"][0]["text"], "Story G002 is blocked: 둘");
        assert_eq!(s["activeWork"]["story"]["id"], "G003");
        assert_eq!(s["execution"]["ultragoal"]["counts"]["superseded"], 1);
        assert_eq!(s["verification"]["storyReceipts"], json!({"complete": 1, "withReceipt": 1, "withoutReceipt": 0}));
    }

    #[test]
    fn 깨진_계획은_읽을_수_없는_출처로_알리고_센_것에서_뺀다() {
        let dir = tempfile::tempdir().unwrap();
        let root = Store::new(dir.path(), "s1").state_dir().parent().unwrap().join("ultragoal");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("goals.json"), "{깨짐").unwrap();
        let s = snapshot(&view(dir.path(), None, &[]));
        assert_eq!(s["sources"]["unreadable"], json!(["ultragoal-plan"]));
        assert_eq!(s["attention"][0]["text"], "Ultragoal plan could not be read and is excluded from the estimate.");
        assert_eq!(s["execution"]["ultragoal"], Value::Null);
    }

    #[test]
    fn 켜진_워크플로는_보이고_칩의_경고는_대기_신호가_된다() {
        let dir = tempfile::tempdir().unwrap();
        let active = Store::new(dir.path(), "s1").state_dir().join("active");
        fs::create_dir_all(&active).unwrap();
        let entry = json!({"skill": "ralplan", "phase": "draft", "active": true, "hud": {"version": 1, "summary": "계획 중", "chips": [{"label": "stage", "value": "draft", "severity": "warning"}]}});
        fs::write(active.join("ralplan.json"), entry.to_string()).unwrap();
        let s = snapshot(&view(dir.path(), None, &[]));
        assert_eq!(s["activeWork"]["workflows"][0]["skill"], "ralplan");
        assert_eq!(s["activeWork"]["workflows"][0]["summary"], "계획 중");
        assert_eq!(s["attention"][0], json!({"kind": "pending", "source": "workflow", "ref": "ralplan", "text": "ralplan: stage draft"}));
        assert_eq!(s["state"], "in-progress");
    }

    #[test]
    fn 항목이_없는_스냅숏_행은_근거를_따라_버리거나_보류한다() {
        let dir = tempfile::tempdir().unwrap();
        let state = Store::new(dir.path(), "s1").state_dir();
        fs::create_dir_all(&state).unwrap();
        let rows = json!({"active_skills": [{"skill": "ralplan", "phase": "x", "active": true}], "state_revision": 3});
        fs::write(state.join("skill-active-state.json"), rows.to_string()).unwrap();
        let derived = snapshot(&view(dir.path(), None, &[]));
        assert_eq!(derived["sources"]["discarded"], json!(["workflow-state"]));
        assert_eq!(derived["activeWork"]["workflows"], json!([]));
        let unstamped = json!({"active_skills": [{"skill": "ralplan", "phase": "x", "active": true}]});
        fs::write(state.join("skill-active-state.json"), unstamped.to_string()).unwrap();
        assert_eq!(snapshot(&view(dir.path(), None, &[]))["sources"]["unresolved"], json!(["workflow-state"]));
        fs::write(state.join("skill-active-state.json"), "{깨짐").unwrap();
        assert_eq!(snapshot(&view(dir.path(), None, &[]))["sources"]["unreadable"], json!(["workflow-state"]));
    }

    #[test]
    fn 글은_제어열을_지우고_길이를_묶는다() {
        assert_eq!(bound_text("a\x1b[31mb\n\nc", 300), "ab c");
        assert_eq!(bound_text("가나다라마", 3), "가나…");
        assert_eq!(display_percent(1, 1000), Some(1));
        assert_eq!(display_percent(999, 1000), Some(99));
    }
}

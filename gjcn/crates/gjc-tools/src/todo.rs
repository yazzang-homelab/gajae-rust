//! todo_write 도구: 단계(phase)별 작업 목록을 메모리에 유지한다(원본 `tools/todo-write.ts`).
//!
//! 한 호출의 `ops`는 순서대로 적용되며, 오류가 하나라도 있으면 전체가 반영되지 않고
//! `Todo update was not applied.`와 함께 이전 상태가 그대로 보고된다.

use std::sync::Mutex;

use futures::future::BoxFuture;
use gjc_core::{AgentTool, Concurrency, RawArgumentValidation, ToolContext, ToolError, ToolResult};
use serde_json::{Value, json};

const DESCRIPTION: &str = include_str!("../prompts/todo_write.md");

const TODO_OPS: [&str; 7] = ["init", "start", "done", "rm", "drop", "append", "note"];

/// 원본 `TODO_DONE_ALIASES`: 모델이 자주 쓰는 `complete`/`completed`는 `done`으로 읽는다.
fn is_done_alias(op: &str) -> bool {
    matches!(op, "complete" | "completed")
}

/// 원본 `todo-contract.ts`의 키 집합과 교정 문구.
const TODO_WRITE_KEYS: [&str; 2] = ["ops", "_i"];
const TODO_OP_KEYS_WITH_ALIASES: [&str; 7] = ["op", "list", "task", "phase", "items", "text", "content"];
const TODO_INIT_ENTRY_KEYS: [&str; 2] = ["phase", "items"];
const MAX_REJECTED_KEYS: usize = 8;
const POSITIONAL_HANDLE_KEYS: [&str; 5] = ["id", "ids", "index", "taskId", "task_id"];
const POSITIONAL_HANDLE_CORRECTION: &str = "tasks have no id or index; target a task with \"task\" set to its exact content, or a whole phase with \"phase\"";

fn key_correction(key: &str) -> Option<&'static str> {
    Some(match key {
        "note" => "note is an op, not a key; note operations require both \"task\" and \"text\"",
        "newTask" => "there is no rename op; re-run init with the corrected list to rename a task",
        "tasks" => "tasks is not a key; append operations take \"items\"",
        "id" | "ids" | "index" | "taskId" | "task_id" => POSITIONAL_HANDLE_CORRECTION,
        _ => return None,
    })
}

/// 원본 `keyRejectionDetail`: 앞 8개 키, 서로 다른 교정 문구, 위치, 생략 수.
fn key_rejection(code: &'static str, keys: Vec<String>, location: Option<String>) -> RawArgumentValidation {
    let mut hints: Vec<&'static str> = Vec::new();
    for key in &keys {
        let hint = key_correction(key).or_else(|| key.rsplit('.').next().and_then(key_correction));
        if let Some(h) = hint
            && !hints.contains(&h)
        {
            hints.push(h);
        }
    }
    let omitted = keys.len().saturating_sub(MAX_REJECTED_KEYS);
    let mut parts: Vec<String> = location.into_iter().collect();
    parts.extend(hints.iter().map(|h| h.to_string()));
    if omitted > 0 {
        parts.push(format!("{omitted} additional rejected keys omitted"));
    }
    let rejected_keys = keys.into_iter().take(MAX_REJECTED_KEYS).collect();
    RawArgumentValidation::Reject { code, rejected_keys, hint: (!parts.is_empty()).then(|| parts.join("; ")) }
}

fn unknown_keys(map: &serde_json::Map<String, Value>, allowed: &[&str]) -> Vec<String> {
    map.keys().filter(|k| !allowed.contains(&k.as_str())).cloned().collect()
}

/// JS 참 거짓 판정(원본 `!target`).
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(_) => true,
    }
}

/// 원본 `validateRawTodoArguments` + 스키마 전처리(`done` 별칭, `content` → `task`).
/// 전처리가 바꾼 것이 있으면 바꾼 값으로 스키마 검증을 받는다.
pub fn validate_raw_todo_arguments(args: &Value) -> RawArgumentValidation {
    let Some(root) = args.as_object() else {
        return RawArgumentValidation::Passthrough;
    };
    let unknown_root = unknown_keys(root, &TODO_WRITE_KEYS);
    if !unknown_root.is_empty() {
        return key_rejection("todo-write-unknown-root-key", unknown_root, None);
    }
    let Some(ops) = root.get("ops").and_then(Value::as_array) else {
        return RawArgumentValidation::Passthrough;
    };
    for (index, entry) in ops.iter().enumerate() {
        let Some(entry) = entry.as_object() else { continue };
        let location = format!("ops[{index}]");
        let op = match entry.get("op") {
            Some(Value::String(op)) if is_done_alias(op) => Some("done"),
            Some(Value::String(op)) => Some(op.as_str()),
            _ => None,
        };
        if let Some(op) = op
            && !TODO_OPS.contains(&op)
        {
            return RawArgumentValidation::Reject {
                code: "todo-write-unknown-op-value",
                rejected_keys: vec![op.to_string()],
                hint: Some(format!("{location}; op must be one of: {}", TODO_OPS.join(", "))),
            };
        }
        let unknown = unknown_keys(entry, &TODO_OP_KEYS_WITH_ALIASES);
        if !unknown.is_empty() {
            return key_rejection("todo-write-unknown-op-entry-key", unknown, Some(location));
        }
        let mut nested = Vec::new();
        for alias in ["task", "content"] {
            if let Some(Value::Object(value)) = entry.get(alias) {
                nested.extend(value.keys().filter(|k| POSITIONAL_HANDLE_KEYS.contains(&k.as_str())).map(|k| format!("{alias}.{k}")));
            }
        }
        if !nested.is_empty() {
            return key_rejection("todo-write-unknown-op-entry-key", nested, Some(location));
        }
        // 원본 `entry.task ?? entry.content`: task가 null·undefined일 때만 content를 본다.
        let target = match entry.get("task") {
            None | Some(Value::Null) => entry.get("content"),
            t => t,
        };
        if matches!(op, Some("done" | "drop")) && !truthy(target) && !truthy(entry.get("phase")) {
            return RawArgumentValidation::Reject { code: "todo-write-done-drop-requires-target", rejected_keys: Vec::new(), hint: Some(location) };
        }
        let Some(list) = entry.get("list").and_then(Value::as_array) else { continue };
        for (item_index, item) in list.iter().enumerate() {
            let Some(item) = item.as_object() else { continue };
            let unknown = unknown_keys(item, &TODO_INIT_ENTRY_KEYS);
            if !unknown.is_empty() {
                return key_rejection("todo-write-unknown-init-entry-key", unknown, Some(format!("{location}.list[{item_index}]")));
            }
        }
    }
    // 스키마 전처리(원본 `TodoOp`·`TodoOpEntry`의 z.preprocess).
    let mut changed = false;
    let mut normalized = args.clone();
    if let Some(ops) = normalized.get_mut("ops").and_then(Value::as_array_mut) {
        for entry in ops.iter_mut().filter_map(Value::as_object_mut) {
            if entry.get("content").is_some_and(Value::is_string) && entry.get("task").is_none() {
                let content = entry.shift_remove("content").unwrap_or(Value::Null);
                entry.insert("task".into(), content);
                changed = true;
            }
            if let Some(Value::String(op)) = entry.get_mut("op")
                && is_done_alias(op)
            {
                *op = "done".into();
                changed = true;
            }
        }
    }
    if changed { RawArgumentValidation::Accept(normalized) } else { RawArgumentValidation::Passthrough }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Pending,
    InProgress,
    Completed,
    Abandoned,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Pending => "pending",
            Status::InProgress => "in_progress",
            Status::Completed => "completed",
            Status::Abandoned => "abandoned",
        }
    }

    fn is_open(self) -> bool {
        matches!(self, Status::Pending | Status::InProgress)
    }
}

#[derive(Debug, Clone)]
struct Task {
    content: String,
    status: Status,
    notes: Vec<String>,
}

#[derive(Debug, Clone)]
struct Phase {
    name: String,
    tasks: Vec<Task>,
}

/// 파싱된 op 한 건.
struct OpEntry<'a> {
    op: &'a str,
    list: Option<&'a Vec<Value>>,
    task: Option<&'a str>,
    phase: Option<&'a str>,
    items: Option<Vec<String>>,
    text: Option<&'a Value>,
}

/// `todo_write` 도구.
#[derive(Debug, Default)]
pub struct TodoWriteTool {
    phases: Mutex<Vec<Phase>>,
    /// 세션 파일이 있는가(원본 `storage: getSessionFile() ? "session" : "memory"`).
    persisted: bool,
}

fn nonempty_str(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn parse_entry(v: &Value) -> Result<OpEntry<'_>, ToolError> {
    let obj = v.as_object().ok_or_else(|| ToolError::new("ops entries must be objects"))?;
    let op = obj.get("op").and_then(Value::as_str).ok_or_else(|| ToolError::new("Each op entry requires a string `op`"))?;
    let op = if matches!(op, "complete" | "completed") { "done" } else { op };
    if !TODO_OPS.contains(&op) {
        return Err(ToolError::new(format!("op must be one of: {}", TODO_OPS.join(", "))));
    }
    // `content`는 `task`의 동의어다.
    let task = nonempty_str(obj.get("task")).or_else(|| if obj.get("task").is_none() { nonempty_str(obj.get("content")) } else { None });
    let items = match obj.get("items") {
        None | Some(Value::Null) => None,
        Some(Value::Array(a)) => Some(a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()),
        Some(_) => return Err(ToolError::new("items must be an array of strings")),
    };
    Ok(OpEntry { op, list: obj.get("list").and_then(Value::as_array), task, phase: nonempty_str(obj.get("phase")), items, text: obj.get("text") })
}

fn find_task(phases: &[Phase], content: &str) -> Option<(usize, usize)> {
    phases.iter().enumerate().find_map(|(pi, p)| p.tasks.iter().position(|t| t.content == content).map(|ti| (pi, ti)))
}

fn resolve_task(phases: &[Phase], content: Option<&str>, errors: &mut Vec<String>) -> Option<(usize, usize)> {
    let Some(content) = content else {
        errors.push("Missing task content".into());
        return None;
    };
    let hit = find_task(phases, content);
    if hit.is_none() {
        let is_id = content.strip_prefix("task-").is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()));
        if is_id {
            errors.push(format!("Task \"{content}\" not found. Tasks are referenced by content, not by IDs — pass the task's full text from the previous result."));
        } else {
            let total: usize = phases.iter().map(|p| p.tasks.len()).sum();
            let hint = if total == 0 { " (todo list is empty — was it replaced or not yet created?)" } else { "" };
            errors.push(format!("Task \"{content}\" not found{hint}"));
        }
    }
    hit
}

fn resolve_phase(phases: &[Phase], name: Option<&str>, errors: &mut Vec<String>) -> Option<usize> {
    let Some(name) = name else {
        errors.push("Missing phase name".into());
        return None;
    };
    let idx = phases.iter().position(|p| p.name == name);
    if idx.is_none() {
        errors.push(format!("Phase \"{name}\" not found"));
    }
    idx
}

/// `done`/`drop` 대상 작업들의 `(phase, task)` 위치.
fn targets(phases: &[Phase], e: &OpEntry<'_>, errors: &mut Vec<String>) -> Vec<(usize, usize)> {
    if e.task.is_some() {
        return resolve_task(phases, e.task, errors).into_iter().collect();
    }
    if e.phase.is_some() {
        return match resolve_phase(phases, e.phase, errors) {
            Some(pi) => (0..phases.get(pi).map_or(0, |p| p.tasks.len())).map(|ti| (pi, ti)).collect(),
            None => Vec::new(),
        };
    }
    phases.iter().enumerate().flat_map(|(pi, p)| (0..p.tasks.len()).map(move |ti| (pi, ti))).collect()
}

fn set_status(phases: &mut [Phase], at: &[(usize, usize)], status: Status) {
    for &(pi, ti) in at {
        if let Some(t) = phases.get_mut(pi).and_then(|p| p.tasks.get_mut(ti)) {
            t.status = status;
        }
    }
}

fn describe_value(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
        Value::String(_) => "a string",
        Value::Number(_) => "a number",
        Value::Bool(_) => "a boolean",
    }
}

fn apply_entry(phases: &mut Vec<Phase>, e: &OpEntry<'_>, errors: &mut Vec<String>) {
    match e.op {
        "init" => {
            let Some(list) = e.list else {
                errors.push("Missing list for init operation".into());
                phases.clear();
                return;
            };
            let mut out = Vec::with_capacity(list.len());
            for entry in list {
                let name = entry.get("phase").and_then(Value::as_str);
                let items = entry.get("items").and_then(Value::as_array);
                let (Some(name), Some(items)) = (name, items) else {
                    errors.push("Each init list entry requires `phase` (string) and `items` (string[])".into());
                    continue;
                };
                let tasks = items.iter().filter_map(Value::as_str).map(|c| Task { content: c.to_string(), status: Status::Pending, notes: Vec::new() }).collect();
                out.push(Phase { name: name.to_string(), tasks });
            }
            *phases = out;
        }
        "start" => {
            let Some((pi, ti)) = resolve_task(phases, e.task, errors) else { return };
            for (i, p) in phases.iter_mut().enumerate() {
                for (j, t) in p.tasks.iter_mut().enumerate() {
                    if t.status == Status::InProgress && (i, j) != (pi, ti) {
                        t.status = Status::Pending;
                    }
                }
            }
            set_status(phases, &[(pi, ti)], Status::InProgress);
        }
        "done" => {
            let at = targets(phases, e, errors);
            set_status(phases, &at, Status::Completed);
        }
        "drop" => {
            let at = targets(phases, e, errors);
            set_status(phases, &at, Status::Abandoned);
        }
        "rm" => {
            if e.task.is_some() {
                if let Some((pi, ti)) = resolve_task(phases, e.task, errors)
                    && let Some(p) = phases.get_mut(pi)
                {
                    p.tasks.remove(ti);
                }
            } else if e.phase.is_some() {
                if let Some(pi) = resolve_phase(phases, e.phase, errors)
                    && let Some(p) = phases.get_mut(pi)
                {
                    p.tasks.clear();
                }
            } else {
                for p in phases.iter_mut() {
                    p.tasks.clear();
                }
            }
        }
        "note" => {
            let Some((pi, ti)) = resolve_task(phases, e.task, errors) else { return };
            if let Some(v) = e.text
                && !v.is_string()
                && !v.is_null()
            {
                errors.push(format!(
                    "Note text must be a string; got {}. Pass the note body as \"text\", for example {{ op: \"note\", task: \"<task content>\", text: \"why\" }}.",
                    describe_value(v)
                ));
                return;
            }
            let text = e.text.and_then(Value::as_str).unwrap_or("").trim_end();
            if text.is_empty() {
                errors.push("Missing text for note operation".into());
                return;
            }
            if let Some(t) = phases.get_mut(pi).and_then(|p| p.tasks.get_mut(ti)) {
                t.notes.push(text.to_string());
            }
        }
        "append" => {
            let Some(name) = e.phase else {
                errors.push("Missing phase name for append operation".into());
                return;
            };
            let Some(items) = e.items.as_ref().filter(|i| !i.is_empty()) else {
                errors.push("Missing items for append operation".into());
                return;
            };
            let pi = match phases.iter().position(|p| p.name == name) {
                Some(i) => i,
                None => {
                    phases.push(Phase { name: name.to_string(), tasks: Vec::new() });
                    phases.len() - 1
                }
            };
            for content in items {
                if find_task(phases, content).is_some() {
                    errors.push(format!("Task \"{content}\" already exists"));
                    return;
                }
                if let Some(p) = phases.get_mut(pi) {
                    p.tasks.push(Task { content: content.clone(), status: Status::Pending, notes: Vec::new() });
                }
            }
        }
        _ => {}
    }
}

/// 진행 중 작업을 정확히 하나로 맞춘다(원본 `normalizeInProgressTask`).
fn normalize_in_progress(phases: &mut [Phase]) {
    let mut seen_in_progress = false;
    for t in phases.iter_mut().flat_map(|p| p.tasks.iter_mut()) {
        if t.status == Status::InProgress {
            if seen_in_progress {
                t.status = Status::Pending;
            }
            seen_in_progress = true;
        }
    }
    if seen_in_progress {
        return;
    }
    if let Some(t) = phases.iter_mut().flat_map(|p| p.tasks.iter_mut()).find(|t| t.status == Status::Pending) {
        t.status = Status::InProgress;
    }
}

fn format_summary(phases: &[Phase], errors: &[String]) -> String {
    if phases.iter().all(|p| p.tasks.is_empty()) {
        return if errors.is_empty() { "Todo list cleared.".to_string() } else { format!("Errors: {}", errors.join("; ")) };
    }
    let remaining: Vec<(&Task, &str)> = phases.iter().flat_map(|p| p.tasks.iter().filter(|t| t.status.is_open()).map(move |t| (t, p.name.as_str()))).collect();
    let current_idx = phases.iter().position(|p| p.tasks.iter().any(|t| t.status.is_open())).unwrap_or(phases.len().saturating_sub(1));
    let mut lines: Vec<String> = Vec::new();
    if !errors.is_empty() {
        lines.push(format!("Errors: {}", errors.join("; ")));
    }
    if remaining.is_empty() {
        lines.push("Remaining items: none.".into());
    } else {
        lines.push(format!("Remaining items ({}):", remaining.len()));
        for (t, p) in &remaining {
            lines.push(format!("  - {} [{}] ({p})", t.content, t.status.as_str()));
        }
    }
    if let Some(cur) = phases.get(current_idx) {
        let done = cur.tasks.iter().filter(|t| !t.status.is_open()).count();
        lines.push(format!("Phase {}/{} \"{}\" — {done}/{} tasks complete", current_idx + 1, phases.len(), cur.name, cur.tasks.len()));
    }
    for p in phases {
        lines.push(format!("  {}:", p.name));
        for t in &p.tasks {
            let sym = match t.status {
                Status::Completed => "✓",
                Status::InProgress => "→",
                Status::Abandoned => "✗",
                Status::Pending => "○",
            };
            let n = t.notes.len();
            let marker = if n > 0 { format!(" (+{n} note{})", if n == 1 { "" } else { "s" }) } else { String::new() };
            lines.push(format!("    {sym} {}{marker}", t.content));
            if t.status == Status::InProgress {
                for (j, note) in t.notes.iter().enumerate() {
                    if j > 0 {
                        lines.push("        ---".into());
                    }
                    for l in note.split('\n') {
                        lines.push(format!("        {l}"));
                    }
                }
            }
        }
    }
    lines.join("\n")
}

fn phases_json(phases: &[Phase]) -> Value {
    Value::Array(
        phases
            .iter()
            .map(|p| {
                let tasks: Vec<Value> = p
                    .tasks
                    .iter()
                    .map(|t| {
                        let mut o = json!({"content": t.content, "status": t.status.as_str()});
                        if !t.notes.is_empty()
                            && let Some(m) = o.as_object_mut()
                        {
                            m.insert("notes".into(), json!(t.notes));
                        }
                        o
                    })
                    .collect();
                json!({"name": p.name, "tasks": tasks})
            })
            .collect(),
    )
}

impl TodoWriteTool {
    /// 지금의 단계 목록(원본 `AgentSession.getTodoPhases`: `{name, tasks:[{content,status,notes?}]}`).
    pub fn phases_value(&self) -> Value {
        phases_json(&self.phases.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    /// 단계 목록을 통째로 바꾼다(`todo.replace`, 원본 `AgentSession.setTodoPhases`). 모양이 틀리면 `None`(바꾸지 않는다).
    /// 검사는 원본 `modes/runtime-init.ts`의 `todo.replace`와 같다: 단계는 `name` 문자열과 `tasks` 배열, 작업은 `content` 문자열과 네 상태 중 하나.
    /// 복제는 원본 `#cloneTodoPhases`처럼 `name`·`content`·`status`와 비지 않은 `notes`만 남긴다.
    pub fn replace_phases(&self, items: &Value) -> Option<Value> {
        let phases = items.as_array()?;
        let mut next = Vec::with_capacity(phases.len());
        for phase in phases {
            let (name, tasks) = (phase.get("name")?.as_str()?, phase.get("tasks")?.as_array()?);
            let mut out = Vec::with_capacity(tasks.len());
            for task in tasks {
                let content = task.get("content")?.as_str()?;
                let status = match task.get("status")?.as_str()? {
                    "pending" => Status::Pending,
                    "in_progress" => Status::InProgress,
                    "completed" => Status::Completed,
                    "abandoned" => Status::Abandoned,
                    _ => return None,
                };
                let notes = task.get("notes").and_then(Value::as_array).map(|n| n.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
                out.push(Task { content: content.to_string(), status, notes });
            }
            next.push(Phase { name: name.to_string(), tasks: out });
        }
        let mut guard = self.phases.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = next;
        Some(phases_json(&guard))
    }

    pub fn with_storage(persisted: bool) -> Self {
        Self { phases: Mutex::default(), persisted }
    }

    fn storage(&self) -> &'static str {
        if self.persisted { "session" } else { "memory" }
    }

    fn run(&self, args: &Value) -> Result<ToolResult, ToolError> {
        let storage = self.storage();
        let ops = args.get("ops").and_then(Value::as_array).filter(|a| !a.is_empty()).ok_or_else(|| ToolError::new("ops must be a non-empty array"))?;
        let entries = ops.iter().map(parse_entry).collect::<Result<Vec<_>, _>>()?;
        let mut guard = self.phases.lock().map_err(|_| ToolError::new("todo state is poisoned"))?;
        let previous = guard.clone();

        let rejected_result = |errors: Vec<String>| {
            let text = format!("{}\nTodo update was not applied.", format_summary(&previous, &errors));
            let mut r = ToolResult::text(text).with_details(json!({"phases": phases_json(&previous), "storage": storage, "failureKind": "payload_rejected"}));
            r.is_error = true;
            r
        };

        if let Some(m) = entries.iter().find(|e| matches!(e.op, "done" | "drop") && e.task.is_none() && e.phase.is_none()) {
            return Ok(rejected_result(vec![format!(
                "Missing task or phase for {} operation. Pass \"task\" with the task's exact content, or \"phase\" with the phase name; tasks are addressed by content, never by number or id.",
                m.op
            )]));
        }

        let mut next = previous.clone();
        let mut errors = Vec::new();
        for e in &entries {
            apply_entry(&mut next, e, &mut errors);
        }
        normalize_in_progress(&mut next);
        if !errors.is_empty() {
            return Ok(rejected_result(errors));
        }
        let text = format_summary(&next, &errors);
        let details = json!({"phases": phases_json(&next), "storage": storage});
        *guard = next;
        Ok(ToolResult::text(text).with_details(details))
    }
}

impl AgentTool for TodoWriteTool {
    fn name(&self) -> &str {
        "todo_write"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "_i": { "type": "string" },
                // 키 순서는 원본 Zod 스키마의 직렬화 순서를 따른다(실측 요청 본문, `parity/responses_tools_wire_probe.py` tools-todo).
                "ops": {
                    "minItems": 1,
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "op": { "description": "operation to apply; use \"done\" to complete a task", "type": "string", "enum": TODO_OPS },
                            "list": {
                                "description": "phased task list (init)",
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "phase": { "type": "string", "description": "phase name" },
                                        "items": { "minItems": 1, "type": "array", "items": { "type": "string", "description": "task content" }, "description": "tasks for this phase" }
                                    },
                                    "required": ["phase", "items"],
                                    "additionalProperties": false
                                }
                            },
                            "task": { "description": "task content", "type": "string" },
                            "phase": { "description": "phase name", "type": "string" },
                            "items": { "description": "tasks to append", "minItems": 1, "type": "array", "items": { "type": "string", "description": "task content" } },
                            "text": { "description": "note text", "type": "string" }
                        },
                        "required": ["op"],
                        "additionalProperties": false
                    },
                    "description": "ordered todo operations"
                }
            },
            "required": ["ops"],
            "additionalProperties": false,
            "description": "apply ordered todo operations"
        })
    }

    fn concurrency(&self) -> Concurrency {
        Concurrency::Exclusive
    }

    fn raw_argument_validation(&self, args: &Value) -> RawArgumentValidation {
        validate_raw_todo_arguments(args)
    }

    fn execute<'a>(&'a self, _tool_call_id: &'a str, args: Value, _ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move { self.run(&args) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn call(t: &TodoWriteTool, args: Value) -> ToolResult {
        t.execute("t", args, ToolContext::new(".")).await.unwrap()
    }

    fn rejection(args: Value) -> String {
        match validate_raw_todo_arguments(&args) {
            RawArgumentValidation::Reject { code, rejected_keys, hint } => gjc_core::tool::raw_rejection_message("todo_write", code, &rejected_keys, hint.as_deref()),
            other => panic!("거절이어야 합니다: {other:?}"),
        }
    }

    #[test]
    fn 원시_인자_계약은_강제_변환_전에_원본_문구로_거절한다() {
        let base = "Validation failed for tool \"todo_write\": raw arguments rejected before coercion; ";
        // 원본 실측(`parity/todo_probe.py` unknown-op·unknown-key).
        assert_eq!(
            rejection(json!({"ops": [{"op": "init", "list": []}, {"op": "finish", "task": "읽기"}]})),
            format!("{base}todo_write operation entries require a known op value; rejected key: \"finish\" (ops[1]; op must be one of: init, start, done, rm, drop, append, note)")
        );
        assert_eq!(
            rejection(json!({"ops": [{"op": "start", "task": "읽기", "status": "x"}]})),
            format!("{base}todo_write operation entries accept only op, list, task, phase, items, and text keys; rejected key: \"status\" (ops[0])")
        );
        // 위치 손잡이 키는 교정 문구가 붙고, 같은 교정은 한 번만 나온다.
        assert_eq!(
            rejection(json!({"ops": [{"op": "done", "id": 1, "index": 2}]})),
            format!("{base}todo_write operation entries accept only op, list, task, phase, items, and text keys; rejected keys: \"id\", \"index\" (ops[0]; {POSITIONAL_HANDLE_CORRECTION})")
        );
        assert_eq!(
            rejection(json!({"ops": [{"op": "done", "task": {"taskId": 3}}]})),
            format!("{base}todo_write operation entries accept only op, list, task, phase, items, and text keys; rejected key: \"task.taskId\" (ops[0]; {POSITIONAL_HANDLE_CORRECTION})")
        );
        assert_eq!(rejection(json!({"ops": [{"op": "completed"}]})), format!("{base}todo_write done and drop entries require a task or phase target; ops[0]"));
        assert_eq!(rejection(json!({"ops": [], "tasks": []})), format!("{base}todo_write root accepts only an ops array of operation entries; rejected key: \"tasks\" (tasks is not a key; append operations take \"items\")"));
        assert_eq!(
            rejection(json!({"ops": [{"op": "init", "list": [{"phase": "a", "tasks": []}]}]})),
            format!("{base}todo_write init list entries accept only phase and items keys; rejected key: \"tasks\" (ops[0].list[0]; tasks is not a key; append operations take \"items\")")
        );
        // 키가 8개를 넘으면 앞 8개만 싣고 나머지 수를 적는다.
        let many: serde_json::Map<String, Value> = (0..10).map(|i| (format!("k{i}"), json!(1))).chain([("ops".to_string(), json!([]))]).collect();
        let message = rejection(Value::Object(many));
        assert!(message.ends_with("rejected keys: \"k0\", \"k1\", \"k2\", \"k3\", \"k4\", \"k5\", \"k6\", \"k7\" (2 additional rejected keys omitted)"), "{message}");
    }

    #[test]
    fn 완료_별칭과_content_동의어는_고쳐서_받는다() {
        assert_eq!(
            validate_raw_todo_arguments(&json!({"ops": [{"op": "complete", "content": "읽기"}]})),
            RawArgumentValidation::Accept(json!({"ops": [{"op": "done", "task": "읽기"}]}))
        );
        // task가 있으면 content는 그대로 두고(스키마가 알 수 없는 키로 버린다), 바꿀 것이 없으면 그대로 넘긴다.
        assert_eq!(
            validate_raw_todo_arguments(&json!({"ops": [{"op": "done", "task": "a", "content": "b"}]})),
            RawArgumentValidation::Passthrough
        );
        assert_eq!(validate_raw_todo_arguments(&json!({"ops": [{"op": "start", "task": "a"}]})), RawArgumentValidation::Passthrough);
    }

    #[tokio::test]
    async fn 세션_파일이_있으면_storage는_session이다() {
        let r = call(&TodoWriteTool::with_storage(true), json!({"ops": [{"op": "init", "list": [{"phase": "p", "items": ["a"]}]}]})).await;
        assert_eq!(r.details.as_ref().and_then(|d| d.get("storage")), Some(&json!("session")));
        let r = call(&TodoWriteTool::default(), json!({"ops": [{"op": "init", "list": [{"phase": "p", "items": ["a"]}]}]})).await;
        assert_eq!(r.details.as_ref().and_then(|d| d.get("storage")), Some(&json!("memory")));
    }

    fn init_args() -> Value {
        json!({"ops": [{"op": "init", "list": [{"phase": "A", "items": ["one", "two"]}, {"phase": "B", "items": ["three"]}]}]})
    }

    #[tokio::test]
    async fn init_promotes_first_task_and_summarizes() {
        let t = TodoWriteTool::default();
        let r = call(&t, init_args()).await;
        assert!(!r.is_error);
        let text = r.joined_text();
        assert!(text.starts_with("Remaining items (3):\n  - one [in_progress] (A)\n  - two [pending] (A)\n  - three [pending] (B)\n"), "{text}");
        assert!(text.contains("Phase 1/2 \"A\" — 0/2 tasks complete"), "{text}");
        assert!(text.contains("    → one\n    ○ two\n  B:\n    ○ three"), "{text}");
    }

    #[tokio::test]
    async fn done_auto_promotes_next_and_state_persists() {
        let t = TodoWriteTool::default();
        call(&t, init_args()).await;
        let r = call(&t, json!({"ops": [{"op": "done", "task": "one"}]})).await;
        let text = r.joined_text();
        assert!(text.contains("    ✓ one\n    → two"), "{text}");
        let r = call(&t, json!({"ops": [{"op": "completed", "phase": "A"}, {"op": "drop", "task": "three"}]})).await;
        let text = r.joined_text();
        assert!(text.starts_with("Remaining items: none.\nPhase 2/2 \"B\" — 1/1 tasks complete"), "{text}");
        assert!(text.contains("    ✗ three"), "{text}");
    }

    #[tokio::test]
    async fn start_moves_in_progress_and_notes_show_only_for_active() {
        let t = TodoWriteTool::default();
        call(&t, init_args()).await;
        let r = call(&t, json!({"ops": [{"op": "start", "content": "two"}, {"op": "note", "task": "two", "text": "careful  \n"}, {"op": "note", "task": "one", "text": "x"}]})).await;
        let text = r.joined_text();
        assert!(text.contains("    ○ one (+1 note)\n    → two (+1 note)\n        careful\n"), "{text}");
        assert_eq!(r.details.as_ref().unwrap()["phases"][0]["tasks"][1]["notes"][0], "careful");
    }

    #[tokio::test]
    async fn rm_variants() {
        let t = TodoWriteTool::default();
        call(&t, init_args()).await;
        let r = call(&t, json!({"ops": [{"op": "rm", "task": "two"}]})).await;
        assert!(!r.joined_text().contains("two"));
        let r = call(&t, json!({"ops": [{"op": "rm"}]})).await;
        assert_eq!(r.joined_text(), "Todo list cleared.");
        assert_eq!(r.details.as_ref().unwrap()["phases"][0]["tasks"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn errors_reject_whole_payload_and_keep_state() {
        let t = TodoWriteTool::default();
        call(&t, init_args()).await;
        let r = call(&t, json!({"ops": [{"op": "done", "task": "one"}, {"op": "start", "task": "task-7"}]})).await;
        assert!(r.is_error);
        let text = r.joined_text();
        assert!(text.starts_with("Errors: Task \"task-7\" not found. Tasks are referenced by content, not by IDs"), "{text}");
        assert!(text.ends_with("Todo update was not applied."), "{text}");
        // 이전 상태 유지: `one`은 아직 진행 중이다.
        assert!(text.contains("    → one"), "{text}");
        let r = call(&t, json!({"ops": [{"op": "start", "task": "nope"}]})).await;
        assert!(r.joined_text().contains("Task \"nope\" not found\n") || r.joined_text().contains("Task \"nope\" not found;"), "{}", r.joined_text());
    }

    #[tokio::test]
    async fn done_without_target_and_duplicate_append_are_rejected() {
        let t = TodoWriteTool::default();
        call(&t, init_args()).await;
        let r = call(&t, json!({"ops": [{"op": "done"}]})).await;
        assert!(r.is_error && r.joined_text().contains("Missing task or phase for done operation."), "{}", r.joined_text());
        let r = call(&t, json!({"ops": [{"op": "append", "phase": "A", "items": ["one"]}]})).await;
        assert!(r.is_error && r.joined_text().contains("Task \"one\" already exists"));
        let r = call(&t, json!({"ops": [{"op": "append", "phase": "C", "items": ["four"]}]})).await;
        assert!(!r.is_error && r.joined_text().contains("  C:\n    ○ four"), "{}", r.joined_text());
    }

    #[tokio::test]
    async fn unknown_op_is_tool_error() {
        let t = TodoWriteTool::default();
        let e = t.execute("t", json!({"ops": [{"op": "pending"}]}), ToolContext::new(".")).await.unwrap_err();
        assert_eq!(e.0, "op must be one of: init, start, done, rm, drop, append, note");
    }
}

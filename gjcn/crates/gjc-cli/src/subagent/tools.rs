//! `task`·`subagent`·`irc`·`yield`·`report_metric` 도구(원본 `task/index.ts`, `tools/{subagent,irc,yield,report-metric}.ts`).

use super::{Hub, MAIN_AGENT_ID, Status, agents, child, now_ms, render, string_list};
use futures::future::BoxFuture;
use gjc_core::{AgentTool, ToolContext, ToolError, ToolResult};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

const TASK_DESCRIPTION: &str = include_str!("../../prompts/task-description.txt");
const SUBAGENT_DESCRIPTION: &str = include_str!("../../prompts/subagent-description.txt");
const IRC_DESCRIPTION: &str = include_str!("../../prompts/irc-description.txt");
const YIELD_DESCRIPTION: &str = include_str!("../../prompts/yield-description.txt");
const REPORT_METRIC_DESCRIPTION: &str = include_str!("../../prompts/report_metric-description.txt");

fn params(json: &str) -> Value {
    serde_json::from_str(json).unwrap_or(Value::Null)
}

/// 한 줄 요약(원본 도구 카탈로그의 `summary`)과 라벨.
pub const TASK_SUMMARY: &str = "Spawn a subagent to complete a parallel task";
pub const SUBAGENT_SUMMARY: &str = "Manage detached task subagents";
pub const LABELS: [(&str, &str); 5] = [("task", "Task"), ("subagent", "Subagent"), ("irc", "IRC"), ("yield", "Submit Result"), ("report_metric", "Report Metric")];
pub const IRC_SUMMARY: &str = "Send and receive messages between agents over IRC-like channels";

// ───────────────────────── task ─────────────────────────

pub struct TaskTool {
    hub: Arc<Hub>,
}

impl TaskTool {
    pub fn shared(hub: Arc<Hub>) -> Arc<dyn AgentTool> {
        Arc::new(TaskTool { hub })
    }
}

const SPAWN_THRESHOLD: usize = 4;

/// 원본 `evaluateSpawnGate`: 4개를 넘는 묶음은 `spawnPlan`이 온전해야 한다. 거절이면 `(이유, 빠진 칸)`.
fn spawn_gate(count: usize, plan: Option<&Value>) -> Option<(String, Vec<&'static str>)> {
    if count <= SPAWN_THRESHOLD {
        return None;
    }
    let mut missing = Vec::new();
    if let Some(plan) = plan.and_then(Value::as_object) {
        for field in ["whyParallel", "whyNotLocal", "independence", "expectedReceiptShape"] {
            if plan.get(field).and_then(Value::as_str).is_none_or(|s| s.trim().is_empty()) {
                missing.push(field);
            }
        }
        if plan.get("maxInlineTokens").and_then(Value::as_f64).is_none_or(|n| !n.is_finite() || n <= 0.0) {
            missing.push("maxInlineTokens");
        }
    } else {
        missing.extend(["whyParallel", "whyNotLocal", "independence", "expectedReceiptShape", "maxInlineTokens"]);
    }
    if missing.is_empty() {
        return None;
    }
    let state = if plan.is_none() { "missing".to_string() } else { format!("incomplete ({})", missing.join(", ")) };
    Some((format!("batch of {count} exceeds threshold {SPAWN_THRESHOLD} and the spawn-plan receipt is {state}"), missing))
}

fn valid_task_id(id: &str) -> bool {
    let mut chars = id.chars();
    id.len() <= 48 && chars.next().is_some_and(|c| c.is_ascii_alphanumeric()) && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn task_text(text: impl Into<String>) -> ToolResult {
    ToolResult::text(text).with_details(json!({"projectAgentsDir": null, "results": [], "totalDurationMs": 0}))
}

impl AgentTool for TaskTool {
    fn name(&self) -> &str {
        "task"
    }
    fn description(&self) -> &str {
        TASK_DESCRIPTION
    }
    fn parameters(&self) -> Value {
        params(include_str!("../../prompts/task-parameters.json"))
    }
    fn execute<'a>(&'a self, _id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        let scope = ctx.scope.clone();
        Box::pin(async move { Ok(self.run(&args, scope.as_deref())) })
    }
}

impl TaskTool {
    fn run(&self, args: &Value, scope: Option<&gjc_core::SessionScope>) -> ToolResult {
        let agent_name = args.get("agent").and_then(Value::as_str).unwrap_or("");
        let tasks = args.get("tasks").and_then(Value::as_array).cloned().unwrap_or_default();
        let invalid: Vec<String> = tasks
            .iter()
            .enumerate()
            .filter_map(|(i, t)| match t.get("id").and_then(Value::as_str) {
                None => Some(format!("index {i}: Task id must be a string.")),
                Some(id) if !valid_task_id(id) => Some(format!("index {i}: Task id {} is invalid. Use filesystem-safe identifier matching ^[A-Za-z0-9][A-Za-z0-9_-]{{0,47}}$.", serde_json::to_string(id).unwrap_or_default())),
                Some(_) => None,
            })
            .collect();
        if !invalid.is_empty() {
            return task_text(format!("Invalid task ids: {}", invalid.join(" ")));
        }
        if tasks.is_empty() {
            return task_text("Task execution failed: Error: tasks must contain at least one task");
        }
        // 원본이 지원하지만 이 재구현이 못 하는 칸은 조용히 무시하지 않고 거절한다.
        let forked: Vec<&str> = tasks.iter().filter(|t| t.get("inheritContext").and_then(Value::as_str).is_some_and(|m| m != "none")).filter_map(|t| t.get("id").and_then(Value::as_str)).collect();
        if !forked.is_empty() {
            return task_text(format!("Cannot inherit parent context for task(s) {}: task.forkContext.enabled is false.", forked.join(", ")));
        }
        for t in &tasks {
            if t.get("repositoryBinding").is_some() {
                return task_text("Task execution failed: repositoryBinding is not supported by this build.");
            }
            if t.get("duplicate_policy").and_then(Value::as_str) == Some("supersede") {
                return task_text("Task execution failed: duplicate_policy \"supersede\" is not supported by this build.");
            }
        }
        if args.get("schema").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()) {
            return task_text("Task execution failed: custom output schema is not supported by this build.");
        }
        let Some(agent) = agents::find(agent_name) else {
            let available = agents::bundled().into_iter().map(|a| a.name).collect::<Vec<_>>().join(", ");
            return task_text(format!("Unknown agent \"{agent_name}\". Available: {available}"));
        };
        if let Some((reason, missing)) = spawn_gate(tasks.len(), args.get("spawnPlan")) {
            return task_text(format!("Task spawn gate rejected this batch: {reason}. Batches with more than {SPAWN_THRESHOLD} tasks require spawnPlan fields: {}.", missing.join(", ")));
        }
        let Some(env) = self.hub.env() else {
            return task_text("Subagent background execution is unavailable in this session.");
        };
        let context = args.get("context").and_then(Value::as_str).filter(|c| !c.is_empty()).map(str::to_string);
        let mut started = Vec::new();
        let mut progress = Vec::new();
        for (index, t) in tasks.iter().enumerate() {
            let requested = t.get("id").and_then(Value::as_str).unwrap_or_default();
            let description = t.get("description").and_then(Value::as_str).unwrap_or_default().to_string();
            let assignment = t.get("assignment").and_then(Value::as_str).unwrap_or_default().trim().to_string();
            let id = self.hub.allocate(requested, env.artifacts_dir.as_deref());
            // 원본 `inheritedBashRestriction`: 부모의 제한 프로필·비공백 접두를 자식에게 넘긴다. 자격 세션 id는 부모 세션 id다.
            let parent_bash = scope.map_or_else(child::ParentBash::default, |s| child::ParentBash { profile: s.bash_restriction().profile, prefixes: s.bash_restriction().prefixes, session_id: Some(s.session_id()) });
            let launch = child::Launch {
                id: id.clone(),
                agent: agent.clone(),
                description: description.clone(),
                assignment: assignment.clone(),
                context: context.clone(),
                tier: t.get("tier").and_then(Value::as_str).map(str::to_string),
                parent_bash,
            };
            child::spawn(self.hub.clone(), env.clone(), launch);
            progress.push(json!({
                "index": index, "id": requested, "agent": agent.name, "agentSource": "bundled", "status": "pending",
                "task": format!("Complete the assignment below, thoroughly:\n\n{assignment}"), "assignment": assignment, "description": description,
                "recentTools": [], "recentOutput": [], "toolCount": 0, "tokens": 0, "cost": 0, "durationMs": 0,
            }));
            started.push((id, description));
        }
        let listing = started.iter().map(|(id, desc)| if desc.is_empty() { format!("- `{id}` (job `{id}`)") } else { format!("- `{id}` (job `{id}`) — {desc}") }).collect::<Vec<_>>().join("\n");
        let hint = " DM these ids via `irc` to coordinate while they run. Use `subagent` to list, inspect, or await with a timeout; a timeout only bounds your wait and is never a cancellation reason. Cancel only when the subagent has actually failed, gone off-track, or become unrecoverably wrong; `job` remains available for generic background jobs.";
        let plural = if started.len() == 1 { "" } else { "s" };
        ToolResult::text(format!("Started {} background task job{plural} using {}. Results will be delivered when complete.\n{listing}\n{hint}", started.len(), agent.name)).with_details(json!({
            "projectAgentsDir": null, "results": [], "totalDurationMs": 0, "progress": progress,
            "async": {"state": "running", "jobId": started[0].0, "type": "task"},
        }))
    }
}

// ───────────────────────── subagent ─────────────────────────

pub struct SubagentTool {
    hub: Arc<Hub>,
}

impl SubagentTool {
    pub fn shared(hub: Arc<Hub>) -> Arc<dyn AgentTool> {
        Arc::new(SubagentTool { hub })
    }
}

const DEFAULT_AWAIT_MS: u64 = 30_000;
const MAX_AWAIT_MS: u64 = 3_600_000;
const DEFAULT_LIST_LIMIT: usize = 10;
const MAX_LIST_LIMIT: usize = 50;
const AWAIT_INTERRUPTED_GUIDANCE: &str = "Await interrupted; this subagent continues. Inspect its current state or cancel it only when necessary.";

fn result(snapshots: &[render::Snapshot], title: &str, extra: Vec<(&str, Value)>) -> ToolResult {
    let mut details = serde_json::Map::new();
    details.insert("subagents".into(), Value::Array(snapshots.iter().map(render::Snapshot::to_json).collect()));
    for (k, v) in extra {
        details.insert(k.into(), v);
    }
    ToolResult::text(render::snapshot_text(snapshots, title)).with_details(Value::Object(details))
}

impl AgentTool for SubagentTool {
    fn name(&self) -> &str {
        "subagent"
    }
    fn description(&self) -> &str {
        SUBAGENT_DESCRIPTION
    }
    fn parameters(&self) -> Value {
        params(include_str!("../../prompts/subagent-parameters.json"))
    }
    fn execute<'a>(&'a self, _id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move { self.run(args, ctx).await })
    }
}

impl SubagentTool {
    fn snapshots(&self, ids: &[String], verbosity: &str, timed_out: bool, live: bool) -> Vec<render::Snapshot> {
        ids.iter().map(|id| self.hub.find(id, |r| render::Snapshot::of(r, verbosity, timed_out, live)).unwrap_or_else(|| render::Snapshot::missing(id))).collect()
    }

    async fn run(&self, args: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let action = args.get("action").and_then(Value::as_str).unwrap_or("");
        let verbosity = args.get("verbosity").and_then(Value::as_str).unwrap_or("receipt").to_string();
        let ids: Vec<String> = string_list(args.get("ids"));
        let limit = args.get("limit").and_then(Value::as_f64).map_or(DEFAULT_LIST_LIMIT, |n| (n.floor().max(1.0) as usize).min(MAX_LIST_LIMIT));
        if verbosity == "full" && (action == "list" || ids.is_empty()) {
            return Err(ToolError::new("`verbosity=full` cannot be used with `list` and requires explicit `ids` so broad inspection cannot inline retained subagent output."));
        }
        match action {
            "list" => {
                let mut listed: Vec<(u64, String)> = self.hub.with_records(|rs| rs.iter().map(|r| (r.start_ms, r.id.clone())).collect());
                listed.sort_by_key(|(start, _)| std::cmp::Reverse(*start));
                let ids: Vec<String> = listed.into_iter().take(limit).map(|(_, id)| id).collect();
                Ok(result(&self.snapshots(&ids, &verbosity, false, false), "Subagents", vec![]))
            }
            "inspect" => {
                let targets = if ids.is_empty() { self.hub.running_ids() } else { ids };
                Ok(result(&self.snapshots(&targets, &verbosity, false, false), "Subagent inspection", vec![]))
            }
            "cancel" => {
                if ids.is_empty() {
                    return Err(ToolError::new("`cancel` requires at least one subagent id."));
                }
                for id in &ids {
                    self.hub.cancel(id);
                }
                Ok(result(&self.snapshots(&ids, &verbosity, false, false), "Subagent cancellation", vec![]))
            }
            "await" => Ok(self.await_ids(&args, ids, &verbosity, ctx).await),
            other => Err(ToolError::new(format!("`{other}` is not supported by this build; use `list`, `inspect`, `await`, or `cancel`."))),
        }
    }

    async fn await_ids(&self, args: &Value, ids: Vec<String>, verbosity: &str, ctx: ToolContext) -> ToolResult {
        let mut ids: Vec<String> = ids.into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        let mut seen = std::collections::HashSet::new();
        ids.retain(|id| seen.insert(id.clone()));
        let targets: Vec<String> = if ids.is_empty() { self.hub.running_ids() } else { ids.iter().filter(|id| self.hub.find(id, |_| ()).is_some()).cloned().collect() };
        let not_found: Vec<String> = ids.iter().filter(|id| self.hub.find(id, |_| ()).is_none()).cloned().collect();
        if targets.is_empty() {
            let missing: Vec<render::Snapshot> = not_found.iter().map(|id| render::Snapshot::missing(id)).collect();
            return result(&missing, "Subagent await", vec![]);
        }
        let any = args.get("condition").and_then(Value::as_str) == Some("any_terminal");
        let condition = if any { "any_terminal" } else { "all_terminal" };
        let timeout_ms = args.get("timeout_ms").and_then(Value::as_f64).map_or(DEFAULT_AWAIT_MS, |n| (n.floor().max(0.0) as u64).min(MAX_AWAIT_MS));
        let settled = |hub: &Hub| {
            let done: Vec<bool> = targets.iter().map(|id| hub.find(id, |r| r.status.is_terminal()).unwrap_or(true)).collect();
            if any { done.iter().any(|d| *d) } else { done.iter().all(|d| *d) }
        };
        let already = targets.iter().all(|id| self.hub.find(id, |r| r.status.is_terminal()).unwrap_or(true));
        let mut outcome = "completed";
        if !already {
            if let Some(update) = &ctx.on_update {
                let waiting: Vec<(String, u64)> = targets.iter().filter_map(|id| self.hub.find(id, |r| (!r.status.is_terminal()).then(|| (r.id.clone(), now_ms().saturating_sub(r.start_ms)))).flatten()).collect();
                update(ToolResult::text(render::await_progress(&waiting)).with_details(json!({"subagents": self.snapshots(&targets, "receipt", false, true).iter().map(render::Snapshot::to_json).collect::<Vec<_>>()})));
            }
            let mut rx = self.hub.subscribe();
            let deadline = tokio::time::sleep(std::time::Duration::from_millis(timeout_ms));
            tokio::pin!(deadline);
            outcome = loop {
                if settled(&self.hub) {
                    break "completed";
                }
                tokio::select! {
                    changed = rx.changed() => if changed.is_err() { break "completed" },
                    () = &mut deadline => break "timed_out",
                    () = ctx.cancel.cancelled() => break "interrupted",
                }
            };
        }
        let terminal: Vec<String> = targets.iter().filter(|id| self.hub.find(id, |r| r.status.is_terminal()).unwrap_or(false)).cloned().collect();
        if outcome == "completed" {
            self.hub.acknowledge(&terminal);
            // 기다려서 받은 결과는 알림으로 다시 오지 않는다(원본: 줄에 선 알림을 거둔다).
            if let Some(env) = self.hub.env() {
                env.jobs.purge_notices(&|n| n.custom_type == "async-result" && n.details["jobs"].as_array().is_some_and(|jobs| jobs.iter().any(|j| j["type"] == "task" && j["jobId"].as_str().is_some_and(|id| terminal.iter().any(|t| t == id)))));
            }
        }
        let mut snapshots = self.snapshots(&targets, verbosity, outcome == "timed_out", !already);
        snapshots.extend(not_found.iter().map(|id| render::Snapshot::missing(id)));
        if outcome == "interrupted" {
            for s in snapshots.iter_mut().filter(|s| s.status == "running") {
                s.guidance = Some(AWAIT_INTERRUPTED_GUIDANCE.into());
            }
        }
        let title = if outcome == "interrupted" { "Subagent await interrupted" } else { "Subagent await" };
        let wait = match outcome {
            "timed_out" => "timed_out_wait",
            other => other,
        };
        let mut extra = Vec::new();
        if !already {
            extra.push(("awaitOutcome", json!(outcome)));
        }
        extra.push(("waitOutcome", json!(wait)));
        extra.push(("condition", json!(condition)));
        if outcome == "completed" {
            extra.push(("terminalIds", json!(terminal)));
        }
        if outcome == "interrupted" {
            extra.push(("interrupted", json!(true)));
        }
        result(&snapshots, title, extra)
    }
}

// ───────────────────────── yield ─────────────────────────

pub struct YieldTool;

impl YieldTool {
    pub fn shared() -> Arc<dyn AgentTool> {
        Arc::new(YieldTool)
    }
}

impl AgentTool for YieldTool {
    fn name(&self) -> &str {
        "yield"
    }
    fn description(&self) -> &str {
        YIELD_DESCRIPTION
    }
    fn parameters(&self) -> Value {
        params(include_str!("../../prompts/yield-parameters.json"))
    }
    fn execute<'a>(&'a self, _id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            let Some(result) = args.get("result").and_then(Value::as_object) else {
                return Err(ToolError::new("result must be an object containing either data or error"));
            };
            let error = result.get("error").and_then(Value::as_str);
            let data = result.get("data");
            if error.is_some() && data.is_some() {
                return Err(ToolError::new("result cannot contain both data and error"));
            }
            if error.is_none() && data.is_none() {
                return Err(ToolError::new("result must contain either `data` or `error`. Use `{result: {data: <your output>}}` for success or `{result: {error: \"message\"}}` for failure."));
            }
            match error {
                Some(message) => {
                    if let Some(scope) = &ctx.scope {
                        scope.abort_run();
                    }
                    Ok(ToolResult::text(format!("Task aborted: {message}")).with_details(json!({"status": "aborted", "error": message})))
                }
                None => {
                    if data.is_none_or(Value::is_null) {
                        return Err(ToolError::new("data is required when yield indicates success"));
                    }
                    if let Some(scope) = &ctx.scope {
                        scope.abort_run();
                    }
                    Ok(ToolResult::text("Result submitted.").with_details(json!({"data": data, "status": "success"})))
                }
            }
        })
    }
}

// ───────────────────────── report_metric ─────────────────────────

pub struct ReportMetricTool;

impl ReportMetricTool {
    pub fn shared() -> Arc<dyn AgentTool> {
        Arc::new(ReportMetricTool)
    }
}

impl AgentTool for ReportMetricTool {
    fn name(&self) -> &str {
        "report_metric"
    }
    fn description(&self) -> &str {
        REPORT_METRIC_DESCRIPTION
    }
    fn parameters(&self) -> Value {
        params(include_str!("../../prompts/report_metric-parameters.json"))
    }
    fn execute<'a>(&'a self, _id: &'a str, args: Value, _ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            let title = args.get("title").and_then(Value::as_str).unwrap_or_default();
            let rows: Vec<Value> = args.get("rows").and_then(Value::as_array).map(|r| r.iter().map(|row| json!({"label": row["label"], "value": row["value"]})).collect()).unwrap_or_default();
            Ok(ToolResult::text(format!("Metric shown: {title} ({} rows)", rows.len())).with_details(json!({"title": title, "rows": rows})))
        })
    }
}

// ───────────────────────── irc ─────────────────────────

pub struct IrcTool {
    hub: Arc<Hub>,
    self_id: String,
    /// 메인이 받은 글을 쌓는 곳(자식이 `0-Main`에게 보낼 때). 자식의 IrcTool에서만 쓴다.
    main_inbox: Arc<Mutex<Vec<String>>>,
}

struct Peer {
    id: String,
    display_name: String,
    roster_label: String,
    kind: &'static str,
}

/// 원본 `humanizeAgentTaskId`.
fn humanize(id: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = id.chars().collect();
    for (i, c) in chars.iter().enumerate() {
        if i > 0 && c.is_ascii_uppercase() && (chars[i - 1].is_ascii_lowercase() || chars[i - 1].is_ascii_digit()) {
            out.push(' ');
        }
        out.push(if matches!(c, '-' | '_') { ' ' } else { *c });
    }
    out.split(' ').filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ")
}

/// 원본 `sanitizeRosterLabel`.
fn roster_label(value: &str) -> String {
    let normalized = value.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.chars().count() > 48 { format!("{}…", normalized.chars().take(47).collect::<String>()) } else { normalized }
}

/// `self_id`가 볼 수 있는 살아 있는 동료(메인과 도는 자식, 자기 제외).
fn peers_visible_to(hub: &Hub, self_id: &str) -> Vec<Peer> {
    let mut peers = Vec::new();
    if self_id != MAIN_AGENT_ID {
        peers.push(Peer { id: MAIN_AGENT_ID.into(), display_name: "main".into(), roster_label: roster_label(&humanize(MAIN_AGENT_ID)), kind: "main" });
    }
    hub.with_records(|rs| {
        for r in rs.iter().filter(|r| r.status == Status::Running && r.id != self_id) {
            let label = [roster_label(&r.description), roster_label(&humanize(&r.id)), roster_label(&r.agent)].into_iter().find(|l| !l.is_empty()).unwrap_or_default();
            peers.push(Peer { id: r.id.clone(), display_name: r.agent.clone(), roster_label: label, kind: "sub" });
        }
    });
    peers
}

/// 자식 시스템 프롬프트의 `# IRC Peers` 칸(원본 `renderIrcPeerRoster`).
pub fn peer_roster(hub: &Hub, self_id: &str) -> String {
    let peers = peers_visible_to(hub, self_id);
    if peers.is_empty() {
        return "- (no other live agents)".into();
    }
    peers.iter().map(|p| format!("- `{}` — {} ({}, running)", p.id, p.display_name, p.kind)).collect::<Vec<_>>().join("\n")
}

/// 첫 프롬프트 앞에 끼우는 동료 명단 알림(원본 `irc-peer-roster.md`). 동료가 없으면 `None`.
pub fn roster_reminder(hub: &Hub, self_id: &str) -> Option<String> {
    let mut peers = peers_visible_to(hub, self_id);
    peers.sort_by(|a, b| a.id.cmp(&b.id));
    (!peers.is_empty()).then(|| format!("<system-reminder>IRC peers: {}</system-reminder>", peers.iter().map(|p| format!("{} ({})", p.id, p.roster_label)).collect::<Vec<_>>().join(", ")))
}

impl IrcTool {
    pub fn shared(hub: Arc<Hub>, self_id: &str) -> Arc<dyn AgentTool> {
        let main_inbox = hub.main_inbox();
        Arc::new(IrcTool { hub, self_id: self_id.to_string(), main_inbox })
    }

    fn error(text: &str, details: Value) -> ToolResult {
        ToolResult::text(text).with_details(details)
    }

    /// 받는 쪽 steering 줄에 글을 넣는다(원본 `respondAsBackground`의 `awaitReply=false` 경로: 받은 글만 기록).
    fn deliver(&self, to: &str, message: &str) -> bool {
        let framed = json!({"from": self.self_id, "message": message}).to_string();
        let inbox = if to == MAIN_AGENT_ID { Some(self.main_inbox.clone()) } else { self.hub.inbox_of(to) };
        inbox.map(|i| i.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(framed)).is_some()
    }
}

impl AgentTool for IrcTool {
    fn name(&self) -> &str {
        "irc"
    }
    fn description(&self) -> &str {
        IRC_DESCRIPTION
    }
    fn parameters(&self) -> Value {
        params(include_str!("../../prompts/irc-parameters.json"))
    }
    fn execute<'a>(&'a self, _id: &'a str, args: Value, _ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move { Ok(self.run(&args)) })
    }
}

impl IrcTool {
    fn run(&self, args: &Value) -> ToolResult {
        match args.get("op").and_then(Value::as_str) {
            Some("list") => {
                let peers = peers_visible_to(&self.hub, &self.self_id);
                let mut lines = Vec::new();
                if peers.is_empty() {
                    lines.push("No other live agents.".to_string());
                } else {
                    lines.push(format!("{} peer(s):", peers.len()));
                    lines.extend(peers.iter().map(|p| format!("- {} [{} · {} · running]", p.id, p.display_name, p.kind)));
                }
                let channels: Vec<Value> = std::iter::once(json!("all")).chain(peers.iter().map(|p| json!(p.id))).collect();
                ToolResult::text(lines.join("\n")).with_details(json!({
                    "op": "list", "from": self.self_id,
                    "peers": peers.iter().map(|p| json!({"id": p.id, "displayName": p.display_name, "kind": p.kind, "status": "running"})).collect::<Vec<_>>(),
                    "channels": channels,
                }))
            }
            Some("send") => self.send(args),
            other => Self::error("Unknown irc op.", json!({"op": other})),
        }
    }

    fn send(&self, args: &Value) -> ToolResult {
        let from = &self.self_id;
        let to = args.get("to").and_then(Value::as_str).map(str::trim).unwrap_or("");
        let message = args.get("message").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if to.is_empty() {
            return Self::error("`to` is required for op=\"send\".", json!({"op": "send", "from": from}));
        }
        if message.is_empty() {
            return Self::error("`message` is required for op=\"send\".", json!({"op": "send", "from": from}));
        }
        let broadcast = to == "all";
        let visible = peers_visible_to(&self.hub, from);
        let mut not_found = Vec::new();
        let targets: Vec<String> = if broadcast {
            visible.iter().map(|p| p.id.clone()).collect()
        } else if visible.iter().any(|p| p.id == to) {
            vec![to.to_string()]
        } else {
            not_found.push(to.to_string());
            Vec::new()
        };
        let await_reply = args.get("awaitReply").and_then(Value::as_bool).unwrap_or(!broadcast);
        let (mut delivered, mut failed) = (Vec::new(), Vec::new());
        for target in &targets {
            if await_reply {
                // 답 만들기는 받는 쪽의 모델·시스템 프롬프트·이력으로 한 번 더 부르는 일이다. 이 재구현에는 그 곁길이 없다.
                failed.push(json!({"id": target, "error": "IRC auto-reply (awaitReply) is not supported by this build; send with awaitReply=false."}));
            } else if self.deliver(target, message) {
                delivered.push(target.clone());
            } else {
                not_found.push(target.clone());
            }
        }
        let mut lines = Vec::new();
        lines.push(if delivered.is_empty() { "No recipients received the message.".to_string() } else { format!("Delivered to {} peer(s): {}", delivered.len(), delivered.join(", ")) });
        if !failed.is_empty() {
            lines.push(String::new());
            lines.push("## Failed".into());
            lines.extend(failed.iter().map(|f| format!("- {}: {}", f["id"].as_str().unwrap_or(""), f["error"].as_str().unwrap_or(""))));
        }
        if !not_found.is_empty() {
            lines.push(String::new());
            lines.push(format!("Unknown / unavailable peers: {}", not_found.join(", ")));
        }
        let mut details = json!({"op": "send", "from": from, "to": to, "delivered": delivered});
        if let Some(o) = details.as_object_mut() {
            if !failed.is_empty() {
                o.insert("failed".into(), json!(failed));
            }
            if !not_found.is_empty() {
                o.insert("notFound".into(), json!(not_found));
            }
        }
        ToolResult::text(lines.join("\n")).with_details(details)
    }
}

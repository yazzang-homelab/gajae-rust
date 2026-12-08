//! `job` 도구: 뒤에서 도는 작업을 보고, 기다리고, 취소하고, 출력 꼬리를 읽는다(원본 `tools/job.ts`).
//!
//! 장부는 [`gjc_core::jobs::JobHub`]다. 원본과 다른 점은 `task`(하위 에이전트) 작업이 없다는 것뿐이다: 이 장부의 작업은 모두 `bash`다.

use std::collections::BTreeSet;
use std::time::Duration;

use futures::future::BoxFuture;
use gjc_core::jobs::{JobHub, JobView, OutputSlice, Status};
use gjc_core::{AgentTool, ToolContext, ToolError, ToolResult};
use serde_json::{Map, Value, json};

const DESCRIPTION: &str = include_str!("../prompts/job.md");
const PROGRESS_INTERVAL: Duration = Duration::from_millis(500);

/// `SessionScope` 확장 키: 사용자 steer 또는 follow-up 메시지가 들어올 때 `job` poll 기다림을 즉시 깨운다 (#7873).
pub const USER_MESSAGE_SIGNAL_KEY: &str = "gjc.job.user_message_signal";

/// 사용자 steer·follow-up 도착 신호(원본 `waitForUserSteering`·`waitForFollowUpQueued` 대응, 유예 창 없음).
/// 단조 카운터를 쓰므로 구독 *이후*에 도착한 메시지만 깨운다.
#[derive(Clone)]
pub struct UserMessageSignal {
    steering: tokio::sync::watch::Sender<u64>,
    follow_up: tokio::sync::watch::Sender<u64>,
}

impl Default for UserMessageSignal {
    fn default() -> Self {
        Self::new()
    }
}

impl UserMessageSignal {
    pub fn new() -> Self {
        Self {
            steering: tokio::sync::watch::channel(0).0,
            follow_up: tokio::sync::watch::channel(0).0,
        }
    }

    /// 새 사용자 steer 메시지가 수락됐음을 알린다.
    pub fn notify_steering(&self) {
        self.steering.send_modify(|v| *v += 1);
    }

    /// 새 사용자 follow-up 메시지가 대기열에 들어왔음을 알린다.
    pub fn notify_follow_up(&self) {
        self.follow_up.send_modify(|v| *v += 1);
    }

    pub fn subscribe_steering(&self) -> tokio::sync::watch::Receiver<u64> {
        let mut rx = self.steering.subscribe();
        rx.borrow_and_update();
        rx
    }

    pub fn subscribe_follow_up(&self) -> tokio::sync::watch::Receiver<u64> {
        let mut rx = self.follow_up.subscribe();
        rx.borrow_and_update();
        rx
    }
}

/// 원본 `parseWaitDurationMs`(`async.pollWaitDuration`): 모르는 값이면 30초.
pub fn parse_wait_duration_ms(value: Option<&str>) -> u64 {
    match value {
        Some("5s") => 5_000,
        Some("10s") => 10_000,
        Some("1m") => 60_000,
        Some("5m") => 5 * 60_000,
        _ => 30_000,
    }
}

/// `job` 도구. `poll_wait_ms`는 설정 `async.pollWaitDuration`이다.
pub struct JobTool {
    poll_wait_ms: u64,
}

impl JobTool {
    pub fn new(poll_wait_ms: u64) -> Self {
        Self { poll_wait_ms }
    }
}

impl Default for JobTool {
    fn default() -> Self {
        Self::new(30_000)
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

fn is_terminal(status: Status) -> bool {
    status != Status::Running
}

struct CancelOutcome {
    id: String,
    status: &'static str,
    message: String,
}

fn strings(v: Option<&Value>) -> Option<Vec<String>> {
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
}

fn visible_jobs(hub: &JobHub, ids: &[String]) -> Vec<JobView> {
    ids.iter().filter_map(|id| hub.get(id)).collect()
}

/// 원본 `#snapshotJobs`: 장부의 지금 모습을 따른다(밀려났으면 받은 복사본).
fn snapshot_jobs(hub: &JobHub, jobs: &[JobView]) -> Vec<Value> {
    let now = now_ms();
    jobs.iter()
        .map(|j| {
            let latest = hub.get(&j.id).unwrap_or_else(|| j.clone());
            let mut o = Map::new();
            o.insert("id".into(), json!(latest.id));
            o.insert("type".into(), json!("bash"));
            o.insert("status".into(), json!(latest.status.as_str()));
            o.insert("label".into(), json!(latest.label));
            o.insert("durationMs".into(), json!(latest.elapsed_ms(now)));
            if let Some(reason) = hub.get(&j.id).and_then(|c| c.fold_reason) {
                o.insert("foldReason".into(), json!(reason));
            }
            if let Some(t) = latest.result_text.as_ref().filter(|t| !t.is_empty()) {
                o.insert("resultText".into(), json!(t));
            }
            if let Some(t) = latest.error_text.as_ref().filter(|t| !t.is_empty()) {
                o.insert("errorText".into(), json!(t));
            }
            Value::Object(o)
        })
        .collect()
}

fn read_output_tails(hub: &JobHub, ids: Option<&Vec<String>>) -> Vec<OutputSlice> {
    let Some(ids) = ids else { return Vec::new() };
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for id in ids.iter().map(|v| v.trim()).filter(|v| !v.is_empty()) {
        if !seen.insert(id.to_string()) {
            continue;
        }
        if let Some(slice) = hub.read_output_since(id, 0) {
            out.push(slice);
        }
    }
    out
}

/// 원본 `#buildResult`.
fn build_result(hub: &JobHub, jobs: &[JobView], cancels: &[CancelOutcome], tails: &[OutputSlice]) -> ToolResult {
    let mut seen = BTreeSet::new();
    let unique: Vec<JobView> = jobs.iter().filter(|j| seen.insert(j.id.clone())).cloned().collect();
    let results = snapshot_jobs(hub, &unique);
    let field = |j: &Value, k: &str| j.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let terminal: Vec<&Value> = results.iter().filter(|j| matches!(field(j, "status").as_str(), "completed" | "failed" | "cancelled")).collect();
    hub.acknowledge(&terminal.iter().map(|j| field(j, "id")).collect::<Vec<_>>());
    let running: Vec<&Value> = results.iter().filter(|j| field(j, "status") == "running").collect();
    let waiting: Vec<&Value> = results.iter().filter(|j| !matches!(field(j, "status").as_str(), "completed" | "failed" | "cancelled" | "running")).collect();

    let mut lines: Vec<String> = Vec::new();
    if !cancels.is_empty() {
        lines.push(format!("## Cancelled ({})\n", cancels.len()));
        lines.extend(cancels.iter().map(|o| format!("- {}", o.message)));
        lines.push(String::new());
    }
    if !terminal.is_empty() {
        lines.push(format!("## Completed ({})\n", terminal.len()));
        for j in &terminal {
            lines.push(format!("### {} [{}] — {}", field(j, "id"), field(j, "type"), field(j, "status")));
            lines.push(format!("Label: {}", field(j, "label")));
            let result = field(j, "resultText");
            if !result.is_empty() {
                lines.extend(["```".to_string(), result, "```".to_string()]);
            }
            let error = field(j, "errorText");
            if !error.is_empty() {
                lines.push(format!("Error: {error}"));
            }
            lines.push(String::new());
        }
    }
    if !running.is_empty() {
        lines.push(format!("## Still Running ({})\n", running.len()));
        lines.extend(running.iter().map(|j| format!("- `{}` [{}] — {}", field(j, "id"), field(j, "type"), field(j, "label"))));
    }
    if !waiting.is_empty() {
        lines.push(format!("## Waiting ({})\n", waiting.len()));
        lines.extend(waiting.iter().map(|j| format!("- `{}` [{}] — {} ({})", field(j, "id"), field(j, "type"), field(j, "label"), field(j, "status"))));
    }
    if !tails.is_empty() {
        lines.push(String::new());
        lines.push(format!("## Retained Output ({})\n", tails.len()));
        for t in tails {
            lines.push(format!("### {} — {}", t.job_id, t.status.as_str()));
            if t.truncated {
                lines.push(format!("(showing retained tail from byte {})", t.start_offset));
            }
            let text = if t.text.is_empty() { "(no retained output yet)".to_string() } else { t.text.clone() };
            lines.extend(["```".to_string(), text, "```".to_string(), format!("cursor: {}", t.next_offset), String::new()]);
        }
    }
    let mut details = Map::new();
    details.insert("jobs".into(), Value::Array(results));
    if !cancels.is_empty() {
        details.insert("cancelled".into(), Value::Array(cancels.iter().map(|o| json!({"id": o.id, "status": o.status})).collect()));
    }
    if !tails.is_empty() {
        details.insert(
            "output".into(),
            Value::Array(tails.iter().map(|t| json!({"id": t.job_id, "status": t.status.as_str(), "text": t.text, "startOffset": t.start_offset, "nextOffset": t.next_offset, "truncated": t.truncated})).collect()),
        );
    }
    ToolResult::text(lines.join("\n").trim_end().to_string()).with_details(Value::Object(details))
}

/// 원본 `jobAwaitInterruptedLine` (#7873): 새 사용자 메시지가 `poll` 기다림을 즉시 끝냈을 때 붙는 줄.
pub fn job_await_interrupted_line(ids: &[String]) -> String {
    let names = ids.iter().map(|id| format!("`{id}`")).collect::<Vec<_>>().join(", ");
    let plural = ids.len() != 1;
    format!(
        "Job await interrupted by a new user message; {names} {} running and {} will be delivered automatically on completion. Handle the user message next; do not re-poll first.",
        if plural { "keep" } else { "keeps" },
        if plural { "their results" } else { "its result" }
    )
}

fn cancel_outcomes(hub: &JobHub, ids: &[String]) -> Vec<CancelOutcome> {
    let mut out = Vec::new();
    for id in ids {
        let Some(existing) = hub.get(id) else {
            let (found, status) = hub.purge_monitor_tombstone(id);
            out.push(if found {
                CancelOutcome { id: id.clone(), status: if status == Some(Status::Cancelled) { "already_cancelled" } else { "already_completed" }, message: format!("Monitor job {id} already gone; purged queued notifications.") }
            } else {
                CancelOutcome { id: id.clone(), status: "not_found", message: format!("Background job not found: {id}") }
            });
            continue;
        };
        if existing.status != Status::Running {
            if existing.monitor {
                hub.purge_monitor_tombstone(id);
            }
            out.push(CancelOutcome { id: id.clone(), status: "already_completed", message: format!("Background job {id} is already {}.", existing.status.as_str()) });
            continue;
        }
        out.push(if hub.cancel(id) {
            CancelOutcome { id: id.clone(), status: "cancelled", message: format!("Cancelled background job {id}.") }
        } else {
            CancelOutcome { id: id.clone(), status: "already_completed", message: format!("Background job {id} is already completed.") }
        });
    }
    out
}

async fn run_job(poll_wait_ms: u64, args: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
    let Some(scope) = ctx.scope.as_ref() else {
        return Ok(ToolResult::text("Async execution is disabled; no background jobs are available.").with_details(json!({"jobs": []})));
    };
    let hub = scope.jobs().clone();
    let (poll, cancel, tail) = (strings(args.get("poll")), strings(args.get("cancel")), strings(args.get("tail")));
    let non_empty = |v: &Option<Vec<String>>| v.as_ref().is_some_and(|v| !v.is_empty());

    if args.get("list").and_then(Value::as_bool).unwrap_or(false) {
        if non_empty(&cancel) || non_empty(&poll) {
            return Err(ToolError::new("`list` cannot be combined with `poll` or `cancel`."));
        }
        return Ok(build_result(&hub, &hub.all_jobs(), &[], &read_output_tails(&hub, tail.as_ref())));
    }
    if non_empty(&tail) && !non_empty(&poll) && !non_empty(&cancel) {
        let visible = visible_jobs(&hub, tail.as_deref().unwrap_or_default());
        return Ok(build_result(&hub, &visible, &[], &read_output_tails(&hub, tail.as_ref())));
    }

    let cancel_ids = cancel.clone().unwrap_or_default();
    let outcomes = cancel_outcomes(&hub, &cancel_ids);
    if poll.is_none() && !cancel_ids.is_empty() {
        let cancelled = visible_jobs(&hub, &cancel_ids);
        return Ok(build_result(&hub, &cancelled, &outcomes, &read_output_tails(&hub, tail.as_ref())));
    }

    let to_watch = match &poll {
        Some(ids) => visible_jobs(&hub, ids),
        None => hub.running_jobs(),
    };
    if to_watch.is_empty() {
        if !outcomes.is_empty() {
            let cancelled = visible_jobs(&hub, &cancel_ids);
            return Ok(build_result(&hub, &cancelled, &outcomes, &read_output_tails(&hub, tail.as_ref())));
        }
        let message = match &poll {
            Some(ids) if !ids.is_empty() => format!("No matching jobs found for IDs: {}", ids.join(", ")),
            _ => "No running background jobs to wait for.".to_string(),
        };
        return Ok(ToolResult::text(message).with_details(json!({"jobs": []})));
    }
    let running: Vec<JobView> = to_watch.iter().filter(|j| j.status == Status::Running).cloned().collect();
    if running.is_empty() {
        let mut all: Vec<JobView> = cancel_ids.iter().filter_map(|id| hub.get(id)).collect();
        all.extend(to_watch);
        return Ok(build_result(&hub, &all, &outcomes, &read_output_tails(&hub, tail.as_ref())));
    }

    // 끝나는 작업이 하나 생기거나, 기다림이 끝나거나, 호출이 끊기거나, 새 사용자 메시지가 오면 즉시 끝낸다 (#7873).
    // 작업은 이미 뒤에서 돌고 있으므로 fold adapter나 2초 유예 창을 두지 않는다.
    let watched: Vec<String> = running.iter().map(|j| j.id.clone()).collect();
    let user_signal = scope.extension(USER_MESSAGE_SIGNAL_KEY).and_then(|a| a.downcast::<UserMessageSignal>().ok());
    let mut steer_rx = user_signal.as_ref().map(|s| s.subscribe_steering());
    let mut follow_up_rx = user_signal.as_ref().map(|s| s.subscribe_follow_up());
    hub.watch_jobs(&watched);
    let mut tracked = visible_jobs(&hub, &cancel_ids);
    tracked.extend(to_watch);
    let mut changes = hub.subscribe();
    let deadline = tokio::time::sleep(Duration::from_millis(poll_wait_ms));
    tokio::pin!(deadline);
    let progress = |hub: &JobHub| {
        if let Some(cb) = &ctx.on_update {
            let mut details = Map::new();
            details.insert("jobs".into(), Value::Array(snapshot_jobs(hub, &tracked)));
            if !outcomes.is_empty() {
                details.insert("cancelled".into(), Value::Array(outcomes.iter().map(|o| json!({"id": o.id, "status": o.status})).collect()));
            }
            cb(ToolResult::text("").with_details(Value::Object(details)));
        }
    };
    progress(&hub);
    let mut ticker = tokio::time::interval(PROGRESS_INTERVAL);
    ticker.tick().await;
    let mut interrupted_by_user_message = false;
    loop {
        if watched.iter().any(|id| hub.get(id).is_none_or(|j| is_terminal(j.status))) {
            break;
        }
        let wait_steer = async {
            match steer_rx.as_mut() {
                Some(rx) => {
                    if rx.changed().await.is_ok() {
                        return;
                    }
                    std::future::pending::<()>().await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        let wait_follow_up = async {
            match follow_up_rx.as_mut() {
                Some(rx) => {
                    if rx.changed().await.is_ok() {
                        return;
                    }
                    std::future::pending::<()>().await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            biased;
            _ = &mut deadline => break,
            _ = ctx.cancel.cancelled() => break,
            () = wait_steer => {
                interrupted_by_user_message = true;
                break;
            }
            () = wait_follow_up => {
                interrupted_by_user_message = true;
                break;
            }
            _ = changes.changed() => {}
            _ = ticker.tick() => progress(&hub),
        }
    }
    hub.unwatch_jobs(&watched);

    let mut result = build_result(&hub, &tracked, &outcomes, &read_output_tails(&hub, tail.as_ref()));
    if interrupted_by_user_message {
        let still_running: Vec<String> = result
            .details
            .as_ref()
            .and_then(|d| d.get("jobs"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|j| j.get("status").and_then(Value::as_str) == Some("running"))
            .filter_map(|j| j.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        if !still_running.is_empty() {
            let text = format!("{}\n\n{}", result.joined_text(), job_await_interrupted_line(&still_running)).trim().to_string();
            result.content = ToolResult::text(text).content;
        }
    }
    Ok(result)
}

impl AgentTool for JobTool {
    fn name(&self) -> &str {
        "job"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "_i": {"type": "string"},
                "poll": {"description": "job ids to wait for", "type": "array", "items": {"type": "string"}},
                "cancel": {"description": "job ids to cancel", "type": "array", "items": {"type": "string"}},
                "list": {"description": "snapshot all jobs", "type": "boolean"},
                "tail": {"description": "job ids whose retained output should be shown without waiting", "type": "array", "items": {"type": "string"}}
            },
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, _tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(run_job(self.poll_wait_ms, args, ctx))
    }
}

const ASYNC_INLINE_RESULT_MAX_CHARS: usize = 12_000;
const ASYNC_PREVIEW_MAX_CHARS: usize = 4_000;

/// 원본 `formatAsyncResultForFollowUp`: 12,000자(UTF-16 단위)를 넘는 결과는 앞 4,000자 미리보기에 산출물 참조를 붙인다.
/// 산출물 폴더가 없으면(세션 파일이 없을 때) 저장하지 못했다는 줄을 붙인다.
pub fn format_async_result(result: &str, artifacts_dir: Option<&std::path::Path>) -> String {
    let units: Vec<u16> = result.encode_utf16().collect();
    if units.len() <= ASYNC_INLINE_RESULT_MAX_CHARS {
        return result.to_string();
    }
    let preview = format!("{}\n\n[Output truncated. Showing first 4,000 characters.]", String::from_utf16_lossy(&units[..ASYNC_PREVIEW_MAX_CHARS]));
    let saved = artifacts_dir.and_then(|dir| crate::artifact::save(dir, result, "async").ok());
    match saved {
        Some(id) => {
            let max = crate::artifact::ARTIFACT_MAX_BYTES;
            let omitted = if result.len() > max { result.len() - crate::trunc::truncate_head_bytes_raw(result.as_bytes(), max).1 } else { 0 };
            let notice = if omitted > 0 { format!("Saved completion output is incomplete; omitted {omitted} UTF-8 bytes") } else { "Saved completion output".to_string() };
            format!("{preview}\n{notice}: artifact://{id}")
        }
        None => format!("{preview}\n[Completion output storage unavailable; only the preview is available here.]"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_core::SessionScope;
    use std::sync::Arc;

    #[test]
    fn interrupted_line_handles_singular_and_plural() {
        assert_eq!(
            job_await_interrupted_line(&["bg_1".into()]),
            "Job await interrupted by a new user message; `bg_1` keeps running and its result will be delivered automatically on completion. Handle the user message next; do not re-poll first."
        );
        assert_eq!(
            job_await_interrupted_line(&["bg_1".into(), "bg_2".into()]),
            "Job await interrupted by a new user message; `bg_1`, `bg_2` keep running and their results will be delivered automatically on completion. Handle the user message next; do not re-poll first."
        );
    }

    #[tokio::test]
    async fn poll_ends_immediately_on_steering_or_followup_without_folding() {
        for mode in ["steering", "follow_up"] {
            let dir = tempfile::tempdir().unwrap();
            let scope = Arc::new(SessionScope::new("job-test"));
            let signal = Arc::new(UserMessageSignal::new());
            // Pre-existing signals before poll starts must NOT prematurely wake the poll.
            signal.notify_steering();
            signal.notify_follow_up();
            scope.set_extension(USER_MESSAGE_SIGNAL_KEY, signal.clone());
            let _job = scope.jobs().start("long cmd");

            let mut ctx = ToolContext::new(dir.path());
            ctx.scope = Some(scope.clone());
            let tool = JobTool::new(30_000);

            let sig = signal.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                if mode == "steering" {
                    sig.notify_steering();
                } else {
                    sig.notify_follow_up();
                }
            });

            let start = std::time::Instant::now();
            let res = tool.execute("c1", json!({"poll": ["bg_1"]}), ctx).await.unwrap();
            assert!(start.elapsed() < Duration::from_secs(1), "{mode}: must end immediately with no 2s grace window");
            let text = res.joined_text();
            assert!(
                text.contains("Job await interrupted by a new user message; `bg_1` keeps running and its result will be delivered automatically on completion. Handle the user message next; do not re-poll first."),
                "{mode}: {text}"
            );
            // Must NOT mark the job as folded or emit bash_folded events.
            assert!(scope.jobs().get("bg_1").unwrap().fold_reason.is_none());
            assert!(scope.jobs().take_events().is_empty());
        }
    }

    #[tokio::test]
    async fn poll_omits_interrupted_line_if_job_finished_before_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let scope = Arc::new(SessionScope::new("job-test-done"));
        let signal = Arc::new(UserMessageSignal::new());
        scope.set_extension(USER_MESSAGE_SIGNAL_KEY, signal.clone());
        let handle = scope.jobs().start("quick cmd");
        let mut ctx = ToolContext::new(dir.path());
        ctx.scope = Some(scope.clone());
        let tool = JobTool::new(30_000);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            handle.finish(true, "done");
        });
        let res = tool.execute("c1", json!({"poll": ["bg_1"]}), ctx).await.unwrap();
        assert!(!res.joined_text().contains("Job await interrupted"), "{}", res.joined_text());
        assert!(res.joined_text().contains("## Completed (1)"), "{}", res.joined_text());
    }
}

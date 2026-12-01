//! 세션의 뒤에서 도는 작업 장부(원본 `async/job-manager.ts`의 `AsyncJobManager`).
//!
//! - bash 도구가 명령 하나를 시작할 때 작업을 올리고(`bg_<가장 작은 빈 번호>`), 끝나면 상태를 적는다. `runtime.jobs.list`(`getAsyncJobSnapshot`,
//!   `agent-session.ts` 7845)가 이 장부를 읽는다: 도는 것은 `running`, 끝난 것은 시작이 늦은 것부터 `recent`.
//! - 도는 명령에 사용자 steer가 오면(`tools/steer-fold.ts`, 시작한 지 2초가 지난 뒤) 명령을 뒤로 넘긴다(fold): 도구는 "뒤에서 시작했다"는
//!   결과를 내고 명령은 계속 돈다. 호스트는 `bash_folded` 프레임을 내고, 명령이 끝나면 알림 글(`<system-notice>`)로 모델을 다시 부른다.
//! - `monitor` 도구의 작업(`start_monitor`)과 `job` 도구(조회·기다림·취소·출력 꼬리)가 같은 장부를 쓴다. 끝난 작업은 5분(`JOB_RETENTION_MS`) 남는다.
//! - 도구가 세션에 끼우는 custom 메시지(`task-notification`·`cron-fire`)는 [`Notice`]로 쌓고 호스트가 쉴 때 한 건씩 꺼내 모델을 부른다.
//!
//! 호스트 스레드와 도구 작업이 같이 쓰므로 안쪽은 `Mutex`다. 호스트는 [`JobHub::watch`]로 깨우는 통로를 받는다.

use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use serde_json::{Map, Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio_util::sync::CancellationToken;

/// 원본 `STEER_FOLD_GRACE_MS`: 시작한 지 이만큼이 지나기 전의 steer는 명령을 뒤로 넘기지 못한다.
pub const STEER_FOLD_GRACE_MS: u64 = 2000;
/// `recent`에 싣는 끝난 작업 수(원본 `getAsyncJobSnapshot`의 `recentLimit` 기본값).
pub const RECENT_LIMIT: usize = 5;
/// 끝난 작업이 장부에 남는 시간(원본 `DEFAULT_RETENTION_MS`).
pub const JOB_RETENTION_MS: u64 = 5 * 60 * 1000;
/// 끝난 monitor 작업의 묘비가 남는 시간(원본 `MONITOR_TOMBSTONE_TTL_MS`).
pub const MONITOR_TOMBSTONE_TTL_MS: u64 = 5 * 60 * 1000;
/// 도는 작업 수 상한(원본 `async.maxJobs` 기본값).
pub const MAX_RUNNING_JOBS: usize = 100;
/// 작업마다 남기는 출력 바이트(원본 `DEFAULT_JOB_OUTPUT_RETENTION_BYTES`).
pub const OUTPUT_RETENTION_BYTES: u64 = 512 * 1024;

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Running => "running",
            Status::Completed => "completed",
            Status::Failed => "failed",
            Status::Cancelled => "cancelled",
        }
    }
}

/// 원본 `AsyncJobLifecycleCleanup`: 작업이 취소·종료·밀려날 때와 묘비가 비워질 때 한 번씩 불린다.
#[derive(Clone, Default)]
pub struct Lifecycle {
    pub on_cancel: Option<Hook>,
    pub on_terminal: Option<Hook>,
    pub on_evict: Option<Hook>,
    pub on_tombstone_purge: Option<Hook>,
}

pub type Hook = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Cancel,
    Terminal,
    Evict,
}

/// 접힌 기다림이 남긴 영수증(원본 `FoldReceipt`): 끝났을 때 알림에 덧붙는다.
#[derive(Clone, Debug)]
struct Receipt {
    kind: &'static str,
    instruction: String,
    cwd_sensitive: bool,
}

/// 원본 `describeFoldReceipt`(`prompts/tools/fold-receipt.md`).
fn describe_receipt(job_id: &str, r: &Receipt) -> String {
    let cwd = if r.cwd_sensitive { "Session cwd is unchanged; any directory change made by the folded command does not apply to later commands.\n" } else { "" };
    format!("This result came from a folded {} wait (job {job_id}).\nOutput reference: {}\n{cwd}", r.kind, r.instruction).trim().to_string()
}

/// 바이트 오프셋으로 자르는 출력 조각 하나.
struct Chunk {
    start: u64,
    end: u64,
    text: String,
}

#[derive(Default)]
struct Output {
    chunks: VecDeque<Chunk>,
    start_offset: u64,
    next_offset: u64,
    retained: u64,
}

/// 원본 `sliceTextFromUtf8ByteOffset`: 오프셋에 걸친 글자는 통째로 남긴다.
fn slice_from_offset(text: &str, offset: u64) -> &str {
    if offset == 0 {
        return text;
    }
    let mut consumed = 0u64;
    for (i, c) in text.char_indices() {
        let n = c.len_utf8() as u64;
        if consumed + n > offset {
            return &text[i..];
        }
        consumed += n;
    }
    ""
}

/// 원본 `sliceTextAfterUtf8ByteOffset`: 오프셋을 넘기는 글자까지 버린다.
fn slice_after_offset(text: &str, offset: u64) -> &str {
    if offset == 0 {
        return text;
    }
    let mut consumed = 0u64;
    for (i, c) in text.char_indices() {
        consumed += c.len_utf8() as u64;
        if consumed >= offset {
            return &text[i + c.len_utf8()..];
        }
    }
    ""
}

impl Output {
    /// 원본 `appendOutput`.
    fn append(&mut self, chunk: &str) {
        let bytes = chunk.len() as u64;
        if bytes == 0 {
            return;
        }
        let kept = if bytes > OUTPUT_RETENTION_BYTES { slice_after_offset(chunk, bytes - OUTPUT_RETENTION_BYTES) } else { chunk };
        let kept_bytes = kept.len() as u64;
        let skipped = bytes - kept_bytes;
        let start = self.next_offset + skipped;
        let end = start + kept_bytes;
        self.chunks.push_back(Chunk { start, end, text: kept.to_string() });
        self.retained += kept_bytes;
        self.next_offset = end;
        if skipped > 0 {
            self.start_offset = self.start_offset.max(start);
        }
        while self.retained > OUTPUT_RETENTION_BYTES {
            let Some(dropped) = self.chunks.pop_front() else { break };
            self.retained -= dropped.end - dropped.start;
            self.start_offset = self.start_offset.max(dropped.end);
        }
    }

    /// 원본 `readOutputSince`의 본문: (글, 시작, 다음, 잘림).
    fn read_since(&self, offset: u64) -> (String, u64, u64, bool) {
        if offset >= self.next_offset {
            return (String::new(), self.start_offset, self.next_offset, false);
        }
        let truncated = offset < self.start_offset;
        let effective = if truncated { self.start_offset } else { offset };
        let mut out = String::new();
        for chunk in &self.chunks {
            if chunk.end <= effective {
                continue;
            }
            if effective > chunk.start {
                out.push_str(slice_from_offset(&chunk.text, effective - chunk.start));
            } else {
                out.push_str(&chunk.text);
            }
        }
        (out, self.start_offset, self.next_offset, truncated)
    }
}

struct Job {
    id: String,
    generation: u64,
    label: String,
    status: Status,
    start: u64,
    end: Option<u64>,
    /// bash 명령을 앞마당에서 기다리는 중인가(접을 수 있는 작업). monitor 작업은 처음부터 아니다.
    foreground: bool,
    monitor: bool,
    /// 뒤에서 도는 작업인가(`metadata.backgrounded`). 접은 작업은 늘 참이다.
    backgrounded: bool,
    /// 뒤로 넘긴 까닭(`steer`). 처음부터 뒤에서 돈 작업은 없다.
    fold_reason: Option<&'static str>,
    receipt: Option<Receipt>,
    /// 접으라는 청: 도는 명령이 듣는다.
    fold: CancellationToken,
    /// 접으라는 청의 까닭(`steer`·`sdk_control`).
    requested: &'static str,
    /// 취소하면 서는 신호: 도는 작업이 듣는다.
    abort: CancellationToken,
    result_text: Option<String>,
    error_text: Option<String>,
    output: Output,
    acknowledged: bool,
    watchers: u32,
    /// 작업이 실제로 풀려났는가(취소는 상태만 먼저 바꾼다). 풀려난 끝난 작업만 밀려난다.
    settled: bool,
    lifecycle: Option<Lifecycle>,
    fired: Vec<Phase>,
}

/// 작업 하나의 읽기용 복사본(원본 `AsyncJob`).
#[derive(Clone, Debug, PartialEq)]
pub struct JobView {
    pub id: String,
    pub generation: String,
    pub label: String,
    pub status: Status,
    pub start: u64,
    pub end: Option<u64>,
    pub monitor: bool,
    pub backgrounded: bool,
    pub fold_reason: Option<&'static str>,
    pub result_text: Option<String>,
    pub error_text: Option<String>,
    /// 이 세대의 끝남 알림이 아직 배달 줄에 있는가(원본 `getJobsSnapshot`의 `pending` 집합·`deliveryState === "pending"`).
    pub pending_delivery: bool,
}

impl JobView {
    /// 원본 `jobElapsedMs`.
    pub fn elapsed_ms(&self, now: u64) -> u64 {
        self.end.unwrap_or(now).saturating_sub(self.start)
    }
}

/// 원본 `AsyncJobOutputSlice`.
#[derive(Clone, Debug, PartialEq)]
pub struct OutputSlice {
    pub job_id: String,
    pub status: Status,
    pub text: String,
    pub start_offset: u64,
    pub next_offset: u64,
    pub truncated: bool,
}

/// 뒤로 넘긴(또는 monitor) 작업이 끝나 모델에 알릴 것.
#[derive(Clone, Debug, PartialEq)]
pub struct Completed {
    pub job_id: String,
    pub label: String,
    pub result: String,
    /// 작업이 시작해서 끝날 때까지(원본 `details.jobs[].durationMs`).
    pub duration_ms: u64,
    /// 접힌 기다림의 영수증 글(원본 `describeFoldReceipt`). 접히지 않은 작업은 없다.
    pub receipt: Option<String>,
}

impl Completed {
    pub fn new(job_id: impl Into<String>, label: impl Into<String>, result: impl Into<String>, duration_ms: u64) -> Self {
        Self { job_id: job_id.into(), label: label.into(), result: result.into(), duration_ms, receipt: None }
    }
}

/// 도구가 세션에 끼우는 custom 메시지(원본 `sendCustomMessage({customType, content, display:false, attribution:"agent", details}, {triggerTurn, deliverAs:"followUp"})`).
#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    pub custom_type: String,
    pub content: String,
    pub display: bool,
    pub details: Value,
    /// 쉴 때 이 알림으로 여는 턴이 새 프롬프트인가(원본 확장 `sendMessage`의 쉴 때 `triggerTurn`은 `#promptWithMessage`로 간다:
    /// 휘발 컨텍스트·`before_agent_start`가 붙는다). 거짓이면 큐에서 꺼낸 이어 가기로 돈다(작업 알림·cron).
    pub opens_prompt: bool,
}

/// 호스트가 쉴 때 꺼내는 다음 몫.
#[derive(Clone, Debug, PartialEq)]
pub enum Pending {
    /// 끝난 작업 알림(여럿이면 한 메시지로 묶인다).
    AsyncResults(Vec<Completed>),
    Notice(Notice),
}

/// 호스트가 프레임으로 내보낼 일.
#[derive(Clone, Debug, PartialEq)]
pub enum JobEvent {
    /// `bash_folded`: 명령 하나를 뒤로 넘겼다.
    Folded { job_id: String, reason: &'static str },
}

struct Delivery {
    order: u64,
    job_id: String,
    generation: u64,
    completed: Completed,
}

struct Tombstone {
    job_id: String,
    status: Status,
    expires_at: u64,
    purge: Option<Hook>,
}

/// `job` 도구의 기다림 하나: 접으라는 청이 오면 풀린다.
struct AwaitSlot {
    id: u64,
    start: u64,
    fold: CancellationToken,
}

#[derive(Default)]
struct Inner {
    generation_seq: u64,
    order_seq: u64,
    await_seq: u64,
    jobs: Vec<Job>,
    events: VecDeque<JobEvent>,
    deliveries: Vec<Delivery>,
    notices: Vec<(u64, Notice)>,
    tombstones: Vec<Tombstone>,
    awaits: Vec<AwaitSlot>,
}

/// 세션 하나의 작업 장부.
pub struct JobHub {
    inner: Mutex<Inner>,
    wake: Mutex<Option<UnboundedSender<()>>>,
    changed: tokio::sync::watch::Sender<u64>,
}

impl Default for JobHub {
    fn default() -> Self {
        Self { inner: Mutex::default(), wake: Mutex::default(), changed: tokio::sync::watch::channel(0).0 }
    }
}

/// 작업 하나를 쥔 손잡이. 도구가 들고 있다.
#[derive(Clone)]
pub struct JobHandle {
    hub: Arc<JobHub>,
    id: String,
    generation: u64,
    fold: CancellationToken,
    abort: CancellationToken,
}

fn take_hook(job: &mut Job, phase: Phase) -> Option<Hook> {
    if job.fired.contains(&phase) {
        return None;
    }
    job.fired.push(phase);
    let life = job.lifecycle.as_ref()?;
    match phase {
        Phase::Cancel => life.on_cancel.clone(),
        Phase::Terminal => life.on_terminal.clone(),
        Phase::Evict => life.on_evict.clone(),
    }
}

/// `Job`의 읽기용 복사본. `inner`는 배달 줄 멤버십을 재는 데만 쓴다.
fn view(inner: &Inner, job: &Job) -> JobView {
    JobView {
        id: job.id.clone(),
        generation: format!("job:{}", job.generation),
        label: job.label.clone(),
        status: job.status,
        start: job.start,
        end: job.end,
        monitor: job.monitor,
        backgrounded: job.backgrounded,
        fold_reason: job.fold_reason,
        result_text: job.result_text.clone(),
        error_text: job.error_text.clone(),
        pending_delivery: inner.deliveries.iter().any(|d| d.job_id == job.id && d.generation == job.generation),
    }
}

fn eligible(inner: &Inner, d: &Delivery) -> bool {
    inner.jobs.iter().find(|j| j.id == d.job_id && j.generation == d.generation).is_none_or(|j| !j.acknowledged && j.watchers == 0)
}

impl JobHub {
    /// 호스트가 쓸 깨우는 통로를 건다(앞에 걸린 것은 닫힌다). 이벤트나 알릴 것이 생길 때마다 신호가 온다.
    pub fn watch(&self) -> UnboundedReceiver<()> {
        let (tx, rx) = unbounded();
        *lock(&self.wake) = Some(tx);
        rx
    }

    /// 작업 상태가 바뀔 때마다 값이 오르는 통로(`job` 도구의 기다림이 듣는다).
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changed.subscribe()
    }

    fn notify(&self) {
        if let Some(tx) = lock(&self.wake).as_ref() {
            let _ = tx.unbounded_send(());
        }
    }

    fn bump(&self) {
        self.changed.send_modify(|v| *v += 1);
    }

    fn signal(&self) {
        self.bump();
        self.notify();
    }

    fn run(hooks: Vec<Hook>) {
        for hook in hooks {
            hook();
        }
    }

    /// 끝나고 보존 시간이 지난 작업을 밀어낸다(원본 `#scheduleEviction`·`#evictJob`). monitor 작업은 묘비를 남긴다.
    fn sweep(&self) {
        let now = now_ms();
        let mut hooks = Vec::new();
        {
            let mut inner = lock(&self.inner);
            inner.tombstones.retain(|t| t.expires_at > now);
            let mut at = 0;
            while at < inner.jobs.len() {
                let gone = {
                    let j = &inner.jobs[at];
                    j.status != Status::Running && j.settled && j.end.is_some_and(|e| e + JOB_RETENTION_MS <= now)
                };
                if !gone {
                    at += 1;
                    continue;
                }
                let mut job = inner.jobs.remove(at);
                hooks.extend(take_hook(&mut job, Phase::Evict));
                if job.monitor {
                    let purge = job.lifecycle.as_ref().and_then(|l| l.on_tombstone_purge.clone());
                    inner.tombstones.push(Tombstone { job_id: job.id.clone(), status: job.status, expires_at: now + MONITOR_TOMBSTONE_TTL_MS, purge });
                }
            }
        }
        Self::run(hooks);
    }

    fn push_job(self: &Arc<Self>, label: &str, monitor: bool, lifecycle: Option<Lifecycle>) -> JobHandle {
        self.sweep();
        let mut inner = lock(&self.inner);
        inner.generation_seq += 1;
        let generation = inner.generation_seq;
        // 원본 `#resolveJobId`: 쓰이지 않는 가장 작은 `bg_<n>`.
        let mut n = 1;
        let id = loop {
            let candidate = format!("bg_{n}");
            if !inner.jobs.iter().any(|j| j.id == candidate) && !inner.deliveries.iter().any(|d| d.job_id == candidate) {
                break candidate;
            }
            n += 1;
        };
        let (fold, abort) = (CancellationToken::new(), CancellationToken::new());
        inner.jobs.push(Job {
            id: id.clone(),
            generation,
            label: label.to_string(),
            status: Status::Running,
            start: now_ms(),
            end: None,
            foreground: !monitor,
            monitor,
            backgrounded: false,
            fold_reason: None,
            receipt: None,
            fold: fold.clone(),
            requested: "steer",
            abort: abort.clone(),
            result_text: None,
            error_text: None,
            output: Output::default(),
            acknowledged: false,
            watchers: 0,
            settled: false,
            lifecycle,
            fired: Vec::new(),
        });
        drop(inner);
        self.bump();
        JobHandle { hub: self.clone(), id, generation, fold, abort }
    }

    /// 도는 명령 하나를 장부에 올린다.
    pub fn start(self: &Arc<Self>, label: &str) -> JobHandle {
        self.push_job(label, false, None)
    }

    /// `monitor` 도구의 작업을 올린다(원본 `startMonitorJob`의 `register`). 도는 작업이 가득이면 오류 글을 돌려준다.
    pub fn start_monitor(self: &Arc<Self>, label: &str, lifecycle: Lifecycle) -> Result<JobHandle, &'static str> {
        if !self.has_capacity() {
            return Err("Background job limit reached. Wait for running jobs to finish or cancel one.");
        }
        Ok(self.push_job(label, true, Some(lifecycle)))
    }

    /// 새 작업을 받을 자리가 있는가(원본 `hasCapacity`).
    pub fn has_capacity(&self) -> bool {
        lock(&self.inner).jobs.iter().filter(|j| j.status == Status::Running).count() < MAX_RUNNING_JOBS
    }

    /// 사용자 steer가 왔다: 시작한 지 [`STEER_FOLD_GRACE_MS`]가 지난 앞마당 명령과 `job` 기다림을 모두 뒤로 넘기게 청한다(원본 `watchSteerForFold`).
    pub fn request_fold_for_steer(&self) {
        let now = now_ms();
        let mut inner = lock(&self.inner);
        for job in inner.jobs.iter_mut().filter(|j| j.foreground && j.status == Status::Running && j.fold_reason.is_none()) {
            if now.saturating_sub(job.start) >= STEER_FOLD_GRACE_MS {
                job.requested = "steer";
                job.fold.cancel();
            }
        }
        for slot in inner.awaits.iter().filter(|a| now.saturating_sub(a.start) >= STEER_FOLD_GRACE_MS) {
            slot.fold.cancel();
        }
    }

    /// `job` 도구의 기다림을 등록한다: 접으라는 청이 오면 풀리는 신호와 등록 번호.
    pub fn register_await(&self) -> (u64, CancellationToken) {
        let mut inner = lock(&self.inner);
        inner.await_seq += 1;
        let (id, fold) = (inner.await_seq, CancellationToken::new());
        inner.awaits.push(AwaitSlot { id, start: now_ms(), fold: fold.clone() });
        (id, fold)
    }

    pub fn unregister_await(&self, id: u64) {
        lock(&self.inner).awaits.retain(|a| a.id != id);
    }

    /// `bash.background`(원본 `requestForegroundBashBackgroundOutcome("sdk_control")`): 도는 앞마당 명령 가운데 가장 나중 것을 유예 없이 뒤로 넘기게
    /// 청하고 그 작업 id를 돌려준다. 못 하면 오류 코드: 이미 뒤로 넘긴 것만 있으면 `already_backgrounded`, 도는 명령이 없으면 `no_active_bash`.
    pub fn fold_foreground(&self, reason: &'static str) -> Result<String, &'static str> {
        let mut inner = lock(&self.inner);
        if let Some(job) = inner.jobs.iter_mut().rev().find(|j| j.foreground && j.status == Status::Running && j.fold_reason.is_none() && !j.fold.is_cancelled()) {
            job.requested = reason;
            job.fold.cancel();
            return Ok(job.id.clone());
        }
        if inner.jobs.iter().any(|j| j.status == Status::Running && j.fold_reason.is_some()) {
            return Err("already_backgrounded");
        }
        Err("no_active_bash")
    }

    /// 쌓인 이벤트를 꺼낸다.
    pub fn take_events(&self) -> Vec<JobEvent> {
        lock(&self.inner).events.drain(..).collect()
    }

    /// 끝난 뒤 아직 모델에 알리지 않은 작업들을 꺼낸다(보고 있거나 이미 받은 것은 남긴다).
    pub fn take_completed(&self) -> Vec<Completed> {
        let mut inner = lock(&self.inner);
        let all = std::mem::take(&mut inner.deliveries);
        let (take, keep): (Vec<_>, Vec<_>) = all.into_iter().partition(|d| eligible(&inner, d));
        inner.deliveries = keep;
        take.into_iter().map(|d| d.completed).collect()
    }

    /// 알릴 끝난 작업이 쌓여 있는가.
    pub fn has_completed(&self) -> bool {
        let inner = lock(&self.inner);
        inner.deliveries.iter().any(|d| eligible(&inner, d))
    }

    /// 알릴 것(끝난 작업·custom 메시지)이 쌓여 있는가.
    pub fn has_pending(&self) -> bool {
        let inner = lock(&self.inner);
        !inner.notices.is_empty() || inner.deliveries.iter().any(|d| eligible(&inner, d))
    }

    /// 다음에 모델에 알릴 몫을 꺼낸다: 먼저 쌓인 것부터. 끝난 작업은 한꺼번에 묶고 custom 메시지는 한 건씩이다.
    pub fn take_next(&self) -> Option<Pending> {
        let mut inner = lock(&self.inner);
        let first_delivery = inner.deliveries.iter().filter(|d| eligible(&inner, d)).map(|d| d.order).min();
        let first_notice = inner.notices.first().map(|(o, _)| *o);
        match (first_delivery, first_notice) {
            (None, None) => None,
            (Some(d), n) if n.is_none_or(|n| d < n) => {
                let all = std::mem::take(&mut inner.deliveries);
                let (take, keep): (Vec<_>, Vec<_>) = all.into_iter().partition(|d| eligible(&inner, d));
                inner.deliveries = keep;
                Some(Pending::AsyncResults(take.into_iter().map(|d| d.completed).collect()))
            }
            _ => Some(Pending::Notice(inner.notices.remove(0).1)),
        }
    }

    /// 이미 끝난 몫을 모델에 알리라고 올린다(다른 장부가 만든 알림).
    pub fn announce(&self, completed: Completed) {
        let mut inner = lock(&self.inner);
        inner.order_seq += 1;
        let order = inner.order_seq;
        inner.deliveries.push(Delivery { order, job_id: completed.job_id.clone(), generation: u64::MAX, completed });
        drop(inner);
        self.signal();
    }

    /// custom 메시지를 줄에 세운다.
    pub fn push_notice(&self, notice: Notice) {
        let mut inner = lock(&self.inner);
        inner.order_seq += 1;
        let order = inner.order_seq;
        inner.notices.push((order, notice));
        drop(inner);
        self.signal();
    }

    /// 아직 전해지지 않은 custom 메시지 가운데 조건에 맞는 것을 뺀다(원본 `purgeQueuedCustomMessages`). 뺀 수를 돌려준다.
    pub fn purge_notices(&self, matches: &dyn Fn(&Notice) -> bool) -> usize {
        let mut inner = lock(&self.inner);
        let before = inner.notices.len();
        inner.notices.retain(|(_, n)| !matches(n));
        before - inner.notices.len()
    }
}

impl JobHub {
    pub fn get(&self, id: &str) -> Option<JobView> {
        self.sweep();
        let inner = lock(&self.inner);
        inner.jobs.iter().find(|j| j.id == id).map(|j| view(&inner, j))
    }

    /// 장부의 모든 작업(원본 `getAllJobs`: 올린 차례).
    pub fn all_jobs(&self) -> Vec<JobView> {
        self.sweep();
        let inner = lock(&self.inner);
        inner.jobs.iter().map(|j| view(&inner, j)).collect()
    }

    pub fn running_jobs(&self) -> Vec<JobView> {
        self.sweep();
        let inner = lock(&self.inner);
        inner.jobs.iter().filter(|j| j.status == Status::Running).map(|j| view(&inner, j)).collect()
    }

    /// 접을 수 있는 앞마당 명령이 도는가(원본 `hasForegroundBashBackgroundRequestHandler` 자리: `fold_foreground`이 고르는 대상이 있는가).
    pub fn has_foldable(&self) -> bool {
        lock(&self.inner).jobs.iter().any(|j| j.foreground && j.status == Status::Running && j.fold_reason.is_none() && !j.fold.is_cancelled())
    }

    /// 원본 `readOutputSince`.
    pub fn read_output_since(&self, id: &str, offset: u64) -> Option<OutputSlice> {
        self.sweep();
        let inner = lock(&self.inner);
        let job = inner.jobs.iter().find(|j| j.id == id)?;
        let (text, start_offset, next_offset, truncated) = job.output.read_since(offset);
        Some(OutputSlice { job_id: id.to_string(), status: job.status, text, start_offset, next_offset, truncated })
    }

    /// 원본 `cancel`: 도는 작업을 취소로 바꾸고 도는 쪽에 멈추라 알린다. 도는 작업이 아니면 거짓.
    pub fn cancel(&self, id: &str) -> bool {
        self.sweep();
        let hook = {
            let mut inner = lock(&self.inner);
            let Some(job) = inner.jobs.iter_mut().find(|j| j.id == id) else { return false };
            if job.status != Status::Running {
                return false;
            }
            job.status = Status::Cancelled;
            job.end.get_or_insert_with(now_ms);
            let hook = take_hook(job, Phase::Cancel);
            job.abort.cancel();
            hook
        };
        Self::run(hook.into_iter().collect());
        self.signal();
        true
    }

    /// 도는 작업을 모두 취소한다(세션이 닫힐 때).
    pub fn cancel_all(&self) {
        for job in self.running_jobs() {
            self.cancel(&job.id);
        }
    }

    /// 원본 `watchJobs`: 보고 있는 동안 그 작업의 끝남 알림은 보류된다.
    pub fn watch_jobs(&self, ids: &[String]) {
        let mut inner = lock(&self.inner);
        for id in ids {
            if let Some(job) = inner.jobs.iter_mut().find(|j| &j.id == id) {
                job.watchers += 1;
            }
        }
    }

    pub fn unwatch_jobs(&self, ids: &[String]) {
        let mut inner = lock(&self.inner);
        for id in ids {
            if let Some(job) = inner.jobs.iter_mut().find(|j| &j.id == id) {
                job.watchers = job.watchers.saturating_sub(1);
            }
        }
        drop(inner);
        self.signal();
    }

    /// 원본 `acknowledgeDeliveries`: 도구 결과로 이미 전한 작업의 끝남 알림을 버린다.
    pub fn acknowledge(&self, ids: &[String]) {
        let mut inner = lock(&self.inner);
        for id in ids {
            if let Some(job) = inner.jobs.iter_mut().find(|j| &j.id == id) {
                job.acknowledged = true;
            }
            inner.deliveries.retain(|d| &d.job_id != id);
        }
    }

    /// 원본 `markBackgrounded`(`job` 기다림의 접힘): 도는 작업을 뒤로 넘긴 것으로 적고 `bash_folded` 이벤트를 쌓는다. 이미 접힌 작업은 그대로다.
    pub fn mark_backgrounded(&self, id: &str, reason: &'static str) -> bool {
        let mut inner = lock(&self.inner);
        let Some(job) = inner.jobs.iter_mut().find(|j| j.id == id) else { return false };
        if job.fold_reason.is_some() {
            return true;
        }
        job.backgrounded = true;
        job.fold_reason = Some(reason);
        job.receipt.get_or_insert(Receipt { kind: "job-await", instruction: format!("Use the job tool's tail operation for {id} to read this job's output."), cwd_sensitive: false });
        inner.events.push_back(JobEvent::Folded { job_id: id.to_string(), reason });
        drop(inner);
        self.signal();
        true
    }

    /// 지워진 monitor 작업의 묘비를 비운다(원본 `purgeMonitorTombstone`): 찾았는가와 그때의 상태.
    pub fn purge_monitor_tombstone(&self, id: &str) -> (bool, Option<Status>) {
        self.sweep();
        let tomb = {
            let mut inner = lock(&self.inner);
            let at = inner.tombstones.iter().position(|t| t.job_id == id);
            at.map(|at| inner.tombstones.remove(at))
        };
        match tomb {
            Some(t) => {
                if let Some(purge) = t.purge {
                    purge();
                }
                (true, Some(t.status))
            }
            None => (false, None),
        }
    }

    /// `runtime.jobs.list`의 항목(원본 `getAsyncJobSnapshot`).
    pub fn snapshot(&self) -> Value {
        self.sweep();
        let inner = lock(&self.inner);
        let describe = |job: &Job| {
            let mut v = json!({"id": job.id, "type": "bash", "status": job.status.as_str(), "label": job.label, "startTime": job.start});
            let Some(obj) = v.as_object_mut() else { return v };
            if let Some(end) = job.end {
                obj.insert("endTime".into(), json!(end));
            }
            let mut meta = Map::new();
            if job.monitor {
                meta.insert("monitor".into(), json!(true));
            }
            if job.backgrounded {
                meta.insert("backgrounded".into(), json!(true));
            }
            if let Some(reason) = job.fold_reason {
                meta.insert("foldReason".into(), json!(reason));
            }
            if !meta.is_empty() {
                obj.insert("metadata".into(), Value::Object(meta));
            }
            v
        };
        let running: Vec<Value> = inner.jobs.iter().filter(|j| j.status == Status::Running).map(describe).collect();
        let mut finished: Vec<&Job> = inner.jobs.iter().filter(|j| j.status != Status::Running).collect();
        finished.sort_by_key(|j| std::cmp::Reverse(j.start));
        let recent: Vec<Value> = finished.into_iter().take(RECENT_LIMIT).map(describe).collect();
        let pending: Vec<&str> = inner.deliveries.iter().filter(|d| eligible(&inner, d)).map(|d| d.job_id.as_str()).collect();
        json!({"running": running, "recent": recent, "delivery": {"queued": pending.len(), "delivering": false, "pendingJobIds": pending, "deadLettered": 0}})
    }
}

impl JobHandle {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn hub(&self) -> &Arc<JobHub> {
        &self.hub
    }

    /// 접으라는 청이 오면 풀리는 신호.
    pub fn fold_requested(&self) -> CancellationToken {
        self.fold.clone()
    }

    /// 취소되면 풀리는 신호(`job` 도구의 `cancel`).
    pub fn aborted(&self) -> CancellationToken {
        self.abort.clone()
    }

    fn with<R>(&self, f: impl FnOnce(&mut Job) -> R) -> Option<R> {
        let mut inner = lock(&self.hub.inner);
        inner.jobs.iter_mut().find(|j| j.id == self.id && j.generation == self.generation).map(f)
    }

    /// 접으라고 청한 까닭.
    pub fn requested_reason(&self) -> &'static str {
        self.with(|j| j.requested).unwrap_or("steer")
    }

    /// 원본 `appendOutput`: 걸러낸 출력 조각을 남긴다(`job`의 `tail`이 읽는다).
    pub fn append_output(&self, chunk: &str) {
        self.with(|j| j.output.append(chunk));
    }

    /// 원본 `markStartedInBackground`(bash `async: true`): 처음부터 뒤에서 시작한 작업이다. 앞마당 기다림이 없었으므로 접힘이 아니다
    /// (`foldReason`·영수증·`bash_folded` 이벤트 없음). 끝나면 알림 몫은 쌓인다.
    pub fn started_in_background(&self) {
        self.with(|job| {
            job.foreground = false;
            job.backgrounded = true;
        });
        self.hub.signal();
    }

    /// 명령을 뒤로 넘겼다고 장부에 적고 `bash_folded` 이벤트를 쌓는다.
    pub fn folded(&self, reason: &'static str) {
        let id = self.id.clone();
        let done = self.with(|job| {
            job.foreground = false;
            job.backgrounded = true;
            job.fold_reason = Some(reason);
            job.receipt = Some(Receipt { kind: "bash-managed", instruction: format!("Use the job tool's tail operation for {id} to read this command's output."), cwd_sensitive: true });
        });
        if done.is_some() {
            lock(&self.hub.inner).events.push_back(JobEvent::Folded { job_id: self.id.clone(), reason });
        }
        self.hub.signal();
    }

    /// 작업이 끝났다(풀려났다). 뒤로 넘긴 작업이나 monitor 작업이면 모델에 알릴 몫(`result`)을 쌓는다. 취소된 작업은 알리지 않는다.
    pub fn finish(&self, ok: bool, result: &str) {
        let hook: Option<Hook>;
        {
            let mut inner = lock(&self.hub.inner);
            let Some(at) = inner.jobs.iter().position(|j| j.id == self.id && j.generation == self.generation) else { return };
            let now = now_ms();
            let announce = {
                let job = &mut inner.jobs[at];
                let was_cancelled = job.status == Status::Cancelled;
                if !was_cancelled {
                    job.status = if ok { Status::Completed } else { Status::Failed };
                    job.end = Some(now);
                }
                if ok {
                    job.result_text = Some(result.to_string());
                } else {
                    job.error_text = Some(result.to_string());
                }
                job.settled = true;
                hook = take_hook(job, Phase::Terminal);
                let announce = !was_cancelled && (job.backgrounded || job.monitor) && !job.acknowledged;
                announce.then(|| {
                    let mut c = Completed::new(&job.id, &job.label, result, now.saturating_sub(job.start));
                    c.receipt = job.receipt.as_ref().map(|r| describe_receipt(&job.id, r));
                    (c, job.generation)
                })
            };
            if let Some((completed, generation)) = announce {
                inner.order_seq += 1;
                let order = inner.order_seq;
                inner.deliveries.push(Delivery { order, job_id: self.id.clone(), generation, completed });
            }
        }
        JobHub::run(hook.into_iter().collect());
        self.hub.signal();
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 끝난_작업은_새것부터_다섯_개까지_recent에_든다() {
        let hub = Arc::new(JobHub::default());
        let mut ids = Vec::new();
        for i in 0..7 {
            let job = hub.start(&format!("echo {i}"));
            ids.push(job.id().to_string());
            job.finish(i % 2 == 0, "x");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let running = hub.start("sleep 9");
        let snap = hub.snapshot();
        assert_eq!(snap["running"][0]["label"], "sleep 9", "도는 것은 running에 있어야 합니다");
        let recent: Vec<&str> = snap["recent"].as_array().unwrap().iter().map(|j| j["id"].as_str().unwrap()).collect();
        assert_eq!(recent, [ids[6].as_str(), ids[5].as_str(), ids[4].as_str(), ids[3].as_str(), ids[2].as_str()], "새것부터 다섯 개여야 합니다");
        assert_eq!(snap["recent"][0]["status"], "completed");
        assert_eq!(snap["recent"][1]["status"], "failed", "실패한 명령은 failed입니다");
        assert!(snap["recent"][0].get("metadata").is_none(), "접지 않은 작업에는 metadata가 없습니다");
        drop(running);
    }

    #[test]
    fn steer는_시작한_지_2초가_지난_명령만_접게_한다() {
        let hub = Arc::new(JobHub::default());
        let fresh = hub.start("sleep 9");
        hub.request_fold_for_steer();
        assert!(!fresh.fold_requested().is_cancelled(), "2초 유예 안의 steer는 접지 못합니다");
        lock(&hub.inner).jobs[0].start -= STEER_FOLD_GRACE_MS;
        hub.request_fold_for_steer();
        assert!(fresh.fold_requested().is_cancelled(), "유예가 지난 명령은 접으라는 청을 받습니다");
    }

    #[test]
    fn 접은_명령이_끝나야_알림이_쌓이고_이벤트가_나간다() {
        let hub = Arc::new(JobHub::default());
        let mut wake = hub.watch();
        let job = hub.start("sleep 9");
        job.folded("steer");
        assert_eq!(hub.take_events(), [JobEvent::Folded { job_id: "bg_1".into(), reason: "steer" }]);
        assert!(wake.try_recv().is_ok(), "접으면 호스트를 깨웁니다");
        assert!(!hub.has_completed());
        job.finish(true, "끝");
        let done = hub.take_completed();
        assert_eq!(done.iter().map(|c| (c.job_id.as_str(), c.label.as_str(), c.result.as_str())).collect::<Vec<_>>(), [("bg_1", "sleep 9", "끝")]);
        assert_eq!(hub.snapshot()["recent"][0]["metadata"], json!({"backgrounded": true, "foldReason": "steer"}));
        let plain = hub.start("true");
        plain.finish(true, "x");
        assert!(!hub.has_completed(), "접지 않은 명령의 끝은 알리지 않습니다");
    }

    #[test]
    fn 접은_작업의_알림은_원문_결과와_영수증을_따로_들고_있다() {
        let hub = Arc::new(JobHub::default());
        let job = hub.start("sleep 9");
        job.folded("steer");
        job.finish(true, "끝");
        let done = hub.take_completed();
        assert_eq!(done[0].result, "끝");
        assert_eq!(
            done[0].receipt.as_deref(),
            Some("This result came from a folded bash-managed wait (job bg_1).\nOutput reference: Use the job tool's tail operation for bg_1 to read this command's output.\nSession cwd is unchanged; any directory change made by the folded command does not apply to later commands.")
        );
    }

    #[test]
    fn 취소한_monitor는_알리지_않고_확인한_작업의_알림은_버린다() {
        let hub = Arc::new(JobHub::default());
        let cancelled = hub.start_monitor("m", Lifecycle::default()).unwrap();
        assert!(hub.cancel(cancelled.id()));
        assert!(!hub.cancel(cancelled.id()), "이미 취소한 작업은 다시 취소되지 않습니다");
        assert!(cancelled.aborted().is_cancelled());
        cancelled.finish(false, "x");
        assert!(!hub.has_pending(), "취소된 작업은 알리지 않습니다");
        let acked = hub.start_monitor("m2", Lifecycle::default()).unwrap();
        acked.finish(true, "ok");
        assert!(hub.has_pending(), "끝난 monitor 작업은 알립니다");
        hub.acknowledge(&[acked.id().to_string()]);
        assert!(!hub.has_pending(), "도구 결과로 이미 전했으면 알림을 버립니다");
    }

    #[test]
    fn 출력은_바이트_오프셋으로_이어_읽고_오래되면_앞을_버린다() {
        let hub = Arc::new(JobHub::default());
        let job = hub.start("x");
        job.append_output("가나");
        job.append_output("다");
        let all = hub.read_output_since("bg_1", 0).unwrap();
        assert_eq!((all.text.as_str(), all.next_offset, all.truncated), ("가나다", 9, false));
        let rest = hub.read_output_since("bg_1", 6).unwrap();
        assert_eq!((rest.text.as_str(), rest.start_offset), ("다", 0));
        job.append_output(&"x".repeat(OUTPUT_RETENTION_BYTES as usize));
        let stale = hub.read_output_since("bg_1", 0).unwrap();
        assert!(stale.truncated && stale.start_offset > 0, "보존 한도를 넘으면 낡은 오프셋은 잘렸다고 알린다");
    }

    #[test]
    fn 알림_줄은_올린_차례대로_나가고_조건에_맞는_것을_뺄_수_있다() {
        let hub = Arc::new(JobHub::default());
        let note = |id: &str| Notice { custom_type: "task-notification".into(), content: id.into(), display: false, details: json!({"taskId": id}), opens_prompt: false };
        hub.push_notice(note("bg_1"));
        hub.push_notice(note("bg_2"));
        assert_eq!(hub.purge_notices(&|n| n.details["taskId"] == "bg_1"), 1);
        assert!(matches!(hub.take_next(), Some(Pending::Notice(n)) if n.content == "bg_2"));
        assert!(hub.take_next().is_none());
    }

    #[test]
    fn 도는_작업이_가득이면_monitor를_올릴_수_없다() {
        let hub = Arc::new(JobHub::default());
        let _held: Vec<JobHandle> = (0..MAX_RUNNING_JOBS).map(|_| hub.start("x")).collect();
        assert!(!hub.has_capacity());
        assert_eq!(hub.start_monitor("m", Lifecycle::default()).err(), Some("Background job limit reached. Wait for running jobs to finish or cancel one."));
    }
}

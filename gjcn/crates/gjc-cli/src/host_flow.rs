//! 세션 호스트의 흐름 제어(`host.rs`의 자식 모듈): 대기열 조회·편집, 대기열 모드, 도구 중단 정책, `turn.abort_and_prompt`,
//! `turn.steer_status`, 압축(`compaction.run`·`compaction.auto.set`), 맥락 지우기·조회(`context.clear`·`context.get`),
//! 재시도 설정(`retry.auto.set`·`retry.abort`·`retry.now`).
//!
//! 원본 근거
//! - 대기열: `session/agent-session.ts` `getQueuedMessageEntries`(19117)·`removeQueuedMessageForEditing`(19138)·
//!   `moveQueuedMessageForEditing`(19202), 제어 처리 `modes/runtime-init.ts` 343–430. 항목 id는 `steer:<순번>`·`followUp:<순번>`이고
//!   순번은 두 줄이 공유하는 카운터(1부터)다. 쉴 때 받은 `turn.steer`·`turn.follow_up`도 순번을 쓴다(실측).
//!   기본 모드는 둘 다 `one-at-a-time`이다(`settings-schema.ts`).
//! - 줄에서 뺀 항목에 기록(`turn.prompt`·`turn.follow_up`)이 있으면 그 기록은 `agent_failed{error.code:"cancelled"}`+`agent_end`
//!   (outcome `failed`, `providerCode:"cancelled"`)로 끝난다(실측). `update`는 항목을 빼고 새 글을 기록 없이 줄 끝에 다시 세운다.
//! - `turn.abort_and_prompt`(`sdk/host/session-runtime.ts` 4915): 요청자가 도는 실행의 주인이면 실행을 멈추고 새 프롬프트를 연다.
//!   아니면 새 글을 steer로 물려 `{…, aborted:false, queuedAs:"steer"}`로 답한다. `idempotencyKey`가 있으면 steer의 `clientRef`는
//!   `abort-and-prompt:`+sha256(키)이고, 같은 키의 재시도는 앞의 steer 결과를 돌려준다.
//! - `turn.steer_status`(`query/handlers.ts` `#steerStatus`, `bus/kind-aware-reconciliation.ts` `lookupSteer`).
//! - `context.get`: `{usage, systemPrompt, isStreaming, steeringQueueDepth, followupQueueDepth}`(`session-runtime.ts` 2606).
//!
//! 이 호스트와 다른 점: 모드(`queue.*_mode`, 재시도·압축 자동 여부)는 설정 파일에 적지 않고 메모리에만 둔다.
//! 자동 재시도 상태기계(`auto_retry_*`)는 없어 `retry.now`는 늘 `retry_not_pending`이다.

use super::*;

/// 줄에 선 항목 하나. `seq == 0`은 목록에 보이지 않는 숨은 항목(계획 모드 컨텍스트)이다.
pub(crate) struct QueueItem {
    pub seq: u64,
    pub text: String,
    pub message: Message,
    pub record: Option<usize>,
    /// 기록의 주인 연결(쉴 때 줄에 세운 follow-up이 다음 실행에 붙을 때 쓴다).
    pub conn: String,
    /// 모드가 `all`이어도 이 항목은 혼자 나간다(원본 `forceOneAtATime`: 대화형 입력창 제출은 늘 이 표지를 단다).
    pub sequential: bool,
}

/// 도는 실행에 넣은 프롬프트의 줄. 에이전트 루프의 steering·follow-up 함수와 같이 쓴다.
#[derive(Default)]
pub(crate) struct SteerBox {
    pub queue: VecDeque<QueueItem>,
    pub follow: VecDeque<QueueItem>,
    seq: u64,
    /// `queue.steering_mode.set all`: 꺼낼 때 한꺼번에 비운다(기본은 한 번에 하나).
    steering_all: bool,
    follow_up_all: bool,
    /// 대화형 Esc가 steer를 남기고 조용히 끊었다(steer-on-interrupt): 호스트가 멈춘 실행을 마무리해도 기록 없는 로컬 항목은 줄에 남겨
    /// 화면이 이어받게 한다(원본: `abort({cause:"user_interrupt"})`가 줄의 steering을 버리지 않고 이어 간다). 다음 실행이 시작되면 끈다.
    pub keep_local_on_cancel: bool,
    /// 줄에서 steer 하나를 프롬프트로 꺼내 이어 가는 실행의 첫 steering 조회는 비워 돌려준다(원본 `continue()`의 `skipInitialSteeringPoll`:
    /// 다음 steer는 그 차례가 끝난 뒤에 나간다). 실행이 끝나면 끈다.
    pub skip_initial_steering_poll: bool,
    /// steer가 서면 도는 명령을 뒤로 넘기게 청하는 작업 장부(원본 `watchSteerForFold`).
    pub jobs: Option<Arc<gjc_core::jobs::JobHub>>,
}

impl SteerBox {
    /// 다음 순번(두 줄이 공유한다). 쉴 때 받은 steer·follow-up은 줄에 서지 않아도 순번을 쓴다.
    pub fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    pub fn push_steer(&mut self, message: Message, record: Option<usize>) {
        let (seq, text) = (self.next_seq(), message_text(&message));
        self.queue.push_back(QueueItem { seq, text, message, record, conn: String::new(), sequential: false });
        if let Some(jobs) = &self.jobs {
            jobs.request_fold_for_steer();
        }
    }

    /// 대화형 입력창이 steer로 세운다: 모드가 `all`이어도 혼자 나간다.
    pub fn push_steer_sequential(&mut self, message: Message) {
        self.push_steer(message, None);
        if let Some(item) = self.queue.back_mut() {
            item.sequential = true;
        }
    }

    /// 대화형 입력창이 follow-up으로 세운다: 모드가 `all`이어도 혼자 나간다.
    pub fn push_follow_sequential(&mut self, message: Message) {
        self.push_follow(message, None);
        if let Some(item) = self.follow.back_mut() {
            item.sequential = true;
        }
    }

    /// 대화형 시작 때 설정(`steeringMode`·`followUpMode`)의 모드를 적용한다(원본 `sdk/session.ts` 5548).
    pub fn set_modes(&mut self, steering_all: bool, follow_up_all: bool) {
        self.steering_all = steering_all;
        self.follow_up_all = follow_up_all;
    }

    pub fn push_follow(&mut self, message: Message, record: Option<usize>) {
        self.push_follow_from("", message, record);
    }

    pub fn push_follow_from(&mut self, conn: &str, message: Message, record: Option<usize>) {
        let (seq, text) = (self.next_seq(), message_text(&message));
        self.follow.push_back(QueueItem { seq, text, message, record, conn: conn.to_string(), sequential: false });
    }

    /// 목록에 보이지 않는 steer(계획 모드 컨텍스트).
    pub fn push_hidden(&mut self, message: Message) {
        self.queue.push_back(QueueItem { seq: 0, text: String::new(), message, record: None, conn: String::new(), sequential: false });
    }

    /// 루프가 꺼내 가는 steering 메시지들: 모드가 `all`이면 전부, 아니면 맨 앞 하나.
    pub fn take_steering(&mut self) -> Vec<Message> {
        if std::mem::take(&mut self.skip_initial_steering_poll) {
            return Vec::new();
        }
        take(&mut self.queue, self.steering_all)
    }

    /// 루프가 바로 다음에 꺼내는 항목을 뺀, 줄에 남을 steering 항목의 기록 번호들.
    pub fn later_steering_records(&self) -> Vec<usize> {
        let count = batch_len(&self.queue, self.steering_all);
        self.queue.iter().skip(count).filter_map(|i| i.record).collect()
    }

    pub fn take_follow(&mut self) -> Vec<Message> {
        take(&mut self.follow, self.follow_up_all)
    }

    /// `take_follow`와 같되, 꺼낸 것 가운데 기록(`turn.follow_up`)이 달린 것이 있는지도 돌려준다.
    pub fn take_follow_owned(&mut self) -> (Vec<Message>, bool) {
        let count = batch_len(&self.follow, self.follow_up_all);
        let owned = self.follow.iter().take(count).any(|i| i.record.is_some());
        (self.take_follow(), owned)
    }

    /// 목록에 보이는 두 줄의 글(숨은 항목 제외): 대화형 TUI의 대기 칩이 쓴다(원본 `getQueuedMessages`의 `steering`·`followUp`).
    pub fn visible_texts(&self) -> (Vec<String>, Vec<String>) {
        let texts = |q: &VecDeque<QueueItem>| q.iter().filter(|i| i.seq != 0).map(|i| i.text.clone()).collect();
        (texts(&self.queue), texts(&self.follow))
    }

    /// 보이는 두 줄의 길이(칩이 바뀌었는지 보는 서명).
    pub fn visible_lens(&self) -> (usize, usize) {
        (self.queue.iter().filter(|i| i.seq != 0).count(), self.follow.len())
    }

    /// 보이는 steer가 하나라도 서 있는가(Esc가 조용히 끊고 이어받을지 정한다).
    pub fn has_visible_steer(&self) -> bool {
        self.queue.iter().any(|i| i.seq != 0)
    }

    /// 보이는 맨 앞 글 하나를 꺼낸다(steer 먼저, 그다음 follow-up; 숨은 항목은 그대로 둔다): 중단 뒤 입력을 이어받을 때 쓴다.
    pub fn pop_next_text(&mut self) -> Option<String> {
        if let Some(at) = self.queue.iter().position(|i| i.seq != 0) {
            return self.queue.remove(at).map(|i| i.text);
        }
        self.follow.pop_front().map(|i| i.text)
    }

    /// 두 줄을 모두 비우고 글을 steer, follow-up 차례로 돌려준다(원본 `restoreQueuedMessagesToEditor`).
    pub fn drain_texts(&mut self) -> Vec<String> {
        let steer = self.queue.drain(..).filter(|i| i.seq != 0).map(|i| i.text);
        let follow = self.follow.drain(..).map(|i| i.text);
        steer.chain(follow).collect()
    }

    /// 두 줄의 모드 이름(`config.list/get`의 `steeringMode`·`followUpMode`).
    pub fn modes(&self) -> (&'static str, &'static str) {
        let name = |all: bool| if all { "all" } else { "one-at-a-time" };
        (name(self.steering_all), name(self.follow_up_all))
    }

    /// 목록 항목 id로 줄에서 뺀다(원본 `removeQueuedMessageForEditing`): 모드가 가리키는 줄에서 먼저 찾고 없으면 다른 줄에서 찾는다.
    pub fn remove_by_id(&mut self, id: &str) -> Option<QueueItem> {
        let mut parts = id.split(':');
        let (mode, seq) = (parts.next()?, parts.next()?);
        if mode != "steer" && mode != "followUp" {
            return None;
        }
        let seq = js_integer(seq)?;
        let from = |q: &mut VecDeque<QueueItem>| q.iter().position(|i| i.seq == seq).and_then(|p| q.remove(p));
        if mode == "steer" { from(&mut self.queue).or_else(|| from(&mut self.follow)) } else { from(&mut self.follow).or_else(|| from(&mut self.queue)) }
    }

    /// 목록 항목 id의 항목을 같은 줄 안에서 이웃과 바꾼다(`up`이면 앞으로, 원본 `moveQueuedMessageForEditing`). 끝이거나 못 찾으면 거짓.
    pub fn move_by_id(&mut self, id: &str, up: bool) -> bool {
        let mut parts = id.split(':');
        let (Some(mode), Some(seq)) = (parts.next(), parts.next()) else { return false };
        if mode != "steer" && mode != "followUp" {
            return false;
        }
        let Some(seq) = js_integer(seq) else { return false };
        let queue = if mode == "steer" { &mut self.queue } else { &mut self.follow };
        // 목록에 보이는 항목끼리만 이웃이다: 숨은 항목은 건너뛴다.
        let visible: Vec<usize> = queue.iter().enumerate().filter(|(_, i)| i.seq != 0).map(|(p, _)| p).collect();
        let Some(at) = visible.iter().position(|&p| queue[p].seq == seq) else { return false };
        let to = if up { at.checked_sub(1) } else { Some(at + 1) };
        let Some(to) = to.filter(|t| *t < visible.len()) else { return false };
        queue.swap(visible[at], visible[to]);
        true
    }

    /// 목록 항목(id·글·라벨): steer 먼저, 그다음 follow-up(원본 `getQueuedMessageEntries`). 대화형 선택기가 쓴다.
    pub fn edit_entries(&self) -> Vec<(String, String, &'static str)> {
        let steer = self.queue.iter().filter(|i| i.seq != 0).map(|i| (format!("steer:{}", i.seq), i.text.clone(), "Steer"));
        let follow = self.follow.iter().map(|i| (format!("followUp:{}", i.seq), i.text.clone(), "Queued"));
        steer.chain(follow).collect()
    }

    /// 줄의 목록 항목(원본 `getQueuedMessageEntries`): steer 먼저, 그다음 follow-up.
    fn entries(&self) -> Vec<Value> {
        let steer = self.queue.iter().filter(|i| i.seq != 0).map(|i| json!({"id": format!("steer:{}", i.seq), "text": i.text, "mode": "steer", "label": "Steer"}));
        let follow = self.follow.iter().map(|i| json!({"id": format!("followUp:{}", i.seq), "text": i.text, "mode": "followUp", "label": "Queued"}));
        steer.chain(follow).collect()
    }
}

/// 한 번에 꺼내는 항목 수(원본 `agent.ts` `#dequeueSteeringMessages`·`#dequeueFollowUp`): 모드가 `all`이 아니거나 맨 앞이 혼자 나가는
/// 항목이면 하나, 아니면 혼자 나가는 항목 앞까지 전부.
fn batch_len(queue: &VecDeque<QueueItem>, all: bool) -> usize {
    match queue.front() {
        None => 0,
        Some(first) if !all || first.sequential => 1,
        Some(_) => queue.iter().position(|i| i.sequential).unwrap_or(queue.len()),
    }
}

fn take(queue: &mut VecDeque<QueueItem>, all: bool) -> Vec<Message> {
    let count = batch_len(queue, all);
    queue.drain(..count).map(|i| i.message).collect()
}

/// 사용자 메시지의 글(원본 `#getUserMessageText`).
fn message_text(message: &Message) -> String {
    match message {
        Message::User(u) => match &u.content {
            UserContent::Text(t) => t.clone(),
            UserContent::Blocks(blocks) => blocks.iter().filter_map(|b| if let UserContentBlock::Text(t) = b { Some(t.text.as_str()) } else { None }).collect::<Vec<_>>().join(""),
        },
        _ => String::new(),
    }
}

/// 원본 `Number(text)`가 정수일 때의 값: 빈 글은 0, 앞뒤 공백은 무시한다.
fn js_integer(text: &str) -> Option<u64> {
    let t = text.trim();
    if t.is_empty() {
        return Some(0);
    }
    let n: f64 = t.parse().ok()?;
    (n.fract() == 0.0 && (0.0..9_007_199_254_740_992.0).contains(&n)).then_some(n as u64)
}

/// 쉴 때 실행기에 시킬 일.
pub(super) enum Job {
    Compact { conn: String, id: String },
    Clear { conn: String, id: String },
}

/// 늦춰 보내는 응답 하나: 연결 송신구와 아직 안 나간 응답 글.
pub(super) type LateSteer = (UnboundedSender<String>, Arc<Mutex<Option<String>>>);

/// 흐름 제어 상태.
pub(super) struct Flow {
    pub jobs: VecDeque<Job>,
    /// 도구 중단 정책을 실행 루프에 알리는 칸(`finish_tools`면 참).
    pub finish_tools: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub retry_enabled: bool,
    /// 쉴 때 줄에 세운 steer·follow-up이 바로 실행을 여는가: 이력의 마지막이 assistant 메시지일 때만 연다(원본
    /// `#canAutoContinueForSteer`). 한 번도 돌지 않은 세션에서는 다음 프롬프트까지 follow-up 줄에서 기다린다.
    pub ready: bool,
    /// 이력 끝이 `retry.last`로 다시 돌릴 수 있는 꼬리인가(`Runtime::retry_target`). 실행 사이에 갱신한다.
    pub retryable: bool,
    /// `retry.last`를 받아들였다: 실행기가 쉴 때 실패한 응답을 빼고 다시 돈다.
    pub retry: bool,
    /// 마지막으로 계산한 `context.get`의 `usage`와 시스템 프롬프트. 실행 사이에 갱신한다.
    pub usage: Value,
    pub system_prompt: Vec<String>,
    /// `btw.ask`가 모델에 보낼 때 쓰는 것(실행기가 쉴 때 맞춘다)과, 한 번에 한 질문만 받는 칸.
    /// 뒤에서 도는 작업 장부(세션 범위와 같은 것).
    pub hub: Arc<gjc_core::jobs::JobHub>,
    pub btw: Option<super::btw::BtwSeam>,
    pub btw_busy: Arc<std::sync::atomic::AtomicBool>,
    /// 늦춰 보내는 steer 접수 응답(연결 송신구, 아직 안 나간 응답). 그 사이 `bash_folded`가 나가면 그 바로 뒤에 먼저 나간다.
    pub late_steer: Vec<LateSteer>,
}

impl Flow {
    pub fn new(finish_tools: Option<Arc<std::sync::atomic::AtomicBool>>) -> Self {
        Flow { jobs: VecDeque::new(), finish_tools, retry_enabled: true, ready: false, retryable: false, retry: false, usage: Value::Null, system_prompt: Vec::new(), hub: Arc::default(), btw: None, btw_busy: Arc::default(), late_steer: Vec::new() }
    }
}

impl Default for Flow {
    fn default() -> Self {
        Flow::new(None)
    }
}

/// 이 모듈이 맡는 제어.
pub(super) const CONTROLS: &[&str] = &[
    "turn.abort_and_prompt", "queue.message.remove", "queue.message.move", "queue.message.update", "queue.steering_mode.set", "queue.follow_up_mode.set",
    "queue.tool_interrupt_policy.set", "compaction.run", "compaction.auto.set", "context.clear", "retry.auto.set", "retry.abort", "retry.now", "btw.ask", "bash.background",
];

fn unavailable(id: &str, operation: &str) -> Value {
    control_err(id, "unavailable", &format!("{operation} is unavailable without an installed session seam."))
}

impl State {
    /// 흐름 제어 하나를 처리한다.
    pub(super) fn flow_control(&mut self, conn: &str, id: &str, operation: &str, frame: &Map<String, Value>) {
        let input = frame.get("input").and_then(Value::as_object);
        let on = || input.and_then(|i| i.get("on")).and_then(Value::as_bool) == Some(true);
        match operation {
            "turn.abort_and_prompt" => self.abort_and_prompt(conn, id, frame),
            "btw.ask" => self.btw_ask(conn, id, frame),
            "bash.background" => match self.flow.hub.fold_foreground("sdk_control") {
                // 원본 `runtime-init.ts` 369: `{backgrounded:true, jobId}`. 못 하면 `fold-coordinator.ts` `bashBackgroundControlError`의 코드와 문구.
                Ok(job_id) => self.send(conn, &control_ok(id, json!({"backgrounded": true, "jobId": job_id}))),
                Err("already_backgrounded") => self.send(conn, &control_err(id, "already_backgrounded", "The active bash command has already been moved to a background job.")),
                Err(code) => self.send(conn, &control_err(id, code, "No foreground bash command is running.")),
            },
            "queue.steering_mode.set" | "queue.follow_up_mode.set" => {
                let mode = input.and_then(|i| i.get("mode")).and_then(Value::as_str);
                match mode {
                    Some(m @ ("all" | "one-at-a-time")) => {
                        let mut steer = lock(&self.steer);
                        if operation == "queue.steering_mode.set" {
                            steer.steering_all = m == "all";
                        } else {
                            steer.follow_up_all = m == "all";
                        }
                        drop(steer);
                        self.send(conn, &control_ok(id, json!({"changed": true})));
                    }
                    _ => self.send(conn, &unavailable(id, operation)),
                }
            }
            "queue.tool_interrupt_policy.set" => {
                // 원본은 이 실패에 `queue.tool_interrupt_mode.set`이라고 적는다(`session-runtime.ts` 5034, 종류 이름을 그대로 쓴다).
                match input.and_then(|i| i.get("mode")).and_then(Value::as_str) {
                    Some(m @ ("abort_tools" | "finish_tools")) => {
                        if let Some(flag) = &self.flow.finish_tools {
                            flag.store(m == "finish_tools", std::sync::atomic::Ordering::Relaxed);
                        }
                        self.send(conn, &control_ok(id, json!({"changed": true})));
                    }
                    _ => self.send(conn, &unavailable(id, "queue.tool_interrupt_mode.set")),
                }
            }
            "queue.message.remove" => {
                let target = js_string(input.and_then(|i| i.get("id")));
                match self.remove_queued(&target) {
                    Some((text, record)) => {
                        self.send(conn, &control_ok(id, json!({"removed": text})));
                        self.cancel_record(record);
                    }
                    None => self.send(conn, &control_err(id, "resource_gone", "Queued message was not found.")),
                }
            }
            "queue.message.move" => {
                let target = js_string(input.and_then(|i| i.get("id")));
                let up = input.is_some_and(|i| i.get("before").is_some_and(|v| !v.is_null()));
                if self.move_queued(&target, up) {
                    self.send(conn, &control_ok(id, json!({"moved": true})));
                } else {
                    self.send(conn, &control_err(id, "invalid_position", "Queue position is invalid."));
                }
            }
            "queue.message.update" => {
                let target = js_string(input.and_then(|i| i.get("id")));
                let old = self.remove_queued(&target);
                let text = input.and_then(|i| i.get("patch")).and_then(|p| p.get("text")).and_then(Value::as_str).map(str::to_string);
                let (Some((_, record)), Some(text)) = (old, text) else {
                    return self.send(conn, &control_err(id, "invalid_message", "Queued message update is invalid."));
                };
                let message = user_message(text, Vec::new());
                let steer = target.starts_with("steer:");
                if self.active.is_some() {
                    if steer {
                        lock(&self.steer).push_steer(message, None);
                    } else {
                        lock(&self.steer).push_follow(message, None);
                    }
                } else {
                    self.queue.push_back(Pending { conn: conn.to_string(), request_id: String::new(), message, record: None, responded: true, volatile: false });
                }
                self.send(conn, &control_ok(id, json!({"updated": true})));
                self.cancel_record(record);
            }
            "compaction.auto.set" => {
                self.runtime_ops.push(RuntimeOp::AutoCompaction(on()));
                self.send(conn, &control_ok(id, json!({"changed": true})));
            }
            "retry.auto.set" => {
                // 원본 `setAutoRetryEnabled`: 세션 설정 덮개(메모리)로 판정 시점에 읽는다.
                self.flow.retry_enabled = on();
                self.runtime_ops.push(RuntimeOp::AutoRetry(self.flow.retry_enabled));
                self.send(conn, &control_ok(id, json!({"changed": true})));
            }
            // 원본 `abortRetry()`: 대기 중이 아니어도 `{aborted:true}`로 답한다(실측).
            "retry.abort" => {
                if let Some(active) = &self.active {
                    active.retry_gate.abort_retry();
                }
                self.send(conn, &control_ok(id, json!({"aborted": true})));
            }
            "retry.now" => {
                // 원본 `retryNow()`: 백오프 대기가 없으면 아무것도 하지 않는다.
                // 원본 `runtime-init.ts` `retry.now`: 백오프 대기가 없으면 `retry_not_pending`, 있으면 `{retried:true, immediate:true}`.
                let pending = self.active.as_ref().is_some_and(|a| a.retry_gate.is_pending());
                if pending && let Some(active) = &self.active {
                    active.retry_gate.retry_now();
                    self.send(conn, &control_ok(id, json!({"retried": true, "immediate": true})));
                } else {
                    self.send(conn, &control_err(id, "retry_not_pending", "No retry backoff is pending."));
                }
            }
            "compaction.run" | "context.clear" => {
                if operation == "context.clear" && frame.get("confirm").and_then(Value::as_bool) != Some(true) {
                    return self.send(conn, &control_err(id, "invalid_input", "confirm: true is required for this destructive operation."));
                }
                let (conn, id) = (conn.to_string(), id.to_string());
                self.flow.jobs.push_back(if operation == "compaction.run" { Job::Compact { conn, id } } else { Job::Clear { conn, id } });
                // 도는 실행은 멈추고 그 뒤에 한다(원본 `compact()`·`clearContext()`는 먼저 `abort()`한다).
                if let Some(active) = &self.active {
                    active.cancel.cancel();
                }
            }
            other => self.send(conn, &control_err(id, "unknown_operation", &format!("Unknown control operation: {other}."))),
        }
    }

    /// 줄에서 id의 항목을 빼 (글, 기록)을 돌려준다. 못 찾으면 다른 줄에서도 찾는다(원본 `removeQueuedMessageForEditing`).
    /// 기록은 호출자가 응답을 보낸 뒤 `cancel_record`로 끝낸다(실측: 응답이 `agent_failed`보다 앞선다).
    fn remove_queued(&mut self, target: &str) -> Option<(String, Option<usize>)> {
        let item = lock(&self.steer).remove_by_id(target)?;
        if let (Some(record), Some(active)) = (item.record, &mut self.active) {
            active.waiting.retain(|(_, r)| *r != record);
            active.follow_waiting.retain(|(_, r)| *r != record);
        }
        Some((item.text, item.record))
    }

    /// 줄에서 빠진 항목의 기록을 `cancelled` 실패로 끝낸다(`agent_failed`+`agent_end`).
    fn cancel_record(&mut self, record: Option<usize>) {
        let Some(record) = record else { return };
        self.publish_end(HeldEnd { ownerless: false, quiet: false, ending: vec![(record, None)], failure: Some(("cancelled".into(), None)), cancelled: false, preflight_cancelled: false, remote_cancel: false, has_activity: false, abort_waiters: Vec::new() });
    }

    /// 같은 줄 안에서 이웃과 자리를 바꾼다(`up`이면 앞으로). 끝이거나 못 찾으면 거짓.
    fn move_queued(&mut self, target: &str, up: bool) -> bool {
        lock(&self.steer).move_by_id(target, up)
    }

    /// `turn.abort_and_prompt`.
    fn abort_and_prompt(&mut self, conn: &str, id: &str, frame: &Map<String, Value>) {
        let input = frame.get("input").and_then(Value::as_object);
        let text = input.and_then(|i| i.get("text")).and_then(Value::as_str);
        if let Some((code, message)) = host_image::validate_prompt(text, None, None) {
            return self.send(conn, &control_err(id, code, &message));
        }
        let text = text.unwrap_or("");
        let steer_ref = frame.get("idempotencyKey").and_then(Value::as_str).map(|key| {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(key.as_bytes());
            format!("{ABORT_AND_PROMPT_PREFIX}{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>())
        });
        // 이미 steer로 물러난 요청의 재시도는 앞 결과를 돌려준다.
        if let Some(prior) = steer_ref.as_ref().and_then(|r| self.steer_results.get(r)) {
            let mut result = object(prior.clone());
            result.insert("aborted".into(), json!(false));
            result.insert("queuedAs".into(), json!("steer"));
            return self.send(conn, &control_ok(id, Value::Object(result)));
        }
        if self.active.is_some() && !self.owns_active(conn) {
            let mut result = object(json!({"accepted": true, "commandId": uuid::Uuid::new_v4().to_string(), "turnId": uuid::Uuid::new_v4().to_string()}));
            if let Some(r) = &steer_ref {
                result.insert("clientRef".into(), json!(r));
                result.insert("status".into(), json!("accepted"));
                result.insert("acceptedAt".into(), json!(now_ms()));
                self.steer_results.insert(r.clone(), Value::Object(result.clone()));
            }
            result.insert("aborted".into(), json!(false));
            result.insert("queuedAs".into(), json!("steer"));
            lock(&self.steer).push_steer(user_message(text.to_string(), Vec::new()), None);
            // 도는 실행에 끼워 넣는 steer처럼 접수를 기록하느라 응답이 늦다(실측: `bash_folded`가 응답보다 먼저 나간다).
            return self.send_late_steer(conn, &control_ok(id, Value::Object(result)));
        }
        // 주인이거나 쉬는 중: 도는 실행을 멈추고 새 프롬프트를 연다. 응답은 새 실행이 시작될 때 나간다(실측: `agent_end` → `turn_start` → 응답).
        if let Some(active) = &mut self.active {
            active.client_cancel = true;
            active.cancel.cancel();
        }
        let record = self.new_record(None);
        let message = user_message(text.to_string(), Vec::new());
        self.queue.push_back(Pending { conn: conn.to_string(), request_id: id.to_string(), message, record: Some(record), responded: false, volatile: true });
    }

    /// 요청 연결이 도는 실행의 주인인가(원본 `requesterOwnsReplaceableWork`). 기록 없는 실행(호스트가 연 실행)은 누구의 것도 아니다.
    pub(super) fn owns_active(&self, conn: &str) -> bool {
        let Some(active) = &self.active else { return false };
        active.record.is_some()
            && (active.conn == conn || active.attached.iter().chain(&active.waiting).chain(&active.follow_waiting).any(|(c, _)| c == conn))
    }

    /// `queue.messages.list`의 항목.
    pub(super) fn queue_items(&self) -> Value {
        Value::Array(lock(&self.steer).entries())
    }

    /// `context.get`의 항목.
    pub(super) fn context_item(&self) -> Value {
        let steer = lock(&self.steer);
        json!({
            "usage": self.flow.usage,
            "systemPrompt": self.flow.system_prompt,
            "isStreaming": self.active.is_some(),
            "steeringQueueDepth": steer.queue.len(),
            "followupQueueDepth": steer.follow.len(),
        })
    }

    /// `turn.steer_status`(원본 `#steerStatus`).
    pub(super) fn steer_status(&self, id: &str, frame: &Map<String, Value>) -> Value {
        if frame.get("cursor").is_some_and(|c| !c.is_null() && c.as_str() != Some("")) {
            return query_err(id, "invalid_request", "turn.steer_status does not support cursors.");
        }
        let empty = Map::new();
        let input = frame.get("input").and_then(Value::as_object).unwrap_or(&empty);
        if let Some(key) = input.keys().find(|k| !matches!(k.as_str(), "commandId" | "turnId" | "clientRef")) {
            return query_err(id, "invalid_request", &format!("turn.steer_status does not accept selector field \"{key}\"."));
        }
        let non_empty = |k: &str| input.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
        let (command, turn) = (non_empty("commandId"), non_empty("turnId"));
        let raw_ref = input.get("clientRef").and_then(Value::as_str);
        let client_ref = raw_ref.map(str::trim).filter(|r| !r.is_empty());
        if raw_ref.is_some() && client_ref.is_none_or(|r| r.encode_utf16().count() > CLIENT_REF_MAX) {
            return query_err(id, "invalid_request", "clientRef must be a non-empty string of at most 128 characters.");
        }
        if command.is_some() != turn.is_some() {
            return query_err(id, "invalid_request", "commandId and turnId must be provided together.");
        }
        if command.is_some() && client_ref.is_some() {
            return query_err(id, "invalid_request", "Provide exactly one selector: a commandId/turnId pair or a clientRef.");
        }
        if command.is_none() && client_ref.is_none() {
            return query_err(id, "invalid_request", "turn.steer_status requires a commandId/turnId pair or a clientRef.");
        }
        let found = match (client_ref, command, turn) {
            (Some(r), _, _) => self.steer_results.get(r),
            (None, Some(c), Some(t)) => self.steer_results.values().find(|v| v.get("commandId").and_then(Value::as_str) == Some(c) && v.get("turnId").and_then(Value::as_str) == Some(t)),
            _ => None,
        };
        let result = match found {
            Some(v) => {
                let mut r = object(v.clone());
                r.remove("accepted");
                Value::Object(r)
            }
            None => json!({"status": "unknown"}),
        };
        json!({"type": "query_response", "id": id, "ok": true, "result": result})
    }
}

/// 실행이 끝났거나 일이 끝날 때 `context.get`의 값을 새로 고친다.
pub(super) fn refresh_context(rt: &Runtime, st: &mut State) {
    st.flow.ready = rt.can_auto_continue();
    st.flow.retryable = rt.retry_target();
    st.flow.usage = rt.context_usage().unwrap_or(Value::Null);
    st.flow.system_prompt = rt.system_prompt().to_vec();
    refresh_btw(rt, st);
}

/// 장부가 쌓은 이벤트를 프레임으로 낸다(`bash_folded`: 명령 하나를 뒤로 넘겼다. 원본 `session-runtime.ts` 8091).
impl State {
    pub(super) fn pump_jobs(&mut self) {
        let mut folded = false;
        for event in self.flow.hub.take_events() {
            let gjc_core::jobs::JobEvent::Folded { job_id, reason } = event;
            let generation = format!("job:{}", job_id.trim_start_matches("bg_"));
            let payload = json!({"type": "bash_folded", "sessionId": self.session_id, "jobId": job_id, "generation": generation, "reason": reason});
            self.publish(object(json!({"kind": "bash_folded", "payload": payload})));
            folded = true;
        }
        // 원본은 접수를 기록하는 몇 틱 안에 접힘이 끝나 응답이 `bash_folded` 바로 뒤, 다음 턴 경계 앞에 간다(실측 `flow-orig.txt`). 시계 대신 이 순서로 맞춘다.
        if folded {
            for (tx, cell) in self.flow.late_steer.drain(..) {
                if let Some(text) = cell.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
                    let _ = tx.send(text);
                }
            }
        } else {
            self.flow.late_steer.retain(|(_, cell)| cell.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some());
        }
    }

    /// steer 접수 응답: 8ms 뒤에 나가되, 그 전에 `bash_folded`가 나가면 그 바로 뒤에 먼저 나간다(`pump_jobs`). 런타임 밖(시험)에서는 바로 보낸다.
    pub(super) fn send_late_steer(&mut self, conn: &str, frame: &Value) {
        match (self.conns.get(conn), tokio::runtime::Handle::try_current()) {
            (Some(c), Ok(handle)) => {
                let cell = Arc::new(Mutex::new(Some(frame.to_string())));
                self.flow.late_steer.push((c.tx.clone(), cell.clone()));
                let tx = c.tx.clone();
                handle.spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(8)).await;
                    if let Some(text) = cell.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
                        let _ = tx.send(text);
                    }
                });
            }
            _ => self.send(conn, frame),
        }
    }
}

pub(super) use crate::notices::pending_message;

/// 곁질문이 쓸 모델·옵션·시스템 프롬프트를 지금 실행기 설정에 맞춘다.
pub(super) fn refresh_btw(rt: &Runtime, st: &mut State) {
    st.flow.btw = Some(super::btw::BtwSeam { model: rt.cfg.model.clone(), options: rt.cfg.options.clone(), system_prompt: rt.cfg.system_prompt.clone(), stream_fn: rt.cfg.stream_fn.clone() });
}

/// 실행이 열릴 때 줄에 이미 서 있던 기록 있는 항목(쉴 때 올린 follow-up)을 그 실행에 붙인다.
pub(super) fn seed_waiting(st: &mut State) {
    let (steer, follow): (Vec<_>, Vec<_>) = {
        let b = lock(&st.steer);
        let pick = |q: &VecDeque<QueueItem>| q.iter().filter_map(|i| i.record.map(|r| (i.conn.clone(), r))).collect::<Vec<_>>();
        (pick(&b.queue), pick(&b.follow))
    };
    if let Some(active) = &mut st.active {
        active.waiting.extend(steer);
        active.follow_waiting.extend(follow);
    }
}

/// 쌓인 흐름 일(압축·맥락 지우기)을 실행기가 쉴 때 한다. 한 일이 있으면 참.
pub(super) async fn run_jobs(rt: &mut Runtime, state: &Rc<RefCell<State>>) -> bool {
    let mut did = false;
    loop {
        let Some(job) = state.borrow_mut().flow.jobs.pop_front() else { break };
        did = true;
        match job {
            Job::Compact { conn, id } => {
                // 원본은 압축이 실패하거나 압축할 것이 없어도 `{started:true}`로 답한다(실측).
                rt.compact_now(&Cancel::new()).await;
                state.borrow().send(&conn, &control_ok(&id, json!({"started": true})));
            }
            Job::Clear { conn, id } => {
                rt.clear_context();
                let mut st = state.borrow_mut();
                {
                    let mut steer = lock(&st.steer);
                    steer.queue.clear();
                    steer.follow.clear();
                }
                st.last_assistant = None;
                st.send(&conn, &control_ok(&id, json!({"cleared": true})));
            }
        }
        refresh_context(rt, &mut state.borrow_mut());
    }
    did
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(text: &str) -> Message {
        user_message(text.to_string(), Vec::new())
    }

    #[test]
    fn 줄은_두_종류가_순번을_나누고_steer_먼저_나열한다() {
        let mut b = SteerBox::default();
        b.push_steer(msg("S1"), None);
        b.push_follow(msg("F1"), None);
        b.push_steer(msg("S2"), None);
        b.push_hidden(msg("숨김"));
        let ids: Vec<String> = b.entries().iter().map(|e| e["id"].as_str().unwrap().to_string()).collect();
        assert_eq!(ids, ["steer:1", "steer:3", "followUp:2"], "순번은 공유하고 steer가 앞이어야 합니다");
        assert_eq!(b.entries()[2]["label"], "Queued", "follow-up의 라벨은 Queued입니다");
    }

    #[test]
    fn 꺼내기는_모드에_따라_하나씩_또는_전부다() {
        let mut b = SteerBox::default();
        for t in ["a", "b", "c"] {
            b.push_steer(msg(t), None);
        }
        assert_eq!(b.take_steering().len(), 1, "기본은 한 번에 하나입니다");
        b.steering_all = true;
        assert_eq!(b.take_steering().len(), 2, "all이면 남은 것을 모두 꺼냅니다");
        assert!(b.take_steering().is_empty(), "빈 줄에서는 아무것도 없습니다");
    }

    #[test]
    fn 대화형_줄_조회는_숨은_항목을_빼고_steer_먼저_비운다() {
        let mut b = SteerBox::default();
        b.push_follow(msg("F1"), None);
        b.push_hidden(msg("숨김"));
        assert!(!b.has_visible_steer(), "숨은 항목만으로는 steer가 서 있지 않습니다");
        b.push_steer(msg("S1"), None);
        b.push_follow(msg("F2"), None);
        assert!(b.has_visible_steer());
        assert_eq!(b.visible_lens(), (1, 2));
        assert_eq!(b.visible_texts(), (vec!["S1".to_string()], vec!["F1".to_string(), "F2".to_string()]));
        assert_eq!(b.pop_next_text().as_deref(), Some("S1"), "steer가 follow-up보다 먼저입니다");
        b.push_steer(msg("S2"), None);
        assert_eq!(b.drain_texts(), ["S2", "F1", "F2"], "되돌리기는 steer 다음 follow-up 차례입니다");
        assert_eq!(b.visible_lens(), (0, 0));
        assert_eq!(b.pop_next_text(), None, "숨은 항목은 꺼내지 않습니다");
    }

    #[test]
    fn 정수_해석은_자바스크립트_number를_따른다() {
        assert_eq!(js_integer(""), Some(0), "빈 글은 0입니다");
        assert_eq!(js_integer(" 7 "), Some(7), "공백은 무시합니다");
        assert_eq!(js_integer("1.5"), None, "소수는 정수가 아닙니다");
        assert_eq!(js_integer("x"), None, "숫자가 아니면 거절합니다");
    }

    #[test]
    fn 혼자_나가는_항목은_all_모드에서도_하나씩_나간다() {
        let mut b = SteerBox::default();
        b.set_modes(true, true);
        b.push_steer(msg("a"), None);
        b.push_steer(msg("b"), None);
        b.push_steer_sequential(msg("c"));
        b.push_steer(msg("d"), None);
        assert_eq!(b.take_steering().len(), 2, "all이면 혼자 나가는 항목 앞까지 모두 꺼냅니다");
        assert_eq!(b.take_steering().len(), 1, "혼자 나가는 항목은 모드와 상관없이 하나입니다");
        assert_eq!(b.take_steering().len(), 1);
        b.push_follow_sequential(msg("x"));
        b.push_follow_sequential(msg("y"));
        assert_eq!(b.take_follow().len(), 1, "follow-up도 같습니다");
    }

    #[test]
    fn 이어가는_실행의_첫_steering_조회는_비어_있다() {
        let mut b = SteerBox::default();
        b.push_steer(msg("a"), None);
        b.skip_initial_steering_poll = true;
        assert!(b.take_steering().is_empty(), "첫 조회는 건너뜁니다");
        assert_eq!(b.take_steering().len(), 1, "둘째 조회부터 꺼냅니다");
    }

    #[test]
    fn 선택기_편집은_id로_빼고_옮긴다() {
        let mut b = SteerBox::default();
        b.push_steer(msg("S1"), None);
        b.push_steer(msg("S2"), None);
        b.push_follow(msg("F1"), None);
        assert_eq!(b.edit_entries(), [("steer:1".to_string(), "S1".to_string(), "Steer"), ("steer:2".to_string(), "S2".to_string(), "Steer"), ("followUp:3".to_string(), "F1".to_string(), "Queued")]);
        assert!(b.move_by_id("steer:2", true), "앞으로 옮긴다");
        assert!(!b.move_by_id("steer:2", true), "맨 앞은 더 못 간다");
        assert!(!b.move_by_id("followUp:3", false), "맨 뒤는 더 못 간다");
        assert_eq!(b.edit_entries()[0].1, "S2");
        assert_eq!(b.remove_by_id("followUp:2").map(|i| i.text).as_deref(), Some("S2"), "모드가 틀려도 다른 줄에서 같은 순번을 찾는다");
        assert!(b.remove_by_id("steer:9").is_none());
        assert!(b.remove_by_id("steer").is_none());
        assert_eq!(b.remove_by_id("followUp:3").map(|i| i.text).as_deref(), Some("F1"));
    }
}

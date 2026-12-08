//! 인터랙티브 화면의 공유 상태와 에이전트 이벤트 포트(원본 `interactive-mode.ts`의 컨테이너들과 `event-controller.ts`의 이벤트 분배).
//!
//! 이식하지 않은 것(이유): 유휴 압축 예약·완료 알림·
//! 호스트 상태 보고(`emitHostStatus`)·텍스트 없는 길이 종료 경고(`isTextlessLengthStop`).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use gjc_core::AgentEvent;
use gjc_tui::animation_scheduler::{AnimationCadence, AnimationScheduler};
use gjc_tui::component::Container;
use gjc_tui::components::{Loader, LoaderOptions, Spacer, StyleFn, TruncatedText};
use gjc_ui::components::bash_execution::BashExecutionComponent;
use gjc_ui::theme_keys::ThemeColor;
use gjc_ui::theme_state::theme;
use gjc_ui::theme_tui::get_symbol_theme;

use super::chat::Chat;
use super::shimmer::{Mode, render_working_message};
use crate::host::{HostPort, SteerBox};
use crate::print::user_message;
use crate::runtime::Port;

/// 줄에 선 입력(원본 `session.getQueuedMessages()`의 `steering`·`followUp`). 세션 호스트가 쓰는 `SteerBox`와 같은 줄이다:
/// 로컬 입력은 기록(record) 없이 세우고, 원격 steer·follow-up도 같은 줄로 실행기에 닿는다(원본: 세션 하나에 줄 하나).
pub type SharedQueues = Arc<Mutex<SteerBox>>;

pub fn lock(q: &SharedQueues) -> std::sync::MutexGuard<'_, SteerBox> {
    q.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// 압축 중에 입력창이 받은 메시지(원본 `CompactionQueuedMessage`): 압축이 끝나면 `flushCompactionQueue`가 차례로 보낸다.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionQueued {
    pub text: String,
    /// 원본 `mode`: true면 `steer`(Enter), false면 `followUp`(Alt+Enter).
    pub steer: bool,
}

pub struct Shared {
    pub chat: Rc<RefCell<Chat>>,
    pub pending: Rc<RefCell<Container>>,
    pub status: Rc<RefCell<Container>>,
    pub pending_bash: RefCell<Vec<Rc<RefCell<BashExecutionComponent>>>>,
    pub queues: SharedQueues,
    pub loader: RefCell<Option<Rc<RefCell<Loader>>>>,
    /// 자동 재시도 백오프 로더와 1초 카운트다운 등록(원본 `retryLoader`·`retryCountdownTimer`).
    pub retry_loader: RefCell<Option<Rc<RefCell<Loader>>>>,
    pub retry_countdown: Cell<Option<u64>>,
    /// 첫 Esc는 즉시 재시도, 두 번째 Esc는 중단(원본 `escPressed` 단계).
    pub retry_esc_stage: Cell<u8>,
    /// 실행 도중 실행기가 알린 컨텍스트 사용률(`Port::context_percent`). 입력 펌프가 상태줄에 옮긴다.
    pub live_context_percent: Cell<Option<Option<f64>>>,
    /// 백오프의 끝나는 시각과 시도 표시(`"attempt 2"` 또는 `"2/3"`)와 까닭 접미. 카운트다운 문구를 다시 만드는 재료.
    pub retry_text: Rc<RefCell<Option<(u64, String)>>>,
    /// `retry.now`/`retry.abort`가 건 게이트(`Runtime::retry_gate`와 같은 것).
    pub retry_gate: Arc<gjc_ai::session_retry::RetryGate>,
    /// 자동 압축 로더가 떠 있는 동안 켠다(활동 표시줄을 그 위로 되살리지 않는다).
    pub compacting: Cell<bool>,
    /// 세션이 스트리밍하지 않는 채 실행 표지(`busy`)만 선 작업(트리 이동의 가지 요약): 입력창 안내 글은 쉴 때와 같다.
    pub chrome_idle_run: Cell<bool>,
    /// 자동 인계가 끝나 새 세션으로 갈아타기를 기다리는 동안 받은 알림. 원본은 세션을 갈아타고 다시 그린 뒤에
    /// 자동 계속 알림을 내므로(`Auto-handoff completed`를 갈아 끼운다), 갈아타기 뒤 `cmd_session::after_auto_handoff`가 내보낸다.
    pub after_handoff: RefCell<Option<Vec<AgentEvent>>>,
    /// 실행 도중 대화의 정체가 바뀌었다(자동 인계). 입력 펌프가 다음 그리기 전에 뷰포트 기록을 지운다(원본 `prepareTranscriptRebuild("replace-identity")`).
    pub transcript_replaced: Cell<bool>,
    /// 압축이 끝나 대화를 지금 세션으로 다시 지어야 한다(원본 `rebuildChatFromMessages("reconcile-same-transcript")`).
    /// 값은 다시 지은 뒤 띄울 상태 줄(오버플로 복구의 끝 문구). 유지보수를 부른 자리가 `Port::sync_transcript`로 항목을 넘긴다.
    pub transcript_rebuild: RefCell<Option<Option<&'static str>>>,
    /// 입력창 안내 글을 마지막으로 다시 지은 때가 자동 압축 중이었다. 원본은 `auto_compaction_start/end` 처리기가
    /// `session.isCompacting`이 참인 채 안내 글을 다시 지어 바쁜 문구(`Enter: Steer`)가 다음 갱신까지 남는다
    /// (쉬는 동안의 압축·인계 뒤에는 다음 실행까지). 실행의 시작·끝이 지운다.
    pub compaction_chrome_busy: Cell<bool>,
    /// `agent_end`가 청한 쉬는 동안의 압축 예약(원본 `#scheduleIdleCompaction`). 실행 묶음이 쉴 때 `idle_compaction::arm`이 받는다.
    pub idle_compaction_requested: Cell<bool>,
    /// 잡힌 쉬는 동안의 압축: (시각, 잡을 때의 임계 토큰).
    pub idle_compaction: Cell<Option<(std::time::Instant, u64)>>,
    /// 압축 중에 받은 입력(원본 `compactionQueuedMessages`). 세션 줄(`queues`)과 따로 쌓고 압축이 끝나면 줄로 옮긴다.
    pub compaction_queue: RefCell<Vec<CompactionQueued>>,
    pub scheduler: Rc<RefCell<AnimationScheduler>>,
    pub request: Rc<dyn Fn()>,
    pub clock: Rc<dyn Fn() -> u64>,
    /// `display.shimmer`: 원본이 실행 중에 읽는 설정이라 `/settings`가 바꿀 수 있다.
    pub shimmer: Cell<Mode>,
    pub hint: String,
    pub busy: Rc<Cell<bool>>,
    /// 마지막으로 그린 줄의 (steer, follow) 길이: 바뀔 때만 칩을 다시 짓는다.
    pub queue_sig: Cell<(usize, usize)>,
    /// `/transcript` 살펴보기 창(`transcript_ui.rs`).
    pub transcript: super::transcript_ui::TranscriptState,
    /// `/sessions` 대시보드(`sessions_ui.rs`).
    pub sessions_dashboard: super::sessions_ui::SessionsDashboardState,
    /// 마지막 `agent_end`의 `stopReason`(실행이 끝난 뒤 `after_agent_end`가 꺼낸다).
    pub last_agent_end: RefCell<Option<String>>,
    /// `agent_end`의 로더 제거를 다음 그리기 뒤로 미룬다. 원본은 답이 여러 프레임에 걸쳐 흘러나오면 마지막 델타와
    /// `agent_end` 사이에 세션 기록 등으로 한 프레임 이상이 흘러 "끝난 답 + 로더" 화면을 먼저 그리고, 로더가 빠진 2줄은
    /// 프런티어 빈 줄로 남는다. 이 포팅은 둘이 같은 폴에서 오므로 펌프가 대기 중 그리기를 마친 뒤 지운다(`Driver::pump`).
    /// 답이 한 번에 도착해 도중 프레임이 없었으면 원본도 답과 로더 제거를 한 프레임에 그리므로 미루지 않는다
    /// (`assistant_stream_started`·`assistant_painted`).
    pub loader_clear_after_paint: Cell<bool>,
    /// 열린 어시스턴트 메시지의 `message_start` 시각(`message_end`까지).
    pub assistant_stream_started: Cell<Option<std::time::Instant>>,
    /// 마지막 어시스턴트 메시지가 여러 프레임에 걸쳐 그려졌다: 끝나기 전에 화면을 그렸거나, 흐른 시간이 원본의
    /// 최소 그리기 간격(16ms) 이상이다. 원본은 첫 델타가 요청한 그리기를 그 간격 안에 하므로 그만큼 흐른 답은 도중 프레임이 있다.
    /// 디버그 빌드처럼 펌프가 느리면 도중 그리기를 놓칠 수 있어 시간으로도 본다.
    pub assistant_painted: Cell<bool>,
    /// 세션 작업 장부·하위 에이전트 장부·크론 장부와 그 구독(`activity_indicator.rs`: 원본 `JobsObserver`·`TasksAggregator`).
    pub jobs_hub: RefCell<Option<std::sync::Arc<gjc_core::jobs::JobHub>>>,
    pub subs_hub: RefCell<Option<std::sync::Arc<crate::subagent::Hub>>>,
    pub cron_store: RefCell<Option<gjc_tools::cron::CronStore>>,
    pub jobs_rx: RefCell<Option<tokio::sync::watch::Receiver<u64>>>,
    pub subs_rx: RefCell<Option<tokio::sync::watch::Receiver<u64>>>,
    /// 원본 `#foregroundActivity`·`#foregroundTurnSettled`.
    pub foreground: Cell<bool>,
    pub foreground_settled: Cell<bool>,
    /// 원본 `#pendingWorkingMessage`(없으면 기본 대기 문구).
    pub working_base: RefCell<Option<String>>,
    /// 이미 `fold:` 줄을 낸 steer 접힘의 (id, generation).
    pub fold_announced: RefCell<std::collections::HashSet<(String, String)>>,
    /// 장부에 새 접힘이 있을지 모를 때 켜는 스캔 표지(`take_activity_bump`가 켠다).
    pub fold_scan_due: Cell<bool>,
    /// 상태줄 작업 칸을 다시 재야 할 때 켜는 표지(`take_activity_bump`가 켠다).
    pub feed_dirty: Cell<bool>,
    /// 마지막으로 그린 작업 칸의 서명(`activity_indicator::Sig`).
    pub activity_sig: Cell<super::activity_indicator::Sig>,
    /// `app.tool.backgroundFold` 첫 눌러놓기 시각(ms, `app.t0` 기준).
    pub fold_key_at: Cell<Option<u64>>,
    /// `#7865`: Esc가 steer를 조용히 이어받게 한 세션 ID(다음 턴 `AgentStart`가 오면 비워 다시 무장한다).
    pub steer_consume_session: RefCell<Option<String>>,
    /// `#8227`: 세션별 IRC 관찰 원장(`/tree` 가지 전환 시 다른 가지의 관찰이 새어 나오지 않게 필터링).
    pub irc_ledger: RefCell<super::irc_ledger::IrcObservationLedger>,
}

impl Shared {
    pub fn set_shimmer(&self, mode: Mode) {
        self.shimmer.set(mode);
    }

    pub fn interrupt_hint() -> String {
        let t = theme();
        let f = t.format();
        format!(" {}esc{}", f.bracket_left, f.bracket_right)
    }

    /// 원본 `updatePendingMessagesDisplay`: 줄에 선 입력 칩만 다시 짓고, 돌고 있는 `!` 블록은 그대로 둔다.
    pub fn update_pending(&self) {
        let mut c = self.pending.borrow_mut();
        c.clear();
        for b in self.pending_bash.borrow().iter() {
            c.add_child(b.clone());
        }
        let (steer, follow) = {
            lock(&self.queues).visible_texts()
        };
        // 원본 `updatePendingMessagesDisplay`: 세션 줄 다음에 압축 대기 항목을 모드별로 잇는다.
        let compaction = self.compaction_queue.borrow().clone();
        let steer_chips: Vec<&String> = steer.iter().chain(compaction.iter().filter(|e| e.steer).map(|e| &e.text)).collect();
        let follow_chips: Vec<&String> = follow.iter().chain(compaction.iter().filter(|e| !e.steer).map(|e| &e.text)).collect();
        if !steer_chips.is_empty() || !follow_chips.is_empty() {
            let t = theme();
            c.add_child(Rc::new(RefCell::new(Spacer::new(1))));
            for (label, list) in [("Steer", &steer_chips), ("Queued", &follow_chips)] {
                for m in list {
                    c.add_child(Rc::new(RefCell::new(TruncatedText::new(t.fg(ThemeColor::Dim, &format!("{label}: {m}")), 1, 0))));
                }
            }
            // 원본: `app.message.dequeue`의 표시 문자열(키를 모두 지웠으면 안내 줄도 없다).
            let dequeue_key = gjc_ui::components::keybinding_hints::display_string("app.message.dequeue", gjc_ui::components::keybinding_hints::KeyDisplayContext::runtime());
            if !dequeue_key.is_empty() {
                let hint = format!("{} {dequeue_key} to select/edit/reorder", t.tree().hook);
                c.add_child(Rc::new(RefCell::new(TruncatedText::new(t.fg(ThemeColor::Dim, &hint), 1, 0))));
            }
        }
        self.queue_sig.set((steer.len(), follow.len()));
        (self.request)();
    }

    pub(super) fn make_loader(&self, message: &str, working: bool) -> Rc<RefCell<Loader>> {
        let t = theme();
        let _ = &t;
        let spinner: StyleFn = Rc::new(|s: &str| theme().fg(ThemeColor::Accent, s));
        let message_color: StyleFn = if working {
            let (mode, hint, clock) = (self.shimmer.get(), self.hint.clone(), self.clock.clone());
            Rc::new(move |m: &str| render_working_message(m, &hint, mode, clock() as f64))
        } else {
            Rc::new(|m: &str| theme().fg(ThemeColor::Muted, m))
        };
        let env = |k: &str| std::env::var(k).ok();
        let frames = get_symbol_theme().spinner_frames;
        let opts = LoaderOptions { time_dependent_color: working, layout_scope: working };
        Rc::new(RefCell::new(Loader::new(self.scheduler.clone(), self.request.clone(), spinner, message_color, message, Some(frames), opts, &env, (self.clock)())))
    }


    /// 원본 `flushCompactionQueue`(압축이 끝난 뒤): 압축 대기 항목을 받은 차례대로 세션 줄에 세운다(steer는 steer 줄, follow-up은 follow-up 줄).
    /// `first_as_prompt`(도는 실행이 없을 때): 맨 앞 항목은 줄에 세우지 않고 프롬프트 글로 돌려줘 새 실행을 열게 한다(원본 `session.prompt(firstPrompt)`).
    pub fn flush_compaction_queue(&self, first_as_prompt: bool) -> Option<String> {
        let mut entries: std::collections::VecDeque<CompactionQueued> = std::mem::take(&mut *self.compaction_queue.borrow_mut()).into();
        if entries.is_empty() {
            return None;
        }
        let first = if first_as_prompt { entries.pop_front().map(|e| e.text) } else { None };
        {
            let mut q = lock(&self.queues);
            for e in entries {
                let message = user_message(e.text, Vec::new());
                if e.steer {
                    q.push_steer_sequential(message);
                } else {
                    q.push_follow_sequential(message);
                }
            }
        }
        self.update_pending();
        first
    }

    /// 대화 다시 짓기(인계·압축 끝)를 기다리며 미뤄 둔 알림을 화면에 낸다.
    pub fn flush_deferred_notices(&self) {
        let deferred = self.after_handoff.borrow_mut().take();
        for event in deferred.unwrap_or_default() {
            self.chat.borrow_mut().on_event(&event, &self.hint);
        }
        (self.request)();
    }

    pub fn clear_loader(&self) {
        self.loader_clear_after_paint.set(false);
        if let Some(l) = self.loader.borrow_mut().take() {
            l.borrow_mut().stop();
        }
        self.status.borrow_mut().clear();
        (self.request)();
    }

    /// 원본 `#clearRetryCountdown` + retryLoader stop.
    pub fn clear_retry_loader(&self) {
        if let Some(id) = self.retry_countdown.take() {
            self.scheduler.borrow_mut().unregister(id);
        }
        if let Some(l) = self.retry_loader.borrow_mut().take() {
            l.borrow_mut().stop();
        }
        self.retry_text.borrow_mut().take();
        self.status.borrow_mut().clear();
        (self.request)();
    }

    /// 백오프 로더가 떠 있는가(Esc·재시작 판정).
    pub fn retry_pending(&self) -> bool {
        self.retry_loader.borrow().is_some()
    }

    pub fn default_working_message(&self) -> String {
        format!("Working…{}", self.hint)
    }

    /// 쉴 때 끝난 `!` 블록을 대화로 옮긴다(원본 `flushPendingBashComponents`).
    pub fn flush_pending_bash(&self) {
        let list: Vec<_> = self.pending_bash.borrow_mut().drain(..).collect();
        if list.is_empty() {
            return;
        }
        for b in list {
            self.chat.borrow_mut().add(b);
        }
        self.update_pending();
    }
}

/// 에이전트 루프가 내보내는 이벤트를 받는 포트.
pub struct TuiPort {
    pub shared: Rc<Shared>,
}

impl TuiPort {
    fn handle(&mut self, event: &AgentEvent) {
        let s = &self.shared;
        if let AgentEvent::Notice { .. } = event
            && let Some(deferred) = s.after_handoff.borrow_mut().as_mut()
        {
            deferred.push(event.clone());
            return;
        }
        // 원본 `#cancelIdleCompaction`(`agent_start`·`auto_compaction_start/end`)과 `agent_end`의 `#scheduleIdleCompaction`.
        match event {
            AgentEvent::AgentStart | AgentEvent::AutoCompactionStart { .. } | AgentEvent::AutoCompactionEnd { .. } => {
                s.idle_compaction_requested.set(false);
                s.idle_compaction.set(None);
            }
            AgentEvent::AgentEnd { .. } => s.idle_compaction_requested.set(true),
            _ => {}
        }
        match event {
            AgentEvent::AutoCompactionStart { .. } | AgentEvent::AutoCompactionEnd { .. } => s.compaction_chrome_busy.set(true),
            AgentEvent::AgentStart | AgentEvent::AgentEnd { .. } => s.compaction_chrome_busy.set(false),
            _ => {}
        }
        match event {
            AgentEvent::AgentStart => {
                // #7865: queued steer was delivered and the next turn started; re-arm Esc steer injection.
                s.steer_consume_session.borrow_mut().take();
                s.ensure_working();
            }
            AgentEvent::MessageStart { message: gjc_core::Message::Assistant(_) } => {
                s.assistant_stream_started.set(Some(std::time::Instant::now()));
                s.assistant_painted.set(false);
            }
            AgentEvent::MessageEnd { message: gjc_core::Message::Assistant(_) } => {
                if s.assistant_stream_started.take().is_some_and(|t| t.elapsed() >= std::time::Duration::from_millis(16)) {
                    s.assistant_painted.set(true);
                }
            }
            AgentEvent::AutoCompactionStart { reason, action } => {
                s.clear_loader();
                let reason_text = match reason.as_str() {
                    "overflow" => "Context overflow detected, ",
                    "idle" => "Idle ",
                    _ => "",
                };
                let label = if action == "handoff" { "Auto-handoff" } else { "Auto context-full maintenance" };
                let l = s.make_loader(&format!("{reason_text}{label}… (esc to cancel)"), false);
                s.status.borrow_mut().add_child(l.clone());
                *s.loader.borrow_mut() = Some(l);
                s.compacting.set(true);
            }
            AgentEvent::AutoCompactionEnd { action, result, aborted, will_retry, error_message, skipped, continuation_skip_reason } => {
                s.compacting.set(false);
                s.clear_loader();
                let handoff = action == "handoff";
                let mut chat = s.chat.borrow_mut();
                if *aborted {
                    chat.show_status(if handoff { "Auto-handoff cancelled" } else { "Auto context-full maintenance cancelled" });
                } else if result.is_some() {
                    // 원본은 이 자리에서 세션으로 대화를 다시 짓는다(압축 요약은 다시 지은 대화의 맨 아래에 선다). 화면 포트는 세션을
                    // 못 보므로 유지보수를 부른 자리가 항목을 넘길 때(`sync_transcript`) 짓고, 그사이 오는 알림은 그 뒤로 미룬다.
                    let status = if continuation_skip_reason.as_deref() == Some("auto_continue_disabled_non_resumable_tail") && !handoff {
                        Some("Context overflow recovery skipped: auto_continue_disabled_non_resumable_tail")
                    } else if *will_retry && !handoff {
                        Some("Context overflow maintenance completed")
                    } else {
                        None
                    };
                    *s.transcript_rebuild.borrow_mut() = Some(status);
                    s.after_handoff.borrow_mut().get_or_insert_with(Vec::new);
                } else if skipped == &Some(true) && error_message.as_deref().is_some_and(|m| m.starts_with("Context overflow recovery skipped: nothing eligible to compact.")) && !handoff {
                    chat.show_status(error_message.as_deref().unwrap_or_default());
                } else if let Some(m) = error_message {
                    chat.show_warning(m);
                } else if handoff {
                    // 새 세션으로 갈아타기는 유지보수가 끝난 뒤 실행기가 한다: 다시 그리기와 `Auto-handoff completed`는 `TuiPort::session_replaced`가 한다.
                    *s.after_handoff.borrow_mut() = Some(Vec::new());
                } else if skipped == &Some(true) {
                    if *will_retry {
                        chat.show_status("Context overflow maintenance skipped");
                    }
                } else {
                    chat.show_warning("Auto context-full maintenance failed; continuing without maintenance");
                }
                drop(chat);
                // 원본 이벤트 처리기의 `flushCompactionQueue({willRetry})`: 도는 실행이 이어 받도록 줄에 세운다.
                s.flush_compaction_queue(false);
                if s.busy.get() {
                    s.show_working(&s.default_working_message());
                }
            }
            AgentEvent::AutoRetryStart { attempt, max_attempts, delay_ms, error_message, unbounded } => {
                // 원본 `#handleAutoRetryStart`: 백오프 로더와 1초 카운트다운. Esc는 첫 눌러 즉시 재시도, 두 번째로 중단.
                s.clear_loader();
                s.clear_retry_loader();
                s.retry_esc_stage.set(0);
                let reason = friendly_retry_reason(error_message);
                let label = if *unbounded { format!("attempt {attempt}") } else { format!("{attempt}/{max_attempts}") };
                let suffix = if reason.is_empty() { String::new() } else { format!(" — {reason}") };
                let deadline = (s.clock)() + delay_ms;
                let build = |now: u64| {
                    let left = deadline.saturating_sub(now).div_ceil(1000);
                    format!("Retrying ({label}){suffix}, next in {left}s… (esc to retry now)")
                };
                let l = s.make_loader(&build((s.clock)()), false);
                s.status.borrow_mut().add_child(l.clone());
                *s.retry_loader.borrow_mut() = Some(l.clone());
                *s.retry_text.borrow_mut() = Some((deadline, format!("Retrying ({label}){suffix}")));
                let (loader_ref, text_ref, request_ref) = (l.clone(), s.retry_text.clone(), s.request.clone());
                let id = s.scheduler.borrow_mut().register(
                    Box::new(move |now| {
                        if let Some((deadline, head)) = text_ref.borrow().as_ref() {
                            let left = deadline.saturating_sub(now as u64).div_ceil(1000);
                            loader_ref.borrow_mut().set_message(&format!("{head}, next in {left}s… (esc to retry now)"));
                        }
                        (request_ref)();
                    }),
                    AnimationCadence::Ms80,
                    (s.clock)(),
                );
                s.retry_countdown.set(Some(id));
            }
            AgentEvent::AutoRetryEnd { success, attempt, final_error } => {
                s.clear_retry_loader();
                s.retry_esc_stage.set(0);
                if !success {
                    s.chat.borrow_mut().show_error(&format!("Retry failed after {attempt} attempts: {}", final_error.as_deref().unwrap_or("Unknown error")));
                }
            }
            AgentEvent::AgentEnd { stop_reason, .. } => {
                // 원본 `stopLoadingAnimation({foregroundSettled:true})`+`setWorkingMessage(undefined)`:
                // 백그라운드 활동이 남아 있으면 로더가 `Background: …`로 계속 돌고, 없으면 미룬 제거로 간다.
                s.foreground.set(false);
                s.foreground_settled.set(true);
                s.clear_working_message();
                if s.activity_tally().any() {
                    s.sync_activity_indicator();
                } else if s.loader.borrow().is_some() && s.assistant_painted.get() {
                    s.loader_clear_after_paint.set(true);
                    (s.request)();
                } else {
                    s.clear_loader();
                }
                *s.last_agent_end.borrow_mut() = Some(stop_reason.clone().unwrap_or_default());
            }
            _ => {}
        }
        let hint = s.hint.clone();
        s.chat.borrow_mut().on_event(event, &hint);
        super::transcript_ui::on_event(s, event);
        // 장부 변경은 `syncActivityIndicator` 자리를 다시 맞추고, steer 접힘은 `fold:` 줄을 도구 상자 바로 뒤에 단다.
        if s.take_activity_bump() {
            s.sync_activity_indicator();
        }
        s.announce_steer_folds();
        let working = s.chat.borrow_mut().working_message.take();
        if let Some(m) = working {
            s.show_working(&m);
        }
        let sig = lock(&s.queues).visible_lens();
        if sig != s.queue_sig.get() {
            s.update_pending();
        }
    }
}

impl Port for TuiPort {
    fn begin_run(&mut self, _injected: Vec<serde_json::Value>) {}

    /// 원본 handoff 처리기(`event-controller.ts`): 새 세션의 대화로 다시 그리고 `Auto-handoff completed`를 알린 뒤,
    /// 갈아타기를 기다리며 미뤄 둔 알림(자동 계속)을 낸다. 프롬프트 앞 인계는 이 프롬프트가 돌기 전에 다시 그린다.
    fn session_replaced(&mut self, items: &[gjc_session::DisplayItem]) {
        let s = &self.shared;
        s.transcript_replaced.set(true);
        s.transcript_rebuild.borrow_mut().take();
        s.chat.borrow_mut().rebuild(items);
        s.chat.borrow_mut().show_status("Auto-handoff completed");
        s.flush_deferred_notices();
    }

    fn wants_transcript(&self) -> bool {
        self.shared.transcript_rebuild.borrow().is_some()
    }

    /// 원본 `auto_compaction_end`(결과 있음)의 `rebuildChatFromMessages("reconcile-same-transcript")`와 뒤따르는 상태 줄.
    fn sync_transcript(&mut self, items: &[gjc_session::DisplayItem]) {
        let s = &self.shared;
        let Some(status) = s.transcript_rebuild.borrow_mut().take() else { return };
        s.chat.borrow_mut().rebuild(items);
        if let Some(text) = status {
            s.chat.borrow_mut().show_status(text);
        }
        s.flush_deferred_notices();
    }

    fn context_percent(&mut self, percent: Option<f64>) {
        self.shared.live_context_percent.set(Some(percent));
    }

    fn emit(&mut self, event: &AgentEvent) {
        self.handle(event);
    }

    fn emit_unscoped(&mut self, event: &AgentEvent) {
        self.handle(event);
    }
}

/// 화면 포트와 호스트 포트를 묶는다(설계 4.1 TeePort): 이벤트를 화면과 SDK 구독자 양쪽에 보낸다. 호스트 포트가 없으면(endpoint 끔) 화면만이다.
pub struct TeePort {
    pub tui: TuiPort,
    pub host: Option<HostPort>,
}

impl Port for TeePort {
    fn begin_run(&mut self, injected: Vec<serde_json::Value>) {
        if let Some(host) = &mut self.host {
            host.begin_run(injected);
        }
    }

    fn emit(&mut self, event: &AgentEvent) {
        self.tui.emit(event);
        if let Some(host) = &mut self.host {
            host.emit(event);
        }
    }

    fn context_percent(&mut self, percent: Option<f64>) {
        self.tui.context_percent(percent);
    }

    fn session_replaced(&mut self, items: &[gjc_session::DisplayItem]) {
        self.tui.session_replaced(items);
    }

    fn wants_transcript(&self) -> bool {
        self.tui.wants_transcript()
    }

    fn sync_transcript(&mut self, items: &[gjc_session::DisplayItem]) {
        self.tui.sync_transcript(items);
    }

    fn emit_unscoped(&mut self, event: &AgentEvent) {
        self.tui.emit_unscoped(event);
        if let Some(host) = &mut self.host {
            host.emit_unscoped(event);
        }
    }
}

/// 원본 `friendlyRetryReason`(`event-controller.ts`): 오류 글에서 로더에 붙는 짧은 까닭.
fn friendly_retry_reason(error_message: &str) -> &'static str {
    if error_message.is_empty() {
        return "";
    }
    let lower = error_message.to_lowercase();
    // 원본 `parseRateLimitReason`의 우선 순위: MODEL_CAPACITY > RATE_LIMIT > QUOTA > SERVER_ERROR.
    let reason = if lower.contains("capacity") || lower.contains("overloaded") || lower.contains("529") || lower.contains("503") || lower.contains("resource exhausted") {
        "MODEL_CAPACITY_EXHAUSTED"
    } else if lower.contains("out_of_credits") || lower.contains("request would exceed your account's rate limit") || lower.contains("request would exceed your accounts rate limit") {
        "QUOTA_EXHAUSTED"
    } else if lower.contains("per minute") || lower.contains("rate limit") || lower.contains("too many requests") || lower.contains("presque") {
        "RATE_LIMIT_EXCEEDED"
    } else if lower.contains("exhausted") || lower.contains("quota") || lower.contains("usage limit") || lower.contains("model limit") || lower.contains("model_limit") || lower.contains("message limit") || lower.contains("message_limit") || lower.contains("limit for this model") {
        "QUOTA_EXHAUSTED"
    } else if lower.contains("500") || lower.contains("internal error") || lower.contains("internal server error") {
        "SERVER_ERROR"
    } else {
        "UNKNOWN"
    };
    match reason {
        "RATE_LIMIT_EXCEEDED" => "rate limited",
        "QUOTA_EXHAUSTED" => "usage limit",
        "MODEL_CAPACITY_EXHAUSTED" => "overloaded",
        "SERVER_ERROR" => "server error",
        _ => {
            static NET: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)network|connection|socket|fetch failed|terminated|timeout|timed out|stream").ok());
            if NET.as_ref().is_some_and(|r| r.is_match(error_message)) { "connection error" } else { "transient error" }
        }
    }
}

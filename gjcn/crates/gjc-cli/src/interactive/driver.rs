//! 화면 구동기: 터미널 입력·시계·사용자 bash 출력·입력창 동작을 한 번씩 돌리는 `pump`과 입력창 겉모양(원본 `updateEditorChrome`·
//! `buildComposerPlaceholder`). 입력 동작의 처리는 `input.rs`.
//!
//! 이식하지 않은 것(이유): 이미지 붙여넣기·STT·
//! 외부 편집기·`statusLine.showActionHints=false`.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gjc_core::Cancel;
use gjc_tui::tui::Tui;
use gjc_ui::components::bash_execution::BashExecutionComponent;
use gjc_ui::components::keybinding_hints::{KeyDisplayContext, display_string, format_key_hint};
use gjc_ui::components::welcome::WelcomeComponent;
use gjc_ui::status_line::support::{get_session_accent_ansi, get_session_accent_hex};
use gjc_ui::theme_state::theme;

use super::app::{Shared, lock};
use crate::host::hostcore::{HostCore, HostInbox};
use gjc_ui::status_line::types::GitStatus;
use crate::runtime::Runtime;
use crate::user_bash::{BashJob, BashMsg, Collector, execution_message};
use super::editor::{Actions, CustomEditor};
use super::status::StatusData;
use super::term::SharedTerminal;

/// Original composer draft preserved for unsent-turn refusal hand-back (text and images).
#[derive(Clone, Debug, Default)]
pub struct SubmittedDraft {
    pub text: String,
    pub images: Vec<gjc_core::message::ImageContent>,
}

/// In-flight extension `input` event submission guarded by session ID, branch generation, and interrupt count
/// (`#8139`, `623a473e9b`, `#8065`).
pub struct PendingInputSubmission {
    pub draft_text: String,
    pub text: String,
    pub images: Vec<gjc_core::message::ImageContent>,
    pub session_id: Option<String>,
    pub branch_generation: u64,
    pub is_follow_up: bool,
    pub interrupts_before: u64,
    pub rx: std::sync::mpsc::Receiver<crate::extension::InputOutcome>,
}

/// Per-session follow-up reservation tracking interrupts while an input transform runs (`#8065`).
#[derive(Clone, Copy, Debug)]
pub struct FollowUpClaim {
    pub interrupts_before: u64,
}

/// 한 번 돈 결과: 메인 루프가 할 일.
pub enum Flow {
    Continue,
    Exit,
    /// 쉬는 중에 낸 프롬프트: 새 실행을 연다.
    Run(String, Vec<gjc_core::message::ImageContent>, SubmittedDraft),
    /// 쉬는 중에 낸 스킬 명령: 앞의 것은 맥락에만 넣고 마지막 메시지로 실행을 연다.
    RunSkill(Vec<gjc_core::message::Message>, SubmittedDraft),
}

pub struct ActiveBash {
    pub job: BashJob,
    pub comp: Rc<RefCell<BashExecutionComponent>>,
    /// 출력을 모아 결과를 만든다(끝나면 비운다).
    pub collector: Option<Collector>,
    pub command: String,
    /// `!!`: 컨텍스트에서 뺀다.
    pub exclude_from_context: bool,
}

pub struct App {
    pub tui: Tui,
    pub term: SharedTerminal,
    pub shared: Rc<Shared>,
    pub editor: Rc<RefCell<CustomEditor>>,
    pub status_data: Rc<RefCell<StatusData>>,
    pub welcome: Option<Rc<RefCell<WelcomeComponent>>>,
    pub actions: Actions,
    pub dirty: Rc<Cell<bool>>,
    pub cancel: Cancel,
    pub bash: Option<ActiveBash>,
    /// 끝났지만 아직 세션에 기록하지 않은 사용자 bash의 `bashExecution` 메시지. 실행이 끝난 뒤 주 루프가 `Runtime::record_user_bash`로 비운다
    /// (원본 `#pendingBashMessages`: 에이전트가 도는 중에는 `agent_end`까지 미룬다).
    pub bash_records: Vec<serde_json::Value>,
    pub t0: Instant,
    pub cwd: PathBuf,
    /// 파일 기반 슬래시 명령·프롬프트 템플릿(작업 폴더가 바뀌면 다시 읽는다).
    pub file_commands: crate::file_commands::FileCommands,
    /// `/skill:<이름>` 명령(작업 폴더가 바뀌면 다시 찾는다).
    pub skill_commands: Vec<super::skill_cmd::SkillCommand>,
    /// 자동완성·명령 팔레트에 보일 확장 명령.
    pub extension_commands: Vec<super::slash::ExtensionCommand>,
    /// 전사 턴 이동 위치(원본 `#transcriptTurnAnchorIds`·`#transcriptTurnPosition`).
    pub turns: super::transcript_turns::TranscriptTurns,
    pub paths: gjc_session::Paths,
    /// `busyPromptMode`가 `queue`인가(기본 `steer`).
    pub busy_queue_mode: bool,
    /// 확장 실행기(세션을 바꿔도 같은 것이 남는다). 대화형 시작에서 건다.
    pub extensions: Option<Arc<crate::extension::Extensions>>,
    /// 확장 `input` 처리기의 답을 기다리는 제출(원본 `submitText`가 `emitInput`을 기다리는 자리). 답이 오면 제출을 이어 간다.
    pub pending_input: Option<PendingInputSubmission>,
    /// 입력창에 붙인 이미지(원본 `ctx.pendingImages`): 글의 `[image N]`이 N번째를 가리킨다. 제출하면 비운다.
    pub pending_images: Vec<gjc_core::message::ImageContent>,
    /// 확장 화면 알림(`ui.notify`·처리기 오류·미지원 API). 호스트 읽기 스레드가 보내고 `pump`가 그린다.
    pub ext_ui: Option<std::sync::mpsc::Receiver<crate::extension::host::UiEvent>>,
    /// 확장 명령이 맡긴 세션 조작(`ctx.compact`). 쉴 때 주 루프가 차례로 실행한다.
    pub ext_ops: Option<std::sync::mpsc::Receiver<crate::extension::host::SessionOp>>,
    pub thinking_level: String,
    /// 세션 파일에 적는 생각 수준 이름(명시하지 않았으면 `inherit`).
    pub thinking_label: String,
    pub bash_mode: bool,
    pub bash_no_context: bool,
    pub python_mode: bool,
    pub last_sigint: Option<Instant>,
    pub last_escape: Option<Instant>,
    pub draft_clear: Option<(Instant, String)>,
    /// `#8162/#8163`: DEFAULT 모델 전환 작업이 진행 중인지(중복 전환 가드).
    pub default_model_change_pending: bool,
    /// 현재 열린 세션 ID(`#7865`·`#8065`·`#8139` 스코핑용).
    pub current_session_id: Option<String>,
    /// 현재 대화 가지 세대(`623a473e9b`·`#8139` 펜싱용: `/tree`·`/clear`·세션 전환마다 증가).
    pub branch_generation: u64,
    /// 세션별 중단(Esc/Ctrl+C) 횟수(`#8065` follow-up 중단 판정).
    pub interrupt_counts: std::collections::HashMap<String, u64>,
    /// 세션별 진행 중인 follow-up 예약(`#8065`).
    pub follow_up_claims: std::collections::HashMap<String, FollowUpClaim>,
    pub next_welcome_tick: u64,
    /// 시작 애니메이션이 도는 동안만 16ms 간격으로 깨운다.
    pub welcome_animating: bool,
    /// 시작 화면의 최근 세션을 읽는 스레드(원본은 첫 그리기 뒤 `setTimeout(0)`으로 읽어 `setRecentSessions`).
    pub pending_recent: Option<std::sync::mpsc::Receiver<Vec<gjc_ui::components::welcome::RecentSession>>>,
    /// 종료 요청이 들어왔다(도는 실행을 끊고 빠져나간다).
    pub exiting: bool,
    /// 선택기 호스트(`selector.rs`).
    pub sel: super::selector::SelectorState,
    /// 떠 있는 대기열 창 오버레이(`queue_ui.rs`)와 그 이벤트 큐.
    pub queue_pane: Option<gjc_tui::tui::OverlayId>,
    /// 마지막으로 입력창 겉모양을 지을 때의 압축 여부(자동 압축은 이벤트 포트가 켜고 끄므로 `pump`가 바뀐 것을 알아챈다).
    pub chrome_compacting: bool,
    pub queue_pane_events: super::selector::SelectorEvents,
    /// 실행기가 쉬어야 돌릴 수 있는 명령(`commands.rs`).
    pub cmds: std::collections::VecDeque<super::commands::Cmd>,
    /// `/retry`가 다시 돌 꼬리를 찾았다(메인 루프가 `Start::Retry`로 돈다).
    pub retry_requested: bool,
    /// `/background`로 화면을 멈추고 뒤에서 도는 중(`cmd_background.rs`).
    pub backgrounded: bool,
    /// `statusLine.sessionAccent`(기본 켜짐): 세션 이름 색을 입력창 테두리에 쓴다.
    pub session_accent: bool,
    /// 지금 세션 이름(원본 `sessionManager.getSessionName()`의 화면 쪽 사본).
    pub session_name: Option<String>,
    /// 실행기가 자동 제목을 적용하면 이름을 올려 두는 칸.
    pub title_slot: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// 도구 `ask`의 선택기(`ask_ui.rs`).
    /// bash `pty` 도구의 로컬 PTY 오버레이(`pty_ui.rs`).
    pub pty_ui: super::pty_ui::PtyUi,
    pub ask_ui: super::ask_ui::AskUi,
    /// 이 세션의 SDK endpoint(루트 대화형 세션만; `GJC_SDK_DISABLE=1`·`--no-session`이면 없다). 실행 중에는 `run_session`이 잠시 떼어 쓴다.
    pub host: Option<HostCore>,
    /// 호스트의 바깥 입력(연결이 보낸 프레임·깨움). 매 `pump`가 기다리지 않고 비운다.
    pub inbox: Option<HostInbox>,
    /// SIGTERM·SIGHUP이 왔다(설계 F-5): 다음 `pump`가 종료로 돌린다.
    pub shutdown: Arc<AtomicBool>,
    /// 신호로 끝날 때의 종료 코드(`watch_signals`가 쓴다).
    pub shutdown_exit: Arc<std::sync::atomic::AtomicI32>,
    /// 워커가 구한 git 상태(설계 F-7): `refresh_status`가 큰 저장소에서 화면을 멈추지 않게 `pump`가 받아 적는다.
    pub git_slot: Arc<Mutex<Option<Option<GitStatus>>>>,
    /// `--api-key`(endpoint를 다시 열 때 호스트 코어가 쓴다).
    pub api_key: Option<String>,
    /// 가재 펫 위젯(`cmd_pet.rs` — `pet.mode`가 "off"가 아니면 편집기를 `PetFramedEditor`로 감싼다).
    pub pet: Rc<RefCell<super::cmd_pet::PetWidget>>,
    /// 입력창 글을 넘긴 외부 편집기(`app.editor.external`, `key_actions.rs`). 도는 동안 화면을 멈추고 입력을 읽지 않는다.
    pub external_editor: Option<super::ask_ui::EditorDraft>,
    /// 임시 역할 순환(Alt+Shift+N)이 연 범위의 이전 사고 단계(원본 자동 임시 공급자 세션 범위): 다음 임시 순환이 먼저 이 단계로 되돌린다.
    pub temp_cycle_scope: Option<String>,
    /// 팔레트로 보낸 슬래시 명령이 아직 도는 중(원본 `#paletteCommandInFlight`). 주 루프가 그 명령을 다 돌린 뒤 내린다.
    pub palette_in_flight: bool,
}


impl App {
    pub fn now_ms(&self) -> u64 {
        self.t0.elapsed().as_millis() as u64
    }

    /// Stable key identifying the active session for per-session tracking maps (`#7865`, `#8065`).
    pub fn current_session_key(&self) -> String {
        self.current_session_id
            .clone()
            .unwrap_or_else(|| "__ephemeral__".to_string())
    }

    /// Synchronize tracked session ID and bump branch generation after a session switch/fork/reset.
    pub fn sync_session_tracking(&mut self, rt: &Runtime) {
        let next_id = rt.session.as_ref().map(|s| s.session_id().to_string());
        if self.current_session_id != next_id {
            self.shared.steer_consume_session.borrow_mut().take();
            self.current_session_id = next_id;
        }
        let session_gen = rt.session.as_ref().map_or(0, |s| s.branch_generation());
        self.branch_generation = self.branch_generation.saturating_add(1).max(session_gen);
    }

    /// Bump branch generation in both `App` and the active `SessionManager` (`/tree`, `/clear`, etc.).
    pub fn bump_branch_generation(&mut self, rt: &mut Runtime) {
        if let Some(s) = rt.session.as_mut() {
            s.invalidate_branch_generation();
            let g = s.branch_generation();
            self.branch_generation = self.branch_generation.saturating_add(1).max(g);
        } else {
            self.branch_generation = self.branch_generation.saturating_add(1);
        }
    }

    /// 원본 `buildComposerPlaceholder`.
    pub fn placeholder(&self, busy: bool) -> String {
        let mut parts: Vec<String> = Vec::new();
        let submit_key = if busy { display_string("tui.input.submit", KeyDisplayContext::runtime()) } else { String::new() };
        if !submit_key.is_empty() {
            parts.push(format!("{submit_key}: {}", if self.busy_queue_mode { "Queue" } else { "Steer" }));
        }
        let queue_key = display_string("app.message.queue", KeyDisplayContext::runtime());
        let submit_queues = busy && self.busy_queue_mode && !submit_key.is_empty();
        if !queue_key.is_empty() && !submit_queues {
            parts.push(format!("{queue_key}: {}", if busy { "Queue" } else { "Queue (busy)" }));
        }
        for (id, label) in [("app.thinking.cycle", "Thinking"), ("app.model.select", "Model"), ("app.history.search", "History")] {
            let key = display_string(id, KeyDisplayContext::runtime());
            if !key.is_empty() {
                parts.push(format!("{key}: {label}"));
            }
        }
        let newline = ["shift+enter", "ctrl+j"].iter().map(|k| format_key_hint(k, KeyDisplayContext::runtime())).collect::<Vec<_>>().join("/");
        parts.push(format!("{newline}: New line"));
        parts.push(format!("{}: Clear", format_key_hint("ctrl+c", KeyDisplayContext::runtime())));
        format!("Type your message... {}", parts.join(" · "))
    }

    /// 원본 `updateEditorChrome`: 모드(쉘·파이썬)와 생각 수준에 따른 테두리색·입력 접두와 바쁨에 따른 안내 글.
    pub fn update_chrome(&mut self) {
        // 압축은 `session.isStreaming`이 아니라서 안내 글이 쉴 때와 같다(원본 실측: `Alt+Enter: Queue (busy)`).
        let compacting = self.shared.compacting.get();
        self.chrome_compacting = compacting;
        let busy = (self.shared.busy.get() && !compacting && !self.shared.chrome_idle_run.get()) || self.shared.compaction_chrome_busy.get();
        let t = theme();
        let accent_prefix = format!("{} ", t.fg(gjc_ui::theme_keys::ThemeColor::Accent, ">"));
        let mut editor = self.editor.borrow_mut();
        if self.bash_mode {
            let no_ctx = self.bash_no_context;
            let t2 = t.clone();
            editor.inner.border_color = if no_ctx {
                Rc::new(move |s: &str| t2.fg(gjc_ui::theme_keys::ThemeColor::Warning, s))
            } else {
                Rc::new(move |s: &str| t2.get_bash_mode_border_color(s))
            };
            let label = if no_ctx {
                t.fg(gjc_ui::theme_keys::ThemeColor::Warning, &t.bold("shell no-context"))
            } else {
                t.fg(gjc_ui::theme_keys::ThemeColor::BashMode, &t.bold("shell"))
            };
            editor.inner.set_input_prefix(Some(&format!("{label} {accent_prefix}")));
        } else {
            let t2 = t.clone();
            // 원본 `updateEditorChrome`: 세션 이름이 있으면 그 이름의 강조색, 아니면 생각 수준 색.
            let accent = self.session_name.as_deref().filter(|n| self.session_accent && !n.is_empty()).and_then(|n| get_session_accent_ansi(&get_session_accent_hex(n)));
            editor.inner.border_color = if self.python_mode {
                Rc::new(move |s: &str| t2.get_python_mode_border_color(s))
            } else if let Some(ansi) = accent {
                Rc::new(move |s: &str| format!("{ansi}{s}\x1b[39m"))
            } else {
                let level = self.thinking_level.clone();
                Rc::new(move |s: &str| t2.get_thinking_border_color(&level, s))
            };
            editor.inner.set_input_prefix(Some(&accent_prefix));
        }
        editor.inner.set_placeholder(Some(&self.placeholder(busy)));
        drop(editor);
        self.dirty.set(true);
    }

    /// 세션 이름이 바뀌었을 때(자동 제목·`/rename`·세션 전환) 상태줄·입력창 강조색·터미널 제목을 맞춘다. 같으면 아무것도 하지 않는다.
    pub fn set_session_name(&mut self, name: Option<String>) {
        if self.session_name == name {
            return;
        }
        self.session_name = name.clone();
        self.status_data.borrow_mut().session.session_name = name.clone();
        self.update_chrome();
        self.sync_terminal_title();
    }

    /// 원본 `setSessionTerminalTitle`: `GJC: <이름 또는 cwd 폴더>`를 OSC 0으로 낸다.
    pub fn sync_terminal_title(&mut self) {
        let title = super::title::terminal_title(self.session_name.as_deref(), &self.cwd);
        gjc_tui::terminal::Terminal::set_title(&mut self.term, &title);
    }

    /// 원본 `UiHelpers.flushPendingBashComponents`의 사용자 bash 쪽: 출력 조각을 블록에 넣고 끝나면 닫는다.
    fn drain_bash(&mut self) {
        let Some(active) = self.bash.as_mut() else { return };
        let now = self.t0.elapsed().as_millis() as u64;
        let mut finished = false;
        while let Ok(msg) = active.job.rx.try_recv() {
            match msg {
                BashMsg::Chunk(chunk) => {
                    if let Some(collector) = active.collector.as_mut() {
                        collector.push(&chunk);
                    }
                    active.comp.borrow_mut().append_output(&chunk, now);
                }
                BashMsg::Done { exit_code, signal, cancelled, timed_out } => {
                    // 원본 `handleBashCommand`: 결과의 출력·신호·절단 메타로 블록을 닫고, 결과는 세션이 기록한다(`recordBashResult`).
                    if let Some(collector) = active.collector.take() {
                        let result = collector.finish(exit_code, signal, cancelled, timed_out);
                        let truncation = result.meta.as_ref().and_then(|m| m.truncation.clone());
                        active.comp.borrow_mut().set_complete(result.exit_code, result.cancelled, Some(&result.output), result.signal.as_deref(), truncation);
                        self.bash_records.push(execution_message(&active.command, &result, active.exclude_from_context, gjc_core::now_ms()));
                    }
                    finished = true;
                }
            }
            self.dirty.set(true);
        }
        if finished {
            self.bash = None;
            self.shared.chat.borrow_mut().active_bash = None;
            if !self.shared.busy.get() {
                self.shared.flush_pending_bash();
            }
        }
    }

    /// 마우스 선택을 놓으면 그 글을 클립보드에 쓴다(원본 TUI `copySelection` 콜백).
    fn copy_mouse_selection(&mut self) {
        let Some(text) = self.tui.take_selection_copy() else { return };
        match super::cmd_session::copy_to_clipboard(self, &text) {
            Ok(_) => self.shared.chat.borrow_mut().show_status("Selection copied to clipboard"),
            Err(e) => self.shared.chat.borrow_mut().show_error(&format!("Failed to copy selection: {e}")),
        }
        self.dirty.set(true);
    }

    /// 끝난 사용자 bash 메시지를 꺼내 간다.
    pub fn take_bash_records(&mut self) -> Vec<serde_json::Value> {
        std::mem::take(&mut self.bash_records)
    }

    /// 입력·시계·bash 출력·입력창 동작을 한 번 돌린다. `wait_ms`까지 입력을 기다린다.
    pub fn pump(&mut self, wait_ms: u64, busy: bool) -> Flow {
        let wait = self.bounded_wait(wait_ms);
        if self.backgrounded || self.external_editor.is_some() {
            // 화면을 멈췄으니 입력을 읽지 않는다(백그라운드 작업이 터미널을 읽으면 `SIGTTIN`으로 멈춘다).
            std::thread::sleep(std::time::Duration::from_millis(wait.max(1)));
        } else {
            for ev in self.term.poll(wait) {
                self.tui.handle_event(ev);
            }
            self.copy_mouse_selection();
        }
        self.pump_external_editor();
        let host_done = self.pump_host();
        // 원본 `TasksAggregator.onChange`/`JobsObserver.onChange` 자리: 장부 변화를 활동 표시줄·`fold:` 줄·상태줄 작업 칸에 반영한다.
        self.sync_job_activity();
        if super::usage_live::take_changed() {
            self.dirty.set(true);
        }
        // 원본 상태줄은 에이전트 이벤트마다 무효화되어 다시 그릴 때 컨텍스트 사용률을 새로 읽는다: 실행 도중의 값을 옮긴다.
        if self.shared.transcript_replaced.take() {
            self.tui.reset_viewport_anchor_intent();
        }
        if let Some(percent) = self.shared.live_context_percent.take() {
            self.status_data.borrow_mut().context_percent = percent;
            self.dirty.set(true);
        }
        self.pump_extension_ui();
        self.pump_selector();
        self.pump_asks();
        self.pump_pty();
        let now = self.now_ms();
        // 편집기 시계는 `handle_input`이 쓰는 에포크 ms다.
        let epoch = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        self.editor.borrow_mut().poll(epoch);
        self.shared.scheduler.borrow_mut().tick(now);
        if now >= self.next_welcome_tick {
            self.next_welcome_tick = now + 16;
            if self.welcome_animating
                && let Some(w) = &self.welcome
            {
                let request = self.shared.request.clone();
                self.welcome_animating = w.borrow_mut().tick(&*request);
            }
        }
        if let Some(rx) = &self.pending_recent {
            match rx.try_recv() {
                Ok(sessions) => {
                    self.pending_recent = None;
                    if let Some(w) = &self.welcome {
                        w.borrow_mut().set_recent_sessions(sessions);
                        (self.shared.request)();
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.pending_recent = None,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        let applied = self.title_slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        if applied.is_some() {
            self.set_session_name(applied);
        }
        self.drain_bash();
        super::cmd_btw::poll(self);
        // 델타마다 마크다운을 다시 짜지 않고 이번 구동에서 한 번만 반영한다(원본 `#queueAssistantText`).
        self.shared.chat.borrow_mut().flush_presentation();
        if self.shared.compacting.get() != self.chrome_compacting {
            self.update_chrome();
        }
        let flow = self.drain_actions(busy);
        if self.dirty.take() {
            self.tui.request_render(false, "app");
        }
        // 원본 `setViewportOutputSource`: 대화 생산자의 출력 판을 옮긴다(수동 뷰포트일 때 "새 출력" 알림이 켜진다).
        {
            let chat = self.shared.chat.borrow();
            self.tui.set_viewport_output_source(chat.output_generation, chat.output_revision);
        }
        // 원본 상태줄은 그릴 때마다 출력 속도를 다시 잰다: 실행 중에는 그릴 프레임이 있을 때만 옮긴다.
        if self.shared.busy.get() && self.tui.render_pending() {
            self.sync_tokens_per_second(true);
        }
        self.tui.tick();
        // 어시스턴트 메시지가 열린 채 그리기를 마쳤으면 답이 여러 프레임에 걸쳐 그려진 것이다(`Shared::assistant_painted`).
        if self.shared.assistant_stream_started.get().is_some() && !self.tui.render_pending() {
            self.shared.assistant_painted.set(true);
        }
        // `agent_end`가 미룬 로더 제거: 그 전 화면(끝난 답 + 로더)을 그린 뒤에 지운다(`Shared::loader_clear_after_paint`).
        if self.shared.loader_clear_after_paint.get() && !self.tui.render_pending() {
            self.shared.clear_loader();
        }
        if host_done || self.shutdown.load(Ordering::Relaxed) { Flow::Exit } else { flow }
    }

    /// 호스트의 바깥 입력을 한 번 비운다(설계 4.2-1·2: 기다리지 않고 프레임 수에 한도). 호스트가 끝나야 하면 참.
    fn pump_host(&mut self) -> bool {
        if let Some(slot) = self.git_slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
            self.status_data.borrow_mut().git_status = slot;
            self.dirty.set(true);
        }
        let Some(inbox) = self.inbox.as_mut() else { return false };
        let done = inbox.poll(64);
        // 원격이 줄에 세우거나 꺼낸 입력도 칩에 반영한다.
        if lock(&self.shared.queues).visible_lens() != self.shared.queue_sig.get() {
            self.shared.update_pending();
        }
        done
    }

    /// 다음 애니메이션·렌더 기한까지만 기다린다.
    fn bounded_wait(&self, wait_ms: u64) -> u64 {
        let mut wait = wait_ms;
        let now = self.now_ms();
        if let Some(d) = self.shared.scheduler.borrow().next_deadline() {
            wait = wait.min(d.saturating_sub(now));
        }
        if let Some(d) = self.tui.next_deadline() {
            wait = wait.min(d.saturating_sub(self.tui.now_ms()));
        }
        if self.editor.borrow().inner.pending_autocomplete_deadline().is_some() {
            wait = wait.min(10);
        }
        if self.welcome_animating {
            wait = wait.min(16);
        }
        // 세션 목록·인계·확장 입력을 기다리는 스레드의 끝을 곧 알아채도록 짧게 깬다.
        if self.sel.pending_sessions.is_some()
            || self.sel.pending_handover.is_some()
            || self.pending_input.is_some()
            || self.pending_recent.is_some()
        {
            wait = wait.min(4);
        }
        wait
    }

    /// 확장 화면 알림을 대화 영역에 그린다: `notify`는 원본 `showHookNotify`(오류·경고·상태 줄), 처리기 오류는
    /// `showExtensionError`(`Extension "<경로>" error: <오류>`, 오류 색 한 줄), 미지원 API는 경고 줄이다.
    fn pump_extension_ui(&mut self) {
        let Some(rx) = &self.ext_ui else { return };
        let events: Vec<_> = rx.try_iter().collect();
        if events.is_empty() {
            return;
        }
        let mut chat = self.shared.chat.borrow_mut();
        for event in events {
            match event {
                crate::extension::host::UiEvent::Notify { message, kind } => match kind.as_str() {
                    "error" => chat.show_error(&message),
                    "warning" => chat.show_warning(&message),
                    _ => chat.show_status(&message),
                },
                crate::extension::host::UiEvent::HandlerError { path, error } => {
                    let text = theme().fg(gjc_ui::theme_keys::ThemeColor::Error, &format!("Extension \"{path}\" error: {error}"));
                    chat.add(std::rc::Rc::new(std::cell::RefCell::new(gjc_tui::components::Text::new(text, 1, 0, None))));
                }
                crate::extension::host::UiEvent::Unsupported { api } => chat.show_warning(&format!("gjcn: extension API {api} is not supported yet")),
            }
        }
        drop(chat);
        self.dirty.set(true);
    }

    pub fn begin_run(&mut self) {
        self.shared.busy.set(true);
        self.shared.compaction_chrome_busy.set(false);
        self.cancel = Cancel::new();
        lock(&self.shared.queues).keep_local_on_cancel = false;
        self.shared.chat.borrow().silent_abort.set(false);
        self.update_chrome();
    }

    pub fn end_run(&mut self, _rt: &Runtime) {
        // 실행이 끝났으니 남은 질문 선택기를 거둔다.
        self.pump_asks();
        self.pump_pty();
        self.shared.busy.set(false);
        lock(&self.shared.queues).skip_initial_steering_poll = false;
        self.shared.chat.borrow_mut().optimistic = None;
        self.shared.foreground.set(false);
        // `agent_end`가 미룬 제거는 다음 그리기 뒤 펌프가 한다(`Shared::loader_clear_after_paint`).
        // 백그라운드 활동이 남아 있으면 활동 표시줄이 `Background: …`로 계속 돈다(원본 `stopLoadingAnimation`의 `syncActivityIndicator`).
        if !self.shared.loader_clear_after_paint.get() {
            self.shared.sync_activity_indicator();
        }
        self.shared.flush_pending_bash();
        self.shared.compaction_chrome_busy.set(false);
        self.update_chrome();
    }

    /// 줄에 선 입력 하나를 꺼낸다(steer 먼저, 그다음 follow-up).
    pub fn take_queued(&mut self) -> Option<String> {
        let text = {
            let mut q = lock(&self.shared.queues);
            let steer = q.has_visible_steer();
            let text = q.pop_next_text();
            q.skip_initial_steering_poll = text.is_some() && steer;
            text
        };
        if text.is_some() {
            self.shared.update_pending();
        }
        text
    }

    /// 상태줄 값을 실행기에서 다시 읽는다.
    /// 상태줄 출력 속도 칸(원본 `usageStats.tokensPerSecond`)을 지금 값으로 옮긴다.
    fn sync_tokens_per_second(&self, streaming: bool) {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_millis() as f64);
        let rate = self.shared.chat.borrow_mut().tokens_per_second(streaming, now);
        self.status_data.borrow_mut().usage_stats.tokens_per_second = rate;
    }

    pub fn refresh_status(&mut self, rt: &Runtime) {
        self.set_session_name(rt.session_name());
        let context_usage = rt.context_usage();
        let percent = context_usage.as_ref().and_then(|u| u.get("percent").and_then(serde_json::Value::as_f64));
        // 확장 명령 ctx의 `getContextUsage`도 상태줄과 같은 값을 본다.
        rt.extensions.set_context_usage(context_usage);
        let usage = self.shared.chat.borrow().usage.clone();
        let mut d = self.status_data.borrow_mut();
        d.context_percent = percent;
        d.goal_mode = rt.goal.state().filter(|s| s.enabled || s.goal.status == crate::goal::Status::Paused).map(|s| gjc_ui::status_line::types::ModeState { enabled: s.enabled, paused: !s.enabled });
        d.session.goal = rt.goal.state().map(|s| gjc_ui::status_line::types::GoalState { status: Some(s.goal.status.as_str().to_string()), tokens_used: s.goal.tokens_used as f64 });
        d.session.goal_status_in_footer = gjc_session::Settings::load(&self.paths, &self.cwd).get_bool("goal.statusInFooter").unwrap_or(true);
        d.session.fast_mode_active = rt.is_fast_mode_active();
        d.usage_stats = usage;
        d.git_branch = super::git_branch(&self.cwd);
        drop(d);
        self.sync_tokens_per_second(self.shared.busy.get());
        // `git status`는 큰 저장소에서 오래 걸린다: 워커에서 돌리고 결과는 `pump`가 받는다.
        let (cwd, slot) = (self.cwd.clone(), self.git_slot.clone());
        tokio::task::spawn_blocking(move || {
            let status = super::git_status(&cwd);
            *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(status);
        });
        // 크론 장부는 작업 장부 구독을 두드리지 않아 `⏱` 칸은 여기서도 다시 잰다.
        self.shared.feed_dirty.set(true);
        self.sync_job_activity();
        self.dirty.set(true);
    }

    /// 실행기 future를 돌리는 동안 8ms마다 화면을 구동한다(입력·애니메이션·렌더). 종료 요청이 오면 실행을 취소한다.
    pub async fn drive<T>(&mut self, fut: impl std::future::Future<Output = T>) -> T {
        tokio::pin!(fut);
        loop {
            // 호스트의 바깥 입력은 도착하는 대로 처리한다(8ms 틱을 기다리지 않는다: 원본은 네이티브 서버가 바로 넘긴다).
            let mut inbox = self.inbox.take();
            tokio::select! {
                r = &mut fut => {
                    self.inbox = inbox;
                    return r;
                }
                _ = tokio::time::sleep(Duration::from_millis(8)) => {
                    self.inbox = inbox;
                    if matches!(self.pump(0, true), Flow::Exit) {
                        self.exiting = true;
                        self.cancel.cancel();
                    }
                }
                closed = async {
                    if let Some(rx) = inbox.as_mut() {
                        rx.service().await
                    } else {
                        std::future::pending::<bool>().await
                    }
                }, if inbox.is_some() => {
                    self.inbox = inbox;
                    if closed {
                        self.exiting = true;
                        self.cancel.cancel();
                    }
                }
            }
        }
    }
}

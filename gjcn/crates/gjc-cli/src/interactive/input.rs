//! 입력창 동작 처리(원본 `controllers/input-controller.ts`의 `onEscape`·`handleCtrlC`·`submitText`·`handleFollowUp`·`handleDequeue`).
//!
//! 생각 단계·역할 모델 순환, 생각 블록 보이기, 기록 검색, 명령 팔레트, 외부 편집기, 일시 정지는 `key_actions.rs`가 맡는다.
//! 이식하지 않은 동작은 사용할 수 없다고 알린다. 내장 슬래시 명령은 `commands.rs`의 `run_builtin`이 실행하고 구현되지 않은 것은 같은 안내를 낸다. 스킬 호출·확장 입력 훅·이모티콘 확장·
//! `/btw`·압축 중 큐·빈 입력으로 중단 뒤 보내기(`.`·`c`)·`$` 파이썬 실행은 낸 적이 없다.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gjc_ui::components::bash_execution::BashExecutionComponent;

use super::app::lock;
use super::driver::{ActiveBash, App, Flow};
use super::editor::Action;
use super::slash;
use crate::print::user_message;

const DRAFT_CLEAR_WINDOW: Duration = Duration::from_millis(800);
const EMPTY_ESCAPE_WINDOW: Duration = Duration::from_millis(500);
const DOUBLE_CTRL_C_WINDOW: Duration = Duration::from_millis(500);

impl App {
    /// 쌓인 입력창 동작을 처리한다. 새 실행이나 종료가 나오면 남은 동작은 그대로 두고 돌려준다.
    pub(super) fn drain_actions(&mut self, busy: bool) -> Flow {
        // 확장 `input` 답을 기다리는 동안은 뒤 동작을 미뤄 차례를 지킨다.
        if let Some((text, images, rx)) = &self.pending_input {
            let outcome = match rx.try_recv() {
                Ok(outcome) => outcome,
                Err(std::sync::mpsc::TryRecvError::Empty) => return Flow::Continue,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => crate::extension::InputOutcome::Unchanged,
            };
            let (text, images) = (text.clone(), images.clone());
            self.pending_input = None;
            let flow = self.finish_input(text, images, outcome, busy);
            if !matches!(flow, Flow::Continue) {
                return flow;
            }
        }
        loop {
            let Some(action) = self.actions.borrow_mut().pop_front() else { return Flow::Continue };
            let flow = self.on_action(action, busy);
            if !matches!(flow, Flow::Continue) {
                return flow;
            }
        }
    }

    fn reset_escape_gestures(&mut self) {
        self.last_escape = None;
        self.draft_clear = None;
    }

    fn on_action(&mut self, action: Action, busy: bool) -> Flow {
        if let Some(flow) = super::cmd_btw::intercept(self, &action) {
            return flow;
        }
        match action {
            Action::Escape => self.on_escape(busy),
            Action::InterruptBusy => self.on_escape(true),
            Action::Clear => return self.on_ctrl_c(),
            Action::Exit => return Flow::Exit,
            // 원본 `actionRegistry.execute`: 가용성이 거짓이면 키만 먹고 아무 일도 하지 않는다
            // (`app.message.queue`: 입력창 글이 있고 모델·압축·bash가 돌 때만, `app.message.dequeue`: 대기 항목이 있을 때만).
            Action::Queue => {
                let has_text = !self.editor.borrow().inner.get_text().trim().is_empty();
                if !(has_text && (busy || self.shared.compacting.get())) {
                    return Flow::Continue;
                }
                return self.on_queue(busy);
            }
            Action::Dequeue => {
                if !self.editable_queued().is_empty() {
                    self.handle_dequeue();
                }
            }
            Action::Submit(text) => return self.on_submit(&text, busy),
            Action::Change(text) => self.on_change(&text),
            Action::Key(id) => return self.on_key_action(id, busy),
            Action::Redraw => self.dirty.set(true),
            Action::CopyOAuthUrl => super::cmd_login::copy_oauth_url(self),
            Action::ViewportPageScroll(direction) => {
                self.tui.scroll_viewport_pages(direction);
            }
            Action::ViewportFollowLive => {
                self.tui.follow_live_viewport();
            }
            Action::ToolsExpand => {
                let mut chat = self.shared.chat.borrow_mut();
                let next = !chat.tool_output_expanded;
                chat.set_tools_expanded(next);
            }
        }
        Flow::Continue
    }

    /// 입력창이 가로챈 앱 동작 하나(원본 `InputController`의 `actionRegistry` 콜백). 이 실행기에 없는 기능은 알림만 낸다.
    fn on_key_action(&mut self, id: &'static str, busy: bool) -> Flow {
        use super::commands::Cmd;
        match id {
            "app.model.select" => self.cmds.push_back(Cmd::ModelSelector { temporary: false }),
            "app.model.selectTemporary" => self.cmds.push_back(Cmd::ModelSelector { temporary: true }),
            "app.session.new" => self.cmds.push_back(Cmd::New),
            "app.session.tree" | "app.session.fork" => self.cmds.push_back(Cmd::KeyGated(id)),
            "app.session.resume" => self.cmds.push_back(Cmd::SessionSelector),
            "app.queue.togglePane" => self.toggle_queue_pane(),
            // 원본 `app.transcript.browse`(기본 키 없음): `/transcript`와 같은 창. 가용성(`session.messages.length > 0`)은 실행기가 본다.
            "app.transcript.browse" => self.cmds.push_back(Cmd::KeyGated(id)),
            // 원본 `app.transcript.prevTurn`·`nextTurn`: 이전/다음 사용자 턴을 화면 맨 위로 맞춘다. 목표가 없으면 아무 일도 하지 않는다.
            "app.transcript.prevTurn" => self.jump_transcript_turn(-1),
            "app.transcript.nextTurn" => self.jump_transcript_turn(1),
            "app.jobs.open" => self.cmds.push_back(Cmd::Monitors),
            "app.tool.backgroundFold" => self.handle_foreground_tool_background_fold(),
            "app.message.followUp" => return self.on_queue(busy),
            "app.clipboard.copyPrompt" => {
                // 원본 가용성: 입력창 글이 있어야 한다(없으면 조용히 아무것도 안 한다).
                let text = self.editor.borrow().inner.get_text();
                if !text.is_empty() {
                    self.copy_editor_text(&text, "Copied: ");
                }
            }
            "app.clipboard.copyLine" => {
                let (line, _) = self.editor.borrow().inner.get_cursor();
                let text = self.editor.borrow().inner.get_lines().get(line).cloned().unwrap_or_default();
                if text.is_empty() {
                    self.shared.chat.borrow_mut().show_status("Nothing to copy");
                } else {
                    self.copy_editor_text(&text, "Copied line: ");
                }
            }
            "app.clipboard.pasteImage" => self.handle_image_paste(),
            other if self.handle_app_key(other) => {}
            other => self.shared.chat.borrow_mut().show_warning(&format!("{} is not available in this build", unavailable_name(other))),
        }
        Flow::Continue
    }

    /// 원본 `handleCopyPrompt`·`handleCopyCurrentLine`의 복사와 알림(앞 30자 미리보기).
    fn copy_editor_text(&mut self, text: &str, label: &str) {
        match super::cmd_session::copy_to_clipboard(self, text) {
            Ok(_) => {
                let sanitized = gjc_core::sanitize_text(text);
                let units: Vec<u16> = sanitized.encode_utf16().collect();
                let preview = if units.len() > 30 { format!("{}...", String::from_utf16_lossy(&units[..30])) } else { sanitized };
                self.shared.chat.borrow_mut().show_status(&format!("{label}{preview}"));
            }
            Err(_) => self.shared.chat.borrow_mut().show_warning("Failed to copy to clipboard"),
        }
    }

    /// 원본 `editor.onChange`: 입력 맨 앞 글자로 쉘·파이썬 모드를 가른다.
    fn on_change(&mut self, text: &str) {
        self.reset_escape_gestures();
        let trimmed = text.trim_start();
        let (bash, no_ctx, python) = (trimmed.starts_with('!'), trimmed.starts_with("!!"), trimmed.starts_with('$') && !trimmed.starts_with("${"));
        if (bash, no_ctx, python) != (self.bash_mode, self.bash_no_context, self.python_mode) {
            self.bash_mode = bash;
            self.bash_no_context = no_ctx;
            self.python_mode = python;
            self.update_chrome();
        }
    }

    fn on_escape(&mut self, busy: bool) {
        if let Some(b) = &self.bash {
            b.job.cancel();
            self.reset_escape_gestures();
            return;
        }
        // 원본: 압축이 도는 동안 Esc는 `abortCompaction`만 한다(`editor.onEscape` 교체). 대기열은 그대로 두고 압축이 끝난 뒤 흘려보낸다.
        if self.shared.compacting.get() {
            self.reset_escape_gestures();
            self.cancel.cancel();
            return;
        }
        // 원본 `auto_retry_start`의 `editor.onEscape` 교체: 첫 Esc는 백오프를 건너뛰어 즉시 재시도, 두 번째는 재시도를 중단한다.
        if self.shared.retry_pending() {
            self.reset_escape_gestures();
            match self.shared.retry_esc_stage.get() {
                0 => {
                    self.shared.retry_esc_stage.set(1);
                    self.shared.retry_gate.retry_now();
                }
                _ => {
                    self.shared.retry_esc_stage.set(0);
                    self.shared.retry_gate.abort_retry();
                }
            }
            return;
        }
        if busy {
            self.on_busy_interrupt();
            return;
        }
        let text = self.editor.borrow().inner.get_text();
        let now = Instant::now();
        if !self.bash_mode && !self.python_mode && !text.trim().is_empty() {
            self.last_escape = None;
            match &self.draft_clear {
                Some((at, armed)) if now.duration_since(*at) < DRAFT_CLEAR_WINDOW && *armed == text => {
                    self.editor.borrow_mut().inner.set_text("");
                    self.draft_clear = None;
                }
                _ => {
                    self.draft_clear = Some((now, text));
                    self.shared.chat.borrow_mut().show_status("press Esc again to clear");
                }
            }
            return;
        }
        if text.trim().is_empty() {
            self.draft_clear = None;
            match self.last_escape {
                Some(at) if now.duration_since(at) < EMPTY_ESCAPE_WINDOW => {
                    self.shared.chat.borrow_mut().show_warning("Session tree selector is not available in this build");
                    self.last_escape = None;
                }
                _ => self.last_escape = Some(now),
            }
        }
    }

    /// 원본 `#handlePendingSteerInterrupt`: 앞 Esc가 steer를 조용히 이어받게 해 두었는데 줄에 steer가 또 남아 있으면, 이번 Esc는 줄을 입력창으로
    /// 돌려놓고 끊는다. 줄에 steer가 없으면 표지만 내리고 다음 처리로 넘어간다.
    fn handle_pending_steer_interrupt(&mut self) -> bool {
        if !self.steer_consume_pending {
            return false;
        }
        self.reset_escape_gestures();
        self.steer_consume_pending = false;
        if !lock(&self.shared.queues).has_visible_steer() {
            return false;
        }
        self.restore_queued_messages_to_editor(true);
        true
    }

    /// 모델이 도는 중 Esc(원본 `onEscape`의 `#handlePendingSteerInterrupt`→`#handleCancellableWorkEscape`의 steer·streaming 가지):
    /// 줄에 선 steer가 있으면 처음 한 번은 조용히 끊고 줄을 지켜 그 입력으로 이어 간다(steer-on-interrupt), 아니면 줄을 입력창으로 돌려놓고 끊는다.
    fn on_busy_interrupt(&mut self) {
        if self.handle_pending_steer_interrupt() {
            return;
        }
        self.reset_escape_gestures();
        if !self.steer_consume_pending && lock(&self.shared.queues).has_visible_steer() {
            self.steer_consume_pending = true;
            lock(&self.shared.queues).keep_local_on_cancel = true;
            self.shared.chat.borrow().silent_abort.set(true);
            self.cancel.cancel();
            return;
        }
        self.restore_queued_messages_to_editor(true);
    }

    /// 원본 `restoreQueuedMessagesToEditor`: 줄에 선 입력을 모두 비우고 steer, follow-up 차례로 현재 입력 글 앞에 붙여 입력창에 되돌린다.
    /// `abort`이면 이어서 도는 실행을 끊는다. 되돌린 수를 돌려준다.
    pub(super) fn restore_queued_messages_to_editor(&mut self, abort: bool) -> usize {
        let mut queued: Vec<String> = lock(&self.shared.queues).drain_texts();
        queued.extend(std::mem::take(&mut *self.shared.compaction_queue.borrow_mut()).into_iter().map(|e| e.text));
        if !queued.is_empty() {
            let current = self.editor.borrow().inner.get_text();
            let combined = [queued.join("\n\n"), current].into_iter().filter(|t| !t.trim().is_empty()).collect::<Vec<_>>().join("\n\n");
            self.editor.borrow_mut().inner.set_text(&combined);
        }
        self.shared.update_pending();
        if abort {
            self.cancel.cancel();
        }
        queued.len()
    }

    fn on_ctrl_c(&mut self) -> Flow {
        // 원본 전역 clear 리스너도 먼저 `#handlePendingSteerInterrupt`를 부른다: 쉴 때의 Ctrl+C가 남은 표지를 내린다.
        if self.handle_pending_steer_interrupt() {
            return Flow::Continue;
        }
        let now = Instant::now();
        if self.last_sigint.is_some_and(|t| now.duration_since(t) < DOUBLE_CTRL_C_WINDOW) {
            return Flow::Exit;
        }
        self.editor.borrow_mut().inner.set_text("");
        self.bash_mode = false;
        self.bash_no_context = false;
        self.python_mode = false;
        self.update_chrome();
        self.last_sigint = Some(now);
        Flow::Continue
    }

    /// 원본 `handleFollowUp`: 입력창 글을 다음 차례 메시지로 세운다. 쉬는 중이면 그냥 보낸다.
    fn on_queue(&mut self, busy: bool) -> Flow {
        let text = self.editor.borrow().inner.get_text().trim().to_string();
        if text.is_empty() {
            return Flow::Continue;
        }
        // 원본 `handleFollowUp`: 압축 중이면 압축 대기열에 follow-up으로 쌓는다(다른 어떤 갈래보다 먼저).
        if self.shared.compacting.get() {
            self.queue_compaction_message(text, false);
            return Flow::Continue;
        }
        if let Some(flow) = self.invoke_skill_command(&text, busy, true) {
            return flow;
        }
        self.editor.borrow_mut().inner.add_to_history(&text);
        self.editor.borrow_mut().inner.set_text("");
        if busy {
            lock(&self.shared.queues).push_follow_sequential(user_message(self.file_commands.expand(&text), Vec::new()));
            self.shared.update_pending();
            Flow::Continue
        } else {
            Flow::Run(text, Vec::new())
        }
    }

    fn on_submit(&mut self, raw: &str, busy: bool) -> Flow {
        let text = raw.trim().to_string();
        if text.is_empty() {
            return Flow::Continue;
        }
        // 원본 `#visiblePendingImagesForText`: 글의 `[image N]`이 가리키는 붙인 이미지만 보낸다. 제출한 입력창의 이미지는 비운다.
        let images = visible_images(&self.pending_images, &text);
        self.pending_images.clear();
        // 원본 `submitText`: 내장 명령보다 먼저 확장 `input` 처리기에 글을 넘긴다(`/btw` 갈래는 위 `intercept`가 이미 가져갔다).
        if let Some(rx) = self.extensions.as_ref().and_then(|e| e.input_request(&text, &images)) {
            self.pending_input = Some((text, images, rx));
            return Flow::Continue;
        }
        self.submit_text(text, images, busy)
    }

    /// 원본 `emitInput` 결과 처리: handled면 글을 `extension-input-result` 상자로 보이고 끝내며, 바뀐 글은 그대로 제출을 잇는다.
    fn finish_input(&mut self, text: String, images: Vec<gjc_core::message::ImageContent>, outcome: crate::extension::InputOutcome, busy: bool) -> Flow {
        use crate::extension::InputOutcome;
        let text = match outcome {
            InputOutcome::Handled(shown) => {
                let shown = shown.map(|t| gjc_core::sanitize::sanitize_text(&t).trim().to_string()).unwrap_or_default();
                if !shown.is_empty() {
                    self.shared.chat.borrow_mut().rebuild_custom("extension-input-result", &serde_json::Value::String(shown), true, None);
                    self.dirty.set(true);
                }
                return Flow::Continue;
            }
            InputOutcome::Text(changed, replaced) => (changed.trim().to_string(), replaced.unwrap_or(images)),
            InputOutcome::Unchanged => (text, images),
        };
        let (text, images) = text;
        if text.is_empty() {
            return Flow::Continue;
        }
        self.submit_text(text, images, busy)
    }

    /// `images`는 확장 `input` 처리기가 붙인 이미지다(이 실행기에는 입력창 이미지 붙여넣기가 없다). 프롬프트·줄에 서는 메시지에 실린다.
    fn submit_text(&mut self, text: String, images: Vec<gjc_core::message::ImageContent>, busy: bool) -> Flow {
        let submitted_bash = self.bash_mode;
        let submitted_no_ctx = self.bash_no_context;
        if let Some((name, args)) = slash::parse(&text)
            && let Some(canon) = slash::builtin_name(&name)
        {
            self.editor.borrow_mut().inner.add_to_history(&text);
            if canon == "exit" {
                return Flow::Exit;
            }
            return self.run_builtin(canon, &args);
        }
        // 원본 `submitText`: 내장 명령 다음은 스킬 명령이다. 모델이 도는 중이면 `busyPromptMode`대로 steer·follow-up으로 세운다.
        if let Some(flow) = self.invoke_skill_command(&text, busy, self.busy_queue_mode) {
            return flow;
        }
        let explicit = text.starts_with('!');
        if submitted_bash || explicit {
            let no_ctx = text.starts_with("!!") || (!explicit && submitted_no_ctx);
            let command = if let Some(rest) = text.strip_prefix("!!") { rest.trim() } else if explicit { text[1..].trim() } else { text.as_str() }.to_string();
            let history = if explicit { text.clone() } else { format!("{}{text}", if no_ctx { "!!" } else { "!" }) };
            if !command.is_empty() {
                if self.bash.is_some() {
                    self.shared.chat.borrow_mut().show_warning("A bash command is already running. Press Esc to cancel it first.");
                    self.editor.borrow_mut().inner.set_text(&text);
                    self.bash_mode = true;
                    self.bash_no_context = text.starts_with("!!");
                    self.update_chrome();
                    return Flow::Continue;
                }
                self.editor.borrow_mut().inner.add_to_history(&history);
                self.start_bash(&command, no_ctx, busy);
                self.bash_mode = false;
                self.bash_no_context = false;
                self.update_chrome();
                return Flow::Continue;
            }
        }
        if text.starts_with('$') && !text.starts_with("${") && !text.trim_start_matches('$').trim().is_empty() {
            self.editor.borrow_mut().inner.add_to_history(&text);
            self.shared.chat.borrow_mut().show_warning("Python execution is not available in this build");
            return Flow::Continue;
        }
        self.editor.borrow_mut().inner.add_to_history(&text);
        // 원본 `submitText`의 "Queue input during compaction": 압축 중 입력은 `busyPromptMode`와 상관없이 steer로 압축 대기열에 쌓는다.
        if self.shared.compacting.get() {
            if !images.is_empty() {
                self.shared.chat.borrow_mut().show_status("Compaction in progress. Retry after it completes to send images.");
                return Flow::Continue;
            }
            self.queue_compaction_message(text, true);
            return Flow::Continue;
        }
        // 원본 `prompt()`의 확장 명령: 파일 명령을 펼치기 전에, 모델이 도는 중에도 바로 실행한다(실행은 열지 않는다).
        if let Some(extensions) = self.extensions.clone()
            && let Some((name, args)) = extensions.match_command(&text)
        {
            // 원본 `#tryExecuteExtensionCommand`: 이미지가 붙은 명령은 실행하지 않고 던진다(쉴 때 제출 루프가 오류로 보인다).
            if !images.is_empty() {
                // 쉴 때는 원본 `startPendingSubmission`이 이미지 표지 달린 사용자 메시지를 먼저 그린다.
                if !busy {
                    let mimes: Vec<&str> = images.iter().map(|i| i.mime_type.as_str()).collect();
                    self.shared.chat.borrow_mut().add_user_message(&super::chat::with_image_markers(&text, &mimes), false);
                }
                self.shared.chat.borrow_mut().show_error("Local slash commands do not accept image attachments.");
                self.dirty.set(true);
                return Flow::Continue;
            }
            // 쉴 때는 원본 `startPendingSubmission`처럼 사용자 메시지를 먼저 그린다(명령은 세션에 메시지를 남기지 않아 그대로 남는다).
            if !busy {
                self.shared.chat.borrow_mut().add_user_message(&text, false);
                self.dirty.set(true);
            }
            extensions.spawn_command(&name, args);
            return Flow::Continue;
        }
        if busy {
            // 원본 `prompt()`는 줄 세우기 전에 파일 명령·프롬프트 템플릿을 펼친다.
            let text = self.file_commands.expand(&text);
            if self.busy_queue_mode {
                lock(&self.shared.queues).push_follow_sequential(user_message(text, images));
            } else {
                lock(&self.shared.queues).push_steer_sequential(user_message(text, images));
            }
            self.shared.update_pending();
            return Flow::Continue;
        }
        Flow::Run(text, images)
    }

    /// 원본 `#invokeSkillCommand`: 알려진 `/skill:<이름>`이 있으면 입력을 기록에 넣고 비운 뒤 스킬 메시지를 만든다.
    /// 쉬는 중이면 실행을 열고(`Flow::RunSkill`), 도는 중이면 `follow`에 따라 follow-up·steer 줄에 세운다. 스킬이 아니면 `None`.
    fn invoke_skill_command(&mut self, text: &str, busy: bool, follow: bool) -> Option<Flow> {
        let invocations = super::skill_cmd::parse(text, &self.skill_commands);
        if invocations.is_empty() {
            return None;
        }
        self.editor.borrow_mut().inner.add_to_history(text);
        self.editor.borrow_mut().inner.set_text("");
        let mut messages = Vec::new();
        for invocation in &invocations {
            match gjc_tools::skill::invocation_prompt(invocation.skill, &invocation.args) {
                Ok(prompt) => messages.push(crate::runtime::skill_prompt_message(prompt, gjc_core::now_ms())),
                Err(e) => {
                    self.shared.chat.borrow_mut().show_error(&format!("Failed to load skill: {e}"));
                    return Some(Flow::Continue);
                }
            }
        }
        if !busy {
            return Some(Flow::RunSkill(messages));
        }
        let mut queues = lock(&self.shared.queues);
        for message in messages {
            if follow { queues.push_follow_sequential(message) } else { queues.push_steer_sequential(message) }
        }
        drop(queues);
        self.shared.update_pending();
        Some(Flow::Continue)
    }

    /// 원본 `handleBashCommand`: 쉬는 중이면 대화에, 모델이 도는 중이면 대기 영역에 블록을 둔다.
    fn start_bash(&mut self, command: &str, exclude_from_context: bool, deferred: bool) {
        let env = |k: &str| std::env::var(k).ok();
        let comp = Rc::new(RefCell::new(BashExecutionComponent::new(command, self.shared.scheduler.clone(), self.shared.request.clone(), exclude_from_context, &env, self.now_ms())));
        if deferred {
            self.shared.pending_bash.borrow_mut().push(comp.clone());
            self.shared.update_pending();
        } else {
            let mut chat = self.shared.chat.borrow_mut();
            chat.active_bash = Some(comp.clone());
            chat.add(comp.clone());
        }
        let session_id = self.status_data.borrow().session.session_id.clone();
        let job = crate::user_bash::spawn(command, &self.cwd, session_id.as_deref());
        self.bash = Some(ActiveBash { job, comp, collector: Some(crate::user_bash::Collector::new()), command: command.to_string(), exclude_from_context });
        self.dirty.set(true);
    }
}

impl App {
    /// 원본 `handleImagePaste`: 클립보드 이미지를 붙인 이미지에 더하고 입력창에 `[image N] ` 자리표시를 넣는다.
    fn handle_image_paste(&mut self) {
        // 원본 `#clearPendingImagesIfPlaceholdersRemoved`: 자리표시가 다 지워진 입력창의 이미지는 버린다(번호가 1부터 다시 선다).
        if super::chat::image_reference_numbers(&self.editor.borrow().inner.get_text()).is_empty() {
            self.pending_images.clear();
        }
        let image = match read_clipboard_image() {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                self.shared.chat.borrow_mut().show_status("No image in clipboard. Use #paste-image, paste a copied image, or attach an image file with @path/to/image.png.");
                return;
            }
            Err(()) => {
                self.shared.chat.borrow_mut().show_status("Failed to read clipboard");
                return;
            }
        };
        let (bytes, mime) = match crate::print::image_mime(&image.0) {
            Some(mime) => (image.0, mime),
            None => {
                self.shared.chat.borrow_mut().show_status(&format!("Unsupported clipboard image format: {}", image.1));
                return;
            }
        };
        let auto_resize = gjc_session::Settings::load(&self.paths, &self.cwd).get_bool("images.autoResize").unwrap_or(true);
        let (bytes, mime) = if auto_resize {
            let fitted = gjc_tools::image_resize::fit(bytes, mime);
            (fitted.bytes, fitted.mime)
        } else {
            (bytes, mime)
        };
        use base64::Engine as _;
        self.pending_images.push(gjc_core::message::ImageContent { data: base64::engine::general_purpose::STANDARD.encode(&bytes), mime_type: mime.to_string() });
        let placeholder = format!("[image {}] ", self.pending_images.len());
        self.editor.borrow_mut().inner.insert_text(&placeholder);
        self.dirty.set(true);
    }
}

/// 원본 `#visiblePendingImagesForText`: 글이 `[image N]`으로 가리킨 붙인 이미지를 처음 가리킨 차례로 한 번씩.
fn visible_images(pending: &[gjc_core::message::ImageContent], text: &str) -> Vec<gjc_core::message::ImageContent> {
    let mut seen = Vec::new();
    let mut images = Vec::new();
    for n in super::chat::image_reference_numbers(text) {
        if (1..=pending.len()).contains(&n) && !seen.contains(&n) {
            seen.push(n);
            images.push(pending[n - 1].clone());
        }
    }
    images
}

/// 클립보드의 이미지(바이트, 알린 형식). 원본은 네이티브 클립보드로 읽는다. 여기서는 Wayland(`wl-paste`)·X11(`xclip`)
/// 클립보드에 이미지 형식이 있으면 읽는다. 표시 서버가 없는 터미널(ssh·tmux)에는 클립보드가 없어 `None`이다.
fn read_clipboard_image() -> Result<Option<(Vec<u8>, String)>, ()> {
    let run = |program: &str, args: &[&str]| std::process::Command::new(program).args(args).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).output();
    let pick = |types: &str| types.lines().map(str::trim).find(|t| t.starts_with("image/")).map(str::to_string);
    if std::env::var_os("WAYLAND_DISPLAY").is_some()
        && let Ok(listed) = run("wl-paste", &["--list-types"])
    {
        let Some(kind) = pick(&String::from_utf8_lossy(&listed.stdout)) else { return Ok(None) };
        let read = run("wl-paste", &["--no-newline", "--type", &kind]).map_err(|_| ())?;
        return if read.status.success() { Ok(Some((read.stdout, kind))) } else { Err(()) };
    }
    if std::env::var_os("DISPLAY").is_some()
        && let Ok(listed) = run("xclip", &["-selection", "clipboard", "-t", "TARGETS", "-o"])
    {
        let Some(kind) = pick(&String::from_utf8_lossy(&listed.stdout)) else { return Ok(None) };
        let read = run("xclip", &["-selection", "clipboard", "-t", &kind, "-o"]).map_err(|_| ())?;
        return if read.status.success() { Ok(Some((read.stdout, kind))) } else { Err(()) };
    }
    Ok(None)
}

/// 이 실행기에 없는 앱 동작의 알림에 쓰는 이름.
fn unavailable_name(id: &str) -> &'static str {
    match id {
        "app.irc.sidebar.toggle" => "IRC sidebar",
        "app.plan.toggle" => "Plan mode toggle",
        "app.stt.toggle" => "Speech-to-text",
        "app.session.observe" => "Subagent observer",
        "app.jobs.open" => "Jobs overlay",
        "app.tasks.toggle" => "Tasks pane",
        _ => "This action",
    }
}

#[cfg(test)]
mod tests {
    use super::visible_images;
    use gjc_core::message::ImageContent;

    #[test]
    fn visible_images_follow_first_reference_order_once() {
        let image = |mime: &str| ImageContent { data: "x".into(), mime_type: mime.into() };
        let pending = [image("image/png"), image("image/jpeg"), image("image/gif")];
        let mimes = |text: &str| visible_images(&pending, text).into_iter().map(|i| i.mime_type).collect::<Vec<_>>();
        // 처음 가리킨 차례로 한 번씩, 범위 밖 번호와 `[image 0]`은 버린다.
        assert_eq!(mimes("[image 3] then [image 1] [image 3] [image 9] [image 0]"), ["image/gif", "image/png"]);
        assert!(mimes("no refs").is_empty());
        assert!(visible_images(&[], "[image 1]").is_empty());
    }
}

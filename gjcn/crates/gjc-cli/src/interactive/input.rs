//! 입력창 동작 처리(원본 `controllers/input-controller.ts`의 `onEscape`·`handleCtrlC`·`submitText`·`handleFollowUp`·`handleDequeue`).
//!
//! 생각 단계·역할 모델 순환, 생각 블록 보이기, 기록 검색, 명령 팔레트, 외부 편집기, 일시 정지는 `key_actions.rs`가 맡는다.
//! Wave 2 패리티: `#7865` Esc steer 재무장, `#8065` 스킬 이미지 첨부·미첨부 참조 거절·`/btw` 이미지 거절·복원 이미지 무효화,
//! `#8139` / `393f8573e9` / `623a473e9b` 세션 리셋 확장 우회 및 `branch_generation` 펜싱,
//! `1b19bd0d7d` 스마트 붙여넣기(macOS Finder 파일 URL → 비트맵 → 텍스트), 빈 괄호 붙여넣기 이미지 폴백.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gjc_core::message::{CustomMeta, ImageContent, Message, UserContent, UserContentBlock, UserMessage};
use gjc_ui::components::bash_execution::BashExecutionComponent;

use super::app::lock;
use super::commands::Cmd;
use super::driver::{ActiveBash, App, Flow, FollowUpClaim, PendingInputSubmission, SubmittedDraft};
use super::editor::Action;
use super::slash;
use crate::clipboard::PastedImagePathParseResult;
use crate::print::user_message;

const DRAFT_CLEAR_WINDOW: Duration = Duration::from_millis(800);
const EMPTY_ESCAPE_WINDOW: Duration = Duration::from_millis(500);
const DOUBLE_CTRL_C_WINDOW: Duration = Duration::from_millis(500);
const MAX_PASTED_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

/// Whether a queued action should bypass a pending extension `input` call (`#8139`, `393f8573e9`).
fn is_pending_input_bypass_action(action: &Action) -> bool {
    match action {
        Action::Exit | Action::Escape | Action::InterruptBusy | Action::Clear => true,
        Action::Submit(raw) => slash::is_session_reset_slash_command(raw),
        _ => false,
    }
}

/// Whether `action` resets or exits the current session (invalidating any pending extension input).
fn is_session_reset_action(action: &Action) -> bool {
    match action {
        Action::Exit => true,
        Action::Submit(raw) => slash::is_session_reset_slash_command(raw),
        _ => false,
    }
}

/// Whether `text` is a local command (builtin slash, shell, or python) rather than model-bound input.
/// Note: bash-prefixed inline `/skill:` or plain `/skill:` is model-bound (`#8065`).
fn is_local_command_input(text: &str, submitted_bash_mode: bool, skills: &[super::skill_cmd::SkillCommand]) -> bool {
    if let Some((name, _)) = slash::parse(text)
        && slash::builtin_name(&name).is_some()
    {
        return true;
    }
    if !super::skill_cmd::parse(text, skills).is_empty() {
        return false;
    }
    submitted_bash_mode
        || text.starts_with('!')
        || (text.starts_with('$') && !text.starts_with("${"))
}

/// Build a `skill-prompt` custom message carrying interleaved `[image N]` + image blocks when
/// pasted images are referenced by the skill arguments (`#8065`).
pub(super) fn build_skill_prompt_message(
    prompt: gjc_tools::skill::SkillPromptMessage,
    referenced_images: &[(usize, ImageContent)],
    timestamp: u64,
) -> Message {
    if referenced_images.is_empty() {
        return crate::runtime::skill_prompt_message(prompt, timestamp);
    }
    let mut blocks = Vec::with_capacity(1 + referenced_images.len() * 2);
    blocks.push(UserContentBlock::text(prompt.content));
    for (num, image) in referenced_images {
        blocks.push(UserContentBlock::text(format!("[image {num}]")));
        blocks.push(UserContentBlock::Image(image.clone()));
    }
    Message::User(UserMessage {
        provider_payload: None,
        content: UserContent::Blocks(blocks),
        synthetic: None,
        custom: Some(Box::new(CustomMeta {
            custom_type: "skill-prompt".into(),
            display: true,
            details: Some(prompt.details),
        })),
        attribution: Some("user".into()),
        timestamp,
    })
}

/// Return unique `(placeholder_number, image)` pairs in first-reference order for valid `[image N]`
/// placeholders in `text` (`#8065`, skipping `source="..."` spans).
pub(super) fn referenced_images_for_text(
    text: &str,
    pending: &[ImageContent],
) -> Vec<(usize, ImageContent)> {
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for n in super::chat::image_reference_numbers(text) {
        if (1..=pending.len()).contains(&n) && !seen.contains(&n) {
            seen.push(n);
            out.push((n, pending[n - 1].clone()));
        }
    }
    out
}

/// 원본 `#visiblePendingImagesForText`: 글이 `[image N]`으로 가리킨 붙인 이미지를 처음 가리킨 차례로 한 번씩.
fn visible_images(pending: &[ImageContent], text: &str) -> Vec<ImageContent> {
    referenced_images_for_text(text, pending)
        .into_iter()
        .map(|(_, image)| image)
        .collect()
}

/// Return the first `[image N]` number in `text` that does not map to an attached image in `pending`.
pub(super) fn first_unattached_image_number(text: &str, pending: &[ImageContent]) -> Option<usize> {
    super::chat::image_reference_numbers(text)
        .into_iter()
        .find(|&n| n == 0 || n > pending.len())
}

/// Detect iTerm Gajae Pet drag-and-drop temp paste so dragging the pet image does not attach junk.
fn is_iterm_pet_drag_paste(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.contains("gjc-pet-") && trimmed.ends_with(".png")
}

impl App {
    /// Restore a refused/aborted draft + pending images into the composer only if the composer is
    /// currently empty (so newer typing/attachments are never overwritten).
    pub(super) fn hand_back_draft(&mut self, text: &str, images: Vec<ImageContent>) {
        if !self.editor.borrow().inner.get_text().is_empty() || !self.pending_images.is_empty() {
            return;
        }
        if !text.is_empty() {
            self.editor.borrow_mut().inner.set_text(text);
        }
        if !images.is_empty() {
            self.pending_images = images;
        }
        self.dirty.set(true);
    }

    /// `#8065`: Restored queued messages only preserve text, not binary attachments.
    /// Clear stale `pending_images` and warn if the restored text references `[image N]`.
    pub(super) fn invalidate_images_for_restored_text(&mut self, restored_text: &str) {
        self.pending_images.clear();
        if !super::chat::image_reference_numbers(restored_text).is_empty() {
            self.shared.chat.borrow_mut().show_warning(
                "A restored message names an image that was not restored. Paste the image again.",
            );
            self.dirty.set(true);
        }
    }

    /// `#8065`: Reject any `[image N]` placeholder whose index has no attached image.
    /// Returns `true` when rejected.
    fn reject_unattached_image_references(
        &mut self,
        text: &str,
        pending_images: &[ImageContent],
        restore_if_empty: bool,
    ) -> bool {
        let Some(missing) = first_unattached_image_number(text, pending_images) else {
            return false;
        };
        if restore_if_empty && self.editor.borrow().inner.get_text().trim().is_empty() {
            self.editor.borrow_mut().inner.set_text(text);
        }
        self.shared.chat.borrow_mut().show_error(&format!(
            "[image {missing}] has no attached image. Paste the image again or remove the placeholder."
        ));
        self.dirty.set(true);
        true
    }

    /// `#8065`: `/btw` side chat takes text only. Refuse when `text` references an image or
    /// `pending_images` is non-empty, preserving the draft in the composer.
    pub(super) fn reject_images_for_btw(&mut self, text: &str) -> bool {
        if self.reject_unattached_image_references(text, &self.pending_images.clone(), true) {
            return true;
        }
        if !self.pending_images.is_empty() || !super::chat::image_reference_numbers(text).is_empty() {
            if self.editor.borrow().inner.get_text().trim().is_empty() {
                self.editor.borrow_mut().inner.set_text(text);
            }
            self.shared.chat.borrow_mut().show_error(
                "The /btw side chat takes text only. Close it or remove the [image N] reference.",
            );
            self.dirty.set(true);
            return true;
        }
        false
    }

    fn is_steer_consume_pending(&self) -> bool {
        let key = self.current_session_key();
        self.shared.steer_consume_session.borrow().as_deref() == Some(key.as_str())
    }

    fn begin_steer_consume(&self) {
        *self.shared.steer_consume_session.borrow_mut() = Some(self.current_session_key());
    }

    fn end_steer_consume(&self) {
        self.shared.steer_consume_session.borrow_mut().take();
    }

    fn record_interrupt(&mut self) {
        let key = self.current_session_key();
        let entry = self.interrupt_counts.entry(key).or_insert(0);
        *entry = entry.saturating_add(1);
    }

    fn current_interrupt_count(&self) -> u64 {
        let key = self.current_session_key();
        self.interrupt_counts.get(&key).copied().unwrap_or(0)
    }

    /// 쌓인 입력창 동작을 처리한다. 새 실행이나 종료가 나오면 남은 동작은 그대로 두고 돌려준다.
    /// `#8139`: 확장 `input` 처리기가 응답을 기다리는 중에도 `/clear`·`/new`·`/drop`·`/exit`·`/quit` 및 Esc/Ctrl+C는 우회해 즉시 실행된다.
    pub(super) fn drain_actions(&mut self, busy: bool) -> Flow {
        if self.pending_input.is_some() {
            let poll = self.pending_input.as_ref().map(|p| p.rx.try_recv());
            match poll {
                Some(Ok(outcome)) => {
                    if let Some(sub) = self.pending_input.take() {
                        let flow = self.finish_input(sub, outcome, busy);
                        if !matches!(flow, Flow::Continue) {
                            return flow;
                        }
                    }
                }
                Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                    if let Some(sub) = self.pending_input.take() {
                        let flow = self.finish_input(sub, crate::extension::InputOutcome::Unchanged, busy);
                        if !matches!(flow, Flow::Continue) {
                            return flow;
                        }
                    }
                }
                Some(Err(std::sync::mpsc::TryRecvError::Empty)) | None => {
                    // #8139: Do not stall session resets or interrupts behind a pending extension `input` call.
                    let bypass_idx = self
                        .actions
                        .borrow()
                        .iter()
                        .position(is_pending_input_bypass_action);
                    if let Some(idx) = bypass_idx {
                        let action = self.actions.borrow_mut().remove(idx);
                        if let Some(action) = action {
                            if is_session_reset_action(&action) {
                                self.pending_input = None;
                            }
                            let flow = self.on_action(action, busy);
                            if !matches!(flow, Flow::Continue) {
                                return flow;
                            }
                        }
                    }
                    return Flow::Continue;
                }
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
                if !(has_text && (busy || self.shared.compacting.get() || self.bash.is_some())) {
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
            Action::PasteText(text) => self.handle_text_paste(text),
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
            "app.clipboard.pasteText" => self.handle_paste_text(),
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
        // Clear pending images once all `[image N]` placeholders are edited away (skip empty
        // buffer because Editor clears text immediately before emitting Submit).
        if !text.is_empty()
            && !self.pending_images.is_empty()
            && super::chat::image_reference_numbers(text).is_empty()
        {
            self.pending_images.clear();
        }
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
            self.record_interrupt();
            self.reset_escape_gestures();
            return;
        }
        // 원본: 압축이 도는 동안 Esc는 `abortCompaction`만 한다(`editor.onEscape` 교체). 대기열은 그대로 두고 압축이 끝난 뒤 흘려보낸다.
        if self.shared.compacting.get() {
            self.record_interrupt();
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
                    self.record_interrupt();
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
                    self.pending_images.clear();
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
                    self.cmds.push_back(Cmd::KeyGated("app.session.tree"));
                    self.last_escape = None;
                }
                _ => self.last_escape = Some(now),
            }
        }
    }

    /// 원본 `#handlePendingSteerInterrupt`: 앞 Esc가 steer를 조용히 이어받게 해 두었는데 줄에 steer가 또 남아 있으면, 이번 Esc는 줄을 입력창으로
    /// 돌려놓고 끊는다. 줄에 steer가 없으면 표지만 내리고 다음 처리로 넘어간다.
    fn handle_pending_steer_interrupt(&mut self) -> bool {
        if !self.is_steer_consume_pending() {
            return false;
        }
        self.reset_escape_gestures();
        self.end_steer_consume();
        if !lock(&self.shared.queues).has_visible_steer() {
            return false;
        }
        self.record_interrupt();
        self.restore_queued_messages_to_editor(true);
        true
    }

    /// 모델이 도는 중 Esc(원본 `onEscape`의 `#handlePendingSteerInterrupt`→`#handleCancellableWorkEscape`의 steer·streaming 가지):
    /// 줄에 선 steer가 있으면 처음 한 번은 조용히 끊고 줄을 지켜 그 입력으로 이어 간다(steer-on-interrupt), 아니면 줄을 입력창으로 돌려놓고 끊는다.
    /// `#7865`: `steer_consume_session`은 다음 턴 `AgentEvent::AgentStart`에서 자동으로 풀려 다음 steer에서도 다시 무장된다.
    fn on_busy_interrupt(&mut self) {
        if self.handle_pending_steer_interrupt() {
            return;
        }
        self.reset_escape_gestures();
        self.record_interrupt();
        if !self.is_steer_consume_pending() && lock(&self.shared.queues).has_visible_steer() {
            self.begin_steer_consume();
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
            let queued_text = queued.join("\n\n");
            // #8065: restored queued text does not carry original attachments.
            self.invalidate_images_for_restored_text(&queued_text);
            let current = self.editor.borrow().inner.get_text();
            let combined = [queued_text, current].into_iter().filter(|t| !t.trim().is_empty()).collect::<Vec<_>>().join("\n\n");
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
        self.pending_images.clear();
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
        let snapshot_images = self.pending_images.clone();
        if self.reject_unattached_image_references(&text, &snapshot_images, false) {
            return Flow::Continue;
        }
        let images = visible_images(&snapshot_images, &text);
        // 원본 `handleFollowUp`: 압축 중이면 압축 대기열에 follow-up으로 쌓는다(다른 어떤 갈래보다 먼저).
        if self.shared.compacting.get() {
            if !images.is_empty() {
                self.shared.chat.borrow_mut().show_status("Compaction in progress. Retry after it completes to send images.");
                return Flow::Continue;
            }
            self.pending_images.clear();
            self.queue_compaction_message(text, false);
            return Flow::Continue;
        }
        // #8065: if bash is running and images are attached, wait before queueing images.
        if self.bash.is_some() && !images.is_empty() {
            self.shared.chat.borrow_mut().show_status("Wait for the running bash command to finish before sending images.");
            return Flow::Continue;
        }
        let session_key = self.current_session_key();
        let interrupts_before = self.current_interrupt_count();
        // Extension `input` hook on follow-up too, fenced by session ID + branch generation + interrupt count.
        if !is_local_command_input(&text, self.bash_mode, &self.skill_commands)
            && let Some(rx) = self.extensions.as_ref().and_then(|e| e.input_request(&text, &images))
        {
            self.follow_up_claims.insert(session_key, FollowUpClaim { interrupts_before });
            self.pending_input = Some(PendingInputSubmission {
                draft_text: text.clone(),
                text,
                images: snapshot_images,
                session_id: self.current_session_id.clone(),
                branch_generation: self.branch_generation,
                is_follow_up: true,
                interrupts_before,
                rx,
            });
            return Flow::Continue;
        }
        self.pending_images.clear();
        let draft = SubmittedDraft { text: text.clone(), images: snapshot_images.clone() };
        if let Some(flow) = self.invoke_skill_command(&text, &snapshot_images, &text, busy, true) {
            return flow;
        }
        self.editor.borrow_mut().inner.add_to_history(&text);
        self.editor.borrow_mut().inner.set_text("");
        if busy {
            lock(&self.shared.queues).push_follow_sequential(user_message(self.file_commands.expand(&text), images));
            self.shared.update_pending();
            Flow::Continue
        } else {
            Flow::Run(text, images, draft)
        }
    }

    fn on_submit(&mut self, raw: &str, busy: bool) -> Flow {
        let text = raw.trim().to_string();
        if text.is_empty() {
            return Flow::Continue;
        }
        // #8065: `/btw` takes text only — refuse before clearing pending images so the draft stays intact.
        if let Some((name, _)) = slash::parse(&text)
            && slash::builtin_name(&name) == Some("btw")
            && self.reject_images_for_btw(&text)
        {
            return Flow::Continue;
        }
        let snapshot_images = self.pending_images.clone();
        let is_local = is_local_command_input(&text, self.bash_mode, &self.skill_commands);
        // #8065: Refuse unresolved `[image N]` placeholders before extension hooks or dispatch.
        if !is_local && self.reject_unattached_image_references(&text, &snapshot_images, true) {
            return Flow::Continue;
        }
        let visible = visible_images(&snapshot_images, &text);
        self.pending_images.clear();
        // #8139: Session resets bypass pending/new extension `input` calls entirely.
        if slash::is_session_reset_slash_command(&text) {
            return self.submit_text(text.clone(), text, snapshot_images, visible, busy, false);
        }
        // 원본 `submitText`: 내장 명령보다 먼저 확장 `input` 처리기에 글을 넘긴다(`/btw` 갈래는 위 `intercept`가 이미 가져갔다).
        if let Some(rx) = self.extensions.as_ref().and_then(|e| e.input_request(&text, &visible)) {
            let interrupts_before = self.current_interrupt_count();
            self.pending_input = Some(PendingInputSubmission {
                draft_text: text.clone(),
                text,
                images: snapshot_images,
                session_id: self.current_session_id.clone(),
                branch_generation: self.branch_generation,
                is_follow_up: false,
                interrupts_before,
                rx,
            });
            return Flow::Continue;
        }
        self.submit_text(text.clone(), text, snapshot_images, visible, busy, false)
    }

    /// 원본 `emitInput` 결과 처리: handled면 글을 `extension-input-result` 상자로 보이고 끝내며, 바뀐 글은 그대로 제출을 잇는다.
    /// `#8139` / `623a473e9b`: 세션 전환 시 조용히 버리고, 가지가 바뀌었으면 원래 초안을 되돌리며 경고한다.
    fn finish_input(
        &mut self,
        sub: PendingInputSubmission,
        outcome: crate::extension::InputOutcome,
        busy: bool,
    ) -> Flow {
        use crate::extension::InputOutcome;
        let session_key = self.current_session_key();
        let claim = if sub.is_follow_up {
            self.follow_up_claims.remove(&session_key)
        } else {
            None
        };
        // New session / switch while extension was running: never deliver into successor session.
        if sub.session_id != self.current_session_id {
            return Flow::Continue;
        }
        // Branch changed while extension was running (`623a473e9b`): hand back original draft.
        if sub.branch_generation != self.branch_generation {
            self.hand_back_draft(&sub.draft_text, sub.images);
            self.shared.chat.borrow_mut().show_warning(
                "The conversation branch changed while the message was being prepared. Send it again.",
            );
            return Flow::Continue;
        }
        // Interrupt happened while follow-up extension was running (`#8065`).
        let interrupts_baseline = claim.map_or(sub.interrupts_before, |c| c.interrupts_before);
        if sub.is_follow_up && self.current_interrupt_count() > interrupts_baseline {
            self.hand_back_draft(&sub.draft_text, sub.images);
            self.shared
                .chat
                .borrow_mut()
                .show_status("Follow-up cancelled by the interrupt. The draft is still in the editor.");
            return Flow::Continue;
        }
        let (text, effective_images, visible) = match outcome {
            InputOutcome::Handled(shown) => {
                let shown = shown.map(|t| gjc_core::sanitize::sanitize_text(&t).trim().to_string()).unwrap_or_default();
                if !shown.is_empty() {
                    self.shared.chat.borrow_mut().rebuild_custom("extension-input-result", &serde_json::Value::String(shown), true, None);
                    self.dirty.set(true);
                }
                if sub.is_follow_up {
                    let current = self.editor.borrow().inner.get_text();
                    if current.trim() == sub.draft_text {
                        self.editor.borrow_mut().inner.set_text("");
                        self.pending_images.clear();
                    }
                }
                return Flow::Continue;
            }
            InputOutcome::Text(changed, replaced) => {
                let changed = changed.trim().to_string();
                let eff = replaced.unwrap_or_else(|| sub.images.clone());
                let vis = if eff.is_empty() { Vec::new() } else {
                    let v = visible_images(&eff, &changed);
                    if v.is_empty() { eff.clone() } else { v }
                };
                (changed, eff, vis)
            }
            InputOutcome::Unchanged => {
                let vis = visible_images(&sub.images, &sub.text);
                (sub.text, sub.images, vis)
            }
        };
        if text.is_empty() {
            return Flow::Continue;
        }
        if sub.is_follow_up {
            let current = self.editor.borrow().inner.get_text();
            if current.trim() == sub.draft_text {
                self.editor.borrow_mut().inner.set_text("");
                self.pending_images.clear();
            }
        }
        self.submit_text(sub.draft_text, text, effective_images, visible, busy, sub.is_follow_up)
    }

    fn submit_text(
        &mut self,
        draft_text: String,
        text: String,
        pending_images: Vec<ImageContent>,
        images: Vec<ImageContent>,
        busy: bool,
        force_follow_up: bool,
    ) -> Flow {
        let submitted_bash = self.bash_mode;
        let submitted_no_ctx = self.bash_no_context;
        if let Some((name, args)) = slash::parse(&text)
            && let Some(canon) = slash::builtin_name(&name)
        {
            if canon == "btw" && (!images.is_empty() || !super::chat::image_reference_numbers(&text).is_empty()) {
                self.hand_back_draft(&draft_text, pending_images);
                self.shared.chat.borrow_mut().show_error(
                    "The /btw side chat takes text only. Close it or remove the [image N] reference.",
                );
                return Flow::Continue;
            }
            self.editor.borrow_mut().inner.add_to_history(&text);
            if canon == "exit" {
                return Flow::Exit;
            }
            return self.run_builtin(canon, &args);
        }
        // 원본 `submitText`: 내장 명령 다음은 스킬 명령이다. 모델이 도는 중이면 `busyPromptMode`대로 steer·follow-up으로 세운다.
        let follow = force_follow_up || self.busy_queue_mode;
        if let Some(flow) = self.invoke_skill_command(&text, &pending_images, &draft_text, busy, follow) {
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
                self.hand_back_draft(&draft_text, pending_images);
                self.shared.chat.borrow_mut().show_status("Compaction in progress. Retry after it completes to send images.");
                return Flow::Continue;
            }
            self.queue_compaction_message(text, !force_follow_up);
            return Flow::Continue;
        }
        // 원본 `prompt()`의 확장 명령: 파일 명령을 펼치기 전에, 모델이 도는 중에도 바로 실행한다(실행은 열지 않는다).
        if let Some(extensions) = self.extensions.clone()
            && let Some((name, args)) = extensions.match_command(&text)
        {
            // 원본 `#tryExecuteExtensionCommand`: 이미지가 붙은 명령은 실행하지 않고 던진다(쉴 때 제출 루프가 오류로 보인다).
            if !images.is_empty() {
                if !busy {
                    let mimes: Vec<&str> = images.iter().map(|i| i.mime_type.as_str()).collect();
                    self.shared.chat.borrow_mut().add_user_message(&super::chat::with_image_markers(&text, &mimes), false);
                }
                self.shared.chat.borrow_mut().show_error("Local slash commands do not accept image attachments.");
                self.dirty.set(true);
                return Flow::Continue;
            }
            if !busy {
                self.shared.chat.borrow_mut().add_user_message(&text, false);
                self.dirty.set(true);
            }
            extensions.spawn_command(&name, args);
            return Flow::Continue;
        }
        if busy {
            let expanded = self.file_commands.expand(&text);
            if follow {
                lock(&self.shared.queues).push_follow_sequential(user_message(expanded, images));
            } else {
                lock(&self.shared.queues).push_steer_sequential(user_message(expanded, images));
            }
            self.shared.update_pending();
            return Flow::Continue;
        }
        let draft = SubmittedDraft { text: draft_text, images: pending_images };
        Flow::Run(text, images, draft)
    }

    /// 원본 `#invokeSkillCommand`: 알려진 `/skill:<이름>`이 있으면 입력을 기록에 넣고 비운 뒤 스킬 메시지를 만든다.
    /// `#8065`: 인자가 `[image N]`을 가리키면 해당 이미지를 `[image N]` 블록과 번갈아 실어 보내며, 거절 시 원 초안과 첨부 이미지를 되돌린다.
    fn invoke_skill_command(
        &mut self,
        text: &str,
        pending_images: &[ImageContent],
        draft_text: &str,
        busy: bool,
        follow: bool,
    ) -> Option<Flow> {
        let invocations = super::skill_cmd::parse(text, &self.skill_commands);
        if invocations.is_empty() {
            return None;
        }
        let images_by_invocation: Vec<Vec<(usize, ImageContent)>> = invocations
            .iter()
            .map(|inv| referenced_images_for_text(&inv.args, pending_images))
            .collect();
        let has_images = images_by_invocation.iter().any(|imgs| !imgs.is_empty());
        if self.shared.compacting.get() && has_images {
            self.hand_back_draft(draft_text, pending_images.to_vec());
            self.shared
                .chat
                .borrow_mut()
                .show_status("Compaction in progress. Retry after it completes to send images.");
            return Some(Flow::Continue);
        }
        if self.bash.is_some() && has_images {
            self.hand_back_draft(draft_text, pending_images.to_vec());
            self.shared
                .chat
                .borrow_mut()
                .show_status("Wait for the running bash command to finish before sending images.");
            return Some(Flow::Continue);
        }
        self.editor.borrow_mut().inner.add_to_history(text);
        self.editor.borrow_mut().inner.set_text("");
        let mut messages = Vec::new();
        for (invocation, refs) in invocations.iter().zip(images_by_invocation.iter()) {
            match gjc_tools::skill::invocation_prompt(invocation.skill, &invocation.args) {
                Ok(prompt) => messages.push(build_skill_prompt_message(prompt, refs, gjc_core::now_ms())),
                Err(e) => {
                    self.shared.chat.borrow_mut().show_error(&format!("Failed to load skill: {e}"));
                    return Some(Flow::Continue);
                }
            }
        }
        if !busy {
            let draft = SubmittedDraft {
                text: draft_text.to_string(),
                images: pending_images.to_vec(),
            };
            return Some(Flow::RunSkill(messages, draft));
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
    /// Insert a bracketed paste payload literally into the editor (`Editor`'s `[paste #N]` intact).
    fn insert_literal_paste(&mut self, content: &str) {
        self.editor.borrow_mut().insert_pasted_text_literally(content);
        self.dirty.set(true);
    }

    /// Handle bracketed paste payload (`1b19bd0d7d`):
    /// - empty paste -> trigger smart clipboard image/text paste (`handle_image_paste`)
    /// - pasted image paths -> attach temp directly, or prompt confirmation for non-temp paths
    /// - anything else -> insert literally into the editor.
    fn handle_text_paste(&mut self, content: String) {
        if is_iterm_pet_drag_paste(&content) {
            self.shared.chat.borrow_mut().show_status("Ignored dragged Gajae Pet image.");
            return;
        }
        if self.bash_mode || self.python_mode {
            self.insert_literal_paste(&content);
            return;
        }
        if content.is_empty() {
            self.handle_image_paste();
            return;
        }
        match crate::clipboard::parse_pasted_image_paths(&content, &self.cwd, Some(self.paths.home())) {
            None => self.insert_literal_paste(&content),
            Some(PastedImagePathParseResult::TooMany { max_candidates }) => {
                self.shared
                    .chat
                    .borrow_mut()
                    .show_status(&format!("Cannot attach more than {max_candidates} pasted images."));
                self.insert_literal_paste(&content);
            }
            Some(PastedImagePathParseResult::Paths { paths, requires_confirmation }) => {
                if requires_confirmation {
                    self.cmds.push_back(Cmd::ConfirmPastedImages { paths, raw_paste: content });
                } else if !self.attach_pasted_image_paths(&paths) {
                    self.insert_literal_paste(&content);
                }
            }
        }
    }

    /// Ask the user whether to attach non-temp pasted image paths or paste them literally (`1b19bd0d7d`).
    pub(super) async fn confirm_pasted_images(&mut self, paths: Vec<String>, raw_paste: String) {
        let noun = if paths.len() == 1 { "image" } else { "images" };
        let title = format!(
            "Attach {} pasted {noun}?\nOnly attach files you intend to send to the model.",
            paths.len()
        );
        let choice = self
            .hook_select(&title, vec!["Attach images".into(), "Paste paths literally".into()])
            .await;
        if choice.as_deref() == Some("Attach images") && self.attach_pasted_image_paths(&paths) {
            return;
        }
        self.insert_literal_paste(&raw_paste);
    }

    /// Load and attach one or more image files as `[image N source="..."] ` placeholders (`1b19bd0d7d`).
    /// Returns `true` on success; on failure shows a status message and returns `false`.
    fn attach_pasted_image_paths(&mut self, paths: &[String]) -> bool {
        if paths.is_empty() {
            return false;
        }
        let auto_resize = gjc_session::Settings::load(&self.paths, &self.cwd)
            .get_bool("images.autoResize")
            .unwrap_or(true);
        let mut loaded: Vec<(String, ImageContent)> = Vec::with_capacity(paths.len());
        use base64::Engine as _;
        for path_str in paths {
            let path = Path::new(path_str);
            let Ok(meta) = std::fs::metadata(path) else {
                self.show_attach_failure(paths.len());
                return false;
            };
            if !meta.is_file() {
                self.show_attach_failure(paths.len());
                return false;
            }
            if meta.len() > MAX_PASTED_IMAGE_BYTES {
                self.shared.chat.borrow_mut().show_status(&format!(
                    "Image file exceeds the 20 MB limit: {}",
                    path.file_name().and_then(|n| n.to_str()).unwrap_or(path_str)
                ));
                return false;
            }
            let Ok(raw_bytes) = std::fs::read(path) else {
                self.show_attach_failure(paths.len());
                return false;
            };
            let Some(mime) = crate::print::image_mime(&raw_bytes) else {
                self.show_attach_failure(paths.len());
                return false;
            };
            let (bytes, mime) = if auto_resize {
                let fitted = gjc_tools::image_resize::fit(raw_bytes, mime);
                (fitted.bytes, fitted.mime)
            } else {
                (raw_bytes, mime)
            };
            loaded.push((
                path_str.clone(),
                ImageContent {
                    data: base64::engine::general_purpose::STANDARD.encode(&bytes),
                    mime_type: mime.to_string(),
                },
            ));
        }
        if super::chat::image_reference_numbers(&self.editor.borrow().inner.get_text()).is_empty() {
            self.pending_images.clear();
        }
        let first_num = self.pending_images.len() + 1;
        let mut refs = Vec::with_capacity(loaded.len());
        for (i, (source_path, img)) in loaded.into_iter().enumerate() {
            self.pending_images.push(img);
            let placeholder = format!("[image {}]", first_num + i);
            refs.push(crate::clipboard::format_pasted_image_reference(&placeholder, &source_path));
        }
        self.editor.borrow_mut().inner.insert_text(&format!("{} ", refs.join(" ")));
        let status = if paths.len() == 1 {
            let base = Path::new(&paths[0])
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&paths[0]);
            format!("Attached image: {base}")
        } else {
            format!("Attached {} images", paths.len())
        };
        self.shared.chat.borrow_mut().show_status(&status);
        self.dirty.set(true);
        true
    }

    fn show_attach_failure(&self, count: usize) {
        let msg = if count == 1 {
            "Failed to attach pasted image"
        } else {
            "Failed to attach pasted images"
        };
        self.shared.chat.borrow_mut().show_status(msg);
    }

    /// 원본 `handleImagePaste` (`1b19bd0d7d`):
    /// 1. macOS Finder file URLs (`read_mac_file_urls` -> `image_file_paths_from_list`) -> attach directly (user-selected).
    /// 2. Clipboard bitmap image (`crate::clipboard::read_image`) -> attach `[image N] `.
    /// 3. Clipboard text (`crate::clipboard::read_text`) -> insert verbatim at cursor.
    /// 4. Otherwise `"Clipboard is empty"` (or `"Failed to read clipboard"` on error).
    fn handle_image_paste(&mut self) {
        if super::chat::image_reference_numbers(&self.editor.borrow().inner.get_text()).is_empty() {
            self.pending_images.clear();
        }
        let mac_urls = crate::clipboard::read_mac_file_urls(&self.paths, &self.cwd);
        let file_paths = crate::clipboard::image_file_paths_from_list(&mac_urls);
        if !file_paths.is_empty() {
            let _ = self.attach_pasted_image_paths(&file_paths);
            return;
        }
        match crate::clipboard::read_image(&self.paths, &self.cwd) {
            Ok(Some((raw_bytes, reported_mime))) => {
                let (bytes, mime) = match crate::print::image_mime(&raw_bytes) {
                    Some(mime) => (raw_bytes, mime),
                    None => {
                        self.shared
                            .chat
                            .borrow_mut()
                            .show_status(&format!("Unsupported clipboard image format: {reported_mime}"));
                        return;
                    }
                };
                let auto_resize = gjc_session::Settings::load(&self.paths, &self.cwd)
                    .get_bool("images.autoResize")
                    .unwrap_or(true);
                let (bytes, mime) = if auto_resize {
                    let fitted = gjc_tools::image_resize::fit(bytes, mime);
                    (fitted.bytes, fitted.mime)
                } else {
                    (bytes, mime)
                };
                use base64::Engine as _;
                self.pending_images.push(ImageContent {
                    data: base64::engine::general_purpose::STANDARD.encode(&bytes),
                    mime_type: mime.to_string(),
                });
                let placeholder = format!("[image {}] ", self.pending_images.len());
                self.editor.borrow_mut().inner.insert_text(&placeholder);
                self.dirty.set(true);
            }
            Ok(None) => match crate::clipboard::read_text(&self.paths, &self.cwd) {
                Ok(text) if !text.is_empty() => {
                    self.editor.borrow_mut().inner.insert_text(&text);
                    self.dirty.set(true);
                }
                Ok(_) => {
                    self.shared.chat.borrow_mut().show_status("Clipboard is empty");
                }
                Err(_) => {
                    self.shared.chat.borrow_mut().show_status("Failed to read clipboard");
                }
            },
            Err(_) => {
                self.shared.chat.borrow_mut().show_status("Failed to read clipboard");
            }
        }
    }

    /// Explicit "Paste text from configured clipboard" (`app.clipboard.pasteText`, SSH transport).
    fn handle_paste_text(&mut self) {
        match crate::clipboard::paste_from_clipboard(&self.paths, &self.cwd) {
            Ok(Some(text)) => {
                self.editor.borrow_mut().inner.insert_text(&text);
                self.dirty.set(true);
            }
            Ok(None) => {
                self.shared.chat.borrow_mut().show_status(
                    "Paste text from clipboard requires --clipboard-transport ssh (or clipboard.transport: ssh in config).",
                );
            }
            Err(e) => {
                self.shared
                    .chat
                    .borrow_mut()
                    .show_error(&format!("Failed to paste from clipboard: {e}"));
            }
        }
    }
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
    use super::*;
    use gjc_tools::skill::SkillPromptMessage;

    #[test]
    fn visible_images_follow_first_reference_order_once() {
        let image = |mime: &str| ImageContent { data: "x".into(), mime_type: mime.into() };
        let pending = [image("image/png"), image("image/jpeg"), image("image/gif")];
        let mimes = |text: &str| visible_images(&pending, text).into_iter().map(|i| i.mime_type).collect::<Vec<_>>();
        assert_eq!(mimes("[image 3] then [image 1] [image 3] [image 9] [image 0]"), ["image/gif", "image/png"]);
        assert!(mimes("no refs").is_empty());
        assert!(visible_images(&[], "[image 1]").is_empty());
    }

    #[test]
    fn skill_prompt_message_interleaves_referenced_images() {
        let img1 = ImageContent { data: "aaa".into(), mime_type: "image/png".into() };
        let img2 = ImageContent { data: "bbb".into(), mime_type: "image/jpeg".into() };
        let prompt = SkillPromptMessage {
            content: "Review these screenshots".into(),
            details: serde_json::json!({"name": "review"}),
        };
        let msg = build_skill_prompt_message(prompt, &[(2, img2.clone()), (1, img1.clone())], 1234);
        let Message::User(u) = msg else { panic!("expected user message") };
        assert_eq!(u.custom.as_ref().map(|c| c.custom_type.as_str()), Some("skill-prompt"));
        let UserContent::Blocks(blocks) = u.content else { panic!("expected content blocks") };
        assert_eq!(blocks.len(), 5);
        assert!(matches!(&blocks[0], UserContentBlock::Text(t) if t.text == "Review these screenshots"));
        assert!(matches!(&blocks[1], UserContentBlock::Text(t) if t.text == "[image 2]"));
        assert!(matches!(&blocks[2], UserContentBlock::Image(i) if i.data == "bbb"));
        assert!(matches!(&blocks[3], UserContentBlock::Text(t) if t.text == "[image 1]"));
        assert!(matches!(&blocks[4], UserContentBlock::Image(i) if i.data == "aaa"));
    }

    #[test]
    fn first_unattached_image_number_detects_missing_and_ignores_source_spans() {
        let img = ImageContent { data: "a".into(), mime_type: "image/png".into() };
        assert_eq!(first_unattached_image_number("[image 1]", std::slice::from_ref(&img)), None);
        assert_eq!(first_unattached_image_number("[image 2]", std::slice::from_ref(&img)), Some(2));
        assert_eq!(first_unattached_image_number("[image 1 source=\"/tmp/[image 9].png\"]", &[img]), None);
    }

    #[test]
    fn pending_input_bypass_allows_session_resets_and_blocks_normal_prompts() {
        assert!(is_pending_input_bypass_action(&Action::Exit));
        assert!(is_pending_input_bypass_action(&Action::Escape));
        assert!(is_pending_input_bypass_action(&Action::Submit("/clear".into())));
        assert!(is_pending_input_bypass_action(&Action::Submit("/clear:".into())));
        assert!(is_pending_input_bypass_action(&Action::Submit("/new".into())));
        assert!(is_pending_input_bypass_action(&Action::Submit("/drop".into())));
        assert!(is_pending_input_bypass_action(&Action::Submit("/quit".into())));
        assert!(!is_pending_input_bypass_action(&Action::Submit("/clear note".into())));
        assert!(!is_pending_input_bypass_action(&Action::Submit("hello".into())));
        assert!(!is_pending_input_bypass_action(&Action::Submit("/help".into())));
    }
}

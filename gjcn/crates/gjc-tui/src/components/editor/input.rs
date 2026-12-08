//! 키 입력 처리(원본 `editor.ts`의 `handleInput`).

use super::*;

impl Editor {
    /// 시각을 지정해 입력을 먹인다. 지연 갱신 시각이 지났으면 먼저 처리한다.
    pub fn handle_input_at(&mut self, data: &str, now: u64) {
        self.poll(now);
        self.handle_input_inner(data);
        self.flush_autocomplete();
    }

    fn handle_input_inner(&mut self, data: &str) {
        let m = |k: &str| with_keybindings(|kb| kb.matches(data, k));

        // 글자 뛰기 모드(다음 글자를 기다리는 중)
        if let Some(mode) = self.jump_mode {
            if m("tui.editor.jumpForward") || m("tui.editor.jumpBackward") {
                self.jump_mode = None;
                return;
            }
            if let Some(text) = extract_printable_text(data).filter(|t| !t.is_empty()) {
                self.jump_mode = None;
                self.jump_to_char(&text, mode);
                return;
            }
            self.jump_mode = None;
        }

        // 붙여넣기 틀
        let paste = if data == "\x1b" && !self.paste_handler.has_pending_frame() { PasteResult::NotHandled } else { self.paste_handler.process(data, self.clock) };
        if let PasteResult::Handled { leading, paste_content, remaining } = paste {
            if !leading.is_empty() {
                self.handle_input_inner(&leading);
            }
            if let Some(content) = paste_content {
                self.handle_paste(&content);
                if !remaining.is_empty() {
                    self.handle_input_inner(&remaining);
                }
            }
            return;
        }

        // Ctrl+C는 앱이 처리한다.
        if matches_key(data, "ctrl+c") {
            return;
        }
        if m("tui.editor.undo") {
            self.apply_undo();
            return;
        }
        if m("tui.input.tab") {
            let text = self.get_text();
            if self.on_tab.as_mut().is_some_and(|f| f(&text)) {
                return;
            }
        }

        if self.autocomplete_state.is_some() && self.autocomplete_list.is_some() && self.handle_autocomplete_key(data) {
            return;
        }

        // Tab: 문맥 인식 완성(이미 자동완성 중이 아닐 때)
        if m("tui.input.tab") && self.autocomplete_state.is_none() {
            self.handle_tab_completion();
            return;
        }

        if m("tui.editor.deleteToLineEnd") {
            self.delete_to_end_of_line();
        } else if m("tui.editor.deleteToLineStart") {
            self.delete_to_start_of_line();
        } else if m("tui.editor.deleteWordBackward") {
            self.delete_word_backwards();
        } else if m("tui.editor.deleteWordForward") {
            self.delete_word_forwards();
        } else if m("tui.editor.yank") {
            self.yank_from_kill_ring();
        } else if m("tui.editor.yankPop") {
            self.yank_pop();
        } else if matches_key(data, "ctrl+a") {
            self.do_move_to_line_start();
        } else if matches_key(data, "ctrl+e") {
            self.do_move_to_line_end();
        } else if matches_key(data, "alt+enter") {
            if self.alt_enter_handler {
                let text = self.get_text();
                self.events.push(EditorEvent::AltEnter(text));
            } else {
                self.add_new_line();
            }
        } else if matches_key(data, "ctrl+j")
            || (data.starts_with('\n') && utf16_len(data) > 1)
            || matches_key(data, "ctrl+enter")
            || matches_key(data, "ctrl+shift+enter")
            || data == "\x1b\r"
            || data == "\x1b[13;2~"
            || m("tui.input.newLine")
            || (utf16_len(data) > 1 && data.contains('\x1b') && data.contains('\r'))
            || is_bare_line_feed(data)
        {
            if self.should_submit_on_backslash_enter(data) {
                self.handle_backspace();
                self.submit_value();
                return;
            }
            self.add_new_line();
        } else if m("tui.input.submit") {
            if self.disable_submit {
                return;
            }
            // 비동기 자동완성이 아직 안 끝난 경쟁 상황용 동기 슬래시 명령 완성(`/q`+Enter를 빠르게).
            if self.autocomplete_state.is_none() {
                let before = self.text_before_cursor().to_string();
                let skill_token = self.slash_token_before_cursor().is_some_and(|t| t.to_lowercase().starts_with("/skill"));
                if (self.is_in_submitted_slash_command_context() || skill_token)
                    && let Some(provider) = self.autocomplete_provider.clone()
                {
                    let sync = provider.borrow_mut().try_sync_slash_completion(&before);
                    // 설명에만 맞은 항목으로는 완성하지 않는다(`/warnme`+Enter가 `/progress`로 바뀌던 문제).
                    if let Some(sync) = sync
                        && let Some(item) = sync.items.iter().find(|item| crate::autocomplete::slash_name_matches(&sync.prefix, &item.value))
                    {
                        let on_applied = self.apply_completion_result(&provider, item, &sync.prefix);
                        if let Some(f) = on_applied {
                            f();
                        }
                    }
                }
            }
            self.submit_value();
        } else if m("tui.editor.deleteCharBackward") || matches_key(data, "shift+backspace") {
            self.handle_backspace();
        } else if m("tui.editor.cursorLineStart") {
            self.do_move_to_line_start();
        } else if m("tui.editor.cursorLineEnd") {
            self.do_move_to_line_end();
        } else if m("tui.editor.pageUp") {
            if self.is_editor_empty() || (self.history_index > -1 && self.is_on_first_visual_line()) {
                self.navigate_history(-1);
            } else {
                self.page_scroll(-1);
            }
        } else if m("tui.editor.pageDown") {
            if self.history_index > -1 && self.is_on_last_visual_line() {
                self.navigate_history(1);
            } else {
                self.page_scroll(1);
            }
        } else if m("tui.editor.deleteCharForward") || matches_key(data, "shift+delete") {
            self.handle_forward_delete();
        } else if m("tui.editor.cursorWordLeft") {
            self.reset_kill_sequence();
            self.move_word_backwards();
        } else if m("tui.editor.cursorWordRight") {
            self.reset_kill_sequence();
            self.move_word_forwards();
        } else if m("tui.editor.cursorUp") {
            if self.is_editor_empty() || (self.history_index > -1 && self.is_on_first_visual_line()) {
                self.navigate_history(-1);
            } else if self.is_on_first_visual_line() {
                self.do_move_to_line_start();
            } else {
                self.move_cursor(-1, 0);
            }
        } else if m("tui.editor.cursorDown") {
            if self.history_index > -1 && self.is_on_last_visual_line() {
                self.navigate_history(1);
            } else if self.is_on_last_visual_line() {
                self.do_move_to_line_end();
            } else {
                self.move_cursor(1, 0);
            }
        } else if m("tui.editor.cursorRight") {
            self.move_cursor(0, 1);
        } else if m("tui.editor.cursorLeft") {
            self.move_cursor(0, -1);
        } else if matches_key(data, "shift+space") {
            self.insert_character(" ");
        } else if m("tui.editor.jumpForward") {
            self.jump_mode = Some(JumpMode::Forward);
        } else if m("tui.editor.jumpBackward") {
            self.jump_mode = Some(JumpMode::Backward);
        } else if let Some(text) = extract_printable_text(data).filter(|t| !t.is_empty()) {
            // 맥: 줄 지움 직후 50ms 안의 한글 한 글자는 IME 잔상이다.
            if cfg!(target_os = "macos") && text.encode_utf16().count() == 1 && self.clock.saturating_sub(self.last_line_delete_at) < 50 {
                let code = text.encode_utf16().next().unwrap_or(0);
                let is_hangul = (0xac00..=0xd7a3).contains(&code) || (0x1100..=0x11ff).contains(&code) || (0x3130..=0x318f).contains(&code);
                if is_hangul {
                    self.last_line_delete_at = 0;
                    return;
                }
            }
            self.insert_character(&text);
        }
    }

    /// 자동완성 목록이 열려 있을 때의 전용 키. 입력을 다 썼으면 `true`(이후 처리를 건너뛴다).
    fn handle_autocomplete_key(&mut self, data: &str) -> bool {
        let m = |k: &str| with_keybindings(|kb| kb.matches(data, k));
        if m("tui.select.cancel") {
            self.cancel_autocomplete(true);
            return true;
        }
        let nav = m("tui.select.up") || m("tui.select.down") || m("tui.select.pageUp") || m("tui.select.pageDown");
        let tab = m("tui.input.tab");
        let submit = m("tui.input.submit") && !is_bare_line_feed(data);
        if !(nav || submit || tab) {
            return false;
        }
        if nav {
            if let Some(list) = self.autocomplete_list.as_mut() {
                list.handle_input(data);
            }
            self.events.push(EditorEvent::AutocompleteUpdate);
            return true;
        }
        if tab {
            if !self.is_autocomplete_selection_current() {
                self.cancel_autocomplete(false);
                self.handle_tab_completion();
                return true;
            }
            let selected = self.selected_autocomplete_item();
            if let (Some(selected), Some(provider)) = (selected, self.autocomplete_provider.clone()) {
                let chain = self.is_slash_command_name_autocomplete_selection();
                let prefix = self.autocomplete_prefix.clone();
                let on_applied = self.apply_completion_result(&provider, &selected, &prefix);
                self.cancel_autocomplete(false);
                self.events.push(EditorEvent::AutocompleteUpdate);
                self.emit_change();
                if let Some(f) = on_applied {
                    f();
                }
                if chain && self.is_completed_slash_command_at_cursor() {
                    self.try_trigger_autocomplete(false);
                }
            }
            return true;
        }
        // Enter
        if self.autocomplete_state == Some(AutocompleteMode::Regular) && self.autocomplete_prefix.starts_with('/') {
            // 슬래시 명령: 완성을 적용하고 제출 처리로 이어진다.
            let selected = self.selected_autocomplete_item();
            // 명령 이름 자리에서 고른 항목이 친 이름과 맞지 않으면(설명만 맞은 항목) 완성하지 않고 친 그대로 제출한다.
            // 원본 0.20.0은 `/warnme`가 설명에 흩어진 글자로 `progress`에 걸려 Enter가 엉뚱한 명령을 실행한다(gjcn 결정: 따르지 않는다).
            let name_mismatch = self.is_slash_command_name_autocomplete_selection()
                && selected.as_ref().is_some_and(|item| !crate::autocomplete::slash_name_matches(&self.autocomplete_prefix, &item.value));
            if !self.is_autocomplete_selection_current() || name_mismatch {
                self.cancel_autocomplete(false);
            } else if let (Some(selected), Some(provider)) = (selected, self.autocomplete_provider.clone()) {
                let prefix = self.autocomplete_prefix.clone();
                let on_applied = self.apply_completion_result(&provider, &selected, &prefix);
                if let Some(f) = on_applied {
                    f();
                }
                self.cancel_autocomplete(false);
            }
            return false;
        }
        // 파일 경로: 완성만 적용한다.
        if !self.is_autocomplete_selection_current() {
            self.cancel_autocomplete(false);
            return true;
        }
        let selected = self.selected_autocomplete_item();
        if let (Some(selected), Some(provider)) = (selected, self.autocomplete_provider.clone()) {
            let prefix = self.autocomplete_prefix.clone();
            let on_applied = self.apply_completion_result(&provider, &selected, &prefix);
            self.cancel_autocomplete(false);
            self.events.push(EditorEvent::AutocompleteUpdate);
            self.emit_change();
            if let Some(f) = on_applied {
                f();
            }
        }
        true
    }
}

fn editor_now() -> u64 {
    now_ms()
}

impl Component for Editor {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.render_lines(width)
    }

    fn handle_input(&mut self, data: &str) -> bool {
        self.handle_input_at(data, editor_now());
        true
    }

    fn invalidate(&mut self) {
        Editor::invalidate(self);
    }

    fn name(&self) -> &'static str {
        "Editor"
    }

    fn is_focusable(&self) -> bool {
        true
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
    }
}

#[cfg(test)]
mod enter_match_tests {
    use crate::autocomplete::slash_name_matches;

    #[test]
    fn enter_accepts_only_name_matches() {
        assert!(slash_name_matches("/prog", "progress"));
        assert!(slash_name_matches("/pgs", "progress"));
        assert!(slash_name_matches("/ses", "session"));
        // 설명에만 흩어져 맞은 항목은 Enter로 완성하지 않는다.
        assert!(!slash_name_matches("/warnme", "progress"));
        assert!(!slash_name_matches("/hello", "model"));
    }
}

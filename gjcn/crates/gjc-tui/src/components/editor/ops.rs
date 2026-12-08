//! 편집 동작: 삽입·삭제·kill/yank·되돌리기·이동·기록(원본 `editor.ts`의 같은 이름 메서드).

use super::*;

impl Editor {
    // ───────── 되돌리기 ─────────

    fn with_undo_suspended<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let was = self.suspend_undo;
        self.suspend_undo = true;
        let r = f(self);
        self.suspend_undo = was;
        r
    }

    pub(super) fn record_undo_state(&mut self) {
        if self.suspend_undo {
            return;
        }
        self.undo_stack.push(self.state.clone());
        self.bump_document_version();
    }

    pub(super) fn apply_undo(&mut self) {
        let Some(snapshot) = self.undo_stack.pop() else { return };
        self.history_index = -1;
        self.reset_kill_sequence();
        self.preferred_visual_col = None;
        self.state = snapshot;
        self.bump_document_version();
        let text = self.get_text();
        self.events.push(EditorEvent::Undo(text));
        self.emit_change();
        self.retrigger_or_update_autocomplete();
    }

    /// 입력 방금 친 글(`transient_text`)은 되돌릴 편집으로 치지 않고 그 앞 편집을 되돌린다.
    /// 명령형 자동완성처럼 입력한 트리거가 되돌릴 대상이 아닐 때 쓴다.
    pub fn undo_past_transient_text(&mut self, transient_text: &str) {
        self.undo_past_transient_text_inner(transient_text);
        self.flush_autocomplete();
    }

    fn undo_past_transient_text_inner(&mut self, transient_text: &str) {
        if transient_text.is_empty() {
            self.apply_undo();
            return;
        }
        let current_line = self.cur_line().to_string();
        let col = self.state.cursor_col;
        let Some(transient_start) = col.checked_sub(transient_text.len()) else {
            self.apply_undo();
            return;
        };
        if current_line.get(transient_start..col) != Some(transient_text) {
            self.apply_undo();
            return;
        }
        let before_transient = current_line[..transient_start].to_string();
        let after_transient = current_line[col..].to_string();
        self.history_index = -1;
        self.reset_kill_sequence();
        self.preferred_visual_col = None;
        let li = self.state.cursor_line;
        self.state.lines[li] = format!("{before_transient}{after_transient}");
        self.bump_document_version();
        self.set_cursor_col(transient_start);

        while let Some(snapshot) = self.undo_stack.last() {
            if !self.matches_transient_undo_snapshot(snapshot, transient_text, transient_start, &before_transient, &after_transient) {
                break;
            }
            self.undo_stack.pop();
        }
        if self.undo_stack.is_empty() {
            self.emit_change();
            return;
        }
        self.apply_undo();
    }

    fn matches_transient_undo_snapshot(&self, snapshot: &EditorState, transient_text: &str, transient_start: usize, before: &str, after: &str) -> bool {
        if snapshot.cursor_line != self.state.cursor_line || snapshot.lines.len() != self.state.lines.len() {
            return false;
        }
        let Some(transient_length) = snapshot.cursor_col.checked_sub(transient_start) else { return false };
        if transient_length >= transient_text.len() {
            return false;
        }
        for (i, l) in snapshot.lines.iter().enumerate() {
            if i != self.state.cursor_line && l != &self.state.lines[i] {
                return false;
            }
        }
        let Some(part) = transient_text.get(..transient_length) else { return false };
        snapshot.lines[snapshot.cursor_line] == format!("{before}{part}{after}")
    }

    // ───────── 텍스트 설정·삽입 ─────────

    pub fn set_text(&mut self, text: &str) {
        self.history_index = -1;
        self.reset_kill_sequence();
        self.set_text_internal(text, HistoryCursorAnchor::End);
    }

    fn set_text_internal(&mut self, text: &str, anchor: HistoryCursorAnchor) {
        self.undo_stack.clear();
        let lines: Vec<String> = sanitize_loaded_text(text).split('\n').map(str::to_string).collect();
        self.state.lines = if lines.is_empty() { vec![String::new()] } else { lines };
        if anchor == HistoryCursorAnchor::Start {
            self.state.cursor_line = 0;
            self.set_cursor_col(0);
        } else {
            self.state.cursor_line = self.state.lines.len() - 1;
            let len = self.cur_line().len();
            self.set_cursor_col(len);
        }
        self.emit_change();
        self.bump_document_version();
    }

    fn exit_history_for_editing(&mut self) {
        if self.history_index == -1 {
            return;
        }
        if self.state.cursor_line == 0 && self.state.cursor_col == 0 {
            self.state.cursor_line = self.state.lines.len() - 1;
            let len = self.cur_line().len();
            self.set_cursor_col(len);
        }
        self.history_index = -1;
    }

    /// 커서 자리에 글을 끼운다.
    pub fn insert_text(&mut self, text: &str) {
        self.exit_history_for_editing();
        self.insert_text_at_cursor(text);
    }

    /// 커서 바로 앞의 정확한 글을 한 편집으로 지운다. 없으면 `false`.
    pub fn delete_text_before_cursor(&mut self, text: &str) -> bool {
        if text.is_empty() || self.state.cursor_col < text.len() {
            return false;
        }
        let line = self.cur_line().to_string();
        let start = self.state.cursor_col - text.len();
        if line.get(start..self.state.cursor_col) != Some(text) {
            return false;
        }
        self.exit_history_for_editing();
        self.reset_kill_sequence();
        self.record_undo_state();
        let li = self.state.cursor_line;
        self.state.lines[li] = format!("{}{}", &line[..start], &line[self.state.cursor_col..]);
        self.set_cursor_col(start);
        self.notify_backward_delete();
        self.flush_autocomplete();
        true
    }

    /// 커서를 품은 같은 줄 범위(바이트)를 한 편집으로 지운다. 범위가 잘못이면 `false`.
    pub fn delete_text_range_around_cursor(&mut self, start_col: usize, end_col: usize) -> bool {
        let line = self.cur_line().to_string();
        if start_col >= end_col || end_col > line.len() || start_col > self.state.cursor_col || end_col < self.state.cursor_col || !line.is_char_boundary(start_col) || !line.is_char_boundary(end_col) {
            return false;
        }
        self.exit_history_for_editing();
        self.reset_kill_sequence();
        self.record_undo_state();
        let li = self.state.cursor_line;
        self.state.lines[li] = format!("{}{}", &line[..start_col], &line[end_col..]);
        self.set_cursor_col(start_col);
        self.notify_backward_delete();
        self.flush_autocomplete();
        true
    }

    fn insert_text_at_cursor(&mut self, text: &str) {
        self.history_index = -1;
        self.reset_kill_sequence();
        self.record_undo_state();
        let unified = text.replace("\r\n", "\n").replace('\r', "\n");
        let normalized = if unified.is_ascii() { unified } else { nfc(&unified) };
        let lines: Vec<&str> = normalized.split('\n').collect();
        if lines.len() == 1 {
            let (line, col) = insert_text_nfc_at(self.cur_line(), self.state.cursor_col, &normalized);
            let li = self.state.cursor_line;
            self.state.lines[li] = line;
            self.set_cursor_col(col);
        } else {
            let current_line = self.cur_line().to_string();
            let before_cursor = &current_line[..self.state.cursor_col];
            let after_cursor = &current_line[self.state.cursor_col..];
            let mut new_lines: Vec<String> = self.state.lines[..self.state.cursor_line].to_vec();
            let first = if before_cursor.is_ascii() && lines[0].is_ascii() {
                format!("{before_cursor}{}", lines[0])
            } else {
                nfc(&format!("{before_cursor}{}", lines[0]))
            };
            new_lines.push(first);
            for l in &lines[1..lines.len() - 1] {
                new_lines.push((*l).to_string());
            }
            let last_src = lines[lines.len() - 1];
            let final_line_before_after = if last_src.is_ascii() { last_src.to_string() } else { nfc(last_src) };
            let last = if final_line_before_after.is_ascii() && after_cursor.is_ascii() {
                format!("{final_line_before_after}{after_cursor}")
            } else {
                nfc(&format!("{final_line_before_after}{after_cursor}"))
            };
            new_lines.push(last);
            new_lines.extend(self.state.lines[self.state.cursor_line + 1..].iter().cloned());
            self.state.lines = new_lines;
            self.state.cursor_line += lines.len() - 1;
            self.set_cursor_col(final_line_before_after.len());
        }
        self.bump_document_version();
        self.emit_change();
    }

    pub(super) fn insert_character(&mut self, ch: &str) {
        self.exit_history_for_editing();
        self.reset_kill_sequence();
        self.record_undo_state();
        let (line, col) = insert_text_nfc_at(self.cur_line(), self.state.cursor_col, ch);
        let li = self.state.cursor_line;
        self.state.lines[li] = line;
        self.set_cursor_col(col);
        self.emit_change();

        // 같은 자리 인라인 치환(예: 이모지 단축 `:joy:`→😂). 자동완성 트리거보다 먼저 돈다.
        if ch.encode_utf16().count() == 1
            && let Some(provider) = self.autocomplete_provider.clone()
        {
            let replace_line = self.cur_line().to_string();
            let before_cursor = &replace_line[..self.state.cursor_col];
            let replacement = provider.borrow_mut().try_sync_inline_replace(before_cursor);
            if let Some(r) = replacement {
                let before = &replace_line[..self.state.cursor_col.saturating_sub(r.replace_len)];
                let after = &replace_line[self.state.cursor_col..];
                self.state.lines[li] = format!("{before}{}{after}", r.insert);
                self.set_cursor_col(before.len() + r.insert.len());
                self.emit_change();
                if self.autocomplete_state.is_some() {
                    self.cancel_autocomplete(false);
                    self.events.push(EditorEvent::AutocompleteUpdate);
                }
                return;
            }
        }

        if self.autocomplete_state.is_none() {
            self.maybe_trigger_autocomplete_for_char(ch);
        } else {
            self.debounced_update_autocomplete();
        }
    }

    pub(super) fn handle_paste(&mut self, pasted_text: &str) {
        self.history_index = -1;
        self.reset_kill_sequence();
        let had_autocomplete = self.autocomplete_state.is_some();
        self.cancel_autocomplete(false);
        if had_autocomplete {
            self.events.push(EditorEvent::AutocompleteUpdate);
        }

        // 일부 터미널은 붙여넣기 안의 제어 바이트를 CSI-u Ctrl+<글자>(ESC [ <코드> ; 5 u)로 다시 인코딩한다.
        static CSI_U: OnceLock<Regex> = OnceLock::new();
        let re = regex_of(&CSI_U, r"\x1b\[(\d+);5u");
        let decoded = re.replace_all(pasted_text, |caps: &regex::Captures| {
            let m = caps.get(0).map_or("", |m| m.as_str());
            match caps[1].parse::<u64>() {
                Ok(cp @ 97..=122) => ((cp - 96) as u8 as char).to_string(),
                Ok(cp @ 65..=90) => ((cp - 64) as u8 as char).to_string(),
                _ => m.to_string(),
            }
        });
        // NFC로 정규화한다(맥 Finder 끌어놓기의 NFD 한글 파일 이름이 커서 열 계산을 틀어지게 하지 않도록).
        let clean = nfc(&decoded.replace("\r\n", "\n").replace('\r', "\n"));
        let tab_expanded = clean.replace('\t', "    ");
        let filtered: String = tab_expanded.chars().filter(|c| *c == '\n' || *c as u32 >= 32).collect();
        // 걸러진 뒤 남은 것이 없으면 되돌리기 항목도 남기지 않는다.
        if filtered.is_empty() {
            return;
        }
        self.record_undo_state();
        self.with_undo_suspended(|this| {
            let pasted_lines: Vec<&str> = filtered.split('\n').collect();
            let total_chars = utf16_len(&filtered);
            if pasted_lines.len() > 10 || total_chars > 1000 {
                this.paste_counter += 1;
                let id = this.paste_counter;
                this.pastes.insert(id, filtered.clone());
                let marker = if pasted_lines.len() > 10 { format!("[paste #{id} +{} lines]", pasted_lines.len()) } else { format!("[paste #{id} {total_chars} chars]") };
                this.insert_text_at_cursor(&marker);
                return;
            }
            // 붙여넣기는 입력이 아니라 글이다: 자동완성이 열리거나 갱신되지 않게 한 번에 끼운다.
            this.insert_text_at_cursor(&filtered);
        });
    }

    pub(super) fn add_new_line(&mut self) {
        self.history_index = -1;
        self.reset_kill_sequence();
        self.record_undo_state();
        let current_line = self.cur_line().to_string();
        let before = current_line[..self.state.cursor_col].to_string();
        let after = current_line[self.state.cursor_col..].to_string();
        let li = self.state.cursor_line;
        self.state.lines[li] = before;
        self.state.lines.insert(li + 1, after);
        self.state.cursor_line += 1;
        self.set_cursor_col(0);

        // The completion token ended with the old line; a list left open would
        // swallow the next Enter (`3e6ccef95e`).
        if self.autocomplete_state.is_some() {
            self.cancel_autocomplete(false);
            self.events.push(EditorEvent::AutocompleteUpdate);
        }

        self.emit_change();
    }

    pub(super) fn should_submit_on_backslash_enter(&self, data: &str) -> bool {
        if self.disable_submit || !matches_key(data, "enter") {
            return false;
        }
        let submit_keys = with_keybindings(|kb| kb.get_keys("tui.input.submit"));
        let has_shift_enter = submit_keys.iter().any(|k| k == "shift+enter" || k == "shift+return");
        if !has_shift_enter {
            return false;
        }
        self.state.cursor_col > 0 && self.cur_line().as_bytes()[self.state.cursor_col - 1] == b'\\'
    }

    pub(super) fn submit_value(&mut self) {
        self.reset_kill_sequence();
        let result = js_trim(&self.expand_paste_markers(&self.state.lines.join("\n"))).to_string();
        self.state = EditorState { lines: vec![String::new()], cursor_line: 0, cursor_col: 0 };
        self.bump_document_version();
        self.pastes.clear();
        self.paste_counter = 0;
        self.history_index = -1;
        self.scroll_offset = 0;
        self.undo_stack.clear();
        self.events.push(EditorEvent::Submit(result));
        self.events.push(EditorEvent::Change(String::new()));
    }

    // ───────── 삭제 ─────────

    pub(super) fn handle_backspace(&mut self) {
        self.history_index = -1;
        self.reset_kill_sequence();
        self.record_undo_state();
        let li = self.state.cursor_line;
        if self.state.cursor_col > 0 {
            let line = self.cur_line().to_string();
            let before_cursor = &line[..self.state.cursor_col];
            let grapheme_len = graphemes_str(before_cursor).last().map_or(1, str::len);
            let before = &line[..self.state.cursor_col - grapheme_len];
            let after = &line[self.state.cursor_col..];
            self.state.lines[li] = format!("{before}{after}");
            self.set_cursor_col(self.state.cursor_col - grapheme_len);
        } else if li > 0 {
            let current_line = self.cur_line().to_string();
            let previous_line = self.state.lines[li - 1].clone();
            self.state.lines[li - 1] = format!("{previous_line}{current_line}");
            self.state.lines.remove(li);
            self.state.cursor_line -= 1;
            self.set_cursor_col(previous_line.len());
        }
        self.notify_backward_delete();
    }

    fn notify_backward_delete(&mut self) {
        self.emit_change();
        self.retrigger_or_update_autocomplete();
    }

    pub(super) fn handle_forward_delete(&mut self) {
        self.history_index = -1;
        self.reset_kill_sequence();
        self.record_undo_state();
        let li = self.state.cursor_line;
        let current_line = self.cur_line().to_string();
        if self.state.cursor_col < current_line.len() {
            let after_cursor = &current_line[self.state.cursor_col..];
            let grapheme_len = graphemes_str(after_cursor).next().map_or(1, str::len);
            let before = &current_line[..self.state.cursor_col];
            let after = &current_line[self.state.cursor_col + grapheme_len..];
            self.state.lines[li] = format!("{before}{after}");
        } else if li < self.state.lines.len() - 1 {
            let next_line = self.state.lines[li + 1].clone();
            self.state.lines[li] = format!("{current_line}{next_line}");
            self.state.lines.remove(li + 1);
        }
        self.emit_change();
        self.retrigger_or_update_autocomplete();
    }

    fn record_kill(&mut self, text: &str, backward: bool) {
        if text.is_empty() {
            return;
        }
        let accumulate = self.last_action == Some(LastAction::Kill);
        self.kill_ring.push(text, backward, accumulate);
        self.last_action = Some(LastAction::Kill);
    }

    pub(super) fn delete_to_start_of_line(&mut self) {
        self.history_index = -1;
        self.record_undo_state();
        if cfg!(target_os = "macos") {
            self.last_line_delete_at = self.clock;
        }
        let li = self.state.cursor_line;
        let current_line = self.cur_line().to_string();
        let mut deleted = String::new();
        if self.state.cursor_col > 0 {
            deleted = current_line[..self.state.cursor_col].to_string();
            self.state.lines[li] = current_line[self.state.cursor_col..].to_string();
            self.set_cursor_col(0);
        } else if li > 0 {
            deleted = "\n".to_string();
            let previous_line = self.state.lines[li - 1].clone();
            self.state.lines[li - 1] = format!("{previous_line}{current_line}");
            self.state.lines.remove(li);
            self.state.cursor_line -= 1;
            self.set_cursor_col(previous_line.len());
        }
        self.record_kill(&deleted, true);
        self.emit_change();
    }

    pub(super) fn delete_to_end_of_line(&mut self) {
        self.history_index = -1;
        self.record_undo_state();
        let li = self.state.cursor_line;
        let current_line = self.cur_line().to_string();
        let mut deleted = String::new();
        if self.state.cursor_col < current_line.len() {
            deleted = current_line[self.state.cursor_col..].to_string();
            self.state.lines[li] = current_line[..self.state.cursor_col].to_string();
        } else if li < self.state.lines.len() - 1 {
            let next_line = self.state.lines[li + 1].clone();
            deleted = "\n".to_string();
            self.state.lines[li] = format!("{current_line}{next_line}");
            self.state.lines.remove(li + 1);
        }
        self.record_kill(&deleted, false);
        self.emit_change();
    }

    pub(super) fn delete_word_backwards(&mut self) {
        self.history_index = -1;
        self.record_undo_state();
        let li = self.state.cursor_line;
        let current_line = self.cur_line().to_string();
        if self.state.cursor_col == 0 {
            if li > 0 {
                self.record_kill("\n", true);
                let previous_line = self.state.lines[li - 1].clone();
                self.state.lines[li - 1] = format!("{previous_line}{current_line}");
                self.state.lines.remove(li);
                self.state.cursor_line -= 1;
                self.set_cursor_col(previous_line.len());
            }
        } else {
            let old = self.state.cursor_col;
            self.move_word_backwards();
            let delete_from = self.state.cursor_col;
            self.set_cursor_col(old);
            let deleted = current_line[delete_from..old].to_string();
            self.state.lines[li] = format!("{}{}", &current_line[..delete_from], &current_line[self.state.cursor_col..]);
            self.set_cursor_col(delete_from);
            self.record_kill(&deleted, true);
        }
        self.emit_change();
    }

    pub(super) fn delete_word_forwards(&mut self) {
        self.history_index = -1;
        self.record_undo_state();
        let li = self.state.cursor_line;
        let current_line = self.cur_line().to_string();
        if self.state.cursor_col >= current_line.len() {
            if li < self.state.lines.len() - 1 {
                self.record_kill("\n", false);
                let next_line = self.state.lines[li + 1].clone();
                self.state.lines[li] = format!("{current_line}{next_line}");
                self.state.lines.remove(li + 1);
            }
        } else {
            let old = self.state.cursor_col;
            self.move_word_forwards();
            let delete_to = self.state.cursor_col;
            self.set_cursor_col(old);
            let deleted = current_line[old..delete_to].to_string();
            self.state.lines[li] = format!("{}{}", &current_line[..old], &current_line[delete_to..]);
            self.record_kill(&deleted, false);
        }
        self.emit_change();
    }

    // ───────── yank ─────────

    pub(super) fn yank_from_kill_ring(&mut self) {
        let Some(text) = self.kill_ring.peek().filter(|t| !t.is_empty()).map(str::to_string) else { return };
        self.insert_text_at_cursor(&text);
        self.last_action = Some(LastAction::Yank);
    }

    pub(super) fn yank_pop(&mut self) {
        if self.last_action != Some(LastAction::Yank) || self.kill_ring.len() <= 1 {
            return;
        }
        self.history_index = -1;
        self.record_undo_state();
        self.with_undo_suspended(|this| {
            if !this.delete_yanked_text() {
                return;
            }
            this.kill_ring.rotate();
            if let Some(text) = this.kill_ring.peek().filter(|t| !t.is_empty()).map(str::to_string) {
                this.insert_text_at_cursor(&text);
            }
        });
        self.last_action = Some(LastAction::Yank);
    }

    /// 방금 yank한 글을 지운다. 커서가 yank한 글 끝에 있다고 가정하는 최선 노력 동작이다.
    fn delete_yanked_text(&mut self) -> bool {
        let Some(yanked) = self.kill_ring.peek().filter(|t| !t.is_empty()).map(str::to_string) else { return false };
        let yank_lines: Vec<&str> = yanked.split('\n').collect();
        let end_line = self.state.cursor_line;
        let end_col = self.state.cursor_col;
        let Some(start_line) = end_line.checked_sub(yank_lines.len() - 1) else { return false };

        if yank_lines.len() == 1 {
            let line = self.line(end_line).to_string();
            let Some(start_col) = end_col.checked_sub(yanked.len()) else { return false };
            if line.get(start_col..end_col) != Some(yanked.as_str()) {
                return false;
            }
            self.state.lines[end_line] = format!("{}{}", &line[..start_col], &line[end_col..]);
            self.state.cursor_line = end_line;
            self.set_cursor_col(start_col);
            return true;
        }
        let first_inserted = yank_lines[0];
        let last_inserted = yank_lines[yank_lines.len() - 1];
        let first_line_text = self.line(start_line).to_string();
        let last_line_text = self.line(end_line).to_string();
        if !first_line_text.ends_with(first_inserted) || end_col != last_inserted.len() || last_line_text.get(..end_col) != Some(last_inserted) {
            return false;
        }
        let start_col = first_line_text.len() - first_inserted.len();
        let suffix = &last_line_text[end_col..];
        let new_line = format!("{}{suffix}", &first_line_text[..start_col]);
        self.state.lines.splice(start_line..start_line + yank_lines.len(), [new_line]);
        self.state.cursor_line = start_line;
        self.set_cursor_col(start_col);
        true
    }

    // ───────── 이동 ─────────

    pub(super) fn do_move_to_line_start(&mut self) {
        self.reset_kill_sequence();
        self.set_cursor_col(0);
    }

    pub(super) fn do_move_to_line_end(&mut self) {
        self.reset_kill_sequence();
        let len = self.cur_line().len();
        self.set_cursor_col(len);
    }

    pub(super) fn move_word_backwards(&mut self) {
        if self.state.cursor_col == 0 {
            if self.state.cursor_line > 0 {
                self.state.cursor_line -= 1;
                let len = self.cur_line().len();
                self.set_cursor_col(len);
            }
            return;
        }
        let col = move_word_left(self.cur_line(), self.state.cursor_col);
        self.set_cursor_col(col);
    }

    pub(super) fn move_word_forwards(&mut self) {
        if self.state.cursor_col >= self.cur_line().len() {
            if self.state.cursor_line < self.state.lines.len() - 1 {
                self.state.cursor_line += 1;
                self.set_cursor_col(0);
            }
            return;
        }
        let col = move_word_right(self.cur_line(), self.state.cursor_col);
        self.set_cursor_col(col);
    }

    /// 지정 방향으로 처음 나오는 글자로 뛴다(여러 줄, 대소문자 구분, 현재 위치는 건너뜀).
    pub(super) fn jump_to_char(&mut self, ch: &str, direction: JumpMode) {
        self.reset_kill_sequence();
        let forward = direction == JumpMode::Forward;
        let n = self.state.lines.len();
        let mut line_idx = self.state.cursor_line as i64;
        let end = if forward { n as i64 } else { -1 };
        let step = if forward { 1 } else { -1 };
        while line_idx != end {
            let line = self.line(line_idx as usize).to_string();
            let is_current = line_idx as usize == self.state.cursor_line;
            let idx: Option<usize> = if forward {
                let from = if is_current {
                    let c = self.state.cursor_col;
                    // 원본은 `cursorCol + 1`(UTF-16)부터. 바이트로는 현재 글자 다음부터.
                    c + line[c..].chars().next().map_or(1, char::len_utf8)
                } else {
                    0
                };
                line.get(from..).and_then(|rest| rest.find(ch)).map(|i| i + from)
            } else if is_current {
                if self.state.cursor_col == 0 {
                    line_idx += step;
                    continue;
                }
                // `lastIndexOf(ch, cursorCol - 1)`: 시작 위치가 커서 앞인 마지막 일치.
                line.match_indices(ch).map(|(i, _)| i).filter(|i| *i < self.state.cursor_col).last()
            } else {
                line.rfind(ch)
            };
            if let Some(i) = idx {
                self.state.cursor_line = line_idx as usize;
                self.set_cursor_col(i);
                return;
            }
            line_idx += step;
        }
    }

    pub(super) fn move_cursor(&mut self, delta_line: i32, delta_col: i32) {
        self.reset_kill_sequence();
        let current_line = self.cur_line().to_string();
        let needs_visual = delta_line != 0 || (delta_col > 0 && self.state.cursor_col >= current_line.len());
        let visual_lines = if needs_visual { self.build_visual_line_map(self.last_layout_width) } else { Vec::new() };
        let current_visual = if needs_visual { self.find_current_visual_line(&visual_lines) as i64 } else { -1 };

        if delta_line != 0 {
            let target = current_visual + i64::from(delta_line);
            if target >= 0 && (target as usize) < visual_lines.len() {
                self.move_to_visual_line(&visual_lines, current_visual as usize, target as usize);
            }
        }

        if delta_col > 0 {
            let col = self.state.cursor_col;
            if col < current_line.len() {
                let b = current_line.as_bytes()[col];
                if (0x20..=0x7e).contains(&b) {
                    self.set_cursor_col(col + 1);
                } else {
                    let g = graphemes_str(&current_line[col..]).next().map_or(1, str::len);
                    self.set_cursor_col(col + g);
                }
            } else if self.state.cursor_line < self.state.lines.len() - 1 {
                self.state.cursor_line += 1;
                self.set_cursor_col(0);
            } else if current_visual >= 0
                && let Some(vl) = visual_lines.get(current_visual as usize)
            {
                self.preferred_visual_col = Some(utf16_len(&current_line[vl.start_col..col]));
            }
        } else if delta_col < 0 {
            let col = self.state.cursor_col;
            if col > 0 {
                let b = current_line.as_bytes()[col - 1];
                if (0x20..=0x7e).contains(&b) {
                    self.set_cursor_col(col - 1);
                } else {
                    let g = graphemes_str(&current_line[..col]).last().map_or(1, str::len);
                    self.set_cursor_col(col - g);
                }
            } else if self.state.cursor_line > 0 {
                self.state.cursor_line -= 1;
                let len = self.cur_line().len();
                self.set_cursor_col(len);
            }
        }
    }

    /// 목표 시각 줄로 옮기며 끈끈한 열을 적용한다(열은 UTF-16 단위로 센다).
    fn move_to_visual_line(&mut self, visual_lines: &[VisualLine], current: usize, target: usize) {
        let (Some(cur_vl), Some(tgt_vl)) = (visual_lines.get(current), visual_lines.get(target)) else { return };
        let cur_text = self.line(cur_vl.logical_line).to_string();
        let tgt_text = self.line(tgt_vl.logical_line).to_string();
        let seg_units = |text: &str, vl: &VisualLine| utf16_len(&text[vl.start_col.min(text.len())..(vl.start_col + vl.length).min(text.len())]);

        let current_visual_col = utf16_len(&cur_text[cur_vl.start_col.min(cur_text.len())..self.state.cursor_col.max(cur_vl.start_col).min(cur_text.len())]);
        let is_last_source = current == visual_lines.len() - 1 || visual_lines[current + 1].logical_line != cur_vl.logical_line;
        let cur_len = seg_units(&cur_text, cur_vl);
        let source_max = if is_last_source { cur_len } else { cur_len.saturating_sub(1) };
        let is_last_target = target == visual_lines.len() - 1 || visual_lines[target + 1].logical_line != tgt_vl.logical_line;
        let tgt_len = seg_units(&tgt_text, tgt_vl);
        let target_max = if is_last_target { tgt_len } else { tgt_len.saturating_sub(1) };

        let move_to = self.compute_vertical_move_column(current_visual_col, source_max, target_max);
        self.state.cursor_line = tgt_vl.logical_line;
        let target_col = advance_utf16(&tgt_text, tgt_vl.start_col, move_to);
        self.state.cursor_col = target_col.min(tgt_text.len());
    }

    /// 위·아래 이동의 목표 열(끈끈한 열 결정표).
    fn compute_vertical_move_column(&mut self, current_visual_col: usize, source_max: usize, target_max: usize) -> usize {
        let cursor_in_middle = current_visual_col < source_max;
        let target_too_short = target_max < current_visual_col;
        let Some(preferred) = self.preferred_visual_col else {
            return self.vertical_without_preferred(current_visual_col, target_too_short, target_max);
        };
        if cursor_in_middle {
            return self.vertical_without_preferred(current_visual_col, target_too_short, target_max);
        }
        let target_cant_fit_preferred = target_max < preferred;
        if target_too_short || target_cant_fit_preferred {
            return target_max;
        }
        self.preferred_visual_col = None;
        preferred
    }

    fn vertical_without_preferred(&mut self, current_visual_col: usize, target_too_short: bool, target_max: usize) -> usize {
        if target_too_short {
            self.preferred_visual_col = Some(current_visual_col);
            return target_max;
        }
        self.preferred_visual_col = None;
        current_visual_col
    }

    pub(super) fn page_scroll(&mut self, direction: i32) {
        self.reset_kill_sequence();
        let visual_lines = self.build_visual_line_map(self.last_layout_width);
        let current = self.find_current_visual_line(&visual_lines);
        let step = self.page_scroll_step(visual_lines.len());
        let target = (current as i64 + i64::from(direction) * step as i64).clamp(0, visual_lines.len() as i64 - 1) as usize;
        if target == current {
            return;
        }
        self.move_to_visual_line(&visual_lines, current, target);
    }

    fn page_scroll_step(&self, total_visual_lines: usize) -> usize {
        let visible = match self.max_height {
            None => DEFAULT_PAGE_SCROLL_LINES,
            Some(_) => self.visible_content_height(total_visual_lines),
        };
        visible.saturating_sub(1).max(1)
    }

    pub(super) fn is_on_first_visual_line(&self) -> bool {
        let vls = self.build_visual_line_map(self.last_layout_width);
        self.find_current_visual_line(&vls) == 0
    }

    pub(super) fn is_on_last_visual_line(&self) -> bool {
        let vls = self.build_visual_line_map(self.last_layout_width);
        self.find_current_visual_line(&vls) == vls.len() - 1
    }

    // ───────── 기록 ─────────

    pub(super) fn navigate_history(&mut self, direction: i64) {
        self.reset_kill_sequence();
        if self.history.is_empty() {
            let had = self.ensure_history_storage();
            if had && !self.history.is_empty() {
                self.navigate_history(direction);
            }
            return;
        }
        let new_index = self.history_index - direction;
        if new_index < -1 || new_index >= self.history.len() as i64 {
            return;
        }
        self.history_index = new_index;
        if self.history_index == -1 {
            self.set_text_internal("", HistoryCursorAnchor::End);
        } else {
            let anchor = if direction == -1 { HistoryCursorAnchor::Start } else { HistoryCursorAnchor::End };
            let text = self.history[self.history_index as usize].clone();
            self.set_text_internal(&text, anchor);
        }
    }
}

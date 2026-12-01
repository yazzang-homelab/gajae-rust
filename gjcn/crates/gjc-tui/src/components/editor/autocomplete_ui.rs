//! 편집기의 자동완성 연동(원본 `editor.ts`의 `#tryTriggerAutocomplete`·`#forceFileAutocomplete` 등).
//! 제공자 호출이 동기라서 원본의 요청 번호 확인(`requestId`)은 필요 없다. 문서 상태 확인(`origin`)은 그대로 둔다.

use super::*;

fn at_ref_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    regex_of(&R, &format!(r"(?:^|[{JS_SPACE_CLASS}])@[^{JS_SPACE_CLASS}]*$"))
}
fn hash_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    regex_of(&R, &format!(r"#[^{JS_SPACE_CLASS}#]*$"))
}
fn emoji_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    regex_of(&R, &format!(r"(?:^|[{JS_SPACE_CLASS}(\[{{>]):[a-zA-Z0-9_+-]*$"))
}
fn completed_slash_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    regex_of(&R, &format!(r"^/[^{JS_SPACE_CLASS}]+ $"))
}
fn completable_char_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    regex_of(&R, r"[\p{L}0-9.\-_/]")
}

fn to_select_item(i: &AutocompleteItem) -> SelectItem {
    SelectItem { value: i.value.clone(), label: i.label.clone(), description: i.description.clone(), hint: i.hint.clone(), disabled: false }
}

fn from_select_item(i: &SelectItem) -> AutocompleteItem {
    AutocompleteItem { value: i.value.clone(), label: i.label.clone(), description: i.description.clone(), hint: i.hint.clone() }
}

impl Editor {
    fn has_only_whitespace_before_cursor_line(&self) -> bool {
        self.state.lines[..self.state.cursor_line].iter().all(|l| js_trim(l).is_empty())
    }

    pub(super) fn is_in_submitted_slash_command_context(&self) -> bool {
        is_slash_command_prompt_start(&self.state.lines, self.state.cursor_line, self.text_before_cursor())
    }

    pub(super) fn slash_token_before_cursor(&self) -> Option<String> {
        let before_cursor = self.text_before_cursor();
        let token = extract_slash_command_token_prefix(js_trim_start(before_cursor))?;
        let token_start = before_cursor.len() - token.len();
        let mut parts: Vec<&str> = self.state.lines[..self.state.cursor_line].iter().map(String::as_str).collect();
        parts.push(&before_cursor[..token_start]);
        let text_before_token = parts.join("\n");
        if is_inside_inline_code_span(&text_before_token) {
            return None;
        }
        if is_skill_slash_command_token(&token) {
            return Some(token);
        }
        self.has_only_whitespace_before_cursor_line().then_some(token)
    }

    pub(super) fn is_in_slash_token_context(&self) -> bool {
        self.slash_token_before_cursor().is_some()
    }

    fn is_autocomplete_origin_current(&self) -> bool {
        self.autocomplete_origin.as_ref().is_some_and(|o| o.doc_version == self.doc_version && o.cursor_line == self.state.cursor_line && o.cursor_col == self.state.cursor_col)
    }

    pub(super) fn is_autocomplete_selection_current(&self) -> bool {
        if !self.is_autocomplete_origin_current() {
            return false;
        }
        if !self.text_before_cursor().ends_with(&self.autocomplete_prefix) {
            return false;
        }
        if self.autocomplete_state != Some(AutocompleteMode::Regular) || !self.autocomplete_prefix.starts_with('/') {
            return true;
        }
        self.slash_token_before_cursor().as_deref() == Some(self.autocomplete_prefix.as_str())
    }

    fn capture_autocomplete_origin(&self) -> AutocompleteOrigin {
        AutocompleteOrigin { doc_version: self.doc_version, cursor_line: self.state.cursor_line, cursor_col: self.state.cursor_col }
    }

    pub(super) fn is_slash_command_name_autocomplete_selection(&self) -> bool {
        if self.autocomplete_state != Some(AutocompleteMode::Regular) {
            return false;
        }
        let before = js_trim_start(self.text_before_cursor());
        self.is_in_submitted_slash_command_context() && before.starts_with('/') && !before.contains(' ')
    }

    pub(super) fn is_completed_slash_command_at_cursor(&self) -> bool {
        if self.state.cursor_col != self.cur_line().len() {
            return false;
        }
        let before = js_trim_start(self.text_before_cursor());
        self.is_in_submitted_slash_command_context() && completed_slash_re().is_match(before)
    }

    fn create_autocomplete_list(&self, items: &[AutocompleteItem], kind: SuggestionKind) -> SelectList {
        let layout = if kind == SuggestionKind::SlashCommand {
            SelectListLayout { min_primary_column_width: Some(12), max_primary_column_width: Some(32), truncate_primary: None }
        } else {
            SelectListLayout::default()
        };
        let theme = self.theme.select_list.clone();
        SelectList::new(items.iter().map(to_select_item).collect(), self.autocomplete_max_visible, Rc::new(move || theme.clone()), layout)
    }

    /// 제공자가 돌려준 완성을 문서에 반영하고 적용 후 콜백을 돌려준다.
    pub(super) fn apply_completion_result(&mut self, provider: &Rc<RefCell<dyn AutocompleteProvider>>, item: &AutocompleteItem, prefix: &str) -> Option<Box<dyn FnOnce()>> {
        let lines = self.state.lines.clone();
        let result = provider.borrow_mut().apply_completion(&lines, self.state.cursor_line, self.state.cursor_col, item, prefix);
        self.state.lines = result.lines;
        self.bump_document_version();
        self.state.cursor_line = result.cursor_line;
        self.set_cursor_col(result.cursor_col);
        result.on_applied
    }

    pub(super) fn selected_autocomplete_item(&self) -> Option<AutocompleteItem> {
        self.autocomplete_list.as_ref().and_then(|l| l.selected_item()).map(from_select_item)
    }

    fn decline_explicit_tab(&mut self, explicit: bool) {
        if explicit {
            let text = self.get_text();
            self.events.push(EditorEvent::TabDeclined(text));
        }
    }

    pub(super) fn try_trigger_autocomplete(&mut self, explicit_tab: bool) {
        let Some(provider) = self.autocomplete_provider.clone() else { return };
        if explicit_tab && !provider.borrow().should_trigger_file_completion(&self.state.lines, self.state.cursor_line, self.state.cursor_col) {
            self.decline_explicit_tab(true);
            return;
        }
        let origin = self.capture_autocomplete_origin();
        self.autocomplete_request_id += 1;
        let lines = self.state.lines.clone();
        let result = provider.borrow_mut().get_suggestions(&lines, self.state.cursor_line, self.state.cursor_col);
        self.pending_autocomplete = Some(PendingAutocomplete {
            id: self.autocomplete_request_id,
            origin,
            kind: PendingKind::Trigger { explicit_tab },
            result: result.map(|s| (s.items, s.prefix, s.kind.unwrap_or(SuggestionKind::Default))),
        });
    }

    pub(super) fn handle_tab_completion(&mut self) {
        if self.autocomplete_provider.is_none() {
            let text = self.get_text();
            self.events.push(EditorEvent::TabDeclined(text));
            return;
        }
        let before = self.text_before_cursor();
        if (self.is_in_submitted_slash_command_context() && !js_trim_start(before).contains(' ')) || self.is_in_slash_token_context() {
            self.try_trigger_autocomplete(true);
        } else {
            self.force_file_autocomplete(true);
        }
    }

    pub(super) fn force_file_autocomplete(&mut self, explicit_tab: bool) {
        let Some(provider) = self.autocomplete_provider.clone() else { return };
        if !provider.borrow().supports_force_file_suggestions() {
            self.try_trigger_autocomplete(true);
            return;
        }
        let origin = self.capture_autocomplete_origin();
        self.autocomplete_request_id += 1;
        let lines = self.state.lines.clone();
        let result = provider.borrow_mut().get_force_file_suggestions(&lines, self.state.cursor_line, self.state.cursor_col);
        self.pending_autocomplete = Some(PendingAutocomplete {
            id: self.autocomplete_request_id,
            origin,
            kind: PendingKind::Force { explicit_tab },
            result: result.map(|s| (s.items, s.prefix, SuggestionKind::Default)),
        });
    }

    pub(super) fn cancel_autocomplete(&mut self, notify_cancel: bool) {
        let was = self.autocomplete_state.is_some();
        self.autocomplete_deadline = None;
        self.autocomplete_request_id += 1;
        self.autocomplete_state = None;
        self.autocomplete_list = None;
        self.autocomplete_origin = None;
        self.autocomplete_prefix.clear();
        if notify_cancel && was {
            self.events.push(EditorEvent::AutocompleteCancel);
        }
    }

    fn update_autocomplete(&mut self) {
        let Some(provider) = self.autocomplete_provider.clone() else { return };
        let Some(mode) = self.autocomplete_state else { return };
        if mode == AutocompleteMode::Force {
            self.force_file_autocomplete(false);
            return;
        }
        let origin = self.capture_autocomplete_origin();
        self.autocomplete_request_id += 1;
        let lines = self.state.lines.clone();
        let result = provider.borrow_mut().get_suggestions(&lines, self.state.cursor_line, self.state.cursor_col);
        self.pending_autocomplete = Some(PendingAutocomplete {
            id: self.autocomplete_request_id,
            origin,
            kind: PendingKind::Update,
            result: result.map(|s| (s.items, s.prefix, s.kind.unwrap_or(SuggestionKind::Default))),
        });
    }

    /// 원본에서 `await` 뒤에 이어지는 부분. 호출한 입력 처리가 끝난 뒤 한 번 돌린다.
    /// 그 사이 요청 번호나 문서 상태가 바뀌었으면 결과를 버린다.
    pub fn flush_autocomplete(&mut self) {
        let Some(p) = self.pending_autocomplete.take() else { return };
        let origin_current = p.origin.doc_version == self.doc_version && p.origin.cursor_line == self.state.cursor_line && p.origin.cursor_col == self.state.cursor_col;
        if p.id != self.autocomplete_request_id || !origin_current {
            return;
        }
        let has_items = p.result.as_ref().is_some_and(|(items, _, _)| !items.is_empty());
        match p.kind {
            PendingKind::Trigger { explicit_tab } => {
                if has_items {
                    let (items, prefix, kind) = p.result.expect("후보 있음");
                    self.autocomplete_prefix = prefix;
                    self.autocomplete_list = Some(self.create_autocomplete_list(&items, kind));
                    self.autocomplete_state = Some(AutocompleteMode::Regular);
                    self.autocomplete_origin = Some(p.origin);
                    self.events.push(EditorEvent::AutocompleteUpdate);
                } else {
                    self.cancel_autocomplete(false);
                    self.events.push(EditorEvent::AutocompleteUpdate);
                    self.decline_explicit_tab(explicit_tab);
                }
            }
            PendingKind::Force { explicit_tab } => {
                if has_items {
                    let (items, prefix, _) = p.result.expect("후보 있음");
                    // 명시적 Tab에 후보가 하나뿐이면 바로 적용한다.
                    if explicit_tab && items.len() == 1 {
                        if let Some(provider) = self.autocomplete_provider.clone() {
                            self.apply_completion_result(&provider, &items[0], &prefix);
                        }
                        self.emit_change();
                        return;
                    }
                    self.autocomplete_prefix = prefix;
                    self.autocomplete_list = Some(self.create_autocomplete_list(&items, SuggestionKind::Default));
                    self.autocomplete_state = Some(AutocompleteMode::Force);
                    self.autocomplete_origin = Some(p.origin);
                    self.events.push(EditorEvent::AutocompleteUpdate);
                } else {
                    self.cancel_autocomplete(false);
                    self.events.push(EditorEvent::AutocompleteUpdate);
                    if explicit_tab {
                        let text = self.get_text();
                        self.events.push(EditorEvent::TabDeclined(text));
                    }
                }
            }
            PendingKind::Update => {
                if has_items {
                    let (items, prefix, kind) = p.result.expect("후보 있음");
                    self.autocomplete_prefix = prefix;
                    self.autocomplete_list = Some(self.create_autocomplete_list(&items, kind));
                    self.autocomplete_origin = Some(p.origin);
                    self.events.push(EditorEvent::AutocompleteUpdate);
                } else {
                    self.cancel_autocomplete(false);
                    self.events.push(EditorEvent::AutocompleteUpdate);
                }
            }
        }
    }

    pub(super) fn debounced_update_autocomplete(&mut self) {
        self.autocomplete_deadline = Some(self.clock + AUTOCOMPLETE_DEBOUNCE_MS);
    }

    /// 시계를 `now`로 옮기고, 지연 갱신 시각이 지났으면 자동완성을 갱신한다.
    pub fn poll(&mut self, now: u64) {
        self.clock = self.clock.max(now);
        if let Some(deadline) = self.autocomplete_deadline
            && deadline <= self.clock
        {
            self.autocomplete_deadline = None;
            self.update_autocomplete();
            self.flush_autocomplete();
        }
    }

    /// 지연 갱신이 남아 있으면 그 시각(ms).
    pub fn pending_autocomplete_deadline(&self) -> Option<u64> {
        self.autocomplete_deadline
    }

    /// 지우기·되돌리기 뒤: 목록이 열려 있으면 지연 갱신, 아니면 완성할 수 있는 자리일 때 다시 연다.
    pub(super) fn retrigger_or_update_autocomplete(&mut self) {
        if self.autocomplete_state.is_some() {
            self.debounced_update_autocomplete();
            return;
        }
        let before = self.text_before_cursor();
        if self.is_in_submitted_slash_command_context() || self.is_in_slash_token_context() || at_ref_re().is_match(before) || hash_re().is_match(before) {
            self.try_trigger_autocomplete(false);
        }
    }

    /// 글자를 입력한 뒤, 자동완성이 닫혀 있을 때의 자동 트리거 규칙.
    pub(super) fn maybe_trigger_autocomplete_for_char(&mut self, ch: &str) {
        let before = self.text_before_cursor().to_string();
        if ch == "/" {
            if self.is_in_submitted_slash_command_context() {
                self.try_trigger_autocomplete(false);
            } else if is_inside_inline_code_span(&before) {
                self.force_file_autocomplete(false);
            } else if self.is_in_slash_token_context() {
                self.try_trigger_autocomplete(false);
            }
        } else if ch == "@" {
            let b = before.as_bytes();
            let char_before_at = if b.len() >= 2 { Some(b[b.len() - 2]) } else { None };
            if b.len() == 1 || char_before_at == Some(b' ') || char_before_at == Some(b'\t') {
                self.try_trigger_autocomplete(false);
            }
        } else if ch == "#"
            // 원본도 '#'은 무조건, 글자·경로 문자는 완성 가능한 문맥일 때 같은 동작을 한다.
            || (completable_char_re().is_match(ch)
                && (self.is_in_submitted_slash_command_context() || self.is_in_slash_token_context() || at_ref_re().is_match(&before) || hash_re().is_match(&before) || emoji_re().is_match(&before)))
        {
            self.try_trigger_autocomplete(false);
        }
    }
}

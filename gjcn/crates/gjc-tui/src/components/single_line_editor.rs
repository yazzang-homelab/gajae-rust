//! `Input`용 한 줄 편집 엔진(원본 `components/single-line-editor.ts`).
//! 커서는 UTF-8 바이트 오프셋이다(원본은 UTF-16 단위). 값은 항상 NFC로 보관한다.

use std::time::{SystemTime, UNIX_EPOCH};

use unicode_normalization::UnicodeNormalization;

use crate::bracketed_paste::{BracketedPasteHandler, PasteResult};
use crate::key_input::extract_printable_text;
use crate::keybindings::with_keybindings;
use crate::kill_ring::KillRing;
use crate::unicode::graphemes_str;
use crate::utils::{WordNavKind, get_word_nav_kind, move_word_left, move_word_right, replace_tabs};

fn nfc(s: &str) -> String {
    s.nfc().collect()
}

fn insert_text_nfc_at(value: &str, cursor: usize, text: &str) -> (String, usize) {
    let before_with_insert = nfc(&format!("{}{text}", &value[..cursor]));
    let new_cursor = before_with_insert.len();
    (nfc(&format!("{before_with_insert}{}", &value[cursor..])), new_cursor)
}

#[derive(Clone)]
struct EditorState {
    value: String,
    cursor: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LastAction {
    Kill,
    Yank,
    TypeWord,
}

/// 편집 중 일어난 일. 호출자가 훅처럼 처리한다.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditorEvent {
    Edit,
    Submit(String),
    Escape,
}

pub struct SingleLineEditor {
    value: String,
    cursor: usize,
    paste: BracketedPasteHandler,
    kill_ring: KillRing,
    last_action: Option<LastAction>,
    undo_stack: Vec<EditorState>,
    yank_undo_index: Option<usize>,
    clear_on_escape: bool,
    events: Vec<EditorEvent>,
}

impl SingleLineEditor {
    pub fn new(clear_on_escape: bool) -> Self {
        Self {
            value: String::new(),
            cursor: 0,
            paste: BracketedPasteHandler::new(),
            kill_ring: KillRing::new(),
            last_action: None,
            undo_stack: Vec::new(),
            yank_undo_index: None,
            clear_on_escape,
            events: Vec::new(),
        }
    }
    pub fn value(&self) -> &str {
        &self.value
    }
    pub fn cursor(&self) -> usize {
        self.cursor
    }
    /// 쌓인 이벤트를 비우며 돌려준다.
    pub fn take_events(&mut self) -> Vec<EditorEvent> {
        std::mem::take(&mut self.events)
    }
    pub fn set_value(&mut self, value: &str) {
        self.value = nfc(value);
        self.cursor = self.value.len();
        self.last_action = None;
    }
    pub fn clear(&mut self) {
        self.value.clear();
        self.cursor = 0;
        self.last_action = None;
        self.undo_stack.clear();
        self.kill_ring.clear();
        self.paste = BracketedPasteHandler::new();
    }

    fn now_ms() -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
    }

    pub fn handle_input(&mut self, data: &str) {
        self.handle_input_at(data, Self::now_ms());
    }

    pub fn handle_input_at(&mut self, data: &str, now: u64) {
        let paste = if data == "\x1b" && !self.paste.has_pending_frame() { PasteResult::NotHandled } else { self.paste.process(data, now) };
        if let PasteResult::Handled { leading, paste_content, remaining } = paste {
            if !leading.is_empty() {
                self.handle_input_at(&leading, now);
            }
            if let Some(content) = paste_content {
                self.handle_paste(&content);
                if !remaining.is_empty() {
                    self.handle_input_at(&remaining, now);
                }
            }
            return;
        }
        let m = |k: &str| with_keybindings(|kb| kb.matches(data, k));
        if m("tui.select.cancel") {
            if self.clear_on_escape {
                self.clear();
            }
            self.events.push(EditorEvent::Escape);
        } else if m("tui.editor.undo") {
            self.undo();
        } else if m("tui.input.submit") || data == "\n" {
            self.events.push(EditorEvent::Submit(self.value.clone()));
        } else if m("tui.editor.deleteCharBackward") {
            self.backspace();
        } else if m("tui.editor.deleteCharForward") {
            self.forward_delete();
        } else if m("tui.editor.deleteWordBackward") {
            self.delete_word_backwards();
        } else if m("tui.editor.deleteWordForward") {
            self.delete_word_forward();
        } else if m("tui.editor.deleteToLineStart") {
            self.delete_to_line_start();
        } else if m("tui.editor.deleteToLineEnd") {
            self.delete_to_line_end();
        } else if m("tui.editor.yank") {
            self.yank();
        } else if m("tui.editor.yankPop") {
            self.yank_pop();
        } else if m("tui.editor.cursorLeft") {
            self.last_action = None;
            if self.cursor > 0 {
                let last = graphemes_str(&self.value[..self.cursor]).last();
                self.cursor -= last.map_or(1, str::len);
            }
        } else if m("tui.editor.cursorRight") {
            self.last_action = None;
            if self.cursor < self.value.len() {
                let first = graphemes_str(&self.value[self.cursor..]).next();
                self.cursor += first.map_or(1, str::len);
            }
        } else if m("tui.editor.cursorLineStart") {
            self.last_action = None;
            self.cursor = 0;
        } else if m("tui.editor.cursorLineEnd") {
            self.last_action = None;
            self.cursor = self.value.len();
        } else if m("tui.editor.cursorWordLeft") {
            self.move_word_backwards();
        } else if m("tui.editor.cursorWordRight") {
            self.move_word_forwards();
        } else if let Some(text) = extract_printable_text(data)
            && !text.is_empty()
        {
            self.insert_character(&text);
        }
    }

    fn put(&mut self, value: String, cursor: usize) {
        if value != self.value {
            self.events.push(EditorEvent::Edit);
        }
        self.value = value;
        self.cursor = cursor;
    }

    fn push_undo(&mut self) {
        self.undo_stack.push(EditorState { value: self.value.clone(), cursor: self.cursor });
    }

    fn insert_character(&mut self, text: &str) {
        let is_word_chunk = graphemes_str(text).all(|g| get_word_nav_kind(g) != WordNavKind::Whitespace);
        if !is_word_chunk || self.last_action != Some(LastAction::TypeWord) {
            self.push_undo();
        }
        self.last_action = Some(LastAction::TypeWord);
        let (v, c) = insert_text_nfc_at(&self.value, self.cursor, text);
        self.put(v, c);
    }

    fn backspace(&mut self) {
        self.last_action = None;
        if self.cursor == 0 {
            return;
        }
        self.push_undo();
        let len = graphemes_str(&self.value[..self.cursor]).last().map_or(1, str::len);
        let v = format!("{}{}", &self.value[..self.cursor - len], &self.value[self.cursor..]);
        self.put(v, self.cursor - len);
    }

    fn forward_delete(&mut self) {
        self.last_action = None;
        if self.cursor >= self.value.len() {
            return;
        }
        self.push_undo();
        let len = graphemes_str(&self.value[self.cursor..]).next().map_or(1, str::len);
        let v = format!("{}{}", &self.value[..self.cursor], &self.value[self.cursor + len..]);
        self.put(v, self.cursor);
    }

    fn delete_to_line_start(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.push_undo();
        let acc = self.last_action == Some(LastAction::Kill);
        self.kill_ring.push(&self.value[..self.cursor], true, acc);
        self.last_action = Some(LastAction::Kill);
        let v = self.value[self.cursor..].to_string();
        self.put(v, 0);
    }

    fn delete_to_line_end(&mut self) {
        if self.cursor >= self.value.len() {
            return;
        }
        self.push_undo();
        let acc = self.last_action == Some(LastAction::Kill);
        self.kill_ring.push(&self.value[self.cursor..], false, acc);
        self.last_action = Some(LastAction::Kill);
        let v = self.value[..self.cursor].to_string();
        self.put(v, self.cursor);
    }

    fn delete_word_backwards(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let was_kill = self.last_action == Some(LastAction::Kill);
        self.push_undo();
        let old = self.cursor;
        self.move_word_backwards();
        let from = self.cursor;
        self.cursor = old;
        self.kill_ring.push(&self.value[from..old], true, was_kill);
        self.last_action = Some(LastAction::Kill);
        let v = format!("{}{}", &self.value[..from], &self.value[old..]);
        self.put(v, from);
    }

    fn delete_word_forward(&mut self) {
        if self.cursor >= self.value.len() {
            return;
        }
        let was_kill = self.last_action == Some(LastAction::Kill);
        self.push_undo();
        let old = self.cursor;
        self.move_word_forwards();
        let to = self.cursor;
        self.cursor = old;
        self.kill_ring.push(&self.value[old..to], false, was_kill);
        self.last_action = Some(LastAction::Kill);
        let v = format!("{}{}", &self.value[..old], &self.value[to..]);
        self.put(v, old);
    }

    fn yank(&mut self) {
        let Some(text) = self.kill_ring.peek().filter(|t| !t.is_empty()).map(str::to_string) else { return };
        self.push_undo();
        self.yank_undo_index = Some(self.undo_stack.len() - 1);
        let (v, c) = insert_text_nfc_at(&self.value, self.cursor, &text);
        self.put(v, c);
        self.last_action = Some(LastAction::Yank);
    }

    fn yank_pop(&mut self) {
        if self.last_action != Some(LastAction::Yank) || self.kill_ring.len() <= 1 {
            return;
        }
        let Some(before) = self.yank_undo_index.and_then(|i| self.undo_stack.get(i)).cloned() else { return };
        self.push_undo();
        self.put(before.value, before.cursor);
        self.kill_ring.rotate();
        let text = self.kill_ring.peek().unwrap_or("").to_string();
        let (v, c) = insert_text_nfc_at(&self.value, self.cursor, &text);
        self.put(v, c);
        self.last_action = Some(LastAction::Yank);
    }

    fn undo(&mut self) {
        let Some(s) = self.undo_stack.pop() else { return };
        self.put(s.value, s.cursor);
        self.last_action = None;
    }

    fn move_word_backwards(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.last_action = None;
        self.cursor = move_word_left(&self.value, self.cursor);
    }

    fn move_word_forwards(&mut self) {
        if self.cursor >= self.value.len() {
            return;
        }
        self.last_action = None;
        self.cursor = move_word_right(&self.value, self.cursor);
    }

    fn handle_paste(&mut self, pasted: &str) {
        self.last_action = None;
        self.push_undo();
        let cleaned = nfc(&replace_tabs(&pasted.replace(['\r', '\n'], "")));
        let (v, c) = insert_text_nfc_at(&self.value, self.cursor, &cleaned);
        self.put(v, c);
    }
}

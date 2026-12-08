//! 여러 줄 편집기(원본 `components/editor.ts`, 계약은 `editor-component.ts`).
//!
//! 원본과 다른 점(의도적):
//! - 커서 열은 UTF-8 바이트 오프셋이다(원본은 UTF-16 단위). 위·아래 이동의 끈끈한 열만 UTF-16 단위로 센다(`utf16_len`).
//! - 콜백(`onSubmit`·`onChange`·`onUndo`·`onAutocompleteCancel`·`onTabDeclined`·`onAutocompleteUpdate`)은 순서를 지키는 이벤트 큐(`take_events`)다.
//!   값을 돌려줘야 하는 `onTab`과 있고 없음이 동작을 바꾸는 `onAltEnter`만 `on_tab`·`alt_enter_handler`로 남겼다.
//! - 자동완성은 동기다. 100ms 지연 갱신은 시각을 주입받는 `poll(now)`로 돌린다(`handle_input_at`의 `now`와 같은 시계).
//! - 기록 저장소(`HistoryStorage`)는 동기 트레이트이고 프로젝트 디렉터리 인자는 없다.
//! - 레이아웃·줄바꿈 캐시와 성능 계수기는 옮기지 않았다(결과가 같은 순수 계산이라 캐시는 의미에 영향이 없다).

mod layout;
mod wrap;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use unicode_normalization::UnicodeNormalization;

use super::StyleFn;
use super::select_list::{SelectItem, SelectList, SelectListLayout, SelectListTheme};
use crate::autocomplete::{
    AutocompleteItem, AutocompleteProvider, JS_SPACE_CLASS, SuggestionKind, extract_slash_command_token_prefix, is_inside_inline_code_span, is_skill_slash_command_token,
    is_slash_command_prompt_start, js_trim, js_trim_start,
};
use crate::bracketed_paste::{BracketedPasteHandler, PasteResult};
use crate::component::Component;
use crate::key_input::{extract_printable_text, is_bare_line_feed, matches_key};
use crate::keybindings::with_keybindings;
use crate::kill_ring::KillRing;
use crate::symbols::SymbolTheme;
use crate::unicode::graphemes_str;
use crate::utils::{move_word_left, move_word_right, replace_tabs};

pub use layout::LayoutLine;
pub use wrap::{TextChunk, word_wrap_line};

const DEFAULT_PAGE_SCROLL_LINES: usize = 10;
const AUTOCOMPLETE_DEBOUNCE_MS: u64 = 100;

/// 편집기 테마.
#[derive(Clone)]
pub struct EditorTheme {
    pub border_color: Rc<dyn Fn(&str) -> String>,
    pub select_list: SelectListTheme,
    pub symbols: SymbolTheme,
    /// 좌우 안쪽 여백(기본 2).
    pub editor_padding_x: Option<usize>,
    /// 인라인 힌트(커서 뒤 흐린 글) 모양. 없으면 `CSI 2m … CSI 0m`.
    pub hint_style: Option<StyleFn>,
}

/// 위 테두리에 끼울 상태 줄(이미 색칠된 글과 그 보이는 폭).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EditorTopBorder {
    pub content: String,
    pub width: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditorBorderStyle {
    Round,
    Sharp,
}

/// 입력 기록 저장소(원본 `HistoryStorage`).
pub trait HistoryStorage {
    fn add(&mut self, prompt: &str);
    fn get_recent(&self, limit: usize) -> Vec<String>;
}

/// 기록 저장소를 늦게 만들어 주는 함수.
/// Tab 선점 콜백: `true`를 돌려주면 편집기는 Tab을 쓰지 않는다.
pub type TabHandler = Box<dyn FnMut(&str) -> bool>;
pub type HistoryStorageLoader = Box<dyn FnMut() -> Option<Box<dyn HistoryStorage>>>;

/// 편집 중 일어난 일(원본 콜백 호출 순서 그대로).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditorEvent {
    Change(String),
    Submit(String),
    AltEnter(String),
    Undo(String),
    AutocompleteCancel,
    TabDeclined(String),
    AutocompleteUpdate,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EditorState {
    lines: Vec<String>,
    cursor_line: usize,
    cursor_col: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LastAction {
    Kill,
    Yank,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JumpMode {
    Forward,
    Backward,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum AutocompleteMode {
    Regular,
    Force,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoryCursorAnchor {
    Start,
    End,
}

#[derive(Clone, Copy)]
enum PendingKind {
    Trigger { explicit_tab: bool },
    Force { explicit_tab: bool },
    Update,
}

/// 제공자에게 물은 뒤 아직 반영하지 않은 요청(원본의 `await` 대기 중인 요청).
struct PendingAutocomplete {
    id: u64,
    origin: AutocompleteOrigin,
    kind: PendingKind,
    result: Option<(Vec<AutocompleteItem>, String, SuggestionKind)>,
}

#[derive(Clone)]
struct AutocompleteOrigin {
    doc_version: u64,
    cursor_line: usize,
    cursor_col: usize,
}

/// 시각 줄 하나가 논리 줄의 어디에 해당하는지.
#[derive(Clone, Copy, Debug)]
struct VisualLine {
    logical_line: usize,
    start_col: usize,
    length: usize,
}

pub fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn nfc(s: &str) -> String {
    s.nfc().collect()
}

fn regex_of(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).unwrap_or_else(|e| panic!("정규식 오류 {pattern}: {e}")))
}

/// 불러온 글을 씻는다: CRLF/CR→LF, 탭 펼침, LF 말고 C0 제어 제거, NFC(순수 ASCII는 NFC 생략 #8241).
fn sanitize_loaded_text(text: &str) -> String {
    if text.is_ascii()
        && !text.bytes().any(|b| b == b'\r' || b == b'\t' || (b < 0x20 && b != b'\n'))
    {
        return text.to_string();
    }
    let unified = text.replace("\r\n", "\n").replace('\r', "\n");
    let tabbed = replace_tabs(&unified);
    let cleaned: String = tabbed.chars().filter(|c| !matches!(*c as u32, 0..=9 | 0x0b..=0x1f)).collect();
    if cleaned.is_ascii() { cleaned } else { nfc(&cleaned) }
}

/// `line`의 `col`에 `text`를 끼우고 NFC로 정규화한다. 새 열(바이트)을 함께 돌려준다(순수 ASCII 빠른 경로 #8241).
fn insert_text_nfc_at(line: &str, cursor_col: usize, text: &str) -> (String, usize) {
    if text.is_ascii() && line.is_ascii() {
        if cursor_col >= line.len() {
            let mut out = String::with_capacity(line.len() + text.len());
            out.push_str(line);
            out.push_str(text);
            let col = out.len();
            return (out, col);
        }
        let mut out = String::with_capacity(line.len() + text.len());
        out.push_str(&line[..cursor_col]);
        out.push_str(text);
        out.push_str(&line[cursor_col..]);
        return (out, cursor_col + text.len());
    }
    let before = &line[..cursor_col];
    let after = &line[cursor_col..];
    let before_with_insert = if text.is_ascii() && before.is_ascii() {
        format!("{before}{text}")
    } else {
        nfc(&format!("{before}{text}"))
    };
    let new_col = before_with_insert.len();
    if after.is_empty() || after.is_ascii() {
        return (format!("{before_with_insert}{after}"), new_col);
    }
    (nfc(&format!("{before_with_insert}{after}")), new_col)
}

/// `line[start..]`에서 UTF-16 단위 `units`만큼 나아간 바이트 위치(글자 경계, 서로게이트 중간이면 앞쪽).
fn advance_utf16(line: &str, start: usize, units: usize) -> usize {
    let mut pos = start;
    let mut used = 0usize;
    for c in line[start..].chars() {
        let n = c.len_utf16();
        if used + n > units {
            break;
        }
        used += n;
        pos += c.len_utf8();
        if used == units {
            break;
        }
    }
    pos
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub struct Editor {
    state: EditorState,
    /// 포커스(TUI가 바꾼다). 포커스일 때만 커서 표지를 낸다.
    pub focused: bool,
    theme: EditorTheme,
    use_terminal_cursor: bool,
    /// macOS: 줄 지움 직후 50ms 안에 들어오는 한글 한 글자는 IME 잔상이라 버린다.
    last_line_delete_at: u64,
    /// 글 끝 커서 모양을 바꾼다(ANSI 포함 가능).
    pub cursor_override: Option<String>,
    /// `cursor_override`의 보이는 폭.
    pub cursor_override_width: Option<usize>,
    prompt_gutter: Option<String>,
    input_prefix: Option<String>,
    input_prefix_width: usize,
    placeholder: Option<String>,
    last_layout_width: usize,
    padding_x_override: Option<usize>,
    right_gutter_width: usize,
    max_height: Option<usize>,
    scroll_offset: usize,
    doc_version: u64,
    kill_ring: KillRing,
    last_action: Option<LastAction>,
    jump_mode: Option<JumpMode>,
    preferred_visual_col: Option<usize>,
    /// 테두리 색칠 함수(실행 중 바꿀 수 있다).
    pub border_color: Rc<dyn Fn(&str) -> String>,
    // 자동완성
    autocomplete_provider: Option<Rc<RefCell<dyn AutocompleteProvider>>>,
    autocomplete_list: Option<SelectList>,
    autocomplete_state: Option<AutocompleteMode>,
    autocomplete_prefix: String,
    autocomplete_origin: Option<AutocompleteOrigin>,
    autocomplete_max_visible: usize,
    autocomplete_deadline: Option<u64>,
    autocomplete_request_id: u64,
    pending_autocomplete: Option<PendingAutocomplete>,
    // 큰 붙여넣기
    pastes: BTreeMap<u32, String>,
    paste_counter: u32,
    paste_handler: BracketedPasteHandler,
    // 기록
    history: Vec<String>,
    /// -1은 둘러보는 중이 아님, 0은 가장 최근.
    history_index: i64,
    history_storage: Option<Box<dyn HistoryStorage>>,
    history_storage_loader: Option<HistoryStorageLoader>,
    history_storage_loaded: bool,
    undo_stack: Vec<EditorState>,
    suspend_undo: bool,
    /// Tab을 앱이 먼저 쓰게 한다. `true`를 돌려주면 편집기는 Tab을 쓰지 않는다.
    pub on_tab: Option<TabHandler>,
    /// `onAltEnter`가 있으면 Alt+Enter는 새 줄 대신 `AltEnter` 이벤트를 낸다.
    pub alt_enter_handler: bool,
    pub disable_submit: bool,
    top_border_content: Option<EditorTopBorder>,
    border_visible: bool,
    border_style: EditorBorderStyle,
    closed_border_box: bool,
    layout_cache: RefCell<Option<layout::LayoutCache>>,
    events: Vec<EditorEvent>,
    clock: u64,
}

impl Editor {
    pub fn new(theme: EditorTheme) -> Self {
        let border_color = theme.border_color.clone();
        Self {
            state: EditorState { lines: vec![String::new()], cursor_line: 0, cursor_col: 0 },
            focused: false,
            theme,
            use_terminal_cursor: false,
            last_line_delete_at: 0,
            cursor_override: None,
            cursor_override_width: None,
            prompt_gutter: None,
            input_prefix: None,
            input_prefix_width: 0,
            placeholder: None,
            last_layout_width: 80,
            padding_x_override: None,
            right_gutter_width: 0,
            max_height: None,
            scroll_offset: 0,
            doc_version: 0,
            kill_ring: KillRing::new(),
            last_action: None,
            jump_mode: None,
            preferred_visual_col: None,
            border_color,
            autocomplete_provider: None,
            autocomplete_list: None,
            autocomplete_state: None,
            autocomplete_prefix: String::new(),
            autocomplete_origin: None,
            autocomplete_max_visible: 5,
            autocomplete_deadline: None,
            autocomplete_request_id: 0,
            pending_autocomplete: None,
            pastes: BTreeMap::new(),
            paste_counter: 0,
            paste_handler: BracketedPasteHandler::new(),
            history: Vec::new(),
            history_index: -1,
            history_storage: None,
            history_storage_loader: None,
            history_storage_loaded: false,
            undo_stack: Vec::new(),
            suspend_undo: false,
            on_tab: None,
            alt_enter_handler: false,
            disable_submit: false,
            top_border_content: None,
            border_visible: true,
            border_style: EditorBorderStyle::Round,
            closed_border_box: false,
            layout_cache: RefCell::new(None),
            events: Vec::new(),
            clock: 0,
        }
    }

    /// 쌓인 이벤트를 비우며 돌려준다.
    pub fn take_events(&mut self) -> Vec<EditorEvent> {
        std::mem::take(&mut self.events)
    }

    fn emit_change(&mut self) {
        let text = self.get_text();
        self.events.push(EditorEvent::Change(text));
    }

    // ───────── 설정 ─────────

    pub fn set_autocomplete_provider(&mut self, provider: Option<Rc<RefCell<dyn AutocompleteProvider>>>) {
        let none = provider.is_none();
        self.autocomplete_provider = provider;
        if none {
            self.cancel_autocomplete(false);
            self.events.push(EditorEvent::AutocompleteUpdate);
        }
        self.invalidate();
    }

    pub fn get_autocomplete_provider(&self) -> Option<Rc<RefCell<dyn AutocompleteProvider>>> {
        self.autocomplete_provider.clone()
    }

    /// 자동완성 목록이 열려 있는가.
    pub fn is_autocomplete_open(&self) -> bool {
        self.autocomplete_state.is_some() && self.autocomplete_list.is_some()
    }

    pub fn is_showing_autocomplete(&self) -> bool {
        self.autocomplete_state.is_some()
    }

    pub fn set_top_border(&mut self, content: Option<EditorTopBorder>) {
        self.top_border_content = content;
    }
    pub fn set_border_visible(&mut self, visible: bool) {
        self.border_visible = visible;
    }
    pub fn set_border_style(&mut self, style: EditorBorderStyle) {
        self.border_style = style;
    }
    pub fn set_closed_border_box(&mut self, closed: bool) {
        self.closed_border_box = closed;
    }
    pub fn set_prompt_gutter(&mut self, gutter: Option<&str>) {
        self.prompt_gutter = gutter.map(str::to_string);
    }
    pub fn set_input_prefix(&mut self, prefix: Option<&str>) {
        self.input_prefix = prefix.map(str::to_string);
        self.input_prefix_width = prefix.filter(|p| !p.is_empty()).map_or(0, crate::utils::visible_width);
    }
    pub fn set_placeholder(&mut self, placeholder: Option<&str>) {
        let trimmed = placeholder.map(js_trim).filter(|p| !p.is_empty());
        self.placeholder = trimmed.map(str::to_string);
    }
    pub fn set_use_terminal_cursor(&mut self, v: bool) {
        self.use_terminal_cursor = v;
    }
    pub fn get_use_terminal_cursor(&self) -> bool {
        self.use_terminal_cursor
    }
    pub fn set_max_height(&mut self, max_height: Option<usize>) {
        self.max_height = max_height;
    }
    pub fn set_padding_x(&mut self, padding_x: usize) {
        self.padding_x_override = Some(padding_x);
    }
    pub fn set_right_gutter_width(&mut self, width: usize) {
        self.right_gutter_width = width;
    }
    pub fn get_autocomplete_max_visible(&self) -> usize {
        self.autocomplete_max_visible
    }
    pub fn set_autocomplete_max_visible(&mut self, max_visible: usize) {
        self.autocomplete_max_visible = max_visible.clamp(3, 20);
    }

    pub fn set_history_storage(&mut self, storage: Box<dyn HistoryStorage>) {
        let recent = storage.get_recent(100);
        self.history_storage = Some(storage);
        let mut merged: Vec<String> = Vec::new();
        for prompt in self.history.iter().cloned().chain(recent) {
            if merged.contains(&prompt) {
                continue;
            }
            merged.push(prompt);
            if merged.len() >= 100 {
                break;
            }
        }
        self.history = merged;
        self.history_index = -1;
    }

    pub fn set_history_storage_loader(&mut self, loader: Option<HistoryStorageLoader>) {
        self.history_storage_loader = loader;
        self.history_storage_loaded = false;
    }

    /// 저장소가 있으면 참. 없고 불러오기 함수가 있으면 한 번만 불러온다.
    fn ensure_history_storage(&mut self) -> bool {
        if self.history_storage.is_some() {
            return true;
        }
        if self.history_storage_loaded {
            return false;
        }
        let Some(loader) = self.history_storage_loader.as_mut() else { return false };
        self.history_storage_loaded = true;
        if let Some(storage) = loader() {
            self.set_history_storage(storage);
            return true;
        }
        false
    }

    /// 위·아래 화살표로 되살릴 입력을 기록에 더한다(제출 성공 뒤 부른다).
    pub fn add_to_history(&mut self, text: &str) {
        let trimmed = js_trim(text);
        if trimmed.is_empty() {
            return;
        }
        if self.history.first().is_some_and(|h| h == trimmed) {
            return;
        }
        self.history.insert(0, trimmed.to_string());
        if self.history.len() > 100 {
            self.history.pop();
        }
        if self.ensure_history_storage()
            && let Some(s) = self.history_storage.as_mut()
        {
            s.add(trimmed);
        }
    }

    // ───────── 읽기 ─────────

    pub fn get_text(&self) -> String {
        self.state.lines.join("\n")
    }

    /// 붙여넣기 표지를 실제 내용으로 펼친 글.
    pub fn get_expanded_text(&self) -> String {
        self.expand_paste_markers(&self.state.lines.join("\n"))
    }

    fn expand_paste_markers(&self, text: &str) -> String {
        let mut result = text.to_string();
        for (id, content) in &self.pastes {
            let re = Regex::new(&format!(r"\[paste #{id}( (\+\d+ lines|\d+ chars))?\]")).expect("붙여넣기 표지 정규식");
            result = re.replace_all(&result, regex::NoExpand(content)).into_owned();
        }
        result
    }

    pub fn get_lines(&self) -> Vec<String> {
        self.state.lines.clone()
    }

    /// (줄, 바이트 열).
    pub fn get_cursor(&self) -> (usize, usize) {
        (self.state.cursor_line, self.state.cursor_col)
    }

    /// (줄, UTF-16 열) — 원본 `getCursor()`와 같은 단위.
    pub fn get_cursor_utf16(&self) -> (usize, usize) {
        let line = self.line(self.state.cursor_line);
        (self.state.cursor_line, utf16_len(&line[..self.state.cursor_col]))
    }

    fn line(&self, i: usize) -> &str {
        self.state.lines.get(i).map_or("", String::as_str)
    }

    fn cur_line(&self) -> &str {
        self.line(self.state.cursor_line)
    }

    fn text_before_cursor(&self) -> &str {
        &self.cur_line()[..self.state.cursor_col]
    }

    pub fn move_to_line_start(&mut self) {
        self.do_move_to_line_start();
    }
    pub fn move_to_line_end(&mut self) {
        self.do_move_to_line_end();
    }
    pub fn move_to_message_start(&mut self) {
        self.reset_kill_sequence();
        self.state.cursor_line = 0;
        self.set_cursor_col(0);
    }
    pub fn move_to_message_end(&mut self) {
        self.reset_kill_sequence();
        self.state.cursor_line = self.state.lines.len() - 1;
        let len = self.cur_line().len();
        self.set_cursor_col(len);
    }

    pub fn invalidate(&mut self) {
        *self.layout_cache.borrow_mut() = None;
    }

    fn bump_document_version(&mut self) {
        self.doc_version += 1;
    }

    fn is_editor_empty(&self) -> bool {
        self.state.lines.len() == 1 && self.state.lines[0].is_empty()
    }

    fn set_cursor_col(&mut self, col: usize) {
        self.state.cursor_col = col;
        self.preferred_visual_col = None;
    }

    fn reset_kill_sequence(&mut self) {
        self.last_action = None;
    }
}

mod autocomplete_ui;
mod input;
mod ops;
mod paint;

//! 이어받을 세션 선택기(원본 `components/session-selector.ts`의 `SessionSelectorComponent`·`SessionList`).
//!
//! 원본은 별 표시·이어받기 검사·삭제를 비동기로 부르며 그동안 입력을 얼린다(`starring`·`checking`). 여기서는 호출이 동기라 그 중간 상태가
//! 한 프레임도 보이지 않는다: 호출이 끝나면 곧바로 `browsing`·`confirming`·`settled`로 간다. 나머지(목록·검색·확인창·오류 줄)는 같다.

use std::cell::RefCell;
use std::rc::Rc;

use gjc_tui::component::{Component, ComponentRef, Container, component_ref};
use gjc_tui::components::{Input, Spacer, Text};
use gjc_tui::fuzzy::fuzzy_filter;
use gjc_tui::key_input::matches_key;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{padding, replace_tabs, truncate_to_width, visible_width};

use super::keybinding_matchers::matches_app_interrupt;
use super::dynamic_border::DynamicBorder;
use super::hook_selector::{HookSelector, HookSelectorOptions};
use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;
use crate::tool_render::render_utils::format_bytes;

/// 모델이 쓴 요약 줄 앞의 표지.
const SESSION_RECAP_LABEL: &str = "[AI recap]";

/// 선택기가 그리는 세션 한 줄(원본 `SessionInfo`의 표시용 부분).
/// 세션 경로를 골랐을 때 부르는 콜백.
pub type SelectHook = Box<dyn FnMut(&str) -> Result<(), String>>;
/// 세션을 지울 때 부르는 콜백(지웠으면 true).
pub type DeleteHook = Box<dyn FnMut(&SessionRow) -> Result<bool, String>>;
/// 세션 파일 꼬리를 읽어 살피는 함수.
pub type InspectHook = Box<dyn FnMut(&str) -> TailInspection>;
/// 즐겨찾기 표시를 바꾸는 콜백.
pub type StarHook = Box<dyn FnMut(&SessionRow, bool) -> Result<(), String>>;

#[derive(Clone, Debug, PartialEq)]
pub struct SessionRow {
    pub path: String,
    pub id: String,
    pub cwd: String,
    pub title: Option<String>,
    pub first_message: String,
    pub all_messages_text: String,
    /// 마지막으로 고친 때(에포크 ms).
    pub modified_ms: f64,
    pub size: u64,
    pub starred: bool,
    pub recap: Option<String>,
}

/// 이어받기 검사 결과(원본 `ResumeTailInspection`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TailInspection {
    Error(String),
    /// 끝이 이어 갈 수 없는 상태: 곧바로 연다.
    Terminal,
    /// 끝에 이어 갈 입력이 남았다: 확인을 묻는다.
    Resumable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumeAction {
    ContinueTail,
    OpenIdle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionSelection {
    Selected { path: String, action: ResumeAction },
    Cancelled,
}

/// 시각 의존 부분(시험이 고정할 수 있게 주입한다).
#[derive(Clone)]
pub struct SessionSelectorEnv {
    pub now_ms: Rc<dyn Fn() -> f64>,
    /// 일주일이 지난 날짜 글(원본 `Date.toLocaleDateString()`).
    pub local_date: Rc<dyn Fn(f64) -> String>,
}

#[derive(Default)]
pub struct SessionSelectorHooks {
    /// `onSelection`이 없을 때 고른 경로를 보낸다. 실패하면 목록에 오류 줄을 띄운다.
    pub on_select: Option<SelectHook>,
    pub on_cancel: Option<Box<dyn FnMut()>>,
    pub on_exit: Option<Box<dyn FnMut()>>,
    pub on_delete: Option<DeleteHook>,
    pub inspector: Option<InspectHook>,
    pub on_selection: Option<Box<dyn FnMut(SessionSelection)>>,
    pub on_set_starred: Option<StarHook>,
}

/// 원본 `sessionRowText`: 제어 문자를 지우고 줄바꿈은 공백으로.
fn session_row_text(value: &str) -> String {
    gjc_core::sanitize_text(value).replace('\n', " ")
}

fn prioritize_starred(rows: Vec<SessionRow>) -> Vec<SessionRow> {
    let (mut starred, rest): (Vec<_>, Vec<_>) = rows.into_iter().partition(|s| s.starred);
    starred.extend(rest);
    starred
}

/// 목록 하나(검색 입력 + 다섯 줄 창).
struct SessionList {
    all: Vec<SessionRow>,
    filtered: Vec<SessionRow>,
    selected: usize,
    search: Input,
    frozen: bool,
    has_star_handler: bool,
    env: SessionSelectorEnv,
    show_cwd: bool,
    /// 이번 입력에서 생긴 요청들(바깥이 처리한다).
    events: Vec<ListEvent>,
}

enum ListEvent {
    Select(SessionRow),
    Cancel,
    Exit,
    Delete(SessionRow),
    ToggleStar(SessionRow),
}

impl SessionList {
    fn new(all: Vec<SessionRow>, has_star_handler: bool, env: SessionSelectorEnv) -> Self {
        Self { filtered: prioritize_starred(all.clone()), all, selected: 0, search: Input::new(), frozen: false, has_star_handler, env, show_cwd: false, events: Vec::new() }
    }

    fn clamp(&mut self) {
        self.selected = if self.filtered.is_empty() { 0 } else { self.selected.min(self.filtered.len() - 1) };
    }

    fn filter(&mut self) {
        let query = self.search.value().to_string();
        let indices: Vec<usize> = (0..self.all.len()).collect();
        let all = &self.all;
        let hit = fuzzy_filter(&indices, &query, |&i| {
            let s = &all[i];
            [s.id.as_str(), s.title.as_deref().unwrap_or(""), s.cwd.as_str(), s.first_message.as_str(), s.recap.as_deref().unwrap_or(""), s.all_messages_text.as_str(), s.path.as_str()]
                .iter()
                .filter(|p| !p.is_empty())
                .copied()
                .collect::<Vec<_>>()
                .join(" ")
        });
        self.filtered = prioritize_starred(hit.into_iter().map(|i| self.all[i].clone()).collect());
        self.clamp();
    }

    fn remove(&mut self, path: &str) {
        if let Some(i) = self.all.iter().position(|s| s.path == path) {
            self.all.remove(i);
            self.filter();
        }
    }

    fn set_starred(&mut self, path: &str, starred: bool) {
        let Some(s) = self.all.iter_mut().find(|s| s.path == path) else { return };
        s.starred = starred;
        self.filter();
        self.selected = self.filtered.iter().position(|s| s.path == path).unwrap_or(0);
    }

    fn format_date(&self, modified_ms: f64) -> String {
        let minutes = ((self.env.now_ms)() - modified_ms) / 60000.0;
        let minutes = minutes.floor();
        if minutes < 1.0 {
            return "just now".into();
        }
        let plural = |n: f64, unit: &str| format!("{n} {unit}{}", if n == 1.0 { "" } else { "s" });
        if minutes < 60.0 {
            return format!("{} ago", plural(minutes, "minute"));
        }
        let hours = (minutes / 60.0).floor();
        if hours < 24.0 {
            return format!("{} ago", plural(hours, "hour"));
        }
        let days = (hours / 24.0).floor();
        if days == 1.0 {
            "1 day ago".into()
        } else if days < 7.0 {
            format!("{days} days ago")
        } else {
            (self.env.local_date)(modified_ms)
        }
    }

    fn render(&mut self, width: usize) -> Vec<String> {
        let t = theme();
        let mut lines = self.search.render(width);
        lines.push(String::new());
        if self.filtered.is_empty() {
            let msg = if self.show_cwd { "  No sessions found" } else { "  No sessions in current folder. Press Tab to view all." };
            lines.push(truncate_to_width(&t.fg(ThemeColor::Muted, msg), width, Ellipsis::Unicode, false));
            return lines;
        }
        let max_visible = 5usize;
        let n = self.filtered.len();
        let start = (self.selected as i64 - (max_visible / 2) as i64).min(n as i64 - max_visible as i64).max(0) as usize;
        let end = (start + max_visible).min(n);
        for index in start..end {
            let s = &self.filtered[index];
            let selected = index == self.selected;
            let cursor = format!("{} ", t.symbol("nav.cursor"));
            let cursor_width = visible_width(&cursor);
            let prefix = if selected { t.fg(ThemeColor::Accent, &cursor) } else { padding(cursor_width) };
            let message = session_row_text(&s.first_message).trim().to_string();
            let star = if s.starred { t.fg(ThemeColor::Warning, &format!("{} ", t.symbol("icon.star"))) } else { String::new() };
            let title_src = session_row_text(s.title.as_deref().unwrap_or(&message));
            let title = truncate_to_width(&title_src, width.saturating_sub(cursor_width + visible_width(&star)), Ellipsis::Unicode, false);
            lines.push(format!("{prefix}{star}{}", if selected { t.bold(&title) } else { title }));
            if let Some(recap) = &s.recap {
                let text = replace_tabs(&gjc_tui::autocomplete::sanitize_display_line(recap)).trim().to_string();
                lines.push(truncate_to_width(&format!("  {} {}", t.fg(ThemeColor::Muted, SESSION_RECAP_LABEL), t.fg(ThemeColor::Dim, &text)), width, Ellipsis::Unicode, false));
            } else if s.title.is_some() {
                lines.push(format!("  {}", t.fg(ThemeColor::Dim, &truncate_to_width(&message, width.saturating_sub(cursor_width), Ellipsis::Unicode, false))));
            }
            let info = format!("  {} {} {}", self.format_date(s.modified_ms), t.symbol("sep.dot"), format_bytes(s.size as f64));
            lines.push(t.fg(ThemeColor::Dim, &truncate_to_width(&info, width, Ellipsis::Unicode, false)));
            lines.push(String::new());
        }
        if start > 0 || end < n {
            lines.push(t.fg(ThemeColor::Muted, &format!("  ({}/{})", self.selected + 1, n)));
        }
        if self.has_star_handler {
            lines.push(t.fg(ThemeColor::Muted, &truncate_to_width("  [Ctrl+S to star/unstar selected session]", width, Ellipsis::Unicode, false)));
        }
        lines.push(String::new());
        lines.push(t.fg(ThemeColor::Muted, "  [Del to delete selected transcript/artifacts, Enter to select, Esc to cancel]"));
        lines
    }

    fn handle_input(&mut self, data: &str) {
        if matches_app_interrupt(data) {
            self.events.push(ListEvent::Cancel);
            return;
        }
        if matches_key(data, "ctrl+c") {
            self.events.push(ListEvent::Exit);
            return;
        }
        if self.frozen {
            return;
        }
        let selected = self.filtered.get(self.selected).cloned();
        let shift = |me: &mut Self, delta: i64| {
            if me.filtered.is_empty() {
                return;
            }
            me.selected = (me.selected as i64 + delta).max(0) as usize;
            me.clamp();
        };
        if matches_key(data, "ctrl+s") {
            if let Some(s) = selected {
                self.events.push(ListEvent::ToggleStar(s));
            }
        } else if matches_key(data, "delete") {
            if let Some(s) = selected {
                self.events.push(ListEvent::Delete(s));
            }
        } else if matches_key(data, "up") {
            shift(self, -1);
        } else if matches_key(data, "down") {
            shift(self, 1);
        } else if matches_key(data, "pageUp") {
            shift(self, -5);
        } else if matches_key(data, "pageDown") {
            shift(self, 5);
        } else if matches_key(data, "enter") || matches_key(data, "return") || data == "\n" {
            if let Some(s) = selected {
                self.events.push(ListEvent::Select(s));
            }
        } else {
            self.search.handle_input(data);
            self.filter();
        }
    }
}

enum State {
    Browsing,
    Confirming,
    Settled,
}

/// 나중에 바깥이 열고 닫는 확인창.
type Dialog = Rc<RefCell<HookSelector>>;

#[derive(Clone)]
enum DialogEvent {
    ResumeYes,
    ResumeNo,
    ResumeCancel,
    DeleteYes,
    DeleteNo,
    DeleteCancel,
}

pub struct SessionSelectorComponent {
    list: SessionList,
    message: Option<String>,
    dialog: Option<Dialog>,
    dialog_events: Rc<RefCell<Vec<DialogEvent>>>,
    pending: Option<(SessionRow, ResumeAction)>,
    delete_target: Option<SessionRow>,
    state: State,
    hooks: SessionSelectorHooks,
    request_render: Option<Rc<dyn Fn()>>,
}

impl SessionSelectorComponent {
    pub fn new(sessions: Vec<SessionRow>, env: SessionSelectorEnv, hooks: SessionSelectorHooks) -> Self {
        let list = SessionList::new(sessions, hooks.on_set_starred.is_some(), env);
        Self { list, message: None, dialog: None, dialog_events: Rc::new(RefCell::new(Vec::new())), pending: None, delete_target: None, state: State::Browsing, hooks, request_render: None }
    }

    pub fn set_on_request_render(&mut self, f: Rc<dyn Fn()>) {
        self.request_render = Some(f);
    }

    fn render_request(&self) {
        if let Some(f) = &self.request_render {
            f();
        }
    }

    fn show_error(&mut self, message: &str) {
        let flat = replace_tabs(message);
        self.message = Some(flat.chars().take(200).collect());
    }

    fn settle(&mut self, selection: SessionSelection) {
        if matches!(self.state, State::Settled) {
            return;
        }
        self.state = State::Settled;
        self.list.frozen = true;
        self.dialog = None;
        if let Some(f) = self.hooks.on_selection.as_mut() {
            f(selection);
        } else {
            match selection {
                SessionSelection::Selected { path, .. } => self.dispatch_select(&path),
                SessionSelection::Cancelled => {
                    if let Some(f) = self.hooks.on_cancel.as_mut() {
                        f();
                    }
                }
            }
        }
    }

    fn dispatch_select(&mut self, path: &str) {
        let Some(f) = self.hooks.on_select.as_mut() else { return };
        if let Err(e) = f(path) {
            if !matches!(self.state, State::Settled) {
                self.state = State::Browsing;
                self.list.frozen = false;
            }
            self.show_error(&e);
            self.render_request();
        }
    }

    fn select(&mut self, session: SessionRow) {
        if self.hooks.inspector.is_none() {
            self.dispatch_select(&session.path);
            return;
        }
        if !matches!(self.state, State::Browsing) {
            return;
        }
        self.message = None;
        let inspection = (self.hooks.inspector.as_mut().expect("검사기"))(&session.path);
        match inspection {
            TailInspection::Error(reason) => {
                self.show_error(&format!("Unable to inspect session ({reason})."));
            }
            TailInspection::Terminal => self.settle(SessionSelection::Selected { path: session.path, action: ResumeAction::OpenIdle }),
            TailInspection::Resumable => {
                self.state = State::Confirming;
                let events = self.dialog_events.clone();
                let (e1, e2) = (events.clone(), events);
                let dialog = HookSelector::new(
                    "Resume this session?",
                    vec!["Yes".into(), "No".into()],
                    Box::new(move |option| e1.borrow_mut().push(if option == "Yes" { DialogEvent::ResumeYes } else { DialogEvent::ResumeNo })),
                    Box::new(move || e2.borrow_mut().push(DialogEvent::ResumeCancel)),
                    HookSelectorOptions { accelerator_map: vec![("y".into(), "Yes".into()), ("n".into(), "No".into())], ..Default::default() },
                );
                self.dialog = Some(Rc::new(RefCell::new(dialog)));
                self.pending = Some((session, ResumeAction::ContinueTail));
            }
        }
    }

    fn show_delete_confirmation(&mut self, session: SessionRow) {
        if !matches!(self.state, State::Browsing) || self.dialog.is_some() {
            return;
        }
        let from_title = session.title.as_deref().map(session_row_text).unwrap_or_default();
        let display = if !from_title.is_empty() {
            from_title
        } else {
            let first: String = session_row_text(&session.first_message).chars().take(40).collect();
            if first.is_empty() { session.id.clone() } else { first }
        };
        let events = self.dialog_events.clone();
        let (e1, e2) = (events.clone(), events);
        let dialog = HookSelector::new(
            &format!("Delete selected session transcript and artifacts?\n{display}\nThis cannot be undone. Other sessions and topic/history metadata are not deleted."),
            vec!["Yes".into(), "No".into()],
            Box::new(move |option| e1.borrow_mut().push(if option == "Yes" { DialogEvent::DeleteYes } else { DialogEvent::DeleteNo })),
            Box::new(move || e2.borrow_mut().push(DialogEvent::DeleteCancel)),
            HookSelectorOptions::default(),
        );
        self.dialog = Some(Rc::new(RefCell::new(dialog)));
        self.delete_target = Some(session);
    }

    fn toggle_star(&mut self, session: SessionRow) {
        if !matches!(self.state, State::Browsing) || self.dialog.is_some() {
            return;
        }
        let Some(f) = self.hooks.on_set_starred.as_mut() else { return };
        self.message = None;
        let starred = !session.starred;
        match f(&session, starred) {
            Ok(()) => self.list.set_starred(&session.path, starred),
            Err(e) => self.show_error(&e),
        }
    }

    fn process_dialog(&mut self) {
        let events: Vec<DialogEvent> = self.dialog_events.borrow_mut().drain(..).collect();
        for e in events {
            if self.dialog.is_none() {
                continue;
            }
            match e {
                DialogEvent::ResumeYes => {
                    if let Some((s, action)) = self.pending.take() {
                        self.settle(SessionSelection::Selected { path: s.path, action });
                    }
                }
                DialogEvent::ResumeNo | DialogEvent::ResumeCancel => {
                    self.pending = None;
                    self.settle(SessionSelection::Cancelled);
                }
                DialogEvent::DeleteYes => {
                    if let Some(s) = self.delete_target.take() {
                        self.message = None;
                        if let Some(f) = self.hooks.on_delete.as_mut() {
                            match f(&s) {
                                Ok(true) => self.list.remove(&s.path),
                                Ok(false) => {}
                                Err(msg) => self.show_error(&msg),
                            }
                        }
                    }
                    self.dialog = None;
                }
                DialogEvent::DeleteNo | DialogEvent::DeleteCancel => {
                    self.delete_target = None;
                    self.dialog = None;
                }
            }
        }
    }

    fn process_list(&mut self) {
        let events: Vec<ListEvent> = std::mem::take(&mut self.list.events);
        for e in events {
            match e {
                ListEvent::Select(s) => self.select(s),
                ListEvent::Cancel => {
                    if !matches!(self.state, State::Settled) {
                        self.settle(SessionSelection::Cancelled);
                    }
                }
                ListEvent::Exit => {
                    self.state = State::Settled;
                    self.list.frozen = true;
                    if let Some(f) = self.hooks.on_exit.as_mut() {
                        f();
                    }
                }
                ListEvent::Delete(s) => self.show_delete_confirmation(s),
                ListEvent::ToggleStar(s) => self.toggle_star(s),
            }
        }
    }

    pub fn is_settled(&self) -> bool {
        matches!(self.state, State::Settled)
    }
}

impl Component for SessionSelectorComponent {
    fn render(&mut self, width: usize) -> Vec<String> {
        let t = theme();
        let width = width.max(1);
        let mut c = Container::new();
        c.add_child(component_ref(Spacer::new(1)));
        c.add_child(component_ref(Text::new(t.bold("Resume Session"), 1, 0, None)));
        c.add_child(component_ref(Spacer::new(1)));
        c.add_child(component_ref(DynamicBorder::new(None)));
        c.add_child(component_ref(Spacer::new(1)));
        if let Some(m) = &self.message {
            c.add_child(component_ref(Text::new(t.fg(ThemeColor::Error, &format!("Error: {m}")), 1, 0, None)));
            c.add_child(component_ref(Spacer::new(1)));
        }
        let mut lines = c.render(width);
        lines.extend(self.list.render(width));
        let mut tail = Container::new();
        tail.add_child(component_ref(Spacer::new(1)));
        tail.add_child(component_ref(DynamicBorder::new(None)));
        if let Some(d) = &self.dialog {
            tail.add_child(d.clone() as ComponentRef);
        }
        lines.extend(tail.render(width));
        lines
    }

    fn handle_input(&mut self, data: &str) -> bool {
        if let Some(d) = self.dialog.clone() {
            d.borrow_mut().handle_input(data);
            self.process_dialog();
        } else {
            self.list.handle_input(data);
            self.process_list();
        }
        true
    }

    fn invalidate(&mut self) {}

    fn name(&self) -> &'static str {
        "SessionSelectorComponent"
    }
}

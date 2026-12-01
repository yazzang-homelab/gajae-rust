//! 입력 기록(원본 `HistoryStorage`를 입력창과 Ctrl+R 검색에 잇는 몫): 입력창 위/아래 기록의 저장소 어댑터(원본
//! `Editor.setHistoryStorage`·`setHistoryStorageLoader`)와 기록 검색 창(원본 `HistorySearchComponent`, `showHistorySearch`).
//!
//! 저장소는 프로세스에 하나다(원본 `HistoryStorage.#instance`): 처음 쓸 때 연다. `history.enabled: false`면 열지 않는다
//! (원본 `ensureHistoryStorage`).

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use gjc_session::history_storage::{HistoryEntry, HistoryStorage};
use gjc_tui::component::{Component, ComponentRef};
use gjc_tui::components::{Input, Spacer, Text};
use gjc_tui::key_input::matches_key;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{padding, truncate_to_width, visible_width};
use gjc_ui::components::dynamic_border::DynamicBorder;
use gjc_ui::components::keybinding_matchers::matches_app_interrupt;
use gjc_ui::theme_keys::ThemeColor;
use gjc_ui::theme_state::theme;

use super::driver::App;
use super::selector::{SelectorEvent, SelectorEvents};

thread_local! {
    /// 연 저장소(경로별). 열기에 실패했으면 `None`을 기억해 다시 시도하지 않는다(원본은 실패를 경고로 남기고 기록 없이 돈다).
    static OPENED: RefCell<Option<(PathBuf, Option<HistoryStorage>)>> = const { RefCell::new(None) };
}

/// 원본 `ensureHistoryStorage`: `history.enabled`가 거짓이면 없음. 처음이면 `<data>/history.db`를 연다.
pub fn ensure_storage(paths: &gjc_session::Paths, cwd: &std::path::Path) -> Option<HistoryStorage> {
    let path = paths.history_db();
    if let Some(found) = OPENED.with(|o| o.borrow().as_ref().filter(|(p, _)| *p == path).map(|(_, s)| s.clone())) {
        return found;
    }
    if gjc_session::Settings::load(paths, cwd).get_bool("history.enabled") == Some(false) {
        return None;
    }
    // 원본은 실패를 로그 파일에만 남긴다(화면 알림 없음). 이 실행기는 로그 파일이 없어 조용히 기록 없이 돈다.
    let opened = HistoryStorage::open(&path).ok();
    OPENED.with(|o| *o.borrow_mut() = Some((path, opened.clone())));
    opened
}

/// 입력창이 쓰는 기록 저장소(원본 `Editor`의 `HistoryStorage` 인터페이스): 프로젝트 폴더(`getProjectDir`) 기준으로 쓰고 읽는다.
struct EditorHistory {
    storage: HistoryStorage,
    cwd: String,
}

impl gjc_tui::components::editor::HistoryStorage for EditorHistory {
    fn add(&mut self, prompt: &str) {
        // 원본은 쓰기 실패를 로그에만 남긴다.
        let _ = self.storage.add(prompt, Some(&self.cwd));
    }

    fn get_recent(&self, limit: usize) -> Vec<String> {
        self.storage.get_recent(limit, Some(&self.cwd)).into_iter().map(|e| e.prompt).collect()
    }
}

/// 원본 `setHistoryStorageLoader(() => this.ensureHistoryStorage())`: 입력창이 처음 기록을 쓰거나 넘길 때 저장소를 연다.
pub fn editor_loader(paths: gjc_session::Paths, cwd: PathBuf) -> gjc_tui::components::editor::HistoryStorageLoader {
    Box::new(move || {
        let storage = ensure_storage(&paths, &cwd)?;
        Some(Box::new(EditorHistory { storage, cwd: cwd.to_string_lossy().into_owned() }) as Box<dyn gjc_tui::components::editor::HistoryStorage>)
    })
}

/// 원본 `HistoryResultsList`: 결과 목록(최대 10줄, 고른 줄을 가운데로).
struct ResultsList {
    results: Vec<HistoryEntry>,
    selected: usize,
}

const MAX_VISIBLE: usize = 10;
const RESULT_LIMIT: usize = 100;

impl ResultsList {
    fn render(&self, width: usize) -> Vec<String> {
        let t = theme();
        if self.results.is_empty() {
            return vec![t.fg(ThemeColor::Muted, "  No matching history")];
        }
        let len = self.results.len();
        let start = (self.selected as i64 - (MAX_VISIBLE / 2) as i64).min(len as i64 - MAX_VISIBLE as i64).max(0) as usize;
        let end = (start + MAX_VISIBLE).min(len);
        let cursor_symbol = format!("{} ", t.nav().cursor);
        let cursor_width = visible_width(&cursor_symbol);
        let mut lines = Vec::new();
        for (i, entry) in self.results.iter().enumerate().take(end).skip(start) {
            let selected = i == self.selected;
            let cursor = if selected { t.fg(ThemeColor::Accent, &cursor_symbol) } else { padding(cursor_width) };
            let normalized = entry.prompt.split_whitespace().collect::<Vec<_>>().join(" ");
            let truncated = truncate_to_width(&normalized, width.saturating_sub(cursor_width), Ellipsis::Unicode, false);
            lines.push(format!("{cursor}{}", if selected { t.bold(&truncated) } else { truncated }));
        }
        if start > 0 || end < len {
            let scroll = format!("  ({}/{len})", self.selected + 1);
            lines.push(t.fg(ThemeColor::Muted, &truncate_to_width(&scroll, width, Ellipsis::Omit, false)));
        }
        lines
    }
}

/// 원본 `HistorySearchComponent`: 검색 입력이 비면 최근 기록, 있으면 검색 결과(모두 프로젝트 폴더 기준, 최대 100개).
pub struct HistorySearch {
    storage: HistoryStorage,
    cwd: String,
    input: Input,
    list: ResultsList,
    events: SelectorEvents,
}

impl HistorySearch {
    pub fn new(storage: HistoryStorage, cwd: String, events: SelectorEvents) -> Self {
        let mut input = Input::new();
        // 원본 `onEscape`: 입력창 자체의 Esc(중단 키를 다른 키로 바꾼 경우)도 닫는다.
        let cancel = events.clone();
        input.on_escape = Some(Box::new(move || cancel.borrow_mut().push_back(SelectorEvent::Cancel)));
        let mut s = Self { storage, cwd, input, list: ResultsList { results: Vec::new(), selected: 0 }, events };
        s.update_results();
        s
    }

    fn update_results(&mut self) {
        let query = self.input.value().trim().to_string();
        self.list.results = if query.is_empty() { self.storage.get_recent(RESULT_LIMIT, Some(&self.cwd)) } else { self.storage.search(&query, RESULT_LIMIT, Some(&self.cwd)) };
        self.list.selected = 0;
    }

    fn select(&mut self) {
        if let Some(entry) = self.list.results.get(self.list.selected) {
            self.events.borrow_mut().push_back(SelectorEvent::Select(entry.prompt.clone()));
        }
    }
}

impl Component for HistorySearch {
    fn render(&mut self, width: usize) -> Vec<String> {
        let t = theme();
        let mut out = Vec::new();
        out.extend(Spacer::new(1).render(width));
        out.extend(Text::new(t.bold("Search History (Ctrl+R)"), 1, 0, None).render(width));
        out.extend(Spacer::new(1).render(width));
        out.extend(DynamicBorder::new(None).render(width));
        out.extend(Spacer::new(1).render(width));
        out.extend(self.input.render(width));
        out.extend(Spacer::new(1).render(width));
        out.extend(self.list.render(width));
        out.extend(Spacer::new(1).render(width));
        out.extend(Text::new(t.fg(ThemeColor::Muted, "up/down navigate  enter select  esc cancel"), 1, 0, None).render(width));
        out.extend(Spacer::new(1).render(width));
        out.extend(DynamicBorder::new(None).render(width));
        out
    }

    fn handle_input(&mut self, data: &str) -> bool {
        if matches_key(data, "up") {
            if !self.list.results.is_empty() {
                self.list.selected = self.list.selected.saturating_sub(1);
            }
            return true;
        }
        if matches_key(data, "down") {
            if !self.list.results.is_empty() {
                self.list.selected = (self.list.selected + 1).min(self.list.results.len() - 1);
            }
            return true;
        }
        if matches_key(data, "enter") || matches_key(data, "return") || data == "\n" {
            self.select();
            return true;
        }
        if matches_app_interrupt(data) {
            self.events.borrow_mut().push_back(SelectorEvent::Cancel);
            return true;
        }
        self.input.handle_input(data);
        self.update_results();
        true
    }

    fn invalidate(&mut self) {
        self.input.invalidate();
    }

    fn name(&self) -> &'static str {
        "HistorySearch"
    }

    // 원본은 `Container`라 포커스 표식이 없다: 검색 입력은 포커스를 받지 않은 모양(커서 표식 없음)으로 그린다.
    fn is_focusable(&self) -> bool {
        true
    }
}

/// 원본 `showHistorySearch`: 저장소가 없으면(기록 끔·열기 실패) 아무것도 하지 않는다. 고르면 입력창 글을 바꾼다.
pub fn show(app: &mut App) {
    let Some(storage) = ensure_storage(&app.paths, &app.cwd) else { return };
    let cwd = app.cwd.to_string_lossy().into_owned();
    let component: ComponentRef = Rc::new(RefCell::new(HistorySearch::new(storage, cwd, app.selector_events())));
    app.open_selector(
        component.clone(),
        component,
        Box::new(|app, ev| match ev {
            SelectorEvent::Select(prompt) => {
                app.close_selector();
                app.editor.borrow_mut().inner.set_text(&prompt);
                app.dirty.set(true);
            }
            SelectorEvent::Cancel => app.close_selector(),
            SelectorEvent::Preview(_) => {}
        }),
    );
}

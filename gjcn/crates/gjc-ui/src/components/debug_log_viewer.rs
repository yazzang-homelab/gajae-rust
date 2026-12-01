//! `/debug`의 `View: recent logs` 로그 뷰어(원본 `debug/log-viewer.ts`의 `DebugLogViewerModel`·
//! `DebugLogViewerComponent`와 `debug/log-formatting.ts`).
//!
//! 오늘 로그 꼬리 50줄부터 보여 주고, 위로 올라가거나 Ctrl+O·Enter·→로 오래된 로그를 50줄씩 더 편다.
//! 글자를 치면 필터가 되고 Ctrl+P는 이 프로세스 pid만, Ctrl+A는 보이는 줄 전체 선택, ←/→는 접기·펴기,
//! Ctrl+C는 선택 줄을 복사용 본문으로 앱에 넘긴다. Esc는 디버그 선택기로 돌아간다.
//!
//! 원본이 `createDebugLogSource`로 넘기는 파일 읽기(`DebugLogSource`)는 `gjc_tools::debug_report`에 있다.
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use gjc_core::sanitize::sanitize_text;
use gjc_tui::component::Component;
use gjc_tui::key_input::{extract_printable_text, matches_key};
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{padding, replace_tabs, truncate_to_width, visible_width, wrap_text_with_ansi};
use gjc_tools::debug_report::DebugLogSource;

use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;

pub const SESSION_BOUNDARY_WARNING: &str = "### WARNING - Logs above are older than current session!";
pub const LOAD_OLDER_LABEL: &str = "### MOVE UP TO LOAD MORE...";

const INITIAL_LOG_CHUNK: usize = 50;
const LOAD_OLDER_CHUNK: usize = 50;

struct LogEntry {
    raw_line: String,
    timestamp_ms: Option<i64>,
    pid: Option<i64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CursorToken {
    Log(usize),
    LoadOlder,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ViewerRow {
    Warning,
    LoadOlder,
    Log(usize),
}

/// 뷰어가 앱에 부탁하는 일(앱 쪽이 큐로 받아 처리한다).
pub enum DebugLogEvent {
    /// Esc: 뷰어를 닫고 디버그 선택기로 돌아간다.
    Exit,
    /// Ctrl+C: 선택 줄 본문을 클립보드로 옮긴 뒤 `set_status`로 결과를 알린다.
    Copy(String),
    /// 원본 `onStatus`: 대화 상태 줄(흐리게)에도 같은 문구를 둔다.
    Status(String),
    /// 원본 `onError`: 대화 오류 줄에 문구를 둔다.
    Error(String),
}

/// 원본 `splitLogText`.
fn split_log_text(text: &str) -> Vec<String> {
    text.split('\n').filter(|l| !l.is_empty()).map(str::to_string).collect()
}

/// 원본 `buildLogCopyPayload`: 씻은 뒤 빈 줄을 빼고 줄바꿈으로 잇는다.
pub fn build_log_copy_payload(lines: &[String]) -> String {
    lines.iter().map(|l| sanitize_text(l)).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\n")
}

/// 원본 `formatDebugLogLine`.
fn format_debug_log_line(line: &str, max_width: usize) -> String {
    truncate_to_width(&replace_tabs(&sanitize_text(line)), max_width.max(1), Ellipsis::Unicode, false)
}

/// 원본 `formatDebugLogExpandedLines`.
fn format_debug_log_expanded_lines(line: &str, max_width: usize) -> Vec<String> {
    let normalized = replace_tabs(&sanitize_text(line));
    let width = max_width.max(1);
    if normalized.is_empty() {
        return vec![String::new()];
    }
    normalized.split('\n').flat_map(|segment| wrap_text_with_ansi(segment, width)).collect()
}

/// 원본 `parseDebugLogTimestampMs`: 줄 JSON의 `timestamp`(ISO 8601)를 epoch ms로.
fn parse_debug_log_timestamp_ms(line: &str) -> Option<i64> {
    let parsed: serde_json::Value = serde_json::from_str(line).ok()?;
    let ts = parsed.get("timestamp")?.as_str()?;
    parse_iso8601_ms(ts)
}

/// 원본 `parseDebugLogPid`: 줄 JSON의 `pid`(숫자).
fn parse_debug_log_pid(line: &str) -> Option<i64> {
    let parsed: serde_json::Value = serde_json::from_str(line).ok()?;
    parsed.get("pid")?.as_i64().or_else(|| parsed.get("pid").and_then(|v| v.as_f64()).map(|f| f as i64))
}

/// `YYYY-MM-DD[T ]HH:MM:SS(.sss)?(Z|±HH:MM)` → epoch ms(그레고리 일 수 계산, JS `Date.parse`의 ISO 갈래만).
fn parse_iso8601_ms(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b' ') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let num = |i: usize, n: usize| -> Option<i64> { s[i..i + n].parse::<i64>().ok() };
    let (y, mo, d) = (num(0, 4)?, num(5, 2)?, num(8, 2)?);
    let (h, mi, sec) = (num(11, 2)?, num(14, 2)?, num(17, 2)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    let mut i = 19;
    let mut frac = 0i64;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        let digits = &s[start..i];
        if digits.is_empty() {
            return None;
        }
        let mut v: i64 = digits.parse().ok()?;
        for _ in digits.len()..3 {
            v *= 10;
        }
        for _ in 3..digits.len() {
            v /= 10;
        }
        frac = v;
    }
    let offset_min: i64 = if i >= b.len() {
        return None;
    } else if b[i] == b'Z' {
        0
    } else if b[i] == b'+' || b[i] == b'-' {
        let sign = if b[i] == b'-' { -1 } else { 1 };
        if i + 6 > b.len() || b[i + 3] != b':' {
            return None;
        }
        let (oh, om) = (num(i + 1, 2)?, num(i + 4, 2)?);
        sign * (oh * 60 + om)
    } else {
        return None;
    };
    // days-from-civil (Howard Hinnant): 그레고리력 날짜 → 1970-01-01부터의 일 수.
    let y_adj = if mo <= 2 { y - 1 } else { y };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400;
    let doy = (153 * (if mo > 2 { mo - 3 } else { mo + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some((((days * 24 + h) * 60 + mi - offset_min) * 60 + sec) * 1000 + frac)
}

/// 원본 `DebugLogViewerModel`.
pub struct DebugLogViewerModel {
    entries: Vec<LogEntry>,
    rows: Vec<ViewerRow>,
    visible_log_indices: Vec<usize>,
    selectable_row_indices: Vec<usize>,
    cursor_selectable_index: usize,
    selection_anchor_selectable_index: Option<usize>,
    expanded_log_indices: HashSet<usize>,
    filter_query: String,
    process_start_ms: i64,
    loaded_start_index: usize,
    process_filter_enabled: bool,
    process_pid: i64,
    has_older_logs: Option<Box<dyn Fn() -> bool>>,
    load_older_logs: Option<Box<dyn FnMut(usize) -> std::io::Result<String>>>,
}

impl DebugLogViewerModel {
    pub fn new(
        log_text: &str,
        process_start_ms: i64,
        process_pid: i64,
        has_older_logs: Option<Box<dyn Fn() -> bool>>,
        load_older_logs: Option<Box<dyn FnMut(usize) -> std::io::Result<String>>>,
    ) -> Self {
        let entries: Vec<LogEntry> = split_log_text(log_text)
            .into_iter()
            .map(|raw_line| LogEntry { timestamp_ms: parse_debug_log_timestamp_ms(&raw_line), pid: parse_debug_log_pid(&raw_line), raw_line })
            .collect();
        let loaded_start_index = entries.len().saturating_sub(INITIAL_LOG_CHUNK);
        let mut m = Self {
            entries,
            rows: Vec::new(),
            visible_log_indices: Vec::new(),
            selectable_row_indices: Vec::new(),
            cursor_selectable_index: 0,
            selection_anchor_selectable_index: None,
            expanded_log_indices: HashSet::new(),
            filter_query: String::new(),
            process_start_ms,
            loaded_start_index,
            process_filter_enabled: false,
            process_pid,
            has_older_logs,
            load_older_logs,
        };
        m.rebuild_rows(None, None);
        m
    }

    pub fn log_count(&self) -> usize {
        self.entries.len()
    }

    pub fn visible_log_count(&self) -> usize {
        self.visible_log_indices.len()
    }

    pub fn rows(&self) -> &[ViewerRow] {
        &self.rows
    }

    pub fn cursor_row_index(&self) -> Option<usize> {
        self.selectable_row_indices.get(self.cursor_selectable_index).copied()
    }

    pub fn cursor_log_index(&self) -> Option<usize> {
        match self.cursor_row() {
            Some(ViewerRow::Log(i)) => Some(*i),
            _ => None,
        }
    }

    pub fn filter_query(&self) -> &str {
        &self.filter_query
    }

    pub fn cursor_row_kind(&self) -> Option<ViewerRow> {
        self.cursor_row().copied()
    }

    pub fn expanded_count(&self) -> usize {
        self.expanded_log_indices.len()
    }

    pub fn is_process_filter_enabled(&self) -> bool {
        self.process_filter_enabled
    }

    pub fn is_cursor_at_first_selectable_row(&self) -> bool {
        self.cursor_selectable_index == 0
    }

    pub fn get_raw_line(&self, log_index: usize) -> &str {
        self.entries.get(log_index).map(|e| e.raw_line.as_str()).unwrap_or("")
    }

    pub fn set_filter_query(&mut self, query: String) {
        if query == self.filter_query {
            return;
        }
        self.filter_query = query;
        self.rebuild_rows(None, None);
    }

    pub fn toggle_process_filter(&mut self) {
        self.process_filter_enabled = !self.process_filter_enabled;
        self.rebuild_rows(None, None);
    }

    pub fn move_cursor(&mut self, delta: i64, extend_selection: bool) {
        if self.selectable_row_indices.is_empty() {
            return;
        }
        if extend_selection
            && self.selection_anchor_selectable_index.is_none()
            && matches!(self.cursor_row(), Some(ViewerRow::Log(_)))
        {
            self.selection_anchor_selectable_index = Some(self.cursor_selectable_index);
        }
        let last = self.selectable_row_indices.len() as i64 - 1;
        self.cursor_selectable_index = (self.cursor_selectable_index as i64 + delta).clamp(0, last) as usize;
        if !extend_selection {
            self.selection_anchor_selectable_index = None;
        }
        if !matches!(self.cursor_row(), Some(ViewerRow::Log(_))) && !extend_selection {
            self.selection_anchor_selectable_index = None;
        }
    }

    pub fn get_selected_log_indices(&self) -> Vec<usize> {
        if self.selectable_row_indices.is_empty() {
            return Vec::new();
        }
        let Some(anchor) = self.selection_anchor_selectable_index else {
            return match self.cursor_row() {
                Some(ViewerRow::Log(i)) => vec![*i],
                _ => Vec::new(),
            };
        };
        let (min, max) = (anchor.min(self.cursor_selectable_index), anchor.max(self.cursor_selectable_index));
        let mut selected = Vec::new();
        for i in min..=max {
            if let Some(row_index) = self.selectable_row_indices.get(i)
                && let Some(ViewerRow::Log(log_index)) = self.rows.get(*row_index)
            {
                selected.push(*log_index);
            }
        }
        selected
    }

    pub fn get_selected_count(&self) -> usize {
        self.get_selected_log_indices().len()
    }

    pub fn is_selected(&self, log_index: usize) -> bool {
        self.get_selected_log_indices().contains(&log_index)
    }

    pub fn is_expanded(&self, log_index: usize) -> bool {
        self.expanded_log_indices.contains(&log_index)
    }

    pub fn expand_selected(&mut self) {
        for index in self.get_selected_log_indices() {
            self.expanded_log_indices.insert(index);
        }
    }

    pub fn collapse_selected(&mut self) {
        for index in self.get_selected_log_indices() {
            self.expanded_log_indices.remove(&index);
        }
    }

    pub fn get_selected_raw_lines(&self) -> Vec<String> {
        self.get_selected_log_indices().iter().map(|i| self.get_raw_line(*i).to_string()).collect()
    }

    pub fn select_all_visible(&mut self) {
        if self.selectable_row_indices.is_empty() {
            return;
        }
        let mut first: Option<usize> = None;
        let mut last: Option<usize> = None;
        for (i, row_index) in self.selectable_row_indices.iter().enumerate() {
            if matches!(self.rows.get(*row_index), Some(ViewerRow::Log(_))) {
                if first.is_none() {
                    first = Some(i);
                }
                last = Some(i);
            }
        }
        if let (Some(f), Some(l)) = (first, last) {
            self.selection_anchor_selectable_index = Some(f);
            self.cursor_selectable_index = l;
        }
    }

    pub fn can_load_older(&self) -> bool {
        self.loaded_start_index > 0 || self.has_external_older_logs()
    }

    /// 원본 `loadOlder`: 메모리의 앞줄을 먼저 펴고, 다 폈으면 외부(파일)에서 오래된 날짜를 가져와 앞에 붙인다.
    pub fn load_older(&mut self, additional_count: usize) -> std::io::Result<bool> {
        if self.loaded_start_index > 0 {
            return Ok(self.load_older_in_memory(additional_count));
        }
        if self.load_older_logs.is_none() || !self.has_external_older_logs() {
            return Ok(false);
        }
        let older_text = (self.load_older_logs.as_mut().unwrap())(1)?;
        if older_text.is_empty() {
            if !self.has_external_older_logs() {
                self.rebuild_rows(None, None);
            }
            return Ok(false);
        }
        let added = self.prepend_logs(&older_text);
        if added == 0 {
            if !self.has_external_older_logs() {
                self.rebuild_rows(None, None);
            }
            return Ok(false);
        }
        Ok(self.load_older_in_memory(additional_count))
    }

    /// 원본 `prependLogs`: 앞에 온 만큼 기존 인덱스·커서·앵커를 밀어 준다. 추가한 줄 수를 돌려준다.
    pub fn prepend_logs(&mut self, log_text: &str) -> usize {
        let previous_cursor = self.cursor_token();
        let previous_anchor = self.anchor_log_index();
        let new_entries: Vec<LogEntry> = split_log_text(log_text)
            .into_iter()
            .map(|raw_line| LogEntry { timestamp_ms: parse_debug_log_timestamp_ms(&raw_line), pid: parse_debug_log_pid(&raw_line), raw_line })
            .collect();
        if new_entries.is_empty() {
            return 0;
        }
        let offset = new_entries.len();
        let mut merged = new_entries;
        merged.append(&mut self.entries);
        self.entries = merged;
        self.loaded_start_index += offset;
        self.expanded_log_indices = self.expanded_log_indices.iter().map(|i| i + offset).collect();
        let adjusted_cursor = match previous_cursor {
            Some(CursorToken::Log(i)) => Some(CursorToken::Log(i + offset)),
            other => other,
        };
        let adjusted_anchor = previous_anchor.map(|i| i + offset);
        self.rebuild_rows(adjusted_cursor, adjusted_anchor);
        offset
    }

    fn load_older_in_memory(&mut self, additional_count: usize) -> bool {
        if self.loaded_start_index == 0 {
            return false;
        }
        let requested = additional_count.max(1);
        let next_start = self.loaded_start_index.saturating_sub(requested);
        if next_start == self.loaded_start_index {
            return false;
        }
        self.loaded_start_index = next_start;
        self.rebuild_rows(None, None);
        true
    }

    fn rebuild_rows(&mut self, previous_cursor: Option<CursorToken>, previous_anchor_log_index: Option<usize>) {
        let previous_cursor = previous_cursor.or_else(|| self.cursor_token());
        let previous_anchor_log_index = previous_anchor_log_index.or_else(|| self.anchor_log_index());
        let query = self.filter_query.to_lowercase();
        let mut visible = Vec::new();
        for i in self.loaded_start_index..self.entries.len() {
            if self.matches_filters(&self.entries[i], &query) {
                visible.push(i);
            }
        }
        self.visible_log_indices = visible;

        let mut rows: Vec<ViewerRow> = Vec::new();
        if self.has_older_entries(&query) {
            rows.push(ViewerRow::LoadOlder);
        }
        let mut older_seen = false;
        let mut warning_inserted = false;
        for &log_index in &self.visible_log_indices {
            if let Some(timestamp_ms) = self.entries[log_index].timestamp_ms {
                if timestamp_ms < self.process_start_ms {
                    older_seen = true;
                } else if older_seen && !warning_inserted {
                    rows.push(ViewerRow::Warning);
                    warning_inserted = true;
                }
            }
            rows.push(ViewerRow::Log(log_index));
        }
        self.rows = rows;
        self.selectable_row_indices = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| (!matches!(row, ViewerRow::Warning)).then_some(index))
            .collect();

        if self.selectable_row_indices.is_empty() {
            self.cursor_selectable_index = 0;
            self.selection_anchor_selectable_index = None;
            return;
        }

        match previous_cursor {
            Some(CursorToken::Log(log_index)) => {
                let row_index = self.rows.iter().position(|r| matches!(r, ViewerRow::Log(i) if *i == log_index));
                self.cursor_selectable_index = row_index
                    .and_then(|ri| self.selectable_row_indices.iter().position(|&x| x == ri))
                    .unwrap_or(self.selectable_row_indices.len() - 1);
            }
            Some(CursorToken::LoadOlder) => {
                let row_index = self.rows.iter().position(|r| matches!(r, ViewerRow::LoadOlder));
                self.cursor_selectable_index = row_index
                    .and_then(|ri| self.selectable_row_indices.iter().position(|&x| x == ri))
                    .unwrap_or(self.selectable_row_indices.len() - 1);
            }
            None => {
                self.cursor_selectable_index = self.selectable_row_indices.len() - 1;
            }
        }

        if let Some(anchor) = previous_anchor_log_index {
            let row_index = self.rows.iter().position(|r| matches!(r, ViewerRow::Log(i) if *i == anchor));
            self.selection_anchor_selectable_index = row_index.and_then(|ri| self.selectable_row_indices.iter().position(|&x| x == ri));
        } else {
            self.selection_anchor_selectable_index = None;
        }
    }

    fn matches_filters(&self, entry: &LogEntry, query: &str) -> bool {
        if !query.is_empty() && !entry.raw_line.to_lowercase().contains(query) {
            return false;
        }
        if !self.process_filter_enabled {
            return true;
        }
        entry.pid == Some(self.process_pid)
    }

    fn has_older_entries(&self, query: &str) -> bool {
        if self.has_external_older_logs() {
            return true;
        }
        if self.loaded_start_index == 0 {
            return false;
        }
        (0..self.loaded_start_index).any(|i| self.matches_filters(&self.entries[i], query))
    }

    fn has_external_older_logs(&self) -> bool {
        self.has_older_logs.as_ref().map(|f| f()).unwrap_or(false)
    }

    fn cursor_row(&self) -> Option<&ViewerRow> {
        self.cursor_row_index().and_then(|i| self.rows.get(i))
    }

    fn cursor_token(&self) -> Option<CursorToken> {
        match self.cursor_row() {
            Some(ViewerRow::Log(i)) => Some(CursorToken::Log(*i)),
            Some(ViewerRow::LoadOlder) => Some(CursorToken::LoadOlder),
            _ => None,
        }
    }

    fn anchor_log_index(&self) -> Option<usize> {
        let anchor = self.selection_anchor_selectable_index?;
        let row_index = self.selectable_row_indices.get(anchor)?;
        match self.rows.get(*row_index) {
            Some(ViewerRow::Log(i)) => Some(*i),
            _ => None,
        }
    }
}

/// 원본 `DebugLogViewerComponent`.
pub struct DebugLogViewer {
    model: DebugLogViewerModel,
    terminal_rows: usize,
    on_event: Box<dyn FnMut(DebugLogEvent)>,
    last_render_width: usize,
    scroll_row_offset: usize,
    status_message: Option<String>,
    loading_older: bool,
}

pub struct DebugLogViewerOptions {
    pub logs: String,
    pub terminal_rows: usize,
    /// 이 프로세스의 시작 시각(epoch ms)과 pid. 이 시각보다 오래된 줄 위에 세션 경계 경고를 단다.
    pub process_start_ms: Option<i64>,
    pub process_pid: Option<i64>,
    /// 오래된 날짜의 로그 파일을 더 읽는 출처(없으면 메모리 범위만).
    pub log_source: Option<DebugLogSource>,
    pub on_event: Box<dyn FnMut(DebugLogEvent)>,
}

impl DebugLogViewer {
    pub fn new(options: DebugLogViewerOptions) -> Self {
        // 원본은 `hasOlderLogs`·`loadOlderLogs`를 같은 출처 객체에 묶어 넘긴다.
        // Fn()/FnMut을 함께 쓰려고 Rc<RefCell>로 감싼다(이 화면은 단일 스레드다).
        let source = options.log_source.map(|s| Rc::new(RefCell::new(s)));
        let has_older: Option<Box<dyn Fn() -> bool>> = source.clone().map(|s| Box::new(move || s.borrow().has_older_logs()) as _);
        let load_older: Option<Box<dyn FnMut(usize) -> std::io::Result<String>>> = source.map(|s| Box::new(move |days| s.borrow_mut().load_older_logs(days)) as _);
        let model = DebugLogViewerModel::new(&options.logs, options.process_start_ms.unwrap_or(i64::MAX), options.process_pid.unwrap_or(-1), has_older, load_older);
        Self {
            model,
            terminal_rows: options.terminal_rows,
            on_event: options.on_event,
            last_render_width: 80,
            scroll_row_offset: 0,
            status_message: None,
            loading_older: false,
        }
    }

    /// 앱이 복사 결과를 뷰어 상태 줄에 반영한다(원본 `#statusMessage`).
    pub fn set_status(&mut self, message: Option<String>) {
        self.status_message = message;
    }

    fn body_height(&self) -> usize {
        self.terminal_rows.saturating_sub(8).max(3)
    }

    fn summary_text(&self) -> String {
        format!(" # {}/{} logs | {}", self.model.visible_log_count(), self.model.log_count(), "Esc: back  Ctrl+C: copy  Up/Down: move  Shift+Up/Down: select range  Left/Right: collapse/expand  Ctrl+A: select all  Ctrl+O: load older  Ctrl+P: pid filter")
    }

    fn filter_text(&self) -> String {
        let t = theme();
        let sanitized = replace_tabs(&sanitize_text(self.model.filter_query()));
        let query = if sanitized.is_empty() { String::new() } else { t.fg(ThemeColor::Accent, &sanitized) };
        let pid_status = if self.model.is_process_filter_enabled() { t.fg(ThemeColor::Success, "pid:on") } else { t.fg(ThemeColor::Muted, "pid:off") };
        format!(" filter: {query}  {pid_status}")
    }

    fn status_text(&self) -> String {
        let base = format!(" Selected: {}  Expanded: {}", self.model.get_selected_count(), self.model.expanded_count());
        match &self.status_message {
            Some(msg) => format!("{base}  {msg}"),
            None => base,
        }
    }

    fn frame_top(&self, inner_width: usize) -> String {
        let t = theme();
        let b = t.box_sharp();
        format!("{}{}{}", b.top_left, b.horizontal.repeat(inner_width), b.top_right)
    }

    fn frame_separator(&self, inner_width: usize) -> String {
        let t = theme();
        let b = t.box_sharp();
        format!("{}{}{}", b.tee_right, b.horizontal.repeat(inner_width), b.tee_left)
    }

    fn frame_bottom(&self, inner_width: usize) -> String {
        let t = theme();
        let b = t.box_sharp();
        format!("{}{}{}", b.bottom_left, b.horizontal.repeat(inner_width), b.bottom_right)
    }

    fn frame_line(&self, content: &str, inner_width: usize) -> String {
        let t = theme();
        let b = t.box_sharp();
        let truncated = truncate_to_width(content, inner_width, Ellipsis::Unicode, false);
        let remaining = inner_width.saturating_sub(visible_width(&truncated));
        format!("{}{}{}{}", b.vertical, truncated, padding(remaining), b.vertical)
    }

    fn emit(&mut self, event: DebugLogEvent) {
        (self.on_event)(event);
    }

    /// 원본 `#handleLoadOlder`/`#handleMoveUp`: 펴졌으면 원본은 `onUpdate`(다시 그리기)만 한다.
    fn handle_load_older(&mut self, additional_count: usize) {
        if self.load_older(additional_count) {
            self.ensure_cursor_visible();
        }
    }

    fn handle_move_up(&mut self, extend_selection: bool) {
        if self.model.cursor_row_kind() == Some(ViewerRow::LoadOlder)
            && self.load_older(LOAD_OLDER_CHUNK)
        {
            self.ensure_cursor_visible();
            return;
        }
        if self.model.can_load_older()
            && self.model.is_cursor_at_first_selectable_row()
            && self.load_older(LOAD_OLDER_CHUNK)
        {
            self.model.move_cursor(-1, extend_selection);
            self.ensure_cursor_visible();
            return;
        }
        self.model.move_cursor(-1, extend_selection);
        self.ensure_cursor_visible();
    }

    /// 원본 `#loadOlder`: 로딩 중 재진입을 막고, 폈으면 커서·스크롤 자리를 보존한다.
    fn load_older(&mut self, additional_count: usize) -> bool {
        if self.loading_older || !self.model.can_load_older() {
            return false;
        }
        self.loading_older = true;
        let previous_cursor_row_index = self.model.cursor_row_index();
        let previous_scroll_offset = self.scroll_row_offset;
        let did_load = match self.model.load_older(additional_count) {
            Ok(did) => did,
            Err(e) => {
                let message = e.to_string();
                self.status_message = Some(format!("Load older failed: {message}"));
                self.emit(DebugLogEvent::Error(format!("Failed to load older logs: {message}")));
                false
            }
        };
        self.loading_older = false;
        if did_load {
            self.preserve_scroll_position(previous_cursor_row_index, previous_scroll_offset);
        }
        did_load
    }

    fn preserve_scroll_position(&mut self, previous_cursor_row_index: Option<usize>, previous_scroll_offset: usize) {
        let (Some(prev), Some(cursor)) = (previous_cursor_row_index, self.model.cursor_row_index()) else { return };
        let delta = cursor as i64 - prev as i64;
        let next_offset = previous_scroll_offset as i64 + delta;
        let max_offset = self.model.rows().len().saturating_sub(self.body_height()) as i64;
        self.scroll_row_offset = next_offset.clamp(0, max_offset.max(0)) as usize;
    }

    fn render_rows(&self, inner_width: usize) -> Vec<(Vec<String>, usize)> {
        let t = theme();
        let mut rendered = Vec::new();
        for (row_index, row) in self.model.rows().iter().enumerate() {
            match *row {
                ViewerRow::Warning => {
                    rendered.push((vec![t.fg(ThemeColor::Muted, &truncate_to_width(SESSION_BOUNDARY_WARNING, inner_width, Ellipsis::Unicode, false))], row_index));
                }
                ViewerRow::LoadOlder => {
                    let active = self.model.cursor_row_index() == Some(row_index);
                    let marker = if active { t.fg(ThemeColor::Accent, "❯") } else { " ".to_string() };
                    let prefix = format!("{marker}  ");
                    let content_width = inner_width.saturating_sub(visible_width(&prefix)).max(1);
                    let label = truncate_to_width(LOAD_OLDER_LABEL, content_width, Ellipsis::Unicode, false);
                    rendered.push((vec![truncate_to_width(&format!("{prefix}{}", t.fg(ThemeColor::Muted, &label)), inner_width, Ellipsis::Unicode, false)], row_index));
                }
                ViewerRow::Log(log_index) => {
                    let selected = self.model.is_selected(log_index);
                    let active = self.model.cursor_log_index() == Some(log_index);
                    let expanded = self.model.is_expanded(log_index);
                    let marker = if active {
                        t.fg(ThemeColor::Accent, "❯")
                    } else if selected {
                        t.fg(ThemeColor::Accent, "•")
                    } else {
                        " ".to_string()
                    };
                    let fold = if expanded { t.fg(ThemeColor::Accent, "▾") } else { t.fg(ThemeColor::Muted, "▸") };
                    let prefix = format!("{marker}{fold} ");
                    let content_width = inner_width.saturating_sub(visible_width(&prefix)).max(1);
                    if expanded {
                        let wrapped = format_debug_log_expanded_lines(self.model.get_raw_line(log_index), content_width);
                        let indent = padding(visible_width(&prefix));
                        let lines = wrapped
                            .iter()
                            .enumerate()
                            .map(|(index, segment)| {
                                let content = if selected { t.bold(segment) } else { segment.clone() };
                                truncate_to_width(&format!("{}{content}", if index == 0 { &prefix } else { &indent }), inner_width, Ellipsis::Unicode, false)
                            })
                            .collect();
                        rendered.push((lines, row_index));
                    } else {
                        let preview = format_debug_log_line(self.model.get_raw_line(log_index), content_width);
                        let content = if selected { t.bold(&preview) } else { preview };
                        rendered.push((vec![truncate_to_width(&format!("{prefix}{content}"), inner_width, Ellipsis::Unicode, false)], row_index));
                    }
                }
            }
        }
        rendered
    }

    fn render_visible_body_lines(&self, rows: &[(Vec<String>, usize)], inner_width: usize, body_height: usize) -> Vec<String> {
        let mut lines = Vec::new();
        if rows.is_empty() {
            lines.push(self.frame_line(&theme().fg(ThemeColor::Muted, "no matches"), inner_width));
        }
        for (row_lines, _) in rows.iter().skip(self.scroll_row_offset) {
            for line in row_lines {
                if lines.len() >= body_height {
                    break;
                }
                lines.push(self.frame_line(line, inner_width));
            }
            if lines.len() >= body_height {
                break;
            }
        }
        while lines.len() < body_height {
            lines.push(self.frame_line("", inner_width));
        }
        lines
    }

    /// 행 하나가 그리는 화면 줄 수(원본 `#getRowRenderedLineCount`).
    fn row_rendered_line_count(&self, row_index: usize, inner_width: usize) -> usize {
        match self.model.rows().get(row_index) {
            Some(ViewerRow::Log(log_index)) if self.model.is_expanded(*log_index) => {
                let content_width = inner_width.saturating_sub(3).max(1);
                format_debug_log_expanded_lines(self.model.get_raw_line(*log_index), content_width).len().max(1)
            }
            _ => 1,
        }
    }

    fn ensure_cursor_visible(&mut self) {
        let Some(cursor_row_index) = self.model.cursor_row_index() else {
            self.scroll_row_offset = 0;
            return;
        };
        let body_height = self.body_height().max(1);
        let inner_width = self.last_render_width.saturating_sub(2).max(1);
        if cursor_row_index < self.scroll_row_offset {
            self.scroll_row_offset = cursor_row_index;
            return;
        }
        let mut used_lines = 0usize;
        for i in self.scroll_row_offset..=cursor_row_index {
            used_lines += self.row_rendered_line_count(i, inner_width);
        }
        if used_lines > body_height {
            while self.scroll_row_offset < cursor_row_index {
                used_lines -= self.row_rendered_line_count(self.scroll_row_offset, inner_width);
                self.scroll_row_offset += 1;
                if used_lines <= body_height {
                    break;
                }
            }
        }
    }

    fn copy_selected(&mut self) {
        let payload = build_log_copy_payload(&self.model.get_selected_raw_lines());
        let selected = if payload.is_empty() { 0 } else { payload.split('\n').count() };
        if selected == 0 {
            let message = "No log entry selected".to_string();
            self.status_message = Some(message.clone());
            self.emit(DebugLogEvent::Status(message));
            return;
        }
        self.emit(DebugLogEvent::Copy(payload));
    }
}


impl Component for DebugLogViewer {
    fn handle_input(&mut self, data: &str) -> bool {
        if matches_key(data, "escape") || matches_key(data, "esc") {
            self.emit(DebugLogEvent::Exit);
            return true;
        }
        if matches_key(data, "ctrl+c") {
            self.copy_selected();
            return true;
        }
        if matches_key(data, "ctrl+p") {
            self.status_message = None;
            self.model.toggle_process_filter();
            self.ensure_cursor_visible();
            return true;
        }
        if matches_key(data, "ctrl+a") {
            self.status_message = None;
            self.model.select_all_visible();
            self.ensure_cursor_visible();
            return true;
        }
        if matches_key(data, "ctrl+o") {
            self.status_message = None;
            self.handle_load_older(self.body_height() + 1);
            return true;
        }
        if matches_key(data, "enter") || matches_key(data, "return") {
            if self.model.cursor_row_kind() == Some(ViewerRow::LoadOlder) {
                self.status_message = None;
                self.handle_load_older(LOAD_OLDER_CHUNK);
            }
            return true;
        }
        if matches_key(data, "shift+up") {
            self.status_message = None;
            self.handle_move_up(true);
            return true;
        }
        if matches_key(data, "shift+down") {
            self.status_message = None;
            self.model.move_cursor(1, true);
            self.ensure_cursor_visible();
            return true;
        }
        if matches_key(data, "up") {
            self.status_message = None;
            self.handle_move_up(false);
            return true;
        }
        if matches_key(data, "down") {
            self.status_message = None;
            self.model.move_cursor(1, false);
            self.ensure_cursor_visible();
            return true;
        }
        if matches_key(data, "right") {
            self.status_message = None;
            if self.model.cursor_row_kind() == Some(ViewerRow::LoadOlder) {
                self.handle_load_older(LOAD_OLDER_CHUNK);
            } else {
                self.model.expand_selected();
            }
            return true;
        }
        if matches_key(data, "left") {
            self.status_message = None;
            self.model.collapse_selected();
            return true;
        }
        if matches_key(data, "backspace") {
            if !self.model.filter_query().is_empty() {
                self.status_message = None;
                let q = self.model.filter_query().to_string();
                self.model.set_filter_query(q[..q.len() - 1].to_string());
                self.ensure_cursor_visible();
            }
            return true;
        }
        if let Some(text) = extract_printable_text(data) {
            self.status_message = None;
            let q = format!("{}{}", self.model.filter_query(), text);
            self.model.set_filter_query(q);
            self.ensure_cursor_visible();
        }
        true
    }

    fn render(&mut self, width: usize) -> Vec<String> {
        self.last_render_width = width.max(20);
        self.ensure_cursor_visible();

        let inner_width = self.last_render_width.saturating_sub(2).max(1);
        let body_height = self.body_height();

        let rows = self.render_rows(inner_width);
        let visible_body_lines = self.render_visible_body_lines(&rows, inner_width, body_height);

        let mut out = vec![
            self.frame_top(inner_width),
            self.frame_line(&self.summary_text(), inner_width),
            self.frame_separator(inner_width),
            self.frame_line(&self.filter_text(), inner_width),
            self.frame_separator(inner_width),
        ];
        out.extend(visible_body_lines);
        out.push(self.frame_line(&self.status_text(), inner_width));
        out.push(self.frame_bottom(inner_width));
        out
    }

    fn name(&self) -> &'static str {
        "DebugLogViewer"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_core::sanitize::strip_ansi;
    use gjc_tui::component::Component;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    fn theme_on() {
        crate::theme_state::configure("/nonexistent-themes", crate::theme_state::ThemeEnv { get: std::rc::Rc::new(|_| None), is_macos: false });
        crate::theme_state::init_theme(false, None, Some(false), Some("red-claw"), Some("blue-crab"), false);
    }

    fn log_line(ts: &str, pid: i64, msg: &str) -> String {
        format!(r#"{{"timestamp":"{ts}","level":"info","pid":{pid},"message":"{msg}"}}"#)
    }

    fn model(n: usize) -> DebugLogViewerModel {
        let text = (0..n).map(|i| log_line(&format!("2026-11-25T10:00:{i:02}.000Z"), 42, &format!("msg{i}"))).collect::<Vec<_>>().join("\n");
        DebugLogViewerModel::new(&text, 0, 42, None, None)
    }

    fn events() -> (Rc<RefCell<VecDeque<String>>>, Box<dyn FnMut(DebugLogEvent)>) {
        let q = Rc::new(RefCell::new(VecDeque::new()));
        let qq = q.clone();
        (
            q,
            Box::new(move |ev: DebugLogEvent| {
                qq.borrow_mut().push_back(match ev {
                    DebugLogEvent::Exit => "exit".to_string(),
                    DebugLogEvent::Copy(p) => format!("copy:{p}"),
                    DebugLogEvent::Status(m) => format!("status:{m}"),
                    DebugLogEvent::Error(m) => format!("error:{m}"),
                });
            }),
        )
    }

    #[test]
    fn 처음_50줄만_보이고_위에_더_펼_줄_표시가_있다() {
        let m = model(60);
        // 60줄 중 끝 50줄이 보이고, 맨 위에 load-older 행이 붙는다.
        assert_eq!(m.visible_log_count(), 50);
        assert!(matches!(m.rows()[0], ViewerRow::LoadOlder));
        assert_eq!(m.log_count(), 60);
    }

    #[test]
    fn 위로_올라가면_메모리의_앞줄을_편다() {
        let mut m = model(60);
        assert!(m.can_load_older());
        assert!(m.load_older(50).unwrap());
        assert_eq!(m.visible_log_count(), 60);
        // 다 폈으면 더 이상 펼 것이 없다.
        assert!(!m.can_load_older());
        assert!(matches!(m.rows()[0], ViewerRow::Log(0)));
    }

    #[test]
    fn 필터와_pid_필터로_줄인다() {
        let mut m = model(4);
        m.set_filter_query("msg1".to_string());
        assert_eq!(m.visible_log_count(), 1);
        m.set_filter_query(String::new());
        m.toggle_process_filter();
        assert_eq!(m.visible_log_count(), 4);
    }

    #[test]
    fn 다른_pid는_pid_필터에_걸린다() {
        let text = [log_line("2026-11-25T10:00:00.000Z", 42, "a"), log_line("2026-11-25T10:00:01.000Z", 7, "b")].join("\n");
        let mut m = DebugLogViewerModel::new(&text, 0, 42, None, None);
        m.toggle_process_filter();
        assert_eq!(m.visible_log_count(), 1);
    }

    #[test]
    fn 이전_프로세스의_줄_위에_세션_경계_경고를_둔다() {
        let start_ms = parse_iso8601_ms("2026-11-25T10:00:01.500Z").unwrap();
        let text = [log_line("2026-11-25T10:00:00.000Z", 42, "old"), log_line("2026-11-25T10:00:02.000Z", 42, "new")].join("\n");
        let m = DebugLogViewerModel::new(&text, start_ms, 42, None, None);
        assert!(m.rows().iter().any(|r| matches!(r, ViewerRow::Warning)), "경고 행이 있어야 한다");
    }

    #[test]
    fn 뷰어_그림은_틀과_요약·필터·상태_줄로_이뤄진다() {
        theme_on();
        let (evq, on_event) = events();
        let mut v = DebugLogViewer::new(DebugLogViewerOptions {
            logs: (0..3).map(|i| log_line(&format!("2026-11-25T10:00:0{i}.000Z"), 42, &format!("m{i}"))).collect::<Vec<_>>().join("\n"),
            terminal_rows: 40,
            process_start_ms: Some(0),
            process_pid: Some(42),
            log_source: None,
            on_event,
        });
        let lines: Vec<String> = v.render(110).iter().map(|l| strip_ansi(l).to_string()).collect();
        assert!(lines[0].starts_with('┌') && lines[0].ends_with('┐'));
        assert!(lines[1].contains(" # 3/3 logs | Esc: back"));
        assert!(lines[3].contains(" filter: "));
        assert!(lines[3].contains("pid:off"));
        // 본문 첫 줄은 접힘 마커, 커서는 마지막 줄(새 로그 쪽)에 둔다.
        assert!(lines[5].contains("▸") && lines[5].contains("m0"));
        assert!(lines[7].contains("❯") && lines[7].contains("m2"));
        let last = lines.len() - 2;
        assert!(lines[last].contains(" Selected: 1  Expanded: 0"));
        assert!(lines[lines.len() - 1].starts_with('└'));
        let _ = evq;
    }

    #[test]
    fn 글자를_치면_필터가_되고_esc는_나가기_이벤트다() {
        theme_on();
        let (evq, on_event) = events();
        let mut v = DebugLogViewer::new(DebugLogViewerOptions {
            logs: [log_line("2026-11-25T10:00:00.000Z", 42, "alpha"), log_line("2026-11-25T10:00:01.000Z", 42, "beta")].join("\n"),
            terminal_rows: 40,
            process_start_ms: None,
            process_pid: None,
            log_source: None,
            on_event,
        });
        v.handle_input("alp");
        let lines: Vec<String> = v.render(110).iter().map(|l| strip_ansi(l).to_string()).collect();
        assert!(lines[3].contains("alp"));
        assert!(lines[1].contains("1/2 logs"));
        v.handle_input("\x1b");
        assert_eq!(evq.borrow_mut().pop_front().as_deref(), Some("exit"));
    }

    #[test]
    fn 오른쪽으로_펴고_왼쪽으로_접는다() {
        theme_on();
        let (evq, on_event) = events();
        let long = format!("{{\"timestamp\":\"2026-11-25T10:00:00.000Z\",\"pid\":42,\"message\":\"{}\"}}", "x".repeat(200));
        let mut v = DebugLogViewer::new(DebugLogViewerOptions {
            logs: long,
            terminal_rows: 40,
            process_start_ms: None,
            process_pid: None,
            log_source: None,
            on_event,
        });
        v.render(60);
        v.handle_input("\x1b[C"); // right
        let lines: Vec<String> = v.render(60).iter().map(|l| strip_ansi(l).to_string()).collect();
        assert!(lines[lines.len() - 2].contains("Expanded: 1"));
        assert!(lines.iter().any(|l| l.contains("▾")));
        v.handle_input("\x1b[D"); // left
        let lines: Vec<String> = v.render(60).iter().map(|l| strip_ansi(l).to_string()).collect();
        assert!(lines[lines.len() - 2].contains("Expanded: 0"));
        let _ = evq;
    }

    #[test]
    fn ctrl_c는_선택_줄을_복사_이벤트로_낸다() {
        theme_on();
        let (evq, on_event) = events();
        let mut v = DebugLogViewer::new(DebugLogViewerOptions {
            logs: log_line("2026-11-25T10:00:00.000Z", 42, "copyme"),
            terminal_rows: 40,
            process_start_ms: None,
            process_pid: None,
            log_source: None,
            on_event,
        });
        v.render(80);
        v.handle_input("\x03"); // ctrl+c
        let ev = evq.borrow_mut().pop_front().unwrap();
        assert!(ev.starts_with("copy:") && ev.contains("copyme"), "{ev}");
    }

    #[test]
    fn iso_시각_파서는_오프셋을_epoch로_맞춘다() {
        assert_eq!(parse_iso8601_ms("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(parse_iso8601_ms("1970-01-01T00:00:01.500Z"), Some(1500));
        assert_eq!(parse_iso8601_ms("2026-11-25T12:59:49.719+09:00"), parse_iso8601_ms("2026-11-25T03:59:49.719Z"));
        assert_eq!(parse_iso8601_ms("bad"), None);
    }
}

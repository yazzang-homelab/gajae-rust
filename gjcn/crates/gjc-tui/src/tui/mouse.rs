//! 마우스 휠·선택·복사(원본 `TUI`의 `#handleInput` 마우스 갈래와 `#beginMouseSelection`·`#updateMouseSelection`·
//! `#finishMouseSelection`·`#applyMouseSelection`·`#extractMouseSelection`·자동 스크롤).
//!
//! 화면 줄 → 논리 줄 대응(원본 `#committedTranscriptRows`)은 저장하지 않고 그린 기하(수동 맨 윗줄·대화 용량·
//! 라이브 `viewport_top_row`)에서 그때그때 계산한다. 마크다운 줄에는 복사 주석(원본 `retainCopyAnnotations`, [`crate::copy_annotation`])이
//! 붙어 있어 선택 글을 마크다운 원문·표 칸 탭 잇기·줄바꿈 이음으로 되살린다. 주석이 없는 줄은 그린 글 그대로 줄마다 `\n`으로 잇는다.
//! 복사할 글은 [`Tui::take_selection_copy`]로 호스트가 가져가 클립보드에 쓴다(원본 `copySelection` 콜백).

use super::*;
use crate::copy_annotation::{CopyRowAnnotation, extract_copy_row_annotation, split_copy_annotations};
use crate::mouse::{MouseEvent, MouseKind, SelectionMode, SelectionPoint, paint_selected_columns, parse_sgr_mouse_event, selection_columns, strip_terminal_controls, word_column_range};

/// 휠 한 칸의 줄 수(원본 `DEFAULT_WHEEL_LINES`).
const DEFAULT_WHEEL_LINES: i64 = 3;
/// 끌기가 대화 가장자리에 머물 때 한 줄씩 스크롤하는 간격(원본 `MOUSE_AUTO_SCROLL_INTERVAL_MS`).
const MOUSE_AUTO_SCROLL_INTERVAL_MS: u64 = 50;
/// 같은 칸 반복 누름을 낱말·줄 선택으로 올리는 시간 창(원본 `DEFAULT_MULTI_CLICK_INTERVAL_MS`).
pub const DEFAULT_MULTI_CLICK_INTERVAL_MS: u64 = 400;

/// 오버레이가 마지막으로 그려진 자리(원본 `OverlayMouseBounds`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OverlayMouseBounds {
    pub row: i64,
    pub col: i64,
    pub width: usize,
    pub height: usize,
    pub term_width: usize,
    pub term_height: usize,
}

/// 선택·누름 상태(원본 `#mouse*`·`#clickCount`·`#lastClick*` 필드).
#[derive(Default)]
pub(super) struct MouseState {
    /// 호스트가 선택 복사를 받는가(원본 `options.copySelection` 유무).
    pub copy_enabled: bool,
    pub multi_click_interval_ms: u64,
    start: Option<SelectionPoint>,
    end: Option<SelectionPoint>,
    anchor: Option<SelectionPoint>,
    active: bool,
    mode: SelectionMode,
    button_down: bool,
    gesture_dragged: bool,
    press_point: Option<SelectionPoint>,
    press_at: u64,
    drag_pointer: Option<(usize, usize)>,
    press_row: usize,
    drag_left_press_row: bool,
    click_count: u8,
    last_click_point: Option<SelectionPoint>,
    last_click_at: u64,
    pub auto_scroll_deadline: Option<u64>,
    copied: Option<String>,
}

impl MouseState {
    pub fn new(copy_enabled: bool) -> Self {
        Self { copy_enabled, multi_click_interval_ms: DEFAULT_MULTI_CLICK_INTERVAL_MS, ..Default::default() }
    }
}

/// 원본 `hyperlinkAt`: `column` 칸에 걸린 마지막 OSC 8(그 칸 바로 앞에 낸 것 포함). 조각 나누기가 경계의 비-SGR 제어를 버리므로 다시 낸다.
fn hyperlink_at(line: &str, column: usize) -> String {
    if !line.contains("\x1b]8;") {
        return String::new();
    }
    static TOKEN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let token = TOKEN.get_or_init(|| regex::Regex::new(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|[\]_P^X](?s:.)*?(?:\x07|\x1b\\)|(?s:.))?|[^\x1b]+").unwrap());
    let (mut hyperlink, mut cell) = ("", 0);
    for m in token.find_iter(line) {
        let t = m.as_str();
        if t.starts_with("\x1b]8;") {
            hyperlink = t;
            continue;
        }
        let w = visible_width(t);
        if w > 0 && cell + w > column {
            break;
        }
        cell += w;
    }
    hyperlink.to_string()
}

/// 선택한 줄 하나(원본 `#extractMouseSelection`의 `SelectedRow`).
#[derive(Default)]
struct SelectedRow {
    line: usize,
    fragment: String,
    source_id: Option<String>,
    annotation: Option<CopyRowAnnotation>,
    covered: bool,
    at_content_start: bool,
    /// 표 줄의 칸별 고른 글(선택이 빗나간 칸은 빈 글).
    cells: Option<Vec<String>>,
    /// 앞줄 칸에 줄바꿈 꼬리로 합쳐졌다.
    merged: bool,
}

fn forward_of(point: SelectionPoint, anchor: SelectionPoint) -> bool {
    point.line > anchor.line || (point.line == anchor.line && point.column >= anchor.column)
}

impl Tui {
    /// 마지막 선택에서 복사할 글을 꺼낸다(원본 `copySelection` 호출 자리). 호스트가 입력 처리 뒤 부른다.
    pub fn take_selection_copy(&mut self) -> Option<String> {
        self.mouse.copied.take()
    }

    /// 마우스 입력이면 처리하고 `true`(원본 `#handleInput`의 SGR 갈래). 깨진 SGR 보고도 터미널 제어라 삼킨다.
    pub(super) fn handle_mouse_input(&mut self, data: &str) -> bool {
        if let Some(mouse) = parse_sgr_mouse_event(data) {
            self.handle_mouse(mouse);
            return true;
        }
        if data.starts_with("\x1b[<") {
            self.clear_mouse_selection();
            self.reset_click_count();
            return true;
        }
        false
    }

    fn handle_mouse(&mut self, mut mouse: MouseEvent) {
        let (columns, rows) = (self.terminal.columns(), self.terminal.rows());
        // 잡은 선택은 창 밖으로 나가도 가장 가까운 칸으로 끌어 계속 늘인다.
        if self.mouse.button_down && matches!(mouse.kind, MouseKind::Drag | MouseKind::Release | MouseKind::Wheel) {
            mouse.x = mouse.x.min(columns);
            mouse.y = mouse.y.min(rows);
        }
        if mouse.x > columns || mouse.y > rows {
            self.clear_mouse_selection();
            self.reset_click_count();
            return;
        }
        match mouse.kind {
            MouseKind::Wheel if self.mouse.button_down && self.mouse.anchor.is_some() => {
                // 잡은 끌기 중의 휠은 포인터 아래를 스크롤하며 선택을 계속 늘인다.
                self.scroll_viewport_by_pin(i64::from(mouse.direction) * DEFAULT_WHEEL_LINES, ScrollPin::Stable);
                self.extend_mouse_selection_at(mouse.x, mouse.y);
                self.update_mouse_auto_scroll();
            }
            MouseKind::Wheel => {
                self.clear_mouse_selection();
                self.reset_click_count();
                self.scroll_viewport_by_pin(i64::from(mouse.direction) * DEFAULT_WHEEL_LINES, ScrollPin::Stable);
            }
            MouseKind::Click => {
                let focused_overlay = self.overlays.iter().position(|o| self.is_focused(&o.component));
                if let Some(i) = focused_overlay {
                    self.clear_mouse_selection();
                    self.reset_click_count();
                    if !self.is_overlay_visible(&self.overlays[i]) {
                        self.overlays[i].mouse_bounds.set(None);
                        return;
                    }
                    let Some(bounds) = self.overlays[i].mouse_bounds.get() else { return };
                    if bounds.term_width != columns || bounds.term_height != rows {
                        return;
                    }
                    let (x, y) = (mouse.x as i64, mouse.y as i64);
                    if x < bounds.col + 1 || x > bounds.col + bounds.width as i64 || y < bounds.row + 1 || y > bounds.row + bounds.height as i64 {
                        return;
                    }
                    mouse.local_x = Some((x - bounds.col) as usize);
                    mouse.local_y = Some((y - bounds.row) as usize);
                    let component = Rc::clone(&self.overlays[i].component);
                    component.borrow_mut().handle_mouse(&mouse);
                } else {
                    self.begin_mouse_selection(&mouse);
                    if let Some(focused) = self.focused.clone() {
                        focused.borrow_mut().handle_mouse(&mouse);
                    }
                }
            }
            MouseKind::Drag => self.update_mouse_selection(&mouse),
            MouseKind::Release => self.finish_mouse_selection(&mouse),
        }
        self.request_render(false, "mouse");
    }

    /// 화면 줄(0부터)에 그려진 논리 대화 줄(원본 `#committedTranscriptRows[row]`). 장식·꼬리 줄이면 `None`.
    fn committed_transcript_row(&self, screen_row: usize) -> Option<usize> {
        let height = self.terminal.rows();
        if screen_row >= height {
            return None;
        }
        let line = match self.manual_viewport_top {
            Some(top) => {
                if screen_row >= self.manual_transcript_capacity(height, self.manual_suffix_line_count) {
                    return None;
                }
                top + screen_row
            }
            None => self.viewport_top_row + screen_row,
        };
        (line < self.manual_transcript_line_count).then_some(line)
    }

    /// 원본 `#mouseSelectionPoint`.
    fn mouse_selection_point(&self, x: usize, y: usize) -> Option<SelectionPoint> {
        let line = self.committed_transcript_row(y.checked_sub(1)?)?;
        Some(SelectionPoint { line, column: x.saturating_sub(1) })
    }

    /// 대화 줄이 보이는 화면 줄(0부터) 범위(원본 `#transcriptScreenRows`).
    fn transcript_screen_rows(&self) -> Option<(usize, usize)> {
        let rows: Vec<usize> = (0..self.terminal.rows()).filter(|&r| self.committed_transcript_row(r).is_some()).collect();
        Some((*rows.first()?, *rows.last()?))
    }

    /// 원본 `#mouseDragPoint`: 장식·꼬리 위의 끌기도 가장 가까운 대화 줄의 칸을 가리킨다.
    fn mouse_drag_point(&self, x: usize, y: usize) -> Option<SelectionPoint> {
        let direct = self.mouse_selection_point(x, y);
        let Some((first, last)) = self.transcript_screen_rows() else { return direct };
        if direct.is_some() {
            return direct;
        }
        let above = y.saturating_sub(1) < first;
        let line = self.committed_transcript_row(if above { first } else { last })?;
        Some(SelectionPoint { line, column: if above { 0 } else { self.terminal.columns().saturating_sub(1) } })
    }

    fn extend_mouse_selection_at(&mut self, x: usize, y: usize) {
        let Some(anchor) = self.mouse.anchor else { return };
        if self.mouse.start.is_none() {
            return;
        }
        self.mouse.drag_pointer = Some((x, y));
        self.mouse.gesture_dragged = true;
        if y != self.mouse.press_row {
            self.mouse.drag_left_press_row = true;
        }
        let Some(point) = self.mouse_drag_point(x, y) else { return };
        let forward = forward_of(point, anchor);
        // 기준 범위는 통째로 두고 먼 끝만 자란다(두 번 누른 뒤 끌면 낱말 단위로 늘어난다).
        self.mouse.start = Some(self.snap_selection_point(anchor, forward));
        self.mouse.end = Some(self.snap_selection_point(point, !forward));
        self.mouse.active = true;
    }

    /// 잡은 끌기의 가장자리 방향(원본 `#mouseAutoScrollDirection`): 첫 대화 줄 위면 `-1`, 마지막 줄 이하면 `1`.
    fn mouse_auto_scroll_direction(&self, y: usize) -> i64 {
        let Some((first, last)) = self.transcript_screen_rows() else { return 0 };
        if !self.mouse.drag_left_press_row {
            return 0;
        }
        let row = y.saturating_sub(1);
        if row <= first {
            -1
        } else if row >= last || row + 1 >= self.terminal.rows() {
            1
        } else {
            0
        }
    }

    fn update_mouse_auto_scroll(&mut self) {
        let direction = match self.mouse.drag_pointer {
            Some((_, y)) if self.mouse.button_down => self.mouse_auto_scroll_direction(y),
            _ => 0,
        };
        if direction == 0 {
            self.mouse.auto_scroll_deadline = None;
            return;
        }
        if self.mouse.auto_scroll_deadline.is_none() {
            self.mouse.auto_scroll_deadline = Some(self.now_ms() + MOUSE_AUTO_SCROLL_INTERVAL_MS);
        }
    }

    /// 자동 스크롤 한 걸음(원본 `setInterval` 본체). 가장자리(라이브 바닥·기록 맨 위)에 닿으면 멈춘다.
    pub(super) fn mouse_auto_scroll_tick(&mut self, now: u64) {
        if self.mouse.auto_scroll_deadline.is_none_or(|d| now < d) {
            return;
        }
        self.mouse.auto_scroll_deadline = Some(now + MOUSE_AUTO_SCROLL_INTERVAL_MS);
        let held = self.mouse.drag_pointer.filter(|_| self.mouse.button_down);
        let step = held.map_or(0, |(_, y)| self.mouse_auto_scroll_direction(y));
        let before = self.transcript_screen_rows().and_then(|(first, _)| self.committed_transcript_row(first));
        let Some((x, y)) = held else {
            self.mouse.auto_scroll_deadline = None;
            return;
        };
        if step == 0 || !self.scroll_viewport_by_pin(step, ScrollPin::Stable) {
            self.mouse.auto_scroll_deadline = None;
            return;
        }
        let after = self.transcript_screen_rows().and_then(|(first, _)| self.committed_transcript_row(first));
        if after.is_none() || after == before {
            self.mouse.auto_scroll_deadline = None;
            return;
        }
        self.extend_mouse_selection_at(x, y);
        self.request_render(false, "mouse");
    }

    /// 원본 `#nextClickMode`: 같은 칸을 시간 창 안에 다시 누르면 글자 → 낱말 → 줄로 올린다(네 번째도 줄).
    fn next_click_mode(&mut self, point: SelectionPoint, now: u64) -> SelectionMode {
        let m = &mut self.mouse;
        let repeat = m.multi_click_interval_ms > 0 && m.last_click_point == Some(point) && now.saturating_sub(m.last_click_at) <= m.multi_click_interval_ms;
        m.click_count = if repeat { (m.click_count + 1).min(3) } else { 1 };
        match m.click_count {
            1 => SelectionMode::Char,
            2 => SelectionMode::Word,
            _ => SelectionMode::Line,
        }
    }

    pub(super) fn reset_click_count(&mut self) {
        let m = &mut self.mouse;
        m.click_count = 0;
        m.last_click_point = None;
        m.last_click_at = 0;
        m.button_down = false;
        m.gesture_dragged = false;
        m.press_point = None;
        m.press_at = 0;
    }

    /// 선택이 읽는 그린 줄(원본 `#selectionSourceLines`): 수동 기록은 자기 프레임을 지킨다.
    fn selection_source_lines(&self) -> &[String] {
        if self.manual_viewport_top.is_none() { &self.latest_rendered_lines } else { &self.previous_lines }
    }

    /// 그린 줄의 제어 문자 없는 글. 그림 줄이면 `None`(원본 `#plainSelectionLine`).
    fn plain_selection_line(&self, line: usize) -> Option<String> {
        let rendered = self.selection_source_lines().get(line)?;
        if self.info.is_image_line(rendered) {
            return None;
        }
        Some(strip_terminal_controls(rendered))
    }

    /// 원본 `#snapSelectionPoint`: 선택 단위에 맞춰 끝점을 붙인다. `at_start`면 범위의 시작 쪽, 아니면 끝 쪽(끝 열 포함).
    fn snap_selection_point(&self, point: SelectionPoint, at_start: bool) -> SelectionPoint {
        if self.mouse.mode == SelectionMode::Char {
            return point;
        }
        let Some(text) = self.plain_selection_line(point.line) else { return point };
        if self.mouse.mode == SelectionMode::Line {
            let width = visible_width(&text);
            return SelectionPoint { line: point.line, column: if at_start { 0 } else { width.saturating_sub(1) } };
        }
        let Some((start, end)) = word_column_range(&text, point.column) else { return point };
        SelectionPoint { line: point.line, column: if at_start { start } else { start.max(end.saturating_sub(1)) } }
    }

    fn begin_mouse_selection(&mut self, mouse: &MouseEvent) {
        if !self.mouse.copy_enabled {
            return;
        }
        let Some(point) = self.mouse_selection_point(mouse.x, mouse.y) else {
            self.clear_mouse_selection();
            self.reset_click_count();
            return;
        };
        if self.mouse.button_down {
            self.reset_click_count();
        }
        let press_at = self.now_ms();
        let mode = self.next_click_mode(point, press_at);
        let m = &mut self.mouse;
        m.button_down = true;
        m.gesture_dragged = false;
        m.press_row = mouse.y;
        m.drag_left_press_row = false;
        m.press_point = Some(point);
        m.press_at = press_at;
        m.mode = mode;
        m.anchor = Some(point);
        self.mouse.start = Some(self.snap_selection_point(point, true));
        self.mouse.end = Some(self.snap_selection_point(point, false));
        // 낱말·줄 누름은 그 자체로 완성된 선택이라 끌지 않아도 칠하고 복사한다. 한 번 누름은 접힌 채 복사하지 않는다.
        self.mouse.active = mode != SelectionMode::Char;
    }

    fn update_mouse_selection(&mut self, mouse: &MouseEvent) {
        if !self.mouse.button_down {
            self.reset_click_count();
            return;
        }
        self.extend_mouse_selection_at(mouse.x, mouse.y);
        self.update_mouse_auto_scroll();
    }

    fn finish_mouse_selection(&mut self, mouse: &MouseEvent) {
        if !self.mouse.button_down {
            self.reset_click_count();
            return;
        }
        self.mouse.button_down = false;
        self.mouse.auto_scroll_deadline = None;
        self.mouse.drag_pointer = None;
        let dragged = self.mouse.gesture_dragged;
        let point = if dragged { self.mouse_drag_point(mouse.x, mouse.y) } else { self.mouse_selection_point(mouse.x, mouse.y) };
        let press_point = self.mouse.press_point.take();
        let press_at = std::mem::take(&mut self.mouse.press_at);
        let completed_click = !dragged && point.is_some() && point == press_point;
        self.mouse.gesture_dragged = false;
        if completed_click {
            self.mouse.last_click_point = point;
            self.mouse.last_click_at = press_at;
        } else {
            self.reset_click_count();
        }
        if self.mouse.start.is_none() {
            return;
        }
        if let (Some(point), Some(anchor)) = (point, self.mouse.anchor) {
            let forward = forward_of(point, anchor);
            self.mouse.start = Some(self.snap_selection_point(anchor, forward));
            self.mouse.end = Some(self.snap_selection_point(point, !forward));
        }
        if !self.mouse.active || !self.mouse.copy_enabled {
            self.clear_mouse_selection();
            return;
        }
        let text = strip_terminal_controls(&self.extract_mouse_selection());
        if text.is_empty() {
            self.clear_mouse_selection();
            return;
        }
        self.mouse.copied = Some(text);
    }

    pub(super) fn clear_mouse_selection(&mut self) {
        let m = &mut self.mouse;
        m.auto_scroll_deadline = None;
        m.drag_pointer = None;
        m.start = None;
        m.end = None;
        m.anchor = None;
        m.mode = SelectionMode::Char;
        m.active = false;
    }

    /// 원본 `#orderedMouseSelection`.
    fn ordered_mouse_selection(&self) -> Option<(SelectionPoint, SelectionPoint)> {
        let (start, end) = (self.mouse.start?, self.mouse.end?);
        Some(if forward_of(end, start) { (start, end) } else { (end, start) })
    }

    pub(super) fn mouse_selection_active(&self) -> bool {
        self.mouse.active
    }

    /// 원본 `#extractMouseSelection`: 줄마다 선택 열의 글을 자른다. 복사 주석이 붙은 줄은 장식(인용 테두리·코드 들여쓰기·표 테두리·울타리)을
    /// 빼고, 토큰을 통째로 고른 선택은 마크다운 원문(`tokenSource`)을, 표 줄은 칸을 탭으로, 줄바꿈으로 이어진 줄은 지운 글로 잇는다.
    fn extract_mouse_selection(&self) -> String {
        let Some((start, end)) = self.ordered_mouse_selection() else { return String::new() };
        let lines = self.selection_source_lines();
        let mut selected: Vec<SelectedRow> = Vec::with_capacity(end.line - start.line + 1);
        for line_index in start.line..=end.line {
            let blank = SelectedRow { line: line_index, ..Default::default() };
            let Some(line) = lines.get(line_index).filter(|l| !self.info.is_image_line(l)) else {
                selected.push(blank);
                continue;
            };
            // 주석은 이 줄에 붙어 있으므로 다른 컴포넌트의 같은 글과 헷갈리지 않는다.
            let copy = extract_copy_row_annotation(line);
            let plain = strip_terminal_controls(copy.as_ref().map_or(line.as_str(), |c| c.line.as_str()));
            let Some((cs, ce)) = selection_columns(start, end, line_index, &plain).filter(|(s, e)| e > s) else {
                selected.push(blank);
                continue;
            };
            let origin = copy.as_ref().map_or(0, |c| c.origin_column);
            let annotation = copy.as_ref().map(|c| &c.annotation).filter(|a| origin + a.content_end <= visible_width(&plain));
            let (local_start, local_end) = (cs as isize - origin as isize, ce as isize - origin as isize);
            let presentation_start = annotation.map_or(local_start, |a| (a.content_start + a.prefix_columns) as isize);
            let s = if annotation.is_some() { local_start.max(presentation_start) } else { local_start };
            let e = annotation.map_or(local_end, |a| local_end.min(a.content_end as isize));
            let slice = |from: isize, to: isize| slice_by_column(&plain, (origin as isize + from).max(0) as usize, (to - from).max(0) as usize, false);
            let mut fragment = if e > s { slice(s, e) } else { String::new() };
            // 칸 안쪽 여백은 꼴일 뿐이다: 마크다운 칸 글은 바깥 공백을 갖지 않는다.
            let cells: Option<Vec<String>> = annotation.and_then(|a| a.ranges.as_ref()).map(|ranges| {
                ranges
                    .iter()
                    .map(|[rs, re]| {
                        let (os, oe) = (s.max(*rs as isize), e.min(*re as isize));
                        if oe > os { slice(os, oe).trim().to_string() } else { String::new() }
                    })
                    .collect()
            });
            if let Some(cells) = &cells {
                fragment = cells.iter().filter(|c| !c.is_empty()).cloned().collect::<Vec<_>>().join("\t");
            }
            if annotation.is_some_and(|a| a.fence) {
                fragment.clear();
            }
            let covered = annotation.is_some_and(|a| local_start <= a.content_start as isize && local_end >= a.content_end as isize);
            // 통째로 고른 코드 줄은 줄 몸의 원문 조각을 쓴다.
            if covered && let Some(a) = annotation.filter(|a| a.original_code) {
                fragment.clone_from(&a.source);
            }
            selected.push(SelectedRow {
                line: line_index,
                fragment,
                source_id: copy.as_ref().filter(|_| annotation.is_some()).map(|c| c.source_id.clone()),
                annotation: annotation.cloned(),
                covered,
                at_content_start: annotation.is_none_or(|_| local_start <= presentation_start),
                cells,
                merged: false,
            });
        }
        // 장식(인용 테두리·표 테두리·울타리)만 골랐다.
        if selected.iter().all(|r| r.fragment.is_empty()) {
            return String::new();
        }
        let key_of = |r: &SelectedRow| Some(format!("{}:{}", r.source_id.as_ref()?, r.annotation.as_ref()?.token));
        let row_key = |line_index: usize| -> Option<String> {
            let line = lines.get(line_index).filter(|l| !self.info.is_image_line(l))?;
            let copy = extract_copy_row_annotation(line)?;
            Some(format!("{}:{}", copy.source_id, copy.annotation.token))
        };
        // 토큰이 온전히 골라졌는가: 고른 줄이 모두 통째로 덮였고, 토큰이 그린 줄을 차례대로 다 담았고(잘린 미리보기는 숨은 줄을 되살리지 못한다),
        // 마지막 줄이 토큰 원문을 싣고, 묶음 바로 바깥 줄은 다른 토큰이다.
        let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
        for (i, row) in selected.iter().enumerate() {
            let Some(key) = key_of(row) else { continue };
            match groups.iter_mut().find(|(k, _)| *k == key) {
                Some((_, rows)) => rows.push(i),
                None => groups.push((key, vec![i])),
            }
        }
        let complete: std::collections::HashMap<String, bool> = groups
            .iter()
            .map(|(key, rows)| {
                let (first, last) = (&selected[rows[0]], &selected[*rows.last().unwrap()]);
                let la = last.annotation.as_ref();
                let ok = rows.iter().all(|&i| selected[i].covered)
                    && rows.iter().enumerate().all(|(n, &i)| selected[i].annotation.as_ref().is_some_and(|a| a.token_row == n))
                    && la.is_some_and(|a| a.token_rows == Some(rows.len()) && a.token_source.is_some())
                    && last.line - first.line + 1 == rows.len()
                    && (first.line == 0 || row_key(first.line - 1).as_ref() != Some(key))
                    && row_key(last.line + 1).as_ref() != Some(key);
                (key.clone(), ok)
            })
            .collect();
        let all_complete = selected.iter().all(|row| match key_of(row) {
            None => row.fragment.is_empty(),
            Some(key) => complete.get(&key).copied().unwrap_or(false),
        });
        if all_complete {
            // 코드 블록 하나만 통째로 골랐으면 울타리를 뺀 코드만.
            if groups.len() == 1 && selected[groups[0].1[0]].annotation.as_ref().is_some_and(|a| a.kind == "code") {
                let raw = selected[*groups[0].1.last().unwrap()].annotation.as_ref().and_then(|a| a.token_source.clone()).unwrap_or_default();
                let mut code: Vec<&str> = raw.trim_end_matches('\n').split('\n').collect();
                let is_fence = |l: &str| {
                    let t = l.trim_start();
                    t.starts_with("```") || t.starts_with("~~~")
                };
                if code.first().is_some_and(|l| is_fence(l)) {
                    code.remove(0);
                    if code.last().is_some_and(|l| is_fence(l)) {
                        code.pop();
                    }
                }
                return code.join("\n");
            }
            // 온전한 토큰은 마지막 줄에서 한 번씩 원문을 낸다.
            return selected.iter().filter_map(|r| r.annotation.as_ref().and_then(|a| a.token_source.as_deref())).collect();
        }
        // 칸이 줄바꿈된 표 줄은 원문 한 줄이다: 이어진 줄의 칸을 앞줄 칸에 지운 글로 다시 잇는다.
        let mut head: Option<usize> = None;
        let mut head_end: Option<usize> = None;
        for i in 0..selected.len() {
            let gaps = selected[i].annotation.as_ref().and_then(|a| a.cell_gaps.clone());
            let mergeable = match (head, &gaps, &selected[i].cells) {
                (Some(h), Some(_), Some(_)) => {
                    let (hr, r) = (&selected[h], &selected[i]);
                    hr.cells.is_some() && hr.source_id == r.source_id && hr.annotation.as_ref().map(|a| a.token) == r.annotation.as_ref().map(|a| a.token) && head_end.map(|e| e + 1) == Some(r.line)
                }
                _ => false,
            };
            if let (true, Some(h), Some(gaps)) = (mergeable, head, gaps) {
                let row_cells = selected[i].cells.clone().unwrap_or_default();
                let head_cells = selected[h].cells.get_or_insert_with(Vec::new);
                for (cell, text) in row_cells.iter().enumerate() {
                    if text.is_empty() {
                        continue;
                    }
                    if cell >= head_cells.len() {
                        head_cells.resize(cell + 1, String::new());
                    }
                    head_cells[cell] = if head_cells[cell].is_empty() { text.clone() } else { format!("{}{}{text}", head_cells[cell], gaps.get(cell).map_or("", String::as_str)) };
                }
                selected[h].fragment = head_cells.iter().filter(|c| !c.is_empty()).cloned().collect::<Vec<_>>().join("\t");
                selected[i].merged = true;
                head_end = Some(selected[i].line);
                continue;
            }
            head = selected[i].cells.is_some().then_some(i);
            head_end = Some(selected[i].line);
        }
        let mut result = String::new();
        let mut previous: Option<usize> = None;
        for (i, row) in selected.iter().enumerate() {
            let a = row.annotation.as_ref();
            if row.merged || a.is_some_and(|a| a.fence || a.ranges.as_ref().is_some_and(Vec::is_empty)) {
                continue;
            }
            if let Some(p) = previous {
                let prev = &selected[p];
                match a {
                    Some(a) if a.continuation && prev.annotation.as_ref().map(|pa| pa.token) == Some(a.token) && prev.source_id == row.source_id => result.push_str(&a.join_gap),
                    _ => result.push('\n'),
                }
            }
            if let Some(a) = a.filter(|a| a.quote_depth > 0 && !a.continuation && row.at_content_start) {
                result.push_str(&"> ".repeat(a.quote_depth));
            }
            result.push_str(&row.fragment);
            previous = Some(i);
        }
        result
    }

    /// 원본 `#applyMouseSelection`: 선택 범위를 반전으로 칠한다(그림 줄은 건너뛴다).
    pub(super) fn apply_mouse_selection(&self, lines: &mut [String]) {
        if !self.mouse.active {
            return;
        }
        let Some((start, end)) = self.ordered_mouse_selection() else { return };
        for line_index in start.line..=end.line {
            let Some(line) = lines.get(line_index) else { continue };
            if self.info.is_image_line(line) {
                continue;
            }
            let plain = strip_terminal_controls(line);
            let Some((s, e)) = selection_columns(start, end, line_index, &plain) else { continue };
            if e <= s {
                continue;
            }
            // 원본: 복사 APC는 뜻풀이 없이 떼었다가 칠한 줄의 내용 시작 열과 줄 끝에 다시 붙여 다음 복사가 읽게 한다.
            if !line.contains("\x1b_AGJC_COPY") {
                lines[line_index] = paint_selected_columns(line, s, e);
                continue;
            }
            let split = split_copy_annotations(line);
            let width = visible_width(&strip_terminal_controls(&split.line));
            let painted = paint_selected_columns(&split.line, s, e);
            let oc = split.origin_column;
            // 자르기 경계에서 반전 끄기·색이 앞쪽 조각으로 새지 않게 조각으로 나눈다(원본 `extractSegments`).
            let segments = crate::utils::extract_segments(&painted, oc, oc, width.saturating_sub(oc), false);
            lines[line_index] = format!("{}{}{}{}{}", segments.before, split.origin, hyperlink_at(&painted, oc), segments.after, split.rows);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;
    use crate::component::Component;
    use crate::terminal::VirtualTerminal;

    struct Lines(Vec<String>);
    impl Component for Lines {
        fn render(&mut self, _width: usize) -> Vec<String> {
            self.0.clone()
        }
    }

    #[derive(Default)]
    struct Recorder(Vec<MouseEvent>);
    impl Component for Recorder {
        fn render(&mut self, _width: usize) -> Vec<String> {
            vec!["overlay".into(), "body".into()]
        }
        fn handle_mouse(&mut self, event: &MouseEvent) {
            self.0.push(*event);
        }
    }

    /// 20x5 터미널에 `line 0`…`line 11`을 그린다. 라이브 화면 맨 윗줄은 7번 줄이다.
    fn tui() -> Tui {
        let mut tui = Tui::new(Box::new(VirtualTerminal::new(20, 5)), TuiOptions { width_settle_ms: Some(0), copy_selection: true, ..Default::default() });
        tui.add_child(Rc::new(RefCell::new(Lines((0..12).map(|i| format!("line {i} word")).collect()))));
        tui.start();
        tui.render_now();
        tui
    }

    fn sgr(button: u32, x: usize, y: usize, release: bool) -> String {
        format!("\x1b[<{button};{x};{y}{}", if release { 'm' } else { 'M' })
    }

    #[test]
    fn drag_copies_rendered_text_and_paints_reverse() {
        let mut tui = tui();
        tui.handle_input(&sgr(0, 1, 2, false));
        tui.handle_input(&sgr(32, 4, 2, false));
        tui.render_now();
        assert!(tui.rendered_line(8).unwrap().contains("\x1b[7m"), "끌기 중 선택은 반전으로 칠한다");
        tui.handle_input(&sgr(0, 4, 2, true));
        assert_eq!(tui.take_selection_copy().as_deref(), Some("line"));
        // 여러 줄 끌기는 줄마다 `\n`으로 잇는다.
        tui.handle_input(&sgr(0, 6, 1, false));
        tui.handle_input(&sgr(32, 4, 2, false));
        tui.handle_input(&sgr(0, 4, 2, true));
        assert_eq!(tui.take_selection_copy().as_deref(), Some("7 word\nline"));
    }

    #[test]
    fn plain_click_does_not_copy_but_double_click_selects_word() {
        let mut tui = tui();
        tui.handle_input(&sgr(0, 9, 3, false));
        tui.handle_input(&sgr(0, 9, 3, true));
        assert_eq!(tui.take_selection_copy(), None, "한 번 누름은 복사하지 않는다");
        tui.handle_input(&sgr(0, 9, 3, false));
        tui.handle_input(&sgr(0, 9, 3, true));
        assert_eq!(tui.take_selection_copy().as_deref(), Some("word"));
        tui.handle_input(&sgr(0, 9, 3, false));
        tui.handle_input(&sgr(0, 9, 3, true));
        assert_eq!(tui.take_selection_copy().as_deref(), Some("line 9 word"), "세 번째 누름은 줄 전체다");
    }

    #[test]
    fn wheel_scrolls_viewport_and_clears_selection() {
        let mut tui = tui();
        tui.handle_input(&sgr(0, 9, 3, false));
        tui.handle_input(&sgr(0, 9, 3, true));
        tui.handle_input(&sgr(0, 9, 3, false));
        tui.handle_input(&sgr(0, 9, 3, true));
        assert!(tui.mouse_selection_active());
        tui.handle_input(&sgr(64, 1, 1, false));
        assert_eq!(tui.manual_viewport_top, Some(4), "휠 한 칸은 세 줄이다");
        assert!(!tui.mouse_selection_active());
        tui.handle_input(&sgr(65, 1, 1, false));
        assert_eq!(tui.manual_viewport_top, None, "바닥으로 내리면 라이브로 돌아간다");
        // 화면 밖 좌표와 깨진 보고는 입력으로 새지 않고 삼킨다.
        tui.handle_input(&sgr(64, 99, 1, false));
        tui.handle_input("\x1b[<0;1M");
        assert_eq!(tui.manual_viewport_top, None);
    }

    #[test]
    fn overlay_click_gets_local_coordinates_inside_bounds_only() {
        let mut tui = tui();
        let recorder = Rc::new(RefCell::new(Recorder::default()));
        let options = OverlayOptions { row: Some(crate::overlay::SizeValue::Abs(1.0)), col: Some(crate::overlay::SizeValue::Abs(2.0)), width: Some(crate::overlay::SizeValue::Abs(10.0)), ..Default::default() };
        tui.show_overlay(recorder.clone(), Some(options));
        tui.render_now();
        tui.handle_input(&sgr(0, 4, 3, false));
        tui.handle_input(&sgr(0, 1, 1, false));
        let events = &recorder.borrow().0;
        assert_eq!(events.len(), 1, "오버레이 밖 누름은 보내지 않는다");
        assert_eq!((events[0].local_x, events[0].local_y), (Some(2), Some(2)));
    }
}

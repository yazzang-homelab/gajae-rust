//! 차등 렌더링 TUI 본체(원본 `packages/tui/src/tui.ts`의 핵심 경로).
//!
//! 이식한 것: 컴포넌트 트리, 포커스, 오버레이(배치·합성·포커스 복원), 하드웨어 커서 표지 추출,
//! 줄 정규화·폭 초과 자르기, 첫 렌더·폭/높이 변화·clearOnShrink·변경 줄만 쓰는 차등 렌더,
//! 스크롤 영역 밖 변경, 축소(남는 줄 지우기), 뷰포트 재그리기(`#repaintViewportFromLines`),
//! 동기화 출력(`?2026`), 렌더 요청 합치기(16ms), 폭 안정화 재그리기, 입력 리스너·디버그 키,
//! 수동 뷰포트(PageUp/PageDown 대화 스크롤·고정 꼬리 고정·새 출력 알림·라이브 복귀),
//! 의미 뷰포트 앵커(`viewport_anchor.rs`: `revealViewportAnchor`·수동 고정의 해법·스크롤 핀 선택).
//!
//! 마우스 휠·선택·복사는 `tui/mouse.rs`(복사 주석 없이 그린 글 그대로 복사한다).
//!
//! 이식하지 않은 것(미구현으로 보고): 고정 하단 컴포넌트,
//! 래스터 임대, kitty 배치 추적, 레이아웃 전용 렌더 범위와 가상 뷰포트 창 정규화(출력 동일한 성능 경로),
//! 렌더 준비 콜백·커밋 대기, sixel/셀 크기 탐침, 폭 변화 중 변경이 겹친 때의 합쳐 붙이기(coalescedWidthAppend).

use std::rc::Rc;

use crate::component::{CURSOR_MARKER, ComponentRef, Container, safe_render_component, safe_render_component_with_anchors, strip_copy_apcs};
use crate::key_input::is_key_release;
use crate::keybindings::with_keybindings;
use crate::overlay::{OverlayOptions, composite_line_at, resolve_overlay_layout};
use crate::terminal::Terminal;
use crate::terminal_capabilities::{TerminalInfo, env_flag, env_pickflag, is_under_terminal_multiplexer, process_env, resolve_terminal};
use crate::text::Ellipsis;
use crate::utils::{is_printable_ascii, normalize_terminal_output, slice_by_column, truncate_lines_to_width, truncate_to_width, visible_width, visible_widths};
use crate::viewport_anchor::{AnchorAlignment, ManualViewportAnchor, ScrollPin, ViewportAnchorFrame};

mod mouse;
pub use mouse::DEFAULT_MULTI_CLICK_INTERVAL_MS;
use mouse::{MouseState, OverlayMouseBounds};

/// 원본 `#componentContains`: `root`가 `target`이거나 그 후손인가.
fn component_contains(root: &ComponentRef, target: &ComponentRef) -> bool {
    Rc::ptr_eq(root, target) || root.borrow().contains_component(target)
}

const SEGMENT_RESET: &str = "\x1b[0m";
/// 줄 끝 정리: 열린 OSC 8 하이퍼링크가 다음 줄로 새지 않게 닫는다.
const LINE_TERMINATOR: &str = "\x1b[0m\x1b]8;;\x07";
const MIN_RENDER_INTERVAL_MS: u64 = 16;
const DEFAULT_WIDTH_SETTLE_MS: u64 = 1000;

pub type EnvFn = Rc<dyn Fn(&str) -> Option<String>>;

/// 입력 리스너 결과.
#[derive(Default)]
pub struct InputListenerResult {
    pub consume: bool,
    pub data: Option<String>,
}

pub type InputListener = Box<dyn FnMut(&str) -> Option<InputListenerResult>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OverlayId(u64);

struct OverlayEntry {
    id: OverlayId,
    component: ComponentRef,
    options: Option<OverlayOptions>,
    pre_focus: Option<ComponentRef>,
    hidden: bool,
    /// 마지막으로 그려진 자리(원본 `mouseBounds`). 합성 때 다시 잡고, 숨김·크기 변화로 무효가 된다.
    mouse_bounds: std::cell::Cell<Option<OverlayMouseBounds>>,
}

/// 생성 옵션. `None`이면 환경 변수 기본값을 따른다.
#[derive(Clone, Default)]
pub struct TuiOptions {
    pub show_hardware_cursor: Option<bool>,
    /// 폭 안정화 재그리기 디바운스(ms). `0`이면 끈다.
    pub width_settle_ms: Option<u64>,
    pub env: Option<EnvFn>,
    /// 표준 출력이 TTY인지(터미널 그래픽 대체 프로토콜 판정용). 기본 거짓.
    pub stdout_is_tty: bool,
    /// 터미널 마우스 보고를 켠다(원본 `enableMouse`, 설정 `mouse.enabled`).
    pub enable_mouse: bool,
    /// 마우스 선택을 복사로 넘긴다(원본 `copySelection` 콜백 유무). 복사할 글은 `take_selection_copy`로 가져간다.
    pub copy_selection: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CursorPos {
    row: usize,
    col: usize,
}

/// 한 프레임 렌더에 쓰는 값 묶음(원본 `#doRender`의 지역 변수).
struct Frame {
    new_lines: Vec<String>,
    raw_lines: Vec<String>,
    cursor_pos: Option<CursorPos>,
    width: usize,
    height: usize,
}
/// 수동 뷰포트 그리기 기하(원본 `#repaintViewportFromLines`의 `geometry` 인자): 프레임의 대화 줄 수·고정 꼬리 줄 수·둘 사이 프런티어 빈 줄 수.
#[derive(Clone, Copy)]
struct ManualGeometry {
    transcript_line_count: usize,
    suffix_line_count: usize,
    frontier_spacer_line_count: usize,
}

pub struct Tui {
    terminal: Box<dyn Terminal>,
    root: Container,
    info: TerminalInfo,
    env: EnvFn,
    previous_lines: Vec<String>,
    latest_rendered_lines: Vec<String>,
    latest_raw: Vec<String>,
    durable_line_count: usize,
    durable_rendered_lines: Vec<Option<String>>,
    durable_raw_lines: Vec<Option<String>>,
    previous_width: i64,
    previous_height: i64,
    focused: Option<ComponentRef>,
    overlays: Vec<OverlayEntry>,
    next_overlay_id: u64,
    input_listeners: Vec<(u64, InputListener)>,
    next_listener_id: u64,
    /// Shift+Ctrl+D 디버그 키 콜백.
    pub on_debug: Option<Box<dyn FnMut()>>,
    render_requested: bool,
    input_render_pending: bool,
    resize_render_queued: bool,
    width_settle_render_queued: bool,
    forced_render_queued: bool,
    forced_render_previous_width: i64,
    forced_render_previous_height: i64,
    width_settle_ms: u64,
    width_settle_deadline: Option<u64>,
    width_settle_repair_pending: bool,
    last_observed_width: usize,
    last_render_at: Option<u64>,
    cursor_row: usize,
    hardware_cursor_row: usize,
    viewport_top_row: usize,
    scrollback_resume_viewport_top: Option<usize>,
    native_scrollback_viewport_top: usize,
    transcript_identity_reset_pending: bool,
    /// 대화 정체가 통째로 바뀌었다(원본 `#transcriptIdentityReplaced`): 다음 렌더는 프런티어를 지키지 않고 스크롤백까지 지워 다시 그린다.
    transcript_identity_replaced: bool,
    /// 수동 뷰포트 소유의 논리 맨 윗줄(원본 `#manualViewportTop`): `Some`이면 대화 영역만 이 위치로 그리고 고정 꼬리는 자리를 지킨다.
    manual_viewport_top: Option<usize>,
    /// 수동 진입 때 잡은 확정 프런티어(원본 `#manualResumeViewportTop`): 라이브 복귀 때 고정 꼬리를 그 자리로 되돌리는 데 쓴다.
    manual_resume_viewport_top: Option<usize>,
    /// 마지막으로 그린 프레임의 대화·고정 꼬리·프런티어 빈 줄 수(원본 `#manualTranscriptLineCount`·`#manualSuffixLineCount`·`#manualFrontierSpacerLineCount`).
    manual_transcript_line_count: usize,
    manual_suffix_line_count: usize,
    manual_frontier_spacer_line_count: usize,
    /// 수동 중 새 출력이 왔다는 알림 줄을 고정 꼬리 위에 띄울지(원본 `#manualOutputNotice`·`#paintedManualOutputNotice`).
    manual_output_notice: bool,
    painted_manual_output_notice: bool,
    /// 마지막으로 만든 논리 프레임의 기하(원본 `#latestRenderedTranscriptLineCount` 등).
    latest_rendered_transcript_line_count: usize,
    latest_rendered_suffix_line_count: usize,
    latest_rendered_frontier_spacer_line_count: usize,
    /// 출력 생산자 판(원본 `#viewportOutputSource`): (세대, 판). 세대가 바뀌면 대화 정체가 바뀐 것이다.
    viewport_output_source: Option<(u64, u64)>,
    /// 앵커 원천으로 정한 루트 직계 자식(원본 `#viewportAnchorComponent`): 이 자식은 앵커 렌더로 그려 프레임을 수집한다.
    viewport_anchor_component: Option<ComponentRef>,
    /// 마지막 렌더에서 수집한 앵커 프레임(원본 `#viewportAnchorFrame`). 앵커 원천이 없거나 앵커가 없으면 `None`.
    viewport_anchor_frame: Option<ViewportAnchorFrame>,
    /// 수동 뷰포트가 잡은 의미 앵커(원본 `#manualViewportAnchor`)와 그 대체 후보(가까운 순).
    manual_viewport_anchor: Option<ManualViewportAnchor>,
    manual_viewport_fallback_anchors: Vec<ManualViewportAnchor>,
    show_hardware_cursor: bool,
    ime_block_cursor: bool,
    ime_cursor_active: bool,
    clear_on_shrink: bool,
    sync_begin: &'static str,
    sync_end: &'static str,
    max_lines_rendered: usize,
    full_redraw_count: usize,
    stopped: bool,
    terminal_unavailable: bool,
    restart_needs_clear: bool,
    disposed: bool,
    last_cursor_position: Option<CursorPos>,
    /// 내보낸 줄 → 그 줄의 폭(원본 `#lineEmitWidthCache`). 열린 OSC 8이 남는 줄은 줄 전체를 다시 재면 폭이 달라지므로 정리 전 폭을 기억한다.
    emit_width_cache: std::cell::RefCell<std::collections::HashMap<String, usize>>,
    /// 줄 자리별 (렌더 원본, 내보내기용으로 정리한 줄). `normalize_lines_for_emit`의 재사용 기억이며 `emit_width_cache`와 함께 비운다.
    emit_memo: Vec<(String, String)>,
    /// `emit_memo`를 만들 때의 터미널 폭(폭에 따라 줄임이 달라진다).
    emit_memo_width: usize,
    expedited: bool,
    clock: std::time::Instant,
    restart_viewport_repaint_pending: bool,
    /// 바닥 고정 컴포넌트(원본 `#bottomPinnedComponent`): 루트 직계 자식이며 그 뒤 자식까지가 고정 꼬리다.
    bottom_pinned: Option<ComponentRef>,
    restart_durable_line_count: usize,
    restart_durable_rendered_lines: Vec<Option<String>>,
    restart_durable_raw_lines: Vec<Option<String>>,
    restart_durable_width: i64,
    enable_mouse: bool,
    mouse: MouseState,
    /// 마우스 선택을 복사하는 동안 켜 둔 복사 주석(원본 `#releaseCopyAnnotations`).
    copy_annotations: Option<crate::copy_annotation::CopyAnnotationGuard>,
}

impl Tui {
    pub fn new(terminal: Box<dyn Terminal>, options: TuiOptions) -> Self {
        let env: EnvFn = options.env.clone().unwrap_or_else(|| Rc::new(process_env));
        let info = resolve_terminal(&*env, options.stdout_is_tty);
        let sync = env_flag(&*env, "GJC_TUI_SYNCHRONIZED_OUTPUT", true);
        let mut show_hw = env_pickflag(&*env, &["GJC_HARDWARE_CURSOR", "PI_HARDWARE_CURSOR"]);
        if let Some(v) = options.show_hardware_cursor {
            show_hw = v;
        }
        let ime_block_cursor = env_flag(&*env, "GJC_TUI_IME_CURSOR", cfg!(target_os = "macos"));
        let width_settle_ms = options.width_settle_ms.unwrap_or_else(|| {
            let raw = env("GJC_TUI_WIDTH_SETTLE_MS").filter(|v| !v.is_empty()).or_else(|| env("PI_TUI_WIDTH_SETTLE_MS"));
            raw.and_then(|r| r.trim().parse::<i64>().ok()).filter(|v| *v >= 0).map_or(DEFAULT_WIDTH_SETTLE_MS, |v| v as u64)
        });
        let clear_on_shrink = env_pickflag(&*env, &["GJC_CLEAR_ON_SHRINK", "PI_CLEAR_ON_SHRINK"]);
        Self {
            terminal,
            root: Container::new(),
            info,
            env,
            previous_lines: Vec::new(),
            latest_rendered_lines: Vec::new(),
            latest_raw: Vec::new(),
            durable_line_count: 0,
            durable_rendered_lines: Vec::new(),
            durable_raw_lines: Vec::new(),
            previous_width: 0,
            previous_height: 0,
            focused: None,
            overlays: Vec::new(),
            next_overlay_id: 0,
            input_listeners: Vec::new(),
            next_listener_id: 0,
            on_debug: None,
            render_requested: false,
            input_render_pending: false,
            resize_render_queued: false,
            width_settle_render_queued: false,
            forced_render_queued: false,
            forced_render_previous_width: 0,
            forced_render_previous_height: 0,
            width_settle_ms,
            width_settle_deadline: None,
            width_settle_repair_pending: false,
            last_observed_width: 0,
            last_render_at: None,
            cursor_row: 0,
            hardware_cursor_row: 0,
            viewport_top_row: 0,
            scrollback_resume_viewport_top: None,
            native_scrollback_viewport_top: 0,
            transcript_identity_reset_pending: false,
            transcript_identity_replaced: false,
            manual_viewport_top: None,
            manual_resume_viewport_top: None,
            manual_transcript_line_count: 0,
            manual_suffix_line_count: 0,
            manual_frontier_spacer_line_count: 0,
            manual_output_notice: false,
            painted_manual_output_notice: false,
            latest_rendered_transcript_line_count: 0,
            latest_rendered_suffix_line_count: 0,
            latest_rendered_frontier_spacer_line_count: 0,
            viewport_output_source: None,
            viewport_anchor_component: None,
            viewport_anchor_frame: None,
            manual_viewport_anchor: None,
            manual_viewport_fallback_anchors: Vec::new(),
            show_hardware_cursor: show_hw,
            ime_block_cursor,
            ime_cursor_active: !show_hw && ime_block_cursor,
            clear_on_shrink,
            sync_begin: if sync { "\x1b[?2026h" } else { "" },
            sync_end: if sync { "\x1b[?2026l" } else { "" },
            max_lines_rendered: 0,
            full_redraw_count: 0,
            stopped: false,
            terminal_unavailable: false,
            restart_needs_clear: false,
            disposed: false,
            last_cursor_position: None,
            emit_width_cache: Default::default(),
            emit_memo: Vec::new(),
            emit_memo_width: 0,
            expedited: false,
            clock: std::time::Instant::now(),
            restart_viewport_repaint_pending: false,
            bottom_pinned: None,
            restart_durable_line_count: 0,
            restart_durable_rendered_lines: Vec::new(),
            restart_durable_raw_lines: Vec::new(),
            restart_durable_width: 0,
            enable_mouse: options.enable_mouse,
            mouse: MouseState::new(options.copy_selection),
            copy_annotations: None,
        }
    }

    // ---- 컨테이너 위임 ----
    pub fn add_child(&mut self, c: ComponentRef) {
        self.root.add_child(c);
    }
    pub fn remove_child(&mut self, c: &ComponentRef) {
        self.root.remove_child(c);
    }
    pub fn clear_children(&mut self) {
        self.root.clear();
    }
    pub fn children(&self) -> &[ComponentRef] {
        &self.root.children
    }
    pub fn terminal(&mut self) -> &mut dyn Terminal {
        &mut *self.terminal
    }
    pub fn terminal_info(&self) -> &TerminalInfo {
        &self.info
    }
    pub fn full_redraws(&self) -> usize {
        self.full_redraw_count
    }
    pub fn is_running(&self) -> bool {
        !self.stopped
    }
    pub fn terminal_available(&mut self) -> bool {
        !self.terminal_unavailable && self.terminal.available()
    }
    pub fn get_show_hardware_cursor(&self) -> bool {
        self.show_hardware_cursor
    }
    pub fn get_clear_on_shrink(&self) -> bool {
        self.clear_on_shrink
    }
    pub fn set_clear_on_shrink(&mut self, enabled: bool) {
        self.clear_on_shrink = enabled;
    }
    /// 바닥 고정 컴포넌트를 정한다(원본 `setBottomPinnedComponent`).
    pub fn set_bottom_pinned_component(&mut self, component: Option<ComponentRef>) {
        self.bottom_pinned = component;
        self.request_render(false, "bottom pinned");
    }
    /// 마지막 프레임에서 뽑은 하드웨어 커서 위치(행, 열).
    pub fn last_cursor_position(&self) -> Option<(usize, usize)> {
        self.last_cursor_position.map(|c| (c.row, c.col))
    }
    /// 마지막으로 터미널에 쓴 논리 프레임(시험·관찰용).
    pub fn rendered_line(&self, index: usize) -> Option<&str> {
        self.latest_rendered_lines.get(index).map(String::as_str)
    }

    pub fn set_show_hardware_cursor(&mut self, enabled: bool) {
        if self.show_hardware_cursor == enabled {
            return;
        }
        self.show_hardware_cursor = enabled;
        self.ime_cursor_active = !enabled && self.ime_block_cursor;
        if !enabled {
            self.hide_cursor();
        }
        self.request_render(false, "unknown");
    }

    // ---- 포커스 ----
    pub fn set_focus(&mut self, component: Option<ComponentRef>) {
        if let Some(old) = &self.focused
            && old.borrow().is_focusable()
        {
            old.borrow_mut().set_focused(false);
        }
        self.focused = component;
        if let Some(new) = &self.focused
            && new.borrow().is_focusable()
        {
            new.borrow_mut().set_focused(true);
        }
    }
    pub fn focused_component(&self) -> Option<&ComponentRef> {
        self.focused.as_ref()
    }
    fn is_focused(&self, c: &ComponentRef) -> bool {
        self.focused.as_ref().is_some_and(|f| Rc::ptr_eq(f, c))
    }

    // ---- 입력 리스너 ----
    /// 입력 리스너를 등록한다. 반환값으로 `remove_input_listener`를 부른다.
    pub fn add_input_listener(&mut self, l: InputListener) -> u64 {
        self.next_listener_id += 1;
        self.input_listeners.push((self.next_listener_id, l));
        self.next_listener_id
    }
    pub fn remove_input_listener(&mut self, id: u64) {
        self.input_listeners.retain(|(i, _)| *i != id);
    }
}

// ---- 터미널 쓰기 ----
impl Tui {
    fn mark_terminal_unavailable(&mut self) {
        self.terminal_unavailable = true;
        self.stopped = true;
        self.render_requested = false;
        self.input_render_pending = false;
        self.expedited = false;
    }

    /// 터미널 연산을 감싼다. 쓸 수 없게 되면 TUI를 멈춘 상태로 표시하고 `false`.
    fn guard_terminal_operation(&mut self, op: impl FnOnce(&mut dyn Terminal)) -> bool {
        if !self.terminal_available() {
            self.mark_terminal_unavailable();
            return false;
        }
        op(&mut *self.terminal);
        if !self.terminal.available() {
            self.mark_terminal_unavailable();
            return false;
        }
        true
    }

    /// 유일한 쓰기 출구. 복사 APC는 프로세스 안 메타데이터라 터미널에 닿지 않는다.
    fn write_terminal(&mut self, data: &str) -> bool {
        let data = strip_copy_apcs(data);
        self.guard_terminal_operation(|t| t.write(&data))
    }

    fn frame_synchronized_output(&self, payload: &str) -> String {
        format!("{}{payload}{}", self.sync_begin, self.sync_end)
    }

    fn hide_cursor(&mut self) -> bool {
        self.guard_terminal_operation(|t| t.hide_cursor())
    }
    fn show_cursor(&mut self) -> bool {
        self.guard_terminal_operation(|t| t.show_cursor())
    }

    /// 차등 비교용 폭. 내보낼 때 기억해 둔 값이 있으면 그것을 쓴다.
    fn visible_width_for_guard(&self, line: &str) -> usize {
        if line.is_empty() {
            return 0;
        }
        if let Some(w) = self.emit_width_cache.borrow().get(line) {
            return *w;
        }
        visible_width(line)
    }

    fn pad_line_to_width(&self, line: &str, width: usize) -> String {
        if self.info.is_image_line(line) {
            return line.to_string();
        }
        let w = self.visible_width_for_guard(line);
        if w >= width { line.to_string() } else { format!("{line}{}", " ".repeat(width - w)) }
    }

    /// IME 후보창을 위해 하드웨어 커서를 놓는 시퀀스와 도착 행.
    fn cursor_control_sequence(&self, cursor: Option<CursorPos>, total_lines: usize, from_row: usize) -> (String, usize) {
        let Some(c) = cursor.filter(|_| total_lines > 0) else {
            let hide = if self.ime_block_cursor { "\x1b[0 q\x1b[?25l" } else { "\x1b[?25l" };
            return (hide.to_string(), from_row);
        };
        let target_row = c.row.min(total_lines - 1);
        let row_delta = target_row as i64 - from_row as i64;
        let mut seq = String::new();
        if row_delta > 0 {
            seq.push_str(&format!("\x1b[{row_delta}B"));
        } else if row_delta < 0 {
            seq.push_str(&format!("\x1b[{}A", -row_delta));
        }
        seq.push_str(&format!("\x1b[{}G", c.col + 1));
        if self.show_hardware_cursor || self.ime_cursor_active {
            seq.push_str(if self.ime_block_cursor { "\x1b[2 q\x1b[?25h" } else { "\x1b[?25h" });
        } else {
            seq.push_str("\x1b[?25l");
        }
        (seq, target_row)
    }

    /// 렌더 버퍼를 쓰고 성공하면 `on_written`으로 상태를 확정한다. IME 커서가 켜져 있으면 커서 위치를 따로 다시 쓴다.
    fn write_render_buffer(&mut self, buffer: &str, cursor: Option<CursorPos>, total_lines: usize, on_written: impl FnOnce(&mut Self)) -> bool {
        if !self.write_terminal(buffer) {
            return false;
        }
        on_written(self);
        if !self.ime_cursor_active {
            return true;
        }
        self.write_cursor_position(cursor, total_lines)
    }

    /// 주변 렌더 버퍼가 없을 때 커서 위치만 동기화 출력 블록 없이 쓴다.
    fn write_cursor_position(&mut self, cursor: Option<CursorPos>, total_lines: usize) -> bool {
        let Some(c) = cursor.filter(|_| total_lines > 0) else {
            return self.hide_cursor();
        };
        let (seq, to_row) = self.cursor_control_sequence(Some(c), total_lines, self.hardware_cursor_row);
        if !self.write_terminal(&seq) {
            return false;
        }
        self.hardware_cursor_row = to_row;
        true
    }
}

// ---- 수명 주기·렌더 요청 ----
impl Tui {
    pub fn now_ms(&self) -> u64 {
        self.clock.elapsed().as_millis() as u64
    }

    pub fn start(&mut self) {
        if self.disposed {
            return;
        }
        self.stopped = false;
        self.terminal_unavailable = false;
        self.clear_mouse_selection();
        self.reset_click_count();
        self.last_observed_width = self.terminal.columns();
        let enable_mouse = self.enable_mouse;
        self.terminal.set_mouse_enabled(enable_mouse);
        // 원본: 마우스를 켜고 선택을 복사하는 화면이 도는 동안만 마크다운이 복사 주석을 붙인다.
        if enable_mouse && self.mouse.copy_enabled && self.copy_annotations.is_none() {
            self.copy_annotations = Some(crate::copy_annotation::retain_copy_annotations());
        }
        self.terminal.start();
        self.hide_cursor();
        if self.stopped || !self.terminal_available() {
            return;
        }
        self.request_render(true, "unknown");
    }

    /// 완전 종료: 마지막 내용 아래로 커서를 내리고 터미널을 복원한다.
    pub fn stop(&mut self) {
        self.stop_inner(false);
    }

    /// 임시 종료(셸 명령 실행 등). 다시 `start`하면 뷰포트만 다시 그린다.
    pub fn suspend(&mut self) {
        self.stop_inner(true);
    }

    fn stop_inner(&mut self, temporary: bool) {
        self.stopped = true;
        self.copy_annotations = None;
        self.width_settle_deadline = None;
        self.render_requested = false;
        self.input_render_pending = false;
        self.expedited = false;
        // 수동 뷰포트 소유는 임시 stop/start를 넘어 살아남는다(원본 `#stop` 주석): 미룬 보수와 프런티어 기억은
        // 수동일 때 지켜야 라이브 복귀가 프레임을 되돌릴 수 있다. 수동이 아니면 둘 다 접는다.
        if self.manual_viewport_top.is_none() {
            self.width_settle_repair_pending = false;
            self.manual_resume_viewport_top = None;
        }
        let displayed = if self.previous_lines.is_empty() { self.latest_rendered_lines.len() } else { self.previous_lines.len() };
        if displayed > 0 && self.manual_viewport_top.is_some() {
            // 수동 뷰포트의 논리 행은 물리 화면 좌표가 아니다: 확정 기록을 네이티브 스크롤백으로 밀지 않도록
            // 바닥에 빈 인계 행 하나를 넣고 고정 꼬리를 지운다(재시작 때 고정 꼬리는 다시 그린다).
            let bottom_row = self.terminal.rows().max(1);
            self.write_terminal(&format!("\x1b[{bottom_row};1H\x1b[1L"));
            self.hardware_cursor_row = bottom_row - 1;
        } else if displayed > 0 {
            let target_row = displayed;
            let line_diff = target_row as i64 - self.hardware_cursor_row as i64;
            if line_diff > 0 {
                self.write_terminal(&format!("\x1b[{line_diff}B"));
            } else if line_diff < 0 {
                self.write_terminal(&format!("\x1b[{}A", -line_diff));
            }
            self.write_terminal("\r\n");
            self.hardware_cursor_row = target_row + 1;
        }
        if self.ime_block_cursor {
            self.write_terminal("\x1b[0 q");
        }
        self.show_cursor();
        self.terminal.stop();
        self.restart_viewport_repaint_pending = temporary && self.manual_viewport_top.is_none() && (!self.previous_lines.is_empty() || self.max_lines_rendered > 0);
        if self.restart_viewport_repaint_pending {
            self.restart_durable_line_count = self.durable_line_count;
            self.restart_durable_rendered_lines = self.durable_rendered_lines.clone();
            self.restart_durable_raw_lines = self.durable_raw_lines.clone();
            self.restart_durable_width = self.previous_width;
        } else {
            self.restart_durable_line_count = 0;
            self.restart_durable_rendered_lines.clear();
            self.restart_durable_raw_lines.clear();
            self.restart_durable_width = 0;
        }
        self.latest_rendered_lines.clear();
        self.latest_raw.clear();
        self.durable_line_count = 0;
        self.durable_rendered_lines.clear();
        self.durable_raw_lines.clear();
        self.previous_lines.clear();
        self.transcript_identity_replaced = false;
        self.emit_width_cache.borrow_mut().clear();
        self.emit_memo.clear();
        self.previous_width = 0;
        self.previous_height = 0;
        self.cursor_row = 0;
        self.hardware_cursor_row = 0;
        self.viewport_top_row = 0;
        self.max_lines_rendered = 0;
        // 프런티어 빈 줄 수는 그린 프레임에 딸린 과도 값이라 지운다(원본 `#stop`의 같은 정리).
        self.latest_rendered_frontier_spacer_line_count = 0;
        self.manual_frontier_spacer_line_count = 0;
        self.restart_needs_clear = true;
        self.forced_render_previous_width = 0;
        self.forced_render_previous_height = 0;
        self.resize_render_queued = false;
        self.width_settle_render_queued = false;
        self.forced_render_queued = false;
    }

    /// 트리를 해제한다. 이후 모든 요청은 무시된다.
    pub fn dispose(&mut self) {
        if self.disposed {
            return;
        }
        self.disposed = true;
        self.clear_mouse_selection();
        self.render_requested = false;
        self.input_render_pending = false;
        self.resize_render_queued = false;
        self.width_settle_render_queued = false;
        self.forced_render_queued = false;
        self.width_settle_deadline = None;
        self.root.dispose_all();
    }

    pub fn invalidate(&mut self) {
        self.root.invalidate_all();
        for o in &self.overlays {
            o.component.borrow_mut().invalidate();
        }
    }

    /// 터미널 크기 변화 처리: 캐시를 비우고 크기 변화 렌더를 요청한다.
    pub fn handle_resize(&mut self) {
        crate::component::with_resize_invalidation(|| self.invalidate());
        self.request_resize_render();
    }

    /// 크기 변화 렌더 요청. 격자 크기가 실제로 달라졌을 때만 강제한다.
    pub fn request_resize_render(&mut self) {
        if self.disposed {
            return;
        }
        let observed = self.terminal.columns();
        let width_changed = observed != self.last_observed_width;
        self.last_observed_width = observed;
        let height_changed = self.previous_height != self.terminal.rows() as i64;
        if width_changed {
            self.schedule_width_settle_redraw();
        }
        let force = height_changed && !self.viewport_repaint_host();
        self.request_render(force, "resize");
    }

    /// 폭 변화 뒤 마지막 변화로부터 일정 시간 지나면 한 번만 전체 재생으로 잔상을 고친다.
    fn schedule_width_settle_redraw(&mut self) {
        if self.width_settle_ms == 0 {
            return;
        }
        self.width_settle_deadline = Some(self.now_ms() + self.width_settle_ms);
    }

    /// 이 호스트(멀티플렉서·Windows Terminal·프로세스 터미널)가 뷰포트 재그리기 경로를 쓰는가.
    fn viewport_repaint_host(&self) -> bool {
        let env = &*self.env;
        let is_process = self.terminal.is_process_terminal();
        let include_native_windows = is_process != Some(false);
        let include_process = is_process == Some(true);
        if is_under_terminal_multiplexer(env) {
            return !env_enabled(env("PI_TUI_LEGACY_MULTIPLEXER_FULL_RENDER").as_deref());
        }
        let wt = env_enabled(env("WT_SESSION").as_deref()) || env("TERM_PROGRAM").as_deref() == Some("Windows_Terminal");
        wt || include_process || (include_native_windows && cfg!(windows))
    }

    pub fn request_render(&mut self, force: bool, source: &str) {
        if self.disposed {
            return;
        }
        if !self.terminal_available() {
            self.mark_terminal_unavailable();
            return;
        }
        let width_settle_request = source.starts_with("resize.width-settled");
        if source == "resize" {
            self.resize_render_queued = true;
        }
        if width_settle_request {
            self.width_settle_render_queued = true;
        }
        if force {
            self.input_render_pending = false;
            if !width_settle_request {
                if !self.forced_render_queued {
                    if self.previous_width >= 0 {
                        self.forced_render_previous_width = self.previous_width;
                    }
                    if self.previous_height >= 0 {
                        self.forced_render_previous_height = self.previous_height;
                    }
                }
                self.forced_render_queued = true;
                self.previous_width = -1;
                self.previous_height = -1;
            }
            if self.latest_rendered_lines.is_empty() {
                self.cursor_row = 0;
                self.hardware_cursor_row = 0;
                self.viewport_top_row = 0;
                self.max_lines_rendered = 0;
            }
            self.render_requested = true;
            self.expedited = true;
            return;
        }
        if source == "input" || source == "editor.input" {
            if !self.input_render_pending {
                self.input_render_pending = true;
                self.render_requested = true;
                self.expedited = true;
            }
            return;
        }
        self.render_requested = true;
    }

    /// 다음에 `tick`을 불러야 할 시각(ms, 이 TUI의 시계 기준). 할 일이 없으면 `None`.
    pub fn next_deadline(&self) -> Option<u64> {
        let render = self.render_requested.then(|| {
            if self.expedited { 0 } else { self.last_render_at.map_or(0, |t| t + MIN_RENDER_INTERVAL_MS) }
        });
        [render, self.width_settle_deadline, self.mouse.auto_scroll_deadline].into_iter().flatten().min()
    }

    pub fn tick(&mut self) -> bool {
        let now = self.now_ms();
        self.tick_at(now)
    }

    /// 시각 `now`에서 대기 중인 일을 처리한다. 렌더했으면 `true`.
    pub fn tick_at(&mut self, now: u64) -> bool {
        if self.width_settle_deadline.is_some_and(|d| now >= d) {
            self.width_settle_deadline = None;
            if !self.stopped {
                self.width_settle_repair_pending = true;
                self.request_render(true, "resize.width-settled");
            }
        }
        self.mouse_auto_scroll_tick(now);
        if !self.render_requested || self.stopped || self.disposed {
            return false;
        }
        let due = self.expedited || self.last_render_at.is_none_or(|t| now.saturating_sub(t) >= MIN_RENDER_INTERVAL_MS);
        if !due {
            return false;
        }
        self.render_now_at(now);
        true
    }

    /// 아직 그리지 않은 그리기 요청이 있는가.
    pub fn render_pending(&self) -> bool {
        self.render_requested
    }

    /// 요청 합치기·제한 간격과 무관하게 지금 그린다(시험·종료 직전 용).
    pub fn render_now(&mut self) {
        let now = self.now_ms();
        self.render_now_at(now);
    }

    fn render_now_at(&mut self, now: u64) {
        if self.stopped || self.disposed {
            return;
        }
        if !self.terminal_available() {
            self.mark_terminal_unavailable();
            return;
        }
        self.render_requested = false;
        self.input_render_pending = false;
        self.expedited = false;
        self.last_render_at = Some(now);
        self.do_render();
    }
}

/// 원본 `#padBeforeBottomPinnedComponent`: 줄 수가 `minimum_line_count`에 못 미치면 고정 꼬리 앞에 빈 줄을 끼운다.
/// (채운 줄 수, 넣은 자리)를 돌려준다.
fn pad_before_bottom_pinned_component(lines: &mut Vec<String>, minimum_line_count: usize, pinned_line_count: usize) -> (usize, usize) {
    if pinned_line_count == 0 || lines.len() >= minimum_line_count {
        return (0, lines.len());
    }
    let inserted = minimum_line_count - lines.len();
    let insertion_row = lines.len().saturating_sub(pinned_line_count);
    lines.splice(insertion_row..insertion_row, std::iter::repeat_n(String::new(), inserted));
    (inserted, insertion_row)
}

/// 줄 안에 하드웨어 커서 표지가 있는 첫 줄 번호.
fn cursor_marker_line(lines: &[String]) -> Option<usize> {
    lines.iter().position(|l| l.contains(CURSOR_MARKER))
}

/// 원본 `#constrainedPinnedChildLines`: 커서 줄을 살려 `remaining`줄만 남긴다.
fn constrained_pinned_child_lines(lines: &[String], remaining: usize) -> Vec<String> {
    let Some(cursor_line) = cursor_marker_line(lines) else {
        return lines[lines.len().saturating_sub(remaining)..].to_vec();
    };
    let start = cursor_line.min(lines.len().saturating_sub(remaining));
    lines[start..(start + remaining).min(lines.len())].to_vec()
}

fn env_enabled(v: Option<&str>) -> bool {
    let Some(v) = v else { return false };
    let n = v.trim().to_lowercase();
    !n.is_empty() && !matches!(n.as_str(), "0" | "false" | "off" | "no")
}

// ---- 오버레이 ----
impl Tui {
    /// 오버레이가 있으면 패딩 행에 기대므로 축소 재생은 오버레이 없을 때만이다(원본 `#clearOnShrinkReplays`).
    fn clear_on_shrink_replays(&self) -> bool {
        self.clear_on_shrink && self.overlays.is_empty()
    }

    /// 원본 `#constrainPinnedSuffix`: 고정 꼬리가 화면보다 크면 포커스 자식의 커서 줄, 고정 컴포넌트, 뒤 자식 역순으로 줄을 배분해 꼬리를 `height`줄로 줄인다.
    fn constrain_pinned_suffix(&self, lines: &mut Vec<String>, height: usize, pinned: usize, children: &[ComponentRef], child_lines: &[Vec<String>]) {
        if height == 0 {
            return;
        }
        let suffix_row_count: usize = child_lines[pinned..].iter().map(Vec::len).sum();
        if suffix_row_count <= height {
            return;
        }
        let focused_child = self.focused.as_ref().and_then(|f| (pinned..children.len()).find(|&i| component_contains(&children[i], f)));
        let mut selected = vec![0usize; children.len()];
        let mut remaining = height;
        let mut allocate = |child: usize, maximum: Option<usize>, selected: &mut Vec<usize>| {
            if remaining == 0 {
                return;
            }
            let rows = child_lines[child].len();
            let count = (rows - selected[child]).min(maximum.unwrap_or(rows)).min(remaining);
            if count == 0 {
                return;
            }
            selected[child] += count;
            remaining -= count;
        };
        // 포커스 커서 줄을 먼저 잡고, 상태줄 경계, 뒤 장식 자식(역순) 순으로 다툰 뒤 포커스 자식이 인접 줄을 되찾는다.
        if let Some(f) = focused_child {
            allocate(f, Some(1), &mut selected);
        }
        if focused_child != Some(pinned) {
            allocate(pinned, None, &mut selected);
        }
        for i in (pinned..children.len()).rev() {
            if Some(i) != focused_child && i != pinned {
                allocate(i, None, &mut selected);
            }
        }
        if let Some(f) = focused_child {
            allocate(f, None, &mut selected);
        }
        let transcript_end = lines.len() - suffix_row_count;
        lines.truncate(transcript_end);
        for i in pinned..children.len() {
            if selected[i] > 0 {
                lines.extend(constrained_pinned_child_lines(&child_lines[i], selected[i]));
            }
        }
    }

    fn is_overlay_visible(&self, entry: &OverlayEntry) -> bool {
        if entry.hidden {
            return false;
        }
        match entry.options.as_ref().and_then(|o| o.visible.as_ref()) {
            Some(visible) => visible(self.terminal.columns(), self.terminal.rows()),
            None => true,
        }
    }

    fn topmost_visible_overlay(&self) -> Option<usize> {
        (0..self.overlays.len()).rev().find(|&i| self.is_overlay_visible(&self.overlays[i]))
    }

    /// 오버레이를 쌓고 보이면 포커스를 준다. 핸들 대신 `OverlayId`를 돌려준다.
    pub fn show_overlay(&mut self, component: ComponentRef, options: Option<OverlayOptions>) -> OverlayId {
        self.next_overlay_id += 1;
        let id = OverlayId(self.next_overlay_id);
        let entry = OverlayEntry { id, component: Rc::clone(&component), options, pre_focus: self.focused.clone(), hidden: false, mouse_bounds: Default::default() };
        let visible = self.is_overlay_visible(&entry);
        self.overlays.push(entry);
        if visible {
            self.set_focus(Some(component));
        }
        self.hide_cursor();
        self.request_render(false, "unknown");
        id
    }

    /// 포커스가 이 오버레이에 있었다면 다음으로 보이는 오버레이나 이전 포커스로 되돌린다.
    fn refocus_after_overlay_gone(&mut self, component: &ComponentRef, pre_focus: Option<ComponentRef>) {
        if self.is_focused(component) {
            let next = self.topmost_visible_overlay().map(|i| Rc::clone(&self.overlays[i].component));
            self.set_focus(next.or(pre_focus));
        }
    }

    /// 특정 오버레이를 내린다(원본 핸들의 `hide`).
    pub fn hide_overlay_by_id(&mut self, id: OverlayId) {
        let Some(index) = self.overlays.iter().position(|o| o.id == id) else { return };
        let entry = self.overlays.remove(index);
        self.refocus_after_overlay_gone(&entry.component, entry.pre_focus.clone());
        if self.overlays.is_empty() {
            self.hide_cursor();
        }
        self.request_render(false, "unknown");
    }

    pub fn set_overlay_hidden(&mut self, id: OverlayId, hidden: bool) {
        let Some(index) = self.overlays.iter().position(|o| o.id == id) else { return };
        if self.overlays[index].hidden == hidden {
            return;
        }
        self.overlays[index].hidden = hidden;
        self.overlays[index].mouse_bounds.set(None);
        let component = Rc::clone(&self.overlays[index].component);
        if hidden {
            let pre = self.overlays[index].pre_focus.clone();
            self.refocus_after_overlay_gone(&component, pre);
        } else if self.is_overlay_visible(&self.overlays[index]) {
            self.set_focus(Some(component));
        }
        self.request_render(false, "unknown");
    }

    pub fn is_overlay_hidden(&self, id: OverlayId) -> bool {
        self.overlays.iter().find(|o| o.id == id).is_none_or(|o| o.hidden)
    }

    /// 맨 위 오버레이를 내린다.
    pub fn hide_overlay(&mut self) {
        let Some(overlay) = self.overlays.pop() else { return };
        let next = self.topmost_visible_overlay().map(|i| Rc::clone(&self.overlays[i].component));
        self.set_focus(next.or(overlay.pre_focus));
        if self.overlays.is_empty() {
            self.hide_cursor();
        }
        self.request_render(false, "unknown");
    }

    pub fn has_overlay(&self) -> bool {
        self.overlays.iter().any(|o| self.is_overlay_visible(o))
    }

    /// 모든 오버레이를 줄 목록 위에 합성한다(스택 순서, 뒤가 위).
    fn composite_overlays(&self, lines: Vec<String>, term_width: usize, term_height: usize) -> Vec<String> {
        if self.overlays.is_empty() {
            return lines;
        }
        let mut result = lines;
        struct Rendered {
            lines: Vec<String>,
            row: i64,
            col: i64,
            w: usize,
        }
        let mut rendered: Vec<Rendered> = Vec::new();
        let mut min_lines_needed = result.len() as i64;
        for entry in &self.overlays {
            entry.mouse_bounds.set(None);
        }
        for entry in &self.overlays {
            if !self.is_overlay_visible(entry) {
                continue;
            }
            let layout = resolve_overlay_layout(entry.options.as_ref(), 0, term_width, term_height);
            let mut overlay_lines = safe_render_component(&entry.component, layout.width);
            if let Some(mh) = layout.max_height
                && overlay_lines.len() > mh
            {
                overlay_lines.truncate(mh);
            }
            let l = resolve_overlay_layout(entry.options.as_ref(), overlay_lines.len(), term_width, term_height);
            min_lines_needed = min_lines_needed.max(l.row + overlay_lines.len() as i64);
            entry.mouse_bounds.set(Some(OverlayMouseBounds { row: l.row, col: l.col, width: layout.width, height: overlay_lines.len(), term_width, term_height }));
            rendered.push(Rendered { lines: overlay_lines, row: l.row, col: l.col, w: layout.width });
        }
        let working_height = (result.len() as i64).max(min_lines_needed).max(0) as usize;
        while result.len() < working_height {
            result.push(String::new());
        }
        let viewport_start = working_height.saturating_sub(term_height) as i64;
        let mut modified: Vec<usize> = Vec::new();
        for r in &rendered {
            for (i, ol) in r.lines.iter().enumerate() {
                let idx = viewport_start + r.row + i as i64;
                if idx >= 0 && (idx as usize) < result.len() {
                    let idx = idx as usize;
                    let truncated = if visible_width(ol) > r.w { slice_by_column(ol, 0, r.w, true) } else { ol.clone() };
                    result[idx] = composite_line_at(&self.info, &result[idx], &truncated, r.col.max(0) as usize, r.w, term_width);
                    if !modified.contains(&idx) {
                        modified.push(idx);
                    }
                }
            }
        }
        for idx in modified {
            if visible_width(&result[idx]) > term_width {
                result[idx] = slice_by_column(&result[idx], 0, term_width, true);
            }
        }
        result
    }
}

// ---- 입력 ----
impl Tui {
    /// 터미널 이벤트 하나를 처리한다.
    pub fn handle_event(&mut self, ev: crate::terminal::TermEvent) {
        match ev {
            crate::terminal::TermEvent::Input(data) => self.handle_input(&data),
            crate::terminal::TermEvent::Resize => self.handle_resize(),
            crate::terminal::TermEvent::Appearance(_) => {}
        }
    }

    /// 입력 시퀀스를 리스너 → 디버그 키 → 포커스 컴포넌트 순으로 넘긴다.
    pub fn handle_input(&mut self, data: &str) {
        let mut data = data.to_string();
        if !self.input_listeners.is_empty() {
            let mut current = data.clone();
            for (_, listener) in &mut self.input_listeners {
                if let Some(result) = listener(&current) {
                    if result.consume {
                        return;
                    }
                    if let Some(d) = result.data {
                        current = d;
                    }
                }
            }
            if current.is_empty() {
                return;
            }
            data = current;
        }
        if data.as_bytes().first() == Some(&0x1b) {
            if self.handle_mouse_input(&data) {
                return;
            }
            if is_cell_size_response(&data) {
                return;
            }
            if is_device_report(&data) {
                return;
            }
        }
        if self.on_debug.is_some() && with_keybindings(|k| k.matches(&data, "tui.global.debug")) {
            if let Some(cb) = &mut self.on_debug {
                cb();
            }
            return;
        }
        let focused_overlay = self.overlays.iter().position(|o| self.is_focused(&o.component));
        if let Some(i) = focused_overlay
            && !self.is_overlay_visible(&self.overlays[i])
        {
            let pre = self.overlays[i].pre_focus.clone();
            let next = self.topmost_visible_overlay().map(|j| Rc::clone(&self.overlays[j].component));
            self.set_focus(next.or(pre));
        }
        let Some(focused) = self.focused.clone() else { return };
        let (wants_release, has_handler) = {
            let f = focused.borrow();
            (f.wants_key_release(), true)
        };
        if has_handler {
            if !wants_release && is_key_release(&data) {
                return;
            }
            let handled = focused.borrow_mut().handle_input(&data);
            if handled {
                self.request_render(false, "input");
            }
        }
    }
}

/// `^\x1b\[6;(\d+);(\d+)t$` — terminal cell-size response (CSI 6;h;w t), never user input.
fn is_cell_size_response(data: &str) -> bool {
    let b = data.as_bytes();
    if b.len() < 8 || b[0] != 0x1b || b[1] != b'[' || b[2] != b'6' || b[3] != b';' || b[b.len() - 1] != b't' {
        return false;
    }
    let body = &data[4..data.len() - 1];
    let Some((h, w)) = body.split_once(';') else { return false };
    !h.is_empty() && !w.is_empty() && h.bytes().all(|c| c.is_ascii_digit()) && w.bytes().all(|c| c.is_ascii_digit())
}

/// `^\x1b\[\?[\d;]*[cS]$` — DA1/그래픽 보고는 입력이 아니다.
fn is_device_report(data: &str) -> bool {
    let b = data.as_bytes();
    if b.len() < 4 || b[0] != 0x1b || b[1] != b'[' || b[2] != b'?' {
        return false;
    }
    let last = b[b.len() - 1];
    (last == b'c' || last == b'S') && b[3..b.len() - 1].iter().all(|&c| c.is_ascii_digit() || c == b';')
}

// ---- 렌더 ----
impl Tui {
    fn legacy_multiplexer_full_render(&self) -> bool {
        is_under_terminal_multiplexer(&*self.env) && env_enabled((self.env)("PI_TUI_LEGACY_MULTIPLEXER_FULL_RENDER").as_deref())
    }

    /// 아래쪽 터미널 높이만큼의 줄에서 커서 표지를 찾아 위치를 얻고 표지를 지운다.
    fn extract_cursor_position(&self, lines: &mut [String], height: usize) -> Option<CursorPos> {
        let viewport_top = lines.len().saturating_sub(height);
        for row in (viewport_top..lines.len()).rev() {
            if let Some(marker_index) = lines[row].find(CURSOR_MARKER) {
                let before = &lines[row][..marker_index];
                let max_col = self.terminal.columns().saturating_sub(1);
                let col = visible_width(before).min(max_col);
                let line = &lines[row];
                lines[row] = format!("{}{}", &line[..marker_index], &line[marker_index + CURSOR_MARKER.len()..]);
                return Some(CursorPos { row, col });
            }
        }
        None
    }

    /// 이미지가 아닌 모든 줄에 줄 끝 정리를 붙이고 폭을 넘으면 자른다(제자리 변경).
    /// 다음 차등 비교가 터미널에 실제로 쓴 바이트와 같은 값을 보게 하려는 것이다.
    fn normalize_lines_for_emit(&mut self, lines: &mut [String], width: usize) {
        // 같은 자리의 줄이 지난 프레임과 같으면 정리 결과를 그대로 쓴다(스트리밍 중 거의 모든 줄이 안 바뀐다). 폭이 바뀌면 `emit_memo`는 비워진다.
        if self.emit_memo_width != width {
            self.emit_memo.clear();
            self.emit_memo_width = width;
        }
        self.emit_memo.truncate(lines.len());
        for (i, line) in lines.iter_mut().enumerate() {
            if let Some((raw, out)) = self.emit_memo.get(i)
                && raw == line
            {
                line.clone_from(out);
                continue;
            }
            let out = self.normalize_line_for_emit(line, width);
            let raw = std::mem::replace(line, out.clone());
            if i < self.emit_memo.len() {
                self.emit_memo[i] = (raw, out);
            } else {
                self.emit_memo.push((raw, out));
            }
        }
    }

    fn normalize_line_for_emit(&self, line: &str, width: usize) -> String {
        if self.info.is_image_line(line) {
            return line.to_string();
        }
        let normalized = normalize_terminal_output(line);
        let terminate = |s: &str| format!("{s}{}", if s.contains("\x1b]8;") { LINE_TERMINATOR } else { SEGMENT_RESET });
        if is_printable_ascii(&normalized) && normalized.len() <= width {
            let t = terminate(&normalized);
            self.emit_width_cache.borrow_mut().insert(t.clone(), normalized.len());
            return t;
        }
        let measured = visible_widths(&[normalized.as_str()])[0];
        if measured <= width {
            let t = terminate(&normalized);
            self.emit_width_cache.borrow_mut().insert(t.clone(), measured);
            return t;
        }
        let truncated = truncate_lines_to_width(&[normalized.as_str()], width, Ellipsis::Omit, false).into_iter().next().unwrap_or_default();
        let t = terminate(&truncated);
        self.emit_width_cache.borrow_mut().insert(t.clone(), visible_width(&truncated));
        t
    }

    /// 수동 뷰포트 그리기 기하(원본 `#repaintViewportFromLines`의 `geometry` 인자).
    /// 프레임의 대화 줄 수·고정 꼬리 줄 수·둘 사이 프런티어 빈 줄 수다.
    fn manual_transcript_capacity(&self, height: usize, suffix_line_count: usize) -> usize {
        let notice_rows = usize::from(self.manual_output_notice && height > suffix_line_count);
        height.saturating_sub(suffix_line_count + notice_rows)
    }

    /// 마지막으로 만든 프레임의 기하를 그린 기하로 옮긴다(원본 onPainted마다의 `#manualTranscriptLineCount` 갱신).
    fn commit_frame_geometry(&mut self) {
        self.manual_transcript_line_count = self.latest_rendered_transcript_line_count;
        self.manual_suffix_line_count = self.latest_rendered_suffix_line_count;
        self.manual_frontier_spacer_line_count = self.latest_rendered_frontier_spacer_line_count;
    }

    /// 원본 `#captureManualResumeViewportTop`: 프런티어 빈 줄이 있는 채 수동이 시작되면 확정된 프런티어를 기억한다.
    fn capture_manual_resume_viewport_top(&mut self) {
        if self.latest_rendered_frontier_spacer_line_count == 0 {
            return;
        }
        let committed = self.scrollback_resume_viewport_top.unwrap_or(self.native_scrollback_viewport_top);
        self.manual_resume_viewport_top = (committed > 0).then_some(committed);
    }

    /// 원본 `scrollViewportBy`: 대화 영역을 `delta_rows`줄 옮긴다. 미세한 움직임은 `Stable` 핀이다.
    pub fn scroll_viewport_by(&mut self, delta_rows: i64) -> bool {
        self.scroll_viewport_by_pin(delta_rows, ScrollPin::Stable)
    }

    /// 원본 `scrollViewportBy`의 본체: 잡은 의미 앵커를 기준 위치로 풀고, 목표 뷰포트에서 핀을 다시 선택한다.
    /// 의미 앵커가 없거나 새 화면에 앵커 줄이 하나도 없으면 수치 소유로 돌아간다(원본의 비의미 쪽지 갈래).
    fn scroll_viewport_by_pin(&mut self, delta_rows: i64, pin: ScrollPin) -> bool {
        let height = self.terminal.rows();
        let width = self.terminal.columns();
        if height == 0 || width == 0 || self.previous_lines.is_empty() || delta_rows == 0 {
            return false;
        }
        let previous_top = self.manual_viewport_top;
        let previous_anchor = self.manual_viewport_anchor.clone();
        let previous_fallbacks = self.manual_viewport_fallback_anchors.clone();
        let previous_resume = self.manual_resume_viewport_top;
        let direction: i64 = delta_rows.signum();
        let capacity = self.manual_transcript_capacity(height, self.manual_suffix_line_count);
        let max_top = self.manual_transcript_line_count.saturating_sub(capacity);
        let mut current = self.manual_viewport_top.unwrap_or(self.viewport_top_row).min(max_top);
        // 잡은 의미 앵커가 있으면 프레임 해법이 기준 위치다. 프레임이 없거나 앵커를 풀 수 없으면 움직이지 않는다(원본 조기 반환).
        if self.manual_viewport_anchor.is_some() {
            let Some(frame) = self.viewport_anchor_frame.clone() else { return false };
            let Some(resolved) = self.resolve_manual_anchor(&frame) else { return false };
            current = resolved.min(max_top);
        }
        // 맨 위 라이브에서 더 올리는 입력은 수동 소유를 얻지 않고 먹는다(원본의 앞 가장자리 조기 반환).
        if direction < 0 && current == 0 && self.manual_viewport_top.is_none() {
            return true;
        }
        let target = (current as i64 + delta_rows).clamp(0, max_top as i64) as usize;
        // 라이브 바닥에서 더 내리는 입력은 소유를 얻지 않는 무동작이고, 수동 소유가 바닥에 닿으면 라이브 복귀로 넘긴다.
        if direction > 0 && target == max_top {
            if self.manual_viewport_top.is_none() && current == max_top {
                return true;
            }
            if self.manual_viewport_top.is_some() {
                return self.follow_live_viewport();
            }
        }
        // 핀 선택(원본 1835~1905): 목표 화면에서 원하는 화면 줄에 가장 가까운 앵커 줄을 잡는다.
        if let Some(frame) = self.viewport_anchor_frame.clone() {
            let current_desired = self.manual_viewport_anchor.as_ref().map(|a| a.desired_screen_row);
            match crate::viewport_anchor::select_scroll_pin(&frame, target, capacity, direction, pin, current_desired) {
                Some((primary, fallbacks)) => {
                    self.manual_viewport_anchor = Some(primary);
                    self.manual_viewport_fallback_anchors = fallbacks;
                }
                None => {
                    self.manual_viewport_anchor = None;
                    self.manual_viewport_fallback_anchors = Vec::new();
                }
            }
        }
        if previous_top.is_none() {
            self.capture_manual_resume_viewport_top();
        }
        self.manual_viewport_top = Some(target);
        let lines = self.previous_lines.clone();
        let geometry = ManualGeometry {
            transcript_line_count: self.manual_transcript_line_count,
            suffix_line_count: self.manual_suffix_line_count,
            frontier_spacer_line_count: self.manual_frontier_spacer_line_count,
        };
        let painted = self.repaint_viewport_from_lines(&lines, width, height, target, None, false, Some(geometry), |_| {});
        if !painted {
            self.manual_viewport_top = previous_top;
            self.manual_viewport_anchor = previous_anchor;
            self.manual_viewport_fallback_anchors = previous_fallbacks;
            self.manual_resume_viewport_top = previous_resume;
        }
        painted
    }

    /// 원본 `scrollViewportPages`: PageUp/PageDown 한 페이지(대화 용량-1줄, `edge` 핀).
    pub fn scroll_viewport_pages(&mut self, direction: i8) -> bool {
        let height = self.terminal.rows();
        let step = self.manual_transcript_capacity(height, self.manual_suffix_line_count).saturating_sub(1).max(1) as i64;
        self.scroll_viewport_by_pin(direction as i64 * step, ScrollPin::Edge)
    }

    /// 원본 `followLiveViewport`: 수동 소유를 놓고 라이브 뷰포트(맨 아래)로 돌아간다.
    /// 수동 진입 때 잡은 프런티어가 있으면 고정 꼬리가 그 자리로 오도록 빈 줄을 채운다.
    pub fn follow_live_viewport(&mut self) -> bool {
        if self.manual_viewport_top.is_none() {
            return false;
        }
        let height = self.terminal.rows();
        let width = self.terminal.columns();
        let committed = self.manual_resume_viewport_top;
        let mut live_lines = self.latest_rendered_lines.clone();
        let minimum = committed.map_or(height, |t| height.max(t + height));
        let (inserted, insertion_row) = pad_before_bottom_pinned_component(&mut live_lines, minimum, self.latest_rendered_suffix_line_count);
        let live_frontier = self.latest_rendered_frontier_spacer_line_count + inserted;
        let live_cursor = self.last_cursor_position.map(|mut c| {
            if c.row >= insertion_row {
                c.row += inserted;
            }
            c
        });
        let top = live_lines.len().saturating_sub(height);
        let (live_transcript, live_suffix) = (self.latest_rendered_transcript_line_count, self.latest_rendered_suffix_line_count);
        let ll = live_lines.clone();
        self.repaint_viewport_from_lines(&live_lines, width, height, top, live_cursor, false, None, move |s| {
            s.manual_viewport_top = None;
            s.manual_viewport_anchor = None;
            s.manual_viewport_fallback_anchors = Vec::new();
            s.manual_resume_viewport_top = None;
            s.manual_output_notice = false;
            s.last_cursor_position = live_cursor;
            s.previous_lines = ll.clone();
            s.manual_transcript_line_count = live_transcript;
            s.manual_suffix_line_count = live_suffix;
            s.manual_frontier_spacer_line_count = live_frontier;
            s.latest_rendered_lines = ll;
            s.latest_rendered_frontier_spacer_line_count = live_frontier;
            if s.scrollback_resume_viewport_top.is_none() {
                s.native_scrollback_viewport_top = top;
            }
        })
    }

    /// 원본 `setViewportOutputSource`: 대화 생산자의 (세대, 판)을 알린다. 판이 오르는 동안 수동이면 새 출력 알림을 켠다.
    pub fn set_viewport_output_source(&mut self, generation: u64, revision: u64) {
        let previous = self.viewport_output_source;
        if previous == Some((generation, revision)) {
            return;
        }
        let identity_reset = previous.is_none_or(|(g, _)| g != generation);
        // 같은 정체의 판은 상한이다: 늦게 온 낡은 관찰이 알림을 다시 켜지 않게 한다.
        if !identity_reset && previous.is_some_and(|(_, r)| revision < r) {
            return;
        }
        if !identity_reset && self.manual_viewport_top.is_some() {
            self.manual_output_notice = true;
        }
        if identity_reset || self.manual_viewport_top.is_none() {
            self.manual_output_notice = false;
        }
        self.viewport_output_source = Some((generation, revision));
        self.request_render(false, "viewport output");
    }

    /// 원본 `setViewportAnchorComponent`: 앵커 원천(대화 컨테이너)을 정한다. 이 자식은 매 프레임 앵커 렌더로 그려진다.
    pub fn set_viewport_anchor_component(&mut self, component: Option<ComponentRef>) {
        let same = match (&self.viewport_anchor_component, &component) {
            (None, None) => true,
            (Some(a), Some(b)) => Rc::ptr_eq(a, b),
            _ => false,
        };
        if same {
            return;
        }
        self.viewport_anchor_component = component;
        self.viewport_anchor_frame = None;
        self.request_render(false, "viewport anchor component");
    }

    /// 원본 `#resolveManualAnchor`: 새 프레임에서 잡은 앵커를 찾아 뷰포트 맨 윗줄을 돌려준다.
    fn resolve_manual_anchor(&self, frame: &ViewportAnchorFrame) -> Option<usize> {
        let anchor = self.manual_viewport_anchor.as_ref()?;
        crate::viewport_anchor::resolve_anchor(frame, anchor)
    }

    /// 원본 `revealViewportAnchor`: 의미 앵커를 수동 뷰포트로 보인다(래스터 임대 정지는 이 포팅에 래스터가 없어 필요 없다).
    /// 앵커가 지금 프레임에 없으면 거짓을 돌려주고 아무 일도 하지 않는다. 실제 위치 맞춤은 다음 렌더의 수동 분기가 해법으로 한다.
    pub fn reveal_viewport_anchor(&mut self, id: &str, alignment: AnchorAlignment) -> bool {
        let height = self.terminal.rows();
        let width = self.terminal.columns();
        let capacity = self.manual_transcript_capacity(height, self.manual_suffix_line_count);
        if height == 0 || width == 0 || capacity == 0 || self.previous_lines.is_empty() {
            return false;
        }
        let Some(frame) = self.viewport_anchor_frame.clone() else { return false };
        let Some(plan) = crate::viewport_anchor::plan_reveal(&frame, id, alignment, capacity) else { return false };
        if self.manual_viewport_top.is_none() {
            self.capture_manual_resume_viewport_top();
        }
        self.manual_viewport_anchor = Some(plan.anchor);
        self.manual_viewport_fallback_anchors = plan.fallbacks;
        // 초기 수치는 지금 위치다: 다음 렌더가 해법으로 정확한 맨 윗줄을 정해 다시 그린다(원본과 같다).
        self.manual_viewport_top = Some(self.viewport_top_row);
        self.request_render(false, "reveal viewport anchor");
        true
    }

    /// 원본 `resetViewportAnchorIntent`: 대화 정체가 바뀔 때 수동 뷰포트 소유·내구 기록·출력 판을 지운다.
    pub fn reset_viewport_anchor_intent(&mut self) {
        self.manual_viewport_anchor = None;
        self.manual_viewport_fallback_anchors = Vec::new();
        self.viewport_anchor_frame = None;
        self.manual_viewport_top = None;
        self.manual_resume_viewport_top = None;
        self.scrollback_resume_viewport_top = None;
        self.native_scrollback_viewport_top = 0;
        self.transcript_identity_reset_pending = true;
        self.transcript_identity_replaced = true;
        self.manual_output_notice = false;
        self.painted_manual_output_notice = false;
        self.viewport_output_source = None;
        self.durable_line_count = 0;
        self.durable_rendered_lines.clear();
        self.durable_raw_lines.clear();
        self.width_settle_repair_pending = false;
    }
    /// 현재 뷰포트(맨 위 `target_top`부터 `height`줄)를 통째로 다시 그린다. 스크롤백은 건드리지 않는다.
    /// `manual`이 있으면 수동 뷰포트 배치(대화 `capacity`줄 + 알림 줄 + 고정 꼬리)로 그린다(원본 `paintManual` 경로).
    #[allow(clippy::too_many_arguments)] // 원본 `#repaintViewportFromLines` 인자 그대로.
    fn repaint_viewport_from_lines(
        &mut self,
        lines: &[String],
        width: usize,
        height: usize,
        viewport_top: usize,
        cursor: Option<CursorPos>,
        allow_past_live_bottom: bool,
        manual: Option<ManualGeometry>,
        on_painted: impl FnOnce(&mut Self),
    ) -> bool {
        if height == 0 || width == 0 {
            return false;
        }
        let paint_manual = manual.is_some();
        let geometry = manual.unwrap_or(ManualGeometry {
            transcript_line_count: self.manual_transcript_line_count,
            suffix_line_count: self.manual_suffix_line_count,
            frontier_spacer_line_count: self.manual_frontier_spacer_line_count,
        });
        let suffix_start = geometry.transcript_line_count + geometry.frontier_spacer_line_count;
        let transcript_capacity = if paint_manual { self.manual_transcript_capacity(height, geometry.suffix_line_count) } else { height };
        let notice_rows = usize::from(paint_manual && self.manual_output_notice && height > geometry.suffix_line_count);
        let max_top = if !paint_manual {
            lines.len().saturating_sub(if allow_past_live_bottom { 1 } else { height })
        } else if allow_past_live_bottom {
            lines.len().saturating_sub(1)
        } else {
            geometry.transcript_line_count.saturating_sub(transcript_capacity)
        };
        let next_top = viewport_top.min(max_top);
        let mut buffer = String::from("\x1b[H");
        for screen_row in 0..height {
            if screen_row > 0 {
                buffer.push_str("\r\x1b[1B");
            }
            let line_index = next_top + screen_row;
            let suffix_row = screen_row.wrapping_sub(transcript_capacity + notice_rows);
            // 수동 배치: 대화 용량 뒤에 알림 줄(켜져 있으면), 그 뒤 고정 꼬리. 대화 끝을 넘는 칸은 빈 줄이다.
            let line = if paint_manual && screen_row == transcript_capacity && notice_rows > 0 {
                "New output — type to follow"
            } else if paint_manual && screen_row >= transcript_capacity + notice_rows {
                lines.get(suffix_start + suffix_row).map_or("", String::as_str)
            } else if paint_manual && line_index >= geometry.transcript_line_count {
                ""
            } else {
                lines.get(line_index).map_or("", String::as_str)
            };
            let is_image = self.info.is_image_line(line);
            if is_image {
                buffer.push_str("\x1b7\x1b[2K");
            }
            if !is_image && self.visible_width_for_guard(line) > width {
                let mut t = truncate_to_width(line, width, Ellipsis::Omit, false);
                t.push_str(if t.contains("\x1b]8;") { LINE_TERMINATOR } else { SEGMENT_RESET });
                buffer.push_str(&self.pad_line_to_width(&t, width));
            } else {
                buffer.push_str(&self.pad_line_to_width(line, width));
            }
            if is_image {
                buffer.push_str("\x1b8");
            }
        }
        buffer.push('\r');
        let final_physical_row = next_top + height.saturating_sub(1);
        let (mut cursor_seq, mut cursor_to_row) = ("\x1b[?25l".to_string(), final_physical_row);
        if let Some(c) = cursor.filter(|c| c.row >= next_top && c.row < next_top + height) {
            let (seq, to) = self.cursor_control_sequence(Some(c), lines.len(), final_physical_row);
            cursor_seq = seq;
            cursor_to_row = to;
        }
        buffer.push_str(&cursor_seq);
        let buffer = self.frame_synchronized_output(&buffer);
        let total = lines.len();
        let mut painted = false;
        let ok = self.write_render_buffer(&buffer, cursor, total, |s| {
            painted = true;
            s.hardware_cursor_row = cursor_to_row;
            s.cursor_row = total.saturating_sub(1);
            s.max_lines_rendered = total;
            s.viewport_top_row = next_top;
            if paint_manual {
                s.manual_viewport_top = Some(next_top);
            }
            s.commit_frame_geometry();
            on_painted(s);
            s.painted_manual_output_notice = paint_manual && s.manual_output_notice;
        });
        ok && painted
    }

    /// 뷰포트 재그리기(원본 `viewportRepaint` 클로저): 성공하면 프레임을 확정 상태로 기록한다.
    fn viewport_repaint(&mut self, f: &Frame, target_top: Option<usize>, allow_past_live_bottom: bool) -> bool {
        let top = target_top.unwrap_or_else(|| f.new_lines.len().saturating_sub(f.height));
        let (nl, rl) = (f.new_lines.clone(), f.raw_lines.clone());
        let (w, h) = (f.width as i64, f.height as i64);
        self.repaint_viewport_from_lines(&f.new_lines, f.width, f.height, top, f.cursor_pos, allow_past_live_bottom, None, move |s| {
            s.previous_lines = nl.clone();
            s.previous_width = w;
            s.previous_height = h;
            s.latest_rendered_lines = nl;
            s.latest_raw = rl;
        })
    }

    /// 지우고(선택) 전체를 다시 그린다.
    fn full_render(&mut self, f: &Frame, clear: bool, force_scrollback_clear: bool) {
        let preserve_scrollback = self.viewport_repaint_host() || self.legacy_multiplexer_full_render();
        if clear && !force_scrollback_clear && preserve_scrollback && self.scrollback_resume_viewport_top.is_some() {
            self.viewport_repaint(f, None, false);
            return;
        }
        self.full_redraw_count += 1;
        let mut buffer = String::new();
        if clear {
            buffer.push_str(if !force_scrollback_clear && preserve_scrollback { "\x1b[2J\x1b[H" } else { "\x1b[2J\x1b[H\x1b[3J" });
        }
        for (i, line) in f.new_lines.iter().enumerate() {
            if i > 0 {
                buffer.push_str("\r\n");
            }
            buffer.push_str(line);
        }
        let cursor_row = f.new_lines.len().saturating_sub(1);
        let (seq, to_row) = self.cursor_control_sequence(f.cursor_pos, f.new_lines.len(), cursor_row);
        buffer.push_str(&seq);
        let buffer = self.frame_synchronized_output(&buffer);
        let (nl, rl, width, height) = (f.new_lines.clone(), f.raw_lines.clone(), f.width, f.height);
        let total = nl.len();
        let wrote = self.write_render_buffer(&buffer, f.cursor_pos, total, |s| {
            s.cursor_row = cursor_row;
            s.hardware_cursor_row = to_row;
            s.max_lines_rendered = if clear { total } else { s.max_lines_rendered.max(total) };
            s.viewport_top_row = s.max_lines_rendered.saturating_sub(height);
            s.native_scrollback_viewport_top = if clear { s.viewport_top_row } else { s.native_scrollback_viewport_top.max(s.viewport_top_row) };
            if clear && (force_scrollback_clear || !preserve_scrollback) {
                s.scrollback_resume_viewport_top = None;
            }
            s.previous_lines = nl.clone();
            s.previous_width = width as i64;
            s.previous_height = height as i64;
            s.durable_line_count = total;
            s.durable_rendered_lines = nl.into_iter().map(Some).collect();
            s.durable_raw_lines = rl.iter().cloned().map(Some).collect();
            s.commit_frame_geometry();
            s.painted_manual_output_notice = false;
            s.transcript_identity_replaced = false;
        });
        if wrote {
            self.latest_raw = rl;
        }
    }
}

/// 이전 프레임 뒤로 늘어난 줄이 내구(스크롤백에 이미 확정된) 줄과 원문이 다른가.
fn has_distinct_post_contraction_rows(latest: &[String], next: &[String], durable_rendered: &[Option<String>], next_raw: &[String], durable_raw: &[Option<String>]) -> bool {
    if next.len() <= latest.len() || next.len() > durable_rendered.len() {
        return false;
    }
    (latest.len()..next.len()).any(|i| durable_raw.get(i).and_then(Option::as_ref) != next_raw.get(i))
}

/// 차등 렌더 단계로 넘기는 값(원본 `#doRender`의 지역 상태).
struct DiffCtx {
    prev_viewport_top: usize,
    hardware_cursor_row: usize,
    previous_logical_frame: Vec<String>,
    durable_append: bool,
    distinct_post_contraction: bool,
    use_viewport_repaint_path: bool,
}

impl Tui {
    fn do_render(&mut self) {
        if self.stopped || !self.terminal_available() {
            return;
        }
        let restart_pending = self.restart_viewport_repaint_pending;
        let transcript_identity_replaced = self.transcript_identity_replaced;
        let width_settle_render_queued = std::mem::take(&mut self.width_settle_render_queued);
        let forced_render_queued = std::mem::take(&mut self.forced_render_queued);
        self.resize_render_queued = false;
        let width = self.terminal.columns();
        let height = self.terminal.rows();
        let prev_viewport_top = self.viewport_top_row;
        let hardware_cursor_row = self.hardware_cursor_row;

        // 자식 렌더(각 자식 출력의 지우기 제어는 제거한다)
        let children = self.root.children.clone();
        let pinned_index = self.bottom_pinned.as_ref().and_then(|p| children.iter().position(|c| Rc::ptr_eq(c, p)));
        let has_sticky_suffix = pinned_index.is_some();
        let mut rendered_lines: Vec<String> = Vec::new();
        let mut child_lines: Vec<Vec<String>> = Vec::new();
        let mut anchor_frame: Option<ViewportAnchorFrame> = None;
        for child in &children {
            let is_anchor_source = self.viewport_anchor_component.as_ref().is_some_and(|ac| Rc::ptr_eq(ac, child));
            let lines = if is_anchor_source {
                // 원본: 앵커 원천 컴포넌트는 앵커 렌더로 그려 `startRow`·줄별 앵커를 프레임에 남긴다(프런티어 채움은 대화 뒤라 줄이 밀리지 않는다).
                let rendered = safe_render_component_with_anchors(child, width);
                if rendered.anchors.iter().any(Option::is_some) {
                    anchor_frame = Some(ViewportAnchorFrame { start_row: rendered_lines.len(), anchors: rendered.anchors });
                }
                rendered.lines
            } else {
                safe_render_component(child, width)
            };
            if has_sticky_suffix {
                rendered_lines.extend(lines.iter().cloned());
                child_lines.push(lines);
            } else {
                rendered_lines.extend(lines);
            }
        }
        self.viewport_anchor_frame = anchor_frame;
        // 고정 꼬리 앞까지가 대화 줄이다(원본 `sourceTranscriptLineCount`).
        let source_transcript_line_count = match pinned_index {
            Some(i) => child_lines[..i].iter().map(Vec::len).sum(),
            None => rendered_lines.len(),
        };

        let width_changed = self.previous_width != 0 && self.previous_width != width as i64;
        if self.previous_width > 0 && self.previous_width != width as i64 {
            // 줄 폭은 뷰포트에 따라 달라지므로 폭이 바뀌면 기억한 폭을 버린다.
            self.emit_width_cache.borrow_mut().clear();
        }
        let height_changed = self.previous_height != 0 && self.previous_height != height as i64;
        let initial_render = self.previous_lines.is_empty() && self.max_lines_rendered == 0;

        let mut stranded_contraction_replay = false;
        let mut frontier_spacer_line_count = 0usize;
        let mut next_suffix_line_count = 0usize;
        let mut new_lines = rendered_lines;
        if let Some(pinned) = pinned_index {
            self.constrain_pinned_suffix(&mut new_lines, height, pinned, &children, &child_lines);
            if height > 0 {
                // 원본 `preserveLiveFrontier`: 줄어든 만큼 고정 꼬리 위에 빈 줄을 채워 위로 스크롤된 위치(frontier)를 지킨다.
                // clearOnShrink는 축소 때 프레임 전체를 다시 그리므로 패딩이 빈 틈으로 남지 않게 끈다.
                // 대화 정체가 바뀐 프레임은 새 대화의 프런티어에서 시작한다(재구성 표지 `transcriptRebuildPending`은 호출부가 없어 늘 거짓이다).
                let frontier_previous_width = if self.previous_width < 0 { self.forced_render_previous_width } else { self.previous_width };
                let frontier_previous_height = if self.previous_height < 0 { self.forced_render_previous_height } else { self.previous_height };
                let preserve_live_frontier = !self.clear_on_shrink_replays() && !transcript_identity_replaced && frontier_previous_width == width as i64 && (frontier_previous_height == height as i64 || self.viewport_repaint_host());
                // 프론티어까지 채우면 그 위가 빈 줄뿐인 축소(대화가 frontier 이하로 끝남)는 채우지 않고 프레임을 다시 그린다.
                // 고정 꼬리가 뷰포트를 이미 채우면 빈 줄이 가려지므로 frontier와 스크롤백을 그대로 둔다.
                let suffix_len = new_lines.len() as i64 - source_transcript_line_count as i64;
                next_suffix_line_count = suffix_len.max(0) as usize;
                stranded_contraction_replay = preserve_live_frontier
                    && !height_changed
                    && frontier_previous_height == height as i64
                    && self.overlays.is_empty()
                    && prev_viewport_top > 0
                    && source_transcript_line_count > 0
                    && source_transcript_line_count <= prev_viewport_top
                    && new_lines.len() < prev_viewport_top + height
                    && suffix_len < height as i64;
                let minimum_line_count = if preserve_live_frontier && !stranded_contraction_replay { prev_viewport_top + height } else { height };
                frontier_spacer_line_count = pad_before_bottom_pinned_component(&mut new_lines, minimum_line_count, suffix_len.max(0) as usize).0;
            }
        }
        if !self.overlays.is_empty() {
            new_lines = self.composite_overlays(new_lines, width, height);
        }
        let cursor_pos = self.extract_cursor_position(&mut new_lines, height);
        self.apply_mouse_selection(&mut new_lines);
        let raw_lines = new_lines.clone();
        self.normalize_lines_for_emit(&mut new_lines, width);

        self.last_cursor_position = cursor_pos;
        let previous_logical_frame = std::mem::replace(&mut self.latest_rendered_lines, new_lines.clone());
        // 원본 `#latestRendered*` 기하: 수동 뷰포트와 라이브 복귀의 프런티어 복원이 쓰는 이 프레임의 치수다.
        self.latest_rendered_transcript_line_count = source_transcript_line_count;
        self.latest_rendered_suffix_line_count = next_suffix_line_count;
        self.latest_rendered_frontier_spacer_line_count = frontier_spacer_line_count;
        let previous_rendered_length = previous_logical_frame.len();
        let natural_viewport_top = new_lines.len().saturating_sub(height);
        let prior_logical_line_count = self.previous_lines.len().max(self.max_lines_rendered);
        if self.transcript_identity_reset_pending {
            self.transcript_identity_reset_pending = false;
        } else if new_lines.len() < prior_logical_line_count && (natural_viewport_top < prev_viewport_top || self.manual_viewport_top.is_some()) {
            self.scrollback_resume_viewport_top = Some(self.scrollback_resume_viewport_top.unwrap_or(0).max(self.native_scrollback_viewport_top));
        }
        let frame = Frame { new_lines, raw_lines, cursor_pos, width, height };

        if self.manual_viewport_top.is_some() {
            // 수동 뷰포트(원본 `#doRender`의 `#manualViewportTop` 분기): 대화 위치를 잡은 채 새 프레임으로 다시 그린다.
            // 잡은 의미 앵커가 있으면 해법이 정한 맨 윗줄, 없으면 수치 소유의 맨 윗줄이다(원본 `resolvedAnchorTop ?? #manualViewportTop`).
            let committed_top = self.manual_viewport_top.unwrap_or(0);
            let resolved_anchor_top = self.viewport_anchor_frame.as_ref().and_then(|f| self.resolve_manual_anchor(f));
            if self.manual_viewport_anchor.is_some() && resolved_anchor_top.is_none() {
                // 원본: 잡은 앵커가 새 프레임에 없으면(제거·접힘) 수치 소유로 몰래 바꾸지 않고
                // 마지막으로 풀렸던 프레임을 그대로 그려 얼린다. 앵커가 돌아오거나 키 입력(라이브 복귀)이 푼다.
                let retained = self.previous_lines.clone();
                let (w, h) = (width as i64, height as i64);
                // 얼린 프레임은 마지막으로 그린 기하로 그린다(원본은 geometry를 넘기지 않아 확정값 `#manualTranscriptLineCount` 등을 쓴다).
                let geometry = ManualGeometry {
                    transcript_line_count: self.manual_transcript_line_count,
                    suffix_line_count: self.manual_suffix_line_count,
                    frontier_spacer_line_count: self.manual_frontier_spacer_line_count,
                };
                self.repaint_viewport_from_lines(&retained, width, height, committed_top, None, false, Some(geometry), move |s| {
                    s.previous_width = w;
                    s.previous_height = h;
                });
                return;
            }
            let next_top = resolved_anchor_top.unwrap_or(committed_top);
            if !self.mouse_selection_active()
                && self.previous_width == width as i64
                && self.previous_height == height as i64
                && next_top == committed_top
                && self.manual_output_notice == self.painted_manual_output_notice
                && self.previous_lines == frame.new_lines
            {
                self.commit_frame_geometry();
                return;
            }
            self.manual_viewport_top = Some(next_top);
            let (nl, w, h) = (frame.new_lines.clone(), width as i64, height as i64);
            let geometry = ManualGeometry {
                transcript_line_count: source_transcript_line_count,
                suffix_line_count: next_suffix_line_count,
                frontier_spacer_line_count,
            };
            self.repaint_viewport_from_lines(&frame.new_lines, width, height, next_top, None, false, Some(geometry), move |s| {
                s.previous_lines = nl;
                s.previous_width = w;
                s.previous_height = h;
            });
            return;
        }
        if transcript_identity_replaced && !initial_render {
            // 원본 `fullRender(true, "transcript identity replaced", true)`.
            self.full_render(&frame, true, true);
            return;
        }
        let distinct = has_distinct_post_contraction_rows(&previous_logical_frame, &frame.new_lines, &self.durable_rendered_lines, &frame.raw_lines, &self.durable_raw_lines);
        let durable_append = frame.new_lines.len() > self.durable_line_count || distinct;
        let logical_append = frame.new_lines.len() > previous_rendered_length;
        let _ = logical_append;

        if width_settle_render_queued && self.width_settle_repair_pending && !initial_render {
            self.width_settle_repair_pending = false;
            self.full_render(&frame, true, true);
            return;
        }
        let use_viewport_repaint_path = self.viewport_repaint_host();
        if width_changed && !self.legacy_multiplexer_full_render() && !initial_render && use_viewport_repaint_path {
            if forced_render_queued {
                self.full_redraw_count += 1;
            }
            self.viewport_repaint(&frame, None, true);
            return;
        }

        if restart_pending && initial_render {
            self.restart_repaint(&frame);
            return;
        }
        if initial_render {
            let should_clear = std::mem::take(&mut self.restart_needs_clear);
            self.full_render(&frame, should_clear, false);
            return;
        }
        if width_changed {
            let reflow_required = self.previous_width > 0 && {
                let limit = (self.previous_width as usize).min(width);
                frame.raw_lines.iter().any(|l| !self.info.is_image_line(l) && visible_width(l) > limit)
            };
            if !reflow_required {
                self.width_settle_repair_pending = false;
                if use_viewport_repaint_path {
                    self.viewport_repaint(&frame, None, false);
                } else {
                    self.full_render(&frame, true, false);
                }
                return;
            }
            if use_viewport_repaint_path {
                self.viewport_repaint(&frame, None, false);
            } else {
                self.full_render(&frame, true, false);
            }
            return;
        }
        if height_changed {
            if use_viewport_repaint_path {
                self.viewport_repaint(&frame, None, false);
            } else {
                self.full_render(&frame, true, false);
            }
            return;
        }
        if self.clear_on_shrink && self.overlays.is_empty() && frame.new_lines.len() < self.previous_lines.len() {
            self.full_render(&frame, true, true);
            return;
        }
        // 기본 설정에서도, 빈 줄을 채우면 뷰포트에 대화 줄이 하나도 남지 않는 축소(큰 라이브 블록이 기록으로 접힘)는 프레임을 다시 그린다.
        if stranded_contraction_replay {
            self.full_render(&frame, true, true);
            return;
        }
        let ctx = DiffCtx { prev_viewport_top, hardware_cursor_row, previous_logical_frame, durable_append, distinct_post_contraction: distinct, use_viewport_repaint_path };
        self.render_diff(&frame, ctx);
    }

    /// 임시 종료 뒤 재시작: 이전에 확정한 내구 줄 뒤만 이어 붙이고 뷰포트를 다시 그린다.
    fn restart_repaint(&mut self, f: &Frame) {
        let proven = f.width as i64 == self.restart_durable_width
            && f.raw_lines.len() >= self.restart_durable_line_count
            && f.raw_lines.iter().take(self.restart_durable_line_count).enumerate().all(|(i, l)| self.restart_durable_raw_lines.get(i).and_then(Option::as_ref) == Some(l));
        if proven && f.raw_lines.len() > self.restart_durable_line_count {
            let append = self.frame_synchronized_output(&f.new_lines[self.restart_durable_line_count..].join("\r\n"));
            if !self.write_terminal(&append) {
                return;
            }
            self.durable_line_count = f.new_lines.len();
            self.durable_rendered_lines = f.new_lines.iter().cloned().map(Some).collect();
            self.durable_raw_lines = f.raw_lines.iter().cloned().map(Some).collect();
            self.restart_durable_line_count = f.new_lines.len();
            self.restart_durable_rendered_lines = self.durable_rendered_lines.clone();
            self.restart_durable_raw_lines = self.durable_raw_lines.clone();
            self.restart_durable_width = f.width as i64;
        }
        if self.viewport_repaint(f, None, false) {
            if proven {
                self.durable_line_count = f.new_lines.len();
                self.durable_rendered_lines = f.new_lines.iter().cloned().map(Some).collect();
                self.durable_raw_lines = f.raw_lines.iter().cloned().map(Some).collect();
            } else {
                self.durable_line_count = self.restart_durable_line_count;
                self.durable_rendered_lines = self.restart_durable_rendered_lines.clone();
                self.durable_raw_lines = self.restart_durable_raw_lines.clone();
            }
            self.restart_durable_line_count = 0;
            self.restart_durable_rendered_lines.clear();
            self.restart_durable_raw_lines.clear();
            self.restart_durable_width = 0;
            self.restart_viewport_repaint_pending = false;
        }
    }
}

// ---- 차등 렌더 ----
impl Tui {
    fn record_durable_lines(&mut self, lines: &[String], raw: &[String], start: usize, end: usize) {
        let retained = self.durable_rendered_lines.len().max(self.durable_line_count);
        if self.durable_rendered_lines.len() < retained {
            self.durable_rendered_lines.resize(retained, None);
        }
        if self.durable_raw_lines.len() < retained {
            self.durable_raw_lines.resize(retained, None);
        }
        let mut i = start;
        while i <= end && i < lines.len() {
            if self.durable_rendered_lines.len() <= i {
                self.durable_rendered_lines.resize(i + 1, None);
            }
            if self.durable_raw_lines.len() <= i {
                self.durable_raw_lines.resize(i + 1, None);
            }
            self.durable_rendered_lines[i] = Some(lines[i].clone());
            self.durable_raw_lines[i] = Some(raw.get(i).unwrap_or(&lines[i]).clone());
            i += 1;
        }
    }

    /// 변경된 줄만 쓰는 렌더(원본 `#doRender`의 `firstChanged` 이후 부분).
    fn render_diff(&mut self, f: &Frame, ctx: DiffCtx) {
        let (width, height) = (f.width, f.height);
        let new_lines = &f.new_lines;
        let mut prev_viewport_top = ctx.prev_viewport_top as i64;
        let mut viewport_top = self.max_lines_rendered.saturating_sub(height) as i64;
        let mut hardware_cursor_row = ctx.hardware_cursor_row as i64;
        let prev_len = self.previous_lines.len();
        let max_lines = new_lines.len().max(prev_len);
        let mut first_changed: i64 = -1;
        let mut last_changed: i64 = -1;
        for i in 0..max_lines {
            let old = self.previous_lines.get(i).map_or("", String::as_str);
            let new = new_lines.get(i).map_or("", String::as_str);
            if old != new {
                if first_changed == -1 {
                    first_changed = i as i64;
                }
                last_changed = i as i64;
            }
        }
        let prev_logical_len = ctx.previous_logical_frame.len();
        if new_lines.len() > prev_len && new_lines.len() <= self.durable_line_count && !ctx.distinct_post_contraction {
            self.viewport_repaint(f, None, true);
            return;
        }
        let appended = new_lines.len() > prev_len || ctx.durable_append;
        if appended {
            if first_changed == -1 || (ctx.durable_append && first_changed == prev_logical_len as i64) {
                first_changed = if ctx.durable_append && !ctx.distinct_post_contraction { self.durable_line_count.max(prev_logical_len) } else { prev_logical_len } as i64;
            }
            last_changed = new_lines.len() as i64 - 1;
        }
        let mut append_start = appended
            && first_changed > 0
            && (first_changed == prev_len as i64 || first_changed == prev_logical_len as i64 || first_changed == self.durable_line_count as i64);

        if first_changed == -1 {
            self.viewport_top_row = self.max_lines_rendered.saturating_sub(height);
            self.write_cursor_position(f.cursor_pos, new_lines.len());
            return;
        }
        let next_live_viewport_top = new_lines.len().saturating_sub(height) as i64;
        if new_lines.len() < prev_len && next_live_viewport_top != prev_viewport_top {
            self.viewport_repaint(f, None, false);
            return;
        }
        if ctx.distinct_post_contraction {
            self.scrollback_resume_viewport_top = None;
        }
        if appended && next_live_viewport_top > prev_viewport_top && !ctx.distinct_post_contraction && let Some(resume) = self.scrollback_resume_viewport_top {
            let resume = resume as i64;
            if next_live_viewport_top <= resume {
                self.viewport_repaint(f, None, false);
                return;
            }
            let (saved_prev, saved_w, saved_h) = (self.previous_lines.clone(), self.previous_width, self.previous_height);
            if !self.viewport_repaint(f, Some(resume as usize), false) {
                return;
            }
            self.previous_lines = saved_prev;
            self.previous_width = saved_w;
            self.previous_height = saved_h;
            prev_viewport_top = resume;
            viewport_top = resume;
            hardware_cursor_row = self.hardware_cursor_row as i64;
            first_changed = resume;
            append_start = false;
            self.scrollback_resume_viewport_top = None;
        }
        let compute_line_diff = |target_row: i64, vt: i64, pvt: i64, hcr: i64| (target_row - vt) - (hcr - pvt);

        // 내용이 줄어 변경 시작이 새 줄 수 이상: 남는 줄만 지운다.
        if first_changed >= new_lines.len() as i64 {
            if prev_len > new_lines.len() {
                let mut buffer = String::new();
                let target_row = new_lines.len().saturating_sub(1) as i64;
                let line_diff = compute_line_diff(target_row, viewport_top, prev_viewport_top, hardware_cursor_row);
                if line_diff > 0 {
                    buffer.push_str(&format!("\x1b[{line_diff}B"));
                } else if line_diff < 0 {
                    buffer.push_str(&format!("\x1b[{}A", -line_diff));
                }
                buffer.push('\r');
                let extra_lines = prev_len - new_lines.len();
                if extra_lines > height {
                    self.viewport_repaint(f, None, false);
                    return;
                }
                let clear_start_offset = usize::from(!new_lines.is_empty() && extra_lines > 0);
                if clear_start_offset > 0 {
                    buffer.push_str(&format!("\x1b[{clear_start_offset}B"));
                }
                for i in 0..extra_lines {
                    buffer.push('\r');
                    buffer.push_str(&" ".repeat(width));
                    if i < extra_lines - 1 {
                        buffer.push_str("\x1b[1B");
                    }
                }
                let move_up = extra_lines - 1 + clear_start_offset;
                if move_up > 0 {
                    buffer.push_str(&format!("\x1b[{move_up}A"));
                }
                let (seq, to_row) = self.cursor_control_sequence(f.cursor_pos, new_lines.len(), target_row as usize);
                buffer.push_str(&seq);
                let buffer = self.frame_synchronized_output(&buffer);
                let nl = new_lines.clone();
                let total = nl.len();
                let wrote = self.write_render_buffer(&buffer, f.cursor_pos, total, |s| {
                    s.cursor_row = target_row as usize;
                    s.hardware_cursor_row = to_row;
                    s.previous_lines = nl;
                    s.previous_width = width as i64;
                    s.previous_height = height as i64;
                    s.max_lines_rendered = total;
                    s.viewport_top_row = total.saturating_sub(height);
                    s.commit_frame_geometry();
                    s.painted_manual_output_notice = false;
                });
                if !wrote {
                    return;
                }
                self.latest_raw = f.raw_lines.clone();
            }
            self.latest_raw = f.raw_lines.clone();
            self.durable_line_count = self.durable_line_count.max(new_lines.len());
            self.previous_width = width as i64;
            self.previous_height = height as i64;
            self.max_lines_rendered = new_lines.len();
            self.viewport_top_row = new_lines.len().saturating_sub(height);
            return;
        }

        if first_changed < prev_viewport_top && appended {
            let shift = new_lines.len() as i64 - prev_len as i64;
            let visible_rows = prev_len as i64 - prev_viewport_top;
            if shift > 0 && prev_viewport_top > 0 && visible_rows > 1 {
                let upper = shift.min(prev_viewport_top).min(visible_rows - 1);
                for offset in 1..=upper {
                    let mut recommitted = 0;
                    for j in 0..offset {
                        if self.previous_lines.get((prev_viewport_top - offset + j) as usize) == new_lines.get((prev_viewport_top + j) as usize) {
                            recommitted += 1;
                        }
                    }
                    if recommitted < offset {
                        continue;
                    }
                    let mut displaced = 0;
                    for i in prev_viewport_top as usize..prev_len {
                        if self.previous_lines.get(i) == new_lines.get(i + offset as usize) {
                            displaced += 1;
                        }
                    }
                    if displaced < visible_rows - offset {
                        continue;
                    }
                    if ctx.use_viewport_repaint_path {
                        self.viewport_repaint(f, None, false);
                    } else {
                        self.full_render(f, true, false);
                    }
                    return;
                }
            }
            let mut suffix_start: i64 = -1;
            for i in (prev_viewport_top.max(0) as usize)..max_lines {
                let old = self.previous_lines.get(i).map_or("", String::as_str);
                let new = new_lines.get(i).map_or("", String::as_str);
                if old != new {
                    suffix_start = i as i64;
                    break;
                }
            }
            if suffix_start >= 0 {
                first_changed = suffix_start;
                append_start = first_changed > 0 && (first_changed == prev_logical_len as i64 || first_changed == self.durable_line_count as i64);
            }
        }
        if first_changed < prev_viewport_top && new_lines.len() == prev_logical_len && new_lines.len() > self.durable_line_count {
            self.viewport_repaint(f, None, false);
            return;
        }
        if first_changed < prev_viewport_top && !ctx.durable_append {
            if ctx.use_viewport_repaint_path {
                self.viewport_repaint(f, None, false);
            } else {
                self.full_render(f, true, false);
            }
            return;
        }
        self.write_changed_lines(f, first_changed, last_changed, append_start, prev_viewport_top, viewport_top, hardware_cursor_row);
    }

    /// `first_changed..=render_end` 줄만 쓴다. 스크롤이 필요하면 아래로 `\r\n`을 보낸다.
    #[allow(clippy::too_many_arguments)] // 원본 차등 렌더 쓰기 단계의 상태를 그대로 받는다.
    fn write_changed_lines(
        &mut self,
        f: &Frame,
        first_changed: i64,
        last_changed: i64,
        append_start: bool,
        mut prev_viewport_top: i64,
        mut viewport_top: i64,
        mut hardware_cursor_row: i64,
    ) {
        let (width, height) = (f.width, f.height);
        let new_lines = &f.new_lines;
        let render_end = last_changed.min(new_lines.len() as i64 - 1);
        let mut buffer = String::new();
        let prev_viewport_bottom = prev_viewport_top + height as i64 - 1;
        let move_target_row = if append_start { first_changed - 1 } else { first_changed };
        if move_target_row > prev_viewport_bottom {
            let current_screen_row = (hardware_cursor_row - prev_viewport_top).clamp(0, height as i64 - 1);
            let move_to_bottom = height as i64 - 1 - current_screen_row;
            if move_to_bottom > 0 {
                buffer.push_str(&format!("\x1b[{move_to_bottom}B"));
            }
            let scroll = move_target_row - prev_viewport_bottom;
            buffer.push_str(&"\r\n".repeat(scroll as usize));
            prev_viewport_top += scroll;
            viewport_top += scroll;
            hardware_cursor_row = move_target_row;
        }
        let line_diff = (move_target_row - viewport_top) - (hardware_cursor_row - prev_viewport_top);
        if line_diff > 0 {
            buffer.push_str(&format!("\x1b[{line_diff}B"));
        } else if line_diff < 0 {
            buffer.push_str(&format!("\x1b[{}A", -line_diff));
        }
        buffer.push_str(if append_start { "\r\n" } else { "\r" });
        for i in first_changed..=render_end {
            if i > first_changed {
                buffer.push_str("\r\n");
            }
            buffer.push_str("\x1b[2K");
            let line = &new_lines[i as usize];
            let is_image = self.info.is_image_line(line);
            let line_width = if is_image { 0 } else { self.visible_width_for_guard(line) };
            let mut truncated = line.clone();
            if !is_image && line_width > width {
                truncated = truncate_to_width(line, width, Ellipsis::Omit, false);
                truncated.push_str(if truncated.contains("\x1b]8;") { LINE_TERMINATOR } else { SEGMENT_RESET });
            }
            buffer.push_str(&self.pad_line_to_width(&truncated, width));
        }
        let mut final_cursor_row = render_end;
        let prev_len = self.previous_lines.len();
        if prev_len > new_lines.len() {
            if render_end < new_lines.len() as i64 - 1 {
                let move_down = new_lines.len() as i64 - 1 - render_end;
                buffer.push_str(&format!("\x1b[{move_down}B"));
                final_cursor_row = new_lines.len() as i64 - 1;
            }
            let extra = prev_len - new_lines.len();
            for _ in new_lines.len()..prev_len {
                buffer.push_str("\r\n");
                buffer.push_str(&" ".repeat(width));
            }
            buffer.push_str(&format!("\x1b[{extra}A"));
        }
        let (seq, to_row) = self.cursor_control_sequence(f.cursor_pos, new_lines.len(), final_cursor_row.max(0) as usize);
        buffer.push_str(&seq);
        let buffer = self.frame_synchronized_output(&buffer);
        let nl = new_lines.clone();
        let total = nl.len();
        let wrote = self.write_render_buffer(&buffer, f.cursor_pos, total, |s| {
            s.hardware_cursor_row = to_row;
            s.cursor_row = total.saturating_sub(1);
            s.max_lines_rendered = total;
            s.viewport_top_row = total.saturating_sub(height);
            s.native_scrollback_viewport_top = s.native_scrollback_viewport_top.max(s.viewport_top_row);
            s.previous_lines = nl;
            s.previous_width = width as i64;
            s.previous_height = height as i64;
            s.commit_frame_geometry();
            s.painted_manual_output_notice = false;
        });
        if !wrote {
            return;
        }
        self.latest_raw = f.raw_lines.clone();
        self.durable_line_count = self.durable_line_count.max(new_lines.len());
        self.record_durable_lines(&f.new_lines, &f.raw_lines, first_changed.max(0) as usize, render_end.max(0) as usize);
        self.transcript_identity_replaced = false;
    }
}

#[cfg(test)]
mod input_fast_path_tests {
    use super::*;

    #[test]
    fn cell_size_and_device_reports_detected_only_on_esc() {
        assert!(is_cell_size_response("\x1b[6;16;8t"));
        assert!(is_cell_size_response("\x1b[6;0;8t"));
        assert!(!is_cell_size_response("\x1b[6;;8t"));
        assert!(!is_cell_size_response("6;16;8t"));
        assert!(!is_cell_size_response("a"));

        assert!(is_device_report("\x1b[?1;2c"));
        assert!(is_device_report("\x1b[?6;0;16;8S"));
        assert!(!is_device_report("\x1b[A"));
        assert!(!is_device_report("hello"));
    }
}

//! 터미널 추상(원본 `packages/tui/src/terminal.ts`).
//! `Terminal` 트레이트는 출력 쪽 계약이고, 입력(키·붙여넣기·크기 변화)은 `ProcessTerminal::poll`이
//! 이벤트 목록으로 돌려준다(원본은 콜백). 탐침 응답 걸러내기는 `probe_filter`가 맡는다.
//! `VirtualTerminal`은 화면을 흉내 내지 않고 쓴 바이트만 기록하는 시험용 터미널이다.

use std::cell::RefCell;
use std::rc::Rc;

pub use crate::probe_filter::TerminalAppearance;

const TERMINAL_PROGRESS_KEEPALIVE_MS: u64 = 1000;
pub const TERMINAL_PROGRESS_ACTIVE_SEQUENCE: &str = "\x1b]9;4;3\x07";
pub const TERMINAL_PROGRESS_CLEAR_SEQUENCE: &str = "\x1b]9;4;0;\x07";

/// 입력 쪽에서 올라오는 이벤트.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TermEvent {
    /// 단일 입력 시퀀스(붙여넣기는 `\x1b[200~..\x1b[201~`로 감싸 전달).
    Input(String),
    /// 터미널 크기 변화(SIGWINCH).
    Resize,
    /// 터미널 밝기 변화(OSC 11 판정).
    Appearance(TerminalAppearance),
}

/// TUI가 쓰는 터미널 계약.
pub trait Terminal {
    fn start(&mut self);
    fn stop(&mut self);
    /// 마우스 보고(SGR) 켜고 끔. 실제 터미널이 아니면 무시해도 된다.
    fn set_mouse_enabled(&mut self, _enabled: bool) {}
    fn write(&mut self, data: &str);
    /// 출력이 아직 쓸 수 있는가.
    fn available(&mut self) -> bool;
    /// 실제 프로세스 표준 입출력 터미널이면 `Some(true)`, 가상이면 `Some(false)`, 모르면 `None`.
    fn is_process_terminal(&self) -> Option<bool> {
        None
    }
    fn columns(&self) -> usize;
    fn rows(&self) -> usize;
    fn kitty_protocol_active(&self) -> bool;
    /// 커서를 위(음수)·아래(양수)로 N줄 옮긴다.
    fn move_by(&mut self, lines: i32);
    fn hide_cursor(&mut self);
    fn show_cursor(&mut self);
    fn clear_line(&mut self);
    fn clear_from_cursor(&mut self);
    fn clear_screen(&mut self);
    fn set_title(&mut self, title: &str);
    fn set_progress(&mut self, active: bool);
    fn appearance(&self) -> Option<TerminalAppearance>;
}

/// 출력 시퀀스(원본 `ProcessTerminal`의 각 메서드가 쓰는 바이트).
pub fn move_by_sequence(lines: i32) -> Option<String> {
    match lines {
        l if l > 0 => Some(format!("\x1b[{l}B")),
        l if l < 0 => Some(format!("\x1b[{}A", -l)),
        _ => None,
    }
}

pub const HIDE_CURSOR: &str = "\x1b[?25l";
pub const SHOW_CURSOR: &str = "\x1b[?25h";
pub const CLEAR_LINE: &str = "\x1b[K";
pub const CLEAR_FROM_CURSOR: &str = "\x1b[J";
pub const CLEAR_SCREEN: &str = "\x1b[H\x1b[0J";

pub fn title_sequence(title: &str) -> String {
    format!("\x1b]0;{title}\x07")
}

/// 터미널 크기: 살아 있는 창 크기 → 스트림 값 → 환경 변수 → 기본값.
pub fn resolve_dimension(live: Option<usize>, env_value: Option<&str>, default: usize) -> usize {
    if let Some(v) = live.filter(|v| *v > 0) {
        return v;
    }
    env_value.and_then(|v| v.trim().parse::<f64>().ok()).filter(|v| v.is_finite() && *v >= 1.0).map_or(default, |v| v as usize)
}

/// 시험용 터미널이 공유하는 상태.
#[derive(Default)]
pub struct VirtualState {
    pub columns: usize,
    pub rows: usize,
    /// `write`로 받은 바이트(순서대로 한 항목씩).
    pub writes: Vec<String>,
    pub started: bool,
    pub kitty: bool,
    pub dead: bool,
    pub title: String,
    pub progress: bool,
}

/// 쓴 바이트만 기록하는 가상 터미널. `handle()`로 복제한 핸들은 TUI가 소유한 뒤에도 기록을 읽을 수 있다.
#[derive(Clone)]
pub struct VirtualTerminal {
    state: Rc<RefCell<VirtualState>>,
}

impl VirtualTerminal {
    pub fn new(columns: usize, rows: usize) -> Self {
        Self { state: Rc::new(RefCell::new(VirtualState { columns, rows, kitty: true, ..Default::default() })) }
    }
    pub fn handle(&self) -> Rc<RefCell<VirtualState>> {
        Rc::clone(&self.state)
    }
    pub fn resize(&self, columns: usize, rows: usize) {
        let mut s = self.state.borrow_mut();
        s.columns = columns;
        s.rows = rows;
    }
    /// 지금까지 쓴 모든 바이트를 이어 붙인 것.
    pub fn output(&self) -> String {
        self.state.borrow().writes.concat()
    }
    /// 기록을 비우고 비우기 전 내용을 돌려준다.
    pub fn take_output(&self) -> String {
        std::mem::take(&mut self.state.borrow_mut().writes).concat()
    }
}

impl Terminal for VirtualTerminal {
    fn start(&mut self) {
        self.state.borrow_mut().started = true;
        // 원본 시험용 가상 터미널도 시작할 때 붙여넣기 묶음을 켠다.
        self.write("\x1b[?2004h");
    }
    fn stop(&mut self) {
        self.write("\x1b[?2004l");
        self.state.borrow_mut().started = false;
    }
    fn write(&mut self, data: &str) {
        self.state.borrow_mut().writes.push(data.to_string());
    }
    fn available(&mut self) -> bool {
        !self.state.borrow().dead
    }
    fn is_process_terminal(&self) -> Option<bool> {
        Some(false)
    }
    fn columns(&self) -> usize {
        self.state.borrow().columns
    }
    fn rows(&self) -> usize {
        self.state.borrow().rows
    }
    fn kitty_protocol_active(&self) -> bool {
        self.state.borrow().kitty
    }
    fn move_by(&mut self, lines: i32) {
        if let Some(s) = move_by_sequence(lines) {
            self.write(&s);
        }
    }
    fn hide_cursor(&mut self) {
        self.write(HIDE_CURSOR);
    }
    fn show_cursor(&mut self) {
        self.write(SHOW_CURSOR);
    }
    fn clear_line(&mut self) {
        self.write(CLEAR_LINE);
    }
    fn clear_from_cursor(&mut self) {
        self.write(CLEAR_FROM_CURSOR);
    }
    fn clear_screen(&mut self) {
        self.write(CLEAR_SCREEN);
    }
    fn set_title(&mut self, title: &str) {
        self.state.borrow_mut().title = title.to_string();
        self.write(&title_sequence(title));
    }
    fn set_progress(&mut self, active: bool) {
        self.state.borrow_mut().progress = active;
        self.write(if active { TERMINAL_PROGRESS_ACTIVE_SEQUENCE } else { TERMINAL_PROGRESS_CLEAR_SEQUENCE });
    }
    fn appearance(&self) -> Option<TerminalAppearance> {
        None
    }
}

pub const PROGRESS_KEEPALIVE_MS: u64 = TERMINAL_PROGRESS_KEEPALIVE_MS;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 이동과_지우기_시퀀스() {
        assert_eq!(move_by_sequence(3).as_deref(), Some("\x1b[3B"));
        assert_eq!(move_by_sequence(-2).as_deref(), Some("\x1b[2A"));
        assert_eq!(move_by_sequence(0), None);
        let mut t = VirtualTerminal::new(80, 24);
        t.hide_cursor();
        t.clear_screen();
        t.set_title("제목");
        t.set_progress(true);
        assert_eq!(t.output(), "\x1b[?25l\x1b[H\x1b[0J\x1b]0;제목\x07\x1b]9;4;3\x07");
    }

    #[test]
    fn 크기_결정_순서() {
        assert_eq!(resolve_dimension(Some(120), Some("90"), 80), 120);
        assert_eq!(resolve_dimension(None, Some("90"), 80), 90);
        assert_eq!(resolve_dimension(None, Some("abc"), 80), 80);
        assert_eq!(resolve_dimension(Some(0), None, 24), 24);
    }
}

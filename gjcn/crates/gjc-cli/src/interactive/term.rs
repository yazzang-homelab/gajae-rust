//! 터미널 공유 래퍼. `Tui`가 터미널을 소유하는 동안에도 메인 루프가 입력을 읽어야 해서(`ProcessTerminal::poll`),
//! 같은 `ProcessTerminal`을 `Rc<RefCell<_>>`로 나눠 쓴다. 원본은 `process.stdin`의 이벤트가 `Tui`로 흘러 이런 공유가 필요 없다.

use std::cell::RefCell;
use std::rc::Rc;

use gjc_tui::process_terminal::ProcessTerminal;
use gjc_tui::terminal::{TermEvent, Terminal};
use gjc_tui::probe_filter::TerminalAppearance;

#[derive(Clone)]
pub struct SharedTerminal(pub Rc<RefCell<ProcessTerminal>>);

impl SharedTerminal {
    pub fn new() -> Self {
        Self(Rc::new(RefCell::new(ProcessTerminal::new())))
    }

    /// 입력·크기 이벤트를 `timeout_ms`까지 기다려 읽는다.
    pub fn poll(&self, timeout_ms: u64) -> Vec<TermEvent> {
        self.0.borrow_mut().poll(timeout_ms)
    }
}

impl Terminal for SharedTerminal {
    fn start(&mut self) {
        self.0.borrow_mut().start();
    }
    fn stop(&mut self) {
        self.0.borrow_mut().stop();
    }
    fn set_mouse_enabled(&mut self, enabled: bool) {
        self.0.borrow_mut().set_mouse_enabled(enabled);
    }
    fn write(&mut self, data: &str) {
        self.0.borrow_mut().write(data);
    }
    fn available(&mut self) -> bool {
        self.0.borrow_mut().available()
    }
    fn is_process_terminal(&self) -> Option<bool> {
        self.0.borrow().is_process_terminal()
    }
    fn columns(&self) -> usize {
        self.0.borrow().columns()
    }
    fn rows(&self) -> usize {
        self.0.borrow().rows()
    }
    fn kitty_protocol_active(&self) -> bool {
        self.0.borrow().kitty_protocol_active()
    }
    fn move_by(&mut self, lines: i32) {
        self.0.borrow_mut().move_by(lines);
    }
    fn hide_cursor(&mut self) {
        self.0.borrow_mut().hide_cursor();
    }
    fn show_cursor(&mut self) {
        self.0.borrow_mut().show_cursor();
    }
    fn clear_line(&mut self) {
        self.0.borrow_mut().clear_line();
    }
    fn clear_from_cursor(&mut self) {
        self.0.borrow_mut().clear_from_cursor();
    }
    fn clear_screen(&mut self) {
        self.0.borrow_mut().clear_screen();
    }
    fn set_title(&mut self, title: &str) {
        self.0.borrow_mut().set_title(title);
    }
    fn set_progress(&mut self, active: bool) {
        self.0.borrow_mut().set_progress(active);
    }
    fn appearance(&self) -> Option<TerminalAppearance> {
        self.0.borrow().appearance()
    }
}

/// `chalk`가 쓰는 `supports-color`의 색 수준(0~3) 판정. 원본의 `chalk.bold` 등은 수준이 0이면 글을 그대로 돌려준다
/// (예: `CI`가 있고 알려진 CI 서비스가 아니면 0). 표준 출력은 이미 터미널임을 확인한 뒤다.
pub fn supports_color_level() -> u8 {
    let env = |k: &str| std::env::var(k).ok();
    let has = |k: &str| std::env::var_os(k).is_some();
    let force = env("FORCE_COLOR").map(|v| match v.as_str() {
        "true" | "" => 1u8,
        "false" => 0,
        other => other.parse::<i64>().map_or(1, |n| n.clamp(0, 3) as u8),
    });
    if force == Some(0) {
        return 0;
    }
    if has("TF_BUILD") && has("AGENT_NAME") {
        return 1;
    }
    let min = force.unwrap_or(0);
    let term = env("TERM").unwrap_or_default();
    if term == "dumb" {
        return min;
    }
    if has("CI") {
        if has("GITHUB_ACTIONS") || has("GITEA_ACTIONS") {
            return 3;
        }
        if ["TRAVIS", "CIRCLECI", "APPVEYOR", "GITLAB_CI", "BUILDKITE", "DRONE"].iter().any(|k| has(k)) || env("CI_NAME").as_deref() == Some("codeship") {
            return 1;
        }
        return min;
    }
    if has("TEAMCITY_VERSION") {
        return u8::from(env("TEAMCITY_VERSION").is_some_and(|v| v.split('.').next().and_then(|m| m.parse::<u32>().ok()).is_some_and(|m| m >= 9)));
    }
    if env("COLORTERM").as_deref() == Some("truecolor") || ["xterm-kitty", "xterm-ghostty", "wezterm"].contains(&term.as_str()) {
        return 3;
    }
    match env("TERM_PROGRAM").as_deref() {
        Some("iTerm.app") => return if env("TERM_PROGRAM_VERSION").and_then(|v| v.split('.').next().and_then(|m| m.parse::<u32>().ok())).is_some_and(|m| m >= 3) { 3 } else { 2 },
        Some("Apple_Terminal") => return 2,
        _ => {}
    }
    let lower = term.to_lowercase();
    if lower.ends_with("-256") || lower.ends_with("-256color") {
        return 2;
    }
    if ["screen", "xterm", "vt100", "vt220", "rxvt"].iter().any(|p| lower.starts_with(p)) || ["color", "ansi", "cygwin", "linux"].iter().any(|p| lower.contains(p)) {
        return 1;
    }
    if has("COLORTERM") {
        return 1;
    }
    min
}

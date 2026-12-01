//! bash `pty` 도구의 로컬 PTY 오버레이(원본 `tools/bash-interactive.ts`의 `BashInteractiveOverlayComponent`와
//! `ui.custom(..., {overlay: true})` 연결).
//!
//! 실행(프로세스·싱크·결과)은 도구가 소유하고, 이 화면은 관찰자다: 실행 스레드가 먹이는 `vt100` 화면을 읽어
//! 그리고, 키 입력은 PTY로 넘긴다(Esc는 강제 종료, 접기 단추 두 번은 뒤로 넘긴다). 프로세스가 끝나거나
//! 도구가 뒤로 넘기면(`detached`) 앱이 오버레이를 내린다.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;


use gjc_core::sanitize_text;
use gjc_tui::component::{Component, component_ref};
use gjc_tui::key_input::{extract_printable_text, matches_key, parse_key, parse_kitty_sequence};
use gjc_tui::keybindings::with_keybindings;
use gjc_tui::keys::KeyEventType;
use gjc_tui::overlay::{OverlayAnchor, OverlayMargin, OverlayOptions, SizeValue};
use gjc_tui::terminal::Terminal;
use gjc_tui::text::Ellipsis;
use gjc_tui::tui::OverlayId;
use gjc_tui::utils::{padding, replace_tabs, truncate_to_width, visible_width};
use gjc_tools::pty::{BashPtyBridge, PtyRunResult, PtyView};
use gjc_ui::theme_keys::ThemeColor;
use gjc_ui::theme_state::theme;
use gjc_ui::tool_render::render_utils::{ToolUiStatus, format_status_icon};

use super::driver::App;
use super::term::SharedTerminal;

/// 원본 `onFoldKey`의 이중 입력 창: 750ms 안에 접기 단추가 두 번 오면 뒤로 넘긴다.
const FOLD_KEY_WINDOW_MS: u128 = 750;

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Running,
    TimedOut,
    Killed,
    Complete,
}

/// 관찰자 오버레이(원본 `BashInteractiveOverlayComponent`): 상자·헤더(상태 아이콘+명령+배지)·화면 줄·풋터.
struct PtyOverlay {
    view: PtyView,
    term: SharedTerminal,
    /// 마지막으로 PTY에 반영한 크기(열, 줄): 바뀔 때만 `session.resize`를 보낸다.
    last_cols: usize,
    last_rows: usize,
    last_fold_key: Option<Instant>,
}

impl PtyOverlay {
    fn new(view: PtyView, term: SharedTerminal) -> Self {
        Self { view, term, last_cols: 0, last_rows: 0, last_fold_key: None }
    }

    fn outcome(&self) -> Option<PtyRunResult> {
        self.view.end.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    fn state(&self) -> (State, Option<i32>) {
        match self.outcome() {
            None => (State::Running, None),
            Some(r) if r.timed_out => (State::TimedOut, r.exit_code),
            Some(r) if r.cancelled => (State::Killed, r.exit_code),
            Some(r) => (State::Complete, r.exit_code),
        }
    }

    fn state_text(&self, state: State, exit_code: Option<i32>) -> String {
        let t = theme();
        match state {
            State::Running => t.fg(ThemeColor::Warning, "running"),
            State::TimedOut => t.fg(ThemeColor::Warning, "timed out"),
            State::Killed => t.fg(ThemeColor::Warning, "killed"),
            State::Complete => match exit_code {
                Some(0) => t.fg(ThemeColor::Success, "exit 0"),
                None => t.fg(ThemeColor::Warning, "exited"),
                Some(code) => t.fg(ThemeColor::Error, &format!("exit {code}")),
            },
        }
    }
}

impl Component for PtyOverlay {
    fn render(&mut self, width: usize) -> Vec<String> {
        let t = theme();
        let safe_width = width.max(20);
        let inner = safe_width.saturating_sub(2).max(1);
        // 원본 `render`: 오버레이는 터미널의 80%까지, 크롬(상자+헤더+풋터) 4줄을 뺀 나머지가 내용이다.
        let max_overlay_rows = ((self.term.rows() as f64) * 0.8).floor().max(5.0) as usize;
        let content_rows = max_overlay_rows.saturating_sub(4).max(1);
        // 원본 `#readViewport`: 화면·PTY 크기를 오버레이 내용 칸에 맞춘다.
        if inner != self.last_cols || content_rows != self.last_rows {
            self.last_cols = inner;
            self.last_rows = content_rows;
            if let Ok(mut parser) = self.view.screen.lock() {
                parser.screen_mut().set_size(content_rows as u16, inner as u16);
            }
            let _ = self.view.session.resize(inner as u16, content_rows as u16);
        }

        let (state, exit_code) = self.state();
        let icon = match state {
            State::Running => format_status_icon(ToolUiStatus::Running, &t, None),
            State::Complete if exit_code == Some(0) => format_status_icon(ToolUiStatus::Success, &t, None),
            _ => format_status_icon(ToolUiStatus::Warning, &t, None),
        };
        let title = t.fg(ThemeColor::Accent, "Console");
        let badge = format!("{}{}{}", t.fg(ThemeColor::Dim, t.format().bracket_left), self.state_text(state, exit_code), t.fg(ThemeColor::Dim, t.format().bracket_right));
        let prefix = format!("{icon} {title} ");
        let suffix = format!(" {badge}");
        let available = inner.saturating_sub(visible_width(&prefix) + visible_width(&suffix)).max(1);
        let cmd = truncate_to_width(&t.fg(ThemeColor::Muted, &replace_tabs(&self.view.command)), available, Ellipsis::Unicode, false);
        let header = truncate_to_width(&format!("{prefix}{cmd}{suffix}"), inner, Ellipsis::Unicode, false);
        let footer = if state == State::Running {
            truncate_to_width(&format!("{} {} {}", t.fg(ThemeColor::Warning, "esc"), t.fg(ThemeColor::Dim, "force-kill"), t.fg(ThemeColor::Dim, "· input forwarded to PTY")), inner, Ellipsis::Unicode, false)
        } else {
            truncate_to_width(&t.fg(ThemeColor::Dim, "session finished"), inner, Ellipsis::Unicode, false)
        };

        // 내용 줄: 화면의 보이는 행을 그대로(원본 `#readViewport`의 translateToString + sanitize + 절단).
        let mut content: Vec<String> = {
            let parser = self.view.screen.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            parser.screen().rows(0, inner as u16).map(|line| truncate_to_width(&replace_tabs(&sanitize_text(&line)), inner, Ellipsis::Unicode, false)).collect()
        };
        while content.len() < content_rows {
            content.push(padding(inner));
        }
        content.truncate(content_rows);

        let border_h = t.fg(ThemeColor::Border, &t.box_sharp().horizontal.repeat(inner));
        let border_v = t.fg(ThemeColor::Border, t.box_sharp().vertical);
        let box_line = |line: &str| format!("{border_v}{line}{}{border_v}", padding(inner.saturating_sub(visible_width(line))));
        let mut out = Vec::with_capacity(content_rows + 4);
        out.push(format!("{}{}{}", t.fg(ThemeColor::Border, t.box_sharp().top_left), border_h, t.fg(ThemeColor::Border, t.box_sharp().top_right)));
        out.push(box_line(&header));
        out.extend(content.iter().map(|l| box_line(l)));
        out.push(box_line(&footer));
        out.push(format!("{}{}{}", t.fg(ThemeColor::Border, t.box_sharp().bottom_left), border_h, t.fg(ThemeColor::Border, t.box_sharp().bottom_right)));
        out
    }

    fn handle_input(&mut self, data: &str) -> bool {
        let (state, _) = self.state();
        if state == State::Running && with_keybindings(|k| k.matches(data, "app.tool.backgroundFold")) {
            let now = Instant::now();
            let Some(at) = self.last_fold_key.filter(|at| now.duration_since(*at).as_millis() <= FOLD_KEY_WINDOW_MS) else {
                self.last_fold_key = Some(now);
                return true;
            };
            self.last_fold_key = None;
            let _ = at;
            // 원본 `requestForegroundBashBackground`의 접기 단추 경로(`reason: "chord"`).
            return self.view.jobs.as_ref().is_some_and(|hub| hub.fold_foreground("chord").is_ok());
        }
        if state == State::Running && (matches_key(data, "escape") || matches_key(data, "esc")) {
            // 원본 `onDismiss`(기본 `session.kill()`): Esc는 오버레이를 닫지 않고 PTY를 강제로 끝낸다.
            let _ = self.view.session.kill();
            return true;
        }
        if state != State::Running {
            return false;
        }
        let app_cursor = self.view.screen.lock().unwrap_or_else(std::sync::PoisonError::into_inner).screen().application_cursor();
        let normalized = normalize_input_for_pty(data, app_cursor);
        if normalized.is_empty() {
            return false;
        }
        let _ = self.view.session.write(&normalized);
        true
    }
}

/// 원본 `normalizeInputForPty`: 키 입력을 PTY가 아는 바이트 열로 바꾼다.
fn normalize_input_for_pty(data: &str, application_cursor_keys_mode: bool) -> String {
    let kitty = parse_kitty_sequence(data);
    if kitty.is_some_and(|k| k.event_type == Some(KeyEventType::Release)) {
        return String::new();
    }
    if let Some(text) = extract_printable_text(data).filter(|t| !t.is_empty()) {
        return text;
    }
    let Some(kitty) = kitty else { return data.to_string() };
    let Some(key_id) = parse_key(data) else { return data.to_string() };
    let normalized_key = key_id.to_lowercase();
    let arrows = |cursor: &'static str, normal: &'static str| -> &'static str {
        if application_cursor_keys_mode { cursor } else { normal }
    };
    match normalized_key.as_str() {
        "up" => return arrows("\x1bOA", "\x1b[A").to_string(),
        "down" => return arrows("\x1bOB", "\x1b[B").to_string(),
        "right" => return arrows("\x1bOC", "\x1b[C").to_string(),
        "left" => return arrows("\x1bOD", "\x1b[D").to_string(),
        "home" => return arrows("\x1bOH", "\x1b[H").to_string(),
        "end" => return arrows("\x1bOF", "\x1b[F").to_string(),
        "pageup" => return "\x1b[5~".to_string(),
        "pagedown" => return "\x1b[6~".to_string(),
        "insert" => return "\x1b[2~".to_string(),
        "delete" => return "\x1b[3~".to_string(),
        "shift+tab" => return "\x1b[Z".to_string(),
        "enter" => return "\r".to_string(),
        "tab" => return "\t".to_string(),
        "space" => return " ".to_string(),
        "backspace" => return "\x7f".to_string(),
        "escape" => return "\x1b".to_string(),
        _ => {}
    }
    if let Some(letter) = normalized_key.strip_prefix("ctrl+")
        && let Some(letter) = letter.chars().next()
        && letter.is_ascii_lowercase() && letter.len_utf8() == 1
    {
        return char::from_u32(letter as u32 - 96).map_or_else(String::new, |c| c.to_string());
    }
    if let Some(letter) = normalized_key.strip_prefix("alt+")
        && let Some(letter) = letter.chars().next()
        && letter.is_ascii_lowercase() && letter.len_utf8() == 1
    {
        return format!("\x1b{letter}");
    }
    // 다른 kitty 열은 출력 가능 코드포인트가 있으면 그 글자(원본의 ctrl·alt 수식어 적용 포함).
    if (32..127).contains(&kitty.codepoint) {
        let mut ch = char::from_u32(kitty.codepoint as u32).unwrap_or_default();
        if kitty.modifier & 4 != 0 && kitty.codepoint >= 97 && kitty.codepoint <= 122 {
            ch = char::from_u32(kitty.codepoint as u32 - 96).unwrap_or_default();
        }
        return if kitty.modifier & 2 != 0 { format!("\x1b{ch}") } else { ch.to_string() };
    }
    data.to_string()
}

/// 떠 있는 PTY 오버레이의 화면 상태.
pub struct PtyUi {
    bridge: Option<Arc<BashPtyBridge>>,
    active: Option<(OverlayId, PtyView)>,
}

impl PtyUi {
    pub fn new() -> Self {
        Self { bridge: None, active: None }
    }
}

impl App {
    /// 이 실행기의 PTY 다리를 오버레이와 잇는다(`bind_asks`와 같이 실행마다 다시 잇는다).
    /// 다리는 `SessionScope`의 `bash-pty` 확장에도 심겨 있어 도구가 찾는다(원본 `ctx.ui`).
    pub fn bind_pty(&mut self, bridge: &Arc<BashPtyBridge>) {
        bridge.set_local_ui(true);
        self.pty_ui.bridge = Some(bridge.clone());
    }

    /// 매 `pump`: 새 요청의 오버레이를 띄우고, 끝났거나 떼어진 오버레이를 내린다.
    pub(super) fn pump_pty(&mut self) {
        let Some(bridge) = self.pty_ui.bridge.clone() else { return };
        bridge.set_size(self.term.columns(), self.term.rows());
        if let Some(view) = bridge.take_request() {
            let component = component_ref(PtyOverlay::new(view.clone(), self.term.clone()));
            // 원본 `ui.custom(..., {overlay: true})`의 배치: 아래 가운데, 가로 100%, 높이 100%까지, 여백 0.
            let options = OverlayOptions { anchor: Some(OverlayAnchor::BottomCenter), width: Some(SizeValue::Percent(100.0)), max_height: Some(SizeValue::Percent(100.0)), margin: Some(OverlayMargin::all(0.0)), ..Default::default() };
            let id = self.tui.show_overlay(component, Some(options));
            self.pty_ui.active = Some((id, view));
            self.dirty.set(true);
        }
        if let Some((id, view)) = &self.pty_ui.active {
            let done = view.detached.load(Ordering::SeqCst) || view.end.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some();
            if done {
                let id = *id;
                self.pty_ui.active = None;
                self.tui.hide_overlay_by_id(id);
                self.dirty.set(true);
            }
        }
    }
}

//! `/sessions`: 모든 작업 폴더의 저장된 세션을 읽기 전용으로 보여 주는 오버레이(원본 `modes/components/sessions-dashboard.ts`).
//!
//! 세션을 열거나 바꾸지 않는다. 행 데이터(살아 있음 판정·수정 시각 글)는 호출하는 쪽이 만들어 넘긴다.

use gjc_tui::component::Component;
use gjc_tui::key_input::matches_key;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{truncate_to_width, visible_width};

use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;

/// 원본 `SessionLiveness`: 존재 표시 파일(`<세션>.presence.json`)로만 판정한다. 파일 수정 시각은 근거로 쓰지 않는다.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionLiveness {
    Active,
    Stale,
    Unknown,
}

/// 원본 `DashboardSession`.
#[derive(Clone, Debug)]
pub struct DashboardSession {
    pub id: String,
    pub cwd: String,
    pub title: String,
    pub starred: bool,
    /// 원본 `toISOString()`에서 밀리초를 뺀 `YYYY-MM-DD HH:MM:SSZ`, 시각이 없으면 `unknown time`.
    pub modified: String,
    pub message_count: usize,
    pub message_count_is_estimate: bool,
    pub liveness: SessionLiveness,
}

fn fit(line: &str, width: usize) -> String {
    truncate_to_width(line, width, Ellipsis::Unicode, false)
}

/// 원본 `SessionsDashboardComponent`.
pub struct SessionsDashboard {
    sessions: Vec<DashboardSession>,
    scroll_offset: usize,
    on_close: Box<dyn FnMut()>,
    request_render: Box<dyn FnMut()>,
    terminal_rows: Box<dyn Fn() -> usize>,
}

impl SessionsDashboard {
    pub fn new(sessions: Vec<DashboardSession>, on_close: Box<dyn FnMut()>, request_render: Box<dyn FnMut()>, terminal_rows: Box<dyn Fn() -> usize>) -> Self {
        Self { sessions, scroll_offset: 0, on_close, request_render, terminal_rows }
    }

    /// 세션 하나가 두 줄을 쓴다. 제목·설명·빈 줄·조작 줄을 뺀 만큼만 보여 창이 목록 크기로 커지지 않게 한다.
    fn viewport_sessions(&self) -> usize {
        let rows = (self.terminal_rows)();
        let rows = if rows == 0 { 40 } else { rows };
        ((rows.max(8) - 4) / 2).max(1)
    }
}

impl Component for SessionsDashboard {
    fn render(&mut self, width: usize) -> Vec<String> {
        let t = theme();
        let viewport = self.viewport_sessions();
        let max_scroll = self.sessions.len().saturating_sub(viewport);
        self.scroll_offset = self.scroll_offset.min(max_scroll);
        let end = (self.scroll_offset + viewport).min(self.sessions.len());
        let visible = &self.sessions[self.scroll_offset..end];
        let position = if self.sessions.is_empty() { "[0/0]".to_string() } else { format!("[{}-{}/{}]", self.scroll_offset + 1, self.scroll_offset + visible.len(), self.sessions.len()) };
        let mut out = vec![fit(&t.bold("Sessions dashboard"), width), fit(&t.fg(ThemeColor::Dim, "Read-only — use /resume to open a session."), width), String::new()];
        if visible.is_empty() {
            out.push(fit(&t.fg(ThemeColor::Dim, "No persisted sessions found."), width));
        } else {
            for s in visible {
                out.extend(render_row(s, width));
            }
        }
        out.push(fit(&t.fg(ThemeColor::Dim, &format!("{position}  ↑/↓:scroll  PgUp/PgDn:page  Esc:close")), width));
        out
    }

    fn handle_input(&mut self, data: &str) -> bool {
        if matches_key(data, "escape") {
            (self.on_close)();
            return true;
        }
        let viewport = self.viewport_sessions();
        let max_scroll = self.sessions.len().saturating_sub(viewport);
        if matches_key(data, "up") {
            self.scroll_offset = self.scroll_offset.saturating_sub(1);
        } else if matches_key(data, "down") {
            self.scroll_offset = (self.scroll_offset + 1).min(max_scroll);
        } else if matches_key(data, "pageUp") {
            self.scroll_offset = self.scroll_offset.saturating_sub(viewport);
        } else if matches_key(data, "pageDown") {
            self.scroll_offset = (self.scroll_offset + viewport).min(max_scroll);
        } else {
            return true;
        }
        (self.request_render)();
        true
    }

    fn invalidate(&mut self) {}

    fn name(&self) -> &'static str {
        "SessionsDashboardComponent"
    }

    fn is_focusable(&self) -> bool {
        true
    }
}

/// 원본 `collapseWhitespace`(`replaceAll(/\s+/g, " ").trim()`).
fn collapse(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 원본 `SessionDashboardRow.render`: 상태·별·제목·메타데이터 한 줄, 작업 폴더 한 줄.
fn render_row(s: &DashboardSession, width: usize) -> [String; 2] {
    let t = theme();
    let status = match s.liveness {
        SessionLiveness::Active => t.fg(ThemeColor::Success, "active"),
        SessionLiveness::Stale => t.fg(ThemeColor::Warning, "stale"),
        SessionLiveness::Unknown => t.fg(ThemeColor::Dim, "unknown"),
    };
    let title = collapse(&s.title);
    let cwd = collapse(&s.cwd);
    let tilde = if s.message_count_is_estimate { "~" } else { "" };
    let full = format!("· {tilde}{} messages · {}", s.message_count, s.modified);
    let compact = format!("· {tilde}{} msgs", s.message_count);
    let metadata = if width >= 48 {
        full
    } else if width >= 24 {
        compact
    } else {
        String::new()
    };
    let star = if s.starred { t.fg(ThemeColor::Warning, &format!("{} ", t.symbol("icon.star"))) } else { String::new() };
    // 원본은 `metadata.length`(UTF-16 길이)를 뺀다. 메타데이터는 ASCII와 `·`(BMP)뿐이라 글자 수와 같다.
    let meta_len = metadata.chars().count();
    let title_width = width.saturating_sub(2 + visible_width(&star) + meta_len + usize::from(!metadata.is_empty()));
    let meta = if metadata.is_empty() { String::new() } else { format!(" {}", t.fg(ThemeColor::Dim, &metadata)) };
    [fit(&format!(" {status} {star}{}{meta}", truncate_to_width(&title, title_width, Ellipsis::Unicode, false)), width), fit(&format!("   {}", t.fg(ThemeColor::Dim, &cwd)), width)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_core::sanitize::strip_ansi;

    fn row(n: usize) -> DashboardSession {
        DashboardSession { id: format!("s{n}"), cwd: format!("/w/{n}"), title: format!("제목  {n}\n줄"), starred: n == 0, modified: "2026-01-02 03:04:05Z".into(), message_count: n, message_count_is_estimate: n == 2, liveness: SessionLiveness::Unknown }
    }

    fn dash(n: usize, rows: usize) -> SessionsDashboard {
        crate::theme_state::configure("/nonexistent-themes", crate::theme_state::ThemeEnv { get: std::rc::Rc::new(|_| None), is_macos: false });
        crate::theme_state::init_theme(false, None, Some(false), Some("red-claw"), Some("blue-crab"), false);
        SessionsDashboard::new((0..n).map(row).collect(), Box::new(|| {}), Box::new(|| {}), Box::new(move || rows))
    }

    #[test]
    fn viewport_reserves_four_lines_and_scrolls_within_bounds() {
        let mut d = dash(10, 12);
        let lines: Vec<String> = d.render(80).iter().map(|l| strip_ansi(l)).collect();
        assert_eq!(lines.len(), 3 + 4 * 2 + 1);
        assert!(lines.last().unwrap().starts_with("[1-4/10]"));
        for _ in 0..20 {
            d.handle_input("\x1b[6~");
        }
        let last = strip_ansi(d.render(80).last().unwrap());
        assert!(last.starts_with("[7-10/10]"), "{last}");
    }

    #[test]
    fn metadata_shrinks_with_width_and_marks_estimates() {
        let mut d = dash(3, 40);
        let wide: Vec<String> = d.render(80).iter().map(|l| strip_ansi(l)).collect();
        assert!(wide[7].contains("· ~2 messages · 2026-01-02 03:04:05Z"), "{}", wide[7]);
        assert!(wide[3].contains("제목 0 줄"));
        let mid: Vec<String> = d.render(30).iter().map(|l| strip_ansi(l)).collect();
        assert!(mid[7].contains("· ~2 msgs"), "{}", mid[7]);
        let empty: Vec<String> = dash(0, 40).render(80).iter().map(|l| strip_ansi(l)).collect();
        assert_eq!(empty[3], "No persisted sessions found.");
        assert_eq!(empty[4], "[0/0]  ↑/↓:scroll  PgUp/PgDn:page  Esc:close");
    }
}

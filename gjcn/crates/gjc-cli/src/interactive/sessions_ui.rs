//! `/sessions`: 저장된 모든 세션의 읽기 전용 대시보드(원본 `selector-controller.ts`의 `showSessionsDashboard`,
//! `sessions-dashboard.ts`의 `dashboardSessions`·`sessionLivenessFromPresence`).
//!
//! 세션 파일을 다 여는 일이라 다른 스레드에서 모으고, 다 모이면 실행기 쪽 `pump`가 창을 연다.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, TryRecvError};

use gjc_tui::component::ComponentRef;
use gjc_tui::overlay::{OverlayAnchor, OverlayMargin, OverlayOptions, SizeValue};
use gjc_tui::tui::OverlayId;
use gjc_ui::components::sessions_dashboard::{DashboardSession, SessionLiveness, SessionsDashboard};
use serde_json::Value;

use super::driver::App;

const PRESENCE_MAX_BYTES: u64 = 4096;
const PRESENCE_MAX_FUTURE_MS: i64 = 5 * 60 * 1000;

struct Live {
    overlay: OverlayId,
    component: ComponentRef,
}

#[derive(Default)]
pub struct SessionsDashboardState {
    /// 목록을 모으는 중(원본 `#sessionsDashboardOpen`이 켜진 채 `listAll`을 기다리는 동안).
    pending: RefCell<Option<Receiver<Vec<DashboardSession>>>>,
    live: RefCell<Option<Live>>,
    closed: Rc<Cell<bool>>,
}

/// 원본 `readPresenceFile`: 심볼릭 링크를 따르지 않고 열어 보통 파일이며 4KB 이하일 때만 읽는다.
fn read_presence(path: &Path) -> Option<String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > PRESENCE_MAX_BYTES {
        return None;
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 == meta.len()).then(|| String::from_utf8_lossy(&bytes).into_owned())
}

/// 원본 `sessionLivenessFromPresence`: 없거나 깨진 표시 파일은 `unknown`이다. 만료 시각이 5분보다 먼 미래여도 믿지 않는다.
pub fn liveness_from_presence(content: Option<&str>, now_ms: i64) -> SessionLiveness {
    let Some(content) = content else { return SessionLiveness::Unknown };
    if content.len() as u64 > PRESENCE_MAX_BYTES {
        return SessionLiveness::Unknown;
    }
    let Ok(Value::Object(record)) = serde_json::from_str::<Value>(content) else { return SessionLiveness::Unknown };
    let Some(expires) = record.get("expiresAt").and_then(Value::as_str) else { return SessionLiveness::Unknown };
    let Ok(expires) = chrono::DateTime::parse_from_rfc3339(expires) else { return SessionLiveness::Unknown };
    let expires = expires.timestamp_millis();
    if expires > now_ms + PRESENCE_MAX_FUTURE_MS {
        SessionLiveness::Unknown
    } else if expires > now_ms {
        SessionLiveness::Active
    } else {
        SessionLiveness::Stale
    }
}

/// 원본 `toISOString().replace("T", " ").replace(/\.\d{3}Z$/, "Z")`.
fn modified_text(ms: f64) -> String {
    chrono::DateTime::from_timestamp_millis(ms as i64).map_or_else(|| "unknown time".into(), |t| t.format("%Y-%m-%d %H:%M:%SZ").to_string())
}

/// 원본 `dashboardSessions(await SessionManager.listAll())`: 모든 작업 폴더의 세션을 최근 수정순으로, 별 표시한 것을 앞으로.
pub fn dashboard_sessions(paths: &gjc_session::Paths) -> Vec<DashboardSession> {
    let now = chrono::Utc::now().timestamp_millis();
    let infos = gjc_session::session::list_all(paths);
    let rows: Vec<DashboardSession> = infos
        .iter()
        .filter_map(|info| {
            let file = gjc_session::session::SessionFile { path: info.path.clone(), modified: info.modified, size: info.size };
            let (row, count) = super::pickers::read_row_counted(&file)?;
            let presence = read_presence(Path::new(&format!("{}.presence.json", row.path)));
            Some(DashboardSession {
                id: row.id,
                cwd: row.cwd,
                title: row.title.unwrap_or(row.first_message),
                starred: row.starred,
                modified: modified_text(row.modified_ms),
                message_count: count,
                message_count_is_estimate: info.size > 4096,
                liveness: liveness_from_presence(presence.as_deref(), now),
            })
        })
        .collect();
    let (mut starred, rest): (Vec<_>, Vec<_>) = rows.into_iter().partition(|s| s.starred);
    starred.extend(rest);
    starred
}

impl App {
    /// 원본 `showSessionsDashboard`: 이미 열려 있으면 초점만 돌려준다.
    pub(super) fn show_sessions_dashboard(&mut self) {
        let state = &self.shared.sessions_dashboard;
        if let Some(live) = state.live.borrow().as_ref() {
            self.tui.set_focus(Some(live.component.clone()));
            return;
        }
        if state.pending.borrow().is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let paths = self.paths.clone();
        std::thread::spawn(move || {
            let _ = tx.send(dashboard_sessions(&paths));
        });
        *state.pending.borrow_mut() = Some(rx);
    }

    fn open_sessions_dashboard(&mut self, sessions: Vec<DashboardSession>) {
        let closed = self.shared.sessions_dashboard.closed.clone();
        closed.set(false);
        let request = self.shared.request.clone();
        let term = self.term.clone();
        let dashboard = SessionsDashboard::new(sessions, Box::new(move || closed.set(true)), Box::new(move || request()), Box::new(move || gjc_tui::terminal::Terminal::rows(&term)));
        let component: ComponentRef = Rc::new(RefCell::new(dashboard));
        let options = OverlayOptions { anchor: Some(OverlayAnchor::BottomCenter), width: Some(SizeValue::Percent(100.0)), max_height: Some(SizeValue::Percent(100.0)), margin: Some(OverlayMargin::all(0.0)), ..Default::default() };
        let overlay = self.tui.show_overlay(component.clone(), Some(options));
        *self.shared.sessions_dashboard.live.borrow_mut() = Some(Live { overlay, component: component.clone() });
        self.tui.set_focus(Some(component));
        self.tui.request_render(false, "sessions-dashboard");
    }

    /// 목록이 다 모이면 창을 열고, 창이 닫혔으면 치운다.
    pub(super) fn pump_sessions_dashboard(&mut self) {
        let ready = {
            let pending = self.shared.sessions_dashboard.pending.borrow();
            match pending.as_ref().map(Receiver::try_recv) {
                Some(Ok(rows)) => Some(Some(rows)),
                Some(Err(TryRecvError::Disconnected)) => Some(None),
                _ => None,
            }
        };
        if let Some(rows) = ready {
            *self.shared.sessions_dashboard.pending.borrow_mut() = None;
            if let Some(rows) = rows {
                self.open_sessions_dashboard(rows);
            }
        }
        if self.shared.sessions_dashboard.closed.replace(false)
            && let Some(live) = self.shared.sessions_dashboard.live.borrow_mut().take()
        {
            self.tui.hide_overlay_by_id(live.overlay);
            let editor: ComponentRef = self.editor.clone();
            self.tui.set_focus(Some(editor));
            self.tui.request_render(true, "sessions-dashboard");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presence_liveness_matches_the_original_rules() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap().timestamp_millis();
        let at = |s: &str| liveness_from_presence(Some(&format!("{{\"expiresAt\":\"{s}\"}}")), now);
        assert_eq!(at("2026-01-01T00:01:00Z"), SessionLiveness::Active);
        assert_eq!(at("2025-12-31T23:59:00Z"), SessionLiveness::Stale);
        assert_eq!(at("2026-01-01T00:06:00Z"), SessionLiveness::Unknown);
        assert_eq!(at("nope"), SessionLiveness::Unknown);
        assert_eq!(liveness_from_presence(Some("[]"), now), SessionLiveness::Unknown);
        assert_eq!(liveness_from_presence(None, now), SessionLiveness::Unknown);
    }

    #[test]
    fn modified_text_drops_milliseconds() {
        assert_eq!(modified_text(1_767_225_600_123.0), "2026-01-01 00:00:00Z");
    }
}

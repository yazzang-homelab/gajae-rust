//! 세션·트리 선택기를 앱에 붙이는 층(원본 `controllers/selector-controller.ts`의 `showSessionSelector`·`handleResumeSession`·`showTreeSelector`).
//!
//! 선택기 컴포넌트는 `gjc-ui`(`session_selector`·`tree_selector`)에 있고, 여기서는 세션 저장소에서 목록을 읽어 넣고 고른 결과를
//! 실행기(`Runtime`)에 반영한다: 세션 이어받기는 실행기를 새로 짓고 대화를 다시 그리며, 트리 이동은 leaf를 옮기고 이력을 그 가지로 바꾼다.
//!
//! 원본과 다른 점: 이어받기 검사(`inspector`)·AI 요약(recap) 줄은 이 목록에 없다. 활성 세션을 지우면 원본은 새 세션으로
//! 갈아타고 지우지만 여기서는 거절한다.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use gjc_session::Paths;
use gjc_session::claim_set::ClaimRefusalError;
use gjc_session::handover::SessionHandoverOutcome;
use gjc_session::ownership::{SessionHeldError, SessionOwnerClaim, session_owner_holder_marker};
use gjc_session::session::SessionEntry;
use gjc_tui::component::ComponentRef;
use gjc_tui::terminal::Terminal;
use gjc_ui::components::session_held_warning::{
    HeldSessionChoice, HeldSessionWarningOptions, SESSION_HOST_WAITING_MESSAGE,
};
use gjc_ui::components::session_selector::{
    HANDING_OVER_MESSAGE, HandOverHandler, HandoverOutcome, HeldSessionCheck, HeldSessionInfo,
    SessionRow, SessionSelection, SessionSelectorComponent, SessionSelectorEnv,
    SessionSelectorHooks,
};
use gjc_ui::components::tree_selector::{FilterMode, TreeNode, TreeSelectorComponent, TreeSelectorHooks};
use gjc_ui::components::welcome::RecentSession;
use serde_json::Value;

use super::driver::App;
use super::ownership_ui;
use super::selector::{PendingHandover, SelectorEvent};
use crate::runtime::Runtime;

/// Options controlling held-session handling during `/resume` and refusal-triggered recovery.
#[derive(Clone, Debug, Default)]
pub struct ResumeOptions {
    /// Open a forked copy of a held session without claiming or mutating the source file.
    pub fork_held: bool,
    /// Offer "Continue here" broker handover when another host holds the session.
    pub continue_here: bool,
    /// Status message shown if the user cancels the held-session warning dialog.
    pub cancelled_status: Option<String>,
}

/// 목록 한 줄을 만들 때 앞에서 읽는 바이트 수(원본 `SESSION_LIST_PREFIX_BYTES`).
const LIST_PREFIX_BYTES: usize = 4096;

/// 트리 선택기가 남긴 꼬리표 바꿈 기록: (엔트리 id, 새 꼬리표).
type LabelLog = Rc<RefCell<Vec<(String, Option<String>)>>>;

fn text_of(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a.iter().filter(|b| b.get("type").and_then(Value::as_str) == Some("text")).filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join(" "),
        _ => String::new(),
    }
}

/// 원본 `collectSessionFromFile`의 표시용 부분: 앞 4KB의 완결된 줄만 읽어 첫 메시지와 본문 검색 글을 만든다.
fn read_row(info: &gjc_session::session::SessionFile) -> Option<SessionRow> {
    read_row_counted(info).map(|(row, _)| row)
}

/// 원본 `countMessageMarkers`: 앞부분 글에서 `"type"` 값이 `message`인 곳을 센다(잘린 마지막 줄도 센다).
fn count_message_markers(content: &str) -> usize {
    let mut count = 0;
    let mut index = 0;
    while let Some(rel) = content[index..].find("\"type\"") {
        let type_index = index + rel;
        let Some(colon_rel) = content[type_index + 6..].find(':') else { break };
        let colon = type_index + 6 + colon_rel;
        // 원본 `extractStringProperty(content, "type", typeIndex)`: 콜론 뒤 공백을 건너 따옴표 글을 읽는다.
        let rest = content[colon + 1..].trim_start_matches([' ', '\t', '\n', '\r']);
        if let Some(body) = rest.strip_prefix('"') {
            let mut escaped = false;
            let mut end = body.len();
            for (i, c) in body.char_indices() {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    end = i;
                    break;
                }
            }
            if &body[..end] == "message" {
                count += 1;
            }
        }
        index = colon + 1;
    }
    count
}

/// [`read_row`]에 원본 `messageCount`(앞부분에서 푼 message 엔트리 수와 표식 수 중 큰 값)를 곁들인다.
pub(super) fn read_row_counted(info: &gjc_session::session::SessionFile) -> Option<(SessionRow, usize)> {
    use std::io::Read;
    // 파일마다 한 번만 연다: 헤더·앞부분·꼬리 패치(`header_patch`)를 한 핸들로 읽는다.
    let mut file = std::fs::File::open(&info.path).ok()?;
    let mut buf = vec![0u8; LIST_PREFIX_BYTES];
    let n = file.read(&mut buf).ok()?;
    buf.truncate(n);
    let text = String::from_utf8_lossy(&buf);
    let entries: Vec<Value> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    let header = entries.first()?;
    // 올바른 세션 헤더(`type: session`과 문자열 `id`)가 아니면 목록에서 뺀다(`gjc_session::session::list`의 거름과 같다).
    if header.get("type").and_then(Value::as_str) != Some("session") {
        return None;
    }
    let id = header.get("id").and_then(Value::as_str)?.to_string();
    let mut first = String::new();
    let mut all: Vec<String> = Vec::new();
    let mut short_summary: Option<String> = None;
    let mut parsed_messages = 0usize;
    for e in entries.iter().skip(1) {
        if e.get("type").and_then(Value::as_str) == Some("compaction")
            && let Some(s) = e.get("shortSummary").and_then(Value::as_str)
        {
            short_summary = Some(s.to_string());
        }
        if e.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(m) = e.get("message") else { continue };
        parsed_messages += 1;
        let role = m.get("role").and_then(Value::as_str);
        if matches!(role, Some("user" | "assistant")) {
            let t = text_of(m.get("content"));
            if !t.is_empty() {
                if first.is_empty() && role == Some("user") {
                    first = t.clone();
                }
                all.push(t);
            }
        }
    }
    // 원본 `collectSessionFromFile`: 헤더 뒤에 붙은 `header_patch`(제목 생성·별 표시·cwd 이동)가 헤더 값을 덮는다.
    let overlay = gjc_session::session::list_header_overlay_in(&mut file, info.size, header);
    let capable = header.get("starredPatchVersion").and_then(Value::as_u64) == Some(1);
    let starred = overlay.starred.unwrap_or(capable && header.get("starred").and_then(Value::as_bool) == Some(true));
    let modified_ms = info.modified.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_millis() as f64);
    let message_count = parsed_messages.max(count_message_markers(&text));
    let row = SessionRow {
        path: info.path.to_string_lossy().into_owned(),
        id,
        cwd: overlay.cwd.or_else(|| header.get("cwd").and_then(Value::as_str).map(str::to_string)).unwrap_or_default(),
        title: overlay.title.or_else(|| header.get("title").and_then(Value::as_str).map(str::to_string)).or(short_summary),
        first_message: if first.is_empty() { "(no messages)".into() } else { first.clone() },
        all_messages_text: if all.is_empty() { first } else { all.join(" ") },
        modified_ms,
        size: info.size,
        starred,
        recap: None,
    };
    Some((row, message_count))
}

/// 이어받기 선택기가 보여 줄 세션들(최근 수정순).
pub fn session_rows(paths: &Paths, cwd: &Path) -> Vec<SessionRow> {
    let infos = gjc_session::session::list_files(paths, cwd);
    // 파일마다 열어 앞 4KB를 읽고 JSON을 푸는 일이라 수천 개면 한 스레드로 수백 ms가 든다(키 입력이 그동안 멎는다). 순서를 지키며 나눠 읽는다.
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get()).min(8);
    if infos.len() < 64 || workers < 2 {
        return infos.iter().filter_map(read_row).collect();
    }
    let chunk = infos.len().div_ceil(workers);
    std::thread::scope(|scope| {
        let handles: Vec<_> = infos.chunks(chunk).map(|part| scope.spawn(move || part.iter().filter_map(read_row).collect::<Vec<_>>())).collect();
        handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
    })
}

/// 원본 `DEFAULT_WELCOME_RECENT_SESSION_LIMIT`.
const WELCOME_RECENT_LIMIT: usize = 20;

/// 원본 `sanitizeSessionName`: 첫 줄만, 제어 문자를 빼고 다듬는다. 남는 게 없으면 `None`.
fn sanitize_session_name(value: Option<&str>) -> Option<String> {
    let first = value?.split('\n').next().unwrap_or("").trim_end_matches('\r');
    let stripped: String = first.chars().filter(|c| !matches!(*c as u32, 0..=0x1f | 0x7f)).collect();
    let trimmed = stripped.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// 원본 `extractFirstUserPrompt`: 첫 user 메시지의 글(문자열이거나 `text`를 가진 첫 블록). 글이 없는 user 메시지는 건너뛴다.
fn first_user_prompt(entries: &[Value]) -> Option<String> {
    for e in entries {
        if e.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(m) = e.get("message").filter(|m| m.get("role").and_then(Value::as_str) == Some("user")) else { continue };
        match m.get("content") {
            Some(Value::String(s)) => return Some(s.clone()),
            Some(Value::Array(blocks)) => {
                if let Some(t) = blocks.iter().find_map(|b| b.get("text").and_then(Value::as_str)) {
                    return Some(t.to_string());
                }
            }
            _ => {}
        }
    }
    None
}

/// 원본 `formatTimeAgo`.
fn time_ago(modified_ms: f64, now_ms: f64) -> String {
    let diff = now_ms - modified_ms;
    let (mins, hours, days) = ((diff / 60_000.0).floor(), (diff / 3_600_000.0).floor(), (diff / 86_400_000.0).floor());
    if mins < 1.0 {
        "just now".into()
    } else if mins < 60.0 {
        format!("{mins}m ago")
    } else if hours < 24.0 {
        format!("{hours}h ago")
    } else if days < 7.0 {
        format!("{days}d ago")
    } else {
        local_date(modified_ms)
    }
}

/// 원본 `toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" })`(en-US): `05:32 PM`.
fn local_time_hm(ms: f64) -> String {
    let secs = (ms / 1000.0).floor() as libc::time_t;
    // SAFETY: `local_date`와 같다.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        tm
    };
    let hour12 = match tm.tm_hour % 12 { 0 => 12, h => h };
    format!("{hour12:02}:{:02} {}", tm.tm_min, if tm.tm_hour < 12 { "AM" } else { "PM" })
}

/// 원본 `getRecentSessions`(`getSortedSessions`)·`RecentSessionInfo`: 시작 화면에 보일 이 폴더의 최근 세션.
/// 수정 시각 내림차순(같으면 경로 오름차순)으로 앞 4KB를 읽어 올바른 헤더인 것만 20개까지 모은다.
pub fn welcome_recent_sessions(paths: &Paths, cwd: &Path, now_ms: f64) -> Vec<RecentSession> {
    use std::io::Read;
    let mut files = gjc_session::session::list_files_dir(&paths.session_dir(cwd));
    files.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| a.path.cmp(&b.path)));
    let mut out = Vec::new();
    for info in files {
        if out.len() >= WELCOME_RECENT_LIMIT {
            break;
        }
        let Ok(mut file) = std::fs::File::open(&info.path) else { continue };
        let mut buf = vec![0u8; LIST_PREFIX_BYTES];
        let Ok(n) = file.read(&mut buf) else { continue };
        buf.truncate(n);
        let entries: Vec<Value> = String::from_utf8_lossy(&buf).lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        let Some(header) = entries.first() else { continue };
        let version_ok = match header.get("version") {
            None => true,
            Some(v) => v.as_i64().is_some_and(|v| v <= gjc_session::session::CURRENT_SESSION_VERSION as i64),
        };
        if header.get("type").and_then(Value::as_str) != Some("session") || !header.get("id").is_some_and(Value::is_string) || !version_ok {
            continue;
        }
        let overlay = gjc_session::session::list_header_overlay_in(&mut file, info.size, header);
        let title = overlay.title.or_else(|| header.get("title").and_then(Value::as_str).map(str::to_string)).filter(|t| !t.is_empty());
        let first_prompt = if title.is_none() { first_user_prompt(&entries[1..]) } else { None };
        let modified_ms = info.modified.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_millis() as f64);
        let name = sanitize_session_name(title.as_deref()).or_else(|| sanitize_session_name(first_prompt.as_deref())).unwrap_or_else(|| {
            let ts = header.get("timestamp").and_then(Value::as_str).and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()).map(|d| d.timestamp_millis() as f64);
            format!("Untitled · {}", local_time_hm(ts.unwrap_or(modified_ms)))
        });
        out.push(RecentSession { name, time_ago: time_ago(modified_ms, now_ms) });
    }
    out
}

/// 일주일이 지난 날짜 글: 지역 시간대의 `M/D/YYYY`(원본 `toLocaleDateString()`의 en-US).
fn local_date(ms: f64) -> String {
    let secs = (ms / 1000.0).floor() as libc::time_t;
    // SAFETY: `tm`은 0으로 채운 값이고 `localtime_r`은 두 인자를 모두 유효한 포인터로 받는다.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        tm
    };
    format!("{}/{}/{}", tm.tm_mon + 1, tm.tm_mday, tm.tm_year + 1900)
}

fn now_ms() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_millis() as f64)
}

/// 세션 파일과 같은 이름의 아티팩트 폴더(`<이름>.jsonl` → `<이름>/`)까지 지운다(원본 `deleteSessionWithArtifacts`).
fn delete_session_files(path: &str) -> Result<(), String> {
    std::fs::remove_file(path).map_err(|e| e.to_string())?;
    let artifacts = Path::new(path).with_extension("");
    if artifacts.is_dir() {
        std::fs::remove_dir_all(&artifacts).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 세션 파일의 엔트리들을 부모-자식 트리로 묶는다(원본 `getTree`). 라벨은 `label` 엔트리의 마지막 값이다.
/// 부모가 자식보다 앞에 적힌다는 추가 전용 파일의 성질을 써서 재귀 없이 아래에서 위로 쌓는다.
pub fn build_tree(entries: &[SessionEntry]) -> Vec<TreeNode> {
    let index: std::collections::HashMap<&str, usize> = entries.iter().enumerate().map(|(i, e)| (e.id.as_str(), i)).collect();
    let mut labels: std::collections::HashMap<&str, Option<String>> = std::collections::HashMap::new();
    for e in entries {
        if e.kind == "label"
            && let Some(target) = e.field("targetId").and_then(Value::as_str)
        {
            labels.insert(target, e.field("label").and_then(Value::as_str).filter(|l| !l.is_empty()).map(str::to_string));
        }
    }
    let mut kids: Vec<Vec<TreeNode>> = (0..entries.len()).map(|_| Vec::new()).collect();
    let mut roots: Vec<TreeNode> = Vec::new();
    for i in (0..entries.len()).rev() {
        let e = &entries[i];
        let mut children = std::mem::take(&mut kids[i]);
        children.reverse();
        let node = TreeNode { entry: (*e.raw).clone(), children, label: labels.get(e.id.as_str()).cloned().flatten() };
        match e.parent_id.as_deref().and_then(|p| index.get(p)).filter(|&&p| p < i) {
            Some(&p) => kids[p].push(node),
            None => roots.push(node),
        }
    }
    roots.reverse();
    roots
}

impl App {
    /// 원본 `showSessionSelector`.
    /// 세션 목록과 보유 상태는 다른 스레드가 읽고(원본은 `await`로 이벤트 루프를 비운다), 다 읽으면 `pump_selector`가 선택기를 연다.
    pub fn show_session_selector(&mut self, rt: &Runtime) {
        let current = rt.session.as_ref().map(|s| s.file().to_string_lossy().into_owned());
        let (tx, rx) = std::sync::mpsc::channel();
        let (paths, cwd) = (self.paths.clone(), self.cwd.clone());
        let ownership = ownership_ui::terminal_ownership();
        let handle = tokio::runtime::Handle::try_current().ok();
        std::thread::spawn(move || {
            let rows = session_rows(&paths, &cwd);
            let held = handle.and_then(|h| {
                let ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
                h.block_on(ownership_ui::probe_held_map(ownership, &ids))
            });
            let _ = tx.send((rows, held));
        });
        self.sel.pending_sessions = Some(super::selector::PendingSessions { rx, current });
    }

    /// 읽어 온 목록으로 세션 선택기를 연다(원본 `showSessionSelector`의 `showSelector` 이후).
    pub(super) fn open_session_selector(
        &mut self,
        rows: Vec<SessionRow>,
        current: Option<String>,
        held: Option<HashMap<String, SessionHeldError>>,
    ) {
        let ownership = ownership_ui::terminal_ownership();
        let handle = tokio::runtime::Handle::try_current().ok();
        let held_cache: Rc<RefCell<HashMap<String, SessionHeldError>>> =
            Rc::new(RefCell::new(held.clone().unwrap_or_default()));
        let star_current = current.clone();
        let delete_current = current.clone();
        let check_current = current.clone();
        let star_events = self.selector_events();
        let events = self.selector_events();
        let (e_sel, e_cancel, e_exit, e_handover) =
            (events.clone(), events.clone(), events.clone(), events);
        let dirty = self.dirty.clone();
        let exit_flag = Rc::new(Cell::new(false));
        let exit_seen = exit_flag.clone();
        let delete_handle = handle.clone();
        let star_handle = handle.clone();
        let hooks = SessionSelectorHooks {
            on_selection: Some(Box::new(move |selection| match selection {
                SessionSelection::Selected { path, .. } => {
                    e_sel.borrow_mut().push_back(SelectorEvent::Select(format!("resume:{path}")));
                }
                SessionSelection::ForkHeld { path, .. } => {
                    e_sel.borrow_mut().push_back(SelectorEvent::Select(format!("fork:{path}")));
                }
                SessionSelection::Cancelled => {
                    e_sel.borrow_mut().push_back(SelectorEvent::Cancel);
                }
            })),
            on_cancel: Some(Box::new(move || e_cancel.borrow_mut().push_back(SelectorEvent::Cancel))),
            on_exit: Some(Box::new(move || {
                exit_flag.set(true);
                e_exit.borrow_mut().push_back(SelectorEvent::Cancel);
            })),
            on_handover_start: Some(Box::new(move |row, _action| {
                e_handover.borrow_mut().push_back(SelectorEvent::Preview(format!("handover:{}", row.id)));
            })),
            on_delete: Some(Box::new(move |row| {
                if delete_current.as_deref() == Some(row.path.as_str()) {
                    return Err("Failed to delete session: the active session cannot be deleted from the picker".to_string());
                }
                if let Some(h) = &delete_handle {
                    tokio::task::block_in_place(|| {
                        h.block_on(ownership_ui::delete_session_claimed(
                            ownership,
                            Path::new(&row.path),
                            &row.id,
                        ))
                    })?;
                } else {
                    delete_session_files(&row.path).map_err(|e| format!("Failed to delete session: {e}"))?;
                }
                Ok(true)
            })),
            // 원본 `onSetStarred`(`setSessionStarredForPicker`): 열린 세션은 실행기가 쓰고(파일을 다시 쓰면 열린 쓰기 핸들이 낡는다),
            // 다른 세션은 소유권 클레임 아래 파일에 바로 적는다. 목록의 별 표시는 성공했을 때만 바뀐다.
            on_set_starred: Some(Box::new(move |row, starred| {
                if star_current.as_deref() == Some(row.path.as_str()) {
                    star_events.borrow_mut().push_back(SelectorEvent::Preview(format!("star:{starred}")));
                    return Ok(());
                }
                if let Some(h) = &star_handle {
                    tokio::task::block_in_place(|| {
                        h.block_on(ownership_ui::set_session_starred_claimed(
                            ownership,
                            Path::new(&row.path),
                            &row.id,
                            starred,
                        ))
                    })
                } else {
                    gjc_session::session::set_session_starred_on_disk(Path::new(&row.path), &row.id, starred)
                }
            })),
            ..Default::default()
        };
        let env = SessionSelectorEnv { now_ms: Rc::new(now_ms), local_date: Rc::new(local_date) };
        let mut selector = SessionSelectorComponent::new(rows, env, hooks);
        selector.set_on_request_render(Rc::new(move || dirty.set(true)));
        let markers = held.as_ref().map(ownership_ui::held_markers).unwrap_or_default();
        let agent_dir = self.paths.agent_dir().to_path_buf();
        let held_cache_check = held_cache.clone();
        let held_check: Option<HeldSessionCheck> = handle.clone().map(|h| {
            Box::new(move |row: &SessionRow| {
                if check_current.as_deref() == Some(row.path.as_str()) {
                    return Ok(None);
                }
                let Some(err) = ownership_ui::probe_one_held_blocking(&h, ownership, &row.id)? else {
                    held_cache_check.borrow_mut().remove(&row.id);
                    return Ok(None);
                };
                let check = ownership_ui::check_handover_blocking(&h, err, &agent_dir);
                let Some(err) = check.error else {
                    held_cache_check.borrow_mut().remove(&row.id);
                    return Ok(None);
                };
                let marker = session_owner_holder_marker(err.holder.as_ref()).to_string();
                let warning = ownership_ui::ui_held_warning(&err);
                held_cache_check.borrow_mut().insert(row.id.clone(), err);
                Ok(Some(HeldSessionInfo {
                    marker,
                    warning,
                    hand_over: check.target.map(|_| HandOverHandler::Async),
                }))
            }) as HeldSessionCheck
        });
        selector.set_held_sessions(markers, held_check);
        let selector_rc = Rc::new(RefCell::new(selector));
        let component: ComponentRef = selector_rc.clone();
        let gen_cell = Rc::new(Cell::new(0u64));
        let gen_handler = gen_cell.clone();
        let selector_handler = selector_rc;
        let held_cache_handler = held_cache;
        let gen_id = self.open_selector(
            component.clone(),
            component,
            Box::new(move |app, ev| match ev {
                SelectorEvent::Select(tagged) => {
                    app.close_selector();
                    if let Some(path) = tagged.strip_prefix("fork:") {
                        app.cmds.push_back(super::commands::Cmd::Resume {
                            path: path.to_string(),
                            options: ResumeOptions {
                                fork_held: true,
                                continue_here: false,
                                cancelled_status: None,
                            },
                        });
                    } else {
                        let path = tagged.strip_prefix("resume:").unwrap_or(&tagged).to_string();
                        app.cmds.push_back(super::commands::Cmd::Resume {
                            path,
                            options: ResumeOptions {
                                fork_held: false,
                                continue_here: true,
                                cancelled_status: None,
                            },
                        });
                    }
                }
                SelectorEvent::Preview(tag) => {
                    if let Some(starred) = tag.strip_prefix("star:") {
                        app.cmds.push_back(super::commands::Cmd::StarActive(starred == "true"));
                    } else if let Some(session_id) = tag.strip_prefix("handover:") {
                        let err = held_cache_handler.borrow().get(session_id).cloned();
                        let Some(err) = err else {
                            selector_handler.borrow_mut().finish_handover(HandoverOutcome::Failed(
                                "Session holder metadata is no longer available.".into(),
                            ));
                            return;
                        };
                        let (tx, rx) = std::sync::mpsc::channel();
                        let agent_dir = app.paths.agent_dir().to_path_buf();
                        let own = ownership_ui::terminal_ownership();
                        let generation = gen_handler.get();
                        let Ok(handle) = tokio::runtime::Handle::try_current() else {
                            selector_handler.borrow_mut().finish_handover(HandoverOutcome::Failed(
                                "Runtime handle unavailable for session handover.".into(),
                            ));
                            return;
                        };
                        std::thread::spawn(move || {
                            let outcome = handle.block_on(ownership_ui::run_handover(&err, &agent_dir, own));
                            let payload = match outcome {
                                SessionHandoverOutcome::Closed { claim } => {
                                    (HandoverOutcome::Closed, claim)
                                }
                                SessionHandoverOutcome::Refused { message } => {
                                    (HandoverOutcome::Refused(message), None)
                                }
                            };
                            let _ = tx.send(payload);
                        });
                        app.sel.pending_handover = Some(PendingHandover {
                            selector: selector_handler.clone(),
                            rx,
                            generation,
                        });
                    }
                }
                _ => {
                    app.close_selector();
                    // Ctrl+C: 원본 `ctx.shutdown()`.
                    app.exiting = exit_seen.get();
                }
            }),
        );
        gen_cell.set(gen_id);
    }

    /// 원본 `showTreeSelector`.
    pub fn show_tree_selector(&mut self, rt: &Runtime) {
        let Some(session) = rt.session.as_ref() else {
            self.shared.chat.borrow_mut().show_status("No entries in session");
            return;
        };
        let tree = build_tree(session.entries());
        if tree.is_empty() {
            self.shared.chat.borrow_mut().show_status("No entries in session");
            return;
        }
        let leaf = session.leaf_id().map(str::to_string);
        let events = self.selector_events();
        let (e_sel, e_cancel, e_label) = (events.clone(), events.clone(), events);
        let labels: LabelLog = Rc::new(RefCell::new(Vec::new()));
        let pending_labels = labels.clone();
        let hooks = TreeSelectorHooks {
            on_select: Box::new(move |id| e_sel.borrow_mut().push_back(SelectorEvent::Select(id.to_string()))),
            on_cancel: Box::new(move || e_cancel.borrow_mut().push_back(SelectorEvent::Cancel)),
            on_label_change: Some(Box::new(move |id, label| {
                pending_labels.borrow_mut().push((id.to_string(), label.map(str::to_string)));
                e_label.borrow_mut().push_back(SelectorEvent::Preview(id.to_string()));
            })),
        };
        let rows = self.term.rows();
        let mode = FilterMode::Default;
        let selector = TreeSelectorComponent::new(&tree, leaf.as_deref(), rows, hooks, mode);
        let component: ComponentRef = Rc::new(RefCell::new(selector));
        self.open_selector(
            component.clone(),
            component,
            Box::new(move |app, ev| match ev {
                SelectorEvent::Select(id) => {
                    app.close_selector();
                    if leaf.as_deref() == Some(id.as_str()) {
                        app.shared.chat.borrow_mut().show_status("Already at this point");
                    } else {
                        app.cmds.push_back(super::commands::Cmd::TreeGo(id));
                    }
                }
                // 라벨 바꿈은 선택기를 닫지 않고 세션에 적는다(`appendLabelChange`): 실행기가 필요해 명령으로 넘긴다.
                SelectorEvent::Preview(_) => {
                    for (id, label) in labels.borrow_mut().drain(..) {
                        app.cmds.push_back(super::commands::Cmd::TreeLabel { id, label });
                    }
                }
                _ => app.close_selector(),
            }),
        );
    }
}

/// 상태줄과 입력창 테두리를 실행기의 현재 모델·thinking·세션에 맞춘다.
pub fn sync_status(app: &mut App, rt: &Runtime) {
    use gjc_ui::status_line::types::ModelInfo;
    let model = &rt.cfg.model;
    app.thinking_level = rt.cfg.options.reasoning.map_or("off", |e| e.as_str()).to_string();
    {
        let mut d = app.status_data.borrow_mut();
        d.session.model = Some(ModelInfo { id: Some(model.id.clone()), name: Some(model.name.clone()), provider: model.provider.clone(), api: model.api.as_str().to_string(), base_url: model.base_url.clone(), thinking: super::model_picker::has_thinking(model) });
        d.session.thinking_level = Some(app.thinking_level.clone());
        d.session.session_id = rt.session.as_ref().map(|s| s.session_id().to_string());
        d.context_window = model.context_window as f64;
    }
    if let Some(w) = &app.welcome {
        let (name, provider) = crate::runtime::welcome_model_labels(model);
        w.borrow_mut().set_model(name, provider);
    }
    app.update_chrome();
    app.refresh_status(rt);
}

/// Switch into a forked read-only copy of a held session without mutating the source file.
async fn resume_forked_held(
    app: &mut App,
    rt: &mut Runtime,
    source_path: &Path,
    held_err: Option<&SessionHeldError>,
) {
    let (fork_path, fork_id) = match ownership_ui::fork_held_session_file(&app.paths, &app.cwd, source_path) {
        Ok(res) => res,
        Err(e) => {
            app.shared.chat.borrow_mut().show_error(&e);
            return;
        }
    };
    let ownership = ownership_ui::terminal_ownership();
    let claim = match ownership_ui::switch_target_admission(ownership, &fork_id).await {
        Ok(c) => c,
        Err(refusal) => {
            ownership_ui::discard_session_file_best_effort(&fork_path);
            app.shared.chat.borrow_mut().show_error(&ownership_ui::refusal_message(&refusal));
            return;
        }
    };
    match app.drive(rt.switch_to_file(&fork_path)).await {
        Ok(false) => {
            ownership_ui::discard_session_file_best_effort(&fork_path);
        }
        Ok(true) => {
            if let Some(session) = rt.session.as_mut()
                && let Err(refusal) = ownership_ui::attach_session_ownership(session, claim).await
            {
                app.shared.chat.borrow_mut().show_error(&ownership_ui::refusal_message(&refusal));
            }
            app.sync_session_tracking(rt);
            app.shared.irc_ledger.borrow_mut().reset(true);
            super::render_initial_messages(&app.shared.chat, rt);
            sync_status(app, rt);
            let notice = held_err
                .map(ownership_ui::forked_held_notice)
                .unwrap_or_else(|| "Forked session to a new copy.".to_string());
            app.shared.chat.borrow_mut().show_status(&notice);
        }
        Err(e) => {
            ownership_ui::discard_session_file_best_effort(&fork_path);
            app.shared.chat.borrow_mut().show_error(&e);
        }
    }
}

/// 원본 `handleResumeSession`: 고른 세션으로 갈아타고 대화를 다시 그린다.
/// 다른 호스트가 세션을 점유 중이면 Fork / Continue here / Cancel 경고를 띄워 안전하게 처리한다.
pub async fn resume(app: &mut App, rt: &mut Runtime, path: &str, options: ResumeOptions) {
    super::cmd_btw::close(app);
    let target_path = Path::new(path);
    let target_id = ownership_ui::read_session_id_from_file(target_path);
    let ownership = ownership_ui::terminal_ownership();

    if options.fork_held {
        let held_err = if let Some(sid) = target_id.as_deref()
            && let Ok(h) = tokio::runtime::Handle::try_current()
        {
            ownership_ui::probe_one_held_blocking(&h, ownership, sid).ok().flatten()
        } else {
            None
        };
        resume_forked_held(app, rt, target_path, held_err.as_ref()).await;
        return;
    }

    // Adopt any claim already acquired by the picker's Continue-here handover.
    let mut preacquired: Option<SessionOwnerClaim> = match app.sel.handover_claim.take() {
        Some((sid, claim)) if target_id.as_deref() == Some(sid.as_str()) => Some(claim),
        Some((_, claim)) => {
            claim.release();
            None
        }
        None => None,
    };

    let current_id = rt.session.as_ref().map(|s| s.session_id().to_string());
    let already_owned_locally = target_id.is_some()
        && target_id == current_id
        && rt.session.as_ref().is_some_and(|s| {
            target_id.as_deref().is_some_and(|sid| s.claim_set().has(sid))
        });

    if preacquired.is_none() && !already_owned_locally && let Some(sid) = target_id.as_deref() {
        match ownership_ui::switch_target_admission(ownership, sid).await {
            Ok(claim) => preacquired = claim,
            Err(ClaimRefusalError::Ownership(err)) => {
                app.shared.chat.borrow_mut().show_error(&err.operator_message);
                return;
            }
            Err(ClaimRefusalError::Held(mut held_err)) => {
                let mut note: Option<String> = None;
                loop {
                    let can_continue = if options.continue_here {
                        let mut shown_waiting = false;
                        let check = {
                            let chat = app.shared.chat.clone();
                            let dirty = app.dirty.clone();
                            let mut on_waiting = || {
                                if !shown_waiting {
                                    shown_waiting = true;
                                    chat.borrow_mut().show_status(SESSION_HOST_WAITING_MESSAGE);
                                    dirty.set(true);
                                }
                            };
                            ownership_ui::check_handover(
                                held_err.clone(),
                                app.paths.agent_dir(),
                                Some(&mut on_waiting),
                            )
                            .await
                        };
                        match check.error {
                            None => {
                                // Holder let go while we checked — attempt admission again.
                                match ownership_ui::switch_target_admission(ownership, sid).await {
                                    Ok(claim) => {
                                        preacquired = claim;
                                        break;
                                    }
                                    Err(ClaimRefusalError::Held(next_err)) => {
                                        held_err = next_err;
                                        false
                                    }
                                    Err(ClaimRefusalError::Ownership(err)) => {
                                        app.shared.chat.borrow_mut().show_error(&err.operator_message);
                                        return;
                                    }
                                }
                            }
                            Some(latest) => {
                                held_err = latest;
                                check.target.is_some()
                            }
                        }
                    } else {
                        false
                    };
                    let choice = ownership_ui::prompt_held_session_dialog(
                        app,
                        &held_err,
                        &HeldSessionWarningOptions {
                            continue_here: can_continue,
                            note: note.take(),
                        },
                    )
                    .await;
                    match choice {
                        HeldSessionChoice::Fork => {
                            resume_forked_held(app, rt, target_path, Some(&held_err)).await;
                            return;
                        }
                        HeldSessionChoice::Continue if can_continue => {
                            app.shared.chat.borrow_mut().show_status(HANDING_OVER_MESSAGE);
                            app.dirty.set(true);
                            match ownership_ui::run_handover(&held_err, app.paths.agent_dir(), ownership).await {
                                SessionHandoverOutcome::Closed { claim } => {
                                    preacquired = claim;
                                    break;
                                }
                                SessionHandoverOutcome::Refused { message } => {
                                    note = Some(message);
                                    continue;
                                }
                            }
                        }
                        _ => {
                            let status = options
                                .cancelled_status
                                .as_deref()
                                .unwrap_or("Resume cancelled");
                            app.shared.chat.borrow_mut().show_status(status);
                            return;
                        }
                    }
                }
            }
        }
    }

    match app.drive(rt.switch_to_file(target_path)).await {
        Ok(false) => {
            if let Some(c) = preacquired {
                c.release();
            }
        }
        Ok(true) => {
            if let Some(session) = rt.session.as_mut()
                && let Err(refusal) = ownership_ui::attach_session_ownership(session, preacquired).await
            {
                app.shared.chat.borrow_mut().show_error(&ownership_ui::refusal_message(&refusal));
            }
            app.sync_session_tracking(rt);
            app.shared.irc_ledger.borrow_mut().reset(true);
            super::render_initial_messages(&app.shared.chat, rt);
            sync_status(app, rt);
            app.shared.chat.borrow_mut().show_status("Resumed session");
        }
        Err(e) => {
            if let Some(c) = preacquired {
                c.release();
            }
            app.shared.chat.borrow_mut().show_error(&e);
        }
    }
}

/// 트리 선택기에서 고른 항목으로 leaf를 옮긴다(원본 `showTreeSelector`의 선택 처리: `navigateTree` 뒤 `rebuildInitialMessages`).
/// `branchSummary.enabled`면 먼저 떠나는 가지를 요약할지 묻는다(Esc는 트리로 돌아가고, 사용자 지시 입력을 Esc하면 다시 묻는다).
/// 요약하는 동안 상태 영역에 로더를 두고 Esc로 취소한다. 취소하면 옮기지 않고 트리를 다시 연다.
pub async fn tree_go(app: &mut App, rt: &mut Runtime, id: &str) {
    let enabled = gjc_session::branch_summary::BranchSummarySettings::from_settings(rt.settings()).enabled;
    let mut wants_summary = false;
    let mut custom_instructions = None;
    while enabled && !wants_summary {
        let options = ["No summary", "Summarize", "Summarize with custom prompt"].map(String::from).to_vec();
        let Some(choice) = app.hook_select("Summarize branch?", options).await else {
            if !app.exiting {
                app.show_tree_selector(rt);
            }
            return;
        };
        if choice == "No summary" {
            break;
        }
        if choice == "Summarize with custom prompt" {
            match app.hook_editor_plain("Custom summarization instructions").await {
                Some(text) => custom_instructions = Some(text),
                None if app.exiting => return,
                None => continue,
            }
        }
        wants_summary = true;
    }
    if wants_summary {
        app.shared.chat.borrow_mut().add(Rc::new(RefCell::new(gjc_tui::components::Spacer::new(1))));
        let loader = app.shared.make_loader("Summarizing branch... (esc to cancel)", false);
        app.shared.status.borrow_mut().add_child(loader.clone());
        *app.shared.loader.borrow_mut() = Some(loader);
        // 원본은 세션이 스트리밍하지 않으므로 입력창 안내 글이 쉴 때와 같다(실측 `Alt+Enter: Queue (busy)`).
        app.shared.chrome_idle_run.set(true);
        app.begin_run();
    }
    let cancel = app.cancel.clone();
    let result = app.drive(rt.navigate_tree(id, wants_summary, custom_instructions.as_deref(), &cancel)).await;
    if wants_summary {
        app.shared.clear_loader();
        app.shared.chrome_idle_run.set(false);
        app.end_run(rt);
    }
    if app.exiting {
        return;
    }
    match result {
        Ok(nav) if nav.aborted => {
            app.shared.chat.borrow_mut().show_status("Branch summarization cancelled");
            app.show_tree_selector(rt);
        }
        Ok(nav) if nav.cancelled => app.shared.chat.borrow_mut().show_status("Navigation cancelled"),
        Ok(crate::runtime::TreeNavigation { editor_text, .. }) => {
            app.bump_branch_generation(rt);
            super::render_branch_messages(&app.shared.chat, &app.shared.irc_ledger, rt);
            if let Some(text) = editor_text
                && app.editor.borrow().inner.get_text().trim().is_empty()
            {
                app.editor.borrow_mut().inner.set_text(&text);
            }
            app.refresh_status(rt);
            app.shared.chat.borrow_mut().show_status("Navigated to selected point");
        }
        Err(e) => app.shared.chat.borrow_mut().show_error(&e),
    }
}

/// 세션 선택기에서 고른 지금 세션의 별 표시를 적는다(원본 `/star`·`/unstar`와 같은 쓰기).
pub fn star_active(app: &mut App, rt: &mut Runtime, starred: bool) {
    if let Some(s) = rt.session.as_mut()
        && let Err(e) = s.set_starred(starred)
    {
        app.shared.chat.borrow_mut().show_error(&ownership_ui::session_error_message(&e));
    }
}

/// 원본 `/star`·`/unstar`(`builtin-registry.ts` `updateSessionStar`): 결과를 상태 줄로 알린다.
pub fn star_command(app: &mut App, rt: &mut Runtime, starred: bool, args: &str) {
    let text = if !args.trim().is_empty() {
        format!("Usage: /{}", if starred { "star" } else { "unstar" })
    } else {
        // 원본 `isPersisted()`는 `--no-session`(메모리 세션)일 때만 거짓이다.
        match rt.session.as_mut().filter(|s| !s.is_memory()) {
            None => "Session stars require a persisted session.".to_string(),
            Some(s) => match s.set_starred(starred) {
                Ok(true) => if starred { "Session starred." } else { "Session unstarred." }.to_string(),
                Ok(false) => if starred { "Session is already starred." } else { "Session is not starred." }.to_string(),
                Err(e) => {
                    app.shared.chat.borrow_mut().show_error(&ownership_ui::session_error_message(&e));
                    return;
                }
            },
        }
    };
    app.shared.chat.borrow_mut().show_status(&text);
}

/// 라벨 바꿈을 세션에 적는다(원본 `appendLabelChange`).
pub fn tree_label(app: &mut App, rt: &mut Runtime, id: &str, label: Option<&str>) {
    if let Some(s) = rt.session.as_mut()
        && let Err(e) = s.append_label(id, label)
    {
        app.shared.chat.borrow_mut().show_error(&ownership_ui::session_error_message(&e));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 시작_화면_이름은_첫_줄의_제어_문자를_빼고_다듬는다() {
        assert_eq!(sanitize_session_name(Some("  제목\u{7}이다 \r\n둘째 줄")), Some("제목이다".to_string()));
        assert_eq!(sanitize_session_name(Some(" \t ")), None);
        assert_eq!(sanitize_session_name(None), None);
    }

    #[test]
    fn 첫_사용자_글은_글_없는_user를_건너뛴다() {
        let entries: Vec<Value> = serde_json::from_str(r#"[
            {"type":"model_change"},
            {"type":"message","message":{"role":"assistant","content":"답"}},
            {"type":"message","message":{"role":"user","content":[{"type":"image","data":"x"}]}},
            {"type":"message","message":{"role":"user","content":[{"type":"image"},{"type":"text","text":"두 번째"}]}}
        ]"#).unwrap();
        assert_eq!(first_user_prompt(&entries).as_deref(), Some("두 번째"));
        assert_eq!(first_user_prompt(&entries[..2]), None);
    }

    #[test]
    fn 상대_시간은_분_시간_일_경계를_원본처럼_자른다() {
        let now = 10_000_000_000.0;
        assert_eq!(time_ago(now - 59_999.0, now), "just now");
        assert_eq!(time_ago(now - 60_000.0, now), "1m ago");
        assert_eq!(time_ago(now - 3_599_999.0, now), "59m ago");
        assert_eq!(time_ago(now - 3_600_000.0, now), "1h ago");
        assert_eq!(time_ago(now - 86_400_000.0, now), "1d ago");
        assert_eq!(time_ago(now - 6.99 * 86_400_000.0, now), "6d ago");
        assert_eq!(time_ago(now - 7.0 * 86_400_000.0, now), local_date(now - 7.0 * 86_400_000.0));
    }

    #[test]
    fn 최근_세션은_이_폴더만_수정순으로_읽고_올바른_헤더만_낸다() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_agent_dir(tmp.path().join("agent"));
        let cwd = tmp.path().join("work");
        let dir = paths.session_dir(&cwd);
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, body: &str, age_s: u64| {
            let p = dir.join(name);
            std::fs::write(&p, body).unwrap();
            let t = SystemTime::now() - std::time::Duration::from_secs(age_s);
            std::fs::File::options().write(true).open(&p).unwrap().set_modified(t).unwrap();
        };
        write("a.jsonl", "{\"type\":\"session\",\"version\":5,\"id\":\"a\",\"timestamp\":\"2026-05-31T12:00:00.000Z\",\"title\":\"제목 a\"}\n", 7200);
        write("b.jsonl", "{\"type\":\"session\",\"version\":5,\"id\":\"b\",\"timestamp\":\"2026-05-31T12:00:00.000Z\"}\n{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"질문 b\"}}\n", 120);
        write("c.jsonl", "{\"type\":\"session\",\"version\":6,\"id\":\"c\"}\n", 1);
        write("d.jsonl", "{\"type\":\"message\"}\n", 1);
        write("e.jsonl", "{\"type\":\"session\",\"id\":\"e\",\"timestamp\":\"2026-05-31T12:00:00.000Z\"}\n", 30);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as f64;
        let got: Vec<(String, String)> = welcome_recent_sessions(&paths, &cwd, now).into_iter().map(|r| (r.name, r.time_ago)).collect();
        let untitled = format!("Untitled · {}", local_time_hm(chrono::DateTime::parse_from_rfc3339("2026-05-31T12:00:00.000Z").unwrap().timestamp_millis() as f64));
        assert_eq!(got, [(untitled, "just now".to_string()), ("질문 b".into(), "2m ago".into()), ("제목 a".into(), "2h ago".into())]);
    }
}

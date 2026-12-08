//! 대화형 모드의 `ask` 선택기(원본 `tools/ask.ts`의 `askSingleQuestion`이 `ui.select`를 부르는 자리와 `extension-ui-controller.ts`의
//! `showHookSelector`가 짓는 선택창).
//!
//! 도구가 올린 질문은 `PendingAsks`에 대기한다. `pump`가 매번 맨 앞 요청을 읽어 선택기를 입력창 자리에 열고(요청이 바뀌면 새로 짓는다 —
//! 원본은 토글·이동마다 `ui.select`를 다시 부른다), 선택기의 키 입력은 큐에 쌓아 같은 `pump`에서 `PendingAsks`의 답·이동·취소 조작으로 옮긴다.
//! 요청이 목록에서 사라지면(다른 쪽이 답했거나 질문이 끝났거나 취소됐다) 선택기를 닫는다. 답을 기다리는 동안 렌더 루프는 멈추지 않는다.
//!
//! 설정으로 켜지는 것: `ask.timeout`(초; 선택창 제목에 카운트다운, 다 되면 `PendingAsks::local_timeout`; 계획 모드에서는 끔), `ask.notify`(새 질문이
//! 올라올 때 터미널 알림 "Waiting for input"), `notifications.bellOnAsk`·`bellOnApproval`(선택창을 열 때 벨). 심화 면접 질문의 번호·되묻기 칸은 등록부가 준
//! 보이는 글을 그대로 그린다. 인라인 입력창의 Ctrl+G는 `$VISUAL`/`$EDITOR`를 돌린다.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::rc::Rc;
use std::sync::Arc;

use gjc_tui::component::ComponentRef;
use gjc_tui::terminal::Terminal;
use gjc_tui::utils::{replace_tabs, wrap_text_with_ansi};
use gjc_ui::components::hook_selector::{HookSelector, HookSelectorOptions, InlineInput, InputMode};
use gjc_ui::theme_state::theme;
use serde_json::json;

use super::driver::App;
use crate::ask::{LocalInput, LocalView, PendingAsks, TimedChoice};
use crate::plan::PlanHandle;

const RECOMMENDED_SUFFIX: &str = " (Recommended)";
// 원본 `extension-ui-controller.ts`의 선택창 줄 예산 상수.
const CHROME_ROWS: i64 = 7;
const OUTLINE_ROWS: i64 = 2;
const INLINE_EDITOR_ROWS: i64 = 2;
const INLINE_AUTOCOMPLETE_ROWS: i64 = 6;
const INLINE_INPUT_ROWS: i64 = 1 + INLINE_EDITOR_ROWS + INLINE_AUTOCOMPLETE_ROWS;
const COMPACT_EDITOR_ROWS: i64 = 1;
const COMPACT_AUTOCOMPLETE_MAX_VISIBLE: usize = 3;
const COMPACT_AUTOCOMPLETE_ROWS: i64 = 4;
const COMPACT_INPUT_ROWS: i64 = 1 + COMPACT_EDITOR_ROWS + COMPACT_AUTOCOMPLETE_ROWS;
const COMPACT_CHROME_ROWS: i64 = 2;
/// 원본 `DEEP_INTERVIEW_SELECTOR_SCROLL_TITLE_ROWS`(`Number.MAX_SAFE_INTEGER`): 제목이 터미널에 허락되는 만큼 스크롤된다.
const SCROLL_TITLE_ROWS: i64 = i64::MAX / 4;

/// 선택기가 앱에 알리는 일(콜백은 앱을 빌릴 수 없어 큐에 쌓는다).
#[derive(Debug, PartialEq, Eq)]
enum AskEvent {
    /// 목록의 줄(보이는 글)을 골랐다.
    Choose(String),
    Left,
    Right,
    Cancel,
    Mode(InputMode),
    Submit(String),
    /// 선택창의 제한 시간이 다 됐다(바로 뒤에 지금 선택지를 고르는 `Choose`가 온다).
    Timeout,
    /// 인라인 입력창에서 Ctrl+G: 지금 입력글.
    ExternalEditor(String),
}

/// 목록 줄이 가리키는 것.
enum Entry {
    Option(String),
    Done,
    /// 기타·되묻기 칸(시간이 다 됐을 때만 고르는 줄로 온다).
    Input,
}

struct Shown {
    request_id: String,
    entries: Vec<(String, Entry)>,
    selector: Rc<RefCell<HookSelector>>,
    size: (usize, usize),
    help_rows_text: [String; 2],
    option_rows: usize,
    other_label: String,
    clarification_label: Option<String>,
    /// 제한 시간 신호가 왔다: 바로 이어 오는 선택이 시간 초과로 고른 것이다.
    timed_out: bool,
}

pub struct AskUi {
    asks: Option<Arc<PendingAsks>>,
    /// 계획 모드면 시간 제한을 끈다(원본 `planModeEnabled`).
    plan: Option<Arc<PlanHandle>>,
    events: Rc<RefCell<VecDeque<AskEvent>>>,
    shown: Option<Shown>,
    /// 알림을 보낸 마지막 질문(도구 호출 하나에 한 번; 원본 `#sendAskNotification`은 `execute` 첫머리에서 한 번).
    notified: Option<u64>,
}

impl AskUi {
    /// 백그라운드로 돌 때 질문 등록부에 답할 화면이 없다고 알린다.
    pub fn detach_ui(&self) {
        if let Some(asks) = &self.asks {
            asks.set_interactive(false);
            asks.set_local_ui(false);
        }
    }

    pub fn new() -> Self {
        Self { asks: None, plan: None, events: Rc::new(RefCell::new(VecDeque::new())), shown: None, notified: None }
    }
}

/// 질문에 걸리는 설정(원본 `ask.timeout`·`ask.notify`·`notifications.*`).
struct AskPrefs {
    timeout_ms: Option<u64>,
    notify: bool,
    bell_ask: bool,
    bell_approval: bool,
    terminal_bell: bool,
}

fn ask_prefs(app: &App) -> AskPrefs {
    let s = gjc_session::Settings::load(&app.paths, &app.cwd);
    let seconds = s.get("ask.timeout").and_then(serde_json::Value::as_f64).unwrap_or(0.0);
    AskPrefs {
        timeout_ms: (seconds > 0.0).then_some((seconds * 1000.0) as u64),
        notify: s.get_str("ask.notify") != Some("off"),
        bell_ask: s.get_bool("notifications.bellOnAsk").unwrap_or(true),
        bell_approval: s.get_bool("notifications.bellOnApproval").unwrap_or(true),
        // 원본 `terminalBellEnabled`: 명시한 값이 있으면 그 값, 없으면 macOS에서만 켠다.
        terminal_bell: if s.has_explicit("notifications.terminalBell") { s.get_bool("notifications.terminalBell").unwrap_or(false) } else { cfg!(target_os = "macos") },
    }
}

/// 원본 `classifyHookSelectorBellEvent`: 제목에 승인 관련 말이 있으면 승인 벨, 아니면 질문 벨.
fn is_approval_title(title: &str) -> bool {
    let lowered = title.to_lowercase();
    lowered.contains("approval") || lowered.contains("approve") || lowered.contains("plan ready")
}

/// 원본 `getEditorCommand`: `$VISUAL`, 없으면 `$EDITOR`.
pub(super) fn editor_command() -> Option<String> {
    ["VISUAL", "EDITOR"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
}

/// 원본 `openInEditor`: 임시 파일(0600, 0700 폴더)에 글을 쓰고 편집기를 돌린 뒤, 종료 코드 0이면 글을 돌려준다(끝의 줄바꿈 하나는 떼다).
/// `ext`는 임시 파일 확장자(원본 기본 `.md`, 입력창 편집은 `.gjc.md`). `tty`가 있으면 편집기의 세 표준 입출력을 그 터미널로 잇는다.
/// 편집기를 띄우지 못하거나 임시 파일을 다루지 못하면 `Err`(원본은 예외를 던진다).
pub(super) fn open_in_editor(command: &str, content: &str, ext: &str, tty: Option<&std::fs::File>) -> Result<Option<String>, String> {
    let mut draft = EditorDraft::spawn(command, content, ext, tty)?;
    let status = draft.child.wait().map_err(|e| e.to_string());
    draft.finish(status)
}

/// 편집기에 넘긴 임시 파일과 그 편집기 프로세스(원본 `openInEditor`의 두 반쪽): 입력창 편집은 실행이 도는 동안에도 열리므로
/// 끝날 때까지 막지 않고 구동 루프가 `try_wait`로 살핀다. 끝나면 `finish`가 글을 읽고 임시 폴더를 지운다.
pub(super) struct EditorDraft {
    pub child: std::process::Child,
    dir: std::path::PathBuf,
    file: std::path::PathBuf,
}

impl EditorDraft {
    pub(super) fn spawn(command: &str, content: &str, ext: &str, tty: Option<&std::fs::File>) -> Result<Self, String> {
        let dir = std::env::temp_dir().join(format!("gjc-editor-{}", uuid::Uuid::new_v4().simple()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).map_err(|e| e.to_string())?;
        let file = dir.join(format!("draft{ext}"));
        let child = (|| {
            let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&file).map_err(|e| e.to_string())?;
            f.write_all(content.as_bytes()).map_err(|e| e.to_string())?;
            drop(f);
            let mut parts = command.split(' ');
            let program = parts.next().unwrap_or_default();
            let mut cmd = std::process::Command::new(program);
            cmd.args(parts).arg(&file);
            if let Some(tty) = tty {
                let io = |f: &std::fs::File| f.try_clone().map(std::process::Stdio::from).map_err(|e| e.to_string());
                cmd.stdin(io(tty)?).stdout(io(tty)?).stderr(io(tty)?);
            }
            cmd.spawn().map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { format!("Executable not found in $PATH: \"{program}\"") } else { e.to_string() })
        })();
        match child {
            Ok(child) => Ok(Self { child, dir, file }),
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                Err(e)
            }
        }
    }

    /// 편집기가 끝난 뒤: 종료 코드 0이면 글(끝의 줄바꿈 하나는 떼다), 아니면 `None`. 임시 폴더는 어느 쪽이든 지운다.
    pub(super) fn finish(self, status: Result<std::process::ExitStatus, String>) -> Result<Option<String>, String> {
        let result = status.and_then(|status| {
            if !status.success() {
                return Ok(None);
            }
            let text = std::fs::read_to_string(&self.file).map_err(|e| e.to_string())?;
            Ok(Some(text.strip_suffix('\n').map(|t| t.strip_suffix('\r').unwrap_or(t).to_string()).unwrap_or(text)))
        });
        let _ = std::fs::remove_dir_all(&self.dir);
        result
    }
}

/// 원본 `extension-ui-controller.ts` `computeBudget`: (목록 줄 수, 제목 줄 수, 인라인 입력창 높이, 자동완성 줄 수, 좁은 모드).
fn budget(rows: usize, cols: usize, option_count: usize, help_text: &str, inline_help_text: &str) -> (usize, usize, usize, Option<usize>, bool) {
    let rows = rows as i64;
    let base_max_visible = (rows - 12).clamp(4, 15);
    let scroll_option_rows = (option_count as i64).min(base_max_visible).max(1);
    let help_width = cols.saturating_sub(2).max(1);
    let help_rows = [help_text, inline_help_text].iter().map(|t| wrap_text_with_ansi(&replace_tabs(t), help_width).len() as i64).max().unwrap_or(1).max(1);
    let base_chrome = CHROME_ROWS - 1 + help_rows;
    let compact = rows < base_chrome + OUTLINE_ROWS + INLINE_INPUT_ROWS + 2;
    let chrome = base_chrome - if compact { COMPACT_CHROME_ROWS } else { 0 };
    let inline_rows = if compact { COMPACT_INPUT_ROWS } else { INLINE_INPUT_ROWS };
    let max_visible = 15.min(scroll_option_rows).min(rows - OUTLINE_ROWS - inline_rows - chrome - 1).max(1);
    let available_title = rows - max_visible - OUTLINE_ROWS - inline_rows - chrome;
    let title_rows = SCROLL_TITLE_ROWS.min(available_title).max(1);
    let editor_rows = if compact { COMPACT_EDITOR_ROWS } else { INLINE_EDITOR_ROWS };
    (max_visible as usize, title_rows as usize, editor_rows as usize, compact.then_some(COMPACT_AUTOCOMPLETE_MAX_VISIBLE), compact)
}

/// 선택창 목록 항목과 표시 문자열을 만든다.
/// 단일·다중 질문 모두 복수 선택이 하나 이상 있으면 "Done selecting"을 보여 준다(#8151).
fn build_selector_entries(view: &LocalView, t: &gjc_ui::theme::Theme) -> (Vec<(String, Entry)>, Vec<String>) {
    let mut entries: Vec<(String, Entry)> = Vec::new();
    if view.multi {
        for opt in &view.options {
            let checkbox = t.symbol(if view.selected.contains(opt) { "checkbox.checked" } else { "checkbox.unchecked" });
            entries.push((format!("{checkbox} {opt}"), Entry::Option(opt.clone())));
        }
        if !view.selected.is_empty() {
            entries.push((format!("{} Done selecting", t.symbol("status.success")), Entry::Done));
        }
    } else {
        for (i, opt) in view.options.iter().enumerate() {
            let shown = if view.recommended == Some(i) && !opt.ends_with(RECOMMENDED_SUFFIX) { format!("{opt}{RECOMMENDED_SUFFIX}") } else { opt.clone() };
            entries.push((shown, Entry::Option(opt.clone())));
        }
    }
    let mut display: Vec<String> = entries.iter().map(|(d, _)| d.clone()).collect();
    display.push(view.other_label.clone());
    entries.push((view.other_label.clone(), Entry::Input));
    if let Some(label) = &view.clarification_label {
        display.push(label.clone());
        entries.push((label.clone(), Entry::Input));
    }
    (entries, display)
}

impl App {
    /// 이번 실행기의 질문 등록부를 선택기와 잇는다(`/new`가 실행기를 새로 지으므로 실행마다 다시 잇는다). 이 화면이 질문에 답하는 쪽이다.
    pub fn bind_asks(&mut self, asks: &Arc<PendingAsks>, plan: &Arc<PlanHandle>) {
        self.ask_ui.plan = Some(plan.clone());
        // 백그라운드에서는 답할 화면이 없다(원본 `setToolUIContext(backgroundUiContext, false)`).
        asks.set_interactive(!self.backgrounded);
        asks.set_local_ui(!self.backgrounded);
        if self.ask_ui.asks.as_ref().is_some_and(|a| !Arc::ptr_eq(a, asks)) && self.ask_ui.shown.take().is_some() {
            self.close_selector();
        }
        self.ask_ui.asks = Some(asks.clone());
    }

    /// `pump`가 매번 부른다: 쌓인 선택기 이벤트를 질문 등록부에 옮기고, 맨 앞 요청과 선택기를 맞춘다.
    pub(super) fn pump_asks(&mut self) {
        if self.ask_ui.asks.is_none() {
            return;
        }
        // 제한 시간 카운트다운을 구동한다(제목의 남은 초·만료 시 선택).
        if let Some(shown) = &self.ask_ui.shown
            && shown.selector.borrow_mut().tick()
        {
            self.dirty.set(true);
        }
        loop {
            let event = self.ask_ui.events.borrow_mut().pop_front();
            let Some(event) = event else { break };
            self.handle_ask_event(event);
        }
        self.sync_ask();
    }

    fn handle_ask_event(&mut self, event: AskEvent) {
        let Some(asks) = self.ask_ui.asks.clone() else { return };
        let Some(shown) = self.ask_ui.shown.as_mut() else { return };
        if let AskEvent::ExternalEditor(text) = &event {
            let text = text.clone();
            // 원본 `#openExternalEditor`: 편집기가 없으면 아무 일도 없다. 있으면 화면을 잠시 내리고 편집기를 돌린 뒤 되살려 글을 되돌려 넣는다.
            let selector = shown.selector.clone();
            let Some(command) = editor_command() else { return };
            self.tui.suspend();
            let result = open_in_editor(&command, &text, ".md", None).ok().flatten();
            self.tui.start();
            self.tui.request_render(true, "ask-editor");
            if let Some(result) = result {
                selector.borrow_mut().set_inline_text(&result);
            }
            self.dirty.set(true);
            return;
        }
        let id = shown.request_id.clone();
        // 낡은 요청에 간 조작은 등록부가 `stale_request`로 돌려보낸다: 선택기는 곧 맞춰진다(다른 쪽이 먼저 답한 경우).
        match event {
            AskEvent::Timeout => shown.timed_out = true,
            AskEvent::ExternalEditor(_) => {}
            AskEvent::Choose(display) if shown.timed_out => {
                let choice = match shown.entries.iter().find(|(d, _)| *d == display).map(|(_, e)| e) {
                    Some(Entry::Option(label)) => TimedChoice::Option(label.clone()),
                    Some(Entry::Done) => TimedChoice::Done,
                    Some(Entry::Input) | None => TimedChoice::Input,
                };
                let _ = asks.local_timeout(&id, &choice);
            }
            AskEvent::Choose(display) => {
                let entry = shown.entries.iter().find(|(d, _)| *d == display).map(|(_, e)| e);
                let _ = match entry {
                    Some(Entry::Option(raw)) => asks.local_answer(&id, &json!({"kind": "value", "value": raw})).map(|_| ()),
                    Some(Entry::Done) => asks.local_answer(&id, &json!({"kind": "control", "controlId": "navigation_forward"})).map(|_| ()),
                    Some(Entry::Input) | None => Ok(()),
                };
            }
            AskEvent::Left => {
                let _ = asks.local_back(&id);
            }
            AskEvent::Right => {
                let _ = asks.local_forward(&id);
            }
            AskEvent::Cancel => {
                let _ = asks.local_cancel(&id);
            }
            AskEvent::Mode(mode @ (InputMode::CustomEditor | InputMode::ClarificationEditor)) => {
                // 선택기가 이미 입력창을 열었다: 등록부도 입력 단계로 옮기고, 새 요청 id를 이어받아 선택기를 다시 짓지 않는다.
                let label = match mode {
                    InputMode::ClarificationEditor => shown.clarification_label.clone().unwrap_or_default(),
                    _ => shown.other_label.clone(),
                };
                if asks.local_answer(&id, &json!({"kind": "value", "value": label})).is_ok()
                    && let Some(view) = asks.local_view()
                {
                    shown.request_id = view.request_id;
                }
            }
            AskEvent::Mode(InputMode::Selector) => {
                if asks.local_leave_editor(&id).is_ok()
                    && let Some(view) = asks.local_view()
                {
                    shown.request_id = view.request_id;
                }
            }
            AskEvent::Submit(text) => {
                let _ = asks.local_answer(&id, &json!({"kind": "value", "value": text}));
            }
        }
    }

    /// 맨 앞 요청과 열린 선택기를 맞춘다: 없으면 닫고, 요청이 바뀌었으면 새로 짓고, 창 크기가 바뀌었으면 줄 예산을 다시 준다.
    fn sync_ask(&mut self) {
        let Some(asks) = self.ask_ui.asks.clone() else { return };
        let view = asks.local_view();
        let size = (self.term.rows(), self.term.columns());
        match (view, self.ask_ui.shown.as_mut()) {
            (None, Some(_)) => {
                self.ask_ui.shown = None;
                self.close_selector();
            }
            (None, None) => {}
            (Some(view), Some(shown)) if shown.request_id == view.request_id => {
                if shown.size != size {
                    shown.size = size;
                    let (max_visible, title_rows, editor_rows, ac_rows, compact) = budget(size.0, size.1, shown.option_rows, &shown.help_rows_text[0], &shown.help_rows_text[1]);
                    shown.selector.borrow_mut().set_layout_budget(max_visible, title_rows, Some(editor_rows), ac_rows, compact);
                    self.dirty.set(true);
                }
            }
            (Some(view), shown) => {
                // 다른 선택기가 입력창 자리를 쓰고 있으면 비길 때까지 기다린다.
                if shown.is_none() && self.selector_open() {
                    return;
                }
                // 새 질문(도구 호출)이 올라오면 한 번 알린다(원본 `#sendAskNotification`).
                if self.ask_ui.notified != Some(view.flow_key) {
                    self.ask_ui.notified = Some(view.flow_key);
                    if ask_prefs(self).notify && !gjc_tui::terminal_capabilities::is_notification_suppressed(&gjc_tui::terminal_capabilities::process_env) {
                        let info = gjc_tui::terminal_capabilities::resolve_terminal(&gjc_tui::terminal_capabilities::process_env, true);
                        Terminal::write(&mut self.term, &info.format_notification("Waiting for input"));
                    }
                }
                self.open_ask(&view, size);
            }
        }
    }

    fn open_ask(&mut self, view: &LocalView, size: (usize, usize)) {
        let t = theme();
        let navigation = view.progress.is_some();
        let (entries, display) = build_selector_entries(view, &t);

        let mut title = String::new();
        if view.multi && !view.selected.is_empty() {
            title.push_str(&format!("({} selected) ", view.selected.len()));
        }
        title.push_str(&view.question);
        if let Some((at, total)) = view.progress {
            title.push_str(&format!(" ({at}/{total})"));
        }
        let help = if navigation {
            "↑/↓ select  enter  ←/→ question  esc  PgUp/PgDn/Ctrl+u/d: question · Wheel: transcript"
        } else {
            "↑/↓ select  enter  esc  PgUp/PgDn/Ctrl+u/d: question · Wheel: transcript"
        };
        let inline_help = "enter submit  esc back to options  ctrl+g external editor  PgUp/PgDn: question · Wheel: transcript";
        let (max_visible, title_rows, editor_rows, ac_rows, compact) = budget(size.0, size.1, display.len(), help, inline_help);

        let events = self.ask_ui.events.clone();
        let (e_choose, e_cancel, e_left, e_right, e_mode, e_submit) = (events.clone(), events.clone(), events.clone(), events.clone(), events.clone(), events.clone());
        let (e_timeout, e_clarify, e_editor) = (events.clone(), events.clone(), events);
        let (provider, hardware_cursor) = {
            let editor = self.editor.borrow();
            (editor.inner.get_autocomplete_provider(), editor.inner.get_use_terminal_cursor())
        };
        // 설정: 제한 시간(계획 모드에서는 끈다; 입력 단계로 시작하는 선택창은 카운트다운이 이미 멈춘 것과 같다), 선택창을 열 때의 벨.
        let prefs = ask_prefs(self);
        let plan_mode = self.ask_ui.plan.as_ref().is_some_and(|p| p.enabled());
        let timeout_ms = if plan_mode || view.input.is_some() { None } else { prefs.timeout_ms };
        if prefs.terminal_bell && if is_approval_title(&title) { prefs.bell_approval } else { prefs.bell_ask } {
            Terminal::write(&mut self.term, "\x07");
        }
        let options = HookSelectorOptions {
            initial_index: view.cursor,
            max_visible,
            help_text: Some(help.to_string()),
            on_left: (view.progress.is_some_and(|(at, _)| at > 1)).then(|| Box::new(move || e_left.borrow_mut().push_back(AskEvent::Left)) as Box<dyn FnMut()>),
            on_right: navigation.then(|| Box::new(move || e_right.borrow_mut().push_back(AskEvent::Right)) as Box<dyn FnMut()>),
            outline: true,
            wrap_focused: true,
            scroll_title_rows: Some(title_rows),
            inline_editor_max_height: Some(editor_rows),
            inline_autocomplete_max_visible: ac_rows,
            compact_inline_input: compact,
            on_input_mode_change: Some(Box::new(move |mode| e_mode.borrow_mut().push_back(AskEvent::Mode(mode)))),
            custom_input: Some(InlineInput { option_label: view.other_label.clone(), on_submit: Box::new(move |text| e_submit.borrow_mut().push_back(AskEvent::Submit(text.to_string()))), allow_empty: false }),
            clarification_input: view.clarification_label.clone().map(|label| InlineInput { option_label: label, on_submit: Box::new(move |text| e_clarify.borrow_mut().push_back(AskEvent::Submit(text.to_string()))), allow_empty: false }),
            timeout_ms,
            on_timeout: Some(Box::new(move || e_timeout.borrow_mut().push_back(AskEvent::Timeout))),
            on_external_editor: Some(Box::new(move |text| e_editor.borrow_mut().push_back(AskEvent::ExternalEditor(text)))),
            autocomplete_provider: provider,
            use_terminal_cursor: hardware_cursor,
            ..Default::default()
        };
        let option_rows = display.len();
        let selector = HookSelector::new(&title, display, Box::new(move |o| e_choose.borrow_mut().push_back(AskEvent::Choose(o.to_string()))), Box::new(move || e_cancel.borrow_mut().push_back(AskEvent::Cancel)), options);
        let selector = Rc::new(RefCell::new(selector));
        match view.input {
            Some(LocalInput::Custom) => selector.borrow_mut().start_input_mode(),
            Some(LocalInput::Clarification) => selector.borrow_mut().start_clarification_mode(),
            None => {}
        }
        let comp: ComponentRef = selector.clone();
        self.open_selector(comp.clone(), comp, Box::new(|_, _| {}));
        self.ask_ui.shown = Some(Shown { request_id: view.request_id.clone(), entries, selector, size, help_rows_text: [help.to_string(), inline_help.to_string()], option_rows, other_label: view.other_label.clone(), clarification_label: view.clarification_label.clone(), timed_out: false });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELP: &str = "↑/↓ select  enter  esc  PgUp/PgDn/Ctrl+u/d: question · Wheel: transcript";
    const INLINE: &str = "enter submit  esc back to options  ctrl+g external editor  PgUp/PgDn: question · Wheel: transcript";

    #[test]
    fn 넉넉한_창은_좁은_모드_없이_목록을_다_보인다() {
        let (visible, title, editor, ac, compact) = budget(40, 100, 4, HELP, INLINE);
        assert_eq!((visible, editor, ac, compact), (4, INLINE_EDITOR_ROWS as usize, None, false));
        assert!(title >= 1);
    }

    #[test]
    fn 낮은_창은_좁은_모드로_입력창과_자동완성_줄을_줄인다() {
        let (visible, title, editor, ac, compact) = budget(14, 60, 4, HELP, INLINE);
        assert!(compact);
        assert_eq!((editor, ac), (COMPACT_EDITOR_ROWS as usize, Some(COMPACT_AUTOCOMPLETE_MAX_VISIBLE)));
        assert!(visible >= 1 && title >= 1);
    }

    #[test]
    fn 선택지가_많아도_목록은_열다섯_줄을_넘지_않는다() {
        let (visible, ..) = budget(80, 120, 40, HELP, INLINE);
        assert_eq!(visible, 15);
    }

    #[test]
    fn 다중_질문의_복수_선택도_선택이_있으면_done_selecting을_보인다() {
        gjc_ui::theme_state::init_theme(false, None, None, None, None, false);
        let t = theme();
        let make = |progress, selected: Vec<String>| LocalView {
            request_id: "r1".into(),
            flow_key: 1,
            question: "Pick features".into(),
            options: vec!["A".into(), "B".into()],
            other_label: crate::ask::OTHER_OPTION.into(),
            clarification_label: None,
            multi: true,
            recommended: None,
            selected,
            input: None,
            progress,
            cursor: 0,
        };
        let (single_none, _) = build_selector_entries(&make(None, vec![]), &t);
        assert!(!single_none.iter().any(|(_, e)| matches!(e, Entry::Done)));

        let (single_some, single_disp) = build_selector_entries(&make(None, vec!["A".into()]), &t);
        assert!(single_some.iter().any(|(_, e)| matches!(e, Entry::Done)));
        assert!(single_disp.iter().any(|d| d.contains("Done selecting")));

        let (multi_none, _) = build_selector_entries(&make(Some((1, 2)), vec![]), &t);
        assert!(!multi_none.iter().any(|(_, e)| matches!(e, Entry::Done)));

        let (multi_some, multi_disp) = build_selector_entries(&make(Some((1, 2)), vec!["A".into()]), &t);
        assert!(multi_some.iter().any(|(_, e)| matches!(e, Entry::Done)), "multi-question multi-select must include Done selecting (#8151)");
        assert!(multi_disp.iter().any(|d| d.contains("Done selecting")));
    }
}

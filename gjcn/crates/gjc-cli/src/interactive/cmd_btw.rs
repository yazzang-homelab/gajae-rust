//! `/btw`(원본 `controllers/btw-controller.ts`와 `components/btw-panel.ts`): 본 대화를 읽기 전용으로 얼려 두고 도구 없이 곁질문을 이어 가는 임시 대화.
//!
//! 모델 호출·본 대화 투영은 호스트의 `btw.ask`(`host_btw.rs`)를 그대로 쓴다. 패널은 상태줄 위(`btwContainer` 자리)에 열리고, 열려 있는 동안
//! `/`로 시작하지 않는 입력은 후속 질문이며 Esc·Ctrl+C는 패널을 닫는다(`input-controller.ts` 560·587·1019).
//!
//! 이식하지 않은 것(이유): 돌고 있는 본 실행 위에서 `/btw`·`/btw-handoff`를 여는 것(이 구현의 슬래시 명령은 실행기가 쉬어야 돈다), `/btw-handoff`로
//! 본 세션에 넘긴 채팅의 보관·복귀(`#parkedHandoff`: 본 대화 큐 승격 알림이 이 구현에 없다. 쉴 때 곧바로 한 턴으로 돌리는 경우만 한다),
//! 압축 중 거절(`isCompacting`).

use std::cell::RefCell;
use std::rc::Rc;

use gjc_core::Cancel;
use gjc_core::message::{CustomMeta, Message, UserContent, UserMessage};
use gjc_tui::component::{ComponentRef, Container};
use gjc_tui::components::{Markdown, Spacer, Text};
use gjc_tui::utils::replace_tabs;
use gjc_ui::components::dynamic_border::DynamicBorder;
use gjc_ui::theme_keys::ThemeColor;
use gjc_ui::theme_state::theme;
use gjc_ui::theme_tui::get_markdown_theme;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use super::driver::App;
use super::editor::Action;
use super::Flow;
use crate::host::btw::{BtwSeam, ask, bound_exchanges, build_request, project_visible_text, truncate_utf8};
use crate::runtime::Runtime;

const MAX_QUESTION_BYTES: usize = 16 * 1024;
const MAX_ANSWER_BYTES: usize = 32 * 1024;
const MAX_ERROR_BYTES: usize = 4 * 1024;
const MAX_CONTEXT_TURNS: usize = 12;

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Running,
    Complete,
    Error,
}

#[derive(Clone)]
struct Turn {
    question: String,
    answer: String,
    state: State,
    error: Option<String>,
}

/// 원본 `BtwPanelComponent`.
struct Panel {
    current: Turn,
    completed: Vec<Turn>,
    container: Rc<RefCell<Container>>,
}

fn content(state: State, answer: &str, error: Option<&str>) -> ComponentRef {
    let t = theme();
    if state == State::Error {
        return Rc::new(RefCell::new(Text::new(t.fg(ThemeColor::Error, &replace_tabs(error.unwrap_or("Unknown error"))), 1, 0, None)));
    }
    let text = replace_tabs(answer).trim().to_string();
    if text.is_empty() {
        let waiting = if state == State::Running { format!("{} Waiting for response…", t.status().pending) } else { "No text returned.".to_string() };
        return Rc::new(RefCell::new(Text::new(t.fg(ThemeColor::Dim, &waiting), 1, 0, None)));
    }
    if state == State::Running {
        return Rc::new(RefCell::new(Text::new(text, 1, 0, None)));
    }
    Rc::new(RefCell::new(Markdown::new(&text, 1, 0, get_markdown_theme(), None, 2)))
}

fn dim_border() -> ComponentRef {
    Rc::new(RefCell::new(DynamicBorder::new(Some(Rc::new(|s: &str| theme().fg(ThemeColor::Dim, s))))))
}

fn spacer() -> ComponentRef {
    Rc::new(RefCell::new(Spacer::new(1)))
}

impl Panel {
    fn new(question: &str, container: Rc<RefCell<Container>>) -> Self {
        let mut p = Panel { current: Turn { question: question.to_string(), answer: String::new(), state: State::Running, error: None }, completed: Vec::new(), container };
        p.rebuild();
        p
    }

    fn footer(&self) -> String {
        let t = theme();
        match self.current.state {
            State::Running => t.fg(ThemeColor::Muted, "Esc cancel /btw and return to main chat"),
            State::Complete => t.fg(ThemeColor::Muted, "Type a follow-up · /btw-handoff send to main · Esc return to main chat"),
            State::Error => t.fg(ThemeColor::Error, &format!("{} Error · Type a follow-up · Esc return to main chat", t.status().error)),
        }
    }

    fn turn_component(turn: &Turn) -> ComponentRef {
        let mut c = Container::new();
        c.add_child(Rc::new(RefCell::new(Text::new(theme().fg(ThemeColor::Accent, &replace_tabs(&turn.question)), 1, 0, None))));
        c.add_child(spacer());
        c.add_child(content(turn.state, &turn.answer, turn.error.as_deref()));
        Rc::new(RefCell::new(c))
    }

    /// 원본 `#rebuild`.
    fn rebuild(&mut self) {
        let mut c = self.container.borrow_mut();
        c.clear();
        c.add_child(dim_border());
        c.add_child(spacer());
        for turn in &self.completed {
            c.add_child(Self::turn_component(turn));
            c.add_child(spacer());
        }
        c.add_child(Rc::new(RefCell::new(Text::new(theme().fg(ThemeColor::Accent, &replace_tabs(&self.current.question)), 1, 0, None))));
        c.add_child(spacer());
        c.add_child(content(self.current.state, &self.current.answer, self.current.error.as_deref()));
        c.add_child(spacer());
        c.add_child(Rc::new(RefCell::new(Text::new(self.footer(), 1, 0, None))));
        c.add_child(spacer());
        c.add_child(dim_border());
    }

    fn begin_turn(&mut self, question: &str) {
        if self.current.state == State::Complete {
            self.completed.push(self.current.clone());
            if self.completed.len() > MAX_CONTEXT_TURNS {
                self.completed.remove(0);
            }
        }
        self.current = Turn { question: question.to_string(), answer: String::new(), state: State::Running, error: None };
        self.rebuild();
    }

    fn set_answer(&mut self, text: &str) {
        self.current.answer = truncate_utf8(text, MAX_ANSWER_BYTES).to_string();
        self.rebuild();
    }

    fn mark(&mut self, state: State, error: Option<String>) {
        self.current.state = state;
        if state == State::Error {
            self.current.answer.clear();
        }
        self.current.error = error;
        self.rebuild();
    }
}

enum Msg {
    Delta(String),
    Done(Result<String, String>),
}

struct Running {
    rx: UnboundedReceiver<Msg>,
    cancel: Cancel,
    question: String,
}

struct Request {
    panel: Panel,
    seam: BtwSeam,
    session_id: String,
    /// 열 때 얼린 본 대화 글(원본 `createBtwConversationScope`).
    history: Vec<(String, String)>,
    exchanges: Vec<(String, String)>,
    running: Option<Running>,
}

/// 원본 `prompts/system/btw-handoff.md`.
const HANDOFF_TEMPLATE: &str = include_str!("../../prompts/btw-handoff.md");

thread_local! {
    /// `/btw-handoff`가 만든, 쉬는 실행기가 곧바로 한 턴으로 돌릴 메시지.
    static PENDING: RefCell<Option<Message>> = const { RefCell::new(None) };
    static CONTAINER: Rc<RefCell<Container>> = Rc::new(RefCell::new(Container::new()));
    static ACTIVE: RefCell<Option<Request>> = const { RefCell::new(None) };
}

/// 상태줄 위에 놓을 패널 자리(원본 `btwContainer`).
pub fn container() -> ComponentRef {
    CONTAINER.with(|c| c.clone())
}

pub fn is_open() -> bool {
    ACTIVE.with(|a| a.borrow().is_some())
}

/// 원본 `sanitizeBtwError`: 제어·방향 문자를 정리하고 공백을 접어 4 KiB까지.
fn sanitize_error(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .filter(|c| !matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'))
        .map(|c| if matches!(c, '\u{0}'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}' | '\u{7f}') { ' ' } else { c })
        .collect();
    let folded = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_utf8(if folded.is_empty() { "Side-chat request failed." } else { &folded }, MAX_ERROR_BYTES).to_string()
}

fn spawn_turn(request: &mut Request, question: &str) {
    let (tx, rx) = unbounded_channel();
    let cancel = Cancel::new();
    let (seam, context) = build_request(request.seam.clone(), &request.history, &request.exchanges, question, &request.session_id);
    let (done_tx, delta_tx, cancel_task) = (tx.clone(), tx, cancel.clone());
    tokio::spawn(async move {
        let result = ask(seam, context, cancel_task, move |d| {
            let _ = delta_tx.send(Msg::Delta(d.to_string()));
        })
        .await;
        let _ = done_tx.send(Msg::Done(result));
    });
    request.running = Some(Running { rx, cancel, question: question.to_string() });
}

fn accept_question(app: &App, question: &str) -> bool {
    if question.len() <= MAX_QUESTION_BYTES {
        return true;
    }
    app.shared.chat.borrow_mut().show_error(&format!("/btw questions are limited to {MAX_QUESTION_BYTES} UTF-8 bytes."));
    false
}

/// `/btw [질문]`(원본 `BtwController.start`).
pub fn start(app: &mut App, rt: &Runtime, question: &str) {
    if is_open() {
        app.shared.chat.borrow_mut().show_status("A /btw chat is already open. Type a follow-up or press Esc to return to the main chat.");
        return;
    }
    let question = question.trim();
    if question.is_empty() {
        app.shared.chat.borrow_mut().show_status("Usage: /btw <question>");
        return;
    }
    if !accept_question(app, question) {
        return;
    }
    if rt.cfg.model.id.is_empty() {
        app.shared.chat.borrow_mut().show_error("No active model available for /btw.");
        return;
    }
    let seam = BtwSeam { model: rt.cfg.model.clone(), options: rt.cfg.options.clone(), system_prompt: rt.cfg.system_prompt.clone(), stream_fn: rt.cfg.stream_fn.clone() };
    let (entries, session_id) = match rt.session.as_ref() {
        Some(s) => (s.get_branch(None).into_iter().map(|e| e.raw.clone()).collect::<Vec<_>>(), s.session_id().to_string()),
        None => (Vec::new(), String::new()),
    };
    let history = project_visible_text(&entries, false);
    let panel = Panel::new(question, CONTAINER.with(|c| c.clone()));
    let mut request = Request { panel, seam, session_id, history, exchanges: Vec::new(), running: None };
    spawn_turn(&mut request, question);
    ACTIVE.with(|a| *a.borrow_mut() = Some(request));
    app.dirty.set(true);
}

/// 원본 `#closeActiveRequest`: 패널을 치우고 도는 요청을 끊고 입력창을 비운다.
pub fn close(app: &mut App) {
    let Some(request) = ACTIVE.with(|a| a.borrow_mut().take()) else { return };
    if let Some(running) = &request.running {
        running.cancel.cancel();
    }
    CONTAINER.with(|c| c.borrow_mut().clear());
    app.editor.borrow_mut().inner.set_text("");
    app.dirty.set(true);
}

/// 후속 질문(원본 `submitFollowUp`). 받아들였으면 `true`.
fn follow_up(app: &mut App, text: &str) -> bool {
    let busy = ACTIVE.with(|a| a.borrow().as_ref().is_some_and(|r| r.running.is_some()));
    if busy {
        app.shared.chat.borrow_mut().show_status("The /btw chat is still answering. Wait for it to finish.");
        return false;
    }
    let text = text.trim();
    if text.is_empty() || !accept_question(app, text) {
        return false;
    }
    ACTIVE.with(|a| {
        if let Some(request) = a.borrow_mut().as_mut() {
            request.panel.begin_turn(text);
            spawn_turn(request, text);
        }
    });
    app.dirty.set(true);
    true
}

/// 입력창 동작을 가로챈다(원본 `input-controller.ts` 560·587·1019): 패널이 열려 있으면 Esc·Ctrl+C는 닫고, `/`가 아닌 제출은 후속 질문이다.
pub fn intercept(app: &mut App, action: &Action) -> Option<Flow> {
    if !is_open() {
        return None;
    }
    match action {
        Action::Escape | Action::Clear => {
            close(app);
            Some(Flow::Continue)
        }
        Action::Submit(text) => {
            let text = text.trim();
            if text.is_empty() {
                return Some(Flow::Continue);
            }
            if text.starts_with('/') {
                return None;
            }
            // #8065: `/btw` side chat takes text only — refuse attached/referenced images and
            // preserve the composer draft so the user can close /btw or remove `[image N]`.
            if app.reject_images_for_btw(text) {
                return Some(Flow::Continue);
            }
            if follow_up(app, text) {
                app.editor.borrow_mut().inner.set_text("");
            }
            Some(Flow::Continue)
        }
        _ => None,
    }
}

/// 이벤트 루프가 돌 때마다 답 조각을 패널에 반영한다(원본 `onTextDelta`·`#runRequest`의 끝 처리).
pub fn poll(app: &mut App) {
    let changed = ACTIVE.with(|a| {
        let mut slot = a.borrow_mut();
        let Some(request) = slot.as_mut() else { return false };
        let Some(running) = request.running.as_mut() else { return false };
        let mut changed = false;
        let mut finished: Option<Result<String, String>> = None;
        while let Ok(msg) = running.rx.try_recv() {
            match msg {
                Msg::Delta(d) => {
                    let joined = format!("{}{d}", request.panel.current.answer);
                    request.panel.current.answer = truncate_utf8(&joined, MAX_ANSWER_BYTES).to_string();
                    changed = true;
                }
                Msg::Done(result) => {
                    finished = Some(result);
                    break;
                }
            }
        }
        if changed && finished.is_none() {
            request.panel.rebuild();
        }
        if let Some(result) = finished {
            let question = running.question.clone();
            request.running = None;
            match result {
                Ok(reply) => {
                    request.exchanges.push((question, reply.clone()));
                    request.exchanges = bound_exchanges(std::mem::take(&mut request.exchanges));
                    if !reply.is_empty() {
                        request.panel.set_answer(&reply);
                    }
                    request.panel.mark(State::Complete, None);
                }
                Err(_) => request.panel.mark(State::Error, Some(sanitize_error("Side-chat request failed."))),
            }
            changed = true;
        }
        changed
    });
    if changed {
        app.dirty.set(true);
    }
}

/// 원본 `renderBtwHandoffMessage`: 질문·답을 그대로, 곁대화 어디에도 없는 무작위 nonce로 감싼다.
fn render_handoff(exchanges: &[(String, String)]) -> String {
    let mut nonce = uuid::Uuid::new_v4().simple().to_string()[..16].to_string();
    while exchanges.iter().any(|(q, a)| q.contains(&nonce) || a.contains(&nonce)) {
        nonce = uuid::Uuid::new_v4().simple().to_string()[..16].to_string();
    }
    let attribute = format!("nonce=\"{nonce}\"");
    let mut parts = vec![HANDOFF_TEMPLATE.replace("{{nonce}}", &nonce).trim_end().to_string()];
    for (question, answer) in exchanges {
        parts.extend([format!("<btw-question {attribute}>"), question.clone(), format!("</btw-question {attribute}>")]);
        parts.extend([format!("<btw-answer {attribute}>"), answer.clone(), format!("</btw-answer {attribute}>")]);
    }
    parts.push(format!("</btw-handoff {attribute}>"));
    parts.join("\n")
}

/// `/btw-handoff`(원본 `BtwController.handoff`, 쉬는 중인 경로): 끝난 곁대화를 본 세션에 `btw-handoff` 메시지 하나로 넘긴다.
pub fn handoff(app: &mut App, args: &str) {
    if !args.trim().is_empty() {
        app.shared.chat.borrow_mut().show_status("Usage: /btw-handoff (takes no arguments)");
        return;
    }
    enum Check {
        Closed,
        Busy,
        Empty,
        Ready(Vec<(String, String)>),
    }
    let check = ACTIVE.with(|a| match a.borrow().as_ref() {
        None => Check::Closed,
        Some(r) if r.running.is_some() => Check::Busy,
        Some(r) if r.exchanges.is_empty() => Check::Empty,
        Some(r) => Check::Ready(r.exchanges.clone()),
    });
    let exchanges = match check {
        Check::Closed => return app.shared.chat.borrow_mut().show_status("No /btw chat is open."),
        Check::Busy => return app.shared.chat.borrow_mut().show_status("The /btw chat is still answering. Wait for it to finish, then hand it off."),
        Check::Empty => return app.shared.chat.borrow_mut().show_status("This /btw chat has no completed answer to hand off."),
        Check::Ready(e) => e,
    };
    // 패널은 치우고 상태는 버린다(원본은 본 세션이 받을 때까지 보관하지만 이 구현은 곧바로 한 턴으로 돌린다).
    ACTIVE.with(|a| *a.borrow_mut() = None);
    CONTAINER.with(|c| c.borrow_mut().clear());
    let count = exchanges.len();
    let t = theme();
    let label = format!(" ({count} {})", if count == 1 { "exchange" } else { "exchanges" });
    {
        let mut chat = app.shared.chat.borrow_mut();
        chat.add(spacer());
        chat.add(Rc::new(RefCell::new(Text::new(format!("{}{}", t.fg(ThemeColor::Accent, "Handed off /btw side chat"), t.fg(ThemeColor::Dim, &label)), 1, 0, None))));
    }
    let message = Message::User(UserMessage { provider_payload: None,
        content: UserContent::Text(render_handoff(&exchanges)),
        synthetic: None,
        custom: Some(Box::new(CustomMeta { custom_type: "btw-handoff".into(), display: true, details: Some(serde_json::json!({"exchangeCount": count})) })),
        attribution: Some("user".into()),
        timestamp: gjc_core::now_ms(),
    });
    PENDING.with(|p| *p.borrow_mut() = Some(message));
    app.dirty.set(true);
}

/// `handoff`가 만든 메시지(실행기가 쉴 때 한 번 가져간다).
pub fn take_pending() -> Option<Message> {
    PENDING.with(|p| p.borrow_mut().take())
}

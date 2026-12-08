//! `/goal`(원본 `slash-commands/builtin-registry.ts` 1139의 `handleTui`와 `controllers/goal-mode-controller.ts`의 `handleCommand`·`#dispatchSubcommand`·
//! `#openMenu`·`#showDetails`·`#pause`·`#resume`·`#drop`·`#set`·`scheduleContinuation`).
//!
//! 상태 전이는 호스트와 같은 `GoalHandle`(`goal.rs`)을 쓴다. `goal` 도구는 이 재구현에서 항상 도구 목록에 있어 원본의 도구 목록 전환
//! (`setActiveToolsByName`)이 필요 없다. 상태줄 표시는 `refresh_status`가 `GoalHandle`을 읽어 채운다.
//!
//! 다른 점: 재개 뒤 800ms 이어가기(`scheduleContinuation`)는 원본이 `goal-continuation` 사용자 정의 메시지(표시 안 함)로 보내지만 여기서는 실행기의
//! 이어가기 실행(`Start::Continuation`)이 쓰는 developer 메시지다. 이어가기 타이머는 재개에만 있다(실행 뒤 이어가기는 기존 `run_session`의 것).

use std::cell::Cell;
use std::time::{Duration, Instant};

use gjc_core::message::{CustomMeta, Message, UserContent, UserMessage};

use super::app::TuiPort;
use super::driver::App;
use crate::goal::{ModeState, Status};
use crate::runtime::Runtime;

const SUBCOMMANDS: [&str; 5] = ["set", "show", "pause", "resume", "drop"];
const CONTINUATION_DELAY: Duration = Duration::from_millis(800);

thread_local! {
    /// 목표 시작 프롬프트는 제목을 요청하지 않는다(원본은 `startPendingSubmission`이라 입력 제출 경로의 제목 생성을 지나지 않는다).
    static SKIP_TITLE: Cell<bool> = const { Cell::new(false) };
    /// 이어가기 기한(원본 `#continuationTimer`).
    static DUE: Cell<Option<Instant>> = const { Cell::new(None) };
    /// 타이머가 연 이어가기 실행이 돌고 있다(원본 `#continuationTurnInFlight`).
    static IN_FLIGHT: Cell<bool> = const { Cell::new(false) };
    /// 도구 없이 끝난 이어가기 다음에는 사용자가 말하기 전까지 이어가지 않는다(원본 `#suppressNextContinuation`).
    static SUPPRESS: Cell<bool> = const { Cell::new(false) };
    /// 완료된 목표 정리(`exit_if_exiting`)가 중복 실행되지 않도록 하는 단일 진입 가드(`1ccd33991b`).
    static COMPLETED_EXIT_IN_FLIGHT: Cell<bool> = const { Cell::new(false) };
}

/// Complete a goal that reached `exiting` state at most once even if `agent_end` and the next
/// user-input boundary both observe `exiting` before it clears (`1ccd33991b`).
pub fn exit_completed_goal_once(app: &mut App, rt: &mut Runtime) -> bool {
    let is_exiting = rt.goal.state().is_some_and(|s| s.exiting);
    if !is_exiting || COMPLETED_EXIT_IN_FLIGHT.replace(true) {
        return false;
    }
    let exited = rt.goal.exit_if_exiting();
    if exited {
        DUE.set(None);
        SUPPRESS.set(false);
        flush(app, rt);
        app.refresh_status(rt);
    }
    COMPLETED_EXIT_IN_FLIGHT.set(false);
    exited
}

/// 원본 `scheduleContinuation`: 쉬는 상태가 되었을 때(실행 끝·시작·재개·새 목표) 부른다. 이어가기 실행이 방금 끝났으면 억제 여부도 정한다.
pub fn schedule(app: &mut App, rt: &mut Runtime) {
    DUE.set(None);
    if IN_FLIGHT.replace(false) {
        SUPPRESS.set(!rt.last_run_had_tools());
    }
    if exit_completed_goal_once(app, rt) {
        return;
    }
    let active = rt.goal.state().is_some_and(|s| s.enabled && s.goal.status == Status::Active);
    if rt.plan.enabled()
        || SUPPRESS.get()
        || !active
        || app.pending_input.is_some()
        || !app.pending_images.is_empty()
        || !app.editor.borrow().inner.get_text().trim().is_empty()
    {
        return;
    }
    DUE.set(Some(Instant::now() + CONTINUATION_DELAY));
}

/// 직전에 `/goal`이 낸 프롬프트면 제목 요청을 건너뛴다(한 번 읽으면 지운다).
pub fn take_skip_title() -> bool {
    SKIP_TITLE.replace(false)
}

/// 원본 `onUserSubmission`.
pub fn on_user_submission() {
    SUPPRESS.set(false);
}

/// 원본 `parseGoalSubcommand`.
fn parse(args: &str) -> (Option<&'static str>, String) {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return (None, String::new());
    }
    let (first, rest) = match trimmed.split_once(char::is_whitespace) {
        Some((f, r)) => (f, r.trim().to_string()),
        None => (trimmed, String::new()),
    };
    let lower = first.to_lowercase();
    match SUBCOMMANDS.iter().find(|s| **s == lower) {
        Some(sub) => (Some(sub), rest),
        None => (None, trimmed.to_string()),
    }
}

/// 원본 `goalStatusObjective`: 제어 문자(탭·줄바꿈 제외)를 지운다.
fn visible(objective: &str) -> String {
    let stripped = gjc_core::sanitize_text(objective);
    stripped.chars().filter(|c| !matches!(*c, '\u{0}'..='\u{8}' | '\u{b}'..='\u{1f}' | '\u{7f}'..='\u{9f}')).collect()
}

/// 원본 `formatDuration`(`slash-commands/helpers/format.ts`).
fn format_duration(ms: u64) -> String {
    let seconds = (ms as f64 / 1000.0).round() as u64;
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let minutes = (seconds as f64 / 60.0).round() as u64;
    if minutes < 60 {
        return format!("{minutes}m");
    }
    let hours = (minutes as f64 / 60.0).round() as u64;
    if hours < 48 {
        return format!("{hours}h");
    }
    format!("{}d", (hours as f64 / 24.0).round() as u64)
}

/// 원본 `Number.prototype.toLocaleString()`(en-US).
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn paused_state(rt: &Runtime) -> Option<ModeState> {
    rt.goal.state().filter(|s| !s.enabled && s.goal.status == Status::Paused)
}

fn enabled(rt: &Runtime) -> bool {
    rt.goal.state().is_some_and(|s| s.enabled)
}

fn flush(app: &App, rt: &mut Runtime) {
    let mut port = TuiPort { shared: app.shared.clone() };
    rt.flush_goal_effects(&mut port);
}

/// 재개 뒤 이어가기 기한이 지났고 조건이 맞으면 이어가기 메시지(원본 타이머 콜백).
pub fn take_due_continuation(app: &mut App, rt: &mut Runtime) -> Option<Message> {
    if exit_completed_goal_once(app, rt) {
        return None;
    }
    let due = DUE.get()?;
    if Instant::now() < due {
        return None;
    }
    DUE.set(None);
    let active = rt.goal.state().is_some_and(|s| s.enabled && s.goal.status == Status::Active);
    if !active
        || rt.plan.enabled()
        || app.pending_input.is_some()
        || !app.pending_images.is_empty()
        || !app.editor.borrow().inner.get_text().trim().is_empty()
    {
        return None;
    }
    let prompt = rt.goal.continuation_prompt()?;
    IN_FLIGHT.set(true);
    // 원본 `startPendingSubmission({customType: "goal-continuation", display: false})` → `promptCustomMessage`(attribution 기본 `agent`).
    Some(Message::User(UserMessage { provider_payload: None,
        content: UserContent::Text(prompt),
        synthetic: None,
        custom: Some(Box::new(CustomMeta { custom_type: "goal-continuation".into(), display: false, details: None })),
        attribution: Some("agent".into()),
        timestamp: gjc_core::now_ms(),
    }))
}

/// `/goal [set|show|pause|resume|drop|<목표>]`. 돌려준 글이 있으면 그 프롬프트로 실행을 연다(원본 `inputCallback(startPendingSubmission)`).
pub async fn handle(app: &mut App, rt: &mut Runtime, args: &str) -> Option<String> {
    if rt.plan.enabled() {
        app.shared.chat.borrow_mut().show_warning("Exit plan mode first.");
        return None;
    }
    if !gjc_session::Settings::load(&app.paths, &app.cwd).get_bool("goal.enabled").unwrap_or(true) {
        app.shared.chat.borrow_mut().show_warning("Goal mode is disabled. Enable it in settings (goal.enabled).");
        return None;
    }
    let (sub, rest) = parse(args);
    let out = dispatch(app, rt, sub, rest).await;
    flush(app, rt);
    app.refresh_status(rt);
    if out.is_none() {
        schedule(app, rt);
    }
    out
}

async fn dispatch(app: &mut App, rt: &mut Runtime, sub: Option<&str>, rest: String) -> Option<String> {
    match sub {
        Some("set") => return set(app, rt, &rest).await,
        Some("show") => show(app, rt),
        Some("pause") => pause(app, rt),
        Some("resume") => resume(app, rt),
        Some("drop") => drop_goal(app, rt).await,
        _ => {
            if enabled(rt) {
                if !rest.is_empty() {
                    app.shared.chat.borrow_mut().show_status("Goal mode is already active. Use /goal to manage it, or /goal drop to start over.");
                    return None;
                }
                menu(app, rt, true).await;
            } else if paused_state(rt).is_some() {
                if !rest.is_empty() {
                    app.shared.chat.borrow_mut().show_warning("Resume the current goal first, or drop it before setting a new objective.");
                    return None;
                }
                menu(app, rt, false).await;
            } else {
                let objective = if rest.is_empty() { app.hook_editor("Goal objective").await.map(|t| t.trim().to_string()) } else { Some(rest) };
                return objective.filter(|o| !o.is_empty()).and_then(|o| start(app, rt, o));
            }
        }
    }
    None
}

/// 원본 `#startFromObjective`: 목표를 만들고 그 목표로 첫 실행을 연다.
fn start(app: &mut App, rt: &mut Runtime, objective: String) -> Option<String> {
    match rt.goal.create(&objective) {
        Ok(_) => {
            on_user_submission();
            SKIP_TITLE.set(true);
            Some(objective)
        }
        Err(e) => {
            app.shared.chat.borrow_mut().show_error(&e);
            None
        }
    }
}

async fn menu(app: &mut App, rt: &mut Runtime, active: bool) {
    let Some(state) = rt.goal.state() else { return };
    let text = visible(&state.goal.objective);
    let summary = if text.chars().count() > 48 { format!("{}…", text.chars().take(47).collect::<String>()) } else { text };
    let (title, options) = if active {
        (format!("Goal: {summary} ({})", state.goal.status.as_str()), vec!["Show details", "Pause", "Drop"])
    } else {
        (format!("Goal paused: {summary}"), vec!["Resume", "Show details", "Drop"])
    };
    match app.hook_select(&title, options.into_iter().map(String::from).collect()).await.as_deref() {
        Some("Show details") => show(app, rt),
        Some("Pause") => pause(app, rt),
        Some("Resume") => resume(app, rt),
        Some("Drop") => drop_goal(app, rt).await,
        _ => {}
    }
}

fn show(app: &mut App, rt: &Runtime) {
    let Some(state) = rt.goal.state() else {
        return app.shared.chat.borrow_mut().show_status("No goal set.");
    };
    let goal = &state.goal;
    let text = [
        format!("Objective: {}", visible(&goal.objective)),
        format!("Status: {}{}", goal.status.as_str(), if state.enabled { "" } else { " (paused)" }),
        format!("Tokens used: {}", grouped(goal.tokens_used)),
        format!("Time spent: {}", format_duration(goal.time_used_seconds * 1000)),
    ]
    .join("\n");
    app.shared.chat.borrow_mut().show_status(&text);
}

fn pause(app: &mut App, rt: &mut Runtime) {
    if !enabled(rt) {
        return app.shared.chat.borrow_mut().show_warning("No active goal to pause.");
    }
    match rt.goal.pause() {
        Ok(_) => {
            DUE.set(None);
            app.shared.chat.borrow_mut().show_status("Goal mode paused.");
        }
        Err(e) => app.shared.chat.borrow_mut().show_error(&e),
    }
}

fn resume(app: &mut App, rt: &mut Runtime) {
    if paused_state(rt).is_none() {
        return app.shared.chat.borrow_mut().show_warning("No paused goal to resume.");
    }
    match rt.goal.resume() {
        Ok(_) => {
            app.shared.chat.borrow_mut().show_status("Goal mode resumed.");
            SUPPRESS.set(false);
        }
        Err(e) => app.shared.chat.borrow_mut().show_error(&e),
    }
}

async fn drop_goal(app: &mut App, rt: &mut Runtime) {
    if !enabled(rt) && paused_state(rt).is_none() {
        return app.shared.chat.borrow_mut().show_warning("No goal to drop.");
    }
    if !app.hook_confirm("Drop goal?", "This removes the goal record. Accumulated usage stays in the session log.").await {
        return;
    }
    rt.goal.drop_goal();
    DUE.set(None);
    app.shared.chat.borrow_mut().show_status("Goal dropped.");
}

/// 원본 `#set`: 쉬는 중 목표가 있으면 바꾸고(이미 활성이면 교체), 없으면 새로 시작한다.
async fn set(app: &mut App, rt: &mut Runtime, rest: &str) -> Option<String> {
    if !enabled(rt) && paused_state(rt).is_some() {
        app.shared.chat.borrow_mut().show_warning("Resume the current goal first, or drop it before setting a new objective.");
        return None;
    }
    let objective = if rest.trim().is_empty() { app.hook_editor("Goal objective").await?.trim().to_string() } else { rest.trim().to_string() };
    if objective.is_empty() {
        return None;
    }
    if enabled(rt) {
        // 원본 `#replaceFromObjective`: 목표 하나를 새 목표로 바로 바꾼다.
        return match rt.goal.replace(&objective) {
            Ok(_) => {
                on_user_submission();
                SKIP_TITLE.set(true);
                Some(objective)
            }
            Err(e) => {
                app.shared.chat.borrow_mut().show_error(&e);
                None
            }
        };
    }
    start(app, rt, objective)
}

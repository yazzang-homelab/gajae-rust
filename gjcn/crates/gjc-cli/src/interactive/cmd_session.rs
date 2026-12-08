//! 세션을 다루는 슬래시 명령(원본 `command-controller.ts`): `/clear`·`/new`·`/session`·`/compact`·`/copy`·`/export`·`/move`.
//!
//! 이식하지 않은 것(이유): `/session`의 LSP·MCP 연결 목록과 세션 메모리 통계(이 실행기에 해당 상태가 없다), 공급자 인증 출처 문구 중
//! `models.yml` 밖의 것, `/export` 뒤 브라우저 열기(헤드리스 환경).

use std::cell::RefCell;
use std::rc::Rc;

use gjc_session::ModelRegistry;
use gjc_session::auth_store::AuthDb;
use gjc_tui::components::{Spacer, Text};
use gjc_ui::theme_keys::ThemeColor;
use gjc_ui::theme_state::theme;

use super::driver::App;
use super::ownership_ui;
use crate::runtime::Runtime;

fn add_text(app: &App, text: String, px: usize, py: usize) {
    app.shared.chat.borrow_mut().add(Rc::new(RefCell::new(Text::new(text, px, py, None))));
}

fn add_spacer(app: &App) {
    app.shared.chat.borrow_mut().add(Rc::new(RefCell::new(Spacer::new(1))));
}

/// 원본 `#runNewSessionFlow`·`handleContextClearCommand`의 화면 쪽: 대화 영역을 비우고 성공 줄 하나를 둔다.
fn reset_chat(app: &mut App, rt: &Runtime, label: &str) {
    app.shared.chat.borrow_mut().reset();
    app.tui.reset_viewport_anchor_intent();
    app.shared.compaction_queue.borrow_mut().clear();
    app.shared.update_pending();
    app.status_data.borrow_mut().session.session_id = rt.session.as_ref().map(|s| s.session_id().to_string());
    let t = theme();
    add_text(app, t.fg(ThemeColor::Accent, &format!("{} {label}", t.status().success)), 1, 0);
    app.refresh_status(rt);
}

/// `/clear`(원본 `handleContextClearCommand`).
pub fn clear(app: &mut App, rt: &mut Runtime) {
    super::cmd_btw::close(app);
    rt.clear_context();
    app.bump_branch_generation(rt);
    app.shared.irc_ledger.borrow_mut().reset(false);
    reset_chat(app, rt, "Context cleared");
}

/// `/new`(원본 `handleClearCommand` → `newSession`).
pub async fn new_session(app: &mut App, rt: &mut Runtime) {
    super::cmd_btw::close(app);
    match rt.new_session(&app.paths, &app.thinking_label) {
        Ok(()) => {
            if let Some(s) = rt.session.as_mut()
                && let Err(refusal) = ownership_ui::attach_session_ownership(s, None).await
            {
                app.shared.chat.borrow_mut().show_error(&ownership_ui::refusal_message(&refusal));
            }
            app.sync_session_tracking(rt);
            app.shared.irc_ledger.borrow_mut().reset(true);
            reset_chat(app, rt, "New session started");
        }
        Err(e) => app.shared.chat.borrow_mut().show_error(&format!("Failed to start a new session: {e}")),
    }
}

/// `/drop`(원본 `handleDropCommand` → `#runNewSessionFlow({drop:true},"Session dropped")`): 새 세션을 열고 이전 세션 파일과 아티팩트 폴더를 지운다. 이미 없으면(ENOENT) 조용히 넘어간다.
pub async fn drop_session(app: &mut App, rt: &mut Runtime) {
    super::cmd_btw::close(app);
    let Some((file, session_id)) = rt.session.as_ref().filter(|s| !s.is_memory()).map(|s| (s.file().to_path_buf(), s.session_id().to_string())) else {
        app.shared.chat.borrow_mut().show_error("Nothing to drop (in-memory session)");
        return;
    };
    if let Err(e) = rt.new_session(&app.paths, &app.thinking_label) {
        app.shared.chat.borrow_mut().show_error(&format!("Failed to start a new session: {e}"));
        return;
    }
    if let Some(s) = rt.session.as_mut()
        && let Err(refusal) = ownership_ui::attach_session_ownership(s, None).await
    {
        app.shared.chat.borrow_mut().show_error(&ownership_ui::refusal_message(&refusal));
    }
    app.sync_session_tracking(rt);
    app.shared.irc_ledger.borrow_mut().reset(true);
    let ownership = ownership_ui::terminal_ownership();
    if let Err(e) = ownership_ui::delete_session_claimed(ownership, &file, &session_id).await {
        app.shared.chat.borrow_mut().show_error(&format!("Failed to drop session: {e}"));
        return;
    }
    reset_chat(app, rt, "Session dropped");
}

/// `/session delete`(원본 `handleSessionDeleteCommand` `selector-controller.ts` 2613): 확인 뒤 새 세션으로 갈아탄 다음 이전 세션 파일과 아티팩트를 지우고
/// 세션 선택기를 연다. 갈아탄 화면은 `/new`처럼 성공 줄 없이 대화를 비운다(`#detachActiveSessionBeforeDeletion`).
pub async fn session_delete(app: &mut App, rt: &mut Runtime) {
    let Some((file, session_id)) = rt.session.as_ref().filter(|s| !s.is_memory()).map(|s| (s.file().to_path_buf(), s.session_id().to_string())) else {
        app.shared.chat.borrow_mut().show_error("No session file to delete (in-memory session)");
        return;
    };
    if !file.exists() {
        app.shared.chat.borrow_mut().show_error("Session has not been saved yet");
        return;
    }
    let message = [
        "This permanently deletes only the current session transcript file and its artifacts directory.",
        "Other sessions and topic/history metadata are not deleted.",
        "You will be moved to a fresh session and returned to the session selector.",
    ]
    .join("\n");
    if !app.hook_confirm("Delete current session transcript and artifacts?", &message).await {
        app.shared.chat.borrow_mut().show_status("Delete cancelled");
        return;
    }
    super::cmd_btw::close(app);
    if let Err(e) = rt.new_session(&app.paths, &app.thinking_label) {
        app.shared.chat.borrow_mut().show_error(&format!("Failed to start a new session: {e}"));
        app.shared.chat.borrow_mut().show_status("Delete cancelled");
        return;
    }
    if let Some(s) = rt.session.as_mut()
        && let Err(refusal) = ownership_ui::attach_session_ownership(s, None).await
    {
        app.shared.chat.borrow_mut().show_error(&ownership_ui::refusal_message(&refusal));
    }
    app.sync_session_tracking(rt);
    app.shared.irc_ledger.borrow_mut().reset(true);
    app.shared.chat.borrow_mut().rebuild(&rt.display_items());
    app.status_data.borrow_mut().session.session_id = rt.session.as_ref().map(|s| s.session_id().to_string());
    app.refresh_status(rt);
    let ownership = ownership_ui::terminal_ownership();
    if let Err(e) = ownership_ui::delete_session_claimed(ownership, &file, &session_id).await {
        app.shared.chat.borrow_mut().show_error(&format!("Failed to delete session: {e}"));
        return;
    }
    app.shared.chat.borrow_mut().show_status("Current session transcript and artifacts deleted");
    app.show_session_selector(rt);
}

/// 자바스크립트 `toLocaleString()`(en-US): 천 단위 쉼표.
fn locale(n: u64) -> String {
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

/// 원본 `getProviderDetails`의 `formatEndpoint`: origin + 경로(끝 `/` 제거, 빈 경로는 `/`).
fn format_endpoint(base_url: &str) -> String {
    let Some((scheme, rest)) = base_url.split_once("://") else { return base_url.to_string() };
    let (authority, path) = rest.split_once('/').map_or((rest, ""), |(a, p)| (a, p));
    let path = path.split(['?', '#']).next().unwrap_or("").trim_end_matches('/');
    format!("{scheme}://{authority}/{path}")
}

/// 원본 `resolveProviderAuthMode`(oauth → api key → env api key → runtime/fallback → unknown)와 `Source` 설명(models.yml 덮어쓰기만).
fn auth_mode(app: &App, model: &gjc_core::Model) -> (String, Option<String>) {
    let rows = AuthDb::new(&app.paths.agent_db()).list_active(&model.provider).unwrap_or_default();
    if rows.iter().any(|r| r.kind == "oauth") {
        return ("oauth".into(), None);
    }
    if rows.iter().any(|r| r.kind == "api_key") {
        return ("api key".into(), None);
    }
    if gjc_session::models::provider_env_names(&model.provider).iter().any(|n| gjc_core::startup_env::credential_var(n).is_some()) {
        return ("env api key".into(), None);
    }
    match ModelRegistry::load(&app.paths) {
        Ok(reg) if reg.api_key(model).is_some() => ("runtime/fallback".into(), Some("config override (models.yml)".into())),
        _ => ("unknown".into(), None),
    }
}

/// `/session`·`/session info`(원본 `handleSessionCommand`).
pub fn session_info(app: &mut App, rt: &mut Runtime) {
    let t = theme();
    let dim = |s: &str| t.fg(ThemeColor::Dim, s);
    let st = rt.session_stats();
    let model = rt.cfg.model.clone();
    // 원본 `stats.sessionFile ?? "In-memory"`: 메모리 세션(`--no-session`)에는 파일이 없다.
    let file = rt.session.as_ref().filter(|s| !s.is_memory()).map_or_else(|| "In-memory".to_string(), |s| s.file().display().to_string());
    let id = rt.session.as_ref().map_or_else(String::new, |s| s.session_id().to_string());
    let mut info = format!("{}\n\n{} {file}\n{} {id}\n\n", t.bold("Session Info"), dim("File:"), dim("ID:"));
    info.push_str(&format!("\n{}\n{} {}\n", t.bold("Provider"), dim("Name:"), model.provider));
    let (mode, source) = auth_mode(app, &model);
    let mut fields = vec![("Model", model.id.clone()), ("API", model.api.as_str().to_string()), ("Auth", mode), ("Endpoint", format_endpoint(&model.base_url))];
    if let Some(src) = source {
        fields.push(("Source", src));
    }
    for (label, value) in fields {
        info.push_str(&format!("{} {value}\n", dim(&format!("{label}:"))));
    }
    info.push_str(&format!("\n{}\n", t.bold("Messages")));
    for (label, n) in [("User", st.user_messages), ("Assistant", st.assistant_messages), ("Tool Calls", st.tool_calls), ("Tool Results", st.tool_results), ("Total", st.total_messages)] {
        info.push_str(&format!("{} {n}\n", dim(&format!("{label}:"))));
    }
    info.push('\n');
    let active = if matches!(model.provider.as_str(), "deepseek" | "anthropic") { t.fg(ThemeColor::Success, "active") } else { dim("inactive") };
    info.push_str(&format!("{} {active} (setting: auto ({}))\n", dim("Append-Only:"), model.provider));
    info.push_str(&format!("{}\n", t.bold("Tokens")));
    info.push_str(&format!("{} {}\n{} {}\n", dim("Input:"), locale(st.input), dim("Output:"), locale(st.output)));
    if st.cache_read > 0 {
        info.push_str(&format!("{} {}\n", dim("Cache Read:"), locale(st.cache_read)));
    }
    if st.cache_write > 0 {
        info.push_str(&format!("{} {}\n", dim("Cache Write:"), locale(st.cache_write)));
    }
    info.push_str(&format!("{} {}\n", dim("Total:"), locale(st.input + st.output + st.cache_read + st.cache_write)));
    if st.cost > 0.0 {
        info.push_str(&format!("\n{}\n{} {:.4}\n", t.bold("Cost"), dim("Total:"), st.cost));
    }
    info.push_str(&format!("\n{}\n{}\n", t.bold("MCP Servers"), dim("None connected")));
    add_spacer(app);
    add_text(app, info, 1, 0);
}

/// 원본 `handleCompactCommand`/`executeCompaction`: 압축하는 동안 상태 영역에 로더를 두고 Esc로 취소한다.
/// 사용자 지침(`/compact <지침>`)은 요약 요청 글 끝의 `Additional focus`로 간다.
pub async fn compact(app: &mut App, rt: &mut Runtime, instructions: Option<String>) -> Option<String> {
    if rt.session_message_entries() < 2 {
        app.shared.chat.borrow_mut().show_warning("Nothing to compact (no messages yet)");
        return None;
    }
    add_spacer(app);
    let loader = app.shared.make_loader("Compacting context... (esc to cancel)", false);
    app.shared.status.borrow_mut().add_child(loader.clone());
    *app.shared.loader.borrow_mut() = Some(loader);
    app.begin_run();
    // 압축이 도는 동안 입력은 압축 대기열로 간다(원본 `session.isCompacting`).
    app.shared.compacting.set(true);
    app.update_chrome();
    let before = rt.session.as_ref().map_or(0, |s| s.entries().len());
    let cancel = app.cancel.clone();
    let result = app.drive(rt.compact_now_result(instructions.as_deref(), &cancel)).await;
    app.shared.compacting.set(false);
    app.update_chrome();
    app.shared.clear_loader();
    app.end_run(rt);
    // 원본 `executeCompaction` 끝의 `flushCompactionQueue`: 맨 앞 항목은 새 프롬프트로, 나머지는 줄에 세운다. 취소·실패여도 흘려보낸다.
    // 새 프롬프트의 첫 steering 조회는 비워 둔다: 원본은 프롬프트를 시작한 뒤에 나머지를 세워서 steer가 그 차례가 끝난 뒤에야 나간다.
    let queued = match app.shared.flush_compaction_queue(true) {
        Some(first) => {
            let mut q = super::app::lock(&app.shared.queues);
            q.skip_initial_steering_poll = q.has_visible_steer();
            Some(first)
        }
        None => app.take_queued(),
    };
    use crate::maintain::ManualFailure;
    if let Err(failure) = &result {
        // 원본 `session.compact`의 오류: 취소는 `CompactionCancelledError`, 압축할 것이 없으면 "Nothing to compact (session too small)".
        let text = match failure {
            ManualFailure::Aborted => "Compaction cancelled".to_string(),
            ManualFailure::Skipped => "Compaction failed: Nothing to compact (session too small)".to_string(),
            ManualFailure::Failed(m) => format!("Compaction failed: {m}"),
        };
        app.shared.chat.borrow_mut().show_error(&text);
    } else if let Some(s) = rt.session.as_ref() {
        let added = s.entries().iter().skip(before).rev().find(|e| e.kind == "compaction");
        if let Some(e) = added {
            let text = |k: &str| e.raw.get(k).and_then(serde_json::Value::as_str).map(str::to_string);
            let tokens = e.raw.get("tokensBefore").and_then(serde_json::Value::as_u64).unwrap_or(0);
            app.shared.chat.borrow_mut().compaction_summary(&text("summary").unwrap_or_default(), text("shortSummary").as_deref(), tokens);
        }
    }
    app.refresh_status(rt);
    queued
}

/// `/handoff [초점]`(원본 `handleHandoffCommand` `command-controller.ts` 1722 → `AgentSession.handoff`): 지금 대화로 핸드오프 문서를 만들고
/// 그 문서를 첫 메시지로 둔 새 세션으로 갈아탄다. 만드는 동안 상태 영역에 로더를 두고 Esc로 취소한다. 실패하면 지금 세션은 그대로다.
pub async fn handoff(app: &mut App, rt: &mut Runtime, args: &str) {
    if rt.session_message_entries() < 2 {
        app.shared.chat.borrow_mut().show_warning("Nothing to hand off (no messages yet)");
        return;
    }
    let instructions = args.trim();
    let instructions = (!instructions.is_empty()).then_some(instructions);
    let loader = app.shared.make_loader("Generating handoff… (esc to cancel)", false);
    app.shared.status.borrow_mut().add_child(loader.clone());
    *app.shared.loader.borrow_mut() = Some(loader);
    app.begin_run();
    let cancel = app.cancel.clone();
    let generated = app.drive(rt.generate_handoff(instructions, &cancel)).await;
    app.shared.clear_loader();
    app.end_run(rt);
    let document = match generated {
        Ok(Some(document)) => document,
        Ok(None) => {
            app.shared.chat.borrow_mut().show_error("Handoff cancelled");
            return;
        }
        Err(e) if e == "Handoff cancelled" => {
            app.shared.chat.borrow_mut().show_error(&e);
            return;
        }
        Err(e) => {
            app.shared.chat.borrow_mut().show_error(&format!("Handoff failed: {e}"));
            return;
        }
    };
    let level = app.thinking_label.clone();
    if let Err(e) = rt.commit_handoff(&app.paths, &level, &document) {
        app.shared.chat.borrow_mut().show_error(&format!("Handoff failed: {e}"));
        // 원본: 이미 만든 문서는 다시 쓸 수 있게 클립보드에 남긴다.
        if copy_to_clipboard(app, &document).is_ok() {
            app.shared.chat.borrow_mut().show_status("Handoff document preserved on clipboard; current session is unchanged.");
        }
        return;
    }
    if let Some(s) = rt.session.as_mut()
        && let Err(refusal) = ownership_ui::attach_session_ownership(s, None).await
    {
        app.shared.chat.borrow_mut().show_error(&ownership_ui::refusal_message(&refusal));
    }
    app.sync_session_tracking(rt);
    app.shared.irc_ledger.borrow_mut().reset(true);
    app.shared.compaction_queue.borrow_mut().clear();
    app.shared.update_pending();
    app.status_data.borrow_mut().session.session_id = rt.session.as_ref().map(|s| s.session_id().to_string());
    super::render_initial_messages(&app.shared.chat, rt);
    add_spacer(app);
    let t = theme();
    add_text(app, t.fg(ThemeColor::Accent, &format!("{} New session started with handoff context", t.status().success)), 1, 1);
    app.refresh_status(rt);
}

/// 자동 인계(`compaction.strategy: handoff`)로 실행기가 새 세션에 갈아탄 뒤: 상태줄의 세션을 고친다.
/// 대화 다시 그리기와 `Auto-handoff completed`는 갈아탄 자리에서 화면 포트가 했다(`TuiPort::session_replaced`).
pub async fn after_auto_handoff(app: &mut App, rt: &mut Runtime) {
    if let Some(s) = rt.session.as_mut()
        && let Err(refusal) = ownership_ui::attach_session_ownership(s, None).await
    {
        app.shared.chat.borrow_mut().show_error(&ownership_ui::refusal_message(&refusal));
    }
    app.sync_session_tracking(rt);
    app.shared.irc_ledger.borrow_mut().reset(true);
    app.status_data.borrow_mut().session.session_id = rt.session.as_ref().map(|s| s.session_id().to_string());
}

/// 갈아타기를 기다리며 미뤄 둔 알림을 화면에 낸다(인계 문서를 만들고도 갈아타지 못했으면 그 자리에서 그냥 낸다).
/// 압축 끝의 다시 짓기를 유지보수를 부른 자리가 넘기지 못했으면 여기서 세션으로 짓는다.
pub fn flush_after_handoff(app: &mut App, rt: &Runtime) {
    if app.shared.transcript_rebuild.borrow().is_some() {
        let mut port = super::app::TuiPort { shared: app.shared.clone() };
        crate::runtime::Port::sync_transcript(&mut port, &rt.display_items());
    }
    app.shared.flush_deferred_notices();
}

/// 값을 설정된 전송(`clipboard.transport`)으로 클립보드에 보낸다(원본 `copyToClipboard`, `crate::clipboard`).
pub(super) fn copy_to_clipboard(app: &mut App, text: &str) -> Result<crate::clipboard::Outcome, String> {
    let mut term = app.term.clone();
    // 원본 `emitOsc52`는 표준 출력이 터미널일 때만 쓴다. 대화형 모드는 늘 터미널이다.
    crate::clipboard::copy(&app.paths, &app.cwd, text, &mut |osc| {
        gjc_tui::terminal::Terminal::write(&mut term, osc);
        true
    })
}

/// `/copy`(원본 `#copyLastMessage`).
pub fn copy(app: &mut App, rt: &mut Runtime) {
    match rt.last_assistant_text() {
        Some(text) => {
            match copy_to_clipboard(app, &text) {
                Ok(_) => app.shared.chat.borrow_mut().show_status("Copied last agent message to clipboard"),
                Err(e) => app.shared.chat.borrow_mut().show_error(&e),
            }
        }
        None => app.shared.chat.borrow_mut().show_error("No agent messages to copy yet."),
    }
}

/// `/export [경로]`(원본 `handleExportCommand`).
pub fn export(app: &mut App, rt: &mut Runtime, text: &str) {
    let arg = text.split_whitespace().next();
    if matches!(arg, Some("--copy" | "clipboard" | "copy")) {
        app.shared.chat.borrow_mut().show_warning("Use /dump to copy the session to clipboard.");
        return;
    }
    let Some(session) = rt.session.as_ref() else {
        app.shared.chat.borrow_mut().show_error("Failed to export session: Cannot export in-memory session to HTML");
        return;
    };
    match crate::export_html::export_session_to_html_at(session, arg, None, None) {
        Ok(path) => app.shared.chat.borrow_mut().show_status(&format!("Session exported to: {path}")),
        Err(e) => app.shared.chat.borrow_mut().show_error(&format!("Failed to export session: {e}")),
    }
}

/// `/move <경로>`(원본 `handleMoveCommand`).
pub fn move_session(app: &mut App, rt: &mut Runtime, raw: &str) {
    let trimmed = raw.trim();
    let unquoted = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(trimmed);
    if unquoted.is_empty() {
        app.shared.chat.borrow_mut().show_error("Usage: /move <path>");
        return;
    }
    let expanded = match unquoted.strip_prefix('~').filter(|r| r.is_empty() || r.starts_with('/')) {
        Some(rest) => app.paths.home().join(rest.trim_start_matches('/')),
        None => std::path::PathBuf::from(unquoted),
    };
    let mut absolute = rt.cwd().to_path_buf();
    absolute.push(expanded);
    // `path.resolve`처럼 `.`·`..`를 글자로 접는다.
    let mut folded = std::path::PathBuf::new();
    for part in absolute.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                folded.pop();
            }
            other => folded.push(other.as_os_str()),
        }
    }
    match std::fs::metadata(&folded) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return app.shared.chat.borrow_mut().show_error(&format!("Not a directory: {}", folded.display())),
        Err(_) => return app.shared.chat.borrow_mut().show_error(&format!("Directory does not exist: {}", folded.display())),
    }
    rt.flush();
    if let Err(e) = rt.move_cwd(&app.paths, &folded) {
        app.shared.chat.borrow_mut().show_error(&format!("Move failed: {e}"));
        return;
    }
    app.cwd = folded.clone();
    app.status_data.borrow_mut().project_dir = folded.display().to_string();
    // 원본 `refreshSlashCommandState(resolvedPath)`: 새 폴더의 파일 명령과 파일 경로 자동완성으로 바꾼다.
    let settings = gjc_session::settings::Settings::load(&app.paths, &folded);
    app.file_commands = crate::file_commands::FileCommands::load(&app.paths, &folded, &settings);
    app.skill_commands = super::skill_cmd::resolve(crate::host::discover_skills(&app.paths, &folded), settings.get_bool("skills.enableSkillCommands") != Some(false));
    let provider = super::slash::provider(&app.skill_commands, &app.file_commands, &app.extension_commands, &folded.display().to_string());
    app.editor.borrow_mut().inner.set_autocomplete_provider(Some(provider));
    app.refresh_status(rt);
    let t = theme();
    add_spacer(app);
    add_text(app, t.fg(ThemeColor::Accent, &format!("{} Session moved to {}", t.status().success, folded.display())), 1, 1);
}

/// `/rename [제목]`(원본 `handleRenameCommand` → `setSessionName(title, "user")` → `#finishRename`). 제목이 없으면 대화의 사용자 메시지로
/// 숨은 모델 호출을 해 제목을 만든다(자동 제목과 같은 경로, 결과는 사용자 제목). 호출이 도는 동안 화면은 계속 돈다.
pub async fn rename(app: &mut App, rt: &mut Runtime, title: &str) {
    let name = if title.trim().is_empty() {
        let Some(input) = super::title::build_conversation_input(rt.history()) else {
            return app.shared.chat.borrow_mut().show_error("Nothing to summarize yet \u{2014} pass a title: /rename <title>");
        };
        let session_id = rt.session.as_ref().map(|s| s.session_id().to_string());
        let job = rt.title_job(&app.paths);
        let generated = app.drive(job.generate(super::title::prepare_outbound_text(&input))).await;
        // 기다리는 사이 세션이 바뀌었거나 대화가 달라졌으면 결과를 버린다(원본 `isSessionTitleGenerationCurrent`).
        let current = rt.session.as_ref().map(|s| s.session_id().to_string());
        if app.exiting || current != session_id || super::title::build_conversation_input(rt.history()).as_deref() != Some(input.as_str()) {
            return;
        }
        let Some(generated) = generated else {
            return app.shared.chat.borrow_mut().show_error("Could not generate a session title \u{2014} pass one: /rename <title>");
        };
        crate::host::sanitize_name(&generated)
    } else {
        crate::host::sanitize_name(title)
    };
    if name.is_empty() {
        app.shared.chat.borrow_mut().show_error("Session name cannot be empty.");
        return;
    }
    if let Some(s) = rt.session.as_mut()
        && let Err(e) = s.set_title(&name, "user")
    {
        app.shared.chat.borrow_mut().show_error(&ownership_ui::session_error_message(&e));
        return;
    }
    app.set_session_name(rt.session_name());
    app.shared.chat.borrow_mut().show_status(&format!("Session renamed to \"{name}\"."));
}

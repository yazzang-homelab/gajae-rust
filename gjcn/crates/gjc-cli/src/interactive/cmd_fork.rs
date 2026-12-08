//! `/fork`(원본 `selector-controller.ts`의 `showUserMessageSelector` 2084와 `AgentSession.branch` 32443).
//!
//! 지금 세션 파일의 사용자 메시지를 고르는 선택기(`gjc-ui`의 `UserMessageSelectorComponent`)를 열고, 고르면 그 메시지의 부모까지의 가지를
//! 새 세션 파일로 옮겨(`SessionManager::fork_branch`) 그 세션으로 갈아탄 뒤 고른 글을 입력창에 되돌린다(보내지 않는다).
//!
//! 이식하지 않은 것(이유): 확장 `session_before_branch`·`session_branch` 이벤트(확장 실행기가 없다), 진행 중 응답·압축·대기 제출을 이유로 한
//! 거절(`#forkBusyReason` — 이 구현에서 명령은 응답이 끝난 뒤에만 돈다), 사이드챗(`btw`) 닫기, 목표 이어가기 취소·재예약.
//! 원본이 새 세션 파일을 만든 뒤 하는 `title` 이어받기는 `fork_branch`가 하지 않는다(`prepareBranchedSession`은 제목을 이어받지 않는다).

use std::rc::Rc;

use gjc_session::session::SessionManager;
use gjc_tui::component::ComponentRef;
use gjc_tui::terminal::Terminal;
use gjc_ui::components::user_message_selector::{UserMessageItem, UserMessageSelector};
use serde_json::Value;

use super::driver::App;
use super::ownership_ui;
use super::selector::SelectorEvent;
use crate::runtime::Runtime;

/// 원본 `#extractUserMessageText`: 문자열이면 그대로, 배열이면 글 블록을 빈 문자열로 이어 붙인다.
fn user_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks.iter().filter(|b| b.get("type").and_then(Value::as_str) == Some("text")).filter_map(|b| b.get("text").and_then(Value::as_str)).collect(),
        _ => String::new(),
    }
}

/// 원본 `getUserMessagesForBranching`: 파일 순서대로 글이 있는 사용자 메시지.
fn branch_candidates(session: &SessionManager) -> Vec<UserMessageItem> {
    session
        .entries()
        .iter()
        .filter(|e| e.kind == "message")
        .filter_map(|e| {
            let message = e.field("message")?;
            if message.get("role").and_then(Value::as_str) != Some("user") {
                return None;
            }
            let text = user_text(message.get("content")?);
            (!text.is_empty()).then(|| UserMessageItem { id: e.id.clone(), text })
        })
        .collect()
}

impl App {
    /// 원본 `showUserMessageSelector`.
    pub fn show_fork_selector(&mut self, rt: &Runtime) {
        let Some(session) = rt.session.as_ref() else {
            self.shared.chat.borrow_mut().show_error("Fork requires a persisted session");
            return;
        };
        let items = branch_candidates(session);
        if items.is_empty() {
            self.shared.chat.borrow_mut().show_status("No messages to branch from");
            return;
        }
        let events = self.selector_events();
        let (e_sel, e_cancel) = (events.clone(), events);
        let term = self.term.clone();
        let selector = UserMessageSelector::new(
            items,
            Box::new(move |id| e_sel.borrow_mut().push_back(SelectorEvent::Select(id.to_string()))),
            Box::new(move || e_cancel.borrow_mut().push_back(SelectorEvent::Cancel)),
            Rc::new(move || Terminal::rows(&term.clone())),
        );
        let component: ComponentRef = Rc::new(std::cell::RefCell::new(selector));
        self.open_selector(
            component.clone(),
            component,
            Box::new(|app, ev| {
                app.close_selector();
                if let SelectorEvent::Select(id) = ev {
                    app.cmds.push_back(super::commands::Cmd::Fork(id));
                }
            }),
        );
    }
}

/// 고른 메시지로 가지를 쳐서 새 세션으로 갈아탄다(원본 `branch`와 선택기 `onSelect`의 뒷부분).
pub async fn fork(app: &mut App, rt: &mut Runtime, entry_id: &str) {
    let fail = |app: &App, msg: String| app.shared.chat.borrow_mut().show_error(&format!("Fork failed: {msg}"));
    super::cmd_btw::close(app);
    let Some(session) = rt.session.as_ref() else {
        fail(app, "No session".to_string());
        return;
    };
    let selected = session.entries().iter().find(|e| e.id == entry_id && e.kind == "message" && e.field("message").and_then(|m| m.get("role")).and_then(Value::as_str) == Some("user"));
    let Some(selected) = selected else {
        fail(app, "Invalid entry ID for branching".to_string());
        return;
    };
    let text = selected.field("message").and_then(|m| m.get("content")).map(user_text).unwrap_or_default();
    let parent = selected.parent_id.clone();
    let mut forked = match SessionManager::fork_branch(&app.paths, &app.cwd, session, parent.as_deref()) {
        Ok(f) => f,
        Err(e) => {
            fail(app, ownership_ui::session_error_message(&e));
            return;
        }
    };
    // 부모가 없는 첫 프롬프트: 원본 `prepareNewSession`처럼 새 세션 첫 엔트리(생각 수준·모델·서비스 티어)를 적는다.
    if parent.is_none() {
        let model_ref = format!("{}/{}", rt.cfg.model.provider, rt.cfg.model.id);
        let err_msg = if let Err(e) = forked.append_thinking_level_change(Some(&app.thinking_label)) {
            Some(ownership_ui::session_error_message(&e))
        } else if let Err(e) = forked.append_model_change(&model_ref, None) {
            Some(ownership_ui::session_error_message(&e))
        } else if let Err(e) = forked.append_service_tier_change(None) {
            Some(ownership_ui::session_error_message(&e))
        } else {
            None
        };
        if let Some(msg) = err_msg {
            let file = forked.file().to_path_buf();
            drop(forked);
            ownership_ui::discard_session_file_best_effort(&file);
            fail(app, msg);
            return;
        }
    }
    let file = forked.file().to_path_buf();
    let fork_id = forked.session_id().to_string();
    drop(forked);
    let ownership = ownership_ui::terminal_ownership();
    let claim = match ownership_ui::switch_target_admission(ownership, &fork_id).await {
        Ok(c) => c,
        Err(refusal) => {
            ownership_ui::discard_session_file_best_effort(&file);
            fail(app, ownership_ui::refusal_message(&refusal));
            return;
        }
    };
    if let Err(e) = rt.resume_session(&app.paths, &file) {
        if let Some(c) = claim {
            c.release();
        }
        ownership_ui::discard_session_file_best_effort(&file);
        fail(app, e);
        return;
    }
    if let Some(s) = rt.session.as_mut()
        && let Err(refusal) = ownership_ui::attach_session_ownership(s, claim).await
    {
        app.shared.chat.borrow_mut().show_error(&ownership_ui::refusal_message(&refusal));
    }
    app.sync_session_tracking(rt);
    app.shared.irc_ledger.borrow_mut().reset(true);
    app.shared.compaction_queue.borrow_mut().clear();
    app.shared.update_pending();
    app.shared.chat.borrow_mut().rebuild(&rt.display_items());
    super::pickers::sync_status(app, rt);
    app.editor.borrow_mut().inner.set_text(&text);
    app.shared.chat.borrow_mut().show_status("Forked to a new session; edit the selected prompt to continue");
}

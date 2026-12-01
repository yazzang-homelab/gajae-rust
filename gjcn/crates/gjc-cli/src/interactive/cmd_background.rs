//! `/background`(`/bg`)와 실행이 끝났을 때의 마무리(원본 `input-controller.ts`의 `handleBackgroundCommand`,
//! `event-controller.ts`의 `#handleAgentEnd`·`sendCompletionNotification`·`#runCompletionNotifyCommand`·`handleBackgroundEvent`).
//!
//! 백그라운드로 돌리면 화면을 멈추고(입력도 읽지 않는다) 질문 도구는 답할 화면이 없는 것으로 바꾼 뒤 자기 프로세스 그룹에
//! `SIGTSTP`를 보낸다. 셸에서 `bg`로 이어 돌다가 실행이 끝나고 줄 선 입력이 없으면 완료 알림을 보내고 끝낸다.

use std::io::Write;
use std::path::Path;

use gjc_core::message::{AssistantContent, AssistantMessage, Message, StopReason};
use serde_json::{Value, json};

use super::driver::App;
use super::app::lock;
use crate::runtime::Runtime;

const COMPLETION_NOTIFY_COMMAND_TIMEOUT_MS: u64 = 10_000;
const TEXTLESS_LENGTH_WARNING: &str = "Response ended with stopReason \"length\" before producing visible text or a tool call. Check the model's output and context token limits (maxTokens in models.yml) or lower the reasoning level (/reasoning), then retry.";
const TEXTLESS_INCOMPLETE_WARNING: &str = "Response ended before producing visible text or a tool call. See the provider diagnostic for the reason.";

/// 원본 `isTextlessLengthStop`.
fn is_textless_length_stop(message: Option<&AssistantMessage>) -> bool {
    message.is_some_and(|m| {
        m.stop_reason == StopReason::Length
            && !m.content.iter().any(|b| match b {
                AssistantContent::Text(t) => !t.text.trim().is_empty(),
                AssistantContent::ToolCall(_) => true,
                _ => false,
            })
    })
}

/// 원본 `completionNotifyDisabledByEnv`: `GJC_NOTIFY=off|0|false`.
fn notify_disabled_by_env() -> bool {
    std::env::var("GJC_NOTIFY").is_ok_and(|v| matches!(v.trim().to_lowercase().as_str(), "off" | "0" | "false"))
}

/// 원본 `truncate`(`sdk/bus/helpers.ts`): UTF-16 길이로 `max`를 넘으면 `max - 1`까지 자르고 `…`를 붙인다.
fn truncate_utf16(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if text.encode_utf16().count() <= max {
        return text.to_string();
    }
    let mut units = 0;
    let mut out = String::new();
    for c in text.chars() {
        units += c.len_utf16();
        if units > max - 1 {
            break;
        }
        out.push(c);
    }
    out.push('…');
    out
}

/// 원본 `summaryFromMessage`: 글 블록을 이어 붙여 다듬고 자른다.
fn summary_from_message(message: &AssistantMessage, max: usize) -> Option<String> {
    let joined: String = message.content.iter().filter_map(|b| if let AssistantContent::Text(t) = b { Some(t.text.as_str()) } else { None }).collect();
    let trimmed = joined.trim();
    (!trimmed.is_empty()).then(|| truncate_utf16(trimmed, max))
}

/// 원본 `cleanNotificationEnvValue`: NUL을 빼고 UTF-16 `max`까지 자른다.
fn clean_env(value: Option<&str>, max: usize) -> String {
    let Some(value) = value else { return String::new() };
    let mut units = 0;
    let mut out = String::new();
    for c in value.chars().filter(|c| *c != '\0') {
        units += c.len_utf16();
        if units > max {
            break;
        }
        out.push(c);
    }
    out
}

/// 점 경로로 설정 층(전역)에서 값을 찾는다(원본 `settings.getGlobal`).
fn layer_str<'a>(layer: &'a Value, path: &str) -> Option<&'a str> {
    if let Some(v) = layer.get(path).and_then(Value::as_str) {
        return Some(v);
    }
    path.split('.').try_fold(layer, |v, k| v.get(k)).and_then(Value::as_str)
}

/// 원본 `#runCompletionNotifyCommand`: 사용자(전역) 설정의 명령을 `/bin/sh -c`로 띄우고 10초 뒤에도 돌면 죽인다. 기다리지 않는다.
fn run_notify_command(command: &str, cwd: &Path, payload: &Value) {
    let field = |k: &str| payload.get(k).and_then(Value::as_str);
    let env = [
        ("GJC_NOTIFICATION_TYPE", clean_env(field("type"), 4000)),
        ("GJC_NOTIFICATION_TITLE", clean_env(field("title"), 500)),
        ("GJC_NOTIFICATION_BODY", clean_env(field("body"), 4000)),
        ("GJC_NOTIFICATION_CWD", clean_env(field("cwd"), 2000)),
        ("GJC_NOTIFICATION_SESSION_ID", clean_env(field("sessionId"), 500)),
        ("GJC_NOTIFICATION_SESSION_NAME", clean_env(field("sessionName"), 500)),
        ("GJC_NOTIFICATION_LAST_ASSISTANT_MESSAGE", clean_env(field("lastAssistantMessage"), 4000)),
        ("GJC_NOTIFICATION_STOP_REASON", clean_env(field("stopReason"), 100)),
        ("GJC_NOTIFICATION_JSON", clean_env(Some(&payload.to_string()), 8000)),
    ];
    let spawned = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .envs(env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    let Ok(mut child) = spawned else { return };
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(COMPLETION_NOTIFY_COMMAND_TIMEOUT_MS);
        loop {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) if std::time::Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(100)),
            }
        }
    });
}

impl App {
    /// 원본 `handleBackgroundCommand`.
    pub(super) fn handle_background_command(&mut self) {
        if self.backgrounded {
            self.shared.chat.borrow_mut().show_status("Background mode already enabled");
            return;
        }
        let queued = {
            let (steer, follow) = lock(&self.shared.queues).visible_lens();
            steer + follow + self.shared.compaction_queue.borrow().len()
        };
        if !self.shared.busy.get() && queued == 0 {
            self.shared.chat.borrow_mut().show_warning("Agent is idle; nothing to background");
            return;
        }
        if super::cmd_btw::is_open() {
            super::cmd_btw::close(self);
        }
        self.backgrounded = true;
        // 화면 없는 질문 맥락(원본 `createBackgroundUiContext`): 질문 도구가 바로 실패하게 한다.
        self.ask_ui.detach_ui();
        self.shared.clear_loader();
        self.shared.clear_retry_loader();
        self.tui.stop();
        let mut out = std::io::stdout();
        let _ = out.write_all(b"Background mode enabled. Run `bg` to continue in background.\n");
        let _ = out.flush();
        // SAFETY: `isatty`는 fd만 본다.
        if unsafe { libc::isatty(libc::STDOUT_FILENO) } == 0 {
            let _ = out.write_all(b"Backgrounding requires POSIX job control; continuing in foreground.\n");
            let _ = out.flush();
            return;
        }
        // SAFETY: 자기 프로세스 그룹에 신호를 보낼 뿐이다.
        unsafe {
            libc::kill(0, libc::SIGTSTP);
        }
    }

    /// 실행 하나가 끝난 뒤(원본 `#handleAgentEnd`의 끝부분과 `handleBackgroundEvent`): 텍스트 없는 길이 종료 경고, 완료 알림,
    /// 백그라운드면 줄 선 입력이 없을 때 끝낸다.
    pub(super) fn after_agent_end(&mut self, rt: &Runtime) {
        let stop_reason = self.shared.last_agent_end.borrow_mut().take();
        let last = rt.history().iter().rev().find_map(|m| if let Message::Assistant(a) = m { Some(a) } else { None });
        if !self.backgrounded && !matches!(stop_reason.as_deref(), Some("cancelled" | "maintenance")) && is_textless_length_stop(last) {
            let warning = if last.is_some_and(|m| m.error_message.is_some()) { TEXTLESS_INCOMPLETE_WARNING } else { TEXTLESS_LENGTH_WARNING };
            self.shared.chat.borrow_mut().show_warning(warning);
        }
        // 줄 선 입력이 있으면 다음 실행이 곧 이어진다(원본은 같은 에이전트 실행 안에서 이어 돌아 `agent_end`가 아직 오지 않는다).
        let queued = {
            let (steer, follow) = lock(&self.shared.queues).visible_lens();
            steer + follow
        };
        if queued > 0 {
            return;
        }
        self.send_completion_notification(rt, last);
        if self.backgrounded {
            self.exiting = true;
        }
    }

    /// 원본 `sendCompletionNotification`.
    fn send_completion_notification(&mut self, rt: &Runtime, last: Option<&AssistantMessage>) {
        if notify_disabled_by_env() {
            return;
        }
        let settings = gjc_session::Settings::load(&self.paths, rt.cwd());
        if settings.get_str("completion.notify") == Some("off") {
            return;
        }
        if last.is_some_and(|m| matches!(m.stop_reason, StopReason::Aborted | StopReason::Error)) {
            return;
        }
        let session_name = rt.session_name().filter(|n| !n.is_empty());
        let textless = is_textless_length_stop(last);
        let incomplete = if last.is_some_and(|m| m.error_message.is_some()) { "Response incomplete" } else { "Output limit reached" };
        let title = match (textless, &session_name) {
            (true, Some(n)) => format!("{n}: {incomplete}"),
            (true, None) => incomplete.to_string(),
            (false, Some(n)) => format!("{n}: Complete"),
            (false, None) => "Complete".to_string(),
        };
        let summary = last.and_then(|m| summary_from_message(m, 1000));
        let body = if textless {
            if last.is_some_and(|m| m.error_message.is_some()) { TEXTLESS_INCOMPLETE_WARNING.to_string() } else { TEXTLESS_LENGTH_WARNING.to_string() }
        } else {
            summary.clone().unwrap_or_else(|| "Complete".into())
        };
        let mut payload = json!({"type": "agent-turn-complete", "title": title, "body": body, "cwd": rt.cwd().to_string_lossy()});
        if let Some(id) = rt.session.as_ref().map(|s| s.session_id().to_string()) {
            payload["sessionId"] = json!(id);
        }
        if let Some(n) = &session_name {
            payload["sessionName"] = json!(n);
        }
        if let Some(s) = &summary {
            payload["lastAssistantMessage"] = json!(s);
        }
        if let Some(m) = last {
            payload["stopReason"] = serde_json::to_value(m.stop_reason).unwrap_or(Value::Null);
        }
        // 원본 `ringTerminalBell("complete")`: `notifications.terminalBell`(명시 없으면 macOS만)과 `bellOnComplete`가 켜져야 울린다.
        let bell_on = if settings.has_explicit("notifications.terminalBell") { settings.get_bool("notifications.terminalBell").unwrap_or(false) } else { cfg!(target_os = "macos") };
        if bell_on && settings.get_bool("notifications.bellOnComplete").unwrap_or(true) {
            let mut out = std::io::stdout();
            let _ = out.write_all(b"\x07");
            let _ = out.flush();
        }
        if self.backgrounded && !gjc_tui::terminal_capabilities::is_notification_suppressed(&gjc_tui::terminal_capabilities::process_env) {
            let info = gjc_tui::terminal_capabilities::resolve_terminal(&gjc_tui::terminal_capabilities::process_env, true);
            let mut out = std::io::stdout();
            let _ = out.write_all(info.format_notification(&title).as_bytes());
            let _ = out.flush();
        }
        if let Some(command) = layer_str(settings.global_layer(), "completion.notifyCommand").map(str::trim).filter(|c| !c.is_empty()) {
            run_notify_command(command, rt.cwd(), &payload);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_counts_utf16_units() {
        assert_eq!(truncate_utf16("abcdef", 4), "abc…");
        assert_eq!(truncate_utf16("abc", 3), "abc");
        assert_eq!(truncate_utf16("가나다라", 3), "가나…");
        assert_eq!(clean_env(Some("a\0bcd"), 2), "ab");
    }

    #[test]
    fn global_layer_lookup_accepts_nested_and_flat_keys() {
        let nested = json!({"completion": {"notifyCommand": "echo hi"}});
        let flat = json!({"completion.notifyCommand": "echo flat"});
        assert_eq!(layer_str(&nested, "completion.notifyCommand"), Some("echo hi"));
        assert_eq!(layer_str(&flat, "completion.notifyCommand"), Some("echo flat"));
    }
}

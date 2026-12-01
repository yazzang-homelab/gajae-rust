//! `/notify [on|off|status|health|test|recovery|setup]`(원본 `slash-commands/builtin-registry.ts` 904 `notify`의 `handle`,
//! 보고는 `sdk/bus/notification-service.ts`, 설정은 `sdk/bus/config.ts`; 본 로직은 `crate::notify`).
//!
//! 원본은 `handle`만 있어 TUI든 ACP든 같은 코드를 탄다. `on`/`off`는 `{prompt: command.text}`를 돌려줘 텍스트가
//! 프롬프트로 다시 들어가고, 세션에 등록된 `notify` 명령(`registerSdkOnlyNotificationCommand` 또는
//! notifications 확장의 `registerCommand("notify")`)이 받는다 — 사용자 메시지 블록이 채팅에 올라가고 경고·상태가
//! 뒤따른다. 이 재구현에는 notifications 확장과 텔레그램 데몬이 없어, 데몬이 진짜 떠서 켜지는 경로 대신
//! SDK 전용 등록본의 결과를 재현한다(미설정이나 `GJC_NOTIFY=off` 환경에서 원본이 실제로 내는 출력과 같다).
//!
//! 상태는 전역(user) `config.yml`의 `notifications` 갈래만 본다(원본 `getNotificationSettingsSnapshot`의
//! 신뢰 경계: 프로젝트 설정·런타임 오버라이드 제외). 상태 루트는 `<cwd>/.gjc/state`, 데몬 기록은
//! `<agentDir>/notifications`다. 비밀은 출력·파일 어디에도 쓰지 않는다.
//!
//! 이식하지 않은 것: `gjc notify setup` 서브커맨드(원본 대화식 페어링; 여기선 안내 문구만 출력),
//! `recovery --force-daemon-lock` 플래그(슬래시 인자 파서가 넘기지 않는다), notifications 확장 자체
//! (데몬 소유 증명·실제 켜기·세션별 지역 off는 바탕이 없다). `probeNotificationHealth`/`sendNotificationTest`는
//! Telegram REST만 실제로 날린다(원본과 같음) — 디스코드·슬랙 라이브 어댑터는 데몬이 없어 도달하지 않는다.

use std::path::{Path, PathBuf};

use gjc_session::Settings;
use gjc_session::model_manager::ReqwestHttp;

use super::driver::App;
use crate::notify::{self, NotifyServiceArgs};
use crate::runtime::Runtime;

/// 원본 `defaultStateRoot()` = `<cwd>/.gjc/state`.
fn state_root(cwd: &Path) -> PathBuf {
    cwd.join(".gjc").join("state")
}

/// 원본 `diagnosticNotificationConfig`: 전역 갈래만 읽고 잘못된 루트는 치명 메시지로 통일한다.
fn notification_config(app: &App) -> Result<notify::NotificationConfig, String> {
    let settings = Settings::load(&app.paths, &app.cwd);
    notify::notification_config(settings.global_layer())
}

/// `Cmd::Notify` 처리 본체. 돌려주는 프롬프트는 없다(온/오프는 확장 명령의 출력을 직접 재현한다).
pub fn notify_cmd(app: &mut App, _rt: &mut Runtime, args: &str) {
    let (verb, rest) = notify::parse_subcommand(args);
    let action = if verb.is_empty() { "status" } else { verb.as_str() };
    match action {
        "on" | "off" => {
            // 원본 `{prompt: command.text}`: 프롬프트로 들어간 텍스트는 withLocalSubmission으로 사용자
            // 메시지 블록을 올린 뒤 세션의 notify 명령이 소비한다(세션 파일에는 남지 않는다 — 실측).
            let trimmed = args.trim();
            let text = if trimmed.is_empty() { action.to_string() } else { trimmed.to_string() };
            app.shared.chat.borrow_mut().add_user_message(&format!("/notify {text}"), false);
            let mut chat = app.shared.chat.borrow_mut();
            if action == "on" {
                chat.show_warning("Notifications are unavailable in this session; start a new session with notifications configured.");
            } else {
                chat.show_status("Notifications are already disabled for this session.");
            }
        }
        "status" => {
            let text = match notification_config(app) {
                Ok(cfg) => notify::format_status_report(&cfg),
                Err(e) => e,
            };
            app.shared.chat.borrow_mut().show_status(&text);
        }
        "health" => {
            let (provider, probe) = match notify::parse_notify_service_args(&rest, false) {
                NotifyServiceArgs::Args { provider, probe, .. } => (provider, probe),
                NotifyServiceArgs::Error(e) => {
                    app.shared.chat.borrow_mut().show_status(&format!("Usage: /notify health [telegram|discord|slack] [--probe]\n{e}"));
                    return;
                }
            };
            let text = match notification_config(app) {
                Ok(cfg) => notify::health_report(&cfg, &state_root(&app.cwd), app.paths.agent_dir(), provider, probe, &ReqwestHttp, notify::DEFAULT_API_BASE),
                Err(e) => e,
            };
            app.shared.chat.borrow_mut().show_status(&text);
        }
        "test" => {
            let (provider, message) = match notify::parse_notify_service_args(&rest, true) {
                NotifyServiceArgs::Args { provider, message, .. } => (provider, message),
                NotifyServiceArgs::Error(e) => {
                    app.shared.chat.borrow_mut().show_status(&format!("Usage: /notify test [telegram|discord|slack|--provider provider] [message]\n{e}"));
                    return;
                }
            };
            let text = match notification_config(app) {
                Ok(cfg) => notify::send_test(&cfg, provider, message.as_deref(), app.paths.agent_dir(), &ReqwestHttp, notify::DEFAULT_API_BASE),
                Err(e) => e,
            };
            app.shared.chat.borrow_mut().show_status(&text);
        }
        "recovery" => {
            let text = match notification_config(app) {
                Ok(cfg) => notify::recovery_report(&cfg, &state_root(&app.cwd), app.paths.agent_dir()),
                Err(e) => e,
            };
            app.shared.chat.borrow_mut().show_status(&text);
        }
        "setup" => {
            app.shared.chat.borrow_mut().show_status(
                "Run `gjc notify setup` in a terminal to pair a Telegram bot token with a private chat (interactive; requires a TTY).",
            );
        }
        _ => {
            app.shared.chat.borrow_mut().show_status(&format!("Usage: /notify [on|off|status|health|test|recovery|setup] (got \"{action}\")"));
        }
    }
}

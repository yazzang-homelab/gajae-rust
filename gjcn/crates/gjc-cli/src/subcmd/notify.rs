//! `gjc notify [ACTION] [EXTRA]` — 원본 `commands/notify.ts`·`cli/notify-cli.ts`.
//!
//! 옮긴 동작: `status`(생략 시)·`health`·`test`·`recovery`의 보고와 종료 코드(본 로직은 `/notify`와 같은
//! [`crate::notify`]), 명령 단계의 인자 검사(알 수 없는 동작·공급자·`--provider` 자리·남는 인자),
//! `setup`의 비대화 입력 검사, `bind-thread`·`activate-thread`의 엄격한 문법 검사, `daemon-internal`의
//! `--owner-id` 검사.
//!
//! 검사를 통과한 뒤의 실제 페어링·설정 저장·데몬 기동(`setup`), Slack 스레드 결속(`bind-thread`),
//! 데몬 본체(`daemon-internal`)는 "not supported yet"로 멈춘다: 이 구현에는 원본의 알림 데몬과
//! 소유권 증명 체계가 없다(알림은 별도 브리지 바이너리가 맡는다). `activate-thread`는 원본 세션 라우터가
//! 찾는 준비된 라이브 세션 끝점이 이 구현에 존재할 수 없으므로 원본의 같은 거절 문구로 끝난다.
//!
//! 0.20.0 명령 정의에는 `--force-daemon-lock` 플래그가 없어 `recovery`는 늘 강제 없이 돈다(원본과 같음).

use std::io::IsTerminal;
use std::path::PathBuf;

use super::{ArgDef, CliParseError, CommandDef, FlagDef, FlagVal, Io, Parsed, chalk, parse};
use crate::notify;
use gjc_session::model_manager::ReqwestHttp;
use gjc_session::{Paths, Settings};

const ACTIONS: [&str; 8] = ["setup", "status", "health", "test", "recovery", "bind-thread", "activate-thread", "daemon-internal"];
const PROVIDERS: [&str; 3] = ["telegram", "discord", "slack"];

pub fn def() -> CommandDef {
    let mut d = CommandDef::new("notify", "Configure Telegram, Discord, or Slack notifications");
    d.args = vec![
        ArgDef::new("action", "Notify action (setup|status|health|test|recovery|bind-thread|activate-thread|daemon-internal)"),
        ArgDef::new("extra", "Provider or additional internal args").multiple(),
    ];
    d.flags = vec![
        FlagDef::boolean("smoke", "Run hidden daemon smoke"),
        FlagDef::string("token", "Telegram bot token (non-interactive setup)"),
        FlagDef::string("chat-id", "Telegram chat id to pair (non-interactive setup)"),
        FlagDef::string("discord-bot-token", "Discord bot token (non-interactive Discord setup)"),
        FlagDef::string("discord-application-id", "Discord application id (non-interactive Discord setup)"),
        FlagDef::string("discord-guild-id", "Discord guild id (non-interactive Discord setup)"),
        FlagDef::string("discord-parent-channel-id", "Discord parent channel id (non-interactive Discord setup)"),
        FlagDef::string("slack-bot-token", "Slack bot token (non-interactive Slack setup)"),
        FlagDef::string("slack-app-token", "Slack app token (non-interactive Slack setup)"),
        FlagDef::string("slack-workspace-id", "Slack workspace id (non-interactive Slack setup)"),
        FlagDef::string("slack-channel-id", "Slack channel id (non-interactive Slack setup)"),
        FlagDef::string("slack-authorized-user-id", "Slack user id authorized for inbound replies and commands"),
        FlagDef::boolean("redact", "Enable redaction of remote notification content"),
        FlagDef::string("provider", "notify health/test: select telegram, discord, or slack").options(&PROVIDERS),
        FlagDef::boolean("probe", "notify health: run the selected provider's REST diagnostic"),
        FlagDef::string("message", "notify test: custom message body"),
        FlagDef::string("session-id", "Live GJC session to bind to an existing Slack thread"),
        FlagDef::string("thread-ts", "Existing Slack root thread timestamp"),
        FlagDef::string("owner-id", "Internal: daemon owner id"),
        FlagDef::string("agent-dir", "Internal: agent dir for the daemon"),
    ];
    d
}

/// 원본 Bun의 처리 안 된 예외 첫 줄(스택·crash 기록은 런타임 동작이라 옮기지 않는다).
fn uncaught(io: &mut Io, name: &str, message: &str) {
    io.eprintln(&format!("\n[Uncaught Exception] {name}: {message}"));
    io.code = 1;
}

fn not_supported(io: &mut Io, what: &str) {
    io.eprintln(&format!("{}: notify {what} is not supported yet", crate::APP_NAME));
    io.code = 2;
}

fn str_flag<'a>(parsed: &'a Parsed, name: &str) -> Option<&'a str> {
    parsed.flag_str(name)
}

/// 원본 `rejected` 필터: `undefined`·`false`·`""`가 아닌 값을 거절한다.
fn present(parsed: &Parsed, name: &str) -> bool {
    match parsed.flags.get(name) {
        Some(FlagVal::Bool(b)) => *b,
        Some(FlagVal::Str(s)) => !s.is_empty(),
        Some(_) => true,
        None => false,
    }
}

/// `BIND_THREAD_REJECTED_INPUTS`(키 이름, 플래그 이름). `provider`는 명령 단계에서 이미 거절되고
/// `forceDaemonLock`은 0.20.0 명령이 넘기지 않는다.
const BIND_THREAD_REJECTED: [(&str, &str); 15] = [
    ("token", "token"),
    ("chatId", "chat-id"),
    ("discordBotToken", "discord-bot-token"),
    ("discordApplicationId", "discord-application-id"),
    ("discordGuildId", "discord-guild-id"),
    ("discordParentChannelId", "discord-parent-channel-id"),
    ("slackBotToken", "slack-bot-token"),
    ("slackAppToken", "slack-app-token"),
    ("slackWorkspaceId", "slack-workspace-id"),
    ("slackChannelId", "slack-channel-id"),
    ("slackAuthorizedUserId", "slack-authorized-user-id"),
    ("message", "message"),
    ("probe", "probe"),
    ("redact", "redact"),
    ("smoke", "smoke"),
];

fn rejected_inputs(parsed: &Parsed, with_thread_ts: bool) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = BIND_THREAD_REJECTED.iter().filter(|(_, flag)| present(parsed, flag)).map(|(key, _)| *key).collect();
    if with_thread_ts && present(parsed, "thread-ts") {
        out.push("threadTs");
    }
    out
}

/// 원본 `isBoundedSlackRootTs`.
fn is_bounded_slack_root_ts(value: &str) -> bool {
    const MAX_SEGMENT: usize = 12;
    let Some((seconds, fraction)) = value.split_once('.') else { return false };
    if fraction.contains('.') {
        return false;
    }
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    seconds.len() <= MAX_SEGMENT && fraction.len() <= MAX_SEGMENT && digits(seconds) && digits(fraction)
}

/// 원본 `isValidDaemonInternalOwnerId`.
fn is_valid_owner_id(owner: &str) -> bool {
    let len = owner.encode_utf16().count();
    len > 0
        && len <= 1024
        && !owner.starts_with('-')
        && !owner.chars().any(|c| matches!(c as u32, 0x00..=0x1f | 0x7f..=0x9f | 0x2028 | 0x2029))
}

pub fn run(def: &CommandDef, argv: &[String], io: &mut Io) -> Result<(), CliParseError> {
    let parsed = parse(def, argv)?;
    let action = parsed.arg("action").unwrap_or("status").to_string();
    if !ACTIONS.contains(&action.as_str()) {
        io.eprintln(&format!("Unknown notify action: {action}"));
        io.eprintln(&format!("Valid actions: {}", ACTIONS.join(", ")));
        io.code = 1;
        return Ok(());
    }
    let extra: Vec<String> = parsed.arg_all("extra").cloned().unwrap_or_default();
    let mut raw_args: Vec<String> = Vec::new();
    if parsed.flag_bool("smoke") == Some(true) {
        raw_args.push("--smoke".to_string());
    }
    for flag in ["owner-id", "agent-dir"] {
        if let Some(v) = str_flag(&parsed, flag).filter(|v| !v.is_empty()) {
            raw_args.push(format!("--{flag}"));
            raw_args.push(v.to_string());
        }
    }
    raw_args.extend(extra.iter().cloned());

    let positional_provider = if action == "setup" { extra.first().map(String::as_str) } else { None };
    if let Some(p) = positional_provider
        && !PROVIDERS.contains(&p)
    {
        uncaught(io, "Error", &format!("Unknown notification provider: {p}"));
        return Ok(());
    }
    let provider_flag = str_flag(&parsed, "provider").filter(|v| !v.is_empty());
    if provider_flag.is_some() && action != "health" && action != "test" {
        uncaught(io, "Error", "--provider is valid only for notify health and notify test.");
        return Ok(());
    }
    if action != "setup" && action != "daemon-internal" && !extra.is_empty() {
        uncaught(io, "Error", &format!("Unexpected notify arguments: {}", extra.join(" ")));
        return Ok(());
    }
    let provider: Option<&'static str> = provider_flag.or(positional_provider).and_then(|p| PROVIDERS.iter().copied().find(|c| *c == p));

    match action.as_str() {
        "bind-thread" => bind_thread(&parsed, &raw_args, io),
        "activate-thread" => activate_thread(&parsed, &raw_args, io),
        "setup" => setup(&parsed, provider.unwrap_or("telegram"), io),
        "daemon-internal" => daemon_internal(parsed.flag_bool("smoke") == Some(true), &raw_args, io),
        _ => report(&action, &parsed, provider, io),
    }
    Ok(())
}

/// 원본 `getSettings` + `getNotificationConfig`(전역 갈래).
fn load_config() -> Result<(notify::NotificationConfig, PathBuf, PathBuf), String> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let paths = Paths::from_env().map_err(|e| e.to_string())?;
    let settings = Settings::load(&paths, &cwd);
    let cfg = notify::notification_config(settings.global_layer())?;
    Ok((cfg, cwd.join(".gjc").join("state"), paths.agent_dir().to_path_buf()))
}

fn report(action: &str, parsed: &Parsed, provider: Option<&'static str>, io: &mut Io) {
    let (cfg, state_root, agent_dir) = match load_config() {
        Ok(v) => v,
        // `runStatus`는 `getNotificationConfig`를 그대로 불러 원래 코드를 던지고, 나머지는 진단 문구로 감싼다.
        Err(e) if action == "status" && e == notify::CONFIG_UNAVAILABLE => return uncaught(io, "Error", notify::CONFIGURATION_ERROR),
        Err(e) => return uncaught(io, "Error", &e),
    };
    match action {
        "health" => {
            let probe = parsed.flag_bool("probe") == Some(true);
            let text = notify::health_report(&cfg, &state_root, &agent_dir, provider, probe, &ReqwestHttp, notify::DEFAULT_API_BASE);
            if text.starts_with("Notification health: ERROR") {
                io.code = 1;
            }
            io.println(&text);
        }
        "test" => {
            let text = notify::send_test(&cfg, provider, str_flag(parsed, "message"), &agent_dir, &ReqwestHttp, notify::DEFAULT_API_BASE);
            // `formatNotificationTestResult`: `(<adapter>): OK|UNCERTAIN|FAILED — <detail>`.
            if !text.split(" — ").next().is_some_and(|head| head.ends_with("): OK")) {
                io.code = 1;
            }
            io.println(&text);
        }
        "recovery" => io.println(&notify::recovery_report(&cfg, &state_root, &agent_dir)),
        _ => {
            // `runStatus`: 첫 줄을 굵은 "Notifications"로 바꾼다.
            let text = notify::format_status_report(&cfg);
            let rest: Vec<&str> = text.split('\n').skip(1).collect();
            io.println(&format!("{}\n{}", chalk::bold("Notifications"), rest.join("\n")));
        }
    }
}

/// 원본 `runNotifyCliCommand`의 setup 갈래 오류: `Error: <message>`, 종료 코드 1.
fn setup_error(io: &mut Io, message: &str) {
    io.eprintln(&format!("Error: {message}"));
    io.code = 1;
}

fn setup(parsed: &Parsed, provider: &str, io: &mut Io) {
    // `resolveSetupInteractive`: TTY이고 chat id가 주어지지 않았을 때만 묻는다.
    let tty = std::io::stdin().is_terminal();
    let chat_id = str_flag(parsed, "chat-id").map(str::trim).unwrap_or("");
    let interactive = tty && chat_id.is_empty();
    match provider {
        "discord" | "slack" => {
            let flags: &[&str] = if provider == "discord" {
                &["discord-bot-token", "discord-application-id", "discord-guild-id", "discord-parent-channel-id"]
            } else {
                &["slack-bot-token", "slack-app-token", "slack-workspace-id", "slack-channel-id"]
            };
            for flag in flags {
                let value = str_flag(parsed, flag).map(str::trim).unwrap_or("");
                if value.is_empty() {
                    if interactive {
                        return not_supported(io, "setup prompts");
                    }
                    return setup_error(io, &format!("--{flag} is required for non-interactive setup."));
                }
                if value.starts_with("--") {
                    return setup_error(io, &format!("--{flag} must not start with --."));
                }
            }
            not_supported(io, &format!("setup {provider}"))
        }
        _ => {
            match str_flag(parsed, "token") {
                None if !tty => setup_error(io, "notify setup requires an interactive TTY unless setupToken is injected."),
                None => not_supported(io, "setup prompts"),
                Some(t) if t.trim().is_empty() => setup_error(io, "Telegram bot token is required."),
                Some(_) => not_supported(io, "setup telegram"),
            }
        }
    }
}

fn stray_args(raw_args: &[String], allowed: &[&str]) -> Vec<String> {
    raw_args.iter().filter(|t| !allowed.contains(&t.as_str())).cloned().collect()
}

fn bind_thread(parsed: &Parsed, raw_args: &[String], io: &mut Io) {
    let rejected = rejected_inputs(parsed, false);
    if !rejected.is_empty() {
        return uncaught(io, "Error", &format!("notify bind-thread accepts only --session-id and --thread-ts (rejected: {}).", rejected.join(", ")));
    }
    let session_id = str_flag(parsed, "session-id").unwrap_or("");
    let thread_ts = str_flag(parsed, "thread-ts").unwrap_or("");
    if session_id.is_empty() || thread_ts.is_empty() {
        return uncaught(io, "Error", "notify bind-thread requires --session-id and --thread-ts.");
    }
    let stray = stray_args(raw_args, &["--session-id", session_id, "--thread-ts", thread_ts]);
    if !stray.is_empty() {
        return uncaught(io, "Error", &format!("notify bind-thread does not accept additional arguments (rejected: {}).", stray.join(", ")));
    }
    if !is_bounded_slack_root_ts(thread_ts) {
        return uncaught(io, "SlackThreadBindingError", "Slack root timestamp must be a bounded <seconds>.<fraction> message timestamp.");
    }
    // `bindConfiguredSlackThread`: 완성된 Slack 설정이 없으면 권한을 읽기 전에 거절한다.
    // `getNotificationConfig`는 잘못된 설정을 원래 코드(`gjc_notify_daemon_invalid_configuration`)로 던진다.
    let complete = match load_config() {
        Ok((cfg, _, _)) => notify::is_provider_complete(&cfg, "slack"),
        Err(_) => return uncaught(io, "Error", notify::CONFIGURATION_ERROR),
    };
    if !complete {
        return uncaught(io, "SlackThreadBindingError", "Slack notifications must be fully configured before binding an existing thread.");
    }
    not_supported(io, "bind-thread")
}

fn activate_thread(parsed: &Parsed, raw_args: &[String], io: &mut Io) {
    let rejected = rejected_inputs(parsed, true);
    if !rejected.is_empty() {
        return uncaught(io, "Error", &format!("notify activate-thread accepts only --session-id (rejected: {}).", rejected.join(", ")));
    }
    let session_id = str_flag(parsed, "session-id").unwrap_or("");
    if session_id.is_empty() {
        return uncaught(io, "Error", "notify activate-thread requires --session-id.");
    }
    let stray = stray_args(raw_args, &["--session-id", session_id]);
    if !stray.is_empty() {
        return uncaught(io, "Error", &format!("notify activate-thread does not accept additional arguments (rejected: {}).", stray.join(", ")));
    }
    // 브로커 시작 잠금 거절 기록이 남아 있으면 경로 비노출 운영자 문구로 보고한다(`66e0ee3111`).
    if let Ok((_, _, agent_dir)) = load_config()
        && let Some(refusal) = notify::read_broker_startup_lock_refusal(&agent_dir)
    {
        return report_broker_lock_refusal(io, &refusal, false);
    }
    // 원본 `SessionRouter.activatePreparedSession`: 준비된 라이브 세션 끝점이 있어야 한다.
    uncaught(io, "SessionActivationError", "Session activation requires an exact live session endpoint.")
}

/// 브로커 잠금 거절(`66e0ee3111` / `96d5ccc0dd`)을 경로 비노출 운영자 오류로 출력한다.
pub fn report_broker_lock_refusal(io: &mut Io, refusal: &notify::BrokerLockRefusalRecord, cleanup_unverified: bool) {
    let message = notify::format_broker_lock_refusal_operator_error(refusal.refusal_code, cleanup_unverified);
    uncaught(io, "BrokerLockRefusedError", &message);
}

/// 보유 중 세션 거절(`live_session`)을 `⏳ <msg>` 형식으로 출력한다.
#[allow(dead_code)]
pub fn report_live_session_error(io: &mut Io, message: &str) {
    io.eprintln(&notify::format_live_session_error(message));
    io.code = 1;
}

/// unhandled rejection 사유를 로그에 남기기 전에 자격증명 URL·토큰을 가린다(#7890, `telegram-daemon-cli.ts:591`).
#[allow(dead_code)]
pub fn format_unhandled_rejection_warning(reason: &str) -> String {
    format!("notifications: unhandled rejection: {}", notify::redact_crash_secrets(reason))
}

/// 원본 `cli-main.ts`의 `runNotifyDaemonInternalFastPath`: `notify daemon-internal …`은 명령 파서(도움말 포함)를
/// 거치지 않고 `parseNotifyArgs`의 원시 인자(`argv[2..]`)로 바로 간다.
pub fn daemon_internal_fast_path(argv: &[String]) -> u8 {
    let raw_args = argv.get(2..).unwrap_or(&[]);
    let mut io = Io::default();
    daemon_internal(raw_args.iter().any(|a| a == "--smoke"), raw_args, &mut io);
    eprint!("{}", io.err);
    io.code
}

/// 원본 `requireDaemonInternalOwnerId`(`CliParseError`는 `<bin> notify daemon-internal: <message>`, 종료 코드 2).
fn daemon_internal(smoke: bool, raw_args: &[String], io: &mut Io) {
    if !smoke {
        let owner = raw_args.iter().position(|a| a == "--owner-id").and_then(|i| raw_args.get(i + 1));
        let message = match owner {
            None => Some("Missing required flag: --owner-id"),
            Some(o) if o.starts_with("--") => Some("Missing required flag: --owner-id"),
            Some(o) if !is_valid_owner_id(o) => Some("Invalid value for --owner-id."),
            Some(_) => None,
        };
        if let Some(message) = message {
            io.eprintln(&format!("{} notify daemon-internal: {message}", crate::APP_NAME));
            io.code = 2;
            return;
        }
    }
    not_supported(io, "daemon-internal")
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_broker::lock_refusal::BrokerLockRefusalCode;

    #[test]
    fn slack_root_ts_and_owner_id_validation() {
        assert!(is_bounded_slack_root_ts("1785573662.132329"));
        assert!(!is_bounded_slack_root_ts("1785573662"));
        assert!(!is_bounded_slack_root_ts(".123"));
        assert!(!is_bounded_slack_root_ts("123."));
        assert!(!is_bounded_slack_root_ts("1.2.3"));
        assert!(!is_bounded_slack_root_ts("1234567890123.1"));

        assert!(is_valid_owner_id("owner-1"));
        assert!(!is_valid_owner_id(""));
        assert!(!is_valid_owner_id("-leading-dash"));
        assert!(!is_valid_owner_id("bad\nline"));
        assert!(!is_valid_owner_id("bad\u{2028}sep"));
    }

    #[test]
    fn daemon_internal_fast_path_handles_short_argv_and_missing_owner_id() {
        let mut io = Io::default();
        daemon_internal(false, &[], &mut io);
        assert_eq!(io.code, 2);
        assert!(io.err.contains("Missing required flag: --owner-id"), "{}", io.err);

        let mut io_smoke = Io::default();
        daemon_internal(true, &["--smoke".into()], &mut io_smoke);
        assert_eq!(io_smoke.code, 2);
        assert!(io_smoke.err.contains("notify daemon-internal is not supported yet"), "{}", io_smoke.err);

        // Short argv (< 2 items) must not panic.
        assert_eq!(daemon_internal_fast_path(&[]), 2);
    }

    #[test]
    fn operator_error_formatters_cover_lock_refusal_live_session_and_unhandled_rejection() {
        let mut io = Io::default();
        let refusal = notify::BrokerLockRefusalRecord {
            refusal_code: Some(BrokerLockRefusalCode::LiveOwner),
            spawn_attempt_nonce: Some("n1".into()),
            owner_pid: Some(123),
            recorded_at: Some(1),
        };
        report_broker_lock_refusal(&mut io, &refusal, true);
        assert_eq!(io.code, 1);
        assert!(
            io.err.contains("BrokerLockRefusedError: SDK broker startup refused existing lock, held by a live owner. Spawned broker cleanup was not verified."),
            "{}",
            io.err
        );

        let mut io_live = Io::default();
        report_live_session_error(&mut io_live, "Session is held by tui (pid 42).");
        assert_eq!(io_live.code, 1);
        assert_eq!(io_live.err.trim(), "⏳ Session is held by tui (pid 42).");

        let warn = format_unhandled_rejection_warning("failed https://alice:secret@host.example/api");
        assert!(warn.starts_with("notifications: unhandled rejection: "), "{warn}");
        assert!(!warn.contains("alice:secret"), "{warn}");
        assert!(warn.contains("«redacted-url-credential»@host.example/api"), "{warn}");
    }

    #[test]
    fn cli_grammar_rejects_unknown_action_and_misplaced_provider() {
        let d = def();
        let mut io = Io::default();
        run(&d, &["bogus".into()], &mut io).unwrap();
        assert_eq!(io.code, 1);
        assert!(io.err.contains("Unknown notify action: bogus"), "{}", io.err);

        let mut io2 = Io::default();
        run(&d, &["status".into(), "--provider".into(), "telegram".into()], &mut io2).unwrap();
        assert_eq!(io2.code, 1);
        assert!(io2.err.contains("--provider is valid only for notify health and notify test."), "{}", io2.err);
    }
}

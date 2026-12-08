//! `gjc session [list|status|create|attach|remove|force-close] [세션] [--json]`. 원본 `commands/session.ts`·`gjc-runtime/tmux-sessions.ts`·`tmux-common.ts`.
//!
//! 구현한 것(네이티브 tmux, `GJC_TMUX_COMMAND` 지정 포함): `list`·`status`(`@gjc-profile` 표지가 붙은 세션만), 표지 없는 세션·없는 세션 오류,
//! `missing_session_name`·`unknown_session_action:<이름>` 오류와 `--json` 실패 보고, `create`(`session_create.rs`: 소유자 격리·세션 상태 발급),
//! `attach`·`force-close`(`session_ops.rs`: 서버 안전성 증명·소유자 종료 판정), `remove`/`rm`/`delete`(`tmux.rs`: 사용 중 판정·서버 증명·보호된 `kill-session`).
//!
//! 따르지 않는 것: Windows psmux 공급자 탐지·영속 `ProviderAuthority`, macOS 협동 종료, 관리형 감독자 `launch`.
//! 처리 안 된 예외의 스택 트레이스와 `gjc-crash.log` 기록은 Bun 런타임 동작이라 첫 줄(`[Uncaught Exception] Error: …`)만 같게 낸다.

use super::{ArgDef, CliParseError, CommandDef, FlagDef, Io, parse};
use serde_json::{Map, Value, json};
use std::process::Command;

const PROFILE_OPTION: &str = "@gjc-profile";
const PROFILE_VALUE: &str = "1";

pub fn def() -> CommandDef {
    let mut d = CommandDef::new(
        "session",
        "List, inspect, attach, and remove tagged GJC-managed tmux sessions, or list session owners (`owners`)",
    );
    d.strict = false;
    d.args = vec![
        ArgDef::new("action", "list (default), status, create, attach, remove, or owners"),
        ArgDef::new("session", "Session name for status, attach, or remove"),
    ];
    d.flags = vec![
        FlagDef::boolean("json", "Emit machine-readable JSON").char('j').default("false"),
        FlagDef::string("session-id", "Expected @gjc-session-id tag for force-close (defense-in-depth match)"),
        FlagDef::string("state-file", "Expected @gjc-session-state-file tag for force-close (defense-in-depth match)"),
    ];
    d.examples = vec![
        "gjc session list",
        "gjc session create",
        "gjc session status <session>",
        "gjc session attach <session>",
        "gjc session remove <session>",
        "gjc session force-close <session> --session-id <id>",
        "gjc session owners --json",
    ];
    d
}

struct SessionStatus {
    name: String,
    attached: bool,
    windows: i64,
    panes: i64,
    bindings: String,
    created_at: String,
}

impl SessionStatus {
    fn json(&self) -> Value {
        json!({"name": self.name, "attached": self.attached, "windows": self.windows, "panes": self.panes, "bindings": self.bindings, "createdAt": self.created_at})
    }
}

/// JS `Number.parseInt(value, 10)`(앞 공백 무시, 숫자 접두만) → 실패는 0.
fn parse_number(value: &str) -> i64 {
    let t = value.trim_start();
    let (neg, rest) = match t.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let n = digits.parse::<i64>().unwrap_or(0);
    if neg { -n } else { n }
}

/// 원본 `normalizeTmuxCreatedAt`.
pub(super) fn normalize_created_at(raw: &str) -> String {
    let seconds = parse_number(raw);
    if seconds <= 0 {
        return raw.to_string();
    }
    let days = seconds.div_euclid(86_400);
    let rem = seconds.rem_euclid(86_400);
    // 시빌 날짜 변환(Howard Hinnant 알고리즘).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.000Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

fn parse_session_line(line: &str) -> Option<(SessionStatus, String)> {
    let f: Vec<&str> = line.split('\t').collect();
    let at = |i: usize, default: &'static str| f.get(i).copied().unwrap_or(default);
    let name = at(0, "");
    if name.is_empty() {
        return None;
    }
    let status = SessionStatus {
        name: name.to_string(),
        attached: at(2, "0") == "1",
        windows: parse_number(at(1, "0")),
        panes: parse_number(at(6, "0")),
        bindings: at(5, "").to_string(),
        created_at: normalize_created_at(at(3, "")),
    };
    Some((status, at(4, "").to_string()))
}

/// 원본 `resolveGjcTmuxCommand`(POSIX): 운영자 `GJC_TMUX_COMMAND`, 없으면 `tmux`.
fn tmux_command() -> String {
    std::env::var("GJC_TMUX_COMMAND").ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).unwrap_or_else(|| "tmux".into())
}

/// 원본 `runTmux`: `-u`를 앞세워 실행하고 실패하면 stderr(없으면 명령줄)를 메시지로 한다.
fn run_tmux(args: &[&str], env_without_tmux: bool) -> Result<String, String> {
    let command = tmux_command();
    let mut cmd = Command::new(&command);
    cmd.arg("-u").args(args);
    if env_without_tmux {
        cmd.env_remove("TMUX");
    }
    let output = cmd.output().map_err(|e| format!("{e}"))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(if stderr.is_empty() { format!("{command} {} failed", args.join(" ")) } else { stderr })
}

fn is_missing_server(message: &str) -> bool {
    let lower = message.to_lowercase();
    message.contains("no server running") || (message.contains("failed to connect to server") && (lower.contains("no such file or directory") || lower.contains("not found")))
}

fn is_missing_socket(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("error connecting to ") && (lower.contains("no such file or directory") || lower.contains("not found"))
}

/// 원본 `runListSessions`: 상속된 `$TMUX` 소켓이 없으면 그것 없이 한 번 더 시도한다.
fn run_list_sessions(format: &str) -> Result<Vec<String>, String> {
    let args = ["list-sessions", "-F", format];
    let output = match run_tmux(&args, false) {
        Ok(o) => o,
        Err(message) => {
            let inherited = std::env::var("TMUX").ok().and_then(|t| t.split(',').next().map(|s| s.trim().to_string())).filter(|s| !s.is_empty());
            let names_inherited = inherited.as_ref().is_some_and(|socket| {
                let lower = message.to_lowercase();
                (message.contains(&format!("error connecting to {socket} ")) || message.contains(&format!("failed to connect to server: {socket} "))) && (lower.contains("no such file or directory") || lower.contains("not found"))
            });
            if names_inherited {
                match run_tmux(&args, true) {
                    Ok(o) => o,
                    Err(retry) if is_missing_server(&retry) || is_missing_socket(&retry) => return Ok(Vec::new()),
                    Err(retry) => return Err(retry),
                }
            } else if is_missing_server(&message) || is_missing_socket(&message) {
                return Ok(Vec::new());
            } else {
                return Err(message);
            }
        }
    };
    Ok(output.split('\n').map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect())
}

fn list_gjc_sessions() -> Result<Vec<SessionStatus>, String> {
    let format = format!(
        "#{{session_name}}\t#{{session_windows}}\t#{{session_attached}}\t#{{session_created}}\t#{{{PROFILE_OPTION}}}\t#{{session_key_table}}\t#{{session_panes}}\t#{{pane_pid}}\t#{{@gjc-branch}}\t#{{@gjc-branch-slug}}\t#{{@gjc-project}}\t#{{@gjc-session-id}}\t#{{@gjc-session-state-file}}\t#{{@gjc-owner-generation}}\t#{{@gjc-version}}\t#{{@gjc-psmux-incarnation}}\t#{{session_id}}"
    );
    let lines = run_list_sessions(&format)?;
    let mut sessions: Vec<SessionStatus> = Vec::new();
    for line in &lines {
        let Some((session, profile)) = parse_session_line(line) else { continue };
        // 원본 `hydrateSessionFromExactOptions`: 표지가 비어 있으면 정확한 대상으로 한 번 더 읽는다.
        let profile = if profile == PROFILE_VALUE {
            profile
        } else {
            let target = format!("={}:", session.name);
            run_tmux(&["show-options", "-qv", "-t", &target, PROFILE_OPTION], false).map(|v| v.trim().to_string()).unwrap_or_default()
        };
        if profile == PROFILE_VALUE {
            sessions.push(session);
        }
    }
    let mut seen = std::collections::HashSet::new();
    for s in &sessions {
        if !seen.insert(s.name.clone()) {
            return Err(format!("gjc_tmux_provider_authority_ambiguous:{}", s.name));
        }
    }
    sessions.sort_by(|a, b| gjc_session::locale_compare(&a.name, &b.name));
    Ok(sessions)
}

fn untagged_error(name: &str) -> String {
    format!(
        "gjc_tmux_session_untagged:{name} — the active multiplexer \"{}\" lists this session but did not return GJC's {PROFILE_OPTION} ownership tag; GJC-managed sessions require a tmux provider that round-trips tmux user options. On Windows psmux, GJC persists a ProviderAuthority that binds the exact executable identity and an isolated `-L <namespace>` server namespace for the owner generation. Recover through GJC so it reuses that persisted authority; do not retry against ambient tmux/psmux or a raw `-L` namespace. GJC_TMUX_COMMAND is a binary override, not a shell command line.",
        tmux_command()
    )
}

fn status_session(name: &str) -> Result<SessionStatus, String> {
    if let Some(found) = list_gjc_sessions()?.into_iter().find(|s| s.name == name) {
        return Ok(found);
    }
    let raw = run_list_sessions("#{session_name}")?;
    if raw.iter().any(|l| l.split('\t').next().unwrap_or(l) == name) {
        return Err(untagged_error(name));
    }
    Err(format!("gjc_tmux_session_not_found:{name}"))
}

/// 원본 `removeGjcTmuxSession`: 서버 증명·소유자 확인·보호된 `kill-session`은 `tmux::remove_session`이 한다.
fn remove_session(name: &str) -> Result<SessionStatus, String> {
    let removed = super::tmux::remove_session(name, None)?;
    Ok(SessionStatus { name: removed.name, attached: removed.attached, windows: removed.windows, panes: removed.panes, bindings: removed.bindings, created_at: removed.created_at })
}

fn from_tmux(t: super::tmux::Status) -> SessionStatus {
    SessionStatus { name: t.name, attached: t.attached, windows: t.windows, panes: t.panes, bindings: t.bindings, created_at: t.created_at }
}

fn write_json(io: &mut Io, value: &Value) {
    io.println(&super::config::js_json_pretty(value));
}

fn write_text(io: &mut Io, lines: &[String]) {
    io.println(&lines.join("\n"));
}

fn session_lines(session: &SessionStatus) -> Vec<String> {
    vec![
        format!("session: {}", session.name),
        format!("windows: {}", session.windows),
        format!("attached: {}", session.attached),
        format!("createdAt: {}", session.created_at),
        format!("panes: {}", session.panes),
        format!("bindings: {}", if session.bindings.is_empty() { "none" } else { &session.bindings }),
    ]
}

fn write_json_failure(io: &mut Io, message: &str) {
    let reason = message.split(':').next().unwrap_or("session_error");
    let reason = if reason.is_empty() { "" } else { reason };
    let detail = message.find(" — ").map(|i| super::quick_lane::js_trim(&message[i + " — ".len()..]).to_string()).unwrap_or_default();
    let mut out = Map::new();
    out.insert("ok".into(), Value::Bool(false));
    out.insert("reason".into(), Value::String(reason.into()));
    if !detail.is_empty() {
        out.insert("detail".into(), Value::String(detail));
    }
    write_json(io, &Value::Object(out));
}

pub fn run(def: &CommandDef, argv: &[String], io: &mut Io) -> Result<(), CliParseError> {
    let parsed = parse(def, argv)?;
    let action = parsed.arg("action").unwrap_or("list").to_string();
    let session_name = parsed.arg("session").filter(|s| !s.is_empty()).map(str::to_string);
    let json_out = parsed.flag_bool("json") == Some(true);
    let session_id_flag = parsed.flag_str("session-id").map(str::to_string);
    let state_file_flag = parsed.flag_str("state-file").map(str::to_string);
    match execute(&action, session_name.as_deref(), session_id_flag.as_deref(), state_file_flag.as_deref(), json_out, io) {
        Ok(()) => {}
        Err(message) => {
            if json_out {
                write_json_failure(io, &message);
            } else {
                // Bun의 처리 안 된 예외 출력(스택·충돌 기록은 따르지 않는다: 머리말).
                io.eprintln(&format!("\n[Uncaught Exception] Error: {message}"));
                io.code = 1;
            }
        }
    }
    Ok(())
}

fn execute(action: &str, session_name: Option<&str>, session_id_flag: Option<&str>, state_file_flag: Option<&str>, json_out: bool, io: &mut Io) -> Result<(), String> {
    if action == "list" {
        let sessions = list_gjc_sessions()?;
        if json_out {
            write_json(io, &json!({"ok": true, "sessions": sessions.iter().map(SessionStatus::json).collect::<Vec<_>>()}));
            return Ok(());
        }
        let lines: Vec<String> = sessions
            .iter()
            .map(|s| {
                [s.name.clone(), format!("windows={}", s.windows), format!("attached={}", s.attached), format!("createdAt={}", s.created_at), format!("panes={}", s.panes), format!("bindings={}", if s.bindings.is_empty() { "none" } else { &s.bindings })].join("\t")
            })
            .collect();
        write_text(io, &lines);
        return Ok(());
    }
    if action == "create" {
        let session = from_tmux(super::session_create::create_session()?);
        if json_out {
            write_json(io, &json!({"ok": true, "session": session.json()}));
            return Ok(());
        }
        write_text(io, &[format!("created: {}", session.name)]);
        return Ok(());
    }
    if action == "owners" {
        run_owners(json_out, io);
        return Ok(());
    }
    let Some(name) = session_name else { return Err("missing_session_name".into()) };
    match action {
        "status" => {
            let session = status_session(name)?;
            if json_out {
                write_json(io, &json!({"ok": true, "session": session.json()}));
            } else {
                write_text(io, &session_lines(&session));
            }
            Ok(())
        }
        "remove" | "rm" | "delete" => {
            let removed = remove_session(name)?;
            if json_out {
                write_json(io, &json!({"ok": true, "session": removed.json()}));
            } else {
                write_text(io, &[format!("removed: {}", removed.name)]);
            }
            Ok(())
        }
        "force-close" | "force-remove" => {
            let closed = from_tmux(super::session_ops::force_close(name, session_id_flag, state_file_flag)?);
            if json_out {
                write_json(io, &json!({"ok": true, "session": closed.json()}));
            } else {
                write_text(io, &[format!("force-closed: {}", closed.name)]);
            }
            Ok(())
        }
        "attach" => {
            super::session_ops::attach(name)
        }
        _ => Err(format!("unknown_session_action:{action}")),
    }
}

/// Run an async future from synchronous CLI command dispatch.
fn block_on_session_future<F: std::future::Future>(fut: F) -> Result<F::Output, String> {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => Ok(tokio::task::block_in_place(|| handle.block_on(fut))),
        Err(_) => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("Failed to create tokio runtime: {e}"))?;
            Ok(rt.block_on(fut))
        }
    }
}

/// `gjc session owners [--json]` (upstream `cli/session-owners-cli.ts`).
fn run_owners(json_out: bool, io: &mut Io) {
    match block_on_session_future(gjc_session::owners_report::collect_session_owners_report(None)) {
        Ok(Ok(report)) => {
            if json_out {
                io.println(&gjc_session::owners_report::render_session_owners_json(&report));
            } else {
                write_text(io, &gjc_session::owners_report::render_session_owners_text(&report));
            }
        }
        Ok(Err(failure)) => {
            io.code = 1;
            if json_out {
                io.println(&gjc_session::owners_report::render_session_owners_error_json(&failure));
            } else {
                io.eprintln(&failure.message);
            }
        }
        Err(err) => {
            io.code = 1;
            if json_out {
                write_json(io, &json!({"ok": false, "reason": "session_owners_unavailable", "detail": err}));
            } else {
                io.eprintln(&err);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn def_advertises_owners_subcommand() {
        let d = def();
        assert!(d.description.contains("owners"));
        assert!(d.args.iter().any(|a| a.name == "action" && a.description.contains("owners")));
        assert!(d.examples.contains(&"gjc session owners --json"));
    }

    #[test]
    fn owners_subcommand_reports_absent_directory_and_live_claims() {
        let _guard = crate::export_html::ownership_test_guard();
        let home = tempfile::tempdir().unwrap();
        let _ = gjc_session::ownership::reset_session_ownership_for_tests();
        gjc_session::ownership::mode::with_test_hooks(|h| {
            h.home_override = Some(home.path().to_path_buf());
        });

        let d = def();
        let mut io_text = Io::default();
        run(&d, &["owners".into()], &mut io_text).unwrap();
        assert_eq!(io_text.code, 0);
        assert_eq!(io_text.out.trim(), "No session owners directory: no session has been claimed under this home.");

        let mut io_json = Io::default();
        run(&d, &["owners".into(), "--json".into()], &mut io_json).unwrap();
        assert_eq!(io_json.code, 0);
        let parsed: Value = serde_json::from_str(&io_json.out).unwrap();
        assert_eq!(parsed["ok"], json!(true));
        assert_eq!(parsed["directory"], json!("missing"));
        assert_eq!(parsed["owners"], json!([]));

        // Acquire a live claim and verify `gjc session owners --json` lists it.
        let claim = block_on_session_future(gjc_session::claim_session_owner(
            "sess-cli-owners-test",
            gjc_session::ClaimRequest::new(gjc_session::SessionOwnerBaseSurface::Terminal),
        ))
        .unwrap()
        .unwrap();
        let held_claim = match claim {
            gjc_session::SessionOwnerClaimResult::Claimed(c) => c,
            other => panic!("expected Claimed, got {other:?}"),
        };

        let mut io_live = Io::default();
        run(&d, &["owners".into(), "--json".into()], &mut io_live).unwrap();
        assert_eq!(io_live.code, 0);
        let live: Value = serde_json::from_str(&io_live.out).unwrap();
        assert_eq!(live["ok"], json!(true));
        assert_eq!(live["directory"], json!("present"));
        assert_eq!(live["owners"].as_array().map(Vec::len), Some(1));
        assert_eq!(live["owners"][0]["sessionId"], json!("sess-cli-owners-test"));
        assert_eq!(live["owners"][0]["holder"]["surface"], json!("terminal"));

        held_claim.release();
        gjc_session::ownership::mode::with_test_hooks(|h| {
            h.home_override = None;
        });
        let _ = gjc_session::ownership::reset_session_ownership_for_tests();
    }
}

//! `gjcn`: gajae-code 헤드리스 코어. print 모드(text/json), 세션 호스트 모드(`--mode host`), `--list-models`, 세션 이어하기.
//! 동작 계약: appclone/recon/01-cli.md §3~§5.
//!
//! 서브커맨드: `gjcn state …`(워크플로 상태), `gjcn login|logout [공급자]`(OAuth 로그인·로그아웃, `oauth_login.rs`).
//! 인터랙티브 TUI는 `interactive/`(선택기·대부분의 슬래시 명령 실행은 미구현, 그 머리말 참고). 미구현(원본에 있음): 그 밖의 서브커맨드, 헤드리스 슬래시 명령(`/aside` 등),
//! 확장·스킬·규칙·MCP 로딩, 자동 compaction·자동 재시도·모델 폴백, canonical 모델 표, @file 이미지 리사이즈,
//! OAuth 로그인 공급자 대부분(`oauth_login.rs` 머리말 참고), glm-zcode·kiro 토큰 갱신.

mod acp;
mod account_inventory;
mod args;
mod ask;
mod aside;
mod branch_summary;
mod autorouting;
mod contribution_prep;
mod customization_import;
mod migrate;
mod clipboard;
mod codex_native_hook;
mod credential_rotation;
mod credential_selector;
mod file_commands;
mod export_html;
mod extension;
mod export_redact;
mod goal;
mod host;
mod host_image;
mod host_profiles;
mod interactive;
mod launch_tmux;
mod launch_worktree;
mod launch_worktree_reservation;
mod notify;
mod maintain;
mod managed_owner_supervisor;
mod mcp;
mod master;
mod memories;
mod model_fallback;
mod notices;
mod oauth_login;
mod oauth_refresh;
mod output;
mod permission;
mod plan;
mod progress;
mod print;
mod root_cli;
mod runtime;
mod sdk_cmd;
mod sdk_failure;
mod sdk_ops;
mod sdk_scan;
mod sdk_session;
mod sdk_spawn;
mod provider_cmd;
mod routing_settings;
mod session_import;
mod subcmd;
mod sidecar;
mod startup_profile;
mod subagent;
mod todo_reminder;
mod toolset;
mod ttsr_runtime;
mod user_bash;
mod workflow_intent;
mod usage_report;
mod workflow_state;

use args::{Args, parse_args};
use gjc_session::{ModelRegistry, Paths};
use output::Out;
use std::{io::IsTerminal, path::PathBuf, process::ExitCode};

pub const APP_NAME: &str = "gjcn";
/// 원본 패키지 버전(`gajae-code` 0.22.5). `--help`·`--version`은 원본과 같은 문자열을 낸다.
pub const VERSION: &str = "0.22.5";

/// 원본 `BARE_RESUME_*_ERROR`(`main.ts`).
const BARE_RESUME_CONFLICT_ERROR: &str = "--resume without a session cannot be combined with --continue, --fork, or --no-session.";
const BARE_RESUME_INTERACTIVE_ERROR: &str = "--resume requires an interactive terminal; use --resume <id>.";

/// 원본 `acp` 명령 설명(`commands/acp.ts`). 인자 오류 뒤에 찍히는 도움말의 머리말이다.
const ACP_DESCRIPTION: &str = "Run Gajae Code as an ACP (Agent Client Protocol) server over stdio";

/// 지금 동작이 없는 원본 명령(원본 `commands` 배열에는 있다)을 부르면 말없이 프롬프트로 넘기지 않고 알린다.
fn not_supported_yet(what: &str) -> ExitCode {
    eprintln!("{APP_NAME}: {what} is not supported yet");
    ExitCode::from(2)
}

/// 처리 안 된 예외(원본은 Bun이 스택·`gjc-crash.log`까지 쓰고 종료 1; 첫 줄만 같게 낸다).
fn uncaught(message: &str) -> ExitCode {
    eprintln!("\n[Uncaught Exception] Error: {message}");
    ExitCode::from(1)
}

/// 인자 오류: 원본 `run()`의 `CliParseError` 분기. stderr에 `메시지\n\n`, stdout에 명령 도움말, 종료 2.
fn usage_error(message: &str, help: &str) -> ExitCode {
    eprint!("{message}\n\n");
    let mut out = Out::stdout();
    out.write(help);
    out.flush();
    ExitCode::from(2)
}

fn print_stdout(text: &str) -> ExitCode {
    let mut out = Out::stdout();
    out.write(text);
    finish(out, 0)
}

fn acp_help() -> String {
    let mut def = subcmd::CommandDef::new("acp", ACP_DESCRIPTION);
    def.strict = false;
    subcmd::render_command_help(APP_NAME, "acp", &def)
}

/// 원본 `run()`의 명령별 도움말: `--` 앞에 정확히 `--help`·`-h`가 있으면 그 명령 도움말.
fn has_command_help_flag(rest: &[String]) -> bool {
    rest.iter().take_while(|a| a.as_str() != "--").any(|a| a == "--help" || a == "-h")
}

/// 부트스트랩 문구를 썼는가. 문구는 커서를 `> ` 뒤(2열)에 남기므로 대화형 TUI가 첫 화면 전에 줄을 바꾼다.
pub(crate) static BOOTSTRAP_PRINTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 원본 `cli-main.ts` `interactiveBootstrapText`: 터미널에서 대화형 `launch`가 시작될 때(인쇄·내보내기·목록·모드·도움말·버전이 아니면) 무거운 초기화 전에 먼저 쓰는 문구.
fn interactive_bootstrap_text(rest: &[String], tty: bool) -> Option<&'static str> {
    if !tty {
        return None;
    }
    let blocked = rest.iter().any(|a| {
        matches!(a.as_str(), "--print" | "-p" | "--export" | "--list-models" | "--mode" | "--help" | "-h" | "--version" | "-v")
            || ["--print=", "--export=", "--list-models=", "--mode=", "--help=", "--version="].iter().any(|p| a.starts_with(p))
    });
    if blocked { None } else { Some("\u{1b}[?25h\u{1b}[38;5;45mGJC\u{1b}[0m warming workspace\r\n\r\n> ") }
}

/// glibc malloc의 아레나 수를 2로 묶는다(스레드마다 아레나가 늘며 생기는 단편화를 줄인다). 사용자가 `MALLOC_ARENA_MAX`를 주면 그 값을 따른다.
/// 실측(2026-11-30, TUI 도구 턴 600회 soak, 같은 release): RSS 149 → 133 MB, 턴 중앙값·p95(192·262 → 170·259 ms)와 턴당 CPU는 그대로다.
fn limit_malloc_arenas() {
    if std::env::var_os("MALLOC_ARENA_MAX").is_none() {
        // SAFETY: 다른 스레드가 뜨기 전 `main` 맨 앞에서 한 번 부른다.
        unsafe {
            libc::mallopt(libc::M_ARENA_MAX, 2);
        }
    }
}

fn main() -> ExitCode {
    limit_malloc_arenas();
    // 조정자 사이드카 서명 키는 자식 프로세스를 띄우기 전에 환경에서 거둔다(원본 session-state-sidecar 모듈 초기화).
    sidecar::signing::capture_signing_key();
    let argv: Vec<String> = std::env::args().skip(1).collect();
    // 원본 `main()` 맨 앞: tmux 소유자 감독자 진입. (`--internal-tmux-owner-isolation`은 서비스 cgroup 범위 실행 전용이라 옮기지 않았다.)
    if argv.first().map(String::as_str) == Some(managed_owner_supervisor::SUPERVISOR_ARG) {
        return ExitCode::from(managed_owner_supervisor::run(&argv));
    }
    // 원본 `cli-main.ts` 418~431: 내장 셸 사슬의 내부 진입(`--internal-bash-shell-worker|supervisor|runtime`, 인자 하나일 때만).
    if let [arg] = argv.as_slice()
        && let Some(code) = gjc_tools::shell_worker::run_internal(arg)
    {
        return ExitCode::from(code);
    }
    apply_startup_env();
    // 원본 `cli-main.ts` `isNotifyDaemonInternalFastPath`: 루트·명령 파서보다 먼저 받는다.
    if argv.first().map(String::as_str) == Some("notify") && argv.get(1).map(String::as_str) == Some("daemon-internal") {
        return ExitCode::from(subcmd::notify_daemon_internal(&argv));
    }
    // 원본 `runCliAfterAdmission`: 단독 `resume` 별칭, 그다음 루트 도움말·버전 빠른 길(`models presets`는 제외).
    let argv = root_cli::normalize_resume_alias(&argv);
    let models_presets = argv.first().map(String::as_str) == Some("models") && argv.get(1).map(String::as_str) == Some("presets");
    if !models_presets && root_cli::has_root_help_flag(&argv) {
        return print_stdout(&root_cli::root_help(APP_NAME, VERSION));
    }
    if root_cli::has_root_version_flag(&argv) {
        return print_stdout(&format!("{APP_NAME}/{VERSION}\n"));
    }
    // 원본 `routeModelsAlias`: `models …` → `--list-models …`.
    let argv = subcmd::route_models(&argv);
    // `sdk broker-internal`·`sdk broker run`(SDK 브로커 프로세스). 나머지 `sdk` 하위 명령은 아래 기존 경로.
    if let Some(code) = sdk_cmd::run(&argv) {
        return ExitCode::from(code);
    }
    // 서브커맨드(config·skills·session·quick-lane …): 원본 `isSubcommand` 규칙.
    if let Some(code) = subcmd::dispatch(&argv, APP_NAME) {
        return ExitCode::from(code);
    }
    // 만료된 저장 OAuth 자격은 요청 직전에 갱신해 `agent.db`에 다시 쓴다(원본 `AuthStorage.getApiKey`).
    gjc_session::set_oauth_refresh_hook(oauth_refresh::refresh_api_key);
    gjc_session::usage_fetch::set_row_refresh_hook(oauth_refresh::refresh_row_data);
    // `gjcn login [provider] [--manual]`, `gjcn logout [provider]`: 원본의 `/login`·`/logout` 슬래시 명령(원본 `gjc login`은 TUI를 띄워 `/login`을 실행한다).
    if matches!(argv.first().map(String::as_str), Some("login" | "/login" | "logout" | "/logout")) {
        return ExitCode::from(oauth_login::run_cli(&argv));
    }
    // `gjcn deep-interview|ralplan|state|codex-native-hook --help`: 명령 클래스 도움말(원본 `renderCommandHelp`).
    if let Some(command @ ("deep-interview" | "ralplan" | "state" | "codex-native-hook")) = argv.first().map(String::as_str)
        && let Some(help) = subcmd::workflow_help::help_for(APP_NAME, command, &argv[1..])
    {
        print!("{help}");
        return ExitCode::SUCCESS;
    }
    // `gjcn codex-native-hook`: Codex CLI UserPromptSubmit/Stop 스킬 상태 훅(원본 `gjc codex-native-hook`). stdin을 읽는다.
    if argv.first().map(String::as_str) == Some("codex-native-hook") {
        return codex_native_hook::run_cli();
    }
    // `gjcn state …`: 네이티브 워크플로 상태 명령(원본 `gjc state`).
    if argv.first().map(String::as_str) == Some("state") {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let done = workflow_state::run_cli(&argv[1..], &cwd, &workflow_state::new_session_id());
        print!("{}", done.stdout);
        if !done.stderr.is_empty() {
            eprintln!("{}", done.stderr);
        }
        return ExitCode::from(done.code as u8);
    }
    // `gjcn deep-interview <단계 동사>|approve-execution`: 심화 면접 상태 명령(원본 `gjc deep-interview`). 결정화(`--crystallize`)는 아직 없다.
    if argv.first().map(String::as_str) == Some("deep-interview") {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        if let Some(done) = workflow_state::run_deep_interview_cli(&argv[1..], &cwd) {
            print!("{}", done.stdout);
            if !done.stderr.is_empty() {
                eprintln!("{}", done.stderr);
            }
            return ExitCode::from(done.code as u8);
        }
    }
    // `gjcn ralplan "<task>"`: 합의 계획 실행 심기(원본 `gjc ralplan`). `--write`·`doctor`는 아직 없다.
    if argv.first().map(String::as_str) == Some("ralplan") {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let done = workflow_state::run_ralplan_cli(&argv[1..], &cwd);
        print!("{}", done.stdout);
        if !done.stderr.is_empty() {
            eprintln!("{}", done.stderr);
        }
        return ExitCode::from(done.code as u8);
    }
    // `gjcn autoresearch …`: 세션 범위 연구 임무 명령(원본 `gjc autoresearch`).
    if argv.first().map(String::as_str) == Some("autoresearch") {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let done = workflow_state::run_autoresearch_cli(&argv[1..], &cwd);
        print!("{}", done.stdout);
        if !done.stderr.is_empty() {
            eprintln!("{}", done.stderr);
        }
        return ExitCode::from(done.code as u8);
    }
    // `gjcn ultragoal …`: 영속 목표 원장 명령(원본 `gjc ultragoal`). 완료 체크포인트·검토·조향·계승은 아직 없다.
    if argv.first().map(String::as_str) == Some("ultragoal") {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        if let Some(done) = workflow_state::run_ultragoal_cli(&argv[1..], &cwd) {
            print!("{}", done.stdout);
            if !done.stderr.is_empty() {
                eprintln!("{}", done.stderr);
            }
            return ExitCode::from(done.code as u8);
        }
    }
    // `launch`(명시적 시작)와 `acp`(ACP 서버)는 루트 시작 흐름의 얇은 껍질이다. 그 밖의 원본 명령은 아직 없다.
    let first = argv.first().map(String::as_str);
    let is_acp = first == Some("acp");
    let is_launch = first == Some("launch");
    if root_cli::is_subcommand(first) && !is_acp && !is_launch {
        return not_supported_yet(first.unwrap_or_default());
    }
    let rest: Vec<String> = if is_acp || is_launch { argv[1..].to_vec() } else { argv.clone() };
    if !is_acp {
        let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
        if let Some(text) = interactive_bootstrap_text(&rest, tty) {
            print!("{text}");
            let _ = std::io::Write::flush(&mut std::io::stdout());
            BOOTSTRAP_PRINTED.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
    let command_help = if is_acp { acp_help() } else { root_cli::launch_help(APP_NAME) };
    // 빠른 길을 지나친 `--help`(예: `-w --help`)도 launch 명령 도움말을 보인다(원본 `run()`의 명령별 도움말).
    if has_command_help_flag(&rest) {
        return print_stdout(&command_help);
    }
    let mut args = match parse_args(&rest) {
        Ok(a) => a,
        Err(e) => return usage_error(&e.0, &command_help),
    };
    if is_acp {
        // 원본 `commands/acp.ts`: 알 수 없는 플래그는 `Unknown ACP option`, 터미널 인증이 아니면 모드를 acp로 고정한다.
        if !args.unknown_flags.is_empty() {
            return usage_error(&format!("Unknown ACP option: {}", args.unknown_flags.join(", ")), &command_help);
        }
        if args.acp_terminal_auth && args.mode.is_some() {
            return usage_error("--acp-terminal-auth only supports --mode acp", &command_help);
        }
        if !args.acp_terminal_auth {
            args.mode = Some("acp".to_string());
        }
    } else if args.mode.as_deref() != Some("acp")
        && let Err(e) = args.assert_local()
    {
        return usage_error(&e.0, &command_help);
    }
    // 원본 `assertMasterLaunchArgs`.
    if args.master && (args.print || args.mode.is_some() || args.export.is_some() || args.list_models.is_some() || args.no_session) {
        return uncaught("--master requires an interactive durable TUI launch");
    }
    // 원본 `commands/launch.ts` `run`: `-w/--worktree`를 걷어 worktree를 준비하고 그 폴더로 옮긴 뒤 남은 인자를 다시 해석한다.
    // `acp` 명령은 이 흐름을 거치지 않는다(원본 `commands/acp.ts`는 `-w`를 건너뛰기만 한다). 예약은 이 변수가 살아 있는 동안 쥔다.
    let _worktree_launch = if is_acp {
        None
    } else {
        let agent_dir = match Paths::from_env() {
            Ok(paths) => paths.agent_dir().to_path_buf(),
            Err(e) => return uncaught(&e),
        };
        match launch_worktree::launch(&rest, &agent_dir) {
            Ok(launched) => launched,
            Err(message) => return uncaught(&message),
        }
    };
    if let Some(launched) = &_worktree_launch {
        args = match parse_args(&launched.args) {
            Ok(a) => a,
            Err(e) => return usage_error(&e.0, &command_help),
        };
        if args.mode.as_deref() != Some("acp")
            && let Err(e) = args.assert_local()
        {
            return usage_error(&e.0, &command_help);
        }
        if args.master && (args.print || args.mode.is_some() || args.export.is_some() || args.list_models.is_some() || args.no_session) {
            return uncaught("--master requires an interactive durable TUI launch");
        }
    }
    // 원본 `commands/launch.ts`의 `launchDefaultTmuxIfNeeded`: 같은 자리(worktree 준비·인자 재해석 뒤)에서 tmux로 다시 시작한다.
    // `acp` 명령은 이 흐름을 거치지 않는다.
    if !is_acp {
        let launch_args: Vec<String> = _worktree_launch.as_ref().map(|l| l.args.clone()).unwrap_or_else(|| rest.clone());
        let cwd = match std::env::current_dir() {
            Ok(c) => c,
            Err(e) => return uncaught(&e.to_string()),
        };
        let ctx = launch_tmux::Context {
            args: &args,
            raw_args: &launch_args,
            project: cwd.to_string_lossy().into_owned(),
            cwd,
            worktree_branch: _worktree_launch.as_ref().and_then(|l| l.branch.clone()),
        };
        match launch_tmux::launch_default_tmux_if_needed(&ctx) {
            Ok(true) => return if launch_tmux::hangup_received() { ExitCode::from(129) } else { ExitCode::SUCCESS },
            Ok(false) => {}
            Err(message) => return uncaught(&message),
        }
    }
    if args.is_bare_resume() {
        let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
        if args.continue_recent || args.fork.is_some() || args.no_session {
            eprintln!("{BARE_RESUME_CONFLICT_ERROR}");
            return ExitCode::from(1);
        }
        if args.mode.is_some() || args.print || !tty {
            eprintln!("{BARE_RESUME_INTERACTIVE_ERROR}");
            return ExitCode::from(1);
        }
        return not_supported_yet("--resume without a session (session picker)");
    }
    // 원본 `assertMasterLaunchDisposition`: 마스터 세션은 대화형 TTY 시작만 받는다(비대화형·auto-print는 거부).
    if args.master && !std::io::stdin().is_terminal() {
        eprintln!("--master requires an interactive TTY launch");
        return ExitCode::from(1);
    }
    // 원본 `main.ts`: 루트 빠른 길을 지나친 `--version=…` 등은 접두사 없는 버전만 쓴다.
    if args.version {
        return print_stdout(&format!("{VERSION}\n"));
    }
    if args.mode.as_deref() == Some("acp") {
        let unsupported = args.acp_unsupported();
        if !unsupported.is_empty() {
            return uncaught(&format!(
                "Unsupported under SDK-backed ACP: {}. Use ACP session configuration or SDK controls after session creation.",
                unsupported.join(", ")
            ));
        }
    }
    // 목록·내보내기는 아래 플래그를 쓰기 전에 끝나므로 막지 않는다.
    if args.list_models.is_none()
        && args.export.is_none()
        && let Some(flag) = args.unsupported_flags().first()
    {
        return not_supported_yet(flag);
    }
    let mut out = Out::stdout();
    let code = match run(args, &mut out) {
        Ok(code) => code,
        Err(msg) => {
            eprintln!("{msg}");
            1
        }
    };
    finish(out, code)
}

/// chalk.red: `FORCE_COLOR`(0/false 제외)가 있으면 항상, 아니면 표준 출력이 터미널이고 `NO_COLOR`가 없고 `TERM`이 dumb이 아닐 때 색을 입힌다.
fn red(text: &str) -> String {
    colored(text, 31)
}

/// chalk.yellow: [`red`]와 같은 색 판정.
fn yellow(text: &str) -> String {
    colored(text, 33)
}

fn colored(text: &str, code: u8) -> String {
    let forced = std::env::var("FORCE_COLOR").ok().filter(|v| v != "0" && v != "false");
    let auto = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() && std::env::var("TERM").as_deref() != Ok("dumb");
    if forced.is_some() || (std::env::var_os("FORCE_COLOR").is_none() && auto) {
        format!("\x1b[{code}m{text}\x1b[39m")
    } else {
        text.to_string()
    }
}

fn finish(mut out: Out, code: u8) -> ExitCode {
    out.flush();
    ExitCode::from(code)
}

/// 원본 `@gajae-code/utils/env` 모듈 초기화: 프로젝트 `.env` 층·에이전트·설정 루트·홈 `.env`·홈 셸 rc를 프로세스 환경에 얹는다
/// (`gjc_core::startup_env`). 경로는 이어받은 환경으로 정한다. 홈을 못 정하면 프로젝트 층만 얹는다.
fn apply_startup_env() {
    let Ok(cwd) = std::env::current_dir() else { return };
    let paths = gjc_session::paths::Paths::from_env().ok();
    let sources = gjc_core::startup_env::Sources {
        cwd: &cwd,
        agent_env: paths.as_ref().map(gjc_session::paths::Paths::agent_env_file).unwrap_or_default(),
        config_root_env: paths.as_ref().map(gjc_session::paths::Paths::config_root_env_file).unwrap_or_default(),
        home: paths.as_ref().and_then(|p| p.home_env_file().parent().map(std::path::Path::to_path_buf)),
    };
    // SAFETY: 실행기·스레드를 띄우기 전이라 환경을 읽거나 쓰는 다른 스레드가 없다.
    unsafe { gjc_core::startup_env::apply(&sources) };
}

/// 원본 `applyTerminalControlFlagsToEnv`: `--no-pty`·`--no-title`(ACP 모드는 `--no-title` 포함)을 환경 변수로 옮긴다.
/// 명령줄이 사용자가 둔 `GJC_*` 값보다 우선하도록 정식 이름과 옛 `PI_*` 이름 둘 다 덮어쓴다.
/// `--no-pty`는 PTY 셸을 고르는 `bash-pty-selection`이 읽는 환경 변수이고, 이 구현의 bash는 PTY를 쓰지 않으므로 환경 변수만 남는다.
fn apply_terminal_control_flags_to_env(args: &Args) {
    // 이 시점에는 다른 스레드가 환경을 읽지 않는다(실행기 시작 전).
    unsafe {
        if args.no_pty {
            std::env::set_var("GJC_NO_PTY", "1");
            std::env::set_var("PI_NO_PTY", "1");
        }
        if args.no_title || args.mode.as_deref() == Some("acp") {
            std::env::set_var("GJC_NO_TITLE", "1");
            std::env::set_var("PI_NO_TITLE", "1");
        }
    }
}

/// 원본 `maybeAutoChdir`: `--allow-home`이 없고(원본의 `parsed.cwd`는 어떤 플래그도 채우지 않는다) 프로젝트 디렉터리가 홈이면
/// `~/tmp`, `/tmp`, `/var/tmp` 중 처음 있는 디렉터리로 옮긴다. 비교는 `normalizePathForComparison`(실제 경로)로 한다.
fn maybe_auto_chdir(args: &Args) {
    if args.allow_home {
        return;
    }
    let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from) else { return };
    let Ok(cwd) = std::env::current_dir() else { return };
    let real = |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    if real(&cwd) != real(&home) {
        return;
    }
    for candidate in [home.join("tmp"), PathBuf::from("/tmp"), PathBuf::from("/var/tmp")] {
        if candidate.is_dir() && std::env::set_current_dir(&candidate).is_ok() {
            return;
        }
    }
}

/// 원본 main.ts 2352~2365: `--clipboard-transport`·`--clipboard-ssh-host`를 영속하지 않는 오버라이드로 얹고,
/// ssh 전송인데 호스트가 없으면(플래그도 `clipboard.sshHost` 설정도) 빨간 오류를 내고 종료 코드 1로 끝낸다.
fn apply_clipboard_overrides(args: &Args, paths: &Paths, cwd: &std::path::Path) -> Result<(), String> {
    if let Some(t) = &args.clipboard_transport {
        gjc_session::set_runtime_override("clipboard.transport", serde_json::json!(t));
    }
    if let Some(h) = &args.clipboard_ssh_host {
        gjc_session::set_runtime_override("clipboard.sshHost", serde_json::json!(h));
    }
    if args.clipboard_transport.as_deref() == Some("ssh") {
        let settings = gjc_session::Settings::load(paths, cwd);
        if settings.get_str("clipboard.sshHost").is_none_or(str::is_empty) {
            return Err(red("Error: --clipboard-transport ssh requires --clipboard-ssh-host <alias> (or clipboard.sshHost in config)"));
        }
    }
    Ok(())
}

fn run(args: Args, out: &mut Out) -> Result<u8, String> {
    // 원본 `applyTerminalControlFlagsToEnv`(main.ts 2066)·`maybeAutoChdir`(main.ts 1521)는 설정·세션 초기화 전에 돈다.
    apply_terminal_control_flags_to_env(&args);
    maybe_auto_chdir(&args);

    let paths = Paths::from_env()?;
    // 원본 main.ts 2228: 전역 시작 인증 설정을 먼저 푼다. 틀린 설정은 목록·내보내기를 포함한 모든 루트 실행을 멈춘다.
    credential_selector::ensure_startup_auth(&paths)?;

    // 원본 main.ts 2257: `--export`는 설정·세션 초기화 전에 처리하고 바로 끝난다.
    if let Some(input) = &args.export {
        return match export_html::export_from_file(input, args.messages.first().map(String::as_str)) {
            Ok(path) => {
                out.write(&format!("Exported to: {path}\n"));
                Ok(0)
            }
            Err(message) => Err(red(&format!("Error: {message}"))),
        };
    }

    let cwd: PathBuf = std::env::current_dir().map_err(|e| format!("cannot determine working directory: {e}"))?;

    if let Some(pattern) = &args.list_models {
        let mut registry = ModelRegistry::load_for_list(&paths)?;
        registry.discover_local();
        print::list_models(&registry, pattern.as_deref(), out);
        return Ok(0);
    }

    // 원본 main.ts 2348: `--plan`/`GJC_PLAN_MODEL`/`PI_PLAN_MODEL`이 `plan` 모델 역할을 이번 실행만 덮는다.
    if let Some(plan) = args.plan.clone().or_else(|| ["GJC_PLAN_MODEL", "PI_PLAN_MODEL"].iter().find_map(|n| std::env::var(n).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()))) {
        gjc_session::set_runtime_override("modelRoles.plan", serde_json::json!(plan));
    }
    apply_clipboard_overrides(&args, &paths, &cwd)?;
    // 원본 main.ts 2392~2398: 자격 선택 플래그끼리·`--api-key`와는 함께 쓸 수 없다.
    for (cond, message) in [
        (args.api_key.is_some() && args.credential.is_some(), "--api-key and --credential cannot be used together"),
        (args.credential.is_some() && args.prefer_credential.is_some(), "--credential and --prefer-credential cannot be used together"),
        (args.api_key.is_some() && args.prefer_credential.is_some(), "--api-key and --prefer-credential cannot be used together"),
    ] {
        if cond {
            return Err(red(message));
        }
    }

    // ACP 모드: stdin·stdout의 JSON-RPC로 에이전트 노릇을 한다(`acp/`).
    if args.mode.as_deref() == Some("acp") {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().map_err(|e| format!("cannot start runtime: {e}"))?;
        return runtime.block_on(async { let code = acp::run_acp_mode(args, paths, cwd).await; gjc_tools::lsp::client::shutdown_all().await; gjc_mcp::shutdown_all().await; code });
    }

    // `#8140`/`#8141`/`#8187`: non-ACP `--mcp-config <symlink>` stderr warning (upstream `main.ts:1812-1815`).
    if let Some(mcp_config) = args.mcp_config.as_deref()
        && let Some(symlink) = gjc_mcp::find_exact_mcp_config_path_symlink(std::path::Path::new(mcp_config))
    {
        eprintln!("{}", yellow(&format!("Warning: {}", gjc_mcp::format_exact_mcp_config_symlink_warning(&symlink))));
    }

    // 호스트 모드는 stdin을 읽지 않고, 프롬프트는 SDK 연결로만 받는다.
    if args.mode.as_deref() == Some("host") {
        if !args.messages.is_empty() || !args.file_args.is_empty() {
            return Err("--mode host takes prompts from SDK clients; remove the prompt arguments.".into());
        }
        // 실행기의 future는 `Send`가 아니어도 되도록 이 스레드에서 돌린다. 연결 작업은 작업 스레드에서 돈다.
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().map_err(|e| format!("cannot start runtime: {e}"))?;
        let code = runtime.block_on(async { let code = host::run_host_mode(args, paths, cwd).await; gjc_tools::lsp::client::shutdown_all().await; gjc_mcp::shutdown_all().await; code });
        // 색인 잠금을 기다리는 막는 작업이 남아 있어도 종료를 붙잡지 않는다(해제는 이미 한도 안에서 시도했다).
        runtime.shutdown_timeout(std::time::Duration::from_millis(500));
        return code;
    }

    // 모드 결정 (계약 §3.3).
    let stdin_is_tty = std::io::stdin().is_terminal();
    let has_prepared_args = !args.messages.is_empty() || !args.file_args.is_empty();
    let piped = if stdin_is_tty { None } else { print::read_piped_input(has_prepared_args) };
    let explicit = args.print || args.mode.is_some();
    let has_prepared = piped.is_some() || has_prepared_args;
    if !explicit && !(!stdin_is_tty && has_prepared) {
        if stdin_is_tty && std::io::stdout().is_terminal() {
            let code = interactive::run(args, paths, cwd);
            // 붙어 있는 MCP 서버 프로세스를 정리한다(실행기가 끝난 뒤라 임시 런타임으로 돈다).
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
                rt.block_on(gjc_mcp::shutdown_all());
            }
            return code;
        }
        if stdin_is_tty {
            return Err("interactive mode needs a terminal on stdout; pass a prompt with -p/--print.".into());
        }
        return Err("stdin is not a TTY and no prompt or prepared input was provided; use -p/--print (or pass a prompt or @file) for non-interactive runs.".into());
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start runtime: {e}"))?;
    // 원본은 `beforeExit`에서 LSP 서버를 모두 닫는다(`lsp/client.ts` `shutdownAll`).
    runtime.block_on(async { let code = print::run_print_mode(args, paths, cwd, piped, out).await; gjc_tools::lsp::client::shutdown_all().await; gjc_mcp::shutdown_all().await; code })
}

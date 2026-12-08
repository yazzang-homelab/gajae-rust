//! `--tmux` 시작. 원본 `gjc-runtime/launch-tmux.ts`의 `launchDefaultTmuxIfNeeded`·`buildDefaultTmuxLaunchPlan`(Linux·네이티브 tmux 경로)와
//! `tmux-common.ts`의 세션 이름·프로필·창 제목, `commands/launch.ts`의 호출 자리.
//!
//! 언제 tmux로 다시 띄우나: `--tmux`가 있고, 정책(`GJC_LAUNCH_POLICY`=direct 또는 `GJC_NO_TMUX`=1이면 직접)이 tmux이며, `$TMUX`·`GJC_TMUX_LAUNCHED=1`이 없고,
//! 표준 입출력이 모두 터미널이며 도움말·버전·`-p`·`--mode`·`--export`·`--list-models`가 아닐 때다. 그 밖에는 `false`를 돌려 직접 시작을 잇는다.
//! 이미 tmux 안이면 창 이름만 `GJC-<프로젝트>-<브랜치>`로 바꾼다(`--tmux` 없이도 대화형 시작이면 항상). tmux가 없으면 안내를 내고 `true`(종료 0).
//!
//! 원본과 다른 점(범위 밖): Windows psmux 공급자(`ProviderAuthority`·PowerShell 안쪽 명령·psmux 재시도), macOS 감독자, 조정자 사이드카 서명 키 부트스트랩
//! (서명 키가 있으면 명시 거절), 프로젝트 `.env` 걸러내기(이 구현은 `.env`를 환경으로 읽지 않는다), 자식 쪽 입장 검사. 안쪽 실행 파일은 현재 실행 파일 경로를
//! 그대로 쓴다(원본은 `gjc*` 이름만 받는다).

use crate::args::Args;
use crate::managed_owner_supervisor as supervisor;
use crate::subcmd::owner::{self, lifecycle_paths};
use crate::subcmd::owner_gen::{self, Baseline};
use crate::subcmd::owner_plan::{self, PlanRequest, Server, SpawnResult};
use crate::subcmd::session_create::sanitize_token;
use crate::subcmd::tmux as tmux_sub;
use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const LAUNCHED_ENV: &str = "GJC_TMUX_LAUNCHED";
const WINDOW_LABEL_MAX_WIDTH: usize = 48;
const TITLE_PREFIX_WINDOW: &str = "GJC-";
const TITLE_PREFIX_TERMINAL: &str = "GJC: ";
const ROOT_TITLE_OPTION: &str = "@gjc-root-terminal-title";
const ROOT_TITLE_SESSION_OPTION: &str = "@gjc-root-terminal-title-session";
const DYNAMIC_SESSION_TITLE: &str = "GJC: #{session_name}";

type Env = BTreeMap<String, String>;

/// 호출자가 넘기는 시작 맥락(원본 `TmuxLaunchContext`의 쓰이는 필드).
pub struct Context<'a> {
    pub args: &'a Args,
    pub raw_args: &'a [String],
    pub cwd: PathBuf,
    /// worktree 시작이면 그 브랜치(분리된 HEAD면 `None`).
    pub worktree_branch: Option<String>,
    pub project: String,
}

fn snapshot_env() -> Env {
    std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect()
}

fn trimmed(env: &Env, name: &str) -> Option<String> {
    env.get(name).map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// 원본이 stderr에 쓰는 진단(`safeStderrWrite`): 줄바꿈을 덧붙이지 않는다.
fn diagnostic(message: &str) {
    let mut err = std::io::stderr();
    let _ = err.write_all(message.as_bytes());
    let _ = err.flush();
}

/// 원본 `parseLaunchPolicy`: `true`면 직접(direct) 시작.
fn policy_is_direct(env: &Env) -> bool {
    match env.get("GJC_LAUNCH_POLICY").map(|v| v.trim().to_lowercase()).as_deref() {
        Some("direct") => return true,
        Some("tmux") => return false,
        _ => {}
    }
    matches!(env.get("GJC_NO_TMUX").map(String::as_str), Some("1" | "true"))
}

/// 원본 `isInteractiveRootLaunch`.
fn is_interactive_root_launch(args: &Args, stdin_tty: bool, stdout_tty: bool) -> bool {
    stdin_tty && stdout_tty && !args.version && !args.print && args.mode.is_none() && args.export.is_none() && args.list_models.is_none()
}

fn tty_state() -> (bool, bool) {
    (std::io::stdin().is_terminal(), std::io::stdout().is_terminal())
}

/// `Bun.which`: 경로 구분자가 있으면 그 파일, 없으면 `PATH`에서 실행 가능한 파일.
fn which(command: &str, env: &Env) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let executable = |p: &Path| p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    if command.contains('/') {
        return executable(Path::new(command));
    }
    env.get("PATH").is_some_and(|path| path.split(':').filter(|d| !d.is_empty()).any(|d| executable(&Path::new(d).join(command))))
}

fn shell_quote(value: &str) -> String {
    if value.is_empty() { "''".into() } else { format!("'{}'", value.replace('\'', "'\\''")) }
}

/// 원본 `readCurrentBranch`.
fn read_current_branch(cwd: &Path) -> Option<String> {
    let out = Command::new("git").args(["symbolic-ref", "--quiet", "--short", "HEAD"]).current_dir(cwd).stderr(Stdio::null()).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|b| !b.is_empty())
}

// ───────────────────────── 창 제목 ─────────────────────────

fn visible_width(text: &str) -> usize {
    gjc_tui::utils::visible_width(text)
}

fn truncate_visible(value: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if visible_width(value) <= max {
        return value.to_string();
    }
    if max == 1 {
        return "…".into();
    }
    let mut result = String::new();
    for c in value.chars() {
        if visible_width(&format!("{result}{c}…")) > max {
            break;
        }
        result.push(c);
    }
    format!("{result}…")
}

fn truncate_visible_tail(value: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if visible_width(value) <= max {
        return value.to_string();
    }
    if max == 1 {
        return "…".into();
    }
    let mut result = String::new();
    for c in value.chars().rev() {
        if visible_width(&format!("…{c}{result}")) > max {
            break;
        }
        result.insert(0, c);
    }
    format!("…{result}")
}

fn title_segment(value: &str) -> String {
    regex::Regex::new(":+").unwrap().replace_all(value, "-").into_owned()
}

fn window_project_name(project: &str) -> String {
    let t = project.trim();
    if t.is_empty() || t.chars().all(|c| c == '.') {
        return "gjc".into();
    }
    if let Some(rest) = t.strip_prefix('.') {
        return title_segment(&format!("dot-{}", rest.trim_start_matches('.')));
    }
    title_segment(t)
}

/// 원본 `buildGjcTmuxPrefixedTitle`.
fn prefixed_title(prefix: &str, cwd: &str, branch: Option<&str>) -> String {
    let resolved = owner::resolve_path(cwd);
    let base = Path::new(&resolved).file_name().map(|n| n.to_string_lossy().into_owned()).filter(|n| !n.is_empty()).unwrap_or_else(|| "gjc".into());
    let project_title = format!("{prefix}{}", window_project_name(&base));
    let branch = title_segment(branch.map(str::trim).unwrap_or(""));
    if branch.is_empty() {
        return truncate_visible(&project_title, WINDOW_LABEL_MAX_WIDTH);
    }
    let full = format!("{project_title}-{branch}");
    if visible_width(&full) <= WINDOW_LABEL_MAX_WIDTH {
        return full;
    }
    let remaining = WINDOW_LABEL_MAX_WIDTH as isize - visible_width(&project_title) as isize - 1;
    if remaining <= 0 {
        return truncate_visible(&project_title, WINDOW_LABEL_MAX_WIDTH);
    }
    format!("{project_title}-{}", truncate_visible_tail(&branch, remaining as usize))
}

pub fn window_title(cwd: &str, branch: Option<&str>) -> String {
    prefixed_title(TITLE_PREFIX_WINDOW, cwd, branch)
}

fn root_terminal_title(cwd: &str, branch: Option<&str>) -> String {
    prefixed_title(TITLE_PREFIX_TERMINAL, cwd, branch)
}

fn sanitize_root_title(title: &str) -> String {
    let cleaned: String = title.chars().filter(|c| !matches!(*c as u32, 0..=0x1f | 0x7f..=0x9f)).collect();
    let t = cleaned.trim();
    if t.is_empty() { "GJC".into() } else { t.into() }
}

fn root_title_format(session_name: &str) -> String {
    if !session_name.starts_with(tmux_sub::SESSION_PREFIX) {
        return DYNAMIC_SESSION_TITLE.into();
    }
    format!("#{{?#{{==:#{{{ROOT_TITLE_SESSION_OPTION}}},#{{session_name}}}},#{{{ROOT_TITLE_OPTION}}},{DYNAMIC_SESSION_TITLE}}}")
}

fn root_title_commands(target: &str, session_name: &str, title: &str) -> Vec<Vec<String>> {
    let set = |opt: &str, v: &str| vec!["set-option".to_string(), "-t".into(), target.into(), opt.into(), v.into()];
    vec![set(ROOT_TITLE_OPTION, &sanitize_root_title(title)), set(ROOT_TITLE_SESSION_OPTION, session_name), set("set-titles", "on"), set("set-titles-string", &root_title_format(session_name))]
}

/// 원본 `shouldSetGjcTmuxRootTerminalTitle`.
fn should_set_root_title(args: &Args, env: &Env) -> bool {
    let set = |n: &str| env.get(n).is_some_and(|v| !v.is_empty());
    !args.no_title && !(set("GJC_NO_TITLE") || set("PI_NO_TITLE"))
}

// ───────────────────────── tmux 실행 ─────────────────────────

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// 제어 명령: 표준 입출력을 모두 파이프로 잡는다(원본 `controlOptions`).
fn control(tmux: &str, args: &[String]) -> Run {
    match Command::new(tmux).args(args).stdin(Stdio::null()).output() {
        Ok(o) => Run { code: o.status.code(), stdout: String::from_utf8_lossy(&o.stdout).into_owned(), stderr: String::from_utf8_lossy(&o.stderr).into_owned() },
        Err(e) => Run { code: None, stdout: String::new(), stderr: e.to_string() },
    }
}

fn control_str(tmux: &str, args: &[&str]) -> Run {
    control(tmux, &args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
}

/// 원본 `sanitizeTmuxDiagnostic`: 제어 문자·터미널 이스케이프를 걷어 내고 240 코드포인트까지.
fn sanitize_diagnostic(stderr: &str) -> String {
    let re = regex::Regex::new(r"(?:\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)?|[PX^_][^\x1b]*(?:\x1b\\)?|.)?|\u{9b}[0-?]*[ -/]*[@-~]|\u{9d}[^\x07\x1b\u{9c}]*(?:\x07|\x1b\\|\u{9c})?|[\x00-\x1f\x7f-\u{9f}])").unwrap();
    re.replace_all(stderr, "").trim().chars().take(240).collect()
}

fn launch_diagnostic(stage: &str, stderr: &str) -> String {
    let detail = sanitize_diagnostic(stderr);
    let suffix = if detail.is_empty() { String::new() } else { format!(" {detail}") };
    format!("gjc --tmux failed after creating tmux session: {stage}.{suffix}\n")
}

/// 호출자 터미널 크기(열, 행). 표준 출력이 터미널이 아니거나 0이면 `None`.
fn terminal_size() -> Option<(u32, u32)> {
    if !std::io::stdout().is_terminal() {
        return None;
    }
    // SAFETY: winsize 구조체를 0으로 채워 TIOCGWINSZ에 넘긴다.
    let ws = unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) != 0 {
            return None;
        }
        ws
    };
    (ws.ws_col > 0 && ws.ws_row > 0).then_some((u32::from(ws.ws_col), u32::from(ws.ws_row)))
}

/// 원본 `parseTmuxStatusLineCount`.
fn parse_status_lines(value: &str) -> u32 {
    let n = value.trim().to_lowercase();
    if n.is_empty() || n == "off" || n == "0" {
        return 0;
    }
    if n == "on" {
        return 1;
    }
    let digits: String = n.chars().take_while(char::is_ascii_digit).collect();
    match digits.parse::<u32>() {
        Ok(v) if v > 0 => v,
        _ => 1,
    }
}

// ───────────────────────── 계획 ─────────────────────────

/// 원본 `TmuxLaunchPlan`(네이티브 tmux).
struct Plan {
    tmux: String,
    session_name: String,
    /// `new-session` 인자(안쪽 명령은 소유자 수명주기 준비 때 마지막 칸을 채운다).
    new_session_args: Vec<String>,
    initial_size: Option<(u32, u32)>,
    branch: Option<String>,
    project: String,
    session_id: String,
    state_file: String,
    attach_session: Option<String>,
    owner_generation: Option<String>,
    baseline: Option<Baseline>,
    created_session_id: Option<String>,
    created_server: Option<(i64, String)>,
}

impl Plan {
    fn state_dir(&self) -> String {
        Path::new(&self.state_file).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| ".".into())
    }
    /// 원본 `createdSessionExactTarget`.
    fn exact_target(&self) -> String {
        self.created_session_id.clone().unwrap_or_else(|| tmux_sub::exact_session_target(&self.session_name))
    }
    /// 원본 `createdSessionOptionTarget`: 네이티브 id가 있으면 그것(`$N:`), 없으면 정확한 이름.
    fn option_target(&self) -> String {
        match &self.created_session_id {
            Some(id) => format!("{id}:"),
            None => tmux_sub::exact_option_target(&self.session_name),
        }
    }
}

fn base36(mut n: u128) -> String {
    if n == 0 {
        return "0".into();
    }
    let mut out = Vec::new();
    while n > 0 {
        out.push(b"0123456789abcdefghijklmnopqrstuvwxyz"[(n % 36) as usize]);
        n /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

/// 원본 `buildGjcTmuxSessionName`: `GJC_TMUX_SESSION`이 있으면 그것, 없으면 `gajae_code_[브랜치_]<시각36진>_<무작위8>`.
fn build_session_name(env: &Env, branch: Option<&str>) -> String {
    if let Some(explicit) = trimmed(env, "GJC_TMUX_SESSION") {
        return explicit;
    }
    let ts = base36(chrono::Utc::now().timestamp_millis() as u128);
    let id: String = (0..8).map(|_| base36(u128::from(rand::random::<u32>() % 36))).collect();
    let slug = branch.filter(|b| !b.is_empty()).map(|b| format!("{}_", sanitize_token(b))).unwrap_or_default();
    format!("{}{slug}{ts}_{id}", tmux_sub::SESSION_PREFIX)
}

/// 원본 `canonicalManagedStateFile`.
fn canonical_state_file(cwd: &str, file: &str) -> String {
    let anchor = owner::resolve_path(&format!("{cwd}/.gjc"));
    let resolved = owner::resolve_path(file);
    let Some(tail) = resolved.strip_prefix(&format!("{anchor}/")) else { return file.to_string() };
    if let Ok(real) = std::fs::canonicalize(&anchor) {
        return format!("{}/{tail}", real.to_string_lossy());
    }
    match std::fs::canonicalize(owner::resolve_path(cwd)) {
        Ok(real) => format!("{}/.gjc/{tail}", real.to_string_lossy()),
        Err(_) => file.to_string(),
    }
}

/// 서명 키가 걸린 시작은 부트스트랩 끝점이 필요하다(범위 밖). 원본의 부분 설정 오류 문구는 그대로 쓴다.
fn check_signing_env(env: &Env) -> Result<(), String> {
    use crate::sidecar::signing::{KEY_ID_ENV, REQUIRED_ENV, SIGNING_KEY_ENV, has_key};
    let marker = trimmed(env, REQUIRED_ENV);
    let key_id = trimmed(env, KEY_ID_ENV);
    if marker.is_none() && key_id.is_none() && !has_key() && !env.contains_key(SIGNING_KEY_ENV) {
        return Ok(());
    }
    if marker.as_deref() != Some("true") || !has_key() || !key_id.as_deref().is_some_and(|k| k.len() == 64 && k.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))) {
        return Err("Coordinator sidecar signing key is required for this tmux launch.".into());
    }
    Err("--tmux with a coordinator sidecar signing key is not supported yet".into())
}

/// 원본 `buildDefaultTmuxLaunchPlan`. 적용되지 않으면 `None`; tmux가 없으면 안내를 내고 `None`.
fn build_plan(ctx: &Context, env: &Env) -> Result<Option<Plan>, String> {
    if !ctx.args.tmux || policy_is_direct(env) {
        return Ok(None);
    }
    if env.get("TMUX").is_some_and(|v| !v.is_empty()) || env.get(LAUNCHED_ENV).map(String::as_str) == Some("1") {
        return Ok(None);
    }
    let (stdin_tty, stdout_tty) = tty_state();
    if !is_interactive_root_launch(ctx.args, stdin_tty, stdout_tty) {
        return Ok(None);
    }
    let cwd = ctx.cwd.to_string_lossy().into_owned();
    let branch = ctx.worktree_branch.clone().or_else(|| read_current_branch(&ctx.cwd));
    let project = ctx.project.clone();
    let session_name = build_session_name(env, branch.as_deref());
    let tmux = tmux_sub::tmux_command();
    let session_id = trimmed(env, "GJC_COORDINATOR_SESSION_ID").unwrap_or_else(|| session_name.clone());
    // 세션 루트는 조정자/tmux 정체성이 아니라 활성 GJC 세션(`GJC_SESSION_ID`)을 키로 한다.
    let gjc_session_id = trimmed(env, "GJC_SESSION_ID").unwrap_or_else(|| session_id.clone());
    let slug = sanitize_token(&session_name);
    let segment = owner::encode_uri_component(&gjc_session_id).replace('.', "%2E");
    let derived = format!("{cwd}/.gjc/_session-{segment}/runtime/tmux-sessions/{slug}.json");
    let state_file = trimmed(env, "GJC_COORDINATOR_SESSION_STATE_FILE").unwrap_or_else(|| canonical_state_file(&cwd, &derived));
    check_signing_env(env)?;
    if !which(&tmux, env) {
        diagnostic("gjc --tmux requested but no tmux executable was found; cannot continue without a tmux-backed session.\n");
        return Ok(None);
    }
    let allows_attach = ctx.args.continue_recent || trimmed(env, "GJC_TMUX_SESSION").is_some();
    let attach_session = if allows_attach { find_existing_session(env, &project, branch.as_deref())? } else { None };
    let status_lines = control_str(&tmux, &["show-options", "-gqv", "status"]);
    let status_lines = if status_lines.code == Some(0) { parse_status_lines(&status_lines.stdout) } else { 0 };
    let initial_size = terminal_size().map(|(c, r)| (c, r.saturating_sub(status_lines).max(1)));
    let mut new_session_args: Vec<String> = vec!["new-session".into(), "-d".into()];
    if let Some((c, r)) = initial_size {
        new_session_args.extend(["-x".into(), c.to_string(), "-y".into(), r.to_string()]);
    }
    new_session_args.extend(["-s".into(), session_name.clone(), "-c".into(), cwd.clone(), "-P".into(), "-F".into(), "#{session_id}".into(), String::new()]);
    Ok(Some(Plan { tmux, session_name, new_session_args, initial_size, branch, project, session_id, state_file, attach_session, owner_generation: None, baseline: None, created_session_id: None, created_server: None }))
}

/// 원본 `findExistingSessionForLaunch`: 명시 이름이면 이름으로, 아니면 프로젝트·브랜치·현재 버전이 같은 세션.
fn find_existing_session(env: &Env, project: &str, branch: Option<&str>) -> Result<Option<String>, String> {
    let (sessions, _) = tmux_sub::list_gjc_sessions()?;
    if let Some(explicit) = trimmed(env, "GJC_TMUX_SESSION") {
        return Ok(sessions.into_iter().find(|s| s.name == explicit).map(|s| s.name));
    }
    let scoped = sessions.into_iter().find(|s| s.project.as_deref() == Some(project) && match branch.filter(|b| !b.is_empty()) {
        Some(b) => s.branch.as_deref() == Some(b),
        None => s.branch.is_none(),
    });
    Ok(scoped.filter(|s| s.version.as_deref() == Some(crate::VERSION)).map(|s| s.name))
}

// ───────────────────────── 소유자 수명주기 준비·안쪽 명령 ─────────────────────────

/// 원본 `buildInnerCommand`(감독 경로): `exec env GJC_TMUX_LAUNCHED=1 K='v'… <exe> --internal-managed-owner-supervisor -- <exe> <인자…>`.
fn inner_command(exe: &str, raw_args: &[String], extra_env: &[(String, String)]) -> String {
    let child_args: Vec<&String> = raw_args.iter().filter(|a| a.as_str() != "--tmux").collect();
    let mut invocation: Vec<String> = vec![exe.to_string(), supervisor::SUPERVISOR_ARG.to_string(), "--".to_string(), exe.to_string()];
    invocation.extend(child_args.into_iter().cloned());
    let assignments: String = extra_env.iter().map(|(k, v)| format!(" {k}={}", shell_quote(v))).collect();
    format!("exec env {LAUNCHED_ENV}=1{assignments} {}", invocation.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" "))
}

fn current_exe() -> Result<String, String> {
    std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).map_err(|_| "Unable to determine the current GJC executable for tmux launch; Bun virtual paths and PATH fallback are not accepted.".to_string())
}

/// 원본 `prepareManagedOwnerLifecycle`: 기준선을 잡고 세대·실행·화신 id를 정해 안쪽 명령을 만든다. 오류는 원본 `Error` 메시지.
fn prepare_managed_owner_lifecycle(plan: &mut Plan, raw_args: &[String], env: &Env) -> Result<(), String> {
    if plan.owner_generation.is_some() {
        return Ok(());
    }
    let state_dir = plan.state_dir();
    // 감독자는 절대 경로이고 `..`이 없는 상태 폴더만 받는다. 어휘 정규화는 링크 뒤의 `..`을 바꿔 버리므로 고치지 않고 거절한다.
    if !supervisor::state_dir_accepted(&state_dir) {
        return Err("gjc_tmux_state_file_pin_unsafe".into());
    }
    let baseline = owner_gen::capture_baseline(&state_dir, &plan.session_id)?;
    let replacement = owner_gen::resolve_predecessor(&state_dir, &plan.session_id, &baseline)?;
    let generation = uuid::Uuid::new_v4().to_string();
    let run_id = uuid::Uuid::new_v4().to_string();
    let incarnation = uuid::Uuid::new_v4().to_string();
    let exe = current_exe()?;
    // 되돌릴 수 있는 묶음의 읽기 한도(64KiB)를 JSON 이스케이프 뒤에도 넘지 않는지 세션을 만들기 전에 확인한다.
    let child_argv: Vec<&String> = std::iter::once(&exe).chain(raw_args.iter().filter(|a| a.as_str() != "--tmux")).collect();
    if serde_json::to_string(&child_argv).map(|s| s.len()).unwrap_or(0) > supervisor::RECOVERABLE_COMMAND_MAX_BYTES {
        return Err("managed_owner_command_too_large: pass a large prompt through a file (@file) instead".into());
    }
    let mut extra: Vec<(String, String)> = Vec::new();
    if let Some(v) = trimmed(env, "GJC_SESSION_ID") {
        extra.push(("GJC_SESSION_ID".into(), v));
    }
    extra.push(("GJC_COORDINATOR_SESSION_ID".into(), plan.session_id.clone()));
    extra.push(("GJC_COORDINATOR_SESSION_STATE_FILE".into(), plan.state_file.clone()));
    extra.push(("GJC_TMUX_ACTIVE_SESSION".into(), plan.session_name.clone()));
    extra.push(("GJC_TMUX_OWNER_GENERATION".into(), generation.clone()));
    extra.push(("GJC_TMUX_OWNER_STATE_DIR".into(), state_dir));
    extra.push(("GJC_TMUX_OWNER_SERVER_KEY".into(), plan.tmux.clone()));
    extra.push((supervisor::RUN_ID_ENV.into(), run_id));
    extra.push((supervisor::INCARNATION_ENV.into(), incarnation));
    extra.push((supervisor::LAUNCH_BASELINE_ENV.into(), baseline.token()));
    if let Some(e) = replacement {
        extra.push(("GJC_MANAGED_OWNER_PREDECESSOR_TOKEN".into(), e.predecessor_token));
        extra.push(("GJC_MANAGED_OWNER_PREDECESSOR_GENERATION".into(), e.generation));
        extra.push(("GJC_MANAGED_OWNER_PREDECESSOR_RUN_ID".into(), e.run_id));
        extra.push(("GJC_MANAGED_OWNER_PREDECESSOR_INCARNATION".into(), e.incarnation));
        extra.push(("GJC_MANAGED_OWNER_TRANSCRIPT_PATH".into(), env.get("GJC_SESSION_FILE").cloned().unwrap_or_default()));
    }
    let command = inner_command(&exe, raw_args, &extra);
    if let Some(last) = plan.new_session_args.last_mut() {
        *last = command;
    }
    plan.baseline = Some(baseline);
    plan.owner_generation = Some(generation);
    Ok(())
}

/// 원본 `prepareOwnerLifecycleRootSync`: 있으면 소유자 전용인지 확인(고치지 않는다), 없으면 0700으로 만든다.
fn prepare_lifecycle_root(root: &str) -> Result<(), String> {
    let target = owner::resolve_path(root);
    owner::assert_no_linked_component(&target)?;
    let exists = std::fs::symlink_metadata(&target).is_ok();
    if exists && owner::verify_owner_only(&target, "directory").is_err() {
        return Err("owner_lifecycle_root_unsafe".into());
    }
    if !owner::ensure_dir(&target) || owner::verify_owner_only(&target, "directory").is_err() {
        return Err("owner_lifecycle_root_unsafe".into());
    }
    Ok(())
}

// ───────────────────────── 프로필 ─────────────────────────

fn env_disabled(env: &Env, name: &str) -> bool {
    matches!(env.get(name).map(|v| v.trim().to_lowercase()).as_deref(), Some("0" | "false" | "off" | "no"))
}

/// 원본 `buildGjcTmuxProfileCommands`(+ 필수 소유 표식 명령). 각 항목이 `tmux` 인자 한 벌.
fn profile_commands(target: &str, env: &Env, plan: &Plan) -> Vec<Vec<String>> {
    let set = |opt: &str, v: &str| vec!["set-option".to_string(), "-t".into(), target.into(), opt.into(), v.into()];
    let mut commands: Vec<Vec<String>> = Vec::new();
    if let Some(b) = plan.branch.as_deref().filter(|b| !b.is_empty()) {
        commands.push(set(tmux_sub::BRANCH_OPTION, b));
        commands.push(set(tmux_sub::BRANCH_SLUG_OPTION, &sanitize_token(b)));
    }
    if !plan.project.is_empty() {
        commands.push(set(tmux_sub::PROJECT_OPTION, &plan.project));
    }
    commands.push(set(tmux_sub::SESSION_ID_OPTION, &plan.session_id));
    commands.push(set(tmux_sub::SESSION_STATE_FILE_OPTION, &plan.state_file));
    if let Some(g) = &plan.owner_generation {
        commands.push(set(tmux_sub::OWNER_GENERATION_OPTION, g));
    }
    commands.push(set(tmux_sub::OWNER_SERVER_KEY_OPTION, &plan.tmux));
    commands.push(set(tmux_sub::VERSION_OPTION, crate::VERSION));
    commands.push(set(tmux_sub::PROFILE_OPTION, tmux_sub::PROFILE_VALUE));
    if env_disabled(env, "GJC_TMUX_PROFILE") {
        return commands;
    }
    commands.push(set("set-clipboard", "on"));
    commands.push(vec!["set-window-option".into(), "-t".into(), target.into(), "mode-style".into(), "fg=colour231,bg=colour60".into()]);
    if !env_disabled(env, "GJC_MOUSE") {
        commands.insert(0, set("mouse", "on"));
    }
    commands
}

/// 필수 소유 표식 옵션(원본 `requiredProfileFailure`).
fn is_required_option(command: &[String]) -> bool {
    let key = command.get(command.len().wrapping_sub(2)).map(String::as_str).unwrap_or("");
    ["@gjc-profile", "@gjc-session-id", "@gjc-session-state-file", "@gjc-owner-generation", "@gjc-owner-server-key"].contains(&key)
}

/// 원본 `applyGjcTmuxProfile`: 명령마다 따로 실행하고 실패한 것의 (명령, stderr)를 돌려준다.
fn apply_profile(plan: &Plan, env: &Env, target: &str) -> Vec<(Vec<String>, String)> {
    let mut failures = Vec::new();
    for command in profile_commands(target, env, plan) {
        let run = control(&plan.tmux, &command);
        if run.code != Some(0) {
            failures.push((command, run.stderr));
        }
    }
    failures
}

// ───────────────────────── 세션 증명·정리 ─────────────────────────

/// 원본 `isCreatedTmuxSessionIdentityStable`(네이티브): 서버와 `$N`↔이름 묶음이 만든 직후와 같다.
fn identity_stable(tmux: &str, name: &str, native: &str, pid: i64, start: &str) -> bool {
    let same = |s: &Server| s.ident() == Some((pid, start));
    let before = owner_plan::probe_server(tmux, &tmux_sub::full_env());
    if !same(&before) {
        return false;
    }
    let binding = control_str(tmux, &["display-message", "-p", "-t", native, "#{session_id}\t#{session_name}"]);
    let after = owner_plan::probe_server(tmux, &tmux_sub::full_env());
    binding.code == Some(0) && binding.stdout.trim() == format!("{native}\t{name}") && same(&after)
}

fn plan_identity_stable(plan: &Plan) -> bool {
    match (&plan.created_session_id, &plan.created_server) {
        (Some(native), Some((pid, start))) => identity_stable(&plan.tmux, &plan.session_name, native, *pid, start),
        _ => false,
    }
}

/// 원본 `cleanupCreatedTmuxSession`: 서버 pid·`$N`·이름이 모두 맞을 때만 지운다. 확신이 없으면 오류.
fn cleanup_exact(tmux: &str, name: &str, native: &str, pid: i64, start: &str) -> Result<(), String> {
    let uncertain = || "gjc_tmux_exact_cleanup_uncertain".to_string();
    if !identity_stable(tmux, name, native, pid, start) {
        return Err(uncertain());
    }
    let predicate = format!("#{{&&:#{{==:#{{pid}},{pid}}},#{{&&:#{{==:#{{session_id}},{native}}},#{{==:#{{session_name}},{name}}}}}}}");
    let then = format!("kill-session -t {native} \\; display-message -p __gjc_tmux_guarded_cleanup_ok__");
    let guarded = control_str(tmux, &["if-shell", "-t", native, "-F", &predicate, &then, "display-message -p __gjc_tmux_guarded_cleanup_refused__"]);
    if guarded.code != Some(0) || guarded.stdout.trim() != "__gjc_tmux_guarded_cleanup_ok__" {
        return Err(uncertain());
    }
    Ok(())
}

/// 원본 `cleanupCreatedTmuxSessionBeforePublicationFailure`: 발행 전에는 증명이 아직 맞을 때만 정리하고, 아니면 보존한다.
fn cleanup_before_publication_failure(plan: &Plan) {
    if plan_identity_stable(plan)
        && let (Some(native), Some((pid, start))) = (&plan.created_session_id, &plan.created_server)
    {
        let _ = cleanup_exact(&plan.tmux, &plan.session_name, native, *pid, start);
    }
}

/// 원본 `proveGjcTmuxSessionMutationTarget`: 재사용 가능한 이름이 한 서버의 한 불변 세션을 가리키는지 증명한다. (`$N`, 서버 pid, 시작 시각)
fn prove_mutation_target(name: &str) -> Result<(String, i64, String), String> {
    let target = tmux_sub::status_session(name)?.name;
    if tmux_sub::read_profile(&target, false) != tmux_sub::PROFILE_VALUE {
        return Err(format!("gjc_tmux_session_not_managed:{name}"));
    }
    let first = tmux_sub::require_safe_server(false)?;
    let native = tmux_sub::read_native_session_id(&target, false).ok_or_else(|| format!("gjc_tmux_owner_unverifiable:{name}"))?;
    if tmux_sub::read_native_session_id(&native, false).as_deref() != Some(native.as_str()) || tmux_sub::read_profile(&native, false) != tmux_sub::PROFILE_VALUE {
        return Err(format!("gjc_tmux_owner_changed:{name}"));
    }
    let last = tmux_sub::require_safe_server(false)?;
    if last != first {
        return Err(format!("gjc_tmux_owner_changed:{name}"));
    }
    Ok((native, last.pid, last.start_time))
}

// ───────────────────────── 세션 만들기 ─────────────────────────

struct Created {
    code: Option<i32>,
    stderr: String,
}

fn strip_project_session_ownership_override_env(env: &mut Env, snapshot: &gjc_session::ProjectDotenvSnapshot) {
    if let Some(val) = env.get(gjc_session::SESSION_OWNERSHIP_ENV)
        && gjc_session::ownership::mode::trusted_session_ownership_override(Some(val), snapshot).is_none()
    {
        env.remove(gjc_session::SESSION_OWNERSHIP_ENV);
    }
}

fn strip_project_session_ownership_override_pairs(env: &mut Vec<(String, String)>, snapshot: &gjc_session::ProjectDotenvSnapshot) {
    env.retain(|(k, v)| {
        k != gjc_session::SESSION_OWNERSHIP_ENV
            || gjc_session::ownership::mode::trusted_session_ownership_override(Some(v), snapshot).is_some()
    });
}

/// 원본 `createIsolatedTmuxSession`: 서버가 서비스 cgroup 안이면 새 범위에서, 아니면 그대로 `new-session`을 실행하고 서버를 다시 증명한다.
fn create_isolated_session(plan: &mut Plan, dotenv_snapshot: &gjc_session::ProjectDotenvSnapshot) -> Created {
    let state_dir = plan.state_dir();
    let generation = plan.owner_generation.clone().unwrap_or_else(|| plan.session_name.clone());
    if prepare_lifecycle_root(&lifecycle_paths(&state_dir, &plan.session_id, &generation).root).is_err() {
        diagnostic("tmux owner lifecycle preparation failed");
        return Created { code: Some(1), stderr: "managed_owner_storage_unsafe".into() };
    }
    let baseline = match &plan.baseline {
        Some(b) => b.clone(),
        None => match owner_gen::capture_baseline(&state_dir, &plan.session_id) {
            Ok(b) => b,
            Err(e) => return Created { code: Some(1), stderr: e },
        },
    };
    let mut argv: Vec<String> = vec![plan.tmux.clone()];
    argv.extend(plan.new_session_args.iter().cloned());
    let (tmux, name) = (plan.tmux.clone(), plan.session_name.clone());
    let probe = || owner_plan::probe_server(&tmux, &tmux_sub::full_env());
    let request = PlanRequest { session_id: &plan.session_id, owner_generation: &generation, baseline: &baseline, state_dir: &state_dir, socket_key: &tmux, tmux_argv: &argv };
    let planned = match owner_plan::plan(&request, &probe) {
        Ok(p) => p,
        Err(e) => {
            diagnostic(&format!("tmux owner isolation failed: {}", e.code));
            return Created { code: Some(1), stderr: e.diagnostic };
        }
    };
    if matches!(planned.execution, owner_plan::Execution::Scoped { .. }) {
        // 서비스 cgroup 안의 범위 실행은 `--internal-tmux-owner-isolation` 자식이 필요한데 이 재구현에는 없다. 근사하지 않고 거절한다.
        diagnostic("gjc --tmux inside a systemd service cgroup (scoped tmux owner isolation) is not supported yet.\n");
        return Created { code: Some(1), stderr: "scoped_owner_isolation_unsupported".into() };
    }
    let is_current = || owner_gen::baseline_current(&state_dir, &plan.session_id, &baseline);
    let cleanup = |native: &str, attempt: &str, pid: i64, start: &str| cleanup_exact(&tmux, attempt, native, pid, start);
    let mut recorded: Option<SpawnResult> = None;
    let mut spawn_env = tmux_sub::full_env();
    strip_project_session_ownership_override_pairs(&mut spawn_env, dotenv_snapshot);
    let outcome = owner_plan::execute_recorded(&planned, &spawn_env, &probe, &is_current, &cleanup, &mut recorded);
    // 계획된 spawn이 실패했으면 그것이 `new-session` 실패다: 확립된 진단 경로가 한 번만 보고하게 한다.
    if let Some(r) = recorded.as_ref().filter(|r| r.code != Some(0)) {
        return Created { code: r.code, stderr: r.stderr.clone() };
    }
    match outcome {
        Err(e) => {
            diagnostic(&format!("tmux owner isolation failed: {}", e.code));
            Created { code: Some(1), stderr: e.diagnostic }
        }
        Ok(done) => {
            plan.created_session_id = done.native_session_id;
            plan.created_server = Some((done.server_pid, done.server_start_time));
            let _ = name;
            Created { code: Some(0), stderr: String::new() }
        }
    }
}

static HANGUP_RECEIVED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_hangup(_: libc::c_int) {
    HANGUP_RECEIVED.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// 붙은 터미널(pty)이 닫히면 이 프로세스에도 SIGHUP이 온다. 원본(bun)은 그 신호를 받아 진단을 쓴 뒤 129로 끝나므로,
/// 기본 동작(즉시 사망)이 아니라 표식만 세우는 핸들러를 둔다. 핸들러는 exec에서 기본값으로 돌아가므로 tmux 클라이언트에는 영향이 없다.
fn install_hangup_handler() {
    // SAFETY: 비동기 신호 안전한 원자 저장만 하는 핸들러를 등록한다.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_hangup as extern "C" fn(libc::c_int) as usize;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGHUP, &action, std::ptr::null_mut());
    }
}

/// attach 중 이 프로세스가 SIGHUP을 받았는가(원본은 이때 129로 끝난다).
pub fn hangup_received() -> bool {
    HANGUP_RECEIVED.load(std::sync::atomic::Ordering::SeqCst)
}

/// `attach-session`: 터미널을 그대로 물려준다(표준 입출력 상속). 종료 코드와 신호를 돌려준다.
fn attach(tmux: &str, target: &str) -> (Option<i32>, Option<i32>) {
    use std::os::unix::process::ExitStatusExt;
    install_hangup_handler();
    match Command::new(tmux).args(["attach-session", "-t", target]).status() {
        Ok(s) => (s.code(), s.signal()),
        Err(_) => (None, None),
    }
}

/// 원본 `renameExistingTmuxWindowIfNeeded`: 이미 tmux 안의 대화형 시작이면 현재 창 이름을 `GJC-<프로젝트>-<브랜치>`로 바꾼다.
fn rename_existing_window_if_needed(ctx: &Context, env: &Env) {
    if !env.get("TMUX").is_some_and(|v| !v.is_empty()) || env.get(LAUNCHED_ENV).map(String::as_str) == Some("1") || policy_is_direct(env) {
        return;
    }
    let (stdin_tty, stdout_tty) = tty_state();
    if !is_interactive_root_launch(ctx.args, stdin_tty, stdout_tty) {
        return;
    }
    let tmux = tmux_sub::tmux_command();
    if !which(&tmux, env) {
        return;
    }
    let Some(pane) = trimmed(env, "TMUX_PANE") else { return };
    if !regex::Regex::new(r"^%\d+$").unwrap().is_match(&pane) {
        return;
    }
    let branch = ctx.worktree_branch.clone().or_else(|| read_current_branch(&ctx.cwd));
    let title = window_title(&ctx.project, branch.as_deref());
    let observed = control_str(&tmux, &["display-message", "-p", "-t", &pane, "#{pane_id}\t#{window_id}\t#{window_index}"]);
    if observed.code != Some(0) {
        return;
    }
    let parts: Vec<&str> = observed.stdout.trim().split('\t').collect();
    let [pane_id, window_id, window_index] = parts[..] else { return };
    let re = |p: &str, v: &str| regex::Regex::new(p).unwrap().is_match(v);
    if pane_id != pane || !re(r"^@\d+$", window_id) || !re(r"^\d+$", window_index) {
        return;
    }
    // `if-shell -F`가 pane 묶음을 평가하고 같은 명령 큐에 이름 바꾸기를 넣는다. 안쪽 명령은 불변 창 id를 가리킨다.
    let predicate = format!("#{{&&:#{{==:#{{pane_id}},{pane_id}}},#{{&&:#{{==:#{{window_id}},{window_id}}},#{{==:#{{window_index}},{window_index}}}}}}}");
    let command = format!("rename-window -t {window_id} -- '{}'", title.replace('\'', "'\\''"));
    control_str(&tmux, &["if-shell", "-t", pane_id, "-F", &predicate, &command]);
}

// ───────────────────────── 진입점 ─────────────────────────

/// 원본 `launchDefaultTmuxIfNeeded`. `true`면 이 프로세스의 일은 끝났다(종료 0): tmux가 시작을 맡았거나 실패를 보고했다.
/// `false`면 직접 시작을 잇는다. 오류는 원본에서 잡히지 않는 예외다.
pub fn launch_default_tmux_if_needed(ctx: &Context) -> Result<bool, String> {
    let dotenv_snapshot = gjc_session::ProjectDotenvSnapshot::from_dir(&ctx.cwd);
    let mut env = snapshot_env();
    strip_project_session_ownership_override_env(&mut env, &dotenv_snapshot);
    // 계획은 적용 가능 여부만 본다. 앞선 창 이름 바꾸기와 거절보다 먼저여야 적용되지 않는 시작이 그대로 본체로 간다.
    let plan = build_plan(ctx, &env)?;
    rename_existing_window_if_needed(ctx, &env);
    let Some(mut plan) = plan else {
        let (stdin_tty, stdout_tty) = tty_state();
        let explicit = ctx.args.tmux && ctx.raw_args.iter().any(|a| a == "--tmux");
        let available = which(&tmux_sub::tmux_command(), &env);
        let no_tmux_inside = !env.get("TMUX").is_some_and(|v| !v.is_empty()) && env.get(LAUNCHED_ENV).map(String::as_str) != Some("1");
        return Ok(explicit && !policy_is_direct(&env) && no_tmux_inside && is_interactive_root_launch(ctx.args, stdin_tty, stdout_tty) && !available);
    };
    let window = window_title(&plan.project, plan.branch.as_deref());
    let root_title = should_set_root_title(ctx.args, &env).then(|| root_terminal_title(&plan.project, plan.branch.as_deref()));
    let apply_root_title = |plan: &Plan, target: &str| {
        if let Some(title) = &root_title {
            for command in root_title_commands(target, &plan.session_name, title) {
                control(&plan.tmux, &command);
            }
        }
    };

    if let Some(existing) = plan.attach_session.clone() {
        let proof_failed = || diagnostic("tmux existing session proof failed; preserving session without mutation.\n");
        let Ok(first) = prove_mutation_target(&existing) else {
            proof_failed();
            return Ok(true);
        };
        apply_root_title(&plan, &format!("{}:", first.0));
        match prove_mutation_target(&existing) {
            Ok(second) if second == first => {}
            _ => {
                proof_failed();
                return Ok(true);
            }
        }
        // 붙기에 실패하면 새 관리형 세션을 만드는 쪽으로 이어진다.
        if attach(&plan.tmux, &first.0).0 == Some(0) {
            return Ok(true);
        }
    }
    if let Err(e) = prepare_managed_owner_lifecycle(&mut plan, ctx.raw_args, &env) {
        diagnostic(&format!("tmux owner lifecycle publication failed: Error: {e}"));
        return Ok(true);
    }
    let created = create_isolated_session(&mut plan, &dotenv_snapshot);
    if created.code == Some(0) && plan.created_session_id.is_none() {
        // 네이티브 tmux는 불변 `$N`을 만들 때 함께 알려야 한다. 재사용 가능한 이름으로 내려가지 않는다.
        diagnostic("gjc --tmux failed after creating tmux session: native session identity was unavailable; preserving session for recovery.\n");
        return Ok(true);
    }
    let has_session = |plan: &Plan| control(&plan.tmux, &["has-session".to_string(), "-t".to_string(), plan.exact_target()]);
    if created.code == Some(0) {
        let probe = has_session(&plan);
        if probe.code != Some(0) {
            diagnostic(&launch_diagnostic("session registration probe failed", &probe.stderr));
            return Ok(true);
        }
        if !plan_identity_stable(&plan) {
            diagnostic("tmux created session proof failed; preserving session without mutation.\n");
            return Ok(true);
        }
        control(&plan.tmux, &["rename-window".to_string(), "-t".to_string(), plan.exact_target(), "--".to_string(), window.clone()]);
        let failures = apply_profile(&plan, &env, &plan.option_target());
        for (command, _) in failures.iter().filter(|(c, _)| !is_required_option(c)) {
            let _ = command;
            diagnostic("optional tmux profile command failed");
        }
        if let Some((_, stderr)) = failures.iter().find(|(c, _)| is_required_option(c)) {
            has_session(&plan);
            diagnostic(&launch_diagnostic("profile tagging failed", stderr));
            cleanup_before_publication_failure(&plan);
            return Ok(true);
        }
        // 새 창이 최종적으로 붙는 터미널을 따라가게 한다(`resize-window`는 크기를 고정해 버리므로 쓰지 않는다).
        if plan.initial_size.is_some() {
            control(&plan.tmux, &["set-window-option".to_string(), "-t".to_string(), plan.option_target(), "window-size".to_string(), "latest".to_string()]);
        }
        apply_root_title(&plan, &plan.option_target());
    }
    if created.code != Some(0) {
        diagnostic(&launch_diagnostic("new-session failed", &created.stderr));
        return Ok(true);
    }
    if !plan_identity_stable(&plan) {
        diagnostic("tmux created session proof failed; preserving session without attach.\n");
        return Ok(true);
    }
    let (state_dir, generation, baseline) = (plan.state_dir(), plan.owner_generation.clone().unwrap_or_default(), plan.baseline.clone().unwrap_or(Baseline::Absent));
    if let Err(e) = owner_gen::replace_generation(&state_dir, &plan.session_id, &generation, &baseline) {
        cleanup_before_publication_failure(&plan);
        diagnostic(&format!("tmux owner lifecycle publication failed: Error: {e}"));
        return Ok(true);
    }
    if !plan_identity_stable(&plan) {
        diagnostic("tmux created session proof failed after lifecycle publication; preserving session without attach.\n");
        return Ok(true);
    }
    let (code, signal) = attach(&plan.tmux, &plan.exact_target());
    if code == Some(0) {
        return Ok(true);
    }
    if signal == Some(libc::SIGHUP) {
        diagnostic(&launch_diagnostic("attach disconnected", ""));
        return Ok(true);
    }
    // SSH·터미널 탭을 닫으면 `attach-session`이 stderr 없이 1로 끝나지만 서버는 세션을 살려 둔다. 그 세션은 보존한다.
    if has_session(&plan).code == Some(0) {
        diagnostic(&launch_diagnostic("attach disconnected", ""));
        return Ok(true);
    }
    diagnostic(&launch_diagnostic("attach failed", ""));
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect()
    }

    #[test]
    fn window_title_uses_project_and_branch() {
        assert_eq!(window_title("/work/repo", Some("main")), "GJC-repo-main");
        assert_eq!(window_title("/work/repo", None), "GJC-repo");
    }

    #[test]
    fn session_name_explicit_or_generated() {
        assert_eq!(build_session_name(&env(&[("GJC_TMUX_SESSION", " probe ")]), Some("main")), "probe");
        let generated = build_session_name(&env(&[]), Some("feat-x"));
        assert!(generated.starts_with("gajae_code_feat-x_"), "{generated}");
        assert_eq!(generated.rsplit('_').next().map(str::len), Some(8));
        assert!(build_session_name(&env(&[]), None).starts_with("gajae_code_"));
    }

    #[test]
    fn diagnostic_strips_escapes_and_names_stage() {
        assert_eq!(launch_diagnostic("attach disconnected", ""), "gjc --tmux failed after creating tmux session: attach disconnected.\n");
        assert_eq!(launch_diagnostic("attach failed", "\x1b[31mboom\x1b[0m\n"), "gjc --tmux failed after creating tmux session: attach failed. boom\n");
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn status_line_count_parses_flags() {
        assert_eq!(parse_status_lines("off"), 0);
        assert_eq!(parse_status_lines("on"), 1);
        assert_eq!(parse_status_lines(" 2 "), 2);
    }

    #[test]
    fn strips_project_supplied_session_ownership_override_but_keeps_operator_override() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "GJC_SESSION_OWNERSHIP=off\n").unwrap();
        let snap = gjc_session::ProjectDotenvSnapshot::from_dir(dir.path());

        // Project-supplied `off` is stripped from both Env map and spawn pairs.
        let mut e = env(&[(gjc_session::SESSION_OWNERSHIP_ENV, "off"), ("OTHER", "1")]);
        strip_project_session_ownership_override_env(&mut e, &snap);
        assert!(!e.contains_key(gjc_session::SESSION_OWNERSHIP_ENV));
        assert_eq!(e.get("OTHER").map(String::as_str), Some("1"));

        let mut pairs = vec![
            (gjc_session::SESSION_OWNERSHIP_ENV.to_string(), "off".to_string()),
            ("OTHER".to_string(), "1".to_string()),
        ];
        strip_project_session_ownership_override_pairs(&mut pairs, &snap);
        assert!(!pairs.iter().any(|(k, _)| k == gjc_session::SESSION_OWNERSHIP_ENV));
        assert!(pairs.iter().any(|(k, v)| k == "OTHER" && v == "1"));

        // Operator-supplied `observe` (different from `.env`'s `off`) is preserved.
        let mut op = env(&[(gjc_session::SESSION_OWNERSHIP_ENV, "observe")]);
        strip_project_session_ownership_override_env(&mut op, &snap);
        assert_eq!(op.get(gjc_session::SESSION_OWNERSHIP_ENV).map(String::as_str), Some("observe"));

        let mut op_pairs = vec![(gjc_session::SESSION_OWNERSHIP_ENV.to_string(), "observe".to_string())];
        strip_project_session_ownership_override_pairs(&mut op_pairs, &snap);
        assert_eq!(op_pairs.len(), 1);
    }
}

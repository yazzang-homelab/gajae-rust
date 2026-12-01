//! 네이티브 tmux 계층. 원본 `gjc-runtime/tmux-sessions.ts`(`runTmux`·`runListSessions`·`parseSessionLine`·`hydrateSessionFromExactOptions`·
//! `listGjcTmuxSessions`·`listTmuxSessionsForGc`·`statusGjcTmuxSession`)와 `tmux-common.ts`(`normalizeTmuxCreatedAt`·정확한 대상 문자열).
//!
//! 쓰는 곳: `gc`(tmux 세션 저장소)와 `session`(list/status/create/attach/remove/force-close).
//! 따르지 않는 것: Windows psmux 공급자(탐지·`ProviderAuthority`). POSIX에서 `GJC_TMUX_COMMAND`는 운영자가 지정한 바이너리 이름이다.

pub mod binding;
pub mod owner;
pub mod owner_close;
pub mod owner_gen;
pub mod owner_plan;
pub mod session_create;
pub mod session_ops;
use std::process::Command;

pub const PROFILE_OPTION: &str = "@gjc-profile";
pub const PROFILE_VALUE: &str = "1";
pub const BRANCH_OPTION: &str = "@gjc-branch";
pub const BRANCH_SLUG_OPTION: &str = "@gjc-branch-slug";
pub const PROJECT_OPTION: &str = "@gjc-project";
pub const SESSION_ID_OPTION: &str = "@gjc-session-id";
pub const SESSION_STATE_FILE_OPTION: &str = "@gjc-session-state-file";
pub const OWNER_GENERATION_OPTION: &str = "@gjc-owner-generation";
pub const OWNER_SERVER_KEY_OPTION: &str = "@gjc-owner-server-key";
pub const VERSION_OPTION: &str = "@gjc-version";
pub const PSMUX_INCARNATION_OPTION: &str = "@gjc-psmux-incarnation";
pub const SESSION_PREFIX: &str = "gajae_code_";

/// 원본 `GjcTmuxSessionStatus`.
#[derive(Clone, Debug, Default)]
pub struct Status {
    pub name: String,
    pub attached: bool,
    pub windows: i64,
    pub panes: i64,
    pub bindings: String,
    pub created_at: String,
    pub branch: Option<String>,
    pub branch_slug: Option<String>,
    pub project: Option<String>,
    pub session_id: Option<String>,
    pub session_state_file: Option<String>,
    pub version: Option<String>,
    pub owner_generation: Option<String>,
    pub native_session_id: Option<String>,
    pub psmux_incarnation: Option<String>,
    pub pane_pids: Vec<i64>,
    pub profile: Option<String>,
}

/// 원본 `GjcTmuxSessionsForGc`.
pub struct ForGc {
    pub tagged: Vec<Status>,
    pub untagged: Vec<Status>,
}

/// JS `Number.parseInt(value, 10)`(앞 공백 무시, 숫자 접두만) → 실패는 0.
pub fn parse_number(value: &str) -> i64 {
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
pub fn normalize_created_at(raw: &str) -> String {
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

/// 원본 `resolveGjcTmuxCommand`(POSIX): 운영자 `GJC_TMUX_COMMAND`, 없으면 `tmux`.
pub fn tmux_command() -> String {
    std::env::var("GJC_TMUX_COMMAND").ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).unwrap_or_else(|| "tmux".into())
}

/// 주어진 환경 맵에서의 `resolveGjcTmuxCommand`(POSIX).
pub fn tmux_command_env(env: &[(String, String)]) -> String {
    env.iter().find(|(k, _)| k == "GJC_TMUX_COMMAND").map(|(_, v)| v.trim().to_string()).filter(|v| !v.is_empty()).unwrap_or_else(|| "tmux".into())
}

/// `runTmux`의 환경 인자를 넣는 공통 실행: `env`는 `Bun.spawnSync`의 `env`처럼 자식의 전체 환경이다(상속 병합이 아니다).
fn tmux_output(command: &str, args: &[&str], env: &[(String, String)]) -> Result<std::process::Output, String> {
    Command::new(command).arg("-u").args(args).env_clear().envs(env.iter().map(|(k, v)| (k, v))).output().map_err(|e| format!("{e}"))
}

/// 이 프로세스의 환경을 (이름, 값) 쌍으로 — UTF-8이 아닌 항목은 JS `process.env`에도 없으므로 뺀다.
pub fn full_env() -> Vec<(String, String)> {
    std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect()
}

/// `no_tmux`가 참이면 상속된 `$TMUX`를 뺀 이 프로세스 환경.
fn inherited_env(no_tmux: bool) -> Vec<(String, String)> {
    let mut env = full_env();
    if no_tmux {
        env.retain(|(k, _)| k != "TMUX");
    }
    env
}

/// 원본 `runTmux`: `-u`를 앞세워 실행하고 실패하면 stderr(없으면 명령줄)를 메시지로 한다. `no_tmux`는 상속된 `$TMUX`를 뺀다.
pub fn run_tmux(args: &[&str], no_tmux: bool) -> Result<String, String> {
    run_tmux_env(&tmux_command(), args, &inherited_env(no_tmux))
}

/// 원본 `runTmux`의 환경 인자 형태.
pub fn run_tmux_env(command: &str, args: &[&str], env: &[(String, String)]) -> Result<String, String> {
    let output = tmux_output(command, args, env)?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(if stderr.is_empty() { format!("{command} {} failed", args.join(" ")) } else { stderr })
}

pub fn is_missing_server(message: &str) -> bool {
    let lower = message.to_lowercase();
    message.contains("no server running") || (message.contains("failed to connect to server") && (lower.contains("no such file or directory") || lower.contains("not found")))
}

pub fn is_missing_socket(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("error connecting to ") && (lower.contains("no such file or directory") || lower.contains("not found"))
}

/// 원본 `runListSessions`: 상속된 `$TMUX` 소켓이 없으면 그것 없이 한 번 더 시도한다. 돌려주는 불리언은 폴백(`$TMUX` 제거) 사용 여부.
pub fn run_list_sessions(format: &str) -> Result<(Vec<String>, bool), String> {
    let args = ["list-sessions", "-F", format];
    let mut fallback = false;
    let output = match run_tmux(&args, false) {
        Ok(o) => o,
        Err(message) => {
            let inherited = std::env::var("TMUX").ok().and_then(|t| t.split(',').next().map(|s| s.trim().to_string())).filter(|s| !s.is_empty());
            let names_inherited = inherited.as_ref().is_some_and(|socket| {
                let lower = message.to_lowercase();
                (message.contains(&format!("error connecting to {socket} ")) || message.contains(&format!("failed to connect to server: {socket} "))) && (lower.contains("no such file or directory") || lower.contains("not found"))
            });
            if names_inherited {
                fallback = true;
                match run_tmux(&args, true) {
                    Ok(o) => o,
                    Err(retry) if is_missing_server(&retry) || is_missing_socket(&retry) => return Ok((Vec::new(), fallback)),
                    Err(retry) => return Err(retry),
                }
            } else if is_missing_server(&message) || is_missing_socket(&message) {
                return Ok((Vec::new(), fallback));
            } else {
                return Err(message);
            }
        }
    };
    Ok((output.split('\n').map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect(), fallback))
}

/// 세션 줄 형식(`listSessionLines`).
fn session_format() -> String {
    format!(
        "#{{session_name}}\t#{{session_windows}}\t#{{session_attached}}\t#{{session_created}}\t#{{{PROFILE_OPTION}}}\t#{{session_key_table}}\t#{{session_panes}}\t#{{pane_pid}}\t#{{{BRANCH_OPTION}}}\t#{{{BRANCH_SLUG_OPTION}}}\t#{{{PROJECT_OPTION}}}\t#{{{SESSION_ID_OPTION}}}\t#{{{SESSION_STATE_FILE_OPTION}}}\t#{{{OWNER_GENERATION_OPTION}}}\t#{{{VERSION_OPTION}}}\t#{{{PSMUX_INCARNATION_OPTION}}}\t#{{session_id}}"
    )
}

fn non_empty(s: &str) -> Option<String> {
    if s.is_empty() { None } else { Some(s.to_string()) }
}

/// 원본 `parseSessionLine`.
pub fn parse_session_line(line: &str) -> Option<Status> {
    let f: Vec<&str> = line.split('\t').collect();
    let at = |i: usize, default: &'static str| f.get(i).copied().unwrap_or(default);
    let name = at(0, "");
    if name.is_empty() {
        return None;
    }
    let native = at(16, "");
    let incarnation = at(15, "");
    Some(Status {
        name: name.to_string(),
        attached: at(2, "0") == "1",
        windows: parse_number(at(1, "0")),
        panes: parse_number(at(6, "0")),
        pane_pids: at(7, "").split(',').map(parse_number).filter(|p| *p > 0).collect(),
        bindings: at(5, "").to_string(),
        created_at: normalize_created_at(at(3, "")),
        branch: non_empty(at(8, "")),
        branch_slug: non_empty(at(9, "")),
        project: non_empty(at(10, "")),
        profile: non_empty(at(4, "")),
        session_id: non_empty(at(11, "")),
        session_state_file: non_empty(at(12, "")),
        version: non_empty(at(14, "")),
        owner_generation: non_empty(at(13, "")),
        psmux_incarnation: if native.is_empty() { None } else { non_empty(incarnation) },
        native_session_id: if !native.is_empty() { Some(native.to_string()) } else if incarnation.starts_with('$') { Some(incarnation.to_string()) } else { None },
    })
}

/// 원본 `buildGjcTmuxExactOptionTarget`(tmux): `=이름:`. `$`로 시작하는 id는 그대로.
pub fn exact_option_target(target: &str) -> String {
    if target.starts_with('$') { target.to_string() } else { format!("={target}:") }
}

/// 원본 `buildGjcTmuxExactSessionTarget`(tmux): `=이름`.
pub fn exact_session_target(target: &str) -> String {
    if target.starts_with('$') { target.to_string() } else { format!("={target}") }
}

/// 원본 `readExactOptionForGc`: 비면 `None`, 오류도 `None`.
pub fn read_exact_option(session: &str, option: &str, no_tmux: bool) -> Option<String> {
    let target = exact_option_target(session);
    let raw = run_tmux(&["show-options", "-qv", "-t", &target, option], no_tmux).ok()?.trim().to_string();
    if raw.is_empty() { None } else { Some(raw) }
}

/// 원본 `readNativeTmuxSessionId`.
pub fn read_native_session_id(target: &str, no_tmux: bool) -> Option<String> {
    let t = exact_option_target(target);
    let out = run_tmux(&["display-message", "-p", "-t", &t, "#{session_id}"], no_tmux).ok()?.trim().to_string();
    if out.is_empty() { None } else { Some(out) }
}

/// 원본 `hydrateSessionFromExactOptions`.
fn hydrate(mut session: Status, no_tmux: bool) -> Status {
    if session.profile.as_deref() != Some(PROFILE_VALUE) {
        let profile = read_exact_option(&session.name, PROFILE_OPTION, no_tmux);
        if profile.as_deref() != Some(PROFILE_VALUE) {
            return session;
        }
        session.profile = profile;
    }
    let name = session.name.clone();
    let read = |o: &str| read_exact_option(&name, o, no_tmux);
    session.branch = session.branch.take().or_else(|| read(BRANCH_OPTION));
    session.branch_slug = session.branch_slug.take().or_else(|| read(BRANCH_SLUG_OPTION));
    session.project = session.project.take().or_else(|| read(PROJECT_OPTION));
    session.session_id = session.session_id.take().or_else(|| read(SESSION_ID_OPTION));
    session.session_state_file = session.session_state_file.take().or_else(|| read(SESSION_STATE_FILE_OPTION));
    session.owner_generation = session.owner_generation.take().or_else(|| read(OWNER_GENERATION_OPTION));
    session.version = session.version.take().or_else(|| read(VERSION_OPTION));
    session.psmux_incarnation = session.psmux_incarnation.take().or_else(|| read(PSMUX_INCARNATION_OPTION));
    session.native_session_id = session.native_session_id.take().or_else(|| read_native_session_id(&name, no_tmux));
    session
}

/// 원본 `listGjcTmuxSessions`. 두 번째 값은 폴백(`$TMUX` 제거)으로 읽었는지(원본 `fallbackSessionEnvironments`).
pub fn list_gjc_sessions() -> Result<(Vec<Status>, bool), String> {
    let (lines, fallback) = run_list_sessions(&session_format())?;
    let mut sessions: Vec<Status> = Vec::new();
    for line in &lines {
        let Some(session) = parse_session_line(line) else { continue };
        let hydrated = hydrate(session, fallback);
        if hydrated.profile.as_deref() == Some(PROFILE_VALUE) {
            sessions.push(hydrated);
        }
    }
    let mut seen = std::collections::HashSet::new();
    for s in &sessions {
        if !seen.insert(s.name.clone()) {
            return Err(format!("gjc_tmux_provider_authority_ambiguous:{}", s.name));
        }
    }
    sessions.sort_by(|a, b| crate::locale_compare(&a.name, &b.name));
    Ok((sessions, fallback))
}

/// 원본 `listRawTmuxSessionNames`.
pub fn list_raw_names() -> Result<Vec<String>, String> {
    Ok(run_list_sessions("#{session_name}")?.0.into_iter().map(|l| l.split('\t').next().unwrap_or(&l).to_string()).collect())
}

/// 원본 `listTmuxSessionsForGc`.
pub fn list_for_gc() -> Result<ForGc, String> {
    let (lines, fallback) = run_list_sessions(&session_format())?;
    let sessions: Vec<Status> = lines.iter().filter_map(|l| parse_session_line(l)).map(|s| hydrate(s, fallback)).collect();
    let mut tagged: Vec<Status> = sessions.iter().filter(|s| s.profile.as_deref() == Some(PROFILE_VALUE)).cloned().collect();
    tagged.sort_by(|a, b| crate::locale_compare(&a.name, &b.name));
    let tagged_names: std::collections::HashSet<String> = tagged.iter().map(|s| s.name.clone()).collect();
    let mut untagged: Vec<Status> = list_raw_names()?
        .into_iter()
        .filter(|n| !tagged_names.contains(n))
        .map(|name| sessions.iter().find(|s| s.name == name).cloned().unwrap_or(Status { name, ..Status::default() }))
        .collect();
    untagged.sort_by(|a, b| crate::locale_compare(&a.name, &b.name));
    Ok(ForGc { tagged, untagged })
}

/// 원본 `buildGjcTmuxUntaggedSessionError`.
pub fn untagged_error(name: &str) -> String {
    format!(
        "gjc_tmux_session_untagged:{name} — the active multiplexer \"{}\" lists this session but did not return GJC's {PROFILE_OPTION} ownership tag; GJC-managed sessions require a tmux provider that round-trips tmux user options. On Windows psmux, GJC persists a ProviderAuthority that binds the exact executable identity and an isolated `-L <namespace>` server namespace for the owner generation. Recover through GJC so it reuses that persisted authority; do not retry against ambient tmux/psmux or a raw `-L` namespace. GJC_TMUX_COMMAND is a binary override, not a shell command line.",
        tmux_command()
    )
}

/// 원본 `statusGjcTmuxSession`.
pub fn status_session(name: &str) -> Result<Status, String> {
    if let Some(found) = list_gjc_sessions()?.0.into_iter().find(|s| s.name == name) {
        return Ok(found);
    }
    if list_raw_names()?.iter().any(|n| n == name) {
        return Err(untagged_error(name));
    }
    Err(format!("gjc_tmux_session_not_found:{name}"))
}

// ───────────────────────── 변경 계층(서버 증명·보호된 명령) ─────────────────────────

/// 원본 `classifyCgroup`(Linux): 안전한 범위 밖 서비스 cgroup이면 `Err(unsafe_service)`, 증명 못 하면 `Err(unverifiable)`.
fn cgroup_safe(text: &str) -> Result<(), &'static str> {
    let text = text.trim();
    if text.is_empty() {
        return Err("unverifiable");
    }
    let paths: Vec<&str> = text.lines().filter_map(|l| l.rsplit(':').next()).map(str::trim).filter(|p| !p.is_empty()).collect();
    if paths.is_empty() || paths.iter().any(|p| !p.starts_with('/')) {
        return Err("unverifiable");
    }
    let user_service = regex::Regex::new(r"^user@\d+\.service$").unwrap();
    if paths.iter().any(|p| p.split('/').any(|c| c.ends_with(".service") && !user_service.is_match(c))) {
        return Err("unsafe_service");
    }
    let scope = regex::Regex::new(r"(?:^|/)(?:user|session|app|init|gjc)[^/]*\.scope(?:/|$)").unwrap();
    let vte = regex::Regex::new(r"^/user\.slice/user-(\d+)\.slice/user@(\d+)\.service(?:/[^/]+)*/vte-spawn-[A-Za-z0-9_.-]+\.scope$").unwrap();
    let vte_ok = paths.iter().any(|p| vte.captures(p).is_some_and(|c| c[1] == c[2]));
    if paths.iter().any(|p| scope.is_match(p)) || vte_ok || paths.iter().all(|p| *p == "/") {
        return Ok(());
    }
    Err("unverifiable")
}

/// `/proc/<pid>/stat`의 시작 시각(22번째 필드). 원본 `readLinuxProcStartTimeSync`와 같은 용도(같은 프로세스인지 비교).
pub fn proc_start_time(pid: i64) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(19).map(str::to_string)
}

#[derive(Clone, PartialEq, Debug)]
pub struct Server {
    pub pid: i64,
    pub start_time: String,
}

/// 원본 `requireSafeTmuxServerForMutation`: 이 서버 프로세스의 pid·시작 시각·cgroup을 증명한다(Linux).
pub fn require_safe_server(no_tmux: bool) -> Result<Server, String> {
    let unverifiable = || "gjc_tmux_owner_isolation_server_unverifiable".to_string();
    let out = run_tmux(&["display-message", "-p", "#{pid}"], no_tmux).map_err(|_| unverifiable())?;
    let pid: i64 = out.trim().parse().ok().filter(|p| *p > 0).ok_or_else(unverifiable)?;
    let start_time = proc_start_time(pid).ok_or_else(unverifiable)?;
    let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).map_err(|_| unverifiable())?;
    match cgroup_safe(&cgroup) {
        Ok(()) => Ok(Server { pid, start_time }),
        Err("unsafe_service") => Err("gjc_tmux_owner_isolation_server_unsafe".into()),
        Err(_) => Err(unverifiable()),
    }
}

/// 원본 `readProfileForExactTarget`.
pub fn read_profile(target: &str, no_tmux: bool) -> String {
    let t = exact_option_target(target);
    run_tmux(&["show-options", "-qv", "-t", &t, PROFILE_OPTION], no_tmux).map(|s| s.trim().to_string()).unwrap_or_default()
}

/// 원본 `runGuardedTmuxSessionCommand`: 서버 pid·세션 id·이름·소유자 세대가 모두 맞을 때만 `then`을 실행한다.
pub fn run_guarded(native: &str, name: &str, server_pid: i64, no_tmux: bool, then: &str, owner_generation: Option<&str>) -> Result<(), String> {
    let gen_pred = match owner_generation {
        Some(g) if !g.is_empty() => format!("#{{==:#{{{OWNER_GENERATION_OPTION}}},{g}}}"),
        _ => "1".to_string(),
    };
    let predicate = format!("#{{&&:#{{==:#{{pid}},{server_pid}}},#{{&&:#{{==:#{{session_id}},{native}}},#{{&&:#{{==:#{{session_name}},{name}}},{gen_pred}}}}}}}");
    let target = exact_session_target(native);
    let ok = format!("{then} ; display-message -p __gjc_tmux_guarded_mutation_ok__");
    let result = run_tmux(&["if-shell", "-t", &target, "-F", &predicate, &ok, "display-message -p __gjc_tmux_guarded_mutation_refused__"], no_tmux)?;
    if result.trim() != "__gjc_tmux_guarded_mutation_ok__" {
        return Err("gjc_tmux_cleanup_target_changed".into());
    }
    Ok(())
}

/// 원본 `ExpectedGjcTmuxSessionIdentity`.
pub struct Expected<'a> {
    pub native_session_id: &'a str,
    pub owner_generation: &'a str,
    pub session_id: &'a str,
    pub session_state_file: &'a str,
    pub project: &'a str,
    pub created_at: &'a str,
}

/// 원본 `removeGjcTmuxSession`: 붙어 있거나 pane이 있으면 거절, 기대 식별자와 다르면 `owner_changed`, 서버를 두 번 증명해 같을 때만
/// 보호된 `kill-session`을 실행한다.
pub fn remove_session(name: &str, expected: Option<&Expected>) -> Result<Status, String> {
    let (sessions, no_tmux) = list_gjc_sessions()?;
    let session = match sessions.into_iter().find(|s| s.name == name) {
        Some(s) => s,
        None => {
            return Err(if list_raw_names()?.iter().any(|n| n == name) { untagged_error(name) } else { format!("gjc_tmux_session_not_found:{name}") });
        }
    };
    if session.attached || !session.pane_pids.is_empty() {
        return Err(format!("gjc_tmux_session_live:{name}"));
    }
    if let Some(e) = expected {
        let same = session.native_session_id.as_deref() == Some(e.native_session_id)
            && session.psmux_incarnation.is_none()
            && session.owner_generation.as_deref() == Some(e.owner_generation)
            && session.session_id.as_deref() == Some(e.session_id)
            && session.session_state_file.as_deref() == Some(e.session_state_file)
            && session.project.as_deref() == Some(e.project)
            && session.created_at == e.created_at;
        if !same {
            return Err(format!("gjc_tmux_owner_changed:{name}"));
        }
    }
    if read_profile(&session.name, no_tmux) != PROFILE_VALUE {
        return Err(format!("gjc_tmux_session_not_managed:{name}"));
    }
    let native = read_native_session_id(&session.name, no_tmux).ok_or_else(|| format!("gjc_tmux_owner_unverifiable:{name}"))?;
    if let Some(e) = expected {
        if native != e.native_session_id {
            return Err(format!("gjc_tmux_owner_changed:{name}"));
        }
        if read_exact_option(&session.name, OWNER_GENERATION_OPTION, no_tmux).as_deref() != Some(e.owner_generation) {
            return Err(format!("gjc_tmux_owner_changed:{name}"));
        }
    }
    let first = require_safe_server(no_tmux)?;
    if read_native_session_id(&native, no_tmux).as_deref() != Some(native.as_str()) || read_profile(&native, no_tmux) != PROFILE_VALUE {
        return Err(format!("gjc_tmux_owner_changed:{name}"));
    }
    let last = require_safe_server(no_tmux)?;
    if last != first {
        return Err(format!("gjc_tmux_owner_changed:{name}"));
    }
    run_guarded(&native, &session.name, last.pid, no_tmux, &format!("kill-session -t '{native}'"), expected.map(|e| e.owner_generation))?;
    Ok(session)
}

// ───────────────────────── 환경 인자 변형(관리형 기판·실행 환경) ─────────────────────────
//
// 위의 `no_tmux` 함수들은 이 프로세스 환경을 쓰는 경로다. 아래 `_env` 함수들은 원본이 `env` 인자로
// 환경을 넘기는 호출(관리형 생성·검증·닫기)을 위한 것이다. `env`는 `Bun.spawnSync`의 `env`처럼
// 자식의 전체 환경이다.

fn env_get<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn env_without(env: &[(String, String)], key: &str) -> Vec<(String, String)> {
    env.iter().filter(|(k, _)| k != key).cloned().collect()
}

/// 원본 `runListSessions`의 환경 인자 형태.
pub fn run_list_sessions_env(format: &str, env: &[(String, String)]) -> Result<(Vec<String>, bool), String> {
    let command = tmux_command_env(env);
    let args = ["list-sessions", "-F", format];
    let mut fallback = false;
    let output = match run_tmux_env(&command, &args, env) {
        Ok(o) => o,
        Err(message) => {
            let inherited = env_get(env, "TMUX").and_then(|t| t.split(',').next().map(|s| s.trim().to_string())).filter(|s| !s.is_empty());
            let names_inherited = inherited.as_ref().is_some_and(|socket| {
                let lower = message.to_lowercase();
                (message.contains(&format!("error connecting to {socket} ")) || message.contains(&format!("failed to connect to server: {socket} "))) && (lower.contains("no such file or directory") || lower.contains("not found"))
            });
            if names_inherited {
                fallback = true;
                match run_tmux_env(&command, &args, &env_without(env, "TMUX")) {
                    Ok(o) => o,
                    Err(retry) if is_missing_server(&retry) || is_missing_socket(&retry) => return Ok((Vec::new(), fallback)),
                    Err(retry) => return Err(retry),
                }
            } else if is_missing_server(&message) || is_missing_socket(&message) {
                return Ok((Vec::new(), fallback));
            } else {
                return Err(message);
            }
        }
    };
    Ok((output.split('\n').map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect(), fallback))
}

/// 원본 `readExactOptionForGc`의 환경 인자 형태(네이티브 tmux: 값을 그대로).
pub fn read_exact_option_env(session: &str, option: &str, env: &[(String, String)]) -> Option<String> {
    let target = exact_option_target(session);
    let raw = run_tmux_env(&tmux_command_env(env), &["show-options", "-qv", "-t", &target, option], env).ok()?.trim().to_string();
    if raw.is_empty() { None } else { Some(raw) }
}

/// 원본 `readCreatedTmuxMetadataOption`의 환경 인자 형태(네이티브: 끝 개행 하나만 걷는다).
pub fn read_created_option_env(native: &str, option: &str, env: &[(String, String)]) -> Option<String> {
    let target = exact_option_target(native);
    let raw = run_tmux_env(&tmux_command_env(env), &["show-options", "-qv", "-t", &target, option], env).ok()?;
    let raw = raw.strip_suffix('\n').map(|r| r.strip_suffix('\r').unwrap_or(r)).unwrap_or(&raw).to_string();
    if raw.is_empty() { None } else { Some(raw) }
}

/// 원본 `readNativeTmuxSessionId`의 환경 인자 형태.
pub fn read_native_session_id_env(target: &str, env: &[(String, String)]) -> Option<String> {
    let t = exact_option_target(target);
    let out = run_tmux_env(&tmux_command_env(env), &["display-message", "-p", "-t", &t, "#{session_id}"], env).ok()?.trim().to_string();
    if out.is_empty() { None } else { Some(out) }
}

/// 원본 `readProfileForExactTarget`의 환경 인자 형태.
pub fn read_profile_env(target: &str, env: &[(String, String)]) -> String {
    let t = exact_option_target(target);
    run_tmux_env(&tmux_command_env(env), &["show-options", "-qv", "-t", &t, PROFILE_OPTION], env).map(|s| s.trim().to_string()).unwrap_or_default()
}

/// 원본 `requireSafeTmuxServerForMutation`의 환경 인자 형태(Linux).
pub fn require_safe_server_env(command: &str, env: &[(String, String)]) -> Result<Server, String> {
    let unverifiable = || "gjc_tmux_owner_isolation_server_unverifiable".to_string();
    let out = run_tmux_env(command, &["display-message", "-p", "#{pid}"], env).map_err(|_| unverifiable())?;
    let pid: i64 = out.trim().parse().ok().filter(|p| *p > 0).ok_or_else(unverifiable)?;
    let start_time = proc_start_time(pid).ok_or_else(unverifiable)?;
    let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).map_err(|_| unverifiable())?;
    match cgroup_safe(&cgroup) {
        Ok(()) => Ok(Server { pid, start_time }),
        Err("unsafe_service") => Err("gjc_tmux_owner_isolation_server_unsafe".into()),
        Err(_) => Err(unverifiable()),
    }
}

/// 원본 `runGuardedTmuxSessionCommand`의 환경 인자 형태.
pub fn run_guarded_env(native: &str, name: &str, server_pid: i64, env: &[(String, String)], then: &str, owner_generation: Option<&str>) -> Result<(), String> {
    let gen_pred = match owner_generation {
        Some(g) if !g.is_empty() => format!("#{{==:#{{{OWNER_GENERATION_OPTION}}},{g}}}"),
        _ => "1".to_string(),
    };
    let predicate = format!("#{{&&:#{{==:#{{pid}},{server_pid}}},#{{&&:#{{==:#{{session_id}},{native}}},#{{&&:#{{==:#{{session_name}},{name}}},{gen_pred}}}}}}}");
    let target = exact_session_target(native);
    let ok = format!("{then} ; display-message -p __gjc_tmux_guarded_mutation_ok__");
    let result = run_tmux_env(&tmux_command_env(env), &["if-shell", "-t", &target, "-F", &predicate, &ok, "display-message -p __gjc_tmux_guarded_mutation_refused__"], env)?;
    if result.trim() != "__gjc_tmux_guarded_mutation_ok__" {
        return Err("gjc_tmux_cleanup_target_changed".into());
    }
    Ok(())
}

/// 원본 `hydrateSessionFromExactOptions`의 환경 인자 형태.
fn hydrate_env(mut session: Status, env: &[(String, String)]) -> Status {
    if session.profile.as_deref() != Some(PROFILE_VALUE) {
        let profile = read_exact_option_env(&session.name, PROFILE_OPTION, env);
        if profile.as_deref() != Some(PROFILE_VALUE) {
            return session;
        }
        session.profile = profile;
    }
    let name = session.name.clone();
    let read = |o: &str| read_exact_option_env(&name, o, env);
    session.branch = session.branch.take().or_else(|| read(BRANCH_OPTION));
    session.branch_slug = session.branch_slug.take().or_else(|| read(BRANCH_SLUG_OPTION));
    session.project = session.project.take().or_else(|| read(PROJECT_OPTION));
    session.session_id = session.session_id.take().or_else(|| read(SESSION_ID_OPTION));
    session.session_state_file = session.session_state_file.take().or_else(|| read(SESSION_STATE_FILE_OPTION));
    session.owner_generation = session.owner_generation.take().or_else(|| read(OWNER_GENERATION_OPTION));
    session.version = session.version.take().or_else(|| read(VERSION_OPTION));
    session.psmux_incarnation = session.psmux_incarnation.take().or_else(|| read(PSMUX_INCARNATION_OPTION));
    session.native_session_id = session.native_session_id.take().or_else(|| read_native_session_id_env(&name, env));
    session
}

/// 원본 `listGjcTmuxSessions`의 환경 인자 형태. 두 번째 값은 폴백(`TMUX` 제거)으로 읽었는지.
pub fn list_gjc_sessions_env(env: &[(String, String)]) -> Result<(Vec<Status>, bool), String> {
    let (lines, fallback) = run_list_sessions_env(&session_format(), env)?;
    let mut sessions: Vec<Status> = Vec::new();
    for line in &lines {
        let Some(session) = parse_session_line(line) else { continue };
        let hydrated = hydrate_env(session, env);
        if hydrated.profile.as_deref() == Some(PROFILE_VALUE) {
            sessions.push(hydrated);
        }
    }
    let mut seen = std::collections::HashSet::new();
    for s in &sessions {
        if !seen.insert(s.name.clone()) {
            return Err(format!("gjc_tmux_provider_authority_ambiguous:{}", s.name));
        }
    }
    sessions.sort_by(|a, b| crate::locale_compare(&a.name, &b.name));
    Ok((sessions, fallback))
}

/// 원본 `listRawTmuxSessionNames`의 환경 인자 형태.
pub fn list_raw_names_env(env: &[(String, String)]) -> Result<Vec<String>, String> {
    Ok(run_list_sessions_env("#{session_name}", env)?.0.into_iter().map(|l| l.split('\t').next().unwrap_or(&l).to_string()).collect())
}

/// 원본 `statusGjcTmuxSession`의 환경 인자 형태.
pub fn status_session_env(name: &str, env: &[(String, String)]) -> Result<Status, String> {
    if let Some(found) = list_gjc_sessions_env(env)?.0.into_iter().find(|s| s.name == name) {
        return Ok(found);
    }
    if list_raw_names_env(env)?.iter().any(|n| n == name) {
        return Err(untagged_error(name));
    }
    Err(format!("gjc_tmux_session_not_found:{name}"))
}

/// 원본 `readExactSessionPanePids`의 환경 인자 형태.
pub fn pane_pids_env(target: &str, env: &[(String, String)]) -> Vec<i64> {
    run_tmux_env(&tmux_command_env(env), &["list-panes", "-s", "-t", &exact_session_target(target), "-F", "#{pane_pid}"], env)
        .unwrap_or_default()
        .split('\n')
        .map(|v| parse_number(v.trim()))
        .filter(|p: &i64| *p > 0)
        .collect()
}

/// 원본 `proveGjcTmuxSessionMutationTarget`(네이티브 tmux): 재사용 가능한 이름이 한 서버의 한 불변 세션을 가리키는지 증명한다. (네이티브 id, 서버 pid, 시작 시각)
pub fn prove_mutation_target_env(name: &str, env: &[(String, String)]) -> Result<(String, i64, String), String> {
    let command = tmux_command_env(env);
    let target = status_session_env(name, env)?.name;
    if read_profile_env(&target, env) != PROFILE_VALUE {
        return Err(format!("gjc_tmux_session_not_managed:{name}"));
    }
    let first = require_safe_server_env(&command, env)?;
    let native = read_native_session_id_env(&target, env).ok_or_else(|| format!("gjc_tmux_owner_unverifiable:{name}"))?;
    if read_native_session_id_env(&native, env).as_deref() != Some(native.as_str()) || read_profile_env(&native, env) != PROFILE_VALUE {
        return Err(format!("gjc_tmux_owner_changed:{name}"));
    }
    let last = require_safe_server_env(&command, env)?;
    if last != first {
        return Err(format!("gjc_tmux_owner_changed:{name}"));
    }
    Ok((native, last.pid, last.start_time))
}

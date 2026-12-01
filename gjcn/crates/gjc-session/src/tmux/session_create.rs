//! `gjc session create`. 원본 `gjc-runtime/tmux-sessions.ts`의 `createGjcTmuxSession`(관리형 감독자 `launch` 없는 경로)과
//! `tmux-common.ts`의 `buildGjcTmuxSessionName`·`buildGjcTmuxProfileCommands`·`canonicalManagedStateFile`.
//!
//! 원본과 다른 점:
//! - 프로젝트 `.env` 선언값 걸러내기(`trustedTmuxLaunchIdentityEnv`): 이 구현은 프로젝트 `.env`를 프로세스 환경으로 읽지 않으므로(환경에는
//!   운영자가 준 값만 있다) 걸러낼 대상이 생기지 않는다. 운영자가 `.env`와 같은 값을 직접 주는 경우만 원본과 다르게 신뢰한다.
//! - Windows psmux 공급자·관리형 감독자(`launch`)는 없다(`session create`는 `launch` 없이 호출된다).

use super::owner;
use super::owner_gen;
use super::owner_plan::{self, PlanRequest, Server, probe_server};
use crate::tmux::{self, Status};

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

/// 원본 `sanitizeTmuxToken`.
pub fn sanitize_token(value: &str) -> String {
    let lower = value.to_lowercase();
    let mut out = String::new();
    let mut dash = false;
    for c in lower.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
            dash = false;
        } else if !dash {
            out.push('-');
            dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() { "default".into() } else { trimmed.to_string() }
}

/// 원본 `canonicalManagedStateFile`.
fn canonical_state_file(cwd: &str, file: &str) -> String {
    let lexical_anchor = owner::resolve_path(&format!("{cwd}/.gjc"));
    let resolved_file = owner::resolve_path(file);
    let Some(tail) = resolved_file.strip_prefix(&format!("{lexical_anchor}/")) else { return file.to_string() };
    if let Ok(real) = std::fs::canonicalize(&lexical_anchor) {
        return format!("{}/{tail}", real.to_string_lossy());
    }
    match std::fs::canonicalize(owner::resolve_path(cwd)) {
        Ok(real) => format!("{}/.gjc/{tail}", real.to_string_lossy()),
        Err(_) => file.to_string(),
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// 원본 `tmuxCommandArgument`.
fn command_argument(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\"").replace('$', "\\$").replace('`', "\\`"))
}

fn env_disabled(value: Option<String>) -> bool {
    matches!(value.map(|v| v.trim().to_lowercase()).as_deref(), Some("0" | "false" | "off" | "no"))
}

/// 원본 `buildGjcTmuxProfileCommands`(+ `buildGjcTmuxRequiredProfileCommands`): 인자 목록들.
fn profile_commands(target: &str, meta: &[(&str, Option<String>)], tmux_command: &str, env: &[(String, String)]) -> Vec<Vec<String>> {
    let set = |opt: &str, v: &str| vec!["set-option".to_string(), "-t".into(), target.to_string(), opt.to_string(), v.to_string()];
    let mut commands: Vec<Vec<String>> = Vec::new();
    for (opt, v) in meta {
        if let Some(v) = v.as_deref().filter(|v| !v.is_empty()) {
            commands.push(set(opt, v));
        }
    }
    commands.push(set(tmux::PROFILE_OPTION, tmux::PROFILE_VALUE));
    if env_disabled(env_lookup(env, "GJC_TMUX_PROFILE").map(str::to_string)) {
        return commands;
    }
    commands.push(set("set-clipboard", "on"));
    commands.push(vec!["set-window-option".into(), "-t".into(), target.to_string(), "mode-style".into(), "fg=colour231,bg=colour60".into()]);
    if !env_disabled(env_lookup(env, "GJC_MOUSE").map(str::to_string)) {
        commands.insert(0, set("mouse", "on"));
    }
    let name = tmux_command.to_lowercase();
    let psmux_class = ["psmux", "pmux"].iter().any(|n| name == *n || name.ends_with(&format!("/{n}")) || name.ends_with(&format!("\\{n}")));
    let force = matches!(env_lookup(env, "GJC_PSMUX_PROFILE_FORCE"), Some("true" | "1"));
    if psmux_class && !force {
        commands.retain(|c| {
            let key = &c[c.len() - 2];
            !(["mouse", "set-clipboard", "mode-style"].contains(&key.as_str()) && (c[0] == "set-option" || c[0] == "set-window-option"))
        });
    }
    commands
}

/// 원본 `requireSafeTmuxServerForMutation`을 실행 환경(`env`)으로 묻는다. tmux.rs의 것과 같지만 관리형 환경 변수를 싣는다.
fn safe_server(tmux_command: &str, env: &[(String, String)]) -> Result<(i64, String), String> {
    match probe_server(tmux_command, env) {
        Server::Safe { pid, start_time, .. } => Ok((pid, start_time)),
        Server::Unsafe => Err("gjc_tmux_owner_isolation_server_unsafe".into()),
        _ => Err("gjc_tmux_owner_isolation_server_unverifiable".into()),
    }
}

/// 원본 `cleanupExactCreatedTmuxSession`(네이티브 tmux).
fn cleanup_created(native: &str, name: &str, tmux_command: &str, env: &[(String, String)], pid: i64, start: &str) -> Result<(), String> {
    let (p, s) = safe_server(tmux_command, env)?;
    if p != pid || s != start {
        return Err("gjc_tmux_cleanup_target_changed".into());
    }
    let target = tmux::exact_session_target(native);
    tmux::run_guarded_env(native, name, pid, env, &format!("kill-session -t {}", command_argument(&target)), None)
}

fn read_created_option(native: &str, option: &str, env: &[(String, String)]) -> Option<String> {
    tmux::read_created_option_env(native, option, env)
}

/// 환경 맵에서 이름을 읽는다(겹치는 키는 뒤쪽이 이긴다 — `env K=v`·JS 객체 전개와 같다).
fn env_lookup<'a>(env: &'a [(String, String)], name: &str) -> Option<&'a str> {
    env.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

fn env_trim_env(env: &[(String, String)], name: &str) -> Option<String> {
    env_lookup(env, name).map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// 원본 `buildGjcTmuxSessionName`: 환경의 `GJC_TMUX_SESSION`이 있으면 그것, 없으면 `gajae_code_<시각36진>_<무작위8>`.
fn session_name_env(env: &[(String, String)]) -> String {
    if let Some(explicit) = env_trim_env(env, "GJC_TMUX_SESSION") {
        return explicit;
    }
    let ts = base36(chrono::Utc::now().timestamp_millis() as u128);
    let rand_bytes = uuid::Uuid::new_v4();
    let id: String = (0..8).map(|i| base36(u128::from(rand_bytes.as_bytes()[i]) % 36)).collect();
    format!("{}{ts}_{id}", tmux::SESSION_PREFIX)
}

/// 원본 `ManagedTmuxLaunchSpec`.
pub struct ManagedSpec<'a> {
    pub child_session_id: &'a str,
    pub cwd: &'a str,
    pub argv: &'a [String],
    pub env: &'a [(String, String)],
}

/// 원본 `ManagedTmuxLaunchProof`.
#[derive(Clone, Debug)]
pub struct ManagedProof {
    pub name: String,
    pub native_session_id: String,
    pub server_pid: i64,
    pub server_start_time: String,
    pub owner_generation: String,
    pub session_id: String,
    pub session_state_file: String,
    pub pid: i64,
    pub provider_identity: String,
    /// 네이티브 tmux는 항상 없다(psmux 화신 증명 자리).
    pub psmux_incarnation: Option<String>,
}

/// 원본 `createGjcTmuxSession`의 결과(관리형 증명을 더 만들 때 쓰는 값).
pub struct CreateOutcome {
    pub status: Status,
    pub native_session_id: String,
    pub server_pid: i64,
    pub server_start_time: String,
    pub session_id: String,
    pub session_state_file: String,
    pub owner_generation: String,
    pub tmux_command: String,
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

/// 원본 `validManagedLaunchSpec`(POSIX).
fn valid_managed_spec(spec: &ManagedSpec) -> bool {
    let ok_text = |s: &str| !s.is_empty() && s.len() <= 4096 && !s.contains('\0');
    ok_text(spec.child_session_id)
        && ok_text(spec.cwd)
        && spec.cwd.starts_with('/')
        && !spec.argv.is_empty()
        && spec.argv.iter().all(|a| ok_text(a))
        && spec.env.iter().all(|(k, _)| {
            k.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
        && spec.env.iter().all(|(_, v)| v.len() <= 4096 && !v.contains('\0'))
}

fn create_inner(env: &[(String, String)], launch: Option<&ManagedSpec>) -> Result<CreateOutcome, String> {
    if let Some(spec) = launch
        && !valid_managed_spec(spec)
    {
        return Err("gjc_tmux_managed_launch_spec_invalid".into());
    }
    let tmux_command = tmux::tmux_command_env(env);
    let cwd = launch.map(|s| s.cwd.to_string()).unwrap_or_else(|| std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default());
    // 원본 `tmuxLaunchIdentityEnv`: 프로젝트 `.env`를 읽지 않는 이 구현에서는 걸러낼 선언값이 없어 그대로다.
    let launch_env: Vec<(String, String)> = if let Some(spec) = launch { env.iter().cloned().chain([("GJC_TMUX_SESSION".to_string(), spec.child_session_id.to_string())]).collect() } else { env.to_vec() };
    let name = session_name_env(&launch_env);
    let session_id = launch.map(|s| s.child_session_id.to_string()).or_else(|| env_trim_env(env, "GJC_COORDINATOR_SESSION_ID")).unwrap_or_else(|| name.clone());
    let filtered_gjc_session_id = env_trim_env(env, "GJC_SESSION_ID").unwrap_or_else(|| session_id.clone());
    let slug = sanitize_token(&name);
    let runtime_id = launch.map(|s| s.child_session_id.to_string()).unwrap_or_else(|| filtered_gjc_session_id.clone());
    let derived_state_file = owner::resolve_path(&format!("{cwd}/.gjc/_session-{}/runtime/tmux-sessions/{slug}.json", owner::encode_uri_component(&runtime_id).replace('.', "%2E")));
    let state_file = if launch.is_none() { env_trim_env(env, "GJC_COORDINATOR_SESSION_STATE_FILE").unwrap_or_else(|| canonical_state_file(&cwd, &derived_state_file)) } else { canonical_state_file(&cwd, &derived_state_file) };
    let state_dir = std::path::Path::new(&state_file).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| ".".into());
    let generation = uuid::Uuid::new_v4().to_string();
    if launch.is_some() {
        prepare_lifecycle_root(&owner::lifecycle_paths(&state_dir, &session_id, &generation).root).map_err(|_| "gjc_tmux_managed_storage_unsafe".to_string())?;
    }
    // 세션이 생기기 전에 잡는다: 자식은 이것이 현재인 동안에만 받아들여진다.
    let baseline = owner_gen::capture_baseline(&state_dir, &session_id)?;
    let mut managed: Vec<(String, String)> = vec![
        ("GJC_TMUX_LAUNCHED".into(), "1".into()),
        ("GJC_TMUX_OWNER_GENERATION".into(), generation.clone()),
        ("GJC_TMUX_OWNER_STATE_DIR".into(), state_dir.clone()),
        ("GJC_TMUX_OWNER_SERVER_KEY".into(), tmux_command.clone()),
        ("GJC_COORDINATOR_SESSION_ID".into(), session_id.clone()),
        ("GJC_COORDINATOR_SESSION_STATE_FILE".into(), state_file.clone()),
    ];
    // 원본 `childGjcSessionIdAssignment`: 신뢰된 값이 있으면 그것, 없고 상속된 값도 없으면 생략.
    if let Some(v) = env_trim_env(env, "GJC_SESSION_ID") {
        managed.push(("GJC_SESSION_ID".into(), v));
    }
    if launch.is_some() {
        managed.push(("GJC_MANAGED_OWNER_RUN_ID".into(), uuid::Uuid::new_v4().to_string()));
        managed.push(("GJC_MANAGED_OWNER_INCARNATION".into(), uuid::Uuid::new_v4().to_string()));
        managed.push(("GJC_MANAGED_OWNER_LAUNCH_BASELINE".into(), baseline.token()));
        managed.push(("GJC_MANAGED_OWNER_REDACT_COMMAND".into(), "1".into()));
    }
    let child_env: Vec<(String, String)> = launch.map(|s| s.env.to_vec()).unwrap_or_default().into_iter().chain(managed.iter().cloned()).collect();
    let execution_env: Vec<(String, String)> = env.iter().cloned().chain(managed.iter().cloned()).collect();
    // 원본 pane 명령: `exec env K='v'… <감독자 argv>`. 비관리형은 `'gjc'` 하나.
    let command = if let Some(spec) = launch {
        let exe = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).map_err(|_| "managed_owner_supervisor_argv_unavailable".to_string())?;
        let invocation: Vec<String> = std::iter::once(exe).chain(["--internal-managed-owner-supervisor".to_string(), "--".to_string()]).chain(spec.argv.iter().cloned()).collect();
        format!("exec env {} {}", child_env.iter().map(|(k, v)| format!("{k}={}", shell_quote(v))).collect::<Vec<_>>().join(" "), invocation.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" "))
    } else {
        format!("exec env {} 'gjc'", managed.iter().map(|(k, v)| format!("{k}={}", shell_quote(v))).collect::<Vec<_>>().join(" "))
    };
    let mut tmux_argv: Vec<String> = vec![tmux_command.clone(), "-u".into(), "new-session".into(), "-d".into(), "-s".into(), name.clone()];
    if let Some(spec) = launch {
        tmux_argv.extend(["-c".to_string(), spec.cwd.to_string()]);
    }
    tmux_argv.extend(["-P".to_string(), "-F".to_string(), "#{session_id}".to_string(), command]);
    let version = env_lookup(env, "npm_package_version").map(|v| v.to_string()).filter(|v| !v.is_empty());

    let probe = || probe_server(&tmux_command, &execution_env);
    let request = PlanRequest { session_id: &session_id, owner_generation: &generation, baseline: &baseline, state_dir: &state_dir, socket_key: &tmux_command, tmux_argv: &tmux_argv };
    let plan = owner_plan::plan(&request, &probe).map_err(|e| e.message())?;
    // 네이티브 tmux는 공급자 권한 기록이 없다(`persistGjcTmuxProviderAuthoritySync`는 psmux에서만 쓴다).
    let is_current = || owner_gen::baseline_current(&state_dir, &session_id, &baseline);
    let cleanup = |native: &str, attempt: &str, pid: i64, start: &str| cleanup_created(native, attempt, &tmux_command, &execution_env, pid, start);
    let outcome = owner_plan::execute(&plan, &execution_env, &probe, &is_current, &cleanup).map_err(|e| e.message())?;
    let native = outcome.native_session_id.clone().ok_or("gjc_tmux_owner_isolation_native_session_identity_unavailable")?;
    let (server_pid, server_start) = safe_server(&tmux_command, &execution_env)?;
    if server_pid != outcome.server_pid || server_start != outcome.server_start_time {
        return Err("gjc_tmux_owner_changed_after_create".into());
    }
    let bound = tmux::run_tmux_env(&tmux_command, &["display-message", "-p", "-t", &tmux::exact_option_target(&name), "#{session_id}\t#{session_name}"], &execution_env).map(|o| o.trim() == format!("{native}\t{name}")).unwrap_or(false);
    if !bound {
        return Err("gjc_tmux_owner_changed_after_create".into());
    }
    let precommit = || -> Result<(), String> {
        let meta: Vec<(&str, Option<String>)> = vec![
            (tmux::SESSION_ID_OPTION, Some(session_id.clone())),
            (tmux::SESSION_STATE_FILE_OPTION, Some(state_file.clone())),
            (tmux::OWNER_GENERATION_OPTION, Some(generation.clone())),
            (tmux::OWNER_SERVER_KEY_OPTION, Some(tmux_command.clone())),
            (tmux::VERSION_OPTION, version.clone()),
        ];
        let target = format!("{native}:");
        let commands = profile_commands(&target, &meta, &tmux_command, env).iter().map(|c| c.iter().map(|a| command_argument(a)).collect::<Vec<_>>().join(" ")).collect::<Vec<_>>().join(" ; ");
        tmux::run_guarded_env(&native, &name, outcome.server_pid, &execution_env, &commands, None)?;
        let mut expected: Vec<(&str, String)> = vec![
            (tmux::PROFILE_OPTION, tmux::PROFILE_VALUE.into()),
            (tmux::SESSION_ID_OPTION, session_id.clone()),
            (tmux::SESSION_STATE_FILE_OPTION, state_file.clone()),
            (tmux::OWNER_GENERATION_OPTION, generation.clone()),
            (tmux::OWNER_SERVER_KEY_OPTION, tmux_command.clone()),
        ];
        if let Some(v) = &version {
            expected.push((tmux::VERSION_OPTION, v.clone()));
        }
        if !expected.iter().all(|(opt, want)| read_created_option(&native, opt, &execution_env).as_deref() == Some(want.as_str())) {
            return Err("gjc_tmux_created_metadata_mismatch".into());
        }
        // 원본 `proveGjcTmuxSessionMutationTarget`.
        let proven = name.clone();
        if tmux::read_profile_env(&proven, &execution_env) != tmux::PROFILE_VALUE {
            return Err(format!("gjc_tmux_session_not_managed:{name}"));
        }
        let first = safe_server(&tmux_command, &execution_env)?;
        let id = tmux::read_native_session_id_env(&proven, &execution_env).ok_or_else(|| format!("gjc_tmux_owner_unverifiable:{name}"))?;
        if tmux::read_native_session_id_env(&id, &execution_env).as_deref() != Some(id.as_str()) || tmux::read_profile_env(&id, &execution_env) != tmux::PROFILE_VALUE {
            return Err(format!("gjc_tmux_owner_changed:{name}"));
        }
        let last = safe_server(&tmux_command, &execution_env)?;
        if last != first {
            return Err(format!("gjc_tmux_owner_changed:{name}"));
        }
        if id != native || last.0 != outcome.server_pid || last.1 != outcome.server_start_time {
            return Err("gjc_tmux_owner_changed_after_create".into());
        }
        let first = safe_server(&tmux_command, &execution_env)?;
        if first.0 != outcome.server_pid || first.1 != outcome.server_start_time {
            return Err("gjc_tmux_owner_changed_after_create".into());
        }
        let fin = safe_server(&tmux_command, &execution_env)?;
        if fin != first {
            return Err("gjc_tmux_owner_changed_after_create".into());
        }
        owner_gen::replace_generation(&state_dir, &session_id, &generation, &baseline).map(|_| ())
    };
    if let Err(precommit_error) = precommit() {
        return match cleanup_created(&native, &name, &tmux_command, &execution_env, outcome.server_pid, &outcome.server_start_time) {
            Ok(()) => Err(precommit_error),
            Err(cleanup_error) => Err(format!("gjc_tmux_precommit_failed_cleanup_failed: {precommit_error}; {cleanup_error}")),
        };
    }
    // 원본 `statusGjcTmuxSessionByNativeId`.
    let by_id = tmux::run_tmux_env(&tmux_command, &["display-message", "-p", "-t", &tmux::exact_option_target(&native), "#{session_name}"], &execution_env).map(|s| s.trim().to_string()).unwrap_or_default();
    if by_id.is_empty() || tmux::read_native_session_id_env(&native, &execution_env).as_deref() != Some(native.as_str()) {
        return Err(format!("gjc_tmux_owner_changed:{native}"));
    }
    Ok(CreateOutcome {
        status: tmux::status_session_env(&by_id, &execution_env)?,
        native_session_id: native,
        server_pid: outcome.server_pid,
        server_start_time: outcome.server_start_time,
        session_id,
        session_state_file: state_file,
        owner_generation: generation,
        tmux_command,
    })
}

/// 원본 `createGjcTmuxSession`(비관리형, `gjc session create`).
pub fn create_session() -> Result<Status, String> {
    Ok(create_inner(&tmux::full_env(), None)?.status)
}

/// 원본 `providerIdentity`: 공급자 종류·명령·네임스페이스·실행 파일 정체의 JSON.
fn provider_identity_native(command: &str) -> String {
    serde_json::to_string(&serde_json::json!(["native-tmux", command, serde_json::Value::Null, serde_json::Value::Null])).unwrap_or_default()
}

/// 관리형 발사 오류: `aggregate`는 원본 `AggregateError`(만든 것의 정리도 실패)에 대응한다.
#[derive(Debug)]
pub struct ManagedLaunchError {
    /// 원본 `error.message`.
    pub message: String,
    /// 원본 `AggregateError` 여부.
    pub aggregate: bool,
    /// 집계 오류의 세부(`<e1>; <e2>`).
    pub detail: String,
}

impl ManagedLaunchError {
    fn plain(message: String) -> ManagedLaunchError {
        ManagedLaunchError { message, aggregate: false, detail: String::new() }
    }
    fn aggregate(message: String, detail: String) -> ManagedLaunchError {
        ManagedLaunchError { message, aggregate: true, detail }
    }
}

/// 원본 `createManagedGjcTmuxSession`: 관리형 감독자로 자식을 띄워 재증명 입력만 돌려준다.
/// `env`는 발사 환경(`launchEnv`)이다. 반환 오류 문자열은 원본 `Error.message`다.
pub fn create_managed(env: &[(String, String)], spec: &ManagedSpec) -> Result<ManagedProof, ManagedLaunchError> {
    let outcome = create_inner(env, Some(spec)).map_err(ManagedLaunchError::plain)?;
    let tmux_command = outcome.tmux_command.clone();
    let name = outcome.status.name.clone();
    let proof_inputs = || -> Result<ManagedProof, String> {
        // 원본 `proveGjcTmuxSessionMutationTarget` + `statusGjcTmuxSession`으로 증명 필드를 다시 확인한다.
        let (native, server_pid, server_start) = tmux::prove_mutation_target_env(&name, env)?;
        let status = tmux::status_session_env(&name, env)?;
        let (Some(session_id), Some(session_state_file), Some(owner_generation)) = (status.session_id.clone(), status.session_state_file.clone(), status.owner_generation.clone()) else {
            return Err("gjc_tmux_managed_launch_proof_unavailable".into());
        };
        if status.pane_pids.len() != 1 || native != status.native_session_id.clone().unwrap_or_default() {
            return Err("gjc_tmux_managed_launch_proof_unavailable".into());
        }
        Ok(ManagedProof {
            name: status.name.clone(),
            native_session_id: native,
            server_pid,
            server_start_time: server_start,
            owner_generation,
            session_id,
            session_state_file,
            pid: status.pane_pids[0],
            provider_identity: provider_identity_native(&tmux::tmux_command_env(env)),
            psmux_incarnation: None,
        })
    };
    match proof_inputs() {
        Ok(proof) => Ok(proof),
        Err(proof_error) => {
            // 원본 `cleanupCreatedManagedGjcTmuxSession`: 증명한 서버의 그 세션만 지운다.
            let cleanup = cleanup_created(&outcome.native_session_id, &name, &tmux_command, env, outcome.server_pid, &outcome.server_start_time);
            match cleanup {
                Ok(()) => Err(ManagedLaunchError::plain(proof_error)),
                Err(cleanup_error) => Err(ManagedLaunchError::aggregate("gjc_tmux_managed_launch_proof_failed_cleanup_failed".to_string(), format!("{proof_error}; {cleanup_error}"))),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::sanitize_token;

    #[test]
    fn 토큰은_소문자_숫자만_남기고_대시로_잇는다() {
        assert_eq!(sanitize_token("My Project_1"), "my-project-1");
        assert_eq!(sanitize_token("--A//B--"), "a-b");
        assert_eq!(sanitize_token("한글"), "default");
        assert_eq!(sanitize_token(""), "default");
    }
}

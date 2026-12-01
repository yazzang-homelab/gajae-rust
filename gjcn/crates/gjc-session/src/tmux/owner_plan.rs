//! tmux 서버 증명·소유자 격리 계획과 실행. 원본 `tmux-owner-isolation.ts`의 `classifyCgroup`·`planTmuxOwnerIsolationSync`·
//! `executeTmuxOwnerIsolationPlanSync`와 `tmux-sessions.ts`의 `probeTmuxServer`.
//!
//! 계획은 "직접(direct)" 실행과 "범위(scoped)" 실행 둘이다. 호출자 cgroup이 서비스(`*.service`) 안이면(`unsafe_service`) 서버가 서비스와 함께
//! 죽지 않도록 `systemd-run --user --scope`로 새 범위를 만들어 그 안에서 부트스트랩(`--internal-tmux-owner-isolation`)이 tmux를 띄운다.

use super::owner::{self, lifecycle_paths};
use super::owner_gen::{Baseline, baseline_current};
use serde_json::{Value, json};
use std::io::Write;
use std::process::{Command, Stdio};

/// 원본 `CgroupInfo`.
#[derive(Clone, Debug, PartialEq)]
pub struct Cgroup {
    pub class: &'static str,
    pub scope: Option<String>,
    pub diagnostic: Option<&'static str>,
}

/// 원본 `classifyCgroup`(Linux).
pub fn classify_cgroup(text: Option<&str>) -> Cgroup {
    let unverifiable = |d: &'static str| Cgroup { class: "unverifiable", scope: None, diagnostic: Some(d) };
    let Some(text) = text.map(str::trim).filter(|t| !t.is_empty()) else { return unverifiable("cgroup_metadata_missing") };
    let paths: Vec<&str> = text.lines().filter_map(|l| l.rsplit(':').next()).map(str::trim).filter(|p| !p.is_empty()).collect();
    if paths.is_empty() || paths.iter().any(|p| !p.starts_with('/')) {
        return unverifiable("cgroup_metadata_malformed");
    }
    let user_service = regex::Regex::new(r"^user@\d+\.service$").unwrap();
    if paths.iter().any(|p| p.split('/').any(|c| c.ends_with(".service") && !user_service.is_match(c))) {
        return Cgroup { class: "unsafe_service", scope: None, diagnostic: Some("service_cgroup_inheritance") };
    }
    let scope_re = regex::Regex::new(r"(?:^|/)(?:user|session|app|init|gjc)[^/]*\.scope(?:/|$)").unwrap();
    let vte = regex::Regex::new(r"^/user\.slice/user-(\d+)\.slice/user@(\d+)\.service(?:/[^/]+)*/vte-spawn-[A-Za-z0-9_.-]+\.scope$").unwrap();
    let scope = paths.iter().find(|p| scope_re.is_match(p));
    let vte_scope = paths.iter().find(|p| vte.captures(p).is_some_and(|c| c[1] == c[2]));
    if let Some(s) = scope.or(vte_scope) {
        return Cgroup { class: "safe", scope: Some(s.to_string()), diagnostic: None };
    }
    if paths.iter().all(|p| *p == "/") {
        return Cgroup { class: "safe", scope: Some("/".into()), diagnostic: None };
    }
    unverifiable("cgroup_ownership_unproven")
}

/// 원본 `TmuxServerProof`(상태가 `safe`이면 pid·시작 시각이 있고 cgroup이 `safe`다).
#[derive(Clone, Debug, PartialEq)]
pub enum Server {
    Absent,
    Unsafe,
    Unverifiable,
    Safe { pid: i64, start_time: String, cgroup: Cgroup },
}

impl Server {
    pub fn ident(&self) -> Option<(i64, &str)> {
        match self {
            Server::Safe { pid, start_time, .. } => Some((*pid, start_time.as_str())),
            _ => None,
        }
    }
}

/// 원본 `probeTmuxServer`(Linux): `tmux -u display-message -p #{pid}`로 서버 pid를 묻고 `/proc`·cgroup으로 증명한다.
/// `env`는 `Bun.spawnSync`의 `env`처럼 자식의 전체 환경이다(상속 병합이 아니다).
pub fn probe_server(tmux_command: &str, env: &[(String, String)]) -> Server {
    let out = match Command::new(tmux_command).args(["-u", "display-message", "-p", "#{pid}"]).env_clear().envs(env.iter().map(|(k, v)| (k, v))).output() {
        Ok(o) => o,
        Err(_) => return Server::Unverifiable,
    };
    if !out.status.success() {
        let diag = String::from_utf8_lossy(&out.stderr);
        return if ["no server running", "failed to connect", "error connecting"].iter().any(|m| diag.contains(m)) { Server::Absent } else { Server::Unverifiable };
    }
    let Some(pid) = String::from_utf8_lossy(&out.stdout).trim().parse::<i64>().ok().filter(|p| *p > 0) else { return Server::Unverifiable };
    let Some(start_time) = super::proc_start_time(pid) else { return Server::Unverifiable };
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/cgroup")) else { return Server::Unverifiable };
    let cgroup = classify_cgroup(Some(&text));
    match cgroup.class {
        "safe" => Server::Safe { pid, start_time, cgroup },
        "unsafe_service" => Server::Unsafe,
        _ => Server::Unverifiable,
    }
}

/// 원본 `PlanErrorCode`와 진단.
#[derive(Debug, Clone)]
pub struct PlanError {
    pub code: &'static str,
    pub diagnostic: String,
}

impl PlanError {
    fn new(code: &'static str, diagnostic: &str) -> PlanError {
        PlanError { code, diagnostic: safe_diagnostic(diagnostic) }
    }
    /// 호출자가 던지는 `gjc_tmux_owner_isolation_<code>:<diagnostic>`.
    pub fn message(&self) -> String {
        format!("gjc_tmux_owner_isolation_{}:{}", self.code, self.diagnostic)
    }
}

/// 원본 `safeDiagnostic`: 출력 가능한 ASCII 밖은 `?`, 512자까지.
pub fn safe_diagnostic(value: &str) -> String {
    value.chars().map(|c| if (' '..='~').contains(&c) { c } else { '?' }).take(512).collect()
}

/// 원본 `AttemptCapability`.
#[derive(Clone, Debug)]
pub struct Attempt {
    pub token: String,
    pub session_name: String,
    pub socket_key: String,
    pub baseline: Baseline,
    pub expires_at: String,
}

impl Attempt {
    pub fn to_json(&self) -> Value {
        json!({"token": self.token, "session_name": self.session_name, "socket_key": self.socket_key, "server_absent_before": true, "baseline": self.baseline.to_json(), "expires_at": self.expires_at})
    }
}

/// 원본 `PlanExecution`.
#[derive(Clone, Debug)]
pub enum Execution {
    Direct { argv: Vec<String>, attempt_session: String, server_absent_before: bool, server: Option<(i64, String)> },
    Scoped { argv: Vec<String>, stdin_line: String, attempt_session: String },
}

impl Execution {
    fn attempt_session(&self) -> &str {
        match self {
            Execution::Direct { attempt_session, .. } | Execution::Scoped { attempt_session, .. } => attempt_session,
        }
    }
}

/// 원본 `PlanSuccess`.
pub struct Plan {
    pub execution: Execution,
}

/// 원본 `canonicalNewSession`: `new-session`이 정확히 하나, 그 뒤에 `-s` 값이 정확히 하나.
pub fn canonical_new_session(argv: &[String]) -> Option<(usize, String)> {
    let idx: Vec<usize> = argv.iter().enumerate().filter(|(_, a)| *a == "new-session").map(|(i, _)| i).collect();
    if idx.len() != 1 || idx[0] < 1 {
        return None;
    }
    let mut session: Option<String> = None;
    let mut i = idx[0] + 1;
    while i < argv.len() {
        if argv[i] != "-s" && argv[i] != "--session-name" {
            i += 1;
            continue;
        }
        let value = argv.get(i + 1)?;
        if value.is_empty() || session.is_some() {
            return None;
        }
        session = Some(value.clone());
        i += 2;
    }
    session.map(|s| (idx[0], s))
}

/// 원본 `scopedExecutionArgv`(+ `tmuxOwnerIsolationBootstrapArgv`: 컴파일된 실행 파일은 자기 자신 + 내부 플래그).
fn scoped_argv(expected_scope: &str) -> Vec<String> {
    let exe = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    ["systemd-run", "--user", "--scope", "--quiet", "--unit", expected_scope, exe.as_str(), "--internal-tmux-owner-isolation"].iter().map(|s| s.to_string()).collect()
}

/// 원본 `planTmuxOwnerIsolationSync`.
pub struct PlanRequest<'a> {
    pub session_id: &'a str,
    pub owner_generation: &'a str,
    pub baseline: &'a Baseline,
    pub state_dir: &'a str,
    pub socket_key: &'a str,
    pub tmux_argv: &'a [String],
}

pub fn plan(req: &PlanRequest, probe: &dyn Fn() -> Server) -> Result<Plan, PlanError> {
    let Some((_, attempt_session)) = canonical_new_session(req.tmux_argv) else { return Err(PlanError::new("scope_unavailable", "attempt_session_missing")) };
    if !baseline_current(req.state_dir, req.session_id, req.baseline) {
        return Err(PlanError::new("scope_unavailable", "owner_generation_stale"));
    }
    let direct = |absent: bool, server: Option<(i64, String)>| Execution::Direct { argv: req.tmux_argv.to_vec(), attempt_session: attempt_session.clone(), server_absent_before: absent, server };
    match probe() {
        Server::Unsafe => Err(PlanError::new("server_unsafe", "target_server_unsafe")),
        Server::Unverifiable => Err(PlanError::new("server_unverifiable", "target_server_unverifiable")),
        Server::Safe { pid, start_time, .. } => Ok(Plan { execution: direct(false, Some((pid, start_time))) }),
        Server::Absent => {
            let caller = std::fs::read_to_string("/proc/self/cgroup").ok();
            let classification = classify_cgroup(caller.as_deref());
            if classification.class == "unverifiable" {
                return Err(PlanError::new("server_unverifiable", classification.diagnostic.unwrap_or("caller_cgroup_unverifiable")));
            }
            if classification.class != "unsafe_service" {
                return Ok(Plan { execution: direct(true, None) });
            }
            let token = uuid::Uuid::new_v4().to_string();
            let attempt = Attempt { token: token.clone(), session_name: attempt_session.clone(), socket_key: req.socket_key.to_string(), baseline: req.baseline.clone(), expires_at: owner::iso_from_ms(chrono::Utc::now().timestamp_millis() + 7_000) };
            record_attempt(req, &attempt).map_err(|_| PlanError::new("scope_unavailable", "synchronous_probe_failed"))?;
            let expected_scope = format!("gjc-owner-{token}.scope");
            let bootstrap = json!({
                "schema_version": 1, "op": "bootstrap", "session_id": req.session_id, "owner_generation": req.owner_generation, "state_dir": req.state_dir,
                "socket_key": req.socket_key, "expected_scope": expected_scope, "tmux_argv": req.tmux_argv, "attempt": attempt.to_json(),
            });
            Ok(Plan { execution: Execution::Scoped { argv: scoped_argv(&expected_scope), stdin_line: serde_json::to_string(&bootstrap).unwrap_or_default(), attempt_session: attempt_session.clone() } })
        }
    }
}

/// 원본 `recordAttempt`: `attempt-<token>.json`을 `wx` 0600으로 남긴다.
fn record_attempt(req: &PlanRequest, attempt: &Attempt) -> Result<(), String> {
    let root = lifecycle_paths(req.state_dir, req.session_id, req.owner_generation).root;
    if !owner::ensure_dir(&root) {
        return Err("owner_lifecycle_root_unsafe".into());
    }
    let mut record = json!({"schema_version": 1, "generation": req.owner_generation, "session_id": req.session_id});
    for (k, v) in attempt.to_json().as_object().unwrap() {
        record[k] = v.clone();
    }
    record["created_at"] = json!(owner::now_iso());
    owner::create_new_json(&format!("{root}/attempt-{}.json", attempt.token), &record, true).map_err(|e| e.to_string())?;
    owner::fsync_dir(&root).map_err(|e| e.to_string())
}

/// 원본 `isExactScopedBootstrapSuccessReceipt`.
fn scoped_receipt(stdout: &str) -> Option<Value> {
    if stdout.len() > 16 * 1024 {
        return None;
    }
    let line = stdout.strip_suffix('\n').unwrap_or(stdout);
    if line.is_empty() || line.contains('\n') || line.contains('\r') {
        return None;
    }
    let r: Value = serde_json::from_str(line).ok()?;
    let o = r.as_object()?;
    let native = r.get("native_session_id").and_then(Value::as_str).is_some_and(is_native_id);
    (o.len() == 7
        && r["schema_version"] == json!(1)
        && r["ok"] == json!(true)
        && r["code"] == json!("bootstrapped")
        && native
        && r["server_pid"].as_i64().is_some_and(|p| p > 0)
        && r["server_start_time"].as_str().is_some_and(|s| !s.is_empty())
        && r["session_name"].as_str().is_some_and(|s| !s.is_empty()))
    .then_some(r)
}

pub fn is_native_id(v: &str) -> bool {
    v.strip_prefix('$').is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
}

/// 원본 `TmuxOwnerIsolationExecutionSuccess`.
pub struct Executed {
    pub native_session_id: Option<String>,
    pub server_pid: i64,
    pub server_start_time: String,
}

#[derive(Clone)]
pub struct SpawnResult {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// `env`는 `Bun.spawnSync`의 `env`처럼 자식의 전체 환경이다(상속 병합이 아니다).
pub fn spawn(argv: &[String], stdin_line: Option<&str>, env: &[(String, String)]) -> Result<SpawnResult, String> {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]).env_clear().envs(env.iter().map(|(k, v)| (k, v))).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.stdin(if stdin_line.is_some() { Stdio::piped() } else { Stdio::null() });
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    if let (Some(line), Some(mut stdin)) = (stdin_line, child.stdin.take()) {
        let _ = stdin.write_all(line.as_bytes());
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    Ok(SpawnResult { code: out.status.code(), stdout: String::from_utf8_lossy(&out.stdout).into_owned(), stderr: String::from_utf8_lossy(&out.stderr).into_owned() })
}

/// 세대가 낡았을 때 방금 만든 세션을 지우는 함수: (네이티브 id, 세션 이름, 서버 pid, 서버 시작 시각).
type CleanupSpawned<'a> = &'a dyn Fn(&str, &str, i64, &str) -> Result<(), String>;

/// 원본 `executeTmuxOwnerIsolationPlanSync`. `cleanup_spawned`는 세대가 낡았을 때 방금 만든 세션을 정확히 지우는 쪽.
pub fn execute(
    plan: &Plan,
    env: &[(String, String)],
    probe: &dyn Fn() -> Server,
    is_current: &dyn Fn() -> bool,
    cleanup_spawned: CleanupSpawned,
) -> Result<Executed, PlanError> {
    execute_recorded(plan, env, probe, is_current, cleanup_spawned, &mut None)
}

/// [`execute`]와 같고, 실행한 명령의 결과(종료 코드·stdout·stderr)를 `recorded`에 남긴다(원본 호출자가 `executed`를 직접 본다).
pub fn execute_recorded(
    plan: &Plan,
    env: &[(String, String)],
    probe: &dyn Fn() -> Server,
    is_current: &dyn Fn() -> bool,
    cleanup_spawned: CleanupSpawned,
    recorded: &mut Option<SpawnResult>,
) -> Result<Executed, PlanError> {
    let fail = |code: &'static str, d: &str| Err(PlanError::new(code, d));
    let exec = &plan.execution;
    let stale = || PlanError::new("scope_bootstrap_failed", "owner_generation_stale");
    let uncertain = || PlanError::new("scope_bootstrap_failed", "owner_generation_stale_cleanup_uncertain");
    let direct = matches!(exec, Execution::Direct { .. });
    if direct && !is_current() {
        return Err(stale());
    }
    let result = match exec {
        Execution::Direct { argv, .. } => spawn(argv, None, env),
        Execution::Scoped { argv, stdin_line, .. } => spawn(argv, Some(stdin_line), env),
    };
    let Ok(result) = result else { return fail("scope_bootstrap_failed", "synchronous_execution_failed") };
    *recorded = Some(result.clone());
    if result.code != Some(0) {
        if matches!(exec, Execution::Scoped { .. }) {
            let diag = serde_json::from_str::<Value>(&result.stdout).ok().filter(|f| f["ok"] == json!(false)).and_then(|f| f["diagnostic"].as_str().map(str::to_string));
            return fail("scope_bootstrap_failed", &diag.unwrap_or_else(|| "scoped_bootstrap_receipt_invalid".into()));
        }
        let tail = if result.stderr.trim().is_empty() { String::new() } else { format!(": {}", result.stderr) };
        return fail("scope_bootstrap_failed", &format!("planned_spawn_failed{tail}"));
    }
    let receipt = if matches!(exec, Execution::Scoped { .. }) {
        match scoped_receipt(&result.stdout) {
            Some(r) => Some(r),
            None => return fail("scope_bootstrap_failed", "scoped_bootstrap_receipt_invalid"),
        }
    } else {
        None
    };
    let native = match &receipt {
        Some(r) => r["native_session_id"].as_str().map(str::to_string),
        None => Some(result.stdout.trim().to_string()).filter(|s| is_native_id(s)),
    };
    let generation_stale = direct && !is_current();
    let server = probe();
    match &server {
        Server::Unsafe => return if generation_stale { Err(uncertain()) } else { fail("server_unsafe", "target_server_unsafe") },
        Server::Safe { .. } => {}
        _ => return if generation_stale { Err(uncertain()) } else { fail("server_unverifiable", "target_server_unverifiable") },
    }
    let Some((server_pid, server_start)) = server.ident().map(|(p, s)| (p, s.to_string())) else { return Err(uncertain()) };
    if let Some(r) = &receipt
        && (r["server_pid"].as_i64() != Some(server_pid) || r["server_start_time"].as_str() != Some(&server_start) || r["session_name"].as_str() != Some(exec.attempt_session())) {
            return fail("server_race", "bootstrap_server_identity_changed");
        }
    if generation_stale {
        let Execution::Direct { server_absent_before, server: before, .. } = exec else { return Err(uncertain()) };
        if *server_absent_before || before.as_ref().map(|(p, s)| (*p, s.as_str())) != Some((server_pid, server_start.as_str())) {
            return Err(uncertain());
        }
        let Some(native) = &native else { return Err(uncertain()) };
        if cleanup_spawned(native, exec.attempt_session(), server_pid, &server_start).is_err() {
            return Err(uncertain());
        }
        return Err(stale());
    }
    if let Execution::Direct { server_absent_before: false, server: before, .. } = exec
        && before.as_ref().map(|(p, s)| (*p, s.as_str())) != Some((server_pid, server_start.as_str())) {
            return fail("server_race", "target_server_identity_changed");
        }
    Ok(Executed { native_session_id: native, server_pid, server_start_time: server_start })
}

//! 관리형 소유자 감독자. 원본 `gjc-runtime/managed-owner-supervisor.ts`(Linux 경로)와 `managed-owner-binding.ts`.
//!
//! `gjcn --internal-managed-owner-supervisor -- <자식 argv…>`는 `--tmux`로 만든 세션의 pane 프로세스다(원본 `buildInnerCommand`가 `exec`로 띄운다).
//! 하는 일: 자식 토큰을 담은 묶음 파일(`child-<토큰>.binding.json`)을 소유자 전용으로 남기고, 자식을 띄워 SIGTERM을 전달하며, 자식이 끝나면 운영자
//! 종료 의도가 있었을 때만 종료 판정을 기록하고, SIGABRT로 죽었으면 영수증을 남기고 134로 끝낸다.
//!
//! 원본과 다른 점: macOS 경로(감독자 색인·협동 종료 신호 SIGUSR2·말록 환경 정리)는 옮기지 않았다. 자식 쪽 입장 검사(`managed-owner-admission.ts`)는 이 구현의
//! 자식(`gjcn` 본체)에 없다. Bun은 신호로 죽은 자식의 `exited`를 어떻게 돌려주는지 원본 확인 전이라 신호 종료의 `exit_code`는 128+신호로 둔다.

use gjc_session::tmux::binding::{command_digest, is_binding, is_command};
use gjc_session::tmux::owner::{self, lifecycle_paths};
use gjc_session::tmux::owner_close::{self, Observe};
use gjc_session::tmux::proc_start_time;
use serde_json::{Value, json};
use std::os::unix::process::ExitStatusExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub const SUPERVISOR_ARG: &str = "--internal-managed-owner-supervisor";
const CHILD_TOKEN_ENV: &str = "GJC_MANAGED_OWNER_CHILD_TOKEN";
pub const RUN_ID_ENV: &str = "GJC_MANAGED_OWNER_RUN_ID";
pub const INCARNATION_ENV: &str = "GJC_MANAGED_OWNER_INCARNATION";
pub const LAUNCH_BASELINE_ENV: &str = "GJC_MANAGED_OWNER_LAUNCH_BASELINE";
const REDACT_COMMAND_ENV: &str = "GJC_MANAGED_OWNER_REDACT_COMMAND";
/// 되돌릴 수 있는 묶음 안의 자식 argv 직렬화 한도(나머지 필드는 1KiB 미만이라 전체가 64KiB 읽기 한도에 든다).
pub const RECOVERABLE_COMMAND_MAX_BYTES: usize = 63 * 1024;

static TERM_PENDING: AtomicBool = AtomicBool::new(false);

extern "C" fn on_term(_: libc::c_int) {
    TERM_PENDING.store(true, Ordering::SeqCst);
}

/// 원본 `managedOwnerStateDirAccepted`: 절대 경로, 앞뒤 공백 없음, NUL 없음, `..` 구성요소 없음.
pub fn state_dir_accepted(state_dir: &str) -> bool {
    state_dir.starts_with('/') && state_dir.trim() == state_dir && !state_dir.contains('\0') && !state_dir.split('/').any(|c| c == "..")
}
/// 원본 `assertSafePathComponent`.
fn safe_component(value: &str) -> bool {
    let t = value.trim();
    !t.is_empty() && t != "." && t != ".." && !t.contains('/') && !t.contains('\\')
}

fn required_env(name: &str) -> Result<String, String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).ok_or_else(|| format!("managed_owner_{}_missing", name.to_lowercase()))
}


/// 원본 `writeDurableExclusive`: 소유자 전용 폴더에 덮어쓰지 않고 쓴 뒤 다시 읽어 같은지 확인한다.
fn write_durable_exclusive(file: &str, value: &Value) -> Result<(), String> {
    let root = std::path::Path::new(file).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let unsafe_storage = || "managed_owner_storage_unsafe".to_string();
    owner::verify_owner_only(&root, "directory").map_err(|_| unsafe_storage())?;
    let bytes = format!("{}\n", serde_json::to_string(value).unwrap_or_default());
    if bytes.len() > 65536 {
        return Err("managed_owner_binding_too_large".into());
    }
    owner::create_new_json(file, value, true).map_err(|e| e.to_string())?;
    owner::fsync_dir(&root).map_err(|e| e.to_string())?;
    if std::fs::read(file).map_err(|_| "managed_owner_durable_reread_failed".to_string())? != bytes.as_bytes() {
        return Err("managed_owner_durable_reread_failed".into());
    }
    Ok(())
}

/// 원본 `supervisedChildTerminalSignal`.
fn child_terminal_signal(signal: Option<i32>) -> &'static str {
    match signal {
        None => "EXIT",
        Some(libc::SIGTERM) => "SIGTERM",
        Some(libc::SIGHUP) => "SIGHUP",
        Some(libc::SIGINT) => "SIGINT",
        Some(libc::SIGKILL) => "SIGKILL",
        Some(_) => "UNKNOWN",
    }
}

/// 원본 `runManagedOwnerSupervisor`: 실패는 자식 명령 바이트를 담지 않도록 고정 문구로 바꾼다.
pub fn run(args: &[String]) -> u8 {
    match supervise(args) {
        Ok(code) => code,
        Err(_) => {
            eprintln!("\n[Uncaught Exception] Error: managed_owner_supervisor_failed");
            1
        }
    }
}

/// 원본 `managedOwnerSupervisorChildArgv`: `--internal-managed-owner-supervisor -- <argv…>`에서 argv.
fn child_argv(args: &[String]) -> Result<Vec<String>, String> {
    let command: Vec<String> = if args.first().map(String::as_str) == Some(SUPERVISOR_ARG) && args.get(1).map(String::as_str) == Some("--") { args[2..].to_vec() } else { Vec::new() };
    if is_command(&command) { Ok(command) } else { Err("managed_owner_command_invalid".into()) }
}

/// 원본 `relaySigterm`(Linux): 유효한 운영자 종료 의도가 있으면 그것을 들고, 없으면 의도 없이 자식에게 SIGTERM을 전한다.
fn read_valid_intent(state_dir: &str, session_id: &str, generation: &str) -> Option<Value> {
    let candidate = owner::read_secure_owner_json(&lifecycle_paths(state_dir, session_id, generation).intent_file).ok()?;
    let now = chrono::Utc::now().timestamp_millis();
    let server_key = std::env::var("GJC_TMUX_OWNER_SERVER_KEY").ok();
    let valid = owner_close::is_valid_intent(&candidate, None)
        && candidate["session_id"].as_str() == Some(session_id)
        && candidate["generation"].as_str() == Some(generation)
        && candidate["server_key"].as_str() == server_key.as_deref()
        && candidate["created_at"].as_str().and_then(owner::parse_ms).is_some_and(|t| t <= now)
        && candidate["expires_at"].as_str().and_then(owner::parse_ms).is_some_and(|t| now < t);
    valid.then_some(candidate)
}

fn supervise(args: &[String]) -> Result<u8, String> {
    let command = child_argv(args)?;
    // 원본 모듈 로드 시점의 SIGTERM 포착: 부트스트랩이 끝나기 전에 온 신호도 나중에 자식에게 전한다.
    // SAFETY: 비동기 신호 안전한 원자 저장만 하는 핸들러를 등록한다.
    unsafe { libc::signal(libc::SIGTERM, on_term as *const () as libc::sighandler_t) };
    let state_dir = required_env("GJC_TMUX_OWNER_STATE_DIR")?;
    let session_id = required_env("GJC_COORDINATOR_SESSION_ID")?;
    let generation = required_env("GJC_TMUX_OWNER_GENERATION")?;
    let run_id = required_env(RUN_ID_ENV)?;
    let incarnation = required_env(INCARNATION_ENV)?;
    if ![&session_id, &generation, &run_id, &incarnation].iter().all(|v| safe_component(v)) || !state_dir_accepted(&state_dir) {
        return Err("managed_owner_lifecycle_path_unsafe".into());
    }
    let root = lifecycle_paths(&state_dir, &session_id, &generation).root;
    if !root.starts_with(&format!("{}/", owner::resolve_path(&state_dir))) {
        return Err("managed_owner_lifecycle_path_unsafe".into());
    }
    let supervisor_start = proc_start_time(std::process::id() as i64).ok_or("managed_owner_supervisor_start_time_unavailable")?;
    owner::verify_owner_only(&root, "directory").map_err(|_| "managed_owner_storage_unsafe")?;
    let child_token = uuid::Uuid::new_v4().to_string();
    let redact = std::env::var(REDACT_COMMAND_ENV).as_deref() == Ok("1");
    let created_at = owner::now_iso();
    let mut binding = json!({"schema_version": 3, "generation": generation, "session_id": session_id, "run_id": run_id, "endpoint_incarnation": incarnation, "child_token": child_token});
    if redact {
        binding["binding_kind"] = json!("opaque");
    } else {
        binding["binding_kind"] = json!("recoverable");
        binding["command"] = json!(command);
        binding["command_sha256"] = json!(command_digest(&command));
    }
    binding["supervisor_pid"] = json!(std::process::id());
    binding["supervisor_start_time"] = json!(supervisor_start);
    binding["created_at"] = json!(created_at);
    if !is_binding(&binding) {
        return Err("managed_owner_binding_invalid".into());
    }
    write_durable_exclusive(&format!("{root}/child-{child_token}.binding.json"), &binding)?;
    let mut child = std::process::Command::new(&command[0]).args(&command[1..]).env(CHILD_TOKEN_ENV, &child_token).env_remove(REDACT_COMMAND_ENV).spawn().map_err(|e| e.to_string())?;
    let child_pid = child.id() as i64;
    let child_start = proc_start_time(child_pid).ok_or("managed_owner_child_start_time_unavailable")?;
    let mut relayed: Option<(String, Option<Value>)> = None;
    let status = loop {
        if TERM_PENDING.swap(false, Ordering::SeqCst) && relayed.is_none() {
            let intent = read_valid_intent(&state_dir, &session_id, &generation);
            // SAFETY: 아직 거두지 않은 직계 자식이라 pid가 재사용되지 않는다.
            if unsafe { libc::kill(child_pid as libc::pid_t, libc::SIGTERM) } == 0 {
                relayed = Some((owner::now_iso(), intent));
            }
        }
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) => break status,
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    let signal = status.signal();
    let exit_code = status.code().map(i64::from).unwrap_or_else(|| 128 + i64::from(signal.unwrap_or(0)));
    if let Some((observed_at, Some(intent))) = &relayed {
        // 신호가 자식의 끝을 설명하는 것은 자식이 스스로 끝났거나 SIGTERM 기본 동작으로 끝났을 때뿐이다(그 밖의 치명 신호는 소유자 손실로 남긴다).
        let explains = signal.is_none() || signal == Some(libc::SIGTERM);
        let _ = owner_close::observe_terminal(&Observe {
            session_id: session_id.clone(),
            owner_generation: generation.clone(),
            state_dir: state_dir.clone(),
            socket_key: std::env::var("GJC_TMUX_OWNER_SERVER_KEY").unwrap_or_default(),
            observer: "raw_monitor",
            observed_at: if explains { observed_at.clone() } else { owner::now_iso() },
            signal: if explains { "SIGTERM" } else { child_terminal_signal(signal) },
            exit_code: Some(exit_code),
            exit_kind: "supervisor_child_exit".into(),
            reason: "managed_owner_supervisor_exit".into(),
            operator_dispatch_id: if explains { intent["dispatch_id"].as_str().map(str::to_string) } else { None },
        });
    }
    if signal == Some(libc::SIGABRT) {
        if !redact {
            let receipt = json!({"schema_version": 2, "generation": generation, "session_id": session_id, "run_id": run_id, "endpoint_incarnation": incarnation, "child_token": child_token,
                "command_sha256": command_digest(&command), "supervisor_pid": std::process::id(), "supervisor_start_time": supervisor_start, "child_pid": child_pid, "child_start_time": child_start,
                "signal": "SIGABRT", "signal_number": 6, "exit_code": if status.code().is_some() { json!(exit_code) } else { Value::Null }, "received_at": owner::now_iso()});
            write_durable_exclusive(&format!("{root}/sigabrt-{child_token}.receipt.json"), &receipt)?;
        }
        return Ok(134);
    }
    Ok(exit_code as u8)
}

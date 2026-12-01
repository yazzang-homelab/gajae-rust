//! `gjc session attach`·`force-close`. 원본 `gjc-runtime/tmux-sessions.ts`의 `attachGjcTmuxSession`·`forceCloseGjcTmuxSession`
//! (Linux 커널 신호 경로: `exactManagedOwnerSupervisor`·`signalManagedOwnerTerm`·`waitForExpectedVerdict`·
//! `requireUnchangedOwnerForCompatibilityCleanup`).
//!
//! 원본과 다른 점: macOS 협동 종료(감독자 색인 + `cooperative_intent`)와 Windows psmux는 옮기지 않았다(이 구현은 Linux 전용 tmux).

use super::owner::{self, lifecycle_paths};
use super::owner_close::{self, CloseDeps, CloseRequest, Observe};
use crate::tmux::{self, Status};
use serde_json::{Value, json};
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

const VERDICT_TIMEOUT_MS: i64 = 15_000;
const VERDICT_POLL_MS: u64 = 50;

/// 원본 `statusGjcTmuxSession` + `assertMutationAuthority`: 상속된 `$TMUX` 없이 폴백으로 읽은 세션은 변경하지 않는다.
fn mutation_session(name: &str) -> Result<Status, String> {
    let (sessions, fallback) = tmux::list_gjc_sessions()?;
    match sessions.into_iter().find(|s| s.name == name) {
        Some(s) if fallback => {
            let _ = s;
            Err("gjc_tmux_fallback_authority_unconfirmed".into())
        }
        Some(s) => Ok(s),
        None => tmux::status_session(name),
    }
}

/// 원본 `attachGjcTmuxSession`: 서버를 증명한 뒤 `attach-session`을 터미널 그대로(상속 stdio, `-u` 없음) 실행한다.
pub fn attach(name: &str) -> Result<(), String> {
    let session = mutation_session(name)?;
    let command = tmux::tmux_command();
    tmux::require_safe_server(false)?;
    let status = std::process::Command::new(&command)
        .args(["attach-session", "-t", &tmux::exact_session_target(&session.name)])
        .status()
        .map_err(|e| e.to_string())?;
    if status.code() != Some(0) {
        return Err(format!("gjc_tmux_attach_failed:{name}"));
    }
    Ok(())
}

/// 원본 `readExactSessionPanePids`.
fn pane_pids(target: &str) -> Vec<i64> {
    tmux::run_tmux(&["list-panes", "-s", "-t", &tmux::exact_session_target(target), "-F", "#{pane_pid}"], false)
        .unwrap_or_default()
        .split('\n')
        .filter_map(|v| tmux::parse_number(v.trim()).into())
        .filter(|p: &i64| *p > 0)
        .collect()
}

/// 원본 `Process.fromPid`(pidfd): 시작 시각이 `linux:<시작 시각>`과 같은 프로세스만 붙잡는다.
struct Pinned {
    fd: OwnedFd,
}

fn pin_process(pid: i64, start_time: &str) -> Result<Pinned, String> {
    // SAFETY: pidfd_open은 pid와 플래그만 받는 시스템 호출이다.
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
    if raw < 0 {
        return Err("managed_owner_supervisor_unverifiable".into());
    }
    // SAFETY: 방금 열린 새 파일 서술자의 소유권을 넘긴다.
    let fd = unsafe { OwnedFd::from_raw_fd(raw as i32) };
    // pidfd를 쥔 뒤에 시작 시각을 읽어야 pid 재사용에 속지 않는다.
    if tmux::proc_start_time(pid).as_deref() != Some(start_time) {
        return Err("managed_owner_supervisor_incarnation_mismatch".into());
    }
    Ok(Pinned { fd })
}

impl Pinned {
    /// 원본 `signalRoot(15)`: pidfd로 SIGTERM.
    fn term(&self) -> bool {
        // SAFETY: 열린 pidfd에 신호 번호만 보낸다(siginfo·플래그 없음).
        unsafe { libc::syscall(libc::SYS_pidfd_send_signal, self.fd.as_raw_fd(), libc::SIGTERM, std::ptr::null::<libc::siginfo_t>(), 0) == 0 }
    }
    /// 원본 `waitForExit({timeoutMs})`: pidfd가 읽기 가능해지면(프로세스 종료) true.
    fn wait_exit(&self, timeout_ms: i64) -> bool {
        let mut pfd = libc::pollfd { fd: self.fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: pollfd 하나짜리 배열에 대한 poll이다.
        let r = unsafe { libc::poll(&mut pfd, 1, timeout_ms.max(0) as i32) };
        r > 0
    }
}

/// 한 번 잰 벽시계에 단조 경과 시간을 더하는 시계(원본 `monotonicCloseClock`).
struct Clock {
    anchor: i64,
    started: Instant,
}

impl Clock {
    fn new() -> Clock {
        Clock { anchor: chrono::Utc::now().timestamp_millis(), started: Instant::now() }
    }
    fn now_ms(&self) -> i64 {
        self.anchor + self.started.elapsed().as_millis() as i64
    }
}

/// 원본 `waitForExpectedVerdict`(intentId 없음): 판정 파일과 별칭을 읽어 정확히 맞는 판정이 나올 때까지 기다린다.
fn wait_for_expected_verdict(clock: &Clock, deadline: i64, state_dir: &str, session_id: &str, generation: &str, server_key: &str) -> Option<Value> {
    let paths = lifecycle_paths(state_dir, session_id, generation);
    while clock.now_ms() <= deadline {
        let read = |f: &str| std::fs::read_to_string(f).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
        if let (Some(verdict), Some(alias)) = (read(&paths.verdict_file), read(&paths.verdict_alias_file)) {
            let (Some(v), Some(a)) = (verdict.as_object(), alias.as_object()) else {
                std::thread::sleep(Duration::from_millis(VERDICT_POLL_MS));
                continue;
            };
            let alias_matches = a.len() == v.len() + 1 && a.keys().all(|k| k == "owner_generation" || v.contains_key(k)) && a.get("owner_generation").and_then(Value::as_str) == Some(generation) && v.iter().all(|(k, val)| a.get(k) == Some(val));
            if owner_close::is_valid_verdict(&verdict, None)
                && alias_matches
                && v.get("generation").and_then(Value::as_str) == Some(generation)
                && v.get("session_id").and_then(Value::as_str) == Some(session_id)
                && v.get("server_key").and_then(Value::as_str) == Some(server_key)
                && v.get("signal").and_then(Value::as_str) == Some("SIGTERM")
                && v.get("result").and_then(Value::as_str) == Some("owner_term_then_session_cleanup")
                && v.get("classification").and_then(Value::as_str) == Some("expected_operator_shutdown")
            {
                return Some(verdict);
            }
        }
        std::thread::sleep(Duration::from_millis(VERDICT_POLL_MS));
    }
    None
}

/// 원본 `requireUnchangedOwnerForCompatibilityCleanup`. 정리가 필요하면 `true`, 세션이 이미 없으면 `false`.
#[allow(clippy::too_many_arguments)] // 원본 requireUnchangedOwnerForCompatibilityCleanup의 인자 흐름 그대로.
fn require_unchanged_owner(name: &str, native: &str, identity_pid: i64, identity_start: &str, session_id: &str, state_file: &str, generation: &str, server_key: &str, initial: &(i64, String)) -> Result<bool, String> {
    let changed = || format!("gjc_tmux_owner_changed:{name}");
    let gone = || -> Result<bool, String> { if tmux::read_native_session_id(name, false).is_some() { Err(changed()) } else { Ok(false) } };
    let Some(current_native) = tmux::read_native_session_id(native, false) else { return gone() };
    let result = (|| -> Result<(), ()> {
        let current = tmux::require_safe_server(false).map_err(|_| ())?;
        let panes = pane_pids(native);
        let pane_start = tmux::proc_start_time(identity_pid);
        let bad = current.pid != initial.0
            || current.start_time != initial.1
            || current_native != native
            || tmux::read_profile(native, false) != tmux::PROFILE_VALUE
            || panes.len() > 1
            || (panes.len() == 1 && panes[0] != identity_pid)
            || pane_start.as_deref().is_some_and(|s| s != identity_start)
            || tmux::read_exact_option(native, tmux::SESSION_ID_OPTION, false).as_deref() != Some(session_id)
            || tmux::read_exact_option(native, tmux::SESSION_STATE_FILE_OPTION, false).as_deref() != Some(state_file)
            || tmux::read_exact_option(native, tmux::OWNER_GENERATION_OPTION, false).as_deref() != Some(generation)
            || tmux::read_exact_option(native, tmux::OWNER_SERVER_KEY_OPTION, false).as_deref() != Some(server_key);
        if bad { Err(()) } else { Ok(()) }
    })();
    match result {
        Ok(()) => Ok(true),
        Err(()) => {
            if tmux::read_native_session_id(native, false).is_none() {
                return gone();
            }
            Err(changed())
        }
    }
}

/// 원본 `forceCloseGjcTmuxSession`.
pub fn force_close(name: &str, expected_session_id: Option<&str>, expected_state_file: Option<&str>) -> Result<Status, String> {
    let session = mutation_session(name)?;
    if tmux::read_profile(&session.name, false) != tmux::PROFILE_VALUE {
        return Err(format!("gjc_tmux_session_not_managed:{name}"));
    }
    let panes = pane_pids(&session.name);
    if panes.len() != 1 {
        return Err(format!("gjc_tmux_owner_unverifiable:{name}"));
    }
    let opt = |o: &str| tmux::read_exact_option(&session.name, o, false);
    let (actual_session_id, actual_state_file, actual_generation, actual_server_key) = (opt(tmux::SESSION_ID_OPTION), opt(tmux::SESSION_STATE_FILE_OPTION), opt(tmux::OWNER_GENERATION_OPTION), opt(tmux::OWNER_SERVER_KEY_OPTION));
    if expected_session_id.is_some() && actual_session_id.as_deref() != expected_session_id {
        return Err(format!("gjc_tmux_session_id_mismatch:{name}"));
    }
    if expected_state_file.is_some() && actual_state_file.as_deref() != expected_state_file {
        return Err(format!("gjc_tmux_session_state_file_mismatch:{name}"));
    }
    let (Some(session_id), Some(state_file), Some(generation), Some(server_key)) = (actual_session_id, actual_state_file, actual_generation, actual_server_key) else {
        return Err(format!("gjc_tmux_owner_unverifiable:{name}"));
    };
    let native = tmux::read_native_session_id(&session.name, false).ok_or_else(|| format!("gjc_tmux_owner_unverifiable:{name}"))?;

    // 원본 `resolveExactOwner`.
    let unverifiable = || format!("gjc_tmux_owner_unverifiable:{name}");
    let again = tmux::status_session(&session.name)?;
    let id_session = tmux::read_exact_option(&again.name, tmux::SESSION_ID_OPTION, false);
    let id_state_file = tmux::read_exact_option(&again.name, tmux::SESSION_STATE_FILE_OPTION, false);
    let id_owner_generation = tmux::read_exact_option(&again.name, tmux::OWNER_GENERATION_OPTION, false);
    let id_server_key = tmux::read_exact_option(&again.name, tmux::OWNER_SERVER_KEY_OPTION, false);
    let (Some(id_session), Some(id_state_file)) = (id_session, id_state_file) else { return Err(unverifiable()) };
    let state_dir = std::path::Path::new(&id_state_file).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| ".".into());
    let current_generation = owner::read_json(&lifecycle_paths(&state_dir, &id_session, "").generation_file).and_then(|v| v.get("generation").and_then(Value::as_str).map(str::to_string));
    let pid = panes[0];
    let start_time = tmux::proc_start_time(pid);
    let (Some(cur_gen), Some(owner_gen), Some(id_server_key), Some(start_time)) = (current_generation, id_owner_generation, id_server_key, start_time) else { return Err(unverifiable()) };
    if owner_gen != cur_gen {
        return Err(unverifiable());
    }
    if pid != panes[0] {
        return Err(format!("gjc_tmux_owner_identity_mismatch:{name}"));
    }
    if id_session != session_id || state_dir != std::path::Path::new(&state_file).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default() {
        return Err(format!("gjc_tmux_owner_identity_mismatch:{name}"));
    }
    if cur_gen != generation {
        return Err(format!("gjc_tmux_owner_generation_mismatch:{name}"));
    }
    if id_server_key != server_key {
        return Err(format!("gjc_tmux_owner_server_key_mismatch:{name}"));
    }
    let initial = tmux::require_safe_server(false)?;
    if tmux::proc_start_time(pid).as_deref() != Some(&start_time) {
        return Err("owner_pid_identity_mismatch".into());
    }
    let clock = Clock::new();
    let dispatch_id = uuid::Uuid::new_v4().to_string();
    let verdict_deadline = clock.now_ms() + VERDICT_TIMEOUT_MS;
    let request = CloseRequest {
        state_dir: state_dir.clone(),
        session_id: session_id.clone(),
        generation: cur_gen.clone(),
        server_key: server_key.clone(),
        pid,
        start_time: start_time.clone(),
        dispatch_id: dispatch_id.clone(),
        created_at: owner::iso_from_ms(clock.now_ms()),
        expires_at: owner::iso_from_ms(verdict_deadline),
    };
    // 신호를 보낸 정확한 프로세스의 종료를 기다려 그 종료를 직접 판정으로 남긴다(원본 `operatorVerdict`).
    let pinned: std::cell::RefCell<Option<Pinned>> = std::cell::RefCell::new(None);
    let read_start = |p: i64| tmux::proc_start_time(p);
    let mut send = |p: i64| -> Result<(), String> {
        if tmux::proc_start_time(p).as_deref() != Some(&start_time) {
            return Err("owner_pid_identity_mismatch".into());
        }
        let handle = pin_process(p, &start_time)?;
        if !handle.term() {
            return Err("managed_owner_supervisor_signal_failed".into());
        }
        *pinned.borrow_mut() = Some(handle);
        Ok(())
    };
    let mut wait = |_intent: &Value| -> Option<Value> {
        let exited = pinned.borrow().as_ref().is_some_and(|h| h.wait_exit(VERDICT_TIMEOUT_MS - 500));
        if exited {
            let observed = owner_close::observe_terminal(&Observe {
                session_id: session_id.clone(),
                owner_generation: cur_gen.clone(),
                state_dir: state_dir.clone(),
                socket_key: server_key.clone(),
                observer: "raw_monitor",
                observed_at: owner::iso_from_ms(clock.now_ms()),
                signal: "SIGTERM",
                exit_code: None,
                exit_kind: "exact_owner_exit_observed".into(),
                reason: "operator_observed_owner_exit".into(),
                operator_dispatch_id: Some(dispatch_id.clone()),
            });
            if clock.now_ms() <= verdict_deadline
                && let Ok(v) = observed {
                    return Some(v);
                }
        }
        // 사이드카와 원시 감시는 첫 유효 판정을 두고 경쟁한다: 같은 검증된 영속 증거에서만 회복한다.
        wait_for_expected_verdict(&clock, verdict_deadline, &state_dir, &session_id, &cur_gen, &server_key)
    };
    let mut cleanup = || -> Result<(), String> {
        if !require_unchanged_owner(&session.name, &native, pid, &start_time, &session_id, &state_file, &cur_gen, &server_key, &(initial.pid, initial.start_time.clone()))? {
            return Ok(());
        }
        tmux::run_guarded(&native, &session.name, initial.pid, false, &format!("kill-session -t '{native}'"), Some(&cur_gen))
    };
    owner_close::close_exact_owner(&request, CloseDeps { read_start_time: &read_start, send_sigterm: &mut send, wait_verdict: &mut wait, cleanup_session: &mut cleanup })?;
    let _ = json!(null);
    Ok(session)
}

//! 내장 셸 프로세스 사슬의 감시자(guardian)와 감독자(supervisor). 원본 `exec/bash-shell-guardian.ts`·`bash-shell-supervisor.ts`의 Linux 경로.
//! 실행기(runtime)는 `shell_worker::runtime_main`이다. 프로토콜과 사슬의 까닭은 `shell_worker`의 머리말을 본다.

use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pi_shell::process::{Process, ProcessObservation};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{ChildStdin, Command};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::Mutex as AsyncMutex;

use crate::shell_worker::{
    MAX_PENDING_LEDGER_ATTEMPTS, MAX_RECORD_BYTES, RUNTIME_ARG, ReleasedProcess, Request, Response, ResultWire,
    SPARED_SDK_BROKER_LOOKUP_TIMEOUT_MS, SUPERVISOR_ARG, enable_child_subreaper, find_spared_sdk_broker_pids, hex,
    install_noop_fatal_handlers, process_subtree, random_hex, read_published_sdk_broker, reap_adopted_zombies,
    reap_subreaper_children, select_released_pids, session_id_of, sign_ledger, signal_from_exit_code, signal_name_of,
    signal_number, signal_owned_process_alone, worker_exe,
};

/// 소유 장부 한 줄(원본 `OwnershipRecord`).
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LedgerRecord {
    pid: i32,
    incarnation: String,
    #[serde(default)]
    darwin_unique_id: Option<String>,
    signature: String,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write_stdout_line(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(line.as_bytes());
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

fn kill_group(pid: u32, sig: i32) {
    if let Ok(pid) = i32::try_from(pid)
        && pid > 0
    {
        // SAFETY: kill(2)는 정수 인자만 받는다. 음수 pid는 그 프로세스 그룹이며, 리더는 우리가 띄운 자식이다.
        unsafe {
            libc::kill(-pid, sig);
        }
    }
}

// ─── 감독자 ───

#[derive(Default)]
struct SupervisorState {
    token: Option<String>,
    pending_runs: Vec<u64>,
    ledger_path: Option<String>,
    released_processes: Vec<ReleasedProcess>,
}

pub async fn supervisor_main() -> u8 {
    enable_child_subreaper();
    install_noop_fatal_handlers();
    let Ok(exe) = worker_exe() else { return 1 };
    let mut command = Command::new(exe);
    command.arg(RUNTIME_ARG).env("GJC_ISOLATED_SHELL_RUNTIME", "1").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
    let Ok(mut runtime) = command.spawn() else { return 1 };
    let runtime_pid = runtime.id().and_then(|p| i32::try_from(p).ok());
    let (Some(runtime_stdin), Some(runtime_stdout)) = (runtime.stdin.take(), runtime.stdout.take()) else { return 1 };
    let runtime_stdin = Arc::new(AsyncMutex::new(runtime_stdin));
    let state = Arc::new(Mutex::new(SupervisorState::default()));
    let terminating = Arc::new(std::sync::atomic::AtomicBool::new(false));

    // 부분 재수확자로서 받은 고아의 좀비는 자식 상태 변화(SIGCHLD)에 맞춰 거둔다(원본 `startLinuxAdoptedZombieReaper`).
    if let Ok(mut sigchld) = signal(SignalKind::child()) {
        tokio::spawn(async move {
            while sigchld.recv().await.is_some() {
                reap_adopted_zombies(runtime_pid);
            }
        });
    }

    // 표준 입력 → 실행기
    let stdin_task = {
        let (state, runtime_stdin, terminating) = (state.clone(), runtime_stdin.clone(), terminating.clone());
        tokio::spawn(async move {
            let mut lines = BufReader::new(tokio::io::stdin()).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let request: Request = match serde_json::from_str(&line) {
                    Ok(r) => r,
                    Err(_) => continue,
                };
                let request_token = match &request {
                    Request::Init { token, .. }
                    | Request::Run { token, .. }
                    | Request::Abort { token, .. }
                    | Request::Close { token, .. }
                    | Request::Release { token, .. } => token.clone(),
                };
                {
                    let mut st = lock(&state);
                    if st.token.is_none() {
                        st.token = Some(request_token.clone());
                    }
                    if st.token.as_deref() != Some(request_token.as_str()) {
                        continue;
                    }
                    if let Request::Release { processes, .. } = &request {
                        // 감시자가 고정한 해제 목록만 보관하고 실행기에는 보내지 않는다(#8102).
                        st.released_processes = processes.clone().unwrap_or_default();
                        continue;
                    }
                    if let Request::Run { id, .. } = &request {
                        st.pending_runs.push(*id);
                    }
                }
                if let Request::Init { ownership_ledger: Some(ledger), .. } = &request
                    && let Some(pid) = runtime_pid
                {
                    lock(&state).ledger_path = Some(ledger.path.clone());
                    let Some(incarnation) = Process::from_pid(pid).map(|p| p.incarnation()) else {
                        terminating.store(true, std::sync::atomic::Ordering::SeqCst);
                        kill_runtime_pid(runtime_pid);
                        return;
                    };
                    let signature = hex(&sign_ledger(&ledger.token, &format!("{pid}:{incarnation}:")));
                    let record = LedgerRecord { pid, incarnation, darwin_unique_id: None, signature };
                    let appended = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .mode(0o600)
                        .open(&ledger.path)
                        .and_then(|mut f| writeln!(f, "{}", serde_json::to_string(&record).unwrap_or_default()));
                    if appended.is_err() {
                        kill_runtime_pid(runtime_pid);
                        return;
                    }
                }
                let mut stdin = runtime_stdin.lock().await;
                if stdin.write_all(format!("{line}\n").as_bytes()).await.is_err() {
                    break;
                }
                let _ = stdin.flush().await;
            }
            // 표준 입력이 닫혔다: 실행기를 끝낸다(원본 `input.once("close", terminateRuntime)`).
            terminating.store(true, std::sync::atomic::Ordering::SeqCst);
            kill_runtime_pid(runtime_pid);
        })
    };

    // 실행기 표준 출력 → 표준 출력
    let stdout_task = {
        let state = state.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(runtime_stdout);
            let mut buffered = 0usize;
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buffered += n,
                }
                if buffered > MAX_RECORD_BYTES {
                    let token = lock(&state).token.clone();
                    if let Some(token) = token {
                        write_stdout_line(&serde_json::to_string(&Response::Error { token, id: None, message: "Shell worker protocol record exceeded the byte limit.".into() }).unwrap_or_default());
                    }
                    kill_runtime_pid(runtime_pid);
                    break;
                }
                let line = line.trim_end_matches('\n').to_string();
                buffered = buffered.saturating_sub(line.len() + 1);
                let token = lock(&state).token.clone();
                let Ok(response) = serde_json::from_str::<Response>(&line) else { continue };
                let response_token = match &response {
                    Response::Ready { token, .. } | Response::Chunk { token, .. } | Response::Result { token, .. } | Response::Void { token, .. } | Response::Retiring { token, .. } | Response::Error { token, .. } => token.clone(),
                };
                if token.as_deref() != Some(response_token.as_str()) {
                    continue;
                }
                match &response {
                    Response::Result { id, .. } | Response::Error { id: Some(id), .. } => {
                        let mut st = lock(&state);
                        if let Some(index) = st.pending_runs.iter().position(|p| p == id) {
                            st.pending_runs.remove(index);
                        }
                    }
                    _ => {}
                }
                let forwarded = match response {
                    Response::Ready { token, .. } => Response::Ready { token, supervisor_pid: Some(std::process::id()) },
                    other => other,
                };
                let forwarded_line = serde_json::to_string(&forwarded).unwrap_or_default();
                if matches!(forwarded, Response::Ready { .. })
                    && let Some(path) = lock(&state).ledger_path.take()
                {
                    // 장부는 실행기가 준비된 뒤 지운다(감시자는 이미 파일을 열고 있다).
                    if std::fs::remove_file(&path).is_err() && std::path::Path::new(&path).exists() {
                        kill_runtime_pid(runtime_pid);
                        break;
                    }
                }
                write_stdout_line(&forwarded_line);
            }
        })
    };

    let status = runtime.wait().await;
    let _ = tokio::time::timeout(Duration::from_millis(500), stdout_task).await;
    stdin_task.abort();
    let (code, signal) = match &status {
        Ok(s) => (s.code(), s.signal()),
        Err(_) => (None, None),
    };
    let result_signal = signal.and_then(signal_name_of).or_else(|| signal_from_exit_code(code));
    let released = lock(&state).released_processes.clone();
    if code == Some(0) && result_signal.is_none() {
        reap_subreaper_children(&released).await;
        return 0;
    }
    let (token, active) = {
        let st = lock(&state);
        (st.token.clone(), st.pending_runs.first().copied())
    };
    let Some(token) = token else { return 1 };
    if let (Some(name), Some(id)) = (result_signal, active) {
        let exit_code = signal_number(name).map(|n| 128 + n);
        let response = Response::Result { token: token.clone(), id, result: ResultWire { exit_code, cancelled: false, timed_out: false, minimized: None, signal: Some(name.to_string()) } };
        write_stdout_line(&serde_json::to_string(&response).unwrap_or_default());
    }
    let what = result_signal.map_or_else(|| format!("code {}", code.map_or("unknown".to_string(), |c| c.to_string())), str::to_string);
    write_stdout_line(&serde_json::to_string(&Response::Retiring { token, message: format!("Shell runtime exited with {what}.") }).unwrap_or_default());
    reap_subreaper_children(&released).await;
    1
}

fn kill_runtime_pid(pid: Option<i32>) {
    if let Some(pid) = pid {
        // SAFETY: 우리가 띄운 실행기에 SIGKILL을 보낸다.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

// ─── 감시자 ───

/// 원본 `retainOwnedProcess`.
fn retain_owned(owned: &mut HashMap<String, Process>, process: Process) {
    if process.pid() == std::process::id() as i32 {
        return;
    }
    owned.insert(format!("{}:{}", process.pid(), process.incarnation()), process);
}

struct Ledger {
    file: Option<std::fs::File>,
    token: String,
    buffer: String,
    offset: u64,
    pending_lines: Vec<String>,
    attempts: HashMap<String, u32>,
}

impl Ledger {
    /// 장부의 새 줄을 읽어 인증하고 소유 프로세스에 보탠다. 추적이 깨졌으면 `false`(원본 `scanOwnership`).
    fn scan(&mut self, owned: &mut HashMap<String, Process>) -> bool {
        use std::io::{Read as _, Seek as _, SeekFrom};
        let Some(file) = self.file.as_mut() else { return false };
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return false;
        }
        let mut fresh = String::new();
        let Ok(n) = file.read_to_string(&mut fresh) else { return false };
        self.offset += n as u64;
        self.buffer.push_str(&fresh);
        let mut parts: Vec<String> = self.buffer.split('\n').map(str::to_string).collect();
        self.buffer = parts.pop().unwrap_or_default();
        let mut lines = std::mem::take(&mut self.pending_lines);
        lines.extend(parts);
        for line in lines {
            if line.is_empty() {
                continue;
            }
            match self.authenticate(&line) {
                Auth::Pending => {
                    let attempts = self.attempts.get(&line).copied().unwrap_or(0) + 1;
                    if attempts > MAX_PENDING_LEDGER_ATTEMPTS {
                        return false;
                    }
                    self.attempts.insert(line.clone(), attempts);
                    self.pending_lines.push(line);
                }
                Auth::Owned(process) => {
                    self.attempts.remove(&line);
                    retain_owned(owned, process);
                }
                Auth::Settled => {
                    self.attempts.remove(&line);
                }
            }
        }
        true
    }

    fn authenticate(&self, line: &str) -> Auth {
        self.authenticate_with(line, Process::from_pid, Process::observe)
    }

    fn authenticate_with(
        &self,
        line: &str,
        from_pid: impl Fn(i32) -> Option<Process>,
        observe: impl Fn(i32) -> ProcessObservation,
    ) -> Auth {
        let Ok(record) = serde_json::from_str::<LedgerRecord>(line) else { return Auth::Settled };
        if record.pid <= 0 {
            return Auth::Settled;
        }
        let uid = record.darwin_unique_id.clone().unwrap_or_default();
        let expected = sign_ledger(&self.token, &format!("{}:{}:{uid}", record.pid, record.incarnation));
        let received: Option<Vec<u8>> = (record.signature.len() % 2 == 0)
            .then(|| (0..record.signature.len()).step_by(2).filter_map(|i| u8::from_str_radix(record.signature.get(i..i + 2)?, 16).ok()).collect());
        let ok = received.is_some_and(|r| r.len() == expected.len() && r.iter().zip(&expected).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0);
        if !ok {
            return Auth::Settled;
        }
        match from_pid(record.pid) {
            Some(process) if process.incarnation() == record.incarnation => Auth::Owned(process),
            // from_pid는 죽음과 권한 거부/조회 불가를 구분하지 못한다(#7998).
            // 확인된 부재나 다른 incarnation만 끝내고, 조회 불가나 같은 incarnation이 살아 있으면 보류한다.
            None => match observe(record.pid) {
                ProcessObservation::Unknown { .. } => Auth::Pending,
                ProcessObservation::Present { incarnation } if incarnation == record.incarnation => Auth::Pending,
                _ => Auth::Settled,
            },
            _ => Auth::Settled,
        }
    }
}

enum Auth {
    Owned(Process),
    Pending,
    Settled,
}

pub async fn guardian_main() -> u8 {
    if !enable_child_subreaper() {
        return 1;
    }
    let ledger_path = std::env::temp_dir().join(format!("gjc-shell-ownership-{}.jsonl", random_hex(16)));
    let token = random_hex(16);
    let Ok(ledger_file) = std::fs::OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(&ledger_path) else {
        return 1;
    };
    let ledger = Arc::new(Mutex::new(Ledger { file: Some(ledger_file), token: token.clone(), buffer: String::new(), offset: 0, pending_lines: Vec::new(), attempts: HashMap::new() }));
    let owned: Arc<Mutex<HashMap<String, Process>>> = Arc::default();
    let released_processes: Arc<Mutex<HashMap<String, ReleasedProcess>>> = Arc::default();

    let Ok(exe) = worker_exe() else { return 1 };
    let mut command = Command::new(exe);
    command.arg(SUPERVISOR_ARG).stdin(Stdio::piped()).stdout(Stdio::inherit()).stderr(Stdio::inherit());
    // 원본 `detached: true`: 감독자는 새 세션·프로세스 그룹의 리더다.
    // SAFETY: fork 뒤 exec 전에 `setsid`만 부른다(비동기 신호에 안전하다).
    unsafe {
        command.as_std_mut().pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let Ok(mut supervisor) = command.spawn() else { return 1 };
    let supervisor_pid = supervisor.id();
    let Some(supervisor_stdin) = supervisor.stdin.take() else { return 1 };
    let supervisor_stdin: Arc<AsyncMutex<Option<ChildStdin>>> = Arc::new(AsyncMutex::new(Some(supervisor_stdin)));
    let cleaning = Arc::new(AsyncMutex::new(false));
    let supervisor_exited = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let retain_guardian_descendants = |owned: &Arc<Mutex<HashMap<String, Process>>>| {
        if let Some(me) = Process::from_pid(std::process::id() as i32) {
            let mut owned = lock(owned);
            for process in process_subtree(me) {
                retain_owned(&mut owned, process);
            }
        }
    };

    // 표준 입력 → 감독자(init에 장부 경로·키를 얹고, release는 소유 프로세스를 고정해 감독자로 넘긴다)
    {
        let supervisor_stdin = supervisor_stdin.clone();
        let (ledger, owned, released_processes, cleaning) = (ledger.clone(), owned.clone(), released_processes.clone(), cleaning.clone());
        let (path, token) = (ledger_path.to_string_lossy().into_owned(), token.clone());
        tokio::spawn(async move {
            let mut protocol_token: Option<String> = None;
            let mut lines = BufReader::new(tokio::io::stdin()).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let forwarded = match serde_json::from_str::<Request>(&line) {
                    Ok(Request::Init { token: request_token, options, .. }) => {
                        if protocol_token.is_none() {
                            protocol_token = Some(request_token.clone());
                        }
                        serde_json::to_string(&Request::Init {
                            token: request_token,
                            options,
                            ownership_ledger: Some(crate::shell_worker::LedgerWire { path: path.clone(), token: token.clone() }),
                        })
                        .unwrap_or(line)
                    }
                    Ok(Request::Release { token: request_token, .. }) => {
                        if protocol_token.as_deref() != Some(request_token.as_str()) {
                            continue;
                        }
                        let already_cleaning = cleaning.try_lock().map_or(true, |g| *g);
                        if !already_cleaning {
                            retain_guardian_descendants(&owned);
                            let scan_ok = lock(&ledger).scan(&mut lock(&owned));
                            if !scan_ok {
                                if let Some(pid) = supervisor_pid {
                                    kill_group(pid, libc::SIGKILL);
                                    if let Ok(pid) = i32::try_from(pid) {
                                        // SAFETY: 우리가 띄운 감독자에 SIGKILL.
                                        unsafe {
                                            libc::kill(pid, libc::SIGKILL);
                                        }
                                    }
                                }
                                break;
                            }
                            let sup_i32 = supervisor_pid.and_then(|p| i32::try_from(p).ok());
                            let mut rel = lock(&released_processes);
                            rel.retain(|_, rp| Process::from_pid(rp.pid).is_some_and(|p| p.incarnation() == rp.incarnation));
                            for (key, proc_ref) in lock(&owned).iter() {
                                if Some(proc_ref.pid()) == sup_i32 {
                                    continue;
                                }
                                if Process::from_pid(proc_ref.pid()).is_some_and(|p| p.incarnation() == proc_ref.incarnation()) {
                                    rel.insert(key.clone(), ReleasedProcess { pid: proc_ref.pid(), incarnation: proc_ref.incarnation() });
                                }
                            }
                        }
                        let snapshot: Vec<ReleasedProcess> = lock(&released_processes).values().cloned().collect();
                        serde_json::to_string(&Request::Release { token: request_token, processes: Some(snapshot) }).unwrap_or(line)
                    }
                    _ => line,
                };
                let mut guard = supervisor_stdin.lock().await;
                let Some(stdin) = guard.as_mut() else { break };
                if stdin.write_all(format!("{forwarded}\n").as_bytes()).await.is_err() {
                    break;
                }
                let _ = stdin.flush().await;
            }
            *supervisor_stdin.lock().await = None;
        });
    }

    let cleanup = {
        let (ledger, owned, released_processes, cleaning, supervisor_exited) =
            (ledger.clone(), owned.clone(), released_processes.clone(), cleaning.clone(), supervisor_exited.clone());
        let ledger_path = ledger_path.clone();
        move || {
            let (ledger, owned, released_processes, cleaning, supervisor_exited, ledger_path) =
                (ledger.clone(), owned.clone(), released_processes.clone(), cleaning.clone(), supervisor_exited.clone(), ledger_path.clone());
            async move {
                // 같은 정리는 한 번만(두 번째 호출은 첫 정리가 끝나길 기다린다).
                let mut done = cleaning.lock().await;
                if *done {
                    return;
                }
                let mut tracking_ok = lock(&ledger).scan(&mut lock(&owned));
                if !supervisor_exited.load(std::sync::atomic::Ordering::SeqCst)
                    && let Some(pid) = supervisor_pid
                {
                    // 감독자가 아직 그룹 리더로 살아 있으므로 그룹 전체를 죽인다.
                    kill_group(pid, libc::SIGKILL);
                    if let Ok(pid) = i32::try_from(pid) {
                        // SAFETY: 우리가 띄운 감독자에 SIGKILL.
                        unsafe {
                            libc::kill(pid, libc::SIGKILL);
                        }
                    }
                }
                let sup_i32 = supervisor_pid.and_then(|p| i32::try_from(p).ok());
                for wave in 0..3 {
                    tokio::time::sleep(Duration::from_millis(if wave == 0 { 5 } else { 25 })).await;
                    retain_guardian_descendants(&owned);
                    tracking_ok = lock(&ledger).scan(&mut lock(&owned)) && tracking_ok;
                    let owned_snapshot: Vec<Process> = lock(&owned).values().cloned().collect();
                    let mut spared: HashSet<i32> = if let Some(shell_sid) = sup_i32 {
                        let rel_vec: Vec<ReleasedProcess> = lock(&released_processes).values().cloned().collect();
                        if rel_vec.is_empty() {
                            HashSet::new()
                        } else {
                            let cands: Vec<ReleasedProcess> =
                                owned_snapshot.iter().map(|p| ReleasedProcess { pid: p.pid(), incarnation: p.incarnation() }).collect();
                            select_released_pids(
                                &cands,
                                &rel_vec,
                                shell_sid,
                                session_id_of,
                                |pid| Process::from_pid(pid).map(|p| p.incarnation()),
                            )
                        }
                    } else {
                        HashSet::new()
                    };
                    // 원본 #7998: 게시된 공유 SDK 브로커와 그 자손은 제한 시간(1s) 안에 확인될 때만 살려 둔다.
                    let owned_args: Vec<(i32, String, Vec<String>)> =
                        owned_snapshot.iter().map(|p| (p.pid(), p.incarnation(), p.args())).collect();
                    let broker_lookup = tokio::task::spawn_blocking(move || {
                        find_spared_sdk_broker_pids(
                            &owned_args,
                            read_published_sdk_broker,
                            |pid| {
                                Process::from_pid(pid).map(|root| {
                                    process_subtree(root).into_iter().map(|p| p.pid()).collect::<HashSet<i32>>()
                                })
                            },
                            |pid| Process::from_pid(pid).map(|p| p.incarnation()),
                        )
                    });
                    if let Ok(Ok(brokers)) =
                        tokio::time::timeout(Duration::from_millis(SPARED_SDK_BROKER_LOOKUP_TIMEOUT_MS), broker_lookup).await
                    {
                        spared.extend(brokers);
                    }
                    for process in &owned_snapshot {
                        if spared.contains(&process.pid()) {
                            continue;
                        }
                        if spared.is_empty() {
                            process.kill_tree(Some(9));
                        } else {
                            signal_owned_process_alone(process);
                        }
                    }
                }
                let _ = std::fs::remove_file(&ledger_path);
                let _ = tracking_ok;
                *done = true;
            }
        }
    };

    // SIGTERM·SIGINT·SIGHUP이 오면 정리하고 끝낸다.
    for kind in [SignalKind::terminate(), SignalKind::interrupt(), SignalKind::hangup()] {
        if let Ok(mut s) = signal(kind) {
            let cleanup = cleanup.clone();
            tokio::spawn(async move {
                if s.recv().await.is_some() {
                    cleanup().await;
                    std::process::exit(1);
                }
            });
        }
    }

    let status = supervisor.wait().await;
    supervisor_exited.store(true, std::sync::atomic::Ordering::SeqCst);
    cleanup().await;
    match status {
        Ok(s) => {
            if let Some(sig) = s.signal() {
                // 감독자를 죽인 신호를 그대로 돌려준다(원본 `process.kill(process.pid, outcome.signal)`).
                // SAFETY: 기본 처리로 되돌린 뒤 자신에게 같은 신호를 보낸다.
                unsafe {
                    libc::signal(sig, libc::SIG_DFL);
                    libc::kill(std::process::id() as i32, sig);
                }
                1
            } else {
                u8::try_from(s.code().unwrap_or(1)).unwrap_or(1)
            }
        }
        Err(_) => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ledger_line(token: &str, pid: i32, incarnation: &str) -> String {
        let signature = hex(&sign_ledger(token, &format!("{pid}:{incarnation}:")));
        serde_json::to_string(&LedgerRecord { pid, incarnation: incarnation.into(), darwin_unique_id: None, signature }).unwrap()
    }

    #[test]
    fn ownership_auth_keeps_live_same_incarnation_pending_when_from_pid_denies() {
        let ledger = Ledger {
            file: None,
            token: "tok".into(),
            buffer: String::new(),
            offset: 0,
            pending_lines: Vec::new(),
            attempts: HashMap::new(),
        };
        let line = ledger_line("tok", 4242, "linux:100");
        // from_pid가 권한 거부 등으로 None이어도 observe가 같은 incarnation Present면 Pending 유지(#7998).
        assert!(matches!(
            ledger.authenticate_with(&line, |_| None, |_| ProcessObservation::Present { incarnation: "linux:100".into() }),
            Auth::Pending
        ));
        // 다른 incarnation이면 재사용된 PID이므로 Settled.
        assert!(matches!(
            ledger.authenticate_with(&line, |_| None, |_| ProcessObservation::Present { incarnation: "linux:200".into() }),
            Auth::Settled
        ));
        // 확인된 부재(Absent)면 Settled.
        assert!(matches!(ledger.authenticate_with(&line, |_| None, |_| ProcessObservation::Absent), Auth::Settled));
        // Unknown이면 Pending.
        assert!(matches!(
            ledger.authenticate_with(&line, |_| None, |_| ProcessObservation::Unknown { reason_code: "permission_denied".into() }),
            Auth::Pending
        ));
        // 서명이 틀리면 Settled.
        let bad_sig = ledger_line("wrong", 4242, "linux:100");
        assert!(matches!(
            ledger.authenticate_with(&bad_sig, |_| None, |_| ProcessObservation::Present { incarnation: "linux:100".into() }),
            Auth::Settled
        ));
    }
}

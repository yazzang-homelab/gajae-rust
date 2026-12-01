//! 내장 셸 프로세스 사슬의 감시자(guardian)와 감독자(supervisor). 원본 `exec/bash-shell-guardian.ts`·`bash-shell-supervisor.ts`의 Linux 경로.
//! 실행기(runtime)는 `shell_worker::runtime_main`이다. 프로토콜과 사슬의 까닭은 `shell_worker`의 머리말을 본다.

use std::collections::HashMap;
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
    MAX_PENDING_LEDGER_ATTEMPTS, MAX_RECORD_BYTES, Request, Response, ResultWire, RUNTIME_ARG, SUPERVISOR_ARG, enable_child_subreaper, install_noop_fatal_handlers,
    random_hex, reap_adopted_zombies, reap_subreaper_children, sign_ledger, signal_from_exit_code, signal_name_of, signal_number, worker_exe, hex,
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
                    Request::Init { token, .. } | Request::Run { token, .. } | Request::Abort { token, .. } | Request::Close { token, .. } => token.clone(),
                };
                {
                    let mut st = lock(&state);
                    if st.token.is_none() {
                        st.token = Some(request_token.clone());
                    }
                    if st.token.as_deref() != Some(request_token.as_str()) {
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
    if code == Some(0) && result_signal.is_none() {
        reap_subreaper_children().await;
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
    reap_subreaper_children().await;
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
    path: std::path::PathBuf,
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
        let Ok(mut file) = std::fs::File::open(&self.path) else { return false };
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
        match Process::from_pid(record.pid) {
            Some(process) if process.incarnation() == record.incarnation => Auth::Owned(process),
            // from_pid는 죽음과 조회 불가를 구분하지 못한다. 확인된 부재나 다른 incarnation만 기록을 끝낸다.
            None if matches!(Process::observe(record.pid), ProcessObservation::Unknown { .. }) => Auth::Pending,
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
    if std::fs::OpenOptions::new().create_new(true).append(true).mode(0o600).open(&ledger_path).is_err() {
        return 1;
    }
    let ledger = Arc::new(Mutex::new(Ledger { path: ledger_path.clone(), token: token.clone(), buffer: String::new(), offset: 0, pending_lines: Vec::new(), attempts: HashMap::new() }));
    let owned: Arc<Mutex<HashMap<String, Process>>> = Arc::default();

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

    // 표준 입력 → 감독자(init에 장부 경로와 서명 키를 얹는다)
    {
        let supervisor_stdin = supervisor_stdin.clone();
        let (path, token) = (ledger_path.to_string_lossy().into_owned(), token.clone());
        tokio::spawn(async move {
            let mut lines = BufReader::new(tokio::io::stdin()).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let forwarded = match serde_json::from_str::<Request>(&line) {
                    Ok(Request::Init { token: request_token, options, .. }) => {
                        serde_json::to_string(&Request::Init { token: request_token, options, ownership_ledger: Some(crate::shell_worker::LedgerWire { path: path.clone(), token: token.clone() }) }).unwrap_or(line)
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

    let cleaning = Arc::new(AsyncMutex::new(false));
    let cleanup = {
        let (ledger, owned, cleaning) = (ledger.clone(), owned.clone(), cleaning.clone());
        let ledger_path = ledger_path.clone();
        move || {
            let (ledger, owned, cleaning, ledger_path) = (ledger.clone(), owned.clone(), cleaning.clone(), ledger_path.clone());
            async move {
                // 같은 정리는 한 번만(두 번째 호출은 첫 정리가 끝나길 기다린다).
                let mut done = cleaning.lock().await;
                if *done {
                    return;
                }
                let mut tracking_ok = lock(&ledger).scan(&mut lock(&owned));
                if let Some(pid) = supervisor_pid {
                    // 감독자가 아직 그룹 리더로 살아 있으므로 그룹 전체를 죽인다.
                    kill_group(pid, libc::SIGKILL);
                    if let Ok(pid) = i32::try_from(pid) {
                        // SAFETY: 우리가 띄운 감독자에 SIGKILL.
                        unsafe {
                            libc::kill(pid, libc::SIGKILL);
                        }
                    }
                }
                for wave in 0..3 {
                    tokio::time::sleep(Duration::from_millis(if wave == 0 { 5 } else { 25 })).await;
                    if let Some(me) = Process::from_pid(std::process::id() as i32) {
                        let mut pending = me.children();
                        let mut owned = lock(&owned);
                        while let Some(process) = pending.pop() {
                            pending.extend(process.children());
                            retain_owned(&mut owned, process);
                        }
                    }
                    tracking_ok = lock(&ledger).scan(&mut lock(&owned)) && tracking_ok;
                    for process in lock(&owned).values() {
                        process.kill_tree(Some(9));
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

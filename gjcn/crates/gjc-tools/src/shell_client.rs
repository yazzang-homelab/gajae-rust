//! 호스트 쪽 내장 셸 클라이언트. 원본 `exec/isolated-shell.ts`의 `IsolatedShell`: 감시자 프로세스(`--internal-bash-shell-worker`)를 띄우고
//! 줄 단위 JSON 프로토콜(`shell_worker`)로 `run`·`abort`·`close`를 보낸다. 실행은 한 번에 하나씩 줄을 선다(원본 `#runTail`).
//! 지속 셸 등록부(`persistent_shell`)는 원본 `bash-executor.ts`의 `shellSessions`다.

use std::collections::HashMap;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{ChildStdin, Command};
use tokio::sync::{Notify, mpsc, oneshot, watch};

use crate::shell_worker::{InitOptions, Request, Response, ResultWire, RunWire, WORKER_ARG, signal_from_exit_code, signal_name_of, signal_number, worker_exe};

/// 원본 `CLOSE_TIMEOUT_MS`·`SHELL_STARTUP_TIMEOUT_MS`.
const CLOSE_TIMEOUT: Duration = Duration::from_millis(1000);
const STARTUP_TIMEOUT: Duration = Duration::from_millis(10_000);
const STDERR_LIMIT: usize = 8 * 1024;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

enum Pending {
    Run { chunks: mpsc::UnboundedSender<String>, done: oneshot::Sender<Result<ResultWire, String>> },
    Void(oneshot::Sender<Result<(), String>>),
}

struct Inner {
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    token: String,
    pending: Mutex<HashMap<u64, Pending>>,
    next_id: AtomicU64,
    /// 원본 `#runAborted` (#8102/#7988): 호스트가 중단을 요청한 실행은 빠져나간 세션을 해제하지 않는다.
    run_aborted: AtomicBool,
    terminal: AtomicBool,
    closed: AtomicBool,
    supervisor_pid: Mutex<Option<u32>>,
    guardian_pid: Option<u32>,
    ready: watch::Receiver<Option<Result<(), String>>>,
    exited: watch::Receiver<bool>,
    gate: Arc<tokio::sync::Mutex<()>>,
    stderr: Mutex<String>,
}

/// 내장 셸 하나(감시자 사슬 하나).
#[derive(Clone)]
pub struct ShellClient {
    inner: Arc<Inner>,
}

/// 돌고 있는(또는 줄에서 기다리는) 실행 하나.
pub struct RunHandle {
    pub chunks: mpsc::UnboundedReceiver<String>,
    pub result: oneshot::Receiver<Result<ResultWire, String>>,
    cancelled: Arc<AtomicBool>,
    wake: Arc<Notify>,
    active: Arc<AtomicBool>,
    /// 실행 요청이 셸 사슬에 실제로 써졌는가(원본 `wasRunSignalDispatched`).
    pub dispatched: Arc<AtomicBool>,
    client: ShellClient,
}

impl RunHandle {
    /// 취소한다: 줄에서 기다리는 중이면 돌지 않고 끝나고, 도는 중이면 셸에 abort를 보낸다. abort 확인은 `grace`까지만 기다린다.
    pub async fn cancel(&self, grace: Duration) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.wake.notify_one();
        if self.active.load(Ordering::SeqCst) {
            let _ = tokio::time::timeout(grace, self.client.abort()).await;
        }
    }

    pub fn client(&self) -> &ShellClient {
        &self.client
    }
}

fn worker_exit_error(code: Option<i32>, signal: Option<i32>, stderr: &str) -> String {
    let status = signal.and_then(signal_name_of).map_or_else(|| format!("exit code {}", code.map_or("unknown".to_string(), |c| c.to_string())), |s| format!("signal {s}"));
    let diagnostic = stderr.trim();
    format!("Isolated shell worker exited with {status}{}", if diagnostic.is_empty() { String::new() } else { format!(": {diagnostic}") })
}

impl Inner {
    fn fail_all(&self, error: &str) {
        let drained: Vec<Pending> = lock(&self.pending).drain().map(|(_, p)| p).collect();
        for pending in drained {
            match pending {
                Pending::Run { done, .. } => {
                    let _ = done.send(Err(error.to_string()));
                }
                Pending::Void(done) => {
                    let _ = done.send(Err(error.to_string()));
                }
            }
        }
    }

    fn terminal(&self, error: &str) {
        self.terminal.store(true, Ordering::SeqCst);
        self.fail_all(error);
    }
}

impl ShellClient {
    /// 사슬을 띄우고 init을 보낸 뒤 준비를 기다린다(원본 `createShell`의 `ready()` 경주).
    pub async fn start(options: InitOptions) -> Result<Self, String> {
        let exe = worker_exe().map_err(|e| format!("Failed to locate the shell worker executable: {e}"))?;
        let mut command = Command::new(exe);
        command.arg(WORKER_ARG).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        // SAFETY: fork 뒤 exec 전에 `setsid`만 부른다(원본 `detached: true`).
        unsafe {
            command.as_std_mut().pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let mut child = command.spawn().map_err(|e| format!("Failed to spawn shell worker: {e}"))?;
        let guardian_pid = child.id();
        let (Some(stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
            return Err("Failed to open shell worker pipes.".into());
        };
        let token = crate::shell_worker::random_hex(16);
        let (ready_tx, ready_rx) = watch::channel(None);
        let (exited_tx, exited_rx) = watch::channel(false);
        let inner = Arc::new(Inner {
            stdin: tokio::sync::Mutex::new(Some(stdin)),
            token: token.clone(),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            run_aborted: AtomicBool::new(false),
            terminal: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            supervisor_pid: Mutex::new(None),
            guardian_pid,
            ready: ready_rx,
            exited: exited_rx,
            gate: Arc::new(tokio::sync::Mutex::new(())),
            stderr: Mutex::new(String::new()),
        });

        {
            let inner = inner.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                while let Ok(n) = reader.read_line(&mut line).await {
                    if n == 0 {
                        break;
                    }
                    let mut buf = lock(&inner.stderr);
                    buf.push_str(&line);
                    if buf.len() > STDERR_LIMIT {
                        let cut = buf.len() - STDERR_LIMIT;
                        let at = (cut..buf.len()).find(|i| buf.is_char_boundary(*i)).unwrap_or(buf.len());
                        buf.drain(..at);
                    }
                    line.clear();
                }
            });
        }
        {
            let inner = inner.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if !handle_line(&inner, &ready_tx, &line).await {
                        terminate_worker(&inner);
                        break;
                    }
                }
                // 표준 출력이 닫혔다: 감시자가 끝났다(원본 `close` 이벤트의 `#handleExit`, #7773).
                let status = child.wait().await;
                inner.closed.store(true, Ordering::SeqCst);
                let (code, signal) = status.as_ref().map(|s| (s.code(), s.signal())).unwrap_or((None, None));
                let active = {
                    let pending = lock(&inner.pending);
                    pending.iter().find_map(|(id, p)| matches!(p, Pending::Run { .. }).then_some(*id))
                };
                let result_signal = signal.and_then(signal_name_of).or_else(|| active.and_then(|_| signal_from_exit_code(code)));
                let message = worker_exit_error(code, signal, &lock(&inner.stderr));
                if let (Some(name), Some(id)) = (result_signal, active) {
                    if let Some(Pending::Run { done, .. }) = lock(&inner.pending).remove(&id) {
                        let _ = done.send(Ok(ResultWire {
                            exit_code: signal_number(name).map(|n| 128 + n),
                            cancelled: false,
                            timed_out: false,
                            minimized: None,
                            signal: Some(name.to_string()),
                        }));
                    }
                } else if let Some(id) = active
                    && let Some(Pending::Run { done, .. }) = lock(&inner.pending).remove(&id)
                {
                    // #7773: 실행 중이던 run을 먼저 꺼내 오류로 정리한 뒤 나머지 보류 요청을 마무리한다.
                    let _ = done.send(Err(message.clone()));
                }
                let _ = ready_tx.send_if_modified(|v| {
                    if v.is_none() {
                        *v = Some(Err(message.clone()));
                        true
                    } else {
                        false
                    }
                });
                inner.terminal(&message);
                let _ = exited_tx.send(true);
            });
        }

        let client = Self { inner };
        client.send(&Request::Init { token, options: Some(options), ownership_ledger: None }).await.map_err(|e| e.to_string())?;
        let mut ready = client.inner.ready.clone();
        let wait = async {
            loop {
                if let Some(result) = ready.borrow().clone() {
                    return result;
                }
                if ready.changed().await.is_err() {
                    return Err("Isolated shell worker closed before it was ready.".to_string());
                }
            }
        };
        match tokio::time::timeout(STARTUP_TIMEOUT, wait).await {
            Ok(Ok(())) => Ok(client),
            Ok(Err(e)) => Err(e),
            Err(_) => {
                client.close().await;
                Err(format!("Isolated shell worker did not become ready within {}ms.", STARTUP_TIMEOUT.as_millis()))
            }
        }
    }

    pub fn is_terminal(&self) -> bool {
        self.inner.terminal.load(Ordering::SeqCst)
    }

    async fn send(&self, request: &Request) -> Result<(), std::io::Error> {
        let mut guard = self.inner.stdin.lock().await;
        let stdin = guard.as_mut().ok_or_else(|| std::io::Error::other("Isolated shell worker input is closed."))?;
        stdin.write_all(format!("{}\n", serde_json::to_string(request).unwrap_or_default()).as_bytes()).await?;
        stdin.flush().await
    }

    /// 실행 하나를 줄에 세운다. 결과는 `RunHandle::result`로, 출력 조각은 `chunks`로 온다.
    pub fn run(&self, options: RunWire) -> RunHandle {
        let (chunk_tx, chunk_rx) = mpsc::unbounded_channel();
        let (done_tx, done_rx) = oneshot::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let wake = Arc::new(Notify::new());
        let active = Arc::new(AtomicBool::new(false));
        let dispatched = Arc::new(AtomicBool::new(false));
        let client = self.clone();
        {
            let (cancelled, wake, active, dispatched, client) = (cancelled.clone(), wake.clone(), active.clone(), dispatched.clone(), client.clone());
            tokio::spawn(async move {
                let cancelled_result = || Ok(ResultWire { cancelled: true, ..ResultWire::default() });
                let gate = client.inner.gate.clone();
                let permit = tokio::select! {
                    permit = gate.lock_owned() => permit,
                    () = wake.notified() => { let _ = done_tx.send(cancelled_result()); return; }
                };
                if cancelled.load(Ordering::SeqCst) {
                    let _ = done_tx.send(cancelled_result());
                    return;
                }
                if client.inner.closed.load(Ordering::SeqCst) {
                    let _ = done_tx.send(Err("Isolated shell worker is closed.".into()));
                    return;
                }
                let id = client.inner.next_id.fetch_add(1, Ordering::SeqCst);
                let (inner_tx, inner_rx) = oneshot::channel();
                lock(&client.inner.pending).insert(id, Pending::Run { chunks: chunk_tx, done: inner_tx });
                client.inner.run_aborted.store(false, Ordering::SeqCst);
                active.store(true, Ordering::SeqCst);
                let token = client.inner.token.clone();
                if let Err(e) = client.send(&Request::Run { token, id, options }).await {
                    lock(&client.inner.pending).remove(&id);
                    let _ = done_tx.send(Err(e.to_string()));
                    return;
                }
                dispatched.store(true, Ordering::SeqCst);
                let result = inner_rx.await.unwrap_or_else(|_| Err("Isolated shell worker dropped the run.".into()));
                active.store(false, Ordering::SeqCst);
                drop(permit);
                let _ = done_tx.send(result);
            });
        }
        RunHandle { chunks: chunk_rx, result: done_rx, cancelled, wake, active, dispatched, client }
    }

    async fn dispatch_void(&self, make: impl FnOnce(String, u64) -> Request) -> Result<oneshot::Receiver<Result<(), String>>, String> {
        let (tx, rx) = oneshot::channel();
        if self.inner.exited.borrow().to_owned() {
            let _ = tx.send(Ok(()));
            return Ok(rx);
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        lock(&self.inner.pending).insert(id, Pending::Void(tx));
        if let Err(e) = self.send(&make(self.inner.token.clone(), id)).await {
            lock(&self.inner.pending).remove(&id);
            return Err(e.to_string());
        }
        Ok(rx)
    }

    async fn request_void(&self, make: impl FnOnce(String, u64) -> Request) -> Result<(), String> {
        let rx = self.dispatch_void(make).await?;
        rx.await.unwrap_or_else(|_| Err("Isolated shell worker dropped the request.".into()))
    }

    /// 도는 명령을 멈춘다(#7988): abort 응답은 앞마당 명령 뒤에 묶일 수 있으므로 확인을 기다리지 않고 바로 보낸다.
    pub async fn abort(&self) {
        if self.inner.closed.load(Ordering::SeqCst) {
            return;
        }
        self.inner.run_aborted.store(true, Ordering::SeqCst);
        let _ = self.dispatch_void(|token, id| Request::Abort { token, id }).await;
    }

    /// 닫는다: 점잖은 close를 시도하고(원본 1초), 사슬이 끝나길 1초 기다린 뒤 남은 것을 죽인다.
    pub async fn close(&self) {
        if self.inner.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let graceful = tokio::time::timeout(CLOSE_TIMEOUT, self.request_void(|token, id| Request::Close { token, id })).await.is_ok_and(|r| r.is_ok());
        if graceful {
            let mut exited = self.inner.exited.clone();
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, async {
                while !*exited.borrow() {
                    if exited.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await;
        }
        terminate_worker(&self.inner);
        self.inner.terminal("Isolated shell worker closed.");
    }
}

/// 대기 중인 요청을 꺼낸다. 잠금은 꺼내자마자 푼다(뒤에서 `terminal`이 같은 잠금을 다시 잡는다).
fn take_pending(inner: &Inner, id: u64) -> Option<Pending> {
    lock(&inner.pending).remove(&id)
}

/// 프로토콜 한 줄을 처리한다. `false`면 사슬이 잘못된 출력을 냈으니 죽여야 한다(원본 `#handleLine`).
async fn handle_line(inner: &Inner, ready: &watch::Sender<Option<Result<(), String>>>, line: &str) -> bool {
    let Ok(response) = serde_json::from_str::<Response>(line) else {
        inner.terminal(&format!("Isolated shell worker emitted invalid protocol output: {line}"));
        return false;
    };
    let token = match &response {
        Response::Ready { token, .. } | Response::Chunk { token, .. } | Response::Result { token, .. } | Response::Void { token, .. } | Response::Retiring { token, .. } | Response::Error { token, .. } => token,
    };
    if token != &inner.token {
        inner.terminal("Isolated shell worker emitted an unauthenticated protocol record.");
        return false;
    }
    match response {
        Response::Ready { supervisor_pid, .. } => {
            *lock(&inner.supervisor_pid) = supervisor_pid;
            let _ = ready.send(Some(Ok(())));
        }
        Response::Retiring { message, .. } => inner.terminal(&message),
        Response::Error { id: None, message, .. } => {
            inner.terminal(&message);
            return false;
        }
        Response::Error { id: Some(id), message, .. } => match take_pending(inner, id) {
            Some(Pending::Run { done, .. }) => {
                let _ = done.send(Err(message));
            }
            Some(Pending::Void(done)) => {
                let _ = done.send(Err(message));
            }
            None => {}
        },
        Response::Chunk { id, chunk, .. } => {
            if let Some(Pending::Run { chunks, .. }) = lock(&inner.pending).get(&id) {
                let _ = chunks.send(chunk);
            }
        }
        Response::Result { id, result, .. } => match take_pending(inner, id) {
            Some(Pending::Run { done, .. }) => {
                if let Some(signal) = &result.signal {
                    inner.closed.store(true, Ordering::SeqCst);
                    inner.terminal(&format!("Isolated shell worker retired after {signal}."));
                } else if !result.cancelled && !result.timed_out && !inner.run_aborted.load(Ordering::SeqCst) && !inner.closed.load(Ordering::SeqCst) {
                    // 원본 #8102: 정상 종료된 명령이 빠져나간 세션은 더 이상 셸 소유가 아니다.
                    // 결과를 풀기 전에 `release`를 먼저 써서 뒤이은 `run`보다 앞서 처리되게 한다.
                    let release = Request::Release { token: inner.token.clone(), processes: None };
                    let mut guard = inner.stdin.lock().await;
                    if let Some(stdin) = guard.as_mut() {
                        let _ = stdin.write_all(format!("{}\n", serde_json::to_string(&release).unwrap_or_default()).as_bytes()).await;
                        let _ = stdin.flush().await;
                    }
                }
                let _ = done.send(Ok(result));
            }
            Some(Pending::Void(done)) => {
                let _ = done.send(Err("Isolated shell worker returned a mismatched response.".into()));
            }
            None => {}
        },
        Response::Void { id, .. } => match take_pending(inner, id) {
            Some(Pending::Void(done)) => {
                let _ = done.send(Ok(()));
            }
            Some(Pending::Run { done, .. }) => {
                let _ = done.send(Err("Isolated shell worker returned a mismatched response.".into()));
            }
            None => {}
        },
    }
    true
}

/// 원본 `#terminateWorker`: 감독자 그룹을 죽이고 감시자를 죽인다.
fn terminate_worker(inner: &Inner) {
    if *inner.exited.borrow() {
        return;
    }
    if let Some(pid) = *lock(&inner.supervisor_pid)
        && let Ok(pid) = i32::try_from(pid)
        && pid > 0
    {
        // SAFETY: kill(2)는 정수 인자만 받는다. 감독자는 새 세션의 그룹 리더다.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    if let Some(pid) = inner.guardian_pid.and_then(|p| i32::try_from(p).ok()) {
        // SAFETY: 우리가 띄운 감시자에 SIGKILL.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

// ─── 지속 셸 등록부(원본 `shellSessions`) ───

static SESSIONS: std::sync::OnceLock<Mutex<HashMap<String, ShellClient>>> = std::sync::OnceLock::new();
static STARTUP: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();

fn sessions() -> &'static Mutex<HashMap<String, ShellClient>> {
    SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 세션 키에 묶인 지속 셸을 돌려준다. 없거나 끝났으면 새로 띄운다.
pub async fn persistent_shell(key: &str, options: InitOptions) -> Result<ShellClient, String> {
    let startup = STARTUP.get_or_init(|| tokio::sync::Mutex::new(())).lock().await;
    if let Some(existing) = lock(sessions()).get(key).cloned()
        && !existing.is_terminal()
    {
        return Ok(existing);
    }
    let shell = ShellClient::start(options).await?;
    if !shell.is_terminal() {
        lock(sessions()).insert(key.to_string(), shell.clone());
    }
    drop(startup);
    Ok(shell)
}

/// 이 셸이 등록부에 있으면 뺀다(시간 초과·취소·신호로 끝난 셸은 다시 쓰지 않는다).
pub fn forget_shell(key: &str, shell: &ShellClient) {
    let mut map = lock(sessions());
    if map.get(key).is_some_and(|s| Arc::ptr_eq(&s.inner, &shell.inner)) {
        map.remove(key);
    }
}

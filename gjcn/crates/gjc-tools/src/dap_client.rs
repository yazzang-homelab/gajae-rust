//! DAP 클라이언트(원본 `dap/client.ts`): Content-Length 틀의 JSON 메시지를 어댑터와 주고받는다.
//!
//! 어댑터는 stdio(자식 프로세스의 표준 입출력) 또는 유닉스 소켓(`dlv dap --listen=unix:<경로>`)으로 붙는다.
//! 읽기 작업 하나가 응답·이벤트·역요청을 차례로 처리하고, 이벤트 핸들러는 등록 순서대로 읽기 작업 안에서 동기로 돈다.
//!
//! # 미구현
//! - macOS 등 리눅스가 아닌 곳에서 소켓 어댑터가 어댑터 쪽에서 접속해 오는 `--client-addr` 경로(이 호스트는 리눅스 한정).
//! - 어댑터가 죽을 때의 크래시 진단 보고서(`writeCrashReport`): 원본도 `GJC_CRASH_DIAGNOSTICS`를 켠 때만 보고서·안내를 붙이며, 꺼진 기본 동작만 같다.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use gjc_core::Cancel;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, watch};

use crate::bash::NON_INTERACTIVE_ENV;
use crate::dap_config::{ConnectMode, ResolvedAdapter};

pub const DEFAULT_REQUEST_TIMEOUT_MS: f64 = 30_000.0;
const GRACEFUL: Duration = Duration::from_millis(2_000);

/// JS 숫자를 글로 쓴다(정수는 소수점 없이).
pub fn js_num(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e21 { format!("{}", n as i64) } else { format!("{n}") }
}

/// 도구가 건네는 취소·시간 제한 신호(원본 `AbortSignal.any([signal, AbortSignal.timeout(..)])`).
#[derive(Clone)]
pub struct Sig {
    pub cancel: Cancel,
    pub deadline: Instant,
}

impl Sig {
    pub fn new(cancel: Cancel, timeout_ms: f64) -> Self {
        Self { cancel, deadline: Instant::now() + Duration::from_secs_f64(timeout_ms.max(0.0) / 1000.0) }
    }

    /// 이미 끊겼으면 끊긴 이유(원본 `signal.reason.message`).
    pub fn check(&self) -> Option<&'static str> {
        if self.cancel.is_cancelled() {
            Some("Operation aborted")
        } else if Instant::now() >= self.deadline {
            Some("The operation timed out.")
        } else {
            None
        }
    }

    pub async fn aborted(&self) -> &'static str {
        tokio::select! {
            () = self.cancel.cancelled() => "Operation aborted",
            () = tokio::time::sleep_until(self.deadline.into()) => "The operation timed out.",
        }
    }
}

/// 원본 `untilAborted`: 신호가 끊기면 `Aborted: <이유>`로 실패한다.
pub async fn until_aborted<T>(sig: &Sig, fut: impl Future<Output = Result<T, String>>) -> Result<T, String> {
    if let Some(reason) = sig.check() {
        return Err(format!("Aborted: {reason}"));
    }
    tokio::select! {
        biased;
        reason = sig.aborted() => Err(format!("Aborted: {reason}")),
        v = fut => v,
    }
}

type EventFn = Arc<dyn Fn(&Value) + Send + Sync>;
type ReverseFn = Arc<dyn Fn(Value) -> BoxFuture<'static, Result<Value, String>> + Send + Sync>;

struct Handler {
    id: u64,
    event: String,
    f: EventFn,
}

/// 소유한 자식 프로세스(원본 `OwnedProcess`): 프로세스 그룹째 정리한다.
pub struct OwnedProc {
    pub pid: u32,
    exit: watch::Receiver<Option<Option<i32>>>,
    disposed: AtomicBool,
}

impl OwnedProc {
    pub fn exit_code(&self) -> Option<Option<i32>> {
        *self.exit.borrow()
    }

    pub async fn await_exit(&self, timeout: Duration) -> bool {
        let mut rx = self.exit.clone();
        tokio::time::timeout(timeout, async move {
            while rx.borrow().is_none() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
        })
        .await
        .is_ok()
    }

    /// 그룹에 SIGTERM, 유예 안에 안 끝나면 SIGKILL.
    pub async fn dispose(&self) {
        if self.disposed.swap(true, Ordering::SeqCst) {
            return;
        }
        let pgid = self.pid as i32;
        if self.exit_code().is_none() {
            // SAFETY: 우리가 process_group(0)으로 띄운 자식의 그룹에 신호를 보낸다.
            unsafe { libc::kill(-pgid, libc::SIGTERM) };
            if !self.await_exit(GRACEFUL).await {
                // SAFETY: 위와 같다.
                unsafe { libc::kill(-pgid, libc::SIGKILL) };
                self.await_exit(Duration::from_millis(1_000)).await;
            }
        }
    }
}

pub struct Spawned {
    pub owner: Arc<OwnedProc>,
    pub stdin: Option<tokio::process::ChildStdin>,
    pub stdout: Option<tokio::process::ChildStdout>,
    pub stderr: Arc<Mutex<Vec<u8>>>,
    pub stderr_done: watch::Receiver<bool>,
}

/// 원본 `spawnOwnedProcess`(+ `projectSafeSpawnEnv`·`NON_INTERACTIVE_ENV`).
pub fn spawn_owned(cmd: &[String], cwd: &Path, extra_env: &[(String, String)], stdin_pipe: bool) -> std::io::Result<Spawned> {
    let mut command = Command::new(&cmd[0]);
    command.args(&cmd[1..]).current_dir(cwd).process_group(0);
    for (k, v) in NON_INTERACTIVE_ENV {
        command.env(k, v);
    }
    for (k, v) in extra_env {
        command.env(k, v);
    }
    command.stdin(if stdin_pipe { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let pid = child.id().unwrap_or(0);
    let (tx, rx) = watch::channel(None);
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let (done_tx, done_rx) = watch::channel(false);
    let mut stderr = child.stderr.take();
    let buf = stderr_buf.clone();
    tokio::spawn(async move {
        if let Some(s) = stderr.as_mut() {
            let mut chunk = [0u8; 4096];
            while let Ok(n) = s.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                if let Ok(mut b) = buf.lock() {
                    b.extend_from_slice(&chunk[..n]);
                }
            }
        }
        let _ = done_tx.send(true);
    });
    let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
    tokio::spawn(async move {
        let status = child.wait().await.ok();
        let _ = tx.send(Some(status.and_then(|s| s.code())));
    });
    Ok(Spawned { owner: Arc::new(OwnedProc { pid, exit: rx, disposed: AtomicBool::new(false) }), stdin, stdout, stderr: stderr_buf, stderr_done: done_rx })
}

/// 읽고 흘려 보낸다(원본 `drainStream`).
pub fn drain<R: AsyncRead + Send + Unpin + 'static>(mut r: R) {
    tokio::spawn(async move {
        let mut chunk = [0u8; 4096];
        while let Ok(n) = r.read(&mut chunk).await {
            if n == 0 {
                break;
            }
        }
    });
}

struct Pending {
    command: String,
    tx: oneshot::Sender<Result<Value, String>>,
}

struct Inner {
    adapter: ResolvedAdapter,
    seq: AtomicI64,
    pending: Mutex<HashMap<i64, Pending>>,
    write_tx: mpsc::UnboundedSender<Value>,
    handlers: Mutex<Vec<Handler>>,
    next_handler: AtomicU64,
    reverse: Mutex<HashMap<String, ReverseFn>>,
    capabilities: Mutex<Option<Value>>,
    disposed: AtomicBool,
    owner: Arc<OwnedProc>,
    stderr: Arc<Mutex<Vec<u8>>>,
    stderr_done: watch::Receiver<bool>,
    socket_shutdown: Mutex<Option<oneshot::Sender<()>>>,
}

/// DAP 어댑터와의 연결 하나.
#[derive(Clone)]
pub struct DapClient {
    inner: Arc<Inner>,
}

/// 이벤트 하나(또는 여럿 중 먼저 온 것)를 기다리는 것. 만든 순간부터 구독하고 시간을 잰다.
pub struct Waiter {
    client: DapClient,
    ids: Vec<u64>,
    rx: oneshot::Receiver<Value>,
    first_event: String,
    timeout_ms: f64,
    deadline: Instant,
}

impl Drop for Waiter {
    fn drop(&mut self) {
        if let Ok(mut h) = self.client.inner.handlers.lock() {
            h.retain(|e| !self.ids.contains(&e.id));
        }
    }
}

impl Waiter {
    pub async fn wait(mut self, sig: &Sig) -> Result<Value, String> {
        if let Some(reason) = sig.check() {
            return Err(reason.to_string());
        }
        tokio::select! {
            biased;
            reason = sig.aborted() => Err(reason.to_string()),
            body = &mut self.rx => body.map_err(|_| "event waiter closed".to_string()),
            () = tokio::time::sleep_until(self.deadline.into()) => Err(format!("DAP event {} timed out after {}ms", self.first_event, js_num(self.timeout_ms))),
        }
    }
}

/// 큐에 들어간 요청의 응답 기다림.
pub struct PendingRequest {
    client: DapClient,
    seq: i64,
    rx: oneshot::Receiver<Result<Value, String>>,
    command: String,
    timeout_ms: f64,
    deadline: Instant,
}

impl PendingRequest {
    pub async fn wait(mut self, sig: &Sig) -> Result<Value, String> {
        let result = tokio::select! {
            biased;
            reason = sig.aborted() => Err(reason.to_string()),
            body = &mut self.rx => body.unwrap_or_else(|_| Err("DAP connection closed".to_string())),
            () = tokio::time::sleep_until(self.deadline.into()) => Err(format!("DAP request {} timed out after {}ms", self.command, js_num(self.timeout_ms))),
        };
        if result.is_err() {
            self.client.remove_pending(self.seq);
        }
        result
    }
}

fn error_text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

impl DapClient {
    pub fn adapter(&self) -> &ResolvedAdapter {
        &self.inner.adapter
    }

    pub fn capabilities(&self) -> Option<Value> {
        self.inner.capabilities.lock().ok().and_then(|c| c.clone())
    }

    pub fn is_alive(&self) -> bool {
        !self.inner.disposed.load(Ordering::SeqCst) && self.inner.owner.exit_code().is_none()
    }

    pub fn exited(&self) -> impl Future<Output = ()> + Send + 'static {
        let owner = self.inner.owner.clone();
        async move {
            owner.await_exit(Duration::from_secs(86_400 * 365)).await;
        }
    }

    pub async fn spawn(adapter: &ResolvedAdapter, cwd: &Path) -> Result<DapClient, String> {
        let mut cmd: Vec<String> = vec![adapter.resolved_command.to_string_lossy().into_owned()];
        cmd.extend(adapter.args.iter().cloned());
        if adapter.connect_mode == ConnectMode::Socket {
            return Self::spawn_socket(adapter, cwd, cmd).await;
        }
        let spawned = spawn_owned(&cmd, cwd, &[], true).map_err(error_text)?;
        let stdout = spawned.stdout.ok_or("DAP adapter has no stdout")?;
        let stdin = spawned.stdin.ok_or("DAP adapter has no stdin")?;
        Ok(Self::start(adapter, spawned.owner, spawned.stderr, spawned.stderr_done, Box::new(stdout), Box::new(stdin)))
    }

    /// 리눅스: `--listen=unix:<경로>`로 어댑터를 띄우고 그 소켓에 붙는다.
    async fn spawn_socket(adapter: &ResolvedAdapter, cwd: &Path, mut cmd: Vec<String>) -> Result<DapClient, String> {
        let suffix: u64 = rand_suffix();
        let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        let socket_path = PathBuf::from(format!("/tmp/dap-{}-{now_ms}-{suffix:x}.sock", adapter.name));
        cmd.push(format!("--listen=unix:{}", socket_path.display()));
        let spawned = spawn_owned(&cmd, cwd, &[], true).map_err(error_text)?;
        if let Some(out) = spawned.stdout {
            drain(out);
        }
        let owner = spawned.owner.clone();
        let result = async {
            let deadline = Instant::now() + Duration::from_millis(10_000);
            loop {
                if socket_path.exists() {
                    break;
                }
                if owner.exit_code().is_some() {
                    return Err("Adapter process exited before socket was ready".to_string());
                }
                if Instant::now() >= deadline {
                    return Err("Socket not ready after 10000ms".to_string());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let stream = tokio::time::timeout(Duration::from_millis(10_000), tokio::net::UnixStream::connect(&socket_path))
                .await
                .map_err(|_| "Socket connect timed out after 10000ms".to_string())?
                .map_err(error_text)?;
            Ok(stream)
        }
        .await;
        let _ = std::fs::remove_file(&socket_path);
        match result {
            Ok(stream) => {
                let (r, w) = stream.into_split();
                Ok(Self::start(adapter, spawned.owner, spawned.stderr, spawned.stderr_done, Box::new(r), Box::new(w)))
            }
            Err(e) => {
                owner.dispose().await;
                owner.await_exit(Duration::from_millis(1_000)).await;
                Err(e)
            }
        }
    }

    fn start(
        adapter: &ResolvedAdapter,
        owner: Arc<OwnedProc>,
        stderr: Arc<Mutex<Vec<u8>>>,
        stderr_done: watch::Receiver<bool>,
        reader: Box<dyn AsyncRead + Send + Unpin>,
        writer: Box<dyn AsyncWrite + Send + Unpin>,
    ) -> DapClient {
        let (write_tx, write_rx) = mpsc::unbounded_channel();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let inner = Arc::new(Inner {
            adapter: adapter.clone(),
            seq: AtomicI64::new(0),
            pending: Mutex::new(HashMap::new()),
            write_tx,
            handlers: Mutex::new(Vec::new()),
            next_handler: AtomicU64::new(1),
            reverse: Mutex::new(HashMap::new()),
            capabilities: Mutex::new(None),
            disposed: AtomicBool::new(false),
            owner: owner.clone(),
            stderr,
            stderr_done,
            socket_shutdown: Mutex::new(Some(shutdown_tx)),
        });
        let client = DapClient { inner };
        tokio::spawn(write_loop(client.clone(), writer, write_rx, shutdown_rx));
        tokio::spawn(read_loop(client.clone(), reader));
        let exit_client = client.clone();
        tokio::spawn(async move {
            owner.await_exit(Duration::from_secs(86_400 * 365)).await;
            exit_client.handle_process_exit().await;
        });
        client
    }

    pub async fn initialize(&self, args: Value, sig: &Sig, timeout_ms: f64) -> Result<Value, String> {
        let body = self.send_request("initialize", Some(args), sig, timeout_ms).await?;
        let caps = if body.is_null() { json!({}) } else { body };
        if let Ok(mut c) = self.inner.capabilities.lock() {
            *c = Some(caps.clone());
        }
        Ok(caps)
    }

    /// 이벤트 핸들러를 등록한다(등록 순서대로 불린다). 돌려주는 값으로 뺀다.
    pub fn on_event(&self, event: &str, f: impl Fn(&Value) + Send + Sync + 'static) -> u64 {
        let id = self.inner.next_handler.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut h) = self.inner.handlers.lock() {
            h.push(Handler { id, event: event.to_string(), f: Arc::new(f) });
        }
        id
    }

    pub fn on_reverse_request(&self, command: &str, f: impl Fn(Value) -> BoxFuture<'static, Result<Value, String>> + Send + Sync + 'static) {
        if let Ok(mut r) = self.inner.reverse.lock() {
            r.insert(command.to_string(), Arc::new(f));
        }
    }

    /// 이벤트들 가운데 먼저 오는 것을 기다린다(원본 `waitForEvent`를 `Promise.race`로 묶은 것). 시간은 이 호출 때부터 센다.
    pub fn wait_for_events(&self, events: &[&str], timeout_ms: f64) -> Waiter {
        let (tx, rx) = oneshot::channel();
        let tx = Arc::new(Mutex::new(Some(tx)));
        let ids = events
            .iter()
            .map(|event| {
                let tx = tx.clone();
                self.on_event(event, move |body| {
                    if let Some(tx) = tx.lock().ok().and_then(|mut t| t.take()) {
                        let _ = tx.send(body.clone());
                    }
                })
            })
            .collect();
        Waiter {
            client: self.clone(),
            ids,
            rx,
            first_event: events.first().copied().unwrap_or("").to_string(),
            timeout_ms,
            deadline: Instant::now() + Duration::from_secs_f64(timeout_ms.max(0.0) / 1000.0),
        }
    }

    /// 요청을 동기로 큐에 넣는다(원본 `sendRequest`의 앞부분). 보낸 순서가 곧 선로 순서가 된다.
    pub fn start_request(&self, command: &str, args: Option<Value>, sig: &Sig, timeout_ms: f64) -> Result<PendingRequest, String> {
        if let Some(reason) = sig.check() {
            return Err(reason.to_string());
        }
        if self.inner.disposed.load(Ordering::SeqCst) {
            return Err(format!("DAP adapter {} is not running", self.inner.adapter.name));
        }
        let seq = self.inner.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let mut request = json!({"seq": seq, "type": "request", "command": command});
        if let Some(a) = args {
            request["arguments"] = a;
        }
        let (tx, rx) = oneshot::channel();
        if let Ok(mut p) = self.inner.pending.lock() {
            p.insert(seq, Pending { command: command.to_string(), tx });
        }
        if self.inner.write_tx.send(request).is_err() {
            self.remove_pending(seq);
            return Err("DAP connection closed".to_string());
        }
        Ok(PendingRequest {
            client: self.clone(),
            seq,
            rx,
            command: command.to_string(),
            timeout_ms,
            deadline: Instant::now() + Duration::from_secs_f64(timeout_ms.max(0.0) / 1000.0),
        })
    }

    pub async fn send_request(&self, command: &str, args: Option<Value>, sig: &Sig, timeout_ms: f64) -> Result<Value, String> {
        self.start_request(command, args, sig, timeout_ms)?.wait(sig).await
    }

    fn remove_pending(&self, seq: i64) {
        if let Ok(mut p) = self.inner.pending.lock() {
            p.remove(&seq);
        }
    }

    async fn send_response(&self, request: &Value, success: bool, body: Option<Value>, message: Option<&str>) {
        let mut response = json!({
            "seq": self.inner.seq.fetch_add(1, Ordering::SeqCst) + 1,
            "type": "response",
            "request_seq": request.get("seq").cloned().unwrap_or(Value::Null),
            "success": success,
            "command": request.get("command").cloned().unwrap_or(Value::Null),
        });
        if let Some(m) = message.filter(|m| !m.is_empty()) {
            response["message"] = json!(m);
        }
        if let Some(b) = body {
            response["body"] = b;
        }
        let _ = self.inner.write_tx.send(response);
    }

    pub async fn dispose(&self) {
        if self.inner.disposed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.reject_pending(format!("DAP adapter {} disposed", self.inner.adapter.name));
        if let Some(tx) = self.inner.socket_shutdown.lock().ok().and_then(|mut s| s.take()) {
            let _ = tx.send(());
        }
        self.inner.owner.dispose().await;
        self.inner.owner.await_exit(Duration::from_millis(1_000)).await;
    }

    fn reject_pending(&self, message: String) {
        let drained: Vec<Pending> = self.inner.pending.lock().map(|mut p| p.drain().map(|(_, v)| v).collect()).unwrap_or_default();
        for pending in drained {
            let _ = pending.tx.send(Err(message.clone()));
        }
    }

    fn handle_response(&self, message: &Value) {
        let Some(seq) = message.get("request_seq").and_then(Value::as_i64) else { return };
        let Some(pending) = self.inner.pending.lock().ok().and_then(|mut p| p.remove(&seq)) else { return };
        if message.get("success").and_then(Value::as_bool) == Some(true) {
            let _ = pending.tx.send(Ok(message.get("body").cloned().unwrap_or(Value::Null)));
            return;
        }
        let error = match message.get("message").and_then(Value::as_str).filter(|m| !m.is_empty()) {
            Some(m) => m.to_string(),
            None => format!("DAP request {} failed", pending.command),
        };
        let _ = pending.tx.send(Err(error));
    }

    fn dispatch_event(&self, message: &Value) {
        let event = message.get("event").and_then(Value::as_str).unwrap_or("");
        let body = message.get("body").cloned().unwrap_or(Value::Null);
        let handlers: Vec<EventFn> = self.inner.handlers.lock().map(|h| h.iter().filter(|e| e.event == event).map(|e| e.f.clone()).collect()).unwrap_or_default();
        for f in handlers {
            f(&body);
        }
    }

    async fn handle_adapter_request(&self, message: &Value) {
        let command = message.get("command").and_then(Value::as_str).unwrap_or("");
        let handler = self.inner.reverse.lock().ok().and_then(|r| r.get(command).cloned());
        let failure = |text: &str| json!({"error": {"id": 1, "format": text}});
        match handler {
            Some(h) => match h(message.get("arguments").cloned().unwrap_or(Value::Null)).await {
                Ok(body) => self.send_response(message, true, Some(body), None).await,
                Err(e) => self.send_response(message, false, Some(failure(&e)), Some(&e)).await,
            },
            None => {
                let text = format!("Unsupported DAP request: {command}");
                self.send_response(message, false, Some(failure(&text)), Some(&text)).await;
            }
        }
    }

    async fn handle_process_exit(&self) {
        if self.inner.disposed.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut done = self.inner.stderr_done.clone();
        let _ = tokio::time::timeout(Duration::from_millis(500), async { while !*done.borrow() && done.changed().await.is_ok() {} }).await;
        let stderr = String::from_utf8_lossy(&self.inner.stderr.lock().map(|b| b.clone()).unwrap_or_default()).trim().to_string();
        let code = match self.inner.owner.exit_code() {
            Some(Some(c)) => c.to_string(),
            _ => "null".to_string(),
        };
        let message = if stderr.is_empty() { format!("DAP adapter exited unexpectedly (code {code})") } else { format!("DAP adapter exited (code {code}): {stderr}") };
        self.reject_pending(message);
    }
}

fn rand_suffix() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    std::collections::hash_map::RandomState::new().build_hasher().finish() & 0xff_ffff_ffff
}

async fn write_loop(client: DapClient, mut writer: Box<dyn AsyncWrite + Send + Unpin>, mut rx: mpsc::UnboundedReceiver<Value>, mut shutdown: oneshot::Receiver<()>) {
    loop {
        tokio::select! {
            msg = rx.recv() => {
                let Some(msg) = msg else { break };
                let content = msg.to_string();
                let framed = format!("Content-Length: {}\r\n\r\n{content}", content.len());
                if let Err(e) = writer.write_all(framed.as_bytes()).await.and(writer.flush().await) {
                    client.reject_pending(e.to_string());
                    break;
                }
            }
            _ = &mut shutdown => break,
        }
    }
    let _ = writer.shutdown().await;
}

/// 헤더 끝(`\r\n\r\n`)의 위치.
fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// 버퍼 앞에서 메시지 하나를 꺼낸다(원본 `parseMessage`). 아직 덜 왔으면 `Ok(None)`.
fn parse_message(buf: &mut Vec<u8>) -> Result<Option<Value>, String> {
    let Some(end) = find_header_end(buf) else { return Ok(None) };
    let header = String::from_utf8_lossy(&buf[..end]).to_string();
    let length = header
        .to_ascii_lowercase()
        .find("content-length: ")
        .and_then(|i| header[i + "content-length: ".len()..].chars().take_while(char::is_ascii_digit).collect::<String>().parse::<usize>().ok());
    let Some(length) = length else { return Ok(None) };
    let (start, stop) = (end + 4, end + 4 + length);
    if buf.len() < stop {
        return Ok(None);
    }
    let parsed = serde_json::from_slice::<Value>(&buf[start..stop]).map_err(error_text);
    buf.drain(..stop);
    parsed.map(Some)
}

async fn read_loop(client: DapClient, mut reader: Box<dyn AsyncRead + Send + Unpin>) {
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 16 * 1024];
    loop {
        let n = match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        buffer.extend_from_slice(&chunk[..n]);
        loop {
            match parse_message(&mut buffer) {
                Ok(None) => break,
                Ok(Some(message)) => match message.get("type").and_then(Value::as_str) {
                    Some("response") => client.handle_response(&message),
                    Some("event") => client.dispatch_event(&message),
                    _ => client.handle_adapter_request(&message).await,
                },
                Err(e) => {
                    client.reject_pending(format!("DAP connection closed: {e}"));
                    return;
                }
            }
        }
    }
}

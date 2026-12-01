//! MCP stdio 전송. 원본 `runtime-mcp/transports/stdio.ts`: 자식 프로세스의 표준 입출력으로 줄 단위 JSON-RPC를 주고받는다.
//! stderr는 읽어서 버린다(서버가 로그로 쓴다, 원본 `#startStderrLoop`). 닫을 때는 stdin을 닫고 1초 기다린 뒤 종료시킨다(`CLOSE_WAIT_MS`).

use crate::error::{McpError, NotificationHandler};
use crate::rpc::{handle_server_request, response_line};
use gjc_core::Cancel;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};

const CLOSE_WAIT: Duration = Duration::from_millis(1000);
const DEFAULT_TIMEOUT_MS: f64 = 30_000.0;

/// `noInheritEnv`일 때 자식에게 넘기는 운영체제 기본 변수(원본 `buildMinimalStdioEnv`).
const MINIMAL_ENV: [&str; 15] =
    ["PATH", "HOME", "TMPDIR", "TEMP", "TMP", "LANG", "LC_ALL", "LC_CTYPE", "SHELL", "USER", "SystemRoot", "SYSTEMROOT", "PATHEXT", "COMSPEC", "WINDIR"];

type Pending = Mutex<HashMap<String, oneshot::Sender<Result<Value, McpError>>>>;

struct Inner {
    stdin: mpsc::UnboundedSender<String>,
    pending: Pending,
    connected: AtomicBool,
    next_id: AtomicU64,
    cwd: PathBuf,
    /// 서버의 `roots/list` 요청에 답하는가(tools-only 관리자는 답하지 않는다).
    roots: bool,
    on_notification: Option<NotificationHandler>,
    timeout_ms: f64,
}

impl Inner {
    fn fail_pending(&self) {
        let drained: Vec<_> = self.pending.lock().unwrap_or_else(|e| e.into_inner()).drain().collect();
        for (_, tx) in drained {
            let _ = tx.send(Err(McpError::failed()));
        }
    }

    fn handle(self: &Arc<Self>, message: Value) {
        if let Value::Array(items) = message {
            for item in items {
                self.handle(item);
            }
            return;
        }
        let method = message.get("method").and_then(Value::as_str).map(str::to_string);
        let id = message.get("id").filter(|v| !v.is_null()).cloned();
        match (method, id) {
            (Some(method), Some(id)) => {
                let outcome = handle_server_request(&method, &self.cwd, self.roots);
                let _ = self.stdin.send(response_line(&id, outcome));
            }
            (None, Some(id)) => {
                let key = match &id {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                let tx = self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
                let Some(tx) = tx else { return };
                let outcome = if let Some(error) = message.get("error") {
                    match (error.get("code").and_then(Value::as_i64), error.get("message").and_then(Value::as_str)) {
                        (Some(code), Some(text)) => Err(McpError::json_rpc(code, text, error.get("data").cloned())),
                        _ => Err(McpError::failed()),
                    }
                } else if let Some(result) = message.get("result") {
                    Ok(result.clone())
                } else {
                    Err(McpError::failed())
                };
                let _ = tx.send(outcome);
            }
            (Some(method), None) => {
                if let Some(handler) = &self.on_notification {
                    handler(&method, message.get("params").unwrap_or(&Value::Null));
                }
            }
            (None, None) => {}
        }
    }
}

pub struct StdioTransport {
    inner: Arc<Inner>,
    /// 닫기 신호: 쓰기 작업이 끝나며 stdin이 닫힌다(EOF).
    closer: Cancel,
    child: tokio::sync::Mutex<Option<Child>>,
    pid: Option<u32>,
}

pub struct StdioLaunch {
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub no_inherit_env: bool,
    pub cwd: PathBuf,
    pub timeout_ms: Option<f64>,
    pub roots: bool,
}

impl StdioTransport {
    pub fn connect(launch: StdioLaunch, on_notification: Option<NotificationHandler>) -> Result<Self, McpError> {
        let mut command = Command::new(&launch.command);
        command.args(&launch.args).current_dir(&launch.cwd);
        if launch.no_inherit_env {
            command.env_clear();
            for key in MINIMAL_ENV {
                if let Ok(value) = std::env::var(key) {
                    command.env(key, value);
                }
            }
        }
        for (key, value) in &launch.env {
            command.env(key, value);
        }
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true).process_group(0);
        let mut child = command.spawn().map_err(|e| McpError::msg(spawn_message(&launch.command, &e)))?;
        let pid = child.id();
        let (Some(mut stdin), Some(stdout), Some(mut stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
            return Err(McpError::failed());
        };
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let inner = Arc::new(Inner {
            stdin: tx,
            pending: Mutex::new(HashMap::new()),
            connected: AtomicBool::new(true),
            next_id: AtomicU64::new(1),
            cwd: launch.cwd.clone(),
            roots: launch.roots,
            on_notification,
            timeout_ms: launch.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS),
        });
        // 쓰기: 채널로 받은 줄을 차례로 stdin에 쓴다. 채널이 닫히면 stdin도 닫힌다.
        let closer = Cancel::new();
        let writer_closer = closer.clone();
        tokio::spawn(async move {
            loop {
                let line = tokio::select! {
                    l = rx.recv() => match l { Some(l) => l, None => break },
                    _ = writer_closer.cancelled() => {
                        // 닫기 전에 이미 줄 선 줄(마지막 알림 등)을 먼저 보낸다.
                        while let Ok(line) = rx.try_recv() {
                            if stdin.write_all(line.as_bytes()).await.is_err() {
                                break;
                            }
                        }
                        let _ = stdin.flush().await;
                        break;
                    }
                };
                if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
            }
        });
        tokio::spawn(async move {
            let mut sink = [0u8; 4096];
            while matches!(stderr.read(&mut sink).await, Ok(n) if n > 0) {}
        });
        let reader_inner = inner.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.trim().is_empty() {
                    continue;
                }
                // 깨진 줄은 건너뛴다(원본 "Skip malformed lines").
                if let Ok(message) = serde_json::from_str::<Value>(&line) {
                    reader_inner.handle(message);
                }
            }
            reader_inner.connected.store(false, Ordering::SeqCst);
            reader_inner.fail_pending();
        });
        Ok(Self { inner, closer, child: tokio::sync::Mutex::new(Some(child)), pid })
    }

    pub fn connected(&self) -> bool {
        self.inner.connected.load(Ordering::SeqCst)
    }

    pub async fn request(&self, method: &str, params: Value, cancel: &Cancel) -> Result<Value, McpError> {
        if !self.connected() {
            return Err(McpError::failed());
        }
        if cancel.is_cancelled() {
            return Err(McpError::Aborted);
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst).to_string();
        let (tx, rx) = oneshot::channel();
        self.inner.pending.lock().unwrap_or_else(|e| e.into_inner()).insert(id.clone(), tx);
        let line = format!("{}\n", json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        if self.inner.stdin.send(line).is_err() {
            self.inner.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            return Err(McpError::failed());
        }
        let timeout = Duration::from_secs_f64(self.inner.timeout_ms / 1000.0);
        let outcome = tokio::select! {
            r = rx => r.unwrap_or_else(|_| Err(McpError::failed())),
            _ = cancel.cancelled() => Err(McpError::Aborted),
            _ = tokio::time::sleep(timeout) => Err(McpError::msg(format!("Request timeout after {}ms", fmt_ms(self.inner.timeout_ms)))),
        };
        if outcome.is_err() {
            self.inner.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        }
        outcome
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        if !self.connected() {
            return Err(McpError::failed());
        }
        let line = format!("{}\n", json!({"jsonrpc": "2.0", "method": method, "params": params}));
        self.inner.stdin.send(line).map_err(|_| McpError::failed())
    }

    /// stdin을 닫고 1초 기다린 뒤 프로세스 그룹을 종료시킨다.
    pub async fn close(&self) {
        self.inner.connected.store(false, Ordering::SeqCst);
        self.inner.fail_pending();
        let Some(mut child) = self.child.lock().await.take() else { return };
        self.closer.cancel();
        if tokio::time::timeout(CLOSE_WAIT, child.wait()).await.is_ok() {
            return;
        }
        self.signal_group(libc::SIGTERM);
        if tokio::time::timeout(Duration::from_millis(300), child.wait()).await.is_err() {
            self.signal_group(libc::SIGKILL);
            let _ = child.kill().await;
        }
    }

    fn signal_group(&self, signal: i32) {
        if let Some(pid) = self.pid {
            // SAFETY: 우리가 만든 프로세스 그룹에 신호를 보낼 뿐이다.
            unsafe {
                libc::kill(-(pid as i32), signal);
            }
        }
    }
}

fn fmt_ms(ms: f64) -> String {
    if ms.fract() == 0.0 { format!("{}", ms as i64) } else { format!("{ms}") }
}

fn spawn_message(command: &str, error: &std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::NotFound {
        format!("Executable not found in $PATH: \"{command}\"")
    } else {
        error.to_string()
    }
}

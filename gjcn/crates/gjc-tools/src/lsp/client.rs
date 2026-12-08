//! LSP 클라이언트: 서버 프로세스를 띄우고 JSON-RPC로 대화한다(원본 `lsp/client.ts`).
//!
//! # 미구현
//! - 서버 비정상 종료 때의 충돌 보고서(`writeCrashReport`·`formatCrashDiagnosticNotice`): 오류 글에 stderr 꼬리만 싣는다.
//! - 프로세스 소유자(`spawnOwnedProcess`) 계약: 부모가 죽으면 자식이 죽도록(`PR_SET_PDEATHSIG`) 하고, 종료 때 [`shutdown_all`]을 부른다.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{oneshot, watch};

use super::config::ServerConfig;
use super::edits::apply_workspace_edit;
use super::sig::{LspErr, R, Sig};
use super::utils::{Diagnostic, file_to_uri};

const TRANSPORT_CLOSED: &str = "LSP transport closed";
/// 워밍업 initialize 제한(원본 `WARMUP_TIMEOUT_MS`).
pub const WARMUP_TIMEOUT_MS: u64 = 5000;
/// 원본 `OPEN_FILE_IDLE_MS`: 이 시간 동안 gjc 작업이 쓰지 않은 열린 문서는 다음 didOpen 전에 닫는다(5분).
pub const OPEN_FILE_IDLE_MS: u64 = 5 * 60 * 1000;
const PROJECT_LOAD_TIMEOUT_MS: u64 = 15_000;
const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 30_000;

pub struct OpenFile {
    pub version: i64,
    pub language_id: String,
    /// 원본 `lastUsedAt`: 이 문서를 마지막으로 쓴 시각.
    pub last_used_at: Instant,
}

pub struct Published {
    pub diagnostics: Vec<Diagnostic>,
    pub version: Option<i64>,
}

type Pending = oneshot::Sender<Result<Value, String>>;

/// 서버 하나와의 연결.
pub struct LspClient {
    /// 캐시 키 `명령:cwd`(원본 `client.name`).
    pub name: String,
    pub cwd: PathBuf,
    pub config: ServerConfig,
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    pid: u32,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, (String, Pending)>>,
    pub diagnostics: Mutex<HashMap<String, Published>>,
    pub diagnostics_version: AtomicU64,
    pub open_files: Mutex<HashMap<String, OpenFile>>,
    pub server_capabilities: Mutex<Option<Value>>,
    active_progress: Mutex<HashSet<String>>,
    project_loaded: watch::Sender<bool>,
    last_activity: Mutex<Instant>,
    closed: Mutex<Option<String>>,
    exited: AtomicBool,
    exited_tx: watch::Sender<bool>,
    exit_code: Mutex<Option<i32>>,
    stderr_tail: Mutex<String>,
    shutting_down: AtomicBool,
}

static CLIENTS: LazyLock<Mutex<HashMap<String, Arc<LspClient>>>> = LazyLock::new(Mutex::default);
static CREATE_LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = LazyLock::new(Mutex::default);
static FILE_LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = LazyLock::new(Mutex::default);
static IDLE_TIMEOUT_MS: Mutex<Option<f64>> = Mutex::new(None);
static IDLE_CHECKER: AtomicBool = AtomicBool::new(false);

fn client_capabilities() -> Value {
    let kinds: Vec<u32> = (1..=26).collect();
    json!({
        "textDocument": {
            "synchronization": {"didSave": true, "dynamicRegistration": false, "willSave": false, "willSaveWaitUntil": false},
            "hover": {"contentFormat": ["markdown", "plaintext"], "dynamicRegistration": false},
            "definition": {"dynamicRegistration": false, "linkSupport": true},
            "typeDefinition": {"dynamicRegistration": false, "linkSupport": true},
            "implementation": {"dynamicRegistration": false, "linkSupport": true},
            "references": {"dynamicRegistration": false},
            "documentSymbol": {"dynamicRegistration": false, "hierarchicalDocumentSymbolSupport": true, "symbolKind": {"valueSet": kinds}},
            "rename": {"dynamicRegistration": false, "prepareSupport": true},
            "codeAction": {
                "dynamicRegistration": false,
                "codeActionLiteralSupport": {"codeActionKind": {"valueSet": ["quickfix", "refactor", "refactor.extract", "refactor.inline", "refactor.rewrite", "source", "source.organizeImports", "source.fixAll"]}},
                "resolveSupport": {"properties": ["edit"]}
            },
            "formatting": {"dynamicRegistration": false},
            "rangeFormatting": {"dynamicRegistration": false},
            "publishDiagnostics": {"relatedInformation": true, "versionSupport": true, "tagSupport": {"valueSet": [1, 2]}, "codeDescriptionSupport": true, "dataSupport": true}
        },
        "window": {"workDoneProgress": true},
        "workspace": {
            "applyEdit": true,
            "workspaceEdit": {"documentChanges": true, "resourceOperations": ["create", "rename", "delete"], "failureHandling": "textOnlyTransactional"},
            "configuration": true,
            "symbol": {"dynamicRegistration": false, "symbolKind": {"valueSet": kinds}},
            "fileOperations": {"dynamicRegistration": false, "willCreate": false, "didCreate": false, "willRename": true, "didRename": true, "willDelete": false, "didDelete": false}
        },
        "experimental": {"snippetTextEdit": true}
    })
}

impl LspClient {
    pub fn touch(&self) {
        *self.last_activity.lock().expect("락") = Instant::now();
    }

    fn closed_error(&self) -> Option<String> {
        self.closed.lock().expect("락").clone()
    }

    pub fn is_dead(&self) -> bool {
        self.exited.load(Ordering::SeqCst) || self.shutting_down.load(Ordering::SeqCst)
    }

    fn resolve_project_loaded(&self) {
        self.project_loaded.send_replace(true);
    }

    fn reject_pending(&self, message: &str) {
        let drained: Vec<_> = self.pending.lock().expect("락").drain().collect();
        for (_, (_, tx)) in drained {
            let _ = tx.send(Err(message.to_string()));
        }
    }

    /// 전송이 닫혔음을 한 번만 기록하고 보류 요청을 모두 실패시킨다(원본 `terminalizeTransport`).
    fn terminalize(self: &Arc<Self>) -> String {
        let mut closed = self.closed.lock().expect("락");
        if let Some(e) = closed.as_ref() {
            return e.clone();
        }
        *closed = Some(TRANSPORT_CLOSED.to_string());
        drop(closed);
        delete_cached(&self.name, self);
        self.resolve_project_loaded();
        self.reject_pending(TRANSPORT_CLOSED);
        TRANSPORT_CLOSED.to_string()
    }

    async fn write_message(self: &Arc<Self>, message: &Value) -> Result<(), String> {
        if let Some(e) = self.closed_error() {
            return Err(e);
        }
        let content = serde_json::to_string(message).map_err(|e| e.to_string())?;
        let framed = format!("Content-Length: {}\r\n\r\n{content}", content.len());
        let mut guard = self.stdin.lock().await;
        let Some(stdin) = guard.as_mut() else { return Err(self.terminalize()) };
        let res = async {
            stdin.write_all(framed.as_bytes()).await?;
            stdin.flush().await
        }
        .await;
        drop(guard);
        match res {
            Ok(()) => Ok(()),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset) => Err(self.terminalize()),
            Err(e) => Err(e.to_string()),
        }
    }
}

fn delete_cached(key: &str, client: &Arc<LspClient>) {
    let mut clients = CLIENTS.lock().expect("락");
    if clients.get(key).is_some_and(|c| Arc::ptr_eq(c, client)) {
        clients.remove(key);
    }
}

/// 원본 `setIdleTimeout`.
pub fn set_idle_timeout(ms: Option<f64>) {
    *IDLE_TIMEOUT_MS.lock().expect("락") = ms;
    if ms.is_some_and(|m| m > 0.0) && !IDLE_CHECKER.swap(true, Ordering::SeqCst) {
        tokio::spawn(async {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                let Some(limit) = *IDLE_TIMEOUT_MS.lock().expect("락") else {
                    IDLE_CHECKER.store(false, Ordering::SeqCst);
                    return;
                };
                let idle: Vec<String> = CLIENTS
                    .lock()
                    .expect("락")
                    .iter()
                    .filter(|(_, c)| c.last_activity.lock().expect("락").elapsed().as_millis() as f64 > limit)
                    .map(|(k, _)| k.clone())
                    .collect();
                for key in idle {
                    shutdown_client(&key).await;
                }
            }
        });
    }
}

// =============================================================================
// 읽기 루프
// =============================================================================

async fn read_message(reader: &mut BufReader<tokio::process::ChildStdout>) -> Option<Value> {
    // 헤더(`\r\n\r\n`까지)를 읽고 `Content-Length`만큼 본문을 읽는다.
    let mut header = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        if reader.read(&mut byte).await.ok()? == 0 {
            return None;
        }
        header.push(byte[0]);
        if header.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&header).to_string();
    let len = text.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok())?
    })?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await.ok()?;
    serde_json::from_slice(&body).ok()
}

async fn reader_loop(client: Arc<LspClient>, stdout: tokio::process::ChildStdout) {
    let mut reader = BufReader::new(stdout);
    while let Some(message) = read_message(&mut reader).await {
        handle_message(&client, message).await;
    }
}

async fn handle_message(client: &Arc<LspClient>, message: Value) {
    let method = message.get("method").and_then(Value::as_str).map(str::to_string);
    if let Some(id) = message.get("id").filter(|v| !v.is_null()) {
        let pending = id.as_u64().and_then(|i| client.pending.lock().expect("락").remove(&i));
        if let Some((_, tx)) = pending {
            let _ = match message.get("error").filter(|e| !e.is_null()) {
                Some(e) => tx.send(Err(format!("LSP error: {}", e.get("message").map(super::utils::js_string).unwrap_or_default()))),
                None => tx.send(Ok(message.get("result").cloned().unwrap_or(Value::Null))),
            };
        } else if let Some(method) = method {
            handle_server_request(client, id.clone(), &method, message.get("params").cloned().unwrap_or(Value::Null)).await;
        }
        return;
    }
    let Some(method) = method else { return };
    let params = message.get("params").filter(|p| !p.is_null());
    match (method.as_str(), params) {
        ("textDocument/publishDiagnostics", Some(p)) => {
            let uri = p.get("uri").and_then(Value::as_str).unwrap_or_default().to_string();
            let diagnostics = p.get("diagnostics").and_then(Value::as_array).map(|a| a.iter().filter_map(Diagnostic::from_value).collect()).unwrap_or_default();
            let version = p.get("version").and_then(Value::as_i64);
            client.diagnostics.lock().expect("락").insert(uri, Published { diagnostics, version });
            client.diagnostics_version.fetch_add(1, Ordering::SeqCst);
        }
        ("$/progress", Some(p)) => {
            let token = p.get("token").map(|t| t.to_string()).unwrap_or_default();
            match p.pointer("/value/kind").and_then(Value::as_str) {
                Some("begin") => {
                    client.active_progress.lock().expect("락").insert(token);
                }
                Some("end") => {
                    let mut active = client.active_progress.lock().expect("락");
                    active.remove(&token);
                    if active.is_empty() {
                        drop(active);
                        client.resolve_project_loaded();
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
}

async fn handle_server_request(client: &Arc<LspClient>, id: Value, method: &str, params: Value) {
    let result: Result<Value, (i64, String)> = match method {
        "workspace/configuration" => {
            let items = params.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
            Ok(Value::Array(
                items
                    .iter()
                    .map(|i| {
                        let section = i.get("section").and_then(Value::as_str).unwrap_or_default();
                        client.config.settings.as_ref().and_then(|s| s.get(section)).cloned().unwrap_or_else(|| json!({}))
                    })
                    .collect(),
            ))
        }
        "workspace/applyEdit" => Ok(match params.get("edit").filter(|e| !e.is_null()) {
            None => json!({"applied": false, "failureReason": "No edit provided"}),
            Some(edit) => match apply_workspace_edit(edit, &client.cwd) {
                Ok(_) => json!({"applied": true}),
                Err(e) => json!({"applied": false, "failureReason": format!("Error: {e}")}),
            },
        }),
        "window/workDoneProgress/create" => Ok(Value::Null),
        other => Err((-32601, format!("Method not found: {other}"))),
    };
    // 원본은 숫자 id에만 응답한다.
    if !id.is_number() {
        return;
    }
    let response = match result {
        Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
        Err((code, message)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
    };
    let _ = client.write_message(&response).await;
}

// =============================================================================
// 요청·알림
// =============================================================================

/// 요청을 보내고 응답을 기다린다(원본 `sendRequest`). `timeout_ms` 기본 30초.
pub async fn send_request(client: &Arc<LspClient>, method: &str, params: Value, sig: Option<&Sig>, timeout_ms: Option<u64>) -> R<Value> {
    if let Some(e) = client.closed_error() {
        return Err(LspErr::Msg(e));
    }
    super::sig::check(sig)?;
    let id = client.next_id.fetch_add(1, Ordering::SeqCst) + 1;
    client.touch();
    let (tx, rx) = oneshot::channel();
    client.pending.lock().expect("락").insert(id, (method.to_string(), tx));
    let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    if let Err(e) = client.write_message(&request).await {
        client.pending.lock().expect("락").remove(&id);
        return Err(LspErr::Msg(e));
    }
    let timeout = Duration::from_millis(timeout_ms.unwrap_or(DEFAULT_REQUEST_TIMEOUT_MS));
    let aborted = async {
        match sig {
            Some(s) => s.aborted().await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        res = rx => match res {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(LspErr::Msg(e)),
            Err(_) => Err(LspErr::Msg("LSP connection closed".to_string())),
        },
        () = tokio::time::sleep(timeout) => {
            client.pending.lock().expect("락").remove(&id);
            Err(LspErr::Msg(format!("LSP request {method} timed out after {}ms", timeout.as_millis())))
        }
        () = aborted => {
            client.pending.lock().expect("락").remove(&id);
            let _ = send_notification(client, "$/cancelRequest", json!({"id": id})).await;
            Err(LspErr::Abort)
        }
    }
}

/// 응답이 없는 알림(원본 `sendNotification`).
pub async fn send_notification(client: &Arc<LspClient>, method: &str, params: Value) -> R<()> {
    client.touch();
    match client.write_message(&json!({"jsonrpc": "2.0", "method": method, "params": params})).await {
        Ok(()) => Ok(()),
        Err(e) if e == TRANSPORT_CLOSED => Ok(()),
        Err(e) => Err(LspErr::Msg(e)),
    }
}

pub fn lock_for(map: &Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>, key: &str) -> Arc<tokio::sync::Mutex<()>> {
    map.lock().expect("락").entry(key.to_string()).or_default().clone()
}

pub fn file_lock(client: &LspClient, uri: &str) -> Arc<tokio::sync::Mutex<()>> {
    lock_for(&FILE_LOCKS, &format!("{}:{uri}", client.name))
}

/// 이 URI에 진행 중인 열기·동기화·새로고침 잠금이 잡혀 있는지 검사한다(원본 `fileOperationLocks.has`).
pub fn is_file_operation_in_flight(client: &LspClient, uri: &str) -> bool {
    let key = format!("{}:{uri}", client.name);
    let lock = FILE_LOCKS.lock().expect("락").get(&key).cloned();
    lock.is_some_and(|m| m.try_lock().is_err())
}

// =============================================================================
// 생성·종료
// =============================================================================

fn spawn_server(command: &str, args: &[String], env: &[(String, String)], cwd: &Path) -> std::io::Result<Child> {
    let mut cmd = tokio::process::Command::new(command);
    cmd.args(args).current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    for (k, v) in env {
        cmd.env(k, v);
    }
    #[cfg(target_os = "linux")]
    // SAFETY: fork 뒤 exec 전에 `prctl`만 부른다(비동기 신호 안전). 부모가 죽으면 자식도 죽게 한다.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
    cmd.spawn()
}

/// 원본 `getOrCreateClient`.
pub async fn get_or_create_client(config: &ServerConfig, cwd: &Path, init_timeout_ms: Option<u64>) -> R<Arc<LspClient>> {
    let key = format!("{}:{}", config.command, cwd.display());
    let lock = lock_for(&CREATE_LOCKS, &key);
    let _guard = lock.lock().await;
    if let Some(existing) = CLIENTS.lock().expect("락").get(&key).cloned() {
        if !existing.is_dead() {
            existing.touch();
            return Ok(existing);
        }
        delete_cached(&key, &existing);
    }
    let base_command = config.resolved_command.clone().unwrap_or_else(|| config.command.clone());
    let base_args = config.args.clone().unwrap_or_default();
    let (command, args, env) = if super::lspmux::is_supported(&base_command) {
        super::lspmux::get_command(&base_command, &base_args, cwd).await
    } else {
        (base_command, base_args, Vec::new())
    };
    let mut child = spawn_server(&command, &args, &env, cwd).map_err(|e| LspErr::Msg(format!("Failed to spawn {command}: {e}")))?;
    let stdout = child.stdout.take().expect("stdout 파이프");
    let stderr = child.stderr.take().expect("stderr 파이프");
    let (loaded_tx, _) = watch::channel(false);
    let (exited_tx, _) = watch::channel(false);
    let client = Arc::new(LspClient {
        name: key.clone(),
        cwd: cwd.to_path_buf(),
        config: config.clone(),
        stdin: tokio::sync::Mutex::new(child.stdin.take()),
        pid: child.id().unwrap_or(0),
        next_id: AtomicU64::new(0),
        pending: Mutex::default(),
        diagnostics: Mutex::default(),
        diagnostics_version: AtomicU64::new(0),
        open_files: Mutex::default(),
        server_capabilities: Mutex::new(None),
        active_progress: Mutex::default(),
        project_loaded: loaded_tx,
        last_activity: Mutex::new(Instant::now()),
        closed: Mutex::new(None),
        exited: AtomicBool::new(false),
        exited_tx,
        exit_code: Mutex::new(None),
        stderr_tail: Mutex::default(),
        shutting_down: AtomicBool::new(false),
    });
    // 서버가 진행 토큰을 쓰지 않아도 15초 뒤에는 로딩 끝으로 본다.
    let c = client.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(PROJECT_LOAD_TIMEOUT_MS)).await;
        c.resolve_project_loaded();
    });
    let c = client.clone();
    tokio::spawn(async move {
        let mut stderr = stderr;
        let mut buf = [0u8; 4096];
        while let Ok(n) = stderr.read(&mut buf).await {
            if n == 0 {
                break;
            }
            let mut tail = c.stderr_tail.lock().expect("락");
            tail.push_str(&String::from_utf8_lossy(&buf[..n]));
            if tail.len() > 16 * 1024 {
                let cut = tail.len() - 8 * 1024;
                let at = (cut..tail.len()).find(|i| tail.is_char_boundary(*i)).unwrap_or(tail.len());
                tail.drain(..at);
            }
        }
    });
    let c = client.clone();
    let wait_key = key.clone();
    tokio::spawn(async move {
        let status = child.wait().await;
        *c.exit_code.lock().expect("락") = status.ok().and_then(|s| s.code());
        c.exited.store(true, Ordering::SeqCst);
        c.exited_tx.send_replace(true);
        delete_cached(&wait_key, &c);
        c.resolve_project_loaded();
        // 서버가 죽었으니 끝나지 않은 요청은 영영 오지 않는다.
        if !c.pending.lock().expect("락").is_empty() {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let stderr = strip_log_lines(&c.stderr_tail.lock().expect("락"));
            let code = c.exit_code.lock().expect("락").map_or("null".to_string(), |c| c.to_string());
            let msg = if stderr.is_empty() { format!("LSP server exited unexpectedly (code {code})") } else { format!("LSP server exited (code {code}): {stderr}") };
            c.reject_pending(&msg);
        }
    });
    tokio::spawn(reader_loop(client.clone(), stdout));

    let init = async {
        let root = file_to_uri(cwd);
        let name = cwd.to_string_lossy().rsplit('/').next().filter(|s| !s.is_empty()).unwrap_or("workspace").to_string();
        let params = json!({
            "processId": std::process::id(),
            "rootUri": root,
            "rootPath": cwd.to_string_lossy(),
            "capabilities": client_capabilities(),
            "initializationOptions": config.init_options.clone().unwrap_or_else(|| json!({})),
            "workspaceFolders": [{"uri": root, "name": name}],
        });
        let result = send_request(&client, "initialize", params, None, init_timeout_ms).await?;
        if result.is_null() {
            return Err(LspErr::Msg("Failed to initialize LSP: no response".to_string()));
        }
        *client.server_capabilities.lock().expect("락") = result.get("capabilities").cloned();
        send_notification(&client, "initialized", json!({})).await?;
        if let Some(e) = client.closed_error() {
            return Err(LspErr::Msg(e));
        }
        Ok(())
    };
    match init.await {
        Ok(()) => {
            CLIENTS.lock().expect("락").insert(key, client.clone());
            Ok(client)
        }
        Err(e) => {
            shutdown_instance(&client).await;
            Err(e)
        }
    }
}

fn strip_log_lines(stderr: &str) -> String {
    let re = regex::Regex::new(r"^\[\d{2}:\d{2}:\d{2} (?:INF|DBG|VRB)\]").expect("정규식");
    stderr.trim().split('\n').filter(|l| !re.is_match(l)).collect::<Vec<_>>().join("\n").trim().to_string()
}

fn signal(pid: u32, sig: i32) {
    if pid != 0 {
        // SAFETY: 우리가 띄운 서버 프로세스에만 보낸다.
        unsafe { libc::kill(pid as i32, sig) };
    }
}

async fn shutdown_instance(client: &Arc<LspClient>) {
    client.shutting_down.store(true, Ordering::SeqCst);
    client.reject_pending("LSP client shutdown");
    // 원본 LSP 종료 순서: `shutdown` 요청 뒤에 `exit` 알림을 보내 서버가 스스로 종료하게 하고,
    // 마감 안에 끝나지 않았을 때만 SIGTERM/SIGKILL로 정리한다.
    let mut exited_rx = client.exited_tx.subscribe();
    let graceful = async {
        let _ = send_request(client, "shutdown", Value::Null, None, Some(5_000)).await;
        let _ = send_notification(client, "exit", Value::Null).await;
        let _ = exited_rx.wait_for(|v| *v).await;
    };
    let _ = tokio::time::timeout(Duration::from_secs(5), graceful).await;
    if client.exited.load(Ordering::SeqCst) {
        return;
    }
    signal(client.pid, libc::SIGTERM);
    let _ = tokio::time::timeout(Duration::from_secs(1), exited_rx.wait_for(|v| *v)).await;
    if !client.exited.load(Ordering::SeqCst) {
        signal(client.pid, libc::SIGKILL);
    }
}

/// 원본 `shutdownClient`.
pub async fn shutdown_client(key: &str) {
    let client = CLIENTS.lock().expect("락").remove(key);
    if let Some(c) = client {
        shutdown_instance(&c).await;
    }
}

/// 원본 `shutdownAll`.
pub async fn shutdown_all() {
    let all: Vec<_> = CLIENTS.lock().expect("락").drain().map(|(_, c)| c).collect();
    for c in all {
        shutdown_instance(&c).await;
    }
}

/// 서버 프로세스 번호(시험·종료 정리용).
pub fn pid_of(client: &LspClient) -> u32 {
    client.pid
}

/// 프로젝트 로딩이 끝나기를 기다린다(원본 `waitForProjectLoaded`). 신호가 서면 바로 돌아온다.
pub async fn wait_for_project_loaded(client: &LspClient, sig: Option<&Sig>) {
    if sig.is_some_and(Sig::is_aborted) {
        return;
    }
    let mut rx = client.project_loaded.subscribe();
    let wait = async {
        let _ = rx.wait_for(|v| *v).await;
    };
    match sig {
        Some(s) => {
            let _ = s.run(wait).await;
        }
        None => wait.await,
    }
}

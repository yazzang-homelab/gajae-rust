//! DAP 세션 관리자(원본 `dap/session.ts`): 활성 세션 하나, 중단점 장부, 중단 이벤트 대기, runInTerminal 역요청.
//!
//! 어댑터가 준 본문(스택 프레임·변수·모듈 등)은 `serde_json::Value` 그대로 두고, 세션 요약(`DapSessionSummary`)만 원본 키 순서로 만든다.
//!
//! # 미구현
//! - `startDebugging` 역요청은 원본처럼 `{}`로 답할 뿐 자식 세션을 만들지 않는다(원본도 로그만 남긴다).
//! - 함수 중단점·명령 중단점 정렬의 `localeCompare`는 ICU 대신 간이 비교(대소문자 무시 1차, 소문자 우선 3차)다.
//! - 어댑터 크래시 보고서(`dap_client.rs` 참고).

use std::cmp::Ordering as Cmp;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::watch;

use crate::dap_client::{DapClient, OwnedProc, Sig, drain, spawn_owned, until_aborted};
use crate::dap_config::ResolvedAdapter;

const IDLE_TIMEOUT_MS: i64 = 10 * 60 * 1000;
const CLEANUP_INTERVAL: Duration = Duration::from_secs(30);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const MAX_OUTPUT_BYTES: usize = 128 * 1024;
const STOP_CAPTURE_TIMEOUT_MS: f64 = 5_000.0;

type R<T> = Result<T, String>;

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// JS `new Date(ms).toISOString()`.
fn iso(ms: i64) -> String {
    let (days, rem) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z", rem / 3_600_000, rem / 60_000 % 60, rem / 1000 % 60, rem % 1000)
}

/// 간이 `localeCompare`: 글자별로 구두점 < 숫자 < 글자 순, 대소문자는 무시해 비교하고 같으면 소문자가 앞선다.
fn locale_compare(a: &str, b: &str) -> Cmp {
    let primary = |c: char| {
        let class = if c.is_alphabetic() { 2 } else if c.is_numeric() { 1 } else { 0 };
        (class, c.to_lowercase().next().unwrap_or(c))
    };
    let (ka, kb): (Vec<_>, Vec<_>) = (a.chars().map(primary).collect(), b.chars().map(primary).collect());
    ka.cmp(&kb).then_with(|| {
        a.chars().zip(b.chars()).find(|(x, y)| x != y).map(|(x, y)| y.is_lowercase().cmp(&x.is_lowercase())).unwrap_or(Cmp::Equal)
    })
}

#[derive(Default, Clone)]
struct Stop {
    thread_id: Option<Value>,
    reason: Option<Value>,
    description: Option<Value>,
    text: Option<Value>,
    frame_id: Option<Value>,
    frame_name: Option<Value>,
    instruction_pointer_reference: Option<Value>,
    source: Option<Value>,
    line: Option<Value>,
    column: Option<Value>,
}

struct St {
    status: String,
    launched_at: i64,
    last_used_at: i64,
    /// 파일별 중단점 기록(삽입 순서 유지).
    breakpoints: Vec<(String, Vec<Value>)>,
    function_breakpoints: Vec<Value>,
    instruction_breakpoints: Vec<Value>,
    data_breakpoints: Vec<Value>,
    output: String,
    output_bytes: usize,
    output_truncated: bool,
    stop: Stop,
    threads: Vec<Value>,
    last_stack_frames: Vec<Value>,
    exit_code: Option<Value>,
    capabilities: Option<Value>,
    initialized_seen: bool,
    needs_configuration_done: bool,
    configuration_done_sent: bool,
}

pub struct Session {
    id: String,
    adapter: ResolvedAdapter,
    cwd: String,
    program: Option<String>,
    workspace: PathBuf,
    client: DapClient,
    st: Arc<Mutex<St>>,
    closing: AtomicBool,
    disposed: AtomicBool,
    inflight_terminal: watch::Sender<usize>,
    run_in_terminal: Mutex<Vec<Arc<OwnedProc>>>,
}

/// 요약 값의 필드(undefined인 필드는 빼는 JS 직렬화와 같게 `Some`만 넣는다).
fn put(map: &mut Map<String, Value>, key: &str, v: &Option<Value>) {
    if let Some(v) = v {
        map.insert(key.to_string(), v.clone());
    }
}

fn nullish(v: &Option<Value>) -> bool {
    matches!(v, None | Some(Value::Null))
}

fn build_summary(s: &Session) -> Value {
    let st = s.st.lock().unwrap_or_else(|e| e.into_inner());
    let mut m = Map::new();
    m.insert("id".into(), json!(s.id));
    m.insert("adapter".into(), json!(s.adapter.name));
    m.insert("cwd".into(), json!(s.cwd));
    if let Some(p) = &s.program {
        m.insert("program".into(), json!(p));
    }
    m.insert("status".into(), json!(st.status));
    m.insert("launchedAt".into(), json!(iso(st.launched_at)));
    m.insert("lastUsedAt".into(), json!(iso(st.last_used_at)));
    put(&mut m, "threadId", &st.stop.thread_id);
    put(&mut m, "frameId", &st.stop.frame_id);
    put(&mut m, "stopReason", &st.stop.reason);
    let description = if nullish(&st.stop.description) { st.stop.text.clone() } else { st.stop.description.clone() };
    put(&mut m, "stopDescription", &description);
    put(&mut m, "frameName", &st.stop.frame_name);
    put(&mut m, "instructionPointerReference", &st.stop.instruction_pointer_reference);
    put(&mut m, "source", &st.stop.source);
    put(&mut m, "line", &st.stop.line);
    put(&mut m, "column", &st.stop.column);
    m.insert("breakpointFiles".into(), json!(st.breakpoints.len()));
    m.insert("breakpointCount".into(), json!(st.breakpoints.iter().map(|(_, v)| v.len()).sum::<usize>()));
    m.insert("functionBreakpointCount".into(), json!(st.function_breakpoints.len()));
    m.insert("outputBytes".into(), json!(st.output_bytes));
    m.insert("outputTruncated".into(), json!(st.output_truncated));
    put(&mut m, "exitCode", &st.exit_code);
    m.insert("needsConfigurationDone".into(), json!(st.needs_configuration_done && !st.configuration_done_sent));
    Value::Object(m)
}

/// 원본 `truncateOutput`: 128 KiB를 넘으면 앞에서 1024 UTF-16 단위씩 잘라 낸다.
fn append_output(st: &mut St, output: &str) {
    if output.is_empty() {
        return;
    }
    st.output.push_str(output);
    st.output_bytes += output.len();
    while st.output.len() > MAX_OUTPUT_BYTES {
        let units: Vec<u16> = st.output.encode_utf16().collect();
        st.output = String::from_utf16_lossy(&units[1024.min(units.len())..]);
        st.output_truncated = true;
    }
}

fn lock(st: &Arc<Mutex<St>>) -> std::sync::MutexGuard<'_, St> {
    st.lock().unwrap_or_else(|e| e.into_inner())
}

/// `{key: v}`에 값이 있을 때만 키를 넣는다.
fn with(mut m: Map<String, Value>, key: &str, v: Option<Value>) -> Map<String, Value> {
    if let Some(v) = v {
        m.insert(key.to_string(), v);
    }
    m
}

fn opt_str(v: &Option<String>) -> Option<Value> {
    v.as_ref().map(|s| json!(s))
}

fn num(v: Option<f64>) -> Option<Value> {
    v.map(|n| if n.fract() == 0.0 && n.abs() < 9e15 { json!(n as i64) } else { json!(n) })
}

#[derive(Default)]
pub struct SessionManager {
    state: Mutex<ManagerState>,
    cleanup_started: AtomicBool,
}

#[derive(Default)]
struct ManagerState {
    sessions: Vec<(String, Arc<Session>)>,
    active: Option<String>,
    next_id: u64,
}

pub fn manager() -> &'static SessionManager {
    static M: OnceLock<SessionManager> = OnceLock::new();
    M.get_or_init(SessionManager::default)
}

pub struct LaunchOptions {
    pub adapter: ResolvedAdapter,
    pub program: Option<String>,
    pub args: Option<Vec<String>>,
    pub cwd: String,
    pub workspace: String,
    pub pid: Option<f64>,
    pub port: Option<f64>,
    pub host: Option<String>,
}

pub struct ContinueOutcome {
    pub snapshot: Value,
    pub state: &'static str,
    pub timed_out: bool,
}

fn initialize_arguments(adapter: &ResolvedAdapter) -> Value {
    json!({
        "clientID": "gjc", "clientName": "Gajae Code", "adapterID": adapter.name, "locale": "en-US",
        "linesStartAt1": true, "columnsStartAt1": true, "pathFormat": "path",
        "supportsRunInTerminalRequest": true, "supportsStartDebuggingRequest": true,
        "supportsMemoryReferences": true, "supportsVariableType": true, "supportsInvalidatedEvent": true,
    })
}

fn combine_start_errors(command: &str, start: &str, configuration: &str) -> String {
    if start == configuration {
        start.to_string()
    } else {
        format!("DAP {command} failed: {start}\nDAP configurationDone also failed: {configuration}")
    }
}

/// 원본 `canonicalizeRunInTerminalCwd`: 아직 없는 끝 가지를 건너뛰며 실제 경로를 찾는다.
fn canonicalize_cwd(absolute: &Path) -> R<PathBuf> {
    match std::fs::canonicalize(absolute) {
        Ok(p) => return Ok(p),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
        Err(_) => {}
    }
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = absolute.to_path_buf();
    loop {
        let Some(parent) = cursor.parent().map(Path::to_path_buf) else { return Err("runInTerminal cwd escapes the workspace".into()) };
        if let Some(name) = cursor.file_name() {
            missing.insert(0, name.to_os_string());
        }
        cursor = parent;
        match std::fs::canonicalize(&cursor) {
            Ok(real) => return Ok(missing.iter().fold(real, |acc, m| acc.join(m))),
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
            Err(_) => {}
        }
    }
}

fn cwd_escapes_workspace(root: &Path, candidate: &Path) -> bool {
    candidate.strip_prefix(root).is_err()
}

/// 검증한 cwd가 곧 띄우는 cwd다. 상대 경로는 작업 공간 기준으로 풀고 둘 다 실제 경로로 바꾼 뒤 포함 여부를 본다.
fn resolve_run_in_terminal_cwd(workspace: &Path, requested: Option<&str>) -> R<PathBuf> {
    if requested.is_some_and(|r| r.trim().is_empty()) {
        return Err("runInTerminal cwd escapes the workspace".into());
    }
    let root = std::fs::canonicalize(workspace).map_err(|e| e.to_string())?;
    let joined = match requested {
        Some(r) => crate::path_trust::resolve(&workspace.join(r)),
        None => crate::path_trust::resolve(workspace),
    };
    let candidate = canonicalize_cwd(&joined)?;
    if cwd_escapes_workspace(&root, &candidate) {
        return Err("runInTerminal cwd escapes the workspace".into());
    }
    Ok(candidate)
}

fn strip_status(st: &mut St, status: &str) {
    st.status = status.to_string();
}

impl SessionManager {
    fn active_or_null(&self) -> Option<Arc<Session>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let id = state.active.clone()?;
        let found = state.sessions.iter().find(|(i, _)| *i == id).map(|(_, s)| s.clone());
        if found.is_none() {
            state.active = None;
        }
        found
    }

    pub fn get_active_session(&self) -> Option<Value> {
        self.active_or_null().map(|s| build_summary(&s))
    }

    pub fn list_sessions(&self) -> Vec<Value> {
        let sessions: Vec<Arc<Session>> = self.state.lock().map(|s| s.sessions.iter().map(|(_, v)| v.clone()).collect()).unwrap_or_default();
        sessions.iter().map(|s| build_summary(s)).collect()
    }

    pub fn get_capabilities(&self) -> Option<Value> {
        self.active_or_null().and_then(|s| lock(&s.st).capabilities.clone())
    }

    fn touch_active(&self) -> R<Arc<Session>> {
        let s = self.active_or_null().ok_or("No active debug session. Launch or attach first.")?;
        let mut st = lock(&s.st);
        st.last_used_at = now_ms();
        if st.status != "terminated" && !s.client.is_alive() {
            st.status = "terminated".into();
        }
        drop(st);
        Ok(s)
    }

    fn start_cleanup(&'static self) {
        if self.cleanup_started.swap(true, Ordering::SeqCst) {
            return;
        }
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(CLEANUP_INTERVAL).await;
                let sessions: Vec<Arc<Session>> = self.state.lock().map(|s| s.sessions.iter().map(|(_, v)| v.clone()).collect()).unwrap_or_default();
                let now = now_ms();
                for s in sessions {
                    let (terminated, idle) = {
                        let st = lock(&s.st);
                        (st.status == "terminated", now - st.last_used_at > IDLE_TIMEOUT_MS)
                    };
                    if terminated || idle || !s.client.is_alive() {
                        self.dispose_session(&s).await;
                    }
                }
            }
        });
    }

    async fn ensure_launch_slot(&self) -> R<()> {
        let Some(active) = self.active_or_null() else { return Ok(()) };
        let terminated = lock(&active.st).status == "terminated";
        if terminated || !active.client.is_alive() {
            self.dispose_session(&active).await;
            return Ok(());
        }
        Err(format!("Debug session {} is still active. Terminate it before launching another.", active.id))
    }

    fn register_session(&'static self, client: DapClient, adapter: &ResolvedAdapter, cwd: &str, workspace: &str, program: Option<String>) -> Arc<Session> {
        let id = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.next_id += 1;
            format!("debug-{}", state.next_id)
        };
        let now = now_ms();
        let st = Arc::new(Mutex::new(St {
            status: "launching".into(),
            launched_at: now,
            last_used_at: now,
            breakpoints: Vec::new(),
            function_breakpoints: Vec::new(),
            instruction_breakpoints: Vec::new(),
            data_breakpoints: Vec::new(),
            output: String::new(),
            output_bytes: 0,
            output_truncated: false,
            stop: Stop::default(),
            threads: Vec::new(),
            last_stack_frames: Vec::new(),
            exit_code: None,
            capabilities: None,
            initialized_seen: false,
            needs_configuration_done: false,
            configuration_done_sent: false,
        }));
        let session = Arc::new(Session {
            id: id.clone(),
            adapter: adapter.clone(),
            cwd: cwd.to_string(),
            program,
            workspace: PathBuf::from(workspace),
            client: client.clone(),
            st: st.clone(),
            closing: AtomicBool::new(false),
            disposed: AtomicBool::new(false),
            inflight_terminal: watch::channel(0).0,
            run_in_terminal: Mutex::new(Vec::new()),
        });
        let weak: Weak<Session> = Arc::downgrade(&session);
        client.on_reverse_request("runInTerminal", move |raw| {
            let weak = weak.clone();
            Box::pin(async move {
                let session = weak.upgrade().ok_or("runInTerminal session is closed")?;
                self.run_in_terminal(&session, raw).await
            })
        });
        client.on_reverse_request("startDebugging", |_raw| Box::pin(async { Ok(json!({})) }));
        let s = st.clone();
        client.on_event("output", move |body| {
            let out = body.get("output").and_then(Value::as_str).unwrap_or("");
            append_output(&mut lock(&s), out);
        });
        let s = st.clone();
        client.on_event("initialized", move |_| {
            let mut st = lock(&s);
            st.initialized_seen = true;
            if !st.configuration_done_sent {
                st.status = "configuring".into();
            }
        });
        let s = st.clone();
        client.on_event("stopped", move |body| {
            let mut st = lock(&s);
            st.status = "stopped".into();
            let field = |k: &str| body.get(k).cloned();
            st.stop = Stop { thread_id: field("threadId"), reason: field("reason"), description: field("description"), text: field("text"), ..Stop::default() };
            st.last_stack_frames.clear();
        });
        let s = st.clone();
        client.on_event("continued", move |body| {
            let mut st = lock(&s);
            st.status = "running".into();
            st.stop = Stop { thread_id: body.get("threadId").cloned(), ..Stop::default() };
            st.last_stack_frames.clear();
        });
        let s = st.clone();
        client.on_event("exited", move |body| lock(&s).exit_code = body.get("exitCode").cloned());
        let s = st.clone();
        client.on_event("terminated", move |_| strip_status(&mut lock(&s), "terminated"));
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.sessions.push((id.clone(), session.clone()));
            state.active = Some(id);
        }
        let (hb_client, hb_st) = (client.clone(), st);
        tokio::spawn(async move {
            let exited = hb_client.exited();
            tokio::pin!(exited);
            loop {
                tokio::select! {
                    () = &mut exited => break,
                    () = tokio::time::sleep(HEARTBEAT_INTERVAL) => {
                        if !hb_client.is_alive() {
                            strip_status(&mut lock(&hb_st), "terminated");
                        }
                    }
                }
            }
        });
        session
    }

    /// 원본 `runInTerminal` 역요청 처리.
    async fn run_in_terminal(&self, session: &Arc<Session>, raw: Value) -> R<Value> {
        let cmd: Vec<String> = match raw.get("args").and_then(Value::as_array) {
            Some(a) if !a.is_empty() => a.iter().map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).collect(),
            _ => return Err("runInTerminal request did not include a command".into()),
        };
        if session.closing.load(Ordering::SeqCst) {
            return Err("runInTerminal session is closed".into());
        }
        session.inflight_terminal.send_modify(|n| *n += 1);
        let result = self.run_in_terminal_inner(session, &raw, &cmd).await;
        session.inflight_terminal.send_modify(|n| *n = n.saturating_sub(1));
        result
    }

    async fn run_in_terminal_inner(&self, session: &Arc<Session>, raw: &Value, cmd: &[String]) -> R<Value> {
        let closed = || session.closing.load(Ordering::SeqCst);
        if closed() {
            return Err("runInTerminal session is closed".into());
        }
        let env: Vec<(String, String)> = raw
            .get("env")
            .and_then(Value::as_object)
            .map(|o| o.iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.clone(), v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))).collect())
            .unwrap_or_default();
        let requested = raw.get("cwd").and_then(Value::as_str).map(str::to_string);
        let requested = requested.as_deref().unwrap_or(&session.cwd);
        let cwd = resolve_run_in_terminal_cwd(&session.workspace, Some(requested))?;
        let registered = || self.state.lock().map(|s| s.sessions.iter().any(|(i, _)| *i == session.id)).unwrap_or(false);
        if closed() || !registered() {
            return Err("runInTerminal session is closed".into());
        }
        let mut spawned = spawn_owned(cmd, &cwd, &env, false).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound { format!("Executable not found in $PATH: \"{}\"", cmd[0]) } else { e.to_string() }
        })?;
        if closed() || !registered() {
            spawned.owner.dispose().await;
            return Err("runInTerminal session is closed".into());
        }
        if let Some(o) = spawned.stdout.take() {
            drain(o);
        }
        let pid = spawned.owner.pid;
        if let Ok(mut list) = session.run_in_terminal.lock() {
            list.retain(|o| o.exit_code().is_none());
            list.push(spawned.owner.clone());
        }
        Ok(json!({"processId": pid}))
    }
}

type StartHandle = tokio::task::JoinHandle<R<Value>>;

impl SessionManager {
    pub async fn launch(&'static self, o: LaunchOptions, sig: &Sig, timeout_ms: f64) -> R<Value> {
        self.start_session("launch", o, sig, timeout_ms).await
    }

    pub async fn attach(&'static self, o: LaunchOptions, sig: &Sig, timeout_ms: f64) -> R<Value> {
        self.start_session("attach", o, sig, timeout_ms).await
    }

    /// 원본 `launch`·`attach`: 둘은 요청 인자만 다르다.
    async fn start_session(&'static self, command: &'static str, o: LaunchOptions, sig: &Sig, timeout_ms: f64) -> R<Value> {
        self.start_cleanup();
        self.ensure_launch_slot().await?;
        let client = DapClient::spawn(&o.adapter, Path::new(&o.cwd)).await?;
        let program = if command == "launch" { o.program.clone() } else { None };
        let session = self.register_session(client.clone(), &o.adapter, &o.cwd, &o.workspace, program);
        match self.run_start(&session, command, &o, sig, timeout_ms).await {
            Ok(summary) => Ok(summary),
            Err(e) => {
                self.dispose_session(&session).await;
                Err(e)
            }
        }
    }

    async fn run_start(&'static self, session: &Arc<Session>, command: &'static str, o: &LaunchOptions, sig: &Sig, timeout_ms: f64) -> R<Value> {
        let client = &session.client;
        let caps = client.initialize(initialize_arguments(&o.adapter), sig, timeout_ms).await?;
        {
            let mut st = lock(&session.st);
            st.capabilities = Some(caps.clone());
            st.needs_configuration_done = caps.get("supportsConfigurationDoneRequest").and_then(Value::as_bool) == Some(true);
        }
        let mut args = if command == "launch" { o.adapter.launch_defaults.clone() } else { o.adapter.attach_defaults.clone() };
        if command == "launch" {
            args.insert("program".into(), json!(o.program));
            args.insert("cwd".into(), json!(o.cwd));
            if let Some(a) = &o.args {
                args.insert("args".into(), json!(a));
            }
        } else {
            args.insert("cwd".into(), json!(o.cwd));
            if let Some(pid) = o.pid {
                args.insert("pid".into(), num(Some(pid)).unwrap_or(Value::Null));
                args.insert("processId".into(), num(Some(pid)).unwrap_or(Value::Null));
            }
            if let Some(port) = o.port {
                args.insert("port".into(), num(Some(port)).unwrap_or(Value::Null));
            }
            if let Some(host) = o.host.as_ref().filter(|h| !h.is_empty()) {
                args.insert("host".into(), json!(host));
            }
        }
        // 멈춤 이벤트는 launch를 보내기 전에 구독해 stopOnEntry를 놓치지 않는다.
        let initial_stop = prepare_stop_outcome(client, timeout_ms.min(STOP_CAPTURE_TIMEOUT_MS));
        // DAP 규격상 많은 어댑터가 configurationDone 전에는 launch에 답하지 않는다: 요청을 먼저 보내고 설정 악수를 한 뒤 답을 기다린다.
        let failure: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let handle: StartHandle = {
            let (sig, failure) = (sig.clone(), failure.clone());
            // 요청은 여기서 동기로 큐에 넣어 configurationDone보다 먼저 선로에 나간다.
            let queued = client.start_request(command, Some(Value::Object(args)), &sig, timeout_ms);
            tokio::spawn(async move {
                let r = match queued {
                    Ok(pending) => pending.wait(&sig).await,
                    Err(e) => Err(e),
                };
                if let Err(e) = &r {
                    *failure.lock().unwrap_or_else(|e| e.into_inner()) = Some(e.clone());
                }
                r
            })
        };
        if let Err(handshake_error) = self.complete_configuration_handshake(session, sig, timeout_ms).await {
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;
            let start_error = failure.lock().unwrap_or_else(|e| e.into_inner()).clone();
            return Err(match start_error {
                Some(se) => combine_start_errors(command, &se, &handshake_error),
                None => handshake_error,
            });
        }
        handle.await.map_err(|e| e.to_string())??;
        // 처음 멈춘 상태를 잡는다(stopOnEntry). 못 잡아도 괜찮다: 프로그램이 그냥 돌고 있을 수 있다.
        let waited = until_aborted(sig, initial_stop.wait(sig)).await;
        let stopped = lock(&session.st).status == "stopped";
        let captured: R<()> = match waited {
            Ok(_) => {
                if stopped {
                    self.fetch_top_frame(session, sig, timeout_ms.min(STOP_CAPTURE_TIMEOUT_MS)).await;
                }
                Ok(())
            }
            Err(e) => Err(e),
        };
        if captured.is_err() {
            let mut st = lock(&session.st);
            if st.initialized_seen && st.status == "launching" {
                st.status = if st.configuration_done_sent { "running".into() } else { "configuring".into() };
            }
        }
        Ok(build_summary(session))
    }

    /// 어댑터의 `initialized`를 기다렸다가(이미 왔으면 바로) `configurationDone`을 보낸다.
    async fn complete_configuration_handshake(&self, session: &Arc<Session>, sig: &Sig, timeout_ms: f64) -> R<()> {
        {
            let st = lock(&session.st);
            if !st.needs_configuration_done || st.configuration_done_sent {
                return Ok(());
            }
        }
        let seen = lock(&session.st).initialized_seen;
        if !seen {
            let waiter = session.client.wait_for_events(&["initialized"], timeout_ms);
            if until_aborted(sig, waiter.wait(sig)).await.is_err() {
                // 어댑터가 initialized를 안 보낼 수 있다(이미 끝난 경우 등). 그대로 간다: launch/attach 응답이 진짜 오류를 드러낸다.
                return Ok(());
            }
        }
        session.client.send_request("configurationDone", Some(json!({})), sig, timeout_ms).await?;
        let mut st = lock(&session.st);
        st.configuration_done_sent = true;
        if st.status == "configuring" {
            st.status = "running".into();
        }
        Ok(())
    }

    async fn ensure_configuration_done(&self, session: &Arc<Session>, sig: &Sig, timeout_ms: f64) -> R<()> {
        {
            let st = lock(&session.st);
            if !st.needs_configuration_done || st.configuration_done_sent {
                return Ok(());
            }
        }
        session.client.send_request("configurationDone", Some(json!({})), sig, timeout_ms).await?;
        let mut st = lock(&session.st);
        st.configuration_done_sent = true;
        if st.status == "configuring" {
            st.status = "running".into();
        }
        Ok(())
    }

    /// 원본 `#sendRequestWithConfig`.
    async fn request(&self, session: &Arc<Session>, command: &str, args: Option<Value>, sig: &Sig, timeout_ms: f64) -> R<Value> {
        self.ensure_configuration_done(session, sig, timeout_ms).await?;
        let body = session.client.send_request(command, args, sig, timeout_ms).await?;
        lock(&session.st).last_used_at = now_ms();
        Ok(body)
    }

    /// 어댑터에서 맨 위 스택 프레임을 받아 멈춘 위치로 적용한다. 실패는 삼킨다.
    async fn fetch_top_frame(&self, session: &Arc<Session>, sig: &Sig, timeout_ms: f64) {
        let Some(thread) = lock(&session.st).stop.thread_id.clone() else { return };
        if let Ok(body) = session.client.send_request("stackTrace", Some(json!({"threadId": thread, "levels": 1})), sig, timeout_ms).await {
            let frames = frames_of(&body);
            let mut st = lock(&session.st);
            apply_top_frame(&mut st.stop, frames.first());
            st.last_stack_frames = frames;
        }
    }

    async fn resolve_thread_id(&self, session: &Arc<Session>, sig: &Sig, timeout_ms: f64) -> R<Value> {
        {
            let st = lock(&session.st);
            if let Some(t) = &st.stop.thread_id {
                return Ok(t.clone());
            }
            if let Some(first) = st.threads.first() {
                return Ok(first.get("id").cloned().unwrap_or(Value::Null));
            }
        }
        let body = session.client.send_request("threads", None, sig, timeout_ms).await?;
        let threads = body.get("threads").and_then(Value::as_array).cloned().unwrap_or_default();
        let id = threads.first().and_then(|t| t.get("id")).cloned();
        lock(&session.st).threads = threads;
        id.ok_or_else(|| "Debugger reported no threads.".to_string())
    }

    async fn await_stop_outcome(&self, session: &Arc<Session>, waiter: crate::dap_client::Waiter, sig: &Sig, timeout_ms: f64) -> R<ContinueOutcome> {
        match until_aborted(sig, waiter.wait(sig)).await {
            Ok(_) => {
                if lock(&session.st).status == "stopped" {
                    self.fetch_top_frame(session, sig, timeout_ms.min(5_000.0)).await;
                }
                let state = match lock(&session.st).status.as_str() {
                    "stopped" => "stopped",
                    "terminated" => "terminated",
                    _ => "running",
                };
                Ok(ContinueOutcome { snapshot: build_summary(session), state, timed_out: false })
            }
            Err(e) => {
                if sig.check().is_some() {
                    return Err(e);
                }
                let running = lock(&session.st).status == "running";
                Ok(ContinueOutcome { snapshot: build_summary(session), state: "running", timed_out: running })
            }
        }
    }

    async fn dispose_session(&self, session: &Arc<Session>) {
        session.closing.store(true, Ordering::SeqCst);
        if session.disposed.swap(true, Ordering::SeqCst) {
            wait_terminal_idle(session).await;
            return;
        }
        wait_terminal_idle(session).await;
        if let Ok(mut state) = self.state.lock() {
            if state.active.as_deref() == Some(session.id.as_str()) {
                state.active = None;
            }
            state.sessions.retain(|(i, _)| *i != session.id);
        }
        let owners: Vec<Arc<OwnedProc>> = session.run_in_terminal.lock().map(|mut l| l.drain(..).collect()).unwrap_or_default();
        for owner in owners {
            owner.dispose().await;
            owner.await_exit(Duration::from_millis(1_000)).await;
        }
        session.client.dispose().await;
    }
}

async fn wait_terminal_idle(session: &Session) {
    let mut rx = session.inflight_terminal.subscribe();
    while *rx.borrow() > 0 {
        if rx.changed().await.is_err() {
            break;
        }
    }
}

/// 세션이 멈추거나 끝나거나 종료할 때까지 기다리는 것을 미리 만든다(원본 `#prepareStopOutcome`). 멈춤을 일으키는 요청보다 먼저 불러야 한다.
fn prepare_stop_outcome(client: &DapClient, timeout_ms: f64) -> crate::dap_client::Waiter {
    client.wait_for_events(&["stopped", "terminated", "exited"], timeout_ms)
}

fn frames_of(body: &Value) -> Vec<Value> {
    body.get("stackFrames").and_then(Value::as_array).cloned().unwrap_or_default()
}

fn apply_top_frame(stop: &mut Stop, frame: Option<&Value>) {
    let Some(frame) = frame else { return };
    stop.frame_id = frame.get("id").cloned();
    stop.frame_name = frame.get("name").cloned();
    stop.instruction_pointer_reference = frame.get("instructionPointerReference").cloned();
    stop.source = frame.get("source").cloned();
    stop.line = frame.get("line").cloned();
    stop.column = frame.get("column").cloned();
}

fn line_of(rec: &Value) -> f64 {
    rec.get("line").and_then(Value::as_f64).unwrap_or(0.0)
}

fn truthy_str(rec: &Value, k: &str) -> Option<String> {
    rec.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

/// 응답의 `breakpoints[index]`에서 값을 꺼낸다(원본 `responseBreakpoints?.[index]?.<k>`).
fn resp_bp(resp: &Value, index: usize) -> Option<&Value> {
    resp.get("breakpoints").and_then(Value::as_array).and_then(|a| a.get(index))
}

fn verified(resp: &Value, index: usize) -> Value {
    resp_bp(resp, index).and_then(|b| b.get("verified")).cloned().unwrap_or(json!(false))
}

fn map_source_breakpoints(input: &[Value], resp: &Value) -> Vec<Value> {
    input
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let mut m = Map::new();
            m.insert("line".into(), e.get("line").cloned().unwrap_or(Value::Null));
            m = with(m, "condition", e.get("condition").cloned());
            m = with(m, "id", resp_bp(resp, i).and_then(|b| b.get("id")).cloned());
            m.insert("verified".into(), verified(resp, i));
            Value::Object(with(m, "message", resp_bp(resp, i).and_then(|b| b.get("message")).cloned()))
        })
        .collect()
}

fn map_function_breakpoints(input: &[Value], resp: &Value) -> Vec<Value> {
    input
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let mut m = Map::new();
            m.insert("name".into(), e.get("name").cloned().unwrap_or(Value::Null));
            m = with(m, "condition", e.get("condition").cloned());
            m = with(m, "id", resp_bp(resp, i).and_then(|b| b.get("id")).cloned());
            m.insert("verified".into(), verified(resp, i));
            Value::Object(with(m, "message", resp_bp(resp, i).and_then(|b| b.get("message")).cloned()))
        })
        .collect()
}

fn map_instruction_breakpoints(input: &[Value], resp: &Value) -> Vec<Value> {
    input
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let r = resp_bp(resp, i);
            let mut m = Map::new();
            let reference = r.and_then(|b| b.get("instructionReference")).filter(|v| !v.is_null()).or(e.get("instructionReference")).cloned();
            m = with(m, "instructionReference", reference);
            m = with(m, "offset", r.and_then(|b| b.get("offset")).filter(|v| !v.is_null()).or(e.get("offset")).cloned());
            m = with(m, "condition", e.get("condition").cloned());
            m = with(m, "hitCondition", e.get("hitCondition").cloned());
            m = with(m, "id", r.and_then(|b| b.get("id")).cloned());
            m.insert("verified".into(), verified(resp, i));
            Value::Object(with(m, "message", r.and_then(|b| b.get("message")).cloned()))
        })
        .collect()
}

fn map_data_breakpoints(input: &[Value], resp: &Value) -> Vec<Value> {
    input
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let r = resp_bp(resp, i);
            let mut m = Map::new();
            m = with(m, "dataId", e.get("dataId").cloned());
            m = with(m, "accessType", e.get("accessType").cloned());
            m = with(m, "condition", e.get("condition").cloned());
            m = with(m, "hitCondition", e.get("hitCondition").cloned());
            m = with(m, "id", r.and_then(|b| b.get("id")).cloned());
            m.insert("verified".into(), verified(resp, i));
            Value::Object(with(m, "message", r.and_then(|b| b.get("message")).cloned()))
        })
        .collect()
}

/// 요청에 싣는 중단점 항목: 조건이 비어 있지 않을 때만 `condition`을 넣는다.
fn source_bp_payload(rec: &Value) -> Value {
    let m = with(Map::from_iter([("line".to_string(), rec.get("line").cloned().unwrap_or(Value::Null))]), "condition", truthy_str(rec, "condition").map(|c| json!(c)));
    Value::Object(m)
}

fn function_bp_payload(rec: &Value) -> Value {
    let m = with(Map::from_iter([("name".to_string(), rec.get("name").cloned().unwrap_or(Value::Null))]), "condition", truthy_str(rec, "condition").map(|c| json!(c)));
    Value::Object(m)
}

pub struct BreakpointsResult {
    pub snapshot: Value,
    pub breakpoints: Vec<Value>,
    pub source_path: String,
}

pub struct ListResult {
    pub snapshot: Value,
    pub items: Vec<Value>,
}

impl SessionManager {
    pub async fn set_breakpoint(&self, file: &str, line: f64, condition: Option<String>, sig: &Sig, t: f64) -> R<BreakpointsResult> {
        let session = self.touch_active()?;
        let source_path = crate::path_trust::resolve(Path::new(file)).to_string_lossy().into_owned();
        let mut current: Vec<Value> = {
            let st = lock(&session.st);
            st.breakpoints.iter().find(|(p, _)| *p == source_path).map(|(_, v)| v.clone()).unwrap_or_default()
        };
        current.retain(|e| line_of(e) != line);
        current.push(Value::Object(with(Map::from_iter([("verified".to_string(), json!(false)), ("line".to_string(), num(Some(line)).unwrap_or(Value::Null))]), "condition", opt_str(&condition))));
        current.sort_by(|a, b| line_of(a).partial_cmp(&line_of(b)).unwrap_or(Cmp::Equal));
        self.send_source_breakpoints(&session, &source_path, current, sig, t).await
    }

    pub async fn remove_breakpoint(&self, file: &str, line: f64, sig: &Sig, t: f64) -> R<BreakpointsResult> {
        let session = self.touch_active()?;
        let source_path = crate::path_trust::resolve(Path::new(file)).to_string_lossy().into_owned();
        let mut current: Vec<Value> = {
            let st = lock(&session.st);
            st.breakpoints.iter().find(|(p, _)| *p == source_path).map(|(_, v)| v.clone()).unwrap_or_default()
        };
        current.retain(|e| line_of(e) != line);
        self.send_source_breakpoints(&session, &source_path, current, sig, t).await
    }

    async fn send_source_breakpoints(&self, session: &Arc<Session>, source_path: &str, current: Vec<Value>, sig: &Sig, t: f64) -> R<BreakpointsResult> {
        let name = Path::new(source_path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let args = json!({
            "source": {"path": source_path, "name": name},
            "breakpoints": current.iter().map(source_bp_payload).collect::<Vec<_>>(),
        });
        let resp = self.request(session, "setBreakpoints", Some(args), sig, t).await?;
        let mapped = map_source_breakpoints(&current, &resp);
        {
            let mut st = lock(&session.st);
            // 원본 `Map.set`/`delete`: 이미 있던 키는 제자리에서 갱신되므로 삽입 순서가 바뀌지 않는다.
            if current.is_empty() {
                st.breakpoints.retain(|(p, _)| p != source_path);
            } else if let Some(slot) = st.breakpoints.iter_mut().find(|(p, _)| p == source_path) {
                slot.1 = mapped;
            } else {
                st.breakpoints.push((source_path.to_string(), mapped));
            }
        }
        let st = lock(&session.st);
        let breakpoints = st.breakpoints.iter().find(|(p, _)| p == source_path).map(|(_, v)| v.clone()).unwrap_or_default();
        drop(st);
        Ok(BreakpointsResult { snapshot: build_summary(session), breakpoints, source_path: source_path.to_string() })
    }

    pub async fn set_function_breakpoint(&self, name: &str, condition: Option<String>, sig: &Sig, t: f64) -> R<ListResult> {
        let session = self.touch_active()?;
        let mut current: Vec<Value> = lock(&session.st).function_breakpoints.iter().filter(|e| e.get("name").and_then(Value::as_str) != Some(name)).cloned().collect();
        current.push(Value::Object(with(Map::from_iter([("verified".to_string(), json!(false)), ("name".to_string(), json!(name))]), "condition", opt_str(&condition))));
        current.sort_by(|a, b| locale_compare(a.get("name").and_then(Value::as_str).unwrap_or(""), b.get("name").and_then(Value::as_str).unwrap_or("")));
        self.send_function_breakpoints(&session, current, sig, t).await
    }

    pub async fn remove_function_breakpoint(&self, name: &str, sig: &Sig, t: f64) -> R<ListResult> {
        let session = self.touch_active()?;
        let current: Vec<Value> = lock(&session.st).function_breakpoints.iter().filter(|e| e.get("name").and_then(Value::as_str) != Some(name)).cloned().collect();
        self.send_function_breakpoints(&session, current, sig, t).await
    }

    async fn send_function_breakpoints(&self, session: &Arc<Session>, current: Vec<Value>, sig: &Sig, t: f64) -> R<ListResult> {
        let args = json!({"breakpoints": current.iter().map(function_bp_payload).collect::<Vec<_>>()});
        let resp = self.request(session, "setFunctionBreakpoints", Some(args), sig, t).await?;
        let mapped = map_function_breakpoints(&current, &resp);
        lock(&session.st).function_breakpoints = mapped.clone();
        Ok(ListResult { snapshot: build_summary(session), items: mapped })
    }

    pub async fn set_instruction_breakpoint(&self, reference: &str, offset: Option<f64>, condition: Option<String>, hit: Option<String>, sig: &Sig, t: f64) -> R<ListResult> {
        let session = self.touch_active()?;
        let offset_v = num(offset);
        let mut current: Vec<Value> = lock(&session.st)
            .instruction_breakpoints
            .iter()
            .filter(|e| e.get("instructionReference").and_then(Value::as_str) != Some(reference) || e.get("offset") != offset_v.as_ref())
            .cloned()
            .collect();
        let m = Map::from_iter([("instructionReference".to_string(), json!(reference))]);
        let m = with(with(with(m, "offset", offset_v), "condition", opt_str(&condition)), "hitCondition", opt_str(&hit));
        current.push(Value::Object(m));
        current.sort_by(|a, b| {
            let r = locale_compare(a.get("instructionReference").and_then(Value::as_str).unwrap_or(""), b.get("instructionReference").and_then(Value::as_str).unwrap_or(""));
            r.then_with(|| a.get("offset").and_then(Value::as_f64).unwrap_or(0.0).partial_cmp(&b.get("offset").and_then(Value::as_f64).unwrap_or(0.0)).unwrap_or(Cmp::Equal))
        });
        self.send_instruction_breakpoints(&session, current, sig, t).await
    }

    pub async fn remove_instruction_breakpoint(&self, reference: &str, offset: Option<f64>, sig: &Sig, t: f64) -> R<ListResult> {
        let session = self.touch_active()?;
        let offset_v = num(offset);
        let current: Vec<Value> = lock(&session.st)
            .instruction_breakpoints
            .iter()
            .filter(|e| {
                if e.get("instructionReference").and_then(Value::as_str) != Some(reference) {
                    return true;
                }
                offset_v.is_some() && e.get("offset") != offset_v.as_ref()
            })
            .cloned()
            .collect();
        self.send_instruction_breakpoints(&session, current, sig, t).await
    }

    async fn send_instruction_breakpoints(&self, session: &Arc<Session>, current: Vec<Value>, sig: &Sig, t: f64) -> R<ListResult> {
        let resp = self.request(session, "setInstructionBreakpoints", Some(json!({"breakpoints": current})), sig, t).await?;
        let mapped = map_instruction_breakpoints(&current, &resp);
        lock(&session.st).instruction_breakpoints = current;
        Ok(ListResult { snapshot: build_summary(session), items: mapped })
    }

    pub async fn data_breakpoint_info(&self, name: &str, variables_reference: Option<f64>, frame_id: Option<f64>, sig: &Sig, t: f64) -> R<(Value, Value)> {
        let session = self.touch_active()?;
        let args = with(with(Map::from_iter([("name".to_string(), json!(name))]), "variablesReference", num(variables_reference)), "frameId", num(frame_id));
        let info = self.request(&session, "dataBreakpointInfo", Some(Value::Object(args)), sig, t).await?;
        Ok((build_summary(&session), info))
    }

    pub async fn set_data_breakpoint(&self, data_id: &str, access_type: Option<String>, condition: Option<String>, hit: Option<String>, sig: &Sig, t: f64) -> R<ListResult> {
        let session = self.touch_active()?;
        let mut current: Vec<Value> = lock(&session.st).data_breakpoints.iter().filter(|e| e.get("dataId").and_then(Value::as_str) != Some(data_id)).cloned().collect();
        let m = Map::from_iter([("dataId".to_string(), json!(data_id))]);
        current.push(Value::Object(with(with(with(m, "accessType", opt_str(&access_type)), "condition", opt_str(&condition)), "hitCondition", opt_str(&hit))));
        current.sort_by(|a, b| locale_compare(a.get("dataId").and_then(Value::as_str).unwrap_or(""), b.get("dataId").and_then(Value::as_str).unwrap_or("")));
        self.send_data_breakpoints(&session, current, sig, t).await
    }

    pub async fn remove_data_breakpoint(&self, data_id: &str, sig: &Sig, t: f64) -> R<ListResult> {
        let session = self.touch_active()?;
        let current: Vec<Value> = lock(&session.st).data_breakpoints.iter().filter(|e| e.get("dataId").and_then(Value::as_str) != Some(data_id)).cloned().collect();
        self.send_data_breakpoints(&session, current, sig, t).await
    }

    async fn send_data_breakpoints(&self, session: &Arc<Session>, current: Vec<Value>, sig: &Sig, t: f64) -> R<ListResult> {
        let resp = self.request(session, "setDataBreakpoints", Some(json!({"breakpoints": current})), sig, t).await?;
        let mapped = map_data_breakpoints(&current, &resp);
        lock(&session.st).data_breakpoints = current;
        Ok(ListResult { snapshot: build_summary(session), items: mapped })
    }
}

pub struct OutputSnapshot {
    pub snapshot: Value,
    pub output: String,
}

impl SessionManager {
    #[allow(clippy::too_many_arguments)] // 원본 DAP `disassemble` 요청 인자 그대로.
    pub async fn disassemble(&self, reference: &str, count: f64, offset: Option<f64>, instruction_offset: Option<f64>, resolve_symbols: Option<bool>, sig: &Sig, t: f64) -> R<ListResult> {
        let session = self.touch_active()?;
        let m = Map::from_iter([("memoryReference".to_string(), json!(reference)), ("instructionCount".to_string(), num(Some(count)).unwrap_or(Value::Null))]);
        let m = with(with(with(m, "offset", num(offset)), "instructionOffset", num(instruction_offset)), "resolveSymbols", resolve_symbols.map(|b| json!(b)));
        let resp = self.request(&session, "disassemble", Some(Value::Object(m)), sig, t).await?;
        let items = resp.get("instructions").and_then(Value::as_array).cloned().unwrap_or_default();
        Ok(ListResult { snapshot: build_summary(&session), items })
    }

    pub async fn read_memory(&self, reference: &str, count: f64, offset: Option<f64>, sig: &Sig, t: f64) -> R<(Value, Value)> {
        let session = self.touch_active()?;
        let m = with(Map::from_iter([("memoryReference".to_string(), json!(reference)), ("count".to_string(), num(Some(count)).unwrap_or(Value::Null))]), "offset", num(offset));
        let resp = self.request(&session, "readMemory", Some(Value::Object(m)), sig, t).await?;
        Ok((build_summary(&session), resp))
    }

    pub async fn write_memory(&self, reference: &str, data: &str, offset: Option<f64>, allow_partial: Option<bool>, sig: &Sig, t: f64) -> R<(Value, Value)> {
        let session = self.touch_active()?;
        let m = Map::from_iter([("memoryReference".to_string(), json!(reference)), ("data".to_string(), json!(data))]);
        let m = with(with(m, "offset", num(offset)), "allowPartial", allow_partial.map(|b| json!(b)));
        let resp = self.request(&session, "writeMemory", Some(Value::Object(m)), sig, t).await?;
        Ok((build_summary(&session), resp))
    }

    pub async fn modules(&self, start: Option<f64>, count: Option<f64>, sig: &Sig, t: f64) -> R<ListResult> {
        let session = self.touch_active()?;
        let m = with(with(Map::new(), "startModule", num(start)), "moduleCount", num(count));
        let resp = self.request(&session, "modules", Some(Value::Object(m)), sig, t).await?;
        Ok(ListResult { snapshot: build_summary(&session), items: resp.get("modules").and_then(Value::as_array).cloned().unwrap_or_default() })
    }

    pub async fn loaded_sources(&self, sig: &Sig, t: f64) -> R<ListResult> {
        let session = self.touch_active()?;
        let resp = self.request(&session, "loadedSources", Some(json!({})), sig, t).await?;
        Ok(ListResult { snapshot: build_summary(&session), items: resp.get("sources").and_then(Value::as_array).cloned().unwrap_or_default() })
    }

    pub async fn custom_request(&self, command: &str, args: Option<Value>, sig: &Sig, t: f64) -> R<(Value, Value)> {
        let session = self.touch_active()?;
        let body = self.request(&session, command, args, sig, t).await?;
        Ok((build_summary(&session), body))
    }

    pub async fn continue_(&self, sig: &Sig, t: f64) -> R<ContinueOutcome> {
        self.run_command("continue", sig, t).await
    }

    pub async fn step_in(&self, sig: &Sig, t: f64) -> R<ContinueOutcome> {
        self.run_command("stepIn", sig, t).await
    }

    pub async fn step_out(&self, sig: &Sig, t: f64) -> R<ContinueOutcome> {
        self.run_command("stepOut", sig, t).await
    }

    pub async fn step_over(&self, sig: &Sig, t: f64) -> R<ContinueOutcome> {
        self.run_command("next", sig, t).await
    }

    /// `continue`와 단계 명령: 상태를 비우고 구독한 뒤 요청을 보내 같은 버퍼로 온 이벤트를 놓치지 않는다.
    async fn run_command(&self, command: &str, sig: &Sig, t: f64) -> R<ContinueOutcome> {
        let session = self.touch_active()?;
        let thread = self.resolve_thread_id(&session, sig, t).await?;
        {
            let mut st = lock(&session.st);
            st.stop = Stop::default();
            st.last_stack_frames.clear();
            st.status = "running".into();
        }
        let waiter = prepare_stop_outcome(&session.client, t);
        self.request(&session, command, Some(json!({"threadId": thread})), sig, t).await?;
        self.await_stop_outcome(&session, waiter, sig, t).await
    }

    pub async fn pause(&self, sig: &Sig, t: f64) -> R<Value> {
        let session = self.touch_active()?;
        if lock(&session.st).status == "stopped" {
            return Ok(build_summary(&session));
        }
        let thread = self.resolve_thread_id(&session, sig, t).await?;
        self.request(&session, "pause", Some(json!({"threadId": thread})), sig, t).await?;
        // 멈춤 이벤트가 요청 응답과 같이 와서 이미 처리됐을 수 있다. 이미 멈췄으면 기다리지 않는다. 시간 초과·취소는 현재 상태 그대로 알린다.
        if lock(&session.st).status != "stopped" {
            let waiter = session.client.wait_for_events(&["stopped"], t);
            let _ = until_aborted(sig, waiter.wait(sig)).await;
        }
        Ok(build_summary(&session))
    }

    pub async fn threads(&self, sig: &Sig, t: f64) -> R<ListResult> {
        let session = self.touch_active()?;
        let resp = self.request(&session, "threads", None, sig, t).await?;
        let threads = resp.get("threads").and_then(Value::as_array).cloned().unwrap_or_default();
        lock(&session.st).threads = threads.clone();
        Ok(ListResult { snapshot: build_summary(&session), items: threads })
    }

    pub async fn stack_trace(&self, levels: Option<f64>, sig: &Sig, t: f64) -> R<ListResult> {
        let session = self.touch_active()?;
        let thread = self.resolve_thread_id(&session, sig, t).await?;
        let m = with(Map::from_iter([("threadId".to_string(), thread)]), "levels", num(levels));
        let resp = self.request(&session, "stackTrace", Some(Value::Object(m)), sig, t).await?;
        let frames = frames_of(&resp);
        {
            let mut st = lock(&session.st);
            st.last_stack_frames = frames.clone();
            apply_top_frame(&mut st.stop, frames.first());
        }
        Ok(ListResult { snapshot: build_summary(&session), items: frames })
    }

    pub async fn scopes(&self, frame_id: Option<f64>, sig: &Sig, t: f64) -> R<ListResult> {
        let session = self.touch_active()?;
        let frame = num(frame_id).or_else(|| lock(&session.st).stop.frame_id.clone());
        let Some(frame) = frame else { return Err("No active stack frame. Run stack_trace first or supply frame_id.".into()) };
        let resp = self.request(&session, "scopes", Some(json!({"frameId": frame})), sig, t).await?;
        Ok(ListResult { snapshot: build_summary(&session), items: resp.get("scopes").and_then(Value::as_array).cloned().unwrap_or_default() })
    }

    pub async fn variables(&self, reference: f64, sig: &Sig, t: f64) -> R<ListResult> {
        let session = self.touch_active()?;
        let args = json!({"variablesReference": num(Some(reference))});
        let resp = self.request(&session, "variables", Some(args), sig, t).await?;
        Ok(ListResult { snapshot: build_summary(&session), items: resp.get("variables").and_then(Value::as_array).cloned().unwrap_or_default() })
    }

    pub async fn evaluate(&self, expression: &str, context: &str, frame_id: Option<f64>, sig: &Sig, t: f64) -> R<(Value, Value)> {
        let session = self.touch_active()?;
        let frame = num(frame_id).or_else(|| lock(&session.st).stop.frame_id.clone());
        let m = with(Map::from_iter([("expression".to_string(), json!(expression)), ("context".to_string(), json!(context))]), "frameId", frame);
        let resp = self.request(&session, "evaluate", Some(Value::Object(m)), sig, t).await?;
        Ok((build_summary(&session), resp))
    }

    pub fn get_output(&self) -> R<OutputSnapshot> {
        let session = self.touch_active()?;
        let output = lock(&session.st).output.clone();
        Ok(OutputSnapshot { snapshot: build_summary(&session), output })
    }

    pub async fn terminate(&self, sig: &Sig, t: f64) -> R<Option<Value>> {
        let Some(session) = self.active_or_null() else { return Ok(None) };
        lock(&session.st).last_used_at = now_ms();
        // 첫 await 전에 닫는다: 경로 해석 중인 runInTerminal이 종료·disconnect가 끝나기 전에 프로세스를 띄우지 못하게 한다.
        session.closing.store(true, Ordering::SeqCst);
        let result: R<Value> = async {
            if lock(&session.st).status != "terminated" {
                let supports = lock(&session.st).capabilities.as_ref().and_then(|c| c.get("supportsTerminateRequest")).is_some_and(|v| v.as_bool() == Some(true));
                if supports {
                    until_aborted(sig, async {
                        let _ = session.client.send_request("terminate", None, sig, t).await;
                        Ok(())
                    })
                    .await?;
                }
                until_aborted(sig, async {
                    let _ = session.client.send_request("disconnect", Some(json!({"terminateDebuggee": true})), sig, t).await;
                    Ok(())
                })
                .await?;
            }
            lock(&session.st).status = "terminated".into();
            Ok(build_summary(&session))
        }
        .await;
        self.dispose_session(&session).await;
        result.map(Some)
    }
}

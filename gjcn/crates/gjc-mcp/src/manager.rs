//! MCP 매니저: 설정을 읽고 서버에 병렬로 붙어 도구를 모은다. 원본 `runtime-mcp/manager.ts`의 `discoverAndConnect`.
//!
//! 원본과 다른 점(범위 밖이거나 이 구현의 구조상 다르게 한 것):
//! - 서버 풀(`pool.ts`)이 없다. 서버마다 연결 하나를 이 매니저가 직접 쥔다.
//! - 도구 캐시(`agent.db`의 `mcp_tools:<서버>`)가 없어서, 시작 대기 안에 못 끝난 서버의 도구는 캐시로 대신하지 못한다.
//!   선언한 `timeout` 안에 있는 서버는 배경에서 계속 붙고, 도구는 [`McpManager::take_new_tools`]로 나중에 받는다.
//! - `--mcp-config`(정확한 파일, 원본 `toolsOnly` 관리자)는 [`McpOptions::exact_config`]로 켠다: 능력에 `roots`를 알리지 않고, 자원·프롬프트를 읽지 않고,
//!   시작 대기는 `resolveExactConfigStartupTimeoutMs`(서버별 `timeout` 기본 30초 중 최댓값 + 0.5초)이며 그 안에 못 붙은 서버는 끊고 오류로 센다(배경에서 이어 붙지 않는다).
//!   서버 오류 문구는 `MCP server unavailable`로 가려지고, 도구 이름이 겹치면 원본은 세션 생성을 던져 끝내지만 여기서는 오류 하나를 남기고 그 도구를 모두 내놓지 않는다.

use crate::client::{ConnectOptions, Connection, ToolDef, connect_to_server};
use crate::config::{self, Level, LoadOptions, ServerConfig, Transport, is_sensitive_env_name};
use crate::error::{McpError, NotificationHandler};
use crate::tool::McpTool;
use gjc_core::{AgentTool, Cancel};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tokio::runtime::{Handle, Runtime};

/// 원본 `startup-policy.ts`.
const DEFAULT_STARTUP_WAIT_MS: f64 = 250.0;
const STARTUP_WAIT_GRACE_MS: f64 = 500.0;
const MAX_STARTUP_WAIT_MS: f64 = 1750.0;
const CLOSE_WAIT_MS: u64 = 1000;

/// 설정 값(`env`·`headers`) 해석기: 환경변수 이름·`!명령`·리터럴(원본 `resolveConfigValue`).
pub type Resolver = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub struct McpOptions {
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    /// 설정 `mcp.enableProjectConfig`가 `false`가 아니다.
    pub enable_project_config: bool,
    /// 설정 `mcp.enableProjectConfig`가 `true`다.
    pub allow_project_stdio: bool,
    pub resolve: Resolver,
    /// `--mcp-config <절대 경로>`: 그 파일 하나만 읽는 tools-only 모드.
    pub exact_config: Option<PathBuf>,
}

/// 원본 `DEFAULT_EXACT_CONFIG_STARTUP_TIMEOUT_MS`.
const DEFAULT_EXACT_STARTUP_TIMEOUT_MS: f64 = 30_000.0;

/// 원본 `resolveExactConfigStartupTimeoutMs`.
pub fn exact_startup_wait_ms(configs: &[&ServerConfig]) -> f64 {
    let max = configs.iter().map(|c| c.timeout.filter(|t| t.is_finite() && *t > 0.0).unwrap_or(DEFAULT_EXACT_STARTUP_TIMEOUT_MS)).fold(f64::NEG_INFINITY, f64::max);
    if max.is_finite() { max + STARTUP_WAIT_GRACE_MS } else { DEFAULT_STARTUP_WAIT_MS }
}

/// 원본 `resolveStartupTimeoutMs`.
pub fn startup_wait_ms(configs: &[&ServerConfig]) -> f64 {
    let timeouts: Vec<f64> = configs.iter().filter_map(|c| c.timeout).filter(|t| t.is_finite() && *t > 0.0).collect();
    if timeouts.is_empty() {
        return DEFAULT_STARTUP_WAIT_MS;
    }
    let max = timeouts.iter().cloned().fold(0.0, f64::max);
    MAX_STARTUP_WAIT_MS.min(DEFAULT_STARTUP_WAIT_MS.max(max + STARTUP_WAIT_GRACE_MS))
}

struct Ready {
    connection: Arc<Connection>,
    tools: Vec<ToolDef>,
}

enum Slot {
    /// 아직 연결 중.
    Pending,
    /// 연결됐다.
    Ready(Ready),
    /// 시작·제어 연결이 실패했다(tools-only는 이 서버의 장부를 지운 것으로 친다 — 원본 주석: "erases a server from its own bookkeeping").
    Failed(String),
    /// 사용자가 `/mcp disconnect`로 끊었다.
    Down,
}

#[derive(Default)]
struct Board {
    /// 서버 순서대로 이름(원본 `getAllServerNames`의 장부).
    names: Vec<String>,
    /// 이름과 같은 순서의 해석된 설정(재연결에 다시 쓴다).
    configs: Vec<ServerConfig>,
    /// 서버 순서대로 결과 자리.
    results: Vec<Slot>,
    /// 슬롯 세대: 끊기·재연결이 올리면 그 사이 끝난 진행 중 연결의 결과를 버린다.
    gens: Vec<u64>,
    /// 실패한 재연결·재접속 뒤에도 목록에 남기는 앞 연결(원본 `preserveTools`: 도구·수는 그대로 보인다).
    kept: Vec<Option<Ready>>,
    /// 대기가 끝난 뒤 늦게 끝나 아직 나눠주지 않은 서버 번호.
    late: Vec<usize>,
    /// 시작 대기가 끝났다(이후 완료분은 `late`로 간다).
    waited: bool,
    /// 연결에 성공한 서버 번호를 끝난 차례로 적는다(원본 `#connections` Map의 삽입 순서: 안내 글이 이 차례로 나간다).
    connected: Vec<usize>,
    /// `/mcp suspend`로 도구 게시를 막은 서버 번호(tools-only 전용, 원본 `#suppressedServers`).
    suppressed: std::collections::HashSet<usize>,
}

/// 서버의 도구 목록이 바뀐 뒤(`tools/list_changed` 새로고침) 불리는 처리기. 인자는 서버 이름.
pub type ToolsChangedHandler = Arc<dyn Fn(&str) + Send + Sync>;

struct Shared {
    board: Mutex<Board>,
    changed: Condvar,
    on_tools_changed: Mutex<Option<ToolsChangedHandler>>,
}

/// 한 서버의 연결 상태(원본 `getConnectionStatus`에 실패 표시를 더한 것).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveState {
    Connected,
    Connecting,
    Disconnected,
    /// 시작·제어 연결 실패(원본 port의 `getFailedServers`).
    Failed,
}

/// tools-only(`/mcp-config`) `/mcp suspend|resume|reconnect`의 결과(원본 `ExactMcpControlResult.status`).
pub enum ExactOutcome {
    Suspended,
    AlreadySuspended,
    NotSuspended(usize),
    Resumed(Vec<Arc<McpTool>>),
    Reconnected(Vec<Arc<McpTool>>),
    UnknownServer,
    Unavailable,
}

pub struct McpManager {
    runtime: Mutex<Option<Runtime>>,
    handle: Handle,
    shared: Arc<Shared>,
    cancels: Mutex<Vec<Cancel>>,
    /// `env`·`headers` 해석기(나중에 여는 연결에도 쓴다).
    resolve: Resolver,
    cwd: PathBuf,
    errors: Mutex<Vec<(String, String)>>,
    warnings: Vec<String>,
    closed: Mutex<bool>,
    /// `--mcp-config`로 연 tools-only 관리자.
    exact: bool,
    /// tools-only에서 도구 이름이 겹쳐 목록을 내놓지 않는다.
    rejected: bool,
}

fn managers() -> &'static Mutex<Vec<Arc<McpManager>>> {
    static M: std::sync::OnceLock<Mutex<Vec<Arc<McpManager>>>> = std::sync::OnceLock::new();
    M.get_or_init(|| Mutex::new(Vec::new()))
}

/// 원본 `#resolveAuthConfig` 뒤쪽: 프로젝트 파일은 신뢰하지 않는다(`!`는 버리고 민감한 이름은 리터럴로 둔다).
fn resolve_config(mut config: ServerConfig, resolve: &Resolver) -> ServerConfig {
    let untrusted = config.level == Level::Project;
    let one = |value: &str| -> Option<String> {
        let out = if untrusted {
            if value.starts_with('!') {
                None
            } else if is_sensitive_env_name(value) {
                Some(value.to_string())
            } else {
                resolve(value)
            }
        } else {
            resolve(value)
        };
        out.filter(|v| !v.is_empty())
    };
    match &mut config.transport {
        Transport::Stdio { env, no_inherit_env, .. } => {
            *env = env.iter().filter_map(|(k, v)| one(v).map(|v| (k.clone(), v))).collect();
            // 프로젝트 stdio 파일은 호스트 환경을 물려받을 수 없다.
            if untrusted {
                *no_inherit_env = true;
            }
        }
        Transport::Http { headers, .. } => {
            *headers = headers.iter().filter_map(|(k, v)| one(v).map(|v| (k.clone(), v))).collect();
        }
    }
    config
}

/// 원본 `refreshServerTools`: 도구 캐시를 지우고 목록을 다시 받아 그 서버의 도구를 바꾼 뒤 처리기에 알린다.
/// 연결이 아직 없거나 목록을 못 받으면 아무것도 바꾸지 않는다(원본은 오류를 디버그 로그로만 남긴다).
async fn refresh_server_tools(index: usize, name: String, cancel: Cancel, shared: Arc<Shared>) {
    let connection = {
        let board = shared.board.lock().unwrap_or_else(|e| e.into_inner());
        match board.results.get(index) {
            Some(Slot::Ready(ready)) => ready.connection.clone(),
            _ => return,
        }
    };
    connection.clear_tools_cache();
    let Ok(tools) = connection.list_tools(&cancel).await else { return };
    {
        let mut board = shared.board.lock().unwrap_or_else(|e| e.into_inner());
        match board.results.get_mut(index) {
            Some(Slot::Ready(ready)) if Arc::ptr_eq(&ready.connection, &connection) => ready.tools = tools,
            _ => return,
        }
    }
    let handler = shared.on_tools_changed.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(handler) = handler {
        handler(&name);
    }
}

/// 한 서버의 연결을 열고 도구 목록을 받는다(시작·재연결 공통 본체).
async fn connect_one(index: usize, name: String, config: ServerConfig, cwd: PathBuf, exact: bool, cancel: Cancel, shared: Arc<Shared>) -> Result<Ready, McpError> {
    // Refuse cleartext non-loopback OAuth token endpoints on dispatch (#32419b70a9).
    if let Some(token_url) = config.oauth_token_url.as_deref()
        && config::resolve_mcp_oauth_token_endpoint(token_url).is_none()
    {
        return Err(McpError::failed());
    }
    // 서버가 보내는 `notifications/tools/list_changed`는 그 서버의 도구를 새로 받는다(원본 `#handleServerNotification`).
    let on_notification: NotificationHandler = {
        let (handle, shared, name, cancel) = (Handle::current(), shared.clone(), name.clone(), cancel.clone());
        Arc::new(move |method: &str, _params: &serde_json::Value| {
            if method == "notifications/tools/list_changed" {
                handle.spawn(refresh_server_tools(index, name.clone(), cancel.clone(), shared.clone()));
            }
        })
    };
    let connection = connect_to_server(&name, &config, ConnectOptions { cwd, on_notification: Some(on_notification), advertise_roots: !exact }, &cancel).await?;
    let connection = Arc::new(connection);
    // 원본 풀이 연결 직후 루트 목록이 바뀌었음을 알린다(획득 시와 등록 시 두 번, `pool.ts` `updateLeaseRoots`). modern HTTP도 같다(원본 실측).
    // tools-only 관리자는 루트를 알리지 않는다(`manager.ts` 745·821·837 `if (!this.#toolsOnly) lease.updateRoots`).
    for _ in 0..if exact { 0 } else { 2 } {
        let _ = connection.notify_roots_changed().await;
    }
    let listed = connection.list_tools(&cancel).await;
    match listed {
        Ok(tools) => {
            if !exact {
                connection.load_resources_and_prompts(&cancel).await;
            }
            Ok(Ready { connection, tools })
        }
        Err(error) => {
            connection.close().await;
            Err(error)
        }
    }
}

/// 연결 결과를 자리에 적는다. 세대가 어긋나면(그 사이 끊기·다시 붙이기) 버린다.
fn record(shared: &Shared, index: usize, epoch: u64, outcome: Result<Ready, McpError>, late: bool) {
    let mut board = shared.board.lock().unwrap_or_else(|e| e.into_inner());
    if board.gens.get(index) != Some(&epoch) {
        return;
    }
    board.late.retain(|i| *i != index);
    if outcome.is_ok() {
        board.kept[index] = None;
        if !board.connected.contains(&index) {
            board.connected.push(index);
        }
    }
    board.results[index] = match outcome {
        Ok(ready) => Slot::Ready(ready),
        Err(error) => Slot::Failed(error.text().to_string()),
    };
    if late && board.waited {
        board.late.push(index);
    }
    drop(board);
    shared.changed.notify_all();
}

#[allow(clippy::too_many_arguments)] // 연결 한 건의 정체(자리·세대·이름·설정)와 실행 맥락을 그대로 넘긴다.
async fn serve(index: usize, epoch: u64, name: String, config: ServerConfig, cwd: PathBuf, exact: bool, cancel: Cancel, shared: Arc<Shared>, late: bool) {
    let outcome = connect_one(index, name, config, cwd, exact, cancel, shared.clone()).await;
    record(&shared, index, epoch, outcome, late);
}

impl McpManager {
    /// 설정을 읽고 서버에 붙는다. 시작 대기(기본 250ms, 선언한 `timeout`이 있으면 최대 1750ms) 동안 호출한 쪽을 붙잡는다.
    /// 서버가 하나도 없으면 `None`.
    pub fn start(options: McpOptions) -> Option<Arc<McpManager>> {
        let exact = options.exact_config.is_some();
        let loaded = match &options.exact_config {
            Some(path) => config::load_exact(path),
            None => config::load_all(&LoadOptions { cwd: &options.cwd, agent_dir: &options.agent_dir, enable_project_config: options.enable_project_config, allow_project_stdio: options.allow_project_stdio }),
        };
        let mut servers = loaded.servers;
        if servers.is_empty() {
            return None;
        }
        servers.sort_by(|a, b| a.name.cmp(&b.name));
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("gjc-mcp").enable_all().build().ok()?;
        let handle = runtime.handle().clone();
        let resolved: Vec<ServerConfig> = servers.iter().map(|s| resolve_config(s.clone(), &options.resolve)).collect();
        let n = servers.len();
        let board = Board {
            names: servers.iter().map(|s| s.name.clone()).collect(),
            configs: resolved.clone(),
            results: (0..n).map(|_| Slot::Pending).collect(),
            gens: vec![0; n],
            kept: (0..n).map(|_| None).collect(),
            ..Board::default()
        };
        let shared = Arc::new(Shared { board: Mutex::new(board), changed: Condvar::new(), on_tools_changed: Mutex::new(None) });
        let refs = servers.iter().collect::<Vec<_>>();
        let wait = Duration::from_secs_f64(if exact { exact_startup_wait_ms(&refs) } else { startup_wait_ms(&refs) } / 1000.0);
        let started = Instant::now();
        let mut cancels = Vec::new();
        let names: Vec<String> = servers.iter().map(|s| s.name.clone()).collect();
        let declared: Vec<Option<f64>> = servers.iter().map(|s| s.timeout).collect();
        for (index, config) in resolved.into_iter().enumerate() {
            let cancel = Cancel::new();
            cancels.push(cancel.clone());
            let name = config.name.clone();
            handle.spawn(serve(index, 0, name, config, options.cwd.clone(), exact, cancel, shared.clone(), true));
        }
        // 모두 끝나거나 대기 시간이 다 될 때까지 기다린다.
        {
            let mut board = shared.board.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if board.results.iter().all(|s| !matches!(s, Slot::Pending)) {
                    break;
                }
                let Some(left) = wait.checked_sub(started.elapsed()) else { break };
                board = shared.changed.wait_timeout(board, left).unwrap_or_else(|e| e.into_inner()).0;
            }
            board.waited = true;
        }
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        let mut errors = Vec::new();
        {
            let board = shared.board.lock().unwrap_or_else(|e| e.into_inner());
            for (index, slot) in board.results.iter().enumerate() {
                match slot {
                    Slot::Failed(message) => errors.push((names[index].clone(), message.clone())),
                    Slot::Pending
                        // 선언한 `timeout` 안이면 배경에서 계속 붙는다(원본 `withinDeclaredConnectionWindow`). 아니면 끊는다.
                        // 정확한 파일은 기다림이 끝나면 곧바로 오류다(`!this.#toolsOnly && withinDeclaredConnectionWindow`).
                        if (exact || !declared[index].is_some_and(|t| elapsed_ms < t)) => {
                            errors.push((names[index].clone(), format!("MCP server connection timed out during startup: {}", names[index])));
                            cancels[index].cancel();
                        }
                    _ => {}
                }
            }
        }
        let mut rejected = false;
        if exact {
            // 원본 `serverError`: tools-only는 서버 오류 문구를 `MCP server unavailable`로 가린다.
            for (_, message) in &mut errors {
                *message = "MCP server unavailable".into();
            }
            if loaded.config_warning {
                errors.push(("$config".into(), "MCP configuration unavailable".into()));
            }
            // 원본은 겹친 이름이 있으면 `MCP tool catalog contains duplicate tool names`를 던진다.
            let board = shared.board.lock().unwrap_or_else(|e| e.into_inner());
            let mut seen = std::collections::HashSet::new();
            for slot in &board.results {
                if let Slot::Ready(ready) = slot {
                    for def in &ready.tools {
                        let name = McpTool::new(ready.connection.clone(), def, handle.clone()).name().to_string();
                        rejected |= !seen.insert(name);
                    }
                }
            }
            if rejected {
                errors.push(("$config".into(), "MCP tool catalog contains duplicate tool names".into()));
            }
        }
        let manager = Arc::new(McpManager { runtime: Mutex::new(Some(runtime)), handle, shared, cancels: Mutex::new(cancels), resolve: options.resolve.clone(), cwd: options.cwd.clone(), errors: Mutex::new(errors), warnings: loaded.warnings, closed: Mutex::new(false), exact, rejected });
        managers().lock().unwrap_or_else(|e| e.into_inner()).push(manager.clone());
        Some(manager)
    }

    fn tools_of(&self, ready: &Ready) -> Vec<Arc<McpTool>> {
        ready
            .tools
            .iter()
            .map(|def| {
                let tool = McpTool::new(ready.connection.clone(), def, self.handle.clone());
                Arc::new(if self.exact { tool.from_exact_config() } else { tool })
            })
            .collect()
    }

    /// 시작 대기 안에 연결된 서버들의 도구. 서버 이름순, 서버 안에서는 목록 순서.
    /// `/mcp suspend`로 숨긴 서버와 실패 뒤 `kept`로 남긴 도구도 원본 `getTools`의 규칙대로 센다
    /// (`kept`는 실패한 재연결의 앞 연결 도구: "its previous tools stay listed").
    pub fn tools(&self) -> Vec<Arc<McpTool>> {
        if self.rejected {
            return Vec::new();
        }
        let board = self.shared.board.lock().unwrap_or_else(|e| e.into_inner());
        let late: std::collections::HashSet<usize> = board.late.iter().cloned().collect();
        let mut out = Vec::new();
        for (index, slot) in board.results.iter().enumerate() {
            match slot {
                Slot::Ready(ready) if !late.contains(&index) && !board.suppressed.contains(&index) => out.extend(self.tools_of(ready)),
                Slot::Failed(_) => {
                    if let Some(kept) = &board.kept[index] {
                        out.extend(self.tools_of(kept));
                    }
                }
                _ => {}
            }
        }
        // 원본 `sortMCPToolsByName`: 이름순(연결이 끝난 차례와 상관없이 목록이 같게).
        out.sort_by(|a, b| a.name().cmp(b.name()));
        out
    }

    /// 서버 도구가 바뀐 뒤 불릴 처리기를 건다(원본 `setOnToolsChanged`).
    pub fn set_on_tools_changed(&self, handler: ToolsChangedHandler) {
        *self.shared.on_tools_changed.lock().unwrap_or_else(|e| e.into_inner()) = Some(handler);
    }

    /// 한 서버의 지금 도구(시작 대기 뒤에 붙어 아직 나눠주지 않은 서버는 `None`: 그 도구는 [`McpManager::take_new_tools`]로 간다).
    pub fn server_tools(&self, name: &str) -> Option<Vec<Arc<McpTool>>> {
        let board = self.shared.board.lock().unwrap_or_else(|e| e.into_inner());
        let index = board.names.iter().position(|n| n == name)?;
        if board.late.contains(&index) || board.suppressed.contains(&index) {
            return None;
        }
        let ready = match board.results.get(index) {
            Some(Slot::Ready(ready)) => Some(ready),
            Some(Slot::Failed(_)) => board.kept[index].as_ref(),
            _ => None,
        }?;
        let mut tools = self.tools_of(ready);
        tools.sort_by(|a, b| a.name().cmp(b.name()));
        Some(tools)
    }

    /// 시작 대기가 끝난 뒤에 연결을 마친 서버들의 도구(한 번만 나눠준다).
    pub fn take_new_tools(&self) -> Vec<Arc<McpTool>> {
        let mut board = self.shared.board.lock().unwrap_or_else(|e| e.into_inner());
        let late = std::mem::take(&mut board.late);
        let mut out = Vec::new();
        for index in late {
            if let Slot::Ready(ready) = &board.results[index] {
                out.extend(self.tools_of(ready));
            }
        }
        out.sort_by(|a, b| a.name().cmp(b.name()));
        out
    }

    /// (서버 이름, 메시지). 시작 실패·시간 초과.
    pub fn errors(&self) -> Vec<(String, String)> {
        let mut errors = self.errors.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let board = self.shared.board.lock().unwrap_or_else(|e| e.into_inner());
        for index in &board.late {
            if let Slot::Failed(message) = &board.results[*index] {
                errors.push((board.names[*index].clone(), if self.exact { "MCP server unavailable".to_string() } else { message.clone() }));
            }
        }
        errors
    }

    /// 연결된 서버의 안내 글(원본 `getServerInstructions`). 연결이 끝난 차례, 비어 있는 것은 뺀다.
    pub fn server_instructions(&self) -> Vec<(String, String)> {
        let board = self.shared.board.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for &index in &board.connected {
            if let Some(Slot::Ready(ready)) = board.results.get(index)
                && let Some(text) = ready.connection.instructions.as_deref().filter(|t| !t.is_empty())
            {
                out.push((board.names[index].clone(), text.to_string()));
            }
        }
        out
    }

    /// `--mcp-config`로 연 tools-only 관리자인가(원본 `isToolsOnly`).
    pub fn is_exact(&self) -> bool {
        self.exact
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// 모든 서버 이름(원본 `getAllServerNames`: 선언·연결 중·연결된 것).
    pub fn server_names(&self) -> Vec<String> {
        self.shared.board.lock().unwrap_or_else(|e| e.into_inner()).names.clone()
    }

    /// 한 서버의 지금 상태(원본 `getConnectionStatus`에 실패 표시를 더한 것). 모르는 이름이면 `None`.
    pub fn live_state(&self, name: &str) -> Option<LiveState> {
        let board = self.shared.board.lock().unwrap_or_else(|e| e.into_inner());
        let index = board.names.iter().position(|n| n == name)?;
        Some(match &board.results[index] {
            Slot::Pending => LiveState::Connecting,
            Slot::Ready(_) => LiveState::Connected,
            Slot::Down => LiveState::Disconnected,
            Slot::Failed(_) => LiveState::Failed,
        })
    }

    /// `/mcp suspend`로 도구 게시를 막은 서버인가(원본 `isExactServerSuppressed`).
    pub fn is_suppressed(&self, name: &str) -> bool {
        let board = self.shared.board.lock().unwrap_or_else(|e| e.into_inner());
        board.names.iter().position(|n| n == name).is_some_and(|i| board.suppressed.contains(&i))
    }

    /// `tools()` 안 이 서버의 도구 수(원본 `toolCount`: 숨긴 서버·끊은 서버는 0, 실패 재연결은 남긴 도구 수).
    pub fn tool_count(&self, name: &str) -> usize {
        self.server_tools(name).map(|tools| tools.len()).unwrap_or(0)
    }

    /// 선언 서버의 수준(세션 상태의 `scope`). 모르는 이름이면 `None`.
    pub fn server_level(&self, name: &str) -> Option<Level> {
        let board = self.shared.board.lock().unwrap_or_else(|e| e.into_inner());
        board.names.iter().position(|n| n == name).map(|i| board.configs[i].level)
    }

    /// 자리 하나를 비우고 그 세대를 돌려준다. 없으면 새 자리를 민다. 앞 연결은 호출자가 닫는다.
    fn prepare_slot(&self, config: &ServerConfig) -> (usize, u64, Option<Ready>) {
        let mut board = self.shared.board.lock().unwrap_or_else(|e| e.into_inner());
        let index = match board.names.iter().position(|n| n == &config.name) {
            Some(i) => i,
            None => {
                board.names.push(config.name.clone());
                board.configs.push(config.clone());
                board.results.push(Slot::Pending);
                board.gens.push(0);
                board.kept.push(None);
                self.cancels.lock().unwrap_or_else(|e| e.into_inner()).push(Cancel::new());
                board.names.len() - 1
            }
        };
        board.gens[index] += 1;
        let epoch = board.gens[index];
        board.configs[index] = config.clone();
        {
            let mut cancels = self.cancels.lock().unwrap_or_else(|e| e.into_inner());
            cancels[index].cancel();
            cancels[index] = Cancel::new();
        }
        let old = std::mem::replace(&mut board.results[index], Slot::Pending);
        let old = match old {
            Slot::Ready(ready) => Some(ready),
            _ => None,
        };
        (index, epoch, old)
    }

    /// 원본 `connectSessionServer`/`#prepareExactReplacement`: 한 서버의 연결을 새로 연다(있으면 닫고 다시).
    /// `config`은 이미 `resolve_config`를 거친 것이어야 한다. 도구를 돌려주고, 실패하면 `kept`에 앞 연결을 남긴다.
    async fn connect_slot(&self, config: ServerConfig) -> Result<Vec<Arc<McpTool>>, ()> {
        let (index, epoch, old) = self.prepare_slot(&config);
        let name = config.name.clone();
        let cancel = self.cancels.lock().unwrap_or_else(|e| e.into_inner())[index].clone();
        let mut job = self.handle.spawn(serve(index, epoch, name.clone(), config.clone(), self.cwd.clone(), self.exact, cancel, self.shared.clone(), false));
        if let Some(ready) = &old {
            ready.connection.close().await;
        }
        let wait = Duration::from_secs_f64(exact_startup_wait_ms(&[&config]) / 1000.0);
        if tokio::time::timeout(wait, &mut job).await.is_err() {
            // 선언한 제한 안에 못 붙으면 끊고 실패로 적는다(원본 `Promise.race`의 시간 초과). 늦게 오는 결과는 세대가 달라 버린다.
            self.cancels.lock().unwrap_or_else(|e| e.into_inner())[index].cancel();
            let mut board = self.shared.board.lock().unwrap_or_else(|e| e.into_inner());
            if board.gens[index] == epoch {
                board.gens[index] += 1;
                board.results[index] = Slot::Failed(format!("MCP server connection timed out during startup: {name}"));
                if old.is_some() {
                    board.kept[index] = old;
                }
            }
            return Err(());
        }
        // `timeout` 안에 끝나면 자리는 벌써 적혀 있다(다시 폴링하면 `JoinHandle polled after completion`이다).
        let mut board = self.shared.board.lock().unwrap_or_else(|e| e.into_inner());
        match &board.results[index] {
            Slot::Ready(ready) => {
                let mut tools = self.tools_of(ready);
                tools.sort_by(|a, b| a.name().cmp(b.name()));
                Ok(tools)
            }
            _ => {
                // 실패하면 앞 연결의 도구를 남긴다(원본 `preserveTools`). Failed 자리의 `kept`는 그대로 둔다.
                if old.is_some() {
                    board.kept[index] = old;
                }
                Err(())
            }
        }
    }

    /// 세션 `/mcp connect`·`reconnect`: 새로 읽은 선언(`mcp.json`)으로 연결을 연다(원본 `connectSessionServer`).
    #[allow(clippy::result_unit_err)] // 실패 사유는 자리(Slot::Failed)에 기록되고 호출자는 성패만 본다.
    pub async fn connect_declared(&self, config: &ServerConfig) -> Result<Vec<Arc<McpTool>>, ()> {
        let config = resolve_config(config.clone(), &self.resolve);
        self.connect_slot(config).await
    }

    /// tools-only `/mcp resume`·`reconnect`: 시작 때 해석한 설정 그대로 연결을 다시 연다.
    async fn connect_stored(&self, name: &str) -> Result<Vec<Arc<McpTool>>, ()> {
        let config = {
            let board = self.shared.board.lock().unwrap_or_else(|e| e.into_inner());
            let Some(index) = board.names.iter().position(|n| n == name) else { return Err(()) };
            board.configs[index].clone()
        };
        self.connect_slot(config).await
    }

    /// 세션 `/mcp disconnect`: 열려 있거나 붙는 중인 연결을 닫는다. 닫은 것이 있으면 참(원본 `disconnectServer`).
    pub async fn disconnect_control(&self, name: &str) -> bool {
        let old = {
            let mut board = self.shared.board.lock().unwrap_or_else(|e| e.into_inner());
            let Some(index) = board.names.iter().position(|n| n == name) else { return false };
            match &board.results[index] {
                Slot::Ready(_) | Slot::Pending | Slot::Failed(_) => {
                    board.gens[index] += 1;
                    board.kept[index] = None;
                    self.cancels.lock().unwrap_or_else(|e| e.into_inner())[index].cancel();
                    std::mem::replace(&mut board.results[index], Slot::Down)
                }
                Slot::Down => return false,
            }
        };
        if let Slot::Ready(ready) = old {
            ready.connection.close().await;
        }
        true
    }

    /// tools-only(`/mcp-config`) `/mcp suspend|resume|reconnect`(원본 `prepareExactServerControl`).
    pub async fn exact_control(&self, action: &str, name: &str) -> ExactOutcome {
        let (index, suppressed) = {
            let board = self.shared.board.lock().unwrap_or_else(|e| e.into_inner());
            let Some(index) = board.names.iter().position(|n| n == name) else { return ExactOutcome::UnknownServer };
            // tools-only 매니저는 실패·끊긴 서버의 장부를 지운다(원본): 그 자리는 모르는 서버다.
            if matches!(board.results[index], Slot::Failed(_) | Slot::Down) {
                return ExactOutcome::UnknownServer;
            }
            (index, board.suppressed.contains(&index))
        };
        match action {
            "suspend" => {
                if suppressed {
                    return ExactOutcome::AlreadySuspended;
                }
                self.shared.board.lock().unwrap_or_else(|e| e.into_inner()).suppressed.insert(index);
                ExactOutcome::Suspended
            }
            "resume" => {
                if !suppressed {
                    return ExactOutcome::NotSuspended(self.tool_count(name));
                }
                // 살아 있는 연결로 목록을 다시 받는다(원본 `#buildExactServerTools`).
                let connection = {
                    let board = self.shared.board.lock().unwrap_or_else(|e| e.into_inner());
                    match &board.results[index] {
                        Slot::Ready(ready) => Some(ready.connection.clone()),
                        _ => None,
                    }
                };
                if let Some(connection) = connection {
                    connection.clear_tools_cache();
                    if let Ok(tools) = connection.list_tools(&Cancel::new()).await {
                        let mut board = self.shared.board.lock().unwrap_or_else(|e| e.into_inner());
                        if let Slot::Ready(ready) = &mut board.results[index]
                            && Arc::ptr_eq(&ready.connection, &connection)
                        {
                            ready.tools = tools;
                        }
                        board.suppressed.remove(&index);
                        let tools = match &board.results[index] {
                            Slot::Ready(ready) => {
                                let mut tools = self.tools_of(ready);
                                tools.sort_by(|a, b| a.name().cmp(b.name()));
                                tools
                            }
                            _ => Vec::new(),
                        };
                        return ExactOutcome::Resumed(tools);
                    }
                }
                match self.connect_stored(name).await {
                    Ok(tools) => {
                        self.shared.board.lock().unwrap_or_else(|e| e.into_inner()).suppressed.remove(&index);
                        ExactOutcome::Resumed(tools)
                    }
                    // 실패하면 숨긴 채로 둔다("remains suspended").
                    Err(()) => ExactOutcome::Unavailable,
                }
            }
            // "reconnect"
            _ => {
                if suppressed {
                    return ExactOutcome::Unavailable;
                }
                match self.connect_stored(name).await {
                    Ok(tools) => ExactOutcome::Reconnected(tools),
                    Err(()) => ExactOutcome::Unavailable,
                }
            }
        }
    }

    /// 연결을 모두 닫는다: 루트 알림을 보내고 stdin을 닫은 뒤 잠깐 기다리고 끝내지 않으면 죽인다.
    pub async fn shutdown(&self) {
        {
            let mut closed = self.closed.lock().unwrap_or_else(|e| e.into_inner());
            if *closed {
                return;
            }
            *closed = true;
        }
        for cancel in self.cancels.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            cancel.cancel();
        }
        let connections: Vec<Arc<Connection>> = {
            let board = self.shared.board.lock().unwrap_or_else(|e| e.into_inner());
            board
                .results
                .iter()
                .filter_map(|s| match s {
                    Slot::Ready(ready) => Some(ready.connection.clone()),
                    _ => None,
                })
                .collect()
        };
        let task = self.handle.spawn(async move {
            for connection in connections {
                let _ = connection.notify_roots_changed().await;
                let _ = tokio::time::timeout(Duration::from_millis(CLOSE_WAIT_MS), connection.close()).await;
            }
        });
        let _ = task.await;
        if let Some(runtime) = self.runtime.lock().unwrap_or_else(|e| e.into_inner()).take() {
            runtime.shutdown_background();
        }
    }
}

/// 살아 있는 모든 매니저를 닫는다(원본 세션 종료 시 `disconnectAll`). 프로세스가 끝나기 전에 부른다.
pub async fn shutdown_all() {
    let all: Vec<Arc<McpManager>> = std::mem::take(&mut *managers().lock().unwrap_or_else(|e| e.into_inner()));
    for manager in all {
        manager.shutdown().await;
    }
}

impl Drop for McpManager {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.get_mut().unwrap_or_else(|e| e.into_inner()).take() {
            runtime.shutdown_background();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(timeout: Option<f64>) -> ServerConfig {
        ServerConfig { name: "a".into(), level: Level::User, autoload: None, enabled: None, timeout, protocol: None, oauth_token_url: None, transport: Transport::Http { url: "http://x".into(), headers: vec![] } }
    }

    #[test]
    fn 시작_대기는_선언한_제한시간에_따라_정해진다() {
        assert_eq!(startup_wait_ms(&[&config(None)]), 250.0);
        assert_eq!(startup_wait_ms(&[&config(Some(100.0))]), 600.0);
        assert_eq!(startup_wait_ms(&[&config(Some(30_000.0))]), 1750.0);
        assert_eq!(startup_wait_ms(&[&config(Some(0.0))]), 250.0);
    }

    #[test]
    fn 프로젝트_설정의_느낌표_값은_버리고_민감한_이름은_리터럴로_둔다() {
        let resolve: Resolver = Arc::new(|v| Some(format!("R({v})")));
        let mut cfg = config(None);
        cfg.level = Level::Project;
        cfg.transport = Transport::Http { url: "http://x".into(), headers: vec![("A".into(), "!echo".into()), ("B".into(), "MY_TOKEN".into()), ("C".into(), "plain".into())] };
        let out = resolve_config(cfg, &resolve);
        let Transport::Http { headers, .. } = out.transport else { panic!() };
        assert_eq!(headers, vec![("B".to_string(), "MY_TOKEN".to_string()), ("C".to_string(), "R(plain)".to_string())]);
    }
}

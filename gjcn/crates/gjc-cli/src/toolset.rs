//! 실행기가 쥐는 도구 구성: 활성 도구 목록, 숨은(discoverable) 도구 등록부와 `search_tool_bm25`의 활성화,
//! `move_session`의 옮기기 요청 창구.
//!
//! 원본에서는 `AgentSession`이 활성 도구 목록을 쥐고 `activateDiscoveredTools`로 도구를 목록 뒤에 붙이며
//! 시스템 프롬프트를 다시 만들고 `discovered_builtin_tool_selection` 엔트리를 적는다(`session/agent-session.ts`
//! 13936–14040, 14340–14470). 여기서는 [`ToolSet`]이 그 상태를 쥐고, 에이전트 루프가 매 요청마다 보는
//! [`gjc_agent::LiveConfig`]에 새 목록과 프롬프트를 올린다. 세션 파일에 쓸 엔트리는 쌓아 두었다가 실행기가 비운다.

use gjc_agent::LiveConfig;
use gjc_core::{AgentTool, ToolSpec};
use gjc_session::{ContextFile, PromptInput, SessionManager, Settings};
use gjc_tools::{DiscoverableTool, SessionRescope, ToolDiscovery, search_tool_bm25::schema_property_keys};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::{mpsc::UnboundedSender, oneshot};

/// 원본 `EffectiveToolDiscoveryMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryMode {
    Off,
    McpOnly,
    All,
}

impl DiscoveryMode {
    /// 원본 `resolveEffectiveDiscoveryMode`: `tools.discoveryMode`(기본 `all`)가 `off`가 아니면 그 값,
    /// `off`이면 `mcp.discoveryMode`가 켜졌거나 `--mcp-config`로 정확한 파일을 줬을 때 `mcp-only`.
    pub fn from_settings(settings: &Settings, explicit_mcp_config: bool) -> DiscoveryMode {
        match settings.get_str("tools.discoveryMode") {
            Some("off") => {
                if settings.get_bool("mcp.discoveryMode") == Some(true) || explicit_mcp_config {
                    DiscoveryMode::McpOnly
                } else {
                    DiscoveryMode::Off
                }
            }
            Some("mcp-only") => DiscoveryMode::McpOnly,
            _ => DiscoveryMode::All,
        }
    }
}

/// 시스템 프롬프트를 다시 만들 때 변하지 않는 입력. 시작 때 한 번 모아 둔다.
pub struct PromptBase {
    pub cwd: PathBuf,
    pub home: PathBuf,
    pub context_files: Vec<ContextFile>,
    pub agents_md_files: Vec<String>,
    /// 규칙서(rulebook) 규칙: 설명이 있고 TTSR·alwaysApply가 아닌 것(원본 `PromptInput.rules`).
    pub rules: Vec<gjc_session::prompt::PromptRule>,
    /// 본문이 프롬프트에 들어가는 `alwaysApply` 규칙.
    pub always_apply_rules: Vec<gjc_session::prompt::AlwaysApplyRule>,
    pub environment: Vec<(String, String)>,
    pub intent_field: String,
    pub tool_labels: Vec<(String, String)>,
    /// 시작 뒤에 들어온 MCP 도구(`tools/list_changed`·늦게 붙은 서버)의 `서버/도구` 라벨. 시작 때 도구는 `tool_labels`에 있다.
    pub mcp_labels: Mutex<Vec<(String, String)>>,
    pub custom_prompt: Option<String>,
    pub customization: Option<String>,
    pub append_prompt: Option<String>,
    pub discovery_active: bool,
    /// 하위 에이전트면 `[ROLE]`~`[COMPLETION]` 블록(원본 `executor.ts`의 `systemPrompt` 재정의: 마지막 블록 앞에 끼운다).
    pub subagent_block: Option<String>,
    /// 위임 지시문(`eagerTasks`) 여부. 프로필을 바꾸면 달라진다(원본 `syncEagerDelegation`).
    pub eager_tasks: std::sync::atomic::AtomicBool,
    /// 마스터 세션이면 프롬프트 말단에 붙는 마스터 지침(원본 `masterModeTemplate`; 재구축마다 다시 붙는다).
    pub master_appendix: Option<String>,
}

impl PromptBase {
    /// 활성 도구 목록으로 시스템 프롬프트를 만든다(원본 `rebuildSystemPrompt(activeToolNames, registry)`).
    pub fn build(&self, tools: &[Arc<dyn AgentTool>]) -> Vec<String> {
        let specs: Vec<ToolSpec> = tools.iter().map(|t| ToolSpec::from_tool(t.as_ref())).collect();
        let mut input = PromptInput::new(&self.cwd, &specs);
        input.context_files = self.context_files.clone();
        input.agents_md_files = self.agents_md_files.clone();
        input.rules = self.rules.clone();
        input.always_apply_rules = self.always_apply_rules.clone();
        input.environment = self.environment.clone();
        input.intent_field = Some(self.intent_field.clone());
        input.tool_labels = self.tool_labels.clone();
        input.tool_labels.extend(self.mcp_labels.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().cloned());
        input.home = Some(self.home.clone());
        input.custom_prompt = self.custom_prompt.clone();
        input.system_prompt_customization = self.customization.clone();
        input.append_prompt = self.append_prompt.clone();
        input.tool_discovery_active = self.discovery_active;
        input.subagent = self.subagent_block.is_some();
        input.eager_tasks = self.eager_tasks.load(std::sync::atomic::Ordering::Relaxed);
        let mut blocks = gjc_session::build_system_prompt(&input);
        if let Some(block) = &self.subagent_block {
            let at = blocks.len().saturating_sub(1);
            blocks.insert(at, block.clone());
        }
        // 원본 `withMasterGuidance`: 마스터 지침은 어떤 프롬프트 재구축 뒤에도 말단에 다시 붙는다.
        if let Some(appendix) = &self.master_appendix {
            blocks.push(appendix.clone());
        }
        blocks
    }
}

struct Inner {
    active: Vec<Arc<dyn AgentTool>>,
    /// 숨어 있어 `search_tool_bm25`로 활성화할 수 있는 도구(원본 `loadMode: "discoverable"`이고 활성이 아닌 레지스트리 항목).
    hidden: Vec<Arc<dyn AgentTool>>,
    /// 검색이 활성화한 도구 이름(활성화한 차례).
    selected: Vec<String>,
    /// 세션 파일에 아직 쓰지 않은 `discovered_builtin_tool_selection`의 `selectedToolNames`.
    pending: Vec<Vec<String>>,
    /// 계획 모드 빈 실행이 붙인 도구(원본 `#attachAskTool`): 찾기로 고른 것이 아니라 선택 엔트리에 남지 않고, 계획 모드가 끝나면 빠진다.
    attached: Vec<String>,
    /// 붙인 도구가 시스템 프롬프트에 아직 반영되지 않았는가(원본 `refreshBaseSystemPrompt`가 비동기라 붙인 직후 요청에는 닿지 않는다: 실측).
    prompt_stale: bool,
}

/// MCP 도구의 출처와 선택 상태(원본 `mcpServerName`·`mcpToolName`, `mcp_tool_selection`).
#[derive(Default)]
struct McpState {
    /// 도구 이름 → (서버 이름, MCP 도구 이름, 라벨).
    origins: std::collections::HashMap<String, McpOrigin>,
    /// 지금 선택된 MCP 도구 이름(활성 MCP 도구).
    selected: Vec<String>,
    /// 세션 파일에 아직 쓰지 않은 `mcp_tool_selection`의 `selectedToolNames`.
    pending: Vec<Vec<String>>,
    /// `tools/list_changed`로 받았지만 아직 도구 집합에 반영하지 않은 서버별 새 도구(서버 이름, 도구, 새 도구 중 켤 이름).
    queued: Vec<QueuedServerTools>,
}

/// MCP 도구의 출처: (서버 이름, MCP 도구 이름, 라벨).
pub type McpOrigin = (String, String, String);

/// 출처를 단 MCP 도구.
pub type McpToolEntry = (Arc<dyn AgentTool>, McpOrigin);

/// 반영을 기다리는 한 서버의 새 도구 목록.
type QueuedServerTools = (String, Vec<McpToolEntry>, Vec<String>);

pub struct ToolSet {
    inner: Mutex<Inner>,
    mcp: Mutex<McpState>,
    live: Arc<LiveConfig>,
    prompt: PromptBase,
    mode: DiscoveryMode,
}

/// 원본 도구 레지스트리 순서(`tools.list` 실측).
pub(crate) const REGISTRY_ORDER: [&str; 32] = [
    "read", "bash", "edit", "ast_grep", "ast_edit", "ask", "debug", "bisect", "eval", "python", "ssh", "find", "search", "lsp", "browser", "task", "subagent", "job", "monitor", "cron", "recipe", "irc",
    "todo_write", "web_search", "search_tool_bm25", "skill_discovery", "telegram_send", "write", "skill", "goal", "move_session", "resolve",
];

/// 숨은 도구의 BM25 요약(원본 `tool-catalog.generated.ts`의 `summary`). 없으면 설명의 앞 200자다.
fn hidden_summary(tool: &dyn AgentTool) -> String {
    match tool.name() {
        "ast_grep" => "Search code with AST patterns (structural grep)".to_string(),
        "ast_edit" => "Perform AST-aware code edits (structural refactoring)".to_string(),
        "ask" => "Ask the user a clarifying question".to_string(),
        "task" => crate::subagent::tools::TASK_SUMMARY.to_string(),
        "subagent" => crate::subagent::tools::SUBAGENT_SUMMARY.to_string(),
        "irc" => crate::subagent::tools::IRC_SUMMARY.to_string(),
        "job" => "Manage long-running background jobs (async bash/python)".to_string(),
        "monitor" => "Start a background monitor that streams stdout lines as task notifications".to_string(),
        "cron" => "Schedule, list, and cancel cron-style prompts (op: create | list | delete)".to_string(),
        "debug" => "Debug a running process with DAP (debugger adapter protocol)".to_string(),
        "bisect" => "Find the commit that introduced a regression by driving git bisect with a shell predicate".to_string(),
        "eval" => "Execute Python or JavaScript code in an in-process eval backend".to_string(),
        "python" => "Execute Python in a persistent per-session REPL kernel (every call is appended to the session transcript)".to_string(),
        "ssh" => "Execute a command on a remote host over SSH".to_string(),
        "lsp" => "Query LSP (language server) for diagnostics, hover info, and references".to_string(),
        "browser" => "Control a headless browser to navigate and interact with web pages".to_string(),
        "recipe" => "Execute a saved bash recipe (multi-step shell command preset)".to_string(),
        "telegram_send" => "Send a workspace file to Telegram".to_string(),
        "todo_write" => "Write a structured todo list to track progress within a session".to_string(),
        "web_search" => "Search the web for up-to-date information".to_string(),
        _ => tool.description().chars().take(200).collect(),
    }
}

impl ToolSet {
    pub fn new(live: Arc<LiveConfig>, prompt: PromptBase, mode: DiscoveryMode) -> Arc<ToolSet> {
        Arc::new(ToolSet { inner: Mutex::new(Inner { active: Vec::new(), hidden: Vec::new(), selected: Vec::new(), pending: Vec::new(), attached: Vec::new(), prompt_stale: false }), mcp: Mutex::new(McpState::default()), live, prompt, mode })
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 시작 때의 활성·숨은 도구와 이어받은 세션이 되살린 선택을 건다. `restored`는 이어받은 세션이 적어 둔 선택이다:
    /// 숨은 레지스트리에 있는 것만 되살려 활성 목록 뒤에 붙인다(원본 `selectRestorableDiscoveredBuiltinToolNames`).
    pub fn install(&self, active: Vec<Arc<dyn AgentTool>>, hidden: Vec<Arc<dyn AgentTool>>, restored: &[String]) {
        let mut inner = self.inner();
        inner.active = active;
        inner.hidden = hidden;
        for name in restored {
            if inner.selected.contains(name) {
                continue;
            }
            if let Some(at) = inner.hidden.iter().position(|t| t.name() == name) {
                let tool = inner.hidden.remove(at);
                inner.active.push(tool);
                inner.selected.push(name.clone());
            }
        }
    }

    pub fn active(&self) -> Vec<Arc<dyn AgentTool>> {
        self.inner().active.clone()
    }

    pub fn system_prompt(&self) -> Vec<String> {
        self.prompt.build(&self.inner().active)
    }

    /// 활성·숨은 도구를 모두 같은 함수로 감싼다(호스트의 허락 검사).
    pub fn map(&self, f: impl Fn(Arc<dyn AgentTool>) -> Arc<dyn AgentTool>) {
        let mut inner = self.inner();
        inner.active = std::mem::take(&mut inner.active).into_iter().map(&f).collect();
        inner.hidden = std::mem::take(&mut inner.hidden).into_iter().map(&f).collect();
    }

    /// 활성·숨은 도구를 이름으로 찾는다(원본 `getToolByName`; `eval`·`python`의 도구 다리가 쓴다).
    pub fn find(&self, name: &str) -> Option<Arc<dyn AgentTool>> {
        let inner = self.inner();
        inner.active.iter().chain(&inner.hidden).find(|t| t.name() == name).cloned()
    }

    /// 도구 다리용 조회: 인자를 스키마로 먼저 검증하는 도구(원본 `session.getToolForExecution`이 돌려주는 검증 포함 실행기).
    pub fn find_validated(&self, name: &str) -> Option<Arc<dyn AgentTool>> {
        self.find(name).map(|inner| Arc::new(ValidatedTool { inner }) as Arc<dyn AgentTool>)
    }

    /// 활성이거나 숨은 레지스트리에 있는 도구인가(원본 `#toolRegistry.has`).
    pub fn has(&self, name: &str) -> bool {
        let inner = self.inner();
        inner.active.iter().chain(&inner.hidden).any(|t| t.name() == name)
    }

    /// 숨은 도구를 활성 목록 뒤에 붙인다(원본 `#attachAskTool`). 이미 활성이거나 없으면 아무 일도 없다. 요청의 도구 목록에는 바로 오르지만
    /// 시스템 프롬프트는 [`ToolSet::refresh_prompt`]를 부를 때까지 그대로다. 찾기 선택 엔트리는 남기지 않는다.
    pub fn attach(&self, name: &str) -> bool {
        self.attach_inner(name, true)
    }

    /// 워크플로가 붙이는 도구(원본 `#attachAskTool`). 계획 모드의 [`ToolSet::detach_attached`]가 되돌리지 않고 세션 동안 남는다.
    pub fn attach_kept(&self, name: &str) -> bool {
        self.attach_inner(name, false)
    }

    fn attach_inner(&self, name: &str, track: bool) -> bool {
        let mut inner = self.inner();
        let Some(at) = inner.hidden.iter().position(|t| t.name() == name) else { return false };
        let tool = inner.hidden.remove(at);
        inner.active.push(tool);
        if track {
            inner.attached.push(name.to_string());
        }
        inner.prompt_stale = true;
        let tools = inner.active.clone();
        self.live.update(|l| l.tools = Some(tools));
        true
    }

    /// 지금 활성 도구로 시스템 프롬프트를 다시 만들어 요청 구성에 올리고 돌려준다(도구 설명·와이어 이름이 바뀌었을 때).
    pub fn rebuild_prompt(&self) -> Vec<String> {
        let mut inner = self.inner();
        inner.prompt_stale = false;
        let system_prompt = self.prompt.build(&inner.active);
        let for_live = system_prompt.clone();
        self.live.update(|l| l.system_prompt = Some(for_live));
        system_prompt
    }

    /// 위임 정책이 바뀌었을 때(원본 `syncEagerDelegation`): 켜졌으면 숨은 `task`를 활성으로 올리고, 시스템 프롬프트를 다시 만들어 요청 구성에 올린다.
    pub fn sync_eager(&self, eager: bool) {
        self.prompt.eager_tasks.store(eager, std::sync::atomic::Ordering::Relaxed);
        if eager {
            self.activate(&["task".to_string()]);
        }
        self.rebuild_prompt();
    }

    /// 붙인 도구가 시스템 프롬프트에 닿게 한다.
    pub fn refresh_prompt(&self) {
        let mut inner = self.inner();
        if !std::mem::take(&mut inner.prompt_stale) {
            return;
        }
        let system_prompt = self.prompt.build(&inner.active);
        self.live.update(|l| l.system_prompt = Some(system_prompt));
    }

    /// 붙였던 도구를 숨은 자리로 돌린다(계획 모드가 끝나 원래 도구 목록으로 돌아간다: 원본 `PlanModeController.exit`).
    pub fn detach_attached(&self) {
        let mut inner = self.inner();
        let names = std::mem::take(&mut inner.attached);
        let mut changed = false;
        for name in names {
            if let Some(at) = inner.active.iter().position(|t| t.name() == name) {
                let tool = inner.active.remove(at);
                inner.hidden.insert(0, tool);
                changed = true;
            }
        }
        if changed || std::mem::take(&mut inner.prompt_stale) {
            let system_prompt = self.prompt.build(&inner.active);
            let tools = inner.active.clone();
            self.live.update(|l| {
                l.tools = Some(tools);
                l.system_prompt = Some(system_prompt);
            });
        }
    }

    /// 활성이거나 숨은 레지스트리의 모든 도구 이름(원본 `tools.list`의 `getAllToolNames`; 활성 뒤에 숨은 도구).
    pub fn all_names(&self) -> Vec<String> {
        let inner = self.inner();
        let mut names: Vec<String> = inner.active.iter().chain(&inner.hidden).map(|t| t.name().to_string()).collect();
        // 원본 `tools.list`는 활성 여부와 상관없이 레지스트리 순서다. 모르는 이름은 뒤에 둔다.
        names.sort_by_key(|n| REGISTRY_ORDER.iter().position(|r| r == n).unwrap_or(REGISTRY_ORDER.len()));
        names
    }

    /// `tools.active.set`(원본 `setActiveToolsByName`): 이름에 든 도구만 활성으로 두고(모르는 이름은 건너뛴다) 나머지는 숨은 자리로 돌린다.
    /// 활성 순서는 레지스트리 순서(지금 활성 → 숨은 순)를 지킨다. 시스템 프롬프트와 요청의 도구 목록을 바로 새로 만든다.
    pub fn set_active(&self, names: &[String]) {
        let mut inner = self.inner();
        let pool: Vec<Arc<dyn AgentTool>> = std::mem::take(&mut inner.active).into_iter().chain(std::mem::take(&mut inner.hidden)).collect();
        let (active, hidden): (Vec<_>, Vec<_>) = pool.into_iter().partition(|t| names.iter().any(|n| n == t.name()));
        inner.active = active;
        inner.hidden = hidden;
        inner.selected.retain(|n| names.contains(n));
        self.mcp_state().selected.retain(|n| names.contains(n));
        inner.attached.retain(|n| names.contains(n));
        inner.prompt_stale = false;
        let system_prompt = self.prompt.build(&inner.active);
        let tools = inner.active.clone();
        self.live.update(|l| {
            l.tools = Some(tools);
            l.system_prompt = Some(system_prompt);
        });
    }

    /// 원본 `refreshSshTool`: `/ssh add·remove` 뒤 `ssh` 도구를 새 호스트 목록으로 다시 만든다. 활성 목록에서 빼었다가
    /// 호스트가 있고 (이미 활성이었거나 `activate`인데 전에는 호스트가 없었으면) 활성 끝에 다시 붙인다. 원본은 호스트가 없으면
    /// 레지스트리에서 지우지만 여기서는 숨은 도구로 둔다(호스트 없는 `ssh`는 불러도 로드에 실패한다).
    pub fn refresh_ssh(&self, fresh: Arc<dyn AgentTool>, has_hosts: bool, had_hosts: bool, allowed: bool, activate: bool) {
        let mut inner = self.inner();
        let was_active = inner.active.iter().any(|t| t.name() == "ssh");
        inner.active.retain(|t| t.name() != "ssh");
        inner.hidden.retain(|t| t.name() != "ssh");
        if has_hosts && allowed && (was_active || (activate && !had_hosts)) {
            inner.active.push(fresh);
        } else {
            if !has_hosts {
                inner.selected.retain(|n| n != "ssh");
            }
            inner.hidden.push(fresh);
        }
        inner.prompt_stale = false;
        let system_prompt = self.prompt.build(&inner.active);
        let tools = inner.active.clone();
        self.live.update(|l| {
            l.tools = Some(tools);
            l.system_prompt = Some(system_prompt);
        });
    }

    /// 도구 찾기 방식(원본 `resolveEffectiveDiscoveryMode`).
    pub fn mode(&self) -> DiscoveryMode {
        self.mode
    }

    /// 세션 파일에 쓸 선택 엔트리를 꺼낸다.
    pub fn take_pending(&self) -> Vec<Vec<String>> {
        std::mem::take(&mut self.inner().pending)
    }

    fn mcp_state(&self) -> std::sync::MutexGuard<'_, McpState> {
        self.mcp.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 세션 파일에 쓸 `mcp_tool_selection`의 `selectedToolNames`를 꺼낸다.
    pub fn take_pending_mcp(&self) -> Vec<Vec<String>> {
        std::mem::take(&mut self.mcp_state().pending)
    }

    /// MCP 도구의 출처를 등록한다. `selected`는 시작 때 활성인 MCP 도구 이름이다.
    pub fn register_mcp(&self, origins: Vec<(String, String, String, String)>, selected: Vec<String>) {
        let mut mcp = self.mcp_state();
        for (name, server, tool, label) in origins {
            mcp.origins.insert(name, (server, tool, label));
        }
        mcp.selected.extend(selected);
    }

    /// 지금 선택된 MCP 도구 이름(`/mcp reconnect`가 이전 선택을 되살리는 데 쓴다; 원본 `getSelectedMCPToolNames`).
    pub fn mcp_selected(&self) -> Vec<String> {
        self.mcp_state().selected.clone()
    }

    /// 시작 뒤 들어온 MCP 도구의 라벨을 시스템 프롬프트 도구 목록용으로 적는다(같은 이름은 덮어쓴다).
    fn note_mcp_label(&self, name: &str, label: &str) {
        let mut labels = self.prompt.mcp_labels.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        labels.retain(|(n, _)| n != name);
        labels.push((name.to_string(), label.to_string()));
    }

    /// 시작 대기가 끝난 뒤 붙은 서버의 도구를 더한다(원본 `#replaceServerTools` + `notifyToolsChanged`). 활성이면 시스템 프롬프트와 요청 도구를 다시 만든다.
    pub fn add_mcp_tools(&self, tools: Vec<(Arc<dyn AgentTool>, McpOrigin, bool)>) {
        if tools.is_empty() {
            return;
        }
        let mut inner = self.inner();
        let mut mcp = self.mcp_state();
        let mut any_active = false;
        for (tool, origin, active) in tools {
            let name = tool.name().to_string();
            if inner.active.iter().chain(&inner.hidden).any(|t| t.name() == name) {
                continue;
            }
            self.note_mcp_label(&name, &origin.2);
            mcp.origins.insert(name.clone(), origin);
            if active {
                inner.active.push(tool);
                mcp.selected.push(name);
                any_active = true;
            } else {
                inner.hidden.push(tool);
            }
        }
        if any_active {
            let system_prompt = self.prompt.build(&inner.active);
            let tools = inner.active.clone();
            self.live.update(|l| {
                l.tools = Some(tools);
                l.system_prompt = Some(system_prompt);
            });
        }
    }
}

/// 새로고침이 도구 집합에 닿기까지의 지연. 원본은 목록을 다시 받은 뒤 프롬프트를 다시 만드는 비동기 게시 사슬(`syncOwnedMcpTools`)을 거쳐서
/// 서버 알림 직후 이미 시작된 모델 요청은 옛 도구 목록으로 나간다(실측: 알림을 낸 도구 결과 다음 요청은 옛 목록, 그다음 요청부터 새 목록).
/// 이 구현은 목록을 바로 바꾸지 않고 이 시간 뒤(또는 도구 찾기가 목록을 보기 직전)에 바꿔 같은 순서를 만든다.
const MCP_PUBLISH_DELAY: std::time::Duration = std::time::Duration::from_millis(50);

impl ToolSet {
    /// 한 서버의 새 도구 목록을 반영 대기열에 넣는다. 같은 서버의 앞선 대기분은 대체된다.
    pub fn queue_mcp_server_tools(self: &Arc<Self>, server: &str, tools: Vec<McpToolEntry>, activate: Vec<String>) {
        {
            let mut mcp = self.mcp_state();
            mcp.queued.retain(|(s, _, _)| s != server);
            mcp.queued.push((server.to_string(), tools, activate));
        }
        let weak = Arc::downgrade(self);
        std::thread::spawn(move || {
            std::thread::sleep(MCP_PUBLISH_DELAY);
            if let Some(toolset) = weak.upgrade() {
                toolset.flush_mcp_queue();
            }
        });
    }

    /// 대기열의 새 도구 목록을 반영한다.
    pub fn flush_mcp_queue(&self) {
        let queued = std::mem::take(&mut self.mcp_state().queued);
        for (server, tools, activate) in queued {
            self.replace_mcp_server_tools(&server, tools, &|name: &str| activate.iter().any(|n| n == name));
        }
    }

    /// 한 서버의 도구를 새 목록으로 바꾼다(원본 `refreshServerTools`의 `#replaceServerTools` + `notifyToolsChanged`, 세션 쪽 `replaceNamedCustomTools`).
    /// 이름이 같은 도구는 활성·숨은 자리를 지킨 채 새 개체로 바뀌고, 없어진 도구는 빠지며, 새 도구는 `authoritative`가 참일 때만
    /// 활성이다(원본 `activateNewTools: false`: 이어받은 세션·`--tools`가 고른 이름만 켠다). 세션 파일에는 선택을 쓰지 않는다(`persistMCPSelection: false`).
    pub fn replace_mcp_server_tools(&self, server: &str, tools: Vec<McpToolEntry>, authoritative: &dyn Fn(&str) -> bool) {
        let mut inner = self.inner();
        let mut mcp = self.mcp_state();
        let mut touched_active = false;
        let next: std::collections::HashSet<String> = tools.iter().map(|(t, _)| t.name().to_string()).collect();
        let owned = |mcp: &McpState, name: &str| mcp.origins.get(name).is_some_and(|o| o.0 == server);
        // 없어진 도구를 뺀다.
        let gone: Vec<String> = mcp.origins.iter().filter(|(n, o)| o.0 == server && !next.contains(*n)).map(|(n, _)| n.clone()).collect();
        for name in &gone {
            touched_active |= inner.active.iter().any(|t| t.name() == name);
            inner.active.retain(|t| t.name() != name);
            inner.hidden.retain(|t| t.name() != name);
            inner.attached.retain(|n| n != name);
            mcp.origins.remove(name);
            mcp.selected.retain(|n| n != name);
        }
        for (tool, origin) in tools {
            let name = tool.name().to_string();
            // 다른 서버·내장 도구가 이미 쥔 이름은 건드리지 않는다.
            let held_elsewhere = inner.active.iter().chain(&inner.hidden).any(|t| t.name() == name) && !owned(&mcp, &name);
            if held_elsewhere {
                continue;
            }
            self.note_mcp_label(&name, &origin.2);
            mcp.origins.insert(name.clone(), origin);
            if let Some(slot) = inner.active.iter_mut().find(|t| t.name() == name) {
                *slot = tool;
                touched_active = true;
            } else if let Some(slot) = inner.hidden.iter_mut().find(|t| t.name() == name) {
                *slot = tool;
            } else if authoritative(&name) {
                inner.active.push(tool);
                mcp.selected.push(name);
                touched_active = true;
            } else {
                inner.hidden.push(tool);
            }
        }
        if touched_active {
            let system_prompt = self.prompt.build(&inner.active);
            let tools = inner.active.clone();
            self.live.update(|l| {
                l.tools = Some(tools);
                l.system_prompt = Some(system_prompt);
            });
        }
    }
}

impl ToolDiscovery for ToolSet {
    fn enabled(&self) -> bool {
        self.mode != DiscoveryMode::Off
    }

    /// 원본 `getDiscoverableTools`: `all`이면 숨은 도구 전부, `mcp-only`이면 숨은 MCP 도구만 들어간다.
    fn discoverable(&self) -> Vec<DiscoverableTool> {
        self.flush_mcp_queue();
        if self.mode == DiscoveryMode::Off {
            return Vec::new();
        }
        // 잠금 순서는 늘 inner → mcp다(`activate`와 같다).
        let inner = self.inner();
        let mcp = self.mcp_state();
        inner
            .hidden
            .iter()
            .filter(|tool| self.mode == DiscoveryMode::All || mcp.origins.contains_key(tool.name()))
            .map(|tool| {
                let origin = mcp.origins.get(tool.name());
                DiscoverableTool {
                name: tool.name().to_string(),
                // MCP 도구의 라벨은 `서버/도구`, 요약은 설명 앞 200자다(원본 `getDiscoverableTool`).
                label: origin.map(|o| o.2.clone()).unwrap_or_else(|| self.prompt.tool_labels.iter().find(|(n, _)| n == tool.name()).map_or_else(|| tool.name().to_string(), |(_, l)| l.clone())),
                description: tool.description().to_string(),
                summary: hidden_summary(tool.as_ref()),
                server_name: origin.map(|o| o.0.clone()),
                mcp_tool_name: origin.map(|o| o.1.clone()),
                // 원본은 `ask`·`task`의 스키마 키를 싣지 않는다(실측 `schema_keys: []`; 검색 점수에도 키가 안 들어간다).
                // `task`가 키를 가지면 같은 질의에서 `ssh`와 점수가 같아져 이름순으로 뒤집힌다(`--ask` 대조).
                // MCP 도구의 `_i`는 에이전트 루프가 요청 직전에 넣는 칸이라 원본 스키마 키에 없다.
                schema_keys: if matches!(tool.name(), "ask" | "task") { Vec::new() } else { schema_property_keys(&tool.parameters()).into_iter().filter(|k| origin.is_none() || k != "_i").collect() },
            }})
            .collect()
    }

    /// 원본 `getSelectedDiscoveredToolNames`: MCP 선택이 먼저, 그다음 숨은 내장 도구 선택.
    fn selected(&self) -> Vec<String> {
        let inner = self.inner();
        let mcp = self.mcp_state();
        let mut names = mcp.selected.clone();
        for name in &inner.selected {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        names
    }

    /// 원본 `#activateDiscoveredTools`: 숨은 도구를 활성 목록 뒤에 붙이고, 시스템 프롬프트를 다시 만들어 루프에 올리고,
    /// 선택 엔트리를 쌓는다. 이미 활성이거나 모르는 이름은 건너뛴다.
    fn activate(&self, names: &[String]) -> Vec<String> {
        self.flush_mcp_queue();
        let mut inner = self.inner();
        let mut mcp = self.mcp_state();
        let (mut mcp_changed, mut builtin_changed) = (false, false);
        let mut activated: Vec<String> = Vec::new();
        for name in names {
            if activated.contains(name) {
                continue;
            }
            if let Some(at) = inner.hidden.iter().position(|t| t.name() == name) {
                let tool = inner.hidden.remove(at);
                inner.active.push(tool);
                if mcp.origins.contains_key(name) {
                    // MCP 도구의 선택은 `mcp_tool_selection`이 따로 맡는다(원본 `appendMCPToolSelection`).
                    mcp.selected.push(name.clone());
                    mcp_changed = true;
                } else {
                    inner.selected.push(name.clone());
                    builtin_changed = true;
                }
                activated.push(name.clone());
            }
        }
        if mcp_changed {
            let selected = mcp.selected.clone();
            mcp.pending.push(selected);
        }
        if !activated.is_empty() {
            let system_prompt = self.prompt.build(&inner.active);
            let tools = inner.active.clone();
            self.live.update(|l| {
                l.tools = Some(tools);
                l.system_prompt = Some(system_prompt);
            });
            if builtin_changed {
                let selected = inner.selected.clone();
                inner.pending.push(selected);
            }
        }
        activated
    }
}

/// 이어받은 세션이 적어 둔 숨은 도구 선택(원본 `buildSessionContext`: 마지막 `discovered_builtin_tool_selection`,
/// 또는 `selectedDiscoveredBuiltinToolNames`를 실은 `mcp_tool_selection`).
pub fn restored_selection(session: &SessionManager) -> Vec<String> {
    let mut selected = Vec::new();
    for entry in session.entries() {
        let names = match entry.kind.as_str() {
            "discovered_builtin_tool_selection" => entry.field("selectedToolNames"),
            "mcp_tool_selection" => entry.field("selectedDiscoveredBuiltinToolNames"),
            _ => None,
        };
        if let Some(list) = names.and_then(Value::as_array) {
            selected = list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
        }
    }
    selected
}

/// 이어받은 세션의 마지막 `mcp_tool_selection`(원본 `buildSessionContext`의 `selectedMCPToolNames`). 엔트리가 없으면 `None`.
pub fn restored_mcp_selection(session: &SessionManager) -> Option<Vec<String>> {
    let mut selected = None;
    for entry in session.entries() {
        if entry.kind == "mcp_tool_selection"
            && let Some(list) = entry.field("selectedToolNames").and_then(Value::as_array)
        {
            selected = Some(list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect());
        }
    }
    selected
}

/// 도구가 실행기에 보내는 옮기기 요청. 실행기가 세션 파일을 옮기고 결과를 답한다.
pub struct MoveRequest {
    pub to: PathBuf,
    pub reply: oneshot::Sender<Result<(), String>>,
}

/// `move_session`이 쥐는 옮기기 권한(원본 `rescopeSessionCwd`가 닫고 있는 `moveConsumed`와 세션 cwd).
pub struct MoveGate {
    cwd: Mutex<PathBuf>,
    consumed: AtomicBool,
    requests: UnboundedSender<MoveRequest>,
}

impl MoveGate {
    pub fn new(cwd: &Path, requests: UnboundedSender<MoveRequest>) -> MoveGate {
        MoveGate { cwd: Mutex::new(cwd.to_path_buf()), consumed: AtomicBool::new(false), requests }
    }

    /// 사용자 쪽 옮기기(`session.cwd.move`)가 cwd를 바꿨을 때 맞춘다. 한 번 쓴 것으로 치지는 않는다.
    pub fn set_cwd(&self, cwd: &Path) {
        *self.cwd.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = cwd.to_path_buf();
    }
}

impl SessionRescope for MoveGate {
    fn current_cwd(&self) -> PathBuf {
        self.cwd.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    fn consumed(&self) -> bool {
        self.consumed.load(Ordering::SeqCst)
    }

    fn commit(&self, to: PathBuf) -> futures::future::BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let (reply, answer) = oneshot::channel();
            self.requests.send(MoveRequest { to: to.clone(), reply }).map_err(|_| "Session move is unavailable: the session event consumer has stopped.".to_string())?;
            answer.await.map_err(|_| "Session move did not report an outcome.".to_string())??;
            self.set_cwd(&to);
            self.consumed.store(true, Ordering::SeqCst);
            Ok(())
        })
    }
}

/// 실행 전에 인자를 도구 스키마로 검증하고 강제 변환하는 도구 겉싸개.
struct ValidatedTool {
    inner: Arc<dyn AgentTool>,
}

impl AgentTool for ValidatedTool {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn description(&self) -> &str {
        self.inner.description()
    }
    fn parameters(&self) -> serde_json::Value {
        self.inner.parameters()
    }
    fn concurrency(&self) -> gjc_core::Concurrency {
        self.inner.concurrency()
    }
    fn matcher_entries(&self, args: &serde_json::Value, cwd: &std::path::Path) -> Option<Vec<gjc_core::MatcherEntry>> {
        self.inner.matcher_entries(args, cwd)
    }
    fn matcher_digest(&self, args: &serde_json::Value, cwd: &std::path::Path) -> Option<String> {
        self.inner.matcher_digest(args, cwd)
    }
    fn raw_argument_validation(&self, args: &serde_json::Value) -> gjc_core::RawArgumentValidation {
        self.inner.raw_argument_validation(args)
    }
    fn display_safe_escaped_arg_fields(&self) -> &'static [&'static str] {
        self.inner.display_safe_escaped_arg_fields()
    }
    fn execute<'a>(&'a self, tool_call_id: &'a str, args: serde_json::Value, ctx: gjc_core::ToolContext) -> futures::future::BoxFuture<'a, Result<gjc_core::ToolResult, gjc_core::ToolError>> {
        Box::pin(async move {
            let args = gjc_agent::validate_tool_call_arguments(self.inner.as_ref(), &args, gjc_agent::Dialect::Zod).map_err(gjc_core::ToolError::new)?;
            self.inner.execute(tool_call_id, args, ctx).await
        })
    }
}

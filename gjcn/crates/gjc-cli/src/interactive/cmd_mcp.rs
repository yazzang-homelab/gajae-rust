//! `/mcp` 슬래시 명령(원본 `slash-commands/builtin-registry.ts` 1879행의 `mcp` 항목과 365행 `handleSessionMcpTui`,
//! `renderExactMcpStatus`·`renderSessionMcpStatus`, `agent-session.ts`의 `controlExactMcpServer`·`controlSessionMcpServer`).
//!
//! 제어 면은 두 갈래다: `--mcp-config`로 띄운 세션은 정확한 파일 제어(`status|list|suspend|resume|reconnect`),
//! 일반 autoload 세션은 세션 제어(`status|list|connect|disconnect|reconnect`)를 쓴다. 둘 다 없으면
//! 원본처럼 입력 전체를 프롬프트로 돌린다(`{prompt: command.text}` — `exec`가 `Some`을 돌려주는 갈래).
//!
//! 원본과 다른 점: 원본은 스트리밍 중 `/mcp`도 곧바로 실행해 `busy` 오류를 내지만, 이 실행기는 큐에 쌓아
//! 모델이 쉴 때 돌리므로 `busy` 갈래는 닿지 않는다. `/mcp`를 치는 동안의 하위 명령 완성(자동완성)은
//! 정확한 파일 면의 하위 명령만 띄운다(세션 면의 `connect|disconnect|reconnect`는 정적 표가 못 바꾼다).

use std::collections::HashMap;
use std::sync::Arc;

use gjc_core::AgentTool;
use gjc_mcp::config::{Level, LoadOptions};
use gjc_mcp::{DisabledReason, ExactOutcome, LiveState, McpTool};
use gjc_session::locale_compare;
use gjc_tui::autocomplete::sanitize_display_line;
use gjc_tui::utils::replace_tabs;

use super::driver::App;
use super::ownership_ui;
use crate::runtime::{McpControls, Runtime};

/// Report a failed `/mcp` control operation using the session operator sentence when ownership
/// refused it, or the busy warning / generic failure fallback (upstream `reportMcpControlFailure`).
fn report_mcp_control_failure(
    app: &App,
    subcommand: &str,
    refusal: Option<&gjc_session::claim_set::ClaimRefusalError>,
) {
    if let Some(err) = refusal {
        app.shared
            .chat
            .borrow_mut()
            .show_error(&ownership_ui::refusal_message(err));
        return;
    }
    app.shared
        .chat
        .borrow_mut()
        .show_error(&format!("MCP {subcommand} failed."));
}

/// Verify session ownership before mutating MCP controls on a persisted session.
async fn check_mcp_ownership(app: &App, rt: &Runtime, subcommand: &str) -> bool {
    if let Some(session) = rt.session.as_ref().filter(|s| !s.is_memory())
        && let Some(refusal) = session.claim_set().refusal().await
    {
        report_mcp_control_failure(app, subcommand, Some(&refusal));
        return false;
    }
    true
}

/// 원본 `SESSION_MCP_USAGE`.
const SESSION_USAGE: &str = "/mcp [status|list|connect <name>|disconnect <name>|reconnect <name>]";
/// 정확한 파일 면의 쓰임새(원본 1912행의 Usage 문구).
const EXACT_USAGE: &str = "/mcp [status|list|suspend <name>|resume <name>|reconnect <name>]";

/// 원본 `exactMcpDisplayName`: 표시 안전 글자로 씻고 비면 `<unnamed>`.
fn display_name(name: &str) -> String {
    let sanitized = replace_tabs(&sanitize_display_line(name));
    if sanitized.is_empty() { "<unnamed>".to_string() } else { sanitized }
}

/// `handleTui`(원본 1891~): 두 제어가 모두 없으면 입력을 프롬프트로 돌린다(`{prompt: command.text}`).
/// `Cmd`에는 `/mcp` 뒤의 인자만 있어 `command.text`는 `/mcp`와 인자로 다시 만든다
/// (원본은 입력 원문을 쓴다 — 연속 공백 같은 글자 차이만 남는다).
pub async fn mcp(app: &mut App, rt: &mut Runtime, args: &str) -> Option<String> {
    match rt.mcp_controls() {
        McpControls::None => Some(if args.is_empty() { "/mcp".to_string() } else { format!("/mcp {args}") }),
        McpControls::Exact => {
            exact_mcp(app, rt, args).await;
            None
        }
        McpControls::Session => {
            session_mcp(app, rt, args).await;
            None
        }
    }
}

/// `mcp.enableProjectConfig` 판정(원본 `nativeProjectMcpAutoload`, `mcp.rs` `start`와 같은 규칙).
fn load_options<'a>(rt: &'a Runtime) -> LoadOptions<'a> {
    let project = rt.settings().get_bool("mcp.enableProjectConfig");
    LoadOptions { cwd: rt.cwd(), agent_dir: rt.paths().agent_dir(), enable_project_config: project != Some(false), allow_project_stdio: project == Some(true) }
}

/// 세션 상태 표의 한 줄(원본 `renderSessionMcpStatus`의 서버 항목).
struct SessionRow {
    name: String,
    scope: &'static str,
    state: &'static str,
    autoload: bool,
    tool_count: usize,
    declared: bool,
}

/// 매니저 상태를 원본 `getConnectionStatus`+`failed` 세트 조합으로 바꾼다:
/// 붙었거나 붙는 중이면 그대로, 아니면 실패 자리는 `failed`, 나머지는 `disconnected`.
fn session_state(live: Option<LiveState>) -> (&'static str, bool) {
    match live {
        Some(LiveState::Connected) => ("connected", false),
        Some(LiveState::Connecting) => ("connecting", false),
        Some(LiveState::Failed) => ("disconnected", true),
        _ => ("disconnected", false),
    }
}

/// 원본 `#buildSessionMcpStatus`: 선언 목록과 매니저 장부를 합친다.
fn session_snapshot(rt: &Runtime) -> (bool, Vec<SessionRow>) {
    let declared = gjc_mcp::config::load_declared(&load_options(rt));
    let mut rows = Vec::new();
    let mut known: HashMap<&str, ()> = HashMap::new();
    let manager = rt.mcp().map(|m| m.manager.clone());
    for server in &declared {
        known.insert(&server.name, ());
        let (live, count) = manager.as_ref().map(|m| (m.live_state(&server.name), m.tool_count(&server.name))).unwrap_or((None, 0));
        let (live_str, is_failed) = session_state(live);
        let state = if server.disabled.is_some() {
            "disabled"
        } else if live_str != "disconnected" {
            live_str
        } else if is_failed {
            "failed"
        } else {
            "disconnected"
        };
        rows.push(SessionRow {
            name: display_name(&server.name),
            scope: if server.level == Level::Project { "project" } else { "global" },
            state,
            autoload: server.autoload,
            tool_count: count,
            declared: true,
        });
    }
    // mcp.json에서 빠졌지만 아직 연결·도구가 남은 서버도 원본처럼 목록에 둔다("not in mcp.json").
    if let Some(manager) = &manager {
        for name in manager.server_names() {
            if known.contains_key(name.as_str()) {
                continue;
            }
            let (live, count) = (manager.live_state(&name), manager.tool_count(&name));
            let (live_str, is_failed) = session_state(live);
            if live_str == "disconnected" && count == 0 {
                continue;
            }
            rows.push(SessionRow {
                name: display_name(&name),
                scope: if manager.server_level(&name) == Some(Level::Project) { "project" } else { "global" },
                state: if live_str != "disconnected" { live_str } else if is_failed { "failed" } else { "disconnected" },
                autoload: false,
                tool_count: count,
                declared: false,
            });
        }
    }
    rows.sort_by(|a, b| locale_compare(&a.name, &b.name));
    // 원본 `#sessionMcpManager`: 소유 매니저가 없으면 사용 불가다. 세션 면을 받은 루트 세션은 원본이
    // 빈 매니저라도 만들어 두므로 여기서는 늘 사용 가능이다(`--no-tools`로 매니저를 안 만든 차이만 남는다).
    (true, rows)
}

/// 원본 `renderSessionMcpStatus`.
fn render_session_status(available: bool, servers: &[SessionRow]) -> String {
    let mut lines = vec!["MCP servers (this session):".to_string()];
    if !available {
        lines.push("MCP controls are not available in this session.".to_string());
    }
    if servers.is_empty() {
        lines.push("MCP servers: none declared in global or project mcp.json.".to_string());
    }
    for server in servers {
        let suffix = if server.declared { "" } else { " · not in mcp.json" };
        lines.push(format!("  {} · {} · {} · autoload {} · {} tools{}", server.name, server.scope, server.state, if server.autoload { "on" } else { "off" }, server.tool_count, suffix));
    }
    lines.join("\n")
}

/// 원본 `handleSessionMcpTui`.
async fn session_mcp(app: &mut App, rt: &mut Runtime, args: &str) {
    let argv: Vec<&str> = args.split_whitespace().collect();
    let subcommand = argv.first().copied().unwrap_or("status");
    if subcommand == "status" || subcommand == "list" {
        if argv.len() > 1 {
            app.shared.chat.borrow_mut().show_error(&format!("Usage: /mcp {subcommand}"));
            return;
        }
        let (available, servers) = session_snapshot(rt);
        app.shared.chat.borrow_mut().show_status(&render_session_status(available, &servers));
        return;
    }
    if !matches!(subcommand, "connect" | "disconnect" | "reconnect") {
        app.shared.chat.borrow_mut().show_error(&format!("Unknown subcommand: {}. Usage: {SESSION_USAGE}", display_name(subcommand)));
        return;
    }
    let Some(name) = argv.get(1).copied().filter(|_| argv.len() == 2) else {
        app.shared.chat.borrow_mut().show_error(&format!("Server name required. Usage: /mcp {subcommand} <name>"));
        return;
    };
    if !check_mcp_ownership(app, rt, subcommand).await {
        return;
    }
    session_control(app, rt, subcommand, name).await;
}

/// 도구와 (서버, MCP 도구 이름, 표시 이름).
type ToolEntry = (Arc<dyn AgentTool>, (String, String, String));

/// 세션 도구 집합에 한 서버의 도구를 새 목록으로 넣는다(원본 `refreshMCPTools`).
/// `authoritative`가 참인 도구만 활성으로 둔다.
fn install_server_tools(rt: &Runtime, server: &str, tools: &[Arc<McpTool>], authoritative: &dyn Fn(&str) -> bool) {
    let entries: Vec<ToolEntry> = tools
        .iter()
        .map(|tool| {
            let entry = (tool.server_name().to_string(), tool.mcp_tool_name().to_string(), tool.label().to_string());
            (tool.clone() as Arc<dyn AgentTool>, entry)
        })
        .collect();
    rt.toolset.replace_mcp_server_tools(server, entries, authoritative);
}

/// 비활성 선언의 오류 문구(원본 `disabled` 갈래).
fn disabled_message(display: &str, reason: DisabledReason) -> String {
    match reason {
        DisabledReason::ProjectStdioUnapproved => "Project stdio servers need mcp.enableProjectConfig: true in the user config.".to_string(),
        _ => format!("MCP server \"{display}\" is disabled. Change mcp.json to enable it, then run /mcp connect again."),
    }
}

/// 원본 `controlSessionMcpServer`의 판정과 결과 문구.
async fn session_control(app: &mut App, rt: &mut Runtime, action: &str, name: &str) {
    let declared = gjc_mcp::config::load_declared(&load_options(rt));
    let server = declared.iter().find(|d| d.name == name);
    let Some(manager) = rt.mcp().map(|m| m.manager.clone()) else {
        app.shared.chat.borrow_mut().show_error("MCP controls are not available in this session.");
        return;
    };
    let display = display_name(name);
    let (live, count) = (manager.live_state(name), manager.tool_count(name));
    let (live_str, _) = session_state(live);
    let has_state = live_str != "disconnected" || count > 0;
    let unknown_server = |app: &App| app.shared.chat.borrow_mut().show_error(&format!("Unknown MCP server: {display}. Usage: {SESSION_USAGE}"));
    if server.is_none() && !has_state {
        unknown_server(app);
        return;
    }
    match action {
        "connect" => {
            let Some(server) = server else {
                unknown_server(app);
                return;
            };
            if let Some(disabled) = server.disabled {
                app.shared.chat.borrow_mut().show_error(&disabled_message(&display, disabled));
                return;
            }
            if live_str == "connected" {
                app.shared.chat.borrow_mut().show_warning(&format!("MCP server \"{display}\" is already connected."));
                return;
            }
            if live_str == "connecting" {
                app.shared.chat.borrow_mut().show_warning(&format!("MCP server \"{display}\" is still connecting."));
                return;
            }
            let Some(config) = &server.config else {
                unknown_server(app);
                return;
            };
            match manager.connect_declared(config).await {
                Ok(tools) => {
                    install_server_tools(rt, name, &tools, &|_| true);
                    app.shared.chat.borrow_mut().show_status(&format!("MCP server \"{display}\" connected ({} tools active).", tools.len()));
                }
                Err(()) => {
                    app.shared.chat.borrow_mut().show_error(&format!("MCP server \"{display}\" could not be connected; session tools are unchanged."));
                }
            }
        }
        "disconnect" => {
            if !has_state {
                app.shared.chat.borrow_mut().show_warning(&format!("MCP server \"{display}\" is not connected."));
                return;
            }
            manager.disconnect_control(name).await;
            install_server_tools(rt, name, &[], &|_| false);
            app.shared.chat.borrow_mut().show_status(&format!("MCP server \"{display}\" disconnected; its tools were removed for this session."));
        }
        // "reconnect"
        _ => {
            if live_str == "connecting" {
                app.shared.chat.borrow_mut().show_warning(&format!("MCP server \"{display}\" is still connecting."));
                return;
            }
            if !has_state {
                app.shared.chat.borrow_mut().show_warning(&format!("MCP server \"{display}\" is not connected."));
                return;
            }
            let Some(server) = server else {
                app.shared.chat.borrow_mut().show_warning(&format!("MCP server \"{display}\" is no longer in mcp.json; only /mcp disconnect is available."));
                return;
            };
            if let Some(disabled) = server.disabled {
                app.shared.chat.borrow_mut().show_error(&disabled_message(&display, disabled));
                return;
            }
            let Some(config) = &server.config else {
                app.shared.chat.borrow_mut().show_warning(&format!("MCP server \"{display}\" is no longer in mcp.json; only /mcp disconnect is available."));
                return;
            };
            // 원본은 이전 `selectedMCPToolNames`를 그대로 둔다: 다시 받은 도구 중 앞서 선택했던 것만 활성이다.
            let previous = rt.toolset.mcp_selected();
            match manager.connect_declared(config).await {
                Ok(tools) => {
                    install_server_tools(rt, name, &tools, &|n| previous.iter().any(|p| p.as_str() == n));
                    app.shared.chat.borrow_mut().show_status(&format!("MCP server \"{display}\" reconnected ({} tools).", tools.len()));
                }
                Err(()) => {
                    app.shared.chat.borrow_mut().show_error(&format!("MCP server \"{display}\" could not be reconnected; its previous tools stay listed."));
                }
            }
        }
    }
}

/// 정확한 파일 상태 표의 한 줄(원본 `ExactMcpServerStatus`).
struct ExactRow {
    name: String,
    transport: &'static str,
    state: &'static str,
    tool_count: usize,
}

/// 정확한 파일 상태 표(원본 `ExactMcpStartupState`).
struct ExactSnap {
    startup: &'static str,
    servers: Vec<ExactRow>,
}

/// 원본 `getExactMcpStatusSnapshot`: 파일의 선언과 매니저 장부를 합친다
/// (tools-only는 실패한 서버의 장부를 지우므로 그 자리는 `unavailable`이다).
fn exact_snapshot(rt: &Runtime) -> ExactSnap {
    let manager = rt.mcp().map(|m| m.manager.clone());
    let mut live: HashMap<String, &'static str> = HashMap::new();
    if let Some(manager) = &manager {
        for name in manager.server_names() {
            match manager.live_state(&name) {
                Some(LiveState::Connected) => {
                    live.insert(name, "connected");
                }
                Some(LiveState::Connecting) => {
                    live.insert(name, "connecting");
                }
                // 실패·끊긴 서버는 장부에서 지운 것으로 친다(원본 주석).
                _ => {}
            }
        }
    }
    let declared = rt.mcp_config_path().and_then(gjc_mcp::config::read_exact_declared);
    let names: Vec<String> = match &declared {
        Some(declared) => declared.iter().map(|(name, _)| name.clone()).collect(),
        None => live.keys().cloned().collect(),
    };
    if names.is_empty() {
        return ExactSnap { startup: if declared.is_some() { "no-servers-declared" } else { "not-started" }, servers: Vec::new() };
    }
    let transports: HashMap<&str, &'static str> = declared.as_ref().map(|d| d.iter().map(|(n, t)| (n.as_str(), *t)).collect()).unwrap_or_default();
    let servers: Vec<ExactRow> = names
        .iter()
        .map(|name| {
            let suppressed = manager.as_ref().is_some_and(|m| m.is_suppressed(name));
            let state = if suppressed { "suspended" } else { live.get(name).copied().unwrap_or("unavailable") };
            ExactRow { name: display_name(name), transport: transports.get(name.as_str()).copied().unwrap_or("unknown"), state, tool_count: manager.as_ref().map(|m| m.tool_count(name)).unwrap_or(0) }
        })
        .collect();
    let startup = if live.is_empty() {
        "not-started"
    } else if servers.iter().any(|s| s.state == "connecting") {
        "in-flight"
    } else {
        "settled"
    };
    ExactSnap { startup, servers }
}

/// 원본 `renderExactMcpStatus`: 이름·전송·상태·수를 가장 넓은 것에 맞춰 채운다.
fn render_exact_status(snap: &ExactSnap) -> String {
    if snap.servers.is_empty() {
        return if snap.startup == "no-servers-declared" { "MCP servers: the config declares none.".to_string() } else { "MCP servers: not started yet.".to_string() };
    }
    let name_width = snap.servers.iter().map(|s| s.name.chars().count()).max().unwrap_or(0);
    let transport_width = snap.servers.iter().map(|s| s.transport.len()).max().unwrap_or(0);
    let state_width = snap.servers.iter().map(|s| s.state.len()).max().unwrap_or(0);
    let count_width = snap.servers.iter().map(|s| s.tool_count.to_string().len()).max().unwrap_or(0);
    let mut lines = vec![format!("MCP servers ({}):", snap.startup)];
    for server in &snap.servers {
        let count = server.tool_count;
        let unit = if count == 1 { "tool" } else { "tools" };
        lines.push(format!(
            "  {:<nw$}  {:<tw$}  {:<sw$}  {:>cw$} {unit}",
            server.name,
            server.transport,
            server.state,
            count,
            nw = name_width,
            tw = transport_width,
            sw = state_width,
            cw = count_width
        ));
    }
    lines.join("\n")
}

/// 정확한 파일 면의 `handleTui`(원본 1891~1993).
async fn exact_mcp(app: &mut App, rt: &mut Runtime, args: &str) {
    let argv: Vec<&str> = args.split_whitespace().collect();
    let subcommand = argv.first().copied().unwrap_or("");
    // `list`는 다른 MCP 도구들이 쓰는 이름이라 받는다(원본 주석).
    if !matches!(subcommand, "" | "status" | "list" | "suspend" | "resume" | "reconnect") {
        app.shared.chat.borrow_mut().show_error(&format!("Unknown subcommand: {}. Usage: {EXACT_USAGE}", display_name(subcommand)));
        return;
    }
    if matches!(subcommand, "suspend" | "resume" | "reconnect") {
        let Some(name) = argv.get(1).copied().filter(|_| argv.len() == 2) else {
            app.shared.chat.borrow_mut().show_error(&format!("Server name required. Usage: /mcp {subcommand} <name>"));
            return;
        };
        if !check_mcp_ownership(app, rt, subcommand).await {
            return;
        }
        exact_control(app, rt, subcommand, name).await;
        return;
    }
    if argv.len() > 1 {
        app.shared.chat.borrow_mut().show_error(&format!("Usage: /mcp {}", if subcommand.is_empty() { "status" } else { subcommand }));
        return;
    }
    app.shared.chat.borrow_mut().show_status(&render_exact_status(&exact_snapshot(rt)));
}

/// 원본 `controlExactMcpServer`의 판정과 결과 문구.
async fn exact_control(app: &mut App, rt: &mut Runtime, action: &str, name: &str) {
    let display = display_name(name);
    // `known`: 파일 선언에 있거나(장부 우선) 매니저가 아는 이름이어야 한다.
    let declared = rt.mcp_config_path().and_then(gjc_mcp::config::read_exact_declared);
    let manager = rt.mcp().map(|m| m.manager.clone());
    let known = match &declared {
        Some(declared) => declared.iter().any(|(n, _)| n.as_str() == name),
        None => manager.as_ref().is_some_and(|m| m.server_names().iter().any(|n| n.as_str() == name)),
    };
    if !known {
        app.shared.chat.borrow_mut().show_error(&format!("Unknown MCP server: {display}"));
        return;
    }
    let Some(manager) = manager else {
        let message = if action == "resume" { format!("MCP server \"{display}\" could not be resumed and remains suspended.") } else { format!("MCP server \"{display}\" could not be reconnected.") };
        app.shared.chat.borrow_mut().show_error(&message);
        return;
    };
    match manager.exact_control(action, name).await {
        ExactOutcome::Suspended => {
            install_server_tools(rt, name, &[], &|_| false);
            app.shared.chat.borrow_mut().show_status(&format!("MCP server \"{display}\" suspended for this session."));
        }
        ExactOutcome::Resumed(tools) => {
            install_server_tools(rt, name, &tools, &|_| true);
            app.shared.chat.borrow_mut().show_status(&format!("MCP server \"{display}\" resumed ({} tools).", tools.len()));
        }
        ExactOutcome::Reconnected(tools) => {
            install_server_tools(rt, name, &tools, &|_| true);
            app.shared.chat.borrow_mut().show_status(&format!("MCP server \"{display}\" reconnected ({} tools).", tools.len()));
        }
        ExactOutcome::AlreadySuspended => app.shared.chat.borrow_mut().show_warning(&format!("MCP server \"{display}\" is already suspended.")),
        ExactOutcome::NotSuspended(_) => app.shared.chat.borrow_mut().show_warning(&format!("MCP server \"{display}\" is not suspended.")),
        ExactOutcome::UnknownServer => app.shared.chat.borrow_mut().show_error(&format!("Unknown MCP server: {display}")),
        ExactOutcome::Unavailable => {
            let message = if action == "resume" { format!("MCP server \"{display}\" could not be resumed and remains suspended.") } else { format!("MCP server \"{display}\" could not be reconnected.") };
            app.shared.chat.borrow_mut().show_error(&message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 세션 상태 표 한 줄을 만든다.
    fn row(name: &str, scope: &'static str, state: &'static str, autoload: bool, tool_count: usize, declared: bool) -> SessionRow {
        SessionRow { name: name.to_string(), scope, state, autoload, tool_count, declared }
    }

    #[test]
    fn 세션_상태_없음() {
        let text = render_session_status(true, &[]);
        assert_eq!(text, "MCP servers (this session):\nMCP servers: none declared in global or project mcp.json.");
    }

    #[test]
    fn 세션_상태_사용불가() {
        let text = render_session_status(false, &[]);
        assert_eq!(text, "MCP servers (this session):\nMCP controls are not available in this session.\nMCP servers: none declared in global or project mcp.json.");
    }

    #[test]
    fn 세션_상태_줄_모양() {
        let servers = vec![
            row("a", "global", "connected", true, 2, true),
            row("b", "project", "disconnected", false, 0, true),
            row("c", "global", "failed", true, 3, false),
        ];
        let text = render_session_status(true, &servers);
        assert_eq!(
            text,
            "MCP servers (this session):\n  a · global · connected · autoload on · 2 tools\n  b · project · disconnected · autoload off · 0 tools\n  c · global · failed · autoload on · 3 tools · not in mcp.json"
        );
    }

    #[test]
    fn 정확한_상태_없음() {
        assert_eq!(render_exact_status(&ExactSnap { startup: "no-servers-declared", servers: vec![] }), "MCP servers: the config declares none.");
        assert_eq!(render_exact_status(&ExactSnap { startup: "not-started", servers: vec![] }), "MCP servers: not started yet.");
    }

    #[test]
    fn 정확한_상태_채움과_단수() {
        let snap = ExactSnap {
            startup: "settled",
            servers: vec![
                ExactRow { name: "long-name".to_string(), transport: "stdio", state: "connected", tool_count: 12 },
                ExactRow { name: "b".to_string(), transport: "http", state: "suspended", tool_count: 1 },
            ],
        };
        let text = render_exact_status(&snap);
        assert_eq!(text, "MCP servers (settled):\n  long-name  stdio  connected  12 tools\n  b          http   suspended   1 tool");
    }

    #[test]
    fn 표시_이름은_씻고_비면_태그() {
        assert_eq!(display_name("a\nb"), "a b");
        assert_eq!(display_name(""), "<unnamed>");
    }

    #[test]
    fn refusal_message_surfaces_operator_sentence_for_held_mcp_control() {
        let held = gjc_session::ownership::SessionHeldError::new("sess-1", None);
        let expected = held.operator_message.clone();
        let refusal = gjc_session::claim_set::ClaimRefusalError::Held(held);
        assert_eq!(ownership_ui::refusal_message(&refusal), expected);
    }
}

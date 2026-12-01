//! `gjc mcp [add|list|remove] [이름] [명령_또는_URL] [인자...] [플래그]`. 원본 `commands/mcp.ts`·`cli/mcp-cli.ts`.
//!
//! 사용자가 준 서버 정의만 GJC 자신의 MCP 설정(사용자 `<agent>/mcp.json`, `--project`는 `./.gjc/mcp.json`)에 쓰고 읽는다.
//! 서버에 연결하지 않는다(원본도 연결하지 않는다). 설정 읽기·쓰기는 `mcp_store.rs`(원본 `config-writer.ts`), 출력의 비밀값 가림은 여기(원본 `redactMCPServerConfig`).
//! 원본과 다른 점: 처리 안 된 예외(잘못된 서버 이름·깨진 JSON 등)의 스택과 `gjc-crash.log` 기록은 Bun 런타임 동작이라 첫 줄만 같게 낸다.
//! 깨진 JSON의 오류 문구는 JavaScriptCore 것을 실측해 흉내 낸 것이다(`mcp_store.rs`의 `Jsc`): 실측하지 않은 드문 경우(이스케이프 오류 등)는 다를 수 있다.

use super::mcp_store::{
    AutoloadStatus, DEFAULT_MCP_STARTUP_WAIT_MS, MAX_MCP_STARTUP_WAIT_MS, MCP_STARTUP_WAIT_GRACE_MS, Upsert, compute_autoload_status, get_server, read_disabled, read_servers,
    redact_endpoint, remove_server, upsert_server,
};
use super::{ArgDef, CliParseError, CommandDef, FlagDef, FlagVal, Io, parse};
use gjc_session::Paths;
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::sync::OnceLock;

const REDACTED: &str = "<redacted>";
const ACTIONS: &[&str] = &["add", "list", "remove"];

pub fn def() -> CommandDef {
    let mut d = CommandDef::new("mcp", "Register MCP servers that ordinary standalone sessions load at startup");
    d.delegate_help = true;
    d.examples = vec![
        "gjc mcp add context7 npx -y @upstash/context7-mcp",
        "gjc mcp add docs --type http --url https://example.test/mcp --header Authorization=Bearer_TOKEN",
        "gjc mcp list --json",
        "gjc mcp remove context7",
    ];
    d.args = vec![
        ArgDef::new("action", "MCP action").options(ACTIONS),
        ArgDef::new("name", "Server name"),
        ArgDef::new("commandArgs", "Command/URL and trailing args for add").multiple(),
    ];
    d.flags = vec![
        FlagDef::boolean("project", "Write/read project scope (./.gjc/mcp.json) instead of user scope"),
        FlagDef::boolean("force", "Overwrite an existing server during add").default("false"),
        FlagDef::boolean("json", "Emit machine-readable JSON with sensitive values redacted").char('j').default("false"),
        FlagDef::string("type", "Server transport type").options(&["stdio", "http", "sse"]),
        FlagDef::string("command", "Stdio server command for add"),
        FlagDef::string("url", "HTTP/SSE server URL for add"),
        FlagDef::string("arg", "Argument passed to a stdio server (repeatable)").multiple(),
        FlagDef::string("env", "Environment variable for stdio server as KEY=VALUE (repeatable)").multiple(),
        FlagDef::string("header", "HTTP/SSE header as KEY=VALUE (repeatable; redacted in output)").multiple(),
        FlagDef::string("cwd", "Working directory for stdio server"),
        FlagDef::integer("timeout", "Connection timeout in milliseconds"),
        FlagDef::string("sharing", "MCP connection sharing mode").options(&["per-session", "shared"]).default("per-session"),
    ];
    d
}

/// 원본 `#printHelp`(고정 문자열, 실행 파일 이름이 문자 그대로 `gjc`).
const HELP: &str = "Register MCP servers that ordinary standalone sessions load at startup

USAGE
  $ gjc mcp [add|list|remove] [NAME] [COMMAND_OR_URL] [ARGS...] [FLAGS]

COMMANDS
  add     Register an explicit user-provided MCP server definition
  list    List registered servers with source, status, and env/header/auth values redacted
  remove  Remove a registered server and print the removed definition redacted

FLAGS
      --project          Use project scope (./.gjc/mcp.json) instead of user scope
      --force            Overwrite an existing server during add
  -j, --json             Emit machine-readable JSON with sensitive values redacted
      --type=<value>     stdio | http | sse (default: stdio, or http when --url is set)
      --command=<value>  Stdio server command for add
      --url=<value>      HTTP/SSE server URL for add
      --arg=<value>      Stdio server argument (repeatable)
      --env=<value>      Stdio env var as KEY=VALUE (repeatable; redacted in output)
      --header=<value>   HTTP/SSE header as KEY=VALUE (repeatable; redacted in output)
      --cwd=<value>      Working directory for stdio server
      --timeout=<int>    Connection timeout in milliseconds
      --sharing=<value>  per-session | shared (default: per-session)

EXAMPLES
  $ gjc mcp add context7 npx -y @upstash/context7-mcp
  $ gjc mcp add docs --type http --url https://example.test/mcp --header Authorization=Bearer_TOKEN
  $ gjc mcp list --json
  $ gjc mcp remove context7

RUNTIME
  Registrations are consumed by ordinary standalone gjc sessions at startup
  (conventional autoload) unless disabled (enabled: false or the disabledServers
  list), marked autoload: false, or the session opts out with --no-mcp. This
  command stores only the definition supplied on this invocation; it does not
  import or inherit Claude Code, Codex, OpenCode, or other live MCP configs.
  Public output redacts env, header, auth, and OAuth credential values.
";

/// 원본 `SENSITIVE_KEY_PATTERN`(`mcp-cli.ts`).
fn sensitive(text: &str) -> bool {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new("(?i)(?:token|secret|key|credential|password|passwd|pwd|authorization|auth|bearer|cookie|session)").unwrap()).is_match(text)
}

/// 원본 `MCPArgsError`: stderr에 메시지, 종료 2. 그 밖의 오류는 처리 안 된 예외.
enum Failure {
    Args(String),
    Uncaught(String),
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Failure::Uncaught(message)
    }
}

struct Scoped {
    scope: &'static str,
    path: PathBuf,
}

fn strs(parsed: &super::Parsed, name: &str) -> Vec<String> {
    match parsed.flags.get(name) {
        Some(FlagVal::Strs(v)) => v.clone(),
        Some(FlagVal::Str(s)) => vec![s.clone()],
        _ => Vec::new(),
    }
}

/// 원본 `parsePairs`.
fn parse_pairs(values: &[String], label: &str) -> Result<Option<Map<String, Value>>, Failure> {
    if values.is_empty() {
        return Ok(None);
    }
    let mut parsed = Map::new();
    for value in values {
        let Some(index) = value.find('=').filter(|i| *i > 0) else {
            return Err(Failure::Args(format!("Invalid {label}. Use KEY=VALUE.")));
        };
        let key = js_trim(&value[..index]);
        if key.is_empty() {
            return Err(Failure::Args(format!("Invalid {label}. Key cannot be empty.")));
        }
        parsed.insert(key.to_string(), Value::String(value[index + 1..].to_string()));
    }
    Ok(Some(super::mcp_store::js_order(parsed)))
}

fn js_trim(s: &str) -> &str {
    super::quick_lane::js_trim(s)
}

/// 원본 `buildServerConfig`. 키 순서: `timeout?`, `sharing`, `type`, 전송별 필드.
fn build_server_config(parsed: &super::Parsed) -> Result<Value, Failure> {
    let flag_type = parsed.flag_str("type");
    let url_flag = parsed.flag_str("url").filter(|u| !u.is_empty());
    let kind = flag_type.unwrap_or(if url_flag.is_some() { "http" } else { "stdio" });
    let command_args: Vec<String> = parsed.arg_all("commandArgs").cloned().unwrap_or_default();
    let mut config = Map::new();
    if let Some(timeout) = parsed.flag_int("timeout") {
        config.insert("timeout".to_string(), json!(timeout));
    }
    config.insert("sharing".to_string(), json!(parsed.flag_str("sharing").unwrap_or("per-session")));
    if kind == "stdio" {
        let command = match parsed.flag_str("command") {
            Some(c) => c.to_string(),
            None => command_args.first().cloned().unwrap_or_default(),
        };
        if command.is_empty() {
            return Err(Failure::Args("`gjc mcp add` requires --command <cmd> or a positional command for stdio servers.".to_string()));
        }
        config.insert("type".to_string(), json!("stdio"));
        config.insert("command".to_string(), json!(command));
        let mut server_args: Vec<String> = if parsed.flag_str("command").is_some() { Vec::new() } else { command_args.iter().skip(1).cloned().collect() };
        server_args.extend(strs(parsed, "arg"));
        if !server_args.is_empty() {
            config.insert("args".to_string(), json!(server_args));
        }
        if let Some(env) = parse_pairs(&strs(parsed, "env"), "env")? {
            config.insert("env".to_string(), Value::Object(env));
        }
        if let Some(cwd) = parsed.flag_str("cwd").filter(|c| !c.is_empty()) {
            config.insert("cwd".to_string(), json!(cwd));
        }
        return Ok(Value::Object(config));
    }
    let url = match parsed.flag_str("url") {
        Some(u) if !u.is_empty() => u.to_string(),
        _ => command_args.first().cloned().unwrap_or_default(),
    };
    if url.is_empty() {
        return Err(Failure::Args(format!("`gjc mcp add --type {kind}` requires --url <url> or a positional URL.")));
    }
    let headers = parse_pairs(&strs(parsed, "header"), "header")?;
    config.insert("type".to_string(), json!(kind));
    config.insert("url".to_string(), json!(url));
    if let Some(h) = headers {
        config.insert("headers".to_string(), Value::Object(h));
    }
    Ok(Value::Object(config))
}

/// 원본 `redactRecord(record, true)`: 모든 값을 가린다.
fn redact_record_all(value: &Value) -> Option<Value> {
    match value {
        Value::Object(m) => Some(Value::Object(m.iter().map(|(k, _)| (k.clone(), json!(REDACTED))).collect())),
        _ => None,
    }
}

/// 원본 `redactArgs`.
fn redact_args(args: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    let mut redact_next = false;
    for arg in args {
        let text = match arg {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        if redact_next {
            out.push(json!(REDACTED));
            redact_next = false;
            continue;
        }
        if let Some(eq) = text.find('=').filter(|i| *i > 0) {
            let key = &text[..eq];
            out.push(if sensitive(key) { json!(format!("{key}={REDACTED}")) } else { arg.clone() });
            continue;
        }
        if text.starts_with('-') && sensitive(&text) {
            out.push(arg.clone());
            redact_next = true;
            continue;
        }
        out.push(if sensitive(&text) { json!(REDACTED) } else { arg.clone() });
    }
    out
}

fn truthy(v: Option<&Value>) -> bool {
    !matches!(v, None | Some(Value::Null) | Some(Value::Bool(false))) && v != Some(&json!("")) && v != Some(&json!(0))
}

/// 원본 `redactMCPServerConfig`: 키 위치는 그대로 두고 값만 바꾼다. 값이 `undefined`가 되는 필드는 JSON에서 빠진다.
pub fn redact_server_config(config: &Value) -> Value {
    let Value::Object(source) = config else { return config.clone() };
    let mut out = source.clone();
    if let Some(env) = source.get("env").and_then(redact_record_all) {
        out.insert("env".to_string(), env);
    }
    if let Some(headers) = source.get("headers").and_then(redact_record_all) {
        out.insert("headers".to_string(), headers);
    }
    if let Some(url) = source.get("url") {
        let redacted = redact_endpoint(url);
        if truthy(Some(&redacted)) {
            out.insert("url".to_string(), redacted);
        }
    }
    if let Some(Value::Array(args)) = source.get("args") {
        out.insert("args".to_string(), Value::Array(redact_args(args)));
    }
    if truthy(source.get("auth")) {
        let auth = &source["auth"];
        let mut a = Map::new();
        if let Some(t) = auth.get("type") {
            a.insert("type".to_string(), t.clone());
        }
        if truthy(auth.get("credentialId")) {
            a.insert("credentialId".to_string(), json!(REDACTED));
        }
        if let Some(t) = auth.get("tokenUrl") {
            a.insert("tokenUrl".to_string(), redact_endpoint(t));
        }
        for k in ["clientId", "clientSecret"] {
            if truthy(auth.get(k)) {
                a.insert(k.to_string(), json!(REDACTED));
            }
        }
        out.insert("auth".to_string(), Value::Object(a));
    }
    if truthy(source.get("oauth")) {
        let oauth = &source["oauth"];
        let mut o = Map::new();
        for k in ["clientId", "clientSecret"] {
            if truthy(oauth.get(k)) {
                o.insert(k.to_string(), json!(REDACTED));
            }
        }
        if let Some(r) = oauth.get("redirectUri") {
            o.insert("redirectUri".to_string(), redact_endpoint(r));
        }
        for k in ["callbackPort", "callbackPath"] {
            if let Some(v) = oauth.get(k) {
                o.insert(k.to_string(), v.clone());
            }
        }
        out.insert("oauth".to_string(), Value::Object(o));
    }
    Value::Object(out)
}

/// 원본 `autoloadStatusNote`.
fn status_note(status: AutoloadStatus) -> &'static str {
    match status {
        AutoloadStatus::Autoload => "Loaded by ordinary standalone gjc sessions at startup.",
        AutoloadStatus::AutoloadOff => {
            "Configured but not auto-loaded at startup (autoload: false). To load it at startup, set autoload to true or remove the key in this config file, then start a new session; --mcp-config does not override the flag. It must also stay enabled and out of disabledServers."
        }
        AutoloadStatus::Disabled => "Disabled; not loaded by sessions. Re-enable to autoload.",
    }
}

/// 원본 `startupDiagnostic`.
fn startup_diagnostic(config: &Value, status: AutoloadStatus) -> Option<String> {
    if status != AutoloadStatus::Autoload {
        return None;
    }
    if config.get("timeout").and_then(Value::as_f64).is_some_and(|t| t.is_finite() && t > 0.0) {
        return None;
    }
    Some(format!(
        "No per-server timeout is declared. Ordinary standalone sessions wait {DEFAULT_MCP_STARTUP_WAIT_MS}ms when no registration declares a positive timeout; otherwise the batch wait uses the largest declared timeout plus {MCP_STARTUP_WAIT_GRACE_MS}ms grace, capped at {MAX_MCP_STARTUP_WAIT_MS}ms. Unfinished connections are disconnected; add --timeout <ms> when registering slower servers."
    ))
}

fn js_text(v: Option<&Value>) -> String {
    match v {
        None => "undefined".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// 원본 `renderServerLine`.
fn render_server_line(name: &str, config: &Value) -> String {
    let kind = config.get("type").and_then(Value::as_str);
    if kind == Some("http") || kind == Some("sse") {
        return format!("{name}\t{}\t{}", kind.unwrap_or_default(), js_text(config.get("url")));
    }
    let args = match config.get("args") {
        Some(Value::Array(a)) if !a.is_empty() => format!(" {}", a.iter().map(|v| js_text(Some(v))).collect::<Vec<_>>().join(" ")),
        _ => String::new(),
    };
    format!("{name}\tstdio\t{}{args}", js_text(config.get("command")))
}

/// 원본 `renderDetails`.
fn render_details(name: &str, config: &Value) -> String {
    format!("{}\n{}", render_server_line(name, config), serde_json::to_string_pretty(config).unwrap_or_default())
}

fn write_json(io: &mut Io, value: &Value) {
    io.println(&serde_json::to_string_pretty(value).unwrap_or_default());
}

fn run_add(parsed: &super::Parsed, scoped: &Scoped, io: &mut Io) -> Result<(), Failure> {
    let Some(name) = parsed.arg("name").filter(|n| !n.is_empty()) else {
        return Err(Failure::Args("`gjc mcp add` requires a server name.".to_string()));
    };
    let config = build_server_config(parsed)?;
    let force = parsed.flag_bool("force") == Some(true);
    let result = upsert_server(&scoped.path, name, config.clone(), force)?;
    let stored = super::mcp_store::read_config(&scoped.path)?;
    let disclosed = if result == Upsert::Skipped {
        stored.get("mcpServers").and_then(|m| m.get(name)).filter(|v| truthy(Some(v))).cloned().unwrap_or(config)
    } else {
        config
    };
    let redacted = redact_server_config(&disclosed);
    let disabled = match stored.get("disabledServers") {
        Some(Value::Array(a)) => a.iter().map(|v| js_text(Some(v))).collect(),
        _ => read_disabled(&scoped.path)?,
    };
    let status = compute_autoload_status(name, &disclosed, &disabled);
    let diagnostic = startup_diagnostic(&disclosed, status);
    if parsed.flag_bool("json") == Some(true) {
        let mut doc = Map::new();
        doc.insert("action".into(), json!("add"));
        doc.insert("status".into(), json!(result.as_str()));
        doc.insert("name".into(), json!(name));
        doc.insert("scope".into(), json!(scoped.scope));
        doc.insert("path".into(), json!(scoped.path.display().to_string()));
        doc.insert("config".into(), redacted);
        doc.insert("runtimeStatus".into(), json!(status.as_str()));
        doc.insert("runtimeNote".into(), json!(status_note(status)));
        if let Some(d) = &diagnostic {
            doc.insert("startupDiagnostic".into(), json!(d));
        }
        write_json(io, &Value::Object(doc));
        return Ok(());
    }
    if result == Upsert::Skipped {
        io.print(&format!("MCP server \"{name}\" already exists in {} config. Pass --force to overwrite. Runtime: {}\n", scoped.scope, status_note(status)));
    } else {
        io.print(&format!("MCP server \"{name}\" {} in {} config: {}\nRuntime: {}\n", result.as_str(), scoped.scope, scoped.path.display(), status_note(status)));
    }
    if let Some(d) = diagnostic {
        io.print(&format!("Startup: {d}\n"));
    }
    Ok(())
}

fn run_list(parsed: &super::Parsed, scoped: &Scoped, io: &mut Io) -> Result<(), Failure> {
    let servers = read_servers(&scoped.path)?;
    let disabled = read_disabled(&scoped.path)?;
    let mut names: Vec<&String> = servers.keys().collect();
    names.sort_by(|a, b| gjc_session::locale_compare(a, b));
    let mut entries: Vec<(String, Value, AutoloadStatus, Option<String>)> = Vec::new();
    for name in names {
        let config = &servers[name];
        let status = compute_autoload_status(name, config, &disabled);
        entries.push((name.clone(), redact_server_config(config), status, startup_diagnostic(config, status)));
    }
    if parsed.flag_bool("json") == Some(true) {
        let list: Vec<Value> = entries
            .iter()
            .map(|(name, config, status, diagnostic)| {
                let mut e = Map::new();
                e.insert("name".into(), json!(name));
                e.insert("scope".into(), json!(scoped.scope));
                e.insert("path".into(), json!(scoped.path.display().to_string()));
                e.insert("runtimeStatus".into(), json!(status.as_str()));
                e.insert("runtimeNote".into(), json!(status_note(*status)));
                if let Some(d) = diagnostic {
                    e.insert("startupDiagnostic".into(), json!(d));
                }
                e.insert("config".into(), config.clone());
                Value::Object(e)
            })
            .collect();
        write_json(io, &json!({"action": "list", "scope": scoped.scope, "path": scoped.path.display().to_string(), "servers": list}));
        return Ok(());
    }
    if entries.is_empty() {
        io.print(&format!("No MCP servers registered in {} config: {}\n", scoped.scope, scoped.path.display()));
        return Ok(());
    }
    io.print(&format!("MCP servers in {} config: {}\n", scoped.scope, scoped.path.display()));
    for (name, config, status, diagnostic) in &entries {
        io.println(&render_details(name, config));
        io.print(&format!("Runtime: {}\n", status_note(*status)));
        if let Some(d) = diagnostic {
            io.print(&format!("Startup: {d}\n"));
        }
    }
    Ok(())
}

fn run_remove(parsed: &super::Parsed, scoped: &Scoped, io: &mut Io) -> Result<(), Failure> {
    let Some(name) = parsed.arg("name").filter(|n| !n.is_empty()) else {
        return Err(Failure::Args("`gjc mcp remove` requires a server name.".to_string()));
    };
    let Some(existing) = get_server(&scoped.path, name)? else {
        return Err(Failure::Args(format!("MCP server \"{name}\" not found in {} config.", scoped.scope)));
    };
    remove_server(&scoped.path, name)?;
    let redacted = redact_server_config(&existing);
    if parsed.flag_bool("json") == Some(true) {
        write_json(
            io,
            &json!({"action": "remove", "status": "removed", "name": name, "scope": scoped.scope, "path": scoped.path.display().to_string(), "removed": {"name": name, "config": redacted}}),
        );
        return Ok(());
    }
    io.print(&format!("Removed MCP server \"{name}\" from {} config: {}\n", scoped.scope, scoped.path.display()));
    io.println(&render_details(name, &redacted));
    Ok(())
}

pub fn run(def: &CommandDef, argv: &[String], io: &mut Io) -> Result<(), CliParseError> {
    // `static delegateHelp = true`: `--help`/`-h`는 `--` 뒤여도(`this.argv.includes`) 직접 도움말을 낸다.
    if argv.iter().any(|a| a == "--help" || a == "-h") {
        io.print(HELP);
        return Ok(());
    }
    let parsed = parse(def, argv)?;
    let action = parsed.arg("action").unwrap_or("list");
    let project = parsed.flag_bool("project") == Some(true);
    let cwd = std::env::current_dir().unwrap_or_default();
    let scoped = if project {
        Scoped { scope: "project", path: Paths::project_agent_dir(&cwd).join("mcp.json") }
    } else {
        match Paths::from_env() {
            Ok(p) => Scoped { scope: "user", path: p.agent_dir().join("mcp.json") },
            Err(e) => {
                io.eprintln(&format!("\n[Uncaught Exception] Error: {e}"));
                io.code = 1;
                return Ok(());
            }
        }
    };
    let outcome = match action {
        "add" => run_add(&parsed, &scoped, io),
        "remove" => run_remove(&parsed, &scoped, io),
        _ => run_list(&parsed, &scoped, io),
    };
    match outcome {
        Ok(()) => {}
        Err(Failure::Args(message)) => {
            io.eprintln(&message);
            io.code = 2;
        }
        Err(Failure::Uncaught(message)) => {
            io.eprintln(&format!("\n[Uncaught Exception] {}", if message.contains(": ") && message.split(": ").next().is_some_and(|k| k.ends_with("Error")) { message } else { format!("Error: {message}") }));
            io.code = 1;
        }
    }
    Ok(())
}

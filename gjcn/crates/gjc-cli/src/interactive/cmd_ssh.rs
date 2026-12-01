//! `/ssh`: SSH 호스트 설정 관리(원본 `modes/controllers/ssh-command-controller.ts`, 파일 쓰기는 `ssh/config-writer.ts`,
//! 인자 풀이·메시지 블록은 `command-controller-shared.ts`).
//!
//! 사용자 파일은 `<agentDir>/ssh.json`, 프로젝트 파일은 `<cwd>/.gjc/ssh.json`이다. 고친 뒤 `ssh` 도구를 다시 만든다(`refreshSshTool`).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gjc_tui::autocomplete::sanitize_display_line;
use gjc_tui::components::{Spacer, Text};
use gjc_ui::components::dynamic_border::DynamicBorder;
use gjc_ui::theme_keys::ThemeColor;
use gjc_ui::theme_state::theme;
use serde_json::{Map, Value, json};

use super::driver::App;
use crate::file_commands::parse_command_args;
use crate::runtime::Runtime;

const ADD_USAGE: &str = "Usage: /ssh add <name> --host <host> [--user <user>] [--port <port>] [--key <keyPath>] [--desc <description>] [--compat] [--scope project|user]";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Project,
    User,
}

impl Scope {
    fn label(self) -> &'static str {
        match self {
            Scope::Project => "project",
            Scope::User => "user",
        }
    }
}

/// 원본 `readScopeFlag`.
fn read_scope_flag(value: Option<&String>) -> Result<Scope, String> {
    match value.map(String::as_str) {
        Some("project") => Ok(Scope::Project),
        Some("user") => Ok(Scope::User),
        _ => Err("Invalid --scope value. Use project or user.".into()),
    }
}

/// 원본 `parseRemoveArgs`.
fn parse_remove_args(rest: &str) -> Result<(Option<String>, Scope), String> {
    let tokens = parse_command_args(rest);
    let mut name = None;
    let mut scope = Scope::Project;
    let mut i = 0;
    if tokens.first().is_some_and(|t| !t.starts_with('-')) {
        name = Some(tokens[0].clone());
        i = 1;
    }
    while i < tokens.len() {
        if tokens[i] == "--scope" {
            scope = read_scope_flag(tokens.get(i + 1))?;
            i += 2;
            continue;
        }
        return Err(format!("Unknown option: {}", tokens[i]));
    }
    Ok((name, scope))
}

/// 원본 `getSSHConfigPath`.
fn config_path(rt: &Runtime, scope: Scope) -> PathBuf {
    match scope {
        Scope::User => rt.paths().agent_dir().join("ssh.json"),
        Scope::Project => rt.cwd().join(".gjc").join("ssh.json"),
    }
}

/// 원본 `readSSHConfigFile`: 없으면 빈 설정, JSON이 깨졌으면 오류.
fn read_config(path: &Path) -> Result<Value, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| format!("Failed to parse SSH config file {}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({"hosts": {}})),
        Err(e) => Err(e.to_string()),
    }
}

fn hosts_of(config: &Value) -> Map<String, Value> {
    config.get("hosts").and_then(Value::as_object).cloned().unwrap_or_default()
}

/// 원본 `writeSSHConfigFile`: 폴더를 0700으로 만들고 임시 파일(0600)에 쓴 뒤 이름을 바꾼다. JSON은 두 칸 들여쓰기.
fn write_config(path: &Path, config: &Value) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| e.to_string())?;
    }
    let tmp = PathBuf::from(format!("{}.tmp", path.display()));
    let text = serde_json::to_string_pretty(config).map_err(|e| e.to_string())?;
    {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp).map_err(|e| e.to_string())?;
        file.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    }
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// 원본 `validateHostName`.
fn validate_host_name(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        return Some("Host name cannot be empty");
    }
    if name.chars().count() > 100 {
        return Some("Host name is too long (max 100 characters)");
    }
    if !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')) {
        return Some("Host name can only contain letters, numbers, dash, underscore, and dot");
    }
    None
}

/// 원본 `addSSHHost`.
fn add_host(path: &Path, name: &str, host: Value) -> Result<(), String> {
    if let Some(e) = validate_host_name(name) {
        return Err(e.into());
    }
    let mut config = read_config(path)?;
    let mut hosts = hosts_of(&config);
    if hosts.contains_key(name) {
        return Err(format!("Host \"{name}\" already exists in {}", path.display()));
    }
    hosts.insert(name.to_string(), host);
    set_hosts(&mut config, hosts);
    write_config(path, &config)
}

/// 원본 `{...existing, hosts}`: 다른 키는 그대로 두고 `hosts`만 바꾼다(설정이 객체가 아니면 `hosts`만 남는다).
fn set_hosts(config: &mut Value, hosts: Map<String, Value>) {
    match config.as_object_mut() {
        Some(obj) => {
            obj.insert("hosts".into(), Value::Object(hosts));
        }
        None => *config = json!({"hosts": hosts}),
    }
}

/// 원본 `showCommandMessage`: 빈 줄·테두리·글(가로 1·세로 1 여백)·테두리.
fn show_message(app: &App, text: &str) {
    let mut chat = app.shared.chat.borrow_mut();
    chat.add(Rc::new(RefCell::new(Spacer::new(1))));
    chat.add(Rc::new(RefCell::new(DynamicBorder::new(None))));
    chat.add(Rc::new(RefCell::new(Text::new(text.to_string(), 1, 1, None))));
    chat.add(Rc::new(RefCell::new(DynamicBorder::new(None))));
}

fn show_error(app: &App, message: &str) {
    app.shared.chat.borrow_mut().show_error(message);
}

/// 원본 `SSHCommandController.handle`.
pub fn ssh(app: &mut App, rt: &mut Runtime, text: &str) {
    let sub = text.split_whitespace().nth(1).map(str::to_lowercase);
    match sub.as_deref() {
        None | Some("help") => show_help(app),
        Some("add") => handle_add(app, rt, text),
        Some("list") => handle_list(app, rt),
        Some("remove" | "rm") => handle_remove(app, rt, text),
        Some(other) => show_error(app, &format!("Unknown subcommand: {other}. Type /ssh help for usage.")),
    }
}

fn show_help(app: &App) {
    let t = theme();
    let text = [
        String::new(),
        t.bold("SSH Host Management"),
        String::new(),
        "Manage SSH host configurations for remote command execution.".into(),
        String::new(),
        t.fg(ThemeColor::Accent, "Commands:"),
        "  /ssh add <name> --host <host> [--user <user>] [--port <port>] [--key <keyPath>] [--desc <description>] [--compat] [--scope project|user]".into(),
        "  /ssh list             List all configured SSH hosts".into(),
        "  /ssh remove <name> [--scope project|user]    Remove an SSH host (default: project)".into(),
        "  /ssh help             Show this help message".into(),
        String::new(),
    ]
    .join("\n");
    show_message(app, &text);
}

/// 원본 `/^\/ssh\s+<단어>\b\s*(.*)$/i`의 나머지 부분.
fn rest_after(text: &str, words: &[&str]) -> String {
    let Some(body) = text.strip_prefix("/ssh") else { return String::new() };
    let trimmed = body.trim_start();
    if trimmed.len() == body.len() {
        return String::new();
    }
    for w in words {
        if trimmed.len() >= w.len() && trimmed[..w.len()].eq_ignore_ascii_case(w) {
            let after = &trimmed[w.len()..];
            if after.chars().next().is_none_or(|c| !(c.is_alphanumeric() || c == '_')) {
                return after.trim().to_string();
            }
        }
    }
    String::new()
}

fn handle_add(app: &mut App, rt: &mut Runtime, text: &str) {
    let rest = rest_after(text, &["add"]);
    let tokens = parse_command_args(&rest);
    if rest.is_empty() || tokens.is_empty() {
        return show_error(app, ADD_USAGE);
    }
    let mut name: Option<String> = None;
    let mut scope = Scope::Project;
    let (mut host, mut user, mut port, mut key, mut desc, mut compat) = (None::<String>, None::<String>, None::<u32>, None::<String>, None::<String>, false);
    let mut i = 0;
    if !tokens[0].starts_with('-') {
        name = Some(tokens[0].clone());
        i = 1;
    }
    while i < tokens.len() {
        let flag = tokens[i].as_str();
        let value = tokens.get(i + 1).filter(|v| !v.is_empty()).cloned();
        let slot = match flag {
            "--host" => Some(&mut host),
            "--user" => Some(&mut user),
            "--key" => Some(&mut key),
            "--desc" => Some(&mut desc),
            _ => None,
        };
        if let Some(slot) = slot {
            let Some(v) = value else { return show_error(app, &format!("Missing value for {flag}.")) };
            *slot = Some(v);
            i += 2;
            continue;
        }
        match flag {
            "--port" => {
                let Some(v) = value else { return show_error(app, "Missing value for --port.") };
                // 원본: `^\d+$`만 받고 1~65535여야 한다.
                let parsed = if v.bytes().all(|b| b.is_ascii_digit()) { v.parse::<u64>().ok() } else { None };
                match parsed.filter(|p| (1..=65535).contains(p)) {
                    Some(p) => port = Some(p as u32),
                    None => return show_error(app, "Invalid --port value. Must be an integer between 1 and 65535."),
                }
                i += 2;
            }
            "--compat" => {
                compat = true;
                i += 1;
            }
            "--scope" => {
                match read_scope_flag(tokens.get(i + 1)) {
                    Ok(s) => scope = s,
                    Err(e) => return show_error(app, &e),
                }
                i += 2;
            }
            _ => return show_error(app, &format!("Unknown option: {flag}")),
        }
    }
    let Some(name) = name else { return show_error(app, "Host name required. Usage: /ssh add <name> --host <host> ...") };
    let Some(host) = host else { return show_error(app, "--host is required. Usage: /ssh add <name> --host <host> ...") };
    let path = config_path(rt, scope);
    let mut entry = Map::new();
    entry.insert("host".into(), json!(host));
    if let Some(u) = &user {
        entry.insert("username".into(), json!(u));
    }
    if let Some(p) = port {
        entry.insert("port".into(), json!(p));
    }
    if let Some(k) = &key {
        entry.insert("keyPath".into(), json!(k));
    }
    if let Some(d) = &desc {
        entry.insert("description".into(), json!(d));
    }
    if compat {
        entry.insert("compat".into(), json!(true));
    }
    let had_hosts = has_hosts(rt);
    if let Err(e) = add_host(&path, &name, Value::Object(entry)) {
        let t = theme();
        let tip = if e.contains("already exists") { format!("\n\nTip: Use {} first, or choose a different name.", t.fg(ThemeColor::Accent, "/ssh remove")) } else { String::new() };
        return show_error(app, &format!("Failed to add host: {e}{tip}"));
    }
    rt.refresh_ssh_tool(had_hosts, true);
    let t = theme();
    let mut lines = vec![String::new(), t.fg(ThemeColor::Success, &format!("✓ Added SSH host \"{name}\" to {} config", scope.label())), String::new(), format!("  Host: {host}")];
    if let Some(u) = user {
        lines.push(format!("  User: {u}"));
    }
    if let Some(p) = port {
        lines.push(format!("  Port: {p}"));
    }
    if let Some(k) = key {
        lines.push(format!("  Key:  {k}"));
    }
    if let Some(d) = desc {
        lines.push(format!("  Desc: {d}"));
    }
    if compat {
        lines.push("  Compat: true".into());
    }
    lines.push(String::new());
    lines.push(t.fg(ThemeColor::Muted, &format!("Run {} to see all configured hosts.", t.fg(ThemeColor::Accent, "/ssh list"))));
    lines.push(String::new());
    show_message(app, &lines.join("\n"));
}

fn has_hosts(rt: &Runtime) -> bool {
    !gjc_tools::ssh_config::load_hosts(rt.cwd(), rt.paths().agent_dir(), rt.paths().home()).0.is_empty()
}

/// 원본 `#formatHostDetails`.
fn host_details(host: Option<&Value>, user: Option<&Value>, port: Option<&Value>) -> String {
    let text = |v: &Value| match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    // 원본은 JS 참값만 쓴다: 빈 글·0·false·null은 빠진다.
    let truthy = |v: &&Value| match v {
        Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::Bool(b) => *b,
        Value::Null => false,
        _ => true,
    };
    let mut parts = Vec::new();
    if let Some(h) = host.filter(truthy) {
        parts.push(sanitize_display_line(&text(h)));
    }
    if let Some(u) = user.filter(truthy) {
        parts.push(format!("user={}", sanitize_display_line(&text(u))));
    }
    if let Some(p) = port.filter(truthy).filter(|p| p.as_f64() != Some(22.0)) {
        parts.push(format!("port={}", sanitize_display_line(&text(p))));
    }
    theme().fg(ThemeColor::Dim, &if parts.is_empty() { String::new() } else { format!("[{}]", parts.join(", ")) })
}

/// 원본 `shortenPath`: 홈 안이면 `~`로 줄인다.
fn shorten_path(path: &str, home: &Path) -> String {
    let home = home.to_string_lossy();
    if home.is_empty() {
        return path.to_string();
    }
    let boundary = if home.ends_with('/') { home.to_string() } else { format!("{home}/") };
    if path == home || path.starts_with(&boundary) { format!("~{}", &path[home.len()..]) } else { path.to_string() }
}

fn handle_list(app: &mut App, rt: &mut Runtime) {
    let (user_config, project_config) = match (read_config(&config_path(rt, Scope::User)), read_config(&config_path(rt, Scope::Project))) {
        (Ok(u), Ok(p)) => (u, p),
        (Err(e), _) | (_, Err(e)) => return show_error(app, &format!("Failed to list hosts: {e}")),
    };
    let user_hosts = hosts_of(&user_config);
    let project_hosts = hosts_of(&project_config);
    let discovered: Vec<(gjc_tools::ssh_config::SshHost, PathBuf)> = gjc_tools::ssh_config::load_hosts_with_source(rt.cwd(), rt.paths().agent_dir(), rt.paths().home())
        .into_iter()
        .filter(|(h, _)| !user_hosts.contains_key(&h.name) && !project_hosts.contains_key(&h.name))
        .collect();
    let t = theme();
    if user_hosts.is_empty() && project_hosts.is_empty() && discovered.is_empty() {
        let text = [String::new(), t.fg(ThemeColor::Muted, "No SSH hosts configured."), String::new(), format!("Use {} to add a host.", t.fg(ThemeColor::Accent, "/ssh add")), String::new()].join("\n");
        return show_message(app, &text);
    }
    let mut lines = vec![String::new(), t.bold("Configured SSH Hosts"), String::new()];
    for (hosts, label, file) in [(&user_hosts, "User level", " (~/.gjc/agent/ssh.json):"), (&project_hosts, "Project level", " (.gjc/ssh.json):")] {
        if hosts.is_empty() {
            continue;
        }
        lines.push(format!("{}{}", t.fg(ThemeColor::Accent, label), t.fg(ThemeColor::Muted, file)));
        for (name, config) in hosts {
            let details = host_details(config.get("host"), config.get("username"), config.get("port"));
            lines.push(format!("  {} {details}", t.fg(ThemeColor::Accent, &sanitize_display_line(name))));
        }
        lines.push(String::new());
    }
    // 원본 `groupBySource`: 출처(공급자·파일)마다 처음 나온 차례로 묶는다.
    let mut groups: Vec<(PathBuf, Vec<&gjc_tools::ssh_config::SshHost>)> = Vec::new();
    for (host, path) in &discovered {
        match groups.iter_mut().find(|(p, _)| p == path) {
            Some((_, items)) => items.push(host),
            None => groups.push((path.clone(), vec![host])),
        }
    }
    for (path, hosts) in groups {
        let short = shorten_path(&path.to_string_lossy(), rt.paths().home());
        lines.push(format!("{}{}{}", t.fg(ThemeColor::Accent, "Discovered"), t.fg(ThemeColor::Muted, &format!(" (SSH Config: {}):", sanitize_display_line(&short))), t.fg(ThemeColor::Dim, " read-only")));
        for host in hosts {
            let details = host_details(Some(&json!(host.host)), host.username.as_ref().map(|u| json!(u)).as_ref(), host.port.map(|p| json!(p)).as_ref());
            lines.push(format!("  {} {details}", t.fg(ThemeColor::Accent, &sanitize_display_line(&host.name))));
        }
        lines.push(String::new());
    }
    show_message(app, &lines.join("\n"));
}

fn handle_remove(app: &mut App, rt: &mut Runtime, text: &str) {
    let rest = rest_after(text, &["remove", "rm"]);
    let (name, scope) = match parse_remove_args(&rest) {
        Ok(v) => v,
        Err(e) => return show_error(app, &e),
    };
    let Some(name) = name else { return show_error(app, "Host name required. Usage: /ssh remove <name> [--scope project|user]") };
    let path = config_path(rt, scope);
    let mut config = match read_config(&path) {
        Ok(c) => c,
        Err(e) => return show_error(app, &format!("Failed to remove host: {e}")),
    };
    let mut hosts = hosts_of(&config);
    if !hosts.contains_key(&name) {
        return show_error(app, &format!("Host \"{name}\" not found in {} config.", scope.label()));
    }
    let had_hosts = has_hosts(rt);
    hosts.shift_remove(&name);
    set_hosts(&mut config, hosts);
    if let Err(e) = write_config(&path, &config) {
        return show_error(app, &format!("Failed to remove host: {e}"));
    }
    rt.refresh_ssh_tool(had_hosts, false);
    let t = theme();
    show_message(app, &[String::new(), t.fg(ThemeColor::Success, &format!("✓ Removed SSH host \"{name}\" from {} config", scope.label())), String::new()].join("\n"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rest_after_matches_the_original_regex() {
        assert_eq!(rest_after("/ssh add box --host h", &["add"]), "box --host h");
        assert_eq!(rest_after("/ssh ADD  box", &["add"]), "box");
        assert_eq!(rest_after("/ssh addx box", &["add"]), "");
        assert_eq!(rest_after("/ssh rm a --scope user", &["remove", "rm"]), "a --scope user");
    }

    #[test]
    fn remove_args_and_host_names() {
        assert!(matches!(parse_remove_args("a --scope user"), Ok((Some(n), Scope::User)) if n == "a"));
        assert_eq!(parse_remove_args("a --scope x").err().as_deref(), Some("Invalid --scope value. Use project or user."));
        assert_eq!(parse_remove_args("a --bad").err().as_deref(), Some("Unknown option: --bad"));
        assert_eq!(validate_host_name("a b"), Some("Host name can only contain letters, numbers, dash, underscore, and dot"));
        assert_eq!(validate_host_name("ok-1.x_y"), None);
    }

    #[test]
    fn shorten_path_requires_a_boundary() {
        assert_eq!(shorten_path("/home/u/a.json", Path::new("/home/u")), "~/a.json");
        assert_eq!(shorten_path("/home/ux/a.json", Path::new("/home/u")), "/home/ux/a.json");
    }
}

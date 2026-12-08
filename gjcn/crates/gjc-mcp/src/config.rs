//! MCP 서버 설정 읽기. 원본 `discovery/builtin.ts`(`loadMCPServers`), `runtime-mcp/config.ts`(`loadAllMCPConfigs`),
//! `runtime-mcp/project-host-values.ts`, `runtime-mcp/manager.ts`(`omitUnapprovedProjectStdio`, `#resolveAuthConfig`의 값 해석).
//!
//! 위치(원본 builtin.ts:255-259): 프로젝트 `<cwd>/.gjc/mcp.json`·`.mcp.json`, 사용자 `<agentDir>/mcp.json`·`.mcp.json`.
//! 프로젝트가 사용자보다 우선한다(같은 이름이면 먼저 읽은 쪽이 이긴다, `capability/index.ts` 중복 제거).
//!
//! `--mcp-config`(정확한 파일)는 [`load_exact`]가 읽는다(원본 `discovery/mcp-json.ts` `loadMCPJsonFile`의 `quiet` 경로 + `runtime-mcp/config.ts` `loadAllMCPConfigs`의 `configPath` 경로).
//!
//! 원본과 다른 점: 플러그인·Claude/Codex 가져오기·`auth`/`oauth`(OAuth는 범위 밖; 정확한 파일에서는 모양만 검증하고 쓰지 않는다)는 다루지 않는다.

use serde_json::Value;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    User,
    Project,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Transport {
    Stdio { command: String, args: Vec<String>, env: Vec<(String, String)>, no_inherit_env: bool, cwd: Option<String> },
    /// `type: "http"`와 `type: "sse"` 모두 같은 Streamable HTTP 전송이다(원본 client.ts `createTransport`).
    Http { url: String, headers: Vec<(String, String)> },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ServerConfig {
    pub name: String,
    pub level: Level,
    pub autoload: Option<bool>,
    pub enabled: Option<bool>,
    /// 밀리초.
    pub timeout: Option<f64>,
    /// `auto`(기본)·`2026-07-28`·`legacy`.
    pub protocol: Option<String>,
    /// Optional OAuth token endpoint from `auth.tokenUrl` when `auth.type == "oauth"`.
    /// Checked at dispatch time against cleartext transport admission (#32419b70a9).
    pub oauth_token_url: Option<String>,
    pub transport: Transport,
}

/// 불러온 결과.
#[derive(Debug, Default)]
pub struct Loaded {
    pub servers: Vec<ServerConfig>,
    pub warnings: Vec<String>,
    /// 정확한 파일을 못 읽었거나 항목이 틀렸다(원본 `configurationWarning`: 매니저가 `$config` 오류로 올린다).
    pub config_warning: bool,
}

const SENSITIVE: [&str; 9] = ["key", "secret", "token", "pass", "auth", "credential", "cookie", "dsn", "url"];

/// 원본 `isSensitiveEnvName`: `/key|secret|token|pass|auth|credential|cookie|dsn|url$/i`.
pub fn is_sensitive_env_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    SENSITIVE.iter().take(8).any(|s| lower.contains(s)) || lower.ends_with("url")
}

/// 원본 `expandEnvVars`: `${VAR}`·`${VAR:-기본값}`. 없으면 그대로 둔다. 프로젝트 파일에서는 민감한 이름을 풀지 않는다.
fn expand_env(value: &str, skip_sensitive: bool) -> String {
    let mut out = String::new();
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        // 정규식 `\$\{([^}:]+)(?::-([^}]*))?\}`
        let Some(close) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let body = &after[..close];
        let (name, default) = match body.find(':') {
            Some(i) if body[i..].starts_with(":-") => (&body[..i], Some(&body[i + 2..])),
            Some(_) => {
                out.push_str("${");
                rest = after;
                continue;
            }
            None => (body, None),
        };
        if name.is_empty() {
            out.push_str("${");
            rest = after;
            continue;
        }
        let replaced = if skip_sensitive && is_sensitive_env_name(name) {
            default.map(str::to_string).unwrap_or_else(|| format!("${{{name}}}"))
        } else {
            match std::env::var(name) {
                Ok(v) => v,
                Err(_) => default.map(str::to_string).unwrap_or_else(|| format!("${{{name}}}")),
            }
        };
        out.push_str(&replaced);
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out
}

fn expand_deep(value: &Value, skip_sensitive: bool) -> Value {
    match value {
        Value::String(s) => Value::String(expand_env(s, skip_sensitive)),
        Value::Array(items) => Value::Array(items.iter().map(|v| expand_deep(v, skip_sensitive)).collect()),
        Value::Object(map) => Value::Object(map.iter().map(|(k, v)| (k.clone(), expand_deep(v, skip_sensitive))).collect()),
        other => other.clone(),
    }
}

fn string_pairs(value: Option<&Value>) -> Vec<(String, String)> {
    match value {
        Some(Value::Object(map)) => map.iter().filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string()))).collect(),
        _ => Vec::new(),
    }
}

fn parse_enabled(name: &str, value: Option<&Value>, warnings: &mut Vec<String>) -> Option<bool> {
    match value {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(Value::String(s)) => match s.to_lowercase().as_str() {
            "false" | "0" => Some(false),
            "true" | "1" => Some(true),
            _ => {
                warnings.push(format!("MCP server \"{name}\": invalid enabled value \"{s}\", ignoring"));
                None
            }
        },
        Some(_) => {
            warnings.push(format!("MCP server \"{name}\": invalid enabled type, ignoring"));
            None
        }
    }
}

fn parse_bool(name: &str, field: &str, value: Option<&Value>, warnings: &mut Vec<String>) -> Option<bool> {
    match value {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => {
            warnings.push(format!("MCP server \"{name}\": invalid {field} type, ignoring"));
            None
        }
    }
}

fn parse_timeout(name: &str, value: Option<&Value>, warnings: &mut Vec<String>) -> Option<f64> {
    let parsed = match value {
        None | Some(Value::Null) => return None,
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        Some(_) => None,
    };
    match parsed {
        Some(t) if t.is_finite() && t > 0.0 => Some(t),
        _ => {
            warnings.push(format!("MCP server \"{name}\": invalid timeout, ignoring"));
            None
        }
    }
}

/// 한 파일의 `mcpServers`를 읽는다(원본 `parseMcpServers`). `__proto__`·`prototype`·`constructor` 이름은 거른다.
fn parse_file(content: &str, level: Level, warnings: &mut Vec<String>) -> Vec<ServerConfig> {
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(content) else { return Vec::new() };
    let Some(Value::Object(servers)) = root.get("mcpServers") else { return Vec::new() };
    let expanded = expand_deep(&Value::Object(servers.clone()), level == Level::Project);
    let Value::Object(expanded) = expanded else { return Vec::new() };
    let mut out = Vec::new();
    for (name, config) in expanded {
        if matches!(name.as_str(), "__proto__" | "prototype" | "constructor") {
            continue;
        }
        let Value::Object(cfg) = config else { continue };
        let enabled = parse_enabled(&name, cfg.get("enabled"), warnings);
        let timeout = parse_timeout(&name, cfg.get("timeout"), warnings);
        let autoload = parse_bool(&name, "autoload", cfg.get("autoload"), warnings);
        let no_inherit_env = parse_bool(&name, "noInheritEnv", cfg.get("noInheritEnv"), warnings);
        let command = cfg.get("command").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        let url = cfg.get("url").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        let declared = cfg.get("type").and_then(Value::as_str).map(str::to_string);
        // capability 검증(원본 capability/mcp.ts validate): 명령이나 URL이 있어야 하고, 선언한 전송과 짝이 맞아야 한다.
        if command.is_none() && url.is_none() {
            warnings.push(format!("[GJC] Invalid item at mcp:{name}: Must have command or url"));
            continue;
        }
        if declared.as_deref() == Some("stdio") && command.is_none() {
            warnings.push(format!("[GJC] Invalid item at mcp:{name}: stdio transport requires command field"));
            continue;
        }
        if matches!(declared.as_deref(), Some("http" | "sse")) && url.is_none() {
            warnings.push(format!("[GJC] Invalid item at mcp:{name}: http/sse transport requires url field"));
            continue;
        }
        // convertToLegacyConfig: 전송 = 선언 ?? (command ? stdio : url ? http : stdio)
        let kind = declared.clone().unwrap_or_else(|| if command.is_some() { "stdio".into() } else { "http".into() });
        // 원본 `discovery/builtin.ts`의 `parseMcpServers`는 `protocol`·`sharing`을 옮기지 않는다(저장소 루트 `mcp.json`을 읽는 `mcp-json.ts`만 옮긴다).
        // 사용자·프로젝트 설정 폴더의 파일에서는 항상 `auto`(없음)이다(실측: `protocol: "legacy"`를 써도 원본은 modern을 먼저 시도한다).
        let protocol: Option<String> = None;
        let transport = if kind == "http" || kind == "sse" {
            Transport::Http { url: url.clone().unwrap_or_default(), headers: string_pairs(cfg.get("headers")) }
        } else {
            Transport::Stdio {
                command: command.clone().unwrap_or_default(),
                args: cfg.get("args").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default(),
                env: string_pairs(cfg.get("env")),
                no_inherit_env: no_inherit_env.unwrap_or(false),
                cwd: cfg.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string),
            }
        };
        // validateServerConfig: command와 url을 같이 쓰면 거절한다.
        if command.is_some() && url.is_some() {
            warnings.push(format!("Server \"{name}\": both \"command\" and \"url\" are set - server should be either stdio (command) OR http/sse (url), not both"));
            continue;
        }
        let oauth_token_url = cfg
            .get("auth")
            .and_then(Value::as_object)
            .filter(|a| a.get("type").and_then(Value::as_str) == Some("oauth"))
            .and_then(|a| a.get("tokenUrl"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        out.push(ServerConfig { name, level, autoload, enabled, timeout, protocol, oauth_token_url, transport });
    }
    out
}

fn read_disabled(path: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(root)) => match root.get("disabledServers") {
            Some(Value::Array(items)) => items.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// 불러오기 입력.
pub struct LoadOptions<'a> {
    pub cwd: &'a Path,
    pub agent_dir: &'a Path,
    /// 사용자 설정 `mcp.enableProjectConfig`가 `false`가 아니면 프로젝트 설정을 읽는다.
    pub enable_project_config: bool,
    /// 사용자 설정 `mcp.enableProjectConfig`가 `true`일 때만 프로젝트 stdio 서버를 띄운다(원본 `nativeProjectMcpAutoload`).
    pub allow_project_stdio: bool,
}

/// 원본 `loadAllMCPConfigs`(`autoloadOnly`·`nativeOnly`) + `omitUnapprovedProjectStdio`.
pub fn load_all(options: &LoadOptions) -> Loaded {
    let mut loaded = Loaded::default();
    let paths: [(PathBuf, Level); 4] = [
        (options.cwd.join(".gjc").join("mcp.json"), Level::Project),
        (options.cwd.join(".gjc").join(".mcp.json"), Level::Project),
        (options.agent_dir.join("mcp.json"), Level::User),
        (options.agent_dir.join(".mcp.json"), Level::User),
    ];
    let mut items = Vec::new();
    for (path, level) in &paths {
        // 비어 있거나 읽을 수 없는 파일은 건너뛴다(원본 `content ? … : null`).
        let Ok(content) = std::fs::read_to_string(path) else { continue };
        if content.is_empty() {
            continue;
        }
        items.extend(parse_file(&content, *level, &mut loaded.warnings));
    }
    let mut disabled: Vec<String> = read_disabled(&paths[2].0);
    disabled.extend(read_disabled(&paths[0].0));
    let mut seen = std::collections::HashSet::new();
    for server in items {
        // 이름이 겹치면 먼저 읽은 쪽(프로젝트)이 이기고 나머지는 가려진다.
        if !seen.insert(server.name.clone()) {
            continue;
        }
        if server.level == Level::Project && !options.enable_project_config {
            continue;
        }
        if server.enabled == Some(false) || disabled.contains(&server.name) {
            continue;
        }
        if server.autoload == Some(false) {
            continue;
        }
        if server.level == Level::Project && matches!(server.transport, Transport::Stdio { .. }) && !options.allow_project_stdio {
            loaded.warnings.push(format!("Skipping MCP autoload registration mcp:{}: project stdio server is not user-approved", server.name));
            continue;
        }
        loaded.servers.push(server);
    }
    loaded
}

/// `/mcp` 선언 목록 한 칸(원본 `SessionMcpDeclaredServer`): 활성이면 `config`이 있고 비활성이면 `disabled`가 있다.
#[derive(Debug)]
pub struct DeclaredServer {
    pub name: String,
    pub level: Level,
    /// 원본 `autoload`: 선언에 `autoload: false`가 없으면 참(미승인 프로젝트 stdio는 거짓).
    pub autoload: bool,
    /// 연결할 수 없는 이유(원본 `SessionMcpDisabledReason`).
    pub disabled: Option<DisabledReason>,
    /// 활성 선언의 설정(`connect`가 다시 쓴다).
    pub config: Option<ServerConfig>,
}

/// 연결할 수 없는 선언의 이유(원본 `SessionMcpDisabledReason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisabledReason {
    /// `enabled: false`.
    EnabledFalse,
    /// `disabledServers` 목록에 있다.
    DisabledServers,
    /// 프로젝트 stdio인데 `mcp.enableProjectConfig: true`가 아니다(원본 `omitUnapprovedProjectStdio` 뒤쪽).
    ProjectStdioUnapproved,
}

/// 원본 `listDeclaredSessionMcpServers`(`sdk/session.ts` 5707): `autoloadOnly: false`·`includeDisabled: true`로
/// 모든 선언을 읽어, 비활성·미승인·autoload 끔 서버도 `/mcp`가 볼 수 있게 돌려준다. `load_all`과 같은 파일·우선순위를 쓴다.
pub fn load_declared(options: &LoadOptions) -> Vec<DeclaredServer> {
    let paths: [(PathBuf, Level); 4] = [
        (options.cwd.join(".gjc").join("mcp.json"), Level::Project),
        (options.cwd.join(".gjc").join(".mcp.json"), Level::Project),
        (options.agent_dir.join("mcp.json"), Level::User),
        (options.agent_dir.join(".mcp.json"), Level::User),
    ];
    let mut items = Vec::new();
    let mut warnings = Vec::new();
    for (path, level) in &paths {
        let Ok(content) = std::fs::read_to_string(path) else { continue };
        if content.is_empty() {
            continue;
        }
        items.extend(parse_file(&content, *level, &mut warnings));
    }
    let mut disabled: Vec<String> = read_disabled(&paths[2].0);
    disabled.extend(read_disabled(&paths[0].0));
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for server in items {
        if !seen.insert(server.name.clone()) {
            continue;
        }
        if server.level == Level::Project && !options.enable_project_config {
            continue;
        }
        let autoload = server.autoload != Some(false);
        if server.enabled == Some(false) {
            out.push(DeclaredServer { name: server.name, level: server.level, autoload, disabled: Some(DisabledReason::EnabledFalse), config: None });
            continue;
        }
        if disabled.contains(&server.name) {
            out.push(DeclaredServer { name: server.name, level: server.level, autoload, disabled: Some(DisabledReason::DisabledServers), config: None });
            continue;
        }
        if server.level == Level::Project && matches!(server.transport, Transport::Stdio { .. }) && !options.allow_project_stdio {
            out.push(DeclaredServer { name: server.name, level: server.level, autoload: false, disabled: Some(DisabledReason::ProjectStdioUnapproved), config: None });
            continue;
        }
        out.push(DeclaredServer { name: server.name.clone(), level: server.level, autoload, disabled: None, config: Some(server) });
    }
    out
}

/// 원본 `exactMcpTransportOf`: `type`이 없으면 `command`→stdio·`url`→http·둘 다 없으면 unknown.
fn transport_label(entry: &Value) -> &'static str {
    match entry.get("type").and_then(Value::as_str) {
        Some("stdio") => "stdio",
        Some("http") => "http",
        Some("sse") => "sse",
        _ => {
            if entry.get("command").is_some_and(Value::is_string) {
                "stdio"
            } else if entry.get("url").is_some_and(Value::is_string) {
                "http"
            } else {
                "unknown"
            }
        }
    }
}

/// 원본 `#readExactMcpDeclaredServers`: 정확한 파일의 `mcpServers` 전체(비활성·autoload 끔 포함)를
/// 이름→전송으로 읽는다. 파일을 못 읽거나 `mcpServers`가 객체가 아니면 `None`(장부 대신 매니저가 본 것만 쓴다).
pub fn read_exact_declared(path: &Path) -> Option<Vec<(String, &'static str)>> {
    let content = std::fs::read_to_string(path).ok()?;
    let root = serde_json::from_str::<Value>(&content).ok()?;
    let servers = root.get("mcpServers")?.as_object()?;
    Some(servers.iter().map(|(name, entry)| (name.clone(), transport_label(entry))).collect())
}

// ───────────────────────── `--mcp-config`: 정확한 파일 ─────────────────────────

/// 원본 `exactMCPConfigPathState`의 한 칸: 같은 파일·폴더인지 가리는 식별자.
#[derive(PartialEq, Eq, Clone, Copy)]
struct Identity {
    dev: u64,
    ino: u64,
    mode: u32,
}

/// 파일 칸: 식별자와 크기·시각·링크 수(원본 `ExactMCPConfigFileState`).
#[derive(PartialEq, Eq, Clone, Copy)]
struct FileState {
    id: Identity,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
    nlink: u64,
}

#[derive(PartialEq, Eq)]
struct PathState {
    ancestors: Vec<Identity>,
    file: FileState,
}

fn identity(meta: &std::fs::Metadata) -> Identity {
    use std::os::unix::fs::MetadataExt;
    Identity { dev: meta.dev(), ino: meta.ino(), mode: meta.mode() }
}

fn file_state(meta: &std::fs::Metadata) -> Option<FileState> {
    use std::os::unix::fs::MetadataExt;
    // 링크·일반 파일이 아니거나 하드링크가 둘 이상이면 거절한다.
    if meta.file_type().is_symlink() || !meta.is_file() || meta.nlink() != 1 {
        return None;
    }
    Some(FileState { id: identity(meta), size: meta.size(), mtime: (meta.mtime(), meta.mtime_nsec()), ctime: (meta.ctime(), meta.ctime_nsec()), nlink: meta.nlink() })
}

/// 원본 `exactMCPConfigPathState`: 절대 경로의 루트부터 끝까지 링크가 아닌 요소만 지나는지 보고 식별자를 모은다.
fn path_state(path: &Path) -> Option<PathState> {
    use std::path::Component;
    if !path.is_absolute() {
        return None;
    }
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => parts.push(name.to_os_string()),
            // `.`·`..`·접두는 원본이 거절한다.
            _ => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    let dir_identity = |p: &Path| -> Option<Identity> {
        let meta = std::fs::symlink_metadata(p).ok()?;
        (!meta.file_type().is_symlink() && meta.is_dir()).then(|| identity(&meta))
    };
    let mut current = PathBuf::from("/");
    let mut ancestors = vec![dir_identity(&current)?];
    for (index, part) in parts.iter().enumerate() {
        current.push(part);
        if index == parts.len() - 1 {
            let file = file_state(&std::fs::symlink_metadata(&current).ok()?)?;
            return Some(PathState { ancestors, file });
        }
        ancestors.push(dir_identity(&current)?);
    }
    None
}

/// 원본 `readExactMCPConfigFile`: 링크를 따라가지 않고 열어 읽는 동안 경로·파일이 바뀌지 않았는지 세 번 확인하고, 같은 서술자로 다시 읽어 바이트가 같아야 쓴다.
/// 못 읽으면(없음·권한·링크 등 예상된 오류) `None`.
fn read_exact_file(path: &Path) -> Option<String> {
    use std::io::Read;
    use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
    let initial = path_state(path)?;
    let mut file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path).ok()?;
    let opened = file_state(&file.metadata().ok()?)?;
    if opened != initial.file || path_state(path)? != initial {
        return None;
    }
    let mut candidate = Vec::new();
    file.read_to_end(&mut candidate).ok()?;
    if file_state(&file.metadata().ok()?)? != initial.file || path_state(path)? != initial {
        return None;
    }
    let mut revalidated = vec![0u8; initial.file.size as usize];
    file.read_exact_at(&mut revalidated, 0).ok()?;
    let final_meta = file.metadata().ok()?;
    if candidate != revalidated || file_state(&final_meta)? != initial.file || path_state(path)? != initial || final_meta.ino() != initial.file.id.ino {
        return None;
    }
    String::from_utf8(candidate).ok()
}

fn is_record(v: &Value) -> bool {
    v.is_object()
}

fn is_string_array(v: &Value) -> bool {
    v.as_array().is_some_and(|a| a.iter().all(Value::is_string))
}

fn is_string_record(v: &Value) -> bool {
    v.as_object().is_some_and(|m| m.values().all(Value::is_string))
}

/// 값이 없거나(키 없음) 조건을 만족해야 한다. `null`은 원본 `isOptional*`가 거절한다.
fn optional(cfg: &serde_json::Map<String, Value>, key: &str, ok: impl Fn(&Value) -> bool) -> bool {
    cfg.get(key).is_none_or(ok)
}

/// 원본 `isValidExactServerConfig`.
fn valid_exact_server(value: &Value) -> bool {
    let Some(cfg) = value.as_object() else { return false };
    let boolean = |v: &Value| v.is_boolean();
    let string = |v: &Value| v.is_string();
    let valid_auth = |v: &Value| {
        v.as_object().is_some_and(|a| {
            matches!(a.get("type").and_then(Value::as_str), Some("oauth" | "apikey"))
                && ["credentialId", "tokenUrl", "clientId", "clientSecret"].iter().all(|k| optional(a, k, string))
        })
    };
    let valid_oauth = |v: &Value| {
        v.as_object().is_some_and(|o| {
            ["clientId", "clientSecret", "redirectUri", "callbackPath"].iter().all(|k| optional(o, k, string))
                && optional(o, "callbackPort", |p| p.as_u64().is_some_and(|n| (1..=65_535).contains(&n)))
        })
    };
    optional(cfg, "enabled", boolean)
        && optional(cfg, "sharing", |v| matches!(v.as_str(), Some("per-session" | "shared")))
        && optional(cfg, "protocol", |v| matches!(v.as_str(), Some("auto" | "2026-07-28" | "legacy")))
        && optional(cfg, "autoload", boolean)
        && optional(cfg, "noInheritEnv", boolean)
        && optional(cfg, "timeout", |v| v.as_f64().is_some_and(|t| t.is_finite() && t > 0.0))
        && optional(cfg, "command", string)
        && optional(cfg, "args", is_string_array)
        && optional(cfg, "env", is_string_record)
        && optional(cfg, "cwd", string)
        && optional(cfg, "url", string)
        && optional(cfg, "headers", is_string_record)
        && optional(cfg, "type", |v| matches!(v.as_str(), Some("stdio" | "sse" | "http")))
        && optional(cfg, "auth", valid_auth)
        && optional(cfg, "oauth", valid_oauth)
}

/// 원본 `loadAllMCPConfigs({configPath})`: 지정한 파일 하나만 읽는다. 항목은 능력 검증(`capability/mcp.ts` validate)을 거치지 않으므로
/// 명령·URL이 모두 없거나 둘 다 있어도 원본 `convertToLegacyConfig`처럼 전송을 정해 넘긴다(연결에서 실패한다).
/// 이름이 `enabled: false`·`disabledServers`에 있거나 `autoload: false`면 뺀다. 오류 문구는 원본처럼 모두 `config_warning` 한 비트로 줄인다.
pub fn load_exact(path: &Path) -> Loaded {
    let mut loaded = Loaded::default();
    let Some(content) = read_exact_file(path) else {
        loaded.config_warning = true;
        return loaded;
    };
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&content) else {
        loaded.config_warning = true;
        return loaded;
    };
    if root.get("disabledServers").is_some_and(|d| !is_string_array(d)) {
        loaded.config_warning = true;
        return loaded;
    }
    let disabled: Vec<String> = root.get("disabledServers").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
    let servers = match root.get("mcpServers") {
        None => return loaded,
        Some(v) if is_record(v) => v.clone(),
        Some(_) => {
            loaded.config_warning = true;
            return loaded;
        }
    };
    // 정확한 파일은 신뢰한다: 민감한 이름의 `${VAR}`도 푼다(원본 `skipSensitiveEnvNames: false`).
    let Value::Object(expanded) = expand_deep(&servers, false) else { return loaded };
    let Value::Object(raw) = servers else { return loaded };
    for (name, cfg) in expanded {
        if matches!(name.as_str(), "__proto__" | "prototype" | "constructor") || !raw.get(&name).is_some_and(valid_exact_server) {
            loaded.config_warning = true;
            continue;
        }
        let Value::Object(cfg) = cfg else { continue };
        let enabled = cfg.get("enabled").and_then(Value::as_bool);
        let autoload = cfg.get("autoload").and_then(Value::as_bool);
        if enabled == Some(false) || disabled.contains(&name) || autoload == Some(false) {
            continue;
        }
        let str_of = |k: &str| cfg.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        let (command, url) = (str_of("command"), str_of("url"));
        let kind = str_of("type").unwrap_or_else(|| if command.is_some() { "stdio".into() } else if url.is_some() { "http".into() } else { "stdio".into() });
        let transport = if kind == "http" || kind == "sse" {
            Transport::Http { url: url.unwrap_or_default(), headers: string_pairs(cfg.get("headers")) }
        } else {
            Transport::Stdio {
                command: command.unwrap_or_default(),
                args: cfg.get("args").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default(),
                env: string_pairs(cfg.get("env")),
                no_inherit_env: cfg.get("noInheritEnv").and_then(Value::as_bool).unwrap_or(false),
                cwd: str_of("cwd"),
            }
        };
        let oauth_token_url = cfg
            .get("auth")
            .and_then(Value::as_object)
            .filter(|a| a.get("type").and_then(Value::as_str) == Some("oauth"))
            .and_then(|a| a.get("tokenUrl"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        // 신뢰하는 파일이라 `Level::User`로 둔다(프로젝트 파일 정책 — `!` 금지·민감 이름 리터럴 — 을 타지 않게).
        loaded.servers.push(ServerConfig { name, level: Level::User, autoload, enabled, timeout: cfg.get("timeout").and_then(Value::as_f64), protocol: str_of("protocol"), oauth_token_url, transport });
    }
    loaded
}

/// Sanitize untrusted text that must occupy a single rendered display line.
/// Matches upstream `packages/utils/src/sanitize-text.ts::sanitizeDisplayLine`:
/// collapses CR/LF runs to a single space, strips ANSI/control characters, and
/// removes directional format controls (`U+061C`, `U+200E`, `U+200F`,
/// `U+202A..=U+202E`, `U+2066..=U+2069`).
pub fn sanitize_display_line(text: &str) -> String {
    let mut flattened = String::with_capacity(text.len());
    let mut in_break = false;
    for ch in text.chars() {
        if ch == '\r' || ch == '\n' {
            if !in_break {
                flattened.push(' ');
                in_break = true;
            }
        } else {
            in_break = false;
            flattened.push(ch);
        }
    }
    let sanitized = gjc_core::sanitize_text(&flattened);
    sanitized
        .chars()
        .filter(|&c| {
            !matches!(
                c,
                '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
            )
        })
        .collect()
}

/// First symbolic-link component of an exact-file MCP config path (#8140/#8141).
/// Only calls `symlink_metadata` (`lstat`) on each component and stops at the
/// first symlink — never follows symlinks (`canonicalize`, `metadata`, `read_link`).
/// Returns `None` for relative paths, paths without symlinks, or missing components.
pub fn find_exact_mcp_config_path_symlink(file_path: &Path) -> Option<PathBuf> {
    if !file_path.is_absolute() {
        return None;
    }
    let raw = file_path.to_str()?;
    let rest = raw.strip_prefix('/')?;
    let mut component_path = PathBuf::from("/");
    for component in rest.split('/').filter(|c| !c.is_empty()) {
        component_path.push(component);
        let meta = std::fs::symlink_metadata(&component_path).ok()?;
        if meta.file_type().is_symlink() {
            return Some(component_path);
        }
    }
    None
}

/// One-line CLI warning for [`find_exact_mcp_config_path_symlink`] (#8140/#8141).
/// Terminal controls are stripped via [`sanitize_display_line`] and the link
/// target is deliberately not resolved or displayed.
pub fn format_exact_mcp_config_symlink_warning(link: &Path) -> String {
    format!(
        "--mcp-config path goes through a symbolic link ({}), which exact-file MCP config rejects; pass the path with links resolved (for example from `realpath`)",
        sanitize_display_line(&link.to_string_lossy()),
    )
}

/// Persisted MCP OAuth binding (`packages/ai/src/auth-storage.ts::MCPOAuthBinding`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpOAuthBinding {
    pub resource_origin: String,
    pub token_endpoint: String,
}

fn resolve_canonical_http_url_parsed(value: &str) -> Option<reqwest::Url> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = reqwest::Url::parse(trimmed).ok()?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.fragment().is_some() {
        return None;
    }
    Some(parsed)
}

/// Canonical `http(s)` URL with no credentials or fragment.
pub fn resolve_canonical_http_url(value: &str) -> Option<String> {
    resolve_canonical_http_url_parsed(value).map(|u| u.to_string())
}

/// Canonical origin (`scheme://host[:port]`) for an MCP OAuth resource URL.
pub fn resolve_mcp_oauth_resource_origin(value: &str) -> Option<String> {
    let parsed = resolve_canonical_http_url_parsed(value)?;
    let origin = parsed.origin();
    if origin.is_tuple() { Some(origin.ascii_serialization()) } else { None }
}

fn is_loopback_hostname(host: &str) -> bool {
    let normalized = host.trim_matches(|c| c == '[' || c == ']').trim_end_matches('.').to_ascii_lowercase();
    if normalized == "localhost" || normalized.ends_with(".localhost") {
        return true;
    }
    if let Ok(ip) = normalized.parse::<std::net::IpAddr>() {
        return ip.is_loopback();
    }
    false
}

/// Cleartext token traffic has no remote observer only on loopback (`packages/ai/src/auth-storage.ts`).
/// Handles `localhost`, `*.localhost`, `127.0.0.0/8`, `::1`, and canonical IPv4-mapped IPv6
/// literals (`[::ffff:7f00:1]` / `::ffff:127.x.x.x`).
pub fn cleartext_token_endpoint_allowed(hostname: &str) -> bool {
    let normalized = hostname.trim_matches(|c| c == '[' || c == ']').trim_end_matches('.').to_ascii_lowercase();
    if is_loopback_hostname(&normalized) {
        return true;
    }
    if let Some(rest) = normalized.strip_prefix("::ffff:") {
        if let Some((hi_s, lo_s)) = rest.split_once(':')
            && !lo_s.contains(':')
            && let (Ok(hi), Ok(lo)) = (u16::from_str_radix(hi_s, 16), u16::from_str_radix(lo_s, 16))
        {
            let ip = std::net::Ipv4Addr::new((hi >> 8) as u8, (hi & 0xff) as u8, (lo >> 8) as u8, (lo & 0xff) as u8);
            return ip.is_loopback();
        }
        if let Ok(ip) = rest.parse::<std::net::Ipv4Addr>() {
            return ip.is_loopback();
        }
    }
    false
}

/// Canonical token endpoint with the cleartext policy applied: HTTPS always allowed,
/// HTTP allowed only on loopback hosts.
pub fn resolve_mcp_oauth_token_endpoint(value: &str) -> Option<String> {
    let parsed = resolve_canonical_http_url_parsed(value)?;
    if parsed.scheme() == "http" {
        let host = parsed.host_str()?;
        if !cleartext_token_endpoint_allowed(host) {
            return None;
        }
    }
    Some(parsed.to_string())
}

/// Whether the persisted wire shape uses canonical `http(s)` URLs.
pub fn is_canonical_mcp_oauth_binding(binding: &McpOAuthBinding) -> bool {
    resolve_mcp_oauth_resource_origin(&binding.resource_origin).as_deref() == Some(binding.resource_origin.as_str())
        && resolve_canonical_http_url(&binding.token_endpoint).as_deref() == Some(binding.token_endpoint.as_str())
}

/// Transport admission check: canonical binding AND cleartext HTTP restricted to loopback.
pub fn is_mcp_oauth_binding_transport_admitted(binding: &McpOAuthBinding) -> bool {
    is_canonical_mcp_oauth_binding(binding)
        && resolve_mcp_oauth_token_endpoint(&binding.token_endpoint).as_deref() == Some(binding.token_endpoint.as_str())
}

/// Assert transport admission for a stored MCP OAuth binding (exact upstream error messages).
pub fn assert_mcp_oauth_binding_transport_admitted(binding: Option<&McpOAuthBinding>) -> Result<(), &'static str> {
    let Some(binding) = binding.filter(|b| is_canonical_mcp_oauth_binding(b)) else {
        return Err("Invalid MCP OAuth credential binding");
    };
    if !is_mcp_oauth_binding_transport_admitted(binding) {
        return Err("MCP OAuth token endpoint refused: cleartext HTTP is loopback-only");
    }
    Ok(())
}

/// Strict HTTPS requirement on public OAuth token exchange (`packages/coding-agent/src/runtime-mcp/oauth-flow.ts`).
pub fn validate_mcp_oauth_token_exchange_url(token_url: &str) -> Result<(), &'static str> {
    let parsed = reqwest::Url::parse(token_url).map_err(|_| "OAuth token endpoint must use HTTPS")?;
    if parsed.scheme() != "https" {
        return Err("OAuth token endpoint must use HTTPS");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 설정_폴더의_파일은_protocol을_옮기지_않는다() {
        let mut warnings = Vec::new();
        let json = r#"{"mcpServers":{"a":{"url":"http://x/mcp","protocol":"legacy"},"b":{"url":"http://y/mcp","protocol":"bogus"}}}"#;
        let servers = parse_file(json, Level::User, &mut warnings);
        assert_eq!(servers.len(), 2, "{warnings:?}");
        assert!(servers.iter().all(|s| s.protocol.is_none()));
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn 전송은_선언이_없으면_명령_유무로_정한다() {
        let mut warnings = Vec::new();
        let json = r#"{"mcpServers":{"s":{"command":"x"},"h":{"url":"http://y/mcp"},"both":{"command":"x","url":"http://y"}}}"#;
        let servers = parse_file(json, Level::User, &mut warnings);
        let names: Vec<_> = servers.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names.len(), 2, "{names:?} {warnings:?}");
        assert!(matches!(servers.iter().find(|s| s.name == "s").unwrap().transport, Transport::Stdio { .. }));
        assert!(matches!(servers.iter().find(|s| s.name == "h").unwrap().transport, Transport::Http { .. }));
        assert!(warnings.iter().any(|w| w.contains("both \"command\" and \"url\"")));
    }

    #[test]
    fn exact_mcp_config_symlink_detection_and_warning() {
        let dir = tempfile::tempdir().unwrap();
        let real_dir = dir.path().join("real");
        std::fs::create_dir(&real_dir).unwrap();
        let real_file = real_dir.join("exact.json");
        std::fs::write(&real_file, r#"{"mcpServers":{}}"#).unwrap();

        // Clean absolute path (resolved tempdir root in case /tmp itself is a symlink on macOS)
        let canon_dir = std::fs::canonicalize(dir.path()).unwrap();
        let canon_file = canon_dir.join("real").join("exact.json");
        assert_eq!(find_exact_mcp_config_path_symlink(&canon_file), None);

        // Relative path returns None
        assert_eq!(find_exact_mcp_config_path_symlink(Path::new("relative/exact.json")), None);

        // Missing component returns None
        assert_eq!(find_exact_mcp_config_path_symlink(&canon_dir.join("missing").join("exact.json")), None);

        // Symlinked directory returns the directory symlink itself without descending
        let linked_dir = canon_dir.join("linked-dir");
        std::os::unix::fs::symlink(&real_dir, &linked_dir).unwrap();
        assert_eq!(find_exact_mcp_config_path_symlink(&linked_dir.join("exact.json")), Some(linked_dir.clone()));

        // Symlinked leaf file returns the leaf symlink
        let linked_file = canon_dir.join("real").join("link.json");
        std::os::unix::fs::symlink(&real_file, &linked_file).unwrap();
        assert_eq!(find_exact_mcp_config_path_symlink(&linked_file), Some(linked_file));

        // Warning format matches upstream exact copy and strips terminal/bidi controls
        assert_eq!(
            format_exact_mcp_config_symlink_warning(Path::new("/tmp")),
            "--mcp-config path goes through a symbolic link (/tmp), which exact-file MCP config rejects; pass the path with links resolved (for example from `realpath`)"
        );
        let evil = Path::new("/tmp/evil\u{001b}]0;owned\u{0007}link\u{001b}[2J\nnext/\u{202e}name");
        let warning = format_exact_mcp_config_symlink_warning(evil);
        assert!(!warning.chars().any(|c| matches!(c, '\u{0000}'..='\u{001f}' | '\u{007f}'..='\u{009f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')));
        assert!(warning.contains("/tmp/evil"));
        assert!(warning.contains("name)"));
    }

    #[test]
    fn mcp_oauth_transport_admission_enforces_https_except_loopback() {
        // HTTPS always admitted
        assert!(resolve_mcp_oauth_token_endpoint("https://auth.example/token").is_some());
        assert!(resolve_mcp_oauth_token_endpoint("https://1.1.1.1/token").is_some());

        // Loopback HTTP admitted
        assert!(resolve_mcp_oauth_token_endpoint("http://localhost:8080/token").is_some());
        assert!(resolve_mcp_oauth_token_endpoint("http://127.0.0.1:8080/token").is_some());
        assert!(resolve_mcp_oauth_token_endpoint("http://[::1]:8080/token").is_some());
        assert!(resolve_mcp_oauth_token_endpoint("http://[::ffff:7f00:1]/token").is_some());

        // Non-loopback HTTP refused
        assert!(resolve_mcp_oauth_token_endpoint("http://auth.example/token").is_none());
        assert!(resolve_mcp_oauth_token_endpoint("http://1.1.1.1/token").is_none());
        assert!(resolve_mcp_oauth_token_endpoint("http://[::ffff:0101:0101]/token").is_none());
        assert!(resolve_mcp_oauth_token_endpoint("http://10.0.0.1/token").is_none());

        // Credentials / fragments / non-http(s) rejected
        assert!(resolve_canonical_http_url("https://user:pass@auth.example/token").is_none());
        assert!(resolve_canonical_http_url("https://auth.example/token#frag").is_none());
        assert!(resolve_canonical_http_url("ftp://auth.example/token").is_none());

        // Binding check distinguishes canonical shape vs transport admission
        let legacy_cleartext = McpOAuthBinding {
            resource_origin: "https://mcp.example".into(),
            token_endpoint: "http://auth.example/token".into(),
        };
        assert!(is_canonical_mcp_oauth_binding(&legacy_cleartext));
        assert!(!is_mcp_oauth_binding_transport_admitted(&legacy_cleartext));
        assert_eq!(
            assert_mcp_oauth_binding_transport_admitted(Some(&legacy_cleartext)),
            Err("MCP OAuth token endpoint refused: cleartext HTTP is loopback-only")
        );

        let valid_https = McpOAuthBinding {
            resource_origin: "https://mcp.example".into(),
            token_endpoint: "https://auth.example/token".into(),
        };
        assert!(is_mcp_oauth_binding_transport_admitted(&valid_https));
        assert_eq!(assert_mcp_oauth_binding_transport_admitted(Some(&valid_https)), Ok(()));

        // Strict HTTPS token exchange validation
        assert_eq!(validate_mcp_oauth_token_exchange_url("http://1.1.1.1/token"), Err("OAuth token endpoint must use HTTPS"));
        assert_eq!(validate_mcp_oauth_token_exchange_url("https://1.1.1.1/token"), Ok(()));
    }
}

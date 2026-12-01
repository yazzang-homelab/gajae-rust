//! `/extensions` 가져오기 흐름(원본 `customization/import.ts`, 이슈 #4291)과 그 형제 계약
//! (`discovery/mcp-compat.ts`의 Claude·Codex MCP 정규화, `hooks/normalize.ts`의 `normalizeDirectoryHook`).
//!
//! 미리보기(`build_import_preview`)는 읽기만 하고, 비밀 값과 파일 내용은 미리보기 DTO와 떨어진 계획(`Plan`)에만 둔다.
//! 적용(`apply_import`)은 검증된 거래다: 쓰기 전에 모든 목적지를 범위·심볼릭 링크 검사하고 미리보기 결정과 다시 맞춘 뒤,
//! 스킬·훅 파일은 링크를 따라가지 않는 디렉터리 기술자에 묶어 같은 폴더의 임시 파일 + 이름 바꾸기로 낸다.
//! 실패하면 이 거래가 쓴 파일만 되돌린다.

use std::collections::HashSet;
use std::ffi::CString;
use std::os::fd::{FromRawFd, OwnedFd, AsRawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::Path;

use gjc_tools::skill::discovery::{list_convention_skill_import_sources, Level, CANONICAL_WORKFLOW_SKILLS};
use gjc_tools::skill::frontmatter::{js_trim, parse_frontmatter};
use gjc_ui::components::customization_dashboard::{Scope, Surface};
use gjc_ui::components::import_wizard::{
    CollisionPolicy, EntryStatus, ImportPreview, ImportProduct, ImportResult, Outcome, PreviewEntry, PreviewOptions, ResultEntry,
    SourceScope,
};
use regex::Regex;
use serde_json::{Map, Value};

use crate::migrate::{self, basename, dirname, io_message, join, relative};
use crate::subcmd::mcp_store;

/// 원본 `IMPORTED_FROM_FRONTMATTER_KEY`.
const IMPORTED_FROM_KEY: &str = "x-gjc-imported-from";
const MAX_PINNED_IMPORT_PARENTS: usize = 128;
const PROTOTYPE_SENSITIVE: [&str; 3] = ["__proto__", "prototype", "constructor"];

/// 원본 `NormalizedPayload`.
#[derive(Clone, Debug)]
pub enum Payload {
    Mcp { name: String, config: Map<String, Value> },
    Skill { slug: String, content: String },
    Hook { phase: &'static str, file_name: String, content: String },
}

/// 원본 `ImportPlan`: 미리보기 DTO와 같은 순서의 적용 자료.
#[derive(Clone, Debug)]
pub struct Plan {
    pub preview: ImportPreview,
    pub payloads: Vec<Option<Payload>>,
}

/// 원본 `GjcScopePaths`.
struct ScopePaths {
    root: String,
    mcp_config_path: String,
    skills_dir: String,
    hooks_dir: String,
}

/// 원본 `resolveScopePaths`.
fn resolve_scope_paths(scope: Scope, cwd: &Path, agent_dir: &Path) -> ScopePaths {
    let root = match scope {
        Scope::Project => gjc_session::Paths::project_agent_dir(cwd),
        Scope::Global => agent_dir.to_path_buf(),
    };
    let root = migrate::normalize(&root.to_string_lossy());
    ScopePaths {
        mcp_config_path: join(&root, &["mcp.json"]),
        skills_dir: join(&root, &["skills"]),
        hooks_dir: join(&root, &["hooks"]),
        root,
    }
}

/// 원본 `sourceConfigDir`.
fn source_config_dir(product: ImportProduct, scope: SourceScope, cwd: &str, home: &str) -> String {
    let dir = match product {
        ImportProduct::ClaudeCode => ".claude",
        ImportProduct::Codex => ".codex",
    };
    match scope {
        SourceScope::Project => join(cwd, &[dir]),
        SourceScope::User => join(home, &[dir]),
    }
}

// ───────────────────────────── 구조화된 읽기 ─────────────────────────────

/// 원본 `ReadResult`.
enum Read {
    Absent,
    Value(String),
    Error(String),
}

/// 원본 `readStructured`: 정규 파일만 읽는다. 심볼릭 링크와 파일이 아닌 것은 "없음"이 아니라 오류다.
fn read_structured(path: &str) -> Read {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if migrate::is_enoent(&e) => return Read::Absent,
        Err(e) => return Read::Error(format!("cannot stat {path}: {}", io_message(&e, "lstat", path))),
    };
    if meta.file_type().is_symlink() {
        return Read::Error(format!("refusing unsafe symlink: {path}"));
    }
    if !meta.is_file() {
        return Read::Error(format!("not a regular file: {path}"));
    }
    match std::fs::read(path) {
        Ok(bytes) => Read::Value(String::from_utf8_lossy(&bytes).into_owned()),
        Err(e) if migrate::is_enoent(&e) => Read::Absent,
        Err(e) => Read::Error(format!("failed to read {path}: {}", io_message(&e, "open", path))),
    }
}

/// JS 문자열 비교(UTF-16 코드 유닛 순, 기본 `Array.prototype.sort`).
fn cmp_js(a: &String, b: &String) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// 원본 `listDirNames`: 점으로 시작하지 않는 파일 또는 디렉터리(링크는 둘 다 아니다) 이름을 정렬해 돌려준다.
fn list_dir_names(dir: &str, directories: bool) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| if directories { t.is_dir() } else { t.is_file() }))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('.'))
        .collect();
    names.sort_by(cmp_js);
    names
}

/// 원본 `isSafeName`: 경로 구분자·NUL·제어 문자·`.`·`..`가 없는 한 조각.
fn is_safe_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0']) && !name.chars().any(|c| (c as u32) < 0x20)
}

fn yaml_document(frontmatter: Map<String, Value>, body: &str) -> String {
    let yaml = migrate::yaml::stringify(&Value::Object(frontmatter));
    format!("---\n{}\n---\n\n{}\n", yaml.trim_end(), js_trim(body))
}

/// 원본 `withImportProvenance`: 이전 camel 표식을 지우고 kebab 표식을 한 번만 넣는다.
fn with_import_provenance(content: &str, product: ImportProduct) -> String {
    let parsed = parse_frontmatter(content);
    let mut fm: Map<String, Value> = parsed.frontmatter.into_iter().filter(|(k, _)| k != "xGjcImportedFrom").collect();
    fm.insert(IMPORTED_FROM_KEY.to_string(), Value::String(product.key().to_string()));
    yaml_document(fm, &parsed.body)
}

/// 원본 `renamedDestination`.
fn renamed_destination(base: &str, taken: impl Fn(&str) -> bool) -> String {
    let mut candidate = format!("{base}-imported");
    let mut index = 2;
    while taken(&candidate) {
        candidate = format!("{base}-imported-{index}");
        index += 1;
    }
    candidate
}

/// 원본 `applyCollision`.
fn apply_collision(
    mut entry: PreviewEntry,
    existing: &Read,
    identical: Option<&str>,
    policy: CollisionPolicy,
    rename: impl FnOnce(&str) -> String,
) -> PreviewEntry {
    match existing {
        Read::Error(message) => {
            entry.status = EntryStatus::Conflict;
            entry.reason = Some(format!("destination is unsafe or unreadable: {message}"));
        }
        Read::Absent => entry.status = EntryStatus::Add,
        Read::Value(content) if identical == Some(content.as_str()) => {
            entry.status = EntryStatus::Conflict;
            entry.reason = Some("identical content already present at destination (import is a no-op)".to_string());
        }
        Read::Value(_) => match policy {
            CollisionPolicy::Skip => {
                entry.status = EntryStatus::Conflict;
                entry.reason = Some("destination exists (collision policy: skip)".to_string());
            }
            CollisionPolicy::Overwrite => {
                entry.status = EntryStatus::Overwrite;
                entry.reason = Some("destination exists (collision policy: overwrite)".to_string());
            }
            CollisionPolicy::Rename => {
                let renamed = rename(&entry.destination_name);
                entry.reason = Some(format!("destination \"{}\" exists; renamed under collision policy: rename", entry.destination_name));
                entry.destination_name = renamed;
                entry.status = EntryStatus::Add;
            }
        },
    }
    entry
}

fn entry(surface: Surface, name: &str, category: &str, description: String) -> PreviewEntry {
    PreviewEntry {
        surface,
        source_name: name.to_string(),
        destination_name: name.to_string(),
        status: EntryStatus::Unsupported,
        source_category: category.to_string(),
        description,
        reason: None,
    }
}

fn unsupported(surface: Surface, name: &str, category: &str, description: String, reason: String) -> PreviewEntry {
    PreviewEntry { reason: Some(reason), ..entry(surface, name, category, description) }
}

// ───────────────────────────── 훅 후보 ─────────────────────────────

const CLAUDE_HOOK_EXTENSIONS: [&str; 6] = [".sh", ".bash", ".zsh", ".fish", ".ts", ".js"];

struct HookCandidate {
    phase: &'static str,
    file_name: String,
    file_path: String,
    tool_name: String,
    source_category: String,
}

/// 원본 `collectSourceHooks`.
fn collect_source_hooks(product: ImportProduct, config_dir: &str) -> (Vec<HookCandidate>, Vec<String>) {
    let mut candidates = Vec::new();
    let mut warnings = Vec::new();
    if product == ImportProduct::ClaudeCode {
        for phase in ["pre", "post"] {
            let dir = join(config_dir, &["hooks", phase]);
            for file_name in list_dir_names(&dir, false) {
                let Some(ext) = CLAUDE_HOOK_EXTENSIONS.iter().find(|e| file_name.ends_with(*e)) else {
                    warnings.push(format!("skipped {phase} hook \"{file_name}\": unsupported extension"));
                    continue;
                };
                candidates.push(HookCandidate {
                    phase,
                    file_path: join(&dir, &[&file_name]),
                    tool_name: file_name[..file_name.len() - ext.len()].to_string(),
                    file_name,
                    source_category: format!("hook file ({phase}/)"),
                });
            }
        }
        return (candidates, warnings);
    }
    let dir = join(config_dir, &["hooks"]);
    let re = Regex::new(r"^(pre|post)-(.+)\.(ts|js)$").expect("정규식");
    for file_name in list_dir_names(&dir, false) {
        let Some(caps) = re.captures(&file_name) else {
            warnings.push(format!("skipped hook \"{file_name}\": filename must follow the pre-<tool>.ts|js or post-<tool>.ts|js convention"));
            continue;
        };
        let phase = if &caps[1] == "pre" { "pre" } else { "post" };
        let tool_name = caps[2].to_string();
        candidates.push(HookCandidate {
            phase,
            file_path: join(&dir, &[&file_name]),
            tool_name,
            file_name,
            source_category: "hook file (flat)".to_string(),
        });
    }
    (candidates, warnings)
}

/// 원본 `normalizeToolMatcher`.
fn normalize_tool_matcher(tool: &str) -> Option<&str> {
    let normalized = js_trim(tool);
    if normalized.is_empty() || normalized == "." || normalized == ".." || normalized != tool {
        return None;
    }
    if normalized != "*" && normalized.contains(['/', '\\', '\0']) {
        return None;
    }
    Some(normalized)
}

/// node `path.extname`.
fn extname(p: &str) -> &str {
    let base = p.rsplit('/').next().unwrap_or(p);
    match base.rfind('.') {
        Some(0) | None => "",
        Some(i) => &base[i..],
    }
}

// ───────────────────────────── MCP 정규화(`mcp-compat.ts`) ─────────────────────────────

/// `tryParseJson`.
fn try_parse_json(text: &str) -> Option<Value> {
    serde_json::from_str(text).ok()
}

fn is_string_record(v: Option<&Value>) -> Option<&Map<String, Value>> {
    v.and_then(Value::as_object).filter(|m| m.values().all(Value::is_string))
}

/// 원본 `expandEnvVars`: `${NAME}`·`${NAME:-기본}`을 프로세스 환경으로 푼다.
fn expand_env_vars(value: &str) -> String {
    let re = Regex::new(r"\$\{([^}:]+)(?::-([^}]*))?\}").expect("정규식");
    re.replace_all(value, |caps: &regex::Captures| {
        let name = &caps[1];
        if let Ok(v) = std::env::var(name) {
            return v;
        }
        match caps.get(2) {
            Some(d) => d.as_str().to_string(),
            None => format!("${{{name}}}"),
        }
    })
    .into_owned()
}

/// 원본 `expandEnvVarsDeep`.
fn expand_env_vars_deep(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(expand_env_vars(s)),
        Value::Array(a) => Value::Array(a.iter().map(expand_env_vars_deep).collect()),
        Value::Object(m) => Value::Object(mcp_store::js_order(m.iter().map(|(k, v)| (k.clone(), expand_env_vars_deep(v))).collect())),
        other => other.clone(),
    }
}

/// 정규화된 MCP 서버(원본 `MCPServer`에서 가져오기가 쓰는 칸).
#[derive(Default, Clone)]
struct McpServer {
    name: String,
    transport: Option<String>,
    command: Option<String>,
    args: Option<Vec<String>>,
    env: Option<Map<String, Value>>,
    cwd: Option<String>,
    url: Option<String>,
    headers: Option<Map<String, Value>>,
    enabled: Option<bool>,
    autoload: Option<bool>,
    timeout: Option<Value>,
    sharing: Option<String>,
    no_inherit_env: Option<bool>,
}

fn string_args(v: Option<&Value>) -> Option<Vec<String>> {
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
}

fn str_of(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::to_string)
}

/// JS 숫자 하나(정수면 정수로 낸다 — `JSON.stringify`와 같게).
fn js_number(f: f64) -> Value {
    if f.fract() == 0.0 && f.abs() < 9.007_199_254_740_992e15 {
        Value::from(f as i64)
    } else {
        serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number)
    }
}

/// 원본 `normalizeClaudeMcpJson`.
fn normalize_claude_mcp_json(content: &str, source_path: &str) -> (Vec<McpServer>, Vec<String>) {
    let mut warnings = Vec::new();
    let json = try_parse_json(content);
    let Some(servers) = json.as_ref().and_then(|j| j.get("mcpServers")).and_then(Value::as_object) else {
        warnings.push(format!("Failed to parse MCP servers in {source_path}"));
        return (Vec::new(), warnings);
    };
    let servers = mcp_store::js_order(servers.clone());
    for name in servers.keys().filter(|n| PROTOTYPE_SENSITIVE.contains(&n.as_str())) {
        warnings.push(format!("Skipped unsafe MCP server name in {source_path}: {name}"));
    }
    let mut items = Vec::new();
    for (name, config) in &servers {
        if PROTOTYPE_SENSITIVE.contains(&name.as_str()) {
            continue;
        }
        let expanded = expand_env_vars_deep(config);
        let empty = Map::new();
        let c = expanded.as_object().unwrap_or(&empty);
        items.push(McpServer {
            name: name.clone(),
            enabled: c.get("enabled").and_then(Value::as_bool),
            autoload: c.get("autoload").and_then(Value::as_bool),
            sharing: str_of(c.get("sharing")).filter(|s| s == "per-session" || s == "shared"),
            timeout: c.get("timeout").and_then(Value::as_f64).map(js_number),
            command: str_of(c.get("command")),
            args: string_args(c.get("args")),
            env: is_string_record(c.get("env")).cloned(),
            no_inherit_env: c.get("noInheritEnv").and_then(Value::as_bool),
            cwd: str_of(c.get("cwd")),
            url: str_of(c.get("url")),
            headers: is_string_record(c.get("headers")).cloned(),
            transport: str_of(c.get("type")).filter(|t| t == "http" || t == "sse" || t == "stdio"),
        });
    }
    (items, warnings)
}

fn is_env_var_name(v: &str) -> bool {
    let mut chars = v.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// 원본 `extractCodexMcpServers`.
fn extract_codex_mcp_servers(toml: &Map<String, Value>, warnings: &mut Vec<String>, source_path: &str, omit_env_references: bool) -> Vec<McpServer> {
    let Some(servers) = toml.get("mcp_servers").and_then(Value::as_object) else { return Vec::new() };
    let mut out = Vec::new();
    let skip_reference = |warnings: &mut Vec<String>, var: &str, name: &str| {
        warnings.push(format!(
            "skipped project-scope environment reference {var} for \"{name}\" in {source_path} so a later load cannot expand a host value"
        ));
    };
    for (name, config) in &mcp_store::js_order(servers.clone()) {
        if PROTOTYPE_SENSITIVE.contains(&name.as_str()) {
            continue;
        }
        let empty = Map::new();
        let c = config.as_object().unwrap_or(&empty);
        let mut server = McpServer {
            name: name.clone(),
            command: str_of(c.get("command")),
            args: string_args(c.get("args")),
            url: str_of(c.get("url")),
            cwd: str_of(c.get("cwd")),
            ..Default::default()
        };
        let mut env = is_string_record(c.get("env")).cloned().unwrap_or_default();
        match c.get("env_vars") {
            None => {}
            Some(Value::Array(entries)) => {
                for e in entries {
                    let parsed = match e {
                        Value::String(s) if is_env_var_name(s) => Some((s.clone(), None)),
                        Value::Object(m) => match m.get("name").and_then(Value::as_str) {
                            Some(n) if is_env_var_name(n) => Some((n.to_string(), m.get("source").and_then(Value::as_str).map(str::to_string))),
                            _ => None,
                        },
                        _ => None,
                    };
                    let Some((var, source)) = parsed else {
                        warnings.push(format!("skipped env_vars entry for \"{name}\" in {source_path} because it is not an environment variable name"));
                        continue;
                    };
                    if let Some(source) = source.filter(|s| s != "local") {
                        warnings.push(format!(
                            "skipped env_vars entry {var} for \"{name}\" in {source_path} because source \"{source}\" is not executed locally"
                        ));
                        continue;
                    }
                    if env.contains_key(&var) {
                        warnings.push(format!("kept static env {var} for \"{name}\" in {source_path} and did not read the environment"));
                        continue;
                    }
                    if omit_env_references {
                        skip_reference(warnings, &var, name);
                        continue;
                    }
                    env.insert(var.clone(), Value::String(format!("${{{var}}}")));
                }
            }
            Some(_) => warnings.push(format!(
                "skipped env_vars for \"{name}\" in {source_path} because it is not a list of environment variable names"
            )),
        }
        if !env.is_empty() {
            server.env = Some(env);
        }
        let mut headers = is_string_record(c.get("http_headers")).cloned().unwrap_or_default();
        match c.get("env_http_headers") {
            None => {}
            Some(Value::Object(m)) => {
                for (header, var) in &mcp_store::js_order(m.clone()) {
                    let Some(var) = var.as_str().filter(|v| is_env_var_name(v)) else {
                        warnings.push(format!(
                            "skipped env_http_headers entry for \"{name}\" in {source_path} because its value is not an environment variable name"
                        ));
                        continue;
                    };
                    if headers.contains_key(header) {
                        warnings.push(format!("kept static header {header} for \"{name}\" in {source_path} and did not read {var}"));
                        continue;
                    }
                    if omit_env_references {
                        skip_reference(warnings, var, name);
                        continue;
                    }
                    headers.insert(header.clone(), Value::String(format!("${{{var}}}")));
                }
            }
            Some(_) => warnings.push(format!(
                "skipped env_http_headers for \"{name}\" in {source_path} because it is not a table of environment variable names"
            )),
        }
        if let Some(bearer) = c.get("bearer_token_env_var") {
            match bearer.as_str().filter(|v| is_env_var_name(v)) {
                None => warnings.push(format!(
                    "skipped bearer_token_env_var for \"{name}\" in {source_path} because it is not an environment variable name"
                )),
                Some(var) if headers.contains_key("Authorization") => warnings.push(format!(
                    "kept static Authorization for \"{name}\" in {source_path} and did not read bearer_token_env_var {var}"
                )),
                Some(var) if omit_env_references => skip_reference(warnings, var, name),
                Some(var) => {
                    headers.insert("Authorization".to_string(), Value::String(format!("Bearer ${{{var}}}")));
                }
            }
        }
        if !headers.is_empty() {
            server.headers = Some(headers);
        }
        // 원본은 `server.url`/`server.command`의 참거짓으로 고른다(빈 문자열은 거짓).
        if server.url.as_deref().is_some_and(|u| !u.is_empty()) {
            server.transport = Some("http".to_string());
        } else if server.command.as_deref().is_some_and(|c| !c.is_empty()) {
            server.transport = Some("stdio".to_string());
        }
        if let Some(t) = c.get("tool_timeout_sec").and_then(Value::as_f64).filter(|t| *t > 0.0) {
            server.timeout = Some(js_number(t * 1000.0));
        }
        out.push(server);
    }
    out
}

/// 원본 `normalizeCodexMcpToml`.
fn normalize_codex_mcp_toml(content: &str, source_path: &str, omit_env_references: bool) -> (Vec<McpServer>, Vec<String>) {
    let mut warnings = Vec::new();
    let Some(parsed) = parse_toml(content) else {
        warnings.push(format!("Failed to parse TOML in {source_path}"));
        return (Vec::new(), warnings);
    };
    if let Some(servers) = parsed.get("mcp_servers").and_then(Value::as_object) {
        for name in mcp_store::js_order(servers.clone()).keys().filter(|n| PROTOTYPE_SENSITIVE.contains(&n.as_str())) {
            warnings.push(format!("Skipped unsafe MCP server name in {source_path}: {name}"));
        }
    }
    let items = extract_codex_mcp_servers(&parsed, &mut warnings, source_path, omit_env_references);
    (items, warnings)
}

fn parse_toml(content: &str) -> Option<Map<String, Value>> {
    let table = content.parse::<toml::Table>().ok()?;
    match migrate::adapters::toml_to_json(toml::Value::Table(table)) {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

/// 원본 `mcpCapability.validate`(문자열의 참거짓은 JS와 같게 빈 문자열을 거짓으로 본다).
fn validate_mcp_compat_server(server: &McpServer) -> Option<&'static str> {
    let truthy = |s: &Option<String>| s.as_deref().is_some_and(|v| !v.is_empty());
    if server.name.is_empty() {
        return Some("Missing server name");
    }
    if !truthy(&server.command) && !truthy(&server.url) {
        return Some("Must have command or url");
    }
    match server.transport.as_deref() {
        Some("stdio") if !truthy(&server.command) => Some("stdio transport requires command field"),
        Some("http" | "sse") if !truthy(&server.url) => Some("http/sse transport requires url field"),
        _ => None,
    }
}

/// 원본 `toMCPServerConfig`.
fn to_mcp_server_config(s: &McpServer) -> Map<String, Value> {
    let mut c = Map::new();
    if let Some(t) = s.transport.as_ref().filter(|t| !t.is_empty()) {
        c.insert("type".into(), Value::String(t.clone()));
    }
    if let Some(v) = &s.command {
        c.insert("command".into(), Value::String(v.clone()));
    }
    if let Some(v) = &s.args {
        c.insert("args".into(), Value::Array(v.iter().cloned().map(Value::String).collect()));
    }
    if let Some(v) = &s.env {
        c.insert("env".into(), Value::Object(v.clone()));
    }
    if let Some(v) = &s.cwd {
        c.insert("cwd".into(), Value::String(v.clone()));
    }
    if let Some(v) = &s.url {
        c.insert("url".into(), Value::String(v.clone()));
    }
    if let Some(v) = &s.headers {
        c.insert("headers".into(), Value::Object(v.clone()));
    }
    if let Some(v) = s.enabled {
        c.insert("enabled".into(), Value::Bool(v));
    }
    if let Some(v) = s.autoload {
        c.insert("autoload".into(), Value::Bool(v));
    }
    if let Some(v) = &s.timeout {
        c.insert("timeout".into(), v.clone());
    }
    if let Some(v) = &s.sharing {
        c.insert("sharing".into(), Value::String(v.clone()));
    }
    if let Some(v) = s.no_inherit_env {
        c.insert("noInheritEnv".into(), Value::Bool(v));
    }
    c
}

/// 원본 `nestedAuthServerNames`.
fn nested_auth_server_names(product: ImportProduct, content: &str) -> HashSet<String> {
    let parsed = match product {
        ImportProduct::ClaudeCode => try_parse_json(content).and_then(|v| v.get("mcpServers").cloned()),
        ImportProduct::Codex => parse_toml(content).and_then(|m| m.get("mcp_servers").cloned()),
    };
    let Some(Value::Object(servers)) = parsed else { return HashSet::new() };
    servers
        .iter()
        .filter(|(_, v)| v.as_object().is_some_and(|m| m.contains_key("auth") || m.contains_key("oauth")))
        .map(|(k, _)| k.clone())
        .collect()
}

/// 원본 `readDestinationMcpState`: `Ok(서버들)` 또는 쓸 수 없는 사유.
fn read_destination_mcp_state(mcp_config_path: &str) -> Result<Map<String, Value>, String> {
    let text = match read_structured(mcp_config_path) {
        Read::Absent => return Ok(Map::new()),
        Read::Error(message) => return Err(message),
        Read::Value(text) => text,
    };
    let Some(Value::Object(json)) = try_parse_json(&text) else {
        return Err(format!("destination {mcp_config_path} is malformed; MCP entries cannot be imported"));
    };
    match json.get("mcpServers") {
        None => Ok(Map::new()),
        Some(Value::Object(m)) => Ok(mcp_store::js_order(m.clone())),
        Some(_) => Err(format!("destination {mcp_config_path} has a non-object mcpServers value; MCP entries cannot be imported")),
    }
}

// ───────────────────────────── 미리보기 ─────────────────────────────

/// 원본 `buildImportPreview`: 고른 출처를 읽어 정규화하고, 가린 미리보기와 적용 계획을 만든다. 쓰지 않는다.
pub fn build_import_preview(options: &PreviewOptions, cwd: &Path, home: &Path, agent_dir: &Path) -> Plan {
    let surfaces = &options.surfaces;
    let destination = resolve_scope_paths(options.destination_scope, cwd, agent_dir);
    let cwd_s = migrate::normalize(&cwd.to_string_lossy());
    let home_s = migrate::normalize(&home.to_string_lossy());
    let mut entries: Vec<PreviewEntry> = Vec::new();
    let mut payloads: Vec<Option<Payload>> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    if surfaces.contains(&Surface::Hooks) && options.destination_scope == Scope::Project {
        warnings.push(
            "Project-scope hooks are stored-only: ordinary sessions do not load repository hook modules. Import hooks into Global .gjc or configure an explicit hook path to activate them."
                .to_string(),
        );
    }
    let source_label = format!("{} {}", options.product.label(), options.source_scope.label());
    let mut push = |entry: PreviewEntry, payload: Option<Payload>| {
        entries.push(entry);
        payloads.push(payload);
    };

    if surfaces.contains(&Surface::Skills) {
        let sources = list_convention_skill_import_sources(cwd, home, options.product == ImportProduct::ClaudeCode);
        let want = if options.source_scope == SourceScope::Project { Level::Project } else { Level::User };
        let mut taken: HashSet<String> = list_dir_names(&destination.skills_dir, true).into_iter().collect();
        for source in sources.into_iter().filter(|s| s.scope == want) {
            let slug = source.name.as_str();
            let describe = format!("import skill \"{slug}\"");
            if CANONICAL_WORKFLOW_SKILLS.contains(&slug) {
                push(
                    unsupported(
                        Surface::Skills,
                        slug,
                        "skill directory",
                        describe,
                        "protected bundled GJC workflow skill name; foreign copies cannot override bundled authority".into(),
                    ),
                    None,
                );
                continue;
            }
            if !is_safe_name(slug) {
                push(
                    unsupported(
                        Surface::Skills,
                        slug,
                        "skill directory",
                        describe,
                        "unsafe skill name (path separators, control characters, or traversal segments are not allowed)".into(),
                    ),
                    None,
                );
                continue;
            }
            let source_path = source.path.to_string_lossy().into_owned();
            let raw = match read_structured(&source_path) {
                Read::Value(text) => text,
                Read::Error(message) => {
                    push(unsupported(Surface::Skills, slug, "skill directory", describe, message), None);
                    continue;
                }
                Read::Absent => {
                    push(unsupported(Surface::Skills, slug, "skill directory", describe, format!("no SKILL.md content at {source_path}")), None);
                    continue;
                }
            };
            let content = with_import_provenance(&raw, options.product);
            let parsed = parse_frontmatter(&content);
            let description = parsed.frontmatter.get("description").and_then(Value::as_str).map(js_trim).unwrap_or("");
            if description.is_empty() {
                push(
                    unsupported(Surface::Skills, slug, "skill directory", describe, "skill frontmatter must include a non-empty description".into()),
                    None,
                );
                continue;
            }
            let existing = read_structured(&join(&destination.skills_dir, &[slug, "SKILL.md"]));
            let base = PreviewEntry {
                status: EntryStatus::Add,
                ..entry(Surface::Skills, slug, "skill directory", format!("import skill \"{slug}\" into {}", destination.skills_dir))
            };
            let e = apply_collision(base, &existing, Some(&content), options.collision_policy, |b| renamed_destination(b, |n| taken.contains(n)));
            taken.insert(e.destination_name.clone());
            let mut destination_content = content.clone();
            if e.destination_name != slug {
                let mut fm = parsed.frontmatter.clone();
                fm.insert("name".to_string(), Value::String(e.destination_name.clone()));
                destination_content = yaml_document(fm, &parsed.body);
            }
            let slug_out = e.destination_name.clone();
            push(e, Some(Payload::Skill { slug: slug_out, content: destination_content }));
        }
    }

    if surfaces.contains(&Surface::Hooks) {
        let config_dir = source_config_dir(options.product, options.source_scope, &cwd_s, &home_s);
        let (candidates, hook_warnings) = collect_source_hooks(options.product, &config_dir);
        for w in hook_warnings {
            warnings.push(format!("{source_label} hooks: {w}"));
        }
        let mut taken: HashSet<String> = HashSet::new();
        for phase in ["pre", "post"] {
            for f in list_dir_names(&join(&destination.hooks_dir, &[phase]), false) {
                taken.insert(format!("{phase}/{f}"));
            }
        }
        for c in candidates {
            let canonical = if options.product == ImportProduct::Codex {
                format!("{}{}", c.tool_name, extname(&c.file_name))
            } else {
                c.file_name.clone()
            };
            let rel_dest = format!("{}/{canonical}", c.phase);
            let describe = format!("{} hook for {}", c.phase, c.tool_name);
            if normalize_tool_matcher(&c.tool_name).is_none() {
                let reason = format!(
                    "invalid_tool_matcher: Invalid tool matcher \"{}\"; matchers are case-sensitive logical names or \"*\", never paths.",
                    c.tool_name
                );
                push(unsupported(Surface::Hooks, &rel_dest, &c.source_category, describe, reason), None);
                continue;
            }
            let content = match read_structured(&c.file_path) {
                Read::Value(text) => text,
                Read::Error(message) => {
                    push(unsupported(Surface::Hooks, &rel_dest, &c.source_category, describe, message), None);
                    continue;
                }
                Read::Absent => {
                    push(unsupported(Surface::Hooks, &rel_dest, &c.source_category, describe, format!("no hook content at {}", c.file_path)), None);
                    continue;
                }
            };
            let existing = read_structured(&join(&destination.hooks_dir, &[c.phase, &canonical]));
            let runtime_event = if c.phase == "pre" { "tool_call" } else { "tool_result" };
            let base = PreviewEntry {
                status: EntryStatus::Add,
                ..entry(Surface::Hooks, &rel_dest, &c.source_category, format!("{describe} ({runtime_event})"))
            };
            let phase = c.phase;
            let e = apply_collision(base, &existing, Some(&content), options.collision_policy, |b| {
                let ext = extname(b);
                let stem = &b[phase.len() + 1..b.len() - ext.len()];
                let renamed = renamed_destination(stem, |n| taken.contains(&format!("{phase}/{n}{ext}")));
                format!("{phase}/{renamed}{ext}")
            });
            taken.insert(e.destination_name.clone());
            let file_name = e.destination_name[phase.len() + 1..].to_string();
            push(e, Some(Payload::Hook { phase, file_name, content }));
        }
    }

    if surfaces.contains(&Surface::Mcps) {
        let source_path = match (options.product, options.source_scope) {
            (ImportProduct::ClaudeCode, SourceScope::Project) => join(&cwd_s, &[".mcp.json"]),
            (ImportProduct::ClaudeCode, SourceScope::User) => join(&home_s, &[".claude.json"]),
            (ImportProduct::Codex, scope) => join(&source_config_dir(ImportProduct::Codex, scope, &cwd_s, &home_s), &["config.toml"]),
        };
        let read = read_structured(&source_path);
        if let Read::Error(message) = &read {
            warnings.push(format!("{source_label} MCPs: {message}"));
        }
        let (items, mcp_warnings) = match &read {
            Read::Value(text) => match options.product {
                ImportProduct::ClaudeCode => normalize_claude_mcp_json(text, &source_path),
                ImportProduct::Codex => normalize_codex_mcp_toml(text, &source_path, options.destination_scope == Scope::Project),
            },
            _ => (Vec::new(), Vec::new()),
        };
        for w in mcp_warnings {
            warnings.push(format!("{source_label} MCPs: {w}"));
        }
        let nested_auth = match &read {
            Read::Value(text) => nested_auth_server_names(options.product, text),
            _ => HashSet::new(),
        };
        if !items.is_empty() {
            let dest_state = read_destination_mcp_state(&destination.mcp_config_path);
            if let Err(message) = &dest_state {
                warnings.push(message.clone());
            }
            let existing_servers = dest_state.as_ref().cloned().unwrap_or_default();
            let mut taken: HashSet<String> = existing_servers.keys().cloned().collect();
            for server in items {
                let name = server.name.as_str();
                if nested_auth.contains(name) {
                    push(
                        unsupported(
                            Surface::Mcps,
                            name,
                            "MCP server entry",
                            format!("MCP server \"{name}\" (credentials redacted)"),
                            "nested auth/oauth configuration is not supported by the canonical GJC MCP contract; import was skipped to avoid dropping credentials".into(),
                        ),
                        None,
                    );
                    continue;
                }
                let invalid = if !is_safe_name(name) {
                    Some("unsafe MCP server name (path separators, control characters, or traversal segments are not allowed)".to_string())
                } else {
                    validate_mcp_compat_server(&server).map(str::to_string)
                };
                if invalid.is_some() || dest_state.is_err() {
                    let reason = invalid.unwrap_or_else(|| dest_state.as_ref().err().cloned().unwrap_or_default());
                    push(unsupported(Surface::Mcps, name, "MCP server entry", format!("MCP server \"{name}\""), reason), None);
                    continue;
                }
                let config = to_mcp_server_config(&server);
                let mut secret_keys: Vec<String> = Vec::new();
                if let Some(Value::Object(env)) = config.get("env") {
                    secret_keys.extend(mcp_store::js_order(env.clone()).keys().map(|k| format!("env:{k}")));
                }
                if let Some(Value::Object(headers)) = config.get("headers") {
                    secret_keys.extend(mcp_store::js_order(headers.clone()).keys().map(|k| format!("header:{k}")));
                }
                let description = match config.get("command") {
                    Some(Value::String(_)) => format!("stdio MCP \"{name}\" (command redacted)"),
                    _ => format!("{} MCP \"{name}\" (endpoint redacted)", config.get("type").and_then(Value::as_str).unwrap_or("http")),
                };
                let existing = match existing_servers.get(name) {
                    None => Read::Absent,
                    Some(v) => Read::Value(v.to_string()),
                };
                let config_json = Value::Object(config.clone()).to_string();
                let base = PreviewEntry { status: EntryStatus::Add, ..entry(Surface::Mcps, name, "MCP server entry", description) };
                let mut e = apply_collision(base, &existing, Some(&config_json), options.collision_policy, |b| renamed_destination(b, |n| taken.contains(n)));
                taken.insert(e.destination_name.clone());
                if !secret_keys.is_empty() && matches!(e.status, EntryStatus::Add | EntryStatus::Overwrite) {
                    let prefix = e.reason.as_ref().map_or(String::new(), |r| format!("{r}; "));
                    e.reason = Some(format!("{prefix}secret values hidden in preview (keys: {})", secret_keys.join(", ")));
                }
                let dest_name = e.destination_name.clone();
                push(e, Some(Payload::Mcp { name: dest_name, config }));
            }
        }
    }

    Plan {
        preview: ImportPreview {
            product: options.product,
            source_scope: options.source_scope,
            destination_scope: options.destination_scope,
            surfaces: surfaces.clone(),
            entries,
            warnings,
        },
        payloads,
    }
}

// ───────────────────────────── 적용 ─────────────────────────────

/// 원본 `findSymlinkedAncestor`: 루트와 대상 부모까지의 기존 구성 요소 중 처음 만난 링크(범위 밖이면 루트).
fn find_symlinked_ancestor(root: &str, target: &str) -> Result<Option<String>, String> {
    let rel = relative(root, &dirname(target));
    if rel.starts_with("..") || rel.starts_with('/') {
        return Ok(Some(root.to_string()));
    }
    let lstat = |p: &str| -> Result<Option<bool>, String> {
        match std::fs::symlink_metadata(p) {
            Ok(m) => Ok(Some(m.file_type().is_symlink())),
            Err(e) if migrate::is_enoent(&e) => Ok(None),
            Err(e) => Err(io_message(&e, "lstat", p)),
        }
    };
    let mut current = root.to_string();
    match lstat(&current)? {
        None => return Ok(None),
        Some(true) => return Ok(Some(current)),
        Some(false) => {}
    }
    for seg in rel.split('/').filter(|s| !s.is_empty()) {
        current = join(&current, &[seg]);
        match lstat(&current)? {
            None => return Ok(None),
            Some(true) => return Ok(Some(current)),
            Some(false) => {}
        }
    }
    Ok(None)
}

/// 원본 `sweepStagingTemps`.
fn sweep_staging_temps(dir: &str) {
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.is_dir() => {}
        _ => return,
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.contains(".gjc-import-") && name.ends_with(".tmp") {
            let _ = std::fs::remove_file(join(dir, &[&name]));
        }
    }
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn cstr(s: &str) -> CString {
    CString::new(s).unwrap_or_default()
}

const DIR_FLAGS: i32 = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
const READ_FLAGS: i32 = libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC;
const WRITE_FLAGS: i32 = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;

fn symlink_refusal(location: &str) -> String {
    format!("refusing to write through symlinked ancestor: {location}")
}

/// 원본 `importDestinationShapeAllowed`.
fn destination_shape_allowed(root: &str, target: &str) -> bool {
    let rel = relative(root, &dirname(target));
    if rel.starts_with("..") || rel.starts_with('/') {
        return false;
    }
    rel.split('/').filter(|s| !s.is_empty()).chain(std::iter::once(basename(target).as_str())).all(is_safe_name)
}

fn fstat(fd: i32) -> Option<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    (unsafe { libc::fstat(fd, &mut st) } == 0).then_some(st)
}

/// 원본 `PinnedDestination`: 마지막 부모 디렉터리 기술자만 쥔다.
struct Pin {
    parent: OwnedFd,
    parent_path: String,
    name: String,
}

/// 원본 `pinImportParent`: 루트에서 openat/mkdirat로 내려가 부모 기술자를 묶는다.
fn pin_import_parent(root: &str, target: &str) -> Result<Pin, String> {
    if !destination_shape_allowed(root, target) {
        return Err(format!("refusing unsafe import destination: {target}"));
    }
    let rel = relative(root, &dirname(target));
    let raw = unsafe { libc::open(cstr(root).as_ptr(), DIR_FLAGS) };
    if raw < 0 {
        let err = std::io::Error::last_os_error();
        return Err(match err.raw_os_error() {
            Some(libc::ELOOP | libc::ENOTDIR) => symlink_refusal(root),
            _ => io_message(&err, "open", root),
        });
    }
    let mut parent = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut cursor = root.to_string();
    for seg in rel.split('/').filter(|s| !s.is_empty()) {
        cursor = join(&cursor, &[seg]);
        let name = cstr(seg);
        let mut fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), DIR_FLAGS, 0) };
        if fd < 0 && errno() == libc::ENOENT {
            if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } < 0 && errno() != libc::EEXIST {
                return Err(format!("cannot create import directory {cursor}: errno {}", errno()));
            }
            fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), DIR_FLAGS, 0) };
        }
        if fd < 0 {
            let err = errno();
            if err == libc::ELOOP || err == libc::ENOTDIR {
                return Err(symlink_refusal(&cursor));
            }
            return Err(format!("cannot open import directory {cursor}: errno {err}"));
        }
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        let is_dir = fstat(fd).is_some_and(|st| st.st_mode & libc::S_IFMT == libc::S_IFDIR);
        if !is_dir {
            return Err(symlink_refusal(&cursor));
        }
        parent = owned;
    }
    let parent_path = dirname(target);
    let named = std::fs::symlink_metadata(&parent_path).map_err(|e| io_message(&e, "lstat", &parent_path))?;
    let opened = fstat(parent.as_raw_fd()).ok_or_else(|| symlink_refusal(&parent_path))?;
    if named.file_type().is_symlink() || !named.is_dir() || named.dev() != opened.st_dev || named.ino() != opened.st_ino {
        return Err(symlink_refusal(&parent_path));
    }
    Ok(Pin { parent, parent_path, name: basename(target) })
}

/// 원본 `readRegularAt`.
fn read_regular_at(parent: i32, name: &str, lexical: &str) -> Result<Option<String>, String> {
    let fd = unsafe { libc::openat(parent, cstr(name).as_ptr(), READ_FLAGS, 0) };
    if fd < 0 {
        let err = errno();
        if err == libc::ENOENT {
            return Ok(None);
        }
        if err == libc::ELOOP || err == libc::ENOTDIR {
            return Err(format!("refusing to write through symlink: {lexical}"));
        }
        return Err(format!("cannot read {lexical}: errno {err}"));
    }
    let file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let meta = file.metadata().map_err(|e| io_message(&e, "fstat", lexical))?;
    if !meta.is_file() {
        return Err(format!("not a regular file: {lexical}"));
    }
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut &file, &mut bytes).map_err(|e| io_message(&e, "read", lexical))?;
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

/// 원본 `writeRegularAt`: 같은 폴더의 임시 파일(0600, 새로 만들기)에 쓰고 `renameat`로 낸다.
fn write_regular_at(parent: i32, name: &str, content: &str, index: usize, lexical: &str) -> Result<(), String> {
    let tmp = format!(".gjc-import-{}-{index}-{name}.tmp", std::process::id());
    let tmp_c = cstr(&tmp);
    let fd = unsafe { libc::openat(parent, tmp_c.as_ptr(), WRITE_FLAGS, 0o600 as libc::c_uint) };
    if fd < 0 {
        return Err(format!("cannot stage import file {lexical}: errno {}", errno()));
    }
    {
        let file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        std::io::Write::write_all(&mut &file, content.as_bytes()).map_err(|e| io_message(&e, "write", lexical))?;
        unsafe { libc::fchmod(fd, 0o600) };
    }
    if unsafe { libc::renameat(parent, tmp_c.as_ptr(), parent, cstr(name).as_ptr()) } < 0 {
        let err = errno();
        unsafe { libc::unlinkat(parent, tmp_c.as_ptr(), 0) };
        return Err(format!("cannot publish import file {lexical}: errno {err}"));
    }
    Ok(())
}

/// 원본 `assertPinnedParentStillAt`.
fn assert_pinned_parent_still_at(parent: i32, lexical_parent: &str, lexical: &str) -> Result<(), String> {
    let fail = || format!("post-import verification failed: {lexical} was not persisted");
    let named = std::fs::symlink_metadata(lexical_parent).map_err(|_| fail())?;
    let opened = fstat(parent).ok_or_else(fail)?;
    if named.file_type().is_symlink() || !named.is_dir() || named.dev() != opened.st_dev || named.ino() != opened.st_ino {
        return Err(fail());
    }
    let leaf = std::fs::symlink_metadata(lexical).map_err(|_| fail())?;
    if leaf.file_type().is_symlink() || !leaf.is_file() {
        return Err(fail());
    }
    Ok(())
}

/// 원본 `restoreRegularAt`.
fn restore_regular_at(parent: i32, name: &str, previous: Option<&str>, lexical: &str) -> Result<(), String> {
    match previous {
        None => {
            if unsafe { libc::unlinkat(parent, cstr(name).as_ptr(), 0) } < 0 && errno() != libc::ENOENT {
                return Err(format!("cannot remove {lexical}: errno {}", errno()));
            }
            Ok(())
        }
        Some(content) => write_regular_at(parent, name, content, 1_000_000 + std::process::id() as usize, lexical),
    }
}

struct Snapshot {
    path: String,
    previous: Option<String>,
    /// 묶인 부모(`pins` 안의 위치)와 파일 이름. MCP 설정은 없다.
    pinned: Option<(usize, String)>,
}

/// 원본 `applyImport`: 사전 검증 → 게시 → 확인 → (실패 시) 되돌리기.
pub fn apply_import(plan: &Plan, cwd: &Path, agent_dir: &Path) -> ImportResult {
    let preview = &plan.preview;
    let destination = resolve_scope_paths(preview.destination_scope, cwd, agent_dir);
    let mut results: Vec<ResultEntry> = Vec::new();
    let result_of = |e: &PreviewEntry, outcome: Outcome, reason: Option<String>| ResultEntry {
        surface: e.surface,
        source_name: e.source_name.clone(),
        destination_name: e.destination_name.clone(),
        outcome,
        reason,
    };
    let mut writable: Vec<(&PreviewEntry, &Payload)> = Vec::new();
    for (index, e) in preview.entries.iter().enumerate() {
        if matches!(e.status, EntryStatus::Conflict | EntryStatus::Unsupported) {
            let reason = e.reason.clone().or_else(|| (e.status == EntryStatus::Unsupported).then(|| "unsupported semantics".to_string()));
            results.push(result_of(e, Outcome::Skipped, reason));
            continue;
        }
        match plan.payloads.get(index).and_then(Option::as_ref) {
            Some(p) => writable.push((e, p)),
            None => results.push(result_of(e, Outcome::Failed, Some("internal error: writable preview entry has no plan payload".into()))),
        }
    }
    let fail_all = |mut results: Vec<ResultEntry>, reason: String| -> ImportResult {
        for (e, _) in &writable {
            results.push(result_of(e, Outcome::Failed, Some(reason.clone())));
        }
        ImportResult { entries: results, ok: false }
    };

    // 1단계: 사전 검증.
    let mut file_writes: Vec<(String, String)> = Vec::new();
    let mut mcp_writes: Vec<(&PreviewEntry, String, Map<String, Value>)> = Vec::new();
    for (e, payload) in &writable {
        let (target, content, label) = match payload {
            Payload::Skill { slug, content } => {
                if !is_safe_name(slug) {
                    return fail_all(results, format!("refusing unsafe skill destination name: {slug}"));
                }
                let target = join(&destination.skills_dir, &[slug, "SKILL.md"]);
                let rel = relative(&destination.skills_dir, &target);
                if rel.starts_with("..") || rel.starts_with('/') {
                    return fail_all(results, format!("refusing skill destination outside {}: {slug}", destination.skills_dir));
                }
                (target, content, format!("skill \"{slug}\""))
            }
            Payload::Hook { phase, file_name, content } => {
                if !is_safe_name(file_name) {
                    return fail_all(results, format!("refusing unsafe hook destination name: {file_name}"));
                }
                let target = join(&destination.hooks_dir, &[phase, file_name]);
                let rel = relative(&destination.hooks_dir, &target);
                if rel.starts_with("..") || rel.starts_with('/') {
                    return fail_all(results, format!("refusing hook destination outside {}: {file_name}", destination.hooks_dir));
                }
                (target, content, format!("hook \"{phase}/{file_name}\""))
            }
            Payload::Mcp { name, config } => {
                mcp_writes.push((e, name.clone(), config.clone()));
                continue;
            }
        };
            match find_symlinked_ancestor(&destination.root, &target) {
            Err(message) => return fail_all(results, format!("cannot validate destination ancestors: {message}")),
            Ok(Some(link)) => return fail_all(results, symlink_refusal(&link)),
            Ok(None) => {}
        }
        match read_structured(&target) {
            Read::Error(message) => return fail_all(results, message),
            Read::Value(existing) if e.status != EntryStatus::Overwrite && &existing != content => {
                return fail_all(results, format!("destination changed since preview for {label}; rebuild the preview instead of overwriting silently"));
            }
            _ => {}
        }
        file_writes.push((target, content.clone()));
    }

    let mut mcp_config: Option<Map<String, Value>> = None;
    if !mcp_writes.is_empty() {
        match find_symlinked_ancestor(&destination.root, &destination.mcp_config_path) {
            Err(message) => return fail_all(results, format!("cannot validate MCP destination ancestors: {message}")),
            Ok(Some(link)) => return fail_all(results, format!("refusing to write MCP config through symlinked ancestor: {link}")),
            Ok(None) => {}
        }
        let servers = match read_destination_mcp_state(&destination.mcp_config_path) {
            Ok(s) => s,
            Err(message) => return fail_all(results, message),
        };
        mcp_config = Some(match read_structured(&destination.mcp_config_path) {
            Read::Value(text) => match try_parse_json(&text) {
                Some(Value::Object(m)) => mcp_store::js_order(m),
                _ => Map::new(),
            },
            _ => {
                let mut m = Map::new();
                m.insert("mcpServers".into(), Value::Object(Map::new()));
                m
            }
        });
        for (e, name, config) in &mcp_writes {
            if !is_safe_name(name) {
                return fail_all(results, format!("refusing unsafe MCP destination name: {name}"));
            }
            if let Some(existing) = servers.get(name)
                && e.status != EntryStatus::Overwrite
                && existing.to_string() != Value::Object(config.clone()).to_string()
            {
                return fail_all(results, format!("destination changed since preview for MCP \"{name}\"; rebuild the preview instead of overwriting silently"));
            }
        }
    }

    // 2단계: 게시.
    let mut snapshots: Vec<Snapshot> = Vec::new();
    let mut pins: Vec<Pin> = Vec::new();
    sweep_staging_temps(&destination.skills_dir);
    sweep_staging_temps(&destination.hooks_dir);
    let outcome: Result<(), String> = (|| {
        if !file_writes.is_empty() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&destination.root)
                .map_err(|e| io_message(&e, "mkdir", &destination.root))?;
            for (path, _) in &file_writes {
                let parent = dirname(path);
                if pins.iter().any(|p| p.parent_path == parent) {
                    continue;
                }
                if pins.len() >= MAX_PINNED_IMPORT_PARENTS {
                    return Err(format!("import batch exceeds the limit of {MAX_PINNED_IMPORT_PARENTS} distinct destination directories"));
                }
                pins.push(pin_import_parent(&destination.root, path)?);
            }
        }
        for (index, (path, content)) in file_writes.iter().enumerate() {
            let parent = dirname(path);
            let pin_index = pins.iter().position(|p| p.parent_path == parent).ok_or_else(|| format!("cannot pin import destination directory: {parent}"))?;
            let pin = &pins[pin_index];
            // 원본은 부모마다 처음 묶은 대상의 이름(`pin.name`)으로 읽고 쓴다. 같은 폴더에 둘째 파일이 오면
            // 첫 파일 자리에 덮어써 확인 단계에서 실패하고 되돌린다(원본과 같게 둔다).
            let name = pin.name.clone();
            let previous = read_regular_at(pin.parent.as_raw_fd(), &name, path)?;
            write_regular_at(pin.parent.as_raw_fd(), &name, content, index, path)?;
            snapshots.push(Snapshot { path: path.clone(), previous, pinned: Some((pin_index, name)) });
        }
        if let Some(config) = &mcp_config {
            let path = &destination.mcp_config_path;
            if let Some(link) = find_symlinked_ancestor(&destination.root, path)? {
                return Err(format!("refusing to write MCP config through symlinked ancestor: {link}"));
            }
            if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(format!("refusing to write through symlinked MCP config: {path}"));
            }
            let previous = match read_structured(path) {
                Read::Value(text) => Some(text),
                _ => None,
            };
            snapshots.push(Snapshot { path: path.clone(), previous, pinned: None });
            let mut servers = match config.get("mcpServers") {
                Some(Value::Object(m)) => mcp_store::js_order(m.clone()),
                _ => Map::new(),
            };
            for (_, name, server) in &mcp_writes {
                servers.insert(name.clone(), Value::Object(server.clone()));
            }
            let mut next = config.clone();
            next.insert("mcpServers".into(), Value::Object(mcp_store::js_order(servers)));
            mcp_store::write_config(Path::new(path), &next)?;
        }

        // 3단계: 확인(거래 안).
        for (path, content) in &file_writes {
            let persisted = match snapshots.iter().find(|s| &s.path == path).and_then(|s| s.pinned.as_ref()) {
                Some((pin_index, name)) => {
                    let pin = &pins[*pin_index];
                    assert_pinned_parent_still_at(pin.parent.as_raw_fd(), &pin.parent_path, path)?;
                    let persisted = read_regular_at(pin.parent.as_raw_fd(), name, path)?;
                    assert_pinned_parent_still_at(pin.parent.as_raw_fd(), &pin.parent_path, path)?;
                    persisted
                }
                None => match read_structured(path) {
                    Read::Value(text) => Some(text),
                    _ => None,
                },
            };
            if persisted.as_deref() != Some(content.as_str()) {
                return Err(format!("post-import verification failed: {path} was not persisted"));
            }
        }
        if !mcp_writes.is_empty() {
            let persisted = mcp_store::read_config(Path::new(&destination.mcp_config_path)).ok();
            for (_, name, _) in &mcp_writes {
                let present = persisted.as_ref().and_then(|c| c.get("mcpServers")).and_then(|s| s.get(name)).is_some_and(|v| !v.is_null());
                if !present {
                    return Err(format!("post-import verification failed: MCP \"{name}\" was not persisted"));
                }
            }
        }
        Ok(())
    })();

    if let Err(reason) = outcome {
        // 4단계: 되돌리기 — 이 거래가 쓴 것만 복원한다.
        let mut rollback_errors = Vec::new();
        for s in snapshots.iter().rev() {
            let restored = match &s.pinned {
                Some((pin_index, name)) => restore_regular_at(pins[*pin_index].parent.as_raw_fd(), name, s.previous.as_deref(), &s.path),
                None => match &s.previous {
                    None => std::fs::remove_file(&s.path).or_else(|e| if migrate::is_enoent(&e) { Ok(()) } else { Err(e) }).map_err(|e| io_message(&e, "rm", &s.path)),
                    Some(previous) => {
                        let staged = format!("{}.gjc-rollback-{}.tmp", s.path, std::process::id());
                        std::fs::write(&staged, previous)
                            .and_then(|()| std::fs::rename(&staged, &s.path))
                            .map_err(|e| io_message(&e, "open", &staged))
                    }
                },
            };
            if let Err(message) = restored {
                rollback_errors.push(format!("{}: {message}", s.path));
            }
        }
        let mut dirs: Vec<String> = Vec::new();
        for (path, _) in &file_writes {
            let d = dirname(path);
            if !dirs.contains(&d) {
                sweep_staging_temps(&d);
                dirs.push(d);
            }
        }
        let suffix = if rollback_errors.is_empty() {
            String::new()
        } else {
            format!("; ROLLBACK ERRORS (manual repair needed): {}", rollback_errors.join("; "))
        };
        return fail_all(results, format!("import failed and was rolled back: {reason}{suffix}"));
    }

    for (e, _) in &writable {
        let outcome = if e.status == EntryStatus::Overwrite {
            Outcome::Overwritten
        } else if e.destination_name != e.source_name {
            Outcome::Renamed
        } else {
            Outcome::Imported
        };
        results.push(result_of(e, outcome, None));
    }
    ImportResult { entries: results, ok: true }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 안전한_이름은_한_조각이다() {
        assert!(is_safe_name("Zeta Tool"));
        for bad in ["", ".", "..", "a/b", "a\\b", "a\u{1}b", "a\0"] {
            assert!(!is_safe_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn 이름_바꾸기는_빈_접미사를_찾는다() {
        let taken = ["x-imported".to_string(), "x-imported-2".to_string()];
        assert_eq!(renamed_destination("x", |n| taken.iter().any(|t| t == n)), "x-imported-3");
        assert_eq!(renamed_destination("y", |_| false), "y-imported");
    }

    #[test]
    fn codex_mcp는_환경_변수_이름만_참조로_남긴다() {
        let toml = "[mcp_servers.ctx]\ncommand = \"c\"\nenv_vars = [\"TOK\", { name = \"R\", source = \"remote\" }, \"1bad\"]\ntool_timeout_sec = 1.5\n\
                    [mcp_servers.r]\nurl = \"https://r\"\nbearer_token_env_var = \"TOK\"\n";
        let (items, warnings) = normalize_codex_mcp_toml(toml, "/c.toml", false);
        let ctx = to_mcp_server_config(&items[0]);
        assert_eq!(Value::Object(ctx).to_string(), r#"{"type":"stdio","command":"c","env":{"TOK":"${TOK}"},"timeout":1500}"#);
        let r = to_mcp_server_config(&items[1]);
        assert_eq!(Value::Object(r).to_string(), r#"{"type":"http","url":"https://r","headers":{"Authorization":"Bearer ${TOK}"}}"#);
        assert_eq!(warnings.len(), 2);
        // 프로젝트 목적지는 참조를 빼고 알린다.
        let (items, warnings) = normalize_codex_mcp_toml(toml, "/c.toml", true);
        assert!(items[0].env.is_none() && items[1].headers.is_none());
        assert!(warnings.iter().filter(|w| w.contains("skipped project-scope environment reference TOK")).count() == 2);
        assert_eq!(normalize_codex_mcp_toml("x =", "/c.toml", false).1, vec!["Failed to parse TOML in /c.toml".to_string()]);
    }

    #[test]
    fn 도구_이름은_경로가_아니다() {
        assert_eq!(normalize_tool_matcher("bash"), Some("bash"));
        assert_eq!(normalize_tool_matcher("*"), Some("*"));
        for bad in [" bash", "", ".", "..", "a/b"] {
            assert_eq!(normalize_tool_matcher(bad), None, "{bad:?}");
        }
        assert_eq!(extname("pre/a.b.sh"), ".sh");
        assert_eq!(extname("pre/.sh"), "");
    }
}

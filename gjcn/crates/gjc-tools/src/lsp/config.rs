//! LSP 서버 설정 불러오기(원본 `lsp/config.ts`, `lsp/defaults.json`).
//!
//! 우선순위(높음→낮음): 프로젝트 루트 `lsp.json` 등 → 프로젝트 설정 폴더(`.gjc/`, `.gemini/`) → 사용자 설정 폴더(`<agentDir>/`, `~/.gemini/`) →
//! 홈 루트. 프로젝트가 제어하는 파일은 `command`·`args`·`initOptions`·`settings`를 못 바꾼다.
//!
//! # 미구현
//! - 플러그인 LSP 설정(`getPreloadedPluginRoots`·marketplace.json): 이 재구현에는 Claude 플러그인 루트 탐색이 없다.
//! - 사용자 정의 린터 클라이언트(`biome`·`swiftlint`의 `createClient`): 해당 서버는 목록에서 린터로 표시만 하고 LSP로 띄우지 않는다.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::path_trust::{has_root_markers, is_project_controlled_path, resolve_trusted_command};

const DEFAULTS: &str = include_str!("defaults.json");

/// 원본 `ServerConfig`.
#[derive(Clone, Debug, Default)]
pub struct ServerConfig {
    pub command: String,
    pub args: Option<Vec<String>>,
    pub file_types: Vec<String>,
    pub root_markers: Vec<String>,
    pub init_options: Option<Value>,
    pub settings: Option<Value>,
    pub disabled: Option<bool>,
    pub warmup_timeout_ms: Option<f64>,
    pub capabilities: Option<Value>,
    pub supersedes: Option<Vec<String>>,
    pub is_linter: Option<bool>,
    pub resolved_command: Option<String>,
    /// 원본 `createClient`가 있는 서버(biome·swiftlint). 이 재구현은 띄우지 않는다.
    pub custom_linter: bool,
}

/// 불러온 설정. 서버는 정의 순서를 지킨다.
#[derive(Clone, Debug, Default)]
pub struct LspConfig {
    pub servers: Vec<(String, ServerConfig)>,
    pub idle_timeout_ms: Option<f64>,
}

/// 파일에서 읽은 서버 설정 조각(원본 `RawServerConfig` 중 안전하게 걸러진 것).
#[derive(Clone, Debug, Default)]
struct Raw {
    command: Option<String>,
    args: Option<Vec<String>>,
    file_types: Option<Vec<String>>,
    ext_to_lang: Option<Vec<String>>,
    root_markers: Option<Vec<String>>,
    init_options: Option<Value>,
    settings: Option<Value>,
    disabled: Option<bool>,
    warmup_timeout_ms: Option<f64>,
    capabilities: Option<Value>,
    supersedes: Option<Vec<String>>,
    is_linter: Option<bool>,
}

fn string_array(v: Option<&Value>) -> Option<Vec<String>> {
    let items: Vec<String> = v?.as_array()?.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string).collect();
    if items.is_empty() { None } else { Some(items) }
}

fn record(v: Option<&Value>) -> Option<Value> {
    v.filter(|v| v.is_object()).cloned()
}

/// 원본 `sanitizeServerConfig`.
fn sanitize(config: &Value, allow_process: bool) -> Option<Raw> {
    let c = config.as_object()?;
    let mut s = Raw::default();
    if allow_process {
        s.command = c.get("command").and_then(Value::as_str).filter(|c| !c.is_empty()).map(str::to_string);
        s.args = c.get("args").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect());
        s.init_options = record(c.get("initOptions")).or_else(|| record(c.get("initializationOptions")));
        s.settings = record(c.get("settings"));
    }
    s.file_types = string_array(c.get("fileTypes"));
    s.ext_to_lang = c.get("extensionToLanguage").and_then(Value::as_object).map(|o| o.keys().cloned().collect());
    s.root_markers = string_array(c.get("rootMarkers"));
    s.disabled = c.get("disabled").and_then(Value::as_bool);
    s.warmup_timeout_ms = c.get("warmupTimeoutMs").and_then(Value::as_f64);
    s.capabilities = record(c.get("capabilities"));
    s.supersedes = string_array(c.get("supersedes"));
    s.is_linter = c.get("isLinter").and_then(Value::as_bool);
    Some(s)
}

/// 원본 `normalizeServerConfig`: 필수 필드(command·fileTypes·rootMarkers)가 없으면 `None`.
fn normalize(raw: &Raw) -> Option<ServerConfig> {
    let command = raw.command.clone().filter(|c| !c.is_empty())?;
    let file_types = raw.file_types.clone().or_else(|| raw.ext_to_lang.clone().filter(|e| !e.is_empty()))?;
    let root_markers = raw.root_markers.clone().or_else(|| raw.ext_to_lang.as_ref().map(|_| vec![".".to_string()]))?;
    Some(ServerConfig {
        command,
        args: raw.args.clone(),
        file_types,
        root_markers,
        init_options: raw.init_options.clone(),
        settings: raw.settings.clone(),
        disabled: raw.disabled,
        warmup_timeout_ms: raw.warmup_timeout_ms,
        capabilities: raw.capabilities.clone(),
        supersedes: raw.supersedes.clone(),
        is_linter: raw.is_linter,
        resolved_command: None,
        custom_linter: false,
    })
}

fn to_raw(c: &ServerConfig) -> Raw {
    Raw {
        command: Some(c.command.clone()),
        args: c.args.clone(),
        file_types: Some(c.file_types.clone()),
        ext_to_lang: None,
        root_markers: Some(c.root_markers.clone()),
        init_options: c.init_options.clone(),
        settings: c.settings.clone(),
        disabled: c.disabled,
        warmup_timeout_ms: c.warmup_timeout_ms,
        capabilities: c.capabilities.clone(),
        supersedes: c.supersedes.clone(),
        is_linter: c.is_linter,
    }
}

fn overlay(base: Raw, over: &Raw) -> Raw {
    Raw {
        command: over.command.clone().or(base.command),
        args: over.args.clone().or(base.args),
        file_types: over.file_types.clone().or(base.file_types),
        ext_to_lang: over.ext_to_lang.clone().or(base.ext_to_lang),
        root_markers: over.root_markers.clone().or(base.root_markers),
        init_options: over.init_options.clone().or(base.init_options),
        settings: over.settings.clone().or(base.settings),
        disabled: over.disabled.or(base.disabled),
        warmup_timeout_ms: over.warmup_timeout_ms.or(base.warmup_timeout_ms),
        capabilities: over.capabilities.clone().or(base.capabilities),
        supersedes: over.supersedes.clone().or(base.supersedes),
        is_linter: over.is_linter.or(base.is_linter),
    }
}

type Servers = Vec<(String, ServerConfig)>;

fn set_server(servers: &mut Servers, name: &str, cfg: ServerConfig) {
    match servers.iter_mut().find(|(n, _)| n == name) {
        Some((_, v)) => *v = cfg,
        None => servers.push((name.to_string(), cfg)),
    }
}

fn merge_servers(base: Servers, overrides: &Map<String, Value>, allow_process: bool) -> Servers {
    let mut merged = base;
    for (name, config) in overrides {
        let Some(sanitized) = sanitize(config, allow_process) else { continue };
        let existing = merged.iter().find(|(n, _)| n == name).map(|(_, c)| c.clone());
        let candidate = match &existing {
            Some(e) => overlay(to_raw(e), &sanitized),
            None => sanitized,
        };
        if let Some(mut n) = normalize(&candidate) {
            if let Some(e) = &existing {
                n.custom_linter = e.custom_linter;
            }
            set_server(&mut merged, name, n);
        }
    }
    merged
}

fn apply_server_precedence(servers: Servers) -> Servers {
    let suppressed: Vec<String> = servers.iter().flat_map(|(_, c)| c.supersedes.clone().unwrap_or_default()).collect();
    if suppressed.is_empty() {
        return servers;
    }
    servers.into_iter().filter(|(n, _)| !suppressed.contains(n)).collect()
}

fn apply_runtime_defaults(servers: &Servers) -> Servers {
    servers
        .iter()
        .map(|(name, cfg)| {
            let mut c = cfg.clone();
            if name == "biome" || name == "swiftlint" {
                c.custom_linter = true;
            }
            if name == "omnisharp"
                && let Some(args) = &c.args
            {
                c.args = Some(args.iter().map(|a| if a == "$PID" { std::process::id().to_string() } else { a.clone() }).collect());
            }
            (name.clone(), c)
        })
        .collect()
}

struct Normalized {
    servers: Map<String, Value>,
    idle_timeout_ms: Option<f64>,
}

fn normalize_config(value: &Value) -> Option<Normalized> {
    let obj = value.as_object()?;
    let idle = obj.get("idleTimeoutMs").and_then(Value::as_f64);
    if let Some(Value::Object(servers)) = obj.get("servers") {
        return Some(Normalized { servers: servers.clone(), idle_timeout_ms: idle });
    }
    let servers = obj.iter().filter(|(k, _)| *k != "idleTimeoutMs").map(|(k, v)| (k.clone(), v.clone())).collect();
    Some(Normalized { servers, idle_timeout_ms: idle })
}

fn read_config_file(path: &Path) -> Option<Normalized> {
    let content = std::fs::read_to_string(path).ok()?;
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let parsed: Value = if ext == "yaml" || ext == "yml" { serde_yaml_ng::from_str(&content).ok()? } else { serde_json::from_str(&content).ok()? };
    normalize_config(&parsed)
}

struct Source {
    path: PathBuf,
    allow_process: bool,
}

const FILENAMES: [&str; 6] = ["lsp.json", ".lsp.json", "lsp.yaml", ".lsp.yaml", "lsp.yml", ".lsp.yml"];

/// 우선순위 높은 순 설정 파일 목록(원본 `getConfigSources`, 플러그인 제외).
fn config_sources(cwd: &Path, agent_dir: &Path, home: &Path) -> Vec<Source> {
    let mut sources = Vec::new();
    let mut add = |dir: &Path, allow: bool| {
        for f in FILENAMES {
            sources.push(Source { path: dir.join(f), allow_process: allow });
        }
    };
    add(cwd, false);
    add(&cwd.join(".gjc"), false);
    add(&cwd.join(".gemini"), false);
    add(agent_dir, true);
    add(&home.join(".gemini"), true);
    add(home, true);
    sources
}

/// 원본 `loadConfig`.
pub fn load_config(cwd: &Path, agent_dir: &Path, home: &Path) -> LspConfig {
    let defaults: Value = serde_json::from_str(DEFAULTS).expect("defaults.json");
    let mut merged: Servers = Vec::new();
    if let Some(obj) = defaults.as_object() {
        for (name, cfg) in obj {
            if let Some(n) = sanitize(cfg, true).and_then(|s| normalize(&s)) {
                set_server(&mut merged, name, n);
            }
        }
    }
    let mut has_overrides = false;
    let mut idle: Option<f64> = None;
    for source in config_sources(cwd, agent_dir, home).into_iter().rev() {
        let Ok(canonical) = std::fs::canonicalize(&source.path) else { continue };
        let Some(parsed) = read_config_file(&canonical) else { continue };
        let project_controlled = is_project_controlled_path(&canonical, cwd);
        let allow = source.allow_process && !project_controlled;
        if !parsed.servers.is_empty() {
            has_overrides = true;
            merged = merge_servers(merged, &parsed.servers, allow);
        }
        if parsed.idle_timeout_ms.is_some() {
            idle = parsed.idle_timeout_ms;
        }
    }
    let with_runtime = apply_runtime_defaults(&merged);
    let mut available: Servers = Vec::new();
    for (name, cfg) in with_runtime {
        if has_overrides && cfg.disabled == Some(true) {
            continue;
        }
        if !has_root_markers(cwd, &cfg.root_markers) {
            continue;
        }
        let Some(resolved) = resolve_trusted_command(&cfg.command, cwd) else { continue };
        available.push((name, ServerConfig { resolved_command: Some(resolved.to_string_lossy().into_owned()), ..cfg }));
    }
    LspConfig { servers: apply_server_precedence(available), idle_timeout_ms: idle }
}

/// 파일을 처리하는 서버들(원본 `getServersForFile`): 확장자·파일 이름이 `fileTypes`에 있고, 린터가 뒤로 간다.
pub fn get_servers_for_file(config: &LspConfig, file_path: &Path) -> Vec<(String, ServerConfig)> {
    let ext = file_path.extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase())).unwrap_or_default();
    let file_name = file_path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let mut matches: Vec<(String, ServerConfig)> = config
        .servers
        .iter()
        .filter(|(_, c)| c.file_types.iter().any(|t| {
            let t = t.to_lowercase();
            t == ext || t == file_name
        }))
        .cloned()
        .collect();
    matches.sort_by_key(|(_, c)| u8::from(c.is_linter == Some(true)));
    matches
}

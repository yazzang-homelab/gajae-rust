//! DAP 어댑터 설정과 선택(원본 `dap/config.ts`, `dap/defaults.json`).
//!
//! 원본처럼 어댑터 목록은 내장 기본값(`dap_defaults.json`)뿐이다. 명령은 PATH에서 찾고, 프로젝트가 통제하는 경로는 거절한다.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::{Map, Value};

use crate::path_trust::{has_root_markers, is_project_controlled_path, resolve_trusted_command};

const DEFAULTS: &str = include_str!("dap_defaults.json");
/// 확장자 없는 대상에 쓰는 네이티브 디버거와 그 우선순위.
const EXTENSIONLESS_DEBUGGER_ORDER: [&str; 2] = ["gdb", "lldb-dap"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectMode {
    Stdio,
    Socket,
}

impl ConnectMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ConnectMode::Stdio => "stdio",
            ConnectMode::Socket => "socket",
        }
    }
}

/// 원본 `DapAdapterConfig`(정규화한 것).
#[derive(Debug, Clone)]
struct AdapterConfig {
    command: String,
    args: Vec<String>,
    languages: Vec<String>,
    file_types: Vec<String>,
    root_markers: Vec<String>,
    launch_defaults: Map<String, Value>,
    attach_defaults: Map<String, Value>,
    connect_mode: Option<ConnectMode>,
}

/// 원본 `DapResolvedAdapter`.
#[derive(Debug, Clone)]
pub struct ResolvedAdapter {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub resolved_command: PathBuf,
    pub languages: Vec<String>,
    pub file_types: Vec<String>,
    pub root_markers: Vec<String>,
    pub launch_defaults: Map<String, Value>,
    pub attach_defaults: Map<String, Value>,
    pub connect_mode: ConnectMode,
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string).collect()).unwrap_or_default()
}

fn object(v: Option<&Value>) -> Map<String, Value> {
    v.and_then(Value::as_object).cloned().unwrap_or_default()
}

fn defaults() -> &'static Vec<(String, AdapterConfig)> {
    static CELL: OnceLock<Vec<(String, AdapterConfig)>> = OnceLock::new();
    CELL.get_or_init(|| {
        let parsed: Map<String, Value> = serde_json::from_str(DEFAULTS).unwrap_or_default();
        parsed
            .into_iter()
            .filter_map(|(name, config)| {
                let command = config.get("command")?.as_str().filter(|c| !c.is_empty())?.to_string();
                Some((
                    name,
                    AdapterConfig {
                        command,
                        args: strings(config.get("args")),
                        languages: strings(config.get("languages")),
                        file_types: strings(config.get("fileTypes")).into_iter().map(|s| s.to_lowercase()).collect(),
                        root_markers: strings(config.get("rootMarkers")),
                        launch_defaults: object(config.get("launchDefaults")),
                        attach_defaults: object(config.get("attachDefaults")),
                        connect_mode: (config.get("connectMode").and_then(Value::as_str) == Some("socket")).then_some(ConnectMode::Socket),
                    },
                ))
            })
            .collect()
    })
}

/// `trust_cwds`는 명령 cwd와 다른 세션 작업 공간 같은 추가 신뢰 루트다. 그 아래 있는 명령은 거절한다.
pub fn resolve_adapter(name: &str, cwd: &Path, trust_cwds: &[PathBuf]) -> Option<ResolvedAdapter> {
    let (_, config) = defaults().iter().find(|(n, _)| n == name)?;
    let resolved = resolve_trusted_command(&config.command, cwd)?;
    if trust_cwds.iter().any(|root| is_project_controlled_path(&resolved, root)) {
        return None;
    }
    Some(ResolvedAdapter {
        name: name.to_string(),
        command: config.command.clone(),
        args: config.args.clone(),
        resolved_command: resolved,
        languages: config.languages.clone(),
        file_types: config.file_types.clone(),
        root_markers: config.root_markers.clone(),
        launch_defaults: config.launch_defaults.clone(),
        attach_defaults: config.attach_defaults.clone(),
        connect_mode: config.connect_mode.unwrap_or(ConnectMode::Stdio),
    })
}

pub fn get_available_adapters(cwd: &Path, trust_cwds: &[PathBuf]) -> Vec<ResolvedAdapter> {
    defaults().iter().filter_map(|(name, _)| resolve_adapter(name, cwd, trust_cwds)).collect()
}

/// Node `path.extname(...).toLowerCase()`.
fn extname(program: &str) -> String {
    let base = program.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    match base.rfind('.') {
        Some(i) if i > 0 => base[i..].to_lowercase(),
        _ => String::new(),
    }
}

fn matching_adapters(program: &str, cwd: &Path, trust_cwds: &[PathBuf]) -> Vec<ResolvedAdapter> {
    let extension = extname(program);
    let available = get_available_adapters(cwd, trust_cwds);
    if extension.is_empty() {
        // 확장자 없는 바이너리는 네이티브 디버거나 루트 마커가 맞는 어댑터만 본다(C 바이너리에 debugpy로 떨어지지 않게).
        return available
            .into_iter()
            .filter(|a| EXTENSIONLESS_DEBUGGER_ORDER.contains(&a.name.as_str()) || (!a.root_markers.is_empty() && has_root_markers(cwd, &a.root_markers)))
            .collect();
    }
    let exact: Vec<ResolvedAdapter> = available.iter().filter(|a| a.file_types.contains(&extension)).cloned().collect();
    if !exact.is_empty() { exact } else { available }
}

fn sort_for_launch(program: &str, cwd: &Path, adapters: Vec<ResolvedAdapter>) -> Vec<ResolvedAdapter> {
    let extension = extname(program);
    let mut keyed: Vec<(bool, bool, ResolvedAdapter)> = adapters
        .into_iter()
        .map(|a| {
            let ext = !extension.is_empty() && a.file_types.contains(&extension);
            let root = !a.root_markers.is_empty() && has_root_markers(cwd, &a.root_markers);
            (ext, root, a)
        })
        .collect();
    let rank = |name: &str| EXTENSIONLESS_DEBUGGER_ORDER.iter().position(|n| *n == name).unwrap_or(usize::MAX);
    keyed.sort_by(|l, r| {
        r.0.cmp(&l.0).then(r.1.cmp(&l.1)).then(rank(&l.2.name).cmp(&rank(&r.2.name))).then_with(|| l.2.name.cmp(&r.2.name))
    });
    keyed.into_iter().map(|(_, _, a)| a).collect()
}

pub fn select_launch_adapter(program: &str, cwd: &Path, adapter_name: Option<&str>, trust_cwds: &[PathBuf]) -> Option<ResolvedAdapter> {
    if let Some(name) = adapter_name.filter(|n| !n.is_empty()) {
        return resolve_adapter(name, cwd, trust_cwds);
    }
    sort_for_launch(program, cwd, matching_adapters(program, cwd, trust_cwds)).into_iter().next()
}

pub fn select_attach_adapter(cwd: &Path, adapter_name: Option<&str>, port: Option<f64>, trust_cwds: &[PathBuf]) -> Option<ResolvedAdapter> {
    if let Some(name) = adapter_name.filter(|n| !n.is_empty()) {
        return resolve_adapter(name, cwd, trust_cwds);
    }
    let available = get_available_adapters(cwd, trust_cwds);
    if port.is_some()
        && let Some(debugpy) = available.iter().find(|a| a.name == "debugpy") {
            return Some(debugpy.clone());
        }
    for preferred in EXTENSIONLESS_DEBUGGER_ORDER {
        if let Some(m) = available.iter().find(|a| a.name == preferred) {
            return Some(m.clone());
        }
    }
    available.into_iter().next()
}

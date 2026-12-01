//! `lsp` 도구: 언어 서버(LSP)로 진단·정의·참조·호버·이름 바꾸기 등을 한다(원본 `lsp/index.ts`).
//!
//! 서버는 설정([`config`])에서 찾는다. 이 장비에 서버가 없으면 원본처럼 "No language servers configured…" 같은 글로 답한다.
//! 출력 글에 섞이는 테마 기호는 기본 `unicode` 프리셋 값으로 고정이다.
//!
//! # 미구현
//! - TUI 렌더러(`lsp/render.ts`)와 시작 알림(`startup-events.ts`): 모델이 보는 결과 글과 무관한 표시 계층이다.
//! - 사용자 정의 린터 클라이언트(biome·swiftlint) 호출, 플러그인 LSP 설정: [`config`] 참고.
//! - 서버 충돌 보고서 파일: [`client`] 참고.

pub mod client;
pub mod config;
pub mod diag;
pub mod docs;
pub mod edits;
mod lspmux;
mod ops;
mod positional;
mod rename_file;
pub mod sig;
pub mod utils;
pub mod writethrough;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use gjc_core::{AgentTool, Concurrency, ToolContext, ToolError, ToolResult};
use serde_json::{Map, Value, json};

use self::config::{LspConfig, ServerConfig, get_servers_for_file, load_config};
use self::sig::{LspErr, Sig};
use self::utils::{
    STATUS_ERROR, STATUS_SUCCESS, STATUS_WARNING, dedupe_diagnostics, file_to_uri, format_diagnostic, format_diagnostics_summary, format_grouped_diagnostic_messages, has_glob_pattern, sort_diagnostics,
};
use crate::path::{format_path_relative_to_cwd, resolve_path};

const DESCRIPTION: &str = include_str!("../../prompts/lsp.md");
pub(crate) const MAX_GLOB_DIAGNOSTIC_TARGETS: usize = 20;
const SINGLE_DIAGNOSTICS_WAIT_MS: f64 = 3000.0;
const BATCH_DIAGNOSTICS_WAIT_MS: f64 = 400.0;
pub(crate) const WORKSPACE_SYMBOL_LIMIT: usize = 200;

/// `lsp` 도구.
pub struct LspTool {
    agent_dir: PathBuf,
    home: PathBuf,
    configs: Mutex<HashMap<PathBuf, Arc<LspConfig>>>,
}

/// 모델이 준 인자(원본 `LspParams`). 빈 문자열은 JS처럼 거짓으로 본다.
pub(crate) struct Params {
    pub action: String,
    pub file: Option<String>,
    pub line: Option<i64>,
    pub symbol: Option<String>,
    pub query: Option<String>,
    pub new_name: Option<String>,
    pub apply: Option<bool>,
    pub timeout: Option<f64>,
    pub payload: Option<String>,
    pub raw: Value,
}

impl Params {
    fn parse(args: &Value) -> Result<Self, ToolError> {
        let s = |k: &str| args.get(k).and_then(Value::as_str).map(str::to_string);
        Ok(Self {
            action: s("action").ok_or_else(|| ToolError::new("Missing required parameter: action"))?,
            file: s("file"),
            line: args.get("line").and_then(Value::as_f64).map(|l| l as i64),
            symbol: s("symbol"),
            query: s("query"),
            new_name: s("new_name"),
            apply: args.get("apply").and_then(Value::as_bool),
            timeout: args.get("timeout").and_then(Value::as_f64),
            payload: s("payload"),
            raw: args.clone(),
        })
    }

    /// 비어 있지 않은 `file`.
    pub fn file(&self) -> Option<&str> {
        self.file.as_deref().filter(|f| !f.is_empty())
    }
}

/// 결과의 `details`(필드 순서가 JS 객체 리터럴과 같아야 세션 엔트리가 같다).
pub(crate) fn details(fields: Vec<(&str, Value)>) -> Value {
    Value::Object(fields.into_iter().map(|(k, v)| (k.to_string(), v)).collect::<Map<_, _>>())
}

pub(crate) fn reply(text: impl Into<String>, details: Value) -> ToolResult {
    ToolResult::text(text).with_details(details)
}

/// 서버 이름들을 `, `로 잇는다.
pub(crate) fn join_names<'a>(names: impl IntoIterator<Item = &'a String>) -> String {
    names.into_iter().map(String::as_str).collect::<Vec<_>>().join(", ")
}

/// 실행 하나의 문맥.
pub(crate) struct Run {
    pub cwd: PathBuf,
    pub sig: Sig,
    pub timeout_sec: f64,
    pub config: Arc<LspConfig>,
    pub p: Params,
}

impl Run {
    pub fn servers_for_file(&self, file: &Path) -> Vec<(String, ServerConfig)> {
        get_servers_for_file(&self.config, file)
    }

    pub fn lsp_servers(&self) -> Vec<(String, ServerConfig)> {
        self.config.servers.iter().filter(|(_, c)| !c.custom_linter).cloned().collect()
    }

    pub fn lsp_servers_for_file(&self, file: &Path) -> Vec<(String, ServerConfig)> {
        self.servers_for_file(file).into_iter().filter(|(_, c)| !c.custom_linter).collect()
    }

    pub fn resolve(&self, p: &str) -> PathBuf {
        resolve_path(&self.cwd, p)
    }

    pub fn rel(&self, p: &Path) -> String {
        format_path_relative_to_cwd(&self.cwd, &p.to_string_lossy(), false)
    }
}

pub(crate) fn is_project_aware(c: &ServerConfig) -> bool {
    !c.custom_linter && c.is_linter != Some(true)
}

impl LspTool {
    /// `agent_dir`는 사용자 설정 폴더(`~/.gjc/agent`; 원본 `getConfigDirPaths`는 `GJC_CODING_AGENT_DIR`이 아니라 홈 아래 설정 폴더를 쓴다), `home`은 사용자 홈이다.
    pub fn new(agent_dir: PathBuf, home: PathBuf) -> Self {
        Self { agent_dir, home, configs: Mutex::default() }
    }

    pub fn shared(agent_dir: PathBuf, home: PathBuf) -> Arc<dyn AgentTool> {
        Arc::new(Self::new(agent_dir, home))
    }

    fn config(&self, cwd: &Path) -> Arc<LspConfig> {
        let mut cache = self.configs.lock().expect("락");
        cache
            .entry(cwd.to_path_buf())
            .or_insert_with(|| {
                let c = load_config(cwd, &self.agent_dir, &self.home);
                client::set_idle_timeout(c.idle_timeout_ms);
                Arc::new(c)
            })
            .clone()
    }
}

/// 원본 `clampTimeout("lsp", …)`: 5~60초, 기본 20초.
fn clamp_timeout(raw: Option<f64>) -> f64 {
    raw.unwrap_or(20.0).clamp(5.0, 60.0)
}

pub(crate) fn seconds(s: f64) -> String {
    crate::fmt_num(s)
}

/// 진단 대상 확장(원본 `resolveDiagnosticTargets`): 글롭이 아니면 그대로, 글롭이면 cwd 아래 일반 파일(점 파일 제외)을 최대 `max`개.
fn resolve_diagnostic_targets(file: &str, cwd: &Path, max: usize) -> (Vec<String>, bool) {
    if !has_glob_pattern(file) {
        return (vec![file.to_string()], false);
    }
    if resolve_path(cwd, file).is_file() {
        return (vec![file.to_string()], false);
    }
    let Ok(matcher) = globset::GlobBuilder::new(file).literal_separator(true).build().map(|g| g.compile_matcher()) else { return (Vec::new(), false) };
    let mut matches = Vec::new();
    // Bun의 글롭 순회와 같게 디렉터리 항목 순서(정렬 없음)대로 그 폴더의 파일을 먼저, 하위 폴더는 그 뒤에 내려간다.
    let truncated = scan_glob(cwd, cwd, &matcher, max, &mut matches);
    (matches, truncated)
}

fn scan_glob(cwd: &Path, dir: &Path, matcher: &globset::GlobMatcher, max: usize, matches: &mut Vec<String>) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else { return false };
    let mut dirs = Vec::new();
    for e in rd.flatten() {
        if e.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            dirs.push(e.path());
        } else if ft.is_file() {
            let rel = e.path().strip_prefix(cwd).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
            if matcher.is_match(&rel) {
                if matches.len() >= max {
                    return true;
                }
                matches.push(rel);
            }
        }
    }
    dirs.into_iter().any(|d| scan_glob(cwd, &d, matcher, max, matches))
}

impl LspTool {
    async fn diagnostics(&self, run: &Run) -> Result<ToolResult, LspErr> {
        let p = &run.p;
        let action = Value::String(p.action.clone());
        if p.file.as_deref() == Some("*") {
            return Ok(reply(
                "Workspace build diagnostics are unavailable via lsp. Use a concrete file path or glob for language-server diagnostics, and use an execution-authorized tool to run build or typecheck commands.",
                details(vec![("action", action), ("success", json!(false)), ("request", p.raw.clone())]),
            ));
        }
        let Some(file) = p.file() else {
            return Ok(reply("Error: file parameter required. Use a concrete file path or glob for diagnostics.", details(vec![("action", action), ("success", json!(false)), ("request", p.raw.clone())])));
        };
        let (targets, truncated) = resolve_diagnostic_targets(file, &run.cwd, MAX_GLOB_DIAGNOSTIC_TARGETS);
        if targets.is_empty() {
            return Ok(reply(format!("No files matched pattern: {file}"), details(vec![("action", action), ("success", json!(true)), ("request", p.raw.clone())])));
        }
        let detailed = targets.len() > 1 || truncated;
        let wait_ms = (if detailed { BATCH_DIAGNOSTICS_WAIT_MS } else { SINGLE_DIAGNOSTICS_WAIT_MS }).min(run.timeout_sec * 1000.0) as u64;
        let mut results: Vec<String> = Vec::new();
        let mut server_names: Vec<String> = Vec::new();
        if truncated {
            results.push(format!("{STATUS_WARNING} Pattern matched more than {MAX_GLOB_DIAGNOSTIC_TARGETS} files; showing first {MAX_GLOB_DIAGNOSTIC_TARGETS}. Narrow the glob for broader coverage."));
        }
        for target in &targets {
            run.sig.check()?;
            let resolved = run.resolve(target);
            let servers = run.servers_for_file(&resolved);
            if servers.is_empty() {
                results.push(format!("{STATUS_ERROR} {target}: No language server found"));
                continue;
            }
            let uri = file_to_uri(&resolved);
            let rel = run.rel(&resolved);
            let mut all = Vec::new();
            for (name, cfg) in &servers {
                if !server_names.contains(name) {
                    server_names.push(name.clone());
                }
                let attempt = async {
                    run.sig.check()?;
                    if cfg.custom_linter {
                        return Ok::<_, LspErr>(Vec::new());
                    }
                    let c = client::get_or_create_client(cfg, &run.cwd, None).await?;
                    if is_project_aware(cfg) {
                        client::wait_for_project_loaded(&c, Some(&run.sig)).await;
                        run.sig.check()?;
                    }
                    let min_version = c.diagnostics_version.load(std::sync::atomic::Ordering::SeqCst);
                    docs::refresh_file(&c, &resolved, Some(&run.sig)).await?;
                    let expected = c.open_files.lock().expect("락").get(&uri).map(|f| f.version);
                    diag::wait_for_diagnostics(&c, &uri, diag::WaitOptions { timeout_ms: wait_ms, sig: Some(&run.sig), min_version: Some(min_version), expected_document_version: expected, allow_unversioned: true }).await
                };
                match attempt.await {
                    Ok(d) => all.extend(d),
                    Err(LspErr::Abort) => return Err(LspErr::Abort),
                    Err(_) => {}
                }
            }
            let mut unique = dedupe_diagnostics(all);
            sort_diagnostics(&mut unique);
            let names = join_names(&server_names);
            if !detailed && targets.len() == 1 {
                let det = details(vec![("action", action.clone()), ("serverName", json!(names)), ("success", json!(true))]);
                if unique.is_empty() {
                    return Ok(reply("OK", det));
                }
                let formatted: Vec<String> = unique.iter().map(|d| format_diagnostic(d, &rel)).collect();
                return Ok(reply(format!("{}:\n{}", format_diagnostics_summary(&unique), format_grouped_diagnostic_messages(&formatted)), det));
            }
            if unique.is_empty() {
                results.push(format!("{STATUS_SUCCESS} {rel}: no issues"));
            } else {
                results.push(format!("{STATUS_ERROR} {rel}: {}", format_diagnostics_summary(&unique)));
                let formatted: Vec<String> = unique.iter().map(|d| format_diagnostic(d, &rel)).collect();
                results.push(format_grouped_diagnostic_messages(&formatted));
            }
        }
        Ok(reply(results.join("\n"), details(vec![("action", action), ("serverName", json!(join_names(&server_names))), ("success", json!(true))])))
    }

    async fn status(&self, run: &Run) -> ToolResult {
        let names: Vec<String> = run.config.servers.iter().map(|(n, _)| n.clone()).collect();
        let mux = lspmux::detect(&run.cwd).await;
        let mux_status = if mux.available {
            if mux.running { "lspmux: active (multiplexing enabled)" } else { "lspmux: installed but server not running" }
        } else {
            ""
        };
        let server_status = if names.is_empty() { "No language servers configured for this project".to_string() } else { format!("Configured language servers: {}", names.join(", ")) };
        let output = if mux_status.is_empty() { server_status } else { format!("{server_status}\n{mux_status}") };
        reply(output, details(vec![("action", json!(run.p.action)), ("success", json!(true)), ("request", run.p.raw.clone())]))
    }

    async fn dispatch(&self, run: &Run) -> Result<ToolResult, LspErr> {
        match run.p.action.as_str() {
            "status" => Ok(self.status(run).await),
            "diagnostics" => self.diagnostics(run).await,
            _ => ops::dispatch(run).await,
        }
    }
}

impl AgentTool for LspTool {
    fn name(&self) -> &str {
        "lsp"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "_i": { "type": "string" },
                "action": { "type": "string", "enum": ["diagnostics", "definition", "references", "hover", "symbols", "rename", "rename_file", "code_actions", "type_definition", "implementation", "status", "reload", "capabilities", "request"] },
                "file": { "type": "string", "description": "file path or source path for rename_file" },
                "line": { "type": "number", "description": "line number (1-indexed)" },
                "symbol": { "type": "string", "description": "symbol substring on the line" },
                "query": { "type": "string", "description": "search query or code-action selector" },
                "new_name": { "type": "string", "description": "new symbol name or destination path" },
                "apply": { "type": "boolean", "description": "apply edits" },
                "timeout": { "type": "number", "description": "request timeout in seconds" },
                "payload": { "type": "string", "description": "json-encoded request params" }
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    fn concurrency(&self) -> Concurrency {
        Concurrency::Shared
    }

    fn execute<'a>(&'a self, _tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            let p = Params::parse(&args)?;
            let timeout_sec = clamp_timeout(p.timeout);
            let sig = Sig::new(ctx.cancel.clone(), Instant::now() + Duration::from_secs_f64(timeout_sec));
            sig.check().map_err(|e| ToolError::new(e.to_string()))?;
            let config = self.config(&ctx.cwd);
            let run = Run { cwd: ctx.cwd.clone(), sig, timeout_sec, config, p };
            match self.dispatch(&run).await {
                Ok(r) => Ok(r),
                Err(LspErr::Tool(m)) => Err(ToolError::new(m)),
                Err(LspErr::Abort) => Err(ToolError::new("Operation aborted")),
                Err(LspErr::Msg(m)) => Err(ToolError::new(m)),
            }
        })
    }
}


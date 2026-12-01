//! `debug` 도구: DAP(디버그 어댑터 프로토콜)로 프로그램을 띄우고 중단점·단계 실행·변수 조회를 한다(원본 `tools/debug.ts`).
//!
//! 어댑터는 `dap_config`의 내장 목록(gdb·lldb-dap·codelldb·debugpy·dlv·…)에서 PATH에 있는 것만 쓴다. 세션은 하나다.
//! 결과 글은 모델 경계에서 `<untrusted-content>`로 감싼다(`prompt_text::frame_untrusted_tool_results`).
//!
//! # 미구현
//! - TUI 렌더러(`debugToolRenderer`)와 워크플로 변경 가드(`assertDebugExecutionMutationAllowed`)·ACP 권한 요청 문구.
//! - 소켓 어댑터의 macOS `--client-addr` 경로와 크래시 진단 보고서(`dap_client.rs` 참고).

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use futures::future::BoxFuture;
use gjc_core::{AgentTool, Concurrency, ToolContext, ToolError, ToolResult};
use serde_json::{Map, Value, json};

use crate::dap_client::{Sig, js_num};
use crate::dap_config::{get_available_adapters, select_attach_adapter, select_launch_adapter};
use crate::dap_session::{ContinueOutcome, LaunchOptions, manager};
use crate::path::format_path_relative_to_cwd;

const DESCRIPTION: &str = include_str!("../prompts/debug.md");
const SCHEMA: &str = include_str!("../prompts/debug.schema.json");
const TIMEOUT_DEFAULT: f64 = 30.0;
const TIMEOUT_MIN: f64 = 5.0;
const TIMEOUT_MAX: f64 = 300.0;

/// `debug` 도구. `debug.enabled`가 꺼져 있으면 원본처럼 처음 쓸 때 `Tool "debug" failed to load`로 실패한다.
pub struct DebugTool {
    enabled: bool,
}

impl DebugTool {
    pub fn new(enabled: bool) -> Self {
        Self { enabled }
    }
}

type R<T> = Result<T, ToolError>;

fn terr(e: impl Into<String>) -> ToolError {
    ToolError::new(e)
}

fn e<T>(r: Result<T, String>) -> R<T> {
    r.map_err(terr)
}

/// JS 템플릿 문자열에 값을 끼울 때의 글(`undefined`는 값이 없을 때).
fn js(v: Option<&Value>) -> String {
    match v {
        None => "undefined".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => js_num(n.as_f64().unwrap_or(0.0)),
        Some(Value::Null) => "null".to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Array(a)) => a.iter().map(|x| if x.is_null() { String::new() } else { js(Some(x)) }).collect::<Vec<_>>().join(","),
        Some(Value::Object(_)) => "[object Object]".to_string(),
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        Some(_) => true,
    }
}

/// 비어 있지 않은 글(JS 참 값)이면 그 글.
fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn gt0(v: Option<&Value>) -> bool {
    v.and_then(Value::as_f64).is_some_and(|n| n > 0.0)
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn pad_end(s: &str, width: usize) -> String {
    let len = utf16_len(s);
    if len >= width { s.to_string() } else { format!("{s}{}", " ".repeat(width - len)) }
}

fn format_location(snapshot: &Value) -> Option<String> {
    let path = snapshot.get("source").and_then(|s| text(s, "path"))?;
    let line = snapshot.get("line")?;
    let column = snapshot.get("column").map(|c| format!(":{}", js(Some(c)))).unwrap_or_default();
    Some(format!("{path}:{}{column}", js(Some(line))))
}

fn format_session_snapshot(s: &Value) -> Vec<String> {
    let mut lines = vec![
        format!("Session {}", js(s.get("id"))),
        format!("Adapter: {}", js(s.get("adapter"))),
        format!("Status: {}", js(s.get("status"))),
        format!("CWD: {}", js(s.get("cwd"))),
    ];
    if let Some(p) = text(s, "program") {
        lines.push(format!("Program: {p}"));
    }
    if truthy(s.get("stopReason")) {
        lines.push(format!("Stop reason: {}", js(s.get("stopReason"))));
    }
    if truthy(s.get("frameName")) {
        lines.push(format!("Frame: {}", js(s.get("frameName"))));
    }
    if truthy(s.get("instructionPointerReference")) {
        lines.push(format!("Instruction pointer: {}", js(s.get("instructionPointerReference"))));
    }
    if let Some(location) = format_location(s) {
        lines.push(format!("Location: {location}"));
    }
    if s.get("needsConfigurationDone").and_then(Value::as_bool) == Some(true) {
        lines.push("Configuration: pending configurationDone; set breakpoints, then continue.".to_string());
    }
    if let Some(code) = s.get("exitCode") {
        lines.push(format!("Exit code: {}", js(Some(code))));
    }
    lines
}

fn verified_word(b: &Value) -> &'static str {
    if truthy(b.get("verified")) { "verified" } else { "pending" }
}

fn suffix(b: &Value, key: &str, prefix: &str) -> String {
    text(b, key).map(|c| format!("{prefix}{c}")).unwrap_or_default()
}

fn format_breakpoints(file_path: &str, breakpoints: &[Value]) -> String {
    let mut lines = vec![format!("Breakpoints for {file_path}:")];
    if breakpoints.is_empty() {
        lines.push("(none)".into());
        return lines.join("\n");
    }
    for b in breakpoints {
        lines.push(format!(
            "- line {}: {}{}{}",
            js(b.get("line")),
            verified_word(b),
            suffix(b, "condition", " if "),
            text(b, "message").map(|m| format!(" ({m})")).unwrap_or_default()
        ));
    }
    lines.join("\n")
}

fn format_function_breakpoints(breakpoints: &[Value]) -> String {
    let mut lines = vec!["Function breakpoints:".to_string()];
    if breakpoints.is_empty() {
        lines.push("(none)".into());
        return lines.join("\n");
    }
    for b in breakpoints {
        lines.push(format!("- {}: {}{}{}", js(b.get("name")), verified_word(b), suffix(b, "condition", " if "), text(b, "message").map(|m| format!(" ({m})")).unwrap_or_default()));
    }
    lines.join("\n")
}

fn list_or_none(title: &str, items: &[Value], each: impl Fn(&Value) -> String) -> String {
    let mut lines = vec![title.to_string()];
    if items.is_empty() {
        lines.push("(none)".into());
        return lines.join("\n");
    }
    lines.extend(items.iter().map(each));
    lines.join("\n")
}

fn format_stack_frames(frames: &[Value]) -> String {
    let mut lines = vec!["Stack trace:".to_string()];
    if frames.is_empty() {
        lines.push("(empty)".into());
        return lines.join("\n");
    }
    for f in frames {
        let place = match f.get("source").and_then(|s| text(s, "path")) {
            Some(p) => p.to_string(),
            None => "<unknown>".to_string(),
        };
        lines.push(format!("- #{} {} @ {place}:{}:{}", js(f.get("id")), js(f.get("name")), js(f.get("line")), js(f.get("column"))));
    }
    lines.join("\n")
}

fn format_scopes(scopes: &[Value]) -> String {
    list_or_none("Scopes:", scopes, |s| {
        format!(
            "- {}: ref={}, expensive={}{}",
            js(s.get("name")),
            js(s.get("variablesReference")),
            if truthy(s.get("expensive")) { "yes" } else { "no" },
            text(s, "presentationHint").map(|h| format!(", hint={h}")).unwrap_or_default()
        )
    })
}

fn format_variables(variables: &[Value]) -> String {
    list_or_none("Variables:", variables, |v| {
        format!(
            "- {} = {}{}{}",
            js(v.get("name")),
            js(v.get("value")),
            text(v, "type").map(|t| format!(" ({t})")).unwrap_or_default(),
            if gt0(v.get("variablesReference")) { format!(" [ref={}]", js(v.get("variablesReference"))) } else { String::new() }
        )
    })
}

fn format_source_label(source: Option<&Value>, line: Option<&Value>, column: Option<&Value>) -> Option<String> {
    let source = source?;
    let (path, name) = (source.get("path").filter(|v| !v.is_null()), source.get("name").filter(|v| !v.is_null()));
    if !truthy(path) && !truthy(name) {
        return None;
    }
    let base = js(path.or(name).or(Some(&json!("<unknown>"))));
    let Some(line) = line else { return Some(base) };
    Some(format!("{base}:{}{}", js(Some(line)), column.map(|c| format!(":{}", js(Some(c)))).unwrap_or_default()))
}

fn format_disassembly(instructions: &[Value]) -> String {
    let mut lines = vec!["Disassembly:".to_string()];
    if instructions.is_empty() {
        lines.push("(empty)".into());
        return lines.join("\n");
    }
    let width_of = |key: &str| instructions.iter().map(|i| utf16_len(&js(i.get(key)))).max().unwrap_or(0);
    let address_width = width_of("address");
    let bytes_width = instructions.iter().map(|i| i.get("instructionBytes").filter(|v| !v.is_null()).map_or(0, |v| utf16_len(&js(Some(v))))).max().unwrap_or(0).max(2);
    for i in instructions {
        let location = format_source_label(i.get("location"), i.get("line"), i.get("column"));
        let mut parts = vec![
            pad_end(&js(i.get("address")), address_width),
            pad_end(&i.get("instructionBytes").filter(|v| !v.is_null()).map(|v| js(Some(v))).unwrap_or_default(), bytes_width),
            js(i.get("instruction")),
        ];
        if let Some(sym) = text(i, "symbol") {
            parts.push(format!("<{sym}>"));
        }
        if let Some(l) = location {
            parts.push(format!("[{l}]"));
        }
        lines.push(parts.into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("  ").trim_end().to_string());
    }
    lines.join("\n")
}

fn format_memory_read(address: &str, data: Option<&str>, unreadable: Option<f64>) -> String {
    use base64::Engine as _;
    let mut lines = vec![format!("Memory at {address}:")];
    let buffer = data.filter(|d| !d.is_empty()).map(|d| base64::engine::general_purpose::STANDARD_NO_PAD.decode(d.trim_end_matches('=')).unwrap_or_default()).unwrap_or_default();
    if buffer.is_empty() {
        lines.push("(no readable bytes)".into());
    } else {
        for (n, chunk) in buffer.chunks(16).enumerate() {
            let offset = n * 16;
            let hex = chunk.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ");
            let ascii: String = chunk.iter().map(|b| if (32..127).contains(b) { *b as char } else { '.' }).collect();
            let label = if offset == 0 { address.to_string() } else { format!("+0x{offset:x}") };
            lines.push(format!("{} {} |{ascii}|", pad_end(&label, 18), pad_end(&hex, 47)));
        }
    }
    if let Some(u) = unreadable.filter(|u| *u > 0.0) {
        lines.push(format!("Unreadable bytes: {}", js_num(u)));
    }
    lines.join("\n")
}

fn format_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let widths: Vec<usize> = headers.iter().enumerate().map(|(i, h)| rows.iter().map(|r| utf16_len(&r[i])).chain([utf16_len(h)]).max().unwrap_or(0)).collect();
    let row = |cells: Vec<String>| cells.iter().enumerate().map(|(i, c)| pad_end(c, widths[i])).collect::<Vec<_>>().join("  ");
    let mut out = vec![row(headers.iter().map(|h| h.to_string()).collect()), row(widths.iter().map(|w| "-".repeat(*w)).collect())];
    out.extend(rows.iter().map(|r| row(r.clone())));
    out.join("\n")
}

fn format_modules(modules: &[Value]) -> String {
    if modules.is_empty() {
        return "Modules:\n(none)".into();
    }
    let cell = |m: &Value, k: &str| m.get(k).filter(|v| !v.is_null()).map(|v| js(Some(v))).unwrap_or_default();
    let rows: Vec<Vec<String>> = modules.iter().map(|m| vec![js(m.get("id")), js(m.get("name")), cell(m, "path"), cell(m, "symbolStatus"), cell(m, "addressRange")]).collect();
    format!("Modules:\n{}", format_table(&["ID", "Name", "Path", "Symbols", "Range"], &rows))
}

fn format_loaded_sources(sources: &[Value]) -> String {
    list_or_none("Loaded sources:", sources, |s| {
        let label = s.get("path").filter(|v| !v.is_null()).or(s.get("name").filter(|v| !v.is_null())).map_or("<unknown>".to_string(), |v| js(Some(v)));
        format!("- {label}{}", s.get("sourceReference").map(|r| format!(" [ref={}]", js(Some(r)))).unwrap_or_default())
    })
}

fn format_instruction_breakpoints(breakpoints: &[Value]) -> String {
    list_or_none("Instruction breakpoints:", breakpoints, |b| {
        let location = format!("{}{}", js(b.get("instructionReference")), b.get("offset").map(|o| format!("+{}", js(Some(o)))).unwrap_or_default());
        format!("- {location}: {}{}{}{}", verified_word(b), suffix(b, "condition", " if "), suffix(b, "hitCondition", " after "), text(b, "message").map(|m| format!(" ({m})")).unwrap_or_default())
    })
}

fn format_data_breakpoint_info(info: &Value) -> String {
    let mut lines = vec![format!("Data breakpoint info: {}", js(info.get("description")))];
    lines.push(format!("Data ID: {}", info.get("dataId").filter(|v| !v.is_null()).map_or("(not available)".to_string(), |v| js(Some(v)))));
    if let Some(types) = info.get("accessTypes").and_then(Value::as_array).filter(|t| !t.is_empty()) {
        lines.push(format!("Access types: {}", types.iter().map(|t| js(Some(t))).collect::<Vec<_>>().join(", ")));
    }
    if let Some(p) = info.get("canPersist") {
        lines.push(format!("Persistent: {}", if truthy(Some(p)) { "yes" } else { "no" }));
    }
    lines.join("\n")
}

fn format_data_breakpoints(breakpoints: &[Value]) -> String {
    list_or_none("Data breakpoints:", breakpoints, |b| {
        format!(
            "- {}: {}{}{}{}{}",
            js(b.get("dataId")),
            verified_word(b),
            text(b, "accessType").map(|a| format!(" ({a})")).unwrap_or_default(),
            suffix(b, "condition", " if "),
            suffix(b, "hitCondition", " after "),
            text(b, "message").map(|m| format!(" ({m})")).unwrap_or_default()
        )
    })
}

fn format_custom_response(command: &str, body: &Value) -> String {
    format!("{command} response:\n{}", serde_json::to_string_pretty(body).unwrap_or_else(|_| "null".into()))
}

fn format_sessions(sessions: &[Value]) -> String {
    if sessions.is_empty() {
        return "No debug sessions.".into();
    }
    sessions
        .iter()
        .map(|s| {
            let mut lines = vec![format!("{}: {}", js(s.get("id")), js(s.get("status"))), format!("  adapter={}", js(s.get("adapter"))), format!("  cwd={}", js(s.get("cwd")))];
            if let Some(p) = text(s, "program") {
                lines.push(format!("  program={p}"));
            }
            if let Some(l) = format_location(s) {
                lines.push(format!("  location={l}"));
            }
            if truthy(s.get("stopReason")) {
                lines.push(format!("  reason={}", js(s.get("stopReason"))));
            }
            lines.join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn format_evaluation(e: &Value) -> String {
    let mut lines = vec![format!("Result: {}", js(e.get("result")))];
    if let Some(t) = text(e, "type") {
        lines.push(format!("Type: {t}"));
    }
    if gt0(e.get("variablesReference")) {
        lines.push(format!("Variables ref: {}", js(e.get("variablesReference"))));
    }
    lines.join("\n")
}

fn build_outcome_text(o: &ContinueOutcome, timeout_sec: f64, verb: &str) -> String {
    let mut lines = format_session_snapshot(&o.snapshot);
    if o.timed_out {
        lines.push(format!("Program is still running after {}s. Use pause to interrupt and inspect state.", js_num(timeout_sec)));
    } else if o.state == "stopped" {
        lines.push(format!("{verb} stopped at {}.", format_location(&o.snapshot).unwrap_or_else(|| "unknown location".into())));
    } else if o.state == "terminated" {
        lines.push(format!("Program terminated{}.", o.snapshot.get("exitCode").map(|c| format!(" with exit code {}", js(Some(c)))).unwrap_or_default()));
    } else {
        lines.push("Program is running.".into());
    }
    lines.join("\n")
}

fn configured_adapters(cwd: &Path, trust: &[PathBuf]) -> String {
    let names: Vec<String> = get_available_adapters(cwd, trust).into_iter().map(|a| a.name).collect();
    if names.is_empty() { "none".into() } else { names.join(", ") }
}

fn timeout_secs(args: &Value) -> f64 {
    let raw = args.get("timeout").and_then(Value::as_f64).unwrap_or(TIMEOUT_DEFAULT);
    TIMEOUT_MIN.max(TIMEOUT_MAX.min(raw))
}

fn s(args: &Value, k: &str) -> Option<String> {
    args.get(k).and_then(Value::as_str).map(str::to_string)
}

fn n(args: &Value, k: &str) -> Option<f64> {
    args.get(k).and_then(Value::as_f64)
}

/// 원본 `resolveToCwd`: `~`를 펴고, 상대 경로는 cwd 기준으로 풀어 정리한다. `/`만 있으면 cwd.
fn resolve_to_cwd(p: &str, cwd: &Path) -> PathBuf {
    let expanded = crate::path::expand_path(p);
    if !expanded.is_empty() && expanded.chars().all(|c| c == '/') {
        return cwd.to_path_buf();
    }
    if Path::new(&expanded).is_absolute() { PathBuf::from(expanded) } else { crate::path_trust::resolve(&cwd.join(expanded)) }
}

fn schema() -> &'static Value {
    static CELL: OnceLock<Value> = OnceLock::new();
    CELL.get_or_init(|| serde_json::from_str(SCHEMA).unwrap_or(Value::Null))
}

/// 활성 세션 요약(없으면 원본 오류).
fn active_snapshot() -> R<Value> {
    manager().get_active_session().ok_or_else(|| terr("No active debug session. Launch or attach first."))
}

fn require_capability(capability: &str, description: &str) -> R<Value> {
    let snapshot = active_snapshot()?;
    if manager().get_capabilities().and_then(|c| c.get(capability).cloned()) != Some(Value::Bool(true)) {
        return Err(terr(format!("Current adapter does not support {description}")));
    }
    Ok(snapshot)
}

fn resolve_disassembly_reference(memory_reference: Option<String>) -> R<String> {
    if let Some(r) = memory_reference.filter(|r| !r.is_empty()) {
        return Ok(r);
    }
    let snapshot = active_snapshot()?;
    if let Some(r) = text(&snapshot, "instructionPointerReference") {
        return Ok(r.to_string());
    }
    Err(terr("disassemble requires memory_reference unless the current stop location has an instruction pointer reference"))
}

async fn validate_launch_program(program: &Path, cwd: &Path) -> R<()> {
    let is_dir = match tokio::fs::metadata(program).await {
        Ok(m) => m.is_dir(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(terr(e.to_string())),
    };
    if !is_dir {
        return Ok(());
    }
    let display = format_path_relative_to_cwd(cwd, &program.to_string_lossy(), true);
    Err(terr(format!("launch program resolves to a directory: {display}. Pass an executable file path, or for Python use adapter \"debugpy\" with program set to the .py file.")))
}

/// 결과: `details`에는 `action`·`success` 다음에 처리 순서대로 필드를 넣는다.
struct Out {
    details: Map<String, Value>,
}

impl Out {
    fn new(action: &str) -> Self {
        let mut details = Map::new();
        details.insert("action".into(), json!(action));
        details.insert("success".into(), json!(true));
        Self { details }
    }

    fn set(mut self, key: &str, v: Value) -> Self {
        self.details.insert(key.into(), v);
        self
    }

    fn set_opt(mut self, key: &str, v: Option<&Value>) -> Self {
        if let Some(v) = v {
            self.details.insert(key.into(), v.clone());
        }
        self
    }

    fn done(self, body: String) -> R<ToolResult> {
        Ok(ToolResult::text(body).with_details(Value::Object(self.details)))
    }
}

fn outcome_out(action: &str, o: &ContinueOutcome, timeout_sec: f64, verb: &str) -> R<ToolResult> {
    Out::new(action).set("snapshot", o.snapshot.clone()).set("state", json!(o.state)).set("timedOut", json!(o.timed_out)).done(build_outcome_text(o, timeout_sec, verb))
}

fn list_out(action: &str, key: &str, r: crate::dap_session::ListResult, render: impl Fn(&[Value]) -> String) -> R<ToolResult> {
    let body = render(&r.items);
    Out::new(action).set("snapshot", r.snapshot).set(key, Value::Array(r.items)).done(body)
}

async fn execute_debug(args: Value, ctx: ToolContext) -> R<ToolResult> {
    let action = args.get("action").and_then(Value::as_str).unwrap_or("").to_string();
    let action = action.as_str();
    let timeout_sec = timeout_secs(&args);
    let t = timeout_sec * 1000.0;
    let sig = &Sig::new(ctx.cancel.clone(), t);
    let session_cwd = ctx.cwd.clone();
    let trust = vec![session_cwd.clone()];
    let mgr = manager();
    match action {
        "launch" => {
            let program = s(&args, "program").filter(|p| !p.is_empty()).ok_or_else(|| terr("program is required for launch"))?;
            let command_cwd = s(&args, "cwd").filter(|c| !c.is_empty()).map_or(session_cwd.clone(), |c| resolve_to_cwd(&c, &session_cwd));
            let program = resolve_to_cwd(&program, &command_cwd);
            validate_launch_program(&program, &command_cwd).await?;
            let program_str = program.to_string_lossy().into_owned();
            let adapter = select_launch_adapter(&program_str, &command_cwd, args.get("adapter").and_then(Value::as_str), &trust)
                .ok_or_else(|| terr(format!("No debugger adapter available. Installed adapters: {}", configured_adapters(&command_cwd, &trust))))?;
            let name = adapter.name.clone();
            let launch_args = args.get("args").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect());
            let options = LaunchOptions {
                adapter,
                program: Some(program_str),
                args: launch_args,
                cwd: command_cwd.to_string_lossy().into_owned(),
                workspace: session_cwd.to_string_lossy().into_owned(),
                pid: None,
                port: None,
                host: None,
            };
            let snapshot = e(mgr.launch(options, sig, t).await)?;
            let body = format_session_snapshot(&snapshot).join("\n");
            Out::new(action).set("snapshot", snapshot).set("adapter", json!(name)).done(body)
        }
        "attach" => {
            if n(&args, "pid").is_none() && n(&args, "port").is_none() {
                return Err(terr("attach requires pid or port"));
            }
            let command_cwd = s(&args, "cwd").filter(|c| !c.is_empty()).map_or(session_cwd.clone(), |c| resolve_to_cwd(&c, &session_cwd));
            let adapter = select_attach_adapter(&command_cwd, args.get("adapter").and_then(Value::as_str), n(&args, "port"), &trust)
                .ok_or_else(|| terr(format!("No debugger adapter available. Installed adapters: {}", configured_adapters(&command_cwd, &trust))))?;
            let name = adapter.name.clone();
            let options = LaunchOptions {
                adapter,
                program: None,
                args: None,
                cwd: command_cwd.to_string_lossy().into_owned(),
                workspace: session_cwd.to_string_lossy().into_owned(),
                pid: n(&args, "pid"),
                port: n(&args, "port"),
                host: s(&args, "host"),
            };
            let snapshot = e(mgr.attach(options, sig, t).await)?;
            let body = format_session_snapshot(&snapshot).join("\n");
            Out::new(action).set("snapshot", snapshot).set("adapter", json!(name)).done(body)
        }
        "set_breakpoint" | "remove_breakpoint" => {
            let set = action == "set_breakpoint";
            if let Some(function) = s(&args, "function").filter(|f| !f.is_empty()) {
                let r = if set { mgr.set_function_breakpoint(&function, s(&args, "condition"), sig, t).await } else { mgr.remove_function_breakpoint(&function, sig, t).await };
                return list_out(action, "functionBreakpoints", e(r)?, format_function_breakpoints);
            }
            let (Some(file), Some(line)) = (s(&args, "file").filter(|f| !f.is_empty()), n(&args, "line")) else {
                return Err(terr(format!("{action} requires file+line or function")));
            };
            let file = resolve_to_cwd(&file, &session_cwd).to_string_lossy().into_owned();
            let r = if set { mgr.set_breakpoint(&file, line, s(&args, "condition"), sig, t).await } else { mgr.remove_breakpoint(&file, line, sig, t).await };
            let r = e(r)?;
            let body = format_breakpoints(&r.source_path, &r.breakpoints);
            Out::new(action).set("snapshot", r.snapshot).set("breakpoints", Value::Array(r.breakpoints)).done(body)
        }
        "set_instruction_breakpoint" | "remove_instruction_breakpoint" => {
            require_capability("supportsInstructionBreakpoints", "instruction breakpoints")?;
            let reference = s(&args, "instruction_reference").filter(|r| !r.is_empty()).ok_or_else(|| terr(format!("instruction_reference is required for {action}")))?;
            let r = if action == "set_instruction_breakpoint" {
                mgr.set_instruction_breakpoint(&reference, n(&args, "offset"), s(&args, "condition"), s(&args, "hit_condition"), sig, t).await
            } else {
                mgr.remove_instruction_breakpoint(&reference, n(&args, "offset"), sig, t).await
            };
            list_out(action, "instructionBreakpoints", e(r)?, format_instruction_breakpoints)
        }
        "data_breakpoint_info" => {
            require_capability("supportsDataBreakpoints", "data breakpoints")?;
            let name = s(&args, "name").filter(|r| !r.is_empty()).ok_or_else(|| terr("name is required for data_breakpoint_info"))?;
            let reference = n(&args, "variable_ref").or(n(&args, "scope_id"));
            let (snapshot, info) = e(mgr.data_breakpoint_info(&name, reference, n(&args, "frame_id"), sig, t).await)?;
            let body = format_data_breakpoint_info(&info);
            Out::new(action).set("snapshot", snapshot).set("dataBreakpointInfo", info).done(body)
        }
        "set_data_breakpoint" | "remove_data_breakpoint" => {
            require_capability("supportsDataBreakpoints", "data breakpoints")?;
            let data_id = s(&args, "data_id").filter(|r| !r.is_empty()).ok_or_else(|| terr(format!("data_id is required for {action}")))?;
            let r = if action == "set_data_breakpoint" {
                mgr.set_data_breakpoint(&data_id, s(&args, "access_type"), s(&args, "condition"), s(&args, "hit_condition"), sig, t).await
            } else {
                mgr.remove_data_breakpoint(&data_id, sig, t).await
            };
            list_out(action, "dataBreakpoints", e(r)?, format_data_breakpoints)
        }
        "continue" => outcome_out(action, &e(mgr.continue_(sig, t).await)?, timeout_sec, "Continue"),
        "step_over" => outcome_out(action, &e(mgr.step_over(sig, t).await)?, timeout_sec, "Step over"),
        "step_in" => outcome_out(action, &e(mgr.step_in(sig, t).await)?, timeout_sec, "Step in"),
        "step_out" => outcome_out(action, &e(mgr.step_out(sig, t).await)?, timeout_sec, "Step out"),
        "pause" => {
            let snapshot = e(mgr.pause(sig, t).await)?;
            let body = format_session_snapshot(&snapshot).into_iter().chain(["Program paused.".to_string()]).collect::<Vec<_>>().join("\n");
            Out::new(action).set("snapshot", snapshot).done(body)
        }
        "evaluate" => {
            let expression = s(&args, "expression").filter(|r| !r.is_empty()).ok_or_else(|| terr("expression is required for evaluate"))?;
            let context = s(&args, "context").unwrap_or_else(|| "repl".into());
            let (snapshot, evaluation) = e(mgr.evaluate(&expression, &context, n(&args, "frame_id"), sig, t).await)?;
            let body = format_evaluation(&evaluation);
            Out::new(action).set("snapshot", snapshot).set("evaluation", evaluation).done(body)
        }
        "stack_trace" => list_out(action, "stackFrames", e(mgr.stack_trace(n(&args, "levels"), sig, t).await)?, format_stack_frames),
        "threads" => list_out(action, "threads", e(mgr.threads(sig, t).await)?, |t| list_or_none("Threads:", t, |x| format!("- {}: {}", js(x.get("id")), js(x.get("name"))))),
        "scopes" => list_out(action, "scopes", e(mgr.scopes(n(&args, "frame_id"), sig, t).await)?, format_scopes),
        "variables" => {
            let reference = n(&args, "variable_ref").or(n(&args, "scope_id")).ok_or_else(|| terr("variables requires variable_ref or scope_id"))?;
            list_out(action, "variables", e(mgr.variables(reference, sig, t).await)?, format_variables)
        }
        "disassemble" => {
            require_capability("supportsDisassembleRequest", "disassembly")?;
            let count = n(&args, "instruction_count").ok_or_else(|| terr("instruction_count is required for disassemble"))?;
            let reference = resolve_disassembly_reference(s(&args, "memory_reference"))?;
            let r = mgr.disassemble(&reference, count, n(&args, "offset"), n(&args, "instruction_offset"), args.get("resolve_symbols").and_then(Value::as_bool), sig, t).await;
            list_out(action, "disassembly", e(r)?, format_disassembly)
        }
        "read_memory" => {
            require_capability("supportsReadMemoryRequest", "memory reads")?;
            let reference = s(&args, "memory_reference").filter(|r| !r.is_empty()).ok_or_else(|| terr("memory_reference is required for read_memory"))?;
            let count = n(&args, "count").ok_or_else(|| terr("count is required for read_memory"))?;
            let (snapshot, resp) = e(mgr.read_memory(&reference, count, n(&args, "offset"), sig, t).await)?;
            let address = resp.get("address").filter(|v| !v.is_null()).map_or(reference.clone(), |v| js(Some(v)));
            let data = resp.get("data").and_then(Value::as_str);
            let unreadable = resp.get("unreadableBytes").and_then(Value::as_f64);
            let body = format_memory_read(&address, data, unreadable);
            Out::new(action).set("snapshot", snapshot).set("memoryAddress", json!(address)).set_opt("memoryData", resp.get("data")).set_opt("unreadableBytes", resp.get("unreadableBytes")).done(body)
        }
        "write_memory" => {
            require_capability("supportsWriteMemoryRequest", "memory writes")?;
            let reference = s(&args, "memory_reference").filter(|r| !r.is_empty()).ok_or_else(|| terr("memory_reference is required for write_memory"))?;
            let data = s(&args, "data").filter(|r| !r.is_empty()).ok_or_else(|| terr("data is required for write_memory"))?;
            let (snapshot, resp) = e(mgr.write_memory(&reference, &data, n(&args, "offset"), args.get("allow_partial").and_then(Value::as_bool), sig, t).await)?;
            let mut lines = vec!["Memory write completed.".to_string()];
            if let Some(b) = resp.get("bytesWritten") {
                lines.push(format!("Bytes written: {}", js(Some(b))));
            }
            if let Some(o) = resp.get("offset") {
                lines.push(format!("Offset: {}", js(Some(o))));
            }
            Out::new(action).set("snapshot", snapshot).set_opt("bytesWritten", resp.get("bytesWritten")).done(lines.join("\n"))
        }
        "modules" => {
            require_capability("supportsModulesRequest", "module introspection")?;
            list_out(action, "modules", e(mgr.modules(n(&args, "start_module"), n(&args, "module_count"), sig, t).await)?, format_modules)
        }
        "loaded_sources" => {
            require_capability("supportsLoadedSourcesRequest", "loaded sources")?;
            list_out(action, "sources", e(mgr.loaded_sources(sig, t).await)?, format_loaded_sources)
        }
        "custom_request" => {
            let command = s(&args, "command").filter(|r| !r.is_empty()).ok_or_else(|| terr("command is required for custom_request"))?;
            let (snapshot, body) = e(mgr.custom_request(&command, args.get("arguments").cloned(), sig, t).await)?;
            let text = format_custom_response(&command, &body);
            Out::new(action).set("snapshot", snapshot).set("customBody", body).done(text)
        }
        "output" => {
            let r = e(mgr.get_output())?;
            let body = if r.output.is_empty() { "(no output captured)".to_string() } else { r.output.clone() };
            Out::new(action).set("snapshot", r.snapshot).set("output", json!(r.output)).done(body)
        }
        "terminate" => match e(mgr.terminate(sig, t).await)? {
            None => Out::new(action).done("No debug session to terminate.".into()),
            Some(snapshot) => {
                let body = format_session_snapshot(&snapshot).into_iter().chain(["Debug session terminated.".to_string()]).collect::<Vec<_>>().join("\n");
                Out::new(action).set("snapshot", snapshot).done(body)
            }
        },
        "sessions" => {
            let sessions = mgr.list_sessions();
            let body = format_sessions(&sessions);
            Out::new(action).set("sessions", Value::Array(sessions)).done(body)
        }
        other => Err(terr(format!("Unsupported debug action: {other}"))),
    }
}

impl AgentTool for DebugTool {
    fn name(&self) -> &str {
        "debug"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn parameters(&self) -> Value {
        schema().clone()
    }

    fn concurrency(&self) -> Concurrency {
        Concurrency::Exclusive
    }

    fn execute<'a>(&'a self, _tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            if !self.enabled {
                return Err(terr("Tool \"debug\" failed to load"));
            }
            execute_debug(args, ctx).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 중단점_글은_원본_형식이다() {
        let b = vec![json!({"line": 5, "verified": true}), json!({"line": 13, "verified": false, "condition": "x > 1", "message": "no code at line"})];
        assert_eq!(format_breakpoints("/a.c", &b), "Breakpoints for /a.c:\n- line 5: verified\n- line 13: pending if x > 1 (no code at line)");
    }

    #[test]
    fn 변수_글은_참조가_있을_때만_ref를_붙인다() {
        let v = vec![json!({"name": "x", "value": "30", "type": "int"}), json!({"name": "p", "value": "{...}", "type": "struct point", "variablesReference": 2003})];
        assert_eq!(format_variables(&v), "Variables:\n- x = 30 (int)\n- p = {...} (struct point) [ref=2003]");
        assert_eq!(format_variables(&[]), "Variables:\n(none)");
    }

    #[test]
    fn 메모리_글은_16바이트씩_끊고_읽지_못한_바이트를_알린다() {
        let out = format_memory_read("0x1000", Some("SGVsbG8="), Some(10.0));
        assert!(out.starts_with("Memory at 0x1000:\n0x1000"));
        assert!(out.contains("48 65 6c 6c 6f"));
        assert!(out.contains("|Hello|"));
        assert!(out.ends_with("Unreadable bytes: 10"));
    }

    #[test]
    fn 시간_제한은_5초에서_300초로_조인다() {
        assert_eq!(timeout_secs(&json!({})), 30.0);
        assert_eq!(timeout_secs(&json!({"timeout": 1})), 5.0);
        assert_eq!(timeout_secs(&json!({"timeout": 9999})), 300.0);
    }

    #[test]
    fn 세션_목록이_비면_안내문이다() {
        assert_eq!(format_sessions(&[]), "No debug sessions.");
    }
}

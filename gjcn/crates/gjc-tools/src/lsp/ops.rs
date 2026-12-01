//! 서버가 필요한 동작들(원본 `LspTool.execute`의 진단·상태 이외 가지).

use std::sync::Arc;

use serde_json::{Value, json};

use gjc_core::ToolResult;

use super::client::{self, LspClient, send_request};
use super::config::ServerConfig;
use super::docs::ensure_file_open;
use super::sig::{LspErr, R};
use super::utils::*;
use super::{Run, WORKSPACE_SYMBOL_LIMIT, details, join_names, reply};

const LOCATION_CONTEXT_LINES: i64 = 1;
const REFERENCE_CONTEXT_LIMIT: usize = 50;
const REFERENCES_RETRY_COUNT: usize = 2;
const REFERENCES_RETRY_DELAY_MS: u64 = 250;

/// 서버가 메서드를 구현하지 않았다는 오류인가(원본 `isMethodNotFoundError`).
pub(super) fn is_method_not_found(msg: &str) -> bool {
    let m = msg.to_lowercase();
    m.contains("method not found") || m.contains("unhandled method") || m.contains("not supported") || m.contains("-32601")
}

fn fail_det(run: &Run, extra_server: Option<&str>) -> Value {
    let mut f = vec![("action", json!(run.p.action))];
    if let Some(s) = extra_server {
        f.push(("serverName", json!(s)));
    }
    f.push(("success", json!(false)));
    f.push(("request", run.p.raw.clone()));
    details(f)
}

/// 원본 `reloadServer`.
pub(super) async fn reload_server(c: &Arc<LspClient>, server_name: &str, run: &Run) -> R<String> {
    let mut output = format!("Restarted {server_name}");
    for method in ["rust-analyzer/reloadWorkspace", "workspace/didChangeConfiguration"] {
        let params = if method.contains("Configuration") { json!({"settings": {}}) } else { Value::Null };
        if send_request(c, method, params, Some(&run.sig), None).await.is_ok() {
            output = format!("Reloaded {server_name}");
            break;
        }
    }
    if output.starts_with("Restarted") {
        client::shutdown_client(&c.name).await;
    }
    Ok(output)
}

pub(super) async fn dispatch(run: &Run) -> R<ToolResult> {
    let p = &run.p;
    match p.action.as_str() {
        "rename_file" => return super::rename_file::run(run).await,
        "capabilities" => return capabilities(run).await,
        "request" => return raw_request(run).await,
        _ => {}
    }
    let is_workspace = p.file.as_deref() == Some("*");
    if p.file().is_none() && p.action != "reload" {
        return Ok(reply("Error: file parameter required. Use `*` for workspace scope where supported.", details(vec![("action", json!(p.action)), ("success", json!(false))])));
    }
    let resolved_file = p.file().filter(|_| !is_workspace).map(|f| run.resolve(f));
    if p.action == "symbols" && (is_workspace || resolved_file.is_none()) {
        return workspace_symbols(run).await;
    }
    if p.action == "reload" && (is_workspace || resolved_file.is_none()) {
        return workspace_reload(run).await;
    }
    let server = resolved_file.as_deref().and_then(|f| run.lsp_servers_for_file(f).into_iter().next());
    let Some((server_name, server_config)) = server else {
        return Ok(reply("No language server found for this action", details(vec![("action", json!(p.action)), ("success", json!(false))])));
    };
    match super::positional::run(run, &server_name, &server_config, resolved_file.as_deref()).await {
        Ok(r) => Ok(r),
        Err(LspErr::Tool(m)) => Err(LspErr::Tool(m)),
        Err(LspErr::Abort) => {
            if run.sig.is_aborted() && !run.sig.caller_cancelled() {
                Err(LspErr::Tool(format!("LSP {} timed out after {}s on {server_name}. The server may still be indexing; try again or pass timeout=<larger>.", p.action, super::seconds(run.timeout_sec))))
            } else {
                Err(LspErr::Abort)
            }
        }
        Err(LspErr::Msg(m)) => Ok(reply(format!("LSP error: {m}"), details(vec![("serverName", json!(server_name)), ("action", json!(p.action)), ("success", json!(false)), ("request", p.raw.clone())]))),
    }
}

async fn capabilities(run: &Run) -> R<ToolResult> {
    let p = &run.p;
    let list: Vec<(String, ServerConfig)> = if let Some(f) = p.file().filter(|f| *f != "*") {
        let l = run.lsp_servers_for_file(&run.resolve(f));
        if l.is_empty() {
            return Ok(reply("No language server found for this file", fail_det(run, None)));
        }
        l
    } else {
        run.lsp_servers()
    };
    if list.is_empty() {
        return Ok(reply("No language servers configured", fail_det(run, None)));
    }
    let mut sections = Vec::new();
    let mut responding: Vec<String> = Vec::new();
    for (name, cfg) in &list {
        run.sig.check()?;
        match client::get_or_create_client(cfg, &run.cwd, None).await {
            Ok(c) => {
                responding.push(name.clone());
                let caps = c.server_capabilities.lock().expect("락").clone().unwrap_or_else(|| json!({}));
                sections.push(format!("{name}:"));
                sections.push(format!("  capabilities: {}", js_pretty(&caps).split('\n').collect::<Vec<_>>().join("\n  ")));
            }
            Err(LspErr::Abort) => return Err(LspErr::Abort),
            Err(e) => sections.push(format!("{name}: failed to start ({e})")),
        }
    }
    Ok(reply(sections.join("\n"), details(vec![("action", json!(p.action)), ("serverName", json!(join_names(&responding))), ("success", json!(true)), ("request", p.raw.clone())])))
}

/// `JSON.stringify(v, null, 2)`.
pub(super) fn js_pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

async fn raw_request(run: &Run) -> R<ToolResult> {
    let p = &run.p;
    let Some(method) = p.query.as_deref().map(str::trim).filter(|m| !m.is_empty()) else {
        return Ok(reply("Error: action=request requires `query` to specify the LSP method name (e.g., 'rust-analyzer/expandMacro')", fail_det(run, None)));
    };
    let mut resolved_target = None;
    let (name, cfg) = if let Some(f) = p.file().filter(|f| *f != "*") {
        let target = run.resolve(f);
        let Some(first) = run.lsp_servers_for_file(&target).into_iter().next() else {
            return Ok(reply("No language server found for this file", fail_det(run, None)));
        };
        resolved_target = Some(target);
        first
    } else {
        match run.lsp_servers().into_iter().next() {
            Some(first) => first,
            None => return Ok(reply("No language servers configured", fail_det(run, None))),
        }
    };
    let params = if let Some(payload) = &p.payload {
        match serde_json::from_str::<Value>(payload) {
            Ok(v) => v,
            Err(e) => return Ok(reply(format!("Error: invalid JSON in payload: {}", js_json_error(payload, &e)), fail_det(run, Some(&name)))),
        }
    } else if let Some(target) = &resolved_target {
        let uri = file_to_uri(target);
        match p.line {
            Some(line) => {
                let character = resolve_symbol_column(target, line, p.symbol.as_deref())?;
                json!({"textDocument": {"uri": uri}, "position": {"line": line - 1, "character": character}})
            }
            None => json!({"textDocument": {"uri": uri}}),
        }
    } else {
        json!({})
    };
    let attempt = async {
        let c = client::get_or_create_client(&cfg, &run.cwd, None).await?;
        if let Some(t) = &resolved_target {
            ensure_file_open(&c, t, Some(&run.sig)).await?;
        }
        send_request(&c, method, params, Some(&run.sig), None).await
    };
    match attempt.await {
        Ok(result) => {
            let formatted = match &result {
                Value::Null => "null".to_string(),
                Value::String(s) => s.clone(),
                other => js_pretty(other),
            };
            Ok(reply(format!("{name} ← {method}:\n{formatted}"), details(vec![("action", json!(p.action)), ("serverName", json!(name)), ("success", json!(true)), ("request", p.raw.clone())])))
        }
        Err(LspErr::Abort) => Err(LspErr::Abort),
        Err(e) => Ok(reply(format!("LSP error from {name} on {method}: {e}"), fail_det(run, Some(&name)))),
    }
}

/// `JSON.parse` 오류 글은 엔진마다 다르다. Bun(JSC)의 글을 흉내 내지 않고 짧은 설명만 둔다.
fn js_json_error(payload: &str, e: &serde_json::Error) -> String {
    if payload.trim().is_empty() { "JSON Parse error: Unexpected EOF".to_string() } else { format!("JSON Parse error: {e}") }
}

async fn workspace_symbols(run: &Run) -> R<ToolResult> {
    let p = &run.p;
    let Some(q) = p.query.as_deref().map(str::trim).filter(|q| !q.is_empty()) else {
        return Ok(reply("Error: query parameter required for workspace symbol search", fail_det(run, None)));
    };
    let servers = run.lsp_servers();
    if servers.is_empty() {
        return Ok(reply("No language server found for this action", fail_det(run, None)));
    }
    let mut aggregated = Vec::new();
    let mut responding: Vec<String> = Vec::new();
    for (name, cfg) in &servers {
        run.sig.check()?;
        let attempt = async {
            let c = client::get_or_create_client(cfg, &run.cwd, None).await?;
            send_request(&c, "workspace/symbol", json!({"query": q}), Some(&run.sig), None).await
        };
        match attempt.await {
            Ok(Value::Array(a)) if !a.is_empty() => {
                responding.push(name.clone());
                aggregated.extend(filter_workspace_symbols(a, q));
            }
            Err(LspErr::Abort) => return Err(LspErr::Abort),
            _ => {}
        }
    }
    let det = details(vec![("action", json!(p.action)), ("serverName", json!(join_names(&responding))), ("success", json!(true)), ("request", p.raw.clone())]);
    let deduped = dedupe_workspace_symbols(aggregated);
    if deduped.is_empty() {
        return Ok(reply(format!("No symbols matching \"{q}\""), det));
    }
    let lines: Vec<String> = deduped.iter().take(WORKSPACE_SYMBOL_LIMIT).map(|s| format!("  {}", format_symbol_information(s, &run.cwd))).collect();
    let trunc = if deduped.len() > WORKSPACE_SYMBOL_LIMIT { format!("\n... {} additional symbol(s) omitted", deduped.len() - WORKSPACE_SYMBOL_LIMIT) } else { String::new() };
    Ok(reply(format!("Found {} symbol(s) matching \"{q}\":\n{}{trunc}", deduped.len(), lines.join("\n")), det))
}

async fn workspace_reload(run: &Run) -> R<ToolResult> {
    let servers = run.lsp_servers();
    if servers.is_empty() {
        return Ok(reply("No language server found for this action", fail_det(run, None)));
    }
    let mut outputs = Vec::new();
    for (name, cfg) in &servers {
        run.sig.check()?;
        let attempt = async {
            let c = client::get_or_create_client(cfg, &run.cwd, None).await?;
            reload_server(&c, name, run).await
        };
        match attempt.await {
            Ok(o) => outputs.push(o),
            Err(LspErr::Abort) => return Err(LspErr::Abort),
            Err(e) => outputs.push(format!("Failed to reload {name}: {e}")),
        }
    }
    let names: Vec<String> = servers.iter().map(|(n, _)| n.clone()).collect();
    Ok(reply(outputs.join("\n"), details(vec![("action", json!(run.p.action)), ("serverName", json!(names.join(", "))), ("success", json!(true)), ("request", run.p.raw.clone())])))
}

pub(super) fn normalize_locations(result: &Value) -> Vec<Value> {
    let raw: Vec<&Value> = match result {
        Value::Null => return Vec::new(),
        Value::Array(a) => a.iter().collect(),
        other => vec![other],
    };
    raw.into_iter()
        .filter_map(|loc| {
            if loc.get("uri").is_some() {
                Some(loc.clone())
            } else if let Some(uri) = loc.get("targetUri") {
                let range = loc.get("targetSelectionRange").filter(|r| !r.is_null()).or_else(|| loc.get("targetRange"))?;
                Some(json!({"uri": uri, "range": range}))
            } else {
                None
            }
        })
        .collect()
}

pub(super) fn format_location_with_context(loc: &Value, cwd: &std::path::Path) -> String {
    let header = format!("  {}", format_location(loc, cwd));
    let uri = loc.get("uri").and_then(Value::as_str).unwrap_or_default();
    let line = loc.pointer("/range/start/line").and_then(Value::as_i64).unwrap_or(0);
    let ctx = read_location_context(&uri_to_file(uri), line + 1, LOCATION_CONTEXT_LINES);
    if ctx.is_empty() { header } else { format!("{header}\n{}", ctx.iter().map(|l| format!("    {l}")).collect::<Vec<_>>().join("\n")) }
}

pub(super) fn only_queried_declaration(locations: &[Value], uri: &str, pos: Position) -> bool {
    if locations.len() != 1 || locations[0].get("uri").and_then(Value::as_str) != Some(uri) {
        return false;
    }
    let Some(r) = locations[0].get("range").and_then(Range::from_value) else { return false };
    compare_position(r.start, pos).is_le() && compare_position(pos, r.end).is_le()
}

pub(super) const REF_RETRY: (usize, u64) = (REFERENCES_RETRY_COUNT, REFERENCES_RETRY_DELAY_MS);
pub(super) const REF_CONTEXT_LIMIT: usize = REFERENCE_CONTEXT_LIMIT;

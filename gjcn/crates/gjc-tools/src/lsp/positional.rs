//! 파일 하나에 대한 동작: 정의·참조·호버·심볼·이름 바꾸기·코드 액션·재시작(원본 `LspTool.execute`의 마지막 `switch`).

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use gjc_core::ToolResult;

use super::client::{self, send_request};
use super::config::ServerConfig;
use super::docs::ensure_file_open;
use super::edits::apply_workspace_edit;
use super::ops::{REF_CONTEXT_LIMIT, REF_RETRY, format_location_with_context, normalize_locations, only_queried_declaration, reload_server};
use super::sig::{LspErr, R};
use super::utils::*;
use super::{Run, details, is_project_aware as project_aware, reply};

pub(super) async fn run(run: &Run, server_name: &str, server_config: &ServerConfig, target_file: Option<&Path>) -> R<ToolResult> {
    let p = &run.p;
    let action = p.action.as_str();
    let sig = Some(&run.sig);
    let c = client::get_or_create_client(server_config, &run.cwd, None).await?;
    if let Some(t) = target_file {
        ensure_file_open(&c, t, sig).await?;
    }
    // 프로젝트 인식 서버에서 `symbol` 없이 줄만 주면 줄의 첫 글자 열로 물러나 엉뚱한 식별자를 가리킨다. 호출자가 실수하지 않게 요구한다.
    if target_file.is_some() && p.line.is_some() && p.symbol.as_deref().is_none_or(str::is_empty) && matches!(action, "references" | "rename" | "definition") && project_aware(server_config) {
        return Err(LspErr::Tool(format!("symbol is required for project-aware {action}; pass symbol=<name>, optionally symbol#N for repeated occurrences")));
    }
    let uri = target_file.map(file_to_uri).unwrap_or_default();
    let resolved_line = p.line.unwrap_or(1);
    let character = match target_file {
        Some(t) => resolve_symbol_column(t, resolved_line, p.symbol.as_deref())? as i64,
        None => 0,
    };
    let position = Position { line: resolved_line - 1, character };
    if matches!(action, "definition" | "type_definition" | "implementation" | "references" | "rename") {
        client::wait_for_project_loaded(&c, sig).await;
    }
    let text_doc = json!({"uri": uri});
    let pos = position.to_value();
    let output: String = match action {
        "definition" | "type_definition" | "implementation" => {
            let (method, none, label) = match action {
                "definition" => ("textDocument/definition", "No definition found", "definition(s)"),
                "type_definition" => ("textDocument/typeDefinition", "No type definition found", "type definition(s)"),
                _ => ("textDocument/implementation", "No implementation found", "implementation(s)"),
            };
            let result = send_request(&c, method, json!({"textDocument": text_doc, "position": pos}), sig, None).await?;
            let locations = normalize_locations(&result);
            if locations.is_empty() {
                none.to_string()
            } else {
                let lines: Vec<String> = locations.iter().map(|l| format_location_with_context(l, &run.cwd)).collect();
                format!("Found {} {label}:\n{}", locations.len(), lines.join("\n"))
            }
        }
        "references" => {
            let mut result = Value::Null;
            for attempt in 0..=REF_RETRY.0 {
                result = send_request(&c, "textDocument/references", json!({"textDocument": text_doc, "position": pos, "context": {"includeDeclaration": true}}), sig, None).await?;
                let locations: Vec<Value> = result.as_array().cloned().unwrap_or_default();
                if !project_aware(server_config) || attempt == REF_RETRY.0 {
                    break;
                }
                if !locations.is_empty() && !only_queried_declaration(&locations, &uri, position) {
                    break;
                }
                client::wait_for_project_loaded(&c, sig).await;
                run.sig.check()?;
                run.sig.run(tokio::time::sleep(Duration::from_millis(REF_RETRY.1))).await?;
            }
            let refs: Vec<Value> = result.as_array().cloned().unwrap_or_default();
            if refs.is_empty() {
                "No references found".to_string()
            } else {
                let (with_ctx, plain) = refs.split_at(refs.len().min(REF_CONTEXT_LIMIT));
                let mut lines: Vec<String> = with_ctx.iter().map(|l| format_location_with_context(l, &run.cwd)).collect();
                if !plain.is_empty() {
                    lines.push(format!("  ... {} additional reference(s) shown without context", plain.len()));
                    lines.extend(plain.iter().map(|l| format!("  {}", format_location(l, &run.cwd))));
                }
                format!("Found {} reference(s):\n{}", refs.len(), lines.join("\n"))
            }
        }
        "hover" => {
            let result = send_request(&c, "textDocument/hover", json!({"textDocument": text_doc, "position": pos}), sig, None).await?;
            match result.get("contents").filter(|v| js_truthy(v)) {
                None => "No hover information".to_string(),
                Some(contents) => extract_hover_text(contents),
            }
        }
        "code_actions" => code_actions(run, &c, &uri, &pos).await?,
        "symbols" => {
            let Some(target) = target_file else { return Ok(reply("Error: file parameter required for document symbols", details(vec![("serverName", json!(server_name)), ("action", json!(action)), ("success", json!(true)), ("request", p.raw.clone())]))) };
            let result = send_request(&c, "textDocument/documentSymbol", json!({"textDocument": text_doc}), sig, None).await?;
            match result.as_array().filter(|a| !a.is_empty()) {
                None => "No symbols found".to_string(),
                Some(items) => {
                    let rel = run.rel(target);
                    let lines: Vec<String> = if items[0].get("selectionRange").is_some() { items.iter().flat_map(|s| format_document_symbol(s, 0)).collect() } else { items.iter().map(format_flat_symbol_line).collect() };
                    format!("Symbols in {rel}:\n{}", lines.join("\n"))
                }
            }
        }
        "rename" => {
            let Some(new_name) = p.new_name.as_deref().filter(|n| !n.is_empty()) else {
                return Ok(reply("Error: new_name parameter required for rename", details(vec![("action", json!(action)), ("serverName", json!(server_name)), ("success", json!(false))])));
            };
            let result = send_request(&c, "textDocument/rename", json!({"textDocument": text_doc, "position": pos, "newName": new_name}), sig, None).await?;
            if result.is_null() {
                "Rename returned no edits".to_string()
            } else if p.apply != Some(false) {
                let applied = apply_workspace_edit(&result, &run.cwd)?;
                format!("Applied rename:\n{}", applied.iter().map(|a| format!("  {a}")).collect::<Vec<_>>().join("\n"))
            } else {
                let preview = format_workspace_edit(&result, &run.cwd);
                format!("Rename preview:\n{}", preview.iter().map(|a| format!("  {a}")).collect::<Vec<_>>().join("\n"))
            }
        }
        "reload" => reload_server(&c, server_name, run).await?,
        other => format!("Unknown action: {other}"),
    };
    Ok(reply(output, details(vec![("serverName", json!(server_name)), ("action", json!(action)), ("success", json!(true)), ("request", p.raw.clone())])))
}

async fn code_actions(run: &Run, c: &std::sync::Arc<client::LspClient>, uri: &str, pos: &Value) -> R<String> {
    let p = &run.p;
    let sig = Some(&run.sig);
    let diagnostics: Vec<Value> = c.diagnostics.lock().expect("락").get(uri).map(|d| d.diagnostics.iter().map(|x| x.raw.clone()).collect()).unwrap_or_default();
    let apply_true = p.apply == Some(true);
    let only = if !apply_true && p.query.as_deref().is_some_and(|q| !q.is_empty()) { Some(json!([p.query])) } else { None };
    let mut context = json!({"diagnostics": diagnostics, "triggerKind": 1});
    if let Some(o) = only {
        context.as_object_mut().expect("객체").insert("only".into(), o);
    }
    let result = send_request(c, "textDocument/codeAction", json!({"textDocument": {"uri": uri}, "range": {"start": pos, "end": pos}, "context": context}), sig, None).await?;
    let Some(actions) = result.as_array().filter(|a| !a.is_empty()) else { return Ok("No code actions available".to_string()) };
    let list = |actions: &[Value]| actions.iter().enumerate().map(|(i, a)| format!("  {}", format_code_action(a, i))).collect::<Vec<_>>().join("\n");
    if apply_true && p.query.as_deref().is_some_and(|q| !q.is_empty()) {
        let q = p.query.as_deref().unwrap_or_default().trim();
        if q.is_empty() {
            return Ok("Error: query parameter required when apply=true for code_actions".to_string());
        }
        let parsed: Option<usize> = if !q.is_empty() && q.chars().all(|ch| ch.is_ascii_digit()) { q.parse().ok() } else { None };
        let selected = actions.iter().enumerate().find(|(i, a)| (parsed == Some(*i)) || a.get("title").and_then(Value::as_str).unwrap_or_default().to_lowercase().contains(&q.to_lowercase()));
        let Some((_, selected)) = selected else {
            return Ok(format!("No code action matches \"{q}\". Available actions:\n{}", list(actions)));
        };
        let title = selected.get("title").map(js_string).unwrap_or_default();
        let (edits, commands) = apply_code_action(run, c, selected).await?;
        let Some((edits, commands)) = edits.zip(Some(commands)).filter(|(e, c)| !e.is_empty() || !c.is_empty()) else {
            return Ok(format!("Action \"{title}\" has no workspace edit or command to apply"));
        };
        let mut summary = Vec::new();
        if !edits.is_empty() {
            summary.push("  Workspace edit:".to_string());
            summary.extend(edits.iter().map(|e| format!("    {e}")));
        }
        if !commands.is_empty() {
            summary.push("  Executed command(s):".to_string());
            summary.extend(commands.iter().map(|e| format!("    {e}")));
        }
        let applied_title = selected.get("title").map(js_string).unwrap_or(title);
        return Ok(format!("Applied \"{applied_title}\":\n{}", summary.join("\n")));
    }
    Ok(format!("{} code action(s):\n{}", actions.len(), list(actions)))
}

/// 원본 `applyCodeAction`: (적용한 편집 설명, 실행한 명령 이름). 적용할 게 없으면 둘 다 비어 있다.
async fn apply_code_action(run: &Run, c: &std::sync::Arc<client::LspClient>, action: &Value) -> R<(Option<Vec<String>>, Vec<String>)> {
    let sig = Some(&run.sig);
    let exec = |cmd: Value| async move {
        let command = cmd.get("command").cloned().unwrap_or(Value::Null);
        let arguments = cmd.get("arguments").filter(|a| !a.is_null()).cloned().unwrap_or_else(|| json!([]));
        send_request(c, "workspace/executeCommand", json!({"command": command, "arguments": arguments}), sig, None).await
    };
    if action.get("command").is_some_and(Value::is_string) {
        exec(action.clone()).await?;
        return Ok((Some(Vec::new()), vec![action.get("command").map(js_string).unwrap_or_default()]));
    }
    let mut resolved = action.clone();
    if resolved.get("edit").is_none_or(Value::is_null) {
        // 해석(resolve)은 선택 사항이다: 실패하면 원본 그대로 계속한다.
        match send_request(c, "codeAction/resolve", action.clone(), sig, None).await {
            Ok(r) => resolved = r,
            Err(LspErr::Abort) => return Err(LspErr::Abort),
            Err(_) => {}
        }
    }
    let edits = match resolved.get("edit").filter(|e| js_truthy(e)) {
        Some(edit) => apply_workspace_edit(edit, &run.cwd)?,
        None => Vec::new(),
    };
    let mut commands = Vec::new();
    if let Some(cmd) = resolved.get("command").filter(|c| js_truthy(c)) {
        exec(cmd.clone()).await?;
        commands.push(cmd.get("command").map(js_string).unwrap_or_default());
    }
    Ok((Some(edits), commands))
}

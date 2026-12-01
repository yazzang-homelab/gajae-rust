//! `rename_file`: 파일·폴더를 옮기며 서버에 `workspace/willRenameFiles`를 보내 import 경로 등을 고친다(원본 `index.ts`의 `rename_file` 가지).

use std::path::Path;

use serde_json::{Value, json};

use gjc_core::ToolResult;

use super::client::{self, send_notification, send_request};
use super::edits::{TextEdit, apply_text_edits, assert_inside_workspace, edits_overlap, flatten_workspace_text_edits};
use super::ops::is_method_not_found;
use super::sig::{LspErr, R};
use super::utils::*;
use super::{Run, details, is_project_aware, join_names, reply};

const MAX_RENAME_PAIRS: usize = 1000;

fn fail(run: &Run, text: impl Into<String>) -> R<ToolResult> {
    Ok(reply(text, details(vec![("action", json!(run.p.action)), ("success", json!(false)), ("request", run.p.raw.clone())])))
}

/// 원본 `enumerateRenamePairs`: 파일이면 한 쌍, 폴더면 아래 모든 일반 파일의 쌍.
fn enumerate_pairs(source: &Path, dest: &Path) -> (Vec<(String, String)>, bool) {
    if !source.is_dir() {
        return (vec![(file_to_uri(source), file_to_uri(dest))], false);
    }
    let mut pairs = Vec::new();
    let mut stack = vec![source.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(e.path());
            } else if ft.is_file() {
                if pairs.len() >= MAX_RENAME_PAIRS {
                    return (pairs, true);
                }
                let abs_old = e.path();
                let rel = abs_old.strip_prefix(source).unwrap_or(&abs_old).to_path_buf();
                pairs.push((file_to_uri(&abs_old), file_to_uri(&dest.join(rel))));
            }
        }
    }
    (pairs, false)
}

struct Bucket {
    primary: String,
    edits: Vec<TextEdit>,
    discarded: usize,
    conflict_servers: Vec<String>,
}

pub(super) async fn run(run: &Run) -> R<ToolResult> {
    let p = &run.p;
    let sig = Some(&run.sig);
    let (Some(file), Some(new_name)) = (p.file(), p.new_name.as_deref().filter(|n| !n.is_empty())) else {
        return fail(run, "Error: rename_file requires both `file` (source path) and `new_name` (destination path)");
    };
    let source = run.resolve(file);
    let dest = run.resolve(new_name);
    if source == dest {
        return fail(run, "Error: source and destination paths are identical");
    }
    let Ok(source_meta) = std::fs::metadata(&source) else {
        return fail(run, format!("Error: source path does not exist: {}", run.rel(&source)));
    };
    if std::fs::metadata(&dest).is_ok() {
        return fail(run, format!("Error: destination already exists: {}", run.rel(&dest)));
    }
    let (pairs, exceeded) = enumerate_pairs(&source, &dest);
    if exceeded {
        return fail(run, format!("Error: directory contains more than {MAX_RENAME_PAIRS} files; rename in smaller batches to keep LSP edits accurate"));
    }
    if pairs.is_empty() {
        return fail(run, "Error: no files to rename");
    }
    let lsp_params = json!({"files": pairs.iter().map(|(o, n)| json!({"oldUri": o, "newUri": n})).collect::<Vec<_>>()});
    let servers = run.lsp_servers();
    let mut responding: Vec<String> = Vec::new();
    let mut per_server: Vec<(String, Value)> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    for (name, cfg) in &servers {
        run.sig.check()?;
        let attempt = async {
            let c = client::get_or_create_client(cfg, &run.cwd, None).await?;
            if is_project_aware(cfg) {
                client::wait_for_project_loaded(&c, sig).await;
            }
            send_request(&c, "workspace/willRenameFiles", lsp_params.clone(), sig, None).await
        };
        match attempt.await {
            Ok(result) => {
                responding.push(name.clone());
                if result.get("changes").is_some_and(js_truthy) || result.get("documentChanges").is_some_and(js_truthy) {
                    per_server.push((name.clone(), result));
                }
            }
            Err(LspErr::Abort) => return Err(LspErr::Abort),
            Err(e) => {
                if run.sig.is_aborted() {
                    return Err(LspErr::Abort);
                }
                if !is_method_not_found(&e.to_string()) {
                    notes.push(format!("  {name}: {e}"));
                }
            }
        }
    }
    let source_label = run.rel(&source);
    let dest_label = run.rel(&dest);
    let file_count_label = if source_meta.is_dir() { format!("{} file{} under {source_label}", pairs.len(), if pairs.len() != 1 { "s" } else { "" }) } else { source_label.clone() };
    let det = |responding: &[String]| details(vec![("action", json!(p.action)), ("serverName", json!(join_names(responding))), ("success", json!(true)), ("request", p.raw.clone())]);
    if p.apply == Some(false) {
        let mut lines = vec![format!("Rename preview: {file_count_label} → {dest_label}")];
        if per_server.is_empty() {
            lines.push("  No LSP edits would be applied".to_string());
        } else {
            for (name, edit) in &per_server {
                let edits = format_workspace_edit(edit, &run.cwd);
                if edits.is_empty() {
                    continue;
                }
                lines.push(format!("  {name}:"));
                lines.extend(edits.iter().map(|e| format!("    {e}")));
            }
        }
        if !notes.is_empty() {
            lines.push("  Server notes:".to_string());
            lines.extend(notes.iter().cloned());
        }
        return Ok(reply(lines.join("\n"), det(&responding)));
    }
    // 서버마다 변경 전 내용 기준으로 위치를 계산했으니 URI별로 모아 한 번에 적용한다. 겹치면 프로젝트 인식(주) 서버가 이긴다.
    let mut accepted: Vec<(String, Bucket)> = Vec::new();
    let is_primary = |name: &str| servers.iter().find(|(n, _)| n == name).is_some_and(|(_, c)| is_project_aware(c));
    for (name, edit) in &per_server {
        let incoming_primary = is_primary(name);
        for (uri, edits) in flatten_workspace_text_edits(edit) {
            let Some((_, bucket)) = accepted.iter_mut().find(|(u, _)| *u == uri) else {
                accepted.push((uri, Bucket { primary: name.clone(), edits, discarded: 0, conflict_servers: Vec::new() }));
                continue;
            };
            let existing_primary = is_primary(&bucket.primary);
            if incoming_primary && !existing_primary {
                let (mut kept, mut dropped) = (Vec::new(), 0);
                for oe in bucket.edits.drain(..) {
                    if edits.iter().any(|ne| edits_overlap(ne, &oe)) { dropped += 1 } else { kept.push(oe) }
                }
                if dropped > 0 && !bucket.conflict_servers.contains(&bucket.primary) {
                    bucket.conflict_servers.push(bucket.primary.clone());
                }
                bucket.discarded += dropped;
                bucket.primary = name.clone();
                bucket.edits = edits.into_iter().chain(kept).collect();
            } else {
                let mut dropped = 0;
                for ne in edits {
                    if bucket.edits.iter().any(|ae| edits_overlap(ae, &ne)) { dropped += 1 } else { bucket.edits.push(ne) }
                }
                if dropped > 0 {
                    if !bucket.conflict_servers.contains(name) {
                        bucket.conflict_servers.push(name.clone());
                    }
                    bucket.discarded += dropped;
                }
            }
        }
    }
    // 쓰기 전에 이 이름 바꾸기가 쓸 모든 경로를 작업공간 안인지 검사한다.
    run.sig.check()?;
    let root = std::fs::canonicalize(&run.cwd).map_err(|e| LspErr::Msg(e.to_string()))?;
    if root != *"/" {
        assert_inside_workspace(&run.cwd, &source).map_err(LspErr::Tool)?;
        assert_inside_workspace(&run.cwd, &dest).map_err(LspErr::Tool)?;
        for (uri, _) in &accepted {
            assert_inside_workspace(&run.cwd, &uri_to_file(uri)).map_err(LspErr::Tool)?;
        }
    }
    let mut summary: Vec<String> = Vec::new();
    for (uri, bucket) in &accepted {
        let file_path = uri_to_file(uri);
        apply_text_edits(&file_path, &bucket.edits).map_err(LspErr::Tool)?;
        let rel = run.rel(&file_path);
        summary.push(format!("  {}: applied {} edit(s) to {rel}", bucket.primary, bucket.edits.len()));
        if bucket.discarded > 0 {
            summary.push(format!("    note: discarded {} overlapping edit(s) from {} (kept {})", bucket.discarded, bucket.conflict_servers.join(", "), bucket.primary));
        }
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| LspErr::Msg(e.to_string()))?;
    }
    std::fs::rename(&source, &dest).map_err(|e| LspErr::Msg(e.to_string()))?;
    summary.push(format!("  Renamed {source_label} → {dest_label}"));
    for (name, cfg) in &servers {
        let attempt = async {
            let c = client::get_or_create_client(cfg, &run.cwd, None).await?;
            for (old_uri, _) in &pairs {
                if c.open_files.lock().expect("락").contains_key(old_uri) {
                    send_notification(&c, "textDocument/didClose", json!({"textDocument": {"uri": old_uri}})).await?;
                    c.open_files.lock().expect("락").remove(old_uri);
                }
            }
            send_notification(&c, "workspace/didRenameFiles", lsp_params.clone()).await
        };
        match attempt.await {
            Ok(()) => {}
            Err(e) => {
                if matches!(e, LspErr::Abort) || run.sig.is_aborted() {
                    return Err(LspErr::Abort);
                }
                notes.push(format!("  {name}: {e}"));
            }
        }
    }
    if !notes.is_empty() {
        summary.push("  Server notes:".to_string());
        summary.extend(notes);
    }
    Ok(reply(format!("Renamed {file_count_label} → {dest_label}\n{}", summary.join("\n")), det(&responding)))
}

//! 문서 동기화: didOpen·didChange·didSave(원본 `lsp/client.ts`의 `ensureFileOpen`·`syncContent`·`notifySaved`·`refreshFile`).

use std::path::Path;
use std::sync::Arc;

use serde_json::json;

use super::client::{LspClient, OpenFile, file_lock, send_notification};
use super::sig::{LspErr, R, Sig, check};
use super::utils::{detect_language_id, file_to_uri};

fn is_enoent(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound
}

/// 아직 안 열었으면 디스크 내용으로 didOpen을 보낸다(원본 `ensureFileOpen`).
pub async fn ensure_file_open(client: &Arc<LspClient>, file_path: &Path, sig: Option<&Sig>) -> R<()> {
    check(sig)?;
    let uri = file_to_uri(file_path);
    if client.open_files.lock().expect("락").contains_key(&uri) {
        return Ok(());
    }
    let lock = file_lock(client, &uri);
    let _guard = lock.lock().await;
    if client.open_files.lock().expect("락").contains_key(&uri) {
        return Ok(());
    }
    let content = match std::fs::read_to_string(file_path) {
        Ok(c) => c,
        Err(e) if is_enoent(&e) => return Ok(()),
        Err(e) => return Err(LspErr::Msg(e.to_string())),
    };
    check(sig)?;
    let language_id = detect_language_id(file_path);
    send_notification(client, "textDocument/didOpen", json!({"textDocument": {"uri": uri, "languageId": language_id, "version": 1, "text": content}})).await?;
    client.open_files.lock().expect("락").insert(uri, OpenFile { version: 1, language_id });
    client.touch();
    Ok(())
}

/// 메모리 내용을 서버에 알린다(원본 `syncContent`): 오래된 진단을 지우고 didOpen 또는 didChange.
pub async fn sync_content(client: &Arc<LspClient>, file_path: &Path, content: &str, sig: Option<&Sig>) -> R<()> {
    let uri = file_to_uri(file_path);
    check(sig)?;
    let lock = file_lock(client, &uri);
    let _guard = lock.lock().await;
    client.diagnostics.lock().expect("락").remove(&uri);
    let version = {
        let mut open = client.open_files.lock().expect("락");
        open.get_mut(&uri).map(|f| {
            f.version += 1;
            f.version
        })
    };
    match version {
        None => {
            let language_id = detect_language_id(file_path);
            check(sig)?;
            send_notification(client, "textDocument/didOpen", json!({"textDocument": {"uri": uri, "languageId": language_id, "version": 1, "text": content}})).await?;
            client.open_files.lock().expect("락").insert(uri, OpenFile { version: 1, language_id });
        }
        Some(version) => {
            check(sig)?;
            send_notification(client, "textDocument/didChange", json!({"textDocument": {"uri": uri, "version": version}, "contentChanges": [{"text": content}]})).await?;
        }
    }
    client.touch();
    Ok(())
}

/// didSave만 보낸다(내용은 이미 `sync_content`로 보냈다고 본다).
pub async fn notify_saved(client: &Arc<LspClient>, file_path: &Path, sig: Option<&Sig>) -> R<()> {
    let uri = file_to_uri(file_path);
    if !client.open_files.lock().expect("락").contains_key(&uri) {
        return Ok(());
    }
    check(sig)?;
    send_notification(client, "textDocument/didSave", json!({"textDocument": {"uri": uri}})).await?;
    client.touch();
    Ok(())
}

/// 디스크 내용으로 버전을 올려 didChange와 didSave를 보낸다(원본 `refreshFile`). 열려 있지 않으면 먼저 연다.
pub async fn refresh_file(client: &Arc<LspClient>, file_path: &Path, sig: Option<&Sig>) -> R<()> {
    check(sig)?;
    let uri = file_to_uri(file_path);
    let lock = file_lock(client, &uri);
    let _guard = lock.lock().await;
    check(sig)?;
    // 서버가 다시 계산하기 전에 이 URI의 캐시 진단을 버린다(다른 파일의 발행이 버전을 올려 낡은 진단을 받아들이는 일을 막는다).
    client.diagnostics.lock().expect("락").remove(&uri);
    let content = match std::fs::read_to_string(file_path) {
        Ok(c) => c,
        Err(e) if is_enoent(&e) => return Ok(()),
        Err(e) => return Err(LspErr::Msg(e.to_string())),
    };
    let version = {
        let mut open = client.open_files.lock().expect("락");
        match open.get_mut(&uri) {
            Some(f) => {
                f.version += 1;
                Some(f.version)
            }
            None => None,
        }
    };
    let Some(version) = version else {
        // 원본: 열려 있지 않으면 새로 연다.
        let language_id = detect_language_id(file_path);
        send_notification(client, "textDocument/didOpen", json!({"textDocument": {"uri": uri, "languageId": language_id, "version": 1, "text": content}})).await?;
        client.open_files.lock().expect("락").insert(uri, OpenFile { version: 1, language_id });
        client.touch();
        return Ok(());
    };
    check(sig)?;
    send_notification(client, "textDocument/didChange", json!({"textDocument": {"uri": uri, "version": version}, "contentChanges": [{"text": content}]})).await?;
    check(sig)?;
    send_notification(client, "textDocument/didSave", json!({"textDocument": {"uri": uri}, "text": content})).await?;
    client.touch();
    Ok(())
}

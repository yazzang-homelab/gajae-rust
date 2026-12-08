//! 문서 동기화: didOpen·didChange·didSave·didClose(원본 `lsp/client.ts`의 `ensureFileOpen`·`syncContent`·`notifySaved`·`refreshFile`·`closeDocument`·`closeIdleDocuments`).

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;

use super::client::{LspClient, OPEN_FILE_IDLE_MS, OpenFile, file_lock, is_file_operation_in_flight, send_notification};
use super::sig::{LspErr, R, Sig, check};
use super::utils::{detect_language_id, file_to_uri};

fn is_enoent(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound
}

/// 원본 `markFileUsed`: 열린 문서가 방금 쓰였음을 기록한다.
fn mark_file_used(client: &LspClient, uri: &str) {
    if let Some(info) = client.open_files.lock().expect("락").get_mut(uri) {
        info.last_used_at = Instant::now();
    }
}

/// 원본 `closeDocument`: 추적 중인 문서를 `open_files`와 `diagnostics`에서 지우고 `textDocument/didClose`를 보낸다.
pub async fn close_document(client: &Arc<LspClient>, uri: &str) -> R<()> {
    client.open_files.lock().expect("락").remove(uri);
    client.diagnostics.lock().expect("락").remove(uri);
    send_notification(client, "textDocument/didClose", json!({"textDocument": {"uri": uri}})).await
}

/// 원본 `closeIdleDocuments`: `idle_limit` 이상 쓰이지 않고 진행 중 잠금이 없는 열린 문서를 다음 `didOpen` 전에 닫는다.
pub async fn close_idle_documents_with_limit(client: &Arc<LspClient>, idle_limit: Duration) {
    let now = Instant::now();
    let candidates: Vec<(String, i64, Instant)> = client
        .open_files
        .lock()
        .expect("락")
        .iter()
        .map(|(uri, info)| (uri.clone(), info.version, info.last_used_at))
        .collect();
    for (uri, version, last_used_at) in candidates {
        if now.saturating_duration_since(last_used_at) < idle_limit {
            continue;
        }
        let still_same = client
            .open_files
            .lock()
            .expect("락")
            .get(&uri)
            .is_some_and(|info| info.version == version && info.last_used_at == last_used_at);
        if !still_same || is_file_operation_in_flight(client, &uri) {
            continue;
        }
        let _ = close_document(client, &uri).await;
    }
}

async fn close_idle_documents(client: &Arc<LspClient>) {
    close_idle_documents_with_limit(client, Duration::from_millis(OPEN_FILE_IDLE_MS)).await;
}

/// 아직 안 열었으면 디스크 내용으로 didOpen을 보낸다(원본 `ensureFileOpen`).
pub async fn ensure_file_open(client: &Arc<LspClient>, file_path: &Path, sig: Option<&Sig>) -> R<()> {
    check(sig)?;
    let uri = file_to_uri(file_path);
    if client.open_files.lock().expect("락").contains_key(&uri) {
        mark_file_used(client, &uri);
        return Ok(());
    }
    let lock = file_lock(client, &uri);
    let _guard = lock.lock().await;
    if client.open_files.lock().expect("락").contains_key(&uri) {
        mark_file_used(client, &uri);
        return Ok(());
    }
    let content = match std::fs::read_to_string(file_path) {
        Ok(c) => c,
        Err(e) if is_enoent(&e) => return Ok(()),
        Err(e) => return Err(LspErr::Msg(e.to_string())),
    };
    check(sig)?;
    let language_id = detect_language_id(file_path);
    close_idle_documents(client).await;
    send_notification(client, "textDocument/didOpen", json!({"textDocument": {"uri": uri, "languageId": language_id, "version": 1, "text": content}})).await?;
    client.open_files.lock().expect("락").insert(uri, OpenFile { version: 1, language_id, last_used_at: Instant::now() });
    client.touch();
    Ok(())
}

/// 메모리 내용을 서버에 알린다(원본 `syncContent`): 오래된 진단을 지우고 didOpen 또는 didChange.
pub async fn sync_content(client: &Arc<LspClient>, file_path: &Path, content: &str, sig: Option<&Sig>) -> R<()> {
    let uri = file_to_uri(file_path);
    check(sig)?;
    mark_file_used(client, &uri);
    let lock = file_lock(client, &uri);
    let _guard = lock.lock().await;
    client.diagnostics.lock().expect("락").remove(&uri);
    let version = {
        let mut open = client.open_files.lock().expect("락");
        open.get_mut(&uri).map(|f| {
            f.version += 1;
            f.last_used_at = Instant::now();
            f.version
        })
    };
    match version {
        None => {
            let language_id = detect_language_id(file_path);
            check(sig)?;
            close_idle_documents(client).await;
            send_notification(client, "textDocument/didOpen", json!({"textDocument": {"uri": uri, "languageId": language_id, "version": 1, "text": content}})).await?;
            client.open_files.lock().expect("락").insert(uri, OpenFile { version: 1, language_id, last_used_at: Instant::now() });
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
    {
        let mut open = client.open_files.lock().expect("락");
        let Some(info) = open.get_mut(&uri) else {
            return Ok(());
        };
        info.last_used_at = Instant::now();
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
    mark_file_used(client, &uri);
    let lock = file_lock(client, &uri);
    let _guard = lock.lock().await;
    check(sig)?;
    // 서버가 다시 계산하기 전에 이 URI의 캐시 진단을 버린다(다른 파일의 발행이 버전을 올려 낡은 진단을 받아들이는 일을 막는다).
    client.diagnostics.lock().expect("락").remove(&uri);
    let content = match std::fs::read_to_string(file_path) {
        Ok(c) => c,
        Err(e) if is_enoent(&e) => {
            // LSP 밖에서 지워진 파일은 서버가 옛 본문을 계속 들고 있지 않도록 닫는다.
            if client.open_files.lock().expect("락").contains_key(&uri) {
                close_document(client, &uri).await?;
            }
            return Ok(());
        }
        Err(e) => return Err(LspErr::Msg(e.to_string())),
    };
    let version = {
        let mut open = client.open_files.lock().expect("락");
        match open.get_mut(&uri) {
            Some(f) => {
                f.version += 1;
                f.last_used_at = Instant::now();
                Some(f.version)
            }
            None => None,
        }
    };
    let Some(version) = version else {
        // 원본: 열려 있지 않으면 유휴 문서를 정리한 뒤 새로 연다.
        let language_id = detect_language_id(file_path);
        close_idle_documents(client).await;
        send_notification(client, "textDocument/didOpen", json!({"textDocument": {"uri": uri, "languageId": language_id, "version": 1, "text": content}})).await?;
        client.open_files.lock().expect("락").insert(uri, OpenFile { version: 1, language_id, last_used_at: Instant::now() });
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::client::{get_or_create_client, shutdown_client};
    use crate::lsp::config::ServerConfig;

    /// 가짜 LSP 서버(python3): 수신한 JSON-RPC 메서드를 로그 파일에 기록하고, `initialize`/`shutdown`에 응답한 뒤 `exit`을 받으면 0으로 종료한다.
    fn fake_server_config(log_path: &Path) -> ServerConfig {
        let script = r#"
import json, sys
log_path = sys.argv[1]
buf = b""
while True:
    chunk = sys.stdin.buffer.read(1)
    if not chunk:
        break
    buf += chunk
    if not buf.endswith(b"\r\n\r\n"):
        continue
    headers = buf.decode("utf-8", "replace")
    buf = b""
    length = 0
    for line in headers.splitlines():
        if line.lower().startswith("content-length:"):
            length = int(line.split(":", 1)[1].strip())
    body = sys.stdin.buffer.read(length)
    msg = json.loads(body.decode("utf-8"))
    method = msg.get("method")
    with open(log_path, "a", encoding="utf-8") as f:
        f.write(json.dumps({"method": method, "params": msg.get("params")}) + "\n")
    if method == "initialize":
        resp = json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {"capabilities": {}}}).encode()
        sys.stdout.buffer.write(f"Content-Length: {len(resp)}\r\n\r\n".encode() + resp)
        sys.stdout.buffer.flush()
    elif method == "shutdown":
        resp = json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": None}).encode()
        sys.stdout.buffer.write(f"Content-Length: {len(resp)}\r\n\r\n".encode() + resp)
        sys.stdout.buffer.flush()
    elif method == "exit":
        sys.exit(0)
"#;
        ServerConfig {
            command: "python3".into(),
            args: Some(vec!["-u".into(), "-c".into(), script.into(), log_path.to_string_lossy().into_owned()]),
            file_types: vec![".txt".into()],
            ..ServerConfig::default()
        }
    }

    #[tokio::test]
    async fn lsp_closes_idle_and_deleted_docs_and_sends_exit_after_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("lsp.log");
        let file_a = dir.path().join("a.txt");
        let file_b = dir.path().join("b.txt");
        std::fs::write(&file_a, "alpha").unwrap();
        std::fs::write(&file_b, "beta").unwrap();

        let cfg = fake_server_config(&log_path);
        let client = get_or_create_client(&cfg, dir.path(), Some(5_000)).await.unwrap();
        let uri_a = file_to_uri(&file_a);
        let uri_b = file_to_uri(&file_b);

        ensure_file_open(&client, &file_a, None).await.unwrap();
        // a.txt를 오래된 유휴 문서로 되돌려 놓고, b.txt를 열면 a.txt가 didClose로 먼저 닫혀야 한다.
        {
            let mut open = client.open_files.lock().unwrap();
            open.get_mut(&uri_a).unwrap().last_used_at = Instant::now() - Duration::from_millis(OPEN_FILE_IDLE_MS + 1000);
        }
        ensure_file_open(&client, &file_b, None).await.unwrap();
        assert!(!client.open_files.lock().unwrap().contains_key(&uri_a));
        assert!(client.open_files.lock().unwrap().contains_key(&uri_b));

        // 디스크에서 b.txt를 지우고 refresh_file을 부르면 didClose로 닫혀야 한다.
        std::fs::remove_file(&file_b).unwrap();
        refresh_file(&client, &file_b, None).await.unwrap();
        assert!(!client.open_files.lock().unwrap().contains_key(&uri_b));

        // 종료 시 `shutdown` 요청 뒤에 `exit` 알림이 오고 서버가 스스로 0으로 종료한다.
        let key = client.name.clone();
        shutdown_client(&key).await;
        let logged: Vec<String> = std::fs::read_to_string(&log_path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()["method"].as_str().unwrap().to_string())
            .collect();
        let close_idx = logged.iter().position(|m| m == "textDocument/didClose").expect("didClose logged");
        let second_open_idx = logged.iter().rposition(|m| m == "textDocument/didOpen").expect("second didOpen");
        assert!(close_idx < second_open_idx, "유휴 문서는 다음 didOpen 앞에 닫혀야 한다: {logged:?}");
        assert!(logged.iter().filter(|m| m.as_str() == "textDocument/didClose").count() >= 2, "{logged:?}");
        let shut_idx = logged.iter().position(|m| m == "shutdown").expect("shutdown logged");
        let exit_idx = logged.iter().position(|m| m == "exit").expect("exit logged");
        assert!(shut_idx < exit_idx, "shutdown 뒤에 exit 알림이 와야 한다: {logged:?}");
    }
}

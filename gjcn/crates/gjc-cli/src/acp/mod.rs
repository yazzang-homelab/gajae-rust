//! `gjcn --mode acp`: 원본 ACP 에이전트(`modes/acp/acp-mode.ts`·`acp-agent.ts`)를 대신한다.
//! stdin·stdout의 줄 단위 JSON-RPC(ndjson)로 클라이언트와 말하고, 세션 호스트는 SDK 브로커(`broker.rs`)로 목록·붙기·수명 주기를
//! 처리하고(브로커를 쓸 수 없을 때만 `gjcn --mode host` 자식을 직접 띄운다) SDK 프로토콜 3(`link.rs`)로 조작한다. 호스트 프레임은 `mapper.rs`가 `session/update`로 바꾼다.

mod agent;
mod broker;
mod link;
mod mapper;
pub(crate) mod progress_render;
mod prompt;
mod rpc;
mod session;
mod state;

use crate::args::Args;
use gjc_session::Paths;
use rpc::{Out, RpcError};
use serde_json::Value;
use std::{path::PathBuf, sync::Arc};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::mpsc::unbounded_channel,
};

pub async fn run_acp_mode(args: Args, paths: Paths, _cwd: PathBuf) -> Result<u8, String> {
    // 원본 `main.ts`: 대화형과 ACP만 사용량 끝점을 조회한다(그 밖의 모드는 `cache-only`).
    gjc_session::usage_fetch::set_network(true);
    let (tx, mut rx) = unbounded_channel::<String>();
    let out = Arc::new(Out::new(tx));
    // 쓰기 작업: 한 줄에 JSON 하나. stdout이 막혀도 읽기 쪽이 멈추지 않도록 따로 둔다.
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(line) = rx.recv().await {
            if stdout.write_all(line.as_bytes()).await.is_err() || stdout.write_all(b"\n").await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    });
    let agent = agent::Agent::new(out.clone(), &args, paths);
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(method) = message.get("method").and_then(Value::as_str).map(str::to_string) else {
            out.accept_response(&message);
            continue;
        };
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        match message.get("id").cloned() {
            Some(id) => {
                // 프롬프트는 오래 걸리고 그동안 `session/cancel`을 받아야 하므로 요청마다 작업을 따로 둔다.
                let agent = agent.clone();
                let out = out.clone();
                tokio::spawn(async move {
                    let (result, after) = agent.handle_request(&method, params).await;
                    match result {
                        Ok(result) => out.respond(&id, result),
                        Err(error) => out.respond_error(&id, &error),
                    }
                    // 응답을 쓴 다음에 내는 알림(원본은 `scheduleBootstrap`·`#emitEndOfTurnUpdates`가 응답 뒤에 돈다).
                    if let Some(after) = after {
                        agent.after_response(after).await;
                    }
                });
            }
            None => {
                let agent = agent.clone();
                tokio::spawn(async move { agent.handle_notification(&method, params).await });
            }
        }
    }
    out.fail_pending();
    agent.shutdown();
    drop(agent);
    drop(out);
    let _ = tokio::time::timeout(std::time::Duration::from_millis(500), writer).await;
    Ok(0)
}

pub(crate) fn invalid_params(message: &str) -> RpcError {
    RpcError::adapter("invalid_input", message)
}

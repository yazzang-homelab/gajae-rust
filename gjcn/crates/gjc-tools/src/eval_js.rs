//! eval의 JavaScript 백엔드(원본 `eval/js/{executor,context-manager,worker-*}.ts`).
//!
//! 원본은 Bun 워커 스레드에서 `WorkerCore`(간접 eval, 최상위 await, import 재작성)를 돌린다. 이 재구현은 같은 워커 코드를
//! (`assets/eval/js/build.sh`가 원본 소스를 수정 없이 묶은 `eval_worker.js`) 호스트의 `bun` 실행 파일로 띄운 보조 프로세스에서 돌리고
//! 줄 단위 JSON(NDJSON)으로 말한다. 같은 JavaScriptCore 엔진과 `Bun` 전역을 쓰므로 오류 문구·의미가 원본과 같다.
//! 세션(`session:<id>:cwd:<cwd>`)마다 프로세스 하나, 상태는 그 안에 남고 중단·시간 초과는 프로세스를 죽여 끊는다(원본 `killSessionFor`).
//!
//! 원본과 다른 점: 셀 오류 스택의 안쪽 프레임(`/$bunfs/…` 대신 보조 프로세스 번들 경로)과 `diff()` 도우미의 네이티브 diff
//! (호스트 쪽 jsdiff 호환 구현에 비동기로 묻는다).

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::task::JoinSet;

use crate::eval_bridge::{BackendResult, CellRun, ToolLookup, call_session_tool, new_backend_sink};

const WORKER_JS: &str = include_str!("../assets/eval/eval_worker.js");
/// 원본 `READY_TIMEOUT_MS_DEFAULT`.
const READY_TIMEOUT: Duration = Duration::from_secs(5);

struct Proc {
    child: Child,
    stdin: Arc<tokio::sync::Mutex<ChildStdin>>,
    lines: tokio::io::Lines<BufReader<ChildStdout>>,
}

type Slot = Arc<tokio::sync::Mutex<Option<Proc>>>;

/// JS 백엔드. 세션 키마다 보조 프로세스 하나.
#[derive(Default)]
pub struct JsBackend {
    slots: Mutex<HashMap<String, Slot>>,
}

/// 보조 프로세스 스크립트를 임시 폴더에 한 번 쓴다(원본 `runner-artifact.ts`와 같은 모양: 0700 폴더, 0600 파일).
fn worker_script() -> std::io::Result<&'static PathBuf> {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    if let Some(p) = PATH.get() {
        return Ok(p);
    }
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
    let dir = std::env::temp_dir().join(format!("gjc-eval-js-{}", std::process::id()));
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    let path = dir.join("eval_worker.js");
    let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&path)?;
    std::io::Write::write_all(&mut file, WORKER_JS.as_bytes())?;
    Ok(PATH.get_or_init(|| path))
}

/// `crypto.randomUUID()` 모양의 글.
pub(crate) fn random_uuid() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/uuid").map(|s| s.trim().to_string()).unwrap_or_else(|_| format!("{:032x}", std::process::id()))
}

async fn send(stdin: &Arc<tokio::sync::Mutex<ChildStdin>>, msg: &Value) -> std::io::Result<()> {
    let mut line = msg.to_string();
    line.push('\n');
    let mut w = stdin.lock().await;
    w.write_all(line.as_bytes()).await?;
    w.flush().await
}

/// 보조 프로세스를 띄워 `ready`를 기다리고 `init`을 보낸다.
async fn spawn(cwd: &std::path::Path, session_key: &str, ready_timeout: Duration) -> Result<Proc, String> {
    let script = worker_script().map_err(|e| format!("JS eval worker is unavailable and inline fallback is disabled because it cannot interrupt synchronous user code: {e}"))?;
    let mut cmd = tokio::process::Command::new("bun");
    cmd.arg(script).current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| format!("JS eval worker is unavailable and inline fallback is disabled because it cannot interrupt synchronous user code: {e}"))?;
    let stdin = Arc::new(tokio::sync::Mutex::new(child.stdin.take().ok_or("JS worker send failed")?));
    let mut lines = BufReader::new(child.stdout.take().ok_or("JS worker is not alive")?).lines();
    let wait = async {
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => match serde_json::from_str::<Value>(&line) {
                    Ok(msg) if msg["type"] == "ready" => return Ok(()),
                    Ok(msg) if msg["type"] == "init-failed" => return Err(msg["error"]["message"].as_str().unwrap_or("JS worker init failed").to_string()),
                    _ => {}
                },
                _ => return Err("JS worker is not alive".to_string()),
            }
        }
    };
    match tokio::time::timeout(ready_timeout.max(READY_TIMEOUT), wait).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(e),
        Err(_) => return Err("Timed out initializing JS eval worker".into()),
    }
    send(&stdin, &json!({"type": "init", "snapshot": {"cwd": cwd, "sessionId": session_key}})).await.map_err(|_| "JS worker send failed".to_string())?;
    Ok(Proc { child, stdin, lines })
}

/// 한 번 실행의 끝.
enum End {
    Done,
    Failed(Value),
    Cancelled,
    Died,
}

impl JsBackend {
    fn slot(&self, key: &str) -> Slot {
        self.slots.lock().unwrap_or_else(std::sync::PoisonError::into_inner).entry(key.to_string()).or_default().clone()
    }

    /// 세션의 JS 프로세스를 죽인다(원본 `disposeVmContextsByOwner`·`resetVmContext`).
    pub async fn dispose(&self, key: &str) {
        let slot = self.slots.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(key);
        if let Some(slot) = slot
            && let Some(mut proc) = slot.lock().await.take()
        {
            let _ = proc.child.kill().await;
        }
    }

    /// 모든 세션을 죽인다.
    pub async fn dispose_all(&self) {
        let keys: Vec<String> = self.slots.lock().unwrap_or_else(std::sync::PoisonError::into_inner).keys().cloned().collect();
        for key in keys {
            self.dispose(&key).await;
        }
    }

    /// 셀 하나를 돌린다(원본 `executeJs`).
    pub async fn execute(&self, run: CellRun, artifacts_dir: Option<PathBuf>) -> BackendResult {
        let mut sink = new_backend_sink(artifacts_dir);
        let on_chunk = run.on_chunk.clone();
        sink.set_raw_hook(Box::new(move |chunk| on_chunk(chunk)));
        let mut displays: Vec<Value> = Vec::new();
        let timeout_secs = run.timeout;
        let slot = self.slot(&run.session_key);
        if run.reset {
            self.dispose(&run.session_key).await;
        }
        let slot = if run.reset { self.slot(&run.session_key) } else { slot };
        let mut guard = slot.lock().await;
        let end = match self.run_locked(&mut guard, &run, &mut sink, &mut displays).await {
            Ok(end) => end,
            Err(message) => {
                *guard = None;
                sink.push(message.as_bytes());
                return BackendResult::from_summary(sink.dump(None), Some(1), false, displays);
            }
        };
        match end {
            End::Done => BackendResult::from_summary(sink.dump(None), Some(0), false, displays),
            End::Cancelled => {
                // 원본 executor는 자기 `timeoutMs`가 있을 때만 `Command timed out`을 싣는데 eval은 신호만 넘기므로(실측: `Command aborted`) 글을 붙이지 않는다.
                *guard = None;
                let _ = timeout_secs;
                BackendResult::from_summary(sink.dump(None), None, true, displays)
            }
            End::Died => {
                *guard = None;
                sink.push(b"JS worker is not alive");
                BackendResult::from_summary(sink.dump(None), Some(1), false, displays)
            }
            End::Failed(error) => {
                let name = error["name"].as_str().unwrap_or("");
                let message = error["message"].as_str().unwrap_or("");
                // 원본 `isAbortError`: 이름이 AbortError·TimeoutError면 취소로 친다.
                if matches!(name, "AbortError" | "TimeoutError") {
                    *guard = None;
                    return BackendResult::from_summary(sink.dump(None), None, true, displays);
                }
                let designed = error["isDesigned"].as_bool() == Some(true) && error["isAbort"].as_bool() != Some(true);
                let text = if designed || name == "ToolError" {
                    message.to_string()
                } else {
                    match error["stack"].as_str().filter(|s| !s.is_empty()) {
                        Some(stack) => stack.to_string(),
                        None => format!("{}: {message}", if name.is_empty() { "Error" } else { name }),
                    }
                };
                sink.push(text.as_bytes());
                BackendResult::from_summary(sink.dump(None), Some(1), false, displays)
            }
        }
    }

    async fn run_locked(&self, guard: &mut Option<Proc>, run: &CellRun, sink: &mut crate::sink::OutputSink, displays: &mut Vec<Value>) -> Result<End, String> {
        if guard.is_none() {
            *guard = Some(spawn(&run.cwd, &run.session_key, run.timeout).await?);
        }
        let proc = guard.as_mut().ok_or("JS worker is not alive")?;
        let run_id = format!("r-{}", random_uuid());
        let message = json!({"type": "run", "runId": run_id, "code": run.code, "filename": format!("js-cell-{}.js", random_uuid()), "snapshot": {"cwd": run.cwd, "sessionId": run.session_key}});
        send(&proc.stdin, &message).await.map_err(|_| "JS worker send failed".to_string())?;
        let call_cancel = run.ctx.cancel.child_token();
        let mut tools: JoinSet<(Value, Vec<Value>)> = JoinSet::new();
        let deadline = tokio::time::sleep(run.timeout);
        tokio::pin!(deadline);
        let end = loop {
            tokio::select! {
                _ = run.ctx.cancel.cancelled() => break End::Cancelled,
                _ = deadline.as_mut() => break End::Cancelled,
                done = tools.join_next(), if !tools.is_empty() => {
                    if let Some(Ok((reply, events))) = done {
                        displays.extend(events.into_iter().map(|e| json!({"type": "status", "event": e})));
                        if send(&proc.stdin, &reply).await.is_err() {
                            break End::Died;
                        }
                    }
                }
                line = proc.lines.next_line() => {
                    let Ok(Some(line)) = line else { break End::Died };
                    let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
                    match msg["type"].as_str().unwrap_or("") {
                        "text" => sink.push(msg["chunk"].as_str().unwrap_or("").as_bytes()),
                        "display" if msg["runId"] == run_id => displays.push(msg["output"].clone()),
                        "tool-call" => {
                            let (lookup, ctx, id) = (run.lookup.clone(), run.ctx.clone(), msg["id"].clone());
                            let (name, args, token) = (msg["name"].as_str().unwrap_or("").to_string(), msg["args"].clone(), call_cancel.clone());
                            tools.spawn(tool_call(lookup, ctx, token, id, name, args));
                        }
                        "host-diff" => {
                            let reply = host_diff(&msg);
                            if send(&proc.stdin, &reply).await.is_err() {
                                break End::Died;
                            }
                        }
                        "result" if msg["runId"] == run_id => break if msg["ok"].as_bool() == Some(true) { End::Done } else { End::Failed(msg["error"].clone()) },
                        _ => {}
                    }
                }
            }
        };
        call_cancel.cancel();
        tools.abort_all();
        Ok(end)
    }
}

/// 도구 호출 하나: 세션 도구를 불러 워커에 보낼 `tool-reply`와 상태 이벤트를 만든다.
async fn tool_call(lookup: ToolLookup, mut ctx: gjc_core::ToolContext, cancel: tokio_util::sync::CancellationToken, id: Value, name: String, args: Value) -> (Value, Vec<Value>) {
    ctx.cancel = cancel;
    let events = Mutex::new(Vec::new());
    let result = call_session_tool(&lookup, &name, args, &ctx, &|e| events.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(e)).await;
    let reply = match result {
        Ok(value) => json!({"type": "tool-reply", "id": id, "reply": {"ok": true, "value": value}}),
        Err(error) => json!({"type": "tool-reply", "id": id, "reply": {"ok": false, "error": {"name": "ToolError", "message": error.message, "isToolError": true, "isDesigned": true}}}),
    };
    (reply, events.into_inner().unwrap_or_default())
}

/// 워커의 `diff()` 도우미가 묻는 네이티브 diff(원본 `structuredPatchHunks(a, b, 3)`)에 답한다.
fn host_diff(msg: &Value) -> Value {
    let to_u16 = |k: &str| msg[k].as_str().unwrap_or("").encode_utf16().collect::<Vec<u16>>();
    let context = msg["context"].as_u64().map(|c| c as u32);
    let hunks: Vec<Value> = crate::patch::jsdiff::structured_patch_hunks_u16(&to_u16("a"), &to_u16("b"), context)
        .into_iter()
        .map(|h| json!({"oldStart": h.old_start, "oldLines": h.old_lines, "newStart": h.new_start, "newLines": h.new_lines, "lines": h.lines.iter().map(|l| String::from_utf16_lossy(l)).collect::<Vec<_>>()}))
        .collect();
    json!({"type": "host-diff-reply", "id": msg["id"], "hunks": hunks})
}

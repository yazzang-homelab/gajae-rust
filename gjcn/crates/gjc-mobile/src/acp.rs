//! `gjc --mode=acp`와 줄 단위 JSON-RPC 2.0으로 말하는 클라이언트. 원본 `bridge/src/acp.ts`.
//!
//! 브리지는 fs·terminal 능력을 알리지 않으므로 gjc가 도구를 모두 호스트에서 직접 돌린다.
//! gjc가 브리지에 보내는 요청은 `session/request_permission` 하나뿐이다.
//!
//! 실행 모델: tokio `current_thread` + `LocalSet`. 표준 출력을 읽는 작업이 알림은 그 자리에서 처리기에 넘기고
//! (원본처럼 받은 순서대로, 동기로), 응답은 기다리던 쪽을 깨운다.
//!
//! 원본과 다른 점:
//! - gjc → 브리지 요청의 답을 처리기가 [`AcpProcess::respond`]로 직접 쓴다(원본은 처리기가 돌려준 Promise가 끝나면 쓴다).
//!   승인 답과 그 뒤의 `session/cancel`이 원본과 같은 순서로 나가게 하려는 것이다(원본에서는 마이크로태스크 순서가 그것을 보장한다).
//! - 요청을 보낸 뒤 프로세스가 죽으면 원본과 같은 오류(`-32000`)로 끝나지만, 응답 대기 중에 이 객체가 버려져도 같은 오류로 끝난다.
//! - 종료 코드: 신호로 죽으면 `None`이다(원본 Bun은 `exited`가 주는 값을 그대로 쓴다).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::rc::{Rc, Weak};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};

use crate::rpc::{INTERNAL, RpcError, RpcResult};

/// 종료 뒤 표준 오류의 마지막 줄을 기다리는 시간. 떼어 낸 자식(SDK 브로커)이 파이프를 쥐고 있을 수 있어 끝까지 기다리지 않는다. `acp.ts:33`.
const STDERR_DRAIN_MS: u64 = 500;
/// 종료 사유에 싣는 표준 오류 꼬리의 길이(UTF-16 단위). 브리지의 300자 실패 로그 줄에 들어가게. `acp.ts:35`.
const EXIT_REASON_CHARS: usize = 240;
/// 간직하는 표준 오류 꼬리의 길이(UTF-16 단위). `acp.ts:119`.
const STDERR_TAIL_CHARS: usize = 8192;

/// 자식 프로세스 실행 방법. `acp.ts:17-21`.
#[derive(Debug, Clone, Default)]
pub struct AcpSpawnOptions {
    pub command: Vec<String>,
    pub cwd: Option<String>,
    /// 물려받은 환경에 덮어쓸 값.
    pub env: Vec<(String, String)>,
}

/// `Send`가 아닌 미래값(브리지는 한 스레드에서 돈다).
pub type LocalFuture<T> = Pin<Box<dyn Future<Output = T>>>;

/// gjc에서 오는 것을 받는 쪽. `acp.ts:10-15`.
pub trait AcpHandlers {
    fn on_notification(&self, acp: &Rc<AcpProcess>, method: &str, params: Value);
    /// gjc → 브리지 요청. 처리기는 지금이든 나중이든 [`AcpProcess::respond`]에 `id`를 넘겨 한 번 답한다.
    fn on_request(&self, acp: &Rc<AcpProcess>, id: Value, method: &str, params: Value);
    fn on_exit(&self, acp: &Rc<AcpProcess>, code: Option<i32>);
}

/// "gjc ACP process exited (code 1): <stderr 꼬리>". 시작 실패의 까닭을 로그와 폰에서 볼 수 있게 한다. `acp.ts:38-42`.
pub fn exit_message(code: Option<i32>, stderr_tail: &str) -> String {
    let cleaned = strip_ansi_colors(stderr_tail);
    let reason = last_utf16_units(&collapse_newlines(cleaned.trim()), EXIT_REASON_CHARS);
    let code = code.map_or_else(|| "signal".to_string(), |c| c.to_string());
    if reason.is_empty() { format!("gjc ACP process exited (code {code})") } else { format!("gjc ACP process exited (code {code}): {reason}") }
}

/// `\x1b[…m`(색 코드)을 지운다. `acp.ts:40`의 `/\x1b\[[0-9;]*m/g`.
fn strip_ansi_colors(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("\x1b[") {
        let (before, after) = rest.split_at(at);
        out.push_str(before);
        let body = after.get(2..).unwrap_or("");
        let params = body.trim_start_matches(|c: char| c.is_ascii_digit() || c == ';');
        match params.strip_prefix('m') {
            Some(tail) => rest = tail,
            None => {
                out.push_str("\x1b[");
                rest = body;
            }
        }
    }
    out.push_str(rest);
    out
}

/// `/\s*\n\s*/g` → `" | "`.
fn collapse_newlines(text: &str) -> String {
    let mut parts = text.split('\n').map(str::trim);
    let mut out = String::new();
    let mut pending_blank = false;
    if let Some(first) = parts.next() {
        out.push_str(first.trim_end());
    }
    // 빈 줄이 이어져도 구분자는 하나다(정규식이 줄바꿈과 그 둘레 공백을 한 덩어리로 삼킨다).
    for part in parts {
        if part.is_empty() {
            pending_blank = true;
            continue;
        }
        out.push_str(" | ");
        out.push_str(part);
        pending_blank = false;
    }
    if pending_blank {
        out.push_str(" | ");
    }
    out
}

/// JS `text.slice(-n)`: 끝에서 UTF-16 단위 `n`개. 경계에 걸린 서로게이트 쌍은 뺀다.
pub(crate) fn last_utf16_units(text: &str, n: usize) -> String {
    let mut units = 0usize;
    let mut start = text.len();
    for (index, ch) in text.char_indices().rev() {
        units += ch.len_utf16();
        if units > n {
            break;
        }
        start = index;
    }
    text.get(start..).unwrap_or("").to_string()
}

/// JS `text.slice(0, n)`: 앞에서 UTF-16 단위 `n`개. 경계에 걸린 서로게이트 쌍은 뺀다.
pub(crate) fn first_utf16_units(text: &str, n: usize) -> String {
    let mut units = 0usize;
    let mut end = 0usize;
    for ch in text.chars() {
        units += ch.len_utf16();
        if units > n {
            break;
        }
        end += ch.len_utf8();
    }
    text.get(..end).unwrap_or("").to_string()
}

type Waiter = oneshot::Sender<RpcResult>;

/// 살아 있는 `gjc --mode=acp` 프로세스 하나.
pub struct AcpProcess {
    next_id: Cell<u64>,
    pending: RefCell<HashMap<u64, Waiter>>,
    closed: Cell<bool>,
    stderr_tail: RefCell<String>,
    lines: mpsc::UnboundedSender<String>,
    /// 자식이 끝나 거둬졌는가. 그 뒤로는 pid가 다른 프로세스의 것일 수 있어 신호를 보내지 않는다.
    reaped: Cell<bool>,
    pid: Option<u32>,
}

impl AcpProcess {
    /// 자식을 띄우고 읽기·쓰기·종료 감시 작업을 건다. `LocalSet` 안에서 불러야 한다. `acp.ts:52-73`.
    pub fn spawn(options: &AcpSpawnOptions, handlers: Weak<dyn AcpHandlers>) -> RpcResult<Rc<AcpProcess>> {
        let Some((program, args)) = options.command.split_first() else { return Err(RpcError::plain("gjc ACP command is empty")) };
        let mut command = Command::new(program);
        command.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        if let Some(cwd) = &options.cwd {
            command.current_dir(cwd);
        }
        for (key, value) in &options.env {
            command.env(key, value);
        }
        let mut child = command.spawn().map_err(|e| RpcError::plain(format!("gjc ACP 프로세스를 띄우지 못했습니다({program}): {e}")))?;
        let (Some(mut stdin), Some(stdout), Some(mut stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
            return Err(RpcError::plain("gjc ACP 프로세스의 표준 입출력을 잡지 못했습니다"));
        };
        let (lines, mut outgoing) = mpsc::unbounded_channel::<String>();
        let acp = Rc::new(AcpProcess {
            next_id: Cell::new(1),
            pending: RefCell::new(HashMap::new()),
            closed: Cell::new(false),
            stderr_tail: RefCell::new(String::new()),
            lines,
            reaped: Cell::new(false),
            pid: child.id(),
        });

        // 쓰기: 보낸 순서대로 한 줄씩. 자식이 표준 입력을 닫으면 조용히 끝낸다(종료 감시가 뒤를 맡는다).
        tokio::task::spawn_local(async move {
            while let Some(line) = outgoing.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
            }
        });

        // 표준 출력: 줄마다 처리. `acp.ts:101-114`.
        let reader = Rc::downgrade(&acp);
        let reader_handlers = handlers.clone();
        tokio::task::spawn_local(async move {
            let mut stdout = BufReader::new(stdout);
            let mut raw = Vec::new();
            loop {
                raw.clear();
                match stdout.read_until(b'\n', &mut raw).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let text = String::from_utf8_lossy(&raw);
                let line = text.trim();
                if line.is_empty() {
                    continue;
                }
                let (Some(acp), Some(handlers)) = (reader.upgrade(), reader_handlers.upgrade()) else { break };
                acp.dispatch(&handlers, line);
            }
        });

        // 표준 오류: 꼬리만 간직한다. `acp.ts:116-121`.
        let tail = Rc::downgrade(&acp);
        let stderr_done = tokio::task::spawn_local(async move {
            let mut chunk = [0u8; 4096];
            loop {
                match stderr.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let Some(acp) = tail.upgrade() else { break };
                        let text = String::from_utf8_lossy(chunk.get(..n).unwrap_or(&[])).into_owned();
                        let mut held = acp.stderr_tail.borrow_mut();
                        held.push_str(&text);
                        *held = last_utf16_units(&held, STDERR_TAIL_CHARS);
                    }
                }
            }
        });

        // 종료 감시. `acp.ts:63-72`.
        let exiting = Rc::downgrade(&acp);
        tokio::task::spawn_local(async move {
            let code = child.wait().await.ok().and_then(|status| status.code());
            if let Some(acp) = exiting.upgrade() {
                acp.reaped.set(true);
            }
            let _ = tokio::time::timeout(Duration::from_millis(STDERR_DRAIN_MS), stderr_done).await;
            let Some(acp) = exiting.upgrade() else { return };
            acp.closed.set(true);
            let error = RpcError::new(-32000, exit_message(code, &acp.stderr_tail.borrow()));
            let waiters: Vec<Waiter> = acp.pending.borrow_mut().drain().map(|(_, waiter)| waiter).collect();
            for waiter in waiters {
                let _ = waiter.send(Err(error.clone()));
            }
            if let Some(handlers) = handlers.upgrade() {
                handlers.on_exit(&acp, code);
            }
        });
        Ok(acp)
    }

    /// 프로세스가 끝났는가. `acp.ts:75-77`.
    pub fn closed(&self) -> bool {
        self.closed.get()
    }

    /// 표준 오류의 마지막 8192단위. `acp.ts:50`.
    pub fn stderr_tail(&self) -> String {
        self.stderr_tail.borrow().clone()
    }

    /// 요청을 보내고 응답을 기다리는 미래값을 돌려준다. 요청은 부르는 즉시 나간다(미래값을 기다리지 않아도). `acp.ts:79-86`.
    pub fn request(&self, method: &str, params: Value) -> impl Future<Output = RpcResult> + 'static + use<> {
        let waiting = if self.closed.get() {
            None
        } else {
            let id = self.next_id.get();
            self.next_id.set(id + 1);
            let (tx, rx) = oneshot::channel();
            self.pending.borrow_mut().insert(id, tx);
            self.write(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
            Some(rx)
        };
        async move {
            match waiting {
                None => Err(RpcError::new(-32000, "gjc ACP process is not running")),
                Some(rx) => rx.await.unwrap_or_else(|_| Err(RpcError::new(-32000, "gjc ACP process is not running"))),
            }
        }
    }

    /// 알림을 보낸다. `acp.ts:88-90`.
    pub fn notify(&self, method: &str, params: Value) {
        if !self.closed.get() {
            self.write(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
        }
    }

    /// 프로세스에 SIGTERM을 보낸다(원본 Bun의 `proc.kill()`과 같은 신호). 그 자리에서 보내므로 곧바로 프로세스를 끝내도 된다. `acp.ts:92-94`.
    pub fn kill(&self) {
        if self.reaped.get() {
            return;
        }
        if let Some(pid) = self.pid.and_then(|pid| i32::try_from(pid).ok()) {
            // 이미 끝난 프로세스라면 실패하고, 그래도 할 일은 없다.
            let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), nix::sys::signal::Signal::SIGTERM);
        }
    }

    /// gjc → 브리지 요청에 답한다. 일반 예외는 `-32603`으로 간다. `acp.ts:132-140`.
    pub fn respond(&self, id: &Value, outcome: RpcResult) {
        match outcome {
            Ok(result) => self.write(&json!({"jsonrpc": "2.0", "id": id, "result": result})),
            Err(error) => {
                let code = if error.acp { error.code } else { INTERNAL };
                self.write(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": error.message}}));
            }
        }
    }

    /// 자식의 pid(시험용).
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    fn write(&self, message: &Value) {
        // 받는 쪽(쓰기 작업)이 끝났으면 프로세스가 죽은 것이고, 종료 감시가 대기 중인 요청을 끝낸다.
        let _ = self.lines.send(format!("{message}\n"));
    }

    /// 한 줄 처리. `acp.ts:123-152`.
    fn dispatch(self: &Rc<Self>, handlers: &Rc<dyn AcpHandlers>, line: &str) {
        // gjc는 표준 출력에 JSON-RPC만 쓴다. 그 밖의 것은 버린다.
        let Ok(mut message) = serde_json::from_str::<Value>(line) else { return };
        let method = message.get("method").and_then(Value::as_str).map(str::to_string);
        let has_method = message.get("method").is_some();
        let id = message.get("id").cloned();
        let params = message.get_mut("params").map(Value::take).unwrap_or(Value::Null);
        if has_method {
            // 원본은 method가 문자열이 아니어도 처리기에 넘긴다. 처리기는 문자열만 알아보므로 빈 이름으로 넘겨도 결과가 같다.
            let method = method.unwrap_or_default();
            match id {
                Some(id) => handlers.on_request(self, id, &method, params),
                None => handlers.on_notification(self, &method, params),
            }
            return;
        }
        let Some(id) = id.as_ref().and_then(Value::as_u64) else { return };
        let Some(waiter) = self.pending.borrow_mut().remove(&id) else { return };
        let outcome = match message.get_mut("error").map(Value::take).filter(crate::state::js_truthy) {
            Some(error) => Err(RpcError {
                code: error.get("code").and_then(Value::as_i64).unwrap_or(INTERNAL),
                message: error.get("message").map(crate::state::js_string).unwrap_or_default(),
                data: error.get("data").cloned(),
                acp: true,
            }),
            None => Ok(message.get_mut("result").map(Value::take).unwrap_or(Value::Null)),
        };
        let _ = waiter.send(outcome);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 종료_문구는_색_코드를_지우고_줄을_잇고_꼬리만_싣는다() {
        assert_eq!(exit_message(Some(1), ""), "gjc ACP process exited (code 1)");
        assert_eq!(exit_message(None, "  \n"), "gjc ACP process exited (code signal)");
        assert_eq!(exit_message(Some(2), "\x1b[31merror:\x1b[0m bad flag\n  at main\n\n"), "gjc ACP process exited (code 2): error: bad flag | at main");
        let long = "가".repeat(300);
        let message = exit_message(Some(1), &long);
        assert_eq!(message.chars().filter(|c| *c == '가').count(), 240, "꼬리 240단위만 남는다");
        assert_eq!(strip_ansi_colors("a\x1b[1;32mb\x1b[Kc"), "ab\x1b[Kc", "m으로 끝나는 색 코드만 지운다");
        assert_eq!(last_utf16_units("a😀b", 2), "b", "경계에 걸린 서로게이트 쌍은 뺀다");
        assert_eq!(last_utf16_units("a😀b", 3), "😀b");
    }

    struct Recorder {
        notes: RefCell<Vec<(String, Value)>>,
        exits: RefCell<Vec<Option<i32>>>,
    }

    impl AcpHandlers for Recorder {
        fn on_notification(&self, _acp: &Rc<AcpProcess>, method: &str, params: Value) {
            self.notes.borrow_mut().push((method.to_string(), params));
        }
        fn on_request(&self, acp: &Rc<AcpProcess>, id: Value, method: &str, params: Value) {
            acp.respond(&id, if method == "ask" { Ok(json!({"echo": params})) } else { Err(RpcError::new(-32601, "no")) });
        }
        fn on_exit(&self, _acp: &Rc<AcpProcess>, code: Option<i32>) {
            self.exits.borrow_mut().push(code);
        }
    }

    fn shell(script: &str) -> AcpSpawnOptions {
        AcpSpawnOptions { command: vec!["/bin/sh".into(), "-c".into(), script.into()], cwd: None, env: vec![("ACP_TEST_VALUE".into(), "값".into())] }
    }

    async fn settle() {
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn 요청과_알림과_역방향_요청과_종료를_주고받는다() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let recorder = Rc::new(Recorder { notes: RefCell::new(Vec::new()), exits: RefCell::new(Vec::new()) });
                let handlers: Rc<dyn AcpHandlers> = recorder.clone();
                // 첫 줄(요청 1)을 읽고: 잡음 한 줄, 알림, 역방향 요청 둘, 오류 응답. 역방향 요청의 답 두 줄을 읽은 뒤 요청 2에는 결과로 답한다.
                let script = r#"read first; echo 'not json'; echo '{"jsonrpc":"2.0","method":"session/update","params":{"n":1}}';
echo '{"jsonrpc":"2.0","id":"a","method":"ask","params":{"q":1}}'; echo '{"jsonrpc":"2.0","id":7,"method":"other"}';
echo '{"jsonrpc":"2.0","id":1,"error":{"code":-32002,"message":"nope","data":{"code":"x"}}}';
read a1; read a2; read second; echo "{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"env\":\"$ACP_TEST_VALUE\"}}";
echo "$first" >&2; echo "$a1" >&2; echo "$a2" >&2; exit 3"#;
                let acp = AcpProcess::spawn(&shell(script), Rc::downgrade(&handlers)).unwrap();
                let failed = acp.request("initialize", json!({"v": 1})).await.unwrap_err();
                assert_eq!((failed.code, failed.message.as_str(), failed.kind()), (-32002, "nope", Some("x")));
                assert_eq!(acp.request("second", Value::Null).await.unwrap(), json!({"env": "값"}));
                let after_exit = loop {
                    settle().await;
                    if acp.closed() {
                        break acp.request("late", Value::Null).await.unwrap_err();
                    }
                };
                assert_eq!(after_exit.message, "gjc ACP process is not running");
                assert_eq!(*recorder.exits.borrow(), vec![Some(3)]);
                assert_eq!(*recorder.notes.borrow(), vec![("session/update".to_string(), json!({"n": 1}))]);
                let stderr = acp.stderr_tail();
                assert!(stderr.contains(r#""method":"initialize""#) && stderr.contains(r#""params":{"v":1}"#), "요청 줄이 자식에게 갔다: {stderr}");
                assert!(stderr.contains(r#"{"jsonrpc":"2.0","id":"a","result":{"echo":{"q":1}}}"#), "역방향 요청의 결과: {stderr}");
                assert!(stderr.contains(r#"{"jsonrpc":"2.0","id":7,"error":{"code":-32601,"message":"no"}}"#), "역방향 요청의 오류: {stderr}");
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn 기다리던_요청은_프로세스가_죽으면_종료_문구로_끝나고_끝내기는_종료_신호를_보낸다() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let recorder = Rc::new(Recorder { notes: RefCell::new(Vec::new()), exits: RefCell::new(Vec::new()) });
                let handlers: Rc<dyn AcpHandlers> = recorder.clone();
                let acp = AcpProcess::spawn(&shell("echo 'boom: no model' >&2; exit 9"), Rc::downgrade(&handlers)).unwrap();
                let error = acp.request("initialize", Value::Null).await.unwrap_err();
                assert_eq!((error.code, error.message.as_str()), (-32000, "gjc ACP process exited (code 9): boom: no model"));

                // SIGTERM을 잡아 표시를 남기는 자식: SIGKILL이었다면 표시가 없다.
                let acp = AcpProcess::spawn(&shell("trap 'echo got-term >&2; exit 0' TERM; echo '{\"jsonrpc\":\"2.0\",\"method\":\"ready\"}'; while :; do sleep 0.05; done"), Rc::downgrade(&handlers)).unwrap();
                while recorder.notes.borrow().is_empty() {
                    settle().await;
                }
                let waiting = acp.request("never", Value::Null);
                acp.kill();
                let error = waiting.await.unwrap_err();
                assert_eq!(error.message, "gjc ACP process exited (code 0): got-term");
                assert_eq!(recorder.exits.borrow().len(), 2);
            })
            .await;
    }
}

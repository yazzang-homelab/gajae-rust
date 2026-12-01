//! bun 확장 호스트 자식 프로세스와 JSON 줄 프로토콜(설계 `appclone/extension-host-design.md`).
//!
//! 자식은 std 스레드 3개(쓰기·읽기·stderr)로 몰아 어떤 tokio 런타임에서도 부를 수 있게 한다.
//! 응답(`result`/`error`)은 id로 기다리는 oneshot에, 도구 진행(`update`)은 실행마다 단 한 채널에 돌린다.
//! `handler_error`·`unsupported`·`ui.notify`는 화면 싱크(`UiEvent`)로 간다. 싱크가 없으면(print·host) 원본 print 모드의 자리
//! (`runner.onError` → stderr)에 맞춰 stderr에 쓴다.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;

/// 확장 호스트 번들(커밋한 생성물. `assets/build-extension-host.sh`가 다시 만든다).
pub const HOST_BUNDLE: &str = include_str!("../../assets/extension-host.js");

/// `loaded` 응답의 확장 하나.
#[derive(Debug, Clone)]
pub struct LoadedExtension {
    pub tools: Vec<LoadedTool>,
    pub events: Vec<String>,
    /// `registerCommand`로 올린 명령(이름, 설명).
    pub commands: Vec<(String, Option<String>)>,
}

#[derive(Debug, Clone)]
pub struct LoadedTool {
    pub name: String,
    pub label: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug)]
pub struct LoadReport {
    pub extensions: Vec<LoadedExtension>,
    /// (경로, 오류). 원본 `LoadExtensionsResult.errors`다.
    pub errors: Vec<(String, String)>,
}

/// 호스트가 보낸 `send_message`를 받는 곳(세션의 작업 장부에 싣는다).
pub type MessageSink = Arc<dyn Fn(Value) + Send + Sync>;

/// 화면에 보일 확장 알림(대화형은 대화 영역에 그리고, 화면이 없으면 stderr에 쓴다).
#[derive(Debug, Clone, PartialEq)]
pub enum UiEvent {
    /// `ctx.ui.notify(message, type)`. `kind`는 `info`·`warning`·`error`.
    Notify { message: String, kind: String },
    /// 처리기·명령 오류(원본 `runner.emitError`).
    HandlerError { path: String, error: String },
    /// 이 판에 없는 확장 API를 불렀다(한 번만 온다).
    Unsupported { api: String },
}

/// 화면 알림을 받는 곳.
pub type UiSink = Arc<dyn Fn(UiEvent) + Send + Sync>;

/// 확장 명령이 맡긴 세션 조작(원본 `ExtensionCommandContextActions`의 `compact` 따위). 답은 [`Host::reply_op`]로 보낸다.
#[derive(Debug, Clone)]
pub struct SessionOp {
    pub id: u64,
    pub op: String,
    pub args: Value,
}

/// 세션 조작을 받는 곳(세션을 쥔 쪽이 차례가 되면 실행하고 답한다).
pub type OpSink = Arc<dyn Fn(SessionOp) + Send + Sync>;

struct State {
    pending: HashMap<u64, oneshot::Sender<Result<Value, String>>>,
    updates: HashMap<u64, Box<dyn Fn(Value) + Send>>,
    sink: Option<MessageSink>,
    ui: Option<UiSink>,
    ops: Option<OpSink>,
}

/// 화면 알림을 싱크로 보내고, 싱크가 없으면 원본 print 모드처럼 stderr에 쓴다(`notify`는 화면이 없으면 오지 않는다).
fn deliver_ui(state: &Arc<Mutex<State>>, event: UiEvent) {
    let sink = state.lock().unwrap_or_else(|e| e.into_inner()).ui.clone();
    match (sink, event) {
        (Some(sink), event) => sink(event),
        (None, UiEvent::HandlerError { path, error }) => eprintln!("Extension error ({path}): {error}"),
        (None, UiEvent::Unsupported { api }) => eprintln!("gjcn: extension API {api} is not supported yet"),
        (None, UiEvent::Notify { .. }) => {}
    }
}

/// 살아 있는 호스트 하나. `Drop`은 shutdown을 보내고 잠시 뒤 죽인다.
pub struct Host {
    child: Arc<Mutex<Child>>,
    stdin: Arc<Mutex<ChildStdin>>,
    state: Arc<Mutex<State>>,
    next_id: AtomicU64,
}

/// bun 실행 파일을 찾는다(원본 계획: `GJC_EXTENSION_RUNTIME` → PATH의 `bun` → `~/.bun/bin/bun`).
pub fn find_bun(home: &Path) -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("GJC_EXTENSION_RUNTIME") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Some(path);
        }
    }
    if let Some(path) = find_in_path("bun") {
        return Some(path);
    }
    let fallback = home.join(".bun/bin/bun");
    if fallback.is_file() { Some(fallback) } else { None }
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// 번들을 `<agentDir>/cache/`에 내용 해시 이름으로 한 번 쓰고 경로를 돌려준다(설계: 실행할 때 해시 이름으로 쓴다).
pub fn materialize_bundle(agent_dir: &Path) -> Result<PathBuf, String> {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    HOST_BUNDLE.hash(&mut hasher);
    let cache = agent_dir.join("cache");
    std::fs::create_dir_all(&cache).map_err(|e| format!("cannot create {}: {e}", cache.display()))?;
    let file = cache.join(format!("extension-host-{:016x}.js", hasher.finish()));
    let current = std::fs::read(&file).unwrap_or_default();
    if current.as_slice() != HOST_BUNDLE.as_bytes() {
        std::fs::write(&file, HOST_BUNDLE).map_err(|e| format!("cannot write {}: {e}", file.display()))?;
    }
    Ok(file)
}

impl Host {
    /// 호스트를 띄운다. bun이 없거나 띄우지 못하면 오류 문자열이다.
    pub fn spawn(bun: &Path, bundle: &Path) -> Result<Host, String> {
        let mut child = Command::new(bun)
            .arg(bundle)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // 확장이 터미널 상태를 묻지 않게(원본은 같은 프로세스지만, 확장은 보통 process.stdout를 직접 만지지 않는다).
            .env("CI", "1")
            .spawn()
            .map_err(|e| format!("failed to spawn {}: {e}", bun.display()))?;
        let stdin = child.stdin.take().ok_or("extension host stdin unavailable")?;
        let stdout = child.stdout.take().ok_or("extension host stdout unavailable")?;
        let stderr = child.stderr.take().ok_or("extension host stderr unavailable")?;
        let state = Arc::new(Mutex::new(State { pending: HashMap::new(), updates: HashMap::new(), sink: None, ui: None, ops: None }));
        let stdin = Arc::new(Mutex::new(stdin));
        // 읽기 스레드: 줄을 파싱해 기다리는 쪽에 돌린다.
        {
            let state = state.clone();
            let stdin = stdin.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    handle_line(&state, &stdin, &line);
                }
                // stdout가 닫히면(호스트가 죽음) 기다리는 모두를 실패로 돌린다.
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                for (_, waiter) in guard.pending.drain() {
                    let _ = waiter.send(Err("extension host exited".into()));
                }
            });
        }
        // stderr 스레드: 호스트 로그는 gjcn 로그(stderr)로 흘린다.
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(std::result::Result::ok) {
                eprintln!("gjcn: extension host: {line}");
            }
        });
        Ok(Host { child: Arc::new(Mutex::new(child)), stdin, state, next_id: AtomicU64::new(1) })
    }

    fn write_line(&self, line: &str) -> Result<(), String> {
        write_to(&self.stdin, line)
    }

    /// 왕복 요청 하나를 보내고 답을 기다리는 수신자를 돌려준다.
    fn roundtrip(&self, payload: Value) -> Result<oneshot::Receiver<Result<Value, String>>, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        let mut body = payload;
        body["id"] = json!(id);
        self.state.lock().unwrap_or_else(|e| e.into_inner()).pending.insert(id, tx);
        if let Err(error) = self.write_line(&body.to_string()) {
            self.state.lock().unwrap_or_else(|e| e.into_inner()).pending.remove(&id);
            return Err(error);
        }
        Ok(rx)
    }

    /// 싣기를 보내고 `loaded`를 기다린다.
    pub async fn load(&self, paths: &[PathBuf], cwd: &Path, active_tools: &[String]) -> Result<LoadReport, String> {
        let (tx, rx) = oneshot::channel();
        // `loaded`는 id가 없는 첫 응답이다. id 0 자리에 둔다.
        self.state.lock().unwrap_or_else(|e| e.into_inner()).pending.insert(0, tx);
        let body = json!({"load": {"paths": paths, "cwd": cwd, "activeTools": active_tools}});
        if let Err(error) = self.write_line(&body.to_string()) {
            self.state.lock().unwrap_or_else(|e| e.into_inner()).pending.remove(&0);
            return Err(error);
        }
        match rx.await {
            Ok(Ok(value)) => Ok(parse_load_report(&value)),
            Ok(Err(error)) => Err(error),
            Err(_) => Err("extension host exited before load finished".into()),
        }
    }

    /// 사건을 보내고 처리기 결과를 기다린다(직렬 계약이 필요한 `before_agent_start`·`tool_call`·끝내기 전 비우기).
    pub async fn emit(&self, name: &str, event: Value, ctx: Value) -> Result<Value, String> {
        let rx = self.roundtrip(json!({"event": event, "name": name, "ctx": ctx}))?;
        rx.await.unwrap_or(Err("extension host exited".into()))
    }

    /// 관찰 사건을 돌려받지 않고 보낸다. 줄이 하나라 차례는 지켜진다.
    pub fn emit_detached(&self, name: &str, event: Value, ctx: Value) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let body = json!({"id": id, "event": event, "name": name, "ctx": ctx});
        if self.write_line(&body.to_string()).is_err() {
            return;
        }
        // 응답은 오지만 기다리는 이가 없으니 버릇 등록 없이 둔다(읽기 스레드가 버린다).
    }

    /// 도구 실행을 시작해 (id, 수신자)를 돌려준다. 중단은 `abort_tool(id)`다.
    pub fn begin_tool(
        &self,
        name: &str,
        tool_call_id: &str,
        params: Value,
        ctx: Value,
        on_update: Option<Box<dyn Fn(Value) + Send>>,
    ) -> Result<(u64, oneshot::Receiver<Result<Value, String>>), String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.pending.insert(id, tx);
            if let Some(update) = on_update {
                guard.updates.insert(id, update);
            }
        }
        let body = json!({"id": id, "tool": name, "toolCallId": tool_call_id, "params": params, "ctx": ctx});
        if let Err(error) = self.write_line(&body.to_string()) {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.pending.remove(&id);
            guard.updates.remove(&id);
            return Err(error);
        }
        Ok((id, rx))
    }

    /// 실행 응답을 기다리며 진행 등록을 거둔다.
    pub async fn finish_tool(&self, id: u64, rx: oneshot::Receiver<Result<Value, String>>) -> Result<Value, String> {
        let answer = rx.await.unwrap_or(Err("extension host exited".into()));
        self.state.lock().unwrap_or_else(|e| e.into_inner()).updates.remove(&id);
        answer
    }

    /// 실행 중인 도구를 끊는다(원본 `abort` → AbortController).
    pub fn abort_tool(&self, id: u64) {
        let _ = self.write_line(&json!({"abort": id}).to_string());
    }

    /// `state{idle}`를 비동기로 맞춘다.
    pub fn set_idle(&self, idle: bool) {
        let _ = self.write_line(&json!({"state": {"idle": idle}}).to_string());
    }

    /// `send_message`를 받을 곳을 바꾼다(세션을 갈아타면 새 세션의 장부로).
    pub fn set_message_sink(&self, sink: MessageSink) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).sink = Some(sink);
    }

    /// 화면 알림을 받을 곳을 건다(대화형 시작).
    pub fn set_ui_sink(&self, sink: UiSink) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).ui = Some(sink);
    }

    /// 세션 조작을 받을 곳을 건다(`None`이면 거둔다). 받을 곳이 없을 때 온 조작은 미지원으로 알리고 빈 값으로 답한다.
    pub fn set_op_sink(&self, sink: Option<OpSink>) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).ops = sink;
    }

    /// 세션 조작의 답. 실패는 확장 쪽에서 그 문구의 `Error`로 던져진다.
    pub fn reply_op(&self, id: u64, outcome: Result<Value, String>) {
        let _ = self.write_line(&op_result(id, outcome).to_string());
    }

    /// Rust 쪽에서 생긴 화면 알림(지원하지 않는 `sendMessage` 갈래 따위)을 같은 길로 보낸다.
    pub fn report_ui(&self, event: UiEvent) {
        deliver_ui(&self.state, event);
    }

    /// 확장 명령을 실행하고 끝나기를 기다린다. 처리했으면 참(그런 이름이 없으면 거짓).
    pub async fn run_command(&self, name: &str, args: &str, ctx: Value) -> Result<bool, String> {
        let rx = self.roundtrip(json!({"command": name, "args": args, "ctx": ctx}))?;
        let value = rx.await.unwrap_or(Err("extension host exited".into()))?;
        Ok(value.as_bool().unwrap_or(false))
    }

    /// 확장 명령의 인자 완성 항목(원본 `getArgumentCompletions`). 없거나 비었으면 `Null`이다.
    pub fn argument_completions(&self, name: &str, prefix: &str) -> Result<oneshot::Receiver<Result<Value, String>>, String> {
        self.roundtrip(json!({"complete": name, "prefix": prefix}))
    }

    /// 끝낼 때: shutdown을 보낸다. 응답은 없고 호스트는 줄을 비우고 나간다.
    pub fn shutdown(&self) {
        let _ = self.write_line(&json!({"shutdown": true}).to_string());
    }

}

impl Drop for Host {
    fn drop(&mut self) {
        self.shutdown();
        let mut guard = self.child.lock().unwrap_or_else(|e| e.into_inner());
        // 평소 끝내기는 session_shutdown 왕복을 기다린 뒤라 여기의 kill은 막줄 안전책이다.
        let _ = guard.kill();
        let _ = guard.wait();
    }
}

/// `loaded` 응답(`{extensions: [{path, tools, events}], errors: [{path, error}]}`)을 푼다. 모르는 칸은 빈 값이다.
fn parse_load_report(value: &Value) -> LoadReport {
    let text = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    let list = |v: &Value, key: &str| v.get(key).and_then(Value::as_array).cloned().unwrap_or_default();
    LoadReport {
        extensions: list(value, "extensions")
            .iter()
            .map(|e| LoadedExtension {
                tools: list(e, "tools")
                    .iter()
                    .map(|t| LoadedTool { name: text(t, "name"), label: text(t, "label"), description: text(t, "description"), parameters: t.get("parameters").cloned().unwrap_or(Value::Null) })
                    .collect(),
                events: list(e, "events").iter().filter_map(|n| n.as_str().map(str::to_string)).collect(),
                commands: list(e, "commands")
                    .iter()
                    .filter_map(|c| Some((c.get("name")?.as_str()?.to_string(), c.get("description").and_then(Value::as_str).map(str::to_string))))
                    .collect(),
            })
            .collect(),
        errors: list(value, "errors").iter().map(|e| (text(e, "path"), text(e, "error"))).collect(),
    }
}

fn write_to(stdin: &Mutex<ChildStdin>, line: &str) -> Result<(), String> {
    let mut guard = stdin.lock().unwrap_or_else(|e| e.into_inner());
    writeln!(guard, "{line}").and_then(|()| guard.flush()).map_err(|e| format!("extension host write failed: {e}"))
}

fn op_result(id: u64, outcome: Result<Value, String>) -> Value {
    match outcome {
        Ok(value) => json!({"op_result": {"id": id, "value": value}}),
        Err(error) => json!({"op_result": {"id": id, "error": error}}),
    }
}

fn handle_line(state: &Arc<Mutex<State>>, stdin: &Mutex<ChildStdin>, line: &str) {
    let Ok(value) = serde_json::from_str::<Value>(line) else { return };
    if let Some(op) = value.get("session_op") {
        let Some(id) = op.get("id").and_then(Value::as_u64) else { return };
        let request = SessionOp { id, op: op.get("op").and_then(Value::as_str).unwrap_or_default().to_string(), args: op.get("args").cloned().unwrap_or(Value::Null) };
        let sink = state.lock().unwrap_or_else(|e| e.into_inner()).ops.clone();
        match sink {
            Some(sink) => sink(request),
            None => {
                deliver_ui(state, UiEvent::Unsupported { api: format!("ctx.{}", request.op) });
                let _ = write_to(stdin, &op_result(id, Ok(Value::Null)).to_string());
            }
        }
        return;
    }
    if let Some(loaded) = value.get("loaded") {
        // `loaded`는 id 0에 걸린다. extensions/errors 통째를 value로 돌린다.
        let waiter = state.lock().unwrap_or_else(|e| e.into_inner()).pending.remove(&0);
        if let Some(waiter) = waiter {
            let _ = waiter.send(Ok(loaded.clone()));
        }
        return;
    }
    if let Some(message) = value.get("send_message") {
        let sink = state.lock().unwrap_or_else(|e| e.into_inner()).sink.clone();
        if let Some(sink) = sink {
            sink(message.clone());
        }
        return;
    }
    if let Some(unsupported) = value.get("unsupported") {
        if let Some(api) = unsupported.get("api").and_then(Value::as_str) {
            deliver_ui(state, UiEvent::Unsupported { api: api.to_string() });
        }
        return;
    }
    if let Some(handler_error) = value.get("handler_error") {
        // 원본 print 모드 `reportRuntimeError`: stderr `Extension error (<path>): <error>`. 대화형은 대화 영역의 오류 줄이다.
        let path = handler_error.get("path").and_then(Value::as_str).unwrap_or("").to_string();
        let error = handler_error.get("error").and_then(Value::as_str).unwrap_or("").to_string();
        deliver_ui(state, UiEvent::HandlerError { path, error });
        return;
    }
    if let Some(notify) = value.get("ui").and_then(|u| u.get("notify")) {
        let message = notify.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        let kind = notify.get("type").and_then(Value::as_str).unwrap_or("info").to_string();
        deliver_ui(state, UiEvent::Notify { message, kind });
        return;
    }
    if let Some(update) = value.get("update") {
        if let Some(id) = update.get("id").and_then(Value::as_u64) {
            let partial = update.get("partial").cloned().unwrap_or(Value::Null);
            // 콜백은 이벤트 채널에 싣는 정도로 가볍다(잠금 안에서 불러도 길지 않다).
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cb) = guard.updates.get(&id) {
                cb(partial);
            }
        }
        return;
    }
    let (id, outcome) = if let Some(result) = value.get("result") {
        (result.get("id").and_then(Value::as_u64), Ok(result.get("value").cloned().unwrap_or(Value::Null)))
    } else if let Some(error) = value.get("error") {
        (error.get("id").and_then(Value::as_u64), Err(error.get("message").and_then(Value::as_str).unwrap_or("extension error").to_string()))
    } else {
        (None, Err(String::new()))
    };
    if let Some(id) = id {
        let waiter = state.lock().unwrap_or_else(|e| e.into_inner()).pending.remove(&id);
        if let Some(waiter) = waiter {
            let _ = waiter.send(outcome);
        }
    }
}

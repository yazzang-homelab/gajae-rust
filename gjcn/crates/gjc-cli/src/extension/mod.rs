//! JS/TS 확장 런타임 1단(설계 `appclone/extension-host-design.md`).
//!
//! 확장 모듈이 하나 이상 발견될 때만 bun 자식(확장 호스트)을 띄운다. 사건은 세션 생애 지점에서
//! 왕복 또는 돌려받지 않는 발사로 보내고, 등록된 도구는 [`tool::ExtensionTool`]이 루프에 싣는다.

pub mod discovery;
pub mod host;
pub mod tool;

use serde_json::{Value, json};
use gjc_core::message::Message;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub use host::{Host, LoadedTool};

/// 사건 ctx의 가변 입력. 실행·이벤트 시점마다 갱신해 두고 도구 실행 때도 같은 값을 쓴다.
#[derive(Debug, Clone, Default)]
pub struct CtxLive {
    pub session_id: String,
    pub model: Option<Value>,
    pub active_tools: Vec<String>,
    pub idle: bool,
    /// 원본 `getContextUsage()`의 값(명령 ctx). 세션 쪽이 바뀔 때마다 갱신한다.
    pub context_usage: Option<Value>,
}

/// 원본 `ExtensionSessionMetadata`. 주 세션은 `main`, 하위 에이전트는 `sub`와 깊이(원본 `isCanonicalSubSession`).
#[derive(Debug, Clone)]
pub struct SessionMeta {
    pub kind: &'static str,
    pub task_depth: u32,
    pub current_agent_type: Option<String>,
}

impl SessionMeta {
    pub fn main() -> Self {
        SessionMeta { kind: "main", task_depth: 0, current_agent_type: None }
    }

    fn json(&self) -> Value {
        let mut meta = json!({"kind": self.kind, "taskDepth": self.task_depth});
        if let Some(agent) = &self.current_agent_type {
            meta["currentAgentType"] = json!(agent);
        }
        meta
    }
}

/// 세션 하나의 확장 관리자. 호스트가 없으면(확장 없음·bun 없음·싣기 실패) 모든 동작은 빠르게 빈 값이다.
pub struct Extensions {
    pub host: Option<Arc<Host>>,
    /// `loaded`가 돌려준 등록 도구(와이어 스키마까지 호스트가 변환해 둔 것).
    pub tools: Vec<LoadedTool>,
    /// 처리기가 있는 사건 이름(원본 `hasHandlers`).
    pub events: std::collections::HashSet<String>,
    /// 싣기 오류(원본 `LoadExtensionsResult.errors`). print는 로그에만 남고 화면에는 나오지 않는다(실측).
    pub load_errors: Vec<(String, String)>,
    /// 확장 명령(이름, 설명). 같은 이름은 나중에 실린 확장이 이긴다(원본 `runner.getCommand`), 목록에는 한 번만 둔다.
    pub commands: Vec<(String, Option<String>)>,
    /// 대화형 별칭(`extension:<이름>` → 확장의 이름). 내장 명령과 겹친 확장 명령을 부르는 길이다.
    aliases: Mutex<std::collections::HashMap<String, String>>,
    cwd: PathBuf,
    has_ui: std::sync::atomic::AtomicBool,
    meta: SessionMeta,
    live: Arc<Mutex<CtxLive>>,
    /// 이번 실행에 실린 컨텍스트 메시지(이벤트 모양).
    injected: Mutex<Vec<Value>>,
    /// 한 번 알린 미지원 동작.
    unsupported: Mutex<std::collections::HashSet<String>>,
    /// `sendMessage`가 맡긴 메시지: 도는 실행에 끼울 steer, 다음 턴에 실을 것(원본 `#pendingNextTurnMessages`), 쉴 때 턴 없이 덧붙일 것.
    outbox: Mutex<Outbox>,
}

/// [`Extensions::bind_jobs`]의 전달 줄. 실행기가 steering·프롬프트 시작·실행 끝에서 꺼낸다.
#[derive(Default)]
struct Outbox {
    steer: Vec<Message>,
    next_turn: Vec<Message>,
    /// 다음 턴 메시지 가운데 `triggerTurn`이 있었다: 실행이 끝나면 그것들로 새 턴을 연다.
    next_turn_trigger: bool,
    append: Vec<Message>,
    /// 쉴 때 `display`인 메시지를 받았다: 대화형은 대화 영역을 세션으로 다시 짓는다(원본 `#applyCustomMessageDisplay`).
    idle_display: bool,
}

/// 확장 메시지(`{customType, content, display, details, attribution?}`)를 세션 custom 메시지로 만든다(원본 `sendCustomMessage`의 `appMessage`).
fn custom_message(message: &Value) -> Message {
    let content = message.get("content").and_then(Value::as_str).unwrap_or_default().to_string();
    let mut out = crate::print::user_message(content.clone(), Vec::new());
    if let Message::User(u) = &mut out {
        u.content = gjc_core::message::UserContent::Text(content);
        u.attribution = Some(message.get("attribution").and_then(Value::as_str).unwrap_or("agent").to_string());
        let details = message.get("details").cloned().filter(|d| !d.is_null());
        u.custom = Some(Box::new(gjc_core::CustomMeta {
            custom_type: message.get("customType").and_then(Value::as_str).unwrap_or_default().to_string(),
            display: message.get("display").and_then(Value::as_bool).unwrap_or(false),
            details,
        }));
    }
    out
}

/// 인자 완성 답을 기다리는 한도(원본은 같은 프로세스라 기다림이 없다; 자식 프로세스 왕복은 보통 몇 ms다).
const COMPLETION_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

impl Extensions {
    pub fn empty(cwd: &Path) -> Extensions {
        Extensions {
            host: None,
            tools: Vec::new(),
            events: std::collections::HashSet::new(),
            load_errors: Vec::new(),
            commands: Vec::new(),
            aliases: Mutex::new(std::collections::HashMap::new()),
            cwd: cwd.to_path_buf(),
            has_ui: std::sync::atomic::AtomicBool::new(false),
            meta: SessionMeta::main(),
            live: Arc::new(Mutex::new(CtxLive { idle: true, ..CtxLive::default() })),
            injected: Mutex::new(Vec::new()),
            unsupported: Mutex::new(std::collections::HashSet::new()),
            outbox: Mutex::default(),
        }
    }

    /// 발견·호스트 기동·싣기까지 동기로 끝낸다(세션 시작이 원래 동기 준비 구간이다).
    /// bun이 없으면 원본 로드 오류 자리에 경로마다 오류를 남기고 확장 없이 계속한다(설계 §방식).
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        agent_dir: &Path,
        cwd: &Path,
        home: &Path,
        settings_extensions: &[String],
        disabled: &[String],
        has_ui: bool,
        meta: SessionMeta,
        active_tools: &[String],
    ) -> Extensions {
        let mut base = Extensions::empty(cwd);
        base.has_ui = std::sync::atomic::AtomicBool::new(has_ui);
        base.meta = meta;
        let (paths, discovery_errors) = discovery::discover(agent_dir, cwd, home, settings_extensions, disabled);
        base.load_errors.extend(discovery_errors);
        if paths.is_empty() {
            return base;
        }
        let Some(bun) = host::find_bun(home) else {
            for path in &paths {
                base.load_errors.push((path.to_string_lossy().to_string(), "bun runtime not found (GJC_EXTENSION_RUNTIME, PATH, ~/.bun/bin/bun)".to_string()));
            }
            return base;
        };
        let bundle = match host::materialize_bundle(agent_dir) {
            Ok(bundle) => bundle,
            Err(error) => {
                for path in &paths {
                    base.load_errors.push((path.to_string_lossy().to_string(), error.clone()));
                }
                return base;
            }
        };
        let host = match Host::spawn(&bun, &bundle) {
            Ok(host) => Arc::new(host),
            Err(error) => {
                for path in &paths {
                    base.load_errors.push((path.to_string_lossy().to_string(), error.clone()));
                }
                return base;
            }
        };
        let load = host.load(&paths, cwd, active_tools);
        match futures::executor::block_on(load) {
            Ok(report) => {
                base.tools = report.extensions.iter().flat_map(|e| e.tools.clone()).collect::<Vec<_>>();
                for ext in &report.extensions {
                    base.events.extend(ext.events.iter().cloned());
                    for (name, description) in &ext.commands {
                        match base.commands.iter_mut().find(|(n, _)| n == name) {
                            Some(slot) => slot.1 = description.clone(),
                            None => base.commands.push((name.clone(), description.clone())),
                        }
                    }
                }
                base.load_errors.extend(report.errors);
                base.host = Some(host);
            }
            Err(error) => {
                for path in &paths {
                    base.load_errors.push((path.to_string_lossy().to_string(), error.clone()));
                }
            }
        }
        base
    }

    /// 원본 `hasHandlers`: 이 사건을 듣는 처리기가 있는가.
    pub fn has_handlers(&self, event: &str) -> bool {
        self.events.contains(event) || self.events.contains("*")
    }

    /// 마지막으로 맞춘 세션 id(세션 파일이 없는 `--no-session`에서도 시작 때 정한 id를 쓴다).
    pub fn session_id(&self) -> String {
        self.live.lock().unwrap_or_else(|e| e.into_inner()).session_id.clone()
    }

    /// 확장 호스트가 떠 있는가. 아니면 모든 사건 보내기를 건너뛴다.
    pub fn active(&self) -> bool {
        self.host.is_some()
    }

    /// 화면이 있는 모드인가(원본 `ctx.hasUI`: TUI만 참).
    pub fn set_has_ui(&self, has_ui: bool) {
        self.has_ui.store(has_ui, std::sync::atomic::Ordering::Relaxed);
    }

    /// 세션 id·모델·활성 도구를 갱신한다(idle은 그대로 둔다).
    pub fn set_session(&self, session_id: &str, model: Option<Value>, active_tools: Vec<String>) {
        let mut guard = self.live.lock().unwrap_or_else(|e| e.into_inner());
        guard.session_id = session_id.to_string();
        guard.model = model;
        guard.active_tools = active_tools;
    }

    /// 실행 시작·끝(원본 `ctx.isIdle()` = `!session.isStreaming`). 호스트에도 알려 도구·감시자가 읽는 값을 맞춘다.
    pub fn set_running(&self, running: bool) {
        if self.host.is_none() {
            return;
        }
        self.live.lock().unwrap_or_else(|e| e.into_inner()).idle = !running;
        self.set_idle(!running);
    }

    /// 확장 `sendMessage`(원본 `sendCustomMessage(message, {...options, origin: "external"})`)의 전달:
    /// - `steer`: 도는 실행이 있으면 다음 턴 경계에 끼우고(steering 줄), 없으면 follow-up이 되어 새 턴을 연다.
    /// - 실행 중 `nextTurn`: 다음 턴에 싣는다. `triggerTurn`이면 실행이 끝난 뒤 그것들로 새 턴을 연다.
    /// - 실행 중 그 밖(`followUp`·없음): 장부의 알림으로 턴 끝 follow-up이 된다(cron·monitor와 같은 길).
    /// - 쉴 때 `triggerTurn`: 장부의 알림으로 새 턴을 연다. 쉴 때 `triggerTurn` 없음: 턴 없이 맥락과 세션에 덧붙인다.
    /// 문자열이 아닌 본문은 전달하지 않고 "not supported yet"을 한 번 알린다.
    pub fn bind_jobs(self: &Arc<Self>, hub: Arc<gjc_core::jobs::JobHub>) {
        let Some(host) = &self.host else { return };
        let this = Arc::downgrade(self);
        host.set_message_sink(Arc::new(move |body: Value| {
            let Some(this) = this.upgrade() else { return };
            let message = body.get("message").cloned().unwrap_or(Value::Null);
            let options = body.get("options").cloned().unwrap_or(Value::Null);
            if !message.get("content").is_some_and(Value::is_string) {
                this.report_unsupported("sendMessage with non-string content");
                return;
            }
            let deliver_as = options.get("deliverAs").and_then(Value::as_str);
            let trigger = options.get("triggerTurn").and_then(Value::as_bool).unwrap_or(false);
            let idle = this.live.lock().unwrap_or_else(|e| e.into_inner()).idle;
            let notice = || {
                hub.push_notice(gjc_core::jobs::Notice {
                    custom_type: message.get("customType").and_then(Value::as_str).unwrap_or_default().to_string(),
                    content: message.get("content").and_then(Value::as_str).unwrap_or_default().to_string(),
                    display: message.get("display").and_then(Value::as_bool).unwrap_or(false),
                    details: message.get("details").cloned().unwrap_or(Value::Null),
                    opens_prompt: true,
                });
            };
            let mut outbox = this.outbox.lock().unwrap_or_else(|e| e.into_inner());
            if idle && message.get("display").and_then(Value::as_bool) == Some(true) {
                outbox.idle_display = true;
            }
            match (deliver_as, idle) {
                (Some("steer"), false) => outbox.steer.push(custom_message(&message)),
                (Some("steer"), true) => notice(),
                (Some("nextTurn"), false) => {
                    outbox.next_turn.push(custom_message(&message));
                    outbox.next_turn_trigger |= trigger;
                }
                (_, false) => notice(),
                (_, true) if trigger => notice(),
                (_, true) => outbox.append.push(custom_message(&message)),
            }
        }));
    }

    /// 쉴 때 `display` 메시지를 받았는지 꺼낸다(대화형이 대화 영역을 다시 짓는다).
    pub fn take_idle_display(&self) -> bool {
        std::mem::take(&mut self.outbox.lock().unwrap_or_else(|e| e.into_inner()).idle_display)
    }

    /// 도는 실행에 끼울 `steer` 메시지를 꺼낸다(실행기의 steering 줄).
    pub fn take_steers(&self) -> Vec<Message> {
        std::mem::take(&mut self.outbox.lock().unwrap_or_else(|e| e.into_inner()).steer)
    }

    /// 쉴 때 턴 없이 덧붙일 메시지를 꺼낸다.
    pub fn take_appends(&self) -> Vec<Message> {
        std::mem::take(&mut self.outbox.lock().unwrap_or_else(|e| e.into_inner()).append)
    }

    /// 다음 턴에 실을 메시지를 꺼낸다(프롬프트 앞에 붙는다).
    pub fn take_next_turn(&self) -> Vec<Message> {
        let mut outbox = self.outbox.lock().unwrap_or_else(|e| e.into_inner());
        outbox.next_turn_trigger = false;
        std::mem::take(&mut outbox.next_turn)
    }

    /// `triggerTurn` 다음 턴 메시지가 기다린다(이 실행 뒤 새 턴이 이어 가므로 원본은 이 실행의 `agent_end`를 내지 않는다).
    pub fn next_turn_triggered(&self) -> bool {
        let outbox = self.outbox.lock().unwrap_or_else(|e| e.into_inner());
        outbox.next_turn_trigger && !outbox.next_turn.is_empty()
    }

    /// 실행이 끝난 뒤 `triggerTurn` 다음 턴 메시지가 있으면 그 마지막을 프롬프트로 꺼낸다(앞의 것은 프롬프트 앞에 실린다).
    pub fn take_next_turn_trigger(&self) -> Option<Message> {
        let mut outbox = self.outbox.lock().unwrap_or_else(|e| e.into_inner());
        if !outbox.next_turn_trigger {
            return None;
        }
        outbox.next_turn_trigger = false;
        outbox.next_turn.pop()
    }

    fn report_unsupported(&self, api: &str) {
        if self.unsupported.lock().unwrap_or_else(|e| e.into_inner()).insert(api.to_string())
            && let Some(host) = &self.host
        {
            host.report_ui(host::UiEvent::Unsupported { api: api.to_string() });
        }
    }

    /// 화면 알림(`ui.notify`·처리기 오류·미지원 API)을 받을 곳을 건다. 대화형만 건다.
    pub fn set_ui_sink(&self, sink: host::UiSink) {
        if let Some(host) = &self.host {
            host.set_ui_sink(sink);
        }
    }

    /// 원본 `getRegisteredCommands(reserved)`: 내장 이름과 겹친 명령은 `extension:<이름>`(겹치면 앞에 `extension:`을 더 붙인다)으로
    /// 바꿔 별칭을 남기고, 자동완성에 보일 (이름, 설명)을 돌려준다.
    pub fn registered_commands(&self, reserved: &dyn Fn(&str) -> bool) -> Vec<(String, Option<String>)> {
        let mut aliases = self.aliases.lock().unwrap_or_else(|e| e.into_inner());
        aliases.clear();
        let mut out: Vec<(String, Option<String>)> = Vec::new();
        for (name, description) in &self.commands {
            if !reserved(name) {
                out.push((name.clone(), description.clone()));
                continue;
            }
            let mut alias = format!("extension:{name}");
            while reserved(&alias) || self.commands.iter().any(|(n, _)| *n == alias) || aliases.contains_key(&alias) {
                alias = format!("extension:{alias}");
            }
            aliases.insert(alias.clone(), name.clone());
            out.push((alias, description.clone()));
        }
        out
    }

    /// 확장 명령의 인자 완성(원본 `getArgumentCompletions`, 별칭은 확장의 이름으로 바꿔 묻는다). 입력창이 기다리므로 답이
    /// [`COMPLETION_WAIT`] 안에 오지 않으면 완성 없음으로 끝낸다. 항목은 (value, label, description)이다.
    pub fn argument_completions(&self, name: &str, prefix: &str) -> Option<Vec<(String, String, Option<String>)>> {
        let host = self.host.as_ref()?;
        let real = self.aliases.lock().unwrap_or_else(|e| e.into_inner()).get(name).cloned().unwrap_or_else(|| name.to_string());
        let rx = host.argument_completions(&real, prefix).ok()?;
        let (tx, wait) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("gjcn-ext-complete".into())
            .spawn(move || {
                let _ = tx.send(futures::executor::block_on(rx));
            })
            .ok()?;
        let value = wait.recv_timeout(COMPLETION_WAIT).ok()?.ok()?.ok()?;
        let items: Vec<(String, String, Option<String>)> = value
            .as_array()?
            .iter()
            .filter_map(|item| {
                let value = item.get("value")?.as_str()?.to_string();
                let label = item.get("label").and_then(Value::as_str).map_or_else(|| value.clone(), str::to_string);
                Some((value, label, item.get("description").and_then(Value::as_str).map(str::to_string)))
            })
            .collect();
        (!items.is_empty()).then_some(items)
    }

    /// `/이름 인자`가 확장 명령이면 (확장의 이름, 인자)를 돌려준다(원본 `#tryExecuteExtensionCommand`의 나누기: 첫 빈칸 앞이 이름,
    /// `getCommand`는 별칭을 먼저 본다).
    pub fn match_command<'a>(&self, text: &'a str) -> Option<(String, &'a str)> {
        let rest = text.strip_prefix('/')?;
        let (name, args) = rest.split_once(' ').unwrap_or((rest, ""));
        if let Some(real) = self.aliases.lock().unwrap_or_else(|e| e.into_inner()).get(name) {
            return Some((real.clone(), args));
        }
        self.commands.iter().any(|(n, _)| n == name).then(|| (name.to_string(), args))
    }

    /// 확장 명령을 실행하고 끝나기를 기다린다(처리기 오류는 화면 알림으로 가고 명령은 처리된 것이다).
    pub async fn run_command(&self, name: &str, args: &str) -> bool {
        let Some(host) = self.host.clone() else { return false };
        match host.run_command(name, args, self.ctx_json()).await {
            Ok(handled) => handled,
            Err(error) => {
                host.report_ui(host::UiEvent::HandlerError { path: format!("command:{name}"), error });
                true
            }
        }
    }

    /// 대화형: 명령을 배경 스레드에서 돌린다(원본 `submitText`는 명령을 기다리는 동안에도 화면이 돌고 다른 제출을 받는다).
    pub fn spawn_command(self: &Arc<Self>, name: &str, args: &str) {
        let (this, name, args) = (self.clone(), name.to_string(), args.to_string());
        let spawned = std::thread::Builder::new().name("gjcn-ext-command".into()).spawn(move || {
            futures::executor::block_on(this.run_command(&name, &args));
        });
        drop(spawned);
    }

    /// 실행에 새로 싣는 컨텍스트 메시지(포트의 `begin_run`): 원본은 이것도 `message_start`로 내고 `agent_end`의 메시지에 넣는다.
    pub fn set_injected(&self, injected: Vec<Value>) {
        *self.injected.lock().unwrap_or_else(|e| e.into_inner()) = injected;
    }

    /// 루프 이벤트 관찰자(`LoopConfig::on_event`). 호스트가 없으면 걸지 않는다.
    pub fn observer(self: &Arc<Self>) -> Option<Arc<dyn Fn(&gjc_core::AgentEvent) + Send + Sync>> {
        self.host.as_ref()?;
        let this = self.clone();
        Some(Arc::new(move |event| this.observe(event)))
    }

    /// 세션 이벤트를 확장 사건으로 옮긴다(원본 `#emitExtensionEvent`): `agent_start`·`agent_end`·`message_start`.
    /// 관찰 사건이라 돌려받지 않는다(호스트 줄이 하나라 차례는 지켜진다). `agent_end` 처리기에서는 이미 쉬는 중이다.
    fn observe(&self, event: &gjc_core::AgentEvent) {
        use gjc_core::AgentEvent;
        match event {
            AgentEvent::AgentStart => {
                self.live.lock().unwrap_or_else(|e| e.into_inner()).idle = false;
                self.set_idle(false);
                if self.has_handlers("agent_start") {
                    self.emit_detached("agent_start", json!({"type": "agent_start"}));
                }
                // 원본 차례: agent_start → 실린 컨텍스트 메시지 → 프롬프트.
                if self.has_handlers("message_start") {
                    let injected = self.injected.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    for message in injected {
                        self.emit_detached("message_start", json!({"type": "message_start", "message": message}));
                    }
                }
            }
            // 실행 뒤 `nextTurn`+`triggerTurn` 턴이 이어 가면 원본은 이 실행의 `agent_end`를 내지 않는다(`suppressPredecessorAgentEnd`).
            AgentEvent::AgentEnd { .. } if self.next_turn_triggered() => {
                self.injected.lock().unwrap_or_else(|e| e.into_inner()).clear();
            }
            AgentEvent::AgentEnd { messages, stop_reason, .. } => {
                self.live.lock().unwrap_or_else(|e| e.into_inner()).idle = true;
                self.set_idle(true);
                if self.has_handlers("agent_end") {
                    let mut all: Vec<Value> = std::mem::take(&mut *self.injected.lock().unwrap_or_else(|e| e.into_inner()));
                    all.extend(messages.iter().map(event_message));
                    let mut body = json!({"type": "agent_end", "messages": all});
                    if let Some(reason) = stop_reason {
                        body["stopReason"] = json!(reason);
                    }
                    self.emit_detached("agent_end", body);
                } else {
                    self.injected.lock().unwrap_or_else(|e| e.into_inner()).clear();
                }
            }
            AgentEvent::MessageStart { message } if self.has_handlers("message_start") => self.emit_detached("message_start", json!({"type": "message_start", "message": event_message(message)})),
            _ => {}
        }
    }

    /// 원본 `emitBeforeAgentStart`: 처리기가 바꾼 시스템 프롬프트를 돌려준다(바꾸지 않았으면 `None`).
    pub async fn before_agent_start(&self, prompt: &str, system_prompt: &[String]) -> Option<Vec<String>> {
        if !self.has_handlers("before_agent_start") {
            return None;
        }
        let result = self.emit("before_agent_start", json!({"type": "before_agent_start", "prompt": prompt, "systemPrompt": system_prompt})).await?;
        match result.get("systemPrompt")? {
            Value::Array(parts) => Some(parts.iter().map(|p| p.as_str().map_or_else(|| p.to_string(), str::to_string)).collect()),
            Value::String(text) => Some(vec![text.clone()]),
            _ => None,
        }
    }

    /// 원본 `ExtensionToolWrapper.execute`의 `tool_call` 중재를 호출 전 훅으로 건다. 막으면 사유가 오류 결과의 글이다
    /// (원본 `ToolCallBlockedError(reason || "Tool execution was blocked by an extension")`).
    pub fn before_hook(self: &Arc<Self>) -> Option<gjc_agent::BeforeToolCallHook> {
        if !self.has_handlers("tool_call") {
            return None;
        }
        let this = self.clone();
        Some(Arc::new(move |ctx: gjc_agent::BeforeToolCallContext| {
            let this = this.clone();
            Box::pin(async move {
                let event = json!({"type": "tool_call", "toolName": ctx.tool_call.name, "toolCallId": ctx.tool_call.id, "input": ctx.args});
                let host = this.host.clone()?;
                match host.emit("tool_call", event, this.ctx_json()).await {
                    Ok(result) if result.get("block").and_then(Value::as_bool) == Some(true) => Some(gjc_agent::BeforeToolCallResult {
                        block: true,
                        reason: Some(result.get("reason").and_then(Value::as_str).filter(|r| !r.is_empty()).unwrap_or("Tool execution was blocked by an extension").to_string()),
                        abort_run: false,
                    }),
                    Ok(_) => None,
                    Err(error) => Some(gjc_agent::BeforeToolCallResult { block: true, reason: Some(format!("Extension failed, blocking execution: {error}")), abort_run: false }),
                }
            }) as futures::future::BoxFuture<'static, Option<gjc_agent::BeforeToolCallResult>>
        }))
    }

    /// 원본 `emitInput(text, images, "interactive")`를 화면 스레드를 막지 않고 보낸다. 처리기가 없으면 `None`이다.
    /// 결과는 돌려준 수신자로 한 번 온다(호스트가 죽었으면 보내는 쪽이 닫혀 끊긴다).
    /// `images`는 글이 가리킨 붙인 이미지다(없으면 원본처럼 칸이 없다).
    pub fn input_request(self: &Arc<Self>, text: &str, images: &[gjc_core::message::ImageContent]) -> Option<std::sync::mpsc::Receiver<InputOutcome>> {
        if !self.has_handlers("input") {
            return None;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let this = self.clone();
        let mut event = json!({"type": "input", "text": text, "source": "interactive"});
        if !images.is_empty() {
            event["images"] = Value::Array(images.iter().map(|i| json!({"type": "image", "data": i.data, "mimeType": i.mime_type})).collect());
        }
        std::thread::Builder::new()
            .name("gjcn-ext-input".into())
            .spawn(move || {
                let result = futures::executor::block_on(this.emit("input", event));
                let outcome = match result {
                    Some(r) if r.get("handled").and_then(Value::as_bool) == Some(true) => InputOutcome::Handled(r.get("text").and_then(Value::as_str).map(str::to_string)),
                    Some(r) => r.get("text").and_then(Value::as_str).map_or(InputOutcome::Unchanged, |t| InputOutcome::Text(t.to_string(), input_images(r.get("images")))),
                    None => InputOutcome::Unchanged,
                };
                let _ = tx.send(outcome);
            })
            .ok()?;
        Some(rx)
    }

    /// 원본 `ExtensionToolWrapper.execute`의 `tool_result` 중재를 결과 후 훅으로 건다. 실행된 호출에만 오고(막힘·인자 실패 제외),
    /// 처리기가 content·details·isError를 바꾸면 원본 래퍼의 규칙대로 결과를 다시 짓는다.
    pub fn after_hook(self: &Arc<Self>) -> Option<gjc_agent::AfterToolCallHook> {
        if !self.has_handlers("tool_result") {
            return None;
        }
        let this = self.clone();
        Some(Arc::new(move |ctx: gjc_agent::AfterToolCallContext| {
            let this = this.clone();
            Box::pin(async move {
                if !ctx.executed || ctx.cancel.is_cancelled() {
                    return None;
                }
                let host = this.host.clone()?;
                let mut event = json!({
                    "type": "tool_result",
                    "toolName": ctx.tool_call.name,
                    "toolCallId": ctx.tool_call.id,
                    "input": ctx.args,
                    "content": ctx.result.content,
                    "isError": ctx.is_error,
                });
                // 원본: 던져진 실행 오류의 결과에는 details가 없다.
                if !ctx.thrown
                    && let Some(details) = &ctx.result.details
                {
                    event["details"] = details.clone();
                }
                let result = match host.emit("tool_result", event, this.ctx_json()).await {
                    Ok(value) if value.is_object() => value,
                    _ => return None,
                };
                if ctx.cancel.is_cancelled() {
                    return None;
                }
                Some(mediate_tool_result(&ctx.result, ctx.is_error, &result))
            }) as futures::future::BoxFuture<'static, Option<gjc_agent::AfterToolCallResult>>
        }))
    }

    /// 원본 `runner.createContext()`의 값 칸(설계 §프로토콜: ctx는 사건마다 값으로 만든다).
    pub fn ctx_json(&self) -> Value {
        let guard = self.live.lock().unwrap_or_else(|e| e.into_inner());
        json!({
            "cwd": self.cwd,
            "hasUI": self.has_ui.load(std::sync::atomic::Ordering::Relaxed),
            "sessionId": guard.session_id,
            "sessionMetadata": self.meta.json(),
            "model": guard.model,
            "activeTools": guard.active_tools,
            "isIdle": guard.idle,
            "contextUsage": guard.context_usage,
        })
    }

    /// 명령 ctx `getContextUsage`가 볼 값을 바꾼다.
    pub fn set_context_usage(&self, usage: Option<Value>) {
        self.live.lock().unwrap_or_else(|e| e.into_inner()).context_usage = usage;
    }

    /// 확장 명령이 맡긴 세션 조작(`ctx.compact`)을 받을 곳을 건다. 호스트가 없으면 아무것도 하지 않는다.
    pub fn set_op_sink(&self, sink: Option<host::OpSink>) {
        if let Some(host) = &self.host {
            host.set_op_sink(sink);
        }
    }

    /// 세션 조작의 답을 호스트에 보낸다.
    pub fn reply_op(&self, id: u64, outcome: Result<Value, String>) {
        if let Some(host) = &self.host {
            host.reply_op(id, outcome);
        }
    }

    /// 왕복 사건. 호스트가 없으면 곧장 빈 값이다.
    pub async fn emit(&self, name: &str, event: Value) -> Option<Value> {
        let host = self.host.clone()?;
        match host.emit(name, event, self.ctx_json()).await {
            Ok(value) => {
                if value.is_null() { None } else { Some(value) }
            }
            Err(error) => {
                eprintln!("gjcn: extension event {name} failed: {error}");
                None
            }
        }
    }

    /// 관찰 사건을 돌려받지 않고 보낸다(줄이 하나라 차례는 지켜진다).
    pub fn emit_detached(&self, name: &str, event: Value) {
        if let Some(host) = &self.host {
            host.emit_detached(name, event, self.ctx_json());
        }
    }

    pub fn set_idle(&self, idle: bool) {
        if let Some(host) = &self.host {
            host.set_idle(idle);
        }
    }

    /// 끝내기 전에 줄을 비우는 마지막 왕복: `session_shutdown`을 보내고 답을 기다린다.
    /// 호스트는 사건을 직렬로 처리하므로 이 응답이 오면 앞의 관찰 사건 처리도 끝났다.
    pub async fn shutdown(&self) {
        if let Some(host) = self.host.clone() {
            if self.has_handlers("session_shutdown") {
                let _ = host.emit("session_shutdown", json!({"type": "session_shutdown"}), self.ctx_json()).await;
            }
            host.shutdown();
        }
    }

    /// 원본 `emitSessionContextClear` (`9620b4c499`, `9c44f0bce7`, `bce1994f4b`):
    /// `/clear`·SDK/원격 `context.clear`·확장 `ctx.clearContext()`로 컨텍스트가 비워진 직후
    /// `session_context_clear` 사건을 비동기(관찰)로 보낸다. 세션 ID는 그대로 유지된다.
    #[allow(dead_code)] // Wired from `runtime.rs::clear_context` in Wave 3 integration glue.
    pub fn emit_session_context_clear(&self, session_id: &str) {
        if self.has_handlers("session_context_clear") {
            self.emit_detached("session_context_clear", json!({"type": "session_context_clear", "sessionId": session_id}));
        }
    }

    /// 왕복 `session_context_clear` 사건(비동기 호출자용).
    #[allow(dead_code)] // Wired from async context-clear callers in Wave 3 integration glue.
    pub async fn emit_session_context_clear_async(&self, session_id: &str) {
        if self.has_handlers("session_context_clear") {
            let _ = self.emit("session_context_clear", json!({"type": "session_context_clear", "sessionId": session_id})).await;
        }
    }
}

/// 원본 `isSessionResetSlashCommand` (`393f8573e9`, `#8164`):
/// 내장 슬래시 파서(공백 또는 `:` 구분자)와 별칭(`quit`→`exit`)·인자 정책에 따라
/// 세션 컨텍스트를 끝내거나 교체하는 내장 명령(`/clear`, `/new`, `/drop`, `/exit`, `/quit`)인지 판정한다.
/// `/clear:`(빈 인자)는 참, `/clear note`(비어 있지 않은 인자)는 거짓이다.
#[allow(dead_code)] // Extension / ooo-bridge parity helper (`#8164`).
pub fn is_session_reset_slash_input(text: &str) -> bool {
    let Some(body) = text.strip_prefix('/') else { return false };
    if body.is_empty() {
        return false;
    }
    let sep = body.char_indices().find_map(|(i, c)| (c.is_whitespace() || c == ':').then_some(i));
    let (name, args) = match sep {
        Some(idx) => (&body[..idx], body[idx + 1..].trim()),
        None => (body, ""),
    };
    matches!(name, "clear" | "new" | "drop" | "exit" | "quit") && args.is_empty()
}

/// 실행의 이벤트를 확장 사건으로도 내는 포트 감싸기. 확장은 포트가 내는 것(세션이 공개하는 이벤트)과 같은 차례를 본다.
pub struct ExtPort<'a> {
    pub inner: &'a mut dyn crate::runtime::Port,
    pub extensions: Arc<Extensions>,
}

impl crate::runtime::Port for ExtPort<'_> {
    fn begin_run(&mut self, injected: Vec<Value>) {
        self.extensions.set_injected(injected.clone());
        self.inner.begin_run(injected);
    }
    fn emit(&mut self, event: &gjc_core::AgentEvent) {
        self.inner.emit(event);
    }
    fn emit_unscoped(&mut self, event: &gjc_core::AgentEvent) {
        self.inner.emit_unscoped(event);
    }
    fn run_summary(&mut self, summary: gjc_agent::RunTelemetry) {
        self.inner.run_summary(summary);
    }
    fn context_percent(&mut self, percent: Option<f64>) {
        self.inner.context_percent(percent);
    }
    fn session_replaced(&mut self, items: &[gjc_session::DisplayItem]) {
        self.inner.session_replaced(items);
    }
    fn wants_transcript(&self) -> bool {
        self.inner.wants_transcript()
    }
    fn sync_transcript(&mut self, items: &[gjc_session::DisplayItem]) {
        self.inner.sync_transcript(items);
    }
}

/// 메시지를 원본 이벤트 모양으로 바꾼다(`custom` 표지를 단 사용자 메시지는 `role: "custom"`).
pub(crate) fn event_message(message: &gjc_core::Message) -> Value {
    let mut value = serde_json::to_value(message).unwrap_or(Value::Null);
    crate::print::custom_view(&mut value);
    value
}

/// 세션의 현재 모델을 원본 `Model` 모양(camelCase)의 부분 집합으로 만든다.
pub fn model_json(model: &gjc_core::Model) -> Value {
    json!({
        "id": model.id,
        "provider": model.provider,
        "name": model.name,
        "api": model.api,
        "baseUrl": model.base_url,
        "contextWindow": model.context_window,
        "maxTokens": model.max_tokens,
        "reasoning": model.reasoning,
    })
}

/// 원본 `ExtensionToolWrapper.execute`의 `tool_result` 갈래. `mediated`는 처리기가 바꾼 `{content, details, isError}`다.
/// 성공을 오류로 바꾸면 글 블록을 이은 오류가 되고, 오류를 지우면 바꾼 내용의 성공이 된다. 오류가 그대로면 글만 바뀐 오류다.
fn mediate_tool_result(result: &gjc_core::ToolResult, execution_error: bool, mediated: &Value) -> gjc_agent::AfterToolCallResult {
    let content: Vec<gjc_core::UserContentBlock> = mediated
        .get("content")
        .filter(|c| !c.is_null())
        .map(|c| serde_json::from_value(c.clone()).unwrap_or_default())
        .unwrap_or_default();
    let details = mediated.get("details").filter(|d| !d.is_null()).cloned();
    let is_error = mediated.get("isError").and_then(Value::as_bool);
    let joined = |fallback: &str| {
        let text = content.iter().filter_map(|b| match b {
            gjc_core::UserContentBlock::Text(t) => Some(t.text.as_str()),
            gjc_core::UserContentBlock::Image(_) => None,
        }).collect::<Vec<_>>().join("\n");
        if text.is_empty() { fallback.to_string() } else { text }
    };
    if is_error == Some(true) && !execution_error {
        // 원본은 이 오류를 던지고, 루프가 던져진 오류처럼 결과를 짓는다.
        return gjc_agent::AfterToolCallResult {
            content: Some(vec![gjc_core::UserContentBlock::text(joined("Tool result marked as error by extension"))]),
            details: Some(json!({"failureKind": "execution"})),
            is_error: Some(true),
        };
    }
    if is_error == Some(false) && execution_error {
        return gjc_agent::AfterToolCallResult { content: Some(content), details: Some(details.unwrap_or(Value::Null)), is_error: Some(false) };
    }
    if execution_error {
        return gjc_agent::AfterToolCallResult {
            content: Some(vec![gjc_core::UserContentBlock::text(joined("Tool execution failed"))]),
            details: result.details.clone(),
            is_error: Some(true),
        };
    }
    gjc_agent::AfterToolCallResult { content: Some(content), details: Some(details.unwrap_or(Value::Null)), is_error: Some(false) }
}

/// 확장 `input` 사건의 결과(원본 `InputEventResult`).
pub enum InputOutcome {
    /// 처리기가 입력을 먹었다. 글이 있으면 `extension-input-result` 메시지로 보인다.
    Handled(Option<String>),
    /// 처리기가 글을 바꿨다. 처리기가 `images`를 돌려줬으면 그 이미지가 제출에 붙는다(원본 `inputImages = result.images`).
    Text(String, Option<Vec<gjc_core::message::ImageContent>>),
    Unchanged,
}

/// `input` 처리기가 돌려준 `images`(원본 `ImageContent[]`: `{type:"image", data, mimeType}`). 배열이 아니면 없음이고, 모양이 틀린 칸은 뺀다.
fn input_images(value: Option<&Value>) -> Option<Vec<gjc_core::message::ImageContent>> {
    let items = value?.as_array()?;
    Some(
        items
            .iter()
            .filter_map(|item| {
                let data = item.get("data")?.as_str()?;
                let mime_type = item.get("mimeType")?.as_str()?;
                Some(gjc_core::message::ImageContent { data: data.to_string(), mime_type: mime_type.to_string() })
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_reset_slash_input_matches_builtin_registry_rules() {
        for yes in ["/clear", "/clear:", "/clear:   ", "/new", "/drop", "/exit", "/quit", "/quit:"] {
            assert!(is_session_reset_slash_input(yes), "expected reset: {yes:?}");
        }
        for no in ["", "clear", "/clear note", "/clear:note", "/new extra", "/exit now", "/CLEAR", "/help", "/compact", " /clear"] {
            assert!(!is_session_reset_slash_input(no), "expected non-reset: {no:?}");
        }
    }
}

//! 세션 허브. 오래 사는 `gjc --mode=acp` 프로세스 하나를 쥐고 여러 폰에 나눠 준다. 원본 `bridge/src/hub.ts`.
//!
//! - ACP `session/update`마다 세션별로 늘어나는 `seq`를 찍어 한도가 있는 재생 버퍼에 둔다. 셀룰러에서 끊긴 폰은
//!   이력을 다시 받지 않고 `session.open { afterSeq }`로 이어 받는다.
//! - 폰에게 턴은 보내고 잊는 것이다: `session.prompt`는 받아들여지면 곧 돌아오고, 턴의 끝은 버퍼에 든
//!   `x_gjcm_turn_end` 업데이트로 온다.
//! - gjc의 `session/request_permission`은 구독 중인 폰이 답할 때까지 세워 둔다. 다시 붙은 폰에게 다시 보여 주고,
//!   `session.cancel`이면 취소로 끝낸다.
//!
//! 실행 모델: tokio `current_thread` + `LocalSet`(JS의 단일 스레드와 같다). 상태는 `RefCell`에 두고 `await`를 건너
//! borrow를 잡지 않는다. 원본의 "진행 중인 Promise를 같이 기다리기"는 [`crate::util::Promise`]로 옮겼다.
//!
//! 이 파일: 형, 프로세스 수명, gjc에서 오는 것, 버퍼와 상태 알림, 세션 열기·닫기, 승인, 턴 시작과 멈춤, SDK 통로.
//! [`host`]: 터미널이 호스트하는 세션에 얽힌 것(에코 붙잡기, tmux 승인 채널, 터미널 ask, 걸린 턴 풀기, 끼어들기)과 역할 모델.
//!
//! 원본과 다른 점:
//! - 승인에 답하면 그 자리에서 목록에서 빼고 `permission.resolved`를 알린 뒤 gjc에 답한다. 원본은 같은 일을 마이크로태스크로
//!   미루지만 다른 I/O보다 먼저 끝나므로, 폰과 gjc가 보는 순서는 같다.
//! - 재생 버퍼는 업데이트를 JSON 글로 간직한다(크기 계산과 스냅숏 조립이 복사 없이 된다). 값은 같다.
//! - 수(tok/s 등)의 JSON 표기는 정수면 정수로 쓴다. 그 밖의 실수는 Rust의 최단 표기를 따른다(값은 같다).
//! - `sessionId`가 문자열이 아닌 요청은 [`crate::router`]에서 `-32602`로 거절한다(원본은 그 값을 그대로 키로 쓴다).
//! - 옮겨진 세션(`/move`, `session.cwd.move`)을 올릴 때: gjc가 `session/load`를 "conflicting session scope"로 거절하면
//!   그 세션을 돌리는 폴더([`SavedSessionIndex::hosted_in`])로 한 번 다시 올리고 세션의 `cwd`를 그 폴더로 둔다.
//!   원본은 실패로 끝낸다: 중계를 다시 띄운 뒤에는 tmux 창의 현재 폴더(터미널 `/move`로 바뀐다)나 트랜스크립트 머리의
//!   `cwd`(옮긴 폴더)밖에 몰라, 터미널에서 도는 그 세션을 다시 올리지 못한다(실측, `parity/mobile_moved.ts`).
//! - 답 글 없이 끝난 턴: gjc 0.20.0은 옮겨진 세션의 턴에서 답 글·생각·도구 호출을 보내지 않는다(실측,
//!   `appclone/tui-sdk-findings.md` F17). `session/prompt`가 `end_turn`으로 끝났는데 마지막 사용자 메시지 뒤로 온 것이
//!   하나도 없으면 세션 호스트에 마지막 답 글을 묻고(`session.last_assistant`), 앞 턴의 답과 다른 글이면
//!   `agent_message_chunk` 하나로 턴 끝보다 먼저 싣는다([`helpers::AnswerSeen`], `recover_answer`). 원본은 답 없이 턴을 끝낸다.
//!   그 턴의 생각과 도구 호출은 되찾지 못한다. 터미널에서 친 턴에는 `session/prompt`의 끝이 없어 이 길이 닿지 않는다.

pub mod helpers;
mod host;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;

use indexmap::{IndexMap, IndexSet};
use serde_json::{Map, Value, json};
use tokio::task::spawn_local;

use crate::acp::{AcpHandlers, AcpProcess, AcpSpawnOptions};
use crate::host_asks::RemoteAskAnswer;
use crate::rpc::{RpcError, RpcResult};
use crate::saved_sessions::{ListParams, SavedSessionIndex};
use crate::sdk_cli::{SdkCli, SdkCliOptions};
use crate::state::{iso_from_ms, js_string, js_truthy};
use crate::throughput::Throughput;
use crate::tmux::{TmuxLauncher, TmuxOptions, tui_command};
use crate::util::{Flag, Promise, now_ms, uuid_v4};

use helpers::*;

pub use helpers::{AGENT_EXIT, PERMISSION_MODE_UPDATE, PermissionMode, QueuedMessage, SDK_CONTROLS, SDK_QUERIES, TURN_END};

/// 로그 한 줄을 받는 곳.
pub type Log = Rc<dyn Fn(&str)>;

/// 허브 설정. `hub.ts:302-315`.
pub struct HubOptions {
    pub acp: AcpSpawnOptions,
    pub default_cwd: String,
    /// 저장된 트랜스크립트가 `session.list`의 바탕이 되는 gjc 에이전트 디렉터리.
    pub agent_dir: String,
    pub max_buffered_updates: usize,
    pub max_buffered_bytes: usize,
    pub version: String,
    /// 선택: 새 세션을 이 tmux 세션의 창으로 연다.
    pub tmux: Option<TmuxOptions>,
    /// gjc ACP가 끝내지 않을 수 있는 폰 턴을 호스트에 견주는 간격.
    pub stuck_turn_check_ms: u64,
    /// `host.info`의 `hostName`(`GJCM_HOST_NAME` 또는 기계 이름).
    pub host_name: String,
    pub log: Option<Log>,
}

impl HubOptions {
    /// 원본 기본값으로 채운 설정. `hub.ts:348`.
    pub fn new(acp: AcpSpawnOptions, default_cwd: impl Into<String>, agent_dir: impl Into<String>, version: impl Into<String>, host_name: impl Into<String>) -> HubOptions {
        HubOptions {
            acp,
            default_cwd: default_cwd.into(),
            agent_dir: agent_dir.into(),
            max_buffered_updates: MAX_BUFFERED_UPDATES,
            max_buffered_bytes: MAX_BUFFERED_BYTES,
            version: version.into(),
            tmux: None,
            stuck_turn_check_ms: STUCK_TURN_CHECK_MS,
            host_name: host_name.into(),
            log: None,
        }
    }
}

/// 폰에 이벤트를 보내는 길: 이벤트 이름, 그 이벤트의 세션 id(로그용), `{"ev":…,"p":…}` JSON 바이트.
pub type Deliver = Rc<dyn Fn(&str, Option<&str>, &Rc<[u8]>)>;

/// 폰 연결 하나. `id`는 연결마다 다르고, `device`는 다시 붙어도 같다. `hub.ts:295-300`.
#[derive(Clone)]
pub struct HubClient {
    pub id: String,
    pub device: Option<String>,
    pub deliver: Deliver,
}

struct ClientEntry {
    client: HubClient,
    sessions: HashSet<String>,
}

/// 승인 답. `hub.ts:101`.
#[derive(Debug, Clone, PartialEq)]
pub enum PermissionOutcome {
    Cancelled,
    Selected(String),
}

impl PermissionOutcome {
    fn to_json(&self) -> Value {
        match self {
            PermissionOutcome::Cancelled => json!({"outcome": "cancelled"}),
            PermissionOutcome::Selected(option_id) => json!({"outcome": "selected", "optionId": option_id}),
        }
    }
}

/// 승인에 답했을 때 할 일. `hub.ts:103-113`의 `resolve`.
enum Resolver {
    /// gjc가 ACP로 물은 것: 그 요청에 답한다.
    Acp { acp: Rc<AcpProcess>, id: Value },
    /// tmux 세션의 승인 채널에서 읽은 것: 세션 CLI로 답한다.
    Channel { sess: Sess, request: ChannelRequest },
    /// 터미널 ask를 카드로 보인 것: `ask.answer`로 답한다.
    HostAsk { sess: Sess, id: String, question_id: Option<String>, answers: HashMap<String, RemoteAskAnswer> },
}

struct Pending {
    session_id: String,
    /// 폰에 보이는 모양 `{requestId, sessionId, toolCall, options}`의 JSON 글.
    public: Rc<str>,
    options: Vec<Value>,
    host_ask: bool,
    from_channel: bool,
    resolver: Rc<Resolver>,
}

struct Buffered {
    seq: u64,
    /// 업데이트의 JSON 글.
    text: Rc<str>,
}

struct Turn {
    token: u64,
    /// 브리지가 시작한 `session/prompt`가 끝나고 그 처리까지 끝나면 정해진다.
    done: Flag,
}

struct EchoHold {
    /// 아직 올 에코 블록. 이것과 맞는 조각만 붙잡는다.
    blocks: VecDeque<EchoBlock>,
    updates: Vec<Value>,
    /// gjc 대기열에 오르는 프롬프트의 글.
    text: String,
    /// 프롬프트가 들어갈 때 이미 대기열에 있던 id. 글이 같은 옛 메시지를 이 프롬프트로 잡지 않으려고.
    before: HashSet<String>,
    queue_id: Option<String>,
    echoed_at: Option<u64>,
    looked_at: Option<u64>,
}

struct StuckCheck {
    token: u64,
    at: u64,
    idle_seq: Option<u64>,
    asking: bool,
}

struct ChannelShown {
    request_id: String,
    tool_call_id: String,
}

/// tmux 세션의 승인 채널을 브리지가 따라가는 상태. `hub.ts:213-223`.
struct Channel {
    /// 폰에 보인 요청(gjc의 요청 id별).
    requests: IndexMap<String, ChannelShown>,
    /// pending으로 왔지만 아직 채널에 오르지 않은 도구 호출.
    waiting_tools: HashSet<String>,
    /// 답했거나 내린 요청. 다시 보이지 않는다.
    settled: HashSet<String>,
    /// 읽기 한 줄의 상태. 채널이 바뀌어도 돌던 읽기가 자기 것을 알아본다.
    run: Rc<ChannelRun>,
}

#[derive(Default)]
struct ChannelRun {
    reading: std::cell::Cell<bool>,
    again: std::cell::Cell<bool>,
}

struct HostAskScan {
    file: PathBuf,
    size: u64,
    mtime: Option<std::time::SystemTime>,
}

/// 세션 하나의 상태. `hub.ts:115-201`.
struct Session {
    session_id: String,
    cwd: String,
    seq: u64,
    buffer: VecDeque<Buffered>,
    buffer_bytes: usize,
    loaded: bool,
    loading: Option<Promise<Result<(), RpcError>>>,
    running: bool,
    turn: Option<Turn>,
    turn_id: Option<String>,
    /// 그 프롬프트가 다른 데서(TUI) 시작한 턴이 도는 동안 들어갔는가. gjc는 그것을 그 턴의 steer로 대기열에 넣는다.
    turn_behind_host: bool,
    turn_attachment_text: Option<String>,
    echo_hold: Option<EchoHold>,
    host_phase: Option<String>,
    stuck_check: Option<StuckCheck>,
    /// 진행 중인 `release_turn`. ACP 프로세스를 얻지 못했을 때만 오류로 끝난다.
    releasing: Option<Promise<Result<(), RpcError>>>,
    interrupting: bool,
    /// gjc 자신의 단계 표시(`session_info_update._meta.running`). 다른 데서 시작한 턴에도 참이다.
    host_running: bool,
    throughput: Throughput,
    usage_sample: Option<Flag>,
    queued: Vec<QueuedMessage>,
    queue_sample: Option<Flag>,
    config_options: Vec<Value>,
    /// gjc는 ACP attachment마다 세션을 `prompt`로 되돌리므로, 고른 모드는 브리지가 간직하고 다시 올릴 때 다시 적용한다.
    permission_mode: PermissionMode,
    host_asks: IndexSet<String>,
    host_ask_scan: Option<HostAskScan>,
    /// gjc `ask.requests.list`의 id → 폰에 보인 카드의 요청 id.
    remote_asks: IndexMap<String, String>,
    remote_asks_done: HashSet<String>,
    remote_asks_dismissed: HashSet<String>,
    remote_ask_answers: u32,
    remote_ask_error: Option<String>,
    /// 진행 중인 `ask.requests.list` 읽기. 값은 "그 사이 또 요청됐다".
    remote_ask_sync: Option<Rc<std::cell::Cell<bool>>>,
    remote_asks_unsupported: bool,
    in_tmux: bool,
    channel: Option<Channel>,
    replaying: bool,
    /// 마지막 load의 재생이 끝났을 때의 `seq`. 그보다 덜 본 폰은 재생을 새 소식으로 받지 않고 전체 스냅숏을 받는다.
    history_seq: u64,
    shown_mode: Option<PermissionMode>,
    quiet_replay: bool,
    resync: HashSet<String>,
    /// 마지막 사용자 메시지 뒤로 온 것(답 글 없이 끝난 턴을 알아본다, 모듈 문서 "원본과 다른 점").
    answer: AnswerSeen,
}

type Sess = Rc<RefCell<Session>>;

impl Session {
    fn new(session_id: &str, cwd: String) -> Session {
        Session {
            session_id: session_id.to_string(),
            cwd,
            seq: 0,
            buffer: VecDeque::new(),
            buffer_bytes: 0,
            loaded: false,
            loading: None,
            running: false,
            turn: None,
            turn_id: None,
            turn_behind_host: false,
            turn_attachment_text: None,
            echo_hold: None,
            host_phase: None,
            stuck_check: None,
            releasing: None,
            interrupting: false,
            host_running: false,
            throughput: Throughput::new(),
            usage_sample: None,
            queued: Vec::new(),
            queue_sample: None,
            config_options: Vec::new(),
            permission_mode: PermissionMode::Prompt,
            host_asks: IndexSet::new(),
            host_ask_scan: None,
            remote_asks: IndexMap::new(),
            remote_asks_done: HashSet::new(),
            remote_asks_dismissed: HashSet::new(),
            remote_ask_answers: 0,
            remote_ask_error: None,
            remote_ask_sync: None,
            remote_asks_unsupported: false,
            in_tmux: false,
            channel: None,
            replaying: false,
            history_seq: 0,
            shown_mode: None,
            quiet_replay: false,
            resync: HashSet::new(),
            answer: AnswerSeen::default(),
        }
    }

    /// `hub.ts:2010-2012`.
    fn is_active(&self) -> bool {
        self.running || self.host_running
    }

    /// 폰에 보이는 승인 모드. tmux 창의 gjc는 채널이 없으면 지킴 도구를 묻지 않고 돌리므로, 채널 없는 `prompt`는 실제대로 `allow`로 보인다. `hub.ts:237-239`.
    fn shown_permission_mode(&self) -> PermissionMode {
        if self.in_tmux && self.channel.is_none() && self.permission_mode == PermissionMode::Prompt { PermissionMode::Allow } else { self.permission_mode }
    }

    /// `hub.ts:2026-2034`.
    fn status(&self) -> Value {
        let mut status = Map::new();
        status.insert("sessionId".into(), Value::String(self.session_id.clone()));
        status.insert("running".into(), Value::Bool(self.is_active()));
        if let Some(rate) = self.throughput.rate(now_ms()) {
            status.insert("tokensPerSecond".into(), js_number(rate));
        }
        status.insert("queued".into(), Value::Array(self.queued.iter().map(QueuedMessage::to_json).collect()));
        Value::Object(status)
    }
}

/// JS가 수를 JSON으로 쓰는 모양에 맞춘다: 정수면 소수점 없이.
fn js_number(value: f64) -> Value {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        // 범위를 위에서 확인했으므로 잘리지 않는다.
        #[allow(clippy::cast_possible_truncation)]
        return Value::from(value as i64);
    }
    Value::from(value)
}

/// SDK 통로 한 번의 인자. `hub.ts:1681-1689`.
pub struct SdkCall<'a> {
    pub session_id: &'a str,
    /// `query` 또는 `control`. 그 밖의 값은 거절된다.
    pub kind: &'a str,
    pub op: &'a str,
    pub input: Option<Value>,
    pub confirm: bool,
    /// 브리지가 지은 호출(허용 목록을 보지 않는다). 폰 요청에서는 켜지지 않는다.
    pub internal: bool,
}

struct State {
    acp: Option<Rc<AcpProcess>>,
    starting: Option<Promise<RpcResult<Rc<AcpProcess>>>>,
    agent_info: Option<Value>,
    sessions: IndexMap<String, Sess>,
    permissions: IndexMap<String, Pending>,
    clients: IndexMap<String, ClientEntry>,
    next_permission: u64,
    next_token: u64,
    restart_delay_ms: u64,
    recycle_pending: bool,
    status_timer: bool,
    stopped: bool,
}

struct Inner {
    options: HubOptions,
    saved: SavedSessionIndex,
    tmux: Option<TmuxLauncher>,
    sdk_cli: Option<SdkCli>,
    state: RefCell<State>,
    me: Weak<Inner>,
}

/// 세션 허브. 복사하면 같은 허브를 가리킨다.
#[derive(Clone)]
pub struct Hub {
    inner: Rc<Inner>,
}

impl AcpHandlers for Inner {
    fn on_notification(&self, _acp: &Rc<AcpProcess>, method: &str, params: Value) {
        if let Some(inner) = self.me.upgrade() {
            Hub { inner }.on_notification(method, params);
        }
    }

    fn on_request(&self, acp: &Rc<AcpProcess>, id: Value, method: &str, params: Value) {
        if let Some(inner) = self.me.upgrade() {
            Hub { inner }.on_request(acp, id, method, &params);
        }
    }

    fn on_exit(&self, acp: &Rc<AcpProcess>, code: Option<i32>) {
        if let Some(inner) = self.me.upgrade() {
            Hub { inner }.on_exit(acp, code);
        }
    }
}

fn error_text(error: &RpcError) -> &str {
    &error.message
}

impl Hub {
    /// `hub.ts:347-355`.
    pub fn new(options: HubOptions) -> RpcResult<Hub> {
        let saved = SavedSessionIndex::new(Path::new(&options.agent_dir));
        // 창은 tmux 서버의 환경을 물려받는다. 그 안의 gjc가 ACP 쪽과 같은 에이전트 디렉터리를 쓰게 한다.
        let (tmux, sdk_cli) = match options.tmux.clone() {
            Some(tmux) => {
                let tui = tui_command(&options.acp.command);
                let launcher = TmuxLauncher::new(tmux, tui.clone(), vec![("GJC_CODING_AGENT_DIR".to_string(), options.agent_dir.clone())])?;
                (Some(launcher), Some(SdkCli::new(SdkCliOptions { command: tui, agent_dir: options.agent_dir.clone(), timeout_ms: None })))
            }
            None => (None, None),
        };
        let inner = Rc::new_cyclic(|me| Inner {
            options,
            saved,
            tmux,
            sdk_cli,
            state: RefCell::new(State {
                acp: None,
                starting: None,
                agent_info: None,
                sessions: IndexMap::new(),
                permissions: IndexMap::new(),
                clients: IndexMap::new(),
                next_permission: 1,
                next_token: 1,
                restart_delay_ms: 0,
                recycle_pending: false,
                status_timer: false,
                stopped: false,
            }),
            me: me.clone(),
        });
        Ok(Hub { inner })
    }

    fn log(&self, line: &str) {
        if let Some(log) = &self.inner.options.log {
            log(line);
        }
    }

    fn token(&self) -> u64 {
        let mut state = self.inner.state.borrow_mut();
        state.next_token += 1;
        state.next_token
    }

    fn session(&self, session_id: &str) -> Option<Sess> {
        self.inner.state.borrow().sessions.get(session_id).cloned()
    }

    fn sessions(&self) -> Vec<Sess> {
        self.inner.state.borrow().sessions.values().cloned().collect()
    }

    /// 열려 있는 세션을 찾는다. 없거나 닫혔으면 폰이 다시 열게 하는 `-32002`.
    fn loaded_session(&self, session_id: &str) -> RpcResult<Sess> {
        self.session(session_id).filter(|sess| sess.borrow().loaded).ok_or_else(|| RpcError::new(-32002, NOT_OPEN))
    }

    // ── 폰 연결 ──────────────────────────────────────────────────────────────

    /// `hub.ts:359-361`.
    pub fn attach(&self, client: HubClient) {
        self.inner.state.borrow_mut().clients.insert(client.id.clone(), ClientEntry { client, sessions: HashSet::new() });
    }

    /// `hub.ts:363-365`.
    pub fn detach(&self, client_id: &str) {
        self.inner.state.borrow_mut().clients.shift_remove(client_id);
    }

    fn event_body(event: &str, payload: &str) -> Rc<[u8]> {
        let mut body = String::with_capacity(payload.len() + event.len() + 16);
        body.push_str("{\"ev\":");
        body.push_str(&Value::String(event.to_string()).to_string());
        body.push_str(",\"p\":");
        body.push_str(payload);
        body.push('}');
        Rc::from(body.into_bytes())
    }

    /// 모든 폰에 알린다. `hub.ts:1043-1045`.
    fn broadcast_all(&self, event: &str, session_id: Option<&str>, payload: &Value) {
        let body = Hub::event_body(event, &payload.to_string());
        let clients: Vec<HubClient> = self.inner.state.borrow().clients.values().map(|entry| entry.client.clone()).collect();
        for client in clients {
            (client.deliver)(event, session_id, &body);
        }
    }

    fn broadcast_resolved(&self, request_id: &str, session_id: &str) {
        self.broadcast_all("permission.resolved", Some(session_id), &json!({"requestId": request_id, "sessionId": session_id}));
    }

    // ── ACP 프로세스 수명 ────────────────────────────────────────────────────

    /// 살아 있는 gjc ACP 프로세스. 없으면 띄운다(여럿이 불러도 한 번만). `hub.ts:369-375`.
    pub async fn agent(&self) -> RpcResult<Rc<AcpProcess>> {
        let starting = {
            let mut state = self.inner.state.borrow_mut();
            if let Some(acp) = state.acp.as_ref().filter(|acp| !acp.closed()) {
                return Ok(acp.clone());
            }
            match &state.starting {
                Some(starting) => starting.clone(),
                None => {
                    let starting = Promise::new();
                    state.starting = Some(starting.clone());
                    let hub = self.clone();
                    let done = starting.clone();
                    spawn_local(async move {
                        let outcome = hub.start().await;
                        hub.inner.state.borrow_mut().starting = None;
                        done.resolve(outcome);
                    });
                    starting
                }
            }
        };
        starting.get().await
    }

    /// `hub.ts:377-405`.
    async fn start(&self) -> RpcResult<Rc<AcpProcess>> {
        let delay = self.inner.state.borrow().restart_delay_ms;
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        let handlers: Weak<dyn AcpHandlers> = self.inner.me.clone();
        let acp = AcpProcess::spawn(&self.inner.options.acp, handlers)?;
        let init = acp
            .request(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false, "_meta": {"gjc": {"permissionHandling": "prompt"}}},
                    "clientInfo": {"name": "gjc-mobile-bridge", "version": self.inner.options.version},
                }),
            )
            .await;
        match init {
            Ok(init) => {
                {
                    let mut state = self.inner.state.borrow_mut();
                    state.agent_info = init.get("agentInfo").cloned();
                    state.acp = Some(acp.clone());
                    state.restart_delay_ms = 0;
                }
                let hub = self.clone();
                spawn_local(async move { hub.maybe_recycle() });
                let hub = self.clone();
                spawn_local(async move { hub.reattach().await });
                Ok(acp)
            }
            Err(error) => {
                acp.kill();
                let mut state = self.inner.state.borrow_mut();
                state.restart_delay_ms = (state.restart_delay_ms * 2).clamp(1000, 30_000);
                Err(error)
            }
        }
    }

    /// `hub.ts:407-432`.
    fn on_exit(&self, acp: &Rc<AcpProcess>, code: Option<i32>) {
        let (pending, sessions, stopped) = {
            let mut state = self.inner.state.borrow_mut();
            if !state.acp.as_ref().is_some_and(|current| Rc::ptr_eq(current, acp)) {
                return;
            }
            state.acp = None;
            // 다음에 뜨는 것이 런처를 다시 풀므로, 기다리던 재시작은 이뤄진 셈이다.
            state.recycle_pending = false;
            state.restart_delay_ms = (state.restart_delay_ms * 2).clamp(1000, 30_000);
            let pending: Vec<(String, bool, bool)> = state.permissions.iter().map(|(id, p)| (id.clone(), p.from_channel, matches!(*p.resolver, Resolver::Acp { .. }))).collect();
            (pending, state.sessions.values().cloned().collect::<Vec<_>>(), state.stopped)
        };
        // ACP로 물은 승인은 프로세스와 함께 죽는다. tmux 세션의 채널에서 온 것은 TUI 호스트에 살아 있다:
        // 카드만 내리고, 아래의 다시 올리기가 다시 보여 준다.
        // 터미널 ask 카드는 취소로 답해 둔다(원본도 채널 것이 아니면 모두 `resolve`를 부른다).
        for (request_id, from_channel, over_acp) in &pending {
            if !from_channel && !over_acp {
                self.resolve_permission(request_id, PermissionOutcome::Cancelled);
            }
        }
        let mut acp_requests = Vec::new();
        for (request_id, from_channel, over_acp) in &pending {
            let removed = self.inner.state.borrow_mut().permissions.shift_remove(request_id);
            let Some(removed) = removed else { continue };
            if *from_channel {
                self.broadcast_resolved(request_id, &removed.session_id);
            } else if *over_acp {
                acp_requests.push((request_id.clone(), removed.session_id));
            }
        }
        let tail = crate::acp::last_utf16_units(&acp.stderr_tail(), 2000);
        let mut any_in_tmux = false;
        for sess in &sessions {
            let was_running = {
                let mut s = sess.borrow_mut();
                s.loaded = false;
                s.channel = None;
                any_in_tmux |= s.in_tmux;
                std::mem::replace(&mut s.running, false)
            };
            if was_running {
                self.append(sess, json!({"sessionUpdate": AGENT_EXIT, "code": code, "stderrTail": tail}));
            }
        }
        // 원본에서는 ACP 승인의 뒷정리(알림)가 이 함수가 끝난 뒤에 돈다.
        for (request_id, session_id) in acp_requests {
            self.broadcast_resolved(&request_id, &session_id);
        }
        // tmux 창의 TUI는 도구 승인을 브리지에 기다린다: 폰을 기다리지 않고 다시 붙는다.
        if !stopped && any_in_tmux {
            let hub = self.clone();
            spawn_local(async move {
                if let Err(error) = hub.agent().await {
                    hub.log(&format!("gjc ACP restart failed: {}", error_text(&error)));
                }
            });
        }
    }

    /// `hub.ts:434-438`.
    pub fn stop(&self) {
        let acp = {
            let mut state = self.inner.state.borrow_mut();
            state.stopped = true;
            state.acp.clone()
        };
        if let Some(acp) = acp {
            acp.kill();
        }
    }

    /// ACP 프로세스가 (다시) 뜬 뒤, 브리지의 tmux 창이 호스트하는 세션을 모두 올린다. 그러기 전에는 그 승인 채널을
    /// 아무도 보지 않아, 터미널에서 친 도구가 폰만 줄 수 있는 답을 60초 기다리다 거절된다. `hub.ts:445-458`.
    async fn reattach(&self) {
        let Some(tmux) = &self.inner.tmux else { return };
        if self.inner.state.borrow().stopped {
            return;
        }
        let mut windows: IndexMap<String, String> = tmux.hosted_sessions().await.into_iter().map(|w| (w.session_id, w.cwd)).collect();
        for sess in self.sessions() {
            let s = sess.borrow();
            if s.in_tmux && !windows.contains_key(&s.session_id) {
                windows.insert(s.session_id.clone(), s.cwd.clone());
            }
        }
        for (session_id, window_cwd) in windows {
            let known = self.session(&session_id);
            if known.as_ref().is_some_and(|sess| sess.borrow().loaded) || self.inner.state.borrow().stopped {
                continue;
            }
            let cwd = match &known {
                Some(sess) => Some(sess.borrow().cwd.clone()),
                None if !window_cwd.is_empty() => Some(window_cwd),
                None => self.inner.saved.find(&session_id).map(|saved| saved.cwd),
            };
            let Some(cwd) = cwd else { continue };
            let sess = self.state_for(&session_id, Some(&cwd));
            if let Err(error) = self.load(&sess, true).get().await {
                self.log(&format!("reattach {session_id} failed: {}", error_text(&error)));
            }
        }
    }

    /// gjc 0.18.7에서 본 것: 몇 시간 돌면 ACP 프로세스의 브로커 소켓이 망가져, 프로세스를 다시 띄울 때까지 모든 resume이
    /// 약 10초 뒤 "SDK request outcome is uncertain after the frame was sent"로 실패한다. 턴 중인 것이 없으면
    /// 그 프로세스를 버려 다음 요청이 새로 띄우게 한다. `hub.ts:466-474`.
    fn recycle_on_broker_loss(&self, acp: &Rc<AcpProcess>, error: &RpcError) {
        if !error.message.contains("outcome is uncertain after the frame was sent") {
            return;
        }
        {
            let state = self.inner.state.borrow();
            if state.sessions.values().any(|sess| sess.borrow().running) || !state.permissions.is_empty() {
                return;
            }
            if !state.acp.as_ref().is_some_and(|current| Rc::ptr_eq(current, acp)) {
                return;
            }
        }
        // 그 자리에서 떼어 내야 바로 다음 요청이 새 프로세스를 띄운다.
        self.on_exit(acp, None);
        acp.kill();
    }

    /// ACP 런처가 가리키는 gjc 빌드를 바꾼 쪽이 SIGHUP을 보낸다. 새 세션이 그 빌드로 돌게 ACP 프로세스를 다시 띄우되,
    /// 폰이 시작한 턴과 기다리는 승인이 없을 때만 한다. 있으면 마지막 것이 끝날 때 다시 본다. `hub.ts:481-484`.
    pub fn recycle_when_idle(&self) {
        self.inner.state.borrow_mut().recycle_pending = true;
        self.maybe_recycle();
    }

    /// `hub.ts:486-488`.
    pub fn recycle_pending(&self) -> bool {
        self.inner.state.borrow().recycle_pending
    }

    /// `hub.ts:490-502`.
    fn maybe_recycle(&self) {
        let acp = {
            let mut state = self.inner.state.borrow_mut();
            if !state.recycle_pending {
                return;
            }
            // 돌고 있지 않다: 다음 agent()가 새 빌드를 띄운다. 아직 뜨는 중이다: 뜬 뒤 다시 본다.
            let Some(acp) = state.acp.clone() else {
                if state.starting.is_none() {
                    state.recycle_pending = false;
                }
                return;
            };
            let busy = state.sessions.values().any(|sess| {
                let s = sess.borrow();
                s.running || s.remote_ask_answers > 0
            });
            if busy || !state.permissions.is_empty() {
                return;
            }
            acp
        };
        self.on_exit(&acp, None);
        self.inner.state.borrow_mut().restart_delay_ms = 0;
        acp.kill();
    }

    /// `setTimeout(() => this.#maybeRecycle(), 0)`.
    fn recycle_soon(&self) {
        if self.inner.state.borrow().recycle_pending {
            let hub = self.clone();
            spawn_local(async move { hub.maybe_recycle() });
        }
    }

    // ── gjc에서 오는 것 ──────────────────────────────────────────────────────

    /// `hub.ts:506-513`.
    fn on_notification(&self, method: &str, mut params: Value) {
        if method != "session/update" {
            return;
        }
        let Some(session_id) = params.get("sessionId").and_then(Value::as_str).map(str::to_string) else { return };
        // 업데이트가 객체가 아니면 버린다(원본은 여기서 예외가 나 읽기 루프가 죽는다).
        let Some(update) = params.get_mut("update").map(Value::take).filter(Value::is_object) else { return };
        let sess = self.state_for(&session_id, None);
        if self.hold_echo(&sess, &update) {
            return;
        }
        let in_tmux = sess.borrow().in_tmux;
        let shown = if in_tmux { crate::host_asks::terminal_ask(update.clone()) } else { update.clone() };
        self.append(&sess, shown);
        self.look_for_hand_over(&sess, &update);
        let watching = {
            let s = sess.borrow();
            s.channel.is_some() && !s.replaying
        };
        if watching {
            self.watch_channel(&sess, &update);
        }
    }

    /// gjc가 브리지에 보내는 요청은 `session/request_permission`뿐이다. 폰이 답할 때까지 세워 둔다. `hub.ts:720-738`.
    fn on_request(&self, acp: &Rc<AcpProcess>, id: Value, method: &str, params: &Value) {
        if method != "session/request_permission" {
            acp.respond(&id, Err(RpcError::new(-32601, format!("Method not supported by gjc-mobile bridge: {method}"))));
            return;
        }
        let options = params.get("options").and_then(Value::as_array).cloned().unwrap_or_default();
        let session = params.get("sessionId").cloned();
        let session_id = session.as_ref().and_then(Value::as_str).unwrap_or_default().to_string();
        self.show_permission(session, session_id, params.get("toolCall").cloned(), options, false, false, Resolver::Acp { acp: acp.clone(), id });
    }

    /// 승인 카드를 목록에 올리고 모든 폰에 알린다. 돌려주는 값은 그 요청 id.
    #[allow(clippy::too_many_arguments)]
    fn show_permission(&self, session: Option<Value>, session_id: String, tool_call: Option<Value>, options: Vec<Value>, host_ask: bool, from_channel: bool, resolver: Resolver) -> String {
        let request_id = {
            let mut state = self.inner.state.borrow_mut();
            let n = state.next_permission;
            state.next_permission += 1;
            format!("perm-{n}")
        };
        // `publicPermission`: {requestId, sessionId, toolCall, options}. 없는 값(undefined)의 키는 나가지 않는다. `hub.ts:1872-1874`.
        let mut public = Map::new();
        public.insert("requestId".into(), Value::String(request_id.clone()));
        if let Some(session) = session {
            public.insert("sessionId".into(), session);
        }
        if let Some(tool_call) = tool_call {
            public.insert("toolCall".into(), tool_call);
        }
        public.insert("options".into(), Value::Array(options.clone()));
        let public = Value::Object(public);
        let pending = Pending { session_id: session_id.clone(), public: Rc::from(public.to_string()), options, host_ask, from_channel, resolver: Rc::new(resolver) };
        self.inner.state.borrow_mut().permissions.insert(request_id.clone(), pending);
        self.broadcast_all("permission.request", Some(&session_id), &public);
        request_id
    }

    /// 승인에 답한다. 채널 것은 세션 CLI로 답하는 나머지 일을 미래값으로 돌려준다(부른 쪽이 기다리거나 띄운다).
    fn resolve_permission(&self, request_id: &str, outcome: PermissionOutcome) -> Option<crate::acp::LocalFuture<()>> {
        let (resolver, session_id) = {
            let state = self.inner.state.borrow();
            let pending = state.permissions.get(request_id)?;
            (pending.resolver.clone(), pending.session_id.clone())
        };
        match &*resolver {
            Resolver::Acp { acp, id } => {
                self.inner.state.borrow_mut().permissions.shift_remove(request_id);
                self.broadcast_resolved(request_id, &session_id);
                self.recycle_soon();
                acp.respond(id, Ok(json!({"outcome": outcome.to_json()})));
                None
            }
            Resolver::Channel { sess, request } => self.answer_channel(sess, request, outcome),
            Resolver::HostAsk { sess, id, question_id, answers } => {
                self.answer_host_ask(sess, id, question_id.as_deref(), answers, &outcome);
                None
            }
        }
    }

    /// `hub.ts:740-769`.
    fn state_for(&self, session_id: &str, cwd: Option<&str>) -> Sess {
        let mut state = self.inner.state.borrow_mut();
        if let Some(sess) = state.sessions.get(session_id) {
            if let Some(cwd) = cwd.filter(|cwd| !cwd.is_empty()) {
                sess.borrow_mut().cwd = cwd.to_string();
            }
            return sess.clone();
        }
        let sess = Rc::new(RefCell::new(Session::new(session_id, cwd.map_or_else(|| self.inner.options.default_cwd.clone(), str::to_string))));
        state.sessions.insert(session_id.to_string(), sess.clone());
        sess
    }

    /// 업데이트에 `seq`를 찍어 버퍼에 넣고, 그 세션을 보는 폰에 보낸다. `hub.ts:771-792`.
    fn append(&self, sess: &Sess, mut update: Value) {
        if update.get("sessionUpdate").and_then(Value::as_str) == Some("config_option_update")
            && let Some(options) = update.get("configOptions").and_then(Value::as_array) {
                let supported = supported_config_options(options);
                sess.borrow_mut().config_options = supported.clone();
                if let Some(slot) = update.get_mut("configOptions") {
                    *slot = Value::Array(supported);
                }
            }
        self.track(sess, &update);
        let text: Rc<str> = Rc::from(update.to_string());
        let (session_id, seq, quiet) = {
            let mut s = sess.borrow_mut();
            s.seq += 1;
            let seq = s.seq;
            s.buffer_bytes += text.len();
            s.buffer.push_back(Buffered { seq, text: text.clone() });
            let (max_updates, max_bytes) = (self.inner.options.max_buffered_updates, self.inner.options.max_buffered_bytes);
            while s.buffer.len() > max_updates || (s.buffer_bytes > max_bytes && s.buffer.len() > 1) {
                if let Some(dropped) = s.buffer.pop_front() {
                    s.buffer_bytes -= dropped.text.len();
                }
            }
            (s.session_id.clone(), seq, s.quiet_replay)
        };
        // 채팅을 보고 있는 폰은 브리지가 스스로 다시 올린 세션의 재생분을 이미 갖고 있다.
        if quiet {
            return;
        }
        let payload = format!("{{\"sessionId\":{},\"seq\":{seq},\"update\":{text}}}", Value::String(session_id.clone()));
        let body = Hub::event_body("session.update", &payload);
        let clients: Vec<HubClient> = self.inner.state.borrow().clients.values().filter(|entry| entry.sessions.contains(&session_id)).map(|entry| entry.client.clone()).collect();
        for client in clients {
            (client.deliver)("session.update", Some(&session_id), &body);
        }
    }

    /// 모든 폰이 어차피 보는 흐름에서 목록의 상태(일하는 중/쉼, tok/s)를 챙긴다. `hub.ts:795-831`.
    fn track(&self, sess: &Sess, update: &Value) {
        let kind = update.get("sessionUpdate").and_then(Value::as_str);
        let now = now_ms();
        sess.borrow_mut().answer.update(update);
        // session/load가 재생하는 이력도 같은 업데이트로 온다. Throughput은 살아 있는 턴 밖의 것을 무시한다.
        if matches!(kind, Some("agent_message_chunk" | "agent_thought_chunk")) {
            if let Some(text) = update.get("content").and_then(|content| content.get("text")).and_then(Value::as_str) {
                sess.borrow_mut().throughput.add(text);
            }
            return;
        }
        if matches!(kind, Some("tool_call" | "tool_call_update")) {
            let Some(id) = update.get("toolCallId").and_then(Value::as_str) else { return };
            let status = update.get("status").and_then(Value::as_str);
            if matches!(status, Some("completed" | "failed")) {
                sess.borrow_mut().throughput.tool_ended(id, now);
            } else if kind == Some("tool_call") {
                sess.borrow_mut().throughput.tool_started(id, now);
            }
            return;
        }
        let (active, was_active) = {
            let mut s = sess.borrow_mut();
            if kind == Some("session_info_update") {
                let meta = update.get("_meta");
                if let Some(running) = meta.and_then(|m| m.get("running")).and_then(Value::as_bool) {
                    s.host_running = running;
                }
                if let Some(phase) = meta.and_then(|m| m.get("gjcPhase")).and_then(Value::as_str) {
                    s.host_phase = Some(phase.to_string());
                }
            }
            if matches!(kind, Some(TURN_END | AGENT_EXIT)) {
                s.host_running = false;
            }
            (s.is_active(), s.throughput.active())
        };
        if active == was_active {
            return;
        }
        if active {
            sess.borrow_mut().throughput.start(now);
            // 턴의 첫 메시지가 끝나기 전의 기준값.
            let _ = self.sample_usage(sess);
            self.ensure_status_timer();
            self.publish_status(sess);
        } else {
            self.sample_host_asks(sess, true);
            {
                let mut s = sess.borrow_mut();
                s.throughput.finish(now_ms());
                // gjc는 턴이 끝나면 대기열을 비우거나 버린다. 그것이 시작한 후속 턴은 세션을 다시 일하는 중으로 만든다.
                s.queued.clear();
            }
            // 마지막 메시지의 토큰은 턴 끝에 gjc의 사용량에 오른다. 쉬는 속도를 알리기 전에 받아 온다.
            let sampled = self.sample_usage(sess);
            let (hub, sess) = (self.clone(), sess.clone());
            spawn_local(async move {
                sampled.get().await;
                hub.publish_status(&sess);
            });
        }
    }

    /// `hub.ts:833-835`.
    fn publish_status(&self, sess: &Sess) {
        let (status, session_id) = {
            let s = sess.borrow();
            (s.status(), s.session_id.clone())
        };
        self.broadcast_all("session.status", Some(&session_id), &status);
    }

    /// gjc의 누적 출력 토큰(`session.stats`)을 세션의 계량기에 넣는다. 세션마다 한 번에 하나. 실패하면(이 ACP 프로세스에
    /// 열려 있지 않은 세션, 옛 gjc) 글 길이 추정이 그대로 쓰인다. `hub.ts:841-853`.
    fn sample_usage(&self, sess: &Sess) -> Flag {
        let session_id = {
            let mut s = sess.borrow_mut();
            if !s.loaded {
                return Flag::resolved(());
            }
            if let Some(sample) = &s.usage_sample {
                return sample.clone();
            }
            s.usage_sample = Some(Flag::new());
            s.session_id.clone()
        };
        let flag = sess.borrow().usage_sample.clone().unwrap_or_default();
        let (hub, sess, done) = (self.clone(), sess.clone(), flag.clone());
        spawn_local(async move {
            let stats = hub.sdk(SdkCall { session_id: &session_id, kind: "query", op: "session.stats", input: None, confirm: false, internal: true }).await;
            let mut s = sess.borrow_mut();
            if let Some(output) = stats.ok().as_ref().and_then(output_tokens) {
                s.throughput.usage(output);
            }
            s.usage_sample = None;
            drop(s);
            done.resolve(());
        });
        flag
    }

    /// gjc의 대기열(`queue.messages.list`)을 읽어 둔다. gjc는 대기열 변화를 ACP로 알리지 않고, TUI에서 친 steer는
    /// 여기서만 보인다. 세션마다 한 번에 하나. 실패한 읽기는 마지막 목록을 그대로 둔다. `hub.ts:860-874`.
    fn sample_queue(&self, sess: &Sess) -> Flag {
        let session_id = {
            let mut s = sess.borrow_mut();
            if !s.loaded {
                return Flag::resolved(());
            }
            if let Some(sample) = &s.queue_sample {
                return sample.clone();
            }
            s.queue_sample = Some(Flag::new());
            s.session_id.clone()
        };
        let sampled_at = now_ms();
        let flag = sess.borrow().queue_sample.clone().unwrap_or_default();
        let (hub, sess, done) = (self.clone(), sess.clone(), flag.clone());
        spawn_local(async move {
            let result = hub.sdk(SdkCall { session_id: &session_id, kind: "query", op: "queue.messages.list", input: None, confirm: false, internal: true }).await;
            if let Ok(result) = result {
                let queue = queued_messages(&result);
                {
                    let mut s = sess.borrow_mut();
                    if s.is_active() {
                        s.queued.clone_from(&queue);
                    }
                }
                hub.settle_echo_hold(&sess, &queue, sampled_at);
            }
            sess.borrow_mut().queue_sample = None;
            done.resolve(());
        });
        flag
    }

    /// 일하는 세션이 있는 동안 1초마다: 목록 행은 살아 있는 속도를, 채팅은 gjc의 대기열을 본다. `hub.ts:1026-1041`.
    fn ensure_status_timer(&self) {
        {
            let mut state = self.inner.state.borrow_mut();
            if state.status_timer {
                return;
            }
            state.status_timer = true;
        }
        let hub = self.clone();
        spawn_local(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(1000)).await;
                if hub.inner.state.borrow().stopped {
                    break;
                }
                let active: Vec<Sess> = hub.sessions().into_iter().filter(|sess| sess.borrow().is_active()).collect();
                for sess in &active {
                    hub.sample_host_asks(sess, false);
                    hub.sync_remote_asks(sess);
                    hub.watch_stuck_turn(sess);
                    let (usage, queue) = (hub.sample_usage(sess), hub.sample_queue(sess));
                    let (hub, sess) = (hub.clone(), sess.clone());
                    spawn_local(async move {
                        usage.get().await;
                        queue.get().await;
                        hub.publish_status(&sess);
                    });
                }
                if active.is_empty() {
                    break;
                }
            }
            hub.inner.state.borrow_mut().status_timer = false;
        });
    }

    // ── 폰이 부르는 것 ───────────────────────────────────────────────────────

    /// `hub.ts:1049-1057`.
    pub async fn host_info(&self) -> RpcResult {
        self.agent().await?;
        let mut info = Map::new();
        info.insert("hostName".into(), Value::String(self.inner.options.host_name.clone()));
        if let Some(agent_info) = self.inner.state.borrow().agent_info.clone() {
            info.insert("agentInfo".into(), agent_info);
        }
        info.insert("defaultCwd".into(), Value::String(self.inner.options.default_cwd.clone()));
        info.insert("bridgeVersion".into(), Value::String(self.inner.options.version.clone()));
        Ok(Value::Object(info))
    }

    /// `hub.ts:1059-1082`.
    pub fn list_sessions(&self, cwd: Option<&str>, cursor: Option<&str>, query: Option<&str>) -> Value {
        let page = self.inner.saved.list(&ListParams { cwd: cwd.map(str::to_string), query: query.map(str::to_string), cursor: cursor.map(str::to_string), limit: None });
        let listed: HashSet<&str> = page.sessions.iter().map(|s| s.session_id.as_str()).collect();
        // 이 브리지가 만들었지만 아직 트랜스크립트를 쓰지 않은 세션(프롬프트를 보낸 적이 없다).
        let needle = query.map(|q| q.trim().to_lowercase()).filter(|q| !q.is_empty());
        let candidates: Vec<(String, String)> = if cursor.is_some_and(|c| !c.is_empty()) {
            Vec::new()
        } else {
            self.sessions()
                .iter()
                .filter_map(|sess| {
                    let s = sess.borrow();
                    let wanted = s.loaded
                        && !listed.contains(s.session_id.as_str())
                        && cwd.is_none_or(|cwd| cwd.is_empty() || s.cwd == cwd)
                        && needle.as_ref().is_none_or(|needle| format!("{}\n{}", s.cwd, s.session_id).to_lowercase().contains(needle.as_str()));
                    wanted.then(|| (s.session_id.clone(), s.cwd.clone()))
                })
                .collect()
        };
        let saved = if candidates.is_empty() { HashSet::new() } else { self.inner.saved.ids() };
        let now = iso_from_ms(now_ms());
        let fresh = candidates.into_iter().filter(|(id, _)| !saved.contains(id)).map(|(id, cwd)| json!({"sessionId": id, "cwd": cwd, "updatedAt": now}));
        let sessions: Vec<Value> = fresh
            .chain(page.sessions.iter().map(crate::saved_sessions::SavedSession::to_json))
            .map(|mut row| {
                let status = row.get("sessionId").and_then(Value::as_str).and_then(|id| self.session(id)).map(|sess| sess.borrow().status());
                if let Some(object) = row.as_object_mut() {
                    match status {
                        Some(Value::Object(status)) => object.extend(status),
                        _ => {
                            object.insert("running".into(), Value::Bool(false));
                        }
                    }
                }
                row
            })
            .collect();
        let mut out = Map::new();
        out.insert("sessions".into(), Value::Array(sessions));
        if let Some(cursor) = page.next_cursor.filter(|c| !c.is_empty()) {
            out.insert("nextCursor".into(), Value::String(cursor));
        }
        Value::Object(out)
    }

    /// 새 세션을 만들고 연다. 돌려주는 값은 스냅숏의 JSON 글. `hub.ts:1084-1111`.
    pub async fn new_session(&self, client_id: &str, cwd: Option<&str>) -> RpcResult<String> {
        let acp = self.agent().await?;
        let cwd = cwd.filter(|cwd| !cwd.is_empty()).map_or_else(|| self.inner.options.default_cwd.clone(), str::to_string);
        // 없는 cwd에 gjc는 세션 호스트를 띄운 뒤에야 "Lifecycle worktree does not exist"로 답한다.
        if !is_directory(&cwd) {
            return Err(RpcError::new(-32602, format!("호스트에 작업 디렉터리가 없습니다: {cwd}")));
        }
        let tmux_skipped = match &self.inner.tmux {
            Some(tmux) => tmux.unavailable().await.filter(|reason| !reason.is_empty()),
            None => None,
        };
        if let Some(reason) = &tmux_skipped {
            self.log(&format!("tmux skipped (opening over ACP): {}", crate::acp::first_utf16_units(reason, 200)));
        }
        let result = acp.request("session/new", json!({"cwd": cwd, "mcpServers": []})).await?;
        let session_id = result.get("sessionId").and_then(Value::as_str).ok_or_else(|| RpcError::plain("gjc의 session/new 응답에 sessionId가 없습니다"))?.to_string();
        if let Some(tmux) = self.inner.tmux.as_ref().filter(|_| tmux_skipped.is_none()) {
            // ACP는 방금 쓴 세션을 놓고, 창 안의 gjc가 그것을 이어 연다. 폰은 여느 터미널 세션처럼 그 TUI 호스트에 붙는다.
            // 실패하면 (빈) 세션은 저장된 채 남는다.
            let handed = async {
                acp.request("session/close", json!({"sessionId": session_id})).await.map_err(|e| (e.message, "tmux_handoff_failed".to_string()))?;
                tmux.open(&session_id, &cwd).await.map_err(|e| (e.message.clone(), e.code.as_str().to_string()))
            };
            if let Err((message, code)) = handed.await {
                return Err(RpcError::with_data(-32021, format!("새 세션을 tmux 창으로 열지 못했습니다({session_id}): {message}"), json!({"code": code})));
            }
            self.state_for(&session_id, Some(&cwd)).borrow_mut().in_tmux = true;
            return self.open_session(client_id, &session_id, Some(&cwd), 0.0).await;
        }
        let sess = self.state_for(&session_id, Some(&cwd));
        {
            let mut s = sess.borrow_mut();
            s.loaded = true;
            if let Some(options) = result.get("configOptions").and_then(Value::as_array) {
                s.config_options = supported_config_options(options);
            } else {
                let current = std::mem::take(&mut s.config_options);
                s.config_options = supported_config_options(&current);
            }
        }
        Ok(self.subscribe(client_id, &sess, 0.0, false))
    }

    /// 세션을 열고 그 연결을 구독시킨다. `hub.ts:1113-1122`.
    pub async fn open_session(&self, client_id: &str, session_id: &str, cwd: Option<&str>, after_seq: f64) -> RpcResult<String> {
        let saved_cwd = if cwd.is_none() { self.inner.saved.find(session_id).map(|saved| saved.cwd) } else { None };
        let sess = self.state_for(session_id, cwd.or(saved_cwd.as_deref()));
        // 풀리는 중인 턴(`release_turn`)은 세션을 스스로 다시 올린다.
        let releasing = sess.borrow().releasing.clone();
        if let Some(releasing) = releasing {
            let _ = releasing.get().await;
        }
        if !sess.borrow().loaded {
            self.load(&sess, false).get().await?;
            return Ok(self.subscribe(client_id, &sess, 0.0, true));
        }
        Ok(self.subscribe(client_id, &sess, after_seq, false))
    }

    /// 세션을 ACP 프로세스에 올린다(`session/load`). 세션마다 한 번에 하나. `hub.ts:1125-1172`.
    fn load(&self, sess: &Sess, quiet: bool) -> Promise<Result<(), RpcError>> {
        let promise = {
            let mut s = sess.borrow_mut();
            if s.loaded {
                return Promise::resolved(Ok(()));
            }
            if let Some(loading) = &s.loading {
                return loading.clone();
            }
            let promise = Promise::new();
            s.loading = Some(promise.clone());
            promise
        };
        let (hub, sess, done) = (self.clone(), sess.clone(), promise.clone());
        spawn_local(async move {
            let outcome = hub.load_now(&sess, quiet).await;
            sess.borrow_mut().loading = None;
            done.resolve(outcome);
        });
        promise
    }

    async fn load_now(&self, sess: &Sess, quiet: bool) -> Result<(), RpcError> {
        let acp = self.agent().await?;
        let (session_id, cwd) = {
            let mut s = sess.borrow_mut();
            // 다시 올리면 이력 전체가 다시 재생된다. 재생 버퍼를 처음부터 다시 채운다.
            s.buffer.clear();
            s.buffer_bytes = 0;
            s.answer = AnswerSeen::default();
            s.host_phase = None;
            // 재생은 기다리는 ask를 실패("ends without a result")로 싣는다. 대기 중으로 다시 보인다.
            s.host_asks.clear();
            s.host_ask_scan = None;
            (s.session_id.clone(), s.cwd.clone())
        };
        // 카드는 그것을 읽어 온 ACP 프로세스와 함께 갔다(또는 아래에서 다시 읽힌다). 호스트가 다른 빌드일 수도 있다.
        self.drop_remote_asks(sess);
        {
            let mut s = sess.borrow_mut();
            s.remote_asks_done.clear();
            s.remote_asks_dismissed.clear();
            s.remote_asks_unsupported = false;
        }
        // 채널은 아래에서 다시 판단한다. 그 카드는 첫 읽기에서 돌아온다.
        let shown: Vec<String> = sess.borrow().channel.as_ref().map(|channel| channel.requests.keys().cloned().collect()).unwrap_or_default();
        for id in shown {
            self.drop_channel_request(sess, &id);
        }
        {
            let mut s = sess.borrow_mut();
            s.channel = None;
            s.replaying = true;
            s.quiet_replay = quiet;
        }
        let mut cwd = cwd;
        let mut loaded = acp.request("session/load", json!({"sessionId": session_id, "cwd": cwd, "mcpServers": []})).await;
        // 옮겨진 세션: gjc는 세션을 띄운 폴더로만 받는다(모듈 문서 "원본과 다른 점"). 그 폴더를 찾아 한 번 다시 올린다.
        if let Err(error) = &loaded
            && error.message.contains("conflicting session scope")
            && let Some(folder) = self.inner.saved.hosted_in(&session_id).filter(|folder| *folder != cwd)
        {
            self.log(&format!("session {session_id} is hosted from {folder}, not {cwd} (moved session); loading it there"));
            sess.borrow_mut().cwd = folder.clone();
            cwd = folder;
            loaded = acp.request("session/load", json!({"sessionId": session_id, "cwd": cwd, "mcpServers": []})).await;
        }
        {
            let mut s = sess.borrow_mut();
            s.replaying = false;
            s.quiet_replay = false;
            s.history_seq = s.seq;
            if quiet {
                let state = self.inner.state.borrow();
                for entry in state.clients.values().filter(|entry| entry.sessions.contains(&session_id)) {
                    s.resync.insert(entry.client.device.clone().unwrap_or_else(|| entry.client.id.clone()));
                }
            }
        }
        let result = match loaded {
            Ok(result) => result,
            Err(error) => {
                self.recycle_on_broker_loss(&acp, &error);
                return Err(error);
            }
        };
        {
            let mut s = sess.borrow_mut();
            if let Some(options) = result.get("configOptions").and_then(Value::as_array) {
                s.config_options = supported_config_options(options);
            } else {
                let current = std::mem::take(&mut s.config_options);
                s.config_options = supported_config_options(&current);
            }
        }
        // load마다 판단한다: 브리지가 (재시작 전에라도) 연 창이 호스트하고 있는가, 이제는 아닌가.
        if let Some(tmux) = &self.inner.tmux {
            let hosted = tmux.hosts(&session_id, &cwd).await;
            sess.borrow_mut().in_tmux = hosted;
        }
        // 모드보다 먼저: 채널을 켜면 세션이 prompt가 된다.
        if sess.borrow().in_tmux {
            self.enable_channel(sess).await;
        }
        let mode = sess.borrow().permission_mode;
        if mode != PermissionMode::Prompt {
            self.apply_permission_mode(&acp, &session_id, mode, None).await?;
        }
        sess.borrow_mut().loaded = true;
        self.announce_shown_mode(sess);
        // (재시작 전부터) 이미 기다리던 요청은 뒤에 오는 어떤 도구 호출도 알려 주지 않는다.
        self.read_channel(sess);
        Ok(())
    }

    /// 저장된 세션을 새 세션으로 복사해 연다(gjc가 load 때 복사된 이력을 재생한다). `hub.ts:1175-1181`.
    pub async fn fork_session(&self, client_id: &str, session_id: &str, cwd: Option<&str>) -> RpcResult<String> {
        let acp = self.agent().await?;
        let cwd = cwd
            .map(str::to_string)
            .or_else(|| self.session(session_id).map(|sess| sess.borrow().cwd.clone()))
            .or_else(|| self.inner.saved.find(session_id).map(|saved| saved.cwd))
            .filter(|cwd| !cwd.is_empty())
            .ok_or_else(|| RpcError::new(-32002, format!("Unknown session {session_id}")))?;
        let forked = acp.request("session/fork", json!({"sessionId": session_id, "cwd": cwd, "mcpServers": []})).await?;
        let forked_id = forked.get("sessionId").and_then(Value::as_str).ok_or_else(|| RpcError::plain("gjc의 session/fork 응답에 sessionId가 없습니다"))?.to_string();
        self.open_session(client_id, &forked_id, Some(&cwd), 0.0).await
    }

    /// 세션의 트랜스크립트와 산출물을 gjc를 통해 지운다. `hub.ts:1184-1198`.
    pub async fn delete_session(&self, session_id: &str) -> RpcResult {
        let sess = self.session(session_id);
        if sess.as_ref().is_some_and(|sess| sess.borrow().running) {
            return Err(RpcError::new(-32003, "Stop the running turn before deleting the session"));
        }
        let acp = self.agent().await?;
        if !sess.as_ref().is_some_and(|sess| sess.borrow().loaded) {
            // gjc는 아는 세션에서 지울 권한을 찾는다. 저장만 된 세션은 먼저 올린다.
            let cwd = sess.as_ref().map(|sess| sess.borrow().cwd.clone()).or_else(|| self.inner.saved.find(session_id).map(|saved| saved.cwd)).filter(|cwd| !cwd.is_empty());
            let Some(cwd) = cwd else { return Err(RpcError::new(-32002, format!("Unknown session {session_id}"))) };
            acp.request("session/load", json!({"sessionId": session_id, "cwd": cwd, "mcpServers": []})).await?;
        }
        acp.request("session/delete", json!({"sessionId": session_id})).await?;
        let mut state = self.inner.state.borrow_mut();
        state.sessions.shift_remove(session_id);
        for entry in state.clients.values_mut() {
            entry.sessions.remove(session_id);
        }
        Ok(json!({"ok": true}))
    }

    /// `hub.ts:1200-1202`.
    pub fn close_session(&self, client_id: &str, session_id: &str) {
        if let Some(entry) = self.inner.state.borrow_mut().clients.get_mut(client_id) {
            entry.sessions.remove(session_id);
        }
    }

    /// 연결을 세션에 구독시키고 스냅숏을 만든다. `hub.ts:1204-1223`.
    fn subscribe(&self, client_id: &str, sess: &Sess, after_seq: f64, force_reset: bool) -> String {
        let mut s = sess.borrow_mut();
        let mut state = self.inner.state.borrow_mut();
        let device = match state.clients.get_mut(client_id) {
            Some(entry) => {
                entry.sessions.insert(s.session_id.clone());
                entry.client.device.clone().unwrap_or_else(|| client_id.to_string())
            }
            None => client_id.to_string(),
        };
        let resync = s.resync.remove(&device);
        let first_seq = s.buffer.front().map_or(s.seq + 1, |entry| entry.seq);
        // seq는 2^53보다 한참 작다.
        #[allow(clippy::cast_precision_loss)]
        let (first, last, history) = (first_seq as f64, s.seq as f64, s.history_seq as f64);
        let reset = force_reset || resync || after_seq == 0.0 || after_seq < first - 1.0 || after_seq > last || after_seq < history;
        let mut out = String::new();
        out.push_str("{\"sessionId\":");
        out.push_str(&Value::String(s.session_id.clone()).to_string());
        out.push_str(",\"cwd\":");
        out.push_str(&Value::String(s.cwd.clone()).to_string());
        out.push_str(",\"configOptions\":");
        out.push_str(&Value::Array(s.config_options.clone()).to_string());
        // 터미널에서 시작한 턴도 센다(살아 있는 `_meta.running`, session.status와 같이): 그때 채팅을 연 폰은
        // 그 턴에 steer를 넣고, 쥐고 있던 사진 메시지는 그 턴이 끝나기를 기다린다.
        out.push_str(&format!(",\"running\":{},\"seq\":{},\"reset\":{reset},\"updates\":[", s.is_active(), s.seq));
        let mut first_entry = true;
        #[allow(clippy::cast_precision_loss)]
        for entry in s.buffer.iter().filter(|entry| reset || entry.seq as f64 > after_seq) {
            if !std::mem::replace(&mut first_entry, false) {
                out.push(',');
            }
            out.push_str(&format!("{{\"seq\":{},\"update\":{}}}", entry.seq, entry.text));
        }
        out.push_str("],\"permissions\":[");
        let mut first_entry = true;
        for pending in state.permissions.values().filter(|pending| pending.session_id == s.session_id) {
            if !std::mem::replace(&mut first_entry, false) {
                out.push(',');
            }
            out.push_str(&pending.public);
        }
        out.push_str(&format!("],\"permissionMode\":\"{}\"}}", s.shown_permission_mode().as_str()));
        out
    }

    /// 폰의 승인 모드 전환. gjc의 `permission_mode.set`으로 적용하고, 다시 올릴 때를 위해 간직하고, 버퍼 업데이트로
    /// 모든 폰에 알리고, 이 세션에서 이미 기다리던 승인을 새 모드가 했을 대로 끝낸다(`allow` → 한 번 허용,
    /// `deny` → 한 번 거절). `hub.ts:1230-1259`.
    pub async fn set_permission_mode(&self, session_id: &str, mode: Option<&Value>) -> RpcResult {
        let mode = mode.and_then(Value::as_str).and_then(PermissionMode::parse).ok_or_else(|| RpcError::new(-32602, "permission mode must be one of prompt, allow, deny"))?;
        let sess = self.loaded_session(session_id)?;
        let needs_channel = {
            let s = sess.borrow();
            mode == PermissionMode::Prompt && s.in_tmux && s.channel.is_none()
        };
        if needs_channel {
            self.enable_channel(&sess).await;
            if sess.borrow().channel.is_none() {
                return Err(RpcError::with_data(-32020, "터미널(tmux) 세션의 승인 채널을 켜지 못해 폰에서 승인할 수 없습니다. 브리지 로그를 확인하세요.", json!({"code": "approval_channel_unavailable"})));
            }
        }
        let kind = if mode == PermissionMode::Allow { "allow_once" } else { "reject_once" };
        let settle = |from_channel: bool| -> Vec<crate::acp::LocalFuture<()>> {
            if mode == PermissionMode::Prompt {
                return Vec::new();
            }
            let picks: Vec<(String, String)> = self
                .inner
                .state
                .borrow()
                .permissions
                .iter()
                .filter(|(_, pending)| pending.session_id == session_id && !pending.host_ask && pending.from_channel == from_channel)
                .filter_map(|(id, pending)| option_of_kind(&pending.options, &[kind]).map(|option| (id.clone(), option.to_string())))
                .collect();
            picks.into_iter().filter_map(|(id, option)| self.resolve_permission(&id, PermissionOutcome::Selected(option))).collect()
        };
        // gjc는 모드가 바뀌면 채널에서 기다리던 요청을 취소한다. 먼저 답한다.
        for answering in settle(true) {
            answering.await;
        }
        let acp = self.agent().await?;
        self.apply_permission_mode(&acp, session_id, mode, Some(&sess)).await?;
        {
            let mut s = sess.borrow_mut();
            s.permission_mode = mode;
            s.shown_mode = Some(mode);
        }
        self.append(&sess, json!({"sessionUpdate": PERMISSION_MODE_UPDATE, "mode": mode.as_str()}));
        for answering in settle(false) {
            spawn_local(answering);
        }
        Ok(json!({"mode": mode.as_str()}))
    }

    /// `hub.ts:1261-1270`.
    async fn apply_permission_mode(&self, acp: &Rc<AcpProcess>, session_id: &str, mode: PermissionMode, sess: Option<&Sess>) -> Result<(), RpcError> {
        let response = acp.request("_gjc/sdk/control", json!({"sessionId": session_id, "operation": "permission_mode.set", "input": {"mode": mode.as_str()}})).await?;
        if response.get("ok") != Some(&Value::Bool(false)) {
            return Ok(());
        }
        let error = response.get("error");
        let message = error.and_then(|e| e.get("message")).filter(|m| !m.is_null()).map_or_else(|| "permission_mode.set failed".to_string(), js_string);
        if let Some(sess) = sess.filter(|_| message.contains(STALE_ATTACHMENT)) {
            sess.borrow_mut().loaded = false;
            return Err(RpcError::with_data(-32002, NOT_OPEN, json!({"code": "session_reload_required"})));
        }
        let code = error.and_then(|e| e.get("code")).filter(|c| !c.is_null()).cloned().unwrap_or_else(|| json!("internal"));
        Err(RpcError::with_data(-32020, message, json!({"code": code})))
    }

    /// 턴을 시작한다. 받아들여지면 곧 돌아오고, 끝은 `x_gjcm_turn_end` 업데이트로 온다. `hub.ts:1272-1319`.
    pub async fn prompt(&self, session_id: &str, prompt: &Value, interrupting: bool) -> RpcResult {
        let acp = self.agent().await?;
        let sess = self.session(session_id);
        // 풀린 턴은 세션이 다시 올라오기 전에 끝난다. 폰은 벌써 다음 메시지를 보낼 수 있다.
        let releasing = sess.as_ref().and_then(|sess| sess.borrow().releasing.clone());
        if let Some(releasing) = releasing {
            let _ = releasing.get().await;
        }
        let sess = sess.filter(|sess| sess.borrow().loaded).ok_or_else(|| RpcError::new(-32002, NOT_OPEN))?;
        {
            let s = sess.borrow();
            if s.running || (s.interrupting && !interrupting) {
                return Err(RpcError::new(-32003, "A turn is already running in this session"));
            }
        }
        let blocks = prompt.as_array().filter(|blocks| !blocks.is_empty()).ok_or_else(|| RpcError::new(-32602, "prompt must be a non-empty block array"))?;
        let prompt_bytes = prompt.to_string().len();
        if prompt_bytes > PROMPT_BYTES_LIMIT {
            return Err(prompt_too_large(blocks, prompt_bytes));
        }
        let turn_id = uuid_v4().map_err(|e| RpcError::plain(format!("턴 id를 만들지 못했습니다: {e}")))?;
        let token = self.token();
        let done = Flag::new();
        {
            let mut s = sess.borrow_mut();
            s.running = true;
            s.turn_id = Some(turn_id.clone());
            s.turn_behind_host = s.host_running;
            let has_attachment = blocks.iter().any(|block| block.get("type").and_then(Value::as_str) != Some("text"));
            s.turn_attachment_text = if has_attachment { Some(prompt_text(blocks)).filter(|text| !text.is_empty()) } else { None };
            let echoed = echoed_blocks(blocks);
            s.echo_hold = if s.host_running && !echoed.is_empty() {
                Some(EchoHold { blocks: echoed.into(), updates: Vec::new(), text: queue_text(blocks), before: s.queued.iter().map(|m| m.id.clone()).collect(), queue_id: None, echoed_at: None, looked_at: None })
            } else {
                None
            };
            s.stuck_check = Some(StuckCheck { token, at: now_ms(), idle_seq: None, asking: false });
        }
        self.track(&sess, &json!({"sessionUpdate": "x_gjcm_turn_start"}));
        let answer = acp.request("session/prompt", json!({"sessionId": session_id, "prompt": prompt}));
        sess.borrow_mut().turn = Some(Turn { token, done: done.clone() });
        let (hub, turn_sess) = (self.clone(), sess.clone());
        spawn_local(async move {
            let outcome = answer.await;
            if let Ok(result) = &outcome {
                hub.recover_answer(&turn_sess, token, result).await;
            }
            hub.prompt_settled(&turn_sess, token, outcome);
            done.resolve(());
        });
        Ok(json!({"accepted": true, "turnId": turn_id}))
    }

    /// 답 글 없이 끝난 턴의 답을 세션 호스트에서 얻어 턴 끝보다 먼저 싣는다. 원본에 없다(모듈 문서 "원본과 다른 점").
    /// 얻지 못하면 로그만 남기고 원본처럼 답 없이 끝낸다.
    async fn recover_answer(&self, sess: &Sess, token: u64, result: &Value) {
        let mine = |s: &Session| s.turn.as_ref().is_some_and(|turn| turn.token == token);
        let ended = result.get("stopReason").filter(|reason| !reason.is_null()).is_none_or(|reason| reason.as_str() == Some("end_turn"));
        if !ended || !mine(&sess.borrow()) {
            return;
        }
        // 붙잡아 둔 사용자 메시지가 답보다 먼저 보여야 한다(`prompt_settled`가 곧 할 일이다).
        self.release_echo(sess);
        if !sess.borrow().answer.silent() {
            return;
        }
        let Ok(acp) = self.agent().await else { return };
        let session_id = sess.borrow().session_id.clone();
        let asked = tokio::time::timeout(Duration::from_millis(ANSWER_RECOVERY_TIMEOUT_MS), self.sdk_request(&acp, sess, true, "session.last_assistant", json!({}), false)).await;
        let text = match asked {
            Ok(Ok(response)) => first_item(&response).and_then(Value::as_str).map(str::to_string),
            Ok(Err(error)) => {
                self.log(&format!("turn of {session_id} ended without an answer, and asking its host for one failed: {}", error.message));
                return;
            }
            Err(_) => {
                self.log(&format!("turn of {session_id} ended without an answer, and its host did not say one within {ANSWER_RECOVERY_TIMEOUT_MS} ms"));
                return;
            }
        };
        let Some(text) = text else { return };
        {
            let s = sess.borrow();
            // 그 사이 턴이 풀렸거나(`release_turn`) 늦은 글이 왔으면 싣지 않는다.
            if !mine(&s) || !s.answer.silent() || !s.answer.is_new(&text) {
                return;
            }
        }
        self.log(&format!("turn of {session_id} ended without an answer (a moved session?); took it from the host ({} bytes)", text.len()));
        self.append(sess, json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}));
    }

    /// `session/prompt`가 끝났을 때. `hub.ts:1297-1316`.
    fn prompt_settled(&self, sess: &Sess, token: u64, outcome: RpcResult) {
        // `release_turn`이 이미 끝낸 턴이다. 늦은 답이 다음 턴을 끝내서는 안 된다.
        if sess.borrow().turn.as_ref().map(|turn| turn.token) != Some(token) {
            return;
        }
        match outcome {
            Ok(result) => {
                // 답이 왔으니 gjc가 가져간 것이다: 대기열 읽기가 놓친 넘겨받기라도 메시지를 턴 끝보다 먼저 보인다.
                self.release_echo(sess);
                let stop_reason = result.get("stopReason").filter(|reason| !reason.is_null()).cloned().unwrap_or_else(|| json!("end_turn"));
                self.end_turn(sess, json!({"sessionUpdate": TURN_END, "stopReason": stop_reason}));
            }
            Err(error) => {
                // 아직 붙잡혀 있다: 모델에 닿지 못했으므로(gjc 0.19.3은 대기열에서 지워진 프롬프트를
                // "Prompt submission failed."로 실패시킨다) 말한 것으로 보이지 않는다.
                sess.borrow_mut().echo_hold = None;
                let message = error.message;
                if message.contains(STALE_ATTACHMENT) {
                    sess.borrow_mut().loaded = false;
                }
                // 실패가 아니라 멈춤이다. `undelivered`는 보낸 폰에게 메시지를 입력창에 되돌리라는 뜻이다.
                if message.contains(PREFLIGHT_CANCELLED) {
                    self.end_turn(sess, json!({"sessionUpdate": TURN_END, "stopReason": "cancelled", "undelivered": true}));
                } else {
                    self.end_turn(sess, json!({"sessionUpdate": TURN_END, "stopReason": "error", "error": message}));
                }
            }
        }
    }

    /// `hub.ts:1321-1332`.
    fn end_turn(&self, sess: &Sess, mut turn_end: Value) {
        // 이 id는 프롬프트를 보낸 폰만 안다. 그래서 그 폰만 `undelivered` 메시지를 되가져간다.
        let turn_id = {
            let mut s = sess.borrow_mut();
            s.turn = None;
            s.running = false;
            s.turn_behind_host = false;
            s.turn_attachment_text = None;
            s.stuck_check = None;
            s.turn_id.take()
        };
        if let (Some(turn_id), Some(object)) = (turn_id, turn_end.as_object_mut()) {
            object.insert("turnId".into(), Value::String(turn_id));
        }
        self.append(sess, turn_end);
        self.maybe_recycle();
    }

    /// 폰의 멈춤. gjc는 클라이언트가 자기 것인 실행만 멈추게 하므로, TUI에서 친 턴과 그 뒤에 들어간 폰 프롬프트는
    /// 그 자리에서 거절하고 터미널의 Esc를 가리킨다. 그런 폰 턴 가운데 호스트에 할 일이 남지 않은 것은 gjc ACP가
    /// 더는 끝내지 않는 것이므로 풀어 준다(`release_turn`). 이것은 터미널이 호스트하는 세션 이야기이고, gjc ACP가
    /// 스스로 호스트하는 세션의 멈춤은 그냥 `session/cancel`이다. `hub.ts:1345-1364`.
    pub async fn cancel(&self, session_id: &str) -> RpcResult {
        let sess = self.session(session_id);
        let releasing = sess.as_ref().and_then(|sess| sess.borrow().releasing.clone());
        if let Some(releasing) = releasing {
            releasing.get().await?;
            return Ok(json!({"ok": true}));
        }
        // 브리지 자신의 턴은 전처럼 멈춘다.
        let ask_host = sess.as_ref().filter(|sess| {
            let s = sess.borrow();
            s.loaded && if s.running { s.turn_behind_host } else { s.host_running }
        });
        if let Some(sess) = ask_host {
            let host = self.host_state(sess).await;
            let running = sess.borrow().running;
            match host {
                Some(host) if host.terminal => {
                    if running && host.idle {
                        self.release_turn(sess).get().await?;
                        return Ok(json!({"ok": true}));
                    }
                    if running || !host.idle {
                        return Err(host_turn_stop(running));
                    }
                }
                None if running => return Err(host_turn_stop(true)),
                _ => {}
            }
        }
        self.cancel_turn(session_id).await
    }

    /// 브리지가 가진 턴을 멈춘다: gjc가 그 `session/prompt`를 cancelled로 끝낸다. `hub.ts:1367-1373`.
    async fn cancel_turn(&self, session_id: &str) -> RpcResult {
        let waiting: Vec<String> = self.inner.state.borrow().permissions.iter().filter(|(_, pending)| pending.session_id == session_id).map(|(id, _)| id.clone()).collect();
        for request_id in waiting {
            if let Some(answering) = self.resolve_permission(&request_id, PermissionOutcome::Cancelled) {
                spawn_local(answering);
            }
        }
        self.agent().await?.notify("session/cancel", json!({"sessionId": session_id}));
        Ok(json!({"ok": true}))
    }

    /// `hub.ts:1568-1583`.
    pub async fn set_config(&self, session_id: &str, config_id: Option<&Value>, value: Option<&Value>) -> RpcResult {
        // 다시 뜬 ACP 프로세스(gjc 빌드 전환, 죽음)는 session/load 전에는 세션을 몰라 "Unknown session"(-32603)으로
        // 답한다. -32002는 폰이 세션을 다시 열고 다시 시도하게 한다.
        let sess = self.loaded_session(session_id)?;
        if let (Some("thinking"), Some(level)) = (config_id.and_then(Value::as_str), value.and_then(Value::as_str)) {
            return self.set_thinking(&sess, level).await;
        }
        let acp = self.agent().await?;
        let mut body = Map::new();
        body.insert("sessionId".into(), Value::String(session_id.to_string()));
        if let Some(config_id) = config_id {
            body.insert("configId".into(), config_id.clone());
        }
        if value.is_some_and(Value::is_boolean) {
            body.insert("type".into(), json!("boolean"));
        }
        if let Some(value) = value {
            body.insert("value".into(), value.clone());
        }
        let result = acp.request("session/set_config_option", Value::Object(body)).await?;
        let mut s = sess.borrow_mut();
        if let Some(options) = result.get("configOptions").and_then(Value::as_array) {
            s.config_options = supported_config_options(options);
        }
        Ok(json!({"configOptions": s.config_options}))
    }

    /// gjc의 `thinking`용 `session/set_config_option`은 모델 목록 전체를 세 번 다시 짓는다(약 1080개 모델에서 한 번에
    /// 약 1.3초, 합쳐 약 4.1초로 측정). 그것이 감싼 SDK `thinking.set`은 약 20ms에 답한다. 브리지는 거기에 단계를
    /// 적용하고, gjc의 `config_option_update`가 했을 대로 새 값을 스스로 알린다. `hub.ts:1591-1602`.
    async fn set_thinking(&self, sess: &Sess, level: &str) -> RpcResult {
        let (session_id, supported) = {
            let s = sess.borrow();
            let option = s.config_options.iter().find(|o| o.get("id").and_then(Value::as_str) == Some("thinking"));
            let supported = option.and_then(|o| o.get("options")).and_then(Value::as_array).is_some_and(|choices| choices.iter().any(|c| c.get("value").and_then(Value::as_str) == Some(level)));
            (s.session_id.clone(), supported)
        };
        if !supported {
            return Err(RpcError::new(-32602, format!("Unsupported thinking level: {level}")));
        }
        self.sdk(SdkCall { session_id: &session_id, kind: "control", op: "thinking.set", input: Some(json!({"level": level})), confirm: false, internal: false }).await?;
        let config_options: Vec<Value> = sess
            .borrow()
            .config_options
            .iter()
            .map(|option| {
                let mut option = option.clone();
                if option.get("id").and_then(Value::as_str) == Some("thinking")
                    && let Some(object) = option.as_object_mut() {
                        object.insert("currentValue".into(), Value::String(level.to_string()));
                    }
                option
            })
            .collect();
        self.append(sess, json!({"sessionUpdate": "config_option_update", "configOptions": config_options}));
        Ok(json!({"configOptions": sess.borrow().config_options}))
    }

    /// gjc의 내장 슬래시 명령(/context, /compact, /model, ...)은 ACP에서 가로채지 않는다(에이전트가 그대로 모델에
    /// 보낸다, gjc 0.18.7에서 측정). 같은 기능을 ACP 처분이 generic_safe인 `_gjc/sdk/query`·`_gjc/sdk/control` 연산으로
    /// 쓸 수 있으므로, 폰은 이 허용 목록 통로로 그것들을 부른다. `hub.ts:1681-1705`.
    pub async fn sdk(&self, call: SdkCall<'_>) -> RpcResult {
        let allowed = match call.kind {
            "query" => Some(SDK_QUERIES),
            "control" => Some(SDK_CONTROLS),
            _ => None,
        };
        if !call.internal && !allowed.is_some_and(|ops| ops.contains(&call.op)) {
            return Err(RpcError::new(-32601, format!("sdk {} {} is not exposed to the phone", call.kind, call.op)));
        }
        let sess = self.loaded_session(call.session_id)?;
        let acp = self.agent().await?;
        let input = call.input.unwrap_or_else(|| json!({}));
        let query = call.kind == "query";
        if !query && call.op == "turn.btw" {
            return Ok(json!({"result": self.side_question(&acp, &sess, &input).await?}));
        }
        let response = self.sdk_request(&acp, &sess, query, call.op, input, call.confirm).await?;
        if query {
            let items = dig(&response, &["page", "items"]).and_then(Value::as_array).cloned().unwrap_or_default();
            let items: Vec<Value> = if call.op == "context.get" { items.iter().map(without_system_prompt).collect() } else { items };
            let complete = dig(&response, &["page", "complete"]) != Some(&Value::Bool(false));
            return Ok(json!({"items": items, "complete": complete}));
        }
        // 측정한 모양: 대부분은 맨 결과로 답한다({renamed:true}, {path}, …). 일부(mode.goal.operate)는 제어 봉투로 답한다.
        if response.get("type").and_then(Value::as_str) == Some("control_response") {
            return Ok(json!({"result": response.get("result").cloned().unwrap_or(Value::Null)}));
        }
        Ok(json!({"result": response}))
    }

    /// 폰의 `/btw`(`turn.btw` {question, exchanges?: [{question, answer}]} → {replyText})를, 이 세션을 호스트하는 gjc가
    /// 가진 곁질문 연산에 싣는다. 부를 때마다 `runtime.capabilities`에서 읽는다(세션 호스트는 다른 빌드로 다시 뜰 수 있다).
    /// - `turn.btw`(로컬 패치 0004): 그대로. 턴 중에도 답하고 본 턴의 대기 요청을 곁대화에 섞지 않는 것은 이것뿐이라 먼저다.
    /// - `exchanges`를 받는 공식 `btw.ask`(`btwAskExchangesVersion` 1): 이력을 그대로 넘긴다.
    /// - 그것이 없는 공식 `btw.ask`(0.19.3은 `exchanges`를 받고 조용히 버린다): 답 달린 이력을 질문에 접어 넣는다.
    ///
    /// `hub.ts:1717-1740`.
    async fn side_question(&self, acp: &Rc<AcpProcess>, sess: &Sess, input: &Value) -> RpcResult {
        let response = self.sdk_request(acp, sess, true, "runtime.capabilities", json!({}), false).await?;
        let capabilities = first_item(&response);
        let Some(operations) = capabilities.and_then(|c| c.get("operations")).and_then(Value::as_array) else {
            return Err(RpcError::with_data(-32020, "gjc의 runtime.capabilities 응답에 연산 목록(page.items[0].operations)이 없습니다.", json!({"code": "internal"})));
        };
        let has = |name: &str| operations.iter().any(|op| op.as_str() == Some(name));
        let question = input.get("question").and_then(Value::as_str).unwrap_or_default();
        let exchanges = btw_exchanges(input.get("exchanges"));
        let text = |response: &Value, key: &str| response.get(key).filter(|v| !v.is_null()).map(js_string).unwrap_or_default();
        if has("turn.btw") {
            let reply = self.sdk_request(acp, sess, false, "turn.btw", input.clone(), false).await?;
            return Ok(json!({"replyText": text(&reply, "replyText")}));
        }
        let exchanges_version = capabilities.and_then(|c| c.get("btwAskExchangesVersion")).and_then(Value::as_f64).unwrap_or(0.0);
        if has("btw.ask") && exchanges_version >= 1.0 {
            let mut asked = Map::new();
            asked.insert("question".into(), Value::String(question.to_string()));
            if !exchanges.is_empty() {
                asked.insert("exchanges".into(), exchanges.iter().map(|e| json!({"question": e.question, "reply": e.answer})).collect());
            }
            let reply = self.sdk_request(acp, sess, false, "btw.ask", Value::Object(asked), false).await?;
            return Ok(json!({"replyText": text(&reply, "reply")}));
        }
        if has("btw.ask") {
            let reply = self.sdk_request(acp, sess, false, "btw.ask", json!({"question": fold_btw_exchanges(question, &exchanges)}), false).await?;
            return Ok(json!({"replyText": text(&reply, "reply")}));
        }
        Err(RpcError::with_data(
            -32020,
            "이 세션의 gjc에는 BTW 기능(btw.ask)이 없습니다. gjc 0.19.3 이상이 필요하고, 업데이트 전에 시작된 세션이면 gjc를 다시 시작해야 합니다.",
            json!({"code": "host_outdated"}),
        ))
    }

    /// `_gjc/sdk/query|control` 한 번 왕복. gjc의 `{ok:false}` 답은 종류가 붙은 오류가 된다. `hub.ts:1743-1782`.
    async fn sdk_request(&self, acp: &Rc<AcpProcess>, sess: &Sess, query: bool, op: &str, input: Value, confirm: bool) -> RpcResult {
        let session_id = sess.borrow().session_id.clone();
        let response = if query {
            acp.request("_gjc/sdk/query", json!({"sessionId": session_id, "query": op, "input": input})).await?
        } else {
            let mut body = Map::new();
            body.insert("sessionId".into(), Value::String(session_id));
            body.insert("operation".into(), Value::String(op.to_string()));
            body.insert("input".into(), input);
            if confirm {
                body.insert("confirm".into(), Value::Bool(true));
            }
            acp.request("_gjc/sdk/control", Value::Object(body)).await?
        };
        if response.get("ok") != Some(&Value::Bool(false)) {
            return Ok(response);
        }
        let error = response.get("error");
        let message = error.and_then(|e| e.get("message")).filter(|m| !m.is_null()).map_or_else(|| "sdk operation failed".to_string(), js_string);
        if message.contains(STALE_ATTACHMENT) {
            // gjc가 세션을 다른 데 다시 붙였다(세션 호스트가 다시 떴거나 터미널이 가져갔다). 이 ACP 프로세스의 attachment는
            // session/load 전까지 죽은 것이다. 폰이 다시 열게 한다.
            sess.borrow_mut().loaded = false;
            return Err(RpcError::with_data(-32002, NOT_OPEN, json!({"code": "session_reload_required"})));
        }
        let code = error.and_then(|e| e.get("code")).filter(|c| !c.is_null());
        if code.and_then(Value::as_str) == Some("unknown_operation") {
            // 연산이 브리지 허용 목록에는 있지만 이 세션을 호스트하는 gjc에는 없다: 그 빌드에 없던 기능이거나, 기능이 들어가기
            // 전에 시작된 세션 호스트다. 재시작은 뒤의 경우에만 도움이 되므로 문구는 그것을 약속하지 않는다.
            return Err(RpcError::with_data(
                -32020,
                format!("이 세션의 gjc가 {op}을(를) 지원하지 않습니다. 공식 gjc 릴리스에 없는 기능이거나, 그 기능이 들어가기 전에 시작된 세션입니다."),
                json!({"code": "host_outdated"}),
            ));
        }
        Err(RpcError::with_data(-32020, message, json!({"code": code.cloned().unwrap_or_else(|| json!("internal"))})))
    }

    /// 폰이 승인 카드에 답했다. `hub.ts:1784-1792`.
    pub fn respond_permission(&self, request_id: &str, option_id: Option<&Value>) -> RpcResult {
        let chosen = option_id.filter(|v| js_truthy(v));
        {
            let state = self.inner.state.borrow();
            let Some(pending) = state.permissions.get(request_id) else { return Ok(json!({"ok": false})) };
            if let Some(chosen) = chosen
                && !pending.options.iter().any(|option| option.get("optionId") == Some(chosen)) {
                    return Err(RpcError::new(-32602, format!("Unknown permission option {}", js_string(chosen))));
                }
        }
        let outcome = match chosen {
            Some(chosen) => PermissionOutcome::Selected(js_string(chosen)),
            None => PermissionOutcome::Cancelled,
        };
        if let Some(answering) = self.resolve_permission(request_id, outcome) {
            spawn_local(answering);
        }
        Ok(json!({"ok": true}))
    }

    /// 기다리는 승인 전부(`{requestId, sessionId, toolCall, options}` 배열의 JSON 글). `hub.ts:1794-1796`.
    pub fn pending_permissions(&self) -> String {
        let state = self.inner.state.borrow();
        let items: Vec<&str> = state.permissions.values().map(|pending| &*pending.public).collect();
        format!("[{}]", items.join(","))
    }
}

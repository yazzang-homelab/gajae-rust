//! 호스트 실행 코어: SDK endpoint 열기·State 생성·프레임 처리·쉴 때의 일·실행 전후의 장부·닫기.
//!
//! `run_host_mode`(`--mode host`)의 루프에서 뽑아 냈다. 다음 조각에서 대화형 TUI 루프도 같은 코어를 부른다
//! (설계 `appclone/tui-host-design.md` 4.1·S1). 원본 `sdk/bus`는 세션과 TUI를 관찰하는 독립 확장이다(`bus/index.ts:1-20,5136`).
//! 동작은 추출 전과 같다: 실행기에 미룬 일(`runtime_ops`·queue·`flow.retry`·jobs·exports)은 `idle_work`가 같은 차례로 적용하고,
//! 실행 전후는 `begin_run`·`end_run`이 맡는다. 실행 future 자체와 취소 표지, 종료 신호는 호출하는 루프가 쥔다.

use super::*;
use super::hostindex::{HostIndex, Publish};
use crate::runtime::Done;
use futures::future::LocalBoxFuture;
use tokio::task::JoinHandle;

/// 실행기가 어떤 일로 도는가. `idle_work`가 정하고 `begin_run`이 장부에 적는다.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Run {
    /// `retry.last`로 실패한 응답을 빼고 다시 돈다.
    Retry,
    /// 계획 모드 빈 실행.
    Enforce,
    /// 목표 이어가기.
    Goal,
    /// `turn.prompt`(휘발 컨텍스트를 싣는다).
    Prompt,
    /// 줄에 서 있던 steer·follow-up이 연 실행, 알림 글로 모델을 다시 부르는 실행.
    Queued,
}

/// 다음에 돌 실행. `idle_work`가 만들고 `begin_run`이 받는다.
pub(crate) struct Dispatch {
    pending: Pending,
    kind: Run,
    /// 기록 없는 실행이 `agent_start`·`agent_end` 프레임을 내지 않는다.
    quiet: bool,
}

/// `idle_work`의 결과.
pub(crate) enum Idle {
    /// 쉴 때의 일이 다시 돌아야 한다(압축·맥락 지우기를 했다).
    Again,
    /// 다음 실행을 연다.
    Run(Box<Dispatch>),
    /// 할 일이 없다. 호출한 쪽이 `inbox.service()`와 종료 신호를 기다린다.
    Wait,
}

/// 도는 실행과 함께 기다리는 바깥 입력: 연결이 보낸 프레임, 뒤로 넘긴 명령의 깨움, 로컬 provider 탐색.
/// 실행 future가 `&mut Runtime`과 `&mut HostPort`를 쥐고 있어도 따로 빌릴 수 있게 코어와 갈라 둔다.
pub(crate) struct HostInbox {
    state: Rc<RefCell<State>>,
    incoming: UnboundedReceiver<Incoming>,
    job_wake: futures::channel::mpsc::UnboundedReceiver<()>,
    discovery: Option<JoinHandle<Vec<gjc_session::ListedModel>>>,
    /// 브로커의 `session.close`를 처음 본 때(`poll`이 응답이 연결로 나갈 틈을 준다).
    close_seen: Option<std::time::Instant>,
}

impl HostInbox {
    /// 아무 연결도 없는 빈 수신함(대화형이 진짜 수신함을 떼어 간 뒤 코어에 남는다). 늘 닫힌 것으로 보인다.
    fn inert(state: Rc<RefCell<State>>) -> Self {
        let (_, incoming) = unbounded_channel();
        let (_, job_wake) = futures::channel::mpsc::unbounded();
        HostInbox { state, incoming, job_wake, discovery: None, close_seen: None }
    }

    /// 기다리지 않고 바깥 입력을 처리한다(대화형 화면 스레드용, 설계 4.2-1·2): 프레임은 `try_recv`로 `limit`개까지만 받는다.
    /// 호스트를 끝내야 하면(연결 채널이 닫혔거나 `session.close`의 틈이 지났으면) 참.
    pub(crate) fn poll(&mut self, limit: usize) -> bool {
        if self.discovery.as_ref().is_some_and(JoinHandle::is_finished)
            && let Some(Ok(found)) = self.discovery.take().and_then(|task| task.now_or_never())
        {
            self.state.borrow_mut().registry.add_discovered(found);
        }
        while self.job_wake.try_recv().is_ok() {
            self.state.borrow_mut().pump_jobs();
        }
        for _ in 0..limit {
            match self.incoming.try_recv() {
                Ok(msg) => self.state.borrow_mut().on_incoming(msg),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => return true,
            }
        }
        if self.close_seen.is_none() && self.state.borrow().meta.close_requested {
            self.close_seen = Some(std::time::Instant::now());
        }
        self.close_seen.is_some_and(|at| at.elapsed() >= std::time::Duration::from_millis(100))
    }

    /// 바깥 입력 하나를 처리한다. 연결 쪽 채널이 닫혔으면 참(호스트는 끝낸다). `select!`에서 취소해도 안전하다.
    pub(crate) async fn service(&mut self) -> bool {
        tokio::select! {
            found = async { self.discovery.as_mut().expect("조건으로 지킨다").await }, if self.discovery.is_some() => {
                self.discovery = None;
                if let Ok(found) = found {
                    self.state.borrow_mut().registry.add_discovered(found);
                }
                false
            }
            _ = self.job_wake.next() => {
                self.state.borrow_mut().pump_jobs();
                false
            }
            msg = self.incoming.recv() => match msg {
                Some(msg) => {
                    self.state.borrow_mut().on_incoming(msg);
                    // 브로커의 `session.close`를 받았다: 응답이 연결로 나갈 틈을 준 뒤 끝낸다.
                    let closing = self.state.borrow().meta.close_requested;
                    if closing {
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    }
                    closing
                }
                None => true,
            },
        }
    }
}

pub(crate) struct HostCore {
    pub(super) state: Rc<RefCell<State>>,
    pub(crate) port: HostPort,
    pub(crate) inbox: HostInbox,
    acceptor: JoinHandle<()>,
    endpoint: PathBuf,
    session_id: String,
    restart_tx: UnboundedSender<Incoming>,
    /// 세션 색인 등록(운영 agent-dir에서는 `None`). `host_index.rs`.
    index: Option<HostIndex>,
    api_key: Option<String>,
    paths: Paths,
    cwd: PathBuf,
    /// 목표 이어가기: 실행이 끝나고 목표가 아직 활성이면 이력에 붙일 알림. 줄에 선 프롬프트가 있으면 그쪽이 먼저고 알림은 버린다.
    continuation: Option<Message>,
    /// 계획 모드 빈 실행으로 넣을 알림과, 앞 실행이 도구를 돌렸는가.
    enforce: Option<(Message, bool)>,
    /// 지금(또는 방금) 돈 실행의 종류.
    run: Run,
    /// 호출한 쪽(대화형)이 목표 효과를 자기 포트로 내보낸다: `idle_work`·`end_run`이 `flush_goal_effects`를 하지 않는다
    /// (호스트 포트의 `emit_unscoped`는 비어 있어, 여기서 비우면 화면이 효과 이벤트를 못 본다).
    pub(crate) external_effects: bool,
    /// 실행을 열 때의 세션 cwd(`move_session`이 옮겼는지 보려고).
    cwd_before: PathBuf,
}

/// 루프백 수락기를 띄운다. 연결마다 `serve_connection`이 돈다.
fn spawn_acceptor(listener: tokio::net::TcpListener, token: String, tx: UnboundedSender<Incoming>) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(serve_connection(stream, token.clone(), tx.clone()));
        }
    })
}

/// 루프백 포트를 열고 새 토큰으로 endpoint 파일을 쓴다. 원본은 무작위 24바이트를 base64url로 적는다(32자).
async fn publish_endpoint(endpoint: &Path, session_id: &str, broker: bool) -> Result<(tokio::net::TcpListener, String, String), String> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.map_err(|e| format!("cannot open the SDK endpoint: {e}"))?;
    let port = listener.local_addr().map_err(|e| format!("cannot open the SDK endpoint: {e}"))?.port();
    let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rand_token_seed());
    write_endpoint(endpoint, session_id, port, &token, broker)?;
    Ok((listener, token, endpoint_url(port, broker)))
}

impl HostCore {
    /// endpoint를 열고 State를 세운다. 세션이 저장돼 있어야 한다. `session_ready`를 게시한 상태로 돌려준다.
    /// 앞서 끝낸 일(목표·계획 모드 되살림, 계획 모델 갈아타기)은 호출한 쪽이 한다.
    pub(crate) async fn open(
        rt: &mut Runtime,
        args: &Args,
        paths: &Paths,
        cwd: &Path,
        registry: gjc_session::ModelRegistry,
        discovery: Option<JoinHandle<Vec<gjc_session::ListedModel>>>,
        // 대화형은 TUI의 입력 줄을 넘긴다(원격 steer·follow-up과 같은 줄을 쓴다). `None`이면 새로 만든다.
        steer: Option<Steer>,
    ) -> Result<HostCore, String> {
        let Some(session) = rt.session.as_ref() else {
            return Err("--mode host needs a persisted session; remove --no-session.".into());
        };
        let session_id = session.session_id().to_string();
        // 원본 `sdk/session.ts`: 이어받은 대화 끝의 결과 없는 tool call에 합성 결과를 붙인다.
        let history = gjc_session::session::reconcile_trailing_tool_calls(session.messages());
        let permissions = Permissions::new(&session_id);
        let title = session.title().map(str::to_string);
        let mut usage = [0.0; 6];
        for entry in session.entries().iter().filter(|e| e.kind == "message") {
            if let Some(add) = entry.field("message").and_then(entry_usage) {
                for (sum, n) in usage.iter_mut().zip(add) {
                    *sum += n;
                }
            }
        }
        let last_assistant = history.iter().rev().find_map(|m| if let Message::Assistant(a) = m { assistant_text_lines(a) } else { None });
        // 허락을 묻는 도구에 검사를 단다(원본 `#wrapToolForAcpPermission`). 기본 모드는 allow라 채널을 켜기 전에는 그대로 돈다.
        rt.map_tools(|t| GuardedTool::wrap(t, &permissions));
        rt.set_broker_form(args.host_broker);

        let endpoint = cwd.join(".gjc").join("state").join("sdk").join(format!("{session_id}.json"));
        let (listener, token, url) = publish_endpoint(&endpoint, &session_id, args.host_broker).await?;
        // 색인 등록은 endpoint 게시 직후에 시작한다. 세대는 색인 쪽 권한이 할당한다(원본 `#allocateGeneration`). 운영 dir에서는 시각을 쓴다.
        let index = HostIndex::start(paths.agent_dir(), &session_id, cwd, &endpoint, rt.master.clone());
        let (generation, reserved) = match &index {
            Some(index) => index.allocate(now_ms()).await,
            None => (now_ms(), false),
        };
        // 원본은 대화형 초기화가 끝나면(`main.ts` `persistCoordinatorRuntimeInputReady`) 조정자가 기다리는 입력 준비 표지를 올린다. 실패하면 실행을 끝낸다.
        crate::sidecar::persist_input_ready().map_err(|e| format!("Failed to persist coordinator runtime input readiness: {e}"))?;

        let (host_tx, incoming): (UnboundedSender<Incoming>, UnboundedReceiver<Incoming>) = unbounded_channel();
        let restart_tx = host_tx.clone();
        let acceptor = spawn_acceptor(listener, token.clone(), host_tx);

        // 도는 실행에 넣은 프롬프트를 에이전트 루프가 steering으로 꺼내 간다.
        let steer: Steer = steer.unwrap_or_default();
        let jobs = rt.cfg.scope.as_ref().map(|scope| scope.jobs().clone()).unwrap_or_default();
        lock(&steer).jobs = Some(jobs.clone());
        let job_wake = jobs.watch();
        let drain = steer.clone();
        rt.set_steering(Arc::new(move || lock(&drain).take_steering()));
        let drain = steer.clone();
        // 기록 없는 follow-up(한 번도 돌지 않은 세션의 steer)은 steer처럼 `turn_start`보다 먼저 나간다.
        let after_turn_start = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let flag = after_turn_start.clone();
        rt.cfg.follow_up = Some(Arc::new(move || {
            let (taken, owned) = lock(&drain).take_follow_owned();
            flag.store(owned, std::sync::atomic::Ordering::SeqCst);
            taken
        }));
        rt.cfg.follow_up_after_turn_start = Some(after_turn_start);

        // 모델·도구·기록 조회가 쓰는 상태. 세션 엔트리는 거울로 받아 읽는다(세션 파일을 쓰는 곳은 실행기 하나다).
        let mut meta = Meta { toolset: Some(rt.toolset.clone()), todo: Some(rt.todo.clone()), token: token.clone(), artifacts_dir: rt.cfg.artifacts_dir.clone(), ..Meta::default() };
        meta.broker = args.host_broker;
        // 조회 판 스냅샷은 상태 루트 아래에 쌓는다(원본 `new RevisionStore(sessionId, Date.now, {storageDir: stateRoot})`).
        if let Some(state_root) = endpoint.parent().and_then(Path::parent) {
            meta.snaps.configure(state_root, &session_id);
        }
        meta.close_capability = super::host_lifecycle::close_capability(args.host_broker);
        meta.revise_capability = super::host_lifecycle::revise_capability(args.host_broker);
        meta.abort_capability = std::env::var("GJC_LIFECYCLE_REQUEST_ID").ok().filter(|v| !v.is_empty()).or_else(|| index.as_ref().and_then(|i| i.abort_capability()));
        let secure_local_authority = gjc_sdk::secure_local::try_get_secure_local_authority(paths.agent_dir());
        let mut controls_state = super::controls::ControlsState::default();
        super::controls::register_serving_endpoint(&session_id, controls_state.attached_counter.clone());
        controls_state.created_at = rt
            .session
            .as_ref()
            .and_then(|s| s.entries().first())
            .and_then(|e| e.field("timestamp"))
            .and_then(Value::as_str)
            .map(str::to_string);
        meta.bash.tx = Some(restart_tx.clone());
        meta.paths = Some(paths.clone());
        // 세션이 쥔 스킬(원본 `session.skills`): 시작 때 찾고, `runtime.reload`가 다시 찾는다.
        meta.skills = discover_skills(paths, cwd);
        meta.model = Some((rt.cfg.model.provider.clone(), rt.cfg.model.id.clone()));
        meta.thinking = rt.cfg.options.reasoning.map(|e| e.as_str().to_string()).and_then(|level| meta::resolve_thinking(Some(&rt.cfg.model), &level));
        if let Some(session) = rt.session.as_mut() {
            session.set_mirror(meta.entries.clone());
        }
        let state = Rc::new(RefCell::new(State {
            session_id: session_id.clone(),
            ring: Ring { generation, seq: 0, frames: VecDeque::new() },
            conns: HashMap::new(),
            revision: history.len() as u64,
            records: Vec::new(),
            queue: VecDeque::new(),
            active: None,
            hold_end: true,
            held_end: None,
            hold_through: false,
            trailing_end: None,
            skill_steered: false,
            late_ends: Vec::new(),
            steer: steer.clone(),
            last_assistant,
            revisions: HashMap::new(),
            registry,
            title,
            cwd: cwd.display().to_string(),
            session_cwd: cwd.display().to_string(),
            usage,
            runtime_ops: Vec::new(),
            renames: Some(rt.renames.clone()),
            steer_results: HashMap::new(),
            images: ImageStore::default(),
            reverse: Arc::default(),
            permissions,
            asks: rt.asks.clone(),
            goal: rt.goal.clone(),
            plan: rt.plan.clone(),
            exports: Vec::new(),
            flow: Flow::new(rt.cfg.finish_tools.clone()),
            master_verify: rt.master.as_deref().map(crate::master::MasterVerify::new),
            meta,
            controls: controls_state,
            secure_local_authority,
            secure_local_grants: gjc_sdk::secure_local::SecureLocalGrantReplayFence::new(),
        }));
        state.borrow_mut().flow.hub = jobs;
        flow::refresh_context(rt, &mut state.borrow_mut());
        state.borrow_mut().publish(object(json!({"name": "session_ready", "sessionId": session_id, "generation": generation})));
        if let Some(index) = &index {
            index.publish(Publish { generation, url, token: token.clone(), reserved });
        }

        Ok(HostCore {
            port: HostPort { state: state.clone(), sink: JsonSink::enabled() },
            inbox: HostInbox { state: state.clone(), incoming, job_wake, discovery, close_seen: None },
            state,
            acceptor,
            endpoint,
            session_id,
            restart_tx,
            index,
            api_key: args.api_key.clone(),
            paths: paths.clone(),
            cwd: cwd.to_path_buf(),
            continuation: None,
            enforce: None,
            run: Run::Prompt,
            external_effects: false,
            cwd_before: PathBuf::new(),
        })
    }

    /// 쉴 때의 일을 하고 다음에 할 일을 고른다. 차례: reload → rename → ops → jobs → exports → queued → waking → retry → enforce → continuation.
    pub(crate) async fn idle_work(&mut self, rt: &mut Runtime) -> Result<Idle, String> {
        let state = &self.state;
        // `runtime.reload`: 호스트 런타임을 다시 세운다(새 endpoint·토큰, 끊긴 연결, 새 세대; 스킬도 다시 찾는다).
        if state.borrow().meta.reload {
            self.acceptor.abort();
            let broker = state.borrow().meta.broker;
            let (listener, token, url) = publish_endpoint(&self.endpoint, &self.session_id, broker).await?;
            self.acceptor = spawn_acceptor(listener, token.clone(), self.restart_tx.clone());
            let skills = discover_skills(&self.paths, &self.cwd);
            // 새 세대는 이전 세대보다 커야 한다(원본 `Math.max(Date.now(), events.generation + 1)`).
            let floor = now_ms().max(state.borrow().ring.generation + 1);
            let (generation, reserved) = match &self.index {
                Some(index) => {
                    // 색인 잠금을 기다리는 동안에도 연결 입력을 계속 처리한다(호스트 응답이 잠금에 묶이지 않게).
                    let allocation = index.allocate(floor);
                    tokio::pin!(allocation);
                    let mut inbox_closed = false;
                    loop {
                        tokio::select! {
                            done = &mut allocation => break done,
                            closed = self.inbox.service(), if !inbox_closed => inbox_closed = closed,
                        }
                    }
                }
                None => (floor, false),
            };
            let mut st = state.borrow_mut();
            st.meta.skills = skills;
            st.restart(token.clone(), generation);
            if let Some(index) = &self.index {
                index.publish(Publish { generation, url, token, reserved });
            }
        }
        rt.apply_pending_renames();
        let ops = std::mem::take(&mut state.borrow_mut().runtime_ops);
        let plan_switch = ops.iter().any(|op| matches!(op, RuntimeOp::PlanModelEnter | RuntimeOp::PlanModelExit));
        apply_runtime_ops(rt, ops, self.api_key.as_deref(), &state.borrow().registry, &self.paths);
        if plan_switch {
            // 계획 모델로 갈아타거나 되돌렸으니 조회가 보는 지금 모델도 맞춘다.
            state.borrow_mut().meta.model = Some((rt.cfg.model.provider.clone(), rt.cfg.model.id.clone()));
        }
        flow::refresh_btw(rt, &mut state.borrow_mut());
        state.borrow_mut().pump_jobs();
        // 압축·맥락 지우기는 실행기가 쉴 때 한다(줄에 선 프롬프트보다 먼저).
        if flow::run_jobs(rt, state).await {
            return Ok(Idle::Again);
        }
        let exports = std::mem::take(&mut state.borrow_mut().exports);
        if !exports.is_empty() {
            export_html(rt, &exports, &mut state.borrow_mut());
        }
        // 쉴 때 일어난 목표 전이(`mode.goal.operate`)가 쌓은 엔트리를 적는다.
        if !self.external_effects {
            rt.flush_goal_effects(&mut self.port);
        }
        rt.flush_plan_effects();
        // 계획 모드 빈 실행은 앞 프롬프트의 일부라 줄에 선 프롬프트보다 먼저 간다(원본: `prompt()` 안에서 이어서 돈다).
        let enforcing = self.enforce.take();
        let queued = if enforcing.is_some() { None } else { state.borrow_mut().queue.pop_front() };
        // `retry.last`을 받아들인 뒤 다른 일이 먼저 들어왔으면 그 일이 우선이고 다시 돌기는 접는다.
        let retrying = std::mem::take(&mut state.borrow_mut().flow.retry) && queued.is_none() && enforcing.is_none() && self.continuation.is_none();
        let goal_run = queued.is_none() && enforcing.is_none() && self.continuation.is_some();
        // 뒤로 넘긴 명령이 끝났으면 알림 글로 모델을 다시 부른다. 줄에 선 프롬프트·이어가기·다시 돌기가 먼저 가고, 도는 실행이 있으면 쉴 때까지 쌓아 둔다.
        let waking = queued.is_none() && enforcing.is_none() && self.continuation.is_none() && !retrying && state.borrow().flow.hub.has_pending();
        let (enforce_run, enforce_quiet) = (enforcing.is_some(), enforcing.as_ref().is_some_and(|(_, quiet)| *quiet));
        let next = match queued {
            Some(pending) => {
                self.continuation = None;
                Some(pending)
            }
            // 실패한 응답을 빼고 다시 도는 실행도 기록 없이 연다(원본 `#scheduleAgentContinue`).
            None if waking => {
                let pending_notice = state.borrow().flow.hub.take_next().expect("has_pending이 참이면 몫이 있다");
                // 확장 `sendMessage`의 쉴 때 턴은 새 프롬프트로 연다(휘발 컨텍스트·`before_agent_start`).
                let volatile = matches!(&pending_notice, gjc_core::jobs::Pending::Notice(n) if n.opens_prompt);
                let message = flow::pending_message(pending_notice, rt.cfg.artifacts_dir.as_deref());
                Some(Pending { conn: String::new(), request_id: String::new(), message, record: None, responded: true, volatile })
            }
            None if retrying => Some(Pending { conn: String::new(), request_id: String::new(), message: user_message(String::new(), Vec::new()), record: None, responded: true, volatile: false }),
            None if enforcing.is_some() => enforcing.map(|(message, _)| Pending { conn: String::new(), request_id: String::new(), message, record: None, responded: true, volatile: false }),
            // 기록 없는 실행으로 연다(실측: 이어가기의 `agent_start`·`agent_end`에는 상관 id가 없다).
            None => self.continuation.take().map(|message| Pending { conn: String::new(), request_id: String::new(), message, record: None, responded: true, volatile: false }),
        };
        // 이어가기가 아닌 다음 일이 먼저 가면 쥐고 있던 앞 실행의 끝을 먼저 낸다.
        if !goal_run {
            state.borrow_mut().flush_held_end();
        }
        let Some(pending) = next else {
            return Ok(Idle::Wait);
        };
        let kind = if retrying {
            Run::Retry
        } else if enforce_run {
            Run::Enforce
        } else if goal_run {
            Run::Goal
        } else if pending.volatile {
            Run::Prompt
        } else {
            Run::Queued
        };
        Ok(Idle::Run(Box::new(Dispatch { pending, kind, quiet: enforce_quiet || waking })))
    }

    /// 실행을 장부에 올린다: `Active`를 세우고 실행 토큰을 건다. 돌려주는 종류와 메시지로 `start`가 실행 future를 만든다.
    /// `cancel`은 호출한 쪽이 만든다(Esc와 원격 abort가 같은 취소를 쓴다).
    pub(crate) fn begin_run(&mut self, rt: &Runtime, dispatch: Dispatch, cancel: &Cancel) -> (Run, Message) {
        let Dispatch { pending, kind, quiet } = dispatch;
        let state = &self.state;
        state.borrow_mut().active = Some(Active {
            record: pending.record,
            conn: pending.conn,
            request_id: pending.request_id,
            responded: pending.responded,
            started: false,
            held: Vec::new(),
            cancel: cancel.clone(),
            client_cancel: false,
            preflight_cancelled: false,
            abort_waiters: Vec::new(),
            has_activity: false,
            attached: Vec::new(),
            waiting: Vec::new(),
            follow_waiting: Vec::new(),
            retired: Vec::new(),
            answer: None,
            quiet,
            retry_gate: rt.retry_gate.clone(),
        });
        flow::seed_waiting(&mut state.borrow_mut());
        if let Some(index) = &self.index {
            index.activity(true);
        }
        // 기록 없는 실행(쉴 때의 `turn.steer`)은 턴보다 먼저 시작을 알린다(실측: `agent_start` → `turn_start`).
        if pending.record.is_none() {
            state.borrow_mut().start_agent();
        }
        self.cwd_before = rt.cwd().to_path_buf();
        self.run = kind;
        // 원본 `sdkRunToken`: 사이드카의 종결 뒤 기록이 `commandId:turnId`를 `correlation_id`로 단다.
        rt.set_run_token(pending.record.and_then(|i| state.borrow().records.get(i).map(|r| format!("{}:{}", r.command_id, r.turn_id))));
        // 워크플로 게이트가 싣는 `runtime_turn_id`(원본 `setRuntimeTurnProvider`): 도는 턴의 `turnId`.
        if let Some(gates) = rt.asks.gates() {
            gates.set_turn(pending.record.and_then(|i| state.borrow().records.get(i).map(|r| r.turn_id.clone())));
        }
        (kind, pending.message)
    }

    /// 수신함을 떼어 간다(대화형: 화면 구동기가 매 틱 `poll`로 비운다). 코어에는 빈 수신함이 남는다.
    pub(crate) fn take_inbox(&mut self) -> HostInbox {
        std::mem::replace(&mut self.inbox, HostInbox::inert(self.state.clone()))
    }

    /// 실행기 포트를 실행 동안 떼어 낸다(대화형은 화면 포트와 묶어 `&mut dyn Port`로 넘긴다). 코어에는 새 싱크의 포트가 남는다.
    pub(crate) fn take_port(&mut self) -> HostPort {
        std::mem::replace(&mut self.port, HostPort { state: self.state.clone(), sink: JsonSink::enabled() })
    }

    /// 실행이 끝나면 떼어 낸 포트를 되돌린다(싱크의 scope가 실행을 넘어 이어진다).
    pub(crate) fn put_port(&mut self, port: HostPort) {
        self.port = port;
    }

    /// 대화형 로컬 입력이 여는 실행: 기록 없는 실행이다(어느 SDK 연결의 것도 아님, 원본 1.2). `quiet`는 계획 모드 빈 실행용.
    pub(crate) fn local_dispatch(kind: Run, message: Message, quiet: bool) -> Dispatch {
        Dispatch { pending: Pending { conn: String::new(), request_id: String::new(), message, record: None, responded: true, volatile: kind == Run::Prompt }, kind, quiet }
    }

    /// 원격에서 온 실행이 화면에 올릴 사용자 글(원본 `applyInjectedUserSubmission`): 프롬프트·줄에 섰던 입력이 연 실행만이다.
    pub(crate) fn injected_text(dispatch: &Dispatch) -> Option<String> {
        if !matches!(dispatch.kind, Run::Prompt | Run::Queued) {
            return None;
        }
        let Message::User(user) = &dispatch.pending.message else { return None };
        if user.custom.is_some() {
            return None;
        }
        Some(match &user.content {
            UserContent::Text(text) => text.clone(),
            UserContent::Blocks(blocks) => blocks.iter().filter_map(|b| if let UserContentBlock::Text(t) = b { Some(t.text.as_str()) } else { None }).collect::<Vec<_>>().join("\n"),
        })
    }

    pub(crate) fn kind(dispatch: &Dispatch) -> Run {
        dispatch.kind
    }

    pub(crate) fn dispatch_message(dispatch: &Dispatch) -> &Message {
        &dispatch.pending.message
    }

    /// `end_run`이 정한 목표 이어가기를 꺼낸다(대화형 `run_session`이 다음 실행으로 잇는다).
    pub(crate) fn take_continuation(&mut self) -> Option<Message> {
        self.continuation.take()
    }

    /// `end_run`이 정한 계획 모드 빈 실행을 꺼낸다.
    pub(crate) fn take_enforce(&mut self) -> Option<(Message, bool)> {
        self.enforce.take()
    }

    /// 대화형 명령(`/model`·`/effort`·`/move`·`/clear`…)이 실행기를 바꾼 뒤 호스트가 아는 값을 맞춘다: 지금 모델·생각 수준·세션 cwd·맥락 조회.
    pub(crate) fn sync_from_runtime(&mut self, rt: &Runtime) {
        let mut st = self.state.borrow_mut();
        st.meta.model = Some((rt.cfg.model.provider.clone(), rt.cfg.model.id.clone()));
        st.meta.thinking = rt.cfg.options.reasoning.map(|e| e.as_str().to_string()).and_then(|level| meta::resolve_thinking(Some(&rt.cfg.model), &level));
        if rt.cwd().display().to_string() != st.session_cwd {
            st.session_cwd = rt.cwd().display().to_string();
        }
        flow::refresh_context(rt, &mut st);
    }

    /// 쉴 때 적용을 기다리는 원격 제어(`runtime_ops`)가 있는가.
    pub(crate) fn has_runtime_ops(&self) -> bool {
        !self.state.borrow().runtime_ops.is_empty()
    }

    /// 종류에 맞는 실행 future를 만든다. 코어와 따로 빌리도록 연관 함수다(`port`는 `core.port`).
    pub(crate) fn start<'a>(kind: Run, message: Message, rt: &'a mut Runtime, cancel: &'a Cancel, port: &'a mut dyn Port) -> LocalBoxFuture<'a, Option<Done>> {
        match kind {
            Run::Retry => rt.retry_last(cancel, port).boxed_local(),
            Run::Enforce => rt.enforce_plan(message, cancel, port).boxed_local(),
            Run::Goal => rt.continue_goal(message, cancel, port).boxed_local(),
            Run::Prompt => rt.prompt(message, cancel, port).boxed_local(),
            Run::Queued => rt.prompt_queued(message, cancel, port).boxed_local(),
        }
    }

    /// 실행이 끝난 뒤의 장부. `stopping`이면 목표 이어가기와 계획 모드 빈 실행을 잇지 않는다.
    pub(crate) fn end_run(&mut self, rt: &mut Runtime, cancel: &Cancel, stopping: bool) {
        let state = &self.state;
        // 실행이 `agent_end` 없이 끝났으면(프롬프트 앞에서 멈춤) 여기서 마무리한다.
        let unfinished = state.borrow().active.is_some();
        if unfinished {
            let mut st = state.borrow_mut();
            st.start_agent();
            st.finish(None);
        }
        flow::refresh_context(rt, &mut state.borrow_mut());
        // `move_session`이 세션을 옮겼으면 호스트가 아는 세션 cwd도 따라간다(원본 `sessionManager.getCwd()`).
        if rt.cwd() != self.cwd_before {
            state.borrow_mut().session_cwd = rt.cwd().display().to_string();
        }
        // 실행 뒤의 목표 처리: 완료한 목표를 정리하거나 활성 목표를 이어간다(취소·종료 중이면 이어가지 않는다).
        let cancelled = cancel.is_cancelled();
        self.continuation = rt.goal_after_run(cancelled, true).filter(|_| !stopping);
        let stops = rt.take_stop_reminders();
        state.borrow_mut().revision += stops;
        let steered = std::mem::take(&mut state.borrow_mut().skill_steered);
        if stops > 0 && self.continuation.is_some() && steered {
            state.borrow_mut().hold_through = true;
        }
        // 계획 모드: 프롬프트가 `ask`·`resolve` 없이 끝났으면 빈 실행을 한 번 더 돈다(빈 실행 자신 뒤에는 돌지 않는다).
        if self.run != Run::Enforce && self.run != Run::Goal && !stopping {
            self.enforce = rt.plan_after_run(cancelled);
        }
        // 이어가기가 붙지 않으면 쥐고 있던 끝을 바로 낸다. 붙으면 이어가기의 첫 `turn_start` 뒤에 나간다.
        if self.continuation.is_none() {
            state.borrow_mut().flush_held_end();
            state.borrow_mut().drain_deferred();
        }
        if !self.external_effects {
            rt.flush_goal_effects(&mut self.port);
        }
        // 이어가기가 붙으면 곧 다시 시작하므로 그때 active로 돌아간다(같은 값이면 색인에 쓰지 않는다).
        if let Some(index) = &self.index {
            index.activity(false);
        }
    }

    /// 닫는다: 수락기를 끊고, 색인 등록을 해제하고, 세션을 비우고 endpoint 파일을 지운다. `session_closed`는 내지 않는다(실측: 핸드셰이크 없음).
    pub(crate) async fn close(mut self, rt: &mut Runtime) {
        self.acceptor.abort();
        super::controls::unregister_serving_endpoint(&self.session_id, &self.state.borrow().controls.attached_counter);
        if let Some(index) = self.index.take() {
            index.close().await;
        }
        rt.flush();
        // 원본 `revisions.close()`: 세션의 스냅샷 디렉터리를 지운다.
        self.state.borrow_mut().meta.snaps.close();
        if let Err(e) = std::fs::remove_file(&self.endpoint)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("Warning: SDK endpoint file removal failed: {e}");
        }
    }
}

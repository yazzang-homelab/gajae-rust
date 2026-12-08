//! 호스트의 세션 색인 등록(S2). 원본 `sdk/host/session-runtime.ts`의 `registerBroker`(8170-8280)·복구 타이머(8296-8420)와
//! `sdk/host/host.ts`의 `#allocateGeneration`·`#publishRegistration`·`reportActivity`·`#stopStartedHost`(400-640)와
//! `main.ts`의 `registerDirectSession`(직접 CLI 세션의 `endpointGeneration: 0` 등록·해제)을 옮겼다.
//!
//! 흐름: 호스트가 endpoint를 게시한 직후 `publish`로 알리면, 이 모듈의 백그라운드 작업이 endpoint 파일을 descriptor로 읽어
//! (`endpoint-authority.ts` 68-118: 열린 그 객체의 dev:ino·mtime을 싣는다) `host_registered`를 색인에 덧붙인다. 등록 뒤에는 활동 전환(실행 시작·끝)마다
//! `host_heartbeat`를 쓰고, 60초마다 신선도를 갱신하며, 종료할 때 `host_unregistered`(조건부 해제)를 쓴다.
//! 직접 시작한 저장 세션(수명 주기 요청 id가 없는)은 게시와 무관하게 `endpointGeneration: 0`의 `host_registered`를 먼저 쓰고
//! 닫을 때 같은 세대로 `host_unregistered`를 쓴다. 마스터 문맥이 있으면 두 등록 모두 `masterRole` 증명을 싣는다
//! (원본 `masterDirectAttestation`·`masterAttestationForEffectiveHost`).
//! 색인 잠금 대기와 파일 입출력은 모두 `spawn_blocking`에서 하므로 호스트 루프와 응답은 잠금 때문에 멈추지 않는다
//! (호스트 쪽 호출은 채널 송신뿐이다. 세대 할당만 시작·재시작 때 기다리되, 재시작에서는 기다리는 동안 입력을 계속 처리한다).
//!
//! 운영 보호: 운영 agent-dir(`<passwd 홈>/.gjc/agent`)에서는 기본으로 색인에도 세대 파일에도 쓰지 않는다(계획 4.6절).
//! 켜는 조건은 [`enabled`]: 환경 `GJC_SDK_INDEX_REGISTER=1`(운영 dir에서도 명시적으로 켬), `=0`(격리 dir에서도 끔), 없으면 운영 dir이 아닐 때만 켠다.

use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gjc_sdk_state::generation::allocate_session_event_generation;
use gjc_sdk_state::index::{DIRECT_SESSION_REGISTRATION_ATTEMPTS, Event, SESSION_HEARTBEAT_INTERVAL_MS, SessionIndex, is_transient_session_index_lock_error};
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// 원본 `MAX_ENDPOINT_BYTES`.
const MAX_ENDPOINT_BYTES: u64 = 4096;
/// 원본 `SESSION_BROKER_RECOVERY_INTERVAL_MS`: 복구·갱신 점검 주기.
const RECOVERY_INTERVAL: Duration = Duration::from_secs(30);
/// 하트비트 갱신 주기(원본 `SESSION_HEARTBEAT_INTERVAL_MS`).
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(SESSION_HEARTBEAT_INTERVAL_MS as u64);
/// 닫을 때 해제를 기다리는 한도. 넘기면 행을 남긴다(호스트 pid가 죽으면 live가 아니라 fail-closed, 원본 `allowLockContention`).
const CLOSE_BUDGET: Duration = Duration::from_secs(10);
/// 테스트용 호스트 등록 대기 환경 변수(원본 `GJC_SDK_TEST_HOST_REGISTRATION_HOLD_DIR`, single-owner H3).
const HOST_REGISTRATION_HOLD_DIR_ENV: &str = "GJC_SDK_TEST_HOST_REGISTRATION_HOLD_DIR";
const HOST_REGISTRATION_HOLD_MAX: Duration = Duration::from_secs(60);

/// `<dir>/<sessionId>.hold` 파일이 존재하는 동안(최대 60초) 브로커 등록을 잠시 보류한다(원본 `registration-test-hold.ts`).
async fn await_registration_test_hold(session_id: &str) {
    let Ok(dir) = std::env::var(HOST_REGISTRATION_HOLD_DIR_ENV) else { return };
    if dir.is_empty() {
        return;
    }
    let hold_path = PathBuf::from(dir).join(format!("{session_id}.hold"));
    let deadline = Instant::now() + HOST_REGISTRATION_HOLD_MAX;
    while Instant::now() < deadline && hold_path.exists() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// 이 agent-dir에 호스트가 색인·세대 파일을 쓸 수 있는가.
pub(super) fn enabled(agent_dir: &Path) -> bool {
    match std::env::var("GJC_SDK_INDEX_REGISTER").as_deref() {
        Ok("1") => true,
        Ok("0") => false,
        _ => gjc_broker::guard_operational_dir(agent_dir).is_ok(),
    }
}

/// 원본 `RecoveryBackoffTracker`(`recovery-backoff.ts`): 첫 실패 뒤 60초, 실패마다 두 배, 상한 30분. 실패만으로 영영 멈추지 않는다.
struct Backoff {
    failed_at: Option<Instant>,
    delay: Duration,
}

impl Backoff {
    const INITIAL: Duration = Duration::from_secs(60);
    const MAX: Duration = Duration::from_secs(30 * 60);

    fn new() -> Self {
        Self { failed_at: None, delay: Self::INITIAL }
    }

    fn can_attempt(&self, now: Instant) -> bool {
        self.failed_at.is_none_or(|at| now >= at + self.delay)
    }

    fn failure(&mut self, now: Instant) {
        if self.failed_at.is_some() {
            self.delay = (self.delay * 2).min(Self::MAX);
        }
        self.failed_at = Some(now);
    }

    fn success(&mut self) {
        *self = Self::new();
    }
}

/// 호스트가 게시한 endpoint 한 세대. 등록은 이 세대를 색인에 올린다.
#[derive(Clone)]
pub(super) struct Publish {
    pub(super) generation: u64,
    pub(super) url: String,
    pub(super) token: String,
    /// 세대 파일이 이 세대를 이미 예약했는가(할당이 실패해 시각으로 때웠으면 거짓 — 등록 전에 정확히 이 값으로 예약한다).
    pub(super) reserved: bool,
}

enum Cmd {
    Publish(Publish),
    /// 활동 표지가 바뀌었다(최신 값은 공유 원자 변수에서 읽는다).
    Activity,
    Close(oneshot::Sender<()>),
}

/// 작업과 막는 호출이 함께 쓰는 고정 문맥. 색인은 첫 쓰기 때 `spawn_blocking`에서 연다(호스트 id 파일을 읽으므로).
struct Ctx {
    agent_dir: PathBuf,
    session_id: String,
    cwd: PathBuf,
    /// endpoint 파일이 있는 상태 루트(`<cwd>/.gjc/state`).
    state_root: PathBuf,
    pid: u32,
    /// 호스트가 만든 abort 표지. 브로커가 운영자 중단을 이 호스트로 보낼 수 있게 등록 행에 싣는다(원본 `runtime-abort-capability.ts`).
    abort_capability: Option<String>,
    lifecycle_request_id: Option<String>,
    /// 임시 세션이면 등록 행에 `ephemeral: true`를 싣는다(원본 `...(options.ephemeral ? { ephemeral: true } : {})`).
    ephemeral: bool,
    /// 직접 시작 세션이면 `endpointGeneration: 0`의 `host_registered`/`host_unregistered`도 쓴다(원본 `registerDirectSession`).
    /// 수명 주기로 띄운 호스트(`lifecycleRequestId`)는 쓰지 않는다.
    direct: bool,
    /// 마스터 문맥(`--master`). 있으면 두 등록에 `masterRole`을 싣고, 소유 세션 등록의 세대를 문맥에 되돌린다.
    master: Option<Arc<crate::master::Master>>,
    index: Mutex<Option<SessionIndex>>,
}

impl Ctx {
    fn with_index<T>(&self, operation: impl FnOnce(&mut SessionIndex) -> Result<T, String>) -> Result<T, String> {
        let mut guard = self.index.lock().unwrap_or_else(|poison| poison.into_inner());
        if guard.is_none() {
            *guard = Some(SessionIndex::new(&self.agent_dir)?);
        }
        operation(guard.as_mut().expect("방금 채웠다"))
    }
}

pub(super) struct HostIndex {
    ctx: Arc<Ctx>,
    tx: UnboundedSender<Cmd>,
    task: JoinHandle<()>,
    active: Arc<AtomicBool>,
}

impl HostIndex {
    /// 등록 작업을 띄운다. 이 agent-dir에 쓸 수 없으면 `None`(호스트는 색인 없이 돈다).
    pub(super) fn start(agent_dir: &Path, session_id: &str, cwd: &Path, endpoint: &Path, master: Option<Arc<crate::master::Master>>) -> Option<HostIndex> {
        if !enabled(agent_dir) {
            return None;
        }
        // 원본 `publishableRuntimeAbortCapability`: 브로커가 띄운 호스트(lifecycle 요청 id가 있음)는 표지를 만들지 않고 요청 id가 같은 권한을 준다.
        let lifecycle_request_id = std::env::var("GJC_LIFECYCLE_REQUEST_ID").ok().filter(|v| !v.is_empty());
        let abort_capability = lifecycle_request_id.is_none().then(abort_capability);
        let state_root = endpoint.parent().and_then(Path::parent)?.to_path_buf();
        let ctx = Arc::new(Ctx {
            agent_dir: agent_dir.to_path_buf(),
            session_id: session_id.to_string(),
            cwd: cwd.to_path_buf(),
            state_root,
            pid: std::process::id(),
            abort_capability,
            // 원본 `directSessionRegistrationId`: 수명 주기 요청으로 띄운 세션은 직접 등록하지 않는다.
            direct: lifecycle_request_id.is_none(),
            lifecycle_request_id,
            ephemeral: super::host_lifecycle::requested_ephemeral(),
            master,
            index: Mutex::new(None),
        });
        let (tx, rx) = unbounded_channel();
        let active = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(run(ctx.clone(), rx, active.clone()));
        Some(HostIndex { ctx, tx, task, active })
    }

    /// 이 호스트가 색인 행에 싣는 운영자 abort 표지(브로커가 띄운 호스트는 없다).
    pub(super) fn abort_capability(&self) -> Option<String> {
        self.ctx.abort_capability.clone()
    }

    /// 새 endpoint 세대를 할당한다(원본 `#allocateGeneration`). 결과는 `floor` 이상이다. 할당이 안 되면 `floor`를 그대로 쓰되
    /// 예약되지 않은 값으로 표시한다(거짓) — 등록 작업이 색인에 올리기 전에 정확히 이 세대를 예약한다.
    pub(super) async fn allocate(&self, floor: u64) -> (u64, bool) {
        let ctx = self.ctx.clone();
        let outcome = tokio::task::spawn_blocking(move || allocate_session_event_generation(&ctx.agent_dir, &ctx.session_id, floor as f64)).await;
        match outcome {
            Ok(Ok(generation)) if generation >= floor as f64 && generation < 9_007_199_254_740_992.0 => (generation as u64, true),
            Ok(Err(e)) => {
                eprintln!("Warning: SDK event generation authority unavailable; the host stays unpublished until it is reserved: {e}");
                (floor, false)
            }
            _ => {
                eprintln!("Warning: SDK event generation authority returned an invalid generation.");
                (floor, false)
            }
        }
    }

    /// endpoint가 게시됐다. 등록을 맡긴다(기다리지 않는다).
    pub(super) fn publish(&self, publish: Publish) {
        let _ = self.tx.send(Cmd::Publish(publish));
    }

    /// 실행이 시작(`true`)·끝(`false`)났다. 같은 값이면 색인에 쓰지 않는다.
    pub(super) fn activity(&self, active: bool) {
        self.active.store(active, Ordering::SeqCst);
        let _ = self.tx.send(Cmd::Activity);
    }

    /// 해제한다(원본 `#stopStartedHost`의 unregister). 잠금이 한도를 넘게 바쁘면 행을 남기고 돌아온다.
    pub(super) async fn close(self) {
        let (done, wait) = oneshot::channel();
        if self.tx.send(Cmd::Close(done)).is_ok()
            && tokio::time::timeout(CLOSE_BUDGET, wait).await.is_err()
        {
            eprintln!("Warning: SDK broker unregister deferred because the session index is busy");
        }
        self.task.abort();
    }
}

/// 원본 `randomBytes(32).toString("base64url")`.
fn abort_capability() -> String {
    use base64::Engine;
    let mut bytes = [0u8; 32];
    for chunk in bytes.chunks_mut(16) {
        chunk.copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// 작업 본체의 가변 상태.
struct Worker {
    ctx: Arc<Ctx>,
    active: Arc<AtomicBool>,
    pending: Option<Publish>,
    registered: Option<Event>,
    reported: Option<bool>,
    last_heartbeat: Instant,
    backoff: Backoff,
}

async fn run(ctx: Arc<Ctx>, mut rx: tokio::sync::mpsc::UnboundedReceiver<Cmd>, active: Arc<AtomicBool>) {
    // 직접 시작 세션의 `endpointGeneration: 0` 등록을 먼저 쓴다(원본 `registerDirectSession`: 색인 순서상 유효 등록보다 앞선다).
    let first = ctx.clone();
    let _ = tokio::task::spawn_blocking(move || direct_register(&first)).await;
    let mut worker = Worker { ctx, active, pending: None, registered: None, reported: None, last_heartbeat: Instant::now(), backoff: Backoff::new() };
    let mut recovery = tokio::time::interval_at(tokio::time::Instant::now() + RECOVERY_INTERVAL, RECOVERY_INTERVAL);
    recovery.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut beat = tokio::time::interval_at(tokio::time::Instant::now() + HEARTBEAT_INTERVAL, HEARTBEAT_INTERVAL);
    beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            cmd = rx.recv() => match cmd {
                None => break,
                Some(Cmd::Publish(publish)) => {
                    worker.pending = Some(publish);
                    worker.registered = None;
                    worker.reported = None;
                    worker.try_register().await;
                }
                Some(Cmd::Activity) => worker.report_activity().await,
                Some(Cmd::Close(done)) => {
                    worker.unregister().await;
                    let _ = done.send(());
                    break;
                }
            },
            _ = recovery.tick() => worker.on_recovery_tick().await,
            _ = beat.tick() => worker.on_beat().await,
        }
    }
}

impl Worker {
    /// 등록되지 않았으면 등록을 시도하고, 성공하면 현재 활동을 알린다(원본 `registerWithBroker` 뒤의 초기 `reportActivity("idle")`).
    async fn try_register(&mut self) {
        let Some(publish) = self.pending.clone() else { return };
        if self.registered.is_some() {
            return;
        }
        await_registration_test_hold(&self.ctx.session_id).await;
        let ctx = self.ctx.clone();
        match tokio::task::spawn_blocking(move || {
            // 원본 `registerBroker`는 색인 등록 전에 브로커를 보장한다(`ensureBroker`) — 브로커가 안 오르면 유효 등록 행도 나오지 않는다.
            ensure_broker_for_registration(&ctx)?;
            register(&ctx, &publish)
        })
        .await
        {
            Ok(Ok(event)) => {
                self.registered = Some(event);
                self.backoff.success();
                self.last_heartbeat = Instant::now();
                self.report_activity().await;
            }
            Ok(Err(e)) => self.registration_failed(&e),
            Err(e) => self.registration_failed(&e.to_string()),
        }
    }

    fn registration_failed(&mut self, error: &str) {
        self.backoff.failure(Instant::now());
        eprintln!("Warning: SDK broker registration unavailable: {error}");
    }

    /// 활동 표지가 등록 뒤 마지막으로 알린 값과 다르면 하트비트를 쓴다(원본 `reportActivity`).
    async fn report_activity(&mut self) {
        let active = self.active.load(Ordering::SeqCst);
        if self.registered.is_none() || self.reported == Some(active) {
            return;
        }
        if self.write_heartbeat(active).await {
            self.reported = Some(active);
        }
    }

    async fn write_heartbeat(&mut self, active: bool) -> bool {
        let Some(registered) = self.registered.clone() else { return false };
        let ctx = self.ctx.clone();
        let outcome = tokio::task::spawn_blocking(move || heartbeat(&ctx, &registered, active)).await;
        match outcome {
            Ok(Ok(())) => {
                self.last_heartbeat = Instant::now();
                true
            }
            Ok(Err(e)) => {
                eprintln!("Warning: SDK activity checkpoint failed: {e}");
                false
            }
            Err(e) => {
                eprintln!("Warning: SDK activity checkpoint failed: {e}");
                false
            }
        }
    }

    /// 30초마다: 등록 전이면 백오프가 허락할 때 다시 등록한다(원본 복구 타이머).
    async fn on_recovery_tick(&mut self) {
        if self.pending.is_some() && self.registered.is_none() && self.backoff.can_attempt(Instant::now()) {
            self.try_register().await;
        }
    }

    /// 60초마다: 등록돼 있으면 신선도를 갱신한다. 방금 활동 전환이 하트비트를 썼다면(주기의 절반 안) 건너뛴다.
    async fn on_beat(&mut self) {
        if self.registered.is_none() || self.last_heartbeat.elapsed() < HEARTBEAT_INTERVAL / 2 {
            return;
        }
        let active = self.active.load(Ordering::SeqCst);
        if self.write_heartbeat(active).await {
            self.reported = Some(active);
        }
    }

    async fn unregister(&mut self) {
        // 직접 등록의 `host_unregistered`(세대 0)도 유효 등록 해제와 함께 쓴다(원본 `registerDirectSession`의 `unregister`).
        let ctx = self.ctx.clone();
        let _ = tokio::task::spawn_blocking(move || direct_unregister(&ctx)).await;
        let Some(registered) = self.registered.take() else { return };
        let ctx = self.ctx.clone();
        match tokio::task::spawn_blocking(move || ctx.with_index(|index| index.unregister_if_current(&registered, None))).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => eprintln!("Warning: SDK broker unregister failed: {e}"),
            Err(e) => eprintln!("Warning: SDK broker unregister failed: {e}"),
        }
    }
}

/// 원본 `readEndpointFile`의 결과.
struct EndpointRead {
    source: String,
    dev: u64,
    ino: u64,
    mtime_ms: f64,
}

/// 원본 `readEndpointFile`(`endpoint-authority.ts` 68-118): 경로를 연 그 descriptor에서 읽는다. 열린 객체는 작은 일반 파일이고 링크가 하나여야 하며,
/// 읽는 동안 dev·ino·nlink·크기·mtime이 같아야 한다(경로를 바꿔치기해도 읽은 바이트는 바뀌지 않는다). 아니면 `None`.
fn read_endpoint_file(path: &Path) -> Option<EndpointRead> {
    use std::io::Read;
    let mut file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).ok()?;
    let before = file.metadata().ok()?;
    if !before.is_file() || before.nlink() != 1 || before.size() > MAX_ENDPOINT_BYTES {
        return None;
    }
    let mut bytes = Vec::with_capacity(before.size() as usize);
    file.by_ref().take(before.size()).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 != before.size() {
        return None;
    }
    let after = file.metadata().ok()?;
    if before.dev() != after.dev() || before.ino() != after.ino() || before.nlink() != after.nlink() || before.size() != after.size() || (before.mtime(), before.mtime_nsec()) != (after.mtime(), after.mtime_nsec()) {
        return None;
    }
    let mtime_ns = before.mtime() as i128 * 1_000_000_000 + before.mtime_nsec() as i128;
    Some(EndpointRead { source: String::from_utf8(bytes).ok()?, dev: before.dev(), ino: before.ino(), mtime_ms: mtime_ns as f64 / 1_000_000.0 })
}

/// 원본 `resolveSessionLocator`: 정규화한 cwd, 작업 트리 루트(Git 밖이면 null), 상태 루트.
fn locator(ctx: &Ctx) -> Value {
    let cwd = gjc_broker::git::canonical_session_cwd(&ctx.cwd);
    let worktree = gjc_broker::git::session_worktree_root(&cwd);
    json!({"cwd": cwd.to_string_lossy(), "worktreeRoot": worktree.map(|p| p.to_string_lossy().into_owned()), "stateRoot": ctx.state_root.to_string_lossy()})
}

/// 직접 등록 행의 로케이터(원본 `registerDirectSession`의 `resolveSessionLocator(cwd, agentDir)`): 상태 루트는 agent-dir다.
fn direct_locator(ctx: &Ctx) -> Value {
    let cwd = gjc_broker::git::canonical_session_cwd(&ctx.cwd);
    let worktree = gjc_broker::git::session_worktree_root(&cwd);
    json!({"cwd": cwd.to_string_lossy(), "worktreeRoot": worktree.map(|p| p.to_string_lossy().into_owned()), "stateRoot": ctx.agent_dir.to_string_lossy()})
}

/// 원본 `registerDirectSession`의 `register`(막는 호출): `endpointGeneration: 0`의 `host_registered`를 덧붙인다.
/// 마스터 문맥이 있고 incarnation을 알 수 있으면 `masterRole` 증명도 싣는다(원본 1854-1866).
fn direct_register(ctx: &Ctx) {
    if !ctx.direct {
        return;
    }
    let incarnation = gjc_sdk_state::process::process_incarnation(f64::from(ctx.pid));
    let mut event = Event::new();
    event.insert("type".into(), json!("host_registered"));
    event.insert("sessionId".into(), json!(ctx.session_id));
    event.insert("locator".into(), direct_locator(ctx));
    event.insert("endpointGeneration".into(), json!(0));
    event.insert("pid".into(), json!(ctx.pid));
    if let Some(incarnation) = &incarnation {
        event.insert("processIncarnation".into(), json!(incarnation));
    }
    if let Some(master) = &ctx.master
        && let Some(role) = master.direct_attestation(ctx.pid, incarnation.as_deref())
    {
        event.insert("masterRole".into(), role);
    }
    for attempt in 1..=DIRECT_SESSION_REGISTRATION_ATTEMPTS {
        match ctx.with_index(|index| index.append(event.clone())) {
            Ok(_) => return,
            Err(e) if attempt < DIRECT_SESSION_REGISTRATION_ATTEMPTS && is_transient_session_index_lock_error(&e) => {
                std::thread::sleep(Duration::from_millis(25 * attempt as u64));
            }
            Err(e) => {
                eprintln!("Warning: Direct session registration failed: {e}");
                return;
            }
        }
    }
}

/// 원본 `registerDirectSession`의 `unregister`: 세대 0으로 `host_unregistered`를 덧붙인다(막는 호출).
fn direct_unregister(ctx: &Ctx) {
    if !ctx.direct {
        return;
    }
    let mut event = Event::new();
    event.insert("type".into(), json!("host_unregistered"));
    event.insert("sessionId".into(), json!(ctx.session_id));
    event.insert("locator".into(), direct_locator(ctx));
    event.insert("endpointGeneration".into(), json!(0));
    event.insert("pid".into(), json!(ctx.pid));
    if let Err(e) = ctx.with_index(|index| index.append(event)) {
        eprintln!("Warning: Direct session unregistration failed: {e}");
    }
}

/// 원본 `registerBroker`의 `ensureBroker`: 등록 전에 브로커를 보장한다(격리 agent-dir에서만 이 실행 파일로 띄운다, 세대 정책 G1).
fn ensure_broker_for_registration(ctx: &Ctx) -> Result<(), String> {
    let mut options = gjc_sdk::broker::EnsureOptions::new(&ctx.agent_dir);
    if gjc_broker::guard_operational_dir(&ctx.agent_dir).is_ok()
        && let Ok(exe) = std::env::current_exe()
    {
        options = options.launcher(gjc_sdk::broker::BrokerLauncher::gjc(exe));
    }
    gjc_sdk::broker::ensure_broker(&options).map(|_| ()).map_err(|e| e.to_string())
}

/// 등록 한 번(막는 호출): 세대 예약 확인 → endpoint 읽기·대조 → `host_registered` 덧붙이기. 덧붙인 행(증명)을 돌려준다.
fn register(ctx: &Ctx, publish: &Publish) -> Result<Event, String> {
    if !publish.reserved {
        // 원본 `#publishRegistration`: 예약 안 된 세대는 정확히 그 값으로 예약될 때만 올린다.
        let reserved = allocate_session_event_generation(&ctx.agent_dir, &ctx.session_id, publish.generation as f64)?;
        if reserved != publish.generation as f64 {
            return Err(format!("SDK event generation {} was superseded by {}; restart the host to publish it.", publish.generation, reserved));
        }
    }
    let endpoint_path = ctx.state_root.join("sdk").join(format!("{}.json", ctx.session_id));
    let file = read_endpoint_file(&endpoint_path).ok_or("SDK endpoint could not be read as a stable regular file.")?;
    let endpoint: Value = serde_json::from_str(&file.source).map_err(|e| format!("SDK endpoint is not valid JSON: {e}"))?;
    if endpoint.get("sessionId").and_then(Value::as_str) != Some(ctx.session_id.as_str())
        || endpoint.get("pid").and_then(Value::as_u64) != Some(ctx.pid as u64)
        || endpoint.get("url").and_then(Value::as_str) != Some(publish.url.as_str())
        || endpoint.get("token").and_then(Value::as_str) != Some(publish.token.as_str())
    {
        return Err("SDK endpoint did not match the published transport authority.".into());
    }
    let mut event = Event::new();
    event.insert("type".into(), json!("host_registered"));
    event.insert("sessionId".into(), json!(ctx.session_id));
    event.insert("stateRoot".into(), json!(ctx.state_root.to_string_lossy()));
    event.insert("endpointGeneration".into(), json!(publish.generation));
    event.insert("locator".into(), locator(ctx));
    event.insert("pid".into(), json!(ctx.pid));
    // 원본 `runtime.registerWithBroker`의 `writer.register`는 incarnation을 싣지 않는다: 직접 세션의 유효 등록 행에는
    // `processIncarnation`이 없다(`--master` 대화형 세션의 원본 행 실측). 수명 주기로 띄운 호스트의 행은 incarnation을 싣는다.
    if !ctx.direct
        && let Some(incarnation) = gjc_sdk_state::process::process_incarnation(f64::from(ctx.pid))
    {
        event.insert("processIncarnation".into(), json!(incarnation));
    }
    event.insert("endpointMtimeMs".into(), json!(file.mtime_ms));
    event.insert("endpointFileId".into(), json!(format!("{}:{}", file.dev, file.ino)));
    // 원본 `masterAttestationForEffectiveHost`: 같은 프로세스의 직접 증명(위에서 먼저 쓴다)이 이 호스트의 세대 등록에도 실린다.
    if let Some(master) = &ctx.master
        && let Some(role) = master.direct_attestation(ctx.pid, gjc_sdk_state::process::process_incarnation(f64::from(ctx.pid)).as_deref())
    {
        event.insert("masterRole".into(), role);
    }
    if ctx.ephemeral {
        event.insert("ephemeral".into(), json!(true));
    }
    if let Some(id) = &ctx.lifecycle_request_id {
        event.insert("lifecycleRequestId".into(), json!(id));
    }
    // 원본 `SessionIndex.append`: 자기 endpoint를 등록하는 호스트(세대 > 0, lifecycle 요청 없음)는 운영자 abort 표지를 싣고,
    // 멀티세션 소유자 프로세스 내부에서 인플레이스 닫기를 지원하는 세션이면 `closeCapability`도 싣는다(#8161).
    if let Some(capability) = &ctx.abort_capability {
        event.insert("abortCapability".into(), json!(capability));
    }
    if ctx.lifecycle_request_id.is_none()
        && let Some(close_cap) = gjc_broker::runtime_close_capability::publishable_runtime_close_capability(&ctx.session_id)
    {
        event.insert("closeCapability".into(), json!(close_cap));
    }
    let appended = ctx.with_index(|index| index.append(event))?;
    // 원본 `OwnerEndpointGenerationTracker.record`: 소유 세션에 등록한 세대를 스냅숏이 다시 참조한다.
    if let Some(master) = &ctx.master
        && let Some(generation) = appended.get("endpointGeneration").and_then(Value::as_f64)
    {
        master.record_registration(&ctx.session_id, generation);
    }
    // 원본 `main.ts`: 등록이 색인에 덧붙은 뒤에만 `--worktree` 시작 예약을 푼다. 실패는 경고로 남긴다.
    if let Some(root) = appended.get("locator").and_then(|l| l.get("worktreeRoot")).and_then(Value::as_str)
        && let Err(e) = crate::launch_worktree_reservation::release_after_registration(&ctx.agent_dir, Path::new(root))
    {
        eprintln!("Warning: Failed to release launch worktree reservation after host registration: {e}");
    }
    Ok(appended)
}

/// 하트비트 한 줄(원본 `heartbeat` 콜백): 이 호스트가 증명한 등록의 신원만 말한다.
fn heartbeat(ctx: &Ctx, registered: &Event, active: bool) -> Result<(), String> {
    let at = gjc_core::now_ms();
    let mut event = Event::new();
    event.insert("type".into(), json!("host_heartbeat"));
    for key in ["sessionId", "locator", "endpointGeneration", "pid", "processIncarnation", "hostIncarnation", "masterRole"] {
        if let Some(value) = registered.get(key).filter(|v| !v.is_null()) {
            event.insert(key.into(), value.clone());
        }
    }
    event.insert("activity".into(), json!({"state": if active { "active" } else { "idle" }, "at": at}));
    event.insert("ts".into(), json!(at));
    ctx.with_index(|index| index.append(event)).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_sdk_state::index::read_sessions_readonly;

    /// 격리 agent-dir과 상태 루트, 게시한 endpoint 파일을 만든다. 반환: (임시 dir, 문맥, 게시 정보).
    /// 이 시험 프로세스를 살아 있는 브로커로 가리키는 발견 파일을 쓴다(`ensure_broker`가 띄우지 않고 그대로 쓴다).
    fn publish_live_broker(agent_dir: &Path) {
        use gjc_sdk::broker::{BROKER_PROTOCOL_VERSION, broker_discovery_path, process_incarnation};
        let pid = std::process::id();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
        let body = json!({
            "version": 1, "protocolVersion": BROKER_PROTOCOL_VERSION, "packageGeneration": "G", "ownerId": "o", "pid": pid,
            "incarnation": process_incarnation(pid).expect("자기 incarnation"), "host": "127.0.0.1", "port": 4242,
            "url": "ws://127.0.0.1:4242", "token": "tok", "startedAt": now, "heartbeatAt": now,
        });
        let path = broker_discovery_path(agent_dir);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body.to_string()).unwrap();
    }

    fn fixture(generation: u64) -> (tempfile::TempDir, Arc<Ctx>, Publish) {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("work");
        let state_root = cwd.join(".gjc").join("state");
        std::fs::create_dir_all(state_root.join("sdk")).unwrap();
        let session_id = "01234567-89ab-7def-8123-456789abcdef".to_string();
        let url = "ws://127.0.0.1:4242/".to_string();
        let token = "tok".to_string();
        let body = json!({"version": 1, "sessionId": session_id, "url": url, "token": token, "pid": std::process::id()});
        std::fs::write(state_root.join("sdk").join(format!("{session_id}.json")), body.to_string()).unwrap();
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let ctx = Arc::new(Ctx {
            agent_dir,
            session_id,
            cwd,
            state_root,
            pid: std::process::id(),
            abort_capability: Some(abort_capability()),
            lifecycle_request_id: None,
            ephemeral: false,
            direct: false,
            master: None,
            index: Mutex::new(None),
        });
        (dir, ctx, Publish { generation, url, token, reserved: false })
    }

    fn listed(ctx: &Ctx) -> Vec<gjc_sdk_state::index::IndexedSession> {
        read_sessions_readonly(&ctx.agent_dir, gjc_core::now_ms() as f64).unwrap().1.sessions
    }

    #[test]
    fn registration_publishes_a_live_row_with_the_descriptor_identity_and_unregister_makes_it_terminal() {
        let (_dir, ctx, publish) = fixture(5);
        let event = register(&ctx, &publish).unwrap();
        assert_eq!(event["type"], "host_registered");
        assert_eq!(event["endpointGeneration"], 5);
        assert_eq!(event["locator"]["stateRoot"], ctx.state_root.to_string_lossy().as_ref());
        assert!(event["locator"]["worktreeRoot"].is_null(), "git 밖이면 worktreeRoot는 null");
        let meta = std::fs::metadata(ctx.state_root.join("sdk").join(format!("{}.json", ctx.session_id))).unwrap();
        assert_eq!(event["endpointFileId"], format!("{}:{}", meta.dev(), meta.ino()));
        assert!(event["abortCapability"].as_str().is_some_and(|c| c.len() == 43), "abort 표지는 base64url 32바이트");
        assert!(event["processIncarnation"].as_str().is_some_and(|i| i.starts_with("linux:")), "원본 행처럼 pid 뒤에 processIncarnation이 있어야 합니다");
        let keys: Vec<&String> = event.keys().collect();
        let at = |k: &str| keys.iter().position(|x| x.as_str() == k).unwrap();
        assert_eq!(at("processIncarnation"), at("pid") + 1, "processIncarnation은 pid 바로 뒤입니다");
        let rows = listed(&ctx);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].process_incarnation, event.get("processIncarnation").cloned(), "색인 목록 행이 processIncarnation을 돌려줍니다");
        assert!(rows[0].live && !rows[0].terminal && !rows[0].ambiguous);
        // 세대 5가 예약됐다(다음 할당은 6 이상).
        assert_eq!(allocate_session_event_generation(&ctx.agent_dir, &ctx.session_id, 1.0).unwrap(), 6.0);

        assert!(ctx.with_index(|index| index.unregister_if_current(&event, None)).unwrap());
        let rows = listed(&ctx);
        assert!(rows[0].terminal && !rows[0].live);
        // 이미 해제된 등록은 두 번 쓰지 않는다.
        assert!(!ctx.with_index(|index| index.unregister_if_current(&event, None)).unwrap());
    }

    #[test]
    fn a_superseded_generation_is_not_published_and_a_newer_registration_survives_an_old_unregister() {
        let (_dir, ctx, publish) = fixture(5);
        // 다른 호스트가 더 높은 세대를 먼저 가져갔다: 예약이 달라 등록을 거절한다.
        assert_eq!(allocate_session_event_generation(&ctx.agent_dir, &ctx.session_id, 9.0).unwrap(), 9.0);
        assert!(register(&ctx, &publish).unwrap_err().contains("superseded by 10"));
        assert!(listed(&ctx).is_empty());

        // 같은 호스트의 재시작: 세대 1 등록 뒤 세대 2 등록. 낡은 등록의 해제는 현재 행을 건드리지 않는다.
        let (_dir, ctx, mut first) = fixture(1);
        first.reserved = true;
        let old = register(&ctx, &first).unwrap();
        let second = Publish { generation: 2, ..first.clone() };
        let current = register(&ctx, &second).unwrap();
        assert!(!ctx.with_index(|index| index.unregister_if_current(&old, None)).unwrap(), "낡은 세대의 해제는 거절");
        assert!(listed(&ctx)[0].live);
        assert!(ctx.with_index(|index| index.unregister_if_current(&current, None)).unwrap());
    }

    #[test]
    fn a_mismatched_or_unreadable_endpoint_is_rejected() {
        let (_dir, ctx, mut publish) = fixture(3);
        publish.reserved = true;
        publish.token = "다른토큰".into();
        assert!(register(&ctx, &publish).unwrap_err().contains("did not match"));
        let path = ctx.state_root.join("sdk").join(format!("{}.json", ctx.session_id));
        // 링크가 둘이면(nlink) 안정된 일반 파일이 아니다.
        std::fs::hard_link(&path, ctx.state_root.join("sdk").join("alias.json")).unwrap();
        assert!(read_endpoint_file(&path).is_none());
        // 심볼릭 링크는 따라가지 않는다.
        let link = ctx.state_root.join("sdk").join("link.json");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(read_endpoint_file(&link).is_none());
        std::fs::remove_file(ctx.state_root.join("sdk").join("alias.json")).unwrap();
        assert!(read_endpoint_file(&path).is_some());
        assert!(read_endpoint_file(&ctx.state_root.join("sdk").join("missing.json")).is_none());
    }

    #[test]
    fn heartbeats_carry_the_registered_identity_and_the_activity() {
        let (_dir, ctx, mut publish) = fixture(3);
        publish.reserved = true;
        let event = register(&ctx, &publish).unwrap();
        heartbeat(&ctx, &event, true).unwrap();
        let rows = listed(&ctx);
        assert!(rows[0].live);
        let activity = rows[0].activity.as_ref().unwrap();
        assert_eq!(activity["state"], "active");
        heartbeat(&ctx, &event, false).unwrap();
        assert_eq!(listed(&ctx)[0].activity.as_ref().unwrap()["state"], "idle");
    }

    #[test]
    fn backoff_starts_at_a_minute_doubles_and_caps_at_thirty_minutes() {
        let mut backoff = Backoff::new();
        let t0 = Instant::now();
        assert!(backoff.can_attempt(t0));
        backoff.failure(t0);
        assert!(!backoff.can_attempt(t0 + Duration::from_secs(59)));
        assert!(backoff.can_attempt(t0 + Duration::from_secs(60)));
        backoff.failure(t0);
        assert!(!backoff.can_attempt(t0 + Duration::from_secs(119)));
        assert!(backoff.can_attempt(t0 + Duration::from_secs(120)));
        for _ in 0..10 {
            backoff.failure(t0);
        }
        assert_eq!(backoff.delay, Duration::from_secs(30 * 60));
        backoff.success();
        assert!(backoff.can_attempt(t0));
    }

    static INDEX_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn the_operational_agent_directory_is_off_by_default_and_an_isolated_one_is_on() {
        let _guard = INDEX_ENV_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: `INDEX_ENV_LOCK`으로 `GJC_SDK_INDEX_REGISTER` 접근 시험을 직렬화한다.
        unsafe { std::env::remove_var("GJC_SDK_INDEX_REGISTER") };
        let isolated = tempfile::tempdir().unwrap();
        assert!(enabled(isolated.path()));
        let home = std::fs::read_to_string("/etc/passwd").ok().and_then(|p| p.lines().find(|l| l.split(':').nth(2) == Some(&format!("{}", unsafe { libc::getuid() }))).and_then(|l| l.split(':').nth(5).map(str::to_string)));
        if let Some(home) = home {
            assert!(!enabled(&Path::new(&home).join(".gjc").join("agent")), "운영 agent-dir은 기본으로 꺼진다");
        }
        unsafe { std::env::set_var("GJC_SDK_INDEX_REGISTER", "0") };
        assert!(!enabled(isolated.path()));
        unsafe { std::env::remove_var("GJC_SDK_INDEX_REGISTER") };
    }

    #[tokio::test]
    async fn the_worker_registers_reports_activity_and_unregisters_on_close_without_blocking_the_caller() {
        let (_dir, ctx, publish) = fixture(1);
        let endpoint = ctx.state_root.join("sdk").join(format!("{}.json", ctx.session_id));
        // 등록은 브로커를 먼저 보장한다(원본 `ensureBroker`). 시험 바이너리는 브로커로 뜰 수 없으니 살아 있는 발견 파일(이 프로세스)을 미리 둔다.
        publish_live_broker(&ctx.agent_dir);
        let index = {
            let _guard = INDEX_ENV_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            HostIndex::start(&ctx.agent_dir, &ctx.session_id, &ctx.cwd, &endpoint, None).expect("격리 dir에서는 켜진다")
        };
        let (generation, reserved) = index.allocate(100).await;
        assert!(reserved && generation >= 100);
        index.publish(Publish { generation, reserved, ..publish });
        index.activity(true);
        // 등록·하트비트는 배경에서 쓰인다.
        let mut seen = false;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if listed(&ctx).first().is_some_and(|r| r.live && r.activity.as_ref().is_some_and(|a| a["state"] == "active")) {
                seen = true;
                break;
            }
        }
        assert!(seen, "등록과 active 하트비트가 색인에 보여야 한다");
        index.activity(false);
        index.close().await;
        assert!(listed(&ctx)[0].terminal, "close가 해제해야 한다");
    }
}

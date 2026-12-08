//! SDK 브로커 프로세스 기반(계획 S3). agent-dir 하나당 하나만 뜨는 루프백 WebSocket 서비스의 뼈대다.
//!
//! 원본 근거: `sdk/broker/broker.ts`(`Broker.start` 4327-4617, `stop`/`#complete` 4912-5063, 하트비트·관찰 4743-4880, 버려짐 3918-4001,
//! `handleRequest` 5472-5513), `transport.ts`, `discovery.ts`, `commands/sdk.ts`(`runSdkInternal` 1866-2434).
//!
//! 이번 조각이 하는 것: 소유 잠금([`owner`]), discovery 게시·하트비트·관찰([`discovery`]), WebSocket 전송([`transport`]),
//! `broker.status`·`broker.shutdown`·`broker.diagnostics`([`dispatch`]), 버려짐 자기 정리([`abandon`]), 프로세스 진입([`run`]).
//! 세션 목록·endpoint·제어·수명 주기 연산은 아직 없고 `unknown_operation`으로 거절한다.
//!
//! 세대 정책 G1: 이 브로커는 원본과 다른 고유 세대 [`PACKAGE_GENERATION`]을 게시한다. 원본 클라이언트는 세대가 다르면 이 브로커를
//! shutdown RPC로 은퇴시키고 자기 브로커를 세운다. 운영 agent-dir에서는 기동을 거절한다([`guard_operational_dir`]).
//!
//! 이번 조각에서 옮기지 않은 것: 세션 하트비트 체크포인트(`heartbeatSessions`), 죽은 등록 청소(`startBrokerDeadRegistrationSweep`),
//! 재시작 의도(`prepare/commit/cancel_restart`)와 승계 시작, 원장·spawn 권한 저장소, 시작 감시 타이머(`startupWatchdog`).

pub mod abandon;
pub mod discovery;
pub mod dispatch;
pub mod git;
pub mod ledger;
pub mod lifecycle;
pub mod lock_refusal;
pub(crate) mod managed_scope;
pub(crate) mod ops_control;
pub(crate) mod ops_endpoint;
pub(crate) mod ops_lifecycle;
pub(crate) mod ops_list;
pub(crate) mod master_capability;
pub(crate) mod ops_spawn;
pub mod ownership_probe;
pub mod runtime_close_capability;
pub(crate) mod spawn_authority;
pub(crate) mod spawn_substrate;
pub(crate) mod spawn_tmux;
#[cfg(test)]
mod ops_tests;
pub mod owner;
pub(crate) mod recap;
pub mod restart;
pub mod startup_failure;
pub mod run;
pub mod transport;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use gjc_sdk_state::file_lock::{FileLockOptions, acquire};
use gjc_sdk_state::host_identity::broker_lock_host_identity;
use gjc_sdk_state::process::process_incarnation;
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, watch};

use crate::abandon::{ABANDONED_GRACE_DEFAULT_MS, AbandonClock, IndexWatch, session_host_liveness};
use crate::discovery::{BrokerDiscovery, ExitRecord, HEARTBEAT_TTL_MS, LivenessWatchdog, Observation, Publication};
use crate::owner::{Acquired, OwnedLock};
use crate::transport::Transport;

/// 브로커 프로토콜 버전(원본 `PROTOCOL_VERSION`).
pub const PROTOCOL_VERSION: u64 = 3;
/// 이 브로커의 고유 세대. 원본(`0.20.0` 등 패키지 버전)과 절대 같지 않다.
pub const PACKAGE_GENERATION: &str = concat!("gjcn-", env!("CARGO_PKG_VERSION"));
/// 게시·관찰 틱의 기준 주기(원본 `BROKER_PUBLICATION_CADENCE_MS`).
const PUBLICATION_CADENCE_MS: u64 = 5_000;
/// 소유 상실이 의심된 채 이 시간을 넘기면 내려간다(원본 `BROKER_PUBLICATION_GRACE_MS`).
const PUBLICATION_GRACE_MS: u64 = 15_000;
/// 애매한 관찰이 이 시간을 넘기면 내려간다(원본 `BROKER_AMBIGUITY_GRACE_MS`).
const AMBIGUITY_GRACE_MS: u64 = 120_000;
/// 게시 성공이 이 시간 없으면 내려간다(원본 `BROKER_LIVENESS_GRACE_MS`, TTL×4 이상).
const LIVENESS_GRACE_MS: u64 = 60_000;
const LIVENESS_TTL_MULTIPLIER: u64 = 4;
/// lost-root 정지에서 진행 중 요청을 기다리는 시간(원본 `BROKER_SETTLEMENT_MS`).
const SETTLEMENT_MS: u64 = 2_000;
/// 시작 펜스(`broker.startup` 파일 잠금)를 기다리는 시간과 간격(원본 `STARTUP_LOCK_WAIT_MS`, `SPAWN_LOCK_RETRY_DELAY_MS`).
const STARTUP_LOCK_WAIT_MS: u64 = 15_100;
const STARTUP_LOCK_RETRY_MS: u64 = 50;

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 무작위 `n`바이트의 hex(길이 `2n`).
pub(crate) fn rand_hex(n: usize) -> String {
    let bytes: Vec<u8> = (0..n).map(|_| rand::random::<u8>()).collect();
    hex(&bytes)
}

/// 무작위 `n`바이트의 base64url(패딩 없음).
pub(crate) fn rand_base64url(n: usize) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let bytes: Vec<u8> = (0..n).map(|_| rand::random::<u8>()).collect();
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let mut word = 0u32;
        for (i, b) in chunk.iter().enumerate() {
            word |= u32::from(*b) << (16 - 8 * i);
        }
        for i in 0..=chunk.len() {
            out.push(ALPHABET[((word >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

pub(crate) fn log_info(message: &str) {
    eprintln!("{message}");
}

pub(crate) fn log_warn(message: &str) {
    eprintln!("{message}");
}

/// 운영 agent-dir(`<passwd 홈>/.gjc/agent`)에서는 Rust 브로커를 띄우지 않는다(세대 정책 G1).
/// 격리 시험은 `HOME`과 `GJC_CODING_AGENT_DIR`을 다른 경로로 준다. 홈은 환경 변수가 아니라 passwd에서 읽어 `HOME` 위조로 우회할 수 없다.
pub fn guard_operational_dir(agent_dir: &Path) -> Result<(), String> {
    let Some(home) = passwd_home() else { return Ok(()) };
    let operational = home.join(".gjc").join("agent");
    let canonical = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf()));
    if canonical(agent_dir) == canonical(&operational) {
        return Err(format!("refusing to start the Rust SDK broker in the operational agent directory {} (generation policy G1)", operational.display()));
    }
    Ok(())
}

fn passwd_home() -> Option<PathBuf> {
    // SAFETY: getpwuid는 정적 버퍼를 돌려준다. 이 함수 안에서 바로 복사해 쓰고 스레드 사이에 공유하지 않는다.
    unsafe {
        let entry = libc::getpwuid(libc::getuid());
        if entry.is_null() || (*entry).pw_dir.is_null() {
            return None;
        }
        let dir = std::ffi::CStr::from_ptr((*entry).pw_dir).to_string_lossy().into_owned();
        (!dir.is_empty()).then(|| PathBuf::from(dir))
    }
}

/// 원본 `BrokerSettings`(이번 조각에 쓰이는 것만).
#[derive(Clone, Debug)]
pub struct BrokerSettings {
    pub agent_dir: PathBuf,
    pub package_generation: String,
    /// 게시하는 runtime 이미지. 기본은 이 실행 파일.
    pub runtime: Option<String>,
    pub port: u16,
    pub heartbeat_ttl_ms: u64,
    pub abandoned_grace_ms: u64,
    /// 마스터를 잃은 spawn 자식을 거두기까지의 유예(원본 `masterOrphanGraceMs`, 기본 120초).
    pub master_orphan_grace_ms: u64,
    /// 닫기를 받아들인 spawn 호스트가 스스로 내려가길 기다리는 시간(원본 `spawnHostCloseGraceMs`, 기본 5초).
    pub spawn_host_close_grace_ms: u64,
    /// 분리 기동한 브로커만 참. 감독자가 돌리는 `broker run`은 거짓.
    pub reap_when_abandoned: bool,
    /// 게시 체인이 멈추면 SIGKILL로 끝내는 감시 스레드를 켠다(원본 `GJC_BROKER_LIVENESS_HARD_EXIT`).
    pub liveness_hard_exit: bool,
    /// 재시작 승계자가 허가받은 요청 ID(원본 `restartRequestId`). 일반 시작은 `None`.
    pub restart_request_id: Option<String>,
    /// 승계자가 받은 기한(`GJC_BROKER_RESTART_DEADLINE`). 있으면 의도 파일의 `expiresAt`과 같아야 한다.
    pub restart_deadline_at: Option<u64>,
    /// 단일 소유자(single-owner) 세션 잠금 조회 프로브. Wave 2에서 `gjc_session::ownership`을 연결한다.
    pub ownership_probe: Arc<dyn crate::ownership_probe::OwnershipProbe>,
}

/// 게시하는 패키지 세대. 디버그 빌드에서만 `GJC_BROKER_TEST_PACKAGE_GENERATION`으로 바꿀 수 있다(원본 coordinator·클라이언트는 자기 패키지 세대와
/// 같은 브로커에만 붙으므로, 원본 클라이언트를 이 브로커에 붙이는 교차 시험용이다). 릴리스 빌드는 항상 [`PACKAGE_GENERATION`]이다.
fn test_package_generation() -> String {
    #[cfg(debug_assertions)]
    if let Some(generation) = std::env::var("GJC_BROKER_TEST_PACKAGE_GENERATION").ok().filter(|g| !g.is_empty()) {
        return generation;
    }
    PACKAGE_GENERATION.to_string()
}

impl BrokerSettings {
    pub fn new(agent_dir: impl Into<PathBuf>) -> BrokerSettings {
        let hard_exit = std::env::var("GJC_BROKER_LIVENESS_HARD_EXIT").map_or(true, |v| v != "0");
        BrokerSettings {
            agent_dir: agent_dir.into(),
            package_generation: test_package_generation(),
            runtime: std::env::current_exe().ok().map(|p| p.to_string_lossy().into_owned()),
            port: 0,
            heartbeat_ttl_ms: HEARTBEAT_TTL_MS,
            abandoned_grace_ms: ABANDONED_GRACE_DEFAULT_MS,
            master_orphan_grace_ms: 120_000,
            spawn_host_close_grace_ms: 5_000,
            reap_when_abandoned: false,
            liveness_hard_exit: hard_exit,
            restart_request_id: None,
            restart_deadline_at: None,
            ownership_probe: Arc::new(crate::ownership_probe::SessionOwnershipProbe),
        }
    }
}

/// 원본 `BrokerExitMode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitMode {
    OwnedRoot,
    LostRoot,
}

impl ExitMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ExitMode::OwnedRoot => "owned-root",
            ExitMode::LostRoot => "lost-root",
        }
    }
}

/// 원본 `BrokerExitReason`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitReason {
    OwnershipFenceExpired,
    PublicationLivenessTimeout,
    HeartbeatRenewalBlocked,
    ShutdownRequest,
    StartupFailure,
    Abandoned,
    Signal,
    RestartCommitted,
}

impl ExitReason {
    pub fn as_str(self) -> &'static str {
        match self {
            ExitReason::OwnershipFenceExpired => "ownership-fence-expired",
            ExitReason::PublicationLivenessTimeout => "publication-liveness-timeout",
            ExitReason::HeartbeatRenewalBlocked => "heartbeat-renewal-blocked",
            ExitReason::ShutdownRequest => "shutdown-request",
            ExitReason::StartupFailure => "startup-failure",
            ExitReason::Abandoned => "abandoned",
            ExitReason::Signal => "signal",
            ExitReason::RestartCommitted => "restart-committed",
        }
    }
}

/// 정지 요청(원본 `BrokerStopRequest`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopRequest {
    ShutdownRequest,
    StartupFailure,
    Signal(&'static str),
}

/// 브로커가 끝난 이유(원본 `terminalExit`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Terminal {
    pub mode: ExitMode,
    pub reason: ExitReason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fence {
    SuspectUnpublished,
    ObservationAmbiguous,
    HeartbeatAmbiguous,
}

impl Fence {
    fn as_str(self) -> &'static str {
        match self {
            Fence::SuspectUnpublished => "suspect-unpublished",
            Fence::ObservationAmbiguous => "observation-ambiguous",
            Fence::HeartbeatAmbiguous => "heartbeat-ambiguous",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PubState {
    Healthy,
    Fenced(Fence),
    Stopping,
}

/// `start()`의 결과(원본은 소유 여부를 `ownsDiscovery`로 구분한다).
pub enum StartOutcome {
    Owned,
    /// 살아 있는 다른 브로커에게 양보했다. 이 프로세스는 아무것도 소유하지 않는다.
    Yielded(Box<BrokerDiscovery>),
}

struct Inner {
    lock: Option<OwnedLock>,
    discovery: Option<BrokerDiscovery>,
    publication: Option<Arc<Publication>>,
    state: PubState,
    fence: Option<Fence>,
    loss_at: Option<Instant>,
    ambiguous_at: Option<Instant>,
    /// 마지막으로 게시 성공을 증명한 시각. `Some`이면 초기 게시가 끝난 것이다(원본 `#publishedAt`).
    published_at: Option<Instant>,
    started_at: Option<Instant>,
    stopping: bool,
    completion_started: bool,
    terminal: Option<Terminal>,
    transport: Option<Transport>,
    abandon: AbandonClock,
    watch_in_flight: bool,
    reap_in_flight: bool,
    index_watch: Option<IndexWatch>,
}

/// 브로커 하나.
pub struct Broker {
    pub settings: BrokerSettings,
    owner_id: String,
    diagnostic_generation: String,
    build_id: Option<String>,
    inner: Mutex<Inner>,
    /// 색인·쪽 나누기 커서·세션별 제어 줄(조회·제어 연산이 쓴다).
    pub(crate) query: ops_list::QueryState,
    /// 수명 주기 원장과 대상별 직렬화 줄(`ops_lifecycle`).
    pub(crate) lifecycle: ops_lifecycle::LifecycleState,
    /// spawn 권한 장부와 진행 중 요청(`ops_spawn`).
    pub(crate) spawn: ops_spawn::SpawnState,
    /// 준비된 재시작(원본 `#restart`).
    pub(crate) restart: Mutex<Option<restart::Prepared>>,
    /// 시작 중 잠금 거절이 일어났다면 그 구조화 오류(`run.rs`에서 종료 기록·실패 표지 작성에 쓴다).
    last_lock_refusal: Mutex<Option<crate::lock_refusal::BrokerLockRefusedError>>,
    watchdog: Arc<LivenessWatchdog>,
    admitted: AtomicUsize,
    idle: Notify,
    startup_abort: AtomicBool,
    stop_heartbeat: watch::Sender<bool>,
    done: watch::Sender<bool>,
}

/// 처리 중인 요청 하나(원본 `#admitted`). 끝나면 자동으로 빠진다.
pub(crate) struct Admission<'a>(&'a Broker);

impl Drop for Admission<'_> {
    fn drop(&mut self) {
        if self.0.admitted.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.idle.notify_waiters();
        }
    }
}

impl Broker {
    pub fn new(settings: BrokerSettings) -> Arc<Broker> {
        Arc::new(Broker {
            settings,
            owner_id: rand_hex(12),
            diagnostic_generation: rand_hex(16),
            build_id: std::env::var("GJC_BUILD_ID").ok().filter(|v| !v.is_empty()),
            inner: Mutex::new(Inner {
                lock: None,
                discovery: None,
                publication: None,
                state: PubState::Healthy,
                fence: None,
                loss_at: None,
                ambiguous_at: None,
                published_at: None,
                started_at: None,
                stopping: false,
                completion_started: false,
                terminal: None,
                transport: None,
                abandon: AbandonClock::default(),
                watch_in_flight: false,
                reap_in_flight: false,
                index_watch: None,
            }),
            query: ops_list::QueryState::default(),
            lifecycle: ops_lifecycle::LifecycleState::default(),
            spawn: ops_spawn::SpawnState::default(),
            restart: Mutex::new(None),
            last_lock_refusal: Mutex::new(None),
            watchdog: LivenessWatchdog::new(),
            admitted: AtomicUsize::new(0),
            idle: Notify::new(),
            startup_abort: AtomicBool::new(false),
            stop_heartbeat: watch::channel(false).0,
            done: watch::channel(false).0,
        })
    }

    fn lock_inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn owner_id(&self) -> &str {
        &self.owner_id
    }

    /// 시작 중 신호를 받았을 때: 다음 확인 지점에서 시작을 중단하고 정리한다(원본 `startupAbortSignal`).
    pub fn abort_startup(&self) {
        self.startup_abort.store(true, Ordering::SeqCst);
    }

    fn throw_if_startup_aborted(&self) -> Result<(), String> {
        if self.startup_abort.load(Ordering::SeqCst) {
            return Err("SDK broker startup was interrupted before retained publication.".into());
        }
        Ok(())
    }

    /// 마지막 시작 잠금 거절 오류(있으면 `startup-lock-refused` 기록에 쓴다).
    pub fn last_lock_refusal(&self) -> Option<crate::lock_refusal::BrokerLockRefusedError> {
        self.last_lock_refusal.lock().ok().and_then(|g| g.clone())
    }

    /// 원본 `ownsDiscovery`: 게시 권한을 쥐고 건강하며 내 기록일 때만 참.
    pub fn owns_discovery(&self) -> bool {
        let inner = self.lock_inner();
        inner.publication.is_some() && inner.state == PubState::Healthy && inner.discovery.as_ref().is_some_and(|d| d.owner_id == self.owner_id)
    }

    /// 원본 `hasPublishedDiscovery`.
    pub fn has_published_discovery(&self) -> bool {
        self.lock_inner().published_at.is_some()
    }

    /// 원본 `terminalExit`.
    pub fn terminal(&self) -> Option<Terminal> {
        self.lock_inner().terminal
    }

    /// 원본 `status()`: token이 가려진 현재 discovery.
    pub fn status(&self) -> Option<Value> {
        self.lock_inner().discovery.as_ref().map(|d| d.to_value(true))
    }

    /// 게시한 discovery(token 포함). 시험과 진입부가 쓴다.
    pub fn discovery(&self) -> Option<BrokerDiscovery> {
        self.lock_inner().discovery.clone()
    }

    pub fn client_count(&self) -> usize {
        self.lock_inner().transport.as_ref().map_or(0, Transport::client_count)
    }

    /// 끝날 때까지 기다린다(원본 `completion`).
    pub async fn completion(&self) {
        let mut rx = self.done.subscribe();
        let _ = rx.wait_for(|finished| *finished).await;
    }

    pub(crate) fn admit(&self) -> Admission<'_> {
        self.admitted.fetch_add(1, Ordering::SeqCst);
        Admission(self)
    }

    pub(crate) fn admitted_count(&self) -> usize {
        self.admitted.load(Ordering::SeqCst)
    }

    pub(crate) fn is_stopping(&self) -> bool {
        self.lock_inner().stopping
    }

    /// 원본 `handleRequest` 앞머리 게이트: 게시가 건강하고 아직 정지 중이 아닐 때만 처리해도 되는가.
    pub(crate) fn publication_serves(&self) -> bool {
        let inner = self.lock_inner();
        !inner.stopping && (inner.publication.is_none() || inner.state == PubState::Healthy)
    }

    pub(crate) fn publication_healthy(&self) -> bool {
        let inner = self.lock_inner();
        inner.publication.is_some() && inner.state == PubState::Healthy
    }

    pub(crate) fn build_snapshot(&self) -> (String, Option<String>) {
        (env!("CARGO_PKG_VERSION").to_string(), self.build_id.clone())
    }

    pub(crate) fn diagnostic_generation(&self) -> &str {
        &self.diagnostic_generation
    }

    /// 원본 `#hasCanonicalLockOwnership`(blocking 파일 읽기는 짧아서 호출부가 `spawn_blocking`으로 감싼다).
    pub(crate) fn has_canonical_lock_ownership_blocking(&self) -> bool {
        let lock = self.lock_inner().lock.clone();
        lock.is_some_and(|owned| owner::has_canonical_ownership(&owned))
    }

    /// 원본 `#fence`.
    pub(crate) fn fence(&self, kind: Fence) {
        let mut inner = self.lock_inner();
        if inner.state == PubState::Stopping {
            return;
        }
        inner.state = PubState::Fenced(kind);
        inner.fence = Some(kind);
        if kind == Fence::SuspectUnpublished {
            inner.loss_at.get_or_insert_with(Instant::now);
            inner.ambiguous_at = None;
        } else {
            inner.loss_at = None;
            inner.ambiguous_at.get_or_insert_with(Instant::now);
        }
    }

    fn fenced_beyond_deadline(&self) -> bool {
        let inner = self.lock_inner();
        inner.loss_at.is_some_and(|t| t.elapsed() >= Duration::from_millis(PUBLICATION_GRACE_MS)) || inner.ambiguous_at.is_some_and(|t| t.elapsed() >= Duration::from_millis(AMBIGUITY_GRACE_MS))
    }

    fn liveness_grace_ms(&self) -> u64 {
        LIVENESS_GRACE_MS.max(self.settings.heartbeat_ttl_ms * LIVENESS_TTL_MULTIPLIER)
    }

    fn cadence_ms(&self) -> u64 {
        PUBLICATION_CADENCE_MS.min(self.settings.heartbeat_ttl_ms / 3).max(10)
    }

    /// 시작 펜스(`broker.startup` 파일 잠금)를 잡고 소유 잠금을 얻는다(원본 `withBrokerStartupLock` 안의 `start()` 앞부분).
    fn acquire_blocking(agent_dir: PathBuf, owner_id: String, ttl_ms: u64) -> Result<(gjc_sdk_state::file_lock::FileLockGuard, Acquired), owner::AcquireError> {
        std::fs::create_dir_all(agent_dir.join("sdk")).map_err(|e| owner::AcquireError::Other(e.to_string()))?;
        let host = broker_lock_host_identity(&agent_dir).map_err(owner::AcquireError::Other)?;
        let options = FileLockOptions {
            retries: STARTUP_LOCK_WAIT_MS.div_ceil(STARTUP_LOCK_RETRY_MS),
            retry_delay_ms: STARTUP_LOCK_RETRY_MS,
            orphan_transition_age_ms: Some(gjc_sdk_state::file_lock::ORPHAN_TRANSITION_ADOPTION_AGE_MS),
            owner_host_id: Some(host.owner_host_id),
            previous_owner_host_ids: host.previous_owner_host_ids,
            ..FileLockOptions::default()
        };
        let fence = acquire(&agent_dir.join("sdk").join("broker.startup"), &options).map_err(|e| owner::AcquireError::Other(e.to_string()))?;
        match owner::acquire_ownership_detailed(&agent_dir, &owner_id, ttl_ms) {
            Ok(acquired) => Ok((fence, acquired)),
            Err(e) => {
                let _ = fence.release();
                Err(e)
            }
        }
    }

    /// 원본 `Broker.start()`. 소유자가 되면 전송을 열고 discovery를 게시하고 하트비트를 돌린다.
    pub async fn start(self: &Arc<Self>) -> Result<StartOutcome, String> {
        {
            let mut inner = self.lock_inner();
            inner.started_at = Some(Instant::now());
        }
        self.throw_if_startup_aborted()?;
        let agent_dir = self.settings.agent_dir.clone();
        let blocking_dir = agent_dir.clone();
        let restart_id = self.settings.restart_request_id.clone();
        let restart_deadline = self.settings.restart_deadline_at;
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            // 원본 `assertSupportedStateVersions`와 `readBrokerDiscovery`: 지원하지 않는 상태 버전이면 fail-closed.
            discovery::read_discovery(&blocking_dir, HEARTBEAT_TTL_MS)?;
            // 원본 `singleStartupAttempt`(sdk.ts 2160-2200): committed 의도가 유효하면 정확한 요청 ID를 든 승계자만 시작한다.
            let intent = restart::read_intent(&blocking_dir)?;
            let committed = intent.filter(|i| i.phase == "committed" && i.expires_at > now_ms());
            match (&committed, &restart_id) {
                (Some(i), Some(id)) if &i.request_id == id => {
                    if restart_deadline.is_some_and(|d| d != i.expires_at) {
                        return Err("Could not validate SDK broker restart deadline; refusing successor startup.".into());
                    }
                }
                (Some(_), _) => return Err("A committed SDK broker restart is active; startup requires its exact request ID.".into()),
                (None, Some(_)) => return Err("Could not validate SDK broker restart deadline; refusing successor startup.".into()),
                (None, None) => {}
            }
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())??;
        self.throw_if_startup_aborted()?;
        let (owner_id, ttl) = (self.owner_id.clone(), self.settings.heartbeat_ttl_ms);
        let acquire_dir = agent_dir.clone();
        let acquired_res = tokio::task::spawn_blocking(move || Self::acquire_blocking(acquire_dir, owner_id, ttl)).await.map_err(|e| e.to_string())?;
        let (fence, acquired) = match acquired_res {
            Ok(pair) => pair,
            Err(owner::AcquireError::LockRefused(refusal)) => {
                let msg = refusal.message.clone();
                if let Ok(mut slot) = self.last_lock_refusal.lock() {
                    *slot = Some(refusal);
                }
                return Err(msg);
            }
            Err(owner::AcquireError::Other(msg)) => return Err(msg),
        };
        let release_fence = |fence: gjc_sdk_state::file_lock::FileLockGuard| async move {
            let _ = tokio::task::spawn_blocking(move || fence.release()).await;
        };
        let owned = match acquired {
            Acquired::Yielded(live) => {
                release_fence(fence).await;
                self.lock_inner().discovery = Some(live.clone());
                return Ok(StartOutcome::Yielded(Box::new(live)));
            }
            Acquired::Owned(owned) => owned,
        };
        self.lock_inner().lock = Some(owned);
        let outcome = self.start_owned().await;
        release_fence(fence).await;
        match outcome {
            Ok(()) => Ok(StartOutcome::Owned),
            Err(error) => {
                self.cleanup_failed_start().await;
                Err(error)
            }
        }
    }

    async fn start_owned(self: &Arc<Self>) -> Result<(), String> {
        let agent_dir = self.settings.agent_dir.clone();
        self.throw_if_startup_aborted()?;
        // 잠금을 가진 쪽만 잔해를 치운다(원본: 동시에 뜬 브로커끼리 지우기 경쟁을 하지 않는다).
        let reap_dir = agent_dir.clone();
        let _ = tokio::task::spawn_blocking(move || owner::reap_stale_artifacts(&reap_dir, now_ms() as f64, owner::ARTIFACT_GRACE_MS)).await;
        // 원장을 열어 지난 실행이 효과 도중 남긴 행을 닫는다(복구). 열 수 없으면(상태 버전 울타리 등) 시작하지 않는다(원본 `LifecycleLedger.open`).
        let open_me = Arc::clone(self);
        tokio::task::spawn_blocking(move || open_me.open_ledger_blocking()).await.map_err(|e| e.to_string())??;
        // spawn 권한 장부를 열고 원장 거울을 맞추고 끝나지 않은 claim을 복구한다(원본 4445-4460).
        let spawn_me = Arc::clone(self);
        tokio::task::spawn_blocking(move || spawn_me.open_spawn_blocking()).await.map_err(|e| e.to_string())??;
        let incarnation = process_incarnation(f64::from(std::process::id())).ok_or("Broker process incarnation is unavailable.")?;
        let token = rand_hex(32);
        let transport = Transport::start(Arc::clone(self), token.clone(), self.settings.port).await.map_err(|e| format!("broker transport could not start: {e}"))?;
        let port = transport.port();
        self.lock_inner().transport = Some(transport);
        self.throw_if_startup_aborted()?;
        let now = now_ms();
        let owner_session_close = (std::env::var("GJC_SDK_TEST_BROKER_WITHOUT_OWNER_CLOSE").ok().as_deref() != Some("1")).then_some(1u8);
        let discovery = BrokerDiscovery {
            package_generation: self.settings.package_generation.clone(),
            runtime: self.settings.runtime.clone(),
            owner_id: self.owner_id.clone(),
            pid: std::process::id(),
            incarnation,
            diagnostic_generation: Some(self.diagnostic_generation.clone()),
            diagnostic_protocol: Some(1),
            owner_session_close,
            port,
            token,
            started_at: now,
            heartbeat_at: now,
            restart_request_id: self.settings.restart_request_id.clone(),
            root_digest: None,
        };
        self.lock_inner().discovery = Some(discovery.clone());
        self.throw_if_startup_aborted()?;
        // 준비 상태가 보이기 전에 처음 한 번 세션 하트비트를 체크포인트한다(원본 `#checkpointSessionHeartbeats`, 4506).
        self.checkpoint_session_heartbeats().await;
        self.throw_if_startup_aborted()?;
        if !tokio::task::spawn_blocking({
            let me = Arc::clone(self);
            move || me.has_canonical_lock_ownership_blocking()
        })
        .await
        .map_err(|e| e.to_string())?
        {
            return Err("SDK broker lock ownership changed before discovery publication.".into());
        }
        let publication = {
            let (dir, published) = (agent_dir.clone(), discovery.clone());
            tokio::task::spawn_blocking(move || discovery::publish(&dir, &published)).await.map_err(|e| e.to_string())??
        };
        {
            let mut inner = self.lock_inner();
            inner.publication = Some(Arc::new(publication));
            inner.state = PubState::Healthy;
            inner.published_at = Some(Instant::now());
        }
        self.throw_if_startup_aborted()?;
        self.watchdog.note_loop(self.liveness_grace_ms());
        self.watchdog.arm(self.cadence_ms(), self.settings.liveness_hard_exit)?;
        let me = Arc::clone(self);
        tokio::spawn(async move { me.heartbeat_loop().await });
        // 이 프로세스가 검증된 승계자다: 자기 게시가 증명된 지금에야 선임자의 예약을 푼다(원본 4549-4560).
        if let Some(request_id) = self.settings.restart_request_id.clone() {
            let dir = agent_dir.clone();
            let _ = tokio::task::spawn_blocking(move || restart::clear_successor_intent(&dir, &request_id)).await;
        }
        Ok(())
    }

    /// 시작 실패 정리(원본 `start()`의 catch): 전송을 닫고, 게시했다면 내 기록만 되돌리고, 잠금을 푼다.
    async fn cleanup_failed_start(self: &Arc<Self>) {
        self.watchdog.disarm();
        self.stop_heartbeat.send_replace(true);
        let (transport, publication, discovery, lock, published) = {
            let mut inner = self.lock_inner();
            inner.state = PubState::Stopping;
            inner.stopping = true;
            let published = inner.published_at.take().is_some();
            (inner.transport.take(), inner.publication.take(), inner.discovery.take(), inner.lock.take(), published)
        };
        if let Some(transport) = transport {
            transport.stop().await;
        }
        drop(publication);
        let dir = self.settings.agent_dir.clone();
        let aborted = self.startup_abort.load(Ordering::SeqCst);
        let _ = tokio::task::spawn_blocking(move || {
            if let Some(discovery) = &discovery
                && (aborted || published)
                && let Err(e) = discovery::rollback_discovery(&dir, discovery)
            {
                log_warn(&format!("sdk broker: startup publication rollback failed: {e}"));
            }
            if let Some(lock) = &lock {
                let _ = owner::release_owned(lock);
            }
        })
        .await;
        self.done.send_replace(true);
    }

    /// 원본 `#complete`의 진입점 `stop`: 소유를 증명할 수 있으면 owned-root, 아니면 lost-root.
    pub async fn stop(self: &Arc<Self>, request: StopRequest) {
        let owned = self.proven_owned_root().await;
        let (reason, signal) = match request {
            StopRequest::ShutdownRequest => (ExitReason::ShutdownRequest, None),
            StopRequest::StartupFailure => (ExitReason::StartupFailure, None),
            StopRequest::Signal(signal) => (ExitReason::Signal, Some(signal)),
        };
        self.complete(if owned { ExitMode::OwnedRoot } else { ExitMode::LostRoot }, reason, signal).await;
    }

    /// 원본 `#provenOwnedRoot`: 캐시가 아니라 지금 관찰한 소유 증명.
    async fn proven_owned_root(&self) -> bool {
        let publication = {
            let inner = self.lock_inner();
            if inner.state != PubState::Healthy { None } else { inner.publication.clone() }
        };
        match publication {
            Some(p) => tokio::task::spawn_blocking(move || p.observe() == Observation::Owned).await.unwrap_or(false),
            None => false,
        }
    }

    /// 원본 `#complete`. 이미 끝나는 중이면 그 끝을 기다린다.
    pub(crate) async fn complete(self: &Arc<Self>, mode: ExitMode, reason: ExitReason, signal: Option<&'static str>) {
        let begun = {
            let mut inner = self.lock_inner();
            if inner.completion_started {
                None
            } else {
                inner.completion_started = true;
                inner.terminal = Some(Terminal { mode, reason });
                let fence_started = inner.loss_at.or(inner.ambiguous_at);
                let fenced_for = fence_started.map_or(0, |t| t.elapsed().as_millis() as u64);
                let uptime = inner.started_at.map_or(0, |t| t.elapsed().as_millis() as u64);
                inner.stopping = true;
                inner.state = PubState::Stopping;
                Some((inner.fence, fenced_for, uptime, inner.transport.take()))
            }
        };
        let Some((fence_reason, fenced_for, uptime, transport)) = begun else {
            self.completion().await;
            return;
        };
        self.watchdog.disarm();
        self.stop_heartbeat.send_replace(true);
        let record = ExitRecord { mode: mode.as_str(), reason: reason.as_str(), fence_reason: fence_reason.map(Fence::as_str), fenced_for_ms: fenced_for, uptime_ms: uptime, blocking_lock_path: None, pid: std::process::id(), signal };
        if mode == ExitMode::LostRoot || reason == ExitReason::HeartbeatRenewalBlocked {
            log_warn(&format!("sdk broker: exiting ({}: {})", mode.as_str(), reason.as_str()));
        }
        // 종료 기록은 한계 시간(신호 종료는 2초, 그 밖에는 1초) 안에서만 기다린다(원본 `BROKER_EXIT_RECORD_WRITE_TIMEOUT_MS`).
        let dir = self.settings.agent_dir.clone();
        let write = tokio::task::spawn_blocking(move || discovery::write_exit_record(&dir, &record));
        let limit = Duration::from_millis(if reason == ExitReason::Signal { 2_000 } else { 1_000 });
        match tokio::time::timeout(limit, write).await {
            Ok(Ok(Ok(()))) => {}
            _ => log_warn("sdk broker: failed to persist exit reason"),
        }
        if let Some(transport) = transport {
            transport.stop().await;
        }
        // 정상 종료는 처리 중이던 요청이 끝나길 끝없이 기다리고, 소유를 잃은 종료는 2초만 기다린다.
        let settle = async {
            loop {
                let notified = self.idle.notified();
                if self.admitted.load(Ordering::SeqCst) == 0 {
                    break;
                }
                notified.await;
            }
        };
        if mode == ExitMode::LostRoot {
            let _ = tokio::time::timeout(Duration::from_millis(SETTLEMENT_MS), settle).await;
        } else {
            settle.await;
        }
        let (publication, discovery, lock) = {
            let mut inner = self.lock_inner();
            (inner.publication.take(), inner.discovery.take(), inner.lock.clone())
        };
        drop(publication);
        if mode == ExitMode::OwnedRoot {
            let dir = self.settings.agent_dir.clone();
            let owner_id = self.owner_id.clone();
            let cleanup = tokio::task::spawn_blocking(move || {
                if discovery.as_ref().is_some_and(|d| d.owner_id == owner_id) {
                    let path = discovery::discovery_path(&dir);
                    if let Ok(raw) = std::fs::read_to_string(&path)
                        && let Ok(Value::Object(on_disk)) = serde_json::from_str::<Value>(&raw)
                        && on_disk.get("ownerId").and_then(Value::as_str) == Some(owner_id.as_str())
                    {
                        let _ = std::fs::remove_file(&path);
                    }
                    if let Some(lock) = &lock {
                        let _ = owner::release_owned(lock);
                    }
                }
            })
            .await;
            if cleanup.is_err() {
                log_warn("sdk broker: discovery and lock cleanup did not finish");
            }
        }
        self.lock_inner().lock = None;
        self.done.send_replace(true);
    }

    async fn heartbeat_loop(self: Arc<Self>) {
        let mut stop = self.stop_heartbeat.subscribe();
        let mut interval = tokio::time::interval(Duration::from_millis(self.cadence_ms()));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await;
        loop {
            tokio::select! {
                _ = interval.tick() => {}
                _ = stop.changed() => return,
            }
            if self.is_stopping() {
                return;
            }
            self.tick().await;
        }
    }

    /// 원본 하트비트 타이머 콜백(4533-4540): 루프 틱 기록, 증명 기한 확인, 게시 관찰·하트비트, 버려짐 확인.
    /// 느릴 수 있는 일은 따로 띄워 틱이 막히지 않게 한다(기한 확인은 이전 틱이 멈춰 있어도 매번 돈다).
    async fn tick(self: &Arc<Self>) {
        self.watchdog.note_loop(self.liveness_grace_ms());
        let (publication, unproven) = {
            let mut inner = self.lock_inner();
            let unproven = inner.published_at.is_some_and(|t| t.elapsed() >= Duration::from_millis(self.liveness_grace_ms()));
            let publication = inner.publication.clone();
            let spawn_watch = publication.is_some() && inner.state != PubState::Stopping && !unproven && !inner.watch_in_flight;
            if spawn_watch {
                inner.watch_in_flight = true;
            }
            (if spawn_watch { publication } else { None }, unproven)
        };
        if unproven {
            self.complete(ExitMode::LostRoot, ExitReason::PublicationLivenessTimeout, None).await;
            return;
        }
        if let Some(publication) = publication {
            let me = Arc::clone(self);
            tokio::spawn(async move {
                me.observe_publication(&publication).await;
                me.lock_inner().watch_in_flight = false;
            });
        }
        // 마스터를 잃은 spawn 자식을 거둔다(원본 4535). 겹쳐 돌지 않는다.
        if self.spawn_store().is_some() {
            let me = Arc::clone(self);
            tokio::task::spawn_blocking(move || me.reap_spawn_orphans_blocking());
        }
        if self.settings.reap_when_abandoned {
            let start = {
                let mut inner = self.lock_inner();
                let ok = !inner.stopping && !inner.completion_started && inner.fence.is_none() && !inner.reap_in_flight;
                if ok {
                    inner.reap_in_flight = true;
                }
                ok
            };
            if start {
                let me = Arc::clone(self);
                tokio::spawn(async move {
                    me.reap_self_if_abandoned().await;
                    me.lock_inner().reap_in_flight = false;
                });
            }
        }
    }

    /// 원본 `#observePublication`.
    async fn observe_publication(self: &Arc<Self>, publication: &Arc<Publication>) {
        if self.is_stopping() {
            return;
        }
        let observed = {
            let p = Arc::clone(publication);
            tokio::task::spawn_blocking(move || p.observe()).await
        };
        if self.is_stopping() {
            return;
        }
        let Ok(observation) = observed else {
            self.fence(Fence::ObservationAmbiguous);
            if self.fenced_beyond_deadline() {
                self.complete(ExitMode::LostRoot, ExitReason::OwnershipFenceExpired, None).await;
            }
            return;
        };
        if observation == Observation::Owned {
            {
                let mut inner = self.lock_inner();
                inner.state = PubState::Healthy;
                inner.fence = None;
                inner.loss_at = None;
                inner.ambiguous_at = None;
            }
            self.write_heartbeat(publication).await;
            if !self.is_stopping() && self.publication_healthy() {
                let me = Arc::clone(self);
                tokio::spawn(async move { me.checkpoint_session_heartbeats().await });
            }
            return;
        }
        self.fence(if observation == Observation::Ambiguous { Fence::ObservationAmbiguous } else { Fence::SuspectUnpublished });
        if self.fenced_beyond_deadline() {
            self.complete(ExitMode::LostRoot, ExitReason::OwnershipFenceExpired, None).await;
        }
    }

    /// 원본 `#writeHeartbeat`: 하트비트를 제자리에 쓰고, 성공하면 게시 증명 시각을 갱신한다.
    async fn write_heartbeat(self: &Arc<Self>, publication: &Arc<Publication>) {
        if self.is_stopping() {
            return;
        }
        self.watchdog.note_loop(self.liveness_grace_ms());
        let heartbeat_at = now_ms();
        let wrote = {
            let p = Arc::clone(publication);
            tokio::task::spawn_blocking(move || p.heartbeat(heartbeat_at)).await.unwrap_or(false)
        };
        if self.is_stopping() {
            return;
        }
        if !wrote {
            self.fence(Fence::HeartbeatAmbiguous);
            return;
        }
        self.lock_inner().published_at = Some(Instant::now());
        self.watchdog.note_published();
        // 쓰기는 이 주기의 생존을 증명했다. 캐시된 기록은 지금 소유가 증명될 때만 갱신한다(원본 `runSynchronousEffectWithFreshPublicationAuthority`).
        match publication.observe() {
            Observation::Owned => {
                if let Some(d) = self.lock_inner().discovery.as_mut() {
                    d.heartbeat_at = heartbeat_at;
                }
            }
            Observation::Ambiguous => self.fence(Fence::ObservationAmbiguous),
            _ => self.fence(Fence::SuspectUnpublished),
        }
    }

    /// 원본 `#checkpointSessionHeartbeats`: 살아 있는 호스트의 하트비트를 색인에 체크포인트한다. 겹쳐 돌지 않고, 실패는 경고만 남긴다.
    async fn checkpoint_session_heartbeats(self: &Arc<Self>) {
        if self.is_stopping() || self.query.checkpoint_in_flight.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = Arc::clone(self);
        let outcome = tokio::task::spawn_blocking(move || me.checkpoint_heartbeats_blocking()).await;
        if let Ok(Err(error)) = outcome {
            log_warn(&format!("sdk broker: session heartbeat checkpoint failed: {error}"));
        }
        self.query.checkpoint_in_flight.store(false, Ordering::SeqCst);
    }

    /// 원본 `#reapSelfIfAbandoned`.
    async fn reap_self_if_abandoned(self: &Arc<Self>) {
        let dir = self.settings.agent_dir.clone();
        let mut watch = self.lock_inner().index_watch.take().unwrap_or_default();
        let probed = tokio::task::spawn_blocking(move || {
            let liveness = session_host_liveness(&dir, &mut watch);
            (liveness, watch)
        })
        .await;
        let Ok((liveness, watch)) = probed else { return };
        let grace = Duration::from_millis(self.settings.abandoned_grace_ms);
        let open_spawn = self.has_open_spawn_authority();
        let reap = {
            let mut inner = self.lock_inner();
            inner.index_watch = Some(watch);
            let attached = inner.transport.as_ref().is_some_and(|t| t.client_count() > 0);
            inner.abandon.observe(liveness, attached, open_spawn, Instant::now(), grace)
        };
        if reap {
            let owned = self.proven_owned_root().await;
            self.complete(if owned { ExitMode::OwnedRoot } else { ExitMode::LostRoot }, ExitReason::Abandoned, None).await;
        }
    }
}

/// `broker.diagnostics`·`broker.status` 응답의 `ok`/`error` 틀.
pub(crate) fn ok_reply(result: Value) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("ok".into(), json!(true));
    m.insert("result".into(), result);
    m
}

pub(crate) fn error_reply(code: &str, message: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("ok".into(), json!(false));
    m.insert("error".into(), json!({"code": code, "message": message}));
    m
}

/// 원본 `validateBrokerModelPreset(Sync)`: `modelPreset` 이름을 `models.yml`·수락된 레지스트리·내장 프로필로 검사한다.
/// 실패는 원본 `fail(error.code, error.message, undefined, error.details)` 모양이다.
pub(crate) fn validate_model_preset(agent_dir: &std::path::Path, name: &str) -> Result<String, Map<String, Value>> {
    gjc_session::profile_names::validate_for_agent_dir(agent_dir, name).map_err(|error| {
        let mut m = Map::new();
        m.insert("ok".into(), json!(false));
        m.insert("error".into(), json!({"code": error.code, "message": error.message, "details": error.details}));
        m
    })
}

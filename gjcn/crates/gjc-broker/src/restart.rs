//! 브로커 재시작(원본 `broker.ts` 4619-4745의 `prepareRestart`·`commitRestart`·`cancelRestart`, `discovery.ts`의 `readBrokerRestartIntent`와
//! 의도 파일 쓰기). 의도 파일 `sdk/broker.restart.json`은 `{"requestId","lease","expiresAt","phase"}` + 개행, 모드 0600이다.
//!
//! - prepare: 파일을 새로 만든다(이미 있으면, 낡았어도 `restart_prepare_failed`). 이후 모든 일반 요청은 `broker_restarting`.
//! - commit: 파일을 만든 그 inode일 때만 `phase: committed`로 다시 쓴다(바뀌었으면 건드리지 않는다). 그리고 `restart-committed`로 정상 종료한다.
//!   파일은 일부러 남긴다: 승계자의 시작을 허가하는 영속 증거다.
//! - cancel·기한 만료: 만든 그 inode이면 지운다. `broker.shutdown`은 지우지 않는다(원본 실측: 정지 뒤에도 prepared 파일이 남는다).
//! - 승계자(`GJC_BROKER_RESTART_REQUEST`)는 자기 게시가 증명된 뒤에만 committed 의도를 지운다.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::discovery::{is_restart_token, restart_intent_path, write_atomic};
use crate::{Broker, ExitMode, ExitReason, error_reply, now_ms, ok_reply, rand_base64url};

/// 승인 대기 상한(원본 `Math.min(deadlineAt, now + 30_000)`).
const MAX_LEASE_MS: u64 = 30_000;
const MAX_INTENT_BYTES: u64 = 4096;

/// 원본 `BrokerRestartIntentWithIdentity`.
#[derive(Debug, Clone)]
pub struct Intent {
    pub request_id: String,
    pub lease: String,
    pub expires_at: u64,
    pub phase: String,
    pub dev: u64,
    pub ino: u64,
}

fn malformed() -> String {
    "Malformed broker restart intent.".into()
}

/// 원본 `readBrokerRestartIntent`: 없으면 `None`, 모양이 틀리거나 심볼릭 링크·nlink≠1·4096바이트 초과면 오류.
pub fn read_intent(agent_dir: &Path) -> Result<Option<Intent>, String> {
    let file = restart_intent_path(agent_dir);
    let mut handle = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&file) {
        Ok(h) => h,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(malformed()),
    };
    let before = handle.metadata().map_err(|e| e.to_string())?;
    if !before.is_file() || before.nlink() != 1 || before.len() > MAX_INTENT_BYTES {
        return Err(malformed());
    }
    let mut raw = Vec::new();
    (&mut handle).take(MAX_INTENT_BYTES + 1).read_to_end(&mut raw).map_err(|e| e.to_string())?;
    if raw.len() as u64 > MAX_INTENT_BYTES {
        return Err(malformed());
    }
    let after = handle.metadata().map_err(|e| e.to_string())?;
    let lexical = match fs::symlink_metadata(&file) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Broker restart intent changed during observation.".to_string()),
    };
    if after.dev() != before.dev() || after.ino() != before.ino() || after.len() != before.len() || after.mtime_nsec() != before.mtime_nsec() || after.ctime_nsec() != before.ctime_nsec() || after.nlink() != 1 || lexical.file_type().is_symlink() || lexical.dev() != after.dev() || lexical.ino() != after.ino() {
        return Err("Broker restart intent changed during observation.".into());
    }
    let Ok(Value::Object(value)) = serde_json::from_slice::<Value>(&raw) else { return Err(malformed()) };
    let token = |key: &str| value.get(key).and_then(Value::as_str).filter(|v| is_restart_token(v)).map(str::to_string);
    let expires = value.get("expiresAt").and_then(Value::as_f64).filter(|n| n.fract() == 0.0 && *n > 0.0 && *n <= 9_007_199_254_740_991.0);
    let phase = value.get("phase").and_then(Value::as_str).filter(|p| matches!(*p, "prepared" | "committed" | "cancelled"));
    match (token("requestId"), token("lease"), expires, phase) {
        (Some(request_id), Some(lease), Some(expires), Some(phase)) => Ok(Some(Intent { request_id, lease, expires_at: expires as u64, phase: phase.into(), dev: after.dev(), ino: after.ino() })),
        _ => Err(malformed()),
    }
}

fn intent_body(request_id: &str, lease: &str, expires_at: u64, phase: &str) -> Vec<u8> {
    let mut m = Map::new();
    m.insert("requestId".into(), json!(request_id));
    m.insert("lease".into(), json!(lease));
    m.insert("expiresAt".into(), json!(expires_at));
    m.insert("phase".into(), json!(phase));
    format!("{}\n", Value::Object(m)).into_bytes()
}

/// 의도 파일을 새로 만든다. 이미 있으면(낡았어도) 실패한다. 만든 파일의 (dev, ino)를 돌려준다.
fn prepare_file(agent_dir: &Path, request_id: &str, lease: &str, expires_at: u64) -> Option<(u64, u64)> {
    if !is_restart_token(request_id) || !is_restart_token(lease) {
        return None;
    }
    let file = restart_intent_path(agent_dir);
    let mut handle = OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&file).ok()?;
    let written = (|| {
        handle.write_all(&intent_body(request_id, lease, expires_at, "prepared"))?;
        handle.set_permissions(fs::Permissions::from_mode(0o600))?;
        handle.sync_all()
    })();
    let meta = handle.metadata().ok();
    if written.is_err() || meta.is_none() {
        let _ = fs::remove_file(&file);
        return None;
    }
    meta.map(|m| (m.dev(), m.ino()))
}

/// 지금 파일이 우리가 만든 그 inode인가.
fn is_ours(agent_dir: &Path, id: (u64, u64)) -> bool {
    fs::symlink_metadata(restart_intent_path(agent_dir)).is_ok_and(|m| m.is_file() && (m.dev(), m.ino()) == id)
}

/// 우리가 만든 파일일 때만 committed로 다시 쓴다. 바뀌었으면 건드리지 않고 지나간다(원본 실측: 응답은 그래도 `committed`).
fn commit_file(agent_dir: &Path, id: (u64, u64), request_id: &str, lease: &str, expires_at: u64) -> Result<(), String> {
    if !is_ours(agent_dir, id) {
        return Ok(());
    }
    write_atomic(&restart_intent_path(agent_dir), &intent_body(request_id, lease, expires_at, "committed"), 0o600).map_err(|e| e.to_string())
}

fn cancel_file(agent_dir: &Path, id: (u64, u64)) {
    if is_ours(agent_dir, id) {
        let _ = fs::remove_file(restart_intent_path(agent_dir));
    }
}

/// 승계자가 자기 게시를 증명한 뒤 자기 요청의 committed 의도를 지운다(원본 `clearForeignRestartIntent`).
pub(crate) fn clear_successor_intent(agent_dir: &Path, request_id: &str) {
    if let Ok(Some(intent)) = read_intent(agent_dir)
        && intent.phase == "committed"
        && intent.request_id == request_id
    {
        let _ = fs::remove_file(restart_intent_path(agent_dir));
    }
}

/// 준비된 재시작 하나(원본 `#restart`).
pub(crate) struct Prepared {
    request_id: String,
    lease: String,
    occupancy_epoch: u64,
    expires_at: u64,
    file: Option<(u64, u64)>,
    timer: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Prepared {
    fn drop(&mut self) {
        if let Some(timer) = self.timer.take() {
            timer.abort();
        }
    }
}

fn str_field<'a>(input: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    input.get(key).and_then(Value::as_str)
}

/// 원본 `Number.isSafeInteger`.
fn safe_integer(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_f64).filter(|n| n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0).map(|n| n as i64).and_then(|n| u64::try_from(n).ok())
}

impl Broker {
    /// 재시작이 준비된 동안은 일반 요청을 받지 않는다(원본 `if (this.#restart) … broker_restarting`).
    pub(crate) fn restart_prepared(&self) -> bool {
        self.restart.lock().map(|r| r.is_some()).unwrap_or(true)
    }

    /// 원본 `#restartIdentity`.
    fn restart_identity(&self) -> Option<(String, String, u32, String)> {
        let d = self.discovery()?;
        (!d.incarnation.is_empty()).then_some((d.owner_id, d.package_generation, d.pid, d.incarnation))
    }

    fn identity_matches(&self, input: &Map<String, Value>) -> Option<Value> {
        let (owner, generation, pid, incarnation) = self.restart_identity()?;
        (str_field(input, "ownerId") == Some(owner.as_str()) && str_field(input, "generation") == Some(generation.as_str()) && safe_integer(input.get("pid")) == Some(u64::from(pid)) && str_field(input, "incarnation") == Some(incarnation.as_str()))
            .then(|| json!({"ownerId": owner, "generation": generation, "pid": pid, "incarnation": incarnation}))
    }

    /// 원본 `#restartBusy`: 살아 있고 끝나지 않은 세션이 있거나, 처리 중인 요청이 둘 이상.
    async fn restart_busy(self: &Arc<Self>) -> bool {
        let me = Arc::clone(self);
        let live = tokio::task::spawn_blocking(move || me.index_list_blocking(false).map(|l| l.sessions.iter().any(|s| s.live && !s.terminal)).unwrap_or(false)).await.unwrap_or(false);
        live || self.admitted_count() > 1
    }

    /// `broker.prepare_restart`.
    pub(crate) async fn prepare_restart(self: &Arc<Self>, input: &Map<String, Value>) -> Map<String, Value> {
        let mismatch = || error_reply("restart_identity_mismatch", "broker owner identity mismatch");
        let Some(identity) = self.identity_matches(input) else { return mismatch() };
        let request_id = match str_field(input, "requestId") {
            Some(r) if !r.is_empty() => r.to_string(),
            _ => return mismatch(),
        };
        let deadline_at = match safe_integer(input.get("deadlineAt")) {
            Some(d) if d > now_ms() => d,
            _ => return mismatch(),
        };
        {
            let state = self.restart.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(current) = state.as_ref() {
                if current.request_id != request_id {
                    return error_reply("restart_request_mismatch", "restart request is already prepared");
                }
                return ok_reply(json!({"lease": current.lease, "occupancyEpoch": current.occupancy_epoch, "expiresAt": current.expires_at, "requestId": current.request_id, "owner": identity}));
            }
        }
        let lease = rand_base64url(24);
        let expires_at = deadline_at.min(now_ms() + MAX_LEASE_MS);
        let occupancy_epoch = {
            let me = Arc::clone(self);
            tokio::task::spawn_blocking(move || me.index_list_blocking(true).map(|l| l.index_seq as u64)).await
        };
        let epoch_value = match occupancy_epoch {
            Ok(Ok(seq)) => seq,
            _ => return error_reply("restart_prepare_failed", "broker occupancy could not be refreshed"),
        };
        let timer = {
            let me = Arc::clone(self);
            let id = request_id.clone();
            let wait = expires_at.saturating_sub(now_ms()).max(1);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(wait)).await;
                me.cancel_restart(&id).await;
            })
        };
        {
            let mut state = self.restart.lock().unwrap_or_else(|p| p.into_inner());
            if state.is_some() {
                timer.abort();
                return error_reply("restart_request_mismatch", "restart request is already prepared");
            }
            *state = Some(Prepared { request_id: request_id.clone(), lease: lease.clone(), occupancy_epoch: epoch_value, expires_at, file: None, timer: Some(timer) });
        }
        let abort_prepare = |code: &str, message: &str| {
            *self.restart.lock().unwrap_or_else(|p| p.into_inner()) = None;
            error_reply(code, message)
        };
        let drain_deadline = deadline_at.min(now_ms() + MAX_LEASE_MS);
        if input.get("drain").and_then(Value::as_bool) == Some(true) {
            while self.restart_busy().await && now_ms() < drain_deadline {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
        if self.restart_busy().await {
            return abort_prepare("restart_busy", "broker has active or admitted work");
        }
        let dir = self.settings.agent_dir.clone();
        let (id, lease_for_file) = (request_id.clone(), lease.clone());
        let file = tokio::task::spawn_blocking(move || prepare_file(&dir, &id, &lease_for_file, expires_at)).await.ok().flatten();
        let Some(file) = file else { return abort_prepare("restart_prepare_failed", "restart intent could not be durably prepared") };
        if let Some(state) = self.restart.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
            state.file = Some(file);
        }
        ok_reply(json!({"lease": lease, "occupancyEpoch": epoch_value, "expiresAt": expires_at, "requestId": request_id, "owner": identity}))
    }

    /// `broker.commit_restart`.
    pub(crate) async fn commit_restart(self: &Arc<Self>, input: &Map<String, Value>) -> Map<String, Value> {
        let refused = || error_reply("restart_commit_refused", "restart commit proof is invalid");
        let (request_id, lease, expires_at, file) = {
            let state = self.restart.lock().unwrap_or_else(|p| p.into_inner());
            let Some(current) = state.as_ref() else { return refused() };
            let proof = str_field(input, "lease") == Some(current.lease.as_str()) && safe_integer(input.get("occupancyEpoch")) == Some(current.occupancy_epoch) && str_field(input, "requestId") == Some(current.request_id.as_str()) && now_ms() < current.expires_at;
            if !proof || self.identity_matches(input).is_none() {
                return refused();
            }
            (current.request_id.clone(), current.lease.clone(), current.expires_at, current.file)
        };
        if self.restart_busy().await {
            return refused();
        }
        let Some(file) = file else { return error_reply("restart_commit_refused", "restart intent could not be durably committed") };
        let dir = self.settings.agent_dir.clone();
        let written = tokio::task::spawn_blocking(move || commit_file(&dir, file, &request_id, &lease, expires_at)).await;
        if !matches!(written, Ok(Ok(()))) {
            return error_reply("restart_commit_refused", "restart intent could not be durably committed");
        }
        if let Some(state) = self.restart.lock().unwrap_or_else(|p| p.into_inner()).as_mut()
            && let Some(timer) = state.timer.take()
        {
            timer.abort();
        }
        // 응답을 보낸 뒤 끝낸다. 의도 파일은 일부러 남긴다(승계자 시작의 영속 증거).
        let me = Arc::clone(self);
        tokio::spawn(async move {
            me.complete(ExitMode::OwnedRoot, ExitReason::RestartCommitted, None).await;
            *me.restart.lock().unwrap_or_else(|p| p.into_inner()) = None;
        });
        ok_reply(json!({"committed": true}))
    }

    /// `broker.cancel_restart`(그리고 준비 기한 만료 타이머).
    pub(crate) async fn cancel_restart(self: &Arc<Self>, request_id: &str) -> Map<String, Value> {
        let taken = {
            let mut state = self.restart.lock().unwrap_or_else(|p| p.into_inner());
            match state.as_ref() {
                None => return ok_reply(json!({"cancelled": true})),
                Some(current) if current.request_id != request_id => return error_reply("restart_request_mismatch", "restart request does not match"),
                Some(_) => state.take(),
            }
        };
        if let Some(prepared) = taken {
            // 동기로 지운다: 만료 타이머가 자기 자신을 끝내는 길이라 await 지점을 두지 않는다.
            if let Some(file) = prepared.file {
                cancel_file(&self.settings.agent_dir, file);
            }
        }
        ok_reply(json!({"cancelled": true}))
    }
}

// ───────────────────────────── 클라이언트: doctor 재시작 흐름 ─────────────────────────────
// 원본 `sdk/broker/doctor-restart.ts`의 `restartBrokerForDoctor`와 `daemon-entry.ts`의 `launchAuthorizedBrokerSuccessor`.

use gjc_sdk::SdkError;
use gjc_sdk::broker::{BrokerClient, BrokerDiscovery as ClientDiscovery, BrokerLauncher, read_broker_discovery, spawn_broker};
use std::path::PathBuf;
use std::time::Instant;

use crate::discovery::HEARTBEAT_TTL_MS;

/// 원본 `DoctorBrokerRestartOptions`.
#[derive(Debug, Clone)]
pub struct RestartOptions {
    pub agent_dir: PathBuf,
    pub deadline_ms: u64,
    pub drain: bool,
    pub request_id: Option<String>,
    /// 승계자를 띄울 명령. 보통 `BrokerLauncher::gjc(현재 실행 파일)`.
    pub launcher: BrokerLauncher,
}

/// 원본 `DoctorBrokerRestartOutcome`: 단계마다 이름 붙은 결과.
#[derive(Debug)]
pub enum RestartOutcome {
    Restarted { request_id: String, old_pid: u32, successor: ClientDiscovery, adopted: bool },
    OwnerUnavailable { reason: &'static str },
    AttachOnlyRefused,
    PrepareRefused { code: String, message: String },
    CommitRefused { code: String, message: String },
    OldOwnerExitTimeout { request_id: String, old_pid: u32 },
    SuccessorRefused { request_id: String, old_pid: u32, reason: &'static str, detail: Option<String> },
}

const POLL: Duration = Duration::from_millis(25);
const OLD_OWNER_EXIT_POLL: Duration = Duration::from_millis(50);

fn identity_input(d: &ClientDiscovery) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("ownerId".into(), json!(d.owner_id));
    m.insert("generation".into(), json!(d.package_generation));
    m.insert("pid".into(), json!(d.pid));
    m.insert("incarnation".into(), json!(d.incarnation));
    m
}

/// 브로커가 거절한 일은 코드·문구로 돌려주고(`Err(Ok)`), 응답을 못 받은 일은 오류로 올린다(`Err(Err)`).
fn restart_request(client: &mut BrokerClient, operation: &str, input: Value, timeout: Duration) -> Result<Value, Result<(String, String), SdkError>> {
    match client.request(operation, input, None, timeout) {
        Ok(v) => Ok(v),
        Err(SdkError::Rejected { code, message }) => Err(Ok((code, message))),
        Err(e) => Err(Err(e)),
    }
}

/// 시작 펜스(`sdk/broker.startup`)를 잡고 `operation`을 한 번 돈다. 승계자 자신이 같은 펜스를 쓰므로 자식의 게시를 기다리는 동안은 쥐지 않는다.
fn with_startup_fence<T>(agent_dir: &Path, operation: impl FnOnce() -> T) -> Result<T, String> {
    use gjc_sdk_state::file_lock::{FileLockOptions, acquire};
    use gjc_sdk_state::host_identity::broker_lock_host_identity;
    let host = broker_lock_host_identity(agent_dir)?;
    let options = FileLockOptions {
        retries: 151,
        retry_delay_ms: 100,
        orphan_transition_age_ms: Some(gjc_sdk_state::file_lock::ORPHAN_TRANSITION_ADOPTION_AGE_MS),
        owner_host_id: Some(host.owner_host_id),
        previous_owner_host_ids: host.previous_owner_host_ids,
        ..FileLockOptions::default()
    };
    let fence = acquire(&agent_dir.join("sdk").join("broker.startup"), &options).map_err(|e| e.to_string())?;
    let result = operation();
    let _ = fence.release();
    Ok(result)
}

enum Spawned {
    Adopted(ClientDiscovery),
    Child(std::process::Child),
    Refused(&'static str, Option<String>),
}

/// 원본 `launchAuthorizedBrokerSuccessor`: 이 요청 ID의 승계자를 정확히 하나만 띄우거나(또는 이미 게시한 것을 채택한다).
fn launch_successor(options: &RestartOptions, request_id: &str, mut deadline_at: u64, generation: &str) -> RestartLaunch {
    let spawned = loop {
        if now_ms() >= deadline_at {
            return RestartLaunch::Refused("deadline_elapsed", None);
        }
        let step = with_startup_fence(&options.agent_dir, || {
            if let Ok(Some(existing)) = read_broker_discovery(&options.agent_dir, Duration::from_millis(HEARTBEAT_TTL_MS))
                && existing.package_generation == generation
                && existing.restart_request_id.as_deref() == Some(request_id)
            {
                return Spawned::Adopted(existing);
            }
            // 이 요청 ID로 커밋된 의도만 새 시작을 허가한다. 잠금을 잡을 때마다 다시 읽는다.
            let intent = match read_intent(&options.agent_dir) {
                Ok(i) => i,
                Err(e) => return Spawned::Refused("spawn_failed", Some(e)),
            };
            let Some(intent) = intent.filter(|i| i.phase == "committed" && i.request_id == request_id) else { return Spawned::Refused("intent_not_committed", None) };
            if intent.expires_at <= now_ms() {
                return Spawned::Refused("deadline_elapsed", None);
            }
            deadline_at = deadline_at.min(intent.expires_at);
            let deadline_text = intent.expires_at.to_string();
            match spawn_broker(&options.launcher, &options.agent_dir, &[("GJC_BROKER_RESTART_REQUEST", request_id), ("GJC_BROKER_RESTART_DEADLINE", &deadline_text)]) {
                Ok(child) => Spawned::Child(child),
                Err(e) => Spawned::Refused("spawn_failed", Some(e.to_string())),
            }
        });
        match step {
            Ok(outcome) => break outcome,
            Err(detail) => {
                if now_ms() >= deadline_at {
                    return RestartLaunch::Refused("startup_lock_unavailable", Some(detail));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    let mut child = match spawned {
        Spawned::Adopted(d) => return RestartLaunch::Adopted(d),
        Spawned::Refused(reason, detail) => return RestartLaunch::Refused(reason, detail),
        Spawned::Child(child) => child,
    };
    // 펜스를 놓은 뒤에 자식의 게시를 기다린다(쥔 채 기다리면 자식과 서로 막힌다).
    let until = Instant::now() + Duration::from_millis(deadline_at.saturating_sub(now_ms()).max(1));
    let child_pid = child.id();
    loop {
        if Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            return RestartLaunch::Refused("publication_timeout", None);
        }
        if let Ok(Some(status)) = child.try_wait()
            && !status.success()
        {
            return RestartLaunch::Refused("spawn_exited_before_publication", Some(status.to_string()));
        }
        if let Ok(Some(found)) = read_broker_discovery(&options.agent_dir, Duration::from_millis(HEARTBEAT_TTL_MS))
            && found.pid == child_pid
            && found.package_generation == generation
            && found.restart_request_id.as_deref() == Some(request_id)
        {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            return RestartLaunch::Spawned(found);
        }
        std::thread::sleep(POLL);
    }
}

enum RestartLaunch {
    Adopted(ClientDiscovery),
    Spawned(ClientDiscovery),
    Refused(&'static str, Option<String>),
}

/// 원본 `restartBrokerForDoctor`: 현재 discovery를 읽어 소유자가 살아 있음을 실제 연결로 확인 → prepare → commit → 옛 소유자의 종료를 확인 → 승계자 하나.
/// 커밋 뒤에는 절대 cancel하지 않는다. 승계자가 의도를 지우는 일은 승계자 자신의 `start()`가 맡는다.
pub fn restart_broker(options: &RestartOptions) -> RestartOutcome {
    if gjc_sdk::broker::attach_only() {
        return RestartOutcome::AttachOnlyRefused;
    }
    let Ok(Some(old)) = read_broker_discovery(&options.agent_dir, Duration::from_millis(HEARTBEAT_TTL_MS)) else { return RestartOutcome::OwnerUnavailable { reason: "no_discovery" } };
    let request_id = options.request_id.clone().unwrap_or_else(|| format!("{}-{}", now_ms(), rand_base64url(12)));
    let timeout = Duration::from_millis(options.deadline_ms);
    let deadline_at = now_ms() + options.deadline_ms;
    let Ok(mut client) = BrokerClient::connect(&old, timeout) else { return RestartOutcome::OwnerUnavailable { reason: "owner_not_confirmed_live" } };
    let prepared = {
        let mut input = identity_input(&old);
        input.insert("requestId".into(), json!(request_id));
        input.insert("deadlineAt".into(), json!(deadline_at));
        if options.drain {
            input.insert("drain".into(), json!(true));
        }
        match restart_request(&mut client, "broker.prepare_restart", Value::Object(input), timeout) {
            Ok(v) => v,
            Err(Ok((code, message))) => return RestartOutcome::PrepareRefused { code, message },
            Err(Err(e)) => return RestartOutcome::PrepareRefused { code: "protocol_error".into(), message: e.to_string() },
        }
    };
    let (lease, epoch, expires_at) = (prepared.get("lease").cloned().unwrap_or(Value::Null), prepared.get("occupancyEpoch").cloned().unwrap_or(Value::Null), prepared.get("expiresAt").and_then(Value::as_u64).unwrap_or(deadline_at));
    let mut input = identity_input(&old);
    input.insert("requestId".into(), json!(request_id));
    input.insert("deadlineAt".into(), json!(expires_at));
    input.insert("lease".into(), lease);
    input.insert("occupancyEpoch".into(), epoch);
    if let Err(refusal) = restart_request(&mut client, "broker.commit_restart", Value::Object(input), timeout) {
        // 커밋이 거절됐으면 소유자의 예약은 그대로다. 같은 요청 ID의 cancel(안 되면 임대 만료)로만 풀린다.
        let _ = restart_request(&mut client, "broker.cancel_restart", json!({"requestId": request_id}), timeout);
        let (code, message) = match refusal {
            Ok(pair) => pair,
            Err(e) => ("protocol_error".into(), e.to_string()),
        };
        return RestartOutcome::CommitRefused { code, message };
    }
    client.close();
    // 커밋됨: 옛 소유자의 정확한 pid가 OS에서 사라졌음이 확인될 때까지 기다린다(discovery가 사라졌다고 추정하지 않는다).
    while now_ms() < deadline_at && gjc_sdk_state::process::pid_alive(f64::from(old.pid)) {
        std::thread::sleep(OLD_OWNER_EXIT_POLL);
    }
    if gjc_sdk_state::process::pid_alive(f64::from(old.pid)) {
        return RestartOutcome::OldOwnerExitTimeout { request_id, old_pid: old.pid };
    }
    match launch_successor(options, &request_id, expires_at, &old.package_generation) {
        RestartLaunch::Refused(reason, detail) => RestartOutcome::SuccessorRefused { request_id, old_pid: old.pid, reason, detail },
        RestartLaunch::Adopted(successor) => RestartOutcome::Restarted { request_id, old_pid: old.pid, successor, adopted: true },
        RestartLaunch::Spawned(successor) => RestartOutcome::Restarted { request_id, old_pid: old.pid, successor, adopted: false },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("sdk")).unwrap();
        d
    }

    #[test]
    fn prepare_writes_the_exact_bytes_and_refuses_an_existing_file() {
        let d = dir();
        let id = prepare_file(d.path(), "req1", "lease_1", 1_795_000_000_000).unwrap();
        let file = restart_intent_path(d.path());
        assert_eq!(fs::read_to_string(&file).unwrap(), "{\"requestId\":\"req1\",\"lease\":\"lease_1\",\"expiresAt\":1795000000000,\"phase\":\"prepared\"}\n");
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(prepare_file(d.path(), "req2", "lease_2", 1).is_none(), "낡은 파일 위에도 새로 만들지 않는다");
        assert!(prepare_file(dir().path(), "a b", "l", 1).is_none(), "토큰 문자만 허용");
        let intent = read_intent(d.path()).unwrap().unwrap();
        assert_eq!((intent.phase.as_str(), intent.ino), ("prepared", id.1));
    }

    #[test]
    fn commit_and_cancel_only_touch_the_file_we_created() {
        let d = dir();
        let id = prepare_file(d.path(), "req1", "lease_1", 1_795_000_000_000).unwrap();
        commit_file(d.path(), id, "req1", "lease_1", 1_795_000_000_000).unwrap();
        assert_eq!(read_intent(d.path()).unwrap().unwrap().phase, "committed");
        // 바뀐 파일(다른 inode)은 건드리지 않는다.
        let file = restart_intent_path(d.path());
        fs::remove_file(&file).unwrap();
        fs::write(&file, "{\"requestId\":\"zzz\",\"lease\":\"q\",\"expiresAt\":9,\"phase\":\"prepared\"}").unwrap();
        commit_file(d.path(), id, "req1", "lease_1", 1).unwrap();
        cancel_file(d.path(), id);
        assert_eq!(read_intent(d.path()).unwrap().unwrap().request_id, "zzz");
    }

    #[test]
    fn reader_rejects_malformed_intents_and_successor_clear_needs_a_committed_match() {
        let d = dir();
        let file = restart_intent_path(d.path());
        fs::write(&file, "{\"requestId\":\"r\",\"lease\":\"l\",\"expiresAt\":1.5,\"phase\":\"prepared\"}").unwrap();
        assert!(read_intent(d.path()).is_err());
        fs::write(&file, "{\"requestId\":\"r\",\"lease\":\"l\",\"expiresAt\":5,\"phase\":\"prepared\"}").unwrap();
        clear_successor_intent(d.path(), "r");
        assert!(file.exists(), "prepared 의도는 지우지 않는다");
        fs::write(&file, "{\"requestId\":\"r\",\"lease\":\"l\",\"expiresAt\":5,\"phase\":\"committed\"}").unwrap();
        clear_successor_intent(d.path(), "other");
        assert!(file.exists());
        clear_successor_intent(d.path(), "r");
        assert!(!file.exists());
    }
}

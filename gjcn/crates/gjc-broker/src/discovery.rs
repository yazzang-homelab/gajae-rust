//! discovery 파일 `<agentDir>/sdk/broker.json`의 게시·하트비트·관찰과 종료·시작 실패 기록.
//!
//! 원본 `sdk/broker/discovery.ts`(`writeBrokerDiscovery`·`publishBrokerDiscovery`·`readBrokerDiscovery`·네이티브 retained publication),
//! `broker-exit.ts`, `startup-failure.ts`, `publication-liveness-deadline.ts`를 옮겼다.
//!
//! - 게시: 임시 파일에 쓰고 fsync한 뒤 rename으로 원자적으로 올린다. `heartbeatAt`은 13자리 고정 폭(원본 네이티브 계층의 요구)이다.
//! - 하트비트: 게시한 뒤 그 파일의 파일 기술자를 쥐고(retained) `heartbeatAt` 숫자 13자리를 제자리에 덮어쓰고 fsync한다. 파일 이름을 다시 열지 않는다.
//! - 관찰: 이름이 가리키는 파일이 내가 쥔 것과 같은 dev:ino이고 잠금 기록이 내 것인지 본다(`owned`/`absent`/`replaced`/`ambiguous`).
//! - 시계가 멈춘 프로세스는 `LivenessWatchdog`(별도 OS 스레드)가 SIGKILL로 끝낸다. 잠금은 일부러 남겨 둔다(죽은 소유자 회수가 이어받는다).

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gjc_sdk_state::process::{pid_alive, process_incarnation};
use serde_json::{Map, Value, json};

use crate::lock_refusal::{BrokerLockRefusalCode, current_spawn_attempt_nonce};
use crate::owner::{LOCK_RECORD, root_digest};
use crate::{PROTOCOL_VERSION, now_ms, rand_hex};

/// 하트비트 TTL(원본 `BROKER_HEARTBEAT_TTL_MS`).
pub const HEARTBEAT_TTL_MS: u64 = 15_000;
/// 게시된 `heartbeatAt`의 고정 폭(원본 `FIXED_WIDTH_HEARTBEAT_DIGITS`).
const HEARTBEAT_DIGITS: usize = 13;
/// 게시 기록을 읽는 상한(원본 `MAX_DIAGNOSTIC_PUBLISHED_BYTES`).
const MAX_PUBLISHED_BYTES: u64 = 1 << 20;
/// 종료·시작 기록 파일 상한(원본 `MAX_BROKER_EXIT_RECORD_BYTES`).
const MAX_EXIT_RECORD_BYTES: usize = 1_024;
/// 시작 실패 사유 상한(원본 `MAX_BROKER_STARTUP_FAILURE_REASON`).
const MAX_STARTUP_FAILURE_REASON: usize = 512;

pub fn discovery_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join("sdk").join("broker.json")
}

pub fn exit_record_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join("sdk").join("broker.exit.json")
}

pub fn startup_exit_record_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join("sdk").join("broker.startup-exit.json")
}

pub fn startup_failure_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join("sdk").join("broker.startup-failure.json")
}

pub fn restart_intent_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join("sdk").join("broker.restart.json")
}

/// 원본 `BrokerDiscovery`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrokerDiscovery {
    pub package_generation: String,
    pub runtime: Option<String>,
    pub owner_id: String,
    pub pid: u32,
    pub incarnation: String,
    pub diagnostic_generation: Option<String>,
    pub diagnostic_protocol: Option<u64>,
    /// 다중 세션 소유자의 제자리 세션 닫기(`closeCapability`) 지원 표시(`1`, #8161).
    pub owner_session_close: Option<u8>,
    pub port: u16,
    pub token: String,
    pub started_at: u64,
    pub heartbeat_at: u64,
    pub restart_request_id: Option<String>,
    pub root_digest: Option<String>,
}

impl BrokerDiscovery {
    pub fn url(&self) -> String {
        format!("ws://127.0.0.1:{}", self.port)
    }

    /// 원본 키 순서의 JSON 값. `redact`이면 token 자리에 `"[redacted]"`(원본 `redactBrokerDiscovery`, 키 위치 유지).
    pub fn to_value(&self, redact: bool) -> Value {
        let mut m = Map::new();
        m.insert("version".into(), json!(1));
        m.insert("protocolVersion".into(), json!(PROTOCOL_VERSION));
        m.insert("packageGeneration".into(), json!(self.package_generation));
        if let Some(runtime) = &self.runtime {
            m.insert("runtime".into(), json!(runtime));
        }
        m.insert("ownerId".into(), json!(self.owner_id));
        m.insert("pid".into(), json!(self.pid));
        m.insert("incarnation".into(), json!(self.incarnation));
        if let Some(g) = &self.diagnostic_generation {
            m.insert("diagnosticGeneration".into(), json!(g));
        }
        if let Some(p) = self.diagnostic_protocol {
            m.insert("diagnosticProtocol".into(), json!(p));
        }
        if self.owner_session_close == Some(1) {
            m.insert("ownerSessionClose".into(), json!(1));
        }
        m.insert("host".into(), json!("127.0.0.1"));
        m.insert("port".into(), json!(self.port));
        m.insert("url".into(), json!(self.url()));
        m.insert("token".into(), json!(if redact { "[redacted]" } else { self.token.as_str() }));
        m.insert("startedAt".into(), json!(self.started_at));
        m.insert("heartbeatAt".into(), json!(self.heartbeat_at));
        if let Some(r) = &self.restart_request_id {
            m.insert("restartRequestId".into(), json!(r));
        }
        if let Some(d) = &self.root_digest {
            m.insert("rootDigest".into(), json!(d));
        }
        Value::Object(m)
    }
}

/// 원본 `isFixedWidthHeartbeat`.
pub fn is_fixed_width_heartbeat(value: u64) -> bool {
    (1_000_000_000_000..=9_999_999_999_999).contains(&value)
}

/// 원본 `ownedLoopbackBrokerUrl`: `ws://127.0.0.1:<port>`(끝 슬래시는 있어도 된다)이고 port가 기록의 port와 같다.
fn owned_loopback_url(url: &str, port: u64) -> bool {
    let Some(rest) = url.strip_prefix("ws://127.0.0.1:") else { return false };
    let digits = rest.strip_suffix('/').unwrap_or(rest);
    if digits.is_empty() || digits.len() > 5 || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    digits.parse::<u64>().is_ok_and(|p| p == port && (1..=65_535).contains(&p))
}

pub(crate) fn is_restart_token(value: &str) -> bool {
    (1..=256).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// 원본 `readBrokerDiscovery`: 형식이 맞고, 소유 프로세스가 살아 있고(incarnation 일치), 하트비트가 TTL 안일 때만 돌려준다.
/// 지원하지 않는 상태 버전이면 오류(원본 `assertSupportedStateVersion`).
pub fn read_discovery(agent_dir: &Path, ttl_ms: u64) -> Result<Option<BrokerDiscovery>, String> {
    let path = discovery_path(agent_dir);
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let Ok(Value::Object(raw)) = serde_json::from_str::<Value>(&text) else { return Ok(None) };
    for key in ["version", "stateVersion"] {
        if raw.get(key).and_then(Value::as_f64).is_some_and(|v| v > 1.0) {
            return Err(format!("{}: unsupported SDK state version in {key}", path.display()));
        }
    }
    let text_of = |key: &str| raw.get(key).and_then(Value::as_str).map(str::to_string);
    let number = |key: &str| raw.get(key).and_then(Value::as_u64);
    if number("version") != Some(1) || number("protocolVersion") != Some(PROTOCOL_VERSION) || text_of("host").as_deref() != Some("127.0.0.1") {
        return Ok(None);
    }
    let Some(port) = number("port") else { return Ok(None) };
    if !text_of("url").is_some_and(|u| owned_loopback_url(&u, port)) {
        return Ok(None);
    }
    let Some(token) = text_of("token").filter(|t| !t.is_empty()) else { return Ok(None) };
    let Some(pid) = number("pid").filter(|p| *p > 0 && *p <= u64::from(u32::MAX)) else { return Ok(None) };
    let Some(incarnation) = text_of("incarnation").filter(|i| !i.is_empty()) else { return Ok(None) };
    let runtime = match raw.get("runtime") {
        None => None,
        Some(Value::String(r)) if !r.is_empty() => Some(r.clone()),
        Some(_) => return Ok(None),
    };
    let Some(heartbeat) = raw.get("heartbeatAt").and_then(Value::as_f64).filter(|h| h.is_finite()) else { return Ok(None) };
    let restart_request_id = match raw.get("restartRequestId") {
        None => None,
        Some(Value::String(r)) if is_restart_token(r) => Some(r.clone()),
        Some(_) => return Ok(None),
    };
    if !pid_alive(pid as f64) {
        return Ok(None);
    }
    match process_incarnation(pid as f64) {
        Some(now) if now == incarnation && now_ms() as f64 - heartbeat <= ttl_ms as f64 => {}
        _ => return Ok(None),
    }
    Ok(Some(BrokerDiscovery {
        package_generation: text_of("packageGeneration").unwrap_or_default(),
        runtime,
        owner_id: text_of("ownerId").unwrap_or_default(),
        pid: pid as u32,
        incarnation,
        diagnostic_generation: text_of("diagnosticGeneration"),
        diagnostic_protocol: number("diagnosticProtocol"),
        owner_session_close: number("ownerSessionClose").filter(|n| *n == 1).map(|_| 1u8),
        port: port as u16,
        token,
        started_at: number("startedAt").unwrap_or(0),
        heartbeat_at: heartbeat as u64,
        restart_request_id,
        root_digest: text_of("rootDigest"),
    }))
}

fn sync_dir(dir: &Path) {
    if let Ok(handle) = File::open(dir) {
        let _ = handle.sync_all();
    }
}

/// 같은 디렉터리에 임시 파일을 만들고 fsync한 뒤 rename한다. 실패하면 임시 파일을 지운다.
pub(crate) fn write_atomic(file: &Path, body: &[u8], mode: u32) -> std::io::Result<()> {
    let temp = PathBuf::from(format!("{}.{}.{}.tmp", file.display(), std::process::id(), rand_hex(6)));
    let outcome = (|| {
        let mut handle = OpenOptions::new().write(true).create_new(true).mode(mode).open(&temp)?;
        handle.write_all(body)?;
        handle.set_permissions(fs::Permissions::from_mode(mode))?;
        handle.sync_all()?;
        drop(handle);
        fs::rename(&temp, file)
    })();
    if outcome.is_err() {
        let _ = fs::remove_file(&temp);
    }
    outcome
}

/// 원본 `writeBrokerDiscovery`: 기록에 `rootDigest`를 얹어 원자적으로 쓴다(끝에 개행).
pub fn write_discovery(agent_dir: &Path, discovery: &BrokerDiscovery) -> Result<(), String> {
    if !is_fixed_width_heartbeat(discovery.heartbeat_at) {
        return Err("Broker heartbeatAt must be a fixed-width 13-digit millisecond timestamp.".into());
    }
    let file = discovery_path(agent_dir);
    let dir = file.parent().ok_or("discovery path has no parent")?;
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| e.to_string())?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    let mut record = discovery.clone();
    record.root_digest = Some(root_digest(agent_dir)?);
    write_atomic(&file, format!("{}\n", record.to_value(false)).as_bytes(), 0o600).map_err(|e| e.to_string())?;
    sync_dir(dir);
    Ok(())
}

/// 원본 `rollbackBrokerDiscoveryIfCurrent`: 내가 게시한 바로 그 기록일 때만 지운다.
pub fn rollback_discovery(agent_dir: &Path, discovery: &BrokerDiscovery) -> Result<(), String> {
    let file = discovery_path(agent_dir);
    let raw = match fs::read_to_string(&file) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    let Ok(Value::Object(on_disk)) = serde_json::from_str::<Value>(&raw) else { return Ok(()) };
    let same = on_disk.get("ownerId").and_then(Value::as_str) == Some(discovery.owner_id.as_str())
        && on_disk.get("pid").and_then(Value::as_u64) == Some(u64::from(discovery.pid))
        && on_disk.get("incarnation").and_then(Value::as_str) == Some(discovery.incarnation.as_str())
        && on_disk.get("token").and_then(Value::as_str) == Some(discovery.token.as_str())
        && on_disk.get("startedAt").and_then(Value::as_u64) == Some(discovery.started_at);
    if !same {
        return Ok(());
    }
    match fs::remove_file(&file) {
        Ok(()) => {
            sync_dir(file.parent().unwrap_or(Path::new(".")));
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// 원본 `BrokerPublicationObservation`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Observation {
    Owned,
    Absent,
    Replaced,
    Ambiguous,
}

/// 게시한 discovery 파일을 파일 기술자로 쥔 권한(원본 retained publication).
pub struct Publication {
    file: File,
    path: PathBuf,
    lock_record: PathBuf,
    owner_id: String,
    dev: u64,
    ino: u64,
    heartbeat_offset: u64,
}

fn no_follow_dir_ok(dir: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(dir).map_err(|e| format!("{} could not be inspected ({e})", dir.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("{} is a symlink; every publication object is opened no-follow", dir.display()));
    }
    if !meta.is_dir() {
        return Err(format!("{} is not a directory", dir.display()));
    }
    Ok(())
}

impl Publication {
    /// 원본 `requireRetainedBrokerPublication`: no-follow로 discovery 파일을 열어 `heartbeatAt` 자리(13자리 고정 폭)를 찾아 둔다.
    pub fn retain(agent_dir: &Path, owner_id: &str) -> Result<Publication, String> {
        let sdk = agent_dir.join("sdk");
        no_follow_dir_ok(&sdk)?;
        let lock = sdk.join("broker.lock");
        no_follow_dir_ok(&lock)?;
        let lock_record = lock.join(LOCK_RECORD);
        let lock_meta = fs::symlink_metadata(&lock_record).map_err(|e| format!("sdk/broker.lock/owner.json is missing or unreadable ({e})"))?;
        if !lock_meta.is_file() {
            return Err("sdk/broker.lock/owner.json is not a regular file".into());
        }
        let path = discovery_path(agent_dir);
        let mut file = OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&path).map_err(|e| format!("sdk/broker.json could not be opened ({e})"))?;
        let meta = file.metadata().map_err(|e| e.to_string())?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err("sdk/broker.json is not a single regular file".into());
        }
        if meta.len() > MAX_PUBLISHED_BYTES {
            return Err("sdk/broker.json is larger than the publication bound".into());
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.read_to_end(&mut bytes).map_err(|e| format!("sdk/broker.json could not be read ({e})"))?;
        let needle = b"\"heartbeatAt\":";
        let at = bytes.windows(needle.len()).position(|w| w == needle).ok_or("sdk/broker.json has no heartbeatAt field")?;
        let start = at + needle.len();
        let digits = bytes.get(start..start + HEARTBEAT_DIGITS).filter(|d| d.iter().all(u8::is_ascii_digit));
        let next_is_digit = bytes.get(start + HEARTBEAT_DIGITS).is_some_and(u8::is_ascii_digit);
        if digits.is_none() || next_is_digit {
            return Err(format!("sdk/broker.json heartbeatAt is not a fixed-width {HEARTBEAT_DIGITS}-digit timestamp"));
        }
        Ok(Publication { file, path, lock_record, owner_id: owner_id.to_string(), dev: meta.dev(), ino: meta.ino(), heartbeat_offset: start as u64 })
    }

    /// 원본 `observe`.
    pub fn observe(&self) -> Observation {
        let meta = match fs::symlink_metadata(&self.path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Observation::Absent,
            Err(_) => return Observation::Ambiguous,
        };
        if !meta.is_file() || meta.dev() != self.dev || meta.ino() != self.ino {
            return Observation::Replaced;
        }
        if meta.nlink() != 1 {
            return Observation::Ambiguous;
        }
        match fs::read_to_string(&self.lock_record) {
            Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                Ok(v) if v.get("ownerId").and_then(Value::as_str) == Some(self.owner_id.as_str()) => Observation::Owned,
                Ok(_) => Observation::Replaced,
                Err(_) => Observation::Ambiguous,
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Observation::Absent,
            Err(_) => Observation::Ambiguous,
        }
    }

    /// 원본 `heartbeat`: 13자리를 제자리에 덮어쓰고 fsync한다. 쓰지 못했으면 거짓.
    pub fn heartbeat(&self, heartbeat_at: u64) -> bool {
        if !is_fixed_width_heartbeat(heartbeat_at) {
            return false;
        }
        self.file.write_all_at(heartbeat_at.to_string().as_bytes(), self.heartbeat_offset).is_ok() && self.file.sync_all().is_ok()
    }
}

/// 원본 `isExactPublishedRecord`: 디스크 기록이 내가 방금 쓴 그 discovery인지 확인한다(#8120).
fn is_exact_published_record(on_disk: &Map<String, Value>, expected: &BrokerDiscovery) -> bool {
    on_disk.get("ownerId").and_then(Value::as_str) == Some(expected.owner_id.as_str())
        && on_disk.get("pid").and_then(Value::as_u64) == Some(u64::from(expected.pid))
        && on_disk.get("incarnation").and_then(Value::as_str) == Some(expected.incarnation.as_str())
        && on_disk.get("token").and_then(Value::as_str) == Some(expected.token.as_str())
        && on_disk.get("startedAt").and_then(Value::as_u64) == Some(expected.started_at)
        && on_disk.get("heartbeatAt").and_then(Value::as_u64) == Some(expected.heartbeat_at)
}

/// 원본 `requirePublishedDiscovery`(#8120): retain 전에 후임자가 discovery를 바꿔치기했으면 거절한다.
pub fn require_published_discovery(agent_dir: &Path, expected: &BrokerDiscovery) -> Result<(), String> {
    let file = discovery_path(agent_dir);
    let raw = match fs::read_to_string(&file) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err("Broker discovery record changed before retained publication.".into());
        }
        Err(e) => return Err(e.to_string()),
    };
    let Ok(Value::Object(on_disk)) = serde_json::from_str::<Value>(&raw) else {
        return Err("Broker discovery record changed before retained publication.".into());
    };
    if !is_exact_published_record(&on_disk, expected) {
        return Err("Broker discovery record changed before retained publication.".into());
    }
    Ok(())
}

/// 원본 `publishBrokerDiscovery`: 이름으로 한 번 게시한 뒤 정확히 내 기록인지 확인(#8120)하고 그 파일을 쥔다. 쥐지 못하면 게시한 기록을 되돌린다.
pub fn publish(agent_dir: &Path, discovery: &BrokerDiscovery) -> Result<Publication, String> {
    write_discovery(agent_dir, discovery)?;
    let retained = require_published_discovery(agent_dir, discovery)
        .and_then(|()| Publication::retain(agent_dir, &discovery.owner_id));
    match retained {
        Ok(p) => Ok(p),
        Err(e) => {
            rollback_discovery(agent_dir, discovery).map_err(|r| format!("Broker publication authority acquisition and exact rollback both failed. Acquisition: {e}; rollback: {r}"))?;
            Err(e)
        }
    }
}

/// 원본 `BrokerExitRecord`.
#[derive(Clone, Debug)]
pub struct ExitRecord {
    /// `owned-root` | `lost-root`.
    pub mode: &'static str,
    pub reason: &'static str,
    pub fence_reason: Option<&'static str>,
    pub fenced_for_ms: u64,
    pub uptime_ms: u64,
    pub blocking_lock_path: Option<String>,
    pub pid: u32,
    /// `SIGINT` | `SIGTERM`.
    pub signal: Option<&'static str>,
}

static LAST_EXIT_GENERATION: AtomicU64 = AtomicU64::new(0);

fn bounded_write(file: &Path, record: &Value) -> Result<(), String> {
    let body = record.to_string();
    if body.len() > MAX_EXIT_RECORD_BYTES {
        return Err("SDK broker exit record exceeds its size bound.".into());
    }
    write_atomic(file, body.as_bytes(), 0o600).map_err(|e| e.to_string())
}

/// 원본 `writeBrokerExitRecord`: 가장 최근의 정상 종료 이유를 원자적으로 남긴다. `writtenAt`은 같은 경로에서 단조 증가하며,
/// 이미 더 새 세대가 파일에 있으면 덮지 않는다(원본 worker의 `superseded`).
pub fn write_exit_record(agent_dir: &Path, record: &ExitRecord) -> Result<(), String> {
    let file = exit_record_path(agent_dir);
    let previous = LAST_EXIT_GENERATION.load(Ordering::SeqCst);
    let generation = now_ms().max(previous + 1);
    LAST_EXIT_GENERATION.store(generation, Ordering::SeqCst);
    if let Ok(existing) = fs::read_to_string(&file)
        && let Ok(Value::Object(old)) = serde_json::from_str::<Value>(&existing)
        && old.get("writtenAt").and_then(Value::as_u64).is_some_and(|w| w >= generation)
    {
        return Ok(());
    }
    let mut m = Map::new();
    m.insert("version".into(), json!(1));
    m.insert("mode".into(), json!(record.mode));
    m.insert("reason".into(), json!(record.reason));
    m.insert("fenceReason".into(), json!(record.fence_reason));
    m.insert("fencedForMs".into(), json!(record.fenced_for_ms));
    m.insert("uptimeMs".into(), json!(record.uptime_ms));
    if let Some(path) = &record.blocking_lock_path {
        m.insert("blockingLockPath".into(), json!(path));
    }
    m.insert("pid".into(), json!(record.pid));
    m.insert("signal".into(), json!(record.signal));
    m.insert("writtenAt".into(), json!(generation));
    bounded_write(&file, &Value::Object(m))
}

/// 원본 `writeBrokerStartupExitRecordBounded`가 쓰는 시작 중 종료 기록(`broker.startup-exit.json`).
pub fn write_startup_exit_record(agent_dir: &Path, reason: &str, exit_code: i32, signal: Option<&str>, uptime_ms: u64) -> Result<(), String> {
    write_startup_exit_record_detailed(agent_dir, reason, exit_code, signal, uptime_ms, None, current_spawn_attempt_nonce().as_deref())
}

/// 잠금 거절 코드(`refusalCode`)와 시도 nonce(`spawnAttemptNonce`)까지 함께 기록하는 시작 종료 기록.
pub fn write_startup_exit_record_detailed(
    agent_dir: &Path,
    reason: &str,
    exit_code: i32,
    signal: Option<&str>,
    uptime_ms: u64,
    refusal_code: Option<BrokerLockRefusalCode>,
    spawn_attempt_nonce: Option<&str>,
) -> Result<(), String> {
    let file = startup_exit_record_path(agent_dir);
    fs::DirBuilder::new().recursive(true).mode(0o700).create(file.parent().ok_or("no parent")?).map_err(|e| e.to_string())?;
    let mut m = Map::new();
    m.insert("version".into(), json!(1));
    m.insert("reason".into(), json!(reason));
    if let Some(code) = refusal_code {
        m.insert("refusalCode".into(), json!(code.as_str()));
    }
    if let Some(nonce) = spawn_attempt_nonce {
        m.insert("spawnAttemptNonce".into(), json!(nonce));
    }
    m.insert("mode".into(), json!("startup"));
    m.insert("fenceReason".into(), Value::Null);
    m.insert("fencedForMs".into(), json!(0));
    m.insert("uptimeMs".into(), json!(uptime_ms));
    m.insert("pid".into(), json!(std::process::id()));
    m.insert("signal".into(), json!(signal));
    m.insert("exitCode".into(), json!(exit_code));
    m.insert("timeoutMs".into(), Value::Null);
    m.insert("writtenAt".into(), json!(now_ms()));
    bounded_write(&file, &Value::Object(m))
}

/// 원본 `writeBrokerStartupFailureMarker`(v2): 떼어 띄운 브로커가 stdio 없이 죽을 때 호출자가 볼 수 있는 유일한 흔적.
pub fn write_startup_failure_marker(agent_dir: &Path, reason: &str, exit_code: i32) -> Result<(), String> {
    write_startup_failure_marker_detailed(agent_dir, reason, exit_code, None, current_spawn_attempt_nonce().as_deref())
}

/// 잠금 거절 코드(`lockRefusalCode`)와 시도 nonce(`spawnAttemptNonce`)를 포함하는 시작 실패 표지(v2).
pub fn write_startup_failure_marker_detailed(
    agent_dir: &Path,
    reason: &str,
    exit_code: i32,
    lock_refusal_code: Option<BrokerLockRefusalCode>,
    spawn_attempt_nonce: Option<&str>,
) -> Result<(), String> {
    let incarnation = process_incarnation(f64::from(std::process::id())).ok_or("process incarnation unavailable")?;
    let file = startup_failure_path(agent_dir);
    fs::DirBuilder::new().recursive(true).mode(0o700).create(file.parent().ok_or("no parent")?).map_err(|e| e.to_string())?;
    let bounded: String = reason.chars().take(MAX_STARTUP_FAILURE_REASON).collect();
    let mut m = Map::new();
    m.insert("version".into(), json!(2));
    m.insert("reason".into(), json!(bounded));
    if let Some(code) = lock_refusal_code {
        m.insert("lockRefusalCode".into(), json!(code.as_str()));
    }
    if let Some(nonce) = spawn_attempt_nonce {
        m.insert("spawnAttemptNonce".into(), json!(nonce));
    }
    m.insert("exitCode".into(), json!(exit_code));
    m.insert("signal".into(), Value::Null);
    m.insert("writtenAt".into(), json!(now_ms()));
    m.insert("pid".into(), json!(std::process::id()));
    m.insert("incarnation".into(), json!(incarnation));
    write_atomic(&file, Value::Object(m).to_string().as_bytes(), 0o600).map_err(|e| e.to_string())
}

/// 유효한 committed 재시작 의도가 있는가(원본 `readBrokerRestartIntent`의 `phase`·`expiresAt` 판정). 의도 파일을 해석하는 곳은 [`crate::restart`].
pub fn committed_restart_active(agent_dir: &Path) -> Result<bool, String> {
    Ok(crate::restart::read_intent(agent_dir)?.is_some_and(|i| i.phase == "committed" && i.expires_at > now_ms()))
}

/// 원본 `publication-liveness-deadline.ts`의 `publicationLivenessMustExit`.
pub fn liveness_must_exit(now_ms: u64, published_ms: u64, loop_ms: u64, grace_ms: u64, cadence_ms: u64) -> bool {
    if grace_ms == 0 || published_ms == 0 || loop_ms == 0 || now_ms < published_ms || now_ms < loop_ms {
        return false;
    }
    if now_ms - published_ms < grace_ms {
        return false;
    }
    let cadence = if cadence_ms > 0 { cadence_ms } else { grace_ms };
    let limit = (cadence * 4).min(grace_ms);
    now_ms - loop_ms >= limit
}

/// 마지막 게시 성공과 타이머 루프 틱을 단조 시계로 적어 두고, 별도 OS 스레드가 둘 다 낡았으면 SIGKILL로 끝낸다.
/// 게시 체인이 fsync에 걸려 멈추면 타이머도 못 돌므로 같은 스레드에서는 검사할 수 없다(원본 `publication-liveness-watchdog`).
pub struct LivenessWatchdog {
    origin: Instant,
    published_ms: AtomicU64,
    loop_ms: AtomicU64,
    grace_ms: AtomicU64,
    active: AtomicBool,
}

impl LivenessWatchdog {
    pub fn new() -> Arc<LivenessWatchdog> {
        Arc::new(LivenessWatchdog { origin: Instant::now(), published_ms: AtomicU64::new(0), loop_ms: AtomicU64::new(0), grace_ms: AtomicU64::new(0), active: AtomicBool::new(false) })
    }

    fn mono_ms(&self) -> u64 {
        // 0은 "기록 없음"이므로 1부터 센다.
        self.origin.elapsed().as_millis() as u64 + 1
    }

    pub fn note_published(&self) {
        self.published_ms.store(self.mono_ms(), Ordering::SeqCst);
    }

    pub fn note_loop(&self, grace_ms: u64) {
        self.loop_ms.store(self.mono_ms(), Ordering::SeqCst);
        self.grace_ms.store(grace_ms, Ordering::SeqCst);
    }

    pub fn disarm(&self) {
        self.active.store(false, Ordering::SeqCst);
    }

    /// 감시 스레드를 띄운다. 띄우지 못하면 오류(원본: 시작이 거절된다).
    pub fn arm(self: &Arc<Self>, cadence_ms: u64, hard_exit: bool) -> Result<(), String> {
        self.note_published();
        self.note_loop(self.grace_ms.load(Ordering::SeqCst));
        self.active.store(true, Ordering::SeqCst);
        if !hard_exit {
            return Ok(());
        }
        let me = Arc::clone(self);
        std::thread::Builder::new()
            .name("broker-liveness".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_millis(cadence_ms.clamp(10, 1_000)));
                    if !me.active.load(Ordering::SeqCst) {
                        return;
                    }
                    let grace = me.grace_ms.load(Ordering::SeqCst);
                    if liveness_must_exit(me.mono_ms(), me.published_ms.load(Ordering::SeqCst), me.loop_ms.load(Ordering::SeqCst), grace, cadence_ms) {
                        // 잠금과 discovery는 남긴다. 죽은 소유자 회수가 후임에게 넘긴다.
                        // SAFETY: 자기 자신에게 SIGKILL을 보낸다.
                        unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
                    }
                }
            })
            .map(|_| ())
            .map_err(|e| format!("sdk broker: publication liveness watchdog unavailable: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(agent: &Path) -> BrokerDiscovery {
        BrokerDiscovery {
            package_generation: "gjcn-test".into(),
            runtime: Some("/bin/true".into()),
            owner_id: "abc".into(),
            pid: std::process::id(),
            incarnation: process_incarnation(f64::from(std::process::id())).unwrap(),
            diagnostic_generation: Some("g".repeat(32)),
            diagnostic_protocol: Some(1),
            owner_session_close: None,
            port: 4242,
            token: "t".repeat(64),
            started_at: now_ms(),
            heartbeat_at: now_ms(),
            restart_request_id: None,
            root_digest: {
                let _ = agent;
                None
            },
        }
    }

    #[test]
    fn key_order_matches_original_record() {
        let tmp = tempfile::tempdir().unwrap();
        let value = sample(tmp.path()).to_value(false);
        let keys: Vec<&str> = value.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["version", "protocolVersion", "packageGeneration", "runtime", "ownerId", "pid", "incarnation", "diagnosticGeneration", "diagnosticProtocol", "host", "port", "url", "token", "startedAt", "heartbeatAt"]);
        assert_eq!(sample(tmp.path()).to_value(true)["token"], "[redacted]");
    }

    #[test]
    fn heartbeat_is_written_in_place_and_read_back() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path();
        let lock = agent.join("sdk/broker.lock");
        fs::create_dir_all(&lock).unwrap();
        fs::write(lock.join(LOCK_RECORD), json!({"ownerId": "abc"}).to_string()).unwrap();
        let discovery = sample(agent);
        let publication = publish(agent, &discovery).unwrap();
        assert_eq!(publication.observe(), Observation::Owned);
        let before = fs::metadata(discovery_path(agent)).unwrap().ino();
        let at = discovery.heartbeat_at + 3_000;
        assert!(publication.heartbeat(at));
        let on_disk: Value = serde_json::from_str(&fs::read_to_string(discovery_path(agent)).unwrap()).unwrap();
        assert_eq!(on_disk["heartbeatAt"], json!(at));
        assert_eq!(fs::metadata(discovery_path(agent)).unwrap().ino(), before, "제자리 쓰기(같은 inode)");
        assert!(on_disk["rootDigest"].as_str().is_some_and(|d| d.len() == 64));
        assert!(!publication.heartbeat(12), "13자리가 아닌 값은 쓰지 않는다");
        // 같은 이름으로 다른 파일이 올라오면 교체로 본다.
        write_discovery(agent, &discovery).unwrap();
        assert_eq!(publication.observe(), Observation::Replaced);
        fs::remove_file(discovery_path(agent)).unwrap();
        assert_eq!(publication.observe(), Observation::Absent);
    }

    #[test]
    fn read_discovery_requires_live_matching_owner_and_fresh_heartbeat() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path();
        let mut discovery = sample(agent);
        write_discovery(agent, &discovery).unwrap();
        assert!(read_discovery(agent, HEARTBEAT_TTL_MS).unwrap().is_some());
        discovery.heartbeat_at = now_ms() - 20_000;
        write_discovery(agent, &discovery).unwrap();
        assert!(read_discovery(agent, HEARTBEAT_TTL_MS).unwrap().is_none(), "TTL을 넘긴 하트비트");
        discovery.heartbeat_at = now_ms();
        discovery.incarnation = "linux:1".into();
        write_discovery(agent, &discovery).unwrap();
        assert!(read_discovery(agent, HEARTBEAT_TTL_MS).unwrap().is_none(), "incarnation 불일치");
        discovery.incarnation = process_incarnation(f64::from(std::process::id())).unwrap();
        write_discovery(agent, &discovery).unwrap();
        let text = fs::read_to_string(discovery_path(agent)).unwrap().replace("\"version\":1", "\"version\":2");
        fs::write(discovery_path(agent), text).unwrap();
        assert!(read_discovery(agent, HEARTBEAT_TTL_MS).is_err(), "지원하지 않는 상태 버전은 fail-closed");
    }

    #[test]
    fn loopback_url_grammar() {
        assert!(owned_loopback_url("ws://127.0.0.1:8080", 8080));
        assert!(owned_loopback_url("ws://127.0.0.1:8080/", 8080));
        assert!(!owned_loopback_url("ws://127.0.0.1:8080", 8081));
        assert!(!owned_loopback_url("ws://localhost:8080", 8080));
        assert!(!owned_loopback_url("ws://127.0.0.1:080", 80));
        assert!(!owned_loopback_url("ws://127.0.0.1:70000", 70000));
    }

    #[test]
    fn liveness_rule_needs_both_stale_publication_and_stuck_loop() {
        assert!(!liveness_must_exit(100_000, 99_000, 99_900, 60_000, 5_000), "게시가 최근");
        assert!(!liveness_must_exit(100_000, 10_000, 99_000, 60_000, 5_000), "루프가 살아 있다");
        assert!(liveness_must_exit(100_000, 10_000, 70_000, 60_000, 5_000), "게시도 루프도 낡았다");
        assert!(!liveness_must_exit(100_000, 0, 70_000, 60_000, 5_000), "기록 없음은 판단하지 않는다");
    }

    #[test]
    fn exit_record_is_bounded_monotonic_and_keeps_original_key_order() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("sdk")).unwrap();
        let record = ExitRecord { mode: "owned-root", reason: "shutdown-request", fence_reason: None, fenced_for_ms: 0, uptime_ms: 7, blocking_lock_path: None, pid: 9, signal: None };
        write_exit_record(tmp.path(), &record).unwrap();
        let first: Value = serde_json::from_str(&fs::read_to_string(exit_record_path(tmp.path())).unwrap()).unwrap();
        let keys: Vec<&str> = first.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["version", "mode", "reason", "fenceReason", "fencedForMs", "uptimeMs", "pid", "signal", "writtenAt"]);
        write_exit_record(tmp.path(), &record).unwrap();
        let second: Value = serde_json::from_str(&fs::read_to_string(exit_record_path(tmp.path())).unwrap()).unwrap();
        assert!(second["writtenAt"].as_u64() > first["writtenAt"].as_u64());
    }

    #[test]
    fn owner_session_close_and_successor_discovery_check_and_refusal_records() {
        let tmp = tempfile::tempdir().unwrap();
        let mut d = sample(tmp.path());
        d.owner_session_close = Some(1);
        write_discovery(tmp.path(), &d).unwrap();
        let read_back = read_discovery(tmp.path(), HEARTBEAT_TTL_MS).unwrap().unwrap();
        assert_eq!(read_back.owner_session_close, Some(1));
        assert!(require_published_discovery(tmp.path(), &d).is_ok());

        // Successor replaces discovery before retain (#8120) -> rejected
        let mut successor = d.clone();
        successor.owner_id = "successor-owner".into();
        write_discovery(tmp.path(), &successor).unwrap();
        assert!(require_published_discovery(tmp.path(), &d).is_err());

        write_startup_exit_record_detailed(tmp.path(), "startup-lock-refused", 1, None, 12, Some(BrokerLockRefusalCode::ForeignHost), Some("nonce-1")).unwrap();
        let exit_rec: Value = serde_json::from_str(&fs::read_to_string(startup_exit_record_path(tmp.path())).unwrap()).unwrap();
        assert_eq!(exit_rec["reason"], "startup-lock-refused");
        assert_eq!(exit_rec["refusalCode"], "foreign_host");
        assert_eq!(exit_rec["spawnAttemptNonce"], "nonce-1");

        write_startup_failure_marker_detailed(tmp.path(), "refused", 1, Some(BrokerLockRefusalCode::HostUnqualified), Some("nonce-2")).unwrap();
        let fail_rec: Value = serde_json::from_str(&fs::read_to_string(startup_failure_path(tmp.path())).unwrap()).unwrap();
        assert_eq!(fail_rec["lockRefusalCode"], "host_unqualified");
        assert_eq!(fail_rec["spawnAttemptNonce"], "nonce-2");
    }
}

//! 호스트 기동·준비 확인·닫기. 원본 `sdk/broker/lifecycle.ts`의 `deriveLifecycleDeadlines`(509-533)·`hasValidLifecycleDeadlines`(629-657)·효과 표지(`writeEffectMarker`
//! 2134, `lifecycleMarkerPath`·`lifecycleReadyPath` 1756-1757)·기동 본체(7340-7620)·닫기(7653-7885)와 `spawn-substrate.ts`.
//!
//! 기동 순서(원본 `currentReadyAuthority` 5787 + 실측 `event_replay`): 자식을 띄운다 → 효과 표지를 쓴다 → endpoint 파일 → 색인 등록(pid·상태 폴더·incarnation·
//! `lifecycleRequestId`가 모두 이 자식) → `event_replay`의 `session_ready`. 세 단계 마감(준비 → 종료 시작 → 정리 끝)은 `derive_deadlines`가 정한다.
//! 어느 단계에서든 실패하면 자식을 SIGTERM → SIGKILL로 끝내고 endpoint·표지를 지워 고아 프로세스와 endpoint가 남지 않게 한다.
//!
//! 조정자 입력(`coordinatorStateDir`·서명 키·검증자 id·`readiness: deferred`·`ephemeral`)은 요청 JSON·호스트 환경으로 그대로 넘긴다(서명 비밀은 요청 JSON·응답·진단에 싣지 않는다).
//! 옮기지 않은 것: worktree 준비, MCP 서버 정의 전달, deferred 성공 경로(호스트에 Slack 알림 제공자가 없어 시작을 거절한다).
//! 호스트가 준비되지 못하고 죽으면 시작 실패 영수증(`startup_failure.rs`)이 있고 정리가 증명될 때 그것으로 답하고,
//! 없으면 stderr 꼬리와 종료 코드로 `spawn_failed`를 만든다.

use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gjc_sdk::{Client, Endpoint};
use gjc_sdk_state::process::process_incarnation;
use hmac::{Hmac, Mac};
use serde_json::{Map, Value, json};
use sha2::Sha256;

use crate::ledger::canonical_json;
use crate::ops_endpoint::{endpoint_incarnation, matches_indexed_file, read_endpoint_file};
use crate::{Broker, error_reply, now_ms, ok_reply};

pub const DEFAULT_READINESS_TIMEOUT_MS: i64 = 10_000;
pub const MIN_READINESS_TIMEOUT_MS: i64 = 4_000;
pub const MAX_READINESS_TIMEOUT_MS: i64 = 60_000;
const MAX_RECEIVED_AT_SKEW_MS: i64 = 5_000;
/// 닫기 요청 뒤 호스트가 내려가길 기다리는 시간(원본 `CLOSE_TIMEOUT_MS`).
const CLOSE_TIMEOUT_MS: u64 = 2_000;
/// 다중 세션 소유자 제자리 닫기 대기 시간(원본 `OWNER_CLOSE_TIMEOUT_MS`, #8161).
pub const OWNER_CLOSE_TIMEOUT_MS: u64 = 7_000;
const POLL_MS: u64 = 25;
/// 자식 stderr 꼬리(원본 `CHILD_STDERR_TAIL_BYTES`).
const STDERR_TAIL_BYTES: usize = 4_096;
const LIFECYCLE_DIAGNOSTIC_MARKER: &str = "[lifecycle-diagnostic-v1]";

pub fn is_valid_readiness_timeout(value: i64) -> bool {
    (MIN_READINESS_TIMEOUT_MS..=MAX_READINESS_TIMEOUT_MS).contains(&value)
}

/// 원본 `LifecycleDeadlines`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deadlines {
    pub received_at: i64,
    pub requested_readiness_timeout_ms: i64,
    pub semantic_ready_deadline_at: i64,
    pub termination_start_deadline_at: i64,
    pub lifecycle_cleanup_deadline_at: i64,
}

/// 원본 `deriveLifecycleDeadlines`.
pub fn derive_deadlines(received_at: i64, requested: i64) -> Option<Deadlines> {
    if !is_valid_readiness_timeout(requested) {
        return None;
    }
    let window = (requested / 4).clamp(500, 1_000);
    let cleanup = received_at.checked_add(requested)?;
    Some(Deadlines { received_at, requested_readiness_timeout_ms: requested, semantic_ready_deadline_at: cleanup - window * 2, termination_start_deadline_at: cleanup - window, lifecycle_cleanup_deadline_at: cleanup })
}

/// 원본 `hasValidLifecycleDeadlines`.
pub fn has_valid_deadlines(received_at: i64, requested: i64, semantic: i64, termination: i64, cleanup: i64, now: i64) -> bool {
    if received_at > now && received_at - now > MAX_RECEIVED_AT_SKEW_MS {
        return false;
    }
    derive_deadlines(received_at, requested).is_some_and(|e| e.semantic_ready_deadline_at == semantic && e.termination_start_deadline_at == termination && e.lifecycle_cleanup_deadline_at == cleanup)
}

pub fn marker_path(state_root: &Path, id: &str) -> PathBuf {
    state_root.join("sdk").join(format!("{id}.lifecycle.json"))
}

pub fn ready_marker_path(state_root: &Path, id: &str) -> PathBuf {
    state_root.join("sdk").join(format!("{id}.lifecycle.ready.json"))
}

/// 원본 `lifecycleStartupCommitName`: `.json` 접미사가 없는 시작 확정 파일(`<stateRoot>/sdk/<id>.lifecycle.committed`).
pub fn startup_commit_path(state_root: &Path, id: &str) -> PathBuf {
    state_root.join("sdk").join(format!("{id}.lifecycle.committed"))
}

/// 원본 `writeStartupCommit`: 호스트가 효과 표지 해시·pid·incarnation을 정규 JSON으로 원자적 기록한다.
pub fn write_startup_commit(state_root: &Path, id: &str, effect_marker: &str, pid: u32, incarnation: &str) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let directory = state_root.join("sdk");
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&directory).map_err(|e| e.to_string())?;
    let body = canonical_json(&json!({
        "effectMarkerSha256": crate::ledger::sha256_hex(effect_marker),
        "incarnation": incarnation,
        "pid": pid,
    }));
    let temp = directory.join(format!(".{id}.lifecycle.committed.{}.tmp", crate::rand_hex(8)));
    let res = (|| -> std::io::Result<()> {
        let mut handle = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)?;
        handle.write_all(body.as_bytes())?;
        handle.sync_all()?;
        std::fs::rename(&temp, startup_commit_path(state_root, id))
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    res.map_err(|e| e.to_string())
}

/// 시작 확정 파일이 정확히 이 효과 표지·pid·incarnation의 정규 JSON인지 검증한다.
pub fn has_startup_commit(state_root: &Path, id: &str, effect_marker: &str, pid: u32, incarnation: &str) -> bool {
    let path = startup_commit_path(state_root, id);
    let Ok(bytes) = crate::ledger::read_bounded_regular_file(&path, 4096) else { return false };
    let Ok(text) = std::str::from_utf8(&bytes) else { return false };
    let expected = canonical_json(&json!({
        "effectMarkerSha256": crate::ledger::sha256_hex(effect_marker),
        "incarnation": incarnation,
        "pid": pid,
    }));
    text == expected
}

/// 시작 확정 파일을 제거한다(호스트 롤백·정리용).
pub fn remove_startup_commit(state_root: &Path, id: &str) {
    let _ = std::fs::remove_file(startup_commit_path(state_root, id));
}

/// 시작 실패 영수증 또는 승격 중(`.promoting`) 파일이 존재하는지 확인한다.
pub fn has_failure_evidence(state_root: &Path, id: &str, effect_marker: &str) -> bool {
    let path = crate::startup_failure::failure_path(state_root, id, effect_marker);
    let promoting = PathBuf::from(format!("{}.promoting", path.display()));
    std::fs::symlink_metadata(&path).is_ok() || std::fs::symlink_metadata(&promoting).is_ok()
}

/// 준비 완료 표지 파일(`<id>.lifecycle.ready.json`)이 존재하는지 확인한다.
pub fn has_readiness_marker(state_root: &Path, id: &str) -> bool {
    std::fs::symlink_metadata(ready_marker_path(state_root, id)).is_ok()
}

/// 호스트가 읽는 `GJC_SDK_LIFECYCLE_REQUEST`를 파싱하되 `body` 필드가 들어 있으면 거절한다(원본 `readSessionLifecycleLaunchRequest`).
pub fn parse_lifecycle_launch_request(raw: &str) -> Result<Map<String, Value>, String> {
    let parsed: Value = serde_json::from_str(raw).map_err(|e| format!("Invalid lifecycle launch request: {e}"))?;
    let Some(obj) = parsed.as_object() else {
        return Err("Lifecycle launch request must be an object.".into());
    };
    if obj.contains_key("body") {
        return Err("body is supported only by session.revise, not lifecycle launch requests.".into());
    }
    Ok(obj.clone())
}

/// 원본 `canonicalJson({pid, effectMarker, incarnation})`.
pub fn effect_marker_json(pid: u32, effect_marker: &str, incarnation: &str) -> String {
    canonical_json(&json!({"pid": pid, "effectMarker": effect_marker, "incarnation": incarnation}))
}

/// 원본 `getBrokerIdentityKey`: `<agentDir>/sdk/broker.identity`의 64자 hex 비밀. 없으면 만든다(`link`로 부분 파일이 보이지 않게).
pub fn broker_identity_key(agent_dir: &Path) -> Result<String, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = agent_dir.join("sdk").join("broker.identity");
    std::fs::create_dir_all(file.parent().ok_or("no parent")?).map_err(|e| e.to_string())?;
    for _ in 0..8 {
        match std::fs::read_to_string(&file) {
            Ok(text) => {
                let key = text.trim();
                if key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Ok(key.to_string());
                }
                return Err(format!("Invalid broker identity key at {}", file.display()));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        }
        let key = crate::rand_hex(32);
        let temporary = file.with_file_name(format!(".broker.identity-{}", crate::rand_hex(16)));
        let written = (|| -> std::io::Result<()> {
            use std::io::Write;
            let mut handle = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary)?;
            handle.write_all(format!("{key}\n").as_bytes())?;
            handle.sync_all()?;
            Ok(())
        })();
        let linked = written.and_then(|()| std::fs::hard_link(&temporary, &file));
        let _ = std::fs::remove_file(&temporary);
        match linked {
            Ok(()) => return Ok(key),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("broker identity key could not be created".into())
}

/// 원본 `deriveIdempotencyIdentity`(v4): `HMAC-SHA256(key, "4|op|callerKey|target")`의 hex.
pub fn derive_identity(agent_dir: &Path, operation: &str, caller_key: &str, target_hash: Option<&str>) -> Result<String, String> {
    let key = broker_identity_key(agent_dir)?;
    let mut raw = Vec::with_capacity(32);
    for pair in key.as_bytes().chunks(2) {
        raw.push(u8::from_str_radix(std::str::from_utf8(pair).map_err(|e| e.to_string())?, 16).map_err(|e| e.to_string())?);
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(&raw).map_err(|e| e.to_string())?;
    mac.update(format!("4|{operation}|{caller_key}|{}", target_hash.unwrap_or("")).as_bytes());
    Ok(crate::hex(&mac.finalize().into_bytes()))
}

/// 원본 `deriveLegacyIdentity`(v3): `HMAC-SHA256(key, "3|op|callerKey")`의 hex. `session.spawn`이 새 claim에 쓴다.
pub fn derive_legacy_identity(agent_dir: &Path, operation: &str, caller_key: &str) -> Result<String, String> {
    let key = broker_identity_key(agent_dir)?;
    let raw: Vec<u8> = key.as_bytes().chunks(2).map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap_or("0"), 16).unwrap_or(0)).collect();
    let mut mac = Hmac::<Sha256>::new_from_slice(&raw).map_err(|e| e.to_string())?;
    mac.update(format!("3|{operation}|{caller_key}").as_bytes());
    Ok(crate::hex(&mac.finalize().into_bytes()))
}

/// 기동 입력(검증을 마친 값).
pub struct Launch {
    pub operation: &'static str,
    pub id: String,
    pub cwd: PathBuf,
    pub root: PathBuf,
    /// `--resume`에 줄 기록 경로.
    pub session_path: Option<String>,
    pub session_identity: Option<Value>,
    /// `--fork`에 줄 원본 기록 경로와 정확한 분기 엔트리 id.
    pub source_session_path: Option<String>,
    pub source_session_id: Option<String>,
    pub source_entry_id: Option<String>,
    pub source_session_identity: Option<Value>,
    pub model_id: Option<String>,
    pub model_preset: Option<String>,
    /// 임시 세션(기록을 메모리에만 둔다). 만들기에서만 켠다.
    pub ephemeral: bool,
    /// `deferred`면 호스트가 `session_ready` 대신 `session_prepared`를 낸다(원본 `launch.readiness`). 만들기에서만 켠다.
    pub readiness_deferred: bool,
    /// 조정자 상태 폴더(원본 `coordinatorStateDir`): 호스트의 상태 파일은 `<폴더>/session-states/<id>.json`.
    pub coordinator_state_dir: Option<String>,
    pub coordinator_session_id: Option<String>,
    pub coordinator_session_branch: Option<String>,
    /// 조정자가 준 서명 비밀(PKCS#8 DER의 base64). 호스트 환경에만 가고 요청 JSON·응답·원장에는 들어가지 않는다.
    pub coordinator_signing_key: Option<String>,
    pub coordinator_key_id: Option<String>,
    pub deadlines: Deadlines,
}

struct Child_ {
    child: Child,
    stderr: Arc<Mutex<Vec<u8>>>,
    pid: u32,
    incarnation: String,
    marker: String,
}

fn fail(code: &str, message: impl AsRef<str>) -> Map<String, Value> {
    error_reply(code, message.as_ref())
}

/// 원본 `lifecycleChildDiagnostic`.
fn diagnostic(stage: &str, waiting_for: &str, child: &mut Child_) -> String {
    let status = child.child.try_wait().ok().flatten();
    let mut parts = vec![LIFECYCLE_DIAGNOSTIC_MARKER.to_string(), format!("stage={stage}"), format!("waiting_for={waiting_for}")];
    match status {
        Some(status) => {
            use std::os::unix::process::ExitStatusExt;
            parts.push("child=exited".into());
            parts.push(format!("pid={}", child.pid));
            parts.push(format!("exit={}", status.code().map_or("null".to_string(), |c| c.to_string())));
            parts.push(format!("signal={}", status.signal().map_or("none".to_string(), |s| s.to_string())));
        }
        None => {
            parts.push("child=alive".into());
            parts.push(format!("pid={}", child.pid));
            parts.push("exit=not_observed".into());
            parts.push("signal=not_observed".into());
        }
    }
    let tail = String::from_utf8_lossy(&child.stderr.lock().unwrap_or_else(|e| e.into_inner())).trim().to_string();
    parts.push(if tail.is_empty() { "stderr=none".into() } else { format!("stderr={}", Value::String(tail)) });
    parts.join(" ")
}

/// 호스트 실행 파일을 바꾸는 설정이 있는가. 원본은 `GJC_SDK_SESSION_COMMAND`(신뢰 환경), 이 구현의 시험 통로는 `GJC_SDK_HOST_EXECUTABLE`.
fn host_override_configured() -> bool {
    let set = |name: &str| std::env::var(name).ok().is_some_and(|v| !v.trim().is_empty());
    set("GJC_SDK_SESSION_COMMAND") || set("GJC_SDK_HOST_EXECUTABLE")
}

/// 임시 세션은 내장 호스트만 증명한다(원본 `command(broker, ephemeral=true)`). 바꾼 호스트면 거절 문구.
pub fn ephemeral_refusal() -> Option<&'static str> {
    host_override_configured().then_some("Error: Temporary sessions require the built-in session host; launch overrides are unsupported.")
}

/// `broker.status`의 `capabilities.ephemeralSessions`(원본 `supportsEphemeralSessions`).
pub fn supports_ephemeral() -> bool {
    ephemeral_refusal().is_none()
}

fn host_command(launch: &Launch, agent_dir: &Path, marker: &str, request: &str) -> Result<Command, String> {
    let exe = std::env::var("GJC_SDK_HOST_EXECUTABLE").ok().filter(|v| !v.is_empty()).map(PathBuf::from).map_or_else(std::env::current_exe, Ok).map_err(|e| format!("cannot locate the session host executable: {e}"))?;
    let mut command = Command::new(exe);
    command.arg("--mode").arg("host").arg("--host-form").arg("broker");
    match launch.operation {
        "session.resume" => {
            command.arg("--resume").arg(launch.session_path.as_deref().ok_or("resume requires a transcript path")?);
        }
        "session.fork" => {
            command.arg("--fork").arg(launch.source_session_path.as_deref().ok_or("fork requires a source transcript path")?);
        }
        _ => {}
    }
    // 모델 선택(`modelId`·`modelPreset`)은 인자가 아니라 수명 주기 요청에 실려 간다(원본 `lifecycleArgs`).
    command
        .current_dir(&launch.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0)
        .env("GJC_AGENT_DIR", agent_dir)
        .env("GJC_CODING_AGENT_DIR", agent_dir)
        .env("GJC_SESSION_ID", &launch.id)
        .env("GJC_STATE_ROOT", &launch.root)
        .env("GJC_LIFECYCLE_REQUEST_ID", marker)
        .env("GJC_SDK_LIFECYCLE_REQUEST", request);
    // 조정자 상관 환경(원본 7358-7383): 호스트의 상태 파일 경로는 세션 id가 띄울 때 정해지므로 브로커가 `<상태 폴더>/session-states/<id>.json`을 계산해 준다.
    if let Some(dir) = &launch.coordinator_state_dir {
        command.env("GJC_COORDINATOR_SESSION_STATE_FILE", Path::new(dir).join("session-states").join(format!("{}.json", launch.id)));
    }
    if let Some(id) = &launch.coordinator_session_id {
        command.env("GJC_COORDINATOR_SESSION_ID", id);
    }
    if let Some(branch) = &launch.coordinator_session_branch {
        command.env("GJC_COORDINATOR_SESSION_BRANCH", branch);
    }
    if let (Some(key), Some(key_id)) = (&launch.coordinator_signing_key, &launch.coordinator_key_id) {
        command.env("GJC_COORDINATOR_SIDECAR_SIGNATURE_REQUIRED", "true").env("GJC_COORDINATOR_SIDECAR_SIGNING_KEY", key).env("GJC_COORDINATOR_SIDECAR_KEY_ID", key_id);
    }
    Ok(command)
}

/// 호스트가 읽는 요청 JSON(원본 `SessionLifecycleLaunchRequest`의 이 구현이 쓰는 칸).
fn launch_request(launch: &Launch, marker: &str) -> String {
    let mut request = Map::new();
    request.insert("operation".into(), launch.operation.into());
    request.insert("sessionId".into(), launch.id.clone().into());
    request.insert("cwd".into(), launch.cwd.display().to_string().into());
    request.insert("stateRoot".into(), launch.root.display().to_string().into());
    request.insert("effectMarker".into(), marker.into());
    let d = launch.deadlines;
    request.insert("receivedAt".into(), d.received_at.into());
    request.insert("requestedReadinessTimeoutMs".into(), d.requested_readiness_timeout_ms.into());
    request.insert("semanticReadyDeadlineAt".into(), d.semantic_ready_deadline_at.into());
    request.insert("terminationStartDeadlineAt".into(), d.termination_start_deadline_at.into());
    request.insert("lifecycleCleanupDeadlineAt".into(), d.lifecycle_cleanup_deadline_at.into());
    // 키 순서는 원본 `request` 객체(lifecycle.ts 7298-7324)와 같다.
    let signed_target = launch.coordinator_state_dir.is_some() && launch.coordinator_key_id.is_some();
    if launch.ephemeral {
        request.insert("ephemeral".into(), true.into());
    }
    for (key, value) in [
        ("sourceSessionId", launch.source_session_id.clone().map(Value::from)),
        ("sourceSessionPath", launch.source_session_path.clone().map(Value::from)),
        ("sourceEntryId", launch.source_entry_id.clone().map(Value::from)),
        ("sourceSessionIdentity", launch.source_session_identity.clone()),
        ("sessionPath", launch.session_path.clone().map(Value::from)),
        ("sessionIdentity", launch.session_identity.clone()),
        ("modelPreset", launch.model_preset.clone().map(Value::from)),
        ("modelId", launch.model_id.clone().map(Value::from)),
        ("readiness", launch.readiness_deferred.then(|| Value::from("deferred"))),
        ("coordinatorStateDir", signed_target.then(|| launch.coordinator_state_dir.clone().map(Value::from)).flatten()),
        ("coordinatorSidecarKeyId", signed_target.then(|| launch.coordinator_key_id.clone().map(Value::from)).flatten()),
        ("coordinatorSessionId", launch.coordinator_session_id.clone().map(Value::from)),
        ("coordinatorSessionBranch", launch.coordinator_session_branch.clone().map(Value::from)),
    ] {
        if let Some(value) = value {
            request.insert(key.into(), value);
        }
    }
    Value::Object(request).to_string()
}

/// `session.spawn`이 기판에 넘기는 자식 호스트 기동 계약(원본 `SpawnChildHostLaunch`, `lifecycle.ts` 1691-1738): 셸 없는 argv와 자식 전용 환경.
pub(crate) struct SpawnChildLaunch {
    pub id: String,
    pub cwd: PathBuf,
    pub root: PathBuf,
    pub argv: Vec<String>,
    /// 브로커 프로세스 환경에서 `GJC_MASTER_CAPABILITY`만 뺀 것(원본 `inheritedEnv`).
    pub inherited_env: Vec<(String, String)>,
    pub env: Vec<(String, String)>,
    pub effect_marker: String,
    pub semantic_ready_deadline_at: i64,
}

/// 일반 `session.create`와 같은 호스트 기동 요청을 만들되 프로세스는 띄우지 않는다(원본 `prepareSpawnChildHostLaunch`).
pub(crate) fn prepare_spawn_child(broker: &Broker, cwd: &Path, model_id: Option<&str>, model_preset: Option<&str>) -> Result<SpawnChildLaunch, String> {
    let id = crate::ops_lifecycle::uuid_v4();
    let marker = crate::ops_lifecycle::uuid_v4();
    let root = cwd.join(".gjc").join("state");
    let deadlines = derive_deadlines(i64::try_from(now_ms()).unwrap_or(i64::MAX), DEFAULT_READINESS_TIMEOUT_MS).ok_or("readiness deadlines are invalid")?;
    let launch = Launch {
        operation: "session.create",
        id: id.clone(),
        cwd: cwd.to_path_buf(),
        root: root.clone(),
        session_path: None,
        session_identity: None,
        source_session_path: None,
        source_session_id: None,
        source_entry_id: None,
        source_session_identity: None,
        model_id: model_id.map(str::to_string),
        model_preset: model_preset.map(str::to_string),
        ephemeral: false,
        readiness_deferred: false,
        coordinator_state_dir: None,
        coordinator_session_id: None,
        coordinator_session_branch: None,
        coordinator_signing_key: None,
        coordinator_key_id: None,
        deadlines,
    };
    let request = launch_request(&launch, &marker);
    let command = host_command(&launch, &broker.settings.agent_dir, &marker, &request)?;
    let argv = std::iter::once(command.get_program().to_string_lossy().into_owned()).chain(command.get_args().map(|a| a.to_string_lossy().into_owned())).collect();
    let env = command.get_envs().filter_map(|(k, v)| v.map(|v| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()))).collect();
    let inherited_env = std::env::vars().filter(|(name, _)| name != "GJC_MASTER_CAPABILITY").collect();
    Ok(SpawnChildLaunch { id, cwd: cwd.to_path_buf(), root, argv, inherited_env, env, effect_marker: marker, semantic_ready_deadline_at: deadlines.semantic_ready_deadline_at })
}

pub(crate) fn write_spawn_effect_marker(root: &Path, id: &str, pid: u32, marker: &str, incarnation: &str) -> Result<(), String> {
    write_effect_marker(root, id, pid, marker, incarnation)
}

fn write_effect_marker(root: &Path, id: &str, pid: u32, marker: &str, incarnation: &str) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let directory = root.join("sdk");
    {
        use std::os::unix::fs::DirBuilderExt;
        // 호스트가 만드는 상태 폴더와 같은 권한(원본 0700).
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&directory).map_err(|e| e.to_string())?;
    }
    let temporary = directory.join(format!(".{id}.lifecycle.{}.tmp", crate::rand_hex(8)));
    let result = (|| -> std::io::Result<()> {
        let mut handle = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary)?;
        handle.write_all(effect_marker_json(pid, marker, incarnation).as_bytes())?;
        handle.sync_all()?;
        std::fs::rename(&temporary, marker_path(root, id))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map_err(|e| e.to_string())
}

fn alive(pid: u32, incarnation: &str) -> bool {
    process_incarnation(f64::from(pid)).is_some_and(|now| now == incarnation)
}

/// 자식을 끝낸다: 종료 시작 마감까지 기다린 뒤 SIGTERM, 정리 마감까지 SIGKILL. 죽은 것이 증명되면 참(원본 `terminateSpawnedChild`).
fn terminate(child: &mut Child_, launch: &Launch) -> bool {
    let pid = child.pid;
    let signal = |sig: i32| {
        // 프로세스 그룹을 이끄는 자식이라 그룹 전체에 보낸다.
        // SAFETY: 우리가 띄운 자식의 pid다. 음수 pid는 그 프로세스 그룹이다.
        unsafe { libc::kill(-(pid as i32), sig) };
        // SAFETY: 위와 같다. 그룹 지도자가 이미 사라졌을 때의 대비.
        unsafe { libc::kill(pid as i32, sig) };
    };
    let reaped = |child: &mut Child_| child.child.try_wait().ok().flatten().is_some() || !alive(child.pid, &child.incarnation);
    if !reaped(child) {
        signal(libc::SIGTERM);
        let until = Instant::now() + Duration::from_millis(1_500);
        while Instant::now() < until && !reaped(child) {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    if !reaped(child) {
        signal(libc::SIGKILL);
        let until = Instant::now() + Duration::from_millis(1_500);
        while Instant::now() < until && !reaped(child) {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let dead = reaped(child);
    if dead {
        let _ = child.child.wait();
        // 호스트가 정리하지 못하고 죽었다면 우리가 남긴 endpoint·표지를 지운다(pid가 이 자식인 것만).
        let endpoint = launch.root.join("sdk").join(format!("{}.json", launch.id));
        if read_endpoint_file(&endpoint).and_then(|f| serde_json::from_str::<Value>(&f.source).ok()).and_then(|v| v.get("pid").and_then(Value::as_u64)) == Some(u64::from(child.pid)) {
            let _ = std::fs::remove_file(&endpoint);
        }
        let _ = std::fs::remove_file(ready_marker_path(&launch.root, &launch.id));
        let _ = std::fs::remove_file(marker_path(&launch.root, &launch.id));
        remove_startup_commit(&launch.root, &launch.id);
    }
    dead
}

/// 진단 문구에서 조정자 서명 비밀을 가린다(원본 `sanitizeSdkStartupMessage(…, knownSecrets)`의 `lifecycleLaunchKnownSecrets` 몫).
fn redact(launch: &Launch, message: String) -> String {
    match launch.coordinator_signing_key.as_deref() {
        Some(secret) if !secret.is_empty() => message.replace(secret, "[redacted-secret]"),
        _ => message,
    }
}

/// 한 번 훑어 준비가 됐으면 결과를 돌려준다. 준비 안 됨은 `Ok(None)`.
fn ready_authority(broker: &Broker, launch: &Launch, child: &Child_) -> Result<Option<Value>, Map<String, Value>> {
    let path = launch.root.join("sdk").join(format!("{}.json", launch.id));
    let Some(file) = read_endpoint_file(&path) else { return Ok(None) };
    let Ok(Value::Object(endpoint)) = serde_json::from_str::<Value>(&file.source) else { return Ok(None) };
    if endpoint.get("sessionId").and_then(Value::as_str) != Some(launch.id.as_str()) || endpoint.get("pid").and_then(Value::as_u64) != Some(u64::from(child.pid)) || endpoint.get("stale") == Some(&Value::Bool(true)) {
        return Ok(None);
    }
    let Ok(list) = broker.index_list_blocking(true) else { return Ok(None) };
    let wanted_root = crate::git::resolve(&launch.root);
    let record = list.sessions.into_iter().find(|s| {
        s.session_id == launch.id
            && s.pid == f64::from(child.pid)
            && s.locator.get("stateRoot").and_then(Value::as_str).is_some_and(|r| crate::git::resolve(Path::new(r)) == wanted_root)
            && s.host_incarnation.as_ref().or(s.process_incarnation.as_ref()).and_then(Value::as_str) == Some(child.incarnation.as_str())
            && s.lifecycle_request_id.as_ref().and_then(Value::as_str) == Some(child.marker.as_str())
    });
    let Some(record) = record else { return Ok(None) };
    if !record.live || record.terminal || record.terminal_uncertain || record.ambiguous || !matches_indexed_file(&file, &record) {
        return Ok(None);
    }
    let (Some(incarnation), Some(url), Some(token)) = (endpoint_incarnation(&record), endpoint.get("url").and_then(Value::as_str), endpoint.get("token").and_then(Value::as_str)) else { return Ok(None) };
    if url.is_empty() || token.is_empty() {
        return Ok(None);
    }
    // 마지막 단계: 호스트가 `session_ready`를 링에 올렸는가(event_replay).
    let Ok(parsed) = Endpoint::from_value(&Value::Object(endpoint.clone())) else { return Ok(None) };
    if !ready_signal_published(&parsed, &launch.id, ready_signal(launch)) {
        return Ok(None);
    }
    let mut result = Map::new();
    result.insert("sessionId".into(), launch.id.clone().into());
    result.insert("cwd".into(), launch.cwd.display().to_string().into());
    result.insert("endpointGeneration".into(), gjc_sdk_state::index::js_integer(record.endpoint_generation));
    result.insert("endpointIncarnation".into(), incarnation.into());
    result.insert("pid".into(), json!(child.pid));
    result.insert("endpointMtimeMs".into(), record.endpoint_mtime_ms.clone().unwrap_or(Value::Null));
    result.insert("endpoint".into(), Value::Object(endpoint));
    // 공개 증거: 이 런타임에 닿은 부트스트랩 권한의 공개 id(비밀 키는 응답에 들어가지 않는다).
    if let Some(key_id) = &launch.coordinator_key_id {
        result.insert("coordinatorSidecarKeyId".into(), key_id.clone().into());
    }
    if launch.readiness_deferred {
        result.insert("readiness".into(), "prepared".into());
    }
    Ok(Some(Value::Object(result)))
}

/// 시작이 끝났다는 신호: 즉시 준비는 `session_ready`, 대기 준비는 `session_prepared`(원본 `waitForReady`의 `signal`).
fn ready_signal(launch: &Launch) -> &'static str {
    if launch.readiness_deferred { "session_prepared" } else { "session_ready" }
}

fn ready_signal_published(endpoint: &Endpoint, id: &str, signal: &str) -> bool {
    let Ok(mut client) = Client::connect(endpoint, &[], Duration::from_millis(1_500)) else { return false };
    let Ok(request) = client.request_replay(None, None) else { return false };
    let deadline = Instant::now() + Duration::from_millis(1_500);
    let mut found = false;
    while Instant::now() < deadline {
        let Ok(frame) = client.next_frame(Duration::from_millis(500)) else { break };
        if frame.get("type").and_then(Value::as_str) == Some("event_replay_result") && frame.get("id").and_then(Value::as_str) == Some(request.as_str()) {
            found = frame.get("events").and_then(Value::as_array).is_some_and(|events| events.iter().any(|e| e.get("name").and_then(Value::as_str) == Some(signal) && e.get("sessionId").and_then(Value::as_str) == Some(id)));
            break;
        }
    }
    client.close();
    found
}

/// 호스트를 띄우고 준비될 때까지 기다린다. 블로킹(호출자가 `spawn_blocking`으로 부른다).
pub fn start_host(broker: &Broker, launch: &Launch, ledger: &crate::ledger::Ledger, identity: &str) -> Result<Value, Map<String, Value>> {
    // 원본 `randomUUID()`: 효과 표지는 UUID v4 모양이다.
    let marker = crate::ops_lifecycle::uuid_v4();
    // 자식을 띄우기 전에 효과 시작을 적는다. 이 뒤에 끝이 안 적히고 죽으면 다음 열기가 `terminal_uncertain`으로 닫는다.
    let phase = |state: &str| {
        let mut fields = crate::ledger::Entry::new();
        fields.insert("intendedSessionId".into(), launch.id.clone().into());
        fields.insert("effectMarker".into(), marker.clone().into());
        ledger.transition(identity, state, fields).map(|_| ()).map_err(|e| fail("terminal_uncertain", format!("lifecycle ledger could not record {state}: {e}")))
    };
    phase("effect_started")?;
    let request = launch_request(launch, &marker);
    let mut command = host_command(launch, &broker.settings.agent_dir, &marker, &request).map_err(|m| fail("spawn_failed", m))?;
    let mut spawned = command.spawn().map_err(|e| fail("spawn_failed", format!("SDK internal process could not be started: {}", e.kind())))?;
    let pid = spawned.id();
    let stderr = Arc::new(Mutex::new(Vec::new()));
    if let Some(mut pipe) = spawned.stderr.take() {
        let sink = Arc::clone(&stderr);
        let label = launch.id.clone();
        std::thread::spawn(move || {
            let mut buffer = [0u8; 1024];
            while let Ok(n) = pipe.read(&mut buffer) {
                if n == 0 {
                    break;
                }
                let mut tail = sink.lock().unwrap_or_else(|e| e.into_inner());
                tail.extend_from_slice(&buffer[..n]);
                let excess = tail.len().saturating_sub(STDERR_TAIL_BYTES);
                tail.drain(..excess);
            }
            // 호스트가 끝났다: 남긴 마지막 stderr를 브로커 로그에 적는다(원본 `child-stderr` 로그 파일의 몫).
            let tail = String::from_utf8_lossy(&sink.lock().unwrap_or_else(|e| e.into_inner())).trim().to_string();
            if !tail.is_empty() {
                crate::log_warn(&format!("sdk broker: session host {label} stderr: {tail}"));
            }
        });
    }
    let incarnation = process_incarnation(f64::from(pid)).unwrap_or_default();
    let mut child = Child_ { child: spawned, stderr, pid, incarnation: incarnation.clone(), marker: marker.clone() };
    let finish = |child: &mut Child_, response: Map<String, Value>| -> Map<String, Value> {
        if terminate(child, launch) {
            response
        } else {
            fail("terminal_uncertain", redact(launch, format!("Session {} did not become ready and its spawned process could not be verified dead. {}", launch.id, diagnostic("readiness", ready_signal(launch), child))))
        }
    };
    if incarnation.is_empty() {
        return Err(finish(&mut child, fail("spawn_failed", "Spawned session host has no readable OS incarnation.")));
    }
    if let Err(e) = write_effect_marker(&launch.root, &launch.id, pid, &marker, &incarnation) {
        return Err(finish(&mut child, fail("spawn_failed", format!("Lifecycle effect marker could not be written: {e}"))));
    }
    if let Err(reply) = phase("awaiting_ready") {
        return Err(finish(&mut child, reply));
    }
    let semantic_deadline = launch.deadlines.semantic_ready_deadline_at;
    loop {
        match ready_authority(broker, launch, &child) {
            Ok(Some(result)) => {
                // 준비된 호스트는 브로커의 자식으로 계속 산다. 끝났을 때 좀비로 남아 "사라짐" 판정을 막지 않게 거둔다.
                let mut owned = child.child;
                std::thread::spawn(move || {
                    let _ = owned.wait();
                });
                return Ok(result);
            }
            Ok(None) => {}
            Err(reply) => return Err(finish(&mut child, reply)),
        }
        if child.child.try_wait().ok().flatten().is_some() {
            // 호스트가 남긴 시작 실패 영수증(원본 `readLifecycleFailureArtifact` → `exactCleanupProof` → 응답 조립)이 있고
            // 프로세스·endpoint·색인 등록이 모두 사라졌음을 확인하면, 진단 문구 대신 그 영수증으로 답한다.
            if let Some(evidence) = crate::startup_failure::read(&launch.root, &launch.id, &marker, pid, &child.incarnation) {
                crate::startup_failure::quarantine(&marker_path(&launch.root, &launch.id));
                let exited = terminate(&mut child, launch);
                let endpoint_removed = std::fs::symlink_metadata(launch.root.join("sdk").join(format!("{}.json", launch.id))).is_err();
                let registered = index_record(broker, &launch.id).ok().flatten().is_some_and(|r| r.lifecycle_request_id.as_ref().and_then(Value::as_str) == Some(marker.as_str()));
                if let Some(proof) = crate::startup_failure::cleanup_proof(&evidence, exited, endpoint_removed, registered) {
                    crate::startup_failure::quarantine(&evidence.path);
                    return Err(crate::startup_failure::failure_response(&evidence, proof));
                }
            }
            let message = format!("Session {} exited before registering readiness. {}.", launch.id, diagnostic("readiness", ready_signal(launch), &mut child));
            return Err(finish(&mut child, fail("spawn_failed", redact(launch, message))));
        }
        if i64::try_from(now_ms()).unwrap_or(i64::MAX) >= semantic_deadline {
            let message = format!("Session {} did not register an endpoint before the readiness timeout. {}.", launch.id, diagnostic("readiness", ready_signal(launch), &mut child));
            return Err(finish(&mut child, fail("readiness_timeout", redact(launch, message))));
        }
        std::thread::sleep(Duration::from_millis(POLL_MS));
    }
}

fn index_record(broker: &Broker, id: &str) -> Result<Option<gjc_sdk_state::index::IndexedSession>, Map<String, Value>> {
    broker.index_list_blocking(true).map(|list| list.sessions.into_iter().find(|s| s.session_id == id)).map_err(|_| fail("unavailable", "session index is unavailable"))
}

fn endpoint_removed(record: &gjc_sdk_state::index::IndexedSession) -> bool {
    let endpoint = Path::new(record.locator.get("stateRoot").and_then(Value::as_str).unwrap_or_default())
        .join("sdk")
        .join(format!("{}.json", record.session_id));
    std::fs::symlink_metadata(&endpoint).is_err()
}

fn gone(record: &gjc_sdk_state::index::IndexedSession) -> bool {
    let incarnation = record.host_incarnation.as_ref().or(record.process_incarnation.as_ref()).and_then(Value::as_str);
    let process_gone = incarnation.is_some_and(|i| !alive(record.pid as u32, i));
    process_gone && endpoint_removed(record)
}

/// 소유자가 제자리에서 세션을 닫았는지 확인한다(원본 #8161):
/// 소유자 프로세스 종료를 요구하지 않고 색인 해제와 endpoint 파일 제거만 확인한다.
fn owner_session_released(broker: &Broker, record: &gjc_sdk_state::index::IndexedSession) -> bool {
    if !endpoint_removed(record) {
        return false;
    }
    match index_record(broker, &record.session_id) {
        Ok(None) => true,
        Ok(Some(cur)) => {
            cur.terminal
                || !cur.live
                || cur.endpoint_generation != record.endpoint_generation
                || cur.pid != record.pid
        }
        Err(_) => false,
    }
}

fn close_refused(message: impl AsRef<str>, close_dispatched: bool) -> Map<String, Value> {
    let mut reply = Map::new();
    reply.insert("ok".into(), Value::Bool(false));
    reply.insert(
        "error".into(),
        json!({
            "code": "close_refused",
            "message": message.as_ref(),
            "details": {"closeDispatched": close_dispatched},
        }),
    );
    reply
}

/// `session.close` 실행 결과: 응답, 재시도 가능 여부(`ifIdle` busy), 유휴 종료 증명(spawn child 연계용).
pub(crate) struct CloseResult {
    pub reply: Map<String, Value>,
    pub retryable: bool,
    pub idle_host_exited: Option<gjc_sdk_state::index::IndexedSession>,
}

impl CloseResult {
    fn settled(reply: Map<String, Value>) -> Self {
        Self { reply, retryable: false, idle_host_exited: None }
    }
}

/// `session.close`(원본 7653-7885 + #7540 `ifIdle` + #8161 owner in-place close + #8213 `closeDispatched`).
pub(crate) fn close_session(
    broker: &Broker,
    id: &str,
    authority: &crate::ops_endpoint::EndpointAuthority,
    if_idle: bool,
) -> CloseResult {
    let Some(mut record) = (match index_record(broker, id) {
        Ok(r) => r,
        Err(reply) => return CloseResult::settled(reply),
    }) else {
        return CloseResult::settled(fail("not_found", "session is not indexed"));
    };
    if record.terminal_uncertain {
        return CloseResult::settled(fail("terminal_uncertain", "Session ownership is uncertain and cannot be closed safely."));
    }
    if record.ambiguous {
        return CloseResult::settled(fail("endpoint_stale", "Session authority is ambiguous and cannot be closed safely."));
    }
    if !record.live && !record.terminal {
        let _ = broker.checkpoint_heartbeats_blocking();
        record = match index_record(broker, id) {
            Ok(Some(r)) => r,
            Ok(None) => return CloseResult::settled(fail("not_found", "session is not indexed")),
            Err(reply) => return CloseResult::settled(reply),
        };
        if record.terminal_uncertain {
            return CloseResult::settled(fail("terminal_uncertain", "Session ownership is uncertain and cannot be closed safely."));
        }
        if record.ambiguous {
            return CloseResult::settled(fail("endpoint_stale", "Session authority is ambiguous and cannot be closed safely."));
        }
    }
    if !crate::ops_endpoint::matches_authority(&record, authority) {
        return CloseResult::settled(fail("endpoint_stale", "session endpoint is stale"));
    }
    let lifecycle_marker = record.lifecycle_request_id.as_ref().and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    let close_marker = record.close_capability.as_ref().and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    let owner_closes_in_place = lifecycle_marker.is_none() && close_marker.is_some();
    let capability = lifecycle_marker.or(close_marker);
    let incarnation = record.host_incarnation.as_ref().or(record.process_incarnation.as_ref()).and_then(Value::as_str).map(str::to_string);
    let pid = record.pid as u32;
    let mut note: Option<&str> = None;
    let mut used_signal = false;
    let mut close_dispatched = false;
    let reply = crate::ops_endpoint::read_endpoint_blocking(broker, &record, &crate::ops_endpoint::EndpointAuthority { generation: Some(record.endpoint_generation as u64), incarnation: None });
    if reply.get("ok") != Some(&Value::Bool(true)) {
        let code = reply.get("error").and_then(|e| e.get("code")).and_then(Value::as_str).unwrap_or_default();
        if code != "resource_gone" {
            return CloseResult::settled(reply);
        }
        if owner_closes_in_place {
            return CloseResult::settled(close_refused("Owner-routed session endpoint is unavailable; refusing to signal its process.", false));
        }
        if if_idle {
            return CloseResult::settled(close_refused("Session endpoint is unavailable; refusing forced teardown under ifIdle.", false));
        }
        used_signal = true;
    } else {
        let endpoint = reply.get("result").cloned().unwrap_or(Value::Null);
        let Ok(parsed) = Endpoint::from_value(&endpoint) else {
            return CloseResult::settled(close_refused("Session endpoint is malformed.", false));
        };
        match (&capability, Client::connect(&parsed, &[], Duration::from_secs(2))) {
            (Some(cap), Ok(mut client)) => {
                let mut payload = Map::new();
                payload.insert("__gjcBrokerCloseCapability".into(), json!(cap));
                if if_idle {
                    payload.insert("ifIdle".into(), Value::Bool(true));
                }
                close_dispatched = true;
                match client.control("session.close", Value::Object(payload), None, Duration::from_secs(5)) {
                    Ok(_) => {}
                    Err(gjc_sdk::SdkError::Rejected { code, message }) if if_idle && code == "busy" => {
                        return CloseResult { reply: fail("busy", message), retryable: true, idle_host_exited: None };
                    }
                    Err(gjc_sdk::SdkError::Rejected { code, .. }) if code == "operation_prohibited" => {
                        if owner_closes_in_place {
                            return CloseResult::settled(close_refused("Owner-routed session refused session.close; refusing to signal its process.", true));
                        }
                        if if_idle {
                            return CloseResult::settled(close_refused("Session host does not support ifIdle close; refusing forced teardown.", true));
                        }
                        used_signal = true;
                    }
                    Err(gjc_sdk::SdkError::Rejected { code, message }) => {
                        if code == "close_refused" {
                            return CloseResult::settled(close_refused(message, true));
                        }
                        return CloseResult::settled(fail(&code, message));
                    }
                    // 응답 없이 연결이 끊겼다: 호스트가 응답을 쓰기 전에 내려가는 중일 수 있다. 내려갔는지는 아래에서 확인한다.
                    Err(_) => {}
                }
            }
            (None, Ok(_)) => {
                if if_idle {
                    return CloseResult::settled(close_refused("Session has no broker close capability; refusing forced teardown under ifIdle.", false));
                }
                used_signal = true;
            }
            (_, Err(_)) => {
                if owner_closes_in_place {
                    return CloseResult::settled(close_refused("Owner-routed session endpoint could not be reached; refusing to signal its process.", false));
                }
                if if_idle {
                    return CloseResult::settled(close_refused("Session endpoint could not be reached; refusing forced teardown under ifIdle.", false));
                }
                used_signal = true;
            }
        }
    }

    // 다중 세션 소유자 제자리 닫기(#8161): 소유자 프로세스를 죽이지 않고 색인 해제와 endpoint 제거만 기다린다.
    if owner_closes_in_place {
        let until = Instant::now() + Duration::from_millis(OWNER_CLOSE_TIMEOUT_MS);
        let released = loop {
            if owner_session_released(broker, &record) {
                break true;
            }
            if Instant::now() >= until {
                break false;
            }
            std::thread::sleep(Duration::from_millis(POLL_MS));
        };
        if !released {
            return CloseResult::settled(fail("terminal_uncertain", "Owner-routed session did not unregister and remove its endpoint within the bounded close deadline."));
        }
        return CloseResult::settled(ok_reply(json!({"sessionId": id})));
    }

    let wait = |ms: u64| -> bool {
        let until = Instant::now() + Duration::from_millis(ms);
        loop {
            if gone(&record) {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(POLL_MS));
        }
    };
    let verified = |incarnation: &Option<String>| incarnation.as_deref().is_some_and(|i| alive(pid, i));
    let signal = |sig: i32| -> bool {
        // 이 신원의 프로세스가 아직 그 pid인지 확인한 뒤에만 보낸다(pid 재사용 방지).
        if !verified(&incarnation) {
            return false;
        }
        // SAFETY: 호스트 신원(pid + incarnation)을 방금 대조했다.
        unsafe { libc::kill(pid as i32, sig) == 0 }
    };
    if if_idle {
        // ifIdle 모드에서는 절대 SIGTERM/SIGKILL로 에스컬레이션하지 않는다(#7540).
        if !wait(CLOSE_TIMEOUT_MS) {
            return CloseResult::settled(fail("terminal_uncertain", "Session accepted ifIdle session.close but did not exit within the bounded deadline."));
        }
        return CloseResult {
            reply: ok_reply(json!({"sessionId": id})),
            retryable: false,
            idle_host_exited: Some(record),
        };
    }
    if used_signal && verified(&incarnation) {
        if !signal(libc::SIGTERM) {
            return CloseResult::settled(close_refused("Session endpoint is unavailable and its durable process identity could not be verified.", close_dispatched));
        }
        note = Some("Endpoint close was unreachable; sent SIGTERM to the durably identified session process.");
    }
    let mut closed = wait(CLOSE_TIMEOUT_MS);
    if !closed && !used_signal {
        if !signal(libc::SIGTERM) {
            return CloseResult::settled(fail("terminal_uncertain", "Session acknowledged session.close but its durable process identity could not be verified for shutdown escalation."));
        }
        note = Some("Session acknowledged session.close but graceful teardown did not complete within the bounded deadline; sent SIGTERM to the durably identified session process.");
        closed = wait(CLOSE_TIMEOUT_MS);
    }
    if !closed {
        if !signal(libc::SIGKILL) {
            return CloseResult::settled(fail("terminal_uncertain", "Session did not close after SIGTERM and its durable process identity could not be verified for SIGKILL."));
        }
        note = Some("Session teardown did not complete after SIGTERM within the bounded deadline; sent SIGKILL to the durably identified session process.");
        closed = wait(CLOSE_TIMEOUT_MS);
    }
    if !closed {
        return CloseResult::settled(fail("terminal_uncertain", "Session did not unregister, remove its endpoint, and exit after bounded shutdown escalation."));
    }
    let mut result = Map::new();
    result.insert("sessionId".into(), id.into());
    if let Some(note) = note {
        result.insert("note".into(), note.into());
    }
    CloseResult::settled(ok_reply(Value::Object(result)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 마감은_원본_공식과_정확히_같다() {
        let d = derive_deadlines(1_000_000, 10_000).unwrap();
        assert_eq!((d.semantic_ready_deadline_at, d.termination_start_deadline_at, d.lifecycle_cleanup_deadline_at), (1_008_000, 1_009_000, 1_010_000), "창 1000ms 공식이 어긋났습니다");
        let d = derive_deadlines(0, 4_000).unwrap();
        assert_eq!((d.semantic_ready_deadline_at, d.termination_start_deadline_at, d.lifecycle_cleanup_deadline_at), (2_000, 3_000, 4_000), "최소 준비 시간(4000ms)의 창은 1000ms여야 합니다");
        assert!(derive_deadlines(0, 3_999).is_none() && derive_deadlines(0, 60_001).is_none(), "범위 밖 준비 시간은 거절해야 합니다");
        assert!(has_valid_deadlines(1_000_000, 10_000, 1_008_000, 1_009_000, 1_010_000, 1_000_000), "정확한 마감 묶음은 통과해야 합니다");
        assert!(!has_valid_deadlines(1_000_000, 10_000, 1_008_001, 1_009_000, 1_010_000, 1_000_000), "한 칸이라도 어긋나면 거절해야 합니다");
        assert!(!has_valid_deadlines(1_006_000, 10_000, 1_014_000, 1_015_000, 1_016_000, 1_000_000), "5초를 넘게 미래인 receivedAt은 거절해야 합니다");
    }

    #[test]
    fn 효과_표지는_정규_json이고_신원은_열쇠가_정한다() {
        assert_eq!(effect_marker_json(7, "m", "i"), r#"{"effectMarker":"m","incarnation":"i","pid":7}"#, "효과 표지 키 순서가 정규 JSON이 아닙니다");
        let dir = tempfile::tempdir().unwrap();
        let a = derive_identity(dir.path(), "session.create", "k", None).unwrap();
        assert_eq!(a, derive_identity(dir.path(), "session.create", "k", None).unwrap(), "같은 입력은 같은 신원이어야 합니다");
        assert_ne!(a, derive_identity(dir.path(), "session.create", "k2", None).unwrap(), "열쇠가 다르면 신원이 달라야 합니다");
        assert_ne!(derive_identity(dir.path(), "session.close", "k", Some("t1")).unwrap(), derive_identity(dir.path(), "session.close", "k", Some("t2")).unwrap(), "대상 해시가 다르면 신원이 달라야 합니다");
        assert_eq!(a.len(), 64, "HMAC-SHA256 hex는 64자입니다");
    }

    #[test]
    fn startup_commit_and_launch_request_body_guard_work() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".gjc/state");
        write_startup_commit(&root, "s1", "marker-1", 42, "linux:42").unwrap();
        assert!(has_startup_commit(&root, "s1", "marker-1", 42, "linux:42"));
        assert!(!has_startup_commit(&root, "s1", "marker-2", 42, "linux:42"));
        assert!(!has_startup_commit(&root, "s1", "marker-1", 43, "linux:42"));
        // File name must NOT end with `.json` so endpoint scanners ignore it
        assert!(!startup_commit_path(&root, "s1").to_string_lossy().ends_with(".json"));
        remove_startup_commit(&root, "s1");
        assert!(!has_startup_commit(&root, "s1", "marker-1", 42, "linux:42"));

        assert!(parse_lifecycle_launch_request(r#"{"operation":"session.create","body":"nope"}"#).is_err());
        assert!(parse_lifecycle_launch_request(r#"{"operation":"session.fork","sourceEntryId":"e1"}"#).is_ok());
    }
}

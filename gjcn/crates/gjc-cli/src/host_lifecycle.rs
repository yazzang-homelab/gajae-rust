//! 브로커가 띄운 호스트의 수명 주기(원본 `commands/sdk.ts` `runSessionHost` 1-2·`readSessionLifecycleLaunchRequest`(lifecycle.ts 875-935)
//! ·`watchSessionHostBrokerLiveness`(sdk.ts 218-247)·`watchSessionHostClientAttachment`(sdk.ts 330-360)·`runtime-gate.ts` 닫기 권한).
//!
//! 브로커는 호스트를 `--mode host --host-form broker`로 띄우며 환경 변수 `GJC_SDK_LIFECYCLE_REQUEST`(요청 JSON)·`GJC_LIFECYCLE_REQUEST_ID`
//! (효과 표지)·`GJC_SESSION_ID`·`GJC_STATE_ROOT`를 준다. 이 모듈은 그 요청을 검증하고, 준비되면 준비 표지(`<root>/sdk/<id>.lifecycle.ready.json`)를
//! 게시하고, `session.close`의 닫기 권한을 확인하고, 브로커나 클라이언트가 오래 없으면 스스로 내려가게 하는 판정을 맡는다.
//! `lifecycleRequestId`를 색인 등록에 싣는 일은 `host_index.rs`가 같은 환경 변수로 이미 한다.
//!
//! 시작이 준비 전에 실패하면 `<id>.lifecycle.failure.<marker>.json` 영수증(`gjc_broker::startup_failure`)을 남기고 0이 아닌 코드로 끝난다.
//! 롤백은 준비 전 실패만 다루므로 언제나 완전(endpoint 세대 없음)이다(원본 `SdkStartupRollbackTracker`의 세부 추적은 옮기지 않았다).
//! 이식하지 않은 것: deferred 준비 성공 경로(`session_prepared`·`session_activate`; Slack 알림 대상이 없어 원본 문구로 시작을 거절한다)·MCP 서버 정의 전달·worktree 준비.
//! 조정자 서명은 `sidecar/signing.rs`, 임시 세션은 메모리 `SessionManager`다.

use std::future::Future;
use std::path::{Path, PathBuf};

use gjc_broker::lifecycle::{effect_marker_json, has_valid_deadlines, ready_marker_path};
use serde_json::Value;

/// 브로커가 끊긴 채 호스트가 버티는 시간(원본 `SESSION_HOST_BROKER_ABSENCE_GRACE_MS`).
pub(super) const BROKER_ABSENCE_GRACE_MS: u64 = 10 * 60_000;
const BROKER_POLL_MS: u64 = 15_000;
/// 붙었던 클라이언트가 모두 떠난 뒤 버티는 시간(원본 `SESSION_HOST_DETACHED_IDLE_GRACE_MS`).
pub(super) const DETACHED_IDLE_GRACE_MS: u64 = 30 * 60_000;
/// 첫 클라이언트를 기다리는 시간(원본 `SESSION_HOST_FIRST_ATTACH_GRACE_MS`).
pub(super) const FIRST_ATTACH_GRACE_MS: u64 = 60 * 60_000;
const ATTACH_POLL_MS: u64 = 30_000;
/// 브로커만 보내는 닫기 권한 필드(원본 `BROKER_RUNTIME_CLOSE_CAPABILITY_FIELD`).
pub(super) const CLOSE_CAPABILITY_FIELD: &str = "__gjcBrokerCloseCapability";
/// 브로커만 보내는 `session.revise` 실행 권한 필드(원본 `BROKER_RUNTIME_REVISE_CAPABILITY_FIELD`).
pub(super) const REVISE_CAPABILITY_FIELD: &str = "__gjcBrokerReviseCapability";
/// 사용자 수준 `APPEND_SYSTEM.md` 최대 읽기 크기(원본 `APPEND_SYSTEM_MAX_BYTES`, #8122).
#[allow(dead_code)] // Wave 3 `runtime.rs` hookup (#8122)
const APPEND_SYSTEM_MAX_BYTES: u64 = 512 * 1024;

/// 검증된 수명 주기 요청 중 호스트가 쓰는 부분.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Request {
    pub operation: String,
    pub session_id: String,
    pub cwd: PathBuf,
    pub state_root: PathBuf,
    pub effect_marker: Option<String>,
    pub semantic_ready_deadline_at: i64,
    pub source_session_path: Option<String>,
    pub source_entry_id: Option<String>,
    pub session_path: Option<String>,
    /// 임시 세션: 기록을 메모리에만 두고 색인 등록에 `ephemeral`을 싣는다(원본 `request.ephemeral === true`).
    pub ephemeral: bool,
    /// `readiness: "deferred"`(만들기에서만): `session_ready` 대신 `session_prepared`를 낸다.
    pub readiness_deferred: bool,
    /// 명시 모델(`provider/id[:단계]`)과 모델 프로필(원본 `lifecycleArgs`의 `model`·`mpreset`). 호스트 인자 대신 이것을 쓴다.
    pub model_id: Option<String>,
    pub model_preset: Option<String>,
}

fn safe_int(value: Option<&Value>) -> Option<i64> {
    let number = value?.as_f64()?;
    (number.fract() == 0.0 && number.abs() <= 9_007_199_254_740_991.0).then_some(number as i64)
}

fn canonical_session_id(value: &str) -> bool {
    let mut chars = value.chars();
    value.len() <= 128 && chars.next().is_some_and(|c| c.is_ascii_alphanumeric()) && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn transcript_identity(value: &Value) -> bool {
    let digits = |key: &str| value.get(key).and_then(Value::as_str).is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
    value.is_object()
        && digits("dev")
        && digits("ino")
        && digits("mtimeNs")
        && safe_int(value.get("size")).is_some_and(|n| n >= 0)
        && value.get("mtimeMs").and_then(Value::as_f64).is_some_and(|n| n.is_finite() && n >= 0.0)
        && value.get("sha256").and_then(Value::as_str).is_some_and(|s| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// 원본 `readSessionLifecycleLaunchRequest`: 모양과 마감 시각의 정확한 계약을 검사한다. 틀리면 `GJC_SDK_LIFECYCLE_REQUEST is invalid.`.
pub(super) fn read_request(raw: &str, now: i64) -> Result<Request, String> {
    const INVALID: &str = "GJC_SDK_LIFECYCLE_REQUEST is invalid.";
    let value: Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    let object = value.as_object().ok_or(INVALID)?;
    if object.contains_key("body") {
        return Err(INVALID.into());
    }
    let text = |key: &str| object.get(key).and_then(Value::as_str);
    let operation = text("operation").filter(|op| matches!(*op, "session.create" | "session.fork" | "session.resume")).ok_or(INVALID)?;
    let session_id = text("sessionId").filter(|id| canonical_session_id(id)).ok_or(INVALID)?;
    let cwd = text("cwd").filter(|c| !c.is_empty()).ok_or(INVALID)?;
    let state_root = text("stateRoot").filter(|c| !c.is_empty()).ok_or(INVALID)?;
    if Path::new(state_root) != Path::new(cwd).join(".gjc").join("state") {
        return Err(INVALID.into());
    }
    let effect_marker = match object.get("effectMarker") {
        None => None,
        Some(Value::String(marker)) if (1..=128).contains(&marker.len()) && marker.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) => Some(marker.clone()),
        Some(_) => return Err(INVALID.into()),
    };
    let received_at = safe_int(object.get("receivedAt")).ok_or(INVALID)?;
    let requested = safe_int(object.get("requestedReadinessTimeoutMs")).ok_or(INVALID)?;
    let semantic = safe_int(object.get("semanticReadyDeadlineAt")).ok_or(INVALID)?;
    let termination = safe_int(object.get("terminationStartDeadlineAt")).ok_or(INVALID)?;
    let cleanup = safe_int(object.get("lifecycleCleanupDeadlineAt")).ok_or(INVALID)?;
    if !has_valid_deadlines(received_at, requested, semantic, termination, cleanup, now) {
        return Err(INVALID.into());
    }
    // 이어받기·가르기는 기록 경로와 신원이 짝으로 와야 한다.
    let transcript = |path_key: &str, identity_key: &str| -> Result<Option<String>, String> {
        match (object.get(path_key), object.get(identity_key)) {
            (None, None) => Ok(None),
            (Some(Value::String(path)), Some(identity)) if !path.is_empty() && transcript_identity(identity) => Ok(Some(path.clone())),
            _ => Err(INVALID.into()),
        }
    };
    let session_path = transcript("sessionPath", "sessionIdentity")?;
    let source_session_path = transcript("sourceSessionPath", "sourceSessionIdentity")?;
    if operation == "session.resume" && session_path.is_none() {
        return Err(INVALID.into());
    }
    if operation == "session.fork" && (source_session_path.is_none() || text("sourceSessionId").is_none_or(|id| !canonical_session_id(id))) {
        return Err(INVALID.into());
    }
    let source_entry_id = match object.get("sourceEntryId") {
        None | Some(Value::Null) => None,
        Some(v) => {
            if operation != "session.fork" {
                return Err(INVALID.into());
            }
            let Some(entry_id) = gjc_sdk::revision::valid_revision_entry_id(v) else {
                return Err(INVALID.into());
            };
            Some(entry_id.to_string())
        }
    };
    // 원본 `readSessionLifecycleLaunchRequest`(lifecycle.ts 917-933): 대기 준비·임시·조정자 칸의 모양. 서명 키는 요청에 실리면 안 된다(환경으로만 온다).
    let readiness = match object.get("readiness") {
        None => None,
        Some(Value::String(r)) if matches!(r.as_str(), "immediate" | "deferred") => Some(r.as_str()),
        Some(_) => return Err(INVALID.into()),
    };
    if readiness == Some("deferred") && operation != "session.create" {
        return Err(INVALID.into());
    }
    if object.get("modelId").is_some_and(|v| v.as_str().is_none_or(|m| m.trim().is_empty())) || object.get("modelPreset").is_some_and(|v| v.as_str().is_none_or(str::is_empty)) {
        return Err(INVALID.into());
    }
    if object.get("ephemeral").is_some_and(|v| !v.is_boolean()) || object.contains_key("coordinatorSidecarSigningKey") {
        return Err(INVALID.into());
    }
    let state_dir = object.get("coordinatorStateDir");
    let key_id = object.get("coordinatorSidecarKeyId");
    let target_ok = (state_dir.is_none() && key_id.is_none())
        || (state_dir.and_then(Value::as_str).is_some_and(|d| !d.is_empty() && d.encode_utf16().count() <= 4096) && key_id.and_then(Value::as_str).is_some_and(|k| k.len() == 64 && k.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))));
    if !target_ok {
        return Err(INVALID.into());
    }
    if object.get("coordinatorSessionId").is_some_and(|v| !v.as_str().is_some_and(canonical_session_id)) || object.get("coordinatorSessionBranch").is_some_and(|v| !v.as_str().is_some_and(|b| b.encode_utf16().count() <= 512)) {
        return Err(INVALID.into());
    }
    if object.get("worktree").is_some_and(|w| !w.as_object().is_some_and(|w| w.get("enabled") == Some(&Value::Bool(true)) && w.get("name").is_none_or(|n| n.as_str().is_some_and(|n| !n.is_empty())))) {
        return Err(INVALID.into());
    }
    Ok(Request {
        ephemeral: object.get("ephemeral") == Some(&Value::Bool(true)),
        readiness_deferred: readiness == Some("deferred"),
        operation: operation.to_string(),
        session_id: session_id.to_string(),
        cwd: PathBuf::from(cwd),
        state_root: PathBuf::from(state_root),
        effect_marker,
        semantic_ready_deadline_at: semantic,
        source_session_path,
        source_entry_id,
        session_path,
        model_id: text("modelId").map(str::to_string),
        model_preset: text("modelPreset").map(str::to_string),
    })
}

/// 브로커가 발급한 요청이 임시 세션(`ephemeral: true`)을 가리키는가. 요청이 없거나 읽히지 않으면 아니다(원본 `request.ephemeral === true`).
pub(crate) fn requested_ephemeral() -> bool {
    std::env::var("GJC_SDK_LIFECYCLE_REQUEST").ok().and_then(|raw| serde_json::from_str::<Value>(&raw).ok()).is_some_and(|v| v.get("ephemeral") == Some(&Value::Bool(true)))
}

pub(super) fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// 이 호스트가 브로커에게서 받은 수명 주기 요청과 닫기 권한.
#[derive(Debug, Clone)]
pub(super) struct Lifecycle {
    request: Request,
}

impl Lifecycle {
    /// `--host-form broker`이고 `GJC_SDK_LIFECYCLE_REQUEST`가 있으면 요청을 읽어 검증한다. 요청이 없으면(ACP 링크가 띄운 호스트) `None`.
    /// 효과 표지·상태 폴더·cwd가 브로커가 발급한 요청과 어긋나면 오류(원본 `runSessionHost` 667-690).
    pub(super) fn from_env(host_broker: bool, cwd: &Path, now: i64) -> Result<Option<Lifecycle>, String> {
        if !host_broker {
            return Ok(None);
        }
        let Some(raw) = std::env::var("GJC_SDK_LIFECYCLE_REQUEST").ok().filter(|v| !v.is_empty()) else { return Ok(None) };
        let request = read_request(&raw, now)?;
        let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        if real(&request.cwd) != real(cwd) {
            return Err(format!("Lifecycle worktree mismatch: expected {}, got {}.", request.cwd.display(), cwd.display()));
        }
        if let Ok(root) = std::env::var("GJC_STATE_ROOT")
            && Path::new(&root) != request.state_root
        {
            return Err("Lifecycle state root does not match the broker-issued request.".into());
        }
        if let Some(marker) = &request.effect_marker
            && std::env::var("GJC_LIFECYCLE_REQUEST_ID").ok().as_deref() != Some(marker.as_str())
        {
            return Err("Lifecycle effect marker does not match the broker-issued request.".into());
        }
        Ok(Some(Lifecycle { request }))
    }

    /// 원본 `lifecycleArgs`: 모델 선택은 요청이 정한다(`--mpreset`·`--model`과 같은 차례로 적용된다).
    pub(super) fn model_selection(&self) -> (Option<String>, Option<String>) {
        (self.request.model_id.clone(), self.request.model_preset.clone())
    }

    /// 시작 실패 영수증을 남긴다(원본 `runSessionHost`의 `writeFailure`). 효과 표지가 없는 요청은 남기지 않는다.
    /// 준비 전 실패라 endpoint 세대는 없고 롤백은 완전하다. 쓰기에 실패해도 시작 오류 자체는 그대로 낸다.
    pub(super) fn write_failure(&self, reason: &str, message: &str, transcript: Option<Value>) {
        let Some(marker) = &self.request.effect_marker else { return };
        let Some(incarnation) = gjc_sdk_state::process::process_incarnation(f64::from(std::process::id())) else { return };
        if let Err(e) = gjc_broker::startup_failure::write(&self.request.state_root, &self.request.session_id, marker, std::process::id(), &incarnation, reason, message, None, transcript) {
            eprintln!("Warning: lifecycle startup failure receipt could not be written: {e}");
        }
    }

    /// `readiness: "deferred"` 요청인가.
    pub(super) fn deferred(&self) -> bool {
        self.request.readiness_deferred
    }

    /// 요청이 가리키는 세션 종류와 이 프로세스의 인자가 같은가. 이어받기·가르기는 인자가 요청의 기록 경로와 같아야 한다.
    pub(super) fn check_args(&self, resume: Option<&str>, fork: Option<&str>) -> Result<(), String> {
        let (want_resume, want_fork) = match self.request.operation.as_str() {
            "session.resume" => (self.request.session_path.as_deref(), None),
            "session.fork" => (None, self.request.source_session_path.as_deref()),
            _ => (None, None),
        };
        if resume != want_resume || fork != want_fork {
            return Err("Lifecycle request does not match the session host arguments.".into());
        }
        Ok(())
    }

    /// 시작 마감(`semanticReadyDeadlineAt`)이 지났는가. 지났으면 시작을 이어가지 않는다(원본 `runSessionHost`의 준비 마감 점검).
    pub(super) fn past_ready_deadline(&self, now: i64) -> bool {
        now >= self.request.semantic_ready_deadline_at
    }

    /// 준비 표지를 게시한다(원본 `writeSessionLifecycleReady`): endpoint와 `session_ready`가 모두 선 뒤에만 부른다.
    /// 효과 표지가 없는 요청은 표지를 쓰지 않는다. 임시 파일에 쓰고 이름을 바꿔 부분 파일이 보이지 않게 한다.
    pub(super) fn publish_ready(&self) -> Result<(), String> {
        let Some(marker) = &self.request.effect_marker else { return Ok(()) };
        let incarnation = gjc_sdk_state::process::process_incarnation(f64::from(std::process::id())).ok_or("Lifecycle child has no readable OS incarnation.")?;
        let directory = self.request.state_root.join("sdk");
        std::fs::create_dir_all(&directory).map_err(|e| format!("cannot create lifecycle directory: {e}"))?;
        write_ready_marker(&ready_marker_path(&self.request.state_root, &self.request.session_id), &directory, &effect_marker_json(std::process::id(), marker, &incarnation))
    }

    /// 단일 소유자 점유(`session_held`) 시작 실패 영수증을 남긴다(브로커가 `live_session` + `details.holder`로 매핑).
    #[allow(dead_code)]
    pub(super) fn write_session_held_failure(&self, message: &str, holder: Option<&gjc_sdk::client_controls::SessionHolder>) {
        let Some(marker) = &self.request.effect_marker else { return };
        let Some(incarnation) = gjc_sdk_state::process::process_incarnation(f64::from(std::process::id())) else { return };
        let details = match holder {
            Some(h) => serde_json::json!({"holder": h.to_value()}),
            None => serde_json::json!({}),
        };
        if let Err(e) = gjc_broker::startup_failure::write_with_code(
            &self.request.state_root,
            &self.request.session_id,
            marker,
            std::process::id(),
            &incarnation,
            "session_held",
            message,
            Some(gjc_broker::startup_failure::SDK_STARTUP_SESSION_HELD_CODE),
            Some(details),
            None,
            None,
        ) {
            eprintln!("Warning: lifecycle session_held failure receipt could not be written: {e}");
        }
    }

    /// 호스트가 시작 커밋 표지(`.lifecycle.committed`)를 게시한다(원본 `writeSessionLifecycleCommit`, #7964/#7977).
    pub(super) fn publish_commit(&self) -> Result<(), String> {
        let Some(marker) = &self.request.effect_marker else { return Ok(()) };
        let incarnation = gjc_sdk_state::process::process_incarnation(f64::from(std::process::id()))
            .ok_or("Lifecycle child has no readable OS incarnation.")?;
        gjc_broker::lifecycle::write_startup_commit(&self.request.state_root, &self.request.session_id, marker, std::process::id(), &incarnation)
    }

    /// 시작 커밋 표지를 회수한다(정상 종료·실패 롤백).
    pub(super) fn retract_commit(&self) {
        gjc_broker::lifecycle::remove_startup_commit(&self.request.state_root, &self.request.session_id);
    }

    /// 준비 표지를 지운다(정상 종료·실패 경로). 없으면 아무 일도 없다.
    pub(super) fn retract_ready(&self) {
        let _ = std::fs::remove_file(ready_marker_path(&self.request.state_root, &self.request.session_id));
        self.retract_commit();
    }
}

/// 준비 표지 게시. 원본 `writeSessionLifecycleReady`는 임시 파일에 쓰고, 목적지에 빈 자리표시 파일을 `O_EXCL`로 만든 뒤 네이티브 `exactReplacePath`로 바꾼다.
/// 그 뒤 옛 자리표시 파일은 지워지지 않고 비워진 채 `.gjc-exact-replace-destination-<자리표시 ino 16진>-<호스트 pid 16진>`(0600)로 남는다(원본 0.20.0 실측).
/// 같은 끝 상태를 위해 자리표시 파일에 그 이름의 하드 링크를 걸고 임시 파일을 목적지로 이름 바꾼다.
fn write_ready_marker(target: &Path, directory: &Path, contents: &str) -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let _ = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(target).ok().and_then(|placeholder| {
        let ino = placeholder.metadata().ok()?.ino();
        let name = directory.join(format!(".gjc-exact-replace-destination-{:x}-{:x}", ino, std::process::id()));
        std::fs::hard_link(target, name).ok()
    });
    write_marker(target, directory, contents)
}

fn write_marker(target: &Path, directory: &Path, contents: &str) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let temporary = directory.join(format!(".{}.{}.tmp", std::process::id(), target.file_name().and_then(|n| n.to_str()).unwrap_or("marker")));
    let written = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temporary, target)
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&temporary);
        return Err(format!("cannot publish lifecycle readiness: {e}"));
    }
    Ok(())
}

/// 이 호스트의 닫기 권한(원본 `hasBrokerRuntimeCloseCapability`):
/// 브로커가 띄운 수명 주기 호스트는 `GJC_LIFECYCLE_REQUEST_ID`, 멀티세션 소유자 프로세스 안에서 도는
/// 호스트는 자신이 색인에 게시한 `published_runtime_close_capability()`를 기대한다(#8161).
pub(super) fn close_capability(host_broker: bool) -> Option<String> {
    if host_broker
        && let Ok(marker) = std::env::var("GJC_LIFECYCLE_REQUEST_ID")
        && !marker.is_empty()
    {
        return Some(marker);
    }
    gjc_broker::runtime_close_capability::published_runtime_close_capability()
}

/// 이 호스트의 `session.revise` 실행 권한(원본 `hasBrokerRuntimeReviseCapability`):
/// 브로커가 띄운 수명 주기 호스트(`GJC_LIFECYCLE_REQUEST_ID`)만 허용한다.
pub(super) fn revise_capability(host_broker: bool) -> Option<String> {
    if !host_broker {
        return None;
    }
    std::env::var("GJC_LIFECYCLE_REQUEST_ID").ok().filter(|v| !v.is_empty())
}

/// `session.close` 입력이 가진 닫기 권한이 이 호스트의 것과 같은가(원본 `hasBrokerRuntimeCloseCapability`).
pub(super) fn close_authorized(expected: Option<&str>, input: Option<&serde_json::Map<String, Value>>) -> bool {
    let presented = input.and_then(|i| i.get(CLOSE_CAPABILITY_FIELD)).and_then(Value::as_str).filter(|v| !v.is_empty());
    matches!((expected, presented), (Some(expected), Some(presented)) if expected == presented)
}

/// `session.revise` 입력이 가진 개정 권한이 이 호스트의 것과 같은가(원본 `hasBrokerRuntimeReviseCapability`).
pub(super) fn revise_authorized(expected: Option<&str>, input: Option<&serde_json::Map<String, Value>>) -> bool {
    let presented = input.and_then(|i| i.get(REVISE_CAPABILITY_FIELD)).and_then(Value::as_str).filter(|v| !v.is_empty());
    matches!((expected, presented), (Some(expected), Some(presented)) if expected == presented)
}

/// 사용자 수준 `APPEND_SYSTEM.md` 일반 파일만 탐색한다(저장소 로컬 사본은 무시, #8122).
#[allow(dead_code)] // Wave 3 `runtime.rs` hookup (#8122)
pub(crate) fn discover_append_system_prompt_file(agent_dir: &Path) -> Option<PathBuf> {
    let candidate = agent_dir.join("APPEND_SYSTEM.md");
    let meta = std::fs::symlink_metadata(&candidate).ok()?;
    meta.is_file().then_some(candidate)
}

/// 사용자 수준 `APPEND_SYSTEM.md`를 심볼릭 링크 차단(`O_NOFOLLOW`)·크기 제한·시작 마감 내에서 읽는다(#8122).
#[allow(dead_code)] // Wave 3 `runtime.rs` hookup (#8122)
pub(crate) fn read_append_system_prompt_file(path: &Path, deadline_ms: Option<i64>) -> Option<String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    if deadline_ms.is_some_and(|d| now_ms() >= d) {
        return None;
    }
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > APPEND_SYSTEM_MAX_BYTES {
        return None;
    }
    let mut text = String::new();
    file.take(APPEND_SYSTEM_MAX_BYTES + 1).read_to_string(&mut text).ok()?;
    if text.len() as u64 > APPEND_SYSTEM_MAX_BYTES || deadline_ms.is_some_and(|d| now_ms() >= d) {
        return None;
    }
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// 브로커 게시의 신원(원본 `brokerPublicationIdentity`): `ownerId:pid:incarnation`. 쓸 신원이 없으면 `None`.
fn publication_identity(owner_id: &str, pid: u32, incarnation: &str) -> Option<String> {
    let parts = [owner_id.to_string(), pid.to_string(), incarnation.to_string()];
    parts.iter().any(|p| !p.is_empty()).then(|| parts.join(":"))
}

/// 지금 게시된 브로커의 신원. 읽을 수 없거나 게시가 없으면 `None`.
pub(super) fn read_broker_identity(agent_dir: &Path) -> Option<String> {
    let discovery = gjc_broker::discovery::read_discovery(agent_dir, gjc_broker::discovery::HEARTBEAT_TTL_MS).ok().flatten()?;
    publication_identity(&discovery.owner_id, discovery.pid, &discovery.incarnation)
}

/// 이 호스트를 띄운 브로커가 `grace_ms` 동안 보이지 않으면 끝난다(원본 `watchSessionHostBrokerLiveness`).
/// 첫 식별 가능한 게시가 이 호스트의 브로커로 고정된다. 다른 신원의 게시(교체된 브로커)는 이 호스트로 길을 낼 수 없으므로 부재로 센다.
#[cfg(test)]
pub(super) async fn watch_broker_liveness<R, S, SF>(read: R, now: impl Fn() -> u64, sleep: S, grace_ms: u64, poll_ms: u64)
where
    R: FnMut() -> Option<String>,
    S: Fn(u64) -> SF,
    SF: Future<Output = ()>,
{
    watch_broker_liveness_with_work_lease(read, || false, now, sleep, grace_ms, poll_ms).await;
}

/// 교체 브로커 감시 + 작업 임대 면제(#7998): 호스트가 진행 중 턴/작업 임대를 쥐고 있는 동안은
/// 브로커 교체로 인해 호스트를 중도 종료하지 않고 작업이 끝난 뒤부터 부재 유예 창을 다시 센다.
pub(super) async fn watch_broker_liveness_with_work_lease<R, W, S, SF>(
    mut read: R,
    mut has_work_lease: W,
    now: impl Fn() -> u64,
    sleep: S,
    grace_ms: u64,
    poll_ms: u64,
) where
    R: FnMut() -> Option<String>,
    W: FnMut() -> bool,
    S: Fn(u64) -> SF,
    SF: Future<Output = ()>,
{
    let mut absent_since: Option<u64> = None;
    let mut own: Option<String> = None;
    loop {
        let live = read();
        if has_work_lease() {
            if let Some(identity) = live {
                own.get_or_insert(identity);
            }
            absent_since = None;
            sleep(poll_ms).await;
            continue;
        }
        match live {
            Some(identity) if own.as_ref().is_none_or(|own| *own == identity) => {
                own.get_or_insert(identity);
                absent_since = None;
            }
            _ => {
                let since = *absent_since.get_or_insert_with(&now);
                if now().saturating_sub(since) >= grace_ms {
                    return;
                }
            }
        }
        sleep(poll_ms).await;
    }
}

/// 실제 시계로 도는 `watch_broker_liveness`.
#[allow(dead_code)]
pub(super) async fn broker_gone(agent_dir: PathBuf) {
    broker_gone_with_work_lease(agent_dir, || false).await;
}

/// 실제 시계로 도는 `watch_broker_liveness_with_work_lease`(#7998).
pub(super) async fn broker_gone_with_work_lease(agent_dir: PathBuf, has_work_lease: impl FnMut() -> bool) {
    let wall = || u64::try_from(now_ms()).unwrap_or(0);
    let read = move || read_broker_identity(&agent_dir);
    watch_broker_liveness_with_work_lease(read, has_work_lease, wall, |ms| tokio::time::sleep(std::time::Duration::from_millis(ms)), BROKER_ABSENCE_GRACE_MS, BROKER_POLL_MS).await;
}

/// 클라이언트가 이 호스트를 더는 찾지 않으면 끝난다(원본 `watchSessionHostClientAttachment`).
/// `attached`는 호스트가 아는 붙은 클라이언트 수(`None`이면 증거 없음), `working`은 세션 작업(진행 중 턴·줄 선 입력)이 있는가.
/// 한 번 붙은 뒤 0명(또는 증거 없음)이 유휴 한도, 한 번도 안 붙었으면 첫 접속 한도를 넘기면 끝난다. 작업이 있으면 두 창 모두 다시 시작한다.
pub(super) async fn watch_client_attachment<A, W, S, SF>(mut attached: A, mut working: W, now: impl Fn() -> u64, sleep: S, idle_grace_ms: u64, first_grace_ms: u64, poll_ms: u64)
where
    A: FnMut() -> Option<usize>,
    W: FnMut() -> bool,
    S: Fn(u64) -> SF,
    SF: Future<Output = ()>,
{
    let mut ever_attached = false;
    let mut detached_since: Option<u64> = None;
    let mut unattended_since = now();
    loop {
        let count = attached();
        if working() {
            unattended_since = now();
            detached_since = None;
        }
        if count.is_some_and(|n| n > 0) {
            ever_attached = true;
            detached_since = None;
        } else if ever_attached {
            let since = *detached_since.get_or_insert_with(&now);
            if now().saturating_sub(since) >= idle_grace_ms {
                return;
            }
        } else if now().saturating_sub(unattended_since) >= first_grace_ms {
            return;
        }
        sleep(poll_ms).await;
    }
}

/// 실제 시계로 도는 `watch_client_attachment`.
pub(super) async fn clients_gone(attached: impl FnMut() -> Option<usize>, working: impl FnMut() -> bool) {
    let wall = || u64::try_from(now_ms()).unwrap_or(0);
    watch_client_attachment(attached, working, wall, |ms| tokio::time::sleep(std::time::Duration::from_millis(ms)), DETACHED_IDLE_GRACE_MS, FIRST_ATTACH_GRACE_MS, ATTACH_POLL_MS).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::Cell;
    use std::rc::Rc;

    fn request(now: i64) -> Value {
        // deriveLifecycleDeadlines(now, 10_000): 창 = min(1000, max(500, 10000/4)) = 1000.
        let cleanup = now + 10_000;
        json!({"operation": "session.create", "sessionId": "abc", "cwd": "/w", "stateRoot": "/w/.gjc/state", "effectMarker": "m-1",
            "receivedAt": now, "requestedReadinessTimeoutMs": 10_000, "semanticReadyDeadlineAt": cleanup - 2000, "terminationStartDeadlineAt": cleanup - 1000, "lifecycleCleanupDeadlineAt": cleanup})
    }

    #[test]
    fn 요청은_정확한_마감_계약과_상태_폴더를_요구한다() {
        let now = 1_000_000;
        let ok = read_request(&request(now).to_string(), now).unwrap();
        assert_eq!((ok.operation.as_str(), ok.session_id.as_str(), ok.semantic_ready_deadline_at), ("session.create", "abc", now + 8_000), "정상 요청을 읽지 못했습니다");
        let mut bad = request(now);
        bad["semanticReadyDeadlineAt"] = json!(now + 7_999);
        assert_eq!(read_request(&bad.to_string(), now).unwrap_err(), "GJC_SDK_LIFECYCLE_REQUEST is invalid.", "어긋난 마감은 거절해야 합니다");
        let mut bad = request(now);
        bad["stateRoot"] = json!("/other");
        assert!(read_request(&bad.to_string(), now).is_err(), "기본 상태 폴더가 아니면 거절해야 합니다");
        let mut future = request(now + 6_000);
        future["effectMarker"] = json!("a b");
        assert!(read_request(&future.to_string(), now).is_err(), "효과 표지 문자 집합을 어기면 거절해야 합니다");
        assert!(read_request(&request(now + 6_000).to_string(), now).is_err(), "5초를 넘게 미래인 receivedAt은 거절해야 합니다");
    }

    #[test]
    fn 조정자_칸과_임시_대기_준비_칸은_원본_모양만_받는다() {
        let now = 1_000_000;
        let key_id = "c".repeat(64);
        let mut ok = request(now);
        ok["ephemeral"] = json!(true);
        ok["readiness"] = json!("deferred");
        ok["coordinatorStateDir"] = json!("/ns");
        ok["coordinatorSidecarKeyId"] = json!(key_id);
        ok["coordinatorSessionId"] = json!("coord-1");
        ok["coordinatorSessionBranch"] = json!("feature/x");
        let read = read_request(&ok.to_string(), now).unwrap();
        assert_eq!((read.ephemeral, read.readiness_deferred), (true, true), "임시·대기 준비 칸을 읽어야 합니다");
        for (field, value) in [
            ("ephemeral", json!("yes")),
            ("readiness", json!("later")),
            ("coordinatorSidecarSigningKey", json!("k")),
            ("coordinatorSidecarKeyId", json!("XYZ")),
            ("coordinatorStateDir", json!("")),
            ("coordinatorSessionId", json!("bad id")),
            ("coordinatorSessionBranch", json!("b".repeat(513))),
            ("worktree", json!({"enabled": false})),
        ] {
            let mut bad = request(now);
            bad["coordinatorStateDir"] = json!("/ns");
            bad["coordinatorSidecarKeyId"] = json!("c".repeat(64));
            bad[field] = value;
            assert!(read_request(&bad.to_string(), now).is_err(), "{field}가 틀리면 거절해야 합니다");
        }
        let mut lone = request(now);
        lone["coordinatorSidecarKeyId"] = json!("c".repeat(64));
        assert!(read_request(&lone.to_string(), now).is_err(), "상태 폴더 없이 검증자 id만 오면 거절해야 합니다");
        let mut resume = request(now);
        resume["operation"] = json!("session.resume");
        resume["readiness"] = json!("deferred");
        assert!(read_request(&resume.to_string(), now).is_err(), "대기 준비는 만들기에서만 됩니다");
    }

    #[test]
    fn 이어받기와_가르기는_기록_권한이_짝으로_와야_한다() {
        let now = 1_000_000;
        let mut resume = request(now);
        resume["operation"] = json!("session.resume");
        assert!(read_request(&resume.to_string(), now).is_err(), "resume에 sessionPath가 없으면 거절해야 합니다");
        let identity = json!({"dev": "1", "ino": "2", "size": 3, "mtimeMs": 4.5, "mtimeNs": "5", "sha256": "a".repeat(64)});
        resume["sessionPath"] = json!("/w/s.jsonl");
        assert!(read_request(&resume.to_string(), now).is_err(), "신원 없는 경로는 거절해야 합니다");
        resume["sessionIdentity"] = identity;
        assert_eq!(read_request(&resume.to_string(), now).unwrap().session_path.as_deref(), Some("/w/s.jsonl"), "경로와 신원이 짝이면 받아야 합니다");
    }

    #[test]
    fn 닫기_권한은_같은_표지만_인정한다() {
        let input = json!({CLOSE_CAPABILITY_FIELD: "m-1"});
        assert!(close_authorized(Some("m-1"), input.as_object()), "같은 표지는 인정해야 합니다");
        assert!(!close_authorized(Some("m-2"), input.as_object()), "다른 표지는 거절해야 합니다");
        assert!(!close_authorized(None, input.as_object()), "브로커가 띄우지 않은 호스트는 닫기 권한이 없어야 합니다");
        assert!(!close_authorized(Some("m-1"), json!({}).as_object()), "표지가 없으면 거절해야 합니다");
    }

    fn clock() -> (Rc<Cell<u64>>, impl Fn() -> u64, impl Fn(u64) -> std::future::Ready<()>) {
        let t = Rc::new(Cell::new(0u64));
        let (a, b) = (t.clone(), t.clone());
        (t, move || a.get(), move |ms| {
            b.set(b.get() + ms);
            std::future::ready(())
        })
    }

    #[tokio::test]
    async fn 브로커가_10분_없으면_내려가고_돌아오면_창이_다시_열린다() {
        let (t, now, sleep) = clock();
        let polls = Cell::new(0u32);
        // 처음 3번은 같은 브로커, 이후 사라짐.
        let read = || {
            polls.set(polls.get() + 1);
            (polls.get() <= 3).then(|| "o:1:i".to_string())
        };
        watch_broker_liveness(read, &now, sleep, BROKER_ABSENCE_GRACE_MS, BROKER_POLL_MS).await;
        let first_gone_at = 3 * BROKER_POLL_MS;
        assert!(t.get() >= first_gone_at + BROKER_ABSENCE_GRACE_MS, "부재 한도 전에 내려가면 안 됩니다: {}", t.get());
        assert!(t.get() < first_gone_at + BROKER_ABSENCE_GRACE_MS + 2 * BROKER_POLL_MS, "부재 한도 뒤에는 곧 내려가야 합니다: {}", t.get());
    }

    #[tokio::test]
    async fn 교체된_브로커는_부재로_센다() {
        let (t, now, sleep) = clock();
        let polls = Cell::new(0u32);
        let read = || {
            polls.set(polls.get() + 1);
            Some(if polls.get() == 1 { "o:1:i".to_string() } else { "o2:9:j".to_string() })
        };
        watch_broker_liveness(read, &now, sleep, BROKER_ABSENCE_GRACE_MS, BROKER_POLL_MS).await;
        assert!(t.get() >= BROKER_ABSENCE_GRACE_MS, "교체된 브로커 게시만 보여도 한도 뒤에는 내려가야 합니다: {}", t.get());
    }

    #[tokio::test]
    async fn 첫_접속_60분과_분리_30분과_작업_중_연장() {
        // 한 번도 안 붙음 → 60분.
        let (t, now, sleep) = clock();
        watch_client_attachment(|| Some(0), || false, &now, sleep, DETACHED_IDLE_GRACE_MS, FIRST_ATTACH_GRACE_MS, ATTACH_POLL_MS).await;
        assert!((FIRST_ATTACH_GRACE_MS..FIRST_ATTACH_GRACE_MS + ATTACH_POLL_MS).contains(&t.get()), "첫 접속 한도가 어긋났습니다: {}", t.get());
        // 한 번 붙은 뒤 0명 → 30분.
        let (t, now, sleep) = clock();
        let polls = Cell::new(0u32);
        let attached = || {
            polls.set(polls.get() + 1);
            Some(usize::from(polls.get() == 1))
        };
        watch_client_attachment(attached, || false, &now, sleep, DETACHED_IDLE_GRACE_MS, FIRST_ATTACH_GRACE_MS, ATTACH_POLL_MS).await;
        assert!((DETACHED_IDLE_GRACE_MS..DETACHED_IDLE_GRACE_MS + 2 * ATTACH_POLL_MS).contains(&t.get()), "분리 한도가 어긋났습니다: {}", t.get());
        // 작업 중이면 두 창이 계속 다시 시작한다: 3시간 동안 작업이 있으면 끝나지 않고, 멈춘 뒤 60분에 끝난다.
        let (t, now, sleep) = clock();
        let work_until = 3 * 3_600_000u64;
        let tc = t.clone();
        watch_client_attachment(|| None, || tc.get() < work_until, &now, sleep, DETACHED_IDLE_GRACE_MS, FIRST_ATTACH_GRACE_MS, ATTACH_POLL_MS).await;
        // 마지막 작업 관측은 멈추기 한 번(조사 간격) 전일 수 있다.
        assert!(t.get() >= work_until + FIRST_ATTACH_GRACE_MS - ATTACH_POLL_MS, "작업 중에는 끝나면 안 됩니다: {}", t.get());
    }

    #[test]
    fn 준비_표지는_비워진_자리표시_파일을_이름을_붙여_남긴다() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("s.lifecycle.ready.json");
        write_ready_marker(&target, dir.path(), r#"{"pid":1}"#).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), r#"{"pid":1}"#);
        let kept: Vec<_> = std::fs::read_dir(dir.path()).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with(".gjc-exact-replace-destination-")).collect();
        assert_eq!(kept.len(), 1, "자리표시 파일이 하나 남아야 합니다");
        let name = kept[0].file_name().to_string_lossy().into_owned();
        assert!(name.ends_with(&format!("-{:x}", std::process::id())), "이름 끝은 호스트 pid 16진수입니다: {name}");
        let meta = kept[0].metadata().unwrap();
        assert_eq!((meta.len(), meta.permissions().mode() & 0o777), (0, 0o600));
    }

    #[test]
    fn body_rejected_and_fork_source_entry_id_and_append_system_prompt_work() {
        let now = 1_000_000;
        let mut bad_body = request(now);
        bad_body["body"] = json!("not allowed");
        assert!(read_request(&bad_body.to_string(), now).is_err());

        let identity = json!({"dev": "1", "ino": "2", "size": 3, "mtimeMs": 4.5, "mtimeNs": "5", "sha256": "a".repeat(64)});
        let mut fork = request(now);
        fork["operation"] = json!("session.fork");
        fork["sourceSessionId"] = json!("src-1");
        fork["sourceSessionPath"] = json!("/w/src.jsonl");
        fork["sourceSessionIdentity"] = identity;
        fork["sourceEntryId"] = json!("entry-42");
        let parsed = read_request(&fork.to_string(), now).unwrap();
        assert_eq!(parsed.source_entry_id.as_deref(), Some("entry-42"));

        let mut bad_source_on_create = request(now);
        bad_source_on_create["sourceEntryId"] = json!("entry-42");
        assert!(read_request(&bad_source_on_create.to_string(), now).is_err());

        // APPEND_SYSTEM.md regular-file only (#8122)
        let dir = tempfile::tempdir().unwrap();
        assert!(discover_append_system_prompt_file(dir.path()).is_none());
        let file = dir.path().join("APPEND_SYSTEM.md");
        std::fs::write(&file, "  extra system note  \n").unwrap();
        let found = discover_append_system_prompt_file(dir.path()).unwrap();
        assert_eq!(read_append_system_prompt_file(&found, Some(now_ms() + 60_000)).as_deref(), Some("extra system note"));
        assert!(read_append_system_prompt_file(&found, Some(1)).is_none(), "past cutoff returns None");
    }

    #[tokio::test]
    async fn work_lease_exempts_host_from_replacement_broker_shutdown() {
        let (t, now, sleep) = clock();
        let polls = Cell::new(0u32);
        let tc = t.clone();
        let work_until = 2 * BROKER_ABSENCE_GRACE_MS;
        let read = || {
            polls.set(polls.get() + 1);
            Some(if polls.get() == 1 { "o:1:i".to_string() } else { "o2:9:j".to_string() })
        };
        watch_broker_liveness_with_work_lease(read, || tc.get() < work_until, &now, sleep, BROKER_ABSENCE_GRACE_MS, BROKER_POLL_MS).await;
        assert!(t.get() >= work_until + BROKER_ABSENCE_GRACE_MS, "must wait until work lease clears + grace: {}", t.get());
    }
}

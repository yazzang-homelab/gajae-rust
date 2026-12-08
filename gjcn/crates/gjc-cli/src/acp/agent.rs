//! ACP 메서드 처리. 원본 `AcpAgent`(`acp-agent.ts`)의 이식이다.

use super::{
    broker::{self, Broker, BrokerError, SavedSessionResolution, SessionListCursors, SessionMetadata},
    invalid_params,
    link::{self, Endpoint, HostError, HostLink, Inbound},
    mapper, prompt,
    rpc::{Out, RpcError},
    session::{
        self, AdmissionReservation, CONTROL_TURN_OPERATIONS, Lifecycle, Session, Terminal, TurnResultVerdict,
        classify_turn_result, failure_wire, iso_now, normalize_permission_outcome, uncertain_prompt_message,
    },
    state,
};
use crate::args::Args;
use gjc_session::Paths;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::{mpsc::UnboundedReceiver, oneshot, watch};

/// 응답을 쓴 뒤에 이어서 낼 일.
pub enum After {
    /// 새·불러온 세션: 쓸 수 있는 명령 목록과 쉬는 중 알림(원본 `#scheduleBootstrap`).
    Bootstrap(String),
    /// 프롬프트가 끝났다. 참이면 정상 종료(원본 `#emitEndOfTurnUpdates`), 거짓이면 쉬는 중만 알린다.
    TurnEnd(String, bool),
}

type PromptFuture<'a> = Pin<Box<dyn Future<Output = (Result<Value, RpcError>, Option<After>)> + Send + 'a>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CatalogMode {
    Model,
    Preset,
}

#[derive(Clone)]
struct SessionStateCatalog {
    mode: CatalogMode,
    model_catalog: Value,
    active_providers: Option<HashSet<String>>,
}

/// 붙기 실패의 영구/일시 분류(`d00a755926`).
enum AttachError {
    SavedSessionUnavailable { id: String, omission_reason: Option<String> },
    ScopeConflict(String),
    Other(RpcError),
}

impl AttachError {
    fn is_permanent(&self) -> bool {
        match self {
            AttachError::SavedSessionUnavailable { omission_reason, .. } => {
                SavedSessionResolution::is_gone(omission_reason.as_deref())
            }
            AttachError::ScopeConflict(_) => true,
            AttachError::Other(_) => false,
        }
    }

    fn into_rpc(self) -> RpcError {
        match self {
            AttachError::SavedSessionUnavailable { id, .. } => {
                RpcError::adapter("not_found", format!("Saved ACP session does not exist: {id}"))
            }
            AttachError::ScopeConflict(message) => RpcError::adapter("conflict", message),
            AttachError::Other(err) => err,
        }
    }
}

enum AdmittedPoll {
    Continue,
    Settled((Result<Value, RpcError>, Option<After>)),
}

struct TeardownGuard {
    agent: Arc<Agent>,
    id: String,
}

impl Drop for TeardownGuard {
    fn drop(&mut self) {
        lock(&self.agent.tearing_down).remove(&self.id);
    }
}

struct AdmissionGuard {
    session: Arc<Session>,
    reservation_id: u64,
    armed: bool,
}

impl AdmissionGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        if self.armed {
            let mut st = self.session.lock();
            if st.pending_prompt_admission.as_ref().is_some_and(|r| r.id == self.reservation_id) {
                st.pending_prompt_admission = None;
            }
        }
    }
}

struct ReattachGuard {
    agent: Arc<Agent>,
    id: String,
    done_tx: Option<watch::Sender<bool>>,
}

impl Drop for ReattachGuard {
    fn drop(&mut self) {
        lock(&self.agent.reattaching_sessions).remove(&self.id);
        if let Some(tx) = self.done_tx.take() {
            let _ = tx.send(true);
        }
    }
}

struct ControlTurnGuard {
    session: Arc<Session>,
    settled: bool,
}

impl ControlTurnGuard {
    fn settle(mut self, result: Option<&Value>) {
        self.settled = true;
        self.session.settle_control_turn_submission(result);
    }
}

impl Drop for ControlTurnGuard {
    fn drop(&mut self) {
        if !self.settled {
            self.session.settle_control_turn_submission(None);
        }
    }
}

pub struct Agent {
    out: Arc<Out>,
    paths: Paths,
    /// 호스트 자식에 넘기는 인자(모델·프리셋 등 시작 옵션).
    extra: Vec<String>,
    /// 시작 옵션 `--mpreset`(있으면 프리셋 모드).
    startup_model_preset: Option<String>,
    /// 브로커 길을 쓰지 않는가. 브로커가 호스트에 못 넘기는 시작 옵션(`--session-dir`)이 있으면 참이다.
    direct_only: bool,
    broker: Broker,
    caps: Mutex<Value>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    known_session_cwds: Mutex<HashMap<String, PathBuf>>,
    known_session_metadata: Mutex<HashMap<String, SessionMetadata>>,
    owned_session_ids: Mutex<HashSet<String>>,
    ephemeral_session_ids: Mutex<HashSet<String>>,
    /// 호스트 연결이 끊겨 복구하지 못한 세션의 형식화된 오류(`session_closed`·`ephemeral_session_unrecoverable`, #7867).
    unrecoverable_sessions: Mutex<HashMap<String, RpcError>>,
    /// 진행 중인 재부착 작업(요청이 `not_found`로 경쟁하지 않고 기다린다, #7867 / step 6).
    reattaching_sessions: Mutex<HashMap<String, watch::Receiver<bool>>>,
    /// 세션별 수명 세대(닫기/삭제가 제자리 재부착을 이기게 한다, `755f4a3bcf`·`ca269fb154`).
    session_epochs: Mutex<HashMap<String, u64>>,
    /// 닫기/삭제가 시작된 세션 집합(세대가 오르기 전에도 복구 보고를 건너뛴다, `a85ef6fcc9`).
    tearing_down: Mutex<HashSet<String>>,
    /// `session/list` 불변 스냅숏 커서 저장소(#7728).
    list_cursors: Mutex<SessionListCursors>,
    disposed: AtomicBool,
    next_admission_id: AtomicU64,
    /// `admitted` 상태의 프롬프트가 프레임 무활동 시 `turn.result`를 다시 읽는 주기(#7867).
    admission_recheck_interval: Duration,
}

/// 이식 대상 원본(gajae-code TS)의 버전. 호스트 모드와 같은 값을 알린다.
const ORIGINAL_VERSION: &str = "0.20.0";
const READY_TIMEOUT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(60);
/// `admitted` 상태 또는 ack 지연 시 `turn.result`를 다시 조회하는 기본 간격(#7867).
const ADMISSION_RECHECK_INTERVAL: Duration = Duration::from_secs(30);
/// 복구 중 `turn.result` 조회 한 번의 제한 시간.
const STATUS_QUERY_TIMEOUT: Duration = Duration::from_secs(5);

/// 원본 `MAX_PROMPT_FRAME_BYTES`(`acp-agent.ts` 116)·`PROMPT_FRAME_ID_PLACEHOLDER`(122)·`MAX_STAGED_PROMPT_IMAGES`(`utils/image-limits.ts`)·
/// `MAX_IMAGE_INPUT_BYTES`·`MAX_PROMPT_IMAGE_CHUNK_BYTES`.
const MAX_PROMPT_FRAME_BYTES: usize = 256 * 1024;
const PROMPT_FRAME_ID_PLACEHOLDER: &str = "00000000-0000-4000-8000-000000000000";
const MAX_STAGED_PROMPT_IMAGES: usize = 16;
const MAX_IMAGE_INPUT_BYTES: usize = 20 * 1024 * 1024;
const MAX_PROMPT_IMAGE_CHUNK_BYTES: usize = 96 * 1024;

fn images_json(images: &[(String, String)]) -> Vec<Value> {
    images.iter().map(|(data, mime)| json!({"data": data, "mimeType": mime})).collect()
}

/// 원본 `promptFrameBytes`: 호스트가 실제로 받는 프레임(`{type, operation, input + clientRef, id}`, 스킬이면 `confirm:false`도)의 바이트.
fn prompt_frame_bytes(input: &Value, client_ref: &str, skill: bool) -> usize {
    let mut input = input.clone();
    input["clientRef"] = json!(client_ref);
    let mut frame = json!({"type": "control_request", "operation": if skill { "skill.invoke" } else { "turn.prompt" }, "input": input});
    if skill {
        frame["confirm"] = json!(false);
    }
    frame["id"] = json!(PROMPT_FRAME_ID_PLACEHOLDER);
    serde_json::to_string(&frame).map_or(0, |text| text.len())
}

/// 원본 `AcpSdkAdapter.stagePromptImage`(`sdk/acp/adapter.ts` 488–530): `turn.image.begin` → 96 KiB씩 `append` → `finish`. 올린 id를 돌려준다.
async fn stage_image(session: &Arc<Session>, data: &str, mime: &str, batch_id: &str) -> Result<String, RpcError> {
    use base64::Engine;
    use sha2::{Digest, Sha256};
    // 풀지 않고 크기를 어림한다(Node `Buffer.byteLength(_, "base64")`: 길이 × 3 / 4에서 채움 문자를 뺀다).
    let padding = data.bytes().rev().take(2).take_while(|b| *b == b'=').count();
    if (data.len() * 3 / 4).saturating_sub(padding) > MAX_IMAGE_INPUT_BYTES {
        return Err(RpcError::adapter("invalid_input", format!("Image exceeds the {} MiB size limit.", MAX_IMAGE_INPUT_BYTES / 1024 / 1024)));
    }
    // Node의 `Buffer.from(_, "base64")`처럼 느슨하게 푼다(모르는 글자는 건너뛰고 채움은 선택).
    let cleaned: String = data.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/')).collect();
    let bytes = base64::engine::general_purpose::STANDARD_NO_PAD.decode(cleaned.trim_end_matches('=')).unwrap_or_default();
    let digest = Sha256::digest(&bytes).iter().fold(String::new(), |mut acc, b| {
        acc.push_str(&format!("{b:02x}"));
        acc
    });
    let begun = session.link.control("turn.image.begin", json!({"mimeType": mime, "byteLength": bytes.len(), "sha256": digest, "batchId": batch_id})).await.map_err(host_error)?;
    let Some(image_id) = begun.get("id").and_then(Value::as_str).filter(|i| !i.is_empty()).map(str::to_string) else {
        return Err(RpcError::adapter("invalid_response", "SDK turn.image.begin returned no upload ID."));
    };
    let uploaded = async {
        for (sequence, chunk) in bytes.chunks(MAX_PROMPT_IMAGE_CHUNK_BYTES).enumerate() {
            session.link.control("turn.image.append", json!({"id": image_id, "sequence": sequence, "data": base64::engine::general_purpose::STANDARD.encode(chunk)})).await?;
        }
        session.link.control("turn.image.finish", json!({"id": image_id})).await
    }
    .await;
    if let Err(error) = uploaded {
        discard_images(session, std::slice::from_ref(&image_id)).await;
        return Err(host_error(error));
    }
    Ok(image_id)
}

/// 원본 `discardPromptImage`: 올리다 만 것과 올려 둔 것을 버린다(이미 쓴 id는 아무 일도 없다).
async fn discard_images(session: &Arc<Session>, ids: &[String]) {
    for image_id in ids {
        let _ = session.link.control("turn.image.discard", json!({"id": image_id})).await;
    }
}

/// 원본 `acpProviderRegistrations`의 `fs` 항목: 클라이언트가 알린 방법만 정의로 싣는다(`readTextFile`·`writeTextFile`은 따로 고를 수 있다).
fn fs_definitions(caps: &Value) -> Option<Value> {
    let mut definitions = Vec::new();
    if caps.pointer("/fs/readTextFile") == Some(&Value::Bool(true)) {
        definitions.push(json!({"name": "fs.readTextFile"}));
    }
    if caps.pointer("/fs/writeTextFile") == Some(&Value::Bool(true)) {
        definitions.push(json!({"name": "fs.writeTextFile"}));
    }
    (!definitions.is_empty()).then(|| Value::Array(definitions))
}

/// 임대 하트비트 간격(원본 `REVERSE_HEARTBEAT_MS`).
const HEARTBEAT: Duration = Duration::from_secs(5);

/// 세션이 닫힐 때까지 임대를 늘린다(호스트 임대 수명 15초).
async fn heartbeat_loop(session: Arc<Session>, lease_id: String) {
    loop {
        tokio::time::sleep(HEARTBEAT).await;
        if session.lock().closed || !session.link.heartbeat(&lease_id) {
            return;
        }
    }
}

fn host_error(error: HostError) -> RpcError {
    let code = match error.code.as_str() {
        "invalid_input" => "invalid_input",
        "not_found" => "not_found",
        "unsupported" => "unsupported",
        "operation_prohibited" => "operation_prohibited",
        "authentication_failed" => "authentication_failed",
        "live_session" => "live_session",
        "conflict" => "conflict",
        "busy" => "busy",
        "broker_unavailable" => "broker_unavailable",
        "session_closed" => "session_closed",
        "terminal_uncertain" => "terminal_uncertain",
        _ => "internal",
    };
    RpcError::adapter(code, error.message)
        .with_operator_message(error.operator_message.as_deref())
        .with_holder_from_details(error.details.as_deref())
}

/// 브로커가 거절한 요청은 코드를 그대로 싣고 `operatorMessage`·`holder`·잠금 거절 문구를 보존한다.
fn broker_rpc(error: BrokerError) -> RpcError {
    let error = error.into_host_error();
    RpcError::adapter(&error.code, error.message)
        .with_operator_message(error.operator_message.as_deref())
        .with_holder_from_details(error.details.as_deref())
}

fn param<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params.get(key).and_then(Value::as_str)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn is_uncertain_transport_error(error: &HostError) -> bool {
    matches!(error.code.as_str(), "connection_closed" | "timeout" | "terminal_uncertain")
}

fn failed_outcome_rpc(outcome: &Value) -> RpcError {
    let observed = outcome.get("__observed").and_then(Value::as_bool).unwrap_or(false);
    let (message, data) = failure_wire(outcome, observed);
    let code = data["code"].as_str().unwrap_or("prompt_failed").to_string();
    let mut error = RpcError::adapter(&code, message);
    error.code = super::rpc::INTERNAL_ERROR;
    error.message = format!("Internal error: {}", data["details"].as_str().unwrap_or(""));
    error.data = Some(data);
    error
}

impl Agent {
    pub fn new(out: Arc<Out>, args: &Args, paths: Paths) -> Arc<Agent> {
        let mut extra = Vec::new();
        if let Some(model) = &args.model {
            extra.extend(["--model".to_string(), model.clone()]);
        }
        if let Some(preset) = &args.mpreset {
            extra.extend(["--mpreset".to_string(), preset.clone()]);
        }
        if let Some(dir) = &args.session_dir {
            extra.extend(["--session-dir".to_string(), dir.clone()]);
        }
        let broker = Broker::new(paths.agent_dir().to_path_buf());
        Arc::new(Agent {
            out,
            paths,
            extra,
            startup_model_preset: args.mpreset.clone(),
            direct_only: args.session_dir.is_some(),
            broker,
            caps: Mutex::new(Value::Null),
            sessions: Mutex::new(HashMap::new()),
            known_session_cwds: Mutex::new(HashMap::new()),
            known_session_metadata: Mutex::new(HashMap::new()),
            owned_session_ids: Mutex::new(HashSet::new()),
            ephemeral_session_ids: Mutex::new(HashSet::new()),
            unrecoverable_sessions: Mutex::new(HashMap::new()),
            reattaching_sessions: Mutex::new(HashMap::new()),
            session_epochs: Mutex::new(HashMap::new()),
            tearing_down: Mutex::new(HashSet::new()),
            list_cursors: Mutex::new(SessionListCursors::new()),
            disposed: AtomicBool::new(false),
            next_admission_id: AtomicU64::new(1),
            admission_recheck_interval: ADMISSION_RECHECK_INTERVAL,
        })
    }

    /// 클라이언트가 끊었다: 직접 띄운 호스트는 끝낸다. 브로커가 띄운 호스트와 터미널 호스트는 그대로 둔다(원본 `#dispose`의 `closeRemote=false`).
    pub fn shutdown(&self) {
        self.disposed.store(true, Ordering::SeqCst);
        let sessions: Vec<_> = lock(&self.sessions).drain().map(|(_, s)| s).collect();
        for session in sessions {
            session.lock().closed = true;
            session.link.close();
            if let Some(mut child) = lock(&session.child).take() {
                link::terminate(&mut child);
            }
        }
        lock(&self.known_session_cwds).clear();
        lock(&self.known_session_metadata).clear();
        lock(&self.owned_session_ids).clear();
        lock(&self.ephemeral_session_ids).clear();
        lock(&self.unrecoverable_sessions).clear();
        lock(&self.reattaching_sessions).clear();
        lock(&self.tearing_down).clear();
        lock(&self.list_cursors).clear();
    }

    fn session_epoch(&self, id: &str) -> u64 {
        lock(&self.session_epochs).get(id).copied().unwrap_or(0)
    }

    fn advance_session_epoch(&self, id: &str) -> u64 {
        let mut epochs = lock(&self.session_epochs);
        let next = epochs.get(id).copied().unwrap_or(0).saturating_add(1);
        epochs.insert(id.to_string(), next);
        next
    }

    /// 원본 `closing` 판정(`a85ef6fcc9`·`755f4a3bcf`): dispose·teardown 시작·epoch 증가 중 하나라도 해당하면 닫기가 이긴다.
    fn is_closing(&self, id: &str, epoch: u64) -> bool {
        self.disposed.load(Ordering::SeqCst) || lock(&self.tearing_down).contains(id) || self.session_epoch(id) != epoch
    }

    fn session(&self, id: &str) -> Result<Arc<Session>, RpcError> {
        if let Some(session) = lock(&self.sessions).get(id).cloned() {
            return Ok(session);
        }
        if let Some(err) = lock(&self.unrecoverable_sessions).get(id).cloned() {
            return Err(err);
        }
        Err(RpcError::adapter("not_found", format!("Unknown session, not found: {id}")))
    }

    /// 원본 `#idleForReattach` (`b6e8803907`): 임시·직접 호스트·진행 중 프롬프트·자격 재확인 예약·첫 턴 재시도·이미 재부착 중인 세션은 건드리지 않는다.
    fn idle_for_reattach(&self, id: &str, session: &Arc<Session>) -> bool {
        if session.ephemeral || session.lifecycle == Lifecycle::Direct {
            return false;
        }
        if lock(&self.ephemeral_session_ids).contains(id) || lock(&self.reattaching_sessions).contains_key(id) {
            return false;
        }
        let st = session.lock();
        st.active.is_none() && st.pending_prompt_admission.is_none() && !st.pending_first_prompt_retry
    }

    fn session_id(params: &Value) -> Result<&str, RpcError> {
        param(params, "sessionId").ok_or_else(|| invalid_params("sessionId is required."))
    }

    /// 허락 처리 방식(원본 `resolveAcpPermissionMode`): 클라이언트 메타가 먼저, 없으면 환경 변수, 그 밖은 prompt.
    fn permission_prompt(&self) -> bool {
        let caps = lock(&self.caps);
        let raw = match caps.get("_meta").and_then(|m| m.get("gjc")).filter(|g| g.get("permissionHandling").is_some()) {
            Some(gjc) => gjc["permissionHandling"].as_str().map(str::to_string),
            None => std::env::var("GJC_ACP_PERMISSION_MODE").ok(),
        };
        !matches!(raw.as_deref(), Some("auto" | "always-allow"))
    }

    pub async fn handle_request(self: &Arc<Self>, method: &str, params: Value) -> (Result<Value, RpcError>, Option<After>) {
        match method {
            "initialize" => (Ok(self.initialize(&params)), None),
            "authenticate" => {
                let terminal = lock(&self.caps).pointer("/auth/terminal") == Some(&Value::Bool(true));
                let id = param(&params, "methodId").unwrap_or("");
                if id == "agent" || (terminal && id == "terminal") {
                    (Ok(json!({})), None)
                } else {
                    (Err(RpcError::plain(format!("Unknown ACP auth method: {id}"))), None)
                }
            }
            "session/new" => self.bootstrap_result(self.new_session(&params).await),
            "session/load" => self.bootstrap_result(self.load_session(&params, true).await),
            "session/resume" => self.bootstrap_result(self.load_session(&params, false).await),
            "session/prompt" => self.prompt(&params).await,
            "session/close" => (self.close_session(&params).await, None),
            "session/list" => (self.list_sessions(&params).await, None),
            "session/delete" => (self.delete_session(&params).await, None),
            "session/fork" => self.bootstrap_result(self.fork_session(&params).await),
            "session/set_mode" => (self.set_mode(&params).await, None),
            "session/set_model" => (
                self.set_config(&json!({"sessionId": param(&params, "sessionId"), "configId": state::MODEL_ID, "value": param(&params, "modelId")}))
                    .await
                    .map(|_| json!({})),
                None,
            ),
            "session/set_config_option" => (self.set_config(&params).await, None),
            "_gjc/sdk/query" => (self.sdk_passthrough(&params, false).await, None),
            "_gjc/sdk/control" => (self.sdk_passthrough(&params, true).await, None),
            other => (Err(RpcError::method_not_found(other)), None),
        }
    }

    /// 원본 `_gjc/sdk/query|control`: ACP에서 금지된 연산은 막고 나머지는 호스트의 응답 봉투를 그대로 돌려준다.
    /// `turn.prompt`·`turn.follow_up`·`turn.abort_and_prompt`·`skill.invoke`는 이 연결이 소유한 제어 턴으로 기록해
    /// 출력 프레임을 `session/update`로 발행한다(#7751).
    async fn sdk_passthrough(&self, params: &Value, control: bool) -> Result<Value, RpcError> {
        let session = self.session(Self::session_id(params)?)?;
        let (kind, key) = if control { ("control", "operation") } else { ("query", "query") };
        let name = param(params, key).ok_or_else(|| invalid_params(&format!("{key} is required.")))?;
        // 금지된 연산은 오류 응답이 아니라 `{ok:false, error}` 결과로 돌아간다(원본 실측).
        if let Some((code, message)) = state::disposition_error(kind, name) {
            return Ok(json!({"ok": false, "error": {"code": code, "message": message}}));
        }
        let input = params.get("input").cloned().unwrap_or_else(|| json!({}));
        let response = if control {
            let extra = params.get("confirm").map(|c| ("confirm", c.clone()));
            let track_turn = CONTROL_TURN_OPERATIONS.contains(&name);
            let guard = if track_turn {
                session.begin_control_turn_submission();
                Some(ControlTurnGuard { session: session.clone(), settled: false })
            } else {
                None
            };
            let raw = session.link.control_raw(name, input, extra).await;
            if let Some(guard) = guard {
                guard.settle(raw.as_ref().ok());
            }
            // 제어는 성공하면 `result`만, 실패하면 봉투 그대로 돌려준다(원본 실측: `permission_mode.set` → `{changed, mode}`).
            return raw.map_err(host_error).map(|envelope| match envelope.get("result") {
                Some(result) if envelope.get("ok") != Some(&Value::Bool(false)) => result.clone(),
                _ => envelope,
            });
        } else {
            session.link.query_raw(name, input, param(params, "cursor")).await
        };
        // 실패한 조회는 `{error, ok:false}`만 돌려준다: 어댑터가 호스트 봉투의 `id`·`type`을 떼고 낸다(원본 실측).
        response.map_err(host_error).map(|mut envelope| {
            if envelope.get("ok") == Some(&Value::Bool(false))
                && let Some(object) = envelope.as_object_mut()
            {
                object.remove("id");
                object.remove("type");
            }
            envelope
        })
    }

    fn bootstrap_result(&self, result: Result<(String, Value), RpcError>) -> (Result<Value, RpcError>, Option<After>) {
        match result {
            Ok((id, value)) => (Ok(value), Some(After::Bootstrap(id))),
            Err(e) => (Err(e), None),
        }
    }

    pub async fn handle_notification(self: &Arc<Self>, method: &str, params: Value) {
        if method == "session/cancel"
            && let Some(id) = param(&params, "sessionId")
        {
            self.cancel_by_id(id).await;
        }
    }

    /// `session/cancel`: 제자리 재부착 중이면 세대를 올리지 않고 기다린 뒤 그 세션에 취소를 적용한다(`755f4a3bcf`).
    async fn cancel_by_id(self: &Arc<Self>, id: &str) {
        let existing = lock(&self.sessions).get(id).cloned();
        let session = match existing {
            Some(s) => s,
            None => {
                let reattaching = lock(&self.reattaching_sessions).get(id).cloned();
                if let Some(mut rx) = reattaching {
                    let _ = rx.wait_for(|done| *done).await;
                }
                let after = lock(&self.sessions).get(id).cloned();
                match after {
                    Some(s) => s,
                    None => return,
                }
            }
        };
        self.cancel(&session).await;
    }

    fn initialize(&self, params: &Value) -> Value {
        let caps = params.get("clientCapabilities").cloned().unwrap_or(Value::Null);
        let terminal = caps.pointer("/auth/terminal") == Some(&Value::Bool(true));
        *lock(&self.caps) = caps;
        let mut methods = vec![json!({"id": "agent", "name": "Use existing local credentials", "description": "Authenticate via the provider keys/OAuth state already configured under ~/.gjc."})];
        if terminal {
            methods.push(json!({"type": "terminal", "id": "terminal", "name": "Set up Gajae Code in terminal", "description": "Launch the gjc TUI to add provider keys and select models.", "args": ["--acp-terminal-auth"]}));
        }
        json!({
            "protocolVersion": 1,
            "_meta": {"gjc": {"ephemeralSessions": true}},
            "agentInfo": {"name": "gajae-code", "title": "Gajae Code", "version": ORIGINAL_VERSION},
            "authMethods": methods,
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": {"embeddedContext": true, "image": true},
                "mcpCapabilities": {"http": true},
                "sessionCapabilities": {"list": {}, "fork": {}, "resume": {}, "close": {}, "delete": {}},
            },
        })
    }

    /// 새·불러오기 공통 입력 검사(원본 `#assertAbsoluteCwd`·`#assertNoAdditionalDirectories`·`#mcpServers`).
    fn check_location(params: &Value) -> Result<PathBuf, RpcError> {
        let cwd = param(params, "cwd").unwrap_or("");
        if !Path::new(cwd).is_absolute() {
            return Err(RpcError::plain(format!("ACP cwd must be an absolute path: {cwd}")));
        }
        if params.get("additionalDirectories").and_then(Value::as_array).is_some_and(|d| !d.is_empty()) {
            return Err(RpcError::adapter("unsupported", "ACP additional directories are not supported."));
        }
        if params.get("mcpServers").and_then(Value::as_array).is_some_and(|d| !d.is_empty()) {
            return Err(RpcError::adapter("unsupported", "ACP MCP servers are not supported by the headless core."));
        }
        Ok(PathBuf::from(cwd))
    }

    /// 세션 호스트를 띄우거나 되살려 붙이고 등록한다. 브로커가 있으면 브로커가 띄운다(원본 `#launchSessionWithMcp`). 브로커를 쓸 수 없을 때만
    /// 이 프로세스가 직접 자식 호스트를 띄운다(운영 agent-dir에서는 Rust 브로커를 띄우지 않는다, 세대 정책 G1).
    async fn attach(self: &Arc<Self>, cwd: &Path, resume: Option<&str>, fork: Option<&str>, ephemeral: bool) -> Result<Arc<Session>, AttachError> {
        // 임시 세션은 브로커가 아직 지원하지 않고(`ephemeral_unsupported`), `--session-dir`은 브로커가 호스트에 못 넘기지 못한다.
        if !ephemeral
            && !self.direct_only
            && let Some(endpoint) = self.launch_via_broker(cwd, resume, fork).await?
        {
            return self.register(cwd, endpoint, None, false, true).await.map_err(AttachError::Other);
        }
        // 브로커를 쓸 수 없어 직접 띄우는 길(원본에는 없다)만 기록 저장소를 직접 읽는다.
        let source = resume.or(fork);
        if let Some(id) = source
            && gjc_session::session::list(&self.paths, cwd).iter().all(|s| s.id != id)
        {
            return Err(AttachError::SavedSessionUnavailable { id: id.to_string(), omission_reason: None });
        }
        let (mut child, endpoint) = link::spawn_host(cwd, resume, fork, &self.extra, READY_TIMEOUT)
            .await
            .map_err(|e| AttachError::Other(host_error(e)))?;
        match HostLink::connect(&endpoint).await {
            Ok(pair) => self.register_connected(cwd, &endpoint, pair, Some(child), ephemeral, true).await.map_err(AttachError::Other),
            Err(e) => {
                link::terminate(&mut child);
                Err(AttachError::Other(host_error(e)))
            }
        }
    }

    /// 브로커로 새로 만들거나(`session.create`)·이어받거나(`session.resume`)·갈라(`session.fork`) endpoint를 받는다. 브로커를 쓸 수 없으면 `None`.
    /// 잠금 거절(`BrokerError::LockRefused`)은 직접 띄우기로 숨기지 않고 경로 비노출 `broker_unavailable` 오류로 전파한다(`96d5ccc0dd`).
    async fn launch_via_broker(&self, cwd: &Path, resume: Option<&str>, fork: Option<&str>) -> Result<Option<Endpoint>, AttachError> {
        let cwd_text = cwd.to_string_lossy().into_owned();
        let mut input = json!({"cwd": cwd_text, "target": {"path": cwd_text}});
        if let Some(model) = self.extra.iter().position(|a| a == "--model").and_then(|i| self.extra.get(i + 1)) {
            input["modelId"] = json!(model);
        }
        if let Some(preset) = &self.startup_model_preset {
            input["modelPreset"] = json!(preset);
        }
        let operation = match (resume, fork) {
            (None, None) => "session.create",
            (Some(id), _) | (None, Some(id)) => {
                // 원본 `#resolveSavedSession`(`acp-agent.ts` 4667 + `d00a755926`): `savedSessionOmission.reason`까지 보존한다.
                let path = match self.broker.saved_path(id, &cwd_text).await {
                    Ok(SavedSessionResolution::Found(path)) => path,
                    Ok(SavedSessionResolution::Missing { omission_reason }) => {
                        return Err(AttachError::SavedSessionUnavailable { id: id.to_string(), omission_reason });
                    }
                    Err(BrokerError::Unavailable(_)) => return Ok(None),
                    Err(e) => return Err(AttachError::Other(broker_rpc(e))),
                };
                if resume.is_some() {
                    input["sessionId"] = json!(id);
                    input["sessionPath"] = json!(path);
                    "session.resume"
                } else {
                    input["sourceSessionId"] = json!(id);
                    input["sourceSessionPath"] = json!(path);
                    "session.fork"
                }
            }
        };
        match self.broker.launch(operation, input).await {
            Ok(launched) => Ok(Some(launched.endpoint)),
            Err(BrokerError::Unavailable(_)) => Ok(None),
            Err(e) => Err(AttachError::Other(broker_rpc(e))),
        }
    }

    /// 이미 떠 있는 호스트를 브로커 색인으로 찾는다(원본 `#scopedBrokerSession`). 살아 있으면 그 endpoint에 붙고(호스트를 다시 띄우지 않는다),
    /// 없거나 죽었으면 `None`. 브로커를 쓸 수 없어도 `None`이다.
    async fn attach_live(self: &Arc<Self>, cwd: &Path, id: &str, publish_now: bool) -> Result<Option<Arc<Session>>, AttachError> {
        let canonical = broker::canonical_cwd(&cwd.to_string_lossy());
        let listed = match self.broker.list().await {
            Ok(listed) => listed,
            Err(BrokerError::Unavailable(_)) => return Ok(None),
            Err(e) => return Err(AttachError::Other(broker_rpc(e))),
        };
        let mut matches = listed.iter().filter(|row| row.get("sessionId").and_then(Value::as_str) == Some(id));
        let Some(row) = matches.next() else { return Ok(None) };
        if matches.next().is_some() {
            return Err(AttachError::ScopeConflict(format!("Broker returned duplicate session id: {id}")));
        }
        if row.pointer("/locator/cwd").and_then(Value::as_str) != Some(canonical.as_str()) {
            return Err(AttachError::ScopeConflict(format!("Broker returned conflicting session scope for {id}.")));
        }
        if row.get("live") != Some(&Value::Bool(true)) {
            return Ok(None);
        }
        // 색인이 살아 있다고 해도 endpoint 신원이 바뀌었으면(`endpoint_stale`·`resource_gone`) 이어받기로 넘어간다(원본 3567-3575).
        let endpoint = match self.broker.endpoint(id, row).await {
            Ok(endpoint) => endpoint,
            Err(_) => return Ok(None),
        };
        self.register(cwd, endpoint, None, false, publish_now).await.map(Some).map_err(AttachError::Other)
    }

    /// 브로커 색인을 보고 유휴 세션의 endpoint가 다른 프로세스(새 세대/PID)로 옮겨갔거나 사라졌는지 확인한다(step 6 `535c0d2035`).
    async fn reconcile_endpoint_changed(&self, id: &str, session: &Arc<Session>) -> bool {
        if self.direct_only || session.lifecycle == Lifecycle::Direct {
            return false;
        }
        let Ok(listed) = self.broker.list().await else { return false };
        let Some(row) = listed.iter().find(|r| r.get("sessionId").and_then(Value::as_str) == Some(id)) else {
            return true;
        };
        if row.get("live") != Some(&Value::Bool(true)) {
            return true;
        }
        let new_gen = row.get("endpointGeneration").and_then(Value::as_u64);
        let new_pid = row.get("pid").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok());
        (new_gen.is_some() && session.endpoint_generation.is_some() && new_gen != session.endpoint_generation)
            || (new_pid.is_some() && new_pid != Some(session.endpoint_pid))
    }

    /// 끝점에 붙어 세션을 등록한다. `child`가 있으면 직접 띄운 호스트다.
    async fn register(
        self: &Arc<Self>,
        cwd: &Path,
        endpoint: Endpoint,
        child: Option<std::process::Child>,
        ephemeral: bool,
        publish_now: bool,
    ) -> Result<Arc<Session>, RpcError> {
        let pair = HostLink::connect(&endpoint).await.map_err(host_error)?;
        self.register_connected(cwd, &endpoint, pair, child, ephemeral, publish_now).await
    }

    /// 호스트의 시작 제어 출처(원본 `resolveStartupProvenance`, `startup-provenance.ts`): `sdk`면 이 ACP가 수명을 쥐고, `cli`면 터미널 호스트가 쥔다.
    async fn control_surface(link: &HostLink, id: &str) -> Result<Lifecycle, RpcError> {
        let response = link.query("runtime.capabilities", json!({}), None).await.map_err(|e| {
            RpcError::adapter(
                "unavailable",
                format!("ACP session {id} did not answer runtime.capabilities, so its startup control provenance is unknown ({}).", e.message),
            )
        })?;
        let caps = state::page_items(&response).first().cloned().unwrap_or(response);
        match (caps.get("promptTerminalOutcomeVersion").and_then(Value::as_u64), caps.get("primaryControlSurface").and_then(Value::as_str)) {
            (Some(1), Some("sdk")) => Ok(Lifecycle::Broker),
            (Some(1), Some("cli")) => Ok(Lifecycle::Foreign),
            _ => Err(RpcError::adapter(
                "unavailable",
                format!(
                    "ACP session {id} is served by a live GJC host that predates startup control provenance. \
                     Upgrading the client does not upgrade that already-running host: stop it, then reopen the session so the current build resumes it from its stored record."
                ),
            )),
        }
    }

    async fn register_connected(
        self: &Arc<Self>,
        cwd: &Path,
        endpoint: &Endpoint,
        pair: (Arc<HostLink>, UnboundedReceiver<Inbound>),
        child: Option<std::process::Child>,
        ephemeral: bool,
        publish_now: bool,
    ) -> Result<Arc<Session>, RpcError> {
        let (link, inbound) = pair;
        let id = endpoint.session_id.clone();
        let lifecycle = if child.is_some() { Lifecycle::Direct } else { Self::control_surface(&link, &id).await? };
        let session = Session::new(
            id.clone(),
            cwd.to_path_buf(),
            link,
            endpoint.generation,
            endpoint.pid,
            child,
            ephemeral,
            lifecycle,
            self.out.clone(),
        );
        // 터미널 호스트는 허락·역방향 임대의 권한을 스스로 쥐므로 건드리지 않는다(원본 3693: `primaryControlSurface === "sdk"`일 때만).
        if lifecycle != Lifecycle::Foreign {
            // 허락 처리: prompt면 채널을 켜고(모드도 prompt가 된다) 아니면 늘 허락한다(원본 `applyAcpPermissionMode`).
            let prompt_mode = self.permission_prompt();
            let applied = if prompt_mode {
                session.link.control("permission.channel.set", json!({"enabled": true})).await
            } else {
                session.link.control("permission_mode.set", json!({"mode": "allow"})).await
            };
            if let Err(e) = applied {
                self.discard(&session);
                return Err(host_error(e));
            }
            // 클라이언트가 파일 읽기·쓰기를 알렸으면 그 능력의 역방향 임대를 잡는다(원본 `acpProviderRegistrations`의 `fs`).
            if let Some(definitions) = self.fs_definitions() {
                match session.link.register_provider("fs", definitions).await {
                    Ok(lease_id) => {
                        tokio::spawn(heartbeat_loop(session.clone(), lease_id));
                    }
                    Err(e) => {
                        self.discard(&session);
                        return Err(host_error(e));
                    }
                }
            }
        }
        if publish_now {
            Ok(self.publish(session, inbound))
        } else {
            self.start_loops(&session, inbound);
            Ok(session)
        }
    }

    fn start_loops(self: &Arc<Self>, session: &Arc<Session>, inbound: UnboundedReceiver<Inbound>) {
        let agent = self.clone();
        tokio::spawn(session.clone().pump(inbound, move |closed_session, was_closed| {
            agent.on_session_link_closed(closed_session, was_closed);
        }));
        tokio::spawn(self.clone().permission_loop(session.clone()));
    }

    /// 세션을 등록하고 호스트 프레임 펌프와 허락 루프를 돌린다.
    fn publish(self: &Arc<Self>, session: Arc<Session>, inbound: UnboundedReceiver<Inbound>) -> Arc<Session> {
        let id = session.id.clone();
        lock(&self.sessions).insert(id.clone(), session.clone());
        lock(&self.known_session_cwds).insert(id.clone(), session.cwd.clone());
        lock(&self.unrecoverable_sessions).remove(&id);
        if session.lifecycle == Lifecycle::Broker {
            lock(&self.owned_session_ids).insert(id.clone());
        } else {
            lock(&self.owned_session_ids).remove(&id);
        }
        if session.ephemeral {
            lock(&self.ephemeral_session_ids).insert(id);
        }
        self.start_loops(&session, inbound);
        session
    }

    /// 호스트 연결이 끊겼을 때의 처리(#7867 + step 6).
    fn on_session_link_closed(self: &Arc<Self>, closed_session: Arc<Session>, was_closed: bool) {
        let id = closed_session.id.clone();
        let is_current_record = lock(&self.sessions).get(&id).is_some_and(|cur| Arc::ptr_eq(cur, &closed_session));
        if !is_current_record {
            return;
        }
        if was_closed || self.disposed.load(Ordering::SeqCst) || lock(&self.tearing_down).contains(&id) {
            let mut sessions = lock(&self.sessions);
            if sessions.get(&id).is_some_and(|cur| Arc::ptr_eq(cur, &closed_session)) {
                sessions.remove(&id);
            }
            return;
        }
        if closed_session.ephemeral {
            let mut sessions = lock(&self.sessions);
            if sessions.get(&id).is_some_and(|cur| Arc::ptr_eq(cur, &closed_session)) {
                sessions.remove(&id);
            }
            drop(sessions);
            lock(&self.unrecoverable_sessions).insert(
                id,
                RpcError::adapter("ephemeral_session_unrecoverable", "ACP temporary session cannot be recovered after transport failure."),
            );
            return;
        }
        if closed_session.lifecycle == Lifecycle::Direct {
            let mut sessions = lock(&self.sessions);
            if sessions.get(&id).is_some_and(|cur| Arc::ptr_eq(cur, &closed_session)) {
                sessions.remove(&id);
            }
            return;
        }
        // 유휴 비임시 세션의 호스트 연결이 끊겼을 때(예: 터미널 "Continue here" 핸드오버):
        // 바로 버리지 않고 제자리 재부착을 시도한다(실패가 일시적이면 레코드를 유지해 다음 프롬프트가 재시도한다, `b6e8803907`).
        let agent = self.clone();
        tokio::spawn(async move {
            let _ = agent.reattach_in_place(&id, &closed_session).await;
        });
    }

    /// 원본 `#reportReattachFailed` (`755f4a3bcf`): 복구 불가 세션을 `session_closed`로 기록하고 `gjcRecoverFailed`를 알린다.
    fn report_reattach_failed(&self, id: &str, cwd: &Path, detail: &str) {
        let should_record = !lock(&self.sessions).contains_key(id)
            && lock(&self.known_session_cwds).get(id).map(PathBuf::as_path) == Some(cwd);
        if should_record {
            lock(&self.unrecoverable_sessions).insert(
                id.to_string(),
                RpcError::adapter(
                    "session_closed",
                    format!(
                        "ACP session {id} lost its SDK session host and could not be reattached ({detail}). \
                         Load it again with session/load or start a new session."
                    ),
                ),
            );
        }
        self.out.update(
            id,
            json!({
                "sessionUpdate": "session_info_update",
                "_meta": {"gjcRecoverFailed": true, "gjcRecoverError": detail}
            }),
        );
    }

    /// 원본 `#reattachInPlace` (`b6e8803907`, `755f4a3bcf`, `d00a755926`, `a85ef6fcc9`):
    /// 새 연결을 먼저 확보한 뒤 교체한다(attach-then-swap).
    /// - 일시 실패(새 소유자 기동 중·`scope_unavailable`·`live_session`·`endpoint_stale` 등): 기존 레코드를 그대로 복원한다.
    /// - 닫기/삭제/dispose가 경쟁하면 닫기가 이기고 레코드를 되살리지 않으며 복구 실패 보고도 건너뛴다.
    /// - 영구 실패(`candidate_not_found`/사유 없는 부재 또는 cwd 범위 충돌)일 때만 `session_closed` + `gjcRecoverFailed`를 보고한다.
    async fn reattach_in_place(self: &Arc<Self>, id: &str, record: &Arc<Session>) -> bool {
        if self.disposed.load(Ordering::SeqCst)
            || !lock(&self.sessions).get(id).is_some_and(|cur| Arc::ptr_eq(cur, record))
            || !self.idle_for_reattach(id, record)
        {
            return false;
        }
        let cwd = record.cwd.clone();
        let owned = lock(&self.owned_session_ids).contains(id);
        let epoch = self.session_epoch(id);
        let (done_tx, done_rx) = watch::channel(false);
        lock(&self.reattaching_sessions).insert(id.to_string(), done_rx);
        let _reattach_guard = ReattachGuard { agent: self.clone(), id: id.to_string(), done_tx: Some(done_tx) };
        lock(&self.sessions).remove(id);

        let attached = self.attach_existing_without_publish(&cwd, id).await;
        match attached {
            Ok(replacement) => {
                if self.is_closing(id, epoch) {
                    Self::retire_session_local(&replacement);
                    Self::retire_session_local(record);
                    if !self.disposed.load(Ordering::SeqCst) && !lock(&self.tearing_down).contains(id) {
                        lock(&self.known_session_cwds).insert(id.to_string(), cwd);
                        if owned {
                            lock(&self.owned_session_ids).insert(id.to_string());
                        }
                    }
                    return false;
                }
                lock(&self.sessions).insert(id.to_string(), replacement.clone());
                lock(&self.known_session_cwds).insert(id.to_string(), replacement.cwd.clone());
                lock(&self.unrecoverable_sessions).remove(id);
                if replacement.lifecycle == Lifecycle::Broker {
                    lock(&self.owned_session_ids).insert(id.to_string());
                } else {
                    lock(&self.owned_session_ids).remove(id);
                }
                Self::retire_session_local(record);
                replacement.publish_phase(false, false);
                true
            }
            Err(attach_err) => {
                if let Some(current) = lock(&self.sessions).get(id).cloned() {
                    if !Arc::ptr_eq(&current, record) {
                        Self::retire_session_local(record);
                    }
                    return true;
                }
                let closing = self.is_closing(id, epoch);
                let permanent = attach_err.is_permanent();
                if closing || permanent {
                    Self::retire_session_local(record);
                    // 뒤에 줄 선 close가 필요로 하는 cwd·소유권 정보는 유지한다(`755f4a3bcf`).
                    if !self.disposed.load(Ordering::SeqCst) && !lock(&self.tearing_down).contains(id) {
                        lock(&self.known_session_cwds).insert(id.to_string(), cwd.clone());
                        if owned {
                            lock(&self.owned_session_ids).insert(id.to_string());
                        }
                    }
                    if permanent && !closing {
                        let detail = attach_err.into_rpc().message;
                        self.report_reattach_failed(id, &cwd, &detail);
                    }
                    return false;
                }
                // 일시 실패: 기존 레코드를 그대로 살려 둔다(`b6e8803907`).
                lock(&self.sessions).insert(id.to_string(), record.clone());
                lock(&self.known_session_cwds).insert(id.to_string(), cwd);
                if owned {
                    lock(&self.owned_session_ids).insert(id.to_string());
                }
                false
            }
        }
    }

    /// 원본 `#failAndReattachSession` (#7867, `ca269fb154`, `a85ef6fcc9`):
    /// 현재 부착을 실패 처리하기 전에 `reattaching_sessions`를 먼저 등록해 뒤따르는 요청이 `not_found`로 경쟁하지 않게 한다.
    fn fail_and_reattach_session(self: &Arc<Self>, id: &str, record: &Arc<Session>, error: RpcError) {
        if !lock(&self.sessions).get(id).is_some_and(|cur| Arc::ptr_eq(cur, record)) {
            return;
        }
        let cwd = record.cwd.clone();
        if record.ephemeral || lock(&self.ephemeral_session_ids).contains(id) {
            lock(&self.sessions).remove(id);
            Self::retire_session_local(record);
            lock(&self.unrecoverable_sessions).insert(id.to_string(), error);
            return;
        }
        let epoch = self.session_epoch(id);
        let skip_reattach = self.disposed.load(Ordering::SeqCst)
            || lock(&self.tearing_down).contains(id)
            || lock(&self.known_session_cwds).get(id).map(PathBuf::as_path) != Some(cwd.as_path())
            || lock(&self.reattaching_sessions).contains_key(id);
        if skip_reattach {
            lock(&self.sessions).remove(id);
            Self::retire_session_local(record);
            return;
        }
        let (done_tx, done_rx) = watch::channel(false);
        lock(&self.reattaching_sessions).insert(id.to_string(), done_rx);
        lock(&self.sessions).remove(id);
        Self::retire_session_local(record);
        let agent = self.clone();
        let session_id = id.to_string();
        tokio::spawn(async move {
            let _guard = ReattachGuard { agent: agent.clone(), id: session_id.clone(), done_tx: Some(done_tx) };
            agent.reattach_after_transport_loss(&session_id, &cwd, epoch).await;
        });
    }

    /// 전송 손실 뒤 배경 재부착(`ca269fb154`, `a85ef6fcc9`): 닫기가 이미 시작됐으면 복구 실패를 보고하지 않는다.
    async fn reattach_after_transport_loss(self: &Arc<Self>, id: &str, cwd: &Path, epoch: u64) {
        if self.is_closing(id, epoch) || lock(&self.known_session_cwds).get(id).map(PathBuf::as_path) != Some(cwd) {
            return;
        }
        match self.attach_existing_without_publish(cwd, id).await {
            Ok(session) => {
                if self.is_closing(id, epoch) {
                    Self::retire_session_local(&session);
                    return;
                }
                lock(&self.sessions).insert(id.to_string(), session.clone());
                lock(&self.known_session_cwds).insert(id.to_string(), session.cwd.clone());
                lock(&self.unrecoverable_sessions).remove(id);
                if session.lifecycle == Lifecycle::Broker {
                    lock(&self.owned_session_ids).insert(id.to_string());
                } else {
                    lock(&self.owned_session_ids).remove(id);
                }
                session.publish_phase(false, false);
            }
            Err(err) => {
                // 닫기/삭제/dispose가 시작됐으면 복구 실패 보고(`gjcRecoverFailed`·`session_closed`)를 건너뛴다(`a85ef6fcc9`).
                if self.is_closing(id, epoch) {
                    return;
                }
                let detail = err.into_rpc().message;
                self.report_reattach_failed(id, cwd, &detail);
            }
        }
    }

    /// 살아 있는 호스트에 먼저 붙어 보고 없으면 `session.resume`으로 되살리되 아직 `self.sessions`에는 넣지 않는다.
    async fn attach_existing_without_publish(self: &Arc<Self>, cwd: &Path, id: &str) -> Result<Arc<Session>, AttachError> {
        if !self.direct_only
            && let Some(session) = self.attach_live(cwd, id, false).await?
        {
            return Ok(session);
        }
        if !self.direct_only
            && let Some(endpoint) = self.launch_via_broker(cwd, Some(id), None).await?
        {
            return self.register(cwd, endpoint, None, false, false).await.map_err(AttachError::Other);
        }
        if gjc_session::session::list(&self.paths, cwd).iter().all(|s| s.id != id) {
            return Err(AttachError::SavedSessionUnavailable { id: id.to_string(), omission_reason: None });
        }
        let (mut child, endpoint) = link::spawn_host(cwd, Some(id), None, &self.extra, READY_TIMEOUT)
            .await
            .map_err(|e| AttachError::Other(host_error(e)))?;
        match HostLink::connect(&endpoint).await {
            Ok(pair) => self.register_connected(cwd, &endpoint, pair, Some(child), false, false).await.map_err(AttachError::Other),
            Err(e) => {
                link::terminate(&mut child);
                Err(AttachError::Other(host_error(e)))
            }
        }
    }

    fn retire_session_local(session: &Arc<Session>) {
        let closed_active = {
            let mut st = session.lock();
            st.closed = true;
            if let Some(admission) = st.pending_prompt_admission.as_mut()
                && admission.rejected.is_none()
            {
                admission.rejected = Some(RpcError::adapter("session_closed", format!("ACP session {} was replaced or closed.", session.id)));
            }
            st.active.take().and_then(|mut a| {
                let tx = a.tx.take()?;
                Some((tx, a.acknowledged, a.corr, a.emitted, a.started))
            })
        };
        if let Some((tx, acknowledged, corr, emitted, started)) = closed_active {
            let _ = tx.send(Terminal::Closed { reason: "session replaced".into(), acknowledged, corr, emitted, started });
        }
        session.link.close();
    }

    /// 클라이언트가 알린 파일 능력의 정의 목록. 둘 다 없으면 `None`.
    fn fs_definitions(&self) -> Option<Value> {
        fs_definitions(&lock(&self.caps))
    }

    fn discard(&self, session: &Arc<Session>) {
        lock(&self.sessions).remove(&session.id);
        lock(&self.known_session_cwds).remove(&session.id);
        lock(&self.owned_session_ids).remove(&session.id);
        lock(&self.ephemeral_session_ids).remove(&session.id);
        lock(&self.unrecoverable_sessions).remove(&session.id);
        lock(&self.known_session_metadata).remove(&session.id);
        session.lock().closed = true;
        session.link.close();
        if let Some(mut child) = lock(&session.child).take() {
            link::terminate(&mut child);
        }
        // 이 ACP가 띄운 브로커 호스트는 버릴 때 브로커로 닫는다(원본 `#discardNewSession`).
        if session.lifecycle == Lifecycle::Broker {
            let (broker, id) = (self.broker.clone(), session.id.clone());
            tokio::spawn(async move {
                let _ = broker.close(&id).await;
            });
        }
    }

    async fn new_session(self: &Arc<Self>, params: &Value) -> Result<(String, Value), RpcError> {
        let ephemeral = match params.pointer("/_meta/gjc/ephemeral") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(RpcError::adapter("invalid_input", "ACP _meta.gjc.ephemeral must be a boolean.")),
        };
        let cwd = Self::check_location(params)?;
        let session = self.attach(&cwd, None, None, ephemeral).await.map_err(AttachError::into_rpc)?;
        match self.session_state(&session, true).await {
            Ok(state) => Ok((session.id.clone(), with_id(&session.id, state))),
            Err(e) => {
                self.discard(&session);
                Err(e)
            }
        }
    }

    /// `session/fork`(원본 `unstable_forkSession`, `acp-agent.ts` 2041): 저장된 세션을 찾아(없으면 `not_found`) 그 기록을 옮긴 새 세션을
    /// 호스트 자식으로 띄운다. 응답은 `session/resume`처럼 새 세션의 상태이고 재생은 없다.
    async fn fork_session(self: &Arc<Self>, params: &Value) -> Result<(String, Value), RpcError> {
        let source = Self::session_id(params)?.to_string();
        let cwd = Self::check_location(params)?;
        let session = self.attach(&cwd, None, Some(&source), false).await.map_err(AttachError::into_rpc)?;
        match self.session_state(&session, true).await {
            Ok(state) => Ok((session.id.clone(), with_id(&session.id, state))),
            Err(e) => {
                self.discard(&session);
                Err(e)
            }
        }
    }

    async fn load_session(self: &Arc<Self>, params: &Value, replay: bool) -> Result<(String, Value), RpcError> {
        let id = Self::session_id(params)?.to_string();
        let cwd = Self::check_location(params)?;
        if lock(&self.sessions).get(&id).is_some_and(|s| s.ephemeral) || lock(&self.ephemeral_session_ids).contains(&id) {
            return Err(RpcError::adapter("operation_prohibited", format!("ACP temporary session {id} cannot be loaded or resumed.")));
        }
        // 이미 붙어 있으면 cwd 권위를 확인하고 그대로 쓴다.
        let existing = lock(&self.sessions).get(&id).cloned();
        let session = match existing {
            Some(s) => {
                if broker::canonical_cwd(&s.cwd.to_string_lossy()) != broker::canonical_cwd(&cwd.to_string_lossy()) {
                    return Err(RpcError::adapter("conflict", format!("ACP session {id} has conflicting cwd authority.")));
                }
                s
            }
            // 색인이 살아 있다고 하는 호스트에는 붙기만 하고, 아니면 이어받아 띄운다(원본 `#resolveExistingAttachment`).
            None if !self.direct_only => match self.attach_live(&cwd, &id, true).await.map_err(AttachError::into_rpc)? {
                Some(session) => session,
                None => self.attach(&cwd, Some(&id), None, false).await.map_err(AttachError::into_rpc)?,
            },
            None => self.attach(&cwd, Some(&id), None, false).await.map_err(AttachError::into_rpc)?,
        };
        if replay && let Err(e) = self.replay(&session).await {
            self.discard(&session);
            return Err(e);
        }
        let state = self.session_state(&session, false).await?;
        Ok((session.id.clone(), state))
    }

    /// 쓸 수 있는 명령과 쉬는 중 알림(응답 뒤).
    async fn bootstrap(&self, id: &str) {
        let Ok(session) = self.session(id) else { return };
        let skills = session.link.query("skill.list/state", json!({}), None).await.ok();
        session.update(json!({"sessionUpdate": "available_commands_update", "availableCommands": available_commands(skills.as_ref())}));
        session.publish_phase(false, false);
    }

    pub async fn after_response(&self, after: After) {
        match after {
            After::Bootstrap(id) => self.bootstrap(&id).await,
            After::TurnEnd(id, ok) => {
                let Ok(session) = self.session(&id) else { return };
                if !ok {
                    session.publish_phase(false, false);
                    return;
                }
                let usage = session.link.query("context.get", json!({}), None).await.ok().and_then(|r| r.get("usage").cloned());
                let title = session
                    .link
                    .query("session.metadata", json!({}), None)
                    .await
                    .ok()
                    .and_then(|r| state::page_items(&r).first().and_then(|i| i.get("name")?.as_str().map(str::to_string)));
                if session.lock().active.is_some() {
                    return;
                }
                if let Some(usage) = usage
                    && let (Some(used), Some(size)) = (usage.get("tokens").and_then(Value::as_f64), usage.get("contextWindow").and_then(Value::as_f64))
                {
                    session.update(json!({"sessionUpdate": "usage_update", "size": size, "used": used}));
                }
                let now = iso_now();
                {
                    let mut meta = lock(&self.known_session_metadata);
                    let entry = meta.entry(id.clone()).or_default();
                    if let Some(t) = title.as_ref().filter(|t| !t.is_empty()) {
                        entry.title = Some(t.clone());
                    }
                    entry.updated_at = Some(now.clone());
                }
                let mut update = json!({"sessionUpdate": "session_info_update"});
                if let Some(title) = title.filter(|t| !t.is_empty()) {
                    update["title"] = json!(title);
                }
                update["updatedAt"] = json!(now);
                update["_meta"] = json!({"gjcPhase": "idle", "running": false, "gjcRunning": false});
                session.update(update);
            }
        }
    }

    async fn session_state(&self, session: &Arc<Session>, reject_unavailable_startup_preset: bool) -> Result<Value, RpcError> {
        Ok(self.resolve_session_state(session, reject_unavailable_startup_preset, None).await?.0)
    }

    /// 원본 `#resolveSessionState` (#8246 + #8256):
    /// - 같은 모드(`model` / `preset`)의 `preloaded_catalog`가 넘어오면 재조회하지 않고 그대로 재사용한다.
    /// - 프리셋 자격 판정은 `available === false`일 때만 `auth_failure`를 기록하고 생략(unknown)은 허용한다.
    async fn resolve_session_state(
        &self,
        session: &Arc<Session>,
        reject_unavailable_startup_preset: bool,
        preloaded_catalog: Option<&SessionStateCatalog>,
    ) -> Result<(Value, SessionStateCatalog), RpcError> {
        let config = session.link.query("config.list/get", json!({}), None).await.map_err(host_error)?;
        let model_preset = self.startup_model_preset.clone().or_else(|| state::active_model_preset_from_config(&config));
        let mode = if model_preset.is_some() { CatalogMode::Preset } else { CatalogMode::Model };
        let session_catalog = if let Some(preloaded) = preloaded_catalog.filter(|c| c.mode == mode) {
            preloaded.clone()
        } else if mode == CatalogMode::Model {
            let model_catalog = json!({"page": {"items": collect_items(&session.link, "models.list/current").await?}});
            // 쓸 수 있는 공급자만 고른다(원본 `collectActiveProviderIds`). 호스트가 이 조회를 모르면 전체 목록을 쓴다.
            let active_providers = match collect_items(&session.link, "providers.list/active").await {
                Ok(items) => Some(items.iter().filter_map(|i| i.get("provider").and_then(Value::as_str).map(str::to_string)).collect::<HashSet<_>>()),
                Err(_) => None,
            };
            SessionStateCatalog { mode: CatalogMode::Model, model_catalog, active_providers }
        } else {
            let profiles = session.link.query("models.profiles.list", json!({}), None).await.map_err(host_error)?;
            SessionStateCatalog { mode: CatalogMode::Preset, model_catalog: profiles, active_providers: None }
        };
        let failure = state::preset_auth_failure(&config, &session_catalog.model_catalog, model_preset.as_deref());
        {
            let mut st = session.lock();
            st.auth_revision = st.auth_revision.saturating_add(1);
            st.auth_failure = failure.as_ref().map(|(_, msg)| msg.clone());
        }
        if let Some((preset, message)) = failure
            && reject_unavailable_startup_preset
            && Some(preset.as_str()) == model_preset.as_deref()
        {
            return Err(RpcError::adapter("authentication_failed", message));
        }
        let state = state::session_state(&config, &session_catalog.model_catalog, model_preset.as_deref(), session_catalog.active_providers.as_ref());
        Ok((state, session_catalog))
    }

    /// 원본 `#revalidateAuthFailure` (#8256):
    /// 로드 시점에 기록된 프리셋 자격 실패가 지금도 유효한지 호스트에 다시 물어본다.
    /// 질의 도중 세션 상태가 새로 고쳐졌으면(`auth_revision` 변동) 낡은 답을 버린다.
    async fn revalidate_auth_failure(&self, session: &Arc<Session>) {
        let revision = session.lock().auth_revision;
        let Ok(config) = session.link.query("config.list/get", json!({}), None).await else {
            return;
        };
        let model_preset = self.startup_model_preset.clone().or_else(|| state::active_model_preset_from_config(&config));
        if model_preset.is_none() {
            let mut st = session.lock();
            if st.auth_revision == revision {
                st.auth_failure = None;
            }
            return;
        }
        let Ok(profiles) = session.link.query("models.profiles.list", json!({}), None).await else {
            return;
        };
        let failure = state::preset_auth_failure(&config, &profiles, model_preset.as_deref()).map(|(_, msg)| msg);
        let mut st = session.lock();
        if st.auth_revision != revision {
            return;
        }
        st.auth_failure = failure;
    }

    /// `session/close`: 진행 중인 제자리 재부착보다 닫기가 항상 이긴다(`755f4a3bcf`, `ca269fb154`, `a85ef6fcc9`).
    async fn close_session(self: &Arc<Self>, params: &Value) -> Result<Value, RpcError> {
        let id = Self::session_id(params)?.to_string();
        // 닫기 시작을 먼저 표시해 세대가 오르기 전 실패한 재부착도 `gjcRecoverFailed`를 보내지 않게 한다(`a85ef6fcc9`).
        lock(&self.tearing_down).insert(id.clone());
        let _teardown_guard = TeardownGuard { agent: self.clone(), id: id.clone() };
        let reattaching = lock(&self.reattaching_sessions).get(&id).cloned();
        if reattaching.is_some() {
            self.advance_session_epoch(&id);
        }
        if let Some(mut rx) = reattaching {
            let _ = rx.wait_for(|done| *done).await;
        }
        self.advance_session_epoch(&id);
        let session = lock(&self.sessions).remove(&id);
        let was_owned = lock(&self.owned_session_ids).remove(&id);
        lock(&self.unrecoverable_sessions).remove(&id);
        lock(&self.known_session_cwds).remove(&id);
        lock(&self.known_session_metadata).remove(&id);
        lock(&self.ephemeral_session_ids).remove(&id);
        if let Some(session) = session {
            self.release(&session).await?;
        } else if was_owned && !self.direct_only {
            match self.broker.close(&id).await {
                Ok(()) => {}
                Err(BrokerError::Failed(e)) if matches!(e.code.as_str(), "resource_gone" | "not_found") => {}
                Err(e) => return Err(RpcError::adapter("terminal_uncertain", format!("ACP session cleanup is uncertain: {}", e.into_host_error().message))),
            }
        }
        Ok(json!({}))
    }

    /// 호스트를 끝내고(임시 세션이면 파일도 지운다). 브로커가 띄운 호스트는 브로커 `session.close`로 닫고, 터미널 호스트는 붙임만 푼다(원본 `#closeOwnedSession`).
    async fn release(&self, session: &Arc<Session>) -> Result<(), RpcError> {
        let closed_active = {
            let mut st = session.lock();
            st.closed = true;
            if let Some(admission) = st.pending_prompt_admission.as_mut()
                && admission.rejected.is_none()
            {
                admission.rejected = Some(RpcError::adapter("not_found", format!("Unknown session, not found: {}", session.id)));
            }
            st.active.take().and_then(|mut a| {
                let tx = a.tx.take()?;
                Some((tx, a.acknowledged, a.corr, a.emitted, a.started))
            })
        };
        if let Some((tx, acknowledged, corr, emitted, started)) = closed_active {
            let _ = tx.send(Terminal::Closed { reason: "session closed".into(), acknowledged, corr, emitted, started });
        }
        session.link.close();
        let child = lock(&session.child).take();
        if let Some(mut child) = child {
            let _ = tokio::task::spawn_blocking(move || link::terminate(&mut child)).await;
        }
        if session.ephemeral {
            self.remove_files(&session.id, &session.cwd);
        }
        if session.lifecycle == Lifecycle::Broker {
            match self.broker.close(&session.id).await {
                // 이미 사라진 호스트는 닫힌 것이다(원본 `#isAlreadyGone`).
                Ok(()) => {}
                Err(BrokerError::Failed(e)) if matches!(e.code.as_str(), "resource_gone" | "not_found") => {}
                Err(e) => return Err(RpcError::adapter("terminal_uncertain", format!("ACP session cleanup is uncertain: {}", e.into_host_error().message))),
            }
        }
        Ok(())
    }

    fn remove_files(&self, id: &str, cwd: &Path) {
        for info in gjc_session::session::list(&self.paths, cwd) {
            if info.id == id {
                let _ = std::fs::remove_file(&info.path);
            }
        }
    }

    async fn delete_session(self: &Arc<Self>, params: &Value) -> Result<Value, RpcError> {
        let id = Self::session_id(params)?.to_string();
        // 터미널 호스트가 쥔 세션을 지운다고 하면 하지도 않은 삭제를 했다고 답하지 않고 거절한다(원본 `deleteSession`).
        if lock(&self.sessions).get(&id).is_some_and(|s| s.lifecycle == Lifecycle::Foreign) {
            return Err(RpcError::adapter("operation_prohibited", format!("ACP session {id} is owned by its terminal host; delete it from that session instead.")));
        }
        lock(&self.tearing_down).insert(id.clone());
        let _teardown_guard = TeardownGuard { agent: self.clone(), id: id.clone() };
        let reattaching = lock(&self.reattaching_sessions).get(&id).cloned();
        if reattaching.is_some() {
            self.advance_session_epoch(&id);
        }
        if let Some(mut rx) = reattaching {
            let _ = rx.wait_for(|done| *done).await;
        }
        self.advance_session_epoch(&id);
        let live = lock(&self.sessions).remove(&id);
        lock(&self.unrecoverable_sessions).remove(&id);
        lock(&self.known_session_cwds).remove(&id);
        lock(&self.known_session_metadata).remove(&id);
        lock(&self.owned_session_ids).remove(&id);
        lock(&self.ephemeral_session_ids).remove(&id);
        if let Some(session) = live {
            let cwd = session.cwd.clone();
            self.release(&session).await?;
            // 브로커가 띄운 세션의 기록은 브로커 `session.delete`로 지운다. 브로커를 쓸 수 없으면 직접 지운다.
            if session.lifecycle == Lifecycle::Broker {
                let cwd_text = cwd.to_string_lossy().into_owned();
                match self.broker.saved_path(&id, &cwd_text).await {
                    Ok(SavedSessionResolution::Found(path)) => match self.broker.delete(&id, &path, &cwd_text).await {
                        Ok(()) => return Ok(json!({})),
                        Err(BrokerError::Unavailable(_)) => {}
                        Err(e) => return Err(broker_rpc(e)),
                    },
                    Ok(SavedSessionResolution::Missing { .. }) => return Ok(json!({})),
                    Err(BrokerError::Unavailable(_)) => {}
                    Err(e) => return Err(broker_rpc(e)),
                }
            }
            self.remove_files(&id, &cwd);
            return Ok(json!({}));
        }
        // 알 수 없는 세션은 아무 일도 하지 않는다(원본 `deleteSession`).
        let root = self.paths.sessions_root();
        if let Ok(dirs) = std::fs::read_dir(root) {
            for dir in dirs.flatten() {
                for info in gjc_session::session::list_dir(&dir.path()) {
                    if info.id == id {
                        let _ = std::fs::remove_file(&info.path);
                    }
                }
            }
        }
        Ok(json!({}))
    }

    /// `session/list` (#7728): 브로커 색인 행과 읽기 전용 저장 기록(`SessionManager`)을 병합하고
    /// 세션 id별로 중복 제거(살아 있는 색인 행 우선)·mtime 내림차순 정렬·불변 스냅숏 커서로 페이지네이션한다.
    async fn list_sessions(&self, params: &Value) -> Result<Value, RpcError> {
        let cwd = param(params, "cwd").filter(|c| !c.is_empty());
        if let Some(cwd) = cwd
            && !Path::new(cwd).is_absolute()
        {
            return Err(RpcError::plain(format!("ACP cwd must be an absolute path: {cwd}")));
        }
        let canonical_cwd = cwd.map(broker::canonical_cwd);
        let cursor = param(params, "cursor").filter(|c| !c.is_empty());
        let page = if let Some(cursor) = cursor {
            lock(&self.list_cursors).resume(cursor, canonical_cwd.as_deref())?
        } else {
            let rows = self.session_history(cwd, canonical_cwd.as_deref()).await?;
            lock(&self.list_cursors).start(canonical_cwd, rows)
        };
        let live_metadata = lock(&self.known_session_metadata).clone();
        let sessions = tokio::task::spawn_blocking(move || broker::render_session_infos(&page.rows, &live_metadata))
            .await
            .map_err(|e| RpcError::adapter("unavailable", format!("Failed to render ACP session list: {e}")))?;
        let mut out = json!({"sessions": sessions});
        if let Some(next_cursor) = page.next_cursor {
            out["nextCursor"] = json!(next_cursor);
        }
        Ok(out)
    }

    async fn session_history(&self, cwd: Option<&str>, canonical_cwd: Option<&str>) -> Result<Vec<broker::SessionHistoryRow>, RpcError> {
        let mut ephemeral: HashSet<String> = lock(&self.ephemeral_session_ids).clone();
        for s in lock(&self.sessions).values() {
            if s.ephemeral {
                ephemeral.insert(s.id.clone());
            }
        }
        let live_metadata = lock(&self.known_session_metadata).clone();
        let mut indexed_ids: HashSet<String> = HashSet::new();
        let mut indexed_rows: Vec<broker::IndexedSessionRow> = Vec::new();
        if !self.direct_only {
            match self.broker.list().await {
                Ok(listed) => {
                    let listed: Vec<Value> = listed
                        .into_iter()
                        .filter(|item| item.get("sessionId").and_then(Value::as_str).is_none_or(|id| !ephemeral.contains(id)))
                        .collect();
                    for item in &listed {
                        if let Some(id) = item.get("sessionId").and_then(Value::as_str) {
                            indexed_ids.insert(id.to_string());
                        }
                    }
                    let mut scoped: Vec<Value> = Vec::new();
                    let mut scoped_ids: HashSet<String> = HashSet::new();
                    for row in listed {
                        let (Some(id), Some(row_cwd)) = (row.get("sessionId").and_then(Value::as_str), row.pointer("/locator/cwd").and_then(Value::as_str)) else {
                            continue;
                        };
                        let Some(want_cwd) = canonical_cwd else {
                            scoped.push(row);
                            continue;
                        };
                        if row_cwd != want_cwd {
                            continue;
                        }
                        if !scoped_ids.insert(id.to_string()) {
                            return Err(RpcError::adapter("conflict", format!("Broker returned duplicate session id: {id}")));
                        }
                        if let Some(known) = lock(&self.known_session_cwds).get(id).cloned()
                            && broker::canonical_cwd(&known.to_string_lossy()) != want_cwd
                        {
                            return Err(RpcError::adapter("conflict", format!("ACP session {id} has conflicting cwd authority.")));
                        }
                        lock(&self.known_session_cwds).insert(id.to_string(), PathBuf::from(want_cwd));
                        scoped.push(row);
                    }
                    indexed_rows = broker::indexed_session_rows(&scoped, &live_metadata);
                }
                Err(BrokerError::Unavailable(_)) => {}
                Err(e) => return Err(broker_rpc(e)),
            }
        }
        let paths = self.paths.clone();
        let raw_cwd = cwd.map(str::to_string);
        let canon = canonical_cwd.map(str::to_string);
        let transcripts = tokio::task::spawn_blocking(move || broker::list_saved_transcripts(&paths, raw_cwd.as_deref(), canon.as_deref()))
            .await
            .map_err(|e| RpcError::adapter("unavailable", format!("Saved ACP sessions could not be listed: {e}")))?
            .into_iter()
            .filter(|t| !ephemeral.contains(&t.session_id))
            .collect::<Vec<_>>();
        Ok(broker::merge_session_history(&indexed_rows, &indexed_ids, &transcripts))
    }

    async fn set_mode(&self, params: &Value) -> Result<Value, RpcError> {
        let id = Self::session_id(params)?;
        let mode = param(params, "modeId").unwrap_or("");
        if mode != state::DEFAULT_MODE && mode != state::PLAN_MODE {
            return Err(RpcError::plain(format!("Unsupported ACP mode: {mode}")));
        }
        if mode == state::PLAN_MODE {
            return Err(RpcError::adapter("unsupported", "ACP plan mode is not available because this ACP session has no host plan-mode lifecycle."));
        }
        let session = self.session(id)?;
        session.update(json!({"sessionUpdate": "current_mode_update", "currentModeId": state::DEFAULT_MODE}));
        Ok(json!({}))
    }

    async fn set_config(&self, params: &Value) -> Result<Value, RpcError> {
        let id = Self::session_id(params)?;
        let session = self.session(id)?;
        let config_id = param(params, "configId").unwrap_or("");
        let Some(value) = param(params, "value") else {
            return Err(RpcError::plain(format!("Unsupported boolean ACP config option: {config_id}")));
        };
        let mut resolved_state: Option<Value> = None;
        match config_id {
            state::MODE_ID => {
                self.set_mode(&json!({"sessionId": id, "modeId": value})).await?;
            }
            state::MODEL_ID => {
                let config = session.link.query("config.list/get", json!({}), None).await.map_err(host_error)?;
                let active_preset = self.startup_model_preset.clone().or_else(|| state::active_model_preset_from_config(&config));
                if active_preset.is_none() {
                    session.link.control("model.set", json!({"id": value})).await.map_err(host_error)?;
                } else if value != state::CUSTOM_MODEL_PRESET {
                    session.link.control("model.profile.set", json!({"id": value})).await.map_err(host_error)?;
                }
            }
            state::THINKING_ID => {
                // #8246: 같은 모드의 모델 카탈로그를 thinking 설정 갱신 안에서 재사용하고, 결과 상태도 한 번만 만든다.
                let (before_state, before_catalog) = self.resolve_session_state(&session, false, None).await?;
                let allowed = before_state["configOptions"]
                    .as_array()
                    .and_then(|o| o.iter().find(|o| o["id"] == state::THINKING_ID))
                    .is_some_and(|o| o["options"].as_array().is_some_and(|l| l.iter().any(|l| l["value"] == value)));
                if !allowed {
                    return Err(RpcError::plain(format!("Unsupported thinking level: {value}")));
                }
                session.link.control("thinking.set", json!({"level": value})).await.map_err(host_error)?;
                let (after_state, _) = self.resolve_session_state(&session, false, Some(&before_catalog)).await?;
                let current_value = after_state["configOptions"]
                    .as_array()
                    .and_then(|o| o.iter().find(|o| o["id"] == state::THINKING_ID))
                    .and_then(|o| o.get("currentValue"))
                    .and_then(Value::as_str);
                if current_value != Some(value) {
                    return Err(RpcError::plain(format!(
                        "Thinking level was not applied: requested {value}, current {}",
                        current_value.unwrap_or("unknown")
                    )));
                }
                resolved_state = Some(after_state);
            }
            other => {
                let Some(operation) = state::config_control(other) else {
                    return Err(RpcError::plain(format!("Unknown ACP config option: {other}")));
                };
                session.link.control(operation, json!({"mode": value})).await.map_err(host_error)?;
            }
        }
        let final_state = match resolved_state {
            Some(state) => state,
            None => self.session_state(&session, false).await?,
        };
        let options = final_state["configOptions"].clone();
        session.update(json!({"sessionUpdate": "config_option_update", "configOptions": options}));
        Ok(json!({"configOptions": options}))
    }

    /// `session/cancel`: 호스트에 중단을 알린다(원본 `cancel`). 자격 재확인 대기 중인 프롬프트도 취소 표시한다(#8256).
    async fn cancel(&self, session: &Arc<Session>) {
        let should_abort_host = {
            let mut st = session.lock();
            if let Some(active) = st.active.as_mut() {
                active.cancel_requested = true;
                true
            } else if let Some(admission) = st.pending_prompt_admission.as_mut() {
                admission.cancelled = true;
                false
            } else {
                false
            }
        };
        if should_abort_host {
            let _ = session.link.control("turn.abort", json!({})).await;
        }
    }

    /// 허락 요청을 호스트에서 길어 올려 클라이언트에 묻는다(원본은 호스트가 역방향 요청을 보낸다).
    async fn permission_loop(self: Arc<Self>, session: Arc<Session>) {
        loop {
            tokio::time::sleep(POLL).await;
            let (closed, active) = {
                let st = session.lock();
                (st.closed, st.active.is_some() || !st.control_turn_correlations.is_empty())
            };
            if closed {
                return;
            }
            if !active {
                continue;
            }
            if let Ok(asks) = session.link.query("ask.requests.list", json!({}), None).await {
                for request in state::page_items(&asks) {
                    let Some(request_id) = request.get("id").and_then(Value::as_str).map(str::to_string) else { continue };
                    // 같은 요청 id는 한 번만 묻는다(여러 질문이면 요청마다 새 id가 붙는다).
                    if !session.lock().perm_seen.insert(request_id.clone()) {
                        continue;
                    }
                    tokio::spawn(self.clone().ask_question(session.clone(), request_id, request));
                }
            }
            let Ok(listed) = session.link.query("permission.requests.list", json!({}), None).await else { continue };
            for request in listed.get("requests").and_then(Value::as_array).cloned().unwrap_or_default() {
                let Some(request_id) = request.get("id").and_then(Value::as_str).map(str::to_string) else { continue };
                if !session.lock().perm_seen.insert(request_id.clone()) {
                    continue;
                }
                tokio::spawn(self.clone().ask_client(session.clone(), request_id, request));
            }
        }
    }

    /// 대기 중인 `ask` 질문을 허락 요청의 선택지로 바꿔 클라이언트에 묻는다(원본 `createSdkPermissionAskAnswerSource`, `sdk/bus/index.ts` 2262).
    /// 고르는 질문만 다룬다. 글로 답하는 질문은 선택지로 나타낼 수 없어 답 없이 둔다.
    async fn ask_question(self: Arc<Self>, session: Arc<Session>, request_id: String, request: Value) {
        // 클라이언트가 `elicitation.form`을 알리면 허락 요청 대신 폼 청구가 답 원천이다(원본 `createSdkUiAskAnswerSource`, `sdk/bus/index.ts` 2176).
        if self.elicits() {
            return self.ask_elicit(session, request_id, request).await;
        }
        // 선택지로 나타낼 수 없는 질문(글 입력)과 보낼 선택지가 없는 질문은 원본 답 원천이 `undefined`를 돌려줘 질문이 취소로 끝난다.
        if request["interaction"] != "selector" {
            self.cancel_ask(&session, &request_id).await;
            return;
        }
        let all: Vec<String> = request["options"].as_array().map(|o| o.iter().filter_map(|l| l.as_str().map(str::to_string)).collect()).unwrap_or_default();
        let transitions = request["transitionCount"].as_u64().filter(|n| *n > 0).map(|n| (n as usize).min(all.len())).unwrap_or(0);
        let bridged = all.get(..all.len().saturating_sub(transitions)).unwrap_or(&[]);
        let controls: Vec<&Value> = request["controls"].as_array().map(|c| c.iter().filter(|c| c["enabled"] == true).collect()).unwrap_or_default();
        if bridged.is_empty() && controls.is_empty() {
            self.cancel_ask(&session, &request_id).await;
            return;
        }
        let recommended = request["recommendedIndex"].as_u64().and_then(|i| bridged.get(i as usize));
        let selected: Vec<&str> = request["selectedOptions"].as_array().map(|s| s.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        let mark = !selected.is_empty();
        let mut options: Vec<Value> = Vec::new();
        let mut answers: HashMap<String, Value> = HashMap::new();
        for (index, label) in bridged.iter().enumerate() {
            let id = format!("option:{index}");
            answers.insert(id.clone(), json!({"kind": "value", "value": label}));
            let name = if mark { format!("{}{label}", if selected.contains(&label.as_str()) { "[x] " } else { "[ ] " }) } else { label.clone() };
            let name = if Some(label) == recommended { format!("{name} (Recommended)") } else { name };
            options.push(json!({"optionId": id, "name": name, "kind": "allow_once"}));
        }
        for control in controls {
            let id = format!("control:{}", control["id"].as_str().unwrap_or(""));
            answers.insert(id.clone(), json!({"kind": "control", "controlId": control["id"]}));
            options.push(json!({"optionId": id, "name": control["label"], "kind": "allow_once"}));
        }
        let question = request["question"].clone();
        let params = json!({"sessionId": session.id, "toolCall": {"toolCallId": uuid::Uuid::new_v4().to_string(), "toolName": "ask", "title": question, "rawInput": {"question": question}}, "options": options});
        let answer = self.out.request("session/request_permission", params).await;
        let chosen = answer.ok().and_then(|r| {
            let decision = r.get("outcome").filter(|o| o.is_object()).cloned().unwrap_or(r);
            if decision.get("outcome").and_then(Value::as_str) != Some("selected") {
                return None;
            }
            answers.get(decision.get("optionId").and_then(Value::as_str)?).cloned()
        });
        match chosen {
            Some(answer) => {
                let _ = session.link.control("ask.answer", json!({"id": request_id, "answer": answer})).await;
            }
            // 취소·모르는 선택: 원본 답 원천이 `undefined`를 돌려주고 질문 도구가 실행을 멈추며 중단으로 끝난다.
            None => self.cancel_ask(&session, &request_id).await,
        }
    }

    /// 클라이언트가 폼 청구(`elicitation.form`)를 알렸는가.
    fn elicits(&self) -> bool {
        lock(&self.caps).pointer("/elicitation/form").is_some_and(|f| !f.is_null())
    }

    /// 질문을 `elicitation/create` 폼으로 묻는다. 고르는 질문은 `oneOf` 선택지(`option:<i>`·`control:<id>`), 글 질문은 선택지 없는 문자열이다.
    /// 수락하지 않았거나 값이 없거나 모르는 선택이면 답 없이 닫는다(원본은 `undefined`를 돌려준다).
    async fn ask_elicit(self: Arc<Self>, session: Arc<Session>, request_id: String, request: Value) {
        let selector = request["interaction"] == "selector";
        let mut choices: HashMap<String, Value> = HashMap::new();
        let mut one_of: Vec<Value> = Vec::new();
        if selector {
            for (index, label) in request["options"].as_array().into_iter().flatten().filter_map(Value::as_str).enumerate() {
                let value = format!("option:{index}");
                choices.insert(value.clone(), json!({"kind": "value", "value": label}));
                one_of.push(json!({"const": value, "title": label}));
            }
            for control in request["controls"].as_array().into_iter().flatten().filter(|c| c["enabled"] == true) {
                let value = format!("control:{}", control["id"].as_str().unwrap_or(""));
                choices.insert(value.clone(), json!({"kind": "control", "controlId": control["id"]}));
                one_of.push(json!({"const": value, "title": control["label"]}));
            }
        }
        let mut value_schema = json!({"type": "string"});
        if !one_of.is_empty() {
            value_schema["oneOf"] = Value::Array(one_of);
        }
        let params = json!({
            "sessionId": session.id, "mode": "form", "message": request["question"],
            "requestedSchema": {"type": "object", "properties": {"value": value_schema}, "required": ["value"]},
        });
        let response = match self.out.request("elicitation/create", params).await {
            Ok(response) => Some(response),
            // 청구가 오류로 끝나면 답 원천이 던진 오류가 `ask` 도구의 실행 오류가 된다(원본, 실측).
            Err(error) => {
                let message = error["message"].as_str().unwrap_or("ACP reverse request failed.");
                let _ = session.link.control("ask.answer", json!({"id": request_id, "outcome": "failed", "message": message})).await;
                return;
            }
        };
        let value = response.as_ref().filter(|r| r["action"] == "accept").and_then(|r| r["content"]["value"].as_str());
        let answer = match value {
            Some(v) if selector => choices.get(v).cloned(),
            Some(v) => Some(json!({"kind": "value", "value": v})),
            None => None,
        };
        match answer {
            Some(answer) => {
                let _ = session.link.control("ask.answer", json!({"id": request_id, "answer": answer})).await;
            }
            None => self.cancel_ask(&session, &request_id).await,
        }
    }

    /// 질문을 답 없이 닫는다: 호스트의 질문 도구가 실행을 멈추고 중단 결과로 끝난다(`ask.answer`의 `outcome:"cancelled"`).
    async fn cancel_ask(&self, session: &Arc<Session>, request_id: &str) {
        let _ = session.link.control("ask.answer", json!({"id": request_id, "outcome": "cancelled"})).await;
    }

    async fn ask_client(self: Arc<Self>, session: Arc<Session>, request_id: String, request: Value) {
        let params = json!({"sessionId": session.id, "toolCall": request["toolCall"], "options": request["options"]});
        let answer = self.out.request("session/request_permission", params).await;
        let normalized = answer.ok().and_then(|r| normalize_permission_outcome(&r));
        match normalized {
            Some(outcome) if outcome.get("outcome").and_then(Value::as_str) == Some("selected") => {
                if let Some(option_id) = outcome.get("optionId").and_then(Value::as_str) {
                    let mut payload = json!({"sessionId": session.id, "id": request_id, "optionId": option_id});
                    // #8249: 4096 UTF-16 단위로 제한된 comment를 `permission.respond`에 전달한다.
                    if let Some(comment) = outcome.get("comment").and_then(Value::as_str) {
                        payload["comment"] = json!(comment);
                    }
                    let _ = session.link.control("permission.respond", payload).await;
                    return;
                }
                let _ = session.link.control("permission.respond", json!({"sessionId": session.id, "id": request_id, "outcome": "cancelled"})).await;
            }
            _ => {
                let _ = session.link.control("permission.respond", json!({"sessionId": session.id, "id": request_id, "outcome": "cancelled"})).await;
            }
        }
    }

    async fn prompt(self: &Arc<Self>, params: &Value) -> (Result<Value, RpcError>, Option<After>) {
        self.prompt_inner(params, false).await
    }

    fn prompt_inner<'a>(self: &'a Arc<Self>, params: &'a Value, rebound: bool) -> PromptFuture<'a> {
        Box::pin(async move {
            let id = match Self::session_id(params) {
                Ok(id) => id.to_string(),
                Err(e) => return (Err(e), None),
            };
            let existing = lock(&self.sessions).get(&id).cloned();
            let session = match existing {
                Some(s) => s,
                None => {
                    let reattaching = lock(&self.reattaching_sessions).get(&id).cloned();
                    if let Some(mut rx) = reattaching {
                        let _ = rx.wait_for(|done| *done).await;
                        return self.prompt_inner(params, rebound).await;
                    }
                    let unrecoverable = lock(&self.unrecoverable_sessions).get(&id).cloned();
                    if let Some(unrecoverable) = unrecoverable {
                        return (Err(unrecoverable), None);
                    }
                    return (Err(RpcError::adapter("not_found", format!("Unknown session, not found: {id}"))), None);
                }
            };
            // Step 6 (`01bd003a76`, `535c0d2035`, `b6e8803907`):
            // 턴 사이에 호스트가 닫혔거나 다른 프로세스(터미널 핸드오버)로 endpoint가 옮겨졌으면 전송 전에 제자리 재부착한다.
            if !rebound && self.idle_for_reattach(&id, &session) {
                let changed = !session.is_current() || self.reconcile_endpoint_changed(&id, &session).await;
                if changed {
                    let _ = self.reattach_in_place(&id, &session).await;
                    return self.prompt_inner(params, true).await;
                }
            }
            let blocks: Vec<Value> = params.get("prompt").and_then(Value::as_array).cloned().unwrap_or_default();
            if prompt::is_progress(&blocks) {
                let busy = {
                    let st = session.lock();
                    st.active.is_some() || st.pending_prompt_admission.is_some()
                };
                if busy {
                    return (Err(RpcError::adapter("conflict", "ACP session already has an active prompt.")), None);
                }
                return (self.progress(&session).await, None);
            }
            let payload = match prompt::payload(&blocks) {
                Ok(p) => p,
                Err(r) => return (Err(RpcError::adapter(r.code, r.message)), None),
            };
            if prompt::is_unavailable_slash(&payload.text) {
                return (Err(RpcError::adapter("unsupported", "/import-session is not available in ACP sessions.")), None);
            }
            let client_ref = uuid::Uuid::new_v4().to_string();
            let skill = prompt::skill_invocation(&blocks);
            let invocation_kind = if skill.is_some() { "skill" } else { "prompt" };
            // 한 요청 프레임은 256 KiB를 넘을 수 없다(원본 `acp-agent.ts` 2597–2641). 넘는 이미지는 `turn.image.*` 업로드로 올려 한 번 쓰는 id로 가리킨다.
            let stage_images = skill.is_none()
                && !payload.images.is_empty()
                && prompt_frame_bytes(&json!({"text": payload.text, "images": images_json(&payload.images)}), &client_ref, false) > MAX_PROMPT_FRAME_BYTES;
            let dispatch_bytes = match &skill {
                Some((name, args)) => prompt_frame_bytes(&json!({"name": name, "args": args}), &client_ref, true),
                None if stage_images => {
                    let placeholders: Vec<Value> = payload.images.iter().map(|_| json!({"id": PROMPT_FRAME_ID_PLACEHOLDER})).collect();
                    prompt_frame_bytes(&json!({"text": payload.text, "stagedImages": placeholders}), &client_ref, false)
                }
                None => prompt_frame_bytes(&json!({"text": payload.text, "images": images_json(&payload.images)}), &client_ref, false),
            };
            if dispatch_bytes > MAX_PROMPT_FRAME_BYTES {
                return (
                    Err(RpcError::adapter(
                        "invalid_input",
                        format!("ACP prompt text is {} KiB, over the {} KiB transport limit. Shorten the prompt text.", dispatch_bytes.div_ceil(1024), MAX_PROMPT_FRAME_BYTES / 1024),
                    )),
                    None,
                );
            }
            if stage_images && payload.images.len() > MAX_STAGED_PROMPT_IMAGES {
                return (
                    Err(RpcError::adapter(
                        "invalid_input",
                        format!("ACP prompt carries {} images; at most {MAX_STAGED_PROMPT_IMAGES} fit when they exceed the inline transport limit.", payload.images.len()),
                    )),
                    None,
                );
            }

            // #8256: 소유권 검사 후 `auth_failure`가 있으면 프롬프트 입장 예약을 잡고 호스트 자격 재확인을 수행한다.
            let needs_recheck = {
                let mut st = session.lock();
                if st.pending_first_prompt_retry {
                    return (Err(RpcError::adapter("conflict", "ACP session is retrying its first prompt.")), None);
                }
                if st.active.is_some() || st.pending_prompt_admission.is_some() {
                    return (Err(RpcError::adapter("conflict", "ACP session already has an active prompt.")), None);
                }
                if st.auth_failure.is_some() {
                    let reservation_id = self.next_admission_id.fetch_add(1, Ordering::SeqCst);
                    st.pending_prompt_admission = Some(AdmissionReservation { id: reservation_id, cancelled: false, rejected: None });
                    Some(reservation_id)
                } else {
                    None
                }
            };
            let mut admission_guard = needs_recheck.map(|reservation_id| AdmissionGuard {
                session: session.clone(),
                reservation_id,
                armed: true,
            });
            if let Some(reservation_id) = needs_recheck {
                self.revalidate_auth_failure(&session).await;
                // 재확인 도중 세션이 닫히거나 교체되었는지 반드시 다시 확인한다(#8256).
                if !lock(&self.sessions).get(&id).is_some_and(|cur| Arc::ptr_eq(cur, &session)) {
                    return (Err(RpcError::adapter("not_found", format!("Unknown session, not found: {id}"))), None);
                }
                let st = session.lock();
                if let Some(admission) = st.pending_prompt_admission.as_ref().filter(|r| r.id == reservation_id) {
                    if let Some(rejected) = &admission.rejected {
                        return (Err(rejected.clone()), None);
                    }
                    if admission.cancelled {
                        return (Ok(json!({"stopReason": "cancelled"})), None);
                    }
                }
                if let Some(auth_msg) = &st.auth_failure {
                    return (Err(RpcError::adapter("authentication_failed", auth_msg.clone())), None);
                }
            }

            let (tx, mut rx) = oneshot::channel();
            {
                let mut st = session.lock();
                if let Some(guard) = admission_guard.as_mut() {
                    if st.pending_prompt_admission.as_ref().is_some_and(|r| r.id == guard.reservation_id) {
                        st.pending_prompt_admission = None;
                    }
                    guard.disarm();
                }
                if st.closed {
                    return (Err(RpcError::adapter("not_found", format!("Unknown session, not found: {id}"))), None);
                }
                if st.pending_first_prompt_retry {
                    return (Err(RpcError::adapter("conflict", "ACP session is retrying its first prompt.")), None);
                }
                if st.active.is_some() || st.pending_prompt_admission.is_some() {
                    return (Err(RpcError::adapter("conflict", "ACP session already has an active prompt.")), None);
                }
                st.active = Some(session::Active {
                    corr: None,
                    acknowledged: false,
                    awaiting_admission: false,
                    deferred: Vec::new(),
                    emitted: String::new(),
                    progress: mapper::Progress::default(),
                    cancel_requested: false,
                    started: false,
                    tx: Some(tx),
                });
            }

            // 큰 이미지는 보내기 전에 올려 둔다(원본 `AcpPromptImageStaging.stage`, 되울림보다 앞선다). 실패하면 올린 것을 모두 버린다.
            let mut staged: Vec<String> = Vec::new();
            if stage_images {
                for (data, mime) in &payload.images {
                    match stage_image(&session, data, mime, &client_ref).await {
                        Ok(image_id) => staged.push(image_id),
                        Err(error) => {
                            discard_images(&session, &staged).await;
                            session.lock().active = None;
                            return (Err(error), Some(After::TurnEnd(id, false)));
                        }
                    }
                }
            }
            // 사용자 메시지를 되울리고, 일하는 중임을 알린다(원본 `#submitPrompt`).
            for block in blocks.iter().filter(|b| match b["type"].as_str() {
                Some("text") => b["text"].as_str().is_some_and(|t| !t.is_empty()),
                Some("image") => true,
                _ => false,
            }) {
                session.update(json!({"sessionUpdate": "user_message_chunk", "content": block}));
            }
            session.lock().pending_working = 1;

            let submit_fut = async {
                match skill {
                    Some((name, args)) => session.link.control("skill.invoke", json!({"name": name, "args": args, "clientRef": client_ref})).await,
                    None => {
                        let mut input = json!({"text": payload.text, "clientRef": client_ref});
                        if stage_images {
                            input["stagedImages"] = json!(staged.iter().map(|image_id| json!({"id": image_id})).collect::<Vec<_>>());
                        } else if !payload.images.is_empty() {
                            input["images"] = json!(images_json(&payload.images));
                        }
                        session.link.control("turn.prompt", input).await
                    }
                }
            };

            // #7867: 사전 검사(긴 프롬프트 전 압축 등)로 ack가 지연될 때 `turn.result`로 `admitted`·`accepted`·`in_flight`를 확인한다.
            let submitted = tokio::time::timeout(self.admission_recheck_interval, submit_fut).await;
            match submitted {
                Ok(Ok(ack)) => {
                    let ids = (ack.get("commandId").and_then(Value::as_str), ack.get("turnId").and_then(Value::as_str));
                    if let (Some(command), Some(turn)) = ids {
                        session.acknowledge(command.to_string(), turn.to_string());
                    }
                }
                Ok(Err(e)) => {
                    if !is_uncertain_transport_error(&e) {
                        if !staged.is_empty() {
                            discard_images(&session, &staged).await;
                        }
                        {
                            let mut st = session.lock();
                            st.active = None;
                            st.pending_working = 0;
                        }
                        return (Err(host_error(e)), Some(After::TurnEnd(id, false)));
                    }
                    // 보낸 뒤 연결이 끊겼거나 응답 시간이 다 됨: `turn.result` 복구를 시도한다(재전송 금지).
                    match self.recover_uncertain_prompt(&session, &id, invocation_kind, &client_ref, false, &e.message).await {
                        AdmittedPoll::Continue => {}
                        AdmittedPoll::Settled(res) => return res,
                    }
                }
                Err(_) => {
                    // ack 대기 시간 초과: 호스트에 `turn.result`를 물어 `admitted`·`accepted`·`in_flight`면 세션을 살려 둔다(#7867).
                    match self
                        .recover_uncertain_prompt(&session, &id, invocation_kind, &client_ref, false, "acknowledgement timeout")
                        .await
                    {
                        AdmittedPoll::Continue => {}
                        AdmittedPoll::Settled(res) => return res,
                    }
                }
            }

            // 턴 종결 대기 루프: `awaiting_admission`일 때 무활동이면 포기하지 않고 `turn.result`를 다시 읽는다(#7867).
            loop {
                let awaiting_admission = session.lock().active.as_ref().is_some_and(|a| a.awaiting_admission);
                let terminal = if awaiting_admission {
                    match tokio::time::timeout(self.admission_recheck_interval, &mut rx).await {
                        Ok(res) => res,
                        Err(_) => {
                            let acked = session.lock().active.as_ref().is_some_and(|a| a.acknowledged);
                            match self
                                .recover_uncertain_prompt(&session, &id, invocation_kind, &client_ref, acked, "inactivity while admitted")
                                .await
                            {
                                AdmittedPoll::Continue => continue,
                                AdmittedPoll::Settled(res) => return res,
                            }
                        }
                    }
                } else {
                    (&mut rx).await
                };
                match terminal {
                    Ok(Terminal::Stopped(reason)) => return (Ok(json!({"stopReason": reason})), Some(After::TurnEnd(id, true))),
                    Ok(Terminal::Failed(outcome)) => return (Err(failed_outcome_rpc(&outcome)), Some(After::TurnEnd(id, false))),
                    Ok(Terminal::Closed { reason, acknowledged: acked, corr: mut corr_opt, emitted, started }) => {
                        if self.disposed.load(Ordering::SeqCst) || lock(&self.tearing_down).contains(&id) {
                            return (Err(RpcError::adapter("connection_closed", reason)), None);
                        }
                        // #7867: 호스트 연결만 끊겼고 호스트 프로세스는 살아 있을 수 있다.
                        // 먼저 살아 있는 호스트에 다시 붙어 `turn.result`로 프롬프트 운명을 확인해 보고,
                        // 확인되지 않을 때만 `terminal_uncertain` + 배경 재부착으로 넘어간다.
                        let mut reattached_live = false;
                        if !self.direct_only
                            && !session.ephemeral
                            && let Ok(Some(reconnected)) = self.attach_live(&session.cwd, &id, false).await
                        {
                            let query_input = match (&corr_opt, acked) {
                                (Some((c, t)), true) => json!({"kind": invocation_kind, "commandId": c, "turnId": t}),
                                _ => json!({"kind": invocation_kind, "clientRef": client_ref}),
                            };
                            if let Ok(Ok(resp)) = tokio::time::timeout(STATUS_QUERY_TIMEOUT, reconnected.link.query("turn.result", query_input, None)).await {
                                let existing_ref = corr_opt.as_ref().map(|(c, t)| (c.as_str(), t.as_str()));
                                match classify_turn_result(&id, invocation_kind, &client_ref, existing_ref, acked, &resp) {
                                    TurnResultVerdict::PreflightRejected { code, message, .. } => {
                                        self.swap_live_session(&id, &session, reconnected);
                                        return (Err(RpcError::adapter(&code, message)), Some(After::TurnEnd(id, false)));
                                    }
                                    TurnResultVerdict::TerminalStopped { reason, final_text, .. } => {
                                        self.swap_live_session(&id, &session, reconnected.clone());
                                        if let Some(text) = final_text.as_deref() {
                                            reconnected.emit_final_text_tail(&emitted, text, false);
                                        }
                                        return (Ok(json!({"stopReason": reason})), Some(After::TurnEnd(id, true)));
                                    }
                                    TurnResultVerdict::TerminalFailed { mut outcome, .. } => {
                                        self.swap_live_session(&id, &session, reconnected);
                                        outcome["__observed"] = json!(started);
                                        return (Err(failed_outcome_rpc(&outcome)), Some(After::TurnEnd(id, false)));
                                    }
                                    TurnResultVerdict::Active { corr, .. } => {
                                        // 살아 있는 호스트에 이미 다시 붙었고 턴 상관 id도 알았다: 즉시 세션을 교체한다.
                                        corr_opt = Some(corr);
                                        self.swap_live_session(&id, &session, reconnected);
                                        reattached_live = true;
                                    }
                                    TurnResultVerdict::Uncertain(_) => {
                                        Self::retire_session_local(&reconnected);
                                    }
                                }
                            } else {
                                Self::retire_session_local(&reconnected);
                            }
                        }
                        let corr_ref = corr_opt.as_ref().map(|(c, t)| (c.as_str(), t.as_str()));
                        let uncertain = RpcError::adapter(
                            "terminal_uncertain",
                            uncertain_prompt_message(&id, &reason, invocation_kind, &client_ref, corr_ref),
                        );
                        if !reattached_live {
                            self.fail_and_reattach_session(&id, &session, uncertain.clone());
                        }
                        return (Err(uncertain), None);
                    }
                    Err(_) => return (Err(RpcError::adapter("connection_closed", "ACP prompt was dropped.")), None),
                }
            }
        })
    }

    /// 원본 `#recoverUncertainPrompt` (#7867 / #7872):
    /// `turn.result`로 호스트 상태를 조회한다.
    /// - `admitted`·`accepted`·`in_flight`: 프롬프트와 연결을 유지한다(`admitted`면 `awaiting_admission = true`).
    /// - `PreflightRejected`(`receiptState: "missing"`): 확정 실패로 끝낸다.
    /// - `TerminalStopped` / `TerminalFailed`: 미룬 프레임과 끝 글 꼬리를 발행하고 정산한다.
    /// - 그 외 불확실: 정확한 `clientRef` 조회 안내가 담긴 `terminal_uncertain`을 내고 배경 재부착한다.
    async fn recover_uncertain_prompt(
        self: &Arc<Self>,
        session: &Arc<Session>,
        id: &str,
        invocation_kind: &'static str,
        client_ref: &str,
        acknowledged_at_lookup: bool,
        fallback_detail: &str,
    ) -> AdmittedPoll {
        let existing_corr = session.lock().active.as_ref().and_then(|a| a.corr.clone());
        let query_input = match (&existing_corr, acknowledged_at_lookup) {
            (Some((command_id, turn_id)), true) => json!({"kind": invocation_kind, "commandId": command_id, "turnId": turn_id}),
            _ => json!({"kind": invocation_kind, "clientRef": client_ref}),
        };
        let query_res = tokio::time::timeout(STATUS_QUERY_TIMEOUT, session.link.query("turn.result", query_input, None)).await;
        let response = match query_res {
            Ok(Ok(resp)) => resp,
            Ok(Err(e)) => {
                return self.finish_uncertain(session, id, invocation_kind, client_ref, existing_corr.as_ref(), &e.message);
            }
            Err(_) => {
                return self.finish_uncertain(session, id, invocation_kind, client_ref, existing_corr.as_ref(), "status query timeout");
            }
        };
        let existing_ref = existing_corr.as_ref().map(|(c, t)| (c.as_str(), t.as_str()));
        match classify_turn_result(id, invocation_kind, client_ref, existing_ref, acknowledged_at_lookup, &response) {
            TurnResultVerdict::Active { corr, awaiting_admission } => {
                let mut st = session.lock();
                if session.recover_deferred_frames(&mut st, &corr) {
                    // 미룬 프레임에 이미 종결 프레임이 들어 있어 정산까지 끝났다.
                    return AdmittedPoll::Continue;
                }
                if let Some(active) = st.active.as_mut() {
                    active.corr = Some(corr);
                    active.acknowledged = true;
                    active.awaiting_admission = awaiting_admission;
                }
                AdmittedPoll::Continue
            }
            TurnResultVerdict::PreflightRejected { code, message, .. } => {
                {
                    let mut st = session.lock();
                    st.active = None;
                    st.pending_working = 0;
                }
                AdmittedPoll::Settled((Err(RpcError::adapter(&code, message)), Some(After::TurnEnd(id.to_string(), false))))
            }
            TurnResultVerdict::TerminalStopped { reason, final_text, corr } => {
                let (cancel_requested, emitted) = {
                    let mut st = session.lock();
                    if session.recover_deferred_frames(&mut st, &corr) {
                        return AdmittedPoll::Continue;
                    }
                    session.flush_working(&mut st);
                    let active = st.active.take();
                    (
                        active.as_ref().is_some_and(|a| a.cancel_requested),
                        active.map(|a| a.emitted).unwrap_or_default(),
                    )
                };
                if let Some(text) = final_text.as_deref() {
                    session.emit_final_text_tail(&emitted, text, false);
                }
                let final_reason = if cancel_requested && reason == "end_turn" { "cancelled".to_string() } else { reason };
                AdmittedPoll::Settled((Ok(json!({"stopReason": final_reason})), Some(After::TurnEnd(id.to_string(), true))))
            }
            TurnResultVerdict::TerminalFailed { mut outcome, corr } => {
                let observed = {
                    let mut st = session.lock();
                    if session.recover_deferred_frames(&mut st, &corr) {
                        return AdmittedPoll::Continue;
                    }
                    session.flush_working(&mut st);
                    st.active.take().is_some_and(|a| a.started)
                };
                outcome["__observed"] = json!(observed);
                AdmittedPoll::Settled((Err(failed_outcome_rpc(&outcome)), Some(After::TurnEnd(id.to_string(), false))))
            }
            TurnResultVerdict::Uncertain(detail) => {
                let chosen = if detail.is_empty() { fallback_detail } else { detail.as_str() };
                self.finish_uncertain(session, id, invocation_kind, client_ref, existing_corr.as_ref(), chosen)
            }
        }
    }

    fn swap_live_session(&self, id: &str, old: &Arc<Session>, replacement: Arc<Session>) {
        if self.disposed.load(Ordering::SeqCst) || lock(&self.tearing_down).contains(id) {
            Self::retire_session_local(&replacement);
            return;
        }
        lock(&self.sessions).insert(id.to_string(), replacement.clone());
        lock(&self.known_session_cwds).insert(id.to_string(), replacement.cwd.clone());
        lock(&self.unrecoverable_sessions).remove(id);
        if replacement.lifecycle == Lifecycle::Broker {
            lock(&self.owned_session_ids).insert(id.to_string());
        } else {
            lock(&self.owned_session_ids).remove(id);
        }
        Self::retire_session_local(old);
    }

    fn finish_uncertain(
        self: &Arc<Self>,
        session: &Arc<Session>,
        id: &str,
        invocation_kind: &'static str,
        client_ref: &str,
        existing_corr: Option<&(String, String)>,
        detail: &str,
    ) -> AdmittedPoll {
        let corr_ref = existing_corr.map(|(c, t)| (c.as_str(), t.as_str()));
        let uncertain = RpcError::adapter("terminal_uncertain", uncertain_prompt_message(id, detail, invocation_kind, client_ref, corr_ref));
        {
            let mut st = session.lock();
            st.active = None;
            st.pending_working = 0;
        }
        if session.ephemeral || lock(&self.ephemeral_session_ids).contains(id) {
            let unrecoverable = RpcError::adapter(
                "ephemeral_session_unrecoverable",
                "ACP temporary session cannot be recovered after transport failure.",
            );
            self.fail_and_reattach_session(id, session, unrecoverable.clone());
            return AdmittedPoll::Settled((Err(unrecoverable), None));
        }
        self.fail_and_reattach_session(id, session, uncertain.clone());
        AdmittedPoll::Settled((Err(uncertain), None))
    }

    /// `/progress`: 호스트의 진행 질의를 글로 풀어 낸다(원본 `renderProgressSnapshot`).
    async fn progress(&self, session: &Arc<Session>) -> Result<Value, RpcError> {
        let snapshot = session.link.query("session.progress", json!({}), None).await.map_err(host_error)?;
        let Some(text) = super::progress_render::report_text(&snapshot) else {
            return Err(RpcError::adapter("unavailable", "SDK session.progress response omitted the progress snapshot."));
        };
        session.update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}));
        Ok(json!({"stopReason": "end_turn"}))
    }

    /// 불러온 세션의 이력을 `session/update`로 되살린다(원본 `#replayTranscriptPages`).
    async fn replay(&self, session: &Arc<Session>) -> Result<(), RpcError> {
        let mut cursor: Option<String> = None;
        let mut tools: HashMap<String, (String, Value)> = HashMap::new();
        let mut boundary_reported = false;
        for _ in 0..200 {
            let response = session.link.query_raw("transcript.list", json!({}), cursor.as_deref()).await.map_err(host_error)?;
            let result = response.get("result").filter(|r| r.is_object()).unwrap_or(&response);
            let page = result.get("page").cloned().unwrap_or(Value::Null);
            for item in page.get("items").and_then(Value::as_array).cloned().unwrap_or_default() {
                // 옛 기록에는 이미지 바이트가 없어, 재생이 그 한계를 한 번 알린다(원본 `gjcTranscriptImageReplay`).
                if !boundary_reported && item.get("body").is_some_and(Value::is_string) {
                    boundary_reported = true;
                    session.update(json!({"sessionUpdate": "session_info_update", "_meta": {"gjcTranscriptImageReplay": {"available": false, "reason": "historical_transcript_images_unavailable"}}}));
                }
                self.replay_item(session, &item, &mut tools);
            }
            cursor = page.get("continuationCursor").and_then(Value::as_str).map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(())
    }

    fn replay_item(&self, session: &Arc<Session>, item: &Value, tools: &mut HashMap<String, (String, Value)>) {
        let role = item.get("role").and_then(Value::as_str).unwrap_or("");
        let message_id = item.get("id").and_then(Value::as_str);
        let with_id = |mut update: Value| {
            if let Some(id) = message_id {
                update["messageId"] = json!(id);
            }
            update
        };
        let blocks = item.get("content").and_then(Value::as_array).cloned();
        if role == "user" || role == "assistant" {
            let blocks = blocks.unwrap_or_else(|| item.get("body").and_then(Value::as_str).map(|b| vec![json!({"type": "text", "text": b})]).unwrap_or_default());
            let kind = if role == "user" { "user_message_chunk" } else { "agent_message_chunk" };
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = block["text"].as_str().filter(|t| !t.is_empty()) {
                            session.update(with_id(json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}})));
                        }
                    }
                    Some("thinking") if role == "assistant" => {
                        if let Some(text) = block["thinking"].as_str().filter(|t| !t.is_empty()) {
                            session.update(with_id(json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": text}})));
                        }
                    }
                    Some("toolCall") if role == "assistant" => {
                        if let (Some(id), Some(name)) = (block["id"].as_str(), block["name"].as_str()) {
                            // #8243: 문자열로 저장된 인자를 JSON으로 정규화한다.
                            let args = mapper::normalize_replay_tool_arguments(block.get("arguments"));
                            session.update(mapper::tool_call_start(id, name, &args, None, &session.cwd, "pending"));
                            tools.insert(id.to_string(), (name.to_string(), args));
                        }
                    }
                    _ => {}
                }
            }
            return;
        }
        if role == "toolResult"
            && let Some(call_id) = item.get("toolCallId").and_then(Value::as_str)
            && let Some((start_name, args)) = tools.remove(call_id)
        {
            let name = item.get("toolName").and_then(Value::as_str).filter(|n| !n.is_empty()).map(str::to_string).unwrap_or(start_name);
            let content: Vec<Value> = blocks.unwrap_or_default().into_iter().filter(|b| b["type"] == "text").collect();
            let event = json!({"type": "tool_execution_end", "toolCallId": call_id, "toolName": name, "result": {"content": content}, "isError": item.get("isError") == Some(&Value::Bool(true))});
            let lookup = |_: &str| Some(args.clone());
            let mut progress = mapper::Progress::default();
            let mut ctx = mapper::Ctx { cwd: &session.cwd, tool_args: &lookup, progress: &mut progress };
            for update in mapper::map_event(&event, &mut ctx) {
                session.update(update);
            }
        }
    }
}

/// 조회의 쪽을 끝까지 읽어 항목을 모은다(원본 `collectModelCatalogContinuation`).
async fn collect_items(link: &HostLink, query: &str) -> Result<Vec<Value>, RpcError> {
    let mut items = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..100 {
        let response = link.query_raw(query, json!({}), cursor.as_deref()).await.map_err(host_error)?;
        let response = link::unwrap_response(response).map_err(host_error)?;
        let page = response.get("page").cloned().unwrap_or(Value::Null);
        items.extend(page.get("items").and_then(Value::as_array).cloned().unwrap_or_default());
        match page.get("continuationCursor").and_then(Value::as_str) {
            Some(next) if page.get("complete") != Some(&Value::Bool(true)) => cursor = Some(next.to_string()),
            _ => return Ok(items),
        }
    }
    Err(RpcError::adapter("protocol_error", format!("{query} exceeded the page budget.")))
}

fn with_id(id: &str, mut state: Value) -> Value {
    let mut out = json!({"sessionId": id});
    if let (Some(target), Some(source)) = (out.as_object_mut(), state.as_object_mut()) {
        target.append(source);
    }
    out
}

/// 원본 `acpAvailableCommandsFromSkills`: `progress`와 켜진 스킬(`skill:<이름>`).
fn available_commands(skills: Option<&Value>) -> Value {
    let mut commands = vec![json!({"name": "progress", "description": "Show read-only project progress overview"})];
    if let Some(skills) = skills {
        for item in state::page_items(skills) {
            let Some(name) = item.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()) else { continue };
            if commands.iter().any(|c| c["name"] == format!("skill:{name}")) {
                continue;
            }
            let description = item.get("description").and_then(Value::as_str).filter(|d| !d.is_empty()).map(str::to_string).unwrap_or_else(|| format!("Run the {name} skill"));
            commands.push(json!({"name": format!("skill:{name}"), "description": description, "input": {"hint": "[request]"}}));
        }
    }
    Value::Array(commands)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{SinkExt, StreamExt};
    use std::sync::atomic::AtomicUsize;
    use tokio::sync::mpsc::unbounded_channel;
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    fn test_agent(temp: &Path, direct_only: bool, mpreset: Option<String>, recheck_ms: u64) -> (Arc<Agent>, tokio::sync::mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = unbounded_channel::<String>();
        let out = Arc::new(Out::new(tx));
        let args = Args {
            mpreset,
            session_dir: direct_only.then(|| temp.join("sessions").display().to_string()),
            ..Args::default()
        };
        let paths = Paths::with_agent_dir(temp.join("agent"));
        let mut agent = Agent::new(out, &args, paths);
        Arc::get_mut(&mut agent).unwrap().admission_recheck_interval = Duration::from_millis(recheck_ms);
        (agent, rx)
    }

    async fn spawn_fake_host<F>(handler: F) -> Endpoint
    where
        F: Fn(Value, tokio::sync::mpsc::UnboundedSender<Value>) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else { return };
            let Ok(ws) = tokio_tungstenite::accept_async(stream).await else { return };
            let (mut sink, mut source) = ws.split();
            let (tx, mut rx) = unbounded_channel::<Value>();
            let _ = sink.send(WsMessage::text(json!({"type":"hello","protocolVersion":3,"connectionId":"conn-test"}).to_string())).await;
            let writer = tokio::spawn(async move {
                while let Some(frame) = rx.recv().await {
                    if sink.send(WsMessage::text(frame.to_string())).await.is_err() {
                        break;
                    }
                }
            });
            while let Some(Ok(WsMessage::Text(text))) = source.next().await {
                let Ok(frame) = serde_json::from_str::<Value>(text.as_str()) else { continue };
                if frame["type"] == "hello" {
                    continue;
                }
                let h = handler.clone();
                let t = tx.clone();
                tokio::spawn(async move { h(frame, t).await });
            }
            drop(tx);
            let _ = writer.await;
        });
        Endpoint { session_id: "s-test".into(), url: format!("ws://127.0.0.1:{port}"), token: "tok".into(), pid: std::process::id(), generation: Some(1) }
    }

    #[test]
    fn 파일_위임은_클라이언트가_알린_방법만_정의로_싣는다() {
        assert_eq!(fs_definitions(&json!({"fs": {"readTextFile": true, "writeTextFile": true}})), Some(json!([{"name": "fs.readTextFile"}, {"name": "fs.writeTextFile"}])));
        assert_eq!(fs_definitions(&json!({"fs": {"readTextFile": true, "writeTextFile": false}})), Some(json!([{"name": "fs.readTextFile"}])));
        assert_eq!(fs_definitions(&json!({"fs": {"writeTextFile": true}})), Some(json!([{"name": "fs.writeTextFile"}])));
        assert_eq!(fs_definitions(&json!({"fs": {"readTextFile": false}, "terminal": true})), None, "터미널은 위임하지 않는다");
        assert_eq!(fs_definitions(&Value::Null), None);
    }

    #[test]
    fn 프롬프트_프레임_크기는_호스트가_받는_모양으로_잰다() {
        let plain = prompt_frame_bytes(&json!({"text": "가"}), "ref", false);
        let expected = format!(r#"{{"type":"control_request","operation":"turn.prompt","input":{{"text":"가","clientRef":"ref"}},"id":"{PROMPT_FRAME_ID_PLACEHOLDER}"}}"#);
        assert_eq!(plain, expected.len(), "글자가 아니라 바이트로 센다");
        let skill = prompt_frame_bytes(&json!({"name": "ralplan", "args": ""}), "ref", true);
        assert!(skill > plain - 20 && prompt_frame_bytes(&json!({"name": "ralplan", "args": ""}), "ref", false) + 17 == skill, "스킬은 operation 이름과 confirm:false가 더 붙는다");
    }

    #[test]
    fn 이미지_목록은_크기_한도를_넘는_프레임만_올림_대상이다() {
        let small = vec![("QUJD".to_string(), "image/png".to_string())];
        assert!(prompt_frame_bytes(&json!({"text": "t", "images": images_json(&small)}), "r", false) < MAX_PROMPT_FRAME_BYTES);
        let big = vec![("A".repeat(MAX_PROMPT_FRAME_BYTES), "image/png".to_string())];
        assert!(prompt_frame_bytes(&json!({"text": "t", "images": images_json(&big)}), "r", false) > MAX_PROMPT_FRAME_BYTES);
    }

    #[tokio::test]
    async fn thinking_config_update_reuses_matching_mode_model_catalog() {
        // #8246: models.list/current must only be queried ONCE during thinking set_config.
        let dir = tempfile::tempdir().unwrap();
        let (agent, _rx) = test_agent(dir.path(), true, None, 200);
        let catalog_calls = Arc::new(AtomicUsize::new(0));
        let thinking = Arc::new(Mutex::new("off".to_string()));
        let c_calls = catalog_calls.clone();
        let th = thinking.clone();
        let ep = spawn_fake_host(move |frame, tx| {
            let c_calls = c_calls.clone();
            let th = th.clone();
            Box::pin(async move {
                let id = frame["id"].clone();
                if frame["type"] == "query_request" {
                    let result = match frame["query"].as_str() {
                        Some("config.list/get") => json!({"page": {"items": [{"mode": "default", "model": "mock/m1", "thinking": *th.lock().unwrap()}]}}),
                        Some("models.list/current") => {
                            c_calls.fetch_add(1, Ordering::SeqCst);
                            json!({"page": {"items": [{"provider": "mock", "id": "m1", "name": "M1", "thinking": {"validLevels": ["off", "high"]}}], "complete": true}})
                        }
                        Some("providers.list/active") => json!({"page": {"items": [{"provider": "mock"}], "complete": true}}),
                        _ => json!({"page": {"items": [], "complete": true}}),
                    };
                    let _ = tx.send(json!({"type": "query_response", "id": id, "ok": true, "result": result}));
                } else if frame["type"] == "control_request" && frame["operation"] == "thinking.set" {
                    *th.lock().unwrap() = frame["input"]["level"].as_str().unwrap_or("off").to_string();
                    let _ = tx.send(json!({"type": "control_response", "id": id, "ok": true, "result": {}}));
                }
            })
        })
        .await;
        let (link, inbound) = HostLink::connect(&ep).await.unwrap();
        let session = Session::new("s-test".into(), dir.path().to_path_buf(), link, Some(1), 1, None, false, Lifecycle::Direct, agent.out.clone());
        agent.publish(session, inbound);

        let res = agent.set_config(&json!({"sessionId": "s-test", "configId": "thinking", "value": "high"})).await.unwrap();
        assert_eq!(catalog_calls.load(Ordering::SeqCst), 1, "model catalog must be reused across thinking update");
        let th_opt = res["configOptions"].as_array().unwrap().iter().find(|o| o["id"] == "thinking").unwrap();
        assert_eq!(th_opt["currentValue"], "high");
    }

    #[tokio::test]
    async fn preset_auth_recheck_reserves_admission_lifts_refusal_and_guards_concurrent_prompt_and_close() {
        // #8256: reserve admission across credential recheck; concurrent prompt/progress get conflict;
        // once credentials appear (or become unknown/omitted), prompt runs cleanly!
        let dir = tempfile::tempdir().unwrap();
        let (agent, _rx) = test_agent(dir.path(), true, Some("codex".into()), 200);
        let gate = Arc::new(tokio::sync::Notify::new());
        let gate_hit = Arc::new(tokio::sync::Notify::new());
        let allow_now = Arc::new(AtomicBool::new(false));
        let g = gate.clone();
        let gh = gate_hit.clone();
        let allow = allow_now.clone();
        let ep = spawn_fake_host(move |frame, tx| {
            let g = g.clone();
            let gh = gh.clone();
            let allow = allow.clone();
            Box::pin(async move {
                let id = frame["id"].clone();
                if frame["type"] == "query_request" {
                    match frame["query"].as_str() {
                        Some("config.list/get") => {
                            let _ = tx.send(json!({"type": "query_response", "id": id, "ok": true, "result": {"page": {"items": [{"mode": "default", "model": "gajae-code/codex", "modelPreset": "codex"}]}}}));
                        }
                        Some("models.profiles.list") => {
                            gh.notify_one();
                            g.notified().await;
                            // Omitted `available` (unknown) lifts refusal!
                            let item = if allow.load(Ordering::SeqCst) {
                                json!({"id": "codex", "displayName": "Codex"})
                            } else {
                                json!({"id": "codex", "displayName": "Codex", "available": false})
                            };
                            let _ = tx.send(json!({"type": "query_response", "id": id, "ok": true, "result": {"page": {"items": [item]}}}));
                        }
                        _ => {
                            let _ = tx.send(json!({"type": "query_response", "id": id, "ok": true, "result": {"page": {"items": []}}}));
                        }
                    }
                } else if frame["type"] == "control_request" && frame["operation"] == "turn.prompt" {
                    let _ = tx.send(json!({"type": "control_response", "id": id, "ok": true, "result": {"accepted": true, "commandId": "c1", "turnId": "t1"}}));
                    let _ = tx.send(json!({"type": "event", "commandId": "c1", "turnId": "t1", "payload": {"event": {"type": "agent_end", "outcome": {"kind": "stopped", "reason": "end_turn"}}}}));
                }
            })
        })
        .await;
        let (link, inbound) = HostLink::connect(&ep).await.unwrap();
        let session = Session::new("s-test".into(), dir.path().to_path_buf(), link, Some(1), 1, None, false, Lifecycle::Direct, agent.out.clone());
        session.lock().auth_failure = Some("Model preset \"codex\" has no usable provider credentials.".into());
        agent.publish(session, inbound);

        // Start prompt #1: blocks inside host credential recheck under admission reservation.
        let a1 = agent.clone();
        let p1 = tokio::spawn(async move {
            a1.prompt(&json!({"sessionId": "s-test", "prompt": [{"type": "text", "text": "hello"}]})).await
        });
        gate_hit.notified().await;

        // Concurrent prompt #2 and `/progress` MUST both be refused with `conflict` while recheck is reserved!
        let (p2_res, _) = agent.prompt(&json!({"sessionId": "s-test", "prompt": [{"type": "text", "text": "second"}]})).await;
        assert_eq!(p2_res.unwrap_err().data.unwrap()["code"], "conflict");
        let (prog_res, _) = agent.prompt(&json!({"sessionId": "s-test", "prompt": [{"type": "text", "text": "/progress"}]})).await;
        assert_eq!(prog_res.unwrap_err().data.unwrap()["code"], "conflict");

        // Release recheck with omitted `available` (unknown): prompt #1 succeeds!
        allow_now.store(true, Ordering::SeqCst);
        gate.notify_one();
        let (p1_res, _) = p1.await.unwrap();
        assert_eq!(p1_res.unwrap(), json!({"stopReason": "end_turn"}));
    }

    #[tokio::test]
    async fn admitted_prompt_survives_inactivity_and_settles_preflight_rejection() {
        // #7867: turn.prompt ack times out during preflight; turn.result first reports `admitted`,
        // then on next inactivity re-read reports `failed` with `receiptState: "missing"`.
        let dir = tempfile::tempdir().unwrap();
        let (agent, _rx) = test_agent(dir.path(), true, None, 40);
        let calls = Arc::new(AtomicUsize::new(0));
        let saved_ref = Arc::new(Mutex::new(String::new()));
        let c = calls.clone();
        let sr = saved_ref.clone();
        let ep = spawn_fake_host(move |frame, tx| {
            let c = c.clone();
            let sr = sr.clone();
            Box::pin(async move {
                let id = frame["id"].clone();
                if frame["type"] == "control_request" && frame["operation"] == "turn.prompt" {
                    if let Some(r) = frame["input"]["clientRef"].as_str() {
                        *sr.lock().unwrap() = r.to_string();
                    }
                    // Simulate long preflight that exceeds admission_recheck_interval.
                    tokio::time::sleep(Duration::from_secs(5)).await;
                } else if frame["type"] == "query_request" && frame["query"] == "turn.result" {
                    let n = c.fetch_add(1, Ordering::SeqCst);
                    let client_ref = frame["input"]["clientRef"]
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| sr.lock().unwrap().clone());
                    let result = if n == 0 {
                        json!({"kind": "prompt", "status": "admitted", "receiptState": "absent", "commandId": "c-adm", "turnId": "t-adm", "clientRef": client_ref})
                    } else {
                        json!({"kind": "prompt", "status": "failed", "receiptState": "missing", "commandId": "c-adm", "turnId": "t-adm", "clientRef": client_ref, "error": {"code": "busy", "message": "Preflight rejected."}})
                    };
                    let _ = tx.send(json!({"type": "query_response", "id": id, "ok": true, "result": result}));
                }
            })
        })
        .await;
        let (link, inbound) = HostLink::connect(&ep).await.unwrap();
        let session = Session::new("s-test".into(), dir.path().to_path_buf(), link, Some(1), 1, None, false, Lifecycle::Direct, agent.out.clone());
        agent.publish(session, inbound);

        let (res, _) = agent.prompt(&json!({"sessionId": "s-test", "prompt": [{"type": "text", "text": "go"}]})).await;
        let err = res.unwrap_err();
        assert_eq!(err.data.as_ref().unwrap()["code"], "busy");
        assert_eq!(err.data.as_ref().unwrap()["details"], "Preflight rejected.");
        assert!(calls.load(Ordering::SeqCst) >= 2, "must re-read turn.result on inactivity while admitted");
    }

    #[tokio::test]
    async fn preset_auth_recheck_refuses_when_session_closed_or_cancelled_during_await() {
        // #8256: close during credential recheck fails with not_found; cancel settles as cancelled.
        let dir = tempfile::tempdir().unwrap();
        let (agent, _rx) = test_agent(dir.path(), true, Some("codex".into()), 200);
        let gate = Arc::new(tokio::sync::Notify::new());
        let gate_hit = Arc::new(tokio::sync::Notify::new());
        let g = gate.clone();
        let gh = gate_hit.clone();
        let ep = spawn_fake_host(move |frame, tx| {
            let g = g.clone();
            let gh = gh.clone();
            Box::pin(async move {
                let id = frame["id"].clone();
                if frame["type"] == "query_request" {
                    match frame["query"].as_str() {
                        Some("config.list/get") => {
                            let _ = tx.send(json!({"type": "query_response", "id": id, "ok": true, "result": {"page": {"items": [{"mode": "default", "model": "gajae-code/codex", "modelPreset": "codex"}]}}}));
                        }
                        Some("models.profiles.list") => {
                            gh.notify_one();
                            g.notified().await;
                            let _ = tx.send(json!({"type": "query_response", "id": id, "ok": true, "result": {"page": {"items": [{"id": "codex", "displayName": "Codex"}]}}}));
                        }
                        _ => {}
                    }
                }
            })
        })
        .await;
        let (link, inbound) = HostLink::connect(&ep).await.unwrap();
        let session = Session::new("s-cancel".into(), dir.path().to_path_buf(), link, Some(1), 1, None, false, Lifecycle::Direct, agent.out.clone());
        session.lock().auth_failure = Some("stale failure".into());
        agent.publish(session, inbound);

        let a1 = agent.clone();
        let p_cancel = tokio::spawn(async move {
            a1.prompt(&json!({"sessionId": "s-cancel", "prompt": [{"type": "text", "text": "hello"}]})).await
        });
        gate_hit.notified().await;
        agent.handle_notification("session/cancel", json!({"sessionId": "s-cancel"})).await;
        gate.notify_one();
        let (res, _) = p_cancel.await.unwrap();
        assert_eq!(res.unwrap(), json!({"stopReason": "cancelled"}));

        // Now test close during recheck -> not_found!
        session_recheck_close_case(&agent, &gate, &gate_hit).await;
    }

    async fn session_recheck_close_case(agent: &Arc<Agent>, gate: &Arc<tokio::sync::Notify>, gate_hit: &Arc<tokio::sync::Notify>) {
        if let Ok(s) = agent.session("s-cancel") {
            s.lock().auth_failure = Some("stale failure".into());
        }
        let a2 = agent.clone();
        let p_close = tokio::spawn(async move {
            a2.prompt(&json!({"sessionId": "s-cancel", "prompt": [{"type": "text", "text": "hello"}]})).await
        });
        gate_hit.notified().await;
        let _ = agent.close_session(&json!({"sessionId": "s-cancel"})).await;
        gate.notify_one();
        let (res, _) = p_close.await.unwrap();
        assert_eq!(res.unwrap_err().data.unwrap()["code"], "not_found");
    }

    #[tokio::test]
    async fn sdk_control_turn_publishes_early_output_through_passthrough() {
        // #7751: _gjc/sdk/control `turn.abort_and_prompt` publishes frames arriving BEFORE the control response.
        let dir = tempfile::tempdir().unwrap();
        let (agent, mut out_rx) = test_agent(dir.path(), true, None, 200);
        let ep = spawn_fake_host(move |frame, tx| {
            Box::pin(async move {
                if frame["type"] == "control_request" && frame["operation"] == "turn.abort_and_prompt" {
                    let id = frame["id"].clone();
                    // Emit turn output BEFORE control_response arrives.
                    let _ = tx.send(json!({"type": "event", "commandId": "c-ap", "turnId": "t-ap", "payload": {"event": {"type": "message_update", "message": {"role": "assistant"}, "assistantMessageEvent": {"type": "text_delta", "delta": "replaced answer"}}}}));
                    let _ = tx.send(json!({"type": "event", "commandId": "c-ap", "turnId": "t-ap", "payload": {"event": {"type": "agent_end", "outcome": {"kind": "stopped", "reason": "end_turn"}}}}));
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    let _ = tx.send(json!({"type": "control_response", "id": id, "ok": true, "result": {"accepted": true, "commandId": "c-ap", "turnId": "t-ap"}}));
                }
            })
        })
        .await;
        let (link, inbound) = HostLink::connect(&ep).await.unwrap();
        let session = Session::new("s-ctrl".into(), dir.path().to_path_buf(), link, Some(1), 1, None, false, Lifecycle::Direct, agent.out.clone());
        agent.publish(session, inbound);

        let res = agent
            .sdk_passthrough(&json!({"sessionId": "s-ctrl", "operation": "turn.abort_and_prompt", "input": {"text": "new"}}), true)
            .await
            .unwrap();
        assert_eq!(res["accepted"], true);
        let mut texts = Vec::new();
        while let Ok(line) = out_rx.try_recv() {
            if let Ok(val) = serde_json::from_str::<Value>(&line)
                && val["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
                && let Some(t) = val["params"]["update"]["content"]["text"].as_str()
            {
                texts.push(t.to_string());
            }
        }
        assert_eq!(texts, vec!["replaced answer"]);
    }

    #[test]
    fn attach_error_classifies_only_gone_and_scope_conflict_as_permanent() {
        assert!(AttachError::SavedSessionUnavailable { id: "s".into(), omission_reason: None }.is_permanent());
        assert!(AttachError::SavedSessionUnavailable { id: "s".into(), omission_reason: Some("candidate_not_found".into()) }.is_permanent());
        assert!(!AttachError::SavedSessionUnavailable { id: "s".into(), omission_reason: Some("scope_unavailable".into()) }.is_permanent());
        assert!(!AttachError::SavedSessionUnavailable { id: "s".into(), omission_reason: Some("candidate_invalid".into()) }.is_permanent());
        assert!(AttachError::ScopeConflict("cwd mismatch".into()).is_permanent());
        assert!(!AttachError::Other(RpcError::adapter("live_session", "held")).is_permanent());
    }

    #[tokio::test]
    async fn close_wins_over_in_place_reattach_and_skips_recovery_failure_report() {
        // Step 6 (`755f4a3bcf`, `ca269fb154`, `a85ef6fcc9`):
        // If close begins while re-attach is in progress, close wins and no gjcRecoverFailed is sent.
        let dir = tempfile::tempdir().unwrap();
        let (agent, mut out_rx) = test_agent(dir.path(), true, None, 200);
        let ep = spawn_fake_host(|_frame, _tx| Box::pin(async {})).await;
        let (link, inbound) = HostLink::connect(&ep).await.unwrap();
        let session = Session::new("s-test".into(), dir.path().to_path_buf(), link, Some(1), 1, None, false, Lifecycle::Broker, agent.out.clone());
        agent.publish(session.clone(), inbound);

        // Simulate an in-flight re-attach watcher before close_session runs.
        let (tx, rx) = watch::channel(false);
        let epoch = agent.session_epoch("s-test");
        lock(&agent.reattaching_sessions).insert("s-test".into(), rx);

        let a_close = agent.clone();
        let close_task = tokio::spawn(async move {
            a_close.close_session(&json!({"sessionId": "s-test"})).await
        });
        // Yield so close_session registers tearing_down and advances epoch.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(agent.is_closing("s-test", epoch), "tearing_down/epoch must mark session closing");
        // Finish the simulated re-attach without reporting failure (closing == true).
        lock(&agent.reattaching_sessions).remove("s-test");
        let _ = tx.send(true);
        let _ = close_task.await.unwrap();
        // Ensure no gjcRecoverFailed update was emitted and session is not recorded as session_closed.
        while let Ok(line) = out_rx.try_recv() {
            assert!(!line.contains("gjcRecoverFailed"), "closed session must not emit gjcRecoverFailed: {line}");
        }
        assert!(!lock(&agent.unrecoverable_sessions).contains_key("s-test"));
        assert_eq!(agent.session("s-test").err().unwrap().data.unwrap()["code"], "not_found");
    }

    #[tokio::test]
    async fn unrecoverable_session_returns_typed_session_closed_instead_of_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let (agent, mut out_rx) = test_agent(dir.path(), true, None, 200);
        lock(&agent.known_session_cwds).insert("s-lost".into(), dir.path().to_path_buf());
        agent.report_reattach_failed("s-lost", dir.path(), "host gone");
        let err = agent.session("s-lost").err().unwrap();
        assert_eq!(err.data.as_ref().unwrap()["code"], "session_closed");
        assert!(err.message.contains("session/load"));
        let line = out_rx.try_recv().unwrap();
        let val: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(val["params"]["update"]["_meta"]["gjcRecoverFailed"], true);
    }

    #[tokio::test]
    async fn list_sessions_merges_saved_transcripts_and_paginates_with_opaque_cursor() {
        // #7728: saved transcripts older than broker index retention appear in session/list.
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (agent, _rx) = test_agent(dir.path(), true, None, 200);
        let sdir = agent.paths.session_dir(&workspace);
        std::fs::create_dir_all(&sdir).unwrap();
        for i in 0..52 {
            let file = sdir.join(format!("2026-01-01T00-00-{i:02}Z_sess-{i:02}.jsonl"));
            std::fs::write(
                &file,
                format!(
                    "{{\"type\":\"session\",\"version\":5,\"id\":\"sess-{i:02}\",\"cwd\":\"{}\",\"title\":\"Session {i:02}\",\"timestamp\":\"2026-01-01T00:00:{i:02}Z\"}}\n",
                    workspace.display()
                ),
            )
            .unwrap();
        }
        let first = agent.list_sessions(&json!({"cwd": workspace.display().to_string()})).await.unwrap();
        assert_eq!(first["sessions"].as_array().unwrap().len(), 50);
        let cursor = first["nextCursor"].as_str().unwrap().to_string();
        let second = agent
            .list_sessions(&json!({"cwd": workspace.display().to_string(), "cursor": cursor}))
            .await
            .unwrap();
        assert_eq!(second["sessions"].as_array().unwrap().len(), 2);
        assert!(second.get("nextCursor").is_none());
    }
}

//! ACP 세션 하나: 호스트 연결, 도는 프롬프트의 상태, 호스트 프레임 → `session/update` 변환.
//!
//! 원본 근거: `acp-agent.ts`의 `#enqueueSdkFrame`·`#settlePrompt`·`#scheduleTerminalUpdates`·`#emitEndOfTurnUpdates`·
//! `#publishPromptPhase`·`#settleControlTurnSubmission`(#7751)·`#recoverUncertainPrompt`(#7867)·`createAcpReverseConnection`(#8249).

use super::{
    link::{HostLink, Inbound},
    mapper::{self, Ctx, Progress},
    rpc::{Out, RpcError},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};
use tokio::sync::{mpsc::UnboundedReceiver, oneshot};

/// `_gjc/sdk/control`로 제출된 턴이 이 연결에 귀속되는 제어 연산들(원본 `ACP_CONTROL_TURN_OPERATIONS`, #7751).
pub const CONTROL_TURN_OPERATIONS: [&str; 4] = ["turn.prompt", "turn.follow_up", "turn.abort_and_prompt", "skill.invoke"];
/// 원본 `CONTROL_TURN_CORRELATION_RETENTION`.
const CONTROL_TURN_CORRELATION_RETENTION: usize = 16;
/// 원본 `CONTROL_TURN_DEFERRED_FRAME_RETENTION`.
const CONTROL_TURN_DEFERRED_FRAME_RETENTION: usize = 512;

/// 원본 `ACP_PERMISSION_OPTION_KINDS` (#8249).
const PERMISSION_OPTION_KINDS: [&str; 4] = ["allow_once", "allow_always", "reject_once", "reject_always"];
/// 원본 `MAX_ACP_PERMISSION_COMMENT_CHARS` (#8249).
pub const MAX_PERMISSION_COMMENT_CHARS: usize = 4096;

/// 프롬프트가 끝난 모양.
pub enum Terminal {
    /// 정상 종료. 값은 `stopReason`.
    Stopped(String),
    /// 실패 종료(호스트의 `outcome` 그대로).
    Failed(Value),
    /// 호스트 연결이 끊겼다(끊기기 직전 프롬프트의 상관 id·발행 글·시작 여부를 보존한다).
    Closed {
        reason: String,
        acknowledged: bool,
        corr: Option<(String, String)>,
        emitted: String,
        started: bool,
    },
}

/// 자격 재확인(await) 동안 프롬프트 진입을 예약한다(원본 `pendingPromptAdmission`, #8256).
#[derive(Debug, Clone)]
pub struct AdmissionReservation {
    pub id: u64,
    pub cancelled: bool,
    pub rejected: Option<RpcError>,
}

/// 도는 프롬프트(원본 `PromptWaiter`).
pub struct Active {
    /// 호스트가 받아들였다는 답 또는 `turn.result` 복구로 얻은 `(commandId, turnId)`. 그 전에 온 프레임은 `deferred`에 쌓는다.
    pub corr: Option<(String, String)>,
    /// 호스트가 받아들였음을 확인했는가.
    pub acknowledged: bool,
    /// `turn.result`가 `admitted`라고 답해 사전 검사(예: 긴 프롬프트 전 압축)를 기다리는 중인가(#7867).
    /// 이 턴의 첫 상관 프레임이 오면 거짓이 된다.
    pub awaiting_admission: bool,
    pub deferred: Vec<Value>,
    /// 이 프롬프트가 내보낸 어시스턴트 글(끝 글과 겹치지 않게 하려고 쌓는다).
    pub emitted: String,
    pub progress: Progress,
    pub cancel_requested: bool,
    /// 이 프롬프트의 `agent_start`를 봤는가(원본 `observedTurnActivity`).
    pub started: bool,
    pub tx: Option<oneshot::Sender<Terminal>>,
}

pub struct St {
    pub active: Option<Active>,
    /// `_gjc/sdk/control`로 제출한 턴의 상관 id 목록(#7751).
    pub control_turn_correlations: Vec<(String, String)>,
    /// 응답을 기다리는 중인 제어 턴 제출 수(#7751). 0보다 크면 주인 없는 상관 프레임을 잡아 둔다.
    pub pending_control_turn_submissions: usize,
    /// 제어 턴 응답 전에 먼저 도착한 주인 없는 상관 프레임들(#7751).
    pub control_turn_deferred_frames: Vec<Value>,
    /// 제어 턴별 메시지 진행 상태.
    pub control_turn_progress: HashMap<(String, String), Progress>,
    /// 도구 호출 id → 인자(끝 이벤트용, 원본 `record.toolArgs`).
    pub tool_args: HashMap<String, Value>,
    /// 클라이언트에 이미 건 허락 요청 id.
    pub perm_seen: HashSet<String>,
    /// 프리셋 자격 실패 문구(원본 `record.authFailure`, #8256).
    pub auth_failure: Option<String>,
    /// `auth_failure` 갱신 세대(원본 `record.authRevision`, #8256).
    pub auth_revision: u64,
    /// 자격 재확인 await 동안 점유하는 프롬프트 입장 예약(원본 `pendingPromptAdmission`, #8256).
    pub pending_prompt_admission: Option<AdmissionReservation>,
    /// 첫 프롬프트 재시도 대기 중 표시(원본 `pendingFirstPromptRetry`, `b6e8803907`).
    pub pending_first_prompt_retry: bool,
    pub closed: bool,
    /// 아직 내보내지 않은 working 단계 알림 수. 원본은 첫 내용 프레임 뒤에 낸다(대조 실측, 드물게 앞서는 경쟁이 있다).
    pub pending_working: u8,
}

/// 호스트 프로세스를 누가 쥐는가(원본 `#ownedSessionIds`와 `primaryControlSurface`, `acp-agent.ts` 3744·4448).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lifecycle {
    /// 브로커 없이 이 프로세스가 직접 띄운 자식(`child`). 닫으면 자식을 끝낸다.
    Direct,
    /// 브로커가 띄운 sdk 호스트. 닫기는 브로커 `session.close`, 연결이 끊겨도 호스트는 남는다.
    Broker,
    /// 이미 떠 있던 터미널(cli) 호스트에 붙었다. 호스트가 자기 수명을 쥐므로 닫아도 붙임만 푼다.
    Foreign,
}

pub struct Session {
    pub id: String,
    pub cwd: PathBuf,
    pub link: Arc<HostLink>,
    pub endpoint_generation: Option<u64>,
    pub endpoint_pid: u32,
    pub child: Mutex<Option<std::process::Child>>,
    pub ephemeral: bool,
    pub lifecycle: Lifecycle,
    st: Mutex<St>,
    out: Arc<Out>,
}

/// 첫 내용 프레임에서 working 단계 알림까지의 지연.
const WORKING_DELAY: std::time::Duration = std::time::Duration::from_millis(3);

pub fn iso_now() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// UTF-16 단위 상한으로 문자열을 자른다(서로게이트 쌍 가운데서는 끊지 않는다).
fn slice_utf16(value: &str, max_units: usize) -> String {
    let mut units = 0usize;
    let mut out = String::new();
    for ch in value.chars() {
        let next = units + ch.len_utf16();
        if next > max_units {
            break;
        }
        units = next;
        out.push(ch);
    }
    out
}

/// 원본 `createAcpReverseConnection`의 `session/request_permission` 응답 정규화(#8249).
/// `comment`(최대 4096 UTF-16 단위, `decision.comment` → `decision._meta.comment` → `response._meta.comment`)와
/// 유효한 `kind`(`allow_once`·`allow_always`·`reject_once`·`reject_always`)를 보존한다.
pub fn normalize_permission_outcome(response: &Value) -> Option<Value> {
    if !response.is_object() {
        return None;
    }
    let decision = response.get("outcome").filter(|o| o.is_object()).unwrap_or(response);
    match decision.get("outcome").and_then(Value::as_str)? {
        "cancelled" => Some(json!({"outcome": "cancelled"})),
        "selected" => {
            let option_id = decision.get("optionId").and_then(Value::as_str)?;
            let raw_comment = decision
                .get("comment")
                .and_then(Value::as_str)
                .or_else(|| decision.get("_meta").and_then(|m| m.get("comment")).and_then(Value::as_str))
                .or_else(|| response.get("_meta").and_then(|m| m.get("comment")).and_then(Value::as_str));
            let comment = raw_comment.map(|c| slice_utf16(c, MAX_PERMISSION_COMMENT_CHARS));
            let valid_kind = decision.get("kind").and_then(Value::as_str).filter(|k| PERMISSION_OPTION_KINDS.contains(k));
            let mut out = json!({"outcome": "selected", "optionId": option_id});
            if let Some(kind) = valid_kind {
                out["kind"] = json!(kind);
            }
            if let Some(comment) = comment {
                out["comment"] = json!(comment);
            }
            Some(out)
        }
        _ => None,
    }
}

/// 원본 `promptAcknowledgement` (`acp-agent.ts` 673): 제어 응답이 턴을 받아들였으면 `(commandId, turnId)`.
pub fn prompt_acknowledgement(value: &Value) -> Option<(String, String)> {
    let candidate = value.as_object()?;
    if candidate.get("ok") == Some(&Value::Bool(false))
        || candidate.get("error").is_some_and(|e| !e.is_null())
        || candidate.get("accepted").is_some_and(|a| a != &Value::Bool(true))
    {
        return None;
    }
    let payload = candidate.get("result").and_then(Value::as_object).unwrap_or(candidate);
    if payload.get("accepted") != Some(&Value::Bool(true)) {
        return None;
    }
    let command_id = payload.get("commandId").and_then(Value::as_str).filter(|s| !s.trim().is_empty())?;
    let turn_id = payload.get("turnId").and_then(Value::as_str).filter(|s| !s.trim().is_empty())?;
    Some((command_id.to_string(), turn_id.to_string()))
}

/// 원본 `uncertainPromptMessage` (#7867): 아직 `commandId`/`turnId`가 없으면 정확한 `clientRef` `turn.result` 조회 명령을 안내한다.
pub fn uncertain_prompt_message(
    session_id: &str,
    detail: &str,
    invocation_kind: &str,
    client_ref: &str,
    corr: Option<(&str, &str)>,
) -> String {
    let (selector, identity) = match corr {
        Some((command_id, turn_id)) => (
            json!({"kind": invocation_kind, "commandId": command_id, "turnId": turn_id}).to_string(),
            format!("commandId={command_id}, turnId={turn_id}"),
        ),
        None => (
            json!({"kind": invocation_kind, "clientRef": client_ref}).to_string(),
            "the host never acknowledged it, so it has no commandId/turnId yet".to_string(),
        ),
    };
    format!(
        "ACP prompt outcome remains uncertain: {detail}. No mutation was replayed ({identity}). \
         Run `gjc sdk session raw query {session_id} --query turn.result --json-input '{selector}'` to learn whether it ran \
         before submitting it again; the session reattaches to its host automatically."
    )
}

/// `turn.result` 복구 판정(원본 `#recoverUncertainPrompt`, #7867).
#[derive(Debug, Clone, PartialEq)]
pub enum TurnResultVerdict {
    /// 호스트가 여전히 이 제출을 쥐고 있다(`admitted`·`accepted`·`in_flight`).
    Active {
        corr: (String, String),
        awaiting_admission: bool,
    },
    /// 사전 검사 거절 등으로 `outcome` 없이 확정 실패(`receiptState: "missing"` 등).
    PreflightRejected {
        code: String,
        message: String,
        corr: (String, String),
    },
    /// 정상 종료(`terminal_ok` + `outcome.kind == "stopped"`).
    TerminalStopped {
        reason: String,
        final_text: Option<String>,
        corr: (String, String),
    },
    /// 실행 실패 종료(`failed` + `outcome.kind == "failed"`).
    TerminalFailed {
        outcome: Value,
        corr: (String, String),
    },
    /// 호스트 응답으로 운명을 확정할 수 없다.
    Uncertain(String),
}

fn is_safe_error_code(code: &str) -> bool {
    (1..=64).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// `turn.result` 응답을 판정한다(원본 `#recoverUncertainPrompt` 4526–4645, #7867).
pub fn classify_turn_result(
    session_id: &str,
    invocation_kind: &str,
    client_ref: &str,
    existing_corr: Option<(&str, &str)>,
    acknowledged_at_lookup: bool,
    response: &Value,
) -> TurnResultVerdict {
    let status_obj = response.get("result").filter(|r| r.is_object()).unwrap_or(response);
    let corr = (
        status_obj
            .get("commandId")
            .or_else(|| response.get("commandId"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty()),
        status_obj
            .get("turnId")
            .or_else(|| response.get("turnId"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty()),
    );
    let conflicting_identity = [response, status_obj].iter().any(|val| {
        val.get("kind").and_then(Value::as_str).is_some_and(|k| k != invocation_kind)
            || val.get("sessionId").and_then(Value::as_str).is_some_and(|s| s != session_id)
            || val.get("clientRef").and_then(Value::as_str).is_some_and(|r| r != client_ref)
    });
    let (Some(command_id), Some(turn_id)) = corr else {
        return TurnResultVerdict::Uncertain("status correlation is missing, retired, or mismatched".into());
    };
    let status_kind = status_obj.get("kind").and_then(Value::as_str);
    let status_client_ref = status_obj.get("clientRef").and_then(Value::as_str);
    if status_kind != Some(invocation_kind)
        || conflicting_identity
        || (!acknowledged_at_lookup && status_client_ref != Some(client_ref))
        || existing_corr.is_some_and(|(ec, et)| ec != command_id || et != turn_id)
    {
        return TurnResultVerdict::Uncertain("status correlation is missing, retired, or mismatched".into());
    }
    let corr_pair = (command_id.to_string(), turn_id.to_string());
    let status = status_obj.get("status").and_then(Value::as_str).unwrap_or("");
    let receipt_state = status_obj.get("receiptState").and_then(Value::as_str).unwrap_or("");
    let outcome = status_obj.get("outcome").filter(|o| o.is_object());
    let receipt_valid = matches!(receipt_state, "present" | "missing" | "unknown");

    // 사전 검사 거절/취소: `status === "failed"` && `outcome` 없음 && 유효한 `error{code, message}` (#7867).
    if status == "failed"
        && outcome.is_none()
        && receipt_valid
        && let Some(err) = status_obj.get("error").filter(|e| e.is_object())
        && let (Some(code), Some(message)) = (err.get("code").and_then(Value::as_str), err.get("message").and_then(Value::as_str))
        && is_safe_error_code(code)
        && !message.trim().is_empty()
        && message.len() <= 512
    {
        return TurnResultVerdict::PreflightRejected { code: code.to_string(), message: message.to_string(), corr: corr_pair };
    }

    let content = status_obj.get("content").filter(|c| c.is_object());
    let readable_text = content
        .filter(|c| c.get("version").and_then(Value::as_u64) == Some(1) && c.get("type").and_then(Value::as_str) == Some("text"))
        .and_then(|c| c.get("text").and_then(Value::as_str))
        .filter(|t| !t.trim().is_empty())
        .map(str::to_string);

    if status == "terminal_ok"
        && let Some(out) = outcome
        && out.get("kind").and_then(Value::as_str) == Some("stopped")
        && matches!(receipt_state, "present" | "missing")
    {
        let reason = out.get("reason").and_then(Value::as_str).unwrap_or("end_turn");
        if reason != "end_turn" || (receipt_state == "present" && readable_text.is_some()) {
            return TurnResultVerdict::TerminalStopped {
                reason: reason.to_string(),
                final_text: readable_text,
                corr: corr_pair,
            };
        }
    }

    if status == "failed"
        && let Some(out) = outcome
        && out.get("kind").and_then(Value::as_str) == Some("failed")
        && receipt_valid
    {
        return TurnResultVerdict::TerminalFailed { outcome: out.clone(), corr: corr_pair };
    }

    if matches!(status, "admitted" | "accepted" | "in_flight") {
        return TurnResultVerdict::Active { corr: corr_pair, awaiting_admission: status == "admitted" };
    }

    TurnResultVerdict::Uncertain("status has no usable retained terminal outcome and receipt".into())
}

/// 원본 `promptFailureMessage`: 단계·분류별 안전한 문구.
fn failure_message(phase: &str, category: &str) -> &'static str {
    if category == "deadline" {
        "Prompt deadline exceeded."
    } else if phase == "submission" {
        "Prompt submission failed."
    } else if category == "provider_transport" || category == "provider_rejected" {
        "Provider failure after execution started."
    } else {
        "Agent run failed after execution started."
    }
}

/// 실패 종료를 오류 응답의 `data`와 메시지로 바꾼다(원본 `promptFailureWireData` + `#settlePrompt`의 `rephaseFailedOutcome`).
pub fn failure_wire(outcome: &Value, observed_activity: bool) -> (String, Value) {
    let text = |key: &str| outcome.get(key).and_then(Value::as_str);
    let category = text("category").unwrap_or("unknown");
    // 호스트가 "시작 전"이라 해도 ACP가 이 프롬프트의 시작을 봤으면 시작한 뒤로 다시 매긴다. 이미 시작한 뒤라 한 것은 내리지 않는다.
    let phase = if text("phase") == Some("post_start") || observed_activity { "post_start" } else { "submission" };
    let message = failure_message(phase, category);
    let retryability = match category {
        "provider_transport" => "transient",
        "unknown" => "unknown",
        _ => "terminal",
    };
    let mut data = json!({"code": text("code").unwrap_or("prompt_failed"), "details": message, "phase": phase, "category": category, "retryability": retryability});
    let safe = |s: &str| s.len() <= 128 && !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if let Some(provider) = text("providerCode").filter(|p| safe(p)) {
        data["providerCode"] = json!(provider);
    }
    // 시작한 뒤의 공급자 전송 실패에만 붙는 운영자용 문구.
    if phase == "post_start" && category == "provider_transport" {
        let code = text("providerCode").filter(|p| safe(p)).map(|p| format!(" ({p})")).unwrap_or_default();
        data["operatorMessage"] = json!(format!("Upstream provider failure{code}: the model provider ended this turn. Work this turn had already performed may have taken effect; check before retrying."));
    }
    (message.to_string(), data)
}

fn frame_event_and_corr(frame: &Value) -> Option<(&Value, (String, String))> {
    let payload = frame.get("payload").filter(|p| p.is_object())?;
    // 턴 내용은 `payload.event`에, 수명 주기 이벤트는 `payload` 자체가 이벤트다.
    let event = payload.get("event").filter(|e| e.is_object()).unwrap_or(payload);
    event.get("type").and_then(Value::as_str)?;
    let id_of = |key: &str| frame.get(key).or_else(|| event.get(key)).and_then(Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_string);
    Some((event, (id_of("commandId")?, id_of("turnId")?)))
}

impl Session {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: String,
        cwd: PathBuf,
        link: Arc<HostLink>,
        endpoint_generation: Option<u64>,
        endpoint_pid: u32,
        child: Option<std::process::Child>,
        ephemeral: bool,
        lifecycle: Lifecycle,
        out: Arc<Out>,
    ) -> Arc<Session> {
        let st = St {
            active: None,
            control_turn_correlations: Vec::new(),
            pending_control_turn_submissions: 0,
            control_turn_deferred_frames: Vec::new(),
            control_turn_progress: HashMap::new(),
            tool_args: HashMap::new(),
            perm_seen: HashSet::new(),
            auth_failure: None,
            auth_revision: 0,
            pending_prompt_admission: None,
            pending_first_prompt_retry: false,
            closed: false,
            pending_working: 0,
        };
        Arc::new(Session {
            id,
            cwd,
            link,
            endpoint_generation,
            endpoint_pid,
            child: Mutex::new(child),
            ephemeral,
            lifecycle,
            st: Mutex::new(st),
            out,
        })
    }

    pub fn lock(&self) -> MutexGuard<'_, St> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 이 세션의 호스트 연결이 아직 살아 있고 닫히지 않았는가(원본 `attachment.isCurrent()`).
    pub fn is_current(&self) -> bool {
        !self.lock().closed && self.link.is_alive()
    }

    pub fn update(&self, update: Value) {
        self.out.update(&self.id, update);
    }

    /// 프롬프트 단계 알림(원본 `#publishPromptPhase`). 도는 프롬프트가 있으면 working, 없으면 idle.
    pub fn publish_phase(&self, working: bool, with_time: bool) {
        let meta = if working { json!({"gjcPhase": "working", "running": true, "gjcRunning": true}) } else { json!({"gjcPhase": "idle", "running": false, "gjcRunning": false}) };
        let mut update = json!({"sessionUpdate": "session_info_update"});
        if with_time {
            update["updatedAt"] = json!(iso_now());
        }
        update["_meta"] = meta;
        self.update(update);
    }

    /// 호스트에서 온 프레임을 처리하는 작업. 연결이 끊기면 도는 프롬프트를 끝내고 `on_closed`를 부른다.
    pub async fn pump(self: Arc<Self>, mut inbound: UnboundedReceiver<Inbound>, on_closed: impl FnOnce(Arc<Self>, bool) + Send + 'static) {
        while let Some(message) = inbound.recv().await {
            match message {
                Inbound::Frame(frame) => self.on_frame(&frame),
                Inbound::Closed => break,
            }
        }
        let (was_closed, closed_active) = {
            let mut st = self.lock();
            let was_closed = st.closed;
            st.closed = true;
            if let Some(admission) = st.pending_prompt_admission.as_mut()
                && admission.rejected.is_none()
            {
                admission.rejected = Some(RpcError::adapter("connection_closed", "The session host connection is closed."));
            }
            let closed_active = st.active.take().and_then(|mut a| {
                let tx = a.tx.take()?;
                Some((tx, a.acknowledged, a.corr, a.emitted, a.started))
            });
            (was_closed, closed_active)
        };
        if let Some((tx, acknowledged, corr, emitted, started)) = closed_active {
            let _ = tx.send(Terminal::Closed { reason: "host exited".into(), acknowledged, corr, emitted, started });
        }
        on_closed(self, was_closed);
    }

    /// `_gjc/sdk/control` 턴 제출 시작(#7751): 응답 전 먼저 오는 주인 없는 상관 프레임을 잡아 둔다.
    pub fn begin_control_turn_submission(&self) {
        let mut st = self.lock();
        st.pending_control_turn_submissions = st.pending_control_turn_submissions.saturating_add(1);
    }

    /// `_gjc/sdk/control` 턴 제출 정산(#7751): 받아들여진 상관 id를 등록하고 잡아 둔 프레임을 도착 차례대로 재생한다.
    /// `queuedAs: "steer"`로 흡수된 경우는 새 턴을 등록하지 않는다.
    pub fn settle_control_turn_submission(self: &Arc<Self>, result: Option<&Value>) {
        let queued_as_steer = result
            .and_then(|r| r.get("result").filter(|v| v.is_object()).unwrap_or(r).get("queuedAs"))
            .and_then(Value::as_str)
            == Some("steer");
        let corr = if queued_as_steer { None } else { result.and_then(prompt_acknowledgement) };
        let mut st = self.lock();
        st.pending_control_turn_submissions = st.pending_control_turn_submissions.saturating_sub(1);
        if let Some(corr) = corr
            && !st.control_turn_correlations.contains(&corr)
        {
            st.control_turn_correlations.push(corr);
            if st.control_turn_correlations.len() > CONTROL_TURN_CORRELATION_RETENTION {
                let removed = st.control_turn_correlations.remove(0);
                st.control_turn_progress.remove(&removed);
            }
        }
        let deferred = std::mem::take(&mut st.control_turn_deferred_frames);
        for frame in deferred {
            self.on_event_frame_locked(&mut st, &frame);
        }
    }

    fn owns_control_turn(st: &St, corr: &(String, String)) -> bool {
        st.control_turn_correlations.iter().any(|owner| owner == corr)
    }

    fn hold_for_control_turn(st: &mut St, frame: &Value) -> bool {
        if st.pending_control_turn_submissions == 0 || st.control_turn_deferred_frames.len() >= CONTROL_TURN_DEFERRED_FRAME_RETENTION {
            return false;
        }
        st.control_turn_deferred_frames.push(frame.clone());
        true
    }

    /// 프레임 하나: 이벤트 모양을 풀고, 이 프롬프트 또는 제어 턴의 것인지 가려 변환한다(원본 `receivedSdkEvent`·`#enqueueSdkFrame`).
    pub fn on_frame(self: &Arc<Self>, frame: &Value) {
        match frame.get("type").and_then(Value::as_str) {
            Some("event") => {
                let mut st = self.lock();
                self.on_event_frame_locked(&mut st, frame);
            }
            Some("reverse_request") => self.forward_reverse(frame),
            _ => {}
        }
    }

    fn on_event_frame_locked(self: &Arc<Self>, st: &mut St, frame: &Value) {
        let Some((event, corr)) = frame_event_and_corr(frame) else { return };
        let is_terminal = event.get("type").and_then(Value::as_str) == Some("agent_end");

        // 제어 턴(`_gjc/sdk/control`로 제출된 턴, #7751)의 끝 프레임 처리 및 조기 끝 프레임 보류.
        if is_terminal {
            if Self::owns_control_turn(st, &corr) {
                st.control_turn_correlations.retain(|owner| owner != &corr);
                st.control_turn_progress.remove(&corr);
                return;
            }
            let active_matches = st.active.as_ref().and_then(|a| a.corr.as_ref()) == Some(&corr);
            if !active_matches && st.active.as_ref().is_none_or(|a| a.corr.is_some()) && Self::hold_for_control_turn(st, frame) {
                return;
            }
        }

        // 제어 턴이 소유한 비종결 프레임은 그대로 `session/update`로 발행한다(#7751).
        if !is_terminal && Self::owns_control_turn(st, &corr) {
            self.handle_control_turn_event(st, &corr, event);
            return;
        }

        let Some(active) = st.active.as_mut() else {
            // 주인 없는 상관 프레임: 대기 중인 제어 턴이 있으면 보류하고 아니면 누출 방지를 위해 버린다.
            if !is_terminal {
                Self::hold_for_control_turn(st, frame);
            }
            return;
        };
        // 호스트가 받아들였다고 답하기 전의 프레임은 미룬다(원본 `deferredFrames`).
        let Some(owner) = active.corr.clone() else {
            active.deferred.push(frame.clone());
            return;
        };
        if owner != corr {
            if !is_terminal {
                Self::hold_for_control_turn(st, frame);
            }
            return;
        }
        active.awaiting_admission = false;
        self.handle_owned(st, event);
    }

    /// `_gjc/sdk/control` 턴이 낸 비종결 이벤트를 `session/update`로 변환·발행한다(#7751).
    fn handle_control_turn_event(self: &Arc<Self>, st: &mut St, corr: &(String, String), event: &Value) {
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "agent_failed" {
            return;
        }
        let tool_call_id = event.get("toolCallId").and_then(Value::as_str).map(str::to_string);
        if let Some(id) = &tool_call_id
            && matches!(kind, "tool_execution_start" | "tool_execution_update")
            && let Some(args) = event.get("args")
        {
            st.tool_args.insert(id.clone(), args.clone());
        }
        let mut progress = st.control_turn_progress.get(corr).copied().unwrap_or_default();
        let notifications = {
            let args = &st.tool_args;
            let lookup = |id: &str| args.get(id).cloned();
            let mut ctx = Ctx { cwd: &self.cwd, tool_args: &lookup, progress: &mut progress };
            mapper::map_event(event, &mut ctx)
        };
        if kind == "message_end" && event["message"]["role"] == "assistant" {
            progress = Progress::default();
        }
        st.control_turn_progress.insert(corr.clone(), progress);
        for update in notifications {
            self.update(update);
        }
        if tool_call_id.is_some() && kind == "tool_execution_end" {
            st.tool_args.remove(tool_call_id.as_deref().unwrap_or(""));
        }
    }

    /// 호스트의 역방향 요청(`fs.readTextFile`·`fs.writeTextFile`·`permission.request`/`request`)을
    /// ACP 클라이언트 요청으로 바꿔 보내고 답을 돌려준다(원본 `createAcpReverseConnection` + #8249).
    fn forward_reverse(self: &Arc<Self>, frame: &Value) {
        let text = |key: &str| frame.get(key).and_then(Value::as_str).unwrap_or("").to_string();
        let (id, lease_id) = (text("id"), text("leaseId"));
        let method = frame.pointer("/payload/method").and_then(Value::as_str).unwrap_or("").to_string();
        let mut params = frame.pointer("/payload/payload").filter(|p| p.is_object()).cloned().unwrap_or_else(|| json!({}));
        params["sessionId"] = json!(self.id);
        let me = self.clone();
        tokio::spawn(async move {
            let client_method = match method.as_str() {
                "fs.readTextFile" => "fs/read_text_file",
                "fs.writeTextFile" => "fs/write_text_file",
                "request" | "permission.request" => "session/request_permission",
                other => {
                    me.link.reverse_respond(&id, &lease_id, Err(("acp_reverse_unavailable".into(), format!("ACP reverse method is unavailable: {other}"))));
                    return;
                }
            };
            let outcome = me.out.request(client_method, params).await;
            let outcome = match outcome {
                Ok(result) => {
                    let normalized = if client_method == "session/request_permission" {
                        normalize_permission_outcome(&result).unwrap_or(result)
                    } else {
                        result
                    };
                    Ok(normalized)
                }
                Err(e) => Err(("acp_reverse_failed".to_string(), e.get("message").and_then(Value::as_str).unwrap_or("ACP reverse request failed.").to_string())),
            };
            me.link.reverse_respond(&id, &lease_id, outcome);
        });
    }

    /// 호스트가 프롬프트를 받아들였다: 상관 id를 정하고 미룬 프레임을 차례대로 푼다.
    pub fn acknowledge(self: &Arc<Self>, command_id: String, turn_id: String) {
        let mut st = self.lock();
        let Some(active) = st.active.as_mut() else { return };
        active.corr = Some((command_id.clone(), turn_id.clone()));
        active.acknowledged = true;
        active.awaiting_admission = false;
        let deferred = std::mem::take(&mut active.deferred);
        for frame in deferred {
            let Some((event, corr)) = frame_event_and_corr(&frame) else { continue };
            if corr.0 == command_id && corr.1 == turn_id {
                self.handle_owned(&mut st, event);
            }
        }
    }

    /// 복구 중 `turn.result`로 상관 id를 알게 됐을 때: 미룬 프레임에 종결 프레임이 이미 들어 있으면
    /// 그 앞의 일치하는 비종결 진행 프레임들을 먼저 재생하고 종결 프레임으로 정산한다(원본 `7530b930c4`).
    /// 종결까지 끝냈으면 `true`.
    pub fn recover_deferred_frames(self: &Arc<Self>, st: &mut St, corr: &(String, String)) -> bool {
        let Some(active) = st.active.as_mut() else { return false };
        active.corr = Some(corr.clone());
        active.acknowledged = true;
        let terminal_idx = active.deferred.iter().position(|frame| {
            frame_event_and_corr(frame).is_some_and(|(event, f_corr)| {
                f_corr == *corr && event.get("type").and_then(Value::as_str) == Some("agent_end")
            })
        });
        let Some(idx) = terminal_idx else {
            return false;
        };
        let to_replay: Vec<Value> = active.deferred.drain(..=idx).collect();
        for frame in to_replay {
            let Some((event, f_corr)) = frame_event_and_corr(&frame) else { continue };
            if f_corr == *corr {
                self.handle_owned(st, event);
            }
        }
        true
    }

    /// 이 프롬프트의 이벤트 하나.
    fn handle_owned(self: &Arc<Self>, st: &mut St, event: &Value) {
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "agent_end" {
            self.settle(st, event);
            return;
        }
        // 실패는 프롬프트 응답의 오류로만 알린다(원본은 실패 턴에 따로 알림을 내지 않는다, 실측).
        if kind == "agent_failed" {
            return;
        }
        let tool_call_id = event.get("toolCallId").and_then(Value::as_str).map(str::to_string);
        if let Some(id) = &tool_call_id
            && matches!(kind, "tool_execution_start" | "tool_execution_update")
            && let Some(args) = event.get("args")
        {
            st.tool_args.insert(id.clone(), args.clone());
        }
        let notifications = {
            let args = &st.tool_args;
            let lookup = |id: &str| args.get(id).cloned();
            let Some(active) = st.active.as_mut() else { return };
            let mut ctx = Ctx { cwd: &self.cwd, tool_args: &lookup, progress: &mut active.progress };
            mapper::map_event(event, &mut ctx)
        };
        if let Some(active) = st.active.as_mut() {
            for update in &notifications {
                if update["sessionUpdate"] == "agent_message_chunk"
                    && let Some(text) = update["content"]["text"].as_str()
                {
                    active.emitted.push_str(text);
                }
            }
            if kind == "agent_start" {
                active.started = true;
            }
            // 어시스턴트 메시지가 끝나면 다음 메시지의 진행 상태를 새로 센다.
            if kind == "message_end" && event["message"]["role"] == "assistant" {
                active.progress = Progress::default();
            }
        }
        let sent_content = !notifications.is_empty();
        for update in notifications {
            self.update(update);
        }
        if tool_call_id.is_some() && kind == "tool_execution_end" {
            st.tool_args.remove(tool_call_id.as_deref().unwrap_or(""));
        }
        if kind == "agent_start" {
            st.pending_working = st.pending_working.saturating_add(1);
        }
        if sent_content && st.pending_working > 0 {
            // 원본은 내용 프레임이 나간 뒤 몇 ms 있다가 낸다(대조 실측: 도구가 곧바로 끝나면 결과 알림 뒤, 클라이언트 왕복이 걸리면 그 요청 뒤).
            let me = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(WORKING_DELAY).await;
                let mut st = me.lock();
                me.flush_working(&mut st);
            });
        }
    }

    /// 쌓아 둔 working 단계 알림을 낸다.
    pub fn flush_working(&self, st: &mut St) {
        for _ in 0..std::mem::take(&mut st.pending_working) {
            self.publish_phase(true, true);
        }
    }

    /// 원본 `resolveAcpFinalText`: 이미 스트리밍한 글과 겹치지 않는 끝 글 꼬리만 내보낸다.
    pub fn emit_final_text_tail(&self, emitted: &str, final_text: &str, event_truncated: bool) {
        let (bounded, bound_truncated) = mapper::bound_final_text(final_text);
        if bounded.trim().is_empty() || emitted == bounded || emitted.contains(bounded.as_str()) {
            return;
        }
        let tail = if emitted.is_empty() {
            bounded.as_str()
        } else if let Some(rest) = bounded.strip_prefix(emitted) {
            rest
        } else {
            return;
        };
        if tail.trim().is_empty() {
            return;
        }
        let mut update = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": tail}});
        if event_truncated || bound_truncated {
            update["_meta"] = json!({"gjcFinalTextTruncated": true});
        }
        self.update(update);
    }

    /// 끝 이벤트(`agent_end`): 끝 글을 보태고 프롬프트를 끝낸다(원본 `#settlePrompt`·`#scheduleTerminalUpdates`).
    fn settle(&self, st: &mut St, event: &Value) {
        let Some(mut active) = st.active.take() else { return };
        self.flush_working(st);
        let outcome = event.get("outcome").cloned().unwrap_or(Value::Null);
        let terminal = match outcome.get("kind").and_then(Value::as_str) {
            Some("stopped") => {
                let reason = outcome.get("reason").and_then(Value::as_str).unwrap_or("end_turn");
                // 클라이언트가 취소했는데 호스트가 평범한 종료로 끝냈으면 취소로 센다(`provenance: client_cancel`).
                let reason = if active.cancel_requested && reason == "end_turn" { "cancelled" } else { reason };
                Terminal::Stopped(reason.to_string())
            }
            Some("failed") => {
                let mut outcome = outcome;
                outcome["__observed"] = json!(active.started);
                Terminal::Failed(outcome)
            }
            _ => Terminal::Closed {
                reason: "ACP prompt terminal was invalid or incomplete.".into(),
                acknowledged: active.acknowledged,
                corr: active.corr.clone(),
                emitted: active.emitted.clone(),
                started: active.started,
            },
        };
        if matches!(terminal, Terminal::Stopped(_))
            && let Some(final_text) = event.get("finalText").and_then(Value::as_str)
        {
            self.emit_final_text_tail(&active.emitted, final_text, event.get("finalTextTruncated") == Some(&Value::Bool(true)));
        }
        if let Some(tx) = active.tx.take() {
            let _ = tx.send(terminal);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::unbounded_channel;

    #[test]
    fn 시작_전이라_적힌_실패도_시작을_봤으면_시작_뒤로_다시_매긴다() {
        let outcome = json!({"kind": "failed", "code": "prompt_failed", "phase": "submission", "category": "unknown", "providerCode": "invalid_request_error"});
        let (message, data) = failure_wire(&outcome, true);
        assert_eq!(message, "Agent run failed after execution started.");
        assert_eq!(data["phase"], "post_start");
        assert_eq!(data["providerCode"], "invalid_request_error");
        let (message, data) = failure_wire(&outcome, false);
        assert_eq!((message.as_str(), data["phase"].as_str()), ("Prompt submission failed.", Some("submission")));
    }

    #[test]
    fn 안전하지_않은_공급자_코드는_버리고_전송_실패에만_운영자_문구가_붙는다() {
        let outcome = json!({"kind": "failed", "phase": "post_start", "category": "provider_transport", "providerCode": "bad code!"});
        let (message, data) = failure_wire(&outcome, true);
        assert_eq!(message, "Provider failure after execution started.");
        assert!(data.get("providerCode").is_none());
        assert_eq!(data["retryability"], "transient");
        assert!(data["operatorMessage"].as_str().unwrap().starts_with("Upstream provider failure:"));
    }

    #[test]
    fn normalize_permission_outcome_preserves_bounded_comment_and_valid_kind() {
        // Direct comment + valid kind
        let direct = json!({"outcome": {"outcome": "selected", "optionId": "allow_once", "kind": "allow_once", "comment": "ok"}});
        assert_eq!(
            normalize_permission_outcome(&direct),
            Some(json!({"outcome": "selected", "optionId": "allow_once", "kind": "allow_once", "comment": "ok"}))
        );
        // Invalid kind stripped, decision._meta.comment used
        let meta = json!({"outcome": {"outcome": "selected", "optionId": "o1", "kind": "bogus", "_meta": {"comment": "from decision meta"}}});
        assert_eq!(
            normalize_permission_outcome(&meta),
            Some(json!({"outcome": "selected", "optionId": "o1", "comment": "from decision meta"}))
        );
        // response._meta.comment fallback + bounded at 4096 UTF-16 code units without splitting emoji
        let long_comment = "😀".repeat(3000); // 6000 UTF-16 units
        let resp_meta = json!({"outcome": {"outcome": "selected", "optionId": "o2"}, "_meta": {"comment": long_comment}});
        let normalized = normalize_permission_outcome(&resp_meta).unwrap();
        let comment = normalized["comment"].as_str().unwrap();
        assert_eq!(comment.encode_utf16().count(), MAX_PERMISSION_COMMENT_CHARS);
        // Cancelled
        assert_eq!(normalize_permission_outcome(&json!({"outcome": {"outcome": "cancelled"}})), Some(json!({"outcome": "cancelled"})));
    }

    #[test]
    fn classify_turn_result_handles_admitted_accepted_in_flight_preflight_rejection_and_uncertain() {
        // Admitted (#7867)
        let admitted = json!({"kind": "prompt", "status": "admitted", "receiptState": "absent", "commandId": "c1", "turnId": "t1", "clientRef": "ref1"});
        assert_eq!(
            classify_turn_result("s1", "prompt", "ref1", None, false, &admitted),
            TurnResultVerdict::Active { corr: ("c1".into(), "t1".into()), awaiting_admission: true }
        );
        // Accepted & in_flight
        let in_flight = json!({"kind": "prompt", "status": "in_flight", "receiptState": "absent", "commandId": "c1", "turnId": "t1", "clientRef": "ref1"});
        assert_eq!(
            classify_turn_result("s1", "prompt", "ref1", None, false, &in_flight),
            TurnResultVerdict::Active { corr: ("c1".into(), "t1".into()), awaiting_admission: false }
        );
        // Preflight rejection (`receiptState: "missing"`, no outcome) -> definite failure
        let rejected = json!({"kind": "prompt", "status": "failed", "receiptState": "missing", "commandId": "c1", "turnId": "t1", "clientRef": "ref1", "error": {"code": "busy", "message": "Turn rejected during preflight."}});
        assert_eq!(
            classify_turn_result("s1", "prompt", "ref1", None, false, &rejected),
            TurnResultVerdict::PreflightRejected { code: "busy".into(), message: "Turn rejected during preflight.".into(), corr: ("c1".into(), "t1".into()) }
        );
        // Uncertain prompt message includes exact clientRef query when unacknowledged
        let msg = uncertain_prompt_message("s1", "timeout", "prompt", "ref-99", None);
        assert!(msg.contains(r#"{"clientRef":"ref-99","kind":"prompt"}"#) || msg.contains(r#"{"kind":"prompt","clientRef":"ref-99"}"#));
        assert!(msg.contains("the host never acknowledged it, so it has no commandId/turnId yet"));
    }

    #[tokio::test]
    async fn control_turn_publishes_early_frames_and_keeps_foreign_frames_closed() {
        // Spin up a tiny dummy WS server just to instantiate a real HostLink.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            use futures::SinkExt;
            let _ = ws.send(tokio_tungstenite::tungstenite::Message::text(json!({"type":"hello","protocolVersion":3,"connectionId":"conn1"}).to_string())).await;
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        });
        let ep = super::super::link::Endpoint { session_id: "s1".into(), url: format!("ws://127.0.0.1:{port}"), token: "t".into(), pid: 1, generation: Some(1) };
        let (link, _rx) = HostLink::connect(&ep).await.unwrap();
        let (out_tx, mut out_rx) = unbounded_channel::<String>();
        let out = Arc::new(Out::new(out_tx));
        let session = Session::new("s1".into(), PathBuf::from("/w"), link, Some(1), 1, None, false, Lifecycle::Broker, out);

        // Foreign frame with no pending submission is dropped.
        let foreign = json!({"type": "event", "commandId": "for-c", "turnId": "for-t", "payload": {"event": {"type": "message_update", "message": {"role": "assistant"}, "assistantMessageEvent": {"type": "text_delta", "delta": "leak"}}}});
        session.on_frame(&foreign);
        assert!(out_rx.try_recv().is_err());

        // Control turn submission holds early frames and replays them in order once settled (#7751).
        session.begin_control_turn_submission();
        let early_chunk = json!({"type": "event", "commandId": "c-ctrl", "turnId": "t-ctrl", "payload": {"event": {"type": "message_update", "message": {"role": "assistant"}, "assistantMessageEvent": {"type": "text_delta", "delta": "hello from control"}}}});
        let early_end = json!({"type": "event", "commandId": "c-ctrl", "turnId": "t-ctrl", "payload": {"type": "agent_end", "outcome": {"kind": "stopped", "reason": "end_turn"}}});
        session.on_frame(&early_chunk);
        session.on_frame(&early_end);
        assert!(out_rx.try_recv().is_err(), "held until control response names the turn");

        let ack = json!({"accepted": true, "commandId": "c-ctrl", "turnId": "t-ctrl"});
        session.settle_control_turn_submission(Some(&ack));
        let line = out_rx.try_recv().unwrap();
        let msg: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(msg["params"]["update"]["sessionUpdate"], "agent_message_chunk");
        assert_eq!(msg["params"]["update"]["content"]["text"], "hello from control");
        // Terminal cleared ownership so later frames with same correlation are dropped.
        session.on_frame(&early_chunk);
        assert!(out_rx.try_recv().is_err());
    }
}

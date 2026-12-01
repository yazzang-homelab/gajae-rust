//! ACP 세션 하나: 호스트 연결, 도는 프롬프트의 상태, 호스트 프레임 → `session/update` 변환.
//!
//! 원본 근거: `acp-agent.ts`의 `#enqueueSdkFrame`(4930)·`#settlePrompt`(5610)·`#scheduleTerminalUpdates`(5420)·`#emitEndOfTurnUpdates`(5662)·
//! `#publishPromptPhase`(5575). 원본의 워치독·재시도·불확실 중단 복구는 이식하지 않았다(호스트가 같은 프로세스 트리에 있어
//! 연결이 끊기면 곧바로 알 수 있다).

use super::{
    link::{HostLink, Inbound},
    mapper::{self, Ctx, Progress},
    rpc::Out,
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};
use tokio::sync::{mpsc::UnboundedReceiver, oneshot};

/// 프롬프트가 끝난 모양.
pub enum Terminal {
    /// 정상 종료. 값은 `stopReason`.
    Stopped(String),
    /// 실패 종료(호스트의 `outcome` 그대로).
    Failed(Value),
    /// 호스트 연결이 끊겼다.
    Closed(String),
}

/// 도는 프롬프트(원본 `PromptWaiter`).
pub struct Active {
    /// 호스트가 받아들였다는 답으로 받은 `(commandId, turnId)`. 그 전에 온 프레임은 `deferred`에 쌓는다.
    pub corr: Option<(String, String)>,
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
    /// 도구 호출 id → 인자(끝 이벤트용, 원본 `record.toolArgs`).
    pub tool_args: HashMap<String, Value>,
    /// 클라이언트에 이미 건 허락 요청 id.
    pub perm_seen: HashSet<String>,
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

impl Session {
    pub fn new(id: String, cwd: PathBuf, link: Arc<HostLink>, child: Option<std::process::Child>, ephemeral: bool, lifecycle: Lifecycle, out: Arc<Out>) -> Arc<Session> {
        let st = St { active: None, tool_args: HashMap::new(), perm_seen: HashSet::new(), closed: false, pending_working: 0 };
        Arc::new(Session { id, cwd, link, child: Mutex::new(child), ephemeral, lifecycle, st: Mutex::new(st), out })
    }

    pub fn lock(&self) -> MutexGuard<'_, St> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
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

    /// 호스트에서 온 프레임을 처리하는 작업. 연결이 끊기면 도는 프롬프트를 끝낸다.
    pub async fn pump(self: Arc<Self>, mut inbound: UnboundedReceiver<Inbound>, on_closed: impl FnOnce(&str) + Send + 'static) {
        while let Some(message) = inbound.recv().await {
            match message {
                Inbound::Frame(frame) => self.on_frame(&frame),
                Inbound::Closed => break,
            }
        }
        let tx = {
            let mut st = self.lock();
            st.closed = true;
            st.active.take().and_then(|mut a| a.tx.take())
        };
        if let Some(tx) = tx {
            let _ = tx.send(Terminal::Closed("host exited".into()));
        }
        on_closed(&self.id);
    }

    /// 프레임 하나: 이벤트 모양을 풀고, 이 프롬프트의 것인지 가려 변환한다(원본 `receivedSdkEvent`·`#enqueueSdkFrame`).
    fn on_frame(self: &Arc<Self>, frame: &Value) {
        match frame.get("type").and_then(Value::as_str) {
            Some("event") => {}
            Some("reverse_request") => return self.forward_reverse(frame),
            _ => return,
        }
        let Some(payload) = frame.get("payload").filter(|p| p.is_object()) else { return };
        // 턴 내용은 `payload.event`에, 수명 주기 이벤트는 `payload` 자체가 이벤트다.
        let event = payload.get("event").filter(|e| e.is_object()).unwrap_or(payload);
        if event.get("type").and_then(Value::as_str).is_none() {
            return;
        }
        let id_of = |key: &str| frame.get(key).or_else(|| event.get(key)).and_then(Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_string);
        let (Some(command_id), Some(turn_id)) = (id_of("commandId"), id_of("turnId")) else { return };
        let mut st = self.lock();
        let Some(active) = st.active.as_mut() else { return };
        // 호스트가 받아들였다고 답하기 전의 프레임은 미룬다(원본 `deferredFrames`).
        let Some(owner) = active.corr.clone() else {
            active.deferred.push(frame.clone());
            return;
        };
        if owner != (command_id, turn_id) {
            return;
        }
        self.handle_owned(&mut st, event);
    }

    /// 호스트의 역방향 요청(`fs.readTextFile`·`fs.writeTextFile`)을 ACP 클라이언트 요청으로 바꿔 보내고 답을 돌려준다
    /// (원본 `AcpSdkAdapter.#onFrame` 1139·`createAcpReverseConnection`의 `methods` 표). 실패는 `acp_reverse_failed`다.
    fn forward_reverse(self: &Arc<Self>, frame: &Value) {
        let text = |key: &str| frame.get(key).and_then(Value::as_str).unwrap_or("").to_string();
        let (id, lease_id) = (text("id"), text("leaseId"));
        let method = frame.pointer("/payload/method").and_then(Value::as_str).unwrap_or("").to_string();
        let mut params = frame.pointer("/payload/payload").filter(|p| p.is_object()).cloned().unwrap_or_else(|| json!({}));
        params["sessionId"] = json!(self.id);
        let me = self.clone();
        tokio::spawn(async move {
            let outcome = match method.as_str() {
                "fs.readTextFile" => me.out.request("fs/read_text_file", params).await,
                "fs.writeTextFile" => me.out.request("fs/write_text_file", params).await,
                other => {
                    me.link.reverse_respond(&id, &lease_id, Err(("acp_reverse_unavailable".into(), format!("ACP reverse method is unavailable: {other}"))));
                    return;
                }
            };
            let outcome = outcome.map_err(|e| ("acp_reverse_failed".to_string(), e.get("message").and_then(Value::as_str).unwrap_or("ACP reverse request failed.").to_string()));
            me.link.reverse_respond(&id, &lease_id, outcome);
        });
    }

    /// 호스트가 프롬프트를 받아들였다: 상관 id를 정하고 미룬 프레임을 차례대로 푼다.
    pub fn acknowledge(self: &Arc<Self>, command_id: String, turn_id: String) {
        let mut st = self.lock();
        let Some(active) = st.active.as_mut() else { return };
        active.corr = Some((command_id.clone(), turn_id.clone()));
        let deferred = std::mem::take(&mut active.deferred);
        for frame in deferred {
            let Some(payload) = frame.get("payload").filter(|p| p.is_object()) else { continue };
            let event = payload.get("event").filter(|e| e.is_object()).unwrap_or(payload);
            let matches = |key: &str, want: &str| frame.get(key).or_else(|| event.get(key)).and_then(Value::as_str) == Some(want);
            if matches("commandId", &command_id) && matches("turnId", &turn_id) {
                self.handle_owned(&mut st, event);
            }
        }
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
            _ => Terminal::Closed("ACP prompt terminal was invalid or incomplete.".into()),
        };
        // 스트림으로 내지 못한 끝 글(`finalText`)은 이미 낸 글과 겹치지 않게 보탠다(원본 `resolveAcpFinalText`).
        if matches!(terminal, Terminal::Stopped(_))
            && let Some(final_text) = event.get("finalText").and_then(Value::as_str)
            && !final_text.trim().is_empty()
            && active.emitted != final_text
            && !active.emitted.contains(final_text)
            && let Some(tail) = final_text.strip_prefix(active.emitted.as_str())
            && !tail.trim().is_empty()
        {
            let mut update = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": tail}});
            if event.get("finalTextTruncated") == Some(&Value::Bool(true)) {
                update["_meta"] = json!({"gjcFinalTextTruncated": true});
            }
            self.update(update);
        }
        if let Some(tx) = active.tx.take() {
            let _ = tx.send(terminal);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}

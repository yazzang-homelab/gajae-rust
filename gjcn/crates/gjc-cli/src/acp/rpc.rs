//! ACP의 stdio JSON-RPC 바닥. 한 줄에 JSON 하나(ndjson)로 읽고 쓴다.
//!
//! 원본 근거: `modes/acp/acp-mode.ts`는 `@agentclientprotocol/sdk`의 `ndJsonStream`으로 stdout·stdin을 잇고,
//! 요청 실패는 `acpRequestFailure`(`acp-agent.ts` 1614)가 `{code, message, data:{code, details}}`로 바꾼다.
//! 에이전트가 클라이언트에 보내는 요청(`session/request_permission`)의 id는 0부터 센다(원본 SDK `AgentSideConnection`의 카운터, 실측).

use gjc_session::ownership::holder::{SessionOwnerHolderSummary, session_owner_holder_summary_from_value};
use gjc_session::ownership::operator_error::{OperatorError, find_operator_message};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::{mpsc::UnboundedSender, oneshot};

/// 짝 없는 UTF-16 서로게이트 이스케이프를 `\ufffd`로 정규화한 뒤 JSON 줄을 해석한다(원본 #7867).
pub fn parse_json_line(text: &str) -> Option<Value> {
    match serde_json::from_str(text) {
        Ok(value) => Some(value),
        Err(_) if text.contains("\\u") => {
            let normalized = gjc_sdk::surrogates::replace_lone_surrogate_escapes(text.to_owned());
            serde_json::from_str(&normalized).ok()
        }
        Err(_) => None,
    }
}

/// JSON-RPC 오류 코드(원본 SDK `RequestError`).
pub const INVALID_PARAMS: i64 = -32602;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INTERNAL_ERROR: i64 = -32603;
pub const AUTH_REQUIRED: i64 = -32000;

/// 요청 하나의 실패. `data`가 있으면 그대로 실린다.
#[derive(Debug, Clone)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>, data: Option<Value>) -> Self {
        RpcError { code, message: message.into(), data }
    }

    /// 원본 `AcpSdkAdapterError(code, message)`를 `acpRequestFailure`로 바꾼 것.
    /// `authentication_failed`는 -32000, `invalid_input`·`unsupported`·`unsupported_content`는 -32602, 나머지는 -32603이다.
    pub fn adapter(code: &str, message: impl Into<String>) -> Self {
        let details = message.into();
        // SDK `RequestError`는 메시지를 "<기본 문구>: <세부>"로 잇는다(실측).
        let (rpc_code, base) = match code {
            "authentication_failed" => (AUTH_REQUIRED, "Authentication required"),
            "invalid_input" | "unsupported" | "unsupported_content" => (INVALID_PARAMS, "Invalid params"),
            _ => (INTERNAL_ERROR, "Internal error"),
        };
        let data = json!({"code": code, "details": details});
        RpcError { code: rpc_code, message: format!("{base}: {details}"), data: Some(data) }
    }

    /// 원본 `acpRequestFailure`(`d8fd6f1b4b`, `5ab2506f03`): `message`·`data.code`·`data.details`는 그대로 두고
    /// 운영자 문구가 있으면 `data.operatorMessage`를, `live_session`에 점유자 요약이 있으면 `data.holder`를 덧붙인다.
    pub fn with_operator_message(mut self, operator_message: Option<&str>) -> Self {
        if let Some(text) = operator_message.map(str::trim).filter(|s| !s.is_empty())
            && let Some(Value::Object(map)) = self.data.as_mut()
        {
            map.insert("operatorMessage".into(), json!(text));
        }
        self
    }

    /// `live_session` 거절의 점유자 요약(`{ surface, pid }`)을 `data.holder`에 붙인다(원본 `5ab2506f03`).
    pub fn with_holder(mut self, holder: Option<&SessionOwnerHolderSummary>) -> Self {
        if let Some(holder) = holder
            && let Some(Value::Object(map)) = self.data.as_mut()
            && map.get("code").and_then(Value::as_str) == Some("live_session")
        {
            map.insert("holder".into(), json!({"surface": holder.surface.as_string(), "pid": holder.pid}));
        }
        self
    }

    /// JSON `error.details`에 실린 점유자(`holder`)가 유효하면 `data.holder`에 붙인다.
    pub fn with_holder_from_details(self, details: Option<&Value>) -> Self {
        let holder = details.and_then(|d| d.get("holder")).and_then(session_owner_holder_summary_from_value);
        self.with_holder(holder.as_ref())
    }

    /// `OperatorError`(`SessionHeldError`·`ManagedAppendIdentityMismatchError` 등)를 `acpRequestFailure` 규칙으로 변환한다.
    /// `message`·`data.code`·`data.details`는 바꾸지 않고 운영자 문구만 `data.operatorMessage`에 싣는다.
    #[allow(dead_code)]
    pub fn from_operator_error<E: OperatorError + std::fmt::Display>(code: &str, outer_message: &str, error: &E) -> Self {
        let inner_message = error.to_string();
        let op = error
            .operator_message()
            .and_then(|msg| find_operator_message(outer_message, error.machine_code(), &inner_message, msg));
        RpcError::adapter(code, outer_message).with_operator_message(op)
    }

    /// `SessionError`를 `acpRequestFailure` 규칙으로 변환한다(`d8fd6f1b4b`).
    #[allow(dead_code)]
    pub fn from_session_error(code: &str, error: &gjc_session::session::SessionError) -> Self {
        let message = error.to_string();
        RpcError::adapter(code, message).with_operator_message(error.operator_message())
    }

    /// 원본 SDK가 내는 그대로의 문구(따옴표가 겹친 것도 실측 그대로).
    pub fn method_not_found(method: &str) -> Self {
        RpcError::new(METHOD_NOT_FOUND, format!("\"Method not found\": {method}"), Some(json!({"method": method})))
    }

    /// 코드 없는 평범한 오류(원본 `throw new Error`): 메시지는 "Internal error", 세부는 `data.details`.
    pub fn plain(details: impl Into<String>) -> Self {
        RpcError::new(INTERNAL_ERROR, "Internal error", Some(json!({"details": details.into()})))
    }

    pub fn to_value(&self) -> Value {
        let mut error = json!({"code": self.code, "message": self.message});
        if let Some(data) = &self.data {
            error["data"] = data.clone();
        }
        error
    }
}

/// 클라이언트로 나가는 쪽: 쓰기 줄, 클라이언트에 건 요청의 대기표.
pub struct Out {
    lines: UnboundedSender<String>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value, Value>>>>,
    next_id: AtomicU64,
}

impl Out {
    pub fn new(lines: UnboundedSender<String>) -> Out {
        Out { lines, pending: Mutex::new(HashMap::new()), next_id: AtomicU64::new(0) }
    }

    fn write(&self, value: &Value) {
        // 받는 쪽(쓰기 작업)은 stdout이 닫히면 끝난다. 그때 남은 쓰기는 버려도 된다.
        let _ = self.lines.send(value.to_string());
    }

    pub fn notify(&self, method: &str, params: Value) {
        self.write(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// `session/update` 알림 하나.
    pub fn update(&self, session_id: &str, update: Value) {
        self.notify("session/update", json!({"sessionId": session_id, "update": update}));
    }

    pub fn respond(&self, id: &Value, result: Value) {
        self.write(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    pub fn respond_error(&self, id: &Value, error: &RpcError) {
        self.write(&json!({"jsonrpc": "2.0", "id": id, "error": error.to_value()}));
    }

    /// 클라이언트에 요청을 걸고 답을 기다린다. 오류 답은 `Err(error 객체)`.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).insert(id, tx);
        self.write(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        rx.await.unwrap_or_else(|_| Err(json!({"code": INTERNAL_ERROR, "message": "ACP connection closed"})))
    }

    /// 클라이언트의 응답 줄을 대기표에 맞춘다. 맞는 요청이 있으면 참.
    pub fn accept_response(&self, message: &Value) -> bool {
        let Some(id) = message.get("id").and_then(Value::as_u64) else { return false };
        let waiter = self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        let Some(waiter) = waiter else { return false };
        let outcome = match message.get("error") {
            Some(error) => Err(error.clone()),
            None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
        };
        let _ = waiter.send(outcome);
        true
    }

    /// 연결이 닫혔다: 대기 중인 요청을 모두 실패로 끝낸다.
    pub fn fail_pending(&self) {
        let drained: Vec<_> = self.pending.lock().unwrap_or_else(|e| e.into_inner()).drain().collect();
        for (_, waiter) in drained {
            let _ = waiter.send(Err(json!({"code": INTERNAL_ERROR, "message": "ACP connection closed"})));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 어댑터_오류는_코드별_기본_문구와_세부를_잇는다() {
        let error = RpcError::adapter("invalid_input", "나쁜 입력");
        assert_eq!((error.code, error.message.as_str()), (INVALID_PARAMS, "Invalid params: 나쁜 입력"));
        assert_eq!(error.data, Some(json!({"code": "invalid_input", "details": "나쁜 입력"})));
        assert_eq!(RpcError::adapter("not_found", "x").code, INTERNAL_ERROR);
        assert_eq!(RpcError::adapter("authentication_failed", "x").code, AUTH_REQUIRED);
        assert_eq!(RpcError::method_not_found("a/b").message, "\"Method not found\": a/b");
    }

    #[test]
    fn 클라이언트_응답은_요청_id로_대기표에_맞는다() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let out = Out::new(tx);
        assert!(!out.accept_response(&json!({"id": 9, "result": {}})), "건 적 없는 id는 맞지 않는다");
    }

    #[test]
    fn operator_message_and_holder_preserve_wire_contract() {
        use gjc_session::ownership::holder::{SessionHeldError, SessionOwnerBaseSurface, SessionOwnerHolder};

        let plain = RpcError::adapter("internal", "managed_append_identity_mismatch");
        assert_eq!(plain.message, "Internal error: managed_append_identity_mismatch");
        assert_eq!(plain.data, Some(json!({"code": "internal", "details": "managed_append_identity_mismatch"})));

        let held = SessionHeldError::new(
            "0198a1b2-3c4d",
            Some(SessionOwnerHolder {
                surface: SessionOwnerBaseSurface::Terminal.into(),
                pid: 4242,
                host: None,
                gjc_version: None,
                claimed_at: None,
            }),
        );
        let mapped = RpcError::from_operator_error("live_session", "session_held", &held)
            .with_holder_from_details(Some(&json!({"holder": {"surface": "terminal", "pid": 4242}})));
        assert_eq!(mapped.message, "Internal error: session_held");
        assert_eq!(mapped.data.as_ref().unwrap()["code"], "live_session");
        assert_eq!(mapped.data.as_ref().unwrap()["details"], "session_held");
        assert_eq!(mapped.data.as_ref().unwrap()["operatorMessage"], held.operator_message);
        assert_eq!(mapped.data.as_ref().unwrap()["holder"], json!({"surface": "terminal", "pid": 4242}));

        // Outer wrapper carrying a local path must not leak or attach inner operatorMessage.
        let wrapped = RpcError::from_operator_error("internal", "Failed at /tmp/secret", &held);
        assert!(wrapped.data.as_ref().unwrap().get("operatorMessage").is_none());
    }

    #[test]
    fn lone_surrogate_json_line_parses_cleanly() {
        let parsed = parse_json_line(r#"{"jsonrpc":"2.0","method":"test","params":{"text":"a\ud83eb"}}"#).unwrap();
        assert_eq!(parsed["params"]["text"], "a\u{fffd}b");
    }
}

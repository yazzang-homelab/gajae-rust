//! 폰이 부르는 RPC 메서드를 허브와 업로드 저장소로 나눠 보낸다. 원본 `bridge/src/server.ts:103-153`의 `dispatch`.
//!
//! 원본과 다른 점:
//! - `sessionId`가 문자열이 아니면 `-32602`("sessionId must be a string")로 거절한다. 원본은 그 값을 그대로 세션 표의 키로 쓰고,
//!   매개변수(`p`)가 아예 없으면 `TypeError`(-32603)가 난다. 앱은 언제나 문자열을 보낸다.
//! - `session.list`의 `cwd`·`cursor`·`query`와 `session.new`·`session.open`·`session.fork`의 `cwd`는 문자열일 때만 쓴다.

use std::cell::RefCell;

use serde_json::{Value, json};

use crate::hub::{Hub, SdkCall};
use crate::rpc::{RpcError, RpcResult};
use crate::state::js_string;
use crate::uploads::UploadStore;
use crate::util::now_ms;

/// RPC의 답. 스냅숏처럼 이미 JSON 글로 조립된 것은 다시 풀지 않고 그대로 싣는다.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Json(Value),
    /// JSON 글.
    Text(String),
}

impl Reply {
    /// 답의 JSON 글.
    pub fn into_text(self) -> String {
        match self {
            Reply::Json(value) => value.to_string(),
            Reply::Text(text) => text,
        }
    }
}

impl From<Value> for Reply {
    fn from(value: Value) -> Reply {
        Reply::Json(value)
    }
}

/// 허브와 업로드 저장소를 쥔 라우터. 연결들이 같이 쓴다.
pub struct Router {
    pub hub: Hub,
    pub uploads: RefCell<UploadStore>,
}

fn field<'a>(p: Option<&'a Value>, name: &str) -> Option<&'a Value> {
    p.and_then(|p| p.get(name))
}

fn text<'a>(p: Option<&'a Value>, name: &str) -> Option<&'a str> {
    field(p, name).and_then(Value::as_str)
}

fn session_id(p: Option<&Value>) -> RpcResult<&str> {
    text(p, "sessionId").ok_or_else(|| RpcError::new(-32602, "sessionId must be a string"))
}

impl Router {
    pub fn new(hub: Hub, uploads: UploadStore) -> Router {
        Router { hub, uploads: RefCell::new(uploads) }
    }

    /// 메서드 하나를 처리한다. `client_id`는 연결의 id다.
    pub async fn dispatch(&self, client_id: &str, method: &str, p: Option<&Value>) -> RpcResult<Reply> {
        let hub = &self.hub;
        let reply = match method {
            "host.info" => hub.host_info().await?.into(),
            "session.list" => hub.list_sessions(text(p, "cwd"), text(p, "cursor"), text(p, "query")).into(),
            "session.new" => Reply::Text(hub.new_session(client_id, text(p, "cwd")).await?),
            "session.open" => {
                // `afterSeq ?? 0`. 수가 아닌 값은 원본에서 모든 비교가 거짓이 되어 0과 다르게 굴지만, 앱은 수만 보낸다.
                let after_seq = field(p, "afterSeq").and_then(Value::as_f64).unwrap_or(0.0);
                Reply::Text(hub.open_session(client_id, session_id(p)?, text(p, "cwd"), after_seq).await?)
            }
            "session.fork" => Reply::Text(hub.fork_session(client_id, session_id(p)?, text(p, "cwd")).await?),
            "session.delete" => hub.delete_session(session_id(p)?).await?.into(),
            "session.close" => {
                hub.close_session(client_id, session_id(p)?);
                json!({"ok": true}).into()
            }
            "session.prompt" => hub.prompt(session_id(p)?, field(p, "prompt").unwrap_or(&Value::Null), false).await?.into(),
            "session.interrupt" => hub.interrupt(session_id(p)?).await?.into(),
            "session.cancel" => hub.cancel(session_id(p)?).await?.into(),
            "session.setConfig" => hub.set_config(session_id(p)?, field(p, "configId"), field(p, "value")).await?.into(),
            "session.setPermissionMode" => hub.set_permission_mode(session_id(p)?, field(p, "mode")).await?.into(),
            "model.roles" => hub.model_roles()?.into(),
            // `p.value ?? null`
            "model.setRole" => hub.set_model_role(session_id(p)?, field(p, "role"), Some(field(p, "value").unwrap_or(&Value::Null))).await?.into(),
            "sdk.query" | "sdk.control" => {
                let kind = if method == "sdk.query" { "query" } else { "control" };
                let session_id = session_id(p)?;
                let Some(op) = text(p, "op") else {
                    let shown = field(p, "op").map_or_else(|| "undefined".to_string(), js_string);
                    return Err(RpcError::new(-32601, format!("sdk {kind} {shown} is not exposed to the phone")));
                };
                let input = field(p, "input").filter(|input| !input.is_null()).cloned();
                let confirm = kind == "control" && field(p, "confirm") == Some(&Value::Bool(true));
                hub.sdk(SdkCall { session_id, kind, op, input, confirm, internal: false }).await?.into()
            }
            "permission.respond" => match text(p, "requestId") {
                Some(request_id) => hub.respond_permission(request_id, field(p, "optionId"))?.into(),
                // 문자열이 아닌 id는 어떤 요청과도 맞지 않는다.
                None => json!({"ok": false}).into(),
            },
            "permission.list" => Reply::Text(format!("{{\"requests\":{}}}", hub.pending_permissions())),
            "upload.begin" => self.uploads.borrow_mut().begin(client_id, p.unwrap_or(&Value::Null))?.into(),
            "upload.chunk" => self.uploads.borrow_mut().chunk(client_id, p.unwrap_or(&Value::Null))?.into(),
            "upload.commit" => self.uploads.borrow_mut().commit(client_id, p.unwrap_or(&Value::Null))?.into(),
            "ping" => json!({"pong": now_ms()}).into(),
            _ => return Err(RpcError::new(-32601, format!("unknown method {method}"))),
        };
        Ok(reply)
    }
}

//! 세션 호스트의 역방향 임대(원본 `sdk/host/reverse-leases.ts` `ReverseLeaseRuntime`, `host.ts` 804–855의 프레임 처리).
//!
//! 클라이언트가 `register_provider {capability, definitions}`로 능력 하나의 임대를 잡으면, 호스트는 그 연결에
//! `reverse_request {id, capability, connectionId, leaseId, payload:{method, payload}}`를 보내고 `reverse_response`로 답을 받는다.
//! 임대는 `provider_heartbeat`로 늘리고(15초 안에) `lease_release`로 놓는다. 연결이 닫히면 유예 15초 뒤에 다른 연결이 잡을 수 있다.
//!
//! 효과가 있는 능력은 `fs`뿐이다: 임대가 살아 있는 동안 read·write 도구가 클라이언트의 `fs.readTextFile`·`fs.writeTextFile`을 쓴다
//! (`gjc_tools::bridge`; 원본 `session-runtime.ts` 7910 `setSdkClientBridge`). 다른 능력(`permission`·`terminal`·`ui`)은 임대만 기록한다:
//! 허락·질문의 ACP 채널은 이 구현에서 `permission.channel.set`·`ask.requests.list` 조회로 한다(`acp/agent.rs`).
//!
//! 원본과 다른 점: 만료 청소 타이머가 없다. 만료는 임대를 볼 때(`live`·`request`·`register`) 알아채고 정의를 거둔다.

use futures::future::BoxFuture;
use gjc_core::now_ms;
use gjc_tools::bridge::{BridgeError, ClientBridge, set_client_bridge};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc::UnboundedSender, oneshot};

const LEASE_TTL_MS: u64 = 15_000;
const RECLAIM_GRACE_MS: u64 = 15_000;
const MAX_OUTSTANDING: usize = 64;
const MAX_PAYLOAD_BYTES: usize = 256 * 1024;

/// (오류 코드, 문구). 원본 `ReverseLeaseError`는 문구가 코드와 같다.
pub type LeaseError = (String, String);

fn lease_error(code: &str) -> LeaseError {
    (code.to_string(), code.to_string())
}

#[derive(Clone)]
struct Lease {
    lease_id: String,
    conn: String,
    capability: String,
    definitions: Value,
    expires_at: u64,
    grace_until: Option<u64>,
    active: bool,
}

impl Lease {
    fn state_frame(&self) -> Value {
        json!({"type": "lease_state", "id": "", "connectionId": self.conn, "capability": self.capability, "leaseId": self.lease_id,
               "leaseExpiresAt": iso(self.expires_at), "active": self.active})
    }
}

struct Outstanding {
    conn: String,
    lease_id: String,
    reply: oneshot::Sender<Result<Value, LeaseError>>,
}

#[derive(Default)]
struct Inner {
    leases: HashMap<String, Lease>,
    /// (연결, 멱등 키) → (지문, 임대 id).
    idempotency: HashMap<(String, String), (String, String)>,
    outstanding: HashMap<String, Outstanding>,
    installed: Vec<String>,
    /// 시작 이벤트를 내보낸 도구 호출 id(끝 이벤트까지).
    started: std::collections::HashSet<String>,
    senders: HashMap<String, UnboundedSender<String>>,
}

#[derive(Default)]
pub struct Reverse {
    inner: Mutex<Inner>,
}

fn iso(ms: u64) -> String {
    chrono::DateTime::from_timestamp_millis(i64::try_from(ms).unwrap_or(0)).unwrap_or_default().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn fingerprint(capability: &str, definitions: &Value, expected: Option<&str>) -> String {
    json!({"capability": capability, "definitions": definitions, "expectedLeaseId": expected}).to_string()
}

/// `registeredNames`: 정의 목록(또는 목록을 값으로 가진 객체)에서 `name` 문자열들.
pub fn registered_names(definitions: &Value) -> Vec<String> {
    let entries: Vec<&Value> = match definitions {
        Value::Array(a) => a.iter().collect(),
        Value::Object(o) => o.values().filter_map(Value::as_array).flatten().collect(),
        _ => Vec::new(),
    };
    entries.into_iter().filter_map(|e| e.get("name").and_then(Value::as_str).map(str::to_string)).collect()
}

impl Reverse {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 도구 호출의 시작 이벤트를 클라이언트에 내보냈다(실행기의 이벤트는 도구와 따로 달려, 요청이 이벤트를 앞지르지 않게 한다).
    pub fn tool_started(&self, call_id: &str) {
        self.lock().started.insert(call_id.to_string());
    }

    pub fn tool_ended(&self, call_id: &str) {
        self.lock().started.remove(call_id);
    }

    /// 이 호출의 시작 이벤트가 나갈 때까지 기다린다. 이벤트가 없는 호출(하위 에이전트 등)은 짧은 한도 뒤에 그냥 간다.
    pub async fn after_tool_start(&self, call_id: Option<String>) {
        let Some(call_id) = call_id else { return };
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(500);
        while !self.lock().started.contains(&call_id) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    }

    /// 연결의 송신구를 알아 둔다(요청 프레임을 보낼 곳).
    pub fn connect(&self, conn: &str, tx: UnboundedSender<String>) {
        self.lock().senders.insert(conn.to_string(), tx);
    }

    fn install(this: &Arc<Self>, inner: &mut Inner, capability: &str, definitions: &Value) {
        if capability == "fs" {
            // 정의 이름이 없으면 둘 다, 있으면 알린 것만(원본 `canRead`·`canWrite`).
            let names = registered_names(definitions);
            let read = names.is_empty() || names.iter().any(|n| n == "fs.readTextFile");
            let write = names.is_empty() || names.iter().any(|n| n == "fs.writeTextFile");
            set_client_bridge(Some(Arc::new(FsBridge { reverse: this.clone(), read, write })));
        }
        if !inner.installed.iter().any(|c| c == capability) {
            inner.installed.push(capability.to_string());
        }
    }

    fn remove_definitions(inner: &mut Inner, capability: &str) {
        let Some(at) = inner.installed.iter().position(|c| c == capability) else { return };
        inner.installed.remove(at);
        if capability == "fs" {
            set_client_bridge(None);
        }
    }

    fn cancel_for_connection(inner: &mut Inner, conn: &str) {
        let ids: Vec<String> = inner.outstanding.iter().filter(|(_, o)| o.conn == conn).map(|(id, _)| id.clone()).collect();
        for id in ids {
            if let Some(o) = inner.outstanding.remove(&id) {
                let _ = o.reply.send(Err(lease_error("request_cancelled")));
            }
        }
    }

    /// 원본 `registerProvider`.
    pub fn register(this: &Arc<Self>, conn: &str, capability: &str, definitions: &Value, expected: Option<&str>, idempotency_key: Option<&str>) -> Result<(String, u64), LeaseError> {
        let mut inner = this.lock();
        let now = now_ms();
        let print = fingerprint(capability, definitions, expected);
        let key = idempotency_key.map(|k| (conn.to_string(), k.to_string()));
        if let Some(key) = &key
            && let Some((old_print, lease_id)) = inner.idempotency.get(key).cloned()
        {
            if old_print != print {
                return Err(lease_error("idempotency_conflict"));
            }
            if let Some(current) = inner.leases.get(capability)
                && current.lease_id == lease_id
                && current.active
                && current.expires_at > now
            {
                return Ok((current.lease_id.clone(), current.expires_at));
            }
        }
        let existing = inner.leases.get(capability).cloned();
        if let Some(e) = &existing
            && e.expires_at <= now
        {
            Self::remove_definitions(&mut inner, capability);
        }
        let record = |inner: &mut Inner, lease: Lease| {
            let out = (lease.lease_id.clone(), lease.expires_at);
            if let Some(key) = key.clone() {
                inner.idempotency.insert(key, (print.clone(), lease.lease_id.clone()));
            }
            inner.leases.insert(capability.to_string(), lease);
            out
        };
        // 놓으면서 넘겨 준 임대(`handoffTo`)를 이어받는다.
        if let Some(e) = existing.as_ref().filter(|e| !e.active && e.expires_at > now) {
            if e.conn != conn || Some(e.lease_id.as_str()) != expected {
                return Err(lease_error("provider_lease_conflict"));
            }
            Self::install(this, &mut inner, capability, definitions);
            let lease = Lease { lease_id: e.lease_id.clone(), conn: conn.to_string(), capability: capability.to_string(), definitions: definitions.clone(), expires_at: now + LEASE_TTL_MS, grace_until: None, active: true };
            return Ok(record(&mut inner, lease));
        }
        let reclaiming = existing.as_ref().is_some_and(|e| Some(e.lease_id.as_str()) == expected && e.grace_until.is_some_and(|g| now <= g));
        let refreshing = existing.as_ref().is_some_and(|e| e.active && e.conn == conn && e.expires_at > now);
        if let Some(e) = &existing
            && !reclaiming
            && !refreshing
            && e.conn != conn
            && e.expires_at > now
        {
            return Err(lease_error("provider_lease_conflict"));
        }
        if refreshing && let Some(e) = existing.as_ref().filter(|e| e.definitions == *definitions) {
            let mut lease = e.clone();
            lease.expires_at = now + LEASE_TTL_MS;
            lease.grace_until = None;
            return Ok(record(&mut inner, lease));
        }
        Self::install(this, &mut inner, capability, definitions);
        let lease_id = match &existing {
            Some(e) if reclaiming || refreshing => e.lease_id.clone(),
            _ => uuid::Uuid::new_v4().to_string(),
        };
        let lease = Lease { lease_id, conn: conn.to_string(), capability: capability.to_string(), definitions: definitions.clone(), expires_at: now + LEASE_TTL_MS, grace_until: None, active: true };
        Ok(record(&mut inner, lease))
    }

    fn owner<'a>(inner: &'a mut Inner, conn: &str, lease_id: &str) -> Result<&'a mut Lease, LeaseError> {
        inner.leases.values_mut().find(|l| l.lease_id == lease_id && l.active && l.conn == conn).ok_or_else(|| lease_error("not_lease_owner"))
    }

    /// 원본 `heartbeat`: `lease_state` 프레임.
    pub fn heartbeat(&self, conn: &str, lease_id: &str) -> Result<Value, LeaseError> {
        let mut inner = self.lock();
        let now = now_ms();
        let lease = Self::owner(&mut inner, conn, lease_id)?;
        if lease.expires_at <= now {
            let capability = lease.capability.clone();
            Self::remove_definitions(&mut inner, &capability);
            return Err(lease_error("lease_expired"));
        }
        lease.expires_at = now + LEASE_TTL_MS;
        lease.grace_until = None;
        Ok(lease.state_frame())
    }

    /// 원본 `release`: `lease_state` 프레임. `handoff_to`가 있으면 그 연결이 이어받도록 비활성으로 남긴다.
    pub fn release(&self, conn: &str, lease_id: &str, handoff_to: Option<&str>) -> Result<Value, LeaseError> {
        let mut inner = self.lock();
        let capability = Self::owner(&mut inner, conn, lease_id)?.capability.clone();
        Self::cancel_for_connection(&mut inner, conn);
        Self::remove_definitions(&mut inner, &capability);
        let Some(lease) = inner.leases.get_mut(&capability) else { return Err(lease_error("not_lease_owner")) };
        match handoff_to {
            Some(to) => {
                lease.conn = to.to_string();
                lease.expires_at = now_ms() + RECLAIM_GRACE_MS;
                lease.grace_until = None;
                lease.active = false;
                Ok(lease.state_frame())
            }
            None => {
                let frame = lease.state_frame();
                inner.leases.remove(&capability);
                Ok(frame)
            }
        }
    }

    /// 연결이 닫혔다: 그 연결의 임대는 만료시키고 유예를 주며, 날고 있던 요청은 취소한다.
    pub fn disconnect(&self, conn: &str) {
        let mut inner = self.lock();
        let now = now_ms();
        inner.senders.remove(conn);
        inner.idempotency.retain(|(c, _), _| c != conn);
        let owned: Vec<String> = inner.leases.values().filter(|l| l.conn == conn).map(|l| l.capability.clone()).collect();
        for capability in owned {
            if let Some(lease) = inner.leases.get_mut(&capability) {
                lease.expires_at = now;
                lease.grace_until = Some(now + RECLAIM_GRACE_MS);
            }
            Self::remove_definitions(&mut inner, &capability);
        }
        Self::cancel_for_connection(&mut inner, conn);
    }

    /// 살아 있는 임대를 쥔 연결이 있는가. 만료를 알아채면 정의를 거둔다.
    pub fn live(&self, capability: &str) -> bool {
        let mut inner = self.lock();
        Self::live_lease(&mut inner, capability).is_some()
    }

    fn live_lease(inner: &mut Inner, capability: &str) -> Option<Lease> {
        let lease = inner.leases.get(capability)?.clone();
        if !lease.active || lease.expires_at <= now_ms() {
            if lease.expires_at <= now_ms() {
                Self::remove_definitions(inner, capability);
            }
            return None;
        }
        Some(lease)
    }

    /// 원본 `respond`.
    pub fn respond(&self, conn: &str, id: &str, lease_id: &str, result: Result<Value, LeaseError>) -> Result<(), LeaseError> {
        let mut inner = self.lock();
        let Some(request) = inner.outstanding.get(id) else { return Err(lease_error("unknown_request")) };
        if request.conn != conn || request.lease_id != lease_id {
            return Err(lease_error("not_lease_owner"));
        }
        if let Some(request) = inner.outstanding.remove(id) {
            let _ = request.reply.send(result);
        }
        Ok(())
    }

    /// 원본 `request`: 임대를 쥔 연결에 요청을 보내고 답을 기다린다.
    pub fn request(&self, capability: &str, method: &str, payload: Value) -> Result<oneshot::Receiver<Result<Value, LeaseError>>, LeaseError> {
        let mut inner = self.lock();
        if payload.to_string().len() > MAX_PAYLOAD_BYTES {
            return Err(lease_error("payload_too_large"));
        }
        let Some(lease) = Self::live_lease(&mut inner, capability) else {
            let reserved = inner.leases.get(capability).is_some_and(|l| !l.active && l.expires_at > now_ms());
            return Err(lease_error(if reserved { "lease_unavailable" } else { "provider_required" }));
        };
        if inner.outstanding.len() >= MAX_OUTSTANDING {
            return Err(lease_error("too_many_outstanding"));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let frame = json!({"type": "reverse_request", "id": id, "capability": capability, "connectionId": lease.conn, "leaseId": lease.lease_id,
                           "payload": {"method": method, "payload": payload}});
        let Some(tx) = inner.senders.get(&lease.conn) else { return Err(lease_error("lease_unavailable")) };
        if tx.send(frame.to_string()).is_err() {
            return Err(lease_error("lease_unavailable"));
        }
        let (reply, receiver) = oneshot::channel();
        inner.outstanding.insert(id, Outstanding { conn: lease.conn, lease_id: lease.lease_id, reply });
        Ok(receiver)
    }

    /// 요청을 보내고 답까지 기다린다.
    pub async fn call(&self, capability: &str, method: &str, payload: Value) -> Result<Value, LeaseError> {
        let receiver = self.request(capability, method, payload)?;
        receiver.await.unwrap_or_else(|_| Err(lease_error("request_cancelled")))
    }
}

/// 임대 프레임 처리에서 쓰는 필드 검사. 틀리면 문구를 돌려준다(원본 `invalidFrame`: 코드 `invalid_reverse_frame`).
fn required_string<'a>(frame: &'a Map<String, Value>, key: &str) -> Result<&'a str, LeaseError> {
    frame.get(key).and_then(Value::as_str).ok_or_else(|| ("invalid_reverse_frame".to_string(), format!("{key} must be a string.")))
}

fn optional_string<'a>(frame: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, LeaseError> {
    match frame.get(key) {
        None => Ok(None),
        Some(v) => v.as_str().map(Some).ok_or_else(|| ("invalid_reverse_frame".to_string(), format!("{key} must be a string."))),
    }
}

fn require_connection(conn: &str, frame: &Map<String, Value>) -> Result<(), LeaseError> {
    if required_string(frame, "connectionId")? != conn {
        return Err(("invalid_reverse_frame".to_string(), "connectionId does not match the transport connection.".to_string()));
    }
    Ok(())
}

/// 임대 관련 프레임(`register_provider`·`provider_heartbeat`·`lease_release`·`reverse_response`)을 처리해 보낼 프레임을 돌려준다.
/// 실패는 원본 `errorFrame`처럼 `reverse_response` 모양(`ok:false`)이다.
pub fn handle_frame(reverse: &Arc<Reverse>, conn: &str, kind: &str, frame: &Map<String, Value>) -> Option<Value> {
    let outcome: Result<Option<Value>, LeaseError> = (|| match kind {
        "register_provider" => {
            let id = required_string(frame, "id")?;
            require_connection(conn, frame)?;
            let capability = required_string(frame, "capability")?;
            let definitions = frame.get("definitions").ok_or_else(|| ("invalid_reverse_frame".to_string(), "definitions is required.".to_string()))?;
            let (lease_id, expires_at) = Reverse::register(reverse, conn, capability, definitions, optional_string(frame, "expectedLeaseId")?, optional_string(frame, "idempotencyKey")?)?;
            Ok(Some(json!({"id": id, "type": "register_provider_result", "leaseId": lease_id, "leaseExpiresAt": iso(expires_at), "registeredNames": registered_names(definitions)})))
        }
        "provider_heartbeat" => {
            require_connection(conn, frame)?;
            reverse.heartbeat(conn, required_string(frame, "leaseId")?).map(Some)
        }
        "lease_release" => {
            require_connection(conn, frame)?;
            let handoff = optional_string(frame, "handoffTo")?;
            reverse.release(conn, required_string(frame, "leaseId")?, handoff).map(Some)
        }
        "reverse_response" => {
            let id = required_string(frame, "id")?;
            require_connection(conn, frame)?;
            let lease_id = required_string(frame, "leaseId")?;
            let ok = frame.get("ok").and_then(Value::as_bool).ok_or_else(|| ("invalid_reverse_frame".to_string(), "ok must be a boolean.".to_string()))?;
            let result = if ok {
                if !frame.contains_key("result") || frame.contains_key("error") {
                    return Err(("invalid_reverse_frame".to_string(), "Successful reverse responses require result and no error.".to_string()));
                }
                Ok(frame["result"].clone())
            } else {
                let error = frame.get("error").and_then(Value::as_object);
                let structured = error.and_then(|e| Some((e.get("code")?.as_str()?.to_string(), e.get("message")?.as_str()?.to_string())));
                match structured {
                    Some(e) if !frame.contains_key("result") => Err(e),
                    _ => return Err(("invalid_reverse_frame".to_string(), "Failed reverse responses require a structured error and no result.".to_string())),
                }
            };
            reverse.respond(conn, id, lease_id, result).map(|()| None)
        }
        _ => Ok(None),
    })();
    match outcome {
        Ok(frame) => frame,
        Err((code, message)) => {
            let text = |key: &str| frame.get(key).and_then(Value::as_str).unwrap_or("").to_string();
            Some(json!({"type": "reverse_response", "id": text("id"), "connectionId": conn, "leaseId": text("leaseId"), "ok": false, "error": {"code": code, "message": message}}))
        }
    }
}

/// `fs` 임대를 도구의 클라이언트 위임으로 잇는다(원본 `session-runtime.ts` 7910의 `bridge`).
struct FsBridge {
    reverse: Arc<Reverse>,
    read: bool,
    write: bool,
}

fn bridge_error((code, message): LeaseError) -> BridgeError {
    // 전송 경로가 없다는 표지(`transport_unavailable`·`bridge_unavailable`)만 디스크로 물러서게 한다.
    BridgeError { unavailable: matches!(code.as_str(), "transport_unavailable" | "bridge_unavailable"), message }
}

impl ClientBridge for FsBridge {
    fn capabilities(&self) -> (bool, bool) {
        // 임대가 만료됐으면 정의를 거두고 위임을 끈다(원본의 만료 청소).
        if self.reverse.live("fs") { (self.read, self.write) } else { (false, false) }
    }

    fn read_text(&self, call_id: Option<String>, path: String) -> BoxFuture<'static, Result<String, BridgeError>> {
        let reverse = self.reverse.clone();
        Box::pin(async move {
            reverse.after_tool_start(call_id).await;
            let result = reverse.call("fs", "fs.readTextFile", json!({"path": path})).await.map_err(bridge_error)?;
            match result.get("content").and_then(Value::as_str) {
                Some(content) => Ok(content.to_string()),
                None => Err(BridgeError { unavailable: false, message: "fs provider returned an invalid read response".into() }),
            }
        })
    }

    fn write_text(&self, call_id: Option<String>, path: String, content: String) -> BoxFuture<'static, Result<(), BridgeError>> {
        let reverse = self.reverse.clone();
        Box::pin(async move {
            reverse.after_tool_start(call_id).await;
            reverse.call("fs", "fs.writeTextFile", json!({"path": path, "content": content})).await.map(|_| ()).map_err(bridge_error)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::unbounded_channel;

    fn frame(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    fn register(reverse: &Arc<Reverse>, conn: &str, capability: &str, definitions: Value) -> Value {
        let f = frame(json!({"type": "register_provider", "id": "r1", "connectionId": conn, "capability": capability, "definitions": definitions}));
        handle_frame(reverse, conn, "register_provider", &f).unwrap_or(Value::Null)
    }

    #[test]
    fn 임대를_잡으면_이름이_돌아오고_다른_연결은_충돌한다() {
        let reverse = Arc::new(Reverse::default());
        let ok = register(&reverse, "c1", "terminal", json!([{"name": "terminal.create"}]));
        assert_eq!(ok["type"], "register_provider_result");
        assert_eq!(ok["registeredNames"], json!(["terminal.create"]));
        assert!(ok["leaseId"].as_str().is_some_and(|s| !s.is_empty()));
        let conflict = register(&reverse, "c2", "terminal", json!([]));
        assert_eq!((conflict["type"].as_str(), conflict["ok"].clone(), conflict["error"]["code"].as_str()), (Some("reverse_response"), json!(false), Some("provider_lease_conflict")));
        // 같은 연결이 같은 정의로 다시 잡으면 같은 임대를 늘린다.
        let again = register(&reverse, "c1", "terminal", json!([{"name": "terminal.create"}]));
        assert_eq!(again["leaseId"], ok["leaseId"]);
    }

    #[test]
    fn 틀린_프레임은_원본_문구의_reverse_response_오류다() {
        let reverse = Arc::new(Reverse::default());
        let f = frame(json!({"type": "register_provider", "id": "r1", "connectionId": "other", "capability": "fs", "definitions": []}));
        let out = handle_frame(&reverse, "c1", "register_provider", &f).unwrap_or(Value::Null);
        assert_eq!(out["error"], json!({"code": "invalid_reverse_frame", "message": "connectionId does not match the transport connection."}));
        let f = frame(json!({"type": "register_provider", "id": "r1", "connectionId": "c1", "capability": "fs"}));
        let out = handle_frame(&reverse, "c1", "register_provider", &f).unwrap_or(Value::Null);
        assert_eq!(out["error"]["message"], "definitions is required.");
        let f = frame(json!({"type": "provider_heartbeat", "connectionId": "c1", "leaseId": "none"}));
        assert_eq!(handle_frame(&reverse, "c1", "provider_heartbeat", &f).unwrap_or(Value::Null)["error"]["code"], "not_lease_owner");
    }

    #[test]
    fn 하트비트와_놓기는_lease_state를_낸다() {
        let reverse = Arc::new(Reverse::default());
        let lease = register(&reverse, "c1", "terminal", json!([]))["leaseId"].as_str().unwrap_or_default().to_string();
        let beat = handle_frame(&reverse, "c1", "provider_heartbeat", &frame(json!({"connectionId": "c1", "leaseId": lease}))).unwrap_or(Value::Null);
        assert_eq!((beat["type"].as_str(), beat["active"].clone(), beat["capability"].as_str()), (Some("lease_state"), json!(true), Some("terminal")));
        let freed = handle_frame(&reverse, "c1", "lease_release", &frame(json!({"connectionId": "c1", "leaseId": lease}))).unwrap_or(Value::Null);
        assert_eq!(freed["type"], "lease_state");
        assert!(!reverse.live("terminal"));
        // 놓은 뒤에는 다른 연결이 잡을 수 있다.
        assert_eq!(register(&reverse, "c2", "terminal", json!([]))["type"], "register_provider_result");
    }

    #[tokio::test]
    async fn 요청은_임대를_쥔_연결로_가고_응답이_돌아온다() {
        let reverse = Arc::new(Reverse::default());
        let (tx, mut rx) = unbounded_channel();
        reverse.connect("c1", tx);
        assert_eq!(reverse.call("ui", "ui.elicit", json!({})).await.unwrap_err().0, "provider_required");
        let lease = register(&reverse, "c1", "ui", json!([]))["leaseId"].as_str().unwrap_or_default().to_string();
        let caller = {
            let reverse = reverse.clone();
            tokio::spawn(async move { reverse.call("ui", "ui.elicit", json!({"message": "m"})).await })
        };
        let sent: Value = serde_json::from_str(&rx.recv().await.unwrap_or_default()).unwrap_or(Value::Null);
        assert_eq!((sent["type"].as_str(), sent["capability"].as_str(), sent["leaseId"].as_str()), (Some("reverse_request"), Some("ui"), Some(lease.as_str())));
        assert_eq!(sent["payload"], json!({"method": "ui.elicit", "payload": {"message": "m"}}));
        let id = sent["id"].as_str().unwrap_or_default();
        let wrong = handle_frame(&reverse, "c2", "reverse_response", &frame(json!({"id": id, "connectionId": "c2", "leaseId": lease, "ok": true, "result": {}}))).unwrap_or(Value::Null);
        assert_eq!(wrong["error"]["code"], "not_lease_owner");
        let none = handle_frame(&reverse, "c1", "reverse_response", &frame(json!({"id": id, "connectionId": "c1", "leaseId": lease, "ok": true, "result": {"content": "x"}})));
        assert!(none.is_none(), "성공한 응답에는 호스트가 되돌릴 프레임이 없다");
        assert_eq!(caller.await.unwrap().unwrap(), json!({"content": "x"}));
    }

    #[tokio::test]
    async fn 연결이_닫히면_날고_있던_요청이_취소되고_유예_안에_이어받으면_같은_임대다() {
        let reverse = Arc::new(Reverse::default());
        let (tx, mut rx) = unbounded_channel();
        reverse.connect("c1", tx);
        let lease = register(&reverse, "c1", "terminal", json!([]))["leaseId"].as_str().unwrap_or_default().to_string();
        let caller = {
            let reverse = reverse.clone();
            tokio::spawn(async move { reverse.call("terminal", "terminal.create", json!({})).await })
        };
        let _ = rx.recv().await;
        reverse.disconnect("c1");
        assert_eq!(caller.await.unwrap().unwrap_err().0, "request_cancelled");
        assert!(!reverse.live("terminal"));
        // 원래 임대 id를 대면 새 연결이 유예 안에 같은 임대를 되찾는다(원본 `reclaiming`).
        let f = frame(json!({"type": "register_provider", "id": "r2", "connectionId": "c2", "capability": "terminal", "definitions": [], "expectedLeaseId": lease}));
        let again = handle_frame(&reverse, "c2", "register_provider", &f).unwrap_or(Value::Null);
        assert_eq!(again["leaseId"].as_str(), Some(lease.as_str()));
        assert!(reverse.live("terminal"));
    }
}

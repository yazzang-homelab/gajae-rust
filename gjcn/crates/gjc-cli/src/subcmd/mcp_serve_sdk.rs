//! `gjcn mcp-serve sdk`: SDK 브로커를 모델에 보이는 MCP 도구 4개(`gjc_session_control|query|global|list`)로 내놓는 stdio 서버.
//! 원본 `sdk/mcp/server.ts`(`createSdkMcpServer`·`runSdkMcpStdio`)를 옮겼다. 개행으로 끝나는 JSON-RPC 한 줄에 한 응답.
//!
//! 브로커·세션 연결: 브로커는 `gjcn sdk session`과 같은 길(`ensure_broker`, 격리 agent-dir에서만 이 실행 파일이 Rust 브로커를 띄운다.
//! 운영 agent-dir·`--attach-only`·`GJC_SDK_BROKER_AUTOSTART=0`이면 붙기만 한다)로 보장한다.
//! 세션 도구(control/query)는 원본 `SessionRouter`가 색인에서 붙은 세션만 쓰므로 브로커를 띄우지 않고, 이미 떠 있는 브로커에게
//! `session.get_endpoint`로 endpoint를 받아 호스트에 직접 붙는다(붙지 못하면 `not_found`).
//!
//! 이식하지 않은 것(원본과 다름): 원본 라우터의 상주 연결·재생·2초 재조정(요청마다 한 번 붙었다 끊는다), 입력 줄이 JSON `null`일 때의 Bun 충돌 로그
//! (같은 종료 코드 1로 끝내되 로그 글은 다르다), 종료 지연(원본은 stdin 종료 뒤 라우터를 정리하느라 30초쯤 걸린다. 여기서는 처리 중 요청이 끝나면 바로 끝난다).

use std::collections::HashSet;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gjc_sdk::broker::{BrokerClient, BrokerDiscovery, BrokerLauncher, DEFAULT_REQUEST_TIMEOUT, EndpointAuthority, EnsureOptions, HEARTBEAT_TTL, ensure_broker, read_broker_discovery};
use gjc_sdk::protocol::{is_session_lifecycle_mutation, validate_adapter_secret_fields};
use gjc_sdk::{Client, SdkError};
use gjc_sdk_state::js::js_json;
use serde_json::{Map, Value, json};

use crate::sdk_failure::{self, BrokerLockRefusalInfo};
use crate::sdk_ops::{self, Disposition, Kind};
use crate::sdk_session as session;

pub const SERVER_NAME: &str = "gjc-sdk-mcp";
/// 원본 `SDK_MCP_TOOL_NAMES`.
pub const TOOL_NAMES: [&str; 4] = ["gjc_session_control", "gjc_session_query", "gjc_session_global", "gjc_session_list"];

const PROTOCOL_VERSION: &str = "2024-11-05";
const SUPPORTED_PROTOCOL_VERSIONS: [&str; 3] = [PROTOCOL_VERSION, "2025-03-26", "2025-06-18"];
const NEWEST_PROTOCOL_VERSION: &str = "2025-06-18";
const ENDPOINT_CREDENTIAL_OPERATION: &str = "session.get_endpoint";
const MCP_ACTOR_NAMESPACE: &str = "sdk:mcp";
const MCP_ACTOR_ID: &str = "gjc-sdk-mcp";
const SESSION_LIST_REQUEST_KEY: &str = "sdk:mcp:session.list";
/// 원본 `ROUTER_START_TIMEOUT_MS`: 라우터가 세션에 붙는 데 주는 시간.
const ATTACH_TIMEOUT: Duration = Duration::from_millis(3_000);
/// 원본 `SESSION_REQUEST_TIMEOUT_MS`(2 × 20 s).
const SESSION_REQUEST_TIMEOUT: Duration = Duration::from_millis(40_000);
/// 원본 `MAX_SESSION_LIST_PAGES`.
const MAX_SESSION_LIST_PAGES: usize = 10_000;
const PROMPT_OPERATIONS: [&str; 4] = ["turn.prompt", "turn.steer", "turn.follow_up", "turn.abort_and_prompt"];
const RELOAD_COMPONENTS: [&str; 5] = ["config", "models", "skills", "extensions", "tools"];
const SERVICE_TIERS: [&str; 9] = ["none", "auto", "default", "flex", "scale", "priority", "ultrafast", "openai-only", "claude-only"];

// ───────── 도구 스키마 ─────────

/// 원본 `schema(name)`: 키 순서까지 같다.
fn tool_schema(name: &str) -> Value {
    match name {
        "gjc_session_control" => json!({
            "name": name,
            "description": "Run a typed SDK control operation for one session.",
            "inputSchema": {
                "type": "object", "additionalProperties": false,
                "required": ["sessionId", "operation"],
                "properties": {
                    "sessionId": {"type": "string"},
                    "operation": {"type": "string"},
                    "input": {"type": "object"},
                    "confirm": {"type": "boolean", "description": "Required for destructive controls."},
                    "idempotencyKey": {"type": "string", "description": "Bounded idempotency key; required for turn.abort mode:terminal."},
                },
            },
        }),
        "gjc_session_query" => json!({
            "name": name,
            "description": "Run a typed SDK query for one session.",
            "inputSchema": {
                "type": "object", "additionalProperties": false,
                "required": ["sessionId", "query"],
                "properties": {
                    "sessionId": {"type": "string"},
                    "query": {"type": "string"},
                    "input": {"type": "object"},
                    "cursor": {"type": "string"},
                },
            },
        }),
        "gjc_session_global" => json!({
            "name": name,
            "description": "Run a typed agent-global SDK broker operation.",
            "inputSchema": {
                "type": "object", "additionalProperties": false,
                "required": ["operation"],
                "properties": {
                    "operation": {"type": "string"},
                    "input": {"type": "object"},
                    "idempotencyKey": {"type": "string", "description": "Required for session.create, session.fork, session.resume, session.close, and session.delete."},
                },
            },
        }),
        _ => json!({
            "name": name,
            "description": "List locally discoverable SDK session IDs.",
            "inputSchema": {"type": "object", "additionalProperties": false, "properties": {}},
        }),
    }
}

fn tools() -> Value {
    Value::Array(TOOL_NAMES.iter().map(|n| tool_schema(n)).collect())
}

// ───────── 입력 검사 ─────────

/// 원본 `asString`: 비어 있지 않은 문자열만.
fn as_string<'a>(args: &'a Map<String, Value>, name: &str) -> Option<&'a str> {
    args.get(name).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn error_payload(code: &str, message: &str) -> Value {
    json!({"ok": false, "error": {"code": code, "message": message}})
}

fn kind_label(kind: Kind) -> &'static str {
    match kind {
        Kind::Control => "control",
        Kind::Query => "query",
        Kind::Global => "global",
    }
}

/// 원본 `mcpOperationError`(= `adapterDispositionError("mcp", …, true)`와 `session.get_endpoint` 거절).
fn mcp_operation_error(kind: Kind, operation: &str) -> Option<Value> {
    let disposition = sdk_ops::find_mcp(kind, operation);
    let Some(disposition) = disposition else {
        return Some(error_payload("unknown_operation", &format!("Unknown {} operation: {operation}", kind_label(kind))));
    };
    if kind == Kind::Global && operation == ENDPOINT_CREDENTIAL_OPERATION {
        return Some(error_payload("endpoint_credential_forbidden", "session.get_endpoint is not available through MCP"));
    }
    match disposition {
        Disposition::Prohibited => Some(error_payload(
            "adapter_operation_prohibited",
            &format!("{operation} is not available through mcp."),
        )),
        Disposition::MachineOnly => Some(error_payload(
            "adapter_machine_only",
            &format!("{operation} is available only to machine-facing mcp clients."),
        )),
        Disposition::GenericSafe => None,
    }
}

/// 원본 `validateAdapterSecretFields`.
fn validate_secret_fields(operation: &str, input: &Map<String, Value>) -> Option<Value> {
    let value = Value::Object(input.clone());
    validate_adapter_secret_fields(operation, &value).map(|(code, message)| error_payload(code, message))
}

/// 원본 `validateRequiredPromptText`.
fn validate_required_prompt_text(operation: &str, input: &Map<String, Value>) -> Option<Value> {
    if operation == "turn.prompt" && input.contains_key("stagedImages") {
        if input.contains_key("images") {
            return Some(error_payload("invalid_input", "Direct and staged images cannot be mixed."));
        }
        if !session::has_valid_staged_images(input.get("stagedImages")) {
            return Some(error_payload("invalid_input", "stagedImages must contain 1–16 valid image IDs."));
        }
    }
    let usable_image = operation == "turn.prompt" && (input.get("images").and_then(Value::as_array).is_some_and(|a| a.iter().any(session::has_usable_image)) || session::has_valid_staged_images(input.get("stagedImages")));
    if PROMPT_OPERATIONS.contains(&operation) {
        let empty = match input.get("text").and_then(Value::as_str) {
            Some(text) => session::js_trim(text).is_empty() && !usable_image,
            None => true,
        };
        if empty {
            return Some(error_payload("invalid_input", "Prompt must not be empty."));
        }
    }
    None
}

/// 원본 `validateAdapterControl`(ultrafast 등급은 허용하지 않는다).
fn validate_adapter_control(operation: &str, input: &Map<String, Value>) -> Option<Value> {
    if let Some(error) = validate_required_prompt_text(operation, input) {
        return Some(error);
    }
    if operation == "runtime.reload" {
        let valid = input.get("components").and_then(Value::as_array).is_some_and(|items| items.iter().all(|c| c.as_str().is_some_and(|c| RELOAD_COMPONENTS.contains(&c))));
        if !valid {
            return Some(error_payload("invalid_reload_component", "runtime.reload components must be drawn from config, models, skills, extensions, or tools."));
        }
    }
    if operation == "service_tier.set" && !input.get("tier").and_then(Value::as_str).is_some_and(|t| t != "ultrafast" && SERVICE_TIERS.contains(&t)) {
        return Some(error_payload("invalid_input", "service_tier.set tier is invalid."));
    }
    None
}

/// `idempotencyKey`: 없으면 `None`, 있으면 비어 있지 않은 문자열이어야 한다.
fn idempotency_key(args: &Map<String, Value>) -> Result<Option<String>, Value> {
    match args.get("idempotencyKey") {
        None => Ok(None),
        Some(_) => match as_string(args, "idempotencyKey") {
            Some(key) => Ok(Some(key.to_string())),
            None => Err(error_payload("invalid_input", "idempotencyKey must be a non-empty string")),
        },
    }
}

fn is_lifecycle_operation(operation: &str) -> bool {
    // MCP 전역 경로는 생명주기 6연산만 받으며 `session.spawn`·`session.revise`는 제외한다.
    operation != "session.spawn" && is_session_lifecycle_mutation(operation)
}

/// 경로·stderr 없이 API 안전 잠금 거절 오류를 만든다(원본 `resultError` 잠금 거절 갈래).
pub(crate) fn lock_refusal_error_payload(info: BrokerLockRefusalInfo) -> Value {
    error_payload("broker_unavailable", &sdk_failure::broker_lock_refusal_api_message(info))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ───────── 오류 문구 ─────────

/// 원본 `resultError`가 `SdkClientError`에서 꺼내는 코드·메시지에 해당하는 값.
fn sdk_error_parts(error: &SdkError) -> (String, String) {
    match error {
        SdkError::Rejected { code, message } => (code.clone(), message.clone()),
        SdkError::Timeout | SdkError::Closed | SdkError::Uncertain(_) => ("uncertain_after_send".into(), "SDK request outcome is uncertain after the frame was sent.".into()),
        SdkError::Protocol(_) => ("protocol_error".into(), "SDK server sent a malformed frame.".into()),
        SdkError::Connect(_) | SdkError::Endpoint(_) => ("unavailable".into(), "SDK WebSocket is not connected".into()),
    }
}

fn sdk_error_payload(error: &SdkError) -> Value {
    let (code, message) = sdk_error_parts(error);
    error_payload(&code, &message)
}

/// 원본 `SdkClient`는 `ok:false`(또는 `status:"error"`) 응답을 `SdkClientError(code, message)`로 던지고, MCP는 그것을 `{ok:false,error:{code,message}}`로 낸다.
fn frame_failed(frame: &Value) -> bool {
    frame.get("ok") == Some(&Value::Bool(false)) || frame.get("status").and_then(Value::as_str) == Some("error")
}

fn frame_outcome(frame: Value) -> Value {
    if !frame_failed(&frame) {
        return frame;
    }
    let detail = frame.get("error").and_then(Value::as_object);
    let code = detail.and_then(|d| d.get("code")).and_then(Value::as_str).unwrap_or("unavailable");
    let message = detail.and_then(|d| d.get("message")).and_then(Value::as_str).unwrap_or("SDK request failed");
    error_payload(code, message)
}

// ───────── 서버 ─────────

/// 세션 호스트로 보낼 요청.
enum SessionRequest {
    Control { operation: String, input: Value, confirm: bool, key: Option<String> },
    Query { query: String, input: Value, cursor: Option<String> },
}

/// 도구 호출의 진행: 곧바로 답이 나왔거나, 네트워크가 필요해 스레드에서 돌릴 일.
enum Call {
    Ready(Value),
    Pending(Box<dyn FnOnce() -> Value + Send>),
}

/// JSON-RPC 처리의 진행.
enum Step {
    Reply(Value),
    Deferred(Box<dyn FnOnce() -> Value + Send>),
}

#[derive(Clone)]
struct Server {
    agent_dir: Arc<PathBuf>,
    /// 이 프로세스가 붙어 본 세션(원본 라우터의 붙은 세션 표). 한 번 붙었던 세션이 사라지면 원본은 `pre_send`, 처음 보는 세션이면 `not_found`다.
    known: Arc<Mutex<HashSet<String>>>,
}

/// 원본 `ensureBroker`: `gjcn sdk session`과 같은 정책(G1)으로 브로커를 보장한다.
pub(super) fn ensure(agent_dir: &Path) -> Result<BrokerDiscovery, SdkError> {
    ensure_with_refusal(agent_dir).map_err(|(err, _)| err)
}

fn ensure_with_refusal(agent_dir: &Path) -> Result<BrokerDiscovery, (SdkError, Option<BrokerLockRefusalInfo>)> {
    let mut options = EnsureOptions::new(agent_dir);
    let can_autostart = gjc_broker::guard_operational_dir(agent_dir).is_ok();
    if can_autostart && let Ok(exe) = std::env::current_exe() {
        options = options.launcher(BrokerLauncher::gjc(exe));
    }
    let started_at_ms = now_ms();
    ensure_broker(&options).map_err(|err| {
        let refusal = if can_autostart {
            sdk_failure::detect_broker_lock_refusal(agent_dir, None, Some(started_at_ms))
        } else {
            None
        };
        (err, refusal)
    })
}

/// `ensureBroker`가 던진 오류를 `resultError`로: `SdkClientError`(거절)만 코드를 갖고, 그 밖의 오류는 `unavailable`.
fn ensure_error_payload(error: &SdkError) -> Value {
    match error {
        SdkError::Rejected { code, message } => error_payload(code, message),
        other => error_payload("unavailable", &other.to_string()),
    }
}

impl Server {
    fn new(agent_dir: PathBuf) -> Server {
        Server { agent_dir: Arc::new(agent_dir), known: Arc::new(Mutex::new(HashSet::new())) }
    }

    /// 원본 `SessionRouter`의 붙은 세션 하나: 떠 있는 브로커에서 endpoint를 받아 호스트에 붙는다. 어디서든 못 붙으면 `None`(원본은 `not_found`).
    fn attach(&self, session_id: &str) -> Option<Client> {
        let discovery = read_broker_discovery(&self.agent_dir, HEARTBEAT_TTL).ok()??;
        let mut broker = BrokerClient::connect(&discovery, ATTACH_TIMEOUT).ok()?;
        let endpoint = broker.get_endpoint(session_id, &EndpointAuthority::default(), ATTACH_TIMEOUT);
        broker.close();
        Client::connect(&endpoint.ok()?, &[], ATTACH_TIMEOUT).ok()
    }

    /// 원본 `withSession`.
    fn with_session(&self, session_id: &str, request: SessionRequest) -> Value {
        let Some(mut client) = self.attach(session_id) else {
            if self.known.lock().unwrap_or_else(|e| e.into_inner()).contains(session_id) {
                return error_payload("pre_send", "SDK session attachment is unavailable: session not published.");
            }
            return error_payload("not_found", &format!("SDK session not found: {session_id}"));
        };
        self.known.lock().unwrap_or_else(|e| e.into_inner()).insert(session_id.to_string());
        let response = match request {
            SessionRequest::Control { operation, input, confirm, key } => client.control_frame(&operation, input, key.as_deref(), confirm, SESSION_REQUEST_TIMEOUT),
            SessionRequest::Query { query, input, cursor } => client.query_frame(&query, input, cursor.as_deref(), SESSION_REQUEST_TIMEOUT),
        };
        client.close();
        match response {
            Ok(frame) => frame_outcome(frame),
            Err(error) => sdk_error_payload(&error),
        }
    }

    /// 원본 `paginatedSessionList`.
    fn paginated_session_list(&self, discovery: &BrokerDiscovery, input: &Map<String, Value>) -> Value {
        let Ok(mut broker) = BrokerClient::connect(discovery, ATTACH_TIMEOUT) else {
            return error_payload("pre_send", "SDK broker connection failed.");
        };
        let timeout = session::lifecycle_request_timeout("session.list", input).unwrap_or(DEFAULT_REQUEST_TIMEOUT);
        let traversal = |message: &str| error_payload("protocol_error", message);
        let mut seen: HashSet<String> = HashSet::new();
        if let Some(first) = input.get("cursor").and_then(Value::as_str).filter(|c| !c.is_empty()) {
            seen.insert(first.to_string());
        }
        let mut cursor: Option<String> = None;
        let mut pages: Vec<(Value, Map<String, Value>)> = Vec::new();
        let mut outcome: Option<Value> = None;
        for _ in 0..MAX_SESSION_LIST_PAGES {
            let mut page_input = input.clone();
            if let Some(c) = &cursor {
                page_input.insert("cursor".into(), json!(c));
            }
            let response = match broker.request_frame("session.list", Value::Object(page_input), Some(SESSION_LIST_REQUEST_KEY), timeout) {
                Ok(frame) if frame_failed(&frame) => {
                    outcome = Some(frame_outcome(frame));
                    break;
                }
                Ok(frame) => frame,
                Err(error) => {
                    outcome = Some(sdk_error_payload(&error));
                    break;
                }
            };
            // `sessionListPageFromResponse`: 봉투가 `ok:true`이고 `result.sessions`가 배열이어야 한다.
            let Some(page) = response.get("result").and_then(Value::as_object).filter(|p| p.get("sessions").is_some_and(Value::is_array)).cloned() else {
                outcome = Some(traversal("session.list returned a malformed page."));
                break;
            };
            let next = match page.get("continuationCursor") {
                None => None,
                Some(Value::String(c)) if !c.is_empty() => Some(c.clone()),
                Some(_) => {
                    outcome = Some(traversal("session.list returned a malformed page."));
                    break;
                }
            };
            pages.push((response, page));
            match next {
                None => {
                    outcome = Some(session::aggregate_pages(std::mem::take(&mut pages)));
                    break;
                }
                Some(next) if !seen.insert(next.clone()) => {
                    outcome = Some(traversal("session.list returned a repeated continuation cursor."));
                    break;
                }
                Some(next) => cursor = Some(next),
            }
        }
        broker.close();
        outcome.unwrap_or_else(|| traversal("session.list exceeded the page budget."))
    }

    /// `gjc_session_list`·`session.list`: 브로커를 보장한 뒤 모든 쪽을 모은다.
    fn list(&self, input: &Map<String, Value>) -> Value {
        match ensure_with_refusal(&self.agent_dir) {
            Ok(discovery) => {
                let listed = self.paginated_session_list(&discovery, input);
                // 원본 라우터는 시작하면서 색인의 살아 있는 세션 전부에 붙는다.
                let rows = listed.pointer("/result/sessions").or_else(|| listed.get("sessions")).and_then(Value::as_array);
                let mut known = self.known.lock().unwrap_or_else(|e| e.into_inner());
                for row in rows.into_iter().flatten().filter(|r| r.get("live") == Some(&Value::Bool(true))) {
                    if let Some(id) = row.get("sessionId").and_then(Value::as_str) {
                        known.insert(id.to_string());
                    }
                }
                drop(known);
                listed
            }
            Err((_, Some(info))) => lock_refusal_error_payload(info),
            Err((error, None)) => ensure_error_payload(&error),
        }
    }

    /// 원본 `runLifecycle`(`SessionLifecycleService.execute`): 구조화된 결과를 그대로 돌려준다.
    fn lifecycle(&self, operation: &str, input: &Map<String, Value>, request_key: &str) -> Value {
        let failure = |certainty: &str, code: &str, message: &str| {
            json!({"ok": false, "operation": operation, "certainty": certainty, "error": {"code": code, "message": message}})
        };
        if !session::valid_source_entry_id(operation, input) {
            return failure("terminal", "invalid_input", "sourceEntryId must be a fork entry ID or null");
        }
        if operation == "session.close" {
            if !session::valid_session_close_if_idle(input) {
                return failure("terminal", "invalid_input", "session.close endpoint authority is invalid");
            }
            let (has_generation, has_incarnation) = (input.contains_key("endpointGeneration"), input.contains_key("endpointIncarnation"));
            if has_generation != has_incarnation
                || (has_generation
                    && !(session::valid_generation(input.get("endpointGeneration"))
                        && session::valid_incarnation(input.get("endpointIncarnation"))))
            {
                return failure("terminal", "invalid_input", "session.close endpoint authority is invalid");
            }
        }
        if operation == "session.reconcile_uncertain" && !session::valid_reconcile_target(input) {
            return failure("terminal", "invalid_request", "session.reconcile_uncertain target must carry complete identity-bound retirement proof");
        }
        let mut target = input.clone();
        if operation == "session.reconcile_uncertain"
            && let Some(cwd) = input.get("cwd").and_then(Value::as_str)
        {
            let cwd = session::js_resolve(cwd);
            target.insert("stateRoot".into(), json!(session::path_text(&Path::new(&cwd).join(".gjc").join("state"))));
            target.insert("cwd".into(), json!(cwd));
        }
        let key = session::derive_actor_lifecycle_key(MCP_ACTOR_NAMESPACE, MCP_ACTOR_ID, request_key, operation);
        let thrown = |error: &SdkError| {
            let (code, sent) = session::thrown_code(error);
            let (_, message) = sdk_error_parts(error);
            failure(session::certainty_for_thrown(&code, sent), &code, &message)
        };
        let discovery = match ensure_with_refusal(&self.agent_dir) {
            Ok(discovery) => discovery,
            Err((_, Some(info))) => return lock_refusal_error_payload(info),
            Err((error @ SdkError::Rejected { .. }, None)) => return thrown(&error),
            // 원본은 `ensureBroker`의 일반 오류(코드 없음)를 이 한 문구로 낸다.
            Err((_, None)) => return failure("retryable", "unavailable", "lifecycle broker request was unavailable"),
        };
        let timeout = session::lifecycle_request_timeout(operation, input).unwrap_or(DEFAULT_REQUEST_TIMEOUT);
        let mut broker = match BrokerClient::connect(&discovery, ATTACH_TIMEOUT) {
            Ok(broker) => broker,
            Err(_) => return failure("retryable", "unavailable", "SDK WebSocket connection failed"),
        };
        let response = broker.request_frame(operation, Value::Object(target.clone()), Some(&key), timeout);
        broker.close();
        let response = match response {
            Ok(response) => response,
            Err(error) => return thrown(&error),
        };
        if let Some(detail) = session::broker_error_detail(&response) {
            let mut err_obj = Map::new();
            err_obj.insert("code".into(), json!(detail.code));
            err_obj.insert("message".into(), json!(detail.message));
            if let Some(details) = detail.details {
                err_obj.insert("details".into(), details);
            }
            if let Some(holder) = detail.holder {
                err_obj.insert("holder".into(), holder.to_value());
            }
            return json!({
                "ok": false,
                "operation": operation,
                "certainty": session::certainty_for_broker_code(&detail.code),
                "error": Value::Object(err_obj),
            });
        }
        if response.get("ok") != Some(&Value::Bool(true)) {
            return failure("uncertain", "malformed_response", "lifecycle broker returned a malformed response");
        }
        let expected = matches!(operation, "session.resume" | "session.close" | "session.delete" | "session.reconcile_uncertain").then(|| target.get("sessionId").and_then(Value::as_str)).flatten();
        let parsed = if operation == "session.reconcile_uncertain" { session::reconcile_session_result(response.get("result"), &target) } else { session::lifecycle_session_result(response.get("result"), expected) };
        match parsed {
            Some(result) => json!({"ok": true, "operation": operation, "result": result}),
            None => failure("uncertain", "malformed_response", "lifecycle broker returned a malformed session result"),
        }
    }

    /// 원본 `callTool`. 검증은 곧바로, 브로커·세션에 닿는 일은 `Pending`으로 돌려준다(원본의 비동기와 같은 순서가 되도록).
    fn call_tool(&self, name: &str, args: &Map<String, Value>) -> Call {
        let server = self.clone();
        match name {
            "gjc_session_list" => Call::Pending(Box::new(move || server.list(&Map::new()))),
            "gjc_session_control" => {
                let (Some(session_id), Some(operation)) = (as_string(args, "sessionId"), as_string(args, "operation")) else {
                    return Call::Ready(error_payload("invalid_input", "sessionId and operation are required"));
                };
                let input = args.get("input").and_then(Value::as_object).cloned().unwrap_or_default();
                if let Some(error) = mcp_operation_error(Kind::Control, operation).or_else(|| validate_secret_fields(operation, &input)).or_else(|| validate_adapter_control(operation, &input)) {
                    return Call::Ready(error);
                }
                let key = match idempotency_key(args) {
                    Ok(key) => key,
                    Err(error) => return Call::Ready(error),
                };
                let (session_id, operation) = (session_id.to_string(), operation.to_string());
                let confirm = args.get("confirm") == Some(&Value::Bool(true));
                Call::Pending(Box::new(move || server.with_session(&session_id, SessionRequest::Control { operation, input: Value::Object(input), confirm, key })))
            }
            "gjc_session_query" => {
                let (Some(session_id), Some(query)) = (as_string(args, "sessionId"), as_string(args, "query")) else {
                    return Call::Ready(error_payload("invalid_input", "sessionId and query are required"));
                };
                let cursor = match args.get("cursor") {
                    None => None,
                    Some(_) => match as_string(args, "cursor") {
                        Some(cursor) => Some(cursor.to_string()),
                        None => return Call::Ready(error_payload("invalid_input", "cursor must be a string")),
                    },
                };
                let input = args.get("input").and_then(Value::as_object).cloned().unwrap_or_default();
                if let Some(error) = mcp_operation_error(Kind::Query, query) {
                    return Call::Ready(error);
                }
                let (session_id, query) = (session_id.to_string(), query.to_string());
                Call::Pending(Box::new(move || server.with_session(&session_id, SessionRequest::Query { query, input: Value::Object(input), cursor })))
            }
            "gjc_session_global" => {
                let Some(operation) = as_string(args, "operation") else {
                    return Call::Ready(error_payload("invalid_input", "operation is required"));
                };
                let input = args.get("input").and_then(Value::as_object).cloned().unwrap_or_default();
                if let Some(error) = mcp_operation_error(Kind::Global, operation).or_else(|| validate_secret_fields(operation, &input)) {
                    return Call::Ready(error);
                }
                let key = match idempotency_key(args) {
                    Ok(key) => key,
                    Err(error) => return Call::Ready(error),
                };
                if is_lifecycle_operation(operation) && key.is_none() {
                    return Call::Ready(error_payload("invalid_input", "idempotencyKey is required for lifecycle operations"));
                }
                let operation = operation.to_string();
                if operation == "session.list" {
                    return Call::Pending(Box::new(move || server.list(&input)));
                }
                if !is_lifecycle_operation(&operation) {
                    return Call::Ready(error_payload("unknown_operation", &format!("Unknown global operation: {operation}")));
                }
                let key = key.unwrap_or_default();
                Call::Pending(Box::new(move || server.lifecycle(&operation, &input, &key)))
            }
            _ => Call::Ready(error_payload("unknown_tool", &format!("Unknown SDK MCP tool: {name}"))),
        }
    }

    /// 원본 `handleJsonRpc`.
    fn rpc(&self, request: &Map<String, Value>) -> Step {
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let method = request.get("method");
        let params = request.get("params");
        match method.and_then(Value::as_str) {
            Some("initialize") => {
                let requested = params.and_then(Value::as_object).and_then(|p| p.get("protocolVersion")).and_then(Value::as_str);
                let version = requested.filter(|v| SUPPORTED_PROTOCOL_VERSIONS.contains(v)).unwrap_or(NEWEST_PROTOCOL_VERSION);
                Step::Reply(json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": version, "capabilities": {"tools": {}}, "serverInfo": {"name": SERVER_NAME, "version": crate::VERSION}}}))
            }
            Some("tools/list") => Step::Reply(json!({"jsonrpc": "2.0", "id": id, "result": {"tools": tools()}})),
            Some("tools/call") => {
                let empty = Map::new();
                let params = params.and_then(Value::as_object).unwrap_or(&empty);
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params.get("arguments").and_then(Value::as_object).unwrap_or(&empty);
                let wrap = move |payload: Value| {
                    let failed = payload.get("ok") == Some(&Value::Bool(false));
                    json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": js_json(&payload, None)}], "isError": failed}})
                };
                match self.call_tool(name, args) {
                    Call::Ready(payload) => Step::Reply(wrap(payload)),
                    Call::Pending(work) => Step::Deferred(Box::new(move || wrap(work()))),
                }
            }
            _ => Step::Reply(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("unknown_method:{}", js_to_string(method))}})),
        }
    }
}

/// JS 템플릿 문자열 속 `${value}`(`undefined`는 `None`).
fn js_to_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items.iter().map(|i| if i.is_null() { String::new() } else { js_to_string(Some(i)) }).collect::<Vec<_>>().join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
        Some(other) => js_json(other, None),
    }
}

fn write_line(out: &Mutex<std::io::Stdout>, value: &Value) {
    let mut stdout = out.lock().unwrap_or_else(|e| e.into_inner());
    let _ = writeln!(stdout, "{}", js_json(value, None));
    let _ = stdout.flush();
}

/// stdio 서버. stdin이 끝나면 처리 중인 요청을 마저 끝내고 0으로 끝난다.
pub fn run_stdio(agent_dir: &Path) -> u8 {
    let server = Server::new(agent_dir.to_path_buf());
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let mut handles: Vec<std::thread::JoinHandle<()>> = Vec::new();
    let mut reader = std::io::BufReader::new(std::io::stdin().lock());
    let mut buf: Vec<u8> = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => return 1,
        }
        // 개행으로 끝나지 않은 끝 조각은 줄이 아니다(원본은 개행이 와야 한 줄로 센다).
        if buf.last() != Some(&b'\n') {
            break;
        }
        let text = String::from_utf8_lossy(&buf);
        let line = session::js_trim(&text);
        if line.is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_str(line) {
            Ok(request) => request,
            Err(_) => {
                write_line(&out, &json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "parse_error"}}));
                continue;
            }
        };
        let Some(request) = request.as_object() else {
            if request.is_null() {
                // 원본은 `null.id`에서 처리되지 않은 거절로 프로세스가 죽는다(종료 코드 1).
                eprintln!("[Unhandled Rejection] TypeError: null is not an object (evaluating 'request.id')");
                return 1;
            }
            // 객체가 아닌 값은 `id`가 없어 응답하지 않는다.
            continue;
        };
        let respond = request.contains_key("id");
        match server.rpc(request) {
            Step::Reply(response) => {
                if respond {
                    write_line(&out, &response);
                }
            }
            Step::Deferred(work) => {
                let out = Arc::clone(&out);
                handles.push(std::thread::spawn(move || {
                    let response = work();
                    if respond {
                        write_line(&out, &response);
                    }
                }));
            }
        }
    }
    for handle in handles {
        let _ = handle.join();
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> Server {
        Server::new(PathBuf::from("/nonexistent-mcp-serve-test"))
    }

    fn payload(name: &str, args: Value) -> Value {
        match server().call_tool(name, args.as_object().unwrap()) {
            Call::Ready(value) => value,
            Call::Pending(_) => panic!("검증 단계에서 끝나야 한다"),
        }
    }

    fn code_of(value: &Value) -> (&str, &str) {
        (value["error"]["code"].as_str().unwrap_or(""), value["error"]["message"].as_str().unwrap_or(""))
    }

    #[test]
    fn schemas_keep_the_original_key_order() {
        let text = js_json(&tools(), None);
        assert!(text.starts_with(r#"[{"name":"gjc_session_control","description":"Run a typed SDK control operation for one session.","inputSchema":{"type":"object","additionalProperties":false,"required":["sessionId","operation"],"properties":{"sessionId":{"type":"string"},"operation":{"type":"string"},"input":{"type":"object"},"confirm":{"type":"boolean","description":"Required for destructive controls."},"idempotencyKey":{"type":"string","description":"Bounded idempotency key; required for turn.abort mode:terminal."}}}}"#));
        assert!(text.ends_with(r#"{"name":"gjc_session_list","description":"List locally discoverable SDK session IDs.","inputSchema":{"type":"object","additionalProperties":false,"properties":{}}}]"#));
    }

    #[test]
    fn control_validation_follows_the_original_order_and_messages() {
        let bad = |args: Value| payload("gjc_session_control", args);
        assert_eq!(code_of(&bad(json!({"sessionId": "s"}))), ("invalid_input", "sessionId and operation are required"));
        assert_eq!(code_of(&bad(json!({"sessionId": "s", "operation": "zzz"}))), ("unknown_operation", "Unknown control operation: zzz"));
        assert_eq!(code_of(&bad(json!({"sessionId": "s", "operation": "bash.execute"}))), ("adapter_operation_prohibited", "bash.execute is not available through mcp."));
        assert_eq!(code_of(&bad(json!({"sessionId": "s", "operation": "turn.image.begin"}))), ("adapter_operation_prohibited", "turn.image.begin is not available through mcp."));
        assert_eq!(code_of(&bad(json!({"sessionId": "s", "operation": "turn.prompt", "input": {"text": "  "}}))), ("invalid_input", "Prompt must not be empty."));
        assert_eq!(code_of(&bad(json!({"sessionId": "s", "operation": "turn.prompt", "input": {"text": "x", "stagedImages": [{"id": "a"}], "images": []}}))), ("invalid_input", "Direct and staged images cannot be mixed."));
        assert_eq!(code_of(&bad(json!({"sessionId": "s", "operation": "runtime.reload", "input": {"components": ["x"]}}))).0, "invalid_reload_component");
        assert_eq!(code_of(&bad(json!({"sessionId": "s", "operation": "service_tier.set", "input": {"tier": "ultrafast"}}))), ("invalid_input", "service_tier.set tier is invalid."));
        assert_eq!(code_of(&bad(json!({"sessionId": "s", "operation": "config.patch", "input": {"a": {"apiKey": 1}}}))).0, "secret_field_forbidden");
        assert_eq!(code_of(&bad(json!({"sessionId": "s", "operation": "config.patch", "input": {"a.serviceTier": "ultrafast"}}))).0, "ultrafast_tier_forbidden");
        assert_eq!(code_of(&bad(json!({"sessionId": "s", "operation": "turn.abort", "idempotencyKey": 5}))), ("invalid_input", "idempotencyKey must be a non-empty string"));
    }

    #[test]
    fn query_and_global_validation() {
        assert_eq!(code_of(&payload("gjc_session_query", json!({"sessionId": "s", "query": "transcript.list", "cursor": 5}))), ("invalid_input", "cursor must be a string"));
        assert_eq!(code_of(&payload("gjc_session_query", json!({"sessionId": "s", "query": "permission.requests.list"}))).0, "adapter_operation_prohibited");
        assert_eq!(code_of(&payload("gjc_session_global", json!({"operation": "session.get_endpoint"}))), ("endpoint_credential_forbidden", "session.get_endpoint is not available through MCP"));
        assert_eq!(code_of(&payload("gjc_session_global", json!({"operation": "session.lookup"}))), ("adapter_operation_prohibited", "session.lookup is not available through mcp."));
        assert_eq!(code_of(&payload("gjc_session_global", json!({"operation": "bogus"}))), ("unknown_operation", "Unknown global operation: bogus"));
        assert_eq!(code_of(&payload("gjc_session_global", json!({"operation": "session.create"}))), ("invalid_input", "idempotencyKey is required for lifecycle operations"));
        assert_eq!(code_of(&payload("nope", json!({}))), ("unknown_tool", "Unknown SDK MCP tool: nope"));
    }

    #[test]
    fn session_tools_report_not_found_without_a_broker() {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::new(dir.path().to_path_buf());
        let value = server.with_session("abc", SessionRequest::Query { query: "session.metadata".into(), input: json!({}), cursor: None });
        assert_eq!(code_of(&value), ("not_found", "SDK session not found: abc"));
    }

    #[test]
    fn rpc_envelopes_match_the_original() {
        let s = server();
        let reply = |request: Value| match s.rpc(request.as_object().unwrap()) {
            Step::Reply(v) => v,
            Step::Deferred(_) => panic!("deferred"),
        };
        assert_eq!(reply(json!({"id": 3, "method": "initialize"}))["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(reply(json!({"id": 3, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}}))["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(reply(json!({"id": 3, "method": "initialize", "params": {"protocolVersion": "1999"}}))["result"]["serverInfo"], json!({"name": "gjc-sdk-mcp", "version": "0.20.0"}));
        assert_eq!(reply(json!({"id": 4}))["error"], json!({"code": -32601, "message": "unknown_method:undefined"}));
        assert_eq!(reply(json!({"id": 4, "method": 5}))["error"]["message"], "unknown_method:5");
        assert_eq!(reply(json!({"id": 4, "method": "ping"}))["error"]["message"], "unknown_method:ping");
        let call = reply(json!({"id": 7, "method": "tools/call"}));
        assert_eq!(call["result"]["isError"], true);
        assert_eq!(call["result"]["content"][0]["text"], r#"{"ok":false,"error":{"code":"unknown_tool","message":"Unknown SDK MCP tool: "}}"#);
    }

    #[test]
    fn mcp_prohibits_session_revise_and_secure_local_ops_and_enforces_lifecycle_checks() {
        // session.revise prohibited on both control and global for MCP
        assert_eq!(
            code_of(&payload("gjc_session_global", json!({"operation": "session.revise"}))),
            ("adapter_operation_prohibited", "session.revise is not available through mcp.")
        );
        assert_eq!(
            code_of(&payload("gjc_session_control", json!({"sessionId": "s", "operation": "session.revise"}))),
            ("adapter_operation_prohibited", "session.revise is not available through mcp.")
        );
        assert!(!is_lifecycle_operation("session.revise"));
        assert!(!is_lifecycle_operation("session.spawn"));
        assert!(is_lifecycle_operation("session.close"));

        // Secure-local operations prohibited on MCP
        for op in ["auth.login", "auth.start", "auth.apiKey.store", "provider.preset.add", "provider.endpoint.set"] {
            assert_eq!(
                code_of(&payload("gjc_session_control", json!({"sessionId": "s", "operation": op}))).0,
                "adapter_operation_prohibited",
                "{op}"
            );
        }
        for q in ["auth.providers.status", "auth.accounts.list", "provider.presets.list", "provider.endpoint.get"] {
            assert_eq!(
                code_of(&payload("gjc_session_query", json!({"sessionId": "s", "query": q}))).0,
                "adapter_operation_prohibited",
                "{q}"
            );
        }

        // Generic-safe queries added in dev pass mcp_operation_error
        for q in ["model.roles.get", "composer.catalog", "btw.read"] {
            assert!(mcp_operation_error(Kind::Query, q).is_none(), "{q}");
        }

        // Lifecycle input validation: ifIdle & sourceEntryId
        let s = server();
        let bad_if_idle = s.lifecycle("session.close", json!({"sessionId": "s", "ifIdle": "yes"}).as_object().unwrap(), "k1");
        assert_eq!(code_of(&bad_if_idle).0, "invalid_input");
        let bad_source_entry = s.lifecycle("session.create", json!({"cwd": "/tmp", "sourceEntryId": "e1"}).as_object().unwrap(), "k2");
        assert_eq!(code_of(&bad_source_entry).0, "invalid_input");
    }

    #[test]
    fn lock_refusal_payloads_are_path_free_and_match_upstream_messages() {
        use gjc_broker::lock_refusal::BrokerLockRefusalCode;
        let live = lock_refusal_error_payload(BrokerLockRefusalInfo {
            refusal_code: Some(BrokerLockRefusalCode::LiveOwner),
            cleanup_unverified: false,
        });
        assert_eq!(
            code_of(&live),
            ("broker_unavailable", "SDK broker startup refused existing lock, held by a live owner.")
        );
        let foreign_cleanup = lock_refusal_error_payload(BrokerLockRefusalInfo {
            refusal_code: Some(BrokerLockRefusalCode::ForeignHost),
            cleanup_unverified: true,
        });
        assert_eq!(
            code_of(&foreign_cleanup),
            (
                "broker_unavailable",
                "SDK broker startup refused existing lock, held by an owner whose liveness cannot be verified. Spawned broker cleanup was not verified."
            )
        );
        let unknown = lock_refusal_error_payload(BrokerLockRefusalInfo {
            refusal_code: None,
            cleanup_unverified: false,
        });
        assert_eq!(
            code_of(&unknown),
            (
                "broker_unavailable",
                "SDK broker startup refused existing lock (held by an owner whose liveness cannot be verified)."
            )
        );
    }
}

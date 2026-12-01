//! 등록 세션 호스트로의 요청. 원본 `server.ts` `resolveSessionAttachment`(5059)·`requestSessionFrame`(5105)·`controlSession`(5124)·`querySession`(5146)·
//! `readCompleteQ12Snapshot`(5170)·`queryContextStatus`(5280).
//!
//! 원본은 영속 `SessionRouter`로 부착을 유지하지만 이 구현은 호출마다 브로커에서 endpoint를 받아 호스트에 붙는다(알려진 차이).
//! 부착 직전에 원본과 같이 정확한 권한(작업 공간·세대·인카네이션)을 다시 증명한다.

use std::time::Duration;

use gjc_sdk::broker::{BrokerClient, EndpointAuthority};
use gjc_sdk::{Client, SdkError};
use serde_json::{Value, json};

use crate::broker_call::{canonical_workspace, exact_authority};
use crate::errors::{BrokerStage, Failure, to_broker_error};
use crate::projection::{Ctx, optional_string};

const CONNECT_TIMEOUT: Duration = Duration::from_millis(3_000);
const QUERY_TIMEOUT: Duration = Duration::from_millis(10_000);
/// 원본 `DEFAULT_RUNTIME_PROMPT_ACK_TIMEOUT_MS`·`MAX_RUNTIME_PROMPT_ACK_TIMEOUT_MS`.
const DEFAULT_PROMPT_ACK_MS: u64 = 10_000;
const MAX_PROMPT_ACK_MS: u64 = 5 * 60 * 1000;

/// 원본 `boundedRuntimePromptAckTimeoutMs(env.GJC_COORDINATOR_MCP_PROMPT_ACK_TIMEOUT_MS)`.
pub fn prompt_ack_timeout_ms() -> u64 {
    let parsed = std::env::var("GJC_COORDINATOR_MCP_PROMPT_ACK_TIMEOUT_MS").ok().and_then(|v| crate::util::parse_positive_int(Some(&v)));
    parsed.unwrap_or(DEFAULT_PROMPT_ACK_MS).min(MAX_PROMPT_ACK_MS)
}

fn client_for(ctx: &Ctx, session: &Value) -> Result<(Client, String), Failure> {
    let session_id = optional_string(session.get("session_id")).or_else(|| optional_string(session.get("sessionId")));
    let generation = session.get("endpoint_generation").and_then(Value::as_i64).filter(|g| *g > 0);
    let (Some(session_id), Some(generation)) = (session_id, generation) else { return Err(Failure::coded("not_found", "Coordinator session has no usable endpoint generation.")) };
    let workspace = optional_string(session.get("broker_workspace"));
    let incarnation = optional_string(session.get("endpoint_incarnation"));
    let (Some(workspace), Some(incarnation)) = (workspace, incarnation) else { return Err(Failure::coded("endpoint_stale", "Coordinator session has no exact endpoint authority.")) };
    let persisted = canonical_workspace(&workspace).map_err(|_| Failure::coded("endpoint_stale", "Coordinator session workspace authority is unavailable."))?;
    let authority = match exact_authority(ctx.access, &session_id, &persisted) {
        Ok(authority) => authority,
        Err(Failure::Coded { code, .. }) if code == "not_found" || code == "endpoint_stale" => return Err(Failure::coded("endpoint_stale", "Coordinator session endpoint authority is unavailable or stale.")),
        Err(other) => return Err(other),
    };
    if authority.workspace != persisted || authority.endpoint_generation != generation || authority.endpoint_incarnation != incarnation {
        return Err(Failure::coded("endpoint_stale", "Coordinator session endpoint authority changed."));
    }
    let discovery = ctx.access.discovery()?;
    let mut broker = BrokerClient::connect(&discovery, CONNECT_TIMEOUT).map_err(|e| to_broker_error(BrokerStage::Connect, &e))?;
    let endpoint = broker.get_endpoint(&session_id, &EndpointAuthority { generation: Some(generation as u64), incarnation: Some(incarnation) }, QUERY_TIMEOUT).map_err(|e| to_broker_error(BrokerStage::Request, &e));
    broker.close();
    let client = Client::connect(&endpoint?, &[], QUERY_TIMEOUT).map_err(|_| Failure::coded("endpoint_stale", "Coordinator session attachment is unavailable or stale."))?;
    Ok((client, session_id))
}

/// 전송 뒤의 불확실한 결과는 원본 라우터처럼 `ambiguous`다.
fn frame_error(error: SdkError) -> Failure {
    match error {
        SdkError::Timeout | SdkError::Closed | SdkError::Uncertain(_) => Failure::coded("ambiguous", "Coordinator session request may have been accepted before attachment changed."),
        other => to_broker_error(BrokerStage::Request, &other),
    }
}

/// 원본 `sdkResponse`: `ok`가 아니면 응답의 오류 코드로 던진다.
fn require_ok(frame: Value, operation: &str) -> Result<Value, Failure> {
    if frame.get("ok") == Some(&json!(true)) {
        return Ok(frame);
    }
    let code = frame.pointer("/error/code").and_then(Value::as_str).unwrap_or("unavailable").to_string();
    let message = frame.pointer("/error/message").and_then(Value::as_str).map(String::from).unwrap_or_else(|| format!("SDK {operation} request failed."));
    Err(Failure::coded(code, message))
}

/// 원본 `controlSession`: 프롬프트 계열 명령은 전달 확인 기한을 따른다.
pub fn control_session(ctx: &Ctx, session: &Value, operation: &str, input: Value, idempotency_key: &str) -> Result<Value, Failure> {
    let (mut client, _) = client_for(ctx, session)?;
    let prompt_operation = matches!(operation, "turn.prompt" | "turn.follow_up" | "turn.abort_and_prompt");
    let timeout = if prompt_operation { Duration::from_millis(prompt_ack_timeout_ms()) } else { QUERY_TIMEOUT };
    let frame = client.control_frame(operation, input, Some(idempotency_key), false, timeout);
    client.close();
    let frame = frame.map_err(frame_error)?;
    if frame.get("ok") == Some(&json!(false)) {
        return require_ok(frame, operation);
    }
    Ok(frame)
}

/// 원본 `querySession`의 프레임(응답 전체)을 `ok`일 때만 돌려준다.
pub fn query_session(ctx: &Ctx, session: &Value, query: &str, input: Value, timeout: Option<Duration>) -> Result<Value, Failure> {
    let (mut client, _) = client_for(ctx, session)?;
    let frame = client.query_frame(query, input, None, timeout.unwrap_or(QUERY_TIMEOUT));
    client.close();
    require_ok(frame.map_err(frame_error)?, query)
}

/// 원본 `queryContextStatus`.
pub fn query_context_status(ctx: &Ctx, session: &Value) -> Result<Value, Failure> {
    let frame = query_session(ctx, session, "context.get", json!({}), None)?;
    let items = frame.pointer("/page/items").and_then(Value::as_array).filter(|i| i.len() == 1);
    let Some(items) = items else { return Err(Failure::coded("unavailable", "SDK context.get query returned an invalid page.")) };
    let mut out = serde_json::Map::new();
    out.insert("authority".into(), json!("sdk"));
    out.insert("live".into(), json!(true));
    if let Some(streaming) = items[0].get("isStreaming").and_then(Value::as_bool) {
        out.insert("is_streaming".into(), json!(streaming));
    }
    Ok(Value::Object(out))
}

/// `readCompleteQ12Snapshot`의 결과.
pub struct Q12Snapshot {
    pub items: Vec<Value>,
    pub revision: Option<String>,
    pub complete: bool,
    pub reason: Option<&'static str>,
}

/// 원본 `readCompleteQ12Snapshot`(쪽 넘김·크기 상한 포함).
pub fn read_complete_q12(ctx: &Ctx, session: &Value) -> Q12Snapshot {
    let fail = |revision: Option<String>, reason: &'static str| Q12Snapshot { items: vec![], revision, complete: false, reason: Some(reason) };
    let started = std::time::Instant::now();
    let budget = Duration::from_millis(8_000);
    let Ok((mut client, _)) = client_for(ctx, session) else { return fail(None, "query_unavailable") };
    let mut items: Vec<Value> = Vec::new();
    let mut cursors: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    let mut revision: Option<String> = None;
    let mut bytes = 0usize;
    let result = (|| {
        for _ in 0..16 {
            let left = budget.saturating_sub(started.elapsed());
            if left.is_zero() {
                break;
            }
            let Ok(frame) = client.query_frame("Q12", json!({}), cursor.as_deref(), left.max(Duration::from_millis(1))) else { return fail(revision.clone(), "query_unavailable") };
            if frame.get("ok") != Some(&json!(true)) {
                return fail(revision.clone(), "query_unavailable");
            }
            let page = &frame["page"];
            let page_items = page.get("items").and_then(Value::as_array);
            let page_revision = page.get("revision").and_then(Value::as_str).filter(|r| !r.is_empty()).map(String::from);
            let complete = page.get("complete").and_then(Value::as_bool);
            let preview = page.get("preview");
            let next = page.get("continuationCursor");
            let next_present = next.is_some_and(|n| !n.is_null());
            let (Some(page_items), Some(complete), Some(page_revision)) = (page_items, complete, page_revision.clone()) else { return fail(page_revision, "pagination_malformed") };
            if (complete && (preview == Some(&json!(true)) || next_present)) || (!complete && (preview != Some(&json!(true)) || !next.is_some_and(|n| n.as_str().is_some_and(|s| !s.is_empty())))) {
                return fail(Some(page_revision), "pagination_malformed");
            }
            if revision.as_ref().is_some_and(|r| *r != page_revision) {
                return fail(Some(page_revision), "pagination_malformed");
            }
            revision = Some(page_revision);
            bytes += crate::public::stringify_len(&Value::Array(page_items.clone()));
            if items.len() + page_items.len() > 64 || bytes > 256 * 1024 {
                return fail(revision.clone(), "pagination_malformed");
            }
            items.extend(page_items.iter().cloned());
            if complete {
                let valid = items.iter().all(|item| crate::public::stringify_len(item) <= 16 * 1024);
                return if valid { Q12Snapshot { items: items.clone(), revision: revision.clone(), complete: true, reason: None } } else { fail(revision.clone(), "pagination_malformed") };
            }
            let next = next.and_then(Value::as_str).unwrap_or("").to_string();
            if cursors.contains(&next) {
                return fail(revision.clone(), "pagination_malformed");
            }
            cursors.push(next.clone());
            cursor = Some(next);
        }
        fail(revision.clone(), "pagination_malformed")
    })();
    client.close();
    result
}

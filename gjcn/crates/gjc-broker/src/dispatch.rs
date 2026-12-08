//! 요청 분배. 원본 `Broker.handleRequest`(5472-5513)와 `#handleRequest`(5539-)의 이번 조각 몫: `broker.status`·`broker.diagnostics`, 조회·제어 연산(`session.list`·`session.get_endpoint`·`session.control`·`model.resolve`).
//! 수명 주기 연산(`session.create` 등)과 `session.lookup`·`broker.lookup_lifecycle`은 `ops_lifecycle`이 맡는다.
//! `broker.shutdown`은 전송 계층이 응답과 정지 예약을 맡는다(원본 `transport.ts`). `session.spawn`은 `ops_spawn`이 맡는다. `task.dag`는 아직 없어서
//! 원본이 모르는 연산에 주는 것과 같은 `unknown_operation`으로 거절한다(없는 기능을 있는 척하지 않는다).

use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::{Broker, Fence, error_reply, ok_reply, ops_control, ops_endpoint, ops_lifecycle, ops_list};

/// 한 요청을 처리해 `ok`/`result` 또는 `ok`/`error` 필드를 돌려준다.
pub async fn handle_request(broker: &Arc<Broker>, operation: &str, input: &Map<String, Value>, idempotency_key: Option<&str>) -> Map<String, Value> {
    // 게시가 건강한 동안 매 요청 앞에서 잠금 소유를 다시 확인한다. 어긋나면 소유 상실 의심(fence)이다.
    if broker.publication_healthy() {
        let me = Arc::clone(broker);
        let held = tokio::task::spawn_blocking(move || me.has_canonical_lock_ownership_blocking()).await.unwrap_or(false);
        if !held {
            broker.fence(Fence::SuspectUnpublished);
            return error_reply("unavailable", "broker lock ownership is not held");
        }
    }
    if operation == "broker.status" {
        return ok_reply(status_result(broker));
    }
    // 원본 5490-5504: 재시작 연산은 정지·게시 건강 게이트 앞에서 처리하고, 준비된 재시작은 그 뒤 일반 연산을 막는다.
    match operation {
        "broker.prepare_restart" => return broker.prepare_restart(input).await,
        "broker.commit_restart" => return broker.commit_restart(input).await,
        "broker.cancel_restart" => return broker.cancel_restart(input.get("requestId").and_then(Value::as_str).unwrap_or("")).await,
        _ => {}
    }
    if !broker.publication_serves() {
        return error_reply("unavailable", "broker publication is unavailable");
    }
    if broker.restart_prepared() {
        return error_reply("broker_restarting", "broker restart is prepared");
    }
    let _admitted = broker.admit();
    if broker.is_stopping() {
        return error_reply("broker_restarting", "broker is stopping");
    }
    if operation != "session.revise" && input.contains_key("body") {
        return error_reply("invalid_input", "body is supported only by session.revise, not lifecycle history operations.");
    }
    match operation {
        "broker.diagnostics" => diagnostics(broker),
        "session.control" => ops_control::control(broker, input, idempotency_key).await,
        "session.revise" => ops_control::revise(broker, input, idempotency_key).await,
        "session.list" | "session.get_endpoint" | "model.resolve" => {
            let input = match ops_list::normalize_input(operation, input) {
                Ok(input) => input,
                Err(reply) => return reply,
            };
            match operation {
                "session.list" => ops_list::list(broker, &input).await,
                "session.get_endpoint" => ops_endpoint::get_endpoint(broker, &input).await,
                _ => ops_control::model_resolve(broker, &input).await,
            }
        }
        "session.spawn" => crate::ops_spawn::handle(broker, input, idempotency_key).await,
        "session.lookup" | "broker.lookup_lifecycle" => ops_lifecycle::handle(broker, operation, input, idempotency_key).await,
        op if ops_lifecycle::LIFECYCLE_OPERATIONS.contains(&op) => {
            if operation == "session.close" && input.get("ifIdle").is_some_and(|v| !v.is_boolean()) {
                return error_reply("invalid_input", "ifIdle must be a boolean");
            }
            // spawn으로 만든 자식의 닫기는 claim/authority를 거친다(원본 5550). 일반 경로는 정확한 증명 없이 PID에 신호를 줄 수 있다.
            // `ifIdle: true`면 먼저 일반 경로에서 유휴 종료를 시도한 뒤(호스트가 busy면 재시도 가능 거절) spawn 권한을 닫는다(#7540).
            if operation == "session.close" && input.get("ifIdle") != Some(&Value::Bool(true)) {
                let me = Arc::clone(broker);
                let raw = input.clone();
                if let Ok(Some(reply)) = tokio::task::spawn_blocking(move || crate::ops_spawn::maybe_close_child(&me, &raw, None)).await {
                    return reply;
                }
            }
            let input = match ops_list::normalize_input(operation, input) {
                Ok(input) => input,
                Err(reply) => return reply,
            };
            ops_lifecycle::handle(broker, operation, &input, idempotency_key).await
        }
        _ => error_reply("unknown_operation", "unknown broker operation"),
    }
}

/// `broker.status`: 토큰을 가린 discovery 위에 `capabilities`를 얹는다. 임시 세션은 아직 만들 수 없으므로 거짓이다.
fn status_result(broker: &Broker) -> Value {
    let mut status = broker.status().and_then(|v| v.as_object().cloned()).unwrap_or_default();
    status.insert("capabilities".into(), json!({"ephemeralSessions": crate::lifecycle::supports_ephemeral()}));
    Value::Object(status)
}

/// `broker.diagnostics`(원본 `#publishedDiagnostics`): 시작 때 한 번 정해진 값만 답한다. 토큰·소켓 좌표·argv·환경은 싣지 않는다.
fn diagnostics(broker: &Broker) -> Map<String, Value> {
    if !broker.publication_healthy() {
        return error_reply("unavailable", "broker publication authority is not owned");
    }
    let (package_version, build_id) = broker.build_snapshot();
    ok_reply(json!({
        "diagnosticProtocol": 1,
        "generation": broker.diagnostic_generation(),
        "build": {"packageVersion": package_version, "buildId": build_id},
        "identity": {"ownerId": broker.owner_id(), "pid": std::process::id(), "agentRoot": broker.settings.agent_dir.to_string_lossy()},
    }))
}

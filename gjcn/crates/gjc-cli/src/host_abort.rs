//! 세션 호스트의 `turn.abort`(`host.rs`의 자식 모듈): 일반 중단과 terminal 중단(`mode:"terminal"`).
//!
//! 원본 근거: 검사 차례는 `sdk/host/control/dispatch.ts` 556–600(운영자 표지 → terminal 입력 모양 → confirm → 멱등 키)과
//! `invokeAbort` 236–253이다. 결과 모양은 원본 0.20.0 컴파일 바이너리를 격리 호스트에 직접 보내 실측했다(소스에는 없는 모양이 있다):
//! - 쉴 때 terminal: `{ok,selection,turn:"no_active_turn",terminal:"terminal_no_effect"}`. 같은 키·같은 입력의 재요청은 저장된 답을 되돌리고,
//!   같은 키에 다른 입력(일반 `turn.abort` 포함)은 `idempotency_conflict`다. `confirm`은 입력 지문에 들지 않는다.
//! - 도는 실행 terminal: 실행을 끊고 `agent_end`에 `terminal`을 싣는다. scope `turn`은 `ownedWork:"left_running"`, scope `owned`는
//!   이벤트에는 `uncertain`, 응답에는 `stopped`이다(실측; 이 구현은 실행에 딸린 일을 따로 쥐지 않는다).
//! - 브로커 호스트(`--host-form broker`)의 일반 중단: 끊은 실행은 `{aborted:true,disposition:"cancelled"}`, 끊을 실행이 없으면
//!   `{aborted:true,disposition:"idle"}`(TUI 호스트는 `{aborted:false,turn:"no_active_turn"}`).

use super::*;

/// 운영자 terminal abort를 싣는 비공개 필드(원본 `BROKER_RUNTIME_ABORT_CAPABILITY_FIELD`).
const CAPABILITY_FIELD: &str = "__gjcBrokerAbortCapability";
const TERMINAL_FIELDS: [&str; 3] = ["mode", "scope", "operator"];
/// 운영자 terminal abort 시 세션에 남기는 공지 상수 및 중복 방지 창 크기(원본 `#7853`).
#[allow(dead_code)]
pub(super) const OPERATOR_TERMINAL_ABORT_NOTICE: &str = "[Turn stopped by an operator terminal abort.]";
pub(super) const ABORT_ATTRIBUTION_WINDOW_LIMIT: usize = 4096 + 256;

/// 멈춘 실행이 끝났을 때 응답을 어떤 모양으로 낼지.
pub(super) enum AbortReply {
    Plain,
    Terminal { scope: &'static str, key: String, operator: bool },
}

/// terminal 결과의 공통 칸(응답과 `agent_end.terminal`이 나눠 쓴다).
fn terminal_fields(scope: &str, owned_work: &str) -> Map<String, Value> {
    let owned = scope == "owned";
    object(json!({
        "turn": "stopped",
        "ownedWork": owned_work,
        "automaticDelivery": if owned { "none" } else { "enabled" },
        "resumeOnOwnedCompletion": !owned,
    }))
}

/// `agent_end.terminal`(원본 실측: scope가 앞에 붙는다).
pub(super) fn end_terminal(scope: &str) -> Value {
    let mut terminal = object(json!({"scope": scope}));
    terminal.extend(terminal_fields(scope, if scope == "owned" { "uncertain" } else { "left_running" }));
    Value::Object(terminal)
}

/// terminal 중단이 끊은 실행이 끝났을 때의 응답 결과.
fn stopped_result(scope: &str) -> Value {
    let mut result = object(json!({"ok": true, "selection": scope}));
    result.extend(terminal_fields(scope, if scope == "owned" { "stopped" } else { "left_running" }));
    Value::Object(result)
}

impl State {
    /// 끊긴 실행의 중단 응답을 낸다(`publish_end`가 부른다).
    pub(super) fn answer_abort(&mut self, conn: &str, id: &str, reply: &AbortReply) {
        match reply {
            AbortReply::Plain => {
                let mut result = object(json!({"aborted": true}));
                if self.meta.broker {
                    result.insert("disposition".into(), json!("cancelled"));
                }
                self.send(conn, &control_ok(id, Value::Object(result)));
            }
            AbortReply::Terminal { scope, key, operator } => {
                let result = stopped_result(scope);
                if let Some(slot) = self.meta.abort_keys.get_mut(key) {
                    slot.1 = Some(result.clone());
                }
                if *operator && self.meta.abort_attributions.insert(key.clone()) {
                    self.meta.abort_attribution_order.push_back(key.clone());
                    while self.meta.abort_attribution_order.len() > ABORT_ATTRIBUTION_WINDOW_LIMIT {
                        if let Some(oldest) = self.meta.abort_attribution_order.pop_front() {
                            self.meta.abort_attributions.remove(&oldest);
                        } else {
                            break;
                        }
                    }
                }
                self.send(conn, &control_ok(id, result));
            }
        }
    }

    /// `turn.abort` 한 건.
    pub(super) fn turn_abort(&mut self, conn: &str, id: &str, frame: &Map<String, Value>) {
        let Some(input) = frame.get("input").and_then(Value::as_object) else {
            return self.send(conn, &control_err(id, "invalid_input", "Control input must be an object."));
        };
        // 운영자 표지: 이 호스트가 내놓은 표지와 같을 때만 운영자 terminal abort를 받는다.
        let presented = input.get(CAPABILITY_FIELD).and_then(Value::as_str).filter(|v| !v.is_empty());
        let authorized = matches!((self.meta.abort_capability.as_deref(), presented), (Some(expected), Some(presented)) if expected == presented);
        if (input.contains_key(CAPABILITY_FIELD) && !authorized) || (input.get("operator") == Some(&json!(true)) && !authorized) {
            return self.send(conn, &control_err(id, "operation_prohibited", "Operator terminal aborts are available only through the Broker control route."));
        }
        let mode = input.get("mode");
        if mode.is_none_or(|m| m == "turn") {
            self.plain_abort(conn, id, frame);
        } else if mode == Some(&json!("terminal")) {
            self.terminal_abort(conn, id, frame, input);
        } else {
            self.send(conn, &control_err(id, "invalid_input", "turn.abort mode must be \"turn\" or \"terminal\"."));
        }
    }

    fn plain_abort(&mut self, conn: &str, id: &str, frame: &Map<String, Value>) {
        // 같은 키가 terminal 장부에 있으면 다른 입력이다.
        if let Some(key) = frame.get("idempotencyKey").and_then(Value::as_str)
            && self.meta.abort_keys.contains_key(key)
        {
            return self.send(conn, &control_err(id, "idempotency_conflict", "Idempotency key was reused with different input."));
        }
        // 도는 실행의 주인이 아닌 연결은 끊지 못한다(원본 `abort`, `session-runtime.ts` 4905–4910). 호스트가 이어 붙인 실행은 누구의 것도 아니다.
        if !self.owns_active(conn) {
            let result = if self.meta.broker { json!({"aborted": true, "disposition": "idle"}) } else { json!({"aborted": false, "turn": "no_active_turn"}) };
            return self.send(conn, &control_ok(id, result));
        }
        if let Some(active) = &mut self.active {
            active.client_cancel = true;
            if !active.started {
                active.preflight_cancelled = true;
            }
            active.abort_waiters.push((conn.to_string(), id.to_string(), AbortReply::Plain));
            active.cancel.cancel();
        }
    }

    fn terminal_abort(&mut self, conn: &str, id: &str, frame: &Map<String, Value>, input: &Map<String, Value>) {
        // 입력 모양(`terminalAbortIdentity`): 알 수 없는 칸·잘못된 scope·operator는 모두 같은 거절이다.
        let malformed = input.keys().any(|k| k != CAPABILITY_FIELD && !TERMINAL_FIELDS.contains(&k.as_str()))
            || !input.get("scope").is_none_or(|s| s == "turn" || s == "owned")
            || !input.get("operator").is_none_or(|o| o == &json!(true));
        if malformed {
            return self.send(conn, &control_err(id, "invalid_input", "Terminal turn.abort input is malformed."));
        }
        let scope: &'static str = if input.get("scope") == Some(&json!("owned")) { "owned" } else { "turn" };
        let operator = input.get("operator") == Some(&json!(true));
        if operator && frame.get("confirm") != Some(&json!(true)) {
            return self.send(conn, &control_err(id, "invalid_input", "operator terminal abort requires confirm:true."));
        }
        let key = match frame.get("idempotencyKey").and_then(Value::as_str) {
            Some(key) if !key.is_empty() => key.to_string(),
            _ => return self.send(conn, &control_err(id, "invalid_input", "terminal abort requires a nonempty idempotency key.")),
        };
        if key.len() > 128 {
            return self.send(conn, &control_err(id, "invalid_input", "terminal abort idempotency key must be at most 128 UTF-8 bytes."));
        }
        let fingerprint = format!("terminal:{scope}:{operator}");
        match self.meta.abort_keys.get(&key).cloned() {
            Some((previous, _)) if previous != fingerprint => {
                return self.send(conn, &control_err(id, "idempotency_conflict", "Idempotency key was reused with different input."));
            }
            Some((_, Some(result))) => return self.send(conn, &control_ok(id, result)),
            // 같은 요청이 아직 도는 중이다: 그 끝을 같이 기다린다.
            Some((_, None)) => {
                if let Some(active) = &mut self.active {
                    active.abort_waiters.push((conn.to_string(), id.to_string(), AbortReply::Terminal { scope, key, operator }));
                }
                return;
            }
            None => {}
        }
        // terminal은 주인과 상관없이 도는 실행을 끊는다.
        let Some(active) = &mut self.active else {
            let result = json!({"ok": true, "selection": scope, "turn": "no_active_turn", "terminal": "terminal_no_effect"});
            self.meta.abort_keys.insert(key, (fingerprint, Some(result.clone())));
            return self.send(conn, &control_ok(id, result));
        };
        active.client_cancel = true;
        if !active.started {
            active.preflight_cancelled = true;
        }
        active.abort_waiters.push((conn.to_string(), id.to_string(), AbortReply::Terminal { scope, key: key.clone(), operator }));
        active.cancel.cancel();
        self.meta.abort_keys.insert(key, (fingerprint, None));
    }
}

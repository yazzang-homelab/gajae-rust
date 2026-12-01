//! 공개 명령 실패 봉투 `gjc.command-error`(원본 `cli/public-command-errors.ts`의 `classifyPublicCommandFailure`·`renderPublicCommandFailure`)와
//! SDK 세션 CLI의 실패 분류(`sdk/cli/session-cli.ts`의 `sdkPublicFailure`·`normalizeSessionFailure`).
//!
//! 옮기지 않은 것: 8192바이트를 넘는 참조의 보존 증거 저장소(`publishCommandEvidence`). 예산을 넘으면 원본이 agent 디렉터리가 없을 때 내는 것과 같이
//! `evidence.status="unavailable"`(`io_error`)로 표시하고 `complete:false`로 둔다. 데몬 전용 필드(`partialStatuses` 등)는 `sdk`에 쓰이지 않아 뺐다.

use serde_json::{Value, json};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Usage,
    InvalidJson,
    Unavailable,
    BrokerUnavailable,
    EndpointStale,
    BrokerRestarting,
    AuthorizationDenied,
    Timeout,
    WaitTimeout,
    UncertainAfterSend,
    Busy,
    OperationFailed,
}

impl Kind {
    fn code(self) -> &'static str {
        match self {
            Kind::Usage => "usage",
            Kind::InvalidJson => "invalid_json",
            Kind::Unavailable => "unavailable",
            Kind::BrokerUnavailable => "broker_unavailable",
            Kind::EndpointStale => "endpoint_stale",
            Kind::BrokerRestarting => "broker_restarting",
            Kind::AuthorizationDenied => "authorization_denied",
            Kind::Timeout => "timeout",
            Kind::WaitTimeout => "wait_timeout",
            Kind::UncertainAfterSend => "uncertain_after_send",
            Kind::Busy => "busy",
            Kind::OperationFailed => "operation_failed",
        }
    }

    fn message(self) -> &'static str {
        match self {
            Kind::Usage => "The command arguments are invalid.",
            Kind::InvalidJson => "The command JSON input is invalid.",
            Kind::Unavailable => "The requested service is unavailable.",
            Kind::BrokerUnavailable => "The SDK broker is unavailable.",
            Kind::EndpointStale => "The SDK endpoint is stale or unavailable.",
            Kind::BrokerRestarting => "The SDK broker is restarting. Do not initiate another restart.",
            Kind::AuthorizationDenied => "The operation was denied by authorization policy.",
            Kind::Timeout => "The operation timed out; its outcome requires reconciliation.",
            Kind::WaitTimeout => "Waiting timed out after the operation was accepted. Do not replay it.",
            Kind::UncertainAfterSend => "The request was sent but its outcome is uncertain. Reconcile before any replay.",
            Kind::Busy => "The session is running a turn and refused the request.",
            Kind::OperationFailed => "The operation failed. Its outcome could not be established.",
        }
    }
}

/// 효과가 일어났는지에 대한 증명 수준(원본 `PublicEffectProof`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Proof {
    PreSend,
    PreEffect,
    Accepted,
    Sent,
}

/// 고정 진단 문구(원본 `PUBLIC_COMMAND_DIAGNOSTICS` 중 이 명령이 쓰는 것).
fn diagnostic_message(code: &str) -> &'static str {
    match code {
        "sdk_resource_gone" => "The requested resource is not available from this session endpoint; this reports absent resource state, not an empty result.",
        "sdk_unknown_operation" => "The --op value is not a known SDK operation id for this command. Per-session control ids include turn.prompt, turn.steer, turn.follow_up, turn.abort and turn.abort_and_prompt.",
        "sdk_scope_requires_repository" => "The selected session-list scope requires a Git repository. Run inside a checkout, pass --repo <path>, or use --scope cwd or --scope all.",
        "sdk_operator_control_unsupported" => "The session's host does not publish operator control authority, so the broker did not send the operator abort and nothing was stopped. The host likely runs a gjc release that predates operator control; restart that session with a current gjc. Retrying the same request will not succeed.",
        "router_cleanup_failed" => "SDK session Router cleanup failed.",
        "broker_cleanup_failed" => "SDK broker client cleanup failed.",
        "lifecycle_idempotency_conflict" => "The broker reported an idempotency conflict. Reconcile existing lifecycle state before deciding whether another request is safe.",
        "lifecycle_legacy_history_ambiguous" => "The broker refused admission because legacy lifecycle history cannot prove this target is unrelated. This request was not dispatched; this refusal does not settle earlier effects. Preserve the ledger and original operation, request key, and target. For a prior session.create, use read-only session.lookup with its original key and create target; not_found is not proof of no effect. An empty transcript, stopped host, or fresh key does not resolve this fence. Do not edit the ledger, force deletion, or retry with another key; missing identity or terminal effect evidence requires operator investigation.",
        "lifecycle_input_refused" => "The broker refused the request as invalid input. Correct the request payload and reconcile existing lifecycle state before deciding whether another request is safe.",
        _ => "",
    }
}

/// 공개 명령 실패(원본 `PublicCommandFailure`).
#[derive(Clone, Debug)]
pub struct Failure {
    pub kind: Kind,
    pub proof: Option<Proof>,
    /// `(종류, 값)`. 종류는 `sessionId`·`operationRef`·`idempotencyKey`·`claimId`·`commandId`·`turnId`.
    pub references: Vec<(&'static str, String)>,
    pub diagnostics: Vec<&'static str>,
}

/// 원본 `sdkPublicFailure`: SDK가 소유한 오류 코드를 공개 분류로 옮긴다. `details`에서 허용된 참조 필드만 싣는다.
pub fn sdk_failure(code: &str, details: Option<&Value>, proof: Option<Proof>) -> Failure {
    let kind = match code {
        "usage" | "invalid_input" | "unknown_operation" | "not_a_repository" => Kind::Usage,
        "invalid_json" => Kind::InvalidJson,
        "broker_unavailable" => Kind::BrokerUnavailable,
        "session_unavailable" | "endpoint_stale" => Kind::EndpointStale,
        "broker_restarting" => Kind::BrokerRestarting,
        "unavailable" => Kind::Unavailable,
        "timeout" | "tail_timeout" => Kind::Timeout,
        "wait_timeout" => Kind::WaitTimeout,
        "uncertain_after_send" => Kind::UncertainAfterSend,
        "busy" => Kind::Busy,
        "authorization_denied" | "unauthorized" | "forbidden" | "master_context_required" | "adapter_operation_prohibited" | "endpoint_credential_forbidden" | "operator_control_unsupported" => Kind::AuthorizationDenied,
        _ => Kind::OperationFailed,
    };
    let mut references = Vec::new();
    for (field, ref_kind) in [
        ("sessionId", "sessionId"),
        ("operationRef", "operationRef"),
        ("clientRef", "operationRef"),
        ("idempotencyKey", "idempotencyKey"),
        ("claimId", "claimId"),
        ("commandId", "commandId"),
        ("turnId", "turnId"),
    ] {
        if let Some(value) = details.and_then(|d| d.get(field)).and_then(Value::as_str) {
            references.push((ref_kind, value.to_string()));
        }
    }
    let proof = match code {
        "wait_timeout" => Some(Proof::Accepted),
        "operator_control_unsupported" => Some(Proof::PreSend),
        _ => proof,
    };
    let diagnostics = match code {
        "resource_gone" => vec!["sdk_resource_gone"],
        "unknown_operation" => vec!["sdk_unknown_operation"],
        "not_a_repository" => vec!["sdk_scope_requires_repository"],
        "operator_control_unsupported" => vec!["sdk_operator_control_unsupported"],
        _ => vec![],
    };
    Failure { kind, proof, references, diagnostics }
}

/// 명령에 붙는 호출 문맥(원본 `normalizeSessionFailure`의 `args`에서 참조가 되는 것).
#[derive(Clone, Debug, Default)]
pub struct Context {
    pub session_id: Option<String>,
    pub op_ref: Option<String>,
    pub idempotency_key: Option<String>,
}

impl Context {
    fn details(&self) -> Value {
        let mut map = serde_json::Map::new();
        if let Some(v) = &self.session_id {
            map.insert("sessionId".into(), json!(v));
        }
        if let Some(v) = &self.op_ref {
            map.insert("operationRef".into(), json!(v));
        }
        if let Some(v) = &self.idempotency_key {
            map.insert("idempotencyKey".into(), json!(v));
        }
        Value::Object(map)
    }
}

/// 원본 `normalizeSessionFailure`가 `PublicCommandFailure`에 하는 일: 문맥 참조를 뒤에 덧붙인다(중복 허용).
pub fn with_context(mut failure: Failure, context: &Context) -> Failure {
    failure.references.extend(sdk_failure("operation_failed", Some(&context.details()), None).references);
    failure
}

fn step(description: &str, argv: Option<Vec<String>>, disruption: &str) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("description".into(), json!(description));
    map.insert("disruption".into(), json!(disruption));
    map.insert("requiresConfirmation".into(), json!(disruption != "none"));
    if let Some(argv) = argv {
        map.insert("executable".into(), json!("gjc"));
        map.insert("argv".into(), json!(argv));
    }
    Value::Object(map)
}

fn strings(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| s.to_string()).collect()
}

/// 원본 `executableValue`.
fn executable_value(value: &str) -> bool {
    !value.is_empty() && value.len() <= 1024 && !value.starts_with('-') && !value.chars().any(|c| c < ' ' || c == '\u{7f}')
}

/// 원본 `classifyPublicCommandFailure`(`sdk` 명령 몫). `(error 객체, 종료 코드)`.
fn classify(failure: &Failure, command: &[String]) -> (Value, u8) {
    let kind = failure.kind;
    let before_effect = matches!(failure.proof, Some(Proof::PreSend | Proof::PreEffect));
    let mut certainty = if before_effect {
        "not-applied"
    } else if matches!(failure.proof, Some(Proof::Accepted)) {
        "applied"
    } else {
        "unknown"
    };
    let mut retryability = "unknown";
    let mut category = "operation";
    let mut steps: Vec<Value> = Vec::new();
    let usage = matches!(kind, Kind::Usage | Kind::InvalidJson);
    if usage {
        category = "usage";
        certainty = "not-applied";
        retryability = "no";
        let mut argv = command.to_vec();
        argv.push("--help".into());
        steps.push(step("Read the exact command help and correct the input.", Some(argv), "none"));
    } else if kind == Kind::AuthorizationDenied {
        category = "authorization";
        retryability = "no";
        steps.push(step("Use the authorized caller and required master context. Do not print or share credentials.", None, "none"));
    } else if kind == Kind::WaitTimeout {
        category = "timeout";
        certainty = "applied";
        retryability = "no";
    } else if kind == Kind::Timeout {
        category = "timeout";
    } else if kind == Kind::UncertainAfterSend {
        category = "uncertain";
        certainty = "unknown";
    } else if kind == Kind::Busy {
        category = "unavailable";
        if certainty == "not-applied" {
            retryability = "yes";
        }
    } else if matches!(kind, Kind::Unavailable | Kind::BrokerUnavailable | Kind::EndpointStale | Kind::BrokerRestarting) {
        category = "unavailable";
    }
    if !usage {
        if kind == Kind::BrokerRestarting {
            steps.push(step("Wait for the existing restart to finish, then inspect status; do not restart again.", None, "none"));
        }
        let session = failure.references.iter().find(|(k, _)| *k == "sessionId");
        let operation = failure.references.iter().find(|(k, _)| *k == "operationRef");
        if kind == Kind::Busy && certainty == "not-applied" {
            let argv = match session {
                Some((_, value)) if executable_value(value) => strings(&["sdk", "session", "inspect", value]),
                _ => strings(&["sdk", "session", "list"]),
            };
            steps.push(step("Steer the active turn with `sdk session raw control <sessionId> --op turn.steer`, or wait until the session is idle before sending again.", Some(argv), "none"));
        } else if let Some((session, operation)) = session.zip(operation).filter(|(s, o)| executable_value(&s.1) && executable_value(&o.1)) {
            steps.push(step("Reconcile the existing operation by its complete session and operation references before any replay.", Some(strings(&["sdk", "session", "status", &session.1, &operation.1])), "none"));
        } else if kind != Kind::AuthorizationDenied {
            steps.push(step("Inspect existing session state before deciding whether another operation is safe.", Some(strings(&["sdk", "session", "list"])), "none"));
        }
        if certainty == "unknown" {
            steps.push(step("The operation outcome is unknown. Reconcile available evidence and do not blindly retry.", None, "none"));
        }
    }
    let references: Vec<Value> = failure.references.iter().map(|(k, v)| json!({"kind": k, "value": v})).collect();
    let error = json!({
        "code": kind.code(),
        "category": category,
        "message": kind.message(),
        "retryability": retryability,
        "outcomeCertainty": certainty,
        "references": references,
        "nextSteps": steps,
    });
    (error, if usage { 2 } else { 1 })
}

const BUDGET: usize = 8192;

/// 원본 `serialize`: JSON이면 한 줄, 아니면 `COMMAND/ERROR/…` 줄. 텍스트에서는 제어 문자(0x7f–0x9f·U+2028/9)를 `\uXXXX`로 쓴다.
fn serialize(envelope: &Value, json_mode: bool) -> String {
    if json_mode {
        return format!("{}\n", envelope);
    }
    let get = |k: &str| envelope.get(k).cloned().unwrap_or(Value::Null);
    let diagnostics = envelope.get("diagnostics").map(|d| format!("DIAGNOSTICS {d}\n")).unwrap_or_default();
    let text = format!(
        "COMMAND {}\nERROR {}\n{}COMPLETE {}\nEVIDENCE {}\nOMITTED_OPTIONAL {}\nCONTINUATION {}\n",
        get("command"),
        get("error"),
        diagnostics,
        get("complete"),
        get("evidence"),
        get("omittedOptional"),
        get("continuation"),
    );
    text.chars()
        .map(|c| if ('\u{7f}'..='\u{9f}').contains(&c) || c == '\u{2028}' || c == '\u{2029}' { format!("\\u{:04x}", c as u32) } else { c.to_string() })
        .collect()
}

fn fits(envelope: &Value, json_mode: bool) -> bool {
    serialize(envelope, json_mode).len() <= BUDGET
}

fn omit(envelope: &mut Value, path: &str) {
    let list = envelope["omittedOptional"].as_array_mut().expect("omittedOptional은 배열");
    if !list.iter().any(|item| item["path"] == path) {
        list.push(json!({"path": path, "reason": "output_budget"}));
    }
}

fn trim_steps(envelope: &mut Value, json_mode: bool) {
    while !fits(envelope, json_mode) && envelope["error"]["nextSteps"].as_array().is_some_and(|s| !s.is_empty()) {
        envelope["error"]["nextSteps"].as_array_mut().expect("nextSteps는 배열").pop();
        omit(envelope, "error.nextSteps");
    }
}

fn pop_reference(envelope: &mut Value) -> bool {
    envelope["error"]["references"].as_array_mut().is_some_and(|r| r.pop().is_some())
}

/// 렌더된 실패.
pub struct Rendered {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: u8,
}

/// 원본 `renderPublicCommandFailure`. `scope_agent_dir`은 `--agent-dir` 플래그 값(복구 단계 argv에 `--agent-dir=`로 붙는다).
pub fn render(failure: &Failure, command: &[String], json_mode: bool, scope_agent_dir: Option<&str>) -> Rendered {
    let (error, exit_code) = classify(failure, command);
    let mut error = error;
    let references = error["references"].as_array().cloned().unwrap_or_default();
    if let Some(dir) = scope_agent_dir
        && let Some(steps) = error["nextSteps"].as_array_mut()
    {
        for recovery in steps {
            let is_sdk = recovery["argv"].as_array().is_some_and(|a| a.first().and_then(Value::as_str) == Some("sdk") && a.last().and_then(Value::as_str) != Some("--help"));
            if !is_sdk {
                continue;
            }
            if dir.chars().count() <= 1024 && !dir.chars().any(|c| c < ' ' || ('\u{7f}'..='\u{9f}').contains(&c) || c == '\u{2028}' || c == '\u{2029}') {
                recovery["argv"].as_array_mut().expect("argv는 배열").push(json!(format!("--agent-dir={dir}")));
            } else if let Some(map) = recovery.as_object_mut() {
                map.remove("executable");
                map.remove("argv");
            }
        }
    }
    error["references"] = json!([]);
    let mut envelope = json!({
        "schema": "gjc.command-error",
        "version": 1,
        "ok": false,
        "command": command,
        "error": error,
        "omittedOptional": [],
        "complete": true,
        "evidence": {"status": "inline"},
        "continuation": null,
    });
    // 진단은 예산 안에 들어갈 때만 싣는다. 먼저 자리를 잡아 두고 마지막에 넣어 본다(원본 `reserveDiagnostics`·`includeDiagnostics`).
    let diagnostics: Vec<Value> = failure.diagnostics.iter().map(|code| json!({"code": code, "message": diagnostic_message(code)})).collect();
    if !diagnostics.is_empty() {
        omit(&mut envelope, "diagnostics");
    }
    let mut overflow = false;
    for reference in &references {
        if reference["value"].as_str().is_some_and(|v| v.len() > BUDGET) {
            overflow = true;
            continue;
        }
        envelope["error"]["references"].as_array_mut().expect("references는 배열").push(reference.clone());
        if !fits(&envelope, json_mode) {
            trim_steps(&mut envelope, json_mode);
        }
        if !fits(&envelope, json_mode) {
            pop_reference(&mut envelope);
            overflow = true;
        }
    }
    trim_steps(&mut envelope, json_mode);
    let missing_kinds = |envelope: &Value| -> Vec<Value> {
        let included = envelope["error"]["references"].as_array().cloned().unwrap_or_default();
        let mut kinds: Vec<Value> = Vec::new();
        for reference in &references {
            if !included.contains(reference) && !kinds.contains(&reference["kind"]) {
                kinds.push(reference["kind"].clone());
            }
        }
        kinds
    };
    let unavailable = |kinds: Vec<Value>| {
        json!({
            "status": "unavailable",
            "reason": "io_error",
            "requiredBytes": null,
            "missingKinds": kinds,
            "warning": "Necessary reconciliation evidence could not be retained; no lossless continuation is available. Do not blindly retry the original operation.",
        })
    };
    if overflow {
        envelope["complete"] = json!(false);
        let all_kinds: Vec<Value> = references.iter().fold(Vec::new(), |mut acc, r| {
            if !acc.contains(&r["kind"]) {
                acc.push(r["kind"].clone());
            }
            acc
        });
        envelope["evidence"] = unavailable(all_kinds);
        trim_steps(&mut envelope, json_mode);
        while !fits(&envelope, json_mode) && pop_reference(&mut envelope) {}
        let kinds = missing_kinds(&envelope);
        envelope["evidence"]["missingKinds"] = json!(kinds);
    }
    if !fits(&envelope, json_mode) {
        envelope["complete"] = json!(false);
        envelope["continuation"] = Value::Null;
        let all_kinds: Vec<Value> = references.iter().fold(Vec::new(), |mut acc, r| {
            if !acc.contains(&r["kind"]) {
                acc.push(r["kind"].clone());
            }
            acc
        });
        let mut ev = unavailable(all_kinds);
        ev["reason"] = json!("locator_too_large");
        envelope["evidence"] = ev;
        trim_steps(&mut envelope, json_mode);
        while !fits(&envelope, json_mode) && pop_reference(&mut envelope) {}
    }
    if !diagnostics.is_empty() {
        let before = envelope["omittedOptional"].clone();
        let filtered: Vec<Value> = before.as_array().cloned().unwrap_or_default().into_iter().filter(|item| item["path"] != "diagnostics").collect();
        envelope["omittedOptional"] = json!(filtered);
        envelope["diagnostics"] = json!(diagnostics);
        if !fits(&envelope, json_mode) {
            envelope.as_object_mut().expect("봉투는 객체").remove("diagnostics");
            envelope["omittedOptional"] = before;
        }
    }
    let output = serialize(&envelope, json_mode);
    if json_mode { Rendered { stdout: output, stderr: String::new(), exit_code } } else { Rendered { stdout: String::new(), stderr: output, exit_code } }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(parts: &[&str]) -> Vec<String> {
        strings(parts)
    }

    #[test]
    fn usage_failure_matches_the_original_envelope() {
        let out = render(&Failure { kind: Kind::Usage, proof: Some(Proof::PreEffect), references: vec![], diagnostics: vec![] }, &cmd(&["sdk", "session", "list"]), true, None);
        assert_eq!(out.exit_code, 2);
        assert_eq!(
            out.stdout,
            "{\"schema\":\"gjc.command-error\",\"version\":1,\"ok\":false,\"command\":[\"sdk\",\"session\",\"list\"],\"error\":{\"code\":\"usage\",\"category\":\"usage\",\"message\":\"The command arguments are invalid.\",\"retryability\":\"no\",\"outcomeCertainty\":\"not-applied\",\"references\":[],\"nextSteps\":[{\"description\":\"Read the exact command help and correct the input.\",\"disruption\":\"none\",\"requiresConfirmation\":false,\"executable\":\"gjc\",\"argv\":[\"sdk\",\"session\",\"list\",\"--help\"]}]},\"omittedOptional\":[],\"complete\":true,\"evidence\":{\"status\":\"inline\"},\"continuation\":null}\n"
        );
    }

    #[test]
    fn stale_endpoint_points_at_status_when_an_operation_ref_exists() {
        let failure = with_context(
            sdk_failure("endpoint_stale", Some(&json!({"sessionId": "s1", "operationRef": "op1"})), Some(Proof::PreSend)),
            &Context::default(),
        );
        let out = render(&failure, &cmd(&["sdk", "session", "send"]), false, Some("/tmp/a"));
        assert_eq!(out.exit_code, 1);
        assert!(out.stdout.is_empty());
        assert!(out.stderr.starts_with("COMMAND [\"sdk\",\"session\",\"send\"]\nERROR {\"code\":\"endpoint_stale\""), "{}", out.stderr);
        assert!(out.stderr.contains("\"argv\":[\"sdk\",\"session\",\"status\",\"s1\",\"op1\",\"--agent-dir=/tmp/a\"]"), "{}", out.stderr);
        // 증명이 pre-send이므로 결과 불확실 단계는 없다.
        assert!(!out.stderr.contains("outcome is unknown"));
    }

    #[test]
    fn unknown_operation_carries_a_diagnostic_after_the_continuation() {
        let out = render(&sdk_failure("unknown_operation", None, Some(Proof::PreEffect)), &cmd(&["sdk", "session", "raw", "query"]), true, None);
        assert_eq!(out.exit_code, 2);
        assert!(out.stdout.contains("\"continuation\":null,\"diagnostics\":[{\"code\":\"sdk_unknown_operation\""), "{}", out.stdout);
    }

    #[test]
    fn oversized_references_mark_the_envelope_incomplete() {
        let failure = Failure { kind: Kind::EndpointStale, proof: None, references: vec![("sessionId", "x".repeat(9000))], diagnostics: vec![] };
        let out = render(&failure, &cmd(&["sdk", "session", "inspect"]), true, None);
        assert!(out.stdout.len() <= BUDGET);
        let envelope: Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(envelope["complete"], false);
        assert_eq!(envelope["evidence"]["missingKinds"], json!(["sessionId"]));
    }
}

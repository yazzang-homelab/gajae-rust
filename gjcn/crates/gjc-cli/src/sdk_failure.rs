//! 공개 명령 실패 봉투 `gjc.command-error`(원본 `cli/public-command-errors.ts`의 `classifyPublicCommandFailure`·`renderPublicCommandFailure`)와
//! SDK 세션 CLI의 실패 분류(`sdk/cli/session-cli.ts`의 `sdkPublicFailure`·`brokerLockRefusalFailure`·`lifecyclePublicFailure`·`normalizeSessionFailure`).
//!
//! 옮기지 않은 것: 8192바이트를 넘는 참조의 보존 증거 저장소(`publishCommandEvidence`). 예산을 넘으면 원본이 agent 디렉터리가 없을 때 내는 것과 같이
//! `evidence.status="unavailable"`(`io_error`)로 표시하고 `complete:false`로 둔다. 데몬 전용 필드(`partialStatuses` 등)는 `sdk`에 쓰이지 않아 뺐다.

use std::path::Path;

use gjc_broker::discovery::{startup_exit_record_path, startup_failure_path};
use gjc_broker::ledger::read_bounded_regular_file;
use gjc_broker::lock_refusal::{
    BrokerLockRefusalCode, BrokerLockRefusedError, STARTUP_LOCK_REFUSED_REASON,
    broker_lock_refusal_api_message_with_cleanup,
};
use gjc_sdk::client_controls::{
    PromptFailureCategory, SessionHolder, is_preserved_provider_failure, prompt_failure_category,
    sanitize_prompt_failure,
};
use gjc_session::ownership::{
    ForkCommandOptions, SessionHeldError, SessionOwnerHolder, SessionOwnerSurface,
    session_held_fork_command, session_held_warning,
};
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
    NotFound,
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
            Kind::NotFound => "not_found",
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
            Kind::Busy => "The session has pending work and refused the request.",
            Kind::NotFound => "The target was not found.",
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
    Completed,
    Sent,
}

/// 원본 `PUBLIC_COMMAND_DIAGNOSTICS`의 정적 순서와 고정 문구.
const DIAGNOSTIC_ALLOWLIST: &[(&str, &str)] = &[
    (
        "spawn_anchor_identity_unavailable",
        "The original sdk/broker.identity is missing, invalid, or unreadable. Restore the original identity key before attesting spawn mirrors.",
    ),
    (
        "spawn_anchor_attestation_invalid",
        "The existing spawn-anchor attestation is malformed, unreadable, larger than the lifecycle ledger byte bound, or lists an entry that is not a lowercase 64-character hex identity. Preserve it and investigate before writing.",
    ),
    (
        "spawn_anchor_ledger_invalid",
        "The lifecycle ledger is malformed, unsupported, unreadable, or past the bounds the broker applies when it opens it. No attestation was written.",
    ),
    (
        "spawn_anchor_journal_invalid",
        "The spawn-authority journal failed authenticated replay validation or could not be read. No attestation was written.",
    ),
    (
        "spawn_anchor_write_failed",
        "Spawn-anchor attestation publication failed before rename, or the union would exceed the byte bound the broker loads. The previous attestation was not replaced.",
    ),
    (
        "spawn_anchor_publication_uncertain",
        "The attestation was renamed, but its durability could not be confirmed. Inspect the existing attestation before any retry; it may take effect at the next broker start.",
    ),
    (
        "spawn_anchor_output_failed",
        "Attestation processing finished, but its result could not be emitted. Inspect the existing attestation before any retry.",
    ),
    (
        "sdk_resource_gone",
        "The requested resource is not available from this session endpoint; this reports absent resource state, not an empty result.",
    ),
    (
        "sdk_unknown_operation",
        "The --op value is not a known SDK operation id for this command. Per-session control ids include turn.prompt, turn.steer, turn.follow_up, turn.abort and turn.abort_and_prompt.",
    ),
    (
        "sdk_scope_requires_repository",
        "The selected session-list scope requires a Git repository. Run inside a checkout, pass --repo <path>, or use --scope cwd or --scope all.",
    ),
    (
        "sdk_operator_control_unsupported",
        "The session's host does not publish operator control authority, so the broker did not send the operator abort and nothing was stopped. The host likely runs a gjc release that predates operator control; restart that session with a current gjc. Retrying the same request will not succeed.",
    ),
    ("router_cleanup_failed", "SDK session Router cleanup failed."),
    ("broker_cleanup_failed", "SDK broker client cleanup failed."),
    (
        "lifecycle_idempotency_conflict",
        "The broker reported an idempotency conflict. Reconcile existing lifecycle state before deciding whether another request is safe.",
    ),
    (
        "lifecycle_legacy_history_ambiguous",
        "The broker refused admission because legacy lifecycle history cannot prove this target is unrelated. This request was not dispatched; this refusal does not settle earlier effects. Preserve the ledger and original operation, request key, and target. For a prior session.create, use read-only session.lookup with its original key and create target; not_found is not proof of no effect. An empty transcript, stopped host, or fresh key does not resolve this fence. Do not edit the ledger, force deletion, or retry with another key; missing identity or terminal effect evidence requires operator investigation.",
    ),
    (
        "lifecycle_input_refused",
        "The broker refused the request as invalid input. Correct the request payload and reconcile existing lifecycle state before deciding whether another request is safe.",
    ),
    (
        "lifecycle_session_held",
        "Another gjc process holds this session for writing and has not published an SDK endpoint to attach to, so no session host was launched. Try again with a new idempotency key once that process is ready (the same key replays this answer), or fork the session.",
    ),
    (
        "broker_cleanup_unverified",
        "SDK broker startup failed and cleanup of the spawned broker could not be verified; it may still be running.",
    ),
    (
        "lock_refused",
        "SDK broker startup refused an existing broker lock held by a live, foreign-host or host-unqualified owner. The lock is never displaced automatically.",
    ),
];

/// 고정 진단 문구(원본 `PUBLIC_COMMAND_DIAGNOSTICS`).
#[allow(dead_code)]
pub fn diagnostic_message(code: &str) -> &'static str {
    DIAGNOSTIC_ALLOWLIST.iter().find(|(k, _)| *k == code).map_or("", |(_, msg)| *msg)
}

/// 공개 명령 실패(원본 `PublicCommandFailure`).
#[derive(Clone, Debug)]
pub struct Failure {
    pub kind: Kind,
    pub proof: Option<Proof>,
    /// `(종류, 값)`. 종류는 `sessionId`·`operationRef`·`idempotencyKey`·`claimId`·`commandId`·`turnId`.
    pub references: Vec<(&'static str, String)>,
    pub diagnostics: Vec<&'static str>,
    /// `sdk session raw global --op session.close`처럼 명령 경로에 `close`가 없지만 실패한 요청이 `session.close`일 때 참(원본 `sessionClose: true`, #7968).
    pub session_close: bool,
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
        "not_found" => Kind::NotFound,
        "authorization_denied"
        | "unauthorized"
        | "forbidden"
        | "master_context_required"
        | "adapter_operation_prohibited"
        | "endpoint_credential_forbidden"
        | "operator_control_unsupported" => Kind::AuthorizationDenied,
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
    Failure { kind, proof, references, diagnostics, session_close: false }
}

/// 분리 기동한 브로커가 기존 `broker.lock`을 거절했을 때의 정규화 결과(원본 `normalizeBrokerLockRefusalError`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BrokerLockRefusalInfo {
    pub refusal_code: Option<BrokerLockRefusalCode>,
    pub cleanup_unverified: bool,
}

/// 원본 `brokerLockRefusalFailure`: 잠금 경로·브로커 원문 없이 `broker_unavailable` + `pre-send` + 고정 진단만 낸다.
pub fn broker_lock_refusal_failure(info: BrokerLockRefusalInfo, details: Option<&Value>) -> Failure {
    let mut base = sdk_failure("broker_unavailable", details, Some(Proof::PreSend));
    base.diagnostics = if info.cleanup_unverified {
        vec!["lock_refused", "broker_cleanup_unverified"]
    } else {
        vec!["lock_refused"]
    };
    base
}

/// API 응답용 경로 비노출 잠금 거절 문구(`broker_lock_refusal_api_message_with_cleanup`).
pub fn broker_lock_refusal_api_message(info: BrokerLockRefusalInfo) -> String {
    broker_lock_refusal_api_message_with_cleanup(info.refusal_code, info.cleanup_unverified)
}

/// 원본 `brokerLockRefusalReport`(`commands/sdk.ts`): 로컬 CLI(`sdk broker run`) stderr용 운영자 안내.
pub fn broker_lock_refusal_report(error: &BrokerLockRefusedError) -> String {
    let recovery = match error.code {
        BrokerLockRefusalCode::HostUnqualified => {
            "follow https://github.com/Yeachan-Heo/gajae-code/blob/dev/docs/sdk.md#recovering-legacy-broker-locks after every broker using this agent directory has stopped.".to_string()
        }
        BrokerLockRefusalCode::ForeignHost => {
            "stop the broker on the host that owns this lock; its liveness cannot be verified from this host.".to_string()
        }
        BrokerLockRefusalCode::LiveOwner => {
            format!("wait for broker pid {} to publish discovery, or stop it, then retry.", error.owner_pid)
        }
    };
    format!(
        "SDK broker startup refused an existing lock.\nLock: {}\nCode: {}\nRecovery: {recovery}\n",
        error.lock_path,
        error.code.as_str()
    )
}

/// 디스크의 `broker.startup-exit.json`·`broker.startup-failure.json`에서 타입 있는 잠금 거절 기록을 읽는다.
/// 자유 텍스트를 파싱하지 않고 오직 `reason == "startup-lock-refused"` / `refusalCode` / `lockRefusalCode`만 신뢰한다.
pub fn detect_broker_lock_refusal(
    agent_dir: &Path,
    spawn_attempt_nonce: Option<&str>,
    min_written_at_ms: Option<u64>,
) -> Option<BrokerLockRefusalInfo> {
    const MAX_MARKER_BYTES: usize = 64 * 1024;
    let matches_scope = |obj: &serde_json::Map<String, Value>| -> bool {
        if let Some(min_ts) = min_written_at_ms
            && obj.get("writtenAt").and_then(Value::as_u64).is_none_or(|ts| ts < min_ts)
        {
            return false;
        }
        if let Some(expected_nonce) = spawn_attempt_nonce
            && obj.get("spawnAttemptNonce").and_then(Value::as_str) != Some(expected_nonce)
        {
            return false;
        }
        true
    };

    if let Ok(bytes) = read_bounded_regular_file(&startup_exit_record_path(agent_dir), MAX_MARKER_BYTES)
        && let Ok(Value::Object(exit_rec)) = serde_json::from_slice::<Value>(&bytes)
        && matches_scope(&exit_rec)
    {
        if exit_rec.get("reason").and_then(Value::as_str) == Some(STARTUP_LOCK_REFUSED_REASON) {
            let refusal_code = exit_rec
                .get("refusalCode")
                .and_then(Value::as_str)
                .and_then(BrokerLockRefusalCode::parse);
            return Some(BrokerLockRefusalInfo { refusal_code, cleanup_unverified: false });
        }
        // 같은 시도에서 잠금 거절이 아닌 다른 시작 종료 기록이 확인되면 오래된 실패 표지로 떨어지지 않는다.
        if exit_rec.get("reason").and_then(Value::as_str).is_some() {
            return None;
        }
    }

    if let Ok(bytes) = read_bounded_regular_file(&startup_failure_path(agent_dir), MAX_MARKER_BYTES)
        && let Ok(Value::Object(marker)) = serde_json::from_slice::<Value>(&bytes)
        && marker.get("version").and_then(Value::as_u64) == Some(2)
        && matches_scope(&marker)
        && let Some(code) = marker
            .get("lockRefusalCode")
            .and_then(Value::as_str)
            .and_then(BrokerLockRefusalCode::parse)
    {
        return Some(BrokerLockRefusalInfo { refusal_code: Some(code), cleanup_unverified: false });
    }
    None
}

/// 원본 `lifecyclePublicFailure`: 브로커 생명주기 실패 결과를 공개 명령 실패로 옮긴다.
/// - `busy` -> `PreEffect`
/// - `close_refused` + `details.closeDispatched === false` -> `PreSend` (#8213)
/// - `protocol_error` + `certainty == "retryable"` -> `PreSend`
/// - `session.resume` + `live_session` + `holder` -> `lifecycle_session_held` 진단
pub fn lifecycle_failure(
    operation: &str,
    code: &str,
    certainty: &str,
    details: Option<&Value>,
    holder: Option<&SessionHolder>,
) -> Failure {
    let close_dispatched = details
        .and_then(Value::as_object)
        .and_then(|d| d.get("closeDispatched"))
        .and_then(Value::as_bool);
    let proof = if code == "busy" {
        Some(Proof::PreEffect)
    } else if (code == "close_refused" && close_dispatched == Some(false))
        || (certainty == "retryable" && code == "protocol_error")
    {
        Some(Proof::PreSend)
    } else {
        None
    };
    let mut failure = sdk_failure(code, None, proof);
    failure.kind = match failure.kind {
        Kind::Usage | Kind::InvalidJson => Kind::OperationFailed,
        Kind::WaitTimeout => Kind::Timeout,
        other => other,
    };
    failure.proof = proof;
    failure.diagnostics = if code == "idempotency_conflict" {
        vec!["lifecycle_idempotency_conflict"]
    } else if code == "legacy_lifecycle_ambiguous" {
        vec!["lifecycle_legacy_history_ambiguous"]
    } else if matches!(code, "invalid_input" | "invalid_request") {
        vec!["lifecycle_input_refused"]
    } else if operation == "session.resume" && code == "live_session" && holder.is_some() {
        vec!["lifecycle_session_held"]
    } else {
        vec![]
    };
    failure
}

/// `live_session` / `session_held` 점유자 정보(`surface`, `pid`)를 운영자 안내 문구로 엮는다.
#[allow(dead_code)]
pub fn live_session_operator_guidance(session_id: &str, holder: Option<&SessionHolder>) -> String {
    let owner_holder = holder.and_then(|h| {
        SessionOwnerSurface::parse(&h.surface).map(|surface| SessionOwnerHolder {
            surface,
            pid: h.pid,
            host: None,
            gjc_version: None,
            claimed_at: None,
        })
    });
    let held = SessionHeldError::new(session_id, owner_holder);
    let warning = session_held_warning(&held);
    let mut lines = vec![warning.heading];
    lines.extend(warning.lines);
    if let Some(fork_cmd) = session_held_fork_command(session_id, ForkCommandOptions::default()) {
        lines.push(format!("To continue in a copy, run: {fork_cmd}"));
    }
    lines.join("\n")
}

/// 프롬프트 실패 코드 정제(`session_held` -> `live_session`)와 카테고리·보존 여부 요약.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SanitizedPromptFailure {
    pub code: String,
    pub message: &'static str,
    pub category: PromptFailureCategory,
    pub preserved_provider_failure: bool,
}

#[allow(dead_code)]
pub fn sanitize_prompt_failure_summary(
    raw_code: Option<&str>,
    deadline_provenance: bool,
) -> SanitizedPromptFailure {
    let (code, message) = sanitize_prompt_failure(raw_code);
    let category = prompt_failure_category(Some(code.as_str()), deadline_provenance);
    let preserved_provider_failure = is_preserved_provider_failure(Some(code.as_str()));
    SanitizedPromptFailure { code, message, category, preserved_provider_failure }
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

const CLOSE_BUSY_STEP: &str = "The session is not idle and nothing was closed. Inspect it, wait until its turn, queued input and jobs settle, then rerun the same close command; a busy refusal keeps the same idempotency key retryable. Do not switch to a forced close to get past busy.";
const CLOSE_STALE_STEP: &str = "This close refusal is terminal for its idempotency key and may follow an earlier close attempt, so replaying it only repeats the refusal. Inspect the session and its current endpoint authority before deciding whether a new close with a new idempotency key is needed.";

/// 원본 `classifyPublicCommandFailure`(`sdk` 명령 몫). `(error 객체, 종료 코드)`.
fn classify(failure: &Failure, command: &[String]) -> (Value, u8) {
    let kind = failure.kind;
    let before_effect = matches!(failure.proof, Some(Proof::PreSend | Proof::PreEffect));
    let mut certainty = if before_effect {
        "not-applied"
    } else if matches!(failure.proof, Some(Proof::Accepted | Proof::Completed)) {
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
    } else if kind == Kind::NotFound {
        retryability = "no";
    } else if matches!(kind, Kind::Unavailable | Kind::BrokerUnavailable | Kind::EndpointStale | Kind::BrokerRestarting) {
        category = "unavailable";
    }
    if !usage {
        if kind == Kind::BrokerRestarting {
            steps.push(step("Wait for the existing restart to finish, then inspect status; do not restart again.", None, "none"));
        }
        let session = failure.references.iter().find(|(k, _)| *k == "sessionId");
        let operation = failure.references.iter().find(|(k, _)| *k == "operationRef");
        let c0 = command.first().map(String::as_str);
        let c1 = command.get(1).map(String::as_str);
        let c2 = command.get(2).map(String::as_str);
        let is_sdk = c0 == Some("sdk");
        let is_broker_run = is_sdk && c1 == Some("broker") && c2 == Some("run");
        let is_attest = is_sdk && c1 == Some("broker") && c2 == Some("attest-spawn-anchors");
        let is_session_close = is_sdk && ((c1 == Some("session") && c2 == Some("close")) || failure.session_close);
        let inspect_argv = match session {
            Some((_, value)) if executable_value(value) => strings(&["sdk", "session", "inspect", value]),
            _ => strings(&["sdk", "session", "list"]),
        };
        if kind == Kind::BrokerUnavailable && failure.diagnostics.contains(&"lock_refused") {
            if is_broker_run {
                steps.push(step(
                    "Follow the lock, code and recovery step printed on stderr. The lock is never reclaimed from a live, foreign-host or host-unqualified owner. Resolve the owner before attempting to restart the broker.",
                    None,
                    "none",
                ));
            } else {
                steps.push(step(
                    "Run the broker in the foreground with `gjc sdk broker run` to print the blocking lock, its code and the recovery step. The lock is never reclaimed from a live, foreign-host or host-unqualified owner. Resolve the owner first.",
                    None,
                    "none",
                ));
            }
        } else if is_attest {
            steps.push(step(
                "Keep the broker stopped. Preserve the existing attestation and restore the original sdk/broker.identity, then rerun this command without --write to inspect the result.",
                None,
                "none",
            ));
        } else if is_session_close && kind == Kind::Busy && certainty == "not-applied" {
            steps.push(step(CLOSE_BUSY_STEP, Some(inspect_argv), "none"));
        } else if is_session_close && kind == Kind::EndpointStale && certainty != "not-applied" {
            steps.push(step(CLOSE_STALE_STEP, Some(inspect_argv), "none"));
        } else if kind == Kind::Busy && is_sdk && certainty == "not-applied" {
            steps.push(step(
                "Steer the active turn with `sdk session raw control <sessionId> --op turn.steer`, or wait until the session is idle before sending again.",
                Some(inspect_argv),
                "none",
            ));
        } else if is_sdk
            && let Some((session, operation)) = session.zip(operation).filter(|(s, o)| executable_value(&s.1) && executable_value(&o.1))
        {
            steps.push(step(
                "Reconcile the existing operation by its complete session and operation references before any replay.",
                Some(strings(&["sdk", "session", "status", &session.1, &operation.1])),
                "none",
            ));
        } else if is_sdk && kind != Kind::AuthorizationDenied {
            steps.push(step(
                "Inspect existing session state before deciding whether another operation is safe.",
                Some(strings(&["sdk", "session", "list"])),
                "none",
            ));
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
    if let Some(list) = envelope.get_mut("omittedOptional").and_then(Value::as_array_mut)
        && !list.iter().any(|item| item.get("path").and_then(Value::as_str) == Some(path))
    {
        list.push(json!({"path": path, "reason": "output_budget"}));
    }
}

fn trim_steps(envelope: &mut Value, json_mode: bool) {
    while !fits(envelope, json_mode)
        && envelope
            .pointer("/error/nextSteps")
            .and_then(Value::as_array)
            .is_some_and(|s| !s.is_empty())
    {
        if let Some(steps) = envelope.pointer_mut("/error/nextSteps").and_then(Value::as_array_mut) {
            steps.pop();
        }
        omit(envelope, "error.nextSteps");
    }
}

fn pop_reference(envelope: &mut Value) -> bool {
    envelope
        .pointer_mut("/error/references")
        .and_then(Value::as_array_mut)
        .is_some_and(|r| r.pop().is_some())
}

/// 렌더된 실패.
pub struct Rendered {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: u8,
}

/// 원본 `renderPublicCommandFailure`. `scope_agent_dir`은 `--agent-dir` 플래그 값(복구 단계 argv에 `--agent-dir=`로 붙는다).
pub fn render(failure: &Failure, command: &[String], json_mode: bool, scope_agent_dir: Option<&str>) -> Rendered {
    let (mut error, exit_code) = classify(failure, command);
    let references = error.get("references").and_then(Value::as_array).cloned().unwrap_or_default();
    if let Some(dir) = scope_agent_dir
        && let Some(steps) = error.get_mut("nextSteps").and_then(Value::as_array_mut)
    {
        for recovery in steps {
            let is_sdk = recovery
                .get("argv")
                .and_then(Value::as_array)
                .is_some_and(|a| a.first().and_then(Value::as_str) == Some("sdk") && a.last().and_then(Value::as_str) != Some("--help"));
            if !is_sdk {
                continue;
            }
            if dir.chars().count() <= 1024 && !dir.chars().any(|c| c < ' ' || ('\u{7f}'..='\u{9f}').contains(&c) || c == '\u{2028}' || c == '\u{2029}') {
                if let Some(argv) = recovery.get_mut("argv").and_then(Value::as_array_mut) {
                    argv.push(json!(format!("--agent-dir={dir}")));
                }
            } else if let Some(map) = recovery.as_object_mut() {
                map.remove("executable");
                map.remove("argv");
            }
        }
    }
    if let Some(err_obj) = error.as_object_mut() {
        err_obj.insert("references".into(), json!([]));
    }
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
    // 진단은 정적 허용 목록 순서로 필터링·중복 제거하고 예산 안에 들어갈 때만 싣는다(원본 `reserveDiagnostics`·`includeDiagnostics`).
    let diagnostics: Vec<Value> = DIAGNOSTIC_ALLOWLIST
        .iter()
        .filter(|(code, _)| failure.diagnostics.contains(code))
        .map(|(code, message)| json!({"code": code, "message": message}))
        .collect();
    if !diagnostics.is_empty() {
        omit(&mut envelope, "diagnostics");
    }
    let mut overflow = false;
    for reference in &references {
        if reference.get("value").and_then(Value::as_str).is_some_and(|v| v.len() > BUDGET) {
            overflow = true;
            continue;
        }
        if let Some(refs) = envelope.pointer_mut("/error/references").and_then(Value::as_array_mut) {
            refs.push(reference.clone());
        }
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
        let included = envelope.pointer("/error/references").and_then(Value::as_array).cloned().unwrap_or_default();
        let mut kinds: Vec<Value> = Vec::new();
        for reference in &references {
            if let Some(kind) = reference.get("kind")
                && !included.contains(reference)
                && !kinds.contains(kind)
            {
                kinds.push(kind.clone());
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
    let all_kinds = |refs: &[Value]| -> Vec<Value> {
        refs.iter().fold(Vec::new(), |mut acc, r| {
            if let Some(kind) = r.get("kind")
                && !acc.contains(kind)
            {
                acc.push(kind.clone());
            }
            acc
        })
    };
    if overflow {
        if let Some(env_obj) = envelope.as_object_mut() {
            env_obj.insert("complete".into(), json!(false));
            env_obj.insert("evidence".into(), unavailable(all_kinds(&references)));
        }
        trim_steps(&mut envelope, json_mode);
        while !fits(&envelope, json_mode) && pop_reference(&mut envelope) {}
        let kinds = missing_kinds(&envelope);
        if let Some(ev) = envelope.get_mut("evidence").and_then(Value::as_object_mut) {
            ev.insert("missingKinds".into(), json!(kinds));
        }
    }
    if !fits(&envelope, json_mode) {
        let mut ev = unavailable(all_kinds(&references));
        if let Some(ev_obj) = ev.as_object_mut() {
            ev_obj.insert("reason".into(), json!("locator_too_large"));
        }
        if let Some(env_obj) = envelope.as_object_mut() {
            env_obj.insert("complete".into(), json!(false));
            env_obj.insert("continuation".into(), Value::Null);
            env_obj.insert("evidence".into(), ev);
        }
        trim_steps(&mut envelope, json_mode);
        while !fits(&envelope, json_mode) && pop_reference(&mut envelope) {}
    }
    if !diagnostics.is_empty() {
        let before = envelope.get("omittedOptional").cloned().unwrap_or_else(|| json!([]));
        let filtered: Vec<Value> = before
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|item| item.get("path").and_then(Value::as_str) != Some("diagnostics"))
            .collect();
        if let Some(env_obj) = envelope.as_object_mut() {
            env_obj.insert("omittedOptional".into(), json!(filtered));
            env_obj.insert("diagnostics".into(), json!(diagnostics));
        }
        if !fits(&envelope, json_mode)
            && let Some(env_obj) = envelope.as_object_mut()
        {
            env_obj.remove("diagnostics");
            env_obj.insert("omittedOptional".into(), before);
        }
    }
    let output = serialize(&envelope, json_mode);
    if json_mode {
        Rendered { stdout: output, stderr: String::new(), exit_code }
    } else {
        Rendered { stdout: String::new(), stderr: output, exit_code }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(parts: &[&str]) -> Vec<String> {
        strings(parts)
    }

    #[test]
    fn usage_failure_matches_the_original_envelope() {
        let out = render(
            &Failure { kind: Kind::Usage, proof: Some(Proof::PreEffect), references: vec![], diagnostics: vec![], session_close: false },
            &cmd(&["sdk", "session", "list"]),
            true,
            None,
        );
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
        let failure = Failure { kind: Kind::EndpointStale, proof: None, references: vec![("sessionId", "x".repeat(9000))], diagnostics: vec![], session_close: false };
        let out = render(&failure, &cmd(&["sdk", "session", "inspect"]), true, None);
        assert!(out.stdout.len() <= BUDGET);
        let envelope: Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(envelope["complete"], false);
        assert_eq!(envelope["evidence"]["missingKinds"], json!(["sessionId"]));
    }

    #[test]
    fn broker_lock_refusal_failure_emits_inert_guidance_and_path_free_wording() {
        for (code, expected_phrase) in [
            (BrokerLockRefusalCode::LiveOwner, "held by a live owner."),
            (BrokerLockRefusalCode::HostUnqualified, "held by an owner whose liveness cannot be verified."),
            (BrokerLockRefusalCode::ForeignHost, "held by an owner whose liveness cannot be verified."),
        ] {
            let info = BrokerLockRefusalInfo { refusal_code: Some(code), cleanup_unverified: true };
            let api_msg = broker_lock_refusal_api_message(info);
            assert!(api_msg.contains(expected_phrase), "{api_msg}");
            assert!(api_msg.ends_with(" Spawned broker cleanup was not verified."), "{api_msg}");

            let fail = broker_lock_refusal_failure(info, Some(&json!({"sessionId": "s1"})));
            assert_eq!(fail.kind, Kind::BrokerUnavailable);
            assert_eq!(fail.proof, Some(Proof::PreSend));
            let rendered = render(&fail, &cmd(&["sdk", "session", "list"]), true, None);
            let env: Value = serde_json::from_str(&rendered.stdout).unwrap();
            assert_eq!(env["error"]["outcomeCertainty"], "not-applied");
            // Inert guidance: no executable argv pointing back at a broker-contacting command.
            assert!(env["error"]["nextSteps"][0].get("argv").is_none());
            assert!(env["error"]["nextSteps"][0]["description"].as_str().unwrap().contains("gjc sdk broker run"));
            let diag_codes: Vec<&str> = env["diagnostics"].as_array().unwrap().iter().filter_map(|d| d["code"].as_str()).collect();
            assert_eq!(diag_codes, vec!["broker_cleanup_unverified", "lock_refused"]);

            // `sdk broker run` points at stderr instead of telling the user to run `sdk broker run` again.
            let run_rendered = render(&fail, &cmd(&["sdk", "broker", "run"]), true, None);
            let run_env: Value = serde_json::from_str(&run_rendered.stdout).unwrap();
            assert!(run_env["error"]["nextSteps"][0]["description"].as_str().unwrap().contains("printed on stderr"));
        }

        let cli_report = broker_lock_refusal_report(&BrokerLockRefusedError {
            message: "refused".into(),
            lock_path: "/tmp/agent/sdk/broker.lock".into(),
            code: BrokerLockRefusalCode::LiveOwner,
            owner_pid: 4242,
        });
        assert!(cli_report.contains("Lock: /tmp/agent/sdk/broker.lock"));
        assert!(cli_report.contains("Code: live_owner"));
        assert!(cli_report.contains("pid 4242"));

        let legacy_report = broker_lock_refusal_report(&BrokerLockRefusedError {
            message: "refused".into(),
            lock_path: "/tmp/agent/sdk/broker.lock".into(),
            code: BrokerLockRefusalCode::HostUnqualified,
            owner_pid: 0,
        });
        assert!(legacy_report.contains("#recovering-legacy-broker-locks"));
    }

    #[test]
    fn detect_broker_lock_refusal_reads_typed_records_with_nonce_binding() {
        let dir = tempfile::tempdir().unwrap();
        let sdk = dir.path().join("sdk");
        std::fs::create_dir_all(&sdk).unwrap();
        gjc_broker::discovery::write_startup_exit_record_detailed(
            dir.path(),
            STARTUP_LOCK_REFUSED_REASON,
            1,
            None,
            10,
            Some(BrokerLockRefusalCode::ForeignHost),
            Some("nonce-abc"),
        )
        .unwrap();
        assert_eq!(
            detect_broker_lock_refusal(dir.path(), Some("nonce-abc"), None),
            Some(BrokerLockRefusalInfo { refusal_code: Some(BrokerLockRefusalCode::ForeignHost), cleanup_unverified: false })
        );
        assert_eq!(detect_broker_lock_refusal(dir.path(), Some("other-nonce"), None), None);

        // Falls back to startup-failure marker when startup-exit record is absent.
        std::fs::remove_file(startup_exit_record_path(dir.path())).unwrap();
        gjc_broker::discovery::write_startup_failure_marker_detailed(
            dir.path(),
            "refused",
            1,
            Some(BrokerLockRefusalCode::HostUnqualified),
            Some("nonce-xyz"),
        )
        .unwrap();
        assert_eq!(
            detect_broker_lock_refusal(dir.path(), Some("nonce-xyz"), None),
            Some(BrokerLockRefusalInfo { refusal_code: Some(BrokerLockRefusalCode::HostUnqualified), cleanup_unverified: false })
        );
    }

    #[test]
    fn lifecycle_failure_handles_close_dispatched_busy_and_held_session() {
        // #8213: close_refused with closeDispatched:false -> pre-send (not-applied)
        let unsent = lifecycle_failure("session.close", "close_refused", "terminal", Some(&json!({"closeDispatched": false})), None);
        assert_eq!(unsent.proof, Some(Proof::PreSend));
        // close_refused with closeDispatched:true or omitted -> unknown
        let sent = lifecycle_failure("session.close", "close_refused", "terminal", Some(&json!({"closeDispatched": true})), None);
        assert_eq!(sent.proof, None);
        let omitted = lifecycle_failure("session.close", "close_refused", "terminal", None, None);
        assert_eq!(omitted.proof, None);

        // #7540 & #7968: busy close gets CLOSE_BUSY_STEP (even via raw global with session_close: true)
        let mut busy = lifecycle_failure("session.close", "busy", "retryable", None, None);
        assert_eq!(busy.kind, Kind::Busy);
        assert_eq!(busy.proof, Some(Proof::PreEffect));
        busy.session_close = true;
        busy.references.push(("sessionId", "s1".into()));
        let rendered = render(&busy, &cmd(&["sdk", "session", "raw", "global"]), true, None);
        let env: Value = serde_json::from_str(&rendered.stdout).unwrap();
        assert_eq!(env["error"]["message"], "The session has pending work and refused the request.");
        assert_eq!(env["error"]["retryability"], "yes");
        assert_eq!(env["error"]["outcomeCertainty"], "not-applied");
        assert_eq!(env["error"]["nextSteps"][0]["description"], CLOSE_BUSY_STEP);
        assert_eq!(env["error"]["nextSteps"][0]["argv"], json!(["sdk", "session", "inspect", "s1"]));

        // #7968: stale close refusal gets CLOSE_STALE_STEP
        let mut stale = lifecycle_failure("session.close", "endpoint_stale", "terminal", None, None);
        stale.session_close = true;
        stale.references.push(("sessionId", "s1".into()));
        let stale_env: Value = serde_json::from_str(&render(&stale, &cmd(&["sdk", "session", "raw", "global"]), true, None).stdout).unwrap();
        assert_eq!(stale_env["error"]["nextSteps"][0]["description"], CLOSE_STALE_STEP);

        // Single-owner held resume carries lifecycle_session_held only when holder is present
        let holder = SessionHolder { surface: "terminal".into(), pid: 777 };
        let held = lifecycle_failure("session.resume", "live_session", "terminal", None, Some(&holder));
        assert_eq!(held.diagnostics, vec!["lifecycle_session_held"]);
        let no_holder = lifecycle_failure("session.resume", "live_session", "terminal", None, None);
        assert!(no_holder.diagnostics.is_empty());

        let guidance = live_session_operator_guidance("abc12345", Some(&holder));
        assert!(guidance.contains("another terminal (pid 777)"), "{guidance}");
        assert!(guidance.contains("gjc --fork abc12345"), "{guidance}");
    }

    #[test]
    fn prompt_failure_sanitization_maps_session_held_to_live_session() {
        let held = sanitize_prompt_failure_summary(Some("session_held"), false);
        assert_eq!(held.code, "live_session");
        assert_eq!(held.category, PromptFailureCategory::Unknown);
        assert!(!held.preserved_provider_failure);

        let provider = sanitize_prompt_failure_summary(Some("provider_http_503"), false);
        assert_eq!(provider.code, "provider_http_503");
        assert_eq!(provider.category, PromptFailureCategory::ProviderTransport);
        assert!(provider.preserved_provider_failure);
    }
}

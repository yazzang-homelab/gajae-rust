//! 공개 오류 코드·문구와 변환. 원본 `coordinator-mcp/server.ts` `PUBLIC_ERROR_MESSAGES`(1267-1350), `publicError`(5325-5360),
//! `toCoordinatorBrokerError`(211-245).

use gjc_sdk::SdkError;
use serde_json::{Value, json};

/// 원본 `PUBLIC_ERROR_MESSAGES`: 코드 → 공개 문구(표 순서 그대로).
pub const PUBLIC_ERROR_MESSAGES: [(&str, &str); 71] = [
    ("invalid_input", "Coordinator request input is invalid."),
    ("turn_not_active", "Feedback requires the selected active turn; no new coordinator turn was created."),
    ("invalid_request", "Coordinator request is invalid."),
    ("invalid_session_id", "Coordinator session id is invalid."),
    ("invalid_turn_id", "Coordinator turn id is invalid."),
    ("unknown_operation", "Coordinator operation is unsupported."),
    ("not_found", "Coordinator resource was not found."),
    ("resource_gone", "Coordinator resource is no longer available."),
    ("unavailable", "Coordinator service is unavailable."),
    ("timeout", "Coordinator request timed out."),
    ("connection_closed", "Coordinator connection closed before completion."),
    ("uncertain_after_send", "Coordinator request outcome is uncertain."),
    ("endpoint_credential_forbidden", "Coordinator endpoint credentials are not public."),
    ("codex_token_file_reregistration_required", "Codex token file identity must be re-registered before this handoff can be used."),
    ("codex_authenticated_handoff_unavailable_windows", "Authenticated Codex token-file handoff is unavailable on native Windows."),
    ("endpoint_stale", "Coordinator session endpoint is stale."),
    ("retirement_proof_stale", "Coordinator retirement proof is stale before effect start."),
    ("ambiguous", "Coordinator request outcome is ambiguous."),
    ("terminal_uncertain", "Coordinator state is uncertain."),
    ("retired", "The coordinator intent was retired after exact identity proof."),
    ("retire_not_allowed", "The coordinator intent is not eligible for retirement."),
    ("idempotency_conflict", "Idempotency key conflicts with a different request."),
    ("idempotency_in_progress", "A previous coordinator mutation is still in progress."),
    ("protocol_error", "Coordinator protocol response is invalid."),
    ("broker_unavailable", "SDK broker is unavailable."),
    ("broker_bootstrap_failed", "SDK broker bootstrap failed."),
    ("broker_cleanup_unverified", "SDK broker cleanup could not be verified."),
    ("broker_compensation_unobserved", "SDK broker session cleanup could not be verified."),
    ("broker_discovery_unsupported", "SDK broker discovery state is unsupported."),
    ("broker_discovery_access_denied", "SDK broker discovery cannot be accessed."),
    ("broker_discovery_unavailable", "SDK broker discovery is unavailable."),
    ("broker_request_unavailable", "SDK broker request is unavailable."),
    ("broker_transport_unavailable", "SDK broker transport is unavailable."),
    ("legacy_lifecycle_ambiguous", "SDK broker refused lifecycle admission because legacy lifecycle history cannot prove this target is unrelated."),
    ("startup_admission_timeout", "SDK host startup was not admitted before the queue wait cutoff."),
    ("startup_admission_refused", "SDK host startup was refused because the broker no longer owns the session root."),
    ("worktree_in_use", "The requested worktree is already held by another live session."),
    ("worktree_preparation_timeout", "Worktree preparation exceeded its deadline before the session host was spawned."),
    ("dependency_preparation_timeout", "Dependency preparation exceeded its deadline before the session host was spawned."),
    ("spawn_failed", "Session host could not be spawned."),
    ("readiness_timeout", "Session did not become ready before the SDK readiness deadline."),
    ("incarnation_unavailable", "OS process incarnation authority is unavailable."),
    ("session_closing", "Coordinator session is closing."),
    ("session_unavailable", "Coordinator session is unavailable."),
    ("session_not_activatable", "Coordinator session cannot be activated."),
    ("session_not_live", "Coordinator session is not live."),
    ("not_prepared", "Coordinator session is not prepared for activation."),
    ("not_bound", "Coordinator session has no existing-thread binding."),
    ("activation_unavailable", "Coordinator activation authority is unavailable."),
    ("activation_outcome_unknown", "Coordinator activation outcome is uncertain."),
    ("workspace_mismatch", "Coordinator session is bound to another workspace."),
    ("active_turn_exists", "Coordinator session already has an active turn."),
    ("artifact_unavailable", "Coordinator artifact could not be read."),
    ("event_snapshot_unavailable", "Coordinator event snapshot is unavailable."),
    ("unsupported_gate", "Coordinator question gate is unsupported."),
    ("query_unavailable", "Coordinator question state is unavailable."),
    ("pagination_malformed", "Coordinator question pagination is malformed."),
    ("row_unrepresentable", "Coordinator question row cannot be represented safely."),
    ("missing_runtime_turn", "Coordinator question has no runtime turn owner."),
    ("invalid_runtime_turn", "Coordinator question runtime turn is invalid."),
    ("invalid_gate_row", "Coordinator question row is invalid."),
    ("wrong_session", "Coordinator question belongs to another session."),
    ("ownership_unavailable", "Coordinator question ownership is unavailable."),
    ("ownership_conflict", "Coordinator question ownership conflicts."),
    ("gate_provenance_changed", "Coordinator question provenance changed."),
    ("turn_terminal", "Coordinator turn is terminal."),
    ("endpoint_changed", "Coordinator session endpoint changed."),
    ("terminal_race", "Coordinator turn changed terminal state concurrently."),
    ("reported_failure", "Coordinator reported a turn failure."),
    ("validation_rejected", "Coordinator answer failed workflow validation."),
    ("ownership_mismatch", "Coordinator ownership does not match the request."),
];

/// 원본 `publicErrorCode`: 표에 없는 코드는 `unavailable`.
pub fn public_error_code(code: &str) -> &'static str {
    PUBLIC_ERROR_MESSAGES.iter().find(|(known, _)| *known == code).map_or("unavailable", |(known, _)| known)
}

/// 코드에 대응하는 공개 문구(표에 없으면 `unavailable`의 문구).
pub fn public_message(code: &str) -> &'static str {
    let code = public_error_code(code);
    PUBLIC_ERROR_MESSAGES.iter().find(|(known, _)| *known == code).map_or("Coordinator service is unavailable.", |(_, message)| message)
}

/// 도구 처리 중 던져진 실패. 원본의 `Error`(메시지가 코드 구실을 한다)와 `SdkClientError`(코드가 따로 있다)에 해당한다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// `new Error(message)`.
    Message(String),
    /// `new SdkClientError(code, message)`.
    Coded { code: String, message: String },
}

impl Failure {
    pub fn message(message: impl Into<String>) -> Failure {
        Failure::Message(message.into())
    }
    pub fn coded(code: impl Into<String>, message: impl Into<String>) -> Failure {
        Failure::Coded { code: code.into(), message: message.into() }
    }
}

/// 원본 `publicError`.
pub fn public_error(failure: &Failure) -> Value {
    if let Failure::Message(message) = failure {
        if message.starts_with("coordinator_mutation_call_not_allowed:") {
            return json!({"ok": false, "reason": message});
        }
        let reason = if message.starts_with("coordinator_artifact_outside_allowed_roots:") {
            Some("artifact_outside_allowed_roots")
        } else if message == "coordinator_artifact_state_root_denied" {
            Some("artifact_state_root_denied")
        } else {
            None
        };
        if let Some(reason) = reason {
            return json!({"ok": false, "reason": reason, "error": {"code": "invalid_input", "message": public_message("invalid_input")}});
        }
    }
    let code = match failure {
        Failure::Coded { code, .. } => public_error_code(code),
        Failure::Message(message) => public_error_code(message),
    };
    json!({"ok": false, "error": {"code": code, "message": public_message(code)}})
}

/// 원본 `toCoordinatorBrokerError`의 단계.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokerStage {
    Ensure,
    Read,
    Connect,
    Request,
    Close,
}

fn permission_denied(error: &SdkError) -> bool {
    // 원본은 `EACCES`·`EPERM` 코드를 본다. Rust 쪽 오류는 문자열이라 OS 오류 번호(13, 1)로 가린다.
    let text = error.to_string();
    text.contains("(os error 13)") || text.contains("(os error 1)")
}

fn unsupported_state(error: &SdkError) -> bool {
    matches!(error, SdkError::Endpoint(message) if message.contains("지원하지 않는 SDK 상태 버전"))
}

/// 원본 `toCoordinatorBrokerError`: 단계별로 공개 가능한 브로커 오류로 바꾼다.
pub fn to_broker_error(stage: BrokerStage, error: &SdkError) -> Failure {
    match stage {
        BrokerStage::Request => match error {
            SdkError::Rejected { code, message } => Failure::coded(code.clone(), message.clone()),
            // 원본 SDK 클라이언트의 전송 오류 코드(`timeout`·`connection_closed`·`uncertain_after_send`·`protocol_error`).
            SdkError::Timeout | SdkError::Closed | SdkError::Uncertain(_) => Failure::coded("uncertain_after_send", "SDK request outcome is uncertain after the frame was sent."),
            SdkError::Protocol(message) => Failure::coded("protocol_error", message.clone()),
            _ => Failure::coded("broker_request_unavailable", "SDK broker request is unavailable."),
        },
        BrokerStage::Ensure => {
            if let SdkError::Rejected { code, message } = error
                && code == "broker_unavailable"
            {
                return Failure::coded(code.clone(), message.clone());
            }
            if unsupported_state(error) {
                Failure::coded("broker_discovery_unsupported", "SDK broker discovery state version is unsupported.")
            } else if permission_denied(error) {
                Failure::coded("broker_discovery_access_denied", "SDK broker discovery cannot be accessed.")
            } else {
                Failure::coded("broker_bootstrap_failed", "SDK broker bootstrap failed.")
            }
        }
        BrokerStage::Read => {
            if unsupported_state(error) {
                Failure::coded("broker_discovery_unsupported", "SDK broker discovery state version is unsupported.")
            } else if permission_denied(error) {
                Failure::coded("broker_discovery_access_denied", "SDK broker discovery cannot be accessed.")
            } else {
                Failure::coded("broker_discovery_unavailable", "SDK broker discovery cannot be read.")
            }
        }
        BrokerStage::Connect | BrokerStage::Close => Failure::coded("broker_transport_unavailable", "SDK broker transport is unavailable."),
    }
}

/// 원본 `isTransientDelegateAuthorityFailure`:
/// A legacy-history fence is refused before broker admission, so it carries no
/// effect and may clear once an operator reconciles the ledger. It stays
/// retryable under its key exactly like the `unavailable` it used to collapse into.
pub fn is_transient_delegate_authority_failure(response: &Value) -> bool {
    if response.get("ok").and_then(Value::as_bool) != Some(false) {
        return false;
    }
    matches!(response.pointer("/error/code").and_then(Value::as_str), Some("unavailable" | "legacy_lifecycle_ambiguous"))
}

/// 원본 `isRetirementRetryable`: retirement mutation 실패 응답을 동일 키로 재시도할 수 있는지.
pub fn is_retirement_retryable(response: &Value) -> bool {
    matches!(
        response.pointer("/error/code").and_then(Value::as_str),
        Some(
            "protocol_error"
                | "terminal_uncertain"
                | "state_corrupt"
                | "unavailable"
                | "legacy_lifecycle_ambiguous"
                | "broker_unavailable"
                | "broker_request_unavailable"
                | "broker_transport_unavailable"
                | "endpoint_stale"
                | "retirement_proof_stale"
                | "not_found"
                | "live_session"
        )
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_lifecycle_ambiguous_is_public_and_retryable() {
        assert_eq!(public_error_code("legacy_lifecycle_ambiguous"), "legacy_lifecycle_ambiguous");
        assert_eq!(
            public_message("legacy_lifecycle_ambiguous"),
            "SDK broker refused lifecycle admission because legacy lifecycle history cannot prove this target is unrelated."
        );
        let resp = public_error(&Failure::coded("legacy_lifecycle_ambiguous", "raw detail"));
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["error"]["code"], "legacy_lifecycle_ambiguous");
        assert!(is_transient_delegate_authority_failure(&resp));
        assert!(is_retirement_retryable(&resp));
        assert!(!is_transient_delegate_authority_failure(&json!({"ok": true})));
        assert!(!is_transient_delegate_authority_failure(&json!({"ok": false, "error": {"code": "invalid_input"}})));
        assert!(is_retirement_retryable(&json!({"ok": false, "error": {"code": "live_session"}})));
        assert!(!is_retirement_retryable(&json!({"ok": false, "error": {"code": "invalid_input"}})));
    }
}

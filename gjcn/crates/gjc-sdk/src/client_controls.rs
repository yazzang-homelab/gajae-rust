//! SDK 프롬프트 실패 정제, 터미널 중단 계약, 생명주기 지문 헬퍼.
//!
//! 원본 `sdk/prompt-failure.ts`, `sdk/protocol/terminal-abort-contract.ts`,
//! `sdk/host/control/runtime-gate.ts`의 상수와 순수 계약을 공유한다.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// 원본 `MAX_DURABLE_TERMINAL_RESERVATIONS`.
pub const MAX_DURABLE_TERMINAL_RESERVATIONS: usize = 256;
/// 원본 `MAX_RETAINED_TERMINAL_KEY_TOMBSTONES`.
pub const MAX_RETAINED_TERMINAL_KEY_TOMBSTONES: usize = 4096;
/// 원본 `OPERATOR_TERMINAL_ABORT_NOTICE`.
pub const OPERATOR_TERMINAL_ABORT_NOTICE: &str = "Turn stopped by a remote operator.";
/// 원본 `PROMPT_FAILURE_CODE_MAX`.
pub const PROMPT_FAILURE_CODE_MAX: usize = 64;

pub const PROMPT_FAILURE_MESSAGE_SUBMISSION: &str = "Prompt submission failed.";
pub const PROMPT_FAILURE_MESSAGE_POST_START_PROVIDER: &str = "Provider failure after execution started.";
pub const PROMPT_FAILURE_MESSAGE_POST_START_AGENT: &str = "Agent run failed after execution started.";
pub const PROMPT_FAILURE_MESSAGE_DEADLINE: &str = "Prompt deadline exceeded.";

/// 다른 프로세스가 세션을 점유하고 있을 때 오류 `details.holder`에 실리는 요약.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionHolder {
    pub surface: String,
    pub pid: u32,
}

impl SessionHolder {
    pub fn from_value(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let surface = obj.get("surface").and_then(Value::as_str)?.trim();
        let pid = obj.get("pid").and_then(Value::as_u64).filter(|p| *p > 0 && *p <= u64::from(u32::MAX))? as u32;
        if surface.is_empty() {
            return None;
        }
        Some(Self { surface: surface.to_string(), pid })
    }

    pub fn to_value(&self) -> Value {
        json!({"surface": self.surface, "pid": self.pid})
    }
}

/// 원본 `PRESERVED_PROVIDER_FAILURE_CODES` + `provider_http_*`.
pub fn is_preserved_provider_failure(code: Option<&str>) -> bool {
    let Some(code) = code else { return false };
    matches!(
        code,
        "provider_down"
            | "provider_unavailable"
            | "provider_rejected"
            | "upstream_stream_interrupted"
            | "argument_validation"
            | "execution"
            | "upstream_error"
            | "transport_reset"
    ) || code.starts_with("provider_http_")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptFailurePhase {
    Submission,
    PostStart,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptFailureCategory {
    Deadline,
    ProviderTransport,
    ProviderRejected,
    AgentRuntime,
    Unknown,
}

fn is_http_status_code(code: &str, prefix: &str) -> bool {
    let Some(rest) = code.strip_prefix(prefix) else { return false };
    rest.len() == 2 && rest.bytes().all(|b| b.is_ascii_digit())
}

/// 원본 `promptFailureCategory`.
pub fn prompt_failure_category(code: Option<&str>, deadline_provenance: bool) -> PromptFailureCategory {
    if deadline_provenance || code == Some("prompt_deadline_exceeded") {
        return PromptFailureCategory::Deadline;
    }
    let Some(code) = code else {
        return PromptFailureCategory::Unknown;
    };
    if matches!(
        code,
        "provider_down"
            | "provider_unavailable"
            | "upstream_stream_interrupted"
            | "upstream_error"
            | "transport_reset"
            | "stream_first_event_timeout"
            | "empty_response"
            | "server_is_overloaded"
    ) || is_http_status_code(code, "provider_http_5")
    {
        return PromptFailureCategory::ProviderTransport;
    }
    if matches!(code, "provider_rejected" | "provider_http_402" | "provider_http_429")
        || is_http_status_code(code, "provider_http_4")
    {
        return PromptFailureCategory::ProviderRejected;
    }
    if matches!(
        code,
        "agent_failed"
            | "internal"
            | "local_snapshot_failure"
            | "local_buffer_overflow"
            | "argument_validation"
            | "execution"
            | "io_error"
            | "skill_runtime"
            | "escaped_arguments_discarded"
            | "prompt_failed"
            | "aborted"
    ) {
        return PromptFailureCategory::AgentRuntime;
    }
    PromptFailureCategory::Unknown
}

fn is_safe_failure_code(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= PROMPT_FAILURE_CODE_MAX
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// 원본 `sanitizePromptFailure`: `session_held`는 브로커 규약 `live_session`으로 매핑하고,
/// 임의 오류 문구는 노출하지 않는다.
pub fn sanitize_prompt_failure(raw_code: Option<&str>) -> (String, &'static str) {
    let raw = raw_code.unwrap_or("");
    if raw == "session_held" {
        return ("live_session".to_string(), PROMPT_FAILURE_MESSAGE_SUBMISSION);
    }
    let code = if is_safe_failure_code(raw) {
        raw.to_string()
    } else {
        "internal".to_string()
    };
    (code, PROMPT_FAILURE_MESSAGE_SUBMISSION)
}

/// 브로커/코디네이터 지문 계산 시 제외하는 일회용 자격·능력 필드.
const EPHEMERAL_IDENTITY_FIELDS: &[&str] = &[
    "coordinatorSidecarSigningKey",
    "coordinatorSidecarKeyId",
    "__gjcBrokerReviseCapability",
    "__gjcBrokerCloseCapability",
    "__sdkLocalGrant",
];

fn canonical_sorted(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(canonical_sorted).collect()),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = Map::new();
            for key in keys {
                if let Some(v) = map.get(key) {
                    out.insert(key.clone(), canonical_sorted(v));
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// 생명주기 요청 입력에서 일회용 서명·능력 필드를 제외한 정규 신원 객체를 반환한다.
pub fn lifecycle_request_identity(input: &Value) -> Value {
    match input {
        Value::Object(map) => {
            let mut stripped = Map::new();
            for (k, v) in map {
                if !EPHEMERAL_IDENTITY_FIELDS.contains(&k.as_str()) {
                    stripped.insert(k.clone(), v.clone());
                }
            }
            canonical_sorted(&Value::Object(stripped))
        }
        other => canonical_sorted(other),
    }
}

/// 일회용 서명·능력 필드를 제외한 생명주기 요청의 SHA-256 지문(소문자 16진수 64자).
pub fn lifecycle_fingerprint(operation: &str, input: &Value) -> String {
    let payload = json!({"operation": operation, "input": lifecycle_request_identity(input)});
    let digest = Sha256::digest(payload.to_string().as_bytes());
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_prompt_failure_maps_session_held_to_live_session() {
        assert_eq!(sanitize_prompt_failure(Some("session_held")), ("live_session".into(), PROMPT_FAILURE_MESSAGE_SUBMISSION));
        assert_eq!(sanitize_prompt_failure(Some("provider_http_503")), ("provider_http_503".into(), PROMPT_FAILURE_MESSAGE_SUBMISSION));
        assert_eq!(sanitize_prompt_failure(Some("bad code with spaces")), ("internal".into(), PROMPT_FAILURE_MESSAGE_SUBMISSION));
        assert_eq!(sanitize_prompt_failure(None), ("internal".into(), PROMPT_FAILURE_MESSAGE_SUBMISSION));
    }

    #[test]
    fn provider_failure_classifiers_and_lifecycle_fingerprint() {
        assert!(is_preserved_provider_failure(Some("provider_down")));
        assert!(is_preserved_provider_failure(Some("provider_http_502")));
        assert!(!is_preserved_provider_failure(Some("prompt_deadline_exceeded")));
        assert_eq!(prompt_failure_category(Some("provider_http_503"), false), PromptFailureCategory::ProviderTransport);
        assert_eq!(prompt_failure_category(Some("provider_http_429"), false), PromptFailureCategory::ProviderRejected);
        assert_eq!(prompt_failure_category(Some("agent_failed"), false), PromptFailureCategory::AgentRuntime);
        assert_eq!(prompt_failure_category(Some("anything"), true), PromptFailureCategory::Deadline);

        let a = json!({"cwd": "/w", "coordinatorSidecarSigningKey": "secret-a", "coordinatorSidecarKeyId": "k1"});
        let b = json!({"coordinatorSidecarSigningKey": "secret-b", "coordinatorSidecarKeyId": "k2", "cwd": "/w"});
        assert_eq!(lifecycle_fingerprint("session.create", &a), lifecycle_fingerprint("session.create", &b));
        assert_ne!(
            lifecycle_fingerprint("session.create", &a),
            lifecycle_fingerprint("session.create", &json!({"cwd": "/other"}))
        );
    }
}

//! 브로커 잠금 거절 코드와 경로 비노출 API 문구.
//!
//! 원본 `sdk/broker/lock-refusal.ts`의 1:1 Rust 정본이다(`c2748818ea`, `96d5ccc0dd`, `e036c5c2f4`).

use std::fmt;

/// 기존 `sdk/broker.lock`을 거절한 이유(원본 `BrokerLockRefusalCode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BrokerLockRefusalCode {
    HostUnqualified,
    ForeignHost,
    LiveOwner,
}

pub const BROKER_LOCK_REFUSAL_CODES: [BrokerLockRefusalCode; 3] = [
    BrokerLockRefusalCode::HostUnqualified,
    BrokerLockRefusalCode::ForeignHost,
    BrokerLockRefusalCode::LiveOwner,
];

/// 브로커 시작 시도의 일회용 nonce 환경 변수(원본 `GJC_SDK_BROKER_SPAWN_ATTEMPT_NONCE`).
pub const SPAWN_ATTEMPT_NONCE_ENV: &str = "GJC_SDK_BROKER_SPAWN_ATTEMPT_NONCE";
/// 잠금 거절 시 `broker.startup-exit.json`에 기록되는 사유(원본 `"startup-lock-refused"`).
pub const STARTUP_LOCK_REFUSED_REASON: &str = "startup-lock-refused";

impl BrokerLockRefusalCode {
    pub fn as_str(self) -> &'static str {
        match self {
            BrokerLockRefusalCode::HostUnqualified => "host_unqualified",
            BrokerLockRefusalCode::ForeignHost => "foreign_host",
            BrokerLockRefusalCode::LiveOwner => "live_owner",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "host_unqualified" => Some(BrokerLockRefusalCode::HostUnqualified),
            "foreign_host" => Some(BrokerLockRefusalCode::ForeignHost),
            "live_owner" => Some(BrokerLockRefusalCode::LiveOwner),
            _ => None,
        }
    }
}

/// 원본 `BrokerLockRefusedError`: 자동 회수하지 않는 운영자 조건이다.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrokerLockRefusedError {
    pub message: String,
    pub lock_path: String,
    pub code: BrokerLockRefusalCode,
    pub owner_pid: i64,
}

impl fmt::Display for BrokerLockRefusedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BrokerLockRefusedError {}

/// 원본 `brokerLockRefusalApiMessage`: 파일 경로·stderr를 노출하지 않는 API 안전 문구.
pub fn broker_lock_refusal_api_message(code: BrokerLockRefusalCode) -> &'static str {
    match code {
        BrokerLockRefusalCode::LiveOwner => "SDK broker startup refused existing lock, held by a live owner.",
        BrokerLockRefusalCode::HostUnqualified | BrokerLockRefusalCode::ForeignHost => {
            "SDK broker startup refused existing lock, held by an owner whose liveness cannot be verified."
        }
    }
}

/// MCP/ACP API 오류 문구에 정리 미검증 꼬리를 붙인다(`96d5ccc0dd`).
pub fn broker_lock_refusal_api_message_with_cleanup(code: Option<BrokerLockRefusalCode>, cleanup_unverified: bool) -> String {
    let base = match code {
        Some(code) => broker_lock_refusal_api_message(code),
        None => "SDK broker startup refused existing lock (held by an owner whose liveness cannot be verified).",
    };
    if cleanup_unverified {
        format!("{base} Spawned broker cleanup was not verified.")
    } else {
        base.to_string()
    }
}

/// 현재 프로세스 환경에서 유효한 `GJC_SDK_BROKER_SPAWN_ATTEMPT_NONCE`를 읽는다.
pub fn current_spawn_attempt_nonce() -> Option<String> {
    std::env::var(SPAWN_ATTEMPT_NONCE_ENV)
        .ok()
        .filter(|v| !v.is_empty() && v.len() <= 128 && v.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_messages_are_path_free_and_match_upstream() {
        assert_eq!(
            broker_lock_refusal_api_message(BrokerLockRefusalCode::LiveOwner),
            "SDK broker startup refused existing lock, held by a live owner."
        );
        assert_eq!(
            broker_lock_refusal_api_message(BrokerLockRefusalCode::HostUnqualified),
            "SDK broker startup refused existing lock, held by an owner whose liveness cannot be verified."
        );
        assert_eq!(
            broker_lock_refusal_api_message(BrokerLockRefusalCode::ForeignHost),
            "SDK broker startup refused existing lock, held by an owner whose liveness cannot be verified."
        );
        assert_eq!(
            broker_lock_refusal_api_message_with_cleanup(Some(BrokerLockRefusalCode::LiveOwner), true),
            "SDK broker startup refused existing lock, held by a live owner. Spawned broker cleanup was not verified."
        );
        for code in BROKER_LOCK_REFUSAL_CODES {
            assert_eq!(BrokerLockRefusalCode::parse(code.as_str()), Some(code));
        }
        assert_eq!(BrokerLockRefusalCode::parse("other"), None);
    }
}

//! 다중 세션 소유자 프로세스가 특정 세션 하나만 제자리에서 닫을 수 있게 하는 프로세스 로컬 닫기 권한 표지.
//!
//! 원본 `sdk/broker/runtime-close-capability.ts`(#8161)의 1:1 Rust 정본이다.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

struct Registry {
    minted: Option<String>,
    sessions: HashSet<String>,
}

fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        Mutex::new(Registry {
            minted: None,
            sessions: HashSet::new(),
        })
    })
}

/// 이 프로세스가 브로커가 띄운 생명주기 호스트인지(`GJC_LIFECYCLE_REQUEST_ID` 존재).
fn has_lifecycle_request() -> bool {
    std::env::var("GJC_LIFECYCLE_REQUEST_ID").ok().is_some_and(|v| !v.is_empty())
}

/// 소유자가 제자리에서 `session.close`를 처리하는 세션을 등록한다(원본 `registerOwnerRoutedSession`).
/// 생명주기 호스트는 등록하지 않는다.
pub fn register_owner_routed_session(session_id: &str) -> bool {
    if has_lifecycle_request() || session_id.is_empty() {
        return false;
    }
    if let Ok(mut guard) = registry().lock() {
        guard.sessions.insert(session_id.to_string());
        true
    } else {
        false
    }
}

/// 소유자 라우팅 세션 등록을 해제한다.
pub fn unregister_owner_routed_session(session_id: &str) {
    if let Ok(mut guard) = registry().lock() {
        guard.sessions.remove(session_id);
    }
}

/// 해당 세션이 소유자 제자리 닫기 대상인지 확인한다(원본 `isOwnerRoutedSession`).
pub fn is_owner_routed_session(session_id: &str) -> bool {
    if has_lifecycle_request() {
        return false;
    }
    registry().lock().ok().is_some_and(|g| g.sessions.contains(session_id))
}

/// 등록된 소유자 세션의 `host_registered` 색인 행에 게시할 32바이트 base64url 표지(원본 `publishableRuntimeCloseCapability`).
pub fn publishable_runtime_close_capability(session_id: &str) -> Option<String> {
    if has_lifecycle_request() {
        return None;
    }
    let mut guard = registry().lock().ok()?;
    if !guard.sessions.contains(session_id) {
        return None;
    }
    Some(guard.minted.get_or_insert_with(|| crate::rand_base64url(32)).clone())
}

/// 이미 발급된 프로세스 로컬 닫기 표지(원본 `publishedRuntimeCloseCapability`).
pub fn published_runtime_close_capability() -> Option<String> {
    if has_lifecycle_request() {
        return None;
    }
    registry().lock().ok().and_then(|g| g.minted.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_mints_once_and_unregisters_owner_routed_sessions() {
        let id = format!("owner-sess-{}", crate::rand_hex(6));
        assert!(!is_owner_routed_session(&id));
        assert!(publishable_runtime_close_capability(&id).is_none());
        assert!(register_owner_routed_session(&id));
        assert!(is_owner_routed_session(&id));
        let cap1 = publishable_runtime_close_capability(&id).unwrap();
        let cap2 = publishable_runtime_close_capability(&id).unwrap();
        assert_eq!(cap1, cap2);
        assert_eq!(published_runtime_close_capability().as_deref(), Some(cap1.as_str()));
        assert!(cap1.len() >= 40);
        unregister_owner_routed_session(&id);
        assert!(!is_owner_routed_session(&id));
        assert!(publishable_runtime_close_capability(&id).is_none());
    }
}

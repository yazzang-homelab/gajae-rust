//! 단일 소유자(single-owner) 세션 잠금 조회 추상화.
//!
//! Wave 1에서는 `gjc-session`을 수정하지 않고 `OwnershipProbe` 트레이트로 분리해 테스트하고,
//! Wave 2에서 `@session-lead`의 `gjc_session::ownership::probe_session_owner`를 직접 연결한다.

use std::path::Path;

use gjc_sdk::client_controls::SessionHolder;

/// 저장된 세션 기록 파일의 외부 점유 상태 관찰 결과.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnerProbeResult {
    /// 아무 프로세스도 세션을 점유하고 있지 않다.
    Free,
    /// 다른 프로세스가 세션을 점유하고 있다.
    Held(SessionHolder),
    /// 잠금 디렉터리·프로토콜 버전 오류 등으로 점유 여부를 확정할 수 없다.
    Uncertain(String),
}

/// 세션 파일 점유 여부를 조회하는 플러그형 프로브.
pub trait OwnershipProbe: Send + Sync + std::fmt::Debug {
    fn probe_session_owner(&self, transcript_path: &Path) -> OwnerProbeResult;
}

/// Wave 1 기본 구현(외부 점유 없음). Wave 2에서 `gjc_session::ownership` 기반 구현으로 교체한다.
#[derive(Debug, Default)]
pub struct NoopOwnershipProbe;

impl OwnershipProbe for NoopOwnershipProbe {
    fn probe_session_owner(&self, _transcript_path: &Path) -> OwnerProbeResult {
        OwnerProbeResult::Free
    }
}

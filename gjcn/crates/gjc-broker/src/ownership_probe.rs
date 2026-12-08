//! 단일 소유자(single-owner) 세션 잠금 조회 추상화 및 `gjc_session::ownership` 연동 구현.

use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use gjc_sdk::client_controls::SessionHolder;
use gjc_session::ownership::{
    SessionOwnerProbe, SessionOwnershipMode, live_session_ownership_mode, probe_session_owner as session_probe_owner,
};
use serde_json::Value;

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

/// 시험용 무동작 프로브(외부 점유 없음).
#[derive(Debug, Default)]
pub struct NoopOwnershipProbe;

impl OwnershipProbe for NoopOwnershipProbe {
    fn probe_session_owner(&self, _transcript_path: &Path) -> OwnerProbeResult {
        OwnerProbeResult::Free
    }
}

/// `gjc_session::ownership::probe_session_owner`를 호출하는 운영용 단일 소유자 프로브(원본 `foreignSessionClaim`).
#[derive(Debug, Default)]
pub struct SessionOwnershipProbe;

impl SessionOwnershipProbe {
    /// `gjc_session::ownership::SessionOwnerProbe`를 브로커 `OwnerProbeResult`로 분류한다.
    pub fn classify_probe(probe: SessionOwnerProbe) -> OwnerProbeResult {
        match probe {
            SessionOwnerProbe::Free => OwnerProbeResult::Free,
            SessionOwnerProbe::Held { self_held: true, .. } => OwnerProbeResult::Free,
            SessionOwnerProbe::Held { self_held: false, holder } => {
                let (surface, pid) = match holder {
                    Some(h) => (h.surface.as_string(), h.pid),
                    None => ("unknown".to_string(), 0),
                };
                OwnerProbeResult::Held(SessionHolder { surface, pid })
            }
            SessionOwnerProbe::Unknown { code, .. } => {
                if matches!(code.as_deref(), Some("owners_protocol_newer" | "owners_protocol_unreadable")) {
                    let msg = match code.as_deref() {
                        Some("owners_protocol_newer") => "Session ownership directory requires a newer gjc version.",
                        _ => "Session ownership protocol marker is unreadable.",
                    };
                    OwnerProbeResult::Uncertain(msg.to_string())
                } else {
                    OwnerProbeResult::Free
                }
            }
        }
    }

    fn transcript_session_id(path: &Path) -> Option<String> {
        let file = File::open(path).ok()?;
        let mut line = String::new();
        BufReader::new(file.take(1 << 20)).read_line(&mut line).ok().filter(|n| *n > 0)?;
        let header: Value = serde_json::from_str(line.trim()).ok()?;
        (header.get("type").and_then(Value::as_str) == Some("session"))
            .then(|| header.get("id").and_then(Value::as_str).map(str::to_string))
            .flatten()
    }

    pub fn probe_by_id(session_id: &str) -> OwnerProbeResult {
        if live_session_ownership_mode() == SessionOwnershipMode::Off {
            return OwnerProbeResult::Free;
        }
        let probed = if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.block_on(session_probe_owner(session_id))
        } else {
            match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt.block_on(session_probe_owner(session_id)),
                Err(err) => {
                    crate::log_warn(&format!("sdk broker: session owner probe runtime failed; continuing unheld: {err}"));
                    return OwnerProbeResult::Free;
                }
            }
        };
        match probed {
            Ok(probe) => Self::classify_probe(probe),
            Err(err) => {
                crate::log_warn(&format!("sdk broker: session owner probe failed; continuing unheld: {err}"));
                OwnerProbeResult::Free
            }
        }
    }
}

impl OwnershipProbe for SessionOwnershipProbe {
    fn probe_session_owner(&self, transcript_path: &Path) -> OwnerProbeResult {
        let Some(session_id) = Self::transcript_session_id(transcript_path) else {
            return OwnerProbeResult::Free;
        };
        Self::probe_by_id(&session_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_session::file_lock::FileLockFailure;
    use gjc_session::ownership::{SessionOwnerHolder, SessionOwnerSurface};

    #[test]
    fn classify_probe_matches_upstream_foreign_claim_semantics() {
        assert_eq!(SessionOwnershipProbe::classify_probe(SessionOwnerProbe::Free), OwnerProbeResult::Free);
        let foreign = SessionOwnerProbe::Held {
            self_held: false,
            holder: Some(SessionOwnerHolder {
                surface: SessionOwnerSurface::parse("terminal").unwrap(),
                pid: 9876,
                host: None,
                gjc_version: None,
                claimed_at: None,
            }),
        };
        assert_eq!(
            SessionOwnershipProbe::classify_probe(foreign),
            OwnerProbeResult::Held(SessionHolder { surface: "terminal".into(), pid: 9876 })
        );
        let own = SessionOwnerProbe::Held {
            self_held: true,
            holder: Some(SessionOwnerHolder {
                surface: SessionOwnerSurface::parse("sdk").unwrap(),
                pid: std::process::id(),
                host: None,
                gjc_version: None,
                claimed_at: None,
            }),
        };
        assert_eq!(SessionOwnershipProbe::classify_probe(own), OwnerProbeResult::Free);
        let newer = SessionOwnerProbe::Unknown {
            reason: FileLockFailure::Failed,
            code: Some("owners_protocol_newer".into()),
        };
        assert!(matches!(SessionOwnershipProbe::classify_probe(newer), OwnerProbeResult::Uncertain(_)));
        let unavail = SessionOwnerProbe::Unknown {
            reason: FileLockFailure::Unavailable,
            code: Some("unsupported_platform".into()),
        };
        assert_eq!(SessionOwnershipProbe::classify_probe(unavail), OwnerProbeResult::Free);
    }

    #[test]
    fn reads_session_id_and_probes_unheld_transcript_free() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sess-probe-test.jsonl");
        std::fs::write(&path, "{\"type\":\"session\",\"id\":\"sess-probe-test-free\"}\n").unwrap();
        let probe = SessionOwnershipProbe;
        assert_eq!(probe.probe_session_owner(&path), OwnerProbeResult::Free);
    }
}

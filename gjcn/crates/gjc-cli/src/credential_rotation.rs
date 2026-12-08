//! 사용 한도 뒤 저장 자격 행 회전(원본 `AgentSession.#markFailedCredential`, `session/agent-session.ts` 29226,
//! 그리고 `AuthStorage.markUsageLimitReached`, `ai/src/auth-storage.ts` 5915).
//!
//! 내용 없는 사용 한도(`quota`)·속도 제한(`rate_limit`) 실패가 나면 세션이 쓰던 저장 행을 이 모델에 대해 막고
//! (응답의 `retry-after` 또는 60초), 같은 종류의 막히지 않은 다른 행이 키를 내면 그 행으로 옮긴다.
//! 막힘은 프로세스 메모리에만 있다(`gjc_session::auth_store::mark_blocked`). 키 해석(`ModelRegistry::api_key`)이 막힌 행을 건너뛴다.
//!
//! 원본과 다른 점: OAuth 행의 사용량 보고(`#getUsageReport`)로 막힘 범위·시각을 넓히는 일은 하지 않는다(응답 힌트만 쓴다).
//! 인증 실패(`auth`)의 자격 무효화·codex 계정 모델 거절(`credential`) 갈래는 없다.

use gjc_ai::session_retry::{CredentialMark, TriggerClass};
use gjc_core::Model;
use gjc_session::auth_store;
use gjc_session::models::ModelRegistry;

/// 원본 `AuthStorage.#defaultBackoffMs`: 응답에 재시도 힌트가 없을 때의 막힘 시간.
const DEFAULT_BACKOFF_MS: u64 = 60_000;

/// 원본 OAuth 저장 공급자 이름(`resolveOAuthStorageProvider`).
fn storage_provider(provider: &str) -> &str {
    if provider == "openai-codex-device" { "openai-codex" } else { provider }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// 원본 `#markFailedCredential` + `9839141c3a` 동시성 `Retry-After` 마감 강제:
/// 같은 선택자에 아직 지나지 않은 동시성 `Retry-After` 마감이 있으면 자격 회전을 건너뛰고
/// 호출자가 다음 후보로 넘어가도록 `CredentialMark::Unchanged`를 돌려준다.
#[allow(dead_code)]
pub fn mark_failed_credential_with_concurrency_deadline(
    registry: &ModelRegistry,
    model: &Model,
    class: TriggerClass,
    retry_after_ms: Option<u64>,
    concurrency: &gjc_ai::session_retry::ConcurrencyWaitTracker,
    selector: &str,
) -> CredentialMark {
    if concurrency.is_before_retry_after_deadline(selector, now_ms()) {
        return CredentialMark::Unchanged;
    }
    mark_failed_credential(registry, model, class, retry_after_ms)
}

/// 원본 `#markFailedCredential`(사용 한도·속도 제한 갈래, 같은 턴 행 추적 없음).
pub fn mark_failed_credential(registry: &ModelRegistry, model: &Model, class: TriggerClass, retry_after_ms: Option<u64>) -> CredentialMark {
    if !matches!(class, TriggerClass::Quota | TriggerClass::RateLimit) {
        return CredentialMark::Unchanged;
    }
    let storage = storage_provider(&model.provider);
    // 고정(`--api-key`·`--credential`·models.yml 키)은 건드리지도 옮기지도 않는다. models.yml `apiKeyEnv`도 고정으로 본다
    // (원본: 보통 턴 실패에는 요청 단위 행 신원이 없다).
    let runtime_key = auth_store::runtime_key_providers().lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(storage);
    let pinned = auth_store::pins().lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains_key(storage);
    if runtime_key || pinned || registry.config_key_override(&model.provider).is_some() {
        return CredentialMark::Unchanged;
    }
    // 원본 `markUsageLimitReached`: 세션 포인터 행을 막는다. 그 행이 없으면 아무것도 막지 않는다.
    let rows: Vec<_> = registry.stored_credentials().iter().filter(|c| storage_provider(&c.provider) == storage).collect();
    let Some(failed) = auth_store::session_row(storage).and_then(|id| rows.iter().find(|c| c.id == id).copied()) else {
        return CredentialMark::Unchanged;
    };
    let kind = failed.kind.as_str();
    auth_store::mark_blocked(storage, kind, failed.id, now_ms() + retry_after_ms.unwrap_or(DEFAULT_BACKOFF_MS), Some(&model.id));
    let remaining: Vec<_> = rows.iter().filter(|c| c.kind == kind && c.id != failed.id && auth_store::blocked_until(storage, kind, c.id, Some(&model.id)).is_none()).collect();
    if remaining.is_empty() {
        return CredentialMark::Exhausted(earliest_unblock(registry, storage, kind));
    }
    for peer in remaining {
        if registry.stored_row_key(peer).is_some() {
            auth_store::record_session_row(storage, peer.id);
            return CredentialMark::Rotated;
        }
    }
    CredentialMark::Exhausted(earliest_unblock(registry, storage, kind))
}

/// 원본 `getEarliestUnblockAt(provider, sessionId)`: 세션 자격 종류의 행들 가운데 가장 먼저 풀리는 막힘(모델을 가리지 않는다).
fn earliest_unblock(registry: &ModelRegistry, storage: &str, kind: &str) -> Option<u64> {
    registry
        .stored_credentials()
        .iter()
        .filter(|c| storage_provider(&c.provider) == storage && c.kind == kind)
        .filter_map(|c| auth_store::blocked_until(storage, kind, c.id, None))
        .min()
}

/// 원본 `#rotateCompactionCredentialAfterUsageLimit`(`agent-session.ts` 26820): 자동 압축 요약이 사용 한도에 걸리면
/// 그 키를 낸 저장 행들을 이 후보 모델에 대해 막고, 같은 종류의 막히지 않은 다른 행 가운데 다른 키를 내는 첫 행으로 옮긴다.
/// 세션 모델과 공급자가 다른 후보, 고정 자격(`--api-key`·`--credential`·models.yml에 값으로 적은 키)은 옮기지 않는다.
/// `failed_rows`는 이번 압축에서 이미 막은 행(원본 `usageLimitedRowIds`)이다.
pub fn rotate_compaction_credential(
    registry: &ModelRegistry,
    session_provider: &str,
    candidate: &Model,
    api_key: &str,
    retry_after_ms: Option<u64>,
    failed_rows: &mut std::collections::HashSet<i64>,
) -> Option<String> {
    rotate_compaction_credential_with_id(registry, session_provider, candidate, api_key, retry_after_ms, failed_rows).map(|(key, _)| key)
}

/// `#8100` 행 id까지 함께 돌려주는 압축 자격 회전 변형.
#[allow(dead_code)]
pub fn rotate_compaction_credential_with_id(
    registry: &ModelRegistry,
    session_provider: &str,
    candidate: &Model,
    api_key: &str,
    retry_after_ms: Option<u64>,
    failed_rows: &mut std::collections::HashSet<i64>,
) -> Option<(String, i64)> {
    if candidate.provider != session_provider {
        return None;
    }
    let storage = storage_provider(&candidate.provider);
    let runtime_key = auth_store::runtime_key_providers().lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(storage);
    let pinned = auth_store::pins().lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains_key(storage);
    // 원본 `hasLiteralConfigApiKey`: 환경 변수에서 온 models.yml 키는 고정이 아니다.
    if runtime_key || pinned || registry.config_key_override(&candidate.provider) == Some(false) {
        return None;
    }
    let rows: Vec<_> = registry.stored_credentials().iter().filter(|c| storage_provider(&c.provider) == storage).collect();
    // 원본 `getCredentialRowIdsMatchingApiKey`(+ 해석에 쓴 행): 실패한 키를 내는 행들.
    let mut matching: Vec<i64> = rows.iter().filter(|c| registry.stored_row_key(c).as_deref() == Some(api_key)).map(|c| c.id).collect();
    if let Some(session) = auth_store::session_row(storage)
        && rows.iter().any(|c| c.id == session && registry.stored_row_key(c).as_deref() == Some(api_key))
        && !matching.contains(&session)
    {
        matching.insert(0, session);
    }
    let kind = rows.iter().find(|c| matching.contains(&c.id))?.kind.clone();
    let until = now_ms() + retry_after_ms.unwrap_or(DEFAULT_BACKOFF_MS);
    for id in &matching {
        if failed_rows.insert(*id) {
            auth_store::mark_blocked(storage, &kind, *id, until, Some(&candidate.id));
        }
    }
    for peer in rows.iter().filter(|c| c.kind == kind) {
        if failed_rows.contains(&peer.id) || auth_store::blocked_until(storage, &kind, peer.id, Some(&candidate.id)).is_some() {
            continue;
        }
        let Some(key) = registry.stored_row_key(peer) else { continue };
        // 원본은 행 선택자로 키를 풀며 그 행을 세션 포인터로 남긴다.
        auth_store::record_session_row(storage, peer.id);
        if key == api_key {
            failed_rows.insert(peer.id);
            auth_store::mark_blocked(storage, &kind, peer.id, until, Some(&candidate.id));
            continue;
        }
        return Some((key, peer.id));
    }
    None
}

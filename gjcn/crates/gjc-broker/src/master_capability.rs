//! 마스터 권한 검증. 원본 `sdk/broker/master-capability.ts`의 `createMasterCapabilityVerifier`.
//!
//! `session.spawn`·`task.dag`는 색인에서 "유효한 마스터 호스트 행"을 정확히 하나 찾고, 그 호스트 endpoint에 붙어 `master_capability_verify`
//! (nonce·attestationEpoch·capability) 프레임을 보내 `ok`를 받아야만 허용된다. 권한 값은 마스터 호스트의 메모리에만 있고 브로커는 쓰고 버린다.
//! 색인을 검사 앞뒤로 다시 읽어 그 사이에 호스트가 바뀌지 않았음도 확인한다(원본 `sameAttachment`).
//!
//! 원본과 같이 모든 실패는 `allowed:false` 하나로 합친다(이유를 응답에 싣지 않는다).

use std::path::Path;
use std::time::{Duration, Instant};

use gjc_sdk::{Client, Endpoint};
use gjc_sdk_state::index::{IndexedSession, SessionIndex};
use serde_json::{Value, json};

use crate::ops_endpoint::read_endpoint_file;
use crate::Broker;

const VERIFY_TIMEOUT: Duration = Duration::from_millis(2_000);

impl Broker {
    /// identity별 색인 행(원본 `index.refresh()` + `listSessionIdentities()`). 블로킹.
    pub(crate) fn index_identities_blocking(&self) -> Result<Vec<IndexedSession>, String> {
        let mut guard = self.query.index.lock().map_err(|_| "index mutex poisoned".to_string())?;
        if guard.is_none() {
            *guard = Some(SessionIndex::new(&self.settings.agent_dir)?);
        }
        let index = guard.as_mut().ok_or("index missing")?;
        index.replay()?;
        Ok(index.list_session_identities(None))
    }
}

fn process_identity(row: &IndexedSession) -> Option<&str> {
    row.host_incarnation.as_ref().or(row.process_incarnation.as_ref()).and_then(Value::as_str)
}

fn attestation(row: &IndexedSession) -> Option<&serde_json::Map<String, Value>> {
    row.master_role.as_ref().and_then(Value::as_object)
}

fn matches_attestation(left: &serde_json::Map<String, Value>, right: &serde_json::Map<String, Value>) -> bool {
    ["version", "ownerSessionId", "launchPid", "launchProcessIncarnation", "role", "attestationEpoch"].iter().all(|key| left.get(*key) == right.get(*key))
}

/// 원본 `isEffectiveMasterHost`.
fn is_effective_master_host(row: &IndexedSession, owner: &str, epoch: &str) -> bool {
    let Some(a) = attestation(row) else { return false };
    row.endpoint_generation > 0.0
        && row.live
        && !row.terminal
        && !row.terminal_uncertain
        && !row.ambiguous
        && a.get("version") == Some(&json!(2))
        && a.get("role").and_then(Value::as_str) == Some("master")
        && a.get("ownerSessionId").and_then(Value::as_str) == Some(owner)
        && a.get("attestationEpoch").and_then(Value::as_str) == Some(epoch)
        && a.get("launchPid").and_then(Value::as_f64) == Some(row.pid)
        && a.get("launchProcessIncarnation").and_then(Value::as_str) == process_identity(row)
}

/// 원본 `sameAttachment`.
fn same_attachment(left: &IndexedSession, right: &IndexedSession) -> bool {
    left.session_id == right.session_id
        && left.endpoint_generation == right.endpoint_generation
        && left.pid == right.pid
        && left.endpoint_mtime_ms == right.endpoint_mtime_ms
        && left.endpoint_file_id == right.endpoint_file_id
        && left.host_incarnation == right.host_incarnation
        && left.process_incarnation == right.process_incarnation
        && left.index_seq == right.index_seq
        && attestation(left).zip(attestation(right)).is_some_and(|(l, r)| matches_attestation(l, r))
}

/// 원본 `adoptedDirectAttestation`: 같은 세션의 직접 행(endpointGeneration 0)이 같은 증명을 갖고 있어야 한다.
fn adopted_direct_attestation(rows: &[IndexedSession], effective: &IndexedSession) -> bool {
    let Some(role) = attestation(effective) else { return false };
    rows.iter().any(|row| {
        row.session_id == effective.session_id
            && row.endpoint_generation == 0.0
            && role.get("launchPid").and_then(Value::as_f64) == Some(row.pid)
            && role.get("launchProcessIncarnation").and_then(Value::as_str) == process_identity(row)
            && attestation(row).is_some_and(|direct| matches_attestation(direct, role))
    })
}

/// 원본 `readEndpoint`: 색인 행이 가리키는 endpoint 파일을 읽어 행과 대조한다. 어긋나면 `None`.
pub(crate) fn read_row_endpoint(row: &IndexedSession) -> Option<Endpoint> {
    let mtime = row.endpoint_mtime_ms.as_ref().and_then(Value::as_f64)?;
    let file_id = row.endpoint_file_id.as_ref().and_then(Value::as_str)?;
    let state_root = row.locator.get("stateRoot").and_then(Value::as_str)?;
    let file = read_endpoint_file(&Path::new(state_root).join("sdk").join(format!("{}.json", row.session_id)))?;
    let endpoint: Value = serde_json::from_str(&file.source).ok()?;
    if endpoint.get("sessionId").and_then(Value::as_str) != Some(row.session_id.as_str())
        || endpoint.get("pid").and_then(Value::as_f64) != Some(row.pid)
        || format!("{}:{}", file.dev, file.ino) != file_id
        || (file.mtime_ms - mtime).abs() > 0.001
    {
        return None;
    }
    let url = endpoint.get("url").and_then(Value::as_str)?;
    if !(url.starts_with("ws://") || url.starts_with("wss://")) {
        return None;
    }
    Endpoint::from_value(&endpoint).ok()
}

/// 호스트에 붙어 `master_capability_verify`를 보내고 결과를 기다린다(블로킹, 전체 2초).
fn verify_over_attachment(endpoint: &Endpoint, nonce: &str, epoch: &str, capability: &str) -> bool {
    let deadline = Instant::now() + VERIFY_TIMEOUT;
    let Ok(mut client) = Client::connect(endpoint, &[], VERIFY_TIMEOUT) else { return false };
    let frame = json!({"type": "master_capability_verify", "id": nonce, "nonce": nonce, "attestationEpoch": epoch, "capability": capability});
    if client.send_raw(&frame).is_err() {
        return false;
    }
    let allowed = loop {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else { break false };
        let Ok(reply) = client.next_frame(left) else { break false };
        if reply.get("type").and_then(Value::as_str) != Some("master_capability_verify_result") {
            continue;
        }
        break reply.get("id").and_then(Value::as_str) == Some(nonce) && reply.get("ok") == Some(&Value::Bool(true)) && reply.get("nonce").and_then(Value::as_str) == Some(nonce) && reply.get("attestationEpoch").and_then(Value::as_str) == Some(epoch);
    };
    client.close();
    allowed
}

/// 원본 `verifyMasterCapability`. 블로킹이므로 호출자는 `spawn_blocking`으로 부른다.
pub(crate) fn verify_blocking(broker: &Broker, owner: &str, capability: &str, epoch: &str) -> bool {
    let Ok(rows) = broker.index_identities_blocking() else { return false };
    let effective: Vec<&IndexedSession> = rows.iter().filter(|row| is_effective_master_host(row, owner, epoch)).collect();
    let [attachment] = effective.as_slice() else { return false };
    if !adopted_direct_attestation(&rows, attachment) {
        return false;
    }
    let Some(endpoint) = read_row_endpoint(attachment) else { return false };
    let still_current = |broker: &Broker| broker.index_identities_blocking().ok().is_some_and(|now| now.iter().find(|row| same_attachment(attachment, row)).is_some_and(|row| is_effective_master_host(row, owner, epoch)));
    if !still_current(broker) {
        return false;
    }
    // 원본 `randomBytes(32).toString("base64url")`.
    let nonce = crate::rand_base64url(32);
    let allowed = verify_over_attachment(&endpoint, &nonce, epoch, capability);
    allowed && still_current(broker)
}

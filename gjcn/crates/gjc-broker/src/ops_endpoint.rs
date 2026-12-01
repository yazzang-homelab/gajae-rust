//! `session.get_endpoint`. 원본 `Broker.#endpoint`(5065-5088), `#readEndpoint`(5123-5157), `expectedEndpointAuthority`·`matchesEndpointAuthority`
//! ·`sameEndpointRecord`(1043-1080)와 `endpoint-authority.ts`(`endpointIncarnation`·`readEndpointFile`·`matchesIndexedEndpointFile`).
//!
//! 색인에 없으면 `resource_gone`, 권한(세대·incarnation)이 다르면 `endpoint_stale`, 살아 있지 않으면 `resource_gone`이다.
//! endpoint 파일은 이름이 아니라 열린 기술자 하나로 읽는다(링크·다중 링크·큰 파일·읽는 동안 바뀐 파일은 거절).

use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::Arc;

use gjc_sdk_state::index::{IndexedSession, js_integer};
use gjc_sdk_state::js::js_json;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::git::resolve;
use crate::{Broker, error_reply, hex, ok_reply};

/// endpoint 파일 최대 크기(원본 `MAX_ENDPOINT_BYTES`).
const MAX_ENDPOINT_BYTES: u64 = 4_096;

/// 원본 `isCanonicalSessionId`: `^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$`.
pub(crate) fn is_canonical_session_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty() && bytes.len() <= 128 && bytes[0].is_ascii_alphanumeric() && bytes[1..].iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// 클라이언트가 기대하는 endpoint 신원(원본 `EndpointAuthority`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct EndpointAuthority {
    pub generation: Option<u64>,
    pub incarnation: Option<String>,
}

/// 원본 `expectedEndpointAuthority`. 검사 순서와 문구는 원본과 같다.
pub(crate) fn expected_authority(input: &Map<String, Value>) -> Result<EndpointAuthority, Map<String, Value>> {
    let generation = match input.get("endpointGeneration") {
        None => None,
        Some(Value::Number(n)) => match n.as_u64().or_else(|| n.as_f64().filter(|f| f.fract() == 0.0 && *f > 0.0 && *f <= 9_007_199_254_740_991.0).map(|f| f as u64)) {
            Some(g) if g > 0 && g <= 9_007_199_254_740_991 => Some(g),
            _ => return Err(error_reply("invalid_input", "endpointGeneration must be a positive safe integer")),
        },
        Some(_) => return Err(error_reply("invalid_input", "endpointGeneration must be a positive safe integer")),
    };
    let incarnation = match input.get("endpointIncarnation") {
        None => None,
        Some(Value::String(s)) if s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) => Some(s.clone()),
        Some(_) => return Err(error_reply("invalid_input", "endpointIncarnation must be a SHA-256 hash")),
    };
    if incarnation.is_some() && generation.is_none() {
        return Err(error_reply("invalid_input", "endpointIncarnation requires endpointGeneration"));
    }
    Ok(EndpointAuthority { generation, incarnation })
}

fn safe_positive(value: f64) -> bool {
    value.is_finite() && value.fract() == 0.0 && value > 0.0 && value <= 9_007_199_254_740_991.0
}

/// JS `Math.round`: 반올림(0.5는 위로).
fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

/// 원본 `endpointIncarnation`: 한 endpoint 세대의 불투명 권한값. 세대·pid·mtime이 온전하지 않으면 `None`.
pub(crate) fn endpoint_incarnation(record: &IndexedSession) -> Option<String> {
    let mtime = record.endpoint_mtime_ms.as_ref().and_then(Value::as_f64)?;
    if !safe_positive(record.endpoint_generation) || !safe_positive(record.pid) || !mtime.is_finite() || mtime <= 0.0 {
        return None;
    }
    let mut body = Map::new();
    body.insert("endpointGeneration".into(), js_integer(record.endpoint_generation));
    // 파일 시스템 mtime은 밀리초 정밀도라 두 stat 표기가 부동소수점 한 칸 어긋날 수 있다(#5376). 반올림해 같은 파일이 같은 해시가 되게 한다.
    body.insert("endpointMtimeMs".into(), js_integer(js_round(mtime)));
    if let Some(id) = &record.endpoint_file_id {
        body.insert("endpointFileId".into(), id.clone());
    }
    body.insert("pid".into(), js_integer(record.pid));
    body.insert("sessionId".into(), json!(record.session_id));
    Some(hex(&Sha256::digest(js_json(&Value::Object(body), None).as_bytes())))
}

/// 원본 `matchesEndpointAuthority`.
pub(crate) fn matches_authority(record: &IndexedSession, authority: &EndpointAuthority) -> bool {
    authority.generation.is_none_or(|g| g as f64 == record.endpoint_generation) && authority.incarnation.as_ref().is_none_or(|i| endpoint_incarnation(record).as_ref() == Some(i))
}

fn locator_path(record: &IndexedSession, key: &str) -> String {
    record.locator.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
}

fn same_path(a: &str, b: &str) -> bool {
    resolve(Path::new(a)) == resolve(Path::new(b))
}

/// 원본 `sameEndpointRecord`: 색인의 현재 행이 처음 본 행과 같은 endpoint 세대인가.
pub(crate) fn same_endpoint_record(expected: &IndexedSession, current: &IndexedSession) -> bool {
    let num = |v: &Option<Value>| v.as_ref().and_then(Value::as_f64);
    current.live
        && !current.ambiguous
        && current.endpoint_generation == expected.endpoint_generation
        && current.pid == expected.pid
        && num(&current.endpoint_mtime_ms) == num(&expected.endpoint_mtime_ms)
        && (expected.endpoint_file_id.is_none() || current.endpoint_file_id == expected.endpoint_file_id)
        && (expected.process_incarnation.is_none() || current.process_incarnation == expected.process_incarnation)
        && (expected.host_incarnation.is_none() || current.host_incarnation == expected.host_incarnation)
        && same_path(&locator_path(current, "cwd"), &locator_path(expected, "cwd"))
        && same_path(&locator_path(current, "stateRoot"), &locator_path(expected, "stateRoot"))
}

/// 원본 `readEndpointFile`이 돌려주는 것.
pub(crate) struct EndpointFile {
    pub source: String,
    pub dev: u64,
    pub ino: u64,
    pub mtime_ms: f64,
}

/// 원본 `readEndpointFile`: 따라가지 않는 열기, 일반 파일·단일 링크·4096바이트 이하, 읽는 동안 신원이 같아야 한다.
pub(crate) fn read_endpoint_file(path: &Path) -> Option<EndpointFile> {
    let mut file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).ok()?;
    let before = file.metadata().ok()?;
    if !before.is_file() || before.nlink() != 1 || before.len() > MAX_ENDPOINT_BYTES {
        return None;
    }
    let mut bytes = vec![0u8; before.len() as usize];
    file.read_exact(&mut bytes).ok()?;
    let after = file.metadata().ok()?;
    let mtime_ns = |m: &std::fs::Metadata| i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec());
    if before.dev() != after.dev() || before.ino() != after.ino() || before.nlink() != after.nlink() || before.len() != after.len() || mtime_ns(&before) != mtime_ns(&after) {
        return None;
    }
    Some(EndpointFile { source: String::from_utf8_lossy(&bytes).into_owned(), dev: before.dev(), ino: before.ino(), mtime_ms: mtime_ns(&before) as f64 / 1_000_000.0 })
}

/// 원본 `matchesIndexedEndpointFile`.
pub(crate) fn matches_indexed_file(file: &EndpointFile, record: &IndexedSession) -> bool {
    let Some(mtime) = record.endpoint_mtime_ms.as_ref().and_then(Value::as_f64).filter(|m| m.is_finite()) else { return false };
    (file.mtime_ms - mtime).abs() <= 0.001 && record.endpoint_file_id.as_ref().is_none_or(|id| id.as_str() == Some(format!("{}:{}", file.dev, file.ino).as_str()))
}

/// 원본 `#readEndpoint`: 색인 행이 가리키는 endpoint 파일을 읽어 행과 대조한다(블로킹).
pub(crate) fn read_endpoint_blocking(broker: &Broker, record: &IndexedSession, authority: &EndpointAuthority) -> Map<String, Value> {
    if !is_canonical_session_id(&record.session_id) {
        return error_reply("invalid_input", "indexed sessionId is not a canonical safe identifier");
    }
    let path = Path::new(&locator_path(record, "stateRoot")).join("sdk").join(format!("{}.json", record.session_id));
    let Some(file) = read_endpoint_file(&path) else {
        return match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => error_reply("resource_gone", "session endpoint record is gone"),
            _ => error_reply("endpoint_stale", "session endpoint is stale"),
        };
    };
    let Ok(Value::Object(endpoint)) = serde_json::from_str::<Value>(&file.source) else { return error_reply("endpoint_stale", "session endpoint is stale") };
    if endpoint.get("sessionId").and_then(Value::as_str) != Some(record.session_id.as_str())
        || endpoint.get("pid").and_then(Value::as_f64) != Some(record.pid)
        || endpoint.get("stale") == Some(&Value::Bool(true))
        || !matches_indexed_file(&file, record)
    {
        return error_reply("endpoint_stale", "session endpoint is stale");
    }
    let current = broker.index_list_blocking(true).ok().and_then(|list| list.sessions.into_iter().find(|s| s.session_id == record.session_id));
    match current {
        Some(current) if same_endpoint_record(record, &current) && matches_authority(&current, authority) => ok_reply(Value::Object(endpoint)),
        _ => error_reply("endpoint_stale", "session endpoint is stale"),
    }
}

/// `session.get_endpoint`(원본 `#endpoint`).
pub(crate) async fn get_endpoint(broker: &Arc<Broker>, input: &Map<String, Value>) -> Map<String, Value> {
    let Some(session_id) = input.get("sessionId").and_then(Value::as_str).filter(|id| is_canonical_session_id(id)).map(str::to_string) else {
        return error_reply("invalid_input", "sessionId must be a canonical safe identifier");
    };
    let authority = match expected_authority(input) {
        Ok(authority) => authority,
        Err(reply) => return reply,
    };
    let me = Arc::clone(broker);
    tokio::task::spawn_blocking(move || {
        let find = |me: &Broker| me.index_list_blocking(true).map(|list| list.sessions.into_iter().find(|s| s.session_id == session_id));
        let Ok(mut record) = find(&me) else { return error_reply("unavailable", "session index is unavailable") };
        if record.as_ref().is_some_and(|r| !r.live && !r.terminal && !r.terminal_uncertain && !r.ambiguous) {
            // 살아 있는 호스트인데 하트비트가 낡았을 수 있다: 한 번 체크포인트하고 다시 본다.
            let _ = me.checkpoint_heartbeats_blocking();
            match find(&me) {
                Ok(again) => record = again,
                Err(_) => return error_reply("unavailable", "session index is unavailable"),
            }
        }
        let Some(record) = record else { return error_reply("resource_gone", "session is not indexed") };
        if record.ambiguous {
            return error_reply("resource_gone", "session endpoint record is gone");
        }
        if !matches_authority(&record, &authority) {
            return error_reply("endpoint_stale", "session endpoint is stale");
        }
        if !record.live {
            return error_reply("resource_gone", "session endpoint record is gone");
        }
        read_endpoint_blocking(&me, &record, &authority)
    })
    .await
    .unwrap_or_else(|_| error_reply("unavailable", "session endpoint lookup failed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn canonical_session_ids() {
        assert!(is_canonical_session_id("a"));
        assert!(is_canonical_session_id("0a.b_c-d"));
        assert!(!is_canonical_session_id(""));
        assert!(!is_canonical_session_id("-a"));
        assert!(!is_canonical_session_id("a/b"));
        assert!(!is_canonical_session_id(&"a".repeat(129)));
        assert!(is_canonical_session_id(&"a".repeat(128)));
    }

    #[test]
    fn authority_validation_order_and_messages() {
        let hash = "a".repeat(64);
        assert_eq!(expected_authority(&input(json!({}))).unwrap(), EndpointAuthority::default());
        let ok = expected_authority(&input(json!({"endpointGeneration": 3, "endpointIncarnation": hash}))).unwrap();
        assert_eq!((ok.generation, ok.incarnation.as_deref()), (Some(3), Some(hash.as_str())));
        let message = |v: Value| expected_authority(&input(v)).unwrap_err()["error"]["message"].as_str().unwrap().to_string();
        assert_eq!(message(json!({"endpointGeneration": 0})), "endpointGeneration must be a positive safe integer");
        assert_eq!(message(json!({"endpointGeneration": 1.5})), "endpointGeneration must be a positive safe integer");
        assert_eq!(message(json!({"endpointGeneration": "1"})), "endpointGeneration must be a positive safe integer");
        assert_eq!(message(json!({"endpointGeneration": null})), "endpointGeneration must be a positive safe integer");
        assert_eq!(message(json!({"endpointGeneration": 1, "endpointIncarnation": "ABC"})), "endpointIncarnation must be a SHA-256 hash");
        assert_eq!(message(json!({"endpointIncarnation": "a".repeat(64)})), "endpointIncarnation requires endpointGeneration");
    }

    #[test]
    fn incarnation_is_a_stable_hash_of_the_endpoint_identity() {
        let mut row = crate::ops_list::tests_row("s1");
        let first = endpoint_incarnation(&row).unwrap();
        assert_eq!(first.len(), 64);
        // 같은 밀리초 안의 부동소수점 한 칸 차이는 같은 해시다.
        row.endpoint_mtime_ms = Some(json!(f64::from_bits(1_700_000_000_123.0_f64.to_bits() + 1)));
        assert_eq!(endpoint_incarnation(&row).unwrap(), first);
        row.endpoint_mtime_ms = Some(json!(1_700_000_000_124.0));
        assert_ne!(endpoint_incarnation(&row).unwrap(), first);
        row.endpoint_generation = 0.0;
        assert!(endpoint_incarnation(&row).is_none());
    }
}

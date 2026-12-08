//! 수명 주기 시작 실패 영수증(원본 `sdk/broker/lifecycle.ts`의 `LifecycleFailureArtifact`·`writeSessionLifecycleFailure`·
//! `readLifecycleFailureArtifact`·`exactCleanupProof`와 응답 조립 9072-9241).
//!
//! 호스트는 시작에 실패하면 `<stateRoot>/sdk/<id>.lifecycle.failure.<effectMarker>.json`에 정규 JSON 한 덩어리를 남긴다.
//! 브로커는 자식이 준비 전에 끝나면 이 파일을 읽어 효과 표지(pid·표지·incarnation)와 맞는지 확인하고,
//! 프로세스·endpoint·색인 등록이 모두 사라졌음을 확인한 뒤 `startupFailure`·`durableEffects`가 붙은 실패 응답을 만든다.
//!
//! 이식 범위: 원본의 단계적 게시(불완전 롤백으로 올린 뒤 `.promoting` 울타리를 거쳐 완전본으로 승격)는 충돌 중 복구용이다.
//! 이 구현의 호스트는 완전본을 임시 파일에 쓰고 하드 링크로 한 번에 게시한 뒤 임시 이름을 지운다(nlink 1). 원본 브로커도 울타리가 없는
//! 완전본은 그대로 받는다. 원본 장부의 `cleanup_pending` 중간 단계는 옮기지 않았다.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::ledger::canonical_json;

/// 원본 `MAX_LIFECYCLE_METADATA_BYTES`와 읽기 한도.
const MAX_BYTES: usize = 4096;
const MAX_MESSAGE_BYTES: usize = 512;
/// 다른 프로세스가 세션을 점유해 시작이 거절됐을 때 호스트가 남기는 실패 코드(원본 `SDK_STARTUP_SESSION_HELD_CODE`).
pub const SDK_STARTUP_SESSION_HELD_CODE: &str = "session_held";

pub fn failure_path(state_root: &Path, id: &str, effect_marker: &str) -> PathBuf {
    state_root.join("sdk").join(format!("{id}.lifecycle.failure.{effect_marker}.json"))
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// 원본 `SdkStartupRollbackResult`. 준비 전에 실패해 endpoint가 없으면 `endpointGeneration`은 `null`.
pub fn complete_rollback(endpoint_generation: Option<u64>) -> Value {
    json!({"endpointGeneration": endpoint_generation, "fenced": true, "runtimeRemoved": true, "hostStopped": true, "brokerRegistrationReleased": true})
}

/// 원본 `isRollbackResult`.
fn is_rollback(value: &Value) -> bool {
    let Some(o) = value.as_object() else { return false };
    o.len() == 5
        && match o.get("endpointGeneration") {
            Some(Value::Null) => true,
            Some(Value::Number(n)) => n.as_u64().is_some_and(|g| g > 0 && g <= 9_007_199_254_740_991),
            _ => false,
        }
        && ["fenced", "runtimeRemoved", "hostStopped", "brokerRegistrationReleased"].iter().all(|k| o.get(*k).is_some_and(Value::is_boolean))
}

fn rollback_complete(value: &Value) -> bool {
    ["fenced", "runtimeRemoved", "hostStopped", "brokerRegistrationReleased"].iter().all(|k| value.get(*k) == Some(&Value::Bool(true)))
}

/// 원본 `isLifecycleTranscriptEvidence`: 내용 다이제스트가 신원의 `sha256`과 같아야 한다.
fn is_transcript(value: &Value) -> bool {
    let Some(o) = value.as_object() else { return false };
    let digest = o.get("digest").and_then(Value::as_str);
    o.len() == 2 && digest.is_some_and(|d| d.len() == 64 && d.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))) && o.get("identity").and_then(|i| i.get("sha256")).and_then(Value::as_str) == digest
}

const REASONS: [&str; 7] = ["disabled", "ineligible", "factory_absent", "runner_absent", "admission_timeout", "pending", "failed"];

/// 원본 `isSdkStartupFailure`(`code`·`details`가 있으면 프로필 오류 또는 `session_held` 모양이어야 한다).
fn is_failure(o: &Map<String, Value>) -> bool {
    let phase_ok = matches!(o.get("phase").and_then(Value::as_str), Some("registration" | "startup"));
    let reason_ok = o.get("reason").and_then(Value::as_str).is_some_and(|r| REASONS.contains(&r));
    let message_ok = o.get("message").and_then(Value::as_str).is_some_and(|m| !m.is_empty() && m.len() <= MAX_MESSAGE_BYTES);
    let code_ok = match (o.get("code"), o.get("details")) {
        (None, None) => true,
        (Some(Value::String(code)), Some(Value::Object(details))) => match code.as_str() {
            "unknown_model_profile" | "model_profile_registry_error" => true,
            SDK_STARTUP_SESSION_HELD_CODE => {
                details.is_empty()
                    || (details.len() == 1
                        && details
                            .get("holder")
                            .is_some_and(|h| gjc_sdk::client_controls::SessionHolder::from_value(h).is_some()))
            }
            _ => false,
        },
        _ => false,
    };
    phase_ok && reason_ok && message_ok && code_ok
}

/// 원본 `isLifecycleFailureArtifact`.
fn is_artifact(value: &Value) -> bool {
    let Some(o) = value.as_object() else { return false };
    let marker_ok = o.get("pid").and_then(Value::as_u64).is_some_and(|p| p > 0) && o.get("effectMarker").and_then(Value::as_str).is_some_and(|m| !m.is_empty()) && o.get("incarnation").and_then(Value::as_str).is_some_and(|i| !i.is_empty());
    let expected_len = 7 + if o.contains_key("code") { 2 } else { 0 } + usize::from(o.contains_key("transcript"));
    marker_ok && o.len() == expected_len && is_failure(o) && o.get("rollback").is_some_and(is_rollback) && o.get("transcript").is_none_or(is_transcript)
}

/// 호스트 쪽: 시작 실패 문구를 원본 계약(비지 않고 512바이트 이하)에 맞춘다. 터미널 색과 `Error: ` 머리는 뗀다.
pub fn normalize_message(raw: &str) -> String {
    // SGR 색 지정(`ESC [ 숫자;… m`)만 뗀다.
    let mut plain = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            while chars.next_if(|n| n.is_ascii_digit() || *n == ';').is_some() {}
            chars.next_if_eq(&'m');
            continue;
        }
        plain.push(c);
    }
    let trimmed = plain.trim();
    let mut message = trimmed.strip_prefix("Error: ").unwrap_or(trimmed).trim().to_string();
    if message.is_empty() {
        message = "SDK startup failed.".into();
    }
    while message.len() > MAX_MESSAGE_BYTES {
        message.pop();
    }
    message
}

/// 원본 `disposeAndCapture`의 기록 증거: 내용 SHA-256과 파일 신원(dev·ino·size·mtimeMs·mtimeNs·sha256).
pub fn transcript_evidence(path: &Path) -> Option<Value> {
    use std::os::unix::fs::MetadataExt;
    let bytes = std::fs::read(path).ok()?;
    let meta = std::fs::metadata(path).ok()?;
    let digest = sha256_hex(&bytes);
    let mtime_ns = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
    // 원본은 `fs.stat(…, {bigint: true})`라 `mtimeMs`가 정수 밀리초(내림)다(실측: identityDigest가 정수일 때만 맞는다).
    let mtime_ms = mtime_ns.div_euclid(1_000_000) as i64;
    Some(json!({"digest": digest, "identity": {"dev": meta.dev().to_string(), "ino": meta.ino().to_string(), "size": meta.size(), "mtimeMs": mtime_ms, "mtimeNs": mtime_ns.to_string(), "sha256": digest}}))
}

/// 호스트 쪽(원본 `writeSessionLifecycleFailure`): 영수증을 임시 파일에 쓰고 동기화한 뒤 하드 링크로 게시하고 임시 이름을 지운다.
/// 이미 같은 바이트가 있으면 성공으로 본다. 다른 내용이 있으면 덮지 않는다.
#[allow(clippy::too_many_arguments)]
pub fn write(state_root: &Path, id: &str, effect_marker: &str, pid: u32, incarnation: &str, reason: &str, message: &str, endpoint_generation: Option<u64>, transcript: Option<Value>) -> Result<(), String> {
    write_with_code(state_root, id, effect_marker, pid, incarnation, reason, message, None, None, endpoint_generation, transcript)
}

/// 구조화 코드(`unknown_model_profile`, `model_profile_registry_error`, `session_held`)와 `details`를 함께 기록한다.
#[allow(clippy::too_many_arguments)]
pub fn write_with_code(
    state_root: &Path,
    id: &str,
    effect_marker: &str,
    pid: u32,
    incarnation: &str,
    reason: &str,
    message: &str,
    code: Option<&str>,
    details: Option<Value>,
    endpoint_generation: Option<u64>,
    transcript: Option<Value>,
) -> Result<(), String> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut artifact = json!({
        "pid": pid,
        "effectMarker": effect_marker,
        "incarnation": incarnation,
        "phase": "startup",
        "reason": reason,
        "message": normalize_message(message),
        "rollback": complete_rollback(endpoint_generation),
    });
    if let (Some(code), Some(details), Some(o)) = (code, details, artifact.as_object_mut()) {
        o.insert("code".into(), Value::String(code.to_string()));
        o.insert("details".into(), details);
    }
    if let (Some(transcript), Some(o)) = (transcript, artifact.as_object_mut()) {
        o.insert("transcript".into(), transcript);
    }
    if !is_artifact(&artifact) {
        return Err("Lifecycle startup failure does not satisfy the canonical failure contract.".into());
    }
    let bytes = canonical_json(&artifact);
    if bytes.len() > MAX_BYTES {
        return Err("Lifecycle startup failure exceeds the metadata size ceiling.".into());
    }
    let directory = state_root.join("sdk");
    std::fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
    let _ = std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700));
    let target = failure_path(state_root, id, effect_marker);
    let temporary = directory.join(format!(".{id}.lifecycle.failure.{effect_marker}.{}.tmp", crate::ops_lifecycle::uuid_v4()));
    let staged = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary)?;
        file.write_all(bytes.as_bytes())?;
        file.sync_all()
    })();
    let published = staged.and_then(|()| std::fs::hard_link(&temporary, &target));
    let _ = std::fs::remove_file(&temporary);
    match published {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            if std::fs::read(&target).ok().as_deref() != Some(bytes.as_bytes()) {
                return Err("A different lifecycle failure receipt already exists.".into());
            }
        }
        Err(e) => return Err(e.to_string()),
    }
    if let Ok(dir) = std::fs::File::open(&directory) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// 브로커가 읽어 확인한 영수증.
pub struct Evidence {
    pub artifact: Map<String, Value>,
    pub digest: String,
    pub path: PathBuf,
}

/// 브로커 쪽(원본 `readLifecycleFailureArtifact`): 따라가지 않는 열기, 보통 파일·링크 1개·4096바이트 이하, 정규 JSON 그대로, 효과 표지 일치.
pub fn read(state_root: &Path, id: &str, effect_marker: &str, pid: u32, incarnation: &str) -> Option<Evidence> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let path = failure_path(state_root, id, effect_marker);
    if std::fs::symlink_metadata(PathBuf::from(format!("{}.promoting", path.display()))).is_ok() {
        return None;
    }
    let mut file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(&path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > MAX_BYTES as u64 {
        return None;
    }
    let mut raw = Vec::new();
    Read::take(&mut file, MAX_BYTES as u64 + 1).read_to_end(&mut raw).ok()?;
    let text = std::str::from_utf8(&raw).ok()?;
    let value: Value = serde_json::from_str(text).ok()?;
    if !is_artifact(&value) || canonical_json(&value) != text {
        return None;
    }
    let o = value.as_object()?;
    if o.get("pid").and_then(Value::as_u64) != Some(u64::from(pid)) || o.get("effectMarker").and_then(Value::as_str) != Some(effect_marker) || o.get("incarnation").and_then(Value::as_str) != Some(incarnation) {
        return None;
    }
    Some(Evidence { artifact: o.clone(), digest: sha256_hex(&raw), path })
}

/// 원본 `exactCleanupProof`(endpoint 세대가 없는 경우): 롤백이 완전하고 프로세스·endpoint·색인 등록이 모두 없어야 한다.
pub fn cleanup_proof(evidence: &Evidence, process_exited: bool, endpoint_removed: bool, registered: bool) -> Option<Value> {
    let rollback = evidence.artifact.get("rollback")?;
    if !rollback_complete(rollback) || !process_exited || !endpoint_removed || !rollback.get("endpointGeneration").is_some_and(Value::is_null) || registered {
        return None;
    }
    Some(json!({"processExited": true, "endpointRemoved": true, "hostUnregistered": {"state": "not_registered"}, "rollback": complete_rollback(None)}))
}

/// 원본 응답 조립(9098-9241의 `startupFailure && cleanupProof` 갈래): 실패 응답에 `startupFailure`·`durableEffects`를 붙인다.
pub fn failure_response(evidence: &Evidence, cleanup: Value) -> Map<String, Value> {
    let a = &evidence.artifact;
    let message = a.get("message").cloned().unwrap_or(Value::Null);
    let mut startup = Map::new();
    startup.insert("artifactDigest".into(), Value::String(evidence.digest.clone()));
    startup.insert("message".into(), message.clone());
    startup.insert("phase".into(), a.get("phase").cloned().unwrap_or(Value::Null));
    startup.insert("reason".into(), a.get("reason").cloned().unwrap_or(Value::Null));
    if let (Some(code), Some(details)) = (a.get("code"), a.get("details")) {
        startup.insert("code".into(), code.clone());
        startup.insert("details".into(), details.clone());
    }
    let rollback = a.get("rollback").cloned().unwrap_or(Value::Null);
    startup.insert("rollback".into(), json!({
        "endpointGeneration": rollback.get("endpointGeneration").cloned().unwrap_or(Value::Null),
        "fenced": rollback.get("fenced").cloned().unwrap_or(Value::Null),
        "runtimeRemoved": rollback.get("runtimeRemoved").cloned().unwrap_or(Value::Null),
        "hostStopped": rollback.get("hostStopped").cloned().unwrap_or(Value::Null),
        "brokerRegistrationReleased": rollback.get("brokerRegistrationReleased").cloned().unwrap_or(Value::Null),
    }));
    startup.insert("cleanupProof".into(), cleanup);
    let startup = Value::Object(startup);
    let mut body = Map::new();
    if let Some(transcript) = a.get("transcript") {
        let identity = transcript.get("identity").cloned().unwrap_or(Value::Null);
        body.insert("transcript".into(), json!({"identityDigest": sha256_hex(canonical_json(&identity).as_bytes()), "contentDigest": transcript.get("digest").cloned().unwrap_or(Value::Null)}));
    }
    body.insert("startup".into(), startup.clone());
    let digest = sha256_hex(canonical_json(&Value::Object(body.clone())).as_bytes());
    body.insert("digest".into(), Value::String(digest));
    let error = match a.get("code").and_then(Value::as_str) {
        Some(SDK_STARTUP_SESSION_HELD_CODE) => {
            json!({"code": "live_session", "message": message, "details": a.get("details").cloned().unwrap_or_else(|| json!({})), "endpoint": "unavailable"})
        }
        Some(code) => json!({"code": code, "message": message, "details": a.get("details").cloned().unwrap_or(Value::Null), "endpoint": "unavailable"}),
        None => json!({"code": "spawn_failed", "message": message, "endpoint": "unavailable"}),
    };
    let mut reply = Map::new();
    reply.insert("ok".into(), Value::Bool(false));
    reply.insert("error".into(), error);
    reply.insert("durableEffects".into(), Value::Object(body));
    reply.insert("startupFailure".into(), startup);
    reply
}

/// 원본 정리(`lifecycleCleanupPlan` → 네이티브 `exactUnlink`의 격리 이름): 파일을 `.gjc-delete-<uuid>-<이름>`으로 옮기고 비운다.
pub fn quarantine(path: &Path) {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else { return };
    let Some(parent) = path.parent() else { return };
    let planned = parent.join(format!(".gjc-delete-{}-{name}", crate::ops_lifecycle::uuid_v4()));
    if std::fs::rename(path, &planned).is_ok()
        && let Ok(file) = std::fs::OpenOptions::new().write(true).open(&planned)
    {
        let _ = file.set_len(0);
        let _ = file.sync_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 쓰고_읽으면_같은_영수증이고_표지가_틀리면_읽지_않는다() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".gjc/state");
        write(&root, "s1", "m1", 42, "inc", "failed", "\x1b[31mError: Model profile \"x\" failed.\x1b[0m", None, None).unwrap();
        let text = std::fs::read_to_string(failure_path(&root, "s1", "m1")).unwrap();
        assert_eq!(text, r#"{"effectMarker":"m1","incarnation":"inc","message":"Model profile \"x\" failed.","phase":"startup","pid":42,"reason":"failed","rollback":{"brokerRegistrationReleased":true,"endpointGeneration":null,"fenced":true,"hostStopped":true,"runtimeRemoved":true}}"#);
        let evidence = read(&root, "s1", "m1", 42, "inc").unwrap();
        assert_eq!(evidence.digest, sha256_hex(text.as_bytes()));
        assert!(read(&root, "s1", "m1", 43, "inc").is_none());
        assert!(read(&root, "s1", "m1", 42, "other").is_none());
        // 같은 바이트를 다시 쓰면 성공, 임시 파일은 남지 않는다.
        write(&root, "s1", "m1", 42, "inc", "failed", "Model profile \"x\" failed.", None, None).unwrap();
        assert_eq!(std::fs::read_dir(root.join("sdk")).unwrap().count(), 1);
    }

    #[test]
    fn 기록_증거는_정수_밀리초와_내용_다이제스트다() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("t.jsonl");
        std::fs::write(&file, b"{}\n").unwrap();
        let evidence = transcript_evidence(&file).unwrap();
        assert!(is_transcript(&evidence));
        let identity = &evidence["identity"];
        let ns: i128 = identity["mtimeNs"].as_str().unwrap().parse().unwrap();
        assert_eq!(identity["mtimeMs"].as_i64().unwrap() as i128, ns / 1_000_000);
        assert_eq!(identity["size"], 3);
    }

    #[test]
    fn 정리_증거와_응답_모양() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".gjc/state");
        write(&root, "s1", "m1", 42, "inc", "failed", "boom", None, None).unwrap();
        let evidence = read(&root, "s1", "m1", 42, "inc").unwrap();
        assert!(cleanup_proof(&evidence, false, true, false).is_none());
        assert!(cleanup_proof(&evidence, true, true, true).is_none());
        let proof = cleanup_proof(&evidence, true, true, false).unwrap();
        let reply = failure_response(&evidence, proof);
        assert_eq!(reply["error"], json!({"code": "spawn_failed", "message": "boom", "endpoint": "unavailable"}));
        assert_eq!(reply["startupFailure"]["artifactDigest"], evidence.digest);
        let mut body = reply["durableEffects"].as_object().unwrap().clone();
        let digest = body.remove("digest").unwrap();
        assert_eq!(digest, sha256_hex(canonical_json(&Value::Object(body)).as_bytes()));
        quarantine(&evidence.path);
        let names: Vec<String> = std::fs::read_dir(root.join("sdk")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert!(names.len() == 1 && names[0].starts_with(".gjc-delete-") && names[0].ends_with("s1.lifecycle.failure.m1.json"));
    }

    #[test]
    fn session_held_startup_failure_maps_to_live_session_preserving_holder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".gjc/state");
        write_with_code(
            &root,
            "s-held",
            "m-held",
            99,
            "linux:99",
            "failed",
            "Session is held by tui (pid 77).",
            Some(SDK_STARTUP_SESSION_HELD_CODE),
            Some(json!({"holder": {"surface": "tui", "pid": 77}})),
            None,
            None,
        )
        .unwrap();
        let evidence = read(&root, "s-held", "m-held", 99, "linux:99").unwrap();
        let proof = cleanup_proof(&evidence, true, true, false).unwrap();
        let reply = failure_response(&evidence, proof);
        assert_eq!(reply["error"]["code"], json!("live_session"));
        assert_eq!(reply["error"]["details"]["holder"], json!({"surface": "tui", "pid": 77}));
        assert_eq!(reply["error"]["endpoint"], json!("unavailable"));
        // Invalid details for session_held rejected
        assert!(write_with_code(
            &root,
            "s-bad",
            "m-bad",
            99,
            "linux:99",
            "failed",
            "bad",
            Some(SDK_STARTUP_SESSION_HELD_CODE),
            Some(json!({"unexpected": 1})),
            None,
            None,
        )
        .is_err());
    }
}

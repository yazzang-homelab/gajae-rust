//! 보안 로컬 SDK 권한 파일(`<agentDir>/sdk/secure-local-authority.key`)과
//! 일회용 HMAC-SHA256 증명(`__sdkLocalGrant`) 및 재전송 울타리.
//!
//! 원본 `sdk/secure-local-authority.ts` 및 `sdk/secure-local-controls.ts`의 1:1 구현이다.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::protocol::{OperationKind, find_operation, is_secure_local_operation};

pub const SECURE_LOCAL_AUTHORITY_FILENAME: &str = "secure-local-authority.key";
pub const SECURE_LOCAL_PROOF_FIELD: &str = "__sdkLocalGrant";
pub const SECURE_LOCAL_GRANT_DOMAIN: &str = "gjc-secure-local-operation-v2\0";
pub const GRANT_TTL_MS: u64 = 30_000;
pub const REPLAY_FENCE_CAPACITY: usize = 256;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// 프레임에서 보안 로컬 연산 이름을 추출한다(원본 `secureLocalFrameOperation`).
pub fn secure_local_frame_operation(frame: &Map<String, Value>) -> Option<&'static str> {
    let frame_type = frame.get("type").and_then(Value::as_str)?;
    if frame_type == "query_request" && frame.contains_key("operation") {
        return None;
    }
    let raw = match frame_type {
        "control_request" => frame.get("operation").and_then(Value::as_str)?,
        "query_request" => frame.get("query").and_then(Value::as_str)?,
        _ => return None,
    };
    if is_secure_local_operation(raw) {
        return crate::protocol::SECURE_LOCAL_OPERATIONS
            .iter()
            .copied()
            .find(|op| *op == raw);
    }
    if frame_type == "query_request"
        && let Some(op) = find_operation(OperationKind::Query, raw)
        && is_secure_local_operation(op.sdk_id)
    {
        return Some(op.sdk_id);
    }
    None
}

fn canonicalize_value(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_value).collect()),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = Map::new();
            for key in keys {
                if let Some(val) = map.get(key) {
                    out.insert(key.clone(), canonicalize_value(val));
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// RFC 2104 HMAC-SHA256.
fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut k_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let hashed = Sha256::digest(key);
        k_block[..32].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    let final_digest = outer.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&final_digest);
    out
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn hex_decode_32(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    let bytes = hex.as_bytes();
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = char::from(*bytes.get(i * 2)?).to_digit(16)?;
        let lo = char::from(*bytes.get(i * 2 + 1)?).to_digit(16)?;
        *slot = ((hi << 4) | lo) as u8;
    }
    Some(out)
}

fn constant_time_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

fn frame_digest(authority: &str, endpoint_token: &str, frame: &Map<String, Value>, nonce: &str, expires_at: u64) -> [u8; 32] {
    let mut body = frame.clone();
    body.shift_remove(SECURE_LOCAL_PROOF_FIELD);
    let payload = json!([endpoint_token, nonce, expires_at, canonicalize_value(&Value::Object(body))]);
    let mut msg = Vec::with_capacity(SECURE_LOCAL_GRANT_DOMAIN.len() + 256);
    msg.extend_from_slice(SECURE_LOCAL_GRANT_DOMAIN.as_bytes());
    msg.extend_from_slice(payload.to_string().as_bytes());
    hmac_sha256(authority.as_bytes(), &msg)
}

/// 원본 `signSecureLocalFrame`: 보안 로컬 연산 프레임에 대한 일회용 `__sdkLocalGrant` 증명을 생성한다.
pub fn sign_secure_local_frame(
    authority: &str,
    endpoint_token: &str,
    frame: &Map<String, Value>,
) -> Result<String, String> {
    sign_secure_local_frame_at(authority, endpoint_token, frame, now_ms())
}

pub fn sign_secure_local_frame_at(
    authority: &str,
    endpoint_token: &str,
    frame: &Map<String, Value>,
    now: u64,
) -> Result<String, String> {
    if authority.is_empty() || secure_local_frame_operation(frame).is_none() {
        return Err("Invalid secure-local SDK grant.".into());
    }
    let expires_at = now.saturating_add(GRANT_TTL_MS);
    let nonce = uuid::Uuid::new_v4().to_string();
    let mac = hex_encode(&frame_digest(authority, endpoint_token, frame, &nonce, expires_at));
    Ok(format!("{expires_at}.{nonce}.{mac}"))
}

fn parse_grant(proof: &str) -> Option<(u64, &str, [u8; 32])> {
    let mut parts = proof.split('.');
    let exp_str = parts.next()?;
    let nonce = parts.next()?;
    let mac_hex = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if exp_str.len() != 13 || !exp_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if nonce.len() != 36 || !nonce.bytes().all(|b| matches!(b, b'a'..=b'f' | b'0'..=b'9' | b'-')) {
        return None;
    }
    if !mac_hex.bytes().all(|b| matches!(b, b'a'..=b'f' | b'0'..=b'9')) {
        return None;
    }
    let expires_at = exp_str.parse::<u64>().ok()?;
    let mac = hex_decode_32(mac_hex)?;
    Some((expires_at, nonce, mac))
}

/// 원본 `verifySecureLocalFrame`: `__sdkLocalGrant`의 형식, TTL, 상수 시간 HMAC 일치를 검증한다.
pub fn verify_secure_local_frame(authority: &str, endpoint_token: &str, frame: &Map<String, Value>) -> bool {
    verify_secure_local_frame_at(authority, endpoint_token, frame, now_ms())
}

pub fn verify_secure_local_frame_at(
    authority: &str,
    endpoint_token: &str,
    frame: &Map<String, Value>,
    now: u64,
) -> bool {
    if authority.is_empty() || secure_local_frame_operation(frame).is_none() {
        return false;
    }
    let Some(proof) = frame.get(SECURE_LOCAL_PROOF_FIELD).and_then(Value::as_str) else {
        return false;
    };
    let Some((expires_at, nonce, provided_mac)) = parse_grant(proof) else {
        return false;
    };
    if expires_at < now || expires_at > now.saturating_add(GRANT_TTL_MS) {
        return false;
    }
    let expected = frame_digest(authority, endpoint_token, frame, nonce, expires_at);
    constant_time_eq_32(&provided_mac, &expected)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayVerdict {
    Accepted,
    Rejected,
    Capacity,
}

/// 원본 `SecureLocalGrantReplayFence`: 최대 256개 단기 증명만 기억하는 호스트 로컬 재전송 울타리.
#[derive(Debug, Default)]
pub struct SecureLocalGrantReplayFence {
    used: HashMap<String, u64>,
}

impl SecureLocalGrantReplayFence {
    pub fn new() -> Self {
        Self { used: HashMap::new() }
    }

    pub fn consume(&mut self, frame: &Map<String, Value>) -> ReplayVerdict {
        self.consume_at(frame, now_ms())
    }

    pub fn consume_at(&mut self, frame: &Map<String, Value>, now: u64) -> ReplayVerdict {
        self.used.retain(|_, expiry| *expiry >= now);
        let Some(proof) = frame.get(SECURE_LOCAL_PROOF_FIELD).and_then(Value::as_str) else {
            return ReplayVerdict::Rejected;
        };
        if self.used.contains_key(proof) {
            return ReplayVerdict::Rejected;
        }
        if self.used.len() >= REPLAY_FENCE_CAPACITY {
            return ReplayVerdict::Capacity;
        }
        let expiry = proof.split('.').next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        self.used.insert(proof.to_string(), expiry);
        ReplayVerdict::Accepted
    }
}

#[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
const O_NOFOLLOW: i32 = 0o100000;
#[cfg(all(target_os = "linux", not(any(target_arch = "aarch64", target_arch = "arm"))))]
const O_NOFOLLOW: i32 = 0o400000;
#[cfg(target_os = "macos")]
const O_NOFOLLOW: i32 = 0x0100;

#[cfg(target_os = "linux")]
const O_NONBLOCK: i32 = 0o4000;
#[cfg(target_os = "macos")]
const O_NONBLOCK: i32 = 0x0004;

fn current_uid() -> Option<u32> {
    fs::metadata("/proc/self").ok().map(|m| m.uid())
}

fn fill_random_32() -> Result<[u8; 32], String> {
    let mut buf = [0u8; 32];
    let mut f = fs::File::open("/dev/urandom").map_err(|e| format!("failed to read /dev/urandom: {e}"))?;
    f.read_exact(&mut buf).map_err(|e| format!("failed to read 32 random bytes: {e}"))?;
    Ok(buf)
}

/// 원본 `getSecureLocalAuthority`: `<agentDir>/sdk/secure-local-authority.key`(32바이트 0600 일반 파일)를
/// 안전하게 검증·생성(배타 하드링크 게시)하고 64자 소문자 16진수 문자열로 돌려준다.
pub fn get_secure_local_authority(agent_dir: &Path) -> Result<String, String> {
    let directory = agent_dir.join("sdk");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(agent_dir)
        .map_err(|e| format!("failed to create agent dir: {e}"))?;
    match fs::DirBuilder::new().mode(0o700).create(&directory) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("failed to create sdk dir: {e}")),
    }
    let dir_stat = fs::symlink_metadata(&directory).map_err(|e| format!("failed to lstat sdk dir: {e}"))?;
    let uid = current_uid();
    if !dir_stat.file_type().is_dir() || (dir_stat.mode() & 0o022) != 0 || uid.is_some_and(|u| dir_stat.uid() != u) {
        return Err("Secure-local SDK authority directory is not trusted.".into());
    }
    let verify_dir = || -> Result<(), String> {
        let cur = fs::symlink_metadata(&directory).map_err(|e| format!("failed to re-lstat sdk dir: {e}"))?;
        if !cur.file_type().is_dir() || cur.dev() != dir_stat.dev() || cur.ino() != dir_stat.ino() {
            return Err("Secure-local SDK authority directory changed.".into());
        }
        Ok(())
    };
    let file = directory.join(SECURE_LOCAL_AUTHORITY_FILENAME);
    let read_key = || -> Result<Option<String>, String> {
        verify_dir()?;
        let entry = match fs::symlink_metadata(&file) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("failed to lstat authority key: {e}")),
        };
        if !entry.file_type().is_file() {
            return Err("Secure-local SDK authority key must be a private regular 32-byte file.".into());
        }
        let mut handle = OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW | O_NONBLOCK)
            .open(&file)
            .map_err(|e| format!("failed to open authority key: {e}"))?;
        let stat = handle.metadata().map_err(|e| format!("failed to fstat authority key: {e}"))?;
        if !stat.file_type().is_file()
            || stat.dev() != entry.dev()
            || stat.ino() != entry.ino()
            || stat.len() != 32
            || (stat.mode() & 0o7777) != 0o600
            || uid.is_some_and(|u| stat.uid() != u)
        {
            return Err("Secure-local SDK authority key must be a private regular 32-byte file.".into());
        }
        let mut buf = Vec::with_capacity(33);
        handle.read_to_end(&mut buf).map_err(|e| format!("failed to read authority key: {e}"))?;
        if buf.len() != 32 {
            return Err("Secure-local SDK authority key changed during read.".into());
        }
        verify_dir()?;
        Ok(Some(hex_encode(&buf)))
    };

    if let Some(key) = read_key()? {
        return Ok(key);
    }

    let temporary = directory.join(format!(".secure-local-authority.{}.tmp", uuid::Uuid::new_v4()));
    verify_dir()?;
    let result = (|| -> Result<String, String> {
        {
            let mut handle = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)
                .map_err(|e| format!("failed to create temporary authority key: {e}"))?;
            verify_dir()?;
            let secret = fill_random_32()?;
            handle.write_all(&secret).map_err(|e| format!("failed to write authority key: {e}"))?;
            handle.sync_all().map_err(|e| format!("failed to sync authority key: {e}"))?;
        }
        verify_dir()?;
        match fs::hard_link(&temporary, &file) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("failed to link authority key: {e}")),
        }
        read_key()?.ok_or_else(|| "Secure-local SDK authority key missing after link.".into())
    })();
    let _ = fs::remove_file(&temporary);
    result
}

/// 원본 `tryGetSecureLocalAuthority`: 실패하면 `None`을 반환한다(호스팅 자체는 계속 유지).
pub fn try_get_secure_local_authority(agent_dir: &Path) -> Option<String> {
    get_secure_local_authority(agent_dir).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn authority_file_creation_is_idempotent_32_bytes_0600() {
        let dir = std::env::temp_dir().join(format!("gjc-sec-local-{}", uuid::Uuid::new_v4()));
        let key1 = get_secure_local_authority(&dir).unwrap();
        assert_eq!(key1.len(), 64);
        assert!(key1.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        let key2 = get_secure_local_authority(&dir).unwrap();
        assert_eq!(key1, key2, "existing authority key must never be overwritten");
        let meta = fs::metadata(dir.join("sdk").join(SECURE_LOCAL_AUTHORITY_FILENAME)).unwrap();
        assert_eq!(meta.len(), 32);
        assert_eq!(meta.permissions().mode() & 0o7777, 0o600);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sign_verify_tamper_expiry_and_replay_fence() {
        let authority = "ab".repeat(32);
        let token = "endpoint-tok";
        let now = 1_700_000_000_000u64;
        let mut frame = json!({
            "type": "control_request",
            "id": "r1",
            "operation": "auth.apiKey.store",
            "input": {"b": 2, "a": 1}
        })
        .as_object()
        .unwrap()
        .clone();

        let proof = sign_secure_local_frame_at(&authority, token, &frame, now).unwrap();
        frame.insert(SECURE_LOCAL_PROOF_FIELD.into(), json!(proof));
        assert!(verify_secure_local_frame_at(&authority, token, &frame, now + 1000));
        // Wrong token fails
        assert!(!verify_secure_local_frame_at(&authority, "other-tok", &frame, now + 1000));
        // Expired fails
        assert!(!verify_secure_local_frame_at(&authority, token, &frame, now + GRANT_TTL_MS + 1));
        // Tampered payload fails
        let mut tampered = frame.clone();
        tampered.insert("id".into(), json!("r2"));
        assert!(!verify_secure_local_frame_at(&authority, token, &tampered, now + 1000));
        // Non-secure-local op rejected
        let normal = json!({"type": "control_request", "id": "r1", "operation": "turn.prompt", "input": {}})
            .as_object()
            .unwrap()
            .clone();
        assert!(sign_secure_local_frame_at(&authority, token, &normal, now).is_err());

        // Replay fence rejects duplicate and caps at 256
        let mut fence = SecureLocalGrantReplayFence::new();
        assert_eq!(fence.consume_at(&frame, now), ReplayVerdict::Accepted);
        assert_eq!(fence.consume_at(&frame, now), ReplayVerdict::Rejected);
        for i in 1..REPLAY_FENCE_CAPACITY {
            let mut f = Map::new();
            f.insert(SECURE_LOCAL_PROOF_FIELD.into(), json!(format!("{}.nonce-{i}.sig", now + 5_000)));
            assert_eq!(fence.consume_at(&f, now), ReplayVerdict::Accepted);
        }
        let mut extra = Map::new();
        extra.insert(SECURE_LOCAL_PROOF_FIELD.into(), json!(format!("{}.overflow.sig", now + 5_000)));
        assert_eq!(fence.consume_at(&extra, now), ReplayVerdict::Capacity);
        // After expiry, space frees up
        assert_eq!(fence.consume_at(&extra, now + GRANT_TTL_MS + 10), ReplayVerdict::Accepted);
    }

    #[test]
    fn query_id_resolves_to_secure_local_operation_and_rejects_operation_field() {
        let q = json!({"type": "query_request", "id": "q1", "query": "Q36", "input": {}})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(secure_local_frame_operation(&q), Some("auth.providers.status"));

        let bad = json!({"type": "query_request", "id": "q1", "query": "Q36", "operation": "auth.providers.status"})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(secure_local_frame_operation(&bad), None);
    }
}

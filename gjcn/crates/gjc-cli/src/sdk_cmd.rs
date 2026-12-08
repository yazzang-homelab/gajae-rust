//! `gjcn sdk broker-internal --agent-dir <d>`(분리 기동), `gjcn sdk broker run [--agent-dir <d>]`(전경 감독자용),
//! `gjcn sdk broker attest-spawn-anchors --evidence <p> [--write] [--agent-dir <d>]`(스폰 앵커 오프라인 증명).
//! 원본 `commands/sdk.ts`(1703-1795, 2473-2601)와 `sdk/cli/spawn-anchor-attestation-cli.ts`를 옮겼다.
//! 그 밖의 `sdk` 하위 명령은 여기서 가로채지 않는다(`None`): 기존 동작 그대로다.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

use gjc_broker::ledger::{
    STATE_VERSION, canonical_json, has_valid_terminal_digests, is_entry, read_bounded_regular_file,
};
use gjc_broker::lock_refusal::BrokerLockRefusedError;
use gjc_broker::owner::{lock_path, read_lock};
use serde_json::{Map, Value, json};

use crate::sdk_failure::{
    self, Failure, Kind, Proof, broker_lock_refusal_report, detect_broker_lock_refusal,
};
use crate::sdk_scan::{Operation, Scan};

const LEDGER_MAX_BYTES: usize = 64 * 1024 * 1024;
const LEDGER_MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
const LEDGER_MAX_ROWS: usize = 10_000;
const MAX_EVIDENCE_BYTES: usize = 256 * 1024 * 1024;
const MAX_SPAWN_IDEMPOTENCY_KEY_LENGTH: usize = 512;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

const CLAIM_STATES: [&str; 9] = [
    "prepared",
    "substrate_starting",
    "authority_active",
    "seed_prepared",
    "dispatching",
    "accepted",
    "pre_send_rejected",
    "uncertain",
    "closed",
];
const SEED_PHASES: [&str; 5] = ["prepared", "dispatching", "accepted", "pre_send_rejected", "uncertain"];
const Q26_STATUSES: [&str; 5] = ["accepted", "in_flight", "terminal_ok", "failed", "unknown"];
const CLOSE_STATES: [&str; 4] = ["active", "close_requested", "closed", "uncertain"];
const CLAIM_KEYS: [&str; 14] = [
    "version",
    "claimId",
    "lifecycleIdentity",
    "requestBindingMac",
    "bindingMac",
    "state",
    "failure",
    "preSendLease",
    "childId",
    "substrateProof",
    "seed",
    "authorityRef",
    "createdAt",
    "updatedAt",
];
const SEED_KEYS: [&str; 8] = [
    "version",
    "phase",
    "clientRef",
    "commandId",
    "turnId",
    "acceptedAt",
    "lastQ26Status",
    "observedAt",
];
const AUTHORITY_KEYS: [&str; 26] = [
    "version",
    "authorityId",
    "claimId",
    "childId",
    "ownerSessionId",
    "lifecycleIdentity",
    "substrateKind",
    "providerIdentity",
    "nativeSessionId",
    "pid",
    "processIncarnation",
    "ownerGeneration",
    "stateFileProof",
    "endpointGeneration",
    "endpointPid",
    "endpointIncarnation",
    "endpointCwd",
    "endpointStateRoot",
    "endpointStateRootIdentity",
    "closeState",
    "orphanedAt",
    "orphanRecoveredAt",
    "closeRequestedAt",
    "closedAt",
    "createdAt",
    "updatedAt",
];
const PROOF_KEYS: [&str; 7] = [
    "substrateKind",
    "providerIdentity",
    "nativeSessionId",
    "pid",
    "processIncarnation",
    "ownerGeneration",
    "stateFileProof",
];
const SUBSTRATE_KINDS: [&str; 3] = ["tmux", "psmux", "headless"];
const FORBIDDEN_FIELD: [&str; 12] = [
    "task",
    "prompt",
    "capability",
    "idempotency",
    "fingerprint",
    "requesthash",
    "digest",
    "credential",
    "token",
    "secret",
    "password",
    "stderr",
];

/// 원본 `isSafeSdkInternalAgentDir`: 절대 경로, `-`로 시작하지 않음, 제어 문자 없음, 4096자 이하.
fn is_safe_agent_dir(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 4096
        && Path::new(path).is_absolute()
        && !path.starts_with('-')
        && !path.chars().any(is_control_char)
}

fn is_control_char(c: char) -> bool {
    matches!(c as u32, 0x00..=0x1f | 0x7f..=0x9f)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 심볼릭 링크를 따라가지 않고 어휘적으로 절대 경로를 정규화한다(원본 `path.resolve`).
fn lexical_resolve(path: &Path) -> Option<PathBuf> {
    let abs = std::path::absolute(path).ok()?;
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    Some(out)
}

/// 원본 `path.resolve(flag ?? getAgentDir())`.
pub(crate) fn resolve_agent_dir(flag: Option<String>) -> Option<PathBuf> {
    let base = match flag {
        Some(v) => PathBuf::from(v),
        None => gjc_session::paths::Paths::from_env().ok()?.agent_dir().to_path_buf(),
    };
    lexical_resolve(&base)
}

fn emit_failure(failure: &Failure, command: &[&str], json: bool, scope_agent_dir: Option<&str>) -> u8 {
    let cmd: Vec<String> = command.iter().map(|s| (*s).to_string()).collect();
    let rendered = sdk_failure::render(failure, &cmd, json, scope_agent_dir);
    if !rendered.stdout.is_empty() {
        let _ = std::io::stdout().write_all(rendered.stdout.as_bytes());
    }
    if !rendered.stderr.is_empty() {
        let _ = std::io::stderr().write_all(rendered.stderr.as_bytes());
    }
    rendered.exit_code
}

fn usage_failure(command: &[&str], json: bool) -> u8 {
    emit_failure(
        &Failure {
            kind: Kind::Usage,
            proof: Some(Proof::PreEffect),
            references: vec![],
            diagnostics: vec![],
            session_close: false,
        },
        command,
        json,
        None,
    )
}

/// 원본 `posixQuote`(`slash-commands/helpers/aside.ts`).
pub(crate) fn posix_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_string();
    }
    if value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b':' | b'-'))
    {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// 원본 `windowsPowerShellQuote`(`slash-commands/helpers/aside.ts`): PowerShell 단일 인용부호(U+2018–U+201B 포함) 이스케이프.
pub(crate) fn windows_powershell_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if matches!(ch, '\'' | '\u{2018}'..='\u{201B}') {
            out.push(ch);
            out.push(ch);
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// 원본 `spawnAnchorAttestationRestartNotice`.
pub(crate) fn spawn_anchor_attestation_restart_notice(agent_dir: &str, windows: bool) -> String {
    let dir = if windows {
        windows_powershell_quote(agent_dir)
    } else {
        posix_quote(agent_dir)
    };
    let mut parts = vec![format!("Takes effect at the next broker start for agent directory {dir}.")];
    if windows {
        parts.push("The commands that follow are quoted for PowerShell, not cmd.exe.".to_string());
    }
    parts.push(format!("Restart through your supervisor for gjc sdk broker run --agent-dir {dir}."));
    parts.push(format!(
        "To restart a running on-demand broker, set GJC_CODING_AGENT_DIR to {dir} for both gjc doctor --check service (which reports its broker target) and gjc doctor --fix --repair service.restart-owned --target <that target> --allow-risk service-interruption --yes; if none is running, the next gjc sdk session, search or spawn command run with --agent-dir {dir} starts one, unless broker autostart is off (GJC_SDK_BROKER_AUTOSTART=0) or the command runs with --attach-only."
    ));
    parts.push(format!(
        "From a source checkout, bun run restart:sdk-broker -- --agent-dir {dir} also restarts it."
    ));
    parts.join(" ")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SpawnAnchorAttestationResult {
    pub candidates: usize,
    pub proven: usize,
    pub unproven: usize,
    pub already_attested: usize,
    pub files_scanned: usize,
    pub files_skipped: usize,
    pub written: bool,
    pub attestation_path: String,
}

impl SpawnAnchorAttestationResult {
    fn to_json(&self) -> Value {
        json!({
            "candidates": self.candidates,
            "proven": self.proven,
            "unproven": self.unproven,
            "alreadyAttested": self.already_attested,
            "filesScanned": self.files_scanned,
            "filesSkipped": self.files_skipped,
            "written": self.written,
            "attestationPath": self.attestation_path,
        })
    }
}

fn attestation_agent_dir(result: &SpawnAnchorAttestationResult) -> String {
    Path::new(&result.attestation_path)
        .parent()
        .and_then(Path::parent)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub(crate) fn render_spawn_anchor_attestation(result: &SpawnAnchorAttestationResult, json_mode: bool) -> String {
    if json_mode {
        return format!("{}\n", result.to_json());
    }
    let path_json = serde_json::to_string(&result.attestation_path).unwrap_or_else(|_| "\"\"".to_string());
    let mut lines = vec![
        format!(
            "Candidates: {}; proven: {}; unproven: {}; already attested: {}",
            result.candidates, result.proven, result.unproven, result.already_attested
        ),
        format!("Files scanned: {}; files skipped: {}", result.files_scanned, result.files_skipped),
        format!("Written: {}; attestation path: {path_json}", result.written),
    ];
    if result.written {
        lines.push(spawn_anchor_attestation_restart_notice(&attestation_agent_dir(result), cfg!(windows)));
    }
    format!("{}\n", lines.join("\n"))
}

fn is_spawn_anchor_identity(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn decode_hex_key(text: &str) -> Option<Vec<u8>> {
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(32);
    for pair in bytes.as_chunks::<2>().0 {
        let s = std::str::from_utf8(pair).ok()?;
        out.push(u8::from_str_radix(s, 16).ok()?);
    }
    Some(out)
}

fn hmac_sha256_hex(key: &[u8], data: &[u8]) -> String {
    let signing_key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    let tag = ring::hmac::sign(&signing_key, data);
    tag.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

fn derive_spawn_anchor_identities(key: &[u8], caller_key: &str) -> [String; 2] {
    let v3 = format!("3|session.spawn|{caller_key}");
    let v4 = format!("4|session.spawn|{caller_key}|");
    [hmac_sha256_hex(key, v3.as_bytes()), hmac_sha256_hex(key, v4.as_bytes())]
}

fn parse_strict_utf8_json(bytes: &[u8]) -> Result<Value, String> {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return Err("UTF-8 BOM is not allowed in lifecycle state.".into());
    }
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    serde_json::from_str(text).map_err(|e| e.to_string())
}

fn assert_supported_state_version(value: &Value) -> Result<(), String> {
    for key in ["version", "stateVersion"] {
        if let Some(v) = value.get(key).and_then(Value::as_f64)
            && v.is_finite()
            && v > STATE_VERSION as f64
        {
            return Err("Unsupported SDK state version.".into());
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct StateSourceBounds {
    max_bytes: usize,
    max_line_bytes: usize,
    max_rows: usize,
}

const LIFECYCLE_LEDGER_BOUNDS: StateSourceBounds = StateSourceBounds {
    max_bytes: LEDGER_MAX_BYTES,
    max_line_bytes: LEDGER_MAX_LINE_BYTES,
    max_rows: LEDGER_MAX_ROWS,
};

fn read_json_lines<F>(
    file: &Path,
    optional: bool,
    bounds: Option<StateSourceBounds>,
    mut visit: F,
) -> Result<(), String>
where
    F: FnMut(Value) -> Result<(), String>,
{
    let max_line_bytes = bounds.map_or(LEDGER_MAX_LINE_BYTES, |b| b.max_line_bytes);
    match fs::symlink_metadata(file) {
        Ok(meta) => {
            if !meta.is_file() {
                return Err("State source must be a regular file.".into());
            }
            if let Some(b) = bounds
                && meta.len() > b.max_bytes as u64
            {
                return Err("State source exceeds the byte limit.".into());
            }
        }
        Err(e) if optional && e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    }
    let mut handle = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(file)
    {
        Ok(h) => h,
        Err(e) if optional && e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    let meta = handle.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("State source must be a regular file.".into());
    }
    if let Some(b) = bounds
        && meta.len() > b.max_bytes as u64
    {
        return Err("State source exceeds the byte limit.".into());
    }

    let mut rows: usize = 0;
    let mut bytes_read: usize = 0;
    let mut pending: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; STREAM_CHUNK_BYTES];
    loop {
        let n = handle.read(&mut chunk).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        bytes_read = bytes_read.saturating_add(n);
        if let Some(b) = bounds
            && bytes_read > b.max_bytes
        {
            return Err("State source exceeds the byte limit.".into());
        }
        let slice = chunk.get(..n).unwrap_or(&[]);
        let mut combined = Vec::with_capacity(pending.len().saturating_add(slice.len()));
        combined.extend_from_slice(&pending);
        combined.extend_from_slice(slice);
        let mut start = 0usize;
        for (offset, &byte) in combined.iter().enumerate() {
            if byte != b'\n' {
                continue;
            }
            let line = combined.get(start..offset).unwrap_or(&[]);
            start = offset + 1;
            if line.len() > max_line_bytes {
                return Err("State row exceeds the read limit.".into());
            }
            if !line.is_empty() {
                rows = rows.saturating_add(1);
                if let Some(b) = bounds
                    && rows > b.max_rows
                {
                    return Err("State source exceeds the row limit.".into());
                }
                let parsed = parse_strict_utf8_json(line)?;
                visit(parsed)?;
            }
        }
        pending = combined.get(start..).unwrap_or(&[]).to_vec();
        if pending.len() > max_line_bytes {
            return Err("State row exceeds the read limit.".into());
        }
    }
    if !pending.is_empty() {
        rows = rows.saturating_add(1);
        if let Some(b) = bounds
            && rows > b.max_rows
        {
            return Err("State source exceeds the row limit.".into());
        }
        let parsed = parse_strict_utf8_json(&pending)?;
        visit(parsed)?;
    }
    Ok(())
}

fn op_failed(proof: Option<Proof>, diagnostic: &'static str) -> Failure {
    Failure {
        kind: Kind::OperationFailed,
        proof,
        references: vec![],
        diagnostics: vec![diagnostic],
        session_close: false,
    }
}

fn existing_attestation(file: &Path) -> Result<HashSet<String>, Failure> {
    let bytes = match read_bounded_regular_file(file, LEDGER_MAX_BYTES) {
        Ok(b) => b,
        Err(_) => {
            if fs::symlink_metadata(file).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
                return Ok(HashSet::new());
            }
            return Err(op_failed(Some(Proof::PreEffect), "spawn_anchor_attestation_invalid"));
        }
    };
    let Ok(Value::Object(obj)) = parse_strict_utf8_json(&bytes) else {
        return Err(op_failed(Some(Proof::PreEffect), "spawn_anchor_attestation_invalid"));
    };
    if obj.get("version") != Some(&Value::from(1)) {
        return Err(op_failed(Some(Proof::PreEffect), "spawn_anchor_attestation_invalid"));
    }
    let Some(identities) = obj.get("identities").and_then(Value::as_array) else {
        return Err(op_failed(Some(Proof::PreEffect), "spawn_anchor_attestation_invalid"));
    };
    let mut set = HashSet::with_capacity(identities.len());
    for entry in identities {
        let Some(id) = entry.as_str() else {
            return Err(op_failed(Some(Proof::PreEffect), "spawn_anchor_attestation_invalid"));
        };
        if !is_spawn_anchor_identity(id) {
            return Err(op_failed(Some(Proof::PreEffect), "spawn_anchor_attestation_invalid"));
        }
        set.insert(id.to_string());
    }
    Ok(set)
}

fn candidate_identities(ledger_path: &Path) -> Result<HashSet<String>, Failure> {
    struct History {
        row: Map<String, Value>,
        count: usize,
        valid: bool,
    }
    let mut histories: HashMap<String, History> = HashMap::new();
    let parsed = read_json_lines(ledger_path, false, Some(LIFECYCLE_LEDGER_BOUNDS), |value| {
        assert_supported_state_version(&value)?;
        if !is_entry(&value) {
            return Err("Invalid ledger row.".into());
        }
        let Some(entry) = value.as_object() else {
            return Err("Invalid ledger row.".into());
        };
        let Some(identity) = entry.get("identity").and_then(Value::as_str) else {
            return Err("Invalid ledger row.".into());
        };
        let entry_valid = has_valid_terminal_digests(entry);
        let prior = histories.get(identity);
        let count = prior.map_or(1, |h| h.count.saturating_add(1));
        let valid = prior.is_none_or(|h| h.valid) && entry_valid;
        histories.insert(identity.to_string(), History { row: entry.clone(), count, valid });
        Ok(())
    });
    if parsed.is_err() {
        return Err(op_failed(Some(Proof::PreEffect), "spawn_anchor_ledger_invalid"));
    }
    let mut candidates = HashSet::new();
    for (identity, History { row, count, valid }) in histories {
        if count == 1
            && valid
            && row.get("state").and_then(Value::as_str) == Some("accepted")
            && !row.contains_key("operationKey")
            && !row.contains_key("spawnAnchor")
            && !row.contains_key("fingerprint")
            && !row.contains_key("intendedSessionId")
            && !row.contains_key("closeAuthorityBound")
        {
            candidates.insert(identity);
        }
    }
    Ok(candidates)
}

// --- spawn-authority.jsonl authenticated replay validation (mirrors gjc-broker/src/spawn_authority.rs) ---

fn has_only_keys(map: &Map<String, Value>, keys: &[&str]) -> bool {
    map.keys().all(|key| {
        keys.contains(&key.as_str())
            && !FORBIDDEN_FIELD.iter().any(|bad| key.to_ascii_lowercase().contains(bad))
    })
}

fn is_opaque(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty() && s.encode_utf16().count() <= 512)
}

fn is_timestamp(value: Option<&Value>) -> bool {
    value.and_then(Value::as_u64).is_some_and(|n| n <= MAX_SAFE_INTEGER)
}

fn is_positive(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_u64)
        .is_some_and(|n| (1..=MAX_SAFE_INTEGER).contains(&n))
}

fn is_hex64(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn equal_hex(left: &str, right: &str) -> bool {
    left.len() == right.len()
        && left
            .bytes()
            .zip(right.bytes())
            .fold(0u8, |acc, (a, b)| acc | (a.to_ascii_lowercase() ^ b.to_ascii_lowercase()))
            == 0
}

fn str_of<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Value::as_str)
}

fn is_state_file_proof(value: &Value) -> bool {
    let Some(proof) = value.as_object() else { return false };
    proof.len() <= 64
        && proof.iter().all(|(key, field)| {
            let mut chars = key.chars();
            let head_ok = chars.next().is_some_and(|c| c.is_ascii_alphabetic());
            head_ok
                && key.len() <= 128
                && key.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
                && !FORBIDDEN_FIELD.iter().any(|bad| key.to_ascii_lowercase().contains(bad))
                && (is_opaque(Some(field)) || field.as_u64().is_some_and(|n| n <= MAX_SAFE_INTEGER))
        })
}

fn is_substrate_proof(value: &Value) -> bool {
    let Some(proof) = value.as_object() else { return false };
    proof.keys().all(|k| PROOF_KEYS.contains(&k.as_str()))
        && str_of(proof, "substrateKind").is_some_and(|k| SUBSTRATE_KINDS.contains(&k))
        && is_opaque(proof.get("providerIdentity"))
        && proof.get("nativeSessionId").is_none_or(|v| is_opaque(Some(v)))
        && proof.get("pid").is_none_or(|v| is_positive(Some(v)))
        && proof.get("processIncarnation").is_none_or(|v| is_opaque(Some(v)))
        && proof.get("ownerGeneration").is_none_or(|v| v.as_u64().is_some_and(|n| n <= MAX_SAFE_INTEGER))
        && proof.get("stateFileProof").is_none_or(is_state_file_proof)
        && (proof.contains_key("nativeSessionId")
            || (proof.contains_key("pid") && proof.contains_key("processIncarnation")))
}

fn is_seed(value: &Value) -> bool {
    let Some(seed) = value.as_object() else { return false };
    if !has_only_keys(seed, &SEED_KEYS)
        || seed.get("version") != Some(&Value::from(2))
        || !str_of(seed, "phase").is_some_and(|p| SEED_PHASES.contains(&p))
        || !is_opaque(seed.get("clientRef"))
        || seed.get("commandId").is_some_and(|v| !is_opaque(Some(v)))
        || seed.get("turnId").is_some_and(|v| !is_opaque(Some(v)))
        || seed.get("acceptedAt").is_some_and(|v| !is_timestamp(Some(v)))
        || seed
            .get("lastQ26Status")
            .is_some_and(|v| !v.as_str().is_some_and(|s| Q26_STATUSES.contains(&s)))
        || seed.get("observedAt").is_some_and(|v| !is_timestamp(Some(v)))
    {
        return false;
    }
    match str_of(seed, "phase") {
        Some("accepted") => {
            is_opaque(seed.get("commandId"))
                && is_opaque(seed.get("turnId"))
                && is_timestamp(seed.get("acceptedAt"))
        }
        Some("prepared" | "dispatching" | "pre_send_rejected") => {
            !seed.contains_key("commandId")
                && !seed.contains_key("turnId")
                && !seed.contains_key("acceptedAt")
        }
        _ => true,
    }
}

fn is_authority(value: &Value) -> bool {
    let Some(a) = value.as_object() else { return false };
    let opt_opaque = |key: &str| a.get(key).is_none_or(|v| is_opaque(Some(v)));
    let opt_pos = |key: &str| a.get(key).is_none_or(|v| is_positive(Some(v)));
    let opt_ts = |key: &str| a.get(key).is_none_or(|v| is_timestamp(Some(v)));
    let close_state = str_of(a, "closeState");
    has_only_keys(a, &AUTHORITY_KEYS)
        && a.get("version") == Some(&Value::from(1))
        && [
            "authorityId",
            "claimId",
            "childId",
            "ownerSessionId",
            "lifecycleIdentity",
            "providerIdentity",
        ]
        .iter()
        .all(|k| is_opaque(a.get(*k)))
        && str_of(a, "substrateKind").is_some_and(|k| SUBSTRATE_KINDS.contains(&k))
        && a.get("endpointGeneration")
            .is_none_or(|v| v.as_u64().is_some_and(|n| n <= MAX_SAFE_INTEGER))
        && opt_pos("endpointPid")
        && opt_opaque("endpointIncarnation")
        && opt_opaque("endpointCwd")
        && opt_opaque("endpointStateRoot")
        && opt_opaque("endpointStateRootIdentity")
        && opt_opaque("nativeSessionId")
        && opt_pos("pid")
        && opt_opaque("processIncarnation")
        && a.get("ownerGeneration")
            .is_none_or(|v| v.as_u64().is_some_and(|n| n <= MAX_SAFE_INTEGER))
        && a.get("stateFileProof").is_none_or(is_state_file_proof)
        && (a.contains_key("nativeSessionId")
            || (a.contains_key("pid") && a.contains_key("processIncarnation")))
        && close_state.is_some_and(|s| CLOSE_STATES.contains(&s))
        && opt_ts("orphanedAt")
        && opt_ts("orphanRecoveredAt")
        && opt_ts("closeRequestedAt")
        && opt_ts("closedAt")
        && is_timestamp(a.get("createdAt"))
        && is_timestamp(a.get("updatedAt"))
        && a.get("updatedAt").and_then(Value::as_u64) >= a.get("createdAt").and_then(Value::as_u64)
        && (close_state != Some("closed") || is_timestamp(a.get("closedAt")))
        && (close_state != Some("close_requested") || is_timestamp(a.get("closeRequestedAt")))
}

fn is_claim_failure(value: &Value) -> bool {
    let Some(f) = value.as_object() else { return false };
    f.keys().all(|k| matches!(k.as_str(), "substrateKind" | "code" | "message"))
        && str_of(f, "substrateKind").is_some_and(|k| SUBSTRATE_KINDS.contains(&k))
        && is_opaque(f.get("code"))
        && str_of(f, "message").is_some_and(|m| !m.is_empty() && m.encode_utf16().count() <= 2048)
}

fn is_claim(value: &Value) -> bool {
    let Some(claim) = value.as_object() else { return false };
    let lease_ok = claim.get("preSendLease").is_none_or(|lease| {
        lease.as_object().is_some_and(|l| {
            l.keys().all(|k| k == "epoch" || k == "status")
                && is_opaque(l.get("epoch"))
                && matches!(str_of(l, "status"), Some("owned" | "consumed"))
        })
    });
    let typed = has_only_keys(claim, &CLAIM_KEYS)
        && claim.get("version") == Some(&Value::from(2))
        && is_opaque(claim.get("claimId"))
        && is_opaque(claim.get("lifecycleIdentity"))
        && claim.get("requestBindingMac").is_none_or(|v| is_hex64(Some(v)))
        && is_hex64(claim.get("bindingMac"))
        && str_of(claim, "state").is_some_and(|s| CLAIM_STATES.contains(&s))
        && lease_ok
        && claim.get("childId").is_none_or(|v| is_opaque(Some(v)))
        && claim.get("substrateProof").is_none_or(is_substrate_proof)
        && claim.get("seed").is_none_or(is_seed)
        && claim.get("authorityRef").is_none_or(|v| is_opaque(Some(v)))
        && claim.get("failure").is_none_or(is_claim_failure)
        && is_timestamp(claim.get("createdAt"))
        && is_timestamp(claim.get("updatedAt"))
        && claim.get("updatedAt").and_then(Value::as_u64) >= claim.get("createdAt").and_then(Value::as_u64);
    if !typed {
        return false;
    }
    let child = claim.contains_key("childId");
    let seed = claim.contains_key("seed");
    let authority_ref = claim.contains_key("authorityRef");
    let phase = claim.get("seed").and_then(Value::as_object).and_then(|s| str_of(s, "phase"));
    match str_of(claim, "state") {
        Some("prepared") => !child && !seed && !authority_ref,
        Some("substrate_starting") => child && !seed && !authority_ref,
        Some("authority_active") => child && !seed && authority_ref,
        Some("seed_prepared") => child && authority_ref && phase == Some("prepared"),
        Some("dispatching") => child && authority_ref && phase == Some("dispatching"),
        Some("accepted") => child && authority_ref && phase == Some("accepted"),
        Some("pre_send_rejected") => !seed || phase == Some("pre_send_rejected"),
        Some("uncertain") => !seed || phase == Some("uncertain"),
        Some("closed") => true,
        _ => false,
    }
}

fn matching_authority(claim: &Map<String, Value>, authority: Option<&Map<String, Value>>) -> bool {
    authority.is_some_and(|a| {
        claim.get("authorityRef") == a.get("authorityId")
            && claim.get("claimId") == a.get("claimId")
            && claim.get("lifecycleIdentity") == a.get("lifecycleIdentity")
            && claim.get("childId") == a.get("childId")
    })
}

fn claim_integrity(key: &[u8], claim: &Value, authority: Option<&Value>) -> String {
    let mut body = Map::new();
    body.insert("claim".into(), claim.clone());
    if let Some(authority) = authority {
        body.insert("authority".into(), authority.clone());
    }
    hmac_sha256_hex(key, canonical_json(&Value::Object(body)).as_bytes())
}

fn reservation_integrity(key: &[u8], reservation: &Map<String, Value>) -> String {
    let mut facts = reservation.clone();
    facts.shift_remove("integrity");
    hmac_sha256_hex(key, canonical_json(&Value::Object(facts)).as_bytes())
}

fn is_managed_reservation(row: &Value, key: &[u8]) -> bool {
    let Some(map) = row.as_object() else { return false };
    let aliases = map.get("aliasIdentities").and_then(Value::as_array);
    map.keys().all(|k| {
        matches!(
            k.as_str(),
            "version" | "kind" | "aliasIdentities" | "managedIdentity" | "controlRoot" | "integrity"
        )
    }) && map.get("version") == Some(&Value::from(1))
        && str_of(map, "kind") == Some("managed_key_reservation")
        && aliases.is_some_and(|a| {
            let names: Vec<&str> = a.iter().filter_map(Value::as_str).collect();
            let mut sorted = names.clone();
            sorted.sort_unstable();
            sorted.dedup();
            !a.is_empty()
                && names.len() == a.len()
                && a.iter().all(|v| is_hex64(Some(v)))
                && sorted == names
        })
        && is_hex64(map.get("managedIdentity"))
        && str_of(map, "controlRoot")
            .is_some_and(|r| Path::new(r).is_absolute() && Path::new(r).components().collect::<PathBuf>() == Path::new(r))
        && str_of(map, "integrity")
            .is_some_and(|i| is_hex64(Some(&Value::from(i))) && equal_hex(i, &reservation_integrity(key, map)))
}

fn exclude_current_claims(
    candidates: &mut HashSet<String>,
    file: &Path,
    key: &[u8],
) -> Result<(), Failure> {
    let mut latest: HashMap<String, Value> = HashMap::new();
    let mut managed_bindings: HashSet<String> = HashSet::new();
    let mut managed_aliases: HashSet<String> = HashSet::new();

    let result = read_json_lines(file, true, None, |row| {
        if is_managed_reservation(&row, key) {
            let Some(map) = row.as_object() else {
                return Err("Invalid managed reservation.".into());
            };
            let managed = str_of(map, "managedIdentity").unwrap_or_default().to_string();
            if !managed_bindings.insert(managed) {
                return Err("Duplicate managed identity binding.".into());
            }
            if let Some(aliases) = map.get("aliasIdentities").and_then(Value::as_array) {
                for alias in aliases.iter().filter_map(Value::as_str) {
                    managed_aliases.insert(alias.to_string());
                }
            }
            return Ok(());
        }
        let Some(map) = row.as_object() else {
            return Err("Invalid spawn authority row.".into());
        };
        let Some(claim) = map.get("claim") else {
            return Err("Missing claim.".into());
        };
        let authority = map.get("authority");
        let valid = map
            .keys()
            .all(|k| matches!(k.as_str(), "version" | "claim" | "authority" | "integrity"))
            && map.get("version") == Some(&Value::from(1))
            && is_claim(claim)
            && authority.is_none_or(is_authority)
            && authority.is_none_or(|a| {
                claim
                    .as_object()
                    .is_some_and(|c| matching_authority(c, a.as_object()))
            })
            && str_of(map, "integrity").is_some_and(|i| {
                is_hex64(Some(&Value::from(i))) && equal_hex(i, &claim_integrity(key, claim, authority))
            });
        if !valid {
            return Err("Invalid spawn authority claim row.".into());
        }
        let identity = claim
            .get("lifecycleIdentity")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if let Some(prior) = latest.get(&identity)
            && (prior.get("claimId") != claim.get("claimId")
                || claim.get("updatedAt").and_then(Value::as_u64)
                    <= prior.get("updatedAt").and_then(Value::as_u64))
        {
            return Err("Invalid claim history.".into());
        }
        latest.insert(identity, claim.clone());
        Ok(())
    });

    if result.is_err() || managed_aliases.iter().any(|alias| latest.contains_key(alias)) {
        return Err(op_failed(Some(Proof::PreEffect), "spawn_anchor_journal_invalid"));
    }
    for identity in latest.keys() {
        candidates.remove(identity);
    }
    Ok(())
}

// --- Bounded streaming evidence tokenizer ---

fn is_ascii_token_separator(byte: u8) -> bool {
    matches!(
        byte,
        b' ' | b'\t'
            | b'\n'
            | b'\r'
            | 0x0b
            | 0x0c
            | b'"'
            | b'\''
            | b'`'
            | b'\\'
            | b','
            | b';'
            | b'|'
            | b'='
            | b'('
            | b')'
            | b'['
            | b']'
            | b'{'
            | b'}'
            | b'<'
            | b'>'
    )
}

fn token_separator_length(bytes: &[u8], offset: usize) -> usize {
    let Some(&first) = bytes.get(offset) else { return 0 };
    if is_ascii_token_separator(first) {
        return 1;
    }
    let second = bytes.get(offset + 1).copied();
    let third = bytes.get(offset + 2).copied();
    if first == 0xc2 && second == Some(0xa0) {
        return 2;
    }
    if (first == 0xe1 && second == Some(0x9a) && third == Some(0x80))
        || (first == 0xe2
            && second == Some(0x80)
            && third.is_some_and(|t| (0x80..=0x8a).contains(&t) || matches!(t, 0xa8 | 0xa9 | 0xaf)))
        || (first == 0xe2 && second == Some(0x81) && third == Some(0x9f))
        || (first == 0xe3 && second == Some(0x80) && third == Some(0x80))
        || (first == 0xef && second == Some(0xbb) && third == Some(0xbf))
    {
        return 3;
    }
    0
}

fn evidence_tokens<F>(file: &Path, mut visit: F) -> Result<(), String>
where
    F: FnMut(&str),
{
    let mut handle = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(file)
        .map_err(|e| e.to_string())?;
    let meta = handle.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > MAX_EVIDENCE_BYTES as u64 {
        return Err("Evidence file is not a bounded regular file.".into());
    }

    let mut pending: Vec<u8> = Vec::new();
    let mut oversized = false;
    let mut bytes_read: usize = 0;
    let mut tail: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; STREAM_CHUNK_BYTES];

    let append = |pending: &mut Vec<u8>, oversized: &mut bool, fragment: &[u8]| {
        if *oversized || fragment.is_empty() {
            return;
        }
        if pending.len().saturating_add(fragment.len()) > MAX_SPAWN_IDEMPOTENCY_KEY_LENGTH * 4 {
            pending.clear();
            *oversized = true;
        } else {
            pending.extend_from_slice(fragment);
        }
    };

    let mut finish = |pending: &mut Vec<u8>, oversized: &mut bool| {
        if !*oversized && pending.is_empty() {
            return;
        }
        if !*oversized
            && !pending.is_empty()
            && let Ok(token) = std::str::from_utf8(pending)
            && !token.is_empty()
            && token.encode_utf16().count() <= MAX_SPAWN_IDEMPOTENCY_KEY_LENGTH
            && !token.chars().any(is_control_char)
        {
            visit(token);
        }
        pending.clear();
        *oversized = false;
    };

    let mut consume = |tail: &mut Vec<u8>,
                       pending: &mut Vec<u8>,
                       oversized: &mut bool,
                       chunk: &[u8],
                       final_chunk: bool| {
        let mut bytes = Vec::with_capacity(tail.len().saturating_add(chunk.len()));
        bytes.extend_from_slice(tail);
        bytes.extend_from_slice(chunk);
        let limit = if final_chunk {
            bytes.len()
        } else {
            bytes.len().saturating_sub(2)
        };
        let mut start = 0usize;
        let mut offset = 0usize;
        while offset < limit {
            let sep_len = token_separator_length(&bytes, offset);
            if sep_len == 0 {
                offset += 1;
            } else {
                append(pending, oversized, bytes.get(start..offset).unwrap_or(&[]));
                finish(pending, oversized);
                offset = offset.saturating_add(sep_len);
                start = offset;
            }
        }
        append(pending, oversized, bytes.get(start..offset).unwrap_or(&[]));
        *tail = bytes.get(offset..).unwrap_or(&[]).to_vec();
    };

    loop {
        let n = handle.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        bytes_read = bytes_read.saturating_add(n);
        if bytes_read > MAX_EVIDENCE_BYTES {
            return Err("Evidence exceeds the read limit.".into());
        }
        consume(&mut tail, &mut pending, &mut oversized, buf.get(..n).unwrap_or(&[]), false);
    }
    consume(&mut tail, &mut pending, &mut oversized, &[], true);
    finish(&mut pending, &mut oversized);
    Ok(())
}

fn scan_evidence_path(
    input: &Path,
    key: &[u8],
    candidates: &HashSet<String>,
    proven: &mut HashSet<String>,
    seen: &mut HashSet<PathBuf>,
    files_scanned: &mut usize,
    files_skipped: &mut usize,
) {
    let Some(file) = lexical_resolve(input) else {
        *files_skipped += 1;
        return;
    };
    if !seen.insert(file.clone()) {
        return;
    }
    let Ok(meta) = fs::symlink_metadata(&file) else {
        *files_skipped += 1;
        return;
    };
    if meta.is_dir() {
        let Ok(entries) = fs::read_dir(&file) else {
            *files_skipped += 1;
            return;
        };
        for entry in entries {
            match entry {
                Ok(child) => scan_evidence_path(
                    &child.path(),
                    key,
                    candidates,
                    proven,
                    seen,
                    files_scanned,
                    files_skipped,
                ),
                Err(_) => *files_skipped += 1,
            }
        }
        return;
    }
    // symlink_metadata intentionally skips symlinks (including symlinked directories).
    if !meta.is_file() || meta.len() > MAX_EVIDENCE_BYTES as u64 {
        *files_skipped += 1;
        return;
    }
    let mut matches: HashSet<String> = HashSet::new();
    let ok = evidence_tokens(&file, |token| {
        for identity in derive_spawn_anchor_identities(key, token) {
            if candidates.contains(&identity) {
                matches.insert(identity);
            }
        }
    });
    match ok {
        Ok(()) => {
            // Partial reads never contribute proof: commit only after the entire file succeeds.
            proven.extend(matches);
            *files_scanned += 1;
        }
        Err(_) => *files_skipped += 1,
    }
}

fn write_attestation(file: &Path, identities: &HashSet<String>) -> Result<(), Failure> {
    let Some(parent) = file.parent() else {
        return Err(op_failed(Some(Proof::PreEffect), "spawn_anchor_write_failed"));
    };
    let mut sorted: Vec<&str> = identities.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    let text = format!("{}\n", json!({ "version": 1, "identities": sorted }));
    if text.len() > LEDGER_MAX_BYTES {
        return Err(op_failed(Some(Proof::PreEffect), "spawn_anchor_write_failed"));
    }
    let temporary = parent.join(format!(".spawn-anchor-attestation-{}.tmp", uuid::Uuid::new_v4()));
    let mut created = false;
    let mut renamed = false;

    let write_res: std::io::Result<()> = (|| {
        let mut handle = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        created = true;
        handle.write_all(text.as_bytes())?;
        handle.sync_all()?;
        drop(handle);
        fs::rename(&temporary, file)?;
        renamed = true;
        #[cfg(unix)]
        {
            let dir = fs::File::open(parent)?;
            dir.sync_all()?;
        }
        Ok(())
    })();

    if write_res.is_err() {
        if created && !renamed {
            let _ = fs::remove_file(&temporary);
        }
        return Err(if renamed {
            op_failed(None, "spawn_anchor_publication_uncertain")
        } else {
            op_failed(Some(Proof::PreEffect), "spawn_anchor_write_failed")
        });
    }
    Ok(())
}

pub(crate) fn run_spawn_anchor_attestation(
    agent_dir_flag: Option<&str>,
    evidence: &[String],
    write: bool,
) -> Result<SpawnAnchorAttestationResult, Failure> {
    let agent_dir = resolve_agent_dir(agent_dir_flag.map(str::to_string)).ok_or_else(|| Failure {
        kind: Kind::Usage,
        proof: Some(Proof::PreEffect),
        references: vec![],
        diagnostics: vec![],
        session_close: false,
    })?;
    if !is_safe_agent_dir(&agent_dir.to_string_lossy()) {
        return Err(Failure {
            kind: Kind::Usage,
            proof: Some(Proof::PreEffect),
            references: vec![],
            diagnostics: vec![],
            session_close: false,
        });
    }
    let sdk_dir = agent_dir.join("sdk");
    // Never create a broker identity key here: read-only regular-file check only.
    let identity_path = sdk_dir.join("broker.identity");
    let key = read_bounded_regular_file(&identity_path, 4096)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|raw| decode_hex_key(raw.trim()))
        .ok_or_else(|| op_failed(Some(Proof::PreEffect), "spawn_anchor_identity_unavailable"))?;

    if evidence.is_empty() {
        return Err(Failure {
            kind: Kind::Usage,
            proof: Some(Proof::PreEffect),
            references: vec![],
            diagnostics: vec![],
            session_close: false,
        });
    }

    let attestation_path = sdk_dir.join("lifecycle-ledger.spawn-anchor-attestation.json");
    let attested = existing_attestation(&attestation_path)?;
    let mut candidates = candidate_identities(&sdk_dir.join("lifecycle-ledger.jsonl"))?;
    exclude_current_claims(&mut candidates, &sdk_dir.join("spawn-authority.jsonl"), &key)?;

    let mut already_attested = 0usize;
    for identity in &attested {
        if candidates.remove(identity) {
            already_attested += 1;
        }
    }

    let mut proven: HashSet<String> = HashSet::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut files_scanned = 0usize;
    let mut files_skipped = 0usize;
    for item in evidence {
        scan_evidence_path(
            Path::new(item),
            &key,
            &candidates,
            &mut proven,
            &mut seen,
            &mut files_scanned,
            &mut files_skipped,
        );
    }

    let written = write && !proven.is_empty();
    if written {
        let union: HashSet<String> = attested.union(&proven).cloned().collect();
        write_attestation(&attestation_path, &union)?;
    }

    Ok(SpawnAnchorAttestationResult {
        candidates: candidates.len(),
        proven: proven.len(),
        unproven: candidates.len().saturating_sub(proven.len()),
        already_attested,
        files_scanned,
        files_skipped,
        written,
        attestation_path: attestation_path.to_string_lossy().into_owned(),
    })
}

fn run_attest_spawn_anchors_cli(op: &Operation) -> u8 {
    let command: &[&str] = &["sdk", "broker", "attest-spawn-anchors"];
    let agent_dir_flag = op.str("agent-dir");
    match run_spawn_anchor_attestation(agent_dir_flag, op.multi("evidence"), op.has("write")) {
        Ok(result) => {
            let output = render_spawn_anchor_attestation(&result, op.json);
            let write_out = std::io::stdout().write_all(output.as_bytes());
            let write_err = if op.json && result.written {
                let notice = format!(
                    "{}\n",
                    spawn_anchor_attestation_restart_notice(&attestation_agent_dir(&result), cfg!(windows))
                );
                std::io::stderr().write_all(notice.as_bytes())
            } else {
                Ok(())
            };
            if write_out.is_err() || write_err.is_err() {
                let proof = if result.written { Proof::Completed } else { Proof::PreEffect };
                return emit_failure(
                    &op_failed(Some(proof), "spawn_anchor_output_failed"),
                    command,
                    op.json,
                    agent_dir_flag,
                );
            }
            0
        }
        Err(failure) => emit_failure(&failure, command, op.json, agent_dir_flag),
    }
}

fn run_broker_process(agent_dir: PathBuf, public_run: bool, json: bool, scope_agent_dir: Option<&str>) -> u8 {
    let runtime = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("gjcn sdk: cannot start the async runtime: {e}");
            return 1;
        }
    };
    let started_at_ms = now_ms();
    let code = runtime.block_on(gjc_broker::run::run_broker(agent_dir.clone(), public_run));
    if public_run
        && code == 1
        && let Some(info) = detect_broker_lock_refusal(&agent_dir, None, Some(started_at_ms))
    {
        if let Some(refusal_code) = info.refusal_code {
            let lpath = lock_path(&agent_dir);
            let owner_pid = read_lock(&lpath)
                .ok()
                .flatten()
                .map_or(0, |snap| snap.pid.max(0));
            let refusal = BrokerLockRefusedError {
                code: refusal_code,
                lock_path: lpath.to_string_lossy().into_owned(),
                owner_pid,
                message: String::new(),
            };
            let _ = std::io::stderr().write_all(broker_lock_refusal_report(&refusal).as_bytes());
        }
        let exit = emit_failure(
            &Failure {
                kind: Kind::BrokerUnavailable,
                proof: Some(Proof::PreEffect),
                references: vec![],
                diagnostics: vec!["lock_refused"],
                session_close: false,
            },
            &["sdk", "broker", "run"],
            json,
            scope_agent_dir,
        );
        std::process::exit(i32::from(exit));
    }
    // 남은 감시 스레드·소켓을 기다리지 않고 바로 나간다(종료 기록과 정리는 끝났다).
    std::process::exit(code);
}

/// `sdk broker-internal`·`sdk broker run`·`sdk broker attest-spawn-anchors`·`sdk session …`·`sdk spawn …`이면
/// 끝까지 실행해 종료 코드를 돌려준다. 아니면 `None`.
pub fn run(argv: &[String]) -> Option<u8> {
    if argv.first().map(String::as_str) != Some("sdk") {
        return None;
    }
    match argv.get(1).map(String::as_str) {
        Some("session") => crate::sdk_session::run(argv),
        Some("spawn") => crate::sdk_spawn::run(argv.get(2..).unwrap_or(&[])),
        Some("broker-internal") => {
            let rest = argv.get(2..).unwrap_or(&[]);
            if rest.iter().any(|a| a == "--help" || a == "-h") {
                return None;
            }
            let agent_dir = match rest {
                [flag, dir] if flag == "--agent-dir" && is_safe_agent_dir(dir) => Some(PathBuf::from(dir)),
                _ => None,
            };
            let Some(agent_dir) = agent_dir else {
                return Some(usage_failure(&["sdk"], false));
            };
            Some(run_broker_process(agent_dir, false, false, None))
        }
        Some("broker") => match crate::sdk_scan::scan_broker(argv.get(2..).unwrap_or(&[])) {
            Scan::Help => None,
            Scan::Usage { command, json } => Some(usage_failure(&command, json)),
            Scan::Operation(op) => match op.command.as_slice() {
                ["sdk", "broker", "attest-spawn-anchors"] => Some(run_attest_spawn_anchors_cli(&op)),
                ["sdk", "broker", "run"] => {
                    let flag = op.str("agent-dir");
                    let agent_dir = resolve_agent_dir(flag.map(str::to_string))
                        .filter(|d| is_safe_agent_dir(&d.to_string_lossy()));
                    let Some(agent_dir) = agent_dir else {
                        return Some(usage_failure(&["sdk", "broker", "run"], op.json));
                    };
                    Some(run_broker_process(agent_dir, true, op.json, flag))
                }
                _ => None,
            },
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn write_identity(dir: &Path, hex_key: &str) -> Vec<u8> {
        let sdk = dir.join("sdk");
        fs::create_dir_all(&sdk).unwrap();
        fs::write(sdk.join("broker.identity"), format!("{hex_key}\n")).unwrap();
        decode_hex_key(hex_key).unwrap()
    }

    fn write_ledger(dir: &Path, lines: &[Value]) {
        let sdk = dir.join("sdk");
        fs::create_dir_all(&sdk).unwrap();
        let body = lines
            .iter()
            .map(|v| serde_json::to_string(v).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(sdk.join("lifecycle-ledger.jsonl"), format!("{body}\n")).unwrap();
    }

    #[test]
    fn safe_agent_dir_grammar() {
        assert!(is_safe_agent_dir("/tmp/a"));
        assert!(!is_safe_agent_dir("rel"));
        assert!(!is_safe_agent_dir("-/x"));
        assert!(!is_safe_agent_dir("/tmp/a\nb"));
        assert!(!is_safe_agent_dir(&format!("/{}", "a".repeat(4096))));
    }

    #[test]
    fn restart_notice_quotes_posix_and_powershell() {
        let posix = spawn_anchor_attestation_restart_notice("/tmp/my agent's dir", false);
        assert!(posix.contains("'/tmp/my agent'\\''s dir'"));
        assert!(!posix.contains("PowerShell"));
        assert!(posix.contains("GJC_SDK_BROKER_AUTOSTART=0"));
        assert!(posix.contains("bun run restart:sdk-broker -- --agent-dir"));

        let ps = spawn_anchor_attestation_restart_notice("C:\\Users\\a'b\u{2018}c", true);
        assert!(ps.contains("'C:\\Users\\a''b\u{2018}\u{2018}c'"));
        assert!(ps.contains("quoted for PowerShell, not cmd.exe"));
    }

    #[test]
    fn attest_dry_run_and_write_union_and_skips_symlinks_and_journal_claims() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path().join("agent");
        let hex_key = "11".repeat(32);
        let key = write_identity(&agent, &hex_key);

        let id_proven_v3 = derive_spawn_anchor_identities(&key, "caller-key-alpha")[0].clone();
        let id_proven_v4 = derive_spawn_anchor_identities(&key, "caller-key-beta")[1].clone();
        let id_already = derive_spawn_anchor_identities(&key, "caller-key-existing")[0].clone();
        let id_claimed = derive_spawn_anchor_identities(&key, "caller-key-claimed")[0].clone();
        let id_unproven = "aa".repeat(32);

        // Pre-existing attestation containing id_already
        fs::write(
            agent.join("sdk").join("lifecycle-ledger.spawn-anchor-attestation.json"),
            format!("{}\n", json!({ "version": 1, "identities": [id_already] })),
        )
        .unwrap();

        // Ledger with 5 candidate-shaped accepted rows + 1 non-candidate row with operationKey
        let row = |id: &str| {
            json!({
                "version": 1,
                "identity": id,
                "requestHash": "bb".repeat(32),
                "state": "accepted",
                "ts": 1_700_000_000_000u64,
            })
        };
        write_ledger(
            &agent,
            &[
                row(&id_proven_v3),
                row(&id_proven_v4),
                row(&id_already),
                row(&id_claimed),
                row(&id_unproven),
                json!({
                    "version": 1,
                    "identity": "cc".repeat(32),
                    "requestHash": "bb".repeat(32),
                    "state": "accepted",
                    "operationKey": "session.create",
                    "ts": 1_700_000_000_001u64,
                }),
            ],
        );

        // Spawn authority journal claiming id_claimed so it is excluded from candidates
        let claim = json!({
            "version": 2,
            "claimId": "claim-1",
            "lifecycleIdentity": id_claimed,
            "bindingMac": "dd".repeat(32),
            "state": "prepared",
            "createdAt": 100u64,
            "updatedAt": 100u64,
        });
        let integrity = claim_integrity(&key, &claim, None);
        let journal_row = json!({
            "version": 1,
            "claim": claim,
            "integrity": integrity,
        });
        fs::write(
            agent.join("sdk").join("spawn-authority.jsonl"),
            format!("{}\n", canonical_json(&journal_row)),
        )
        .unwrap();

        // Evidence directory with one real file and one symlink (must be skipped)
        let ev_dir = tmp.path().join("evidence");
        fs::create_dir_all(&ev_dir).unwrap();
        let ev_file = ev_dir.join("log.txt");
        // Separate tokens with both ASCII and UTF-8 NBSP (\u{00a0}) + IDEOGRAPHIC SPACE (\u{3000})
        fs::write(&ev_file, "prefix\u{00a0}caller-key-alpha\u{3000}\"caller-key-beta\"").unwrap();
        let secret_target = tmp.path().join("outside.txt");
        fs::write(&secret_target, "caller-key-unproven").unwrap();
        symlink(&secret_target, ev_dir.join("link.txt")).unwrap();

        let agent_str = agent.to_string_lossy().into_owned();
        let ev_str = ev_dir.to_string_lossy().into_owned();

        // Dry run: written == false
        let dry = run_spawn_anchor_attestation(Some(&agent_str), std::slice::from_ref(&ev_str), false).unwrap();
        assert_eq!(dry.candidates, 3); // id_proven_v3, id_proven_v4, id_unproven (id_claimed excluded, id_already counted separately)
        assert_eq!(dry.already_attested, 1);
        assert_eq!(dry.proven, 2);
        assert_eq!(dry.unproven, 1);
        assert_eq!(dry.files_scanned, 1);
        assert_eq!(dry.files_skipped, 1);
        assert!(!dry.written);

        // Write run: written == true and file contains union of already + proven
        let written = run_spawn_anchor_attestation(Some(&agent_str), &[ev_str], true).unwrap();
        assert!(written.written);
        let on_disk: Value = serde_json::from_str(
            &fs::read_to_string(agent.join("sdk").join("lifecycle-ledger.spawn-anchor-attestation.json")).unwrap(),
        )
        .unwrap();
        let ids: HashSet<String> = on_disk["identities"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids.len(), 3);
        assert!(ids.contains(&id_already));
        assert!(ids.contains(&id_proven_v3));
        assert!(ids.contains(&id_proven_v4));

        // Text render includes restart notice when written
        let text = render_spawn_anchor_attestation(&written, false);
        assert!(text.contains("Takes effect at the next broker start"));
        assert!(text.contains("Written: true"));
    }

    #[test]
    fn attest_rejects_missing_identity_without_creating_one() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path().join("agent");
        fs::create_dir_all(agent.join("sdk")).unwrap();
        let err = run_spawn_anchor_attestation(
            Some(&agent.to_string_lossy()),
            &[tmp.path().to_string_lossy().into_owned()],
            false,
        )
        .unwrap_err();
        assert_eq!(err.kind, Kind::OperationFailed);
        assert_eq!(err.proof, Some(Proof::PreEffect));
        assert_eq!(err.diagnostics, vec!["spawn_anchor_identity_unavailable"]);
        assert!(!agent.join("sdk").join("broker.identity").exists());
    }

    #[test]
    fn attest_rejects_bad_existing_attestation_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path().join("agent");
        let _ = write_identity(&agent, &"22".repeat(32));
        fs::write(
            agent.join("sdk").join("lifecycle-ledger.spawn-anchor-attestation.json"),
            r#"{"version":1,"identities":["NOT-HEX"]}"#,
        )
        .unwrap();
        let err = run_spawn_anchor_attestation(
            Some(&agent.to_string_lossy()),
            &[tmp.path().to_string_lossy().into_owned()],
            false,
        )
        .unwrap_err();
        assert_eq!(err.diagnostics, vec!["spawn_anchor_attestation_invalid"]);
    }

    #[test]
    fn attest_rejects_tampered_spawn_authority_journal() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path().join("agent");
        let _ = write_identity(&agent, &"33".repeat(32));
        write_ledger(&agent, &[]);
        fs::write(
            agent.join("sdk").join("spawn-authority.jsonl"),
            r#"{"version":1,"claim":{"version":2,"claimId":"c","lifecycleIdentity":"id","bindingMac":"0000000000000000000000000000000000000000000000000000000000000000","state":"prepared","createdAt":1,"updatedAt":1},"integrity":"ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"}"#,
        )
        .unwrap();
        let err = run_spawn_anchor_attestation(
            Some(&agent.to_string_lossy()),
            &[tmp.path().to_string_lossy().into_owned()],
            false,
        )
        .unwrap_err();
        assert_eq!(err.diagnostics, vec!["spawn_anchor_journal_invalid"]);
    }

    #[test]
    fn attest_rejects_unsupported_ledger_version() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path().join("agent");
        let _ = write_identity(&agent, &"44".repeat(32));
        write_ledger(&agent, &[json!({ "version": 99 })]);
        let err = run_spawn_anchor_attestation(
            Some(&agent.to_string_lossy()),
            &[tmp.path().to_string_lossy().into_owned()],
            false,
        )
        .unwrap_err();
        assert_eq!(err.diagnostics, vec!["spawn_anchor_ledger_invalid"]);
    }
}

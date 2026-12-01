//! 관리형 소유자 감독자 묶음·SIGABRT 영수증 검증자. 원본 `gjc-runtime/managed-owner-supervisor.ts`·`managed-owner-binding.ts`의
//! `managedOwnerCommandDigest`·`isManagedOwnerCommand`·`isManagedOwnerBinding`·`isManagedOwnerSigabrtReceipt`.
//!
//! 묶음을 쓰는 감독자 본체는 `gjcn --internal-managed-owner-supervisor`(gjc-cli `managed_owner_supervisor.rs`)에 있고,
//! 이 파일은 읽기 측(선행 소유자 스캔 `owner_gen.rs`, 감독자 자기 검증)이 공유하는 순수 검사만 둔다.

use super::owner;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// 원본 `managedOwnerCommandDigest`: `JSON.stringify(command)`의 sha256.
pub fn command_digest(command: &[String]) -> String {
    let text = serde_json::to_string(command).unwrap_or_default();
    Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// 원본 `isManagedOwnerCommand`.
pub fn is_command(command: &[String]) -> bool {
    !command.is_empty() && !command[0].is_empty() && command.iter().all(|a| !a.contains('\0'))
}

fn timestamp_ok(v: &Value) -> bool {
    v.as_str().is_some_and(|s| {
        let canonical = regex::Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{3})?Z$").map(|r| r.is_match(s)).unwrap_or(false);
        canonical && owner::parse_ms(s).is_some() && owner::is_canonical_utc(s)
    })
}

fn nonempty(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty() && !s.contains('\0'))
}

fn positive_pid(v: Option<&Value>) -> bool {
    v.and_then(Value::as_i64).is_some_and(|p| p > 0)
}

const IDENTITY_KEYS: [&str; 5] = ["generation", "session_id", "run_id", "endpoint_incarnation", "child_token"];

fn exact_keys(o: &serde_json::Map<String, Value>, keys: &[&str]) -> bool {
    o.len() == keys.len() && keys.iter().all(|k| o.contains_key(*k))
}

/// 원본 `isManagedOwnerBinding`(기대 정체성 없이).
pub fn is_binding(value: &Value) -> bool {
    let Some(o) = value.as_object() else { return false };
    if o.get("schema_version").and_then(Value::as_i64) != Some(3) || !IDENTITY_KEYS.iter().all(|k| nonempty(o.get(*k))) || !positive_pid(o.get("supervisor_pid")) || !nonempty(o.get("supervisor_start_time")) || !o.get("created_at").is_some_and(timestamp_ok) {
        return false;
    }
    let base = ["schema_version", "binding_kind", "generation", "session_id", "run_id", "endpoint_incarnation", "child_token", "supervisor_pid", "supervisor_start_time", "created_at"];
    match o.get("binding_kind").and_then(Value::as_str) {
        Some("opaque") => exact_keys(o, &base),
        Some("recoverable") => {
            let mut keys = base.to_vec();
            keys.extend(["command", "command_sha256"]);
            let command: Option<Vec<String>> = o.get("command").and_then(Value::as_array).and_then(|a| a.iter().map(|v| v.as_str().map(str::to_string)).collect());
            exact_keys(o, &keys) && command.is_some_and(|c| is_command(&c) && o.get("command_sha256").and_then(Value::as_str) == Some(command_digest(&c).as_str()))
        }
        _ => false,
    }
}

/// 원본 `isManagedOwnerSigabrtReceipt`(되돌릴 수 있는 묶음 기준).
pub fn is_sigabrt_receipt(value: &Value, binding: &Value) -> bool {
    let (Some(o), Some(b)) = (value.as_object(), binding.as_object()) else { return false };
    let keys = ["schema_version", "generation", "session_id", "run_id", "endpoint_incarnation", "child_token", "command_sha256", "supervisor_pid", "supervisor_start_time", "child_pid", "child_start_time", "signal", "signal_number", "exit_code", "received_at"];
    b.get("binding_kind").and_then(Value::as_str) == Some("recoverable")
        && exact_keys(o, &keys)
        && o.get("schema_version").and_then(Value::as_i64) == Some(2)
        && IDENTITY_KEYS.iter().all(|k| o.get(*k) == b.get(*k))
        && o.get("command_sha256") == b.get("command_sha256")
        && o.get("supervisor_pid") == b.get("supervisor_pid")
        && o.get("supervisor_start_time") == b.get("supervisor_start_time")
        && positive_pid(o.get("child_pid"))
        && nonempty(o.get("child_start_time"))
        && o.get("signal").and_then(Value::as_str) == Some("SIGABRT")
        && o.get("signal_number").and_then(Value::as_i64) == Some(6)
        && o.get("exit_code").is_some_and(|c| c.is_null() || c.is_i64())
        && o.get("received_at").is_some_and(timestamp_ok)
}

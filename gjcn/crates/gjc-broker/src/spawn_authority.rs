//! spawn 권한 장부. 원본 `sdk/broker/spawn-authority.ts`(1254줄)의 `SpawnAuthorityStore`와 그 검증기.
//!
//! `<agent-dir>/sdk/spawn-authority.jsonl`에 덧붙기만 하는 저널이다. 한 줄은 `{claim, authority?, integrity, version:1}`
//! (키는 원본 `canonicalJson`대로 정렬)이고 `integrity`는 브로커 신원 키로 만든 HMAC-SHA256이다. 요청 내용(작업 글·권한 값)은
//! 어디에도 적지 않는다(`FORBIDDEN_FIELD`). 한 신원(`lifecycleIdentity`)의 상태는 허용된 간선으로만 움직이고, 저널을 다시 읽을 때
//! 모든 줄의 무결성·이력(같은 claimId, updatedAt 증가)을 다시 검증한다.
//!
//! 값은 원본과 같은 JSON 모양 그대로 `serde_json::Value`로 다룬다(키 순서·선택 칸 처리를 원본과 맞추기 위해서다).
//! 옮기지 않은 것: 시험 훅(`beforeSyncForTest` 등), 관리 작업 DAG용 `reserveManagedKeyAliases`(task.dag는 이 구현에 없다). 단 저널을 다시 읽을 때
//! 관리 키 예약 줄은 원본처럼 검증해 기억한다.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use hmac::{Hmac, Mac};
use serde_json::{Map, Value};
use sha2::Sha256;

use crate::ledger::canonical_json;

const CLAIM_STATES: [&str; 9] = ["prepared", "substrate_starting", "authority_active", "seed_prepared", "dispatching", "accepted", "pre_send_rejected", "uncertain", "closed"];
const SEED_PHASES: [&str; 5] = ["prepared", "dispatching", "accepted", "pre_send_rejected", "uncertain"];
const Q26_STATUSES: [&str; 5] = ["accepted", "in_flight", "terminal_ok", "failed", "unknown"];
const CLOSE_STATES: [&str; 4] = ["active", "close_requested", "closed", "uncertain"];
const CLAIM_KEYS: [&str; 14] = ["version", "claimId", "lifecycleIdentity", "requestBindingMac", "bindingMac", "state", "failure", "preSendLease", "childId", "substrateProof", "seed", "authorityRef", "createdAt", "updatedAt"];
const SEED_KEYS: [&str; 8] = ["version", "phase", "clientRef", "commandId", "turnId", "acceptedAt", "lastQ26Status", "observedAt"];
const AUTHORITY_KEYS: [&str; 26] = [
    "version", "authorityId", "claimId", "childId", "ownerSessionId", "lifecycleIdentity", "substrateKind", "providerIdentity", "nativeSessionId", "pid", "processIncarnation", "ownerGeneration", "stateFileProof", "endpointGeneration", "endpointPid", "endpointIncarnation",
    "endpointCwd", "endpointStateRoot", "endpointStateRootIdentity", "closeState", "orphanedAt", "orphanRecoveredAt", "closeRequestedAt", "closedAt", "createdAt", "updatedAt",
];
const PROOF_KEYS: [&str; 7] = ["substrateKind", "providerIdentity", "nativeSessionId", "pid", "processIncarnation", "ownerGeneration", "stateFileProof"];
const SUBSTRATE_KINDS: [&str; 3] = ["tmux", "psmux", "headless"];
/// 원본 `FORBIDDEN_FIELD`(대소문자 무시 부분 일치).
const FORBIDDEN_FIELD: [&str; 12] = ["task", "prompt", "capability", "idempotency", "fingerprint", "requesthash", "digest", "credential", "token", "secret", "password", "stderr"];
const MAX_SAFE: u64 = 9_007_199_254_740_991;

/// 전이 간선(원본 `TRANSITION_EDGES`).
fn edges(from: &str) -> &'static [&'static str] {
    match from {
        "prepared" => &["substrate_starting", "pre_send_rejected", "uncertain", "closed"],
        "substrate_starting" => &["substrate_starting", "authority_active", "pre_send_rejected", "uncertain", "closed"],
        "authority_active" => &["seed_prepared", "pre_send_rejected", "uncertain", "closed"],
        "seed_prepared" => &["dispatching", "pre_send_rejected", "uncertain", "closed"],
        "dispatching" => &["accepted", "pre_send_rejected", "uncertain", "closed"],
        "accepted" | "pre_send_rejected" => &["uncertain", "closed"],
        "uncertain" => &["pre_send_rejected", "closed"],
        _ => &[],
    }
}

fn has_only_keys(map: &Map<String, Value>, keys: &[&str]) -> bool {
    map.keys().all(|key| keys.contains(&key.as_str()) && !FORBIDDEN_FIELD.iter().any(|bad| key.to_ascii_lowercase().contains(bad)))
}

fn is_opaque(value: Option<&Value>) -> bool {
    value.and_then(Value::as_str).is_some_and(|s| !s.is_empty() && s.encode_utf16().count() <= 512)
}

fn is_timestamp(value: Option<&Value>) -> bool {
    value.is_some_and(|v| v.as_u64().is_some_and(|n| n <= MAX_SAFE))
}

fn is_positive(value: Option<&Value>) -> bool {
    value.is_some_and(|v| v.as_u64().is_some_and(|n| (1..=MAX_SAFE).contains(&n)))
}

fn is_hex64(value: Option<&Value>) -> bool {
    value.and_then(Value::as_str).is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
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
                && (is_opaque(Some(field)) || field.as_u64().is_some_and(|n| n <= MAX_SAFE))
        })
}

/// 원본 `isSpawnSubstrateProof`.
pub fn is_substrate_proof(value: &Value) -> bool {
    let Some(proof) = value.as_object() else { return false };
    proof.keys().all(|k| PROOF_KEYS.contains(&k.as_str()))
        && str_of(proof, "substrateKind").is_some_and(|k| SUBSTRATE_KINDS.contains(&k))
        && is_opaque(proof.get("providerIdentity"))
        && proof.get("nativeSessionId").is_none_or(|v| is_opaque(Some(v)))
        && proof.get("pid").is_none_or(|v| is_positive(Some(v)))
        && proof.get("processIncarnation").is_none_or(|v| is_opaque(Some(v)))
        && proof.get("ownerGeneration").is_none_or(|v| v.as_u64().is_some_and(|n| n <= MAX_SAFE))
        && proof.get("stateFileProof").is_none_or(is_state_file_proof)
        && (proof.contains_key("nativeSessionId") || (proof.contains_key("pid") && proof.contains_key("processIncarnation")))
}

/// 원본 `isSeed`.
pub fn is_seed(value: &Value) -> bool {
    let Some(seed) = value.as_object() else { return false };
    if !has_only_keys(seed, &SEED_KEYS)
        || seed.get("version") != Some(&Value::from(2))
        || !str_of(seed, "phase").is_some_and(|p| SEED_PHASES.contains(&p))
        || !is_opaque(seed.get("clientRef"))
        || seed.get("commandId").is_some_and(|v| !is_opaque(Some(v)))
        || seed.get("turnId").is_some_and(|v| !is_opaque(Some(v)))
        || seed.get("acceptedAt").is_some_and(|v| !is_timestamp(Some(v)))
        || seed.get("lastQ26Status").is_some_and(|v| !v.as_str().is_some_and(|s| Q26_STATUSES.contains(&s)))
        || seed.get("observedAt").is_some_and(|v| !is_timestamp(Some(v)))
    {
        return false;
    }
    match str_of(seed, "phase") {
        Some("accepted") => is_opaque(seed.get("commandId")) && is_opaque(seed.get("turnId")) && is_timestamp(seed.get("acceptedAt")),
        Some("prepared" | "dispatching" | "pre_send_rejected") => !seed.contains_key("commandId") && !seed.contains_key("turnId") && !seed.contains_key("acceptedAt"),
        _ => true,
    }
}

/// 원본 `isSpawnAuthorityV1`.
pub fn is_authority(value: &Value) -> bool {
    let Some(a) = value.as_object() else { return false };
    let opt_opaque = |key: &str| a.get(key).is_none_or(|v| is_opaque(Some(v)));
    let opt_pos = |key: &str| a.get(key).is_none_or(|v| is_positive(Some(v)));
    let opt_ts = |key: &str| a.get(key).is_none_or(|v| is_timestamp(Some(v)));
    let close_state = str_of(a, "closeState");
    has_only_keys(a, &AUTHORITY_KEYS)
        && a.get("version") == Some(&Value::from(1))
        && ["authorityId", "claimId", "childId", "ownerSessionId", "lifecycleIdentity", "providerIdentity"].iter().all(|k| is_opaque(a.get(*k)))
        && str_of(a, "substrateKind").is_some_and(|k| SUBSTRATE_KINDS.contains(&k))
        && a.get("endpointGeneration").is_none_or(|v| v.as_u64().is_some_and(|n| n <= MAX_SAFE))
        && opt_pos("endpointPid")
        && opt_opaque("endpointIncarnation")
        && opt_opaque("endpointCwd")
        && opt_opaque("endpointStateRoot")
        && opt_opaque("endpointStateRootIdentity")
        && opt_opaque("nativeSessionId")
        && opt_pos("pid")
        && opt_opaque("processIncarnation")
        && a.get("ownerGeneration").is_none_or(|v| v.as_u64().is_some_and(|n| n <= MAX_SAFE))
        && a.get("stateFileProof").is_none_or(is_state_file_proof)
        && (a.contains_key("nativeSessionId") || (a.contains_key("pid") && a.contains_key("processIncarnation")))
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

fn seed_phase(claim: &Map<String, Value>) -> Option<&str> {
    claim.get("seed").and_then(Value::as_object).and_then(|s| str_of(s, "phase"))
}

fn has_claim_state_shape(claim: &Map<String, Value>) -> bool {
    let child = claim.contains_key("childId");
    let seed = claim.contains_key("seed");
    let authority_ref = claim.contains_key("authorityRef");
    match str_of(claim, "state") {
        Some("prepared") => !child && !seed && !authority_ref,
        Some("substrate_starting") => child && !seed && !authority_ref,
        Some("authority_active") => child && !seed && authority_ref,
        Some("seed_prepared") => child && authority_ref && seed_phase(claim) == Some("prepared"),
        Some("dispatching") => child && authority_ref && seed_phase(claim) == Some("dispatching"),
        Some("accepted") => child && authority_ref && seed_phase(claim) == Some("accepted"),
        Some("pre_send_rejected") => !seed || seed_phase(claim) == Some("pre_send_rejected"),
        Some("uncertain") => !seed || seed_phase(claim) == Some("uncertain"),
        Some("closed") => true,
        _ => false,
    }
}

/// 원본 `isSpawnSubstrateFailure`.
pub fn is_failure(value: &Value) -> bool {
    let Some(f) = value.as_object() else { return false };
    f.keys().all(|k| matches!(k.as_str(), "substrateKind" | "code" | "message"))
        && str_of(f, "substrateKind").is_some_and(|k| SUBSTRATE_KINDS.contains(&k))
        && is_opaque(f.get("code"))
        && is_opaque(f.get("message"))
        && str_of(f, "message").is_some_and(|m| m.encode_utf16().count() <= 2048)
}

/// 원본 `isSpawnClaimV2`.
pub fn is_claim(value: &Value) -> bool {
    let Some(claim) = value.as_object() else { return false };
    let lease_ok = claim.get("preSendLease").is_none_or(|lease| {
        lease.as_object().is_some_and(|l| l.keys().all(|k| k == "epoch" || k == "status") && is_opaque(l.get("epoch")) && matches!(str_of(l, "status"), Some("owned" | "consumed")))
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
        && claim.get("failure").is_none_or(is_failure)
        && is_timestamp(claim.get("createdAt"))
        && is_timestamp(claim.get("updatedAt"))
        && claim.get("updatedAt").and_then(Value::as_u64) >= claim.get("createdAt").and_then(Value::as_u64);
    typed && has_claim_state_shape(claim)
}

fn matching_authority(claim: &Map<String, Value>, authority: Option<&Map<String, Value>>) -> bool {
    authority.is_some_and(|a| {
        claim.get("authorityRef") == a.get("authorityId") && claim.get("claimId") == a.get("claimId") && claim.get("lifecycleIdentity") == a.get("lifecycleIdentity") && claim.get("childId") == a.get("childId")
    })
}

/// 권한 기록의 "묶음"(닫힘 상태·시각을 뺀 나머지). 원본 `authorityBinding`.
fn authority_binding(authority: &Map<String, Value>) -> String {
    let mut binding = authority.clone();
    for key in ["closeState", "orphanedAt", "orphanRecoveredAt", "closeRequestedAt", "closedAt", "createdAt", "updatedAt"] {
        binding.shift_remove(key);
    }
    canonical_json(&Value::Object(binding))
}

fn same_authority_binding(left: &Map<String, Value>, right: &Map<String, Value>) -> bool {
    authority_binding(left) == authority_binding(right)
}

fn same_seed_identity(left: &Value, right: &Value) -> bool {
    left.get("version") == right.get("version") && left.get("clientRef") == right.get("clientRef")
}

fn hmac_hex(key: &[u8], text: &str) -> String {
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(key) else { return String::new() };
    mac.update(text.as_bytes());
    crate::hex(&mac.finalize().into_bytes())
}

fn claim_integrity(key: &[u8], claim: &Value, authority: Option<&Value>) -> String {
    let mut body = Map::new();
    body.insert("claim".into(), claim.clone());
    if let Some(authority) = authority {
        body.insert("authority".into(), authority.clone());
    }
    hmac_hex(key, &canonical_json(&Value::Object(body)))
}

fn reservation_integrity(key: &[u8], reservation: &Map<String, Value>) -> String {
    let mut facts = reservation.clone();
    facts.shift_remove("integrity");
    hmac_hex(key, &canonical_json(&Value::Object(facts)))
}

/// 시간 상수 비교는 아니지만 두 값 모두 이 브로커가 만든 hex라 공개 입력과 비교하지 않는다. 원본은 `timingSafeEqual`을 쓴다.
fn equal_hex(left: &str, right: &str) -> bool {
    left.len() == right.len() && left.bytes().zip(right.bytes()).fold(0u8, |acc, (a, b)| acc | (a.to_ascii_lowercase() ^ b.to_ascii_lowercase())) == 0
}

/// `claimOrJoin`의 결정(원본 `SpawnClaimDecision`).
#[derive(Debug, Clone)]
pub enum Decision {
    Owner { claim: Value, recovery: bool },
    InProgress(Value),
    Replay(Value),
    Terminal(Value),
    TerminalUncertain(Value),
    IdempotencyConflict,
    ManagedKeyConflict,
}

/// 허용된 상태 간선 한 번의 요청(원본 `SpawnClaimTransition`).
#[derive(Debug, Clone, Default)]
pub struct Transition {
    pub claim_id: String,
    pub from: &'static str,
    pub to: &'static str,
    pub lease_epoch: Option<String>,
    pub child_id: Option<String>,
    pub substrate_proof: Option<Value>,
    pub seed: Option<Value>,
    pub failure: Option<Value>,
    pub authority: Option<Value>,
    pub proven_no_handoff: bool,
}

impl Transition {
    pub fn new(claim_id: &str, from: &'static str, to: &'static str) -> Transition {
        Transition { claim_id: claim_id.to_string(), from, to, ..Default::default() }
    }
}

/// 전이 거절 이유(원본 `SpawnAuthorityTransitionError.code`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionError {
    ClaimNotFound,
    StaleTransition,
    IllegalTransition,
    InvalidTransition,
}

/// 전이 결과: 새 claim과(있으면) authority.
#[derive(Debug, Clone)]
pub struct Advanced {
    pub claim: Value,
    pub authority: Option<Value>,
}

#[derive(Default)]
struct Inner {
    latest: HashMap<String, Value>,
    /// `claims()` 반환 순서(JS `Map`: 처음 넣은 순서).
    order: Vec<String>,
    authorities: HashMap<String, Value>,
    managed_key_aliases: HashMap<String, HashMap<String, String>>,
    managed_identity_bindings: HashMap<String, (Vec<String>, String)>,
    active: HashSet<String>,
}

/// 덧붙기 전용 spawn 권한 저널(원본 `SpawnAuthorityStore`). 모든 메서드가 동기(파일 쓰기 + fsync)이므로 비동기 호출자는 `spawn_blocking`으로 부른다.
pub struct SpawnStore {
    file: PathBuf,
    key: Vec<u8>,
    inner: Mutex<Inner>,
}

fn io(error: &std::io::Error) -> String {
    error.to_string()
}

fn timestamp_after(current: u64) -> Result<u64, String> {
    if current >= MAX_SAFE {
        return Err("Spawn authority timestamp cannot advance.".into());
    }
    Ok(crate::now_ms().max(current + 1))
}

/// 자식 세션 1개의 생성 마스터와 등록 시점의 정규 `stateRoot` 집합(원본 `SpawnOwnerRecord`, #7958/#7967).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnOwnerRecord {
    pub owner_session_id: String,
    pub state_roots: HashSet<String>,
}

impl SpawnOwnerRecord {
    /// 행의 `stateRoot`를 실경로로 해석(실패 시 어휘 정규화)해 등록 시점의 `endpointStateRootIdentity` 집합과 대조한다.
    pub fn matches_state_root(&self, row_state_root: &str) -> bool {
        if self.state_roots.is_empty() {
            return false;
        }
        let resolved = std::fs::canonicalize(row_state_root)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| crate::ops_lifecycle::js_resolve(row_state_root));
        self.state_roots.contains(&resolved)
    }
}

/// 경로의 정규 실경로만 반환한다(어휘 fallback 없음 — 심볼릭 링크 재지정 위조 방지, #7958/#7967).
pub fn canonical_state_root_identity(path: &str) -> Option<String> {
    std::fs::canonicalize(path).ok().map(|p| p.to_string_lossy().into_owned())
}

impl SpawnStore {
    pub fn new(agent_dir: &Path, broker_identity_key: &str) -> Result<SpawnStore, String> {
        if broker_identity_key.len() != 64 || !broker_identity_key.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("Broker identity key is invalid.".into());
        }
        let key = (0..32).map(|i| u8::from_str_radix(&broker_identity_key[2 * i..2 * i + 2], 16).map_err(|e| e.to_string())).collect::<Result<Vec<u8>, String>>()?;
        Ok(SpawnStore { file: agent_dir.join("sdk").join("spawn-authority.jsonl"), key, inner: Mutex::new(Inner::default()) })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn claims(&self) -> Vec<Value> {
        let inner = self.lock();
        inner.order.iter().filter_map(|id| inner.latest.get(id).cloned()).collect()
    }

    pub fn claim(&self, identity: &str) -> Option<Value> {
        self.lock().latest.get(identity).cloned()
    }

    pub fn authority(&self, identity: &str) -> Option<Value> {
        self.lock().authorities.get(identity).cloned()
    }

    /// 자식 세션 id별로 낳은 마스터와 등록 시점 정규 stateRoot 집합(원본 `spawnOwnersByChild`, #7958/#7967).
    /// 서로 다른 소유자를 가리키는 기록이 둘 이상이면 뺀다. `endpointStateRootIdentity`가 없는 기록은 어떤 행에도 귀속하지 않는다.
    pub fn spawn_owners_by_child(&self) -> HashMap<String, SpawnOwnerRecord> {
        let inner = self.lock();
        let mut owners: HashMap<String, SpawnOwnerRecord> = HashMap::new();
        let mut conflicted: HashSet<String> = HashSet::new();
        for authority in inner.authorities.values().filter_map(Value::as_object) {
            let (Some(child), Some(owner)) = (str_of(authority, "childId"), str_of(authority, "ownerSessionId")) else { continue };
            let root_id = str_of(authority, "endpointStateRootIdentity");
            match owners.get_mut(child) {
                Some(prior) if prior.owner_session_id != owner => {
                    conflicted.insert(child.to_string());
                }
                Some(prior) => {
                    if let Some(root_id) = root_id {
                        prior.state_roots.insert(root_id.to_string());
                    }
                }
                None => {
                    let mut state_roots = HashSet::new();
                    if let Some(root_id) = root_id {
                        state_roots.insert(root_id.to_string());
                    }
                    owners.insert(
                        child.to_string(),
                        SpawnOwnerRecord {
                            owner_session_id: owner.to_string(),
                            state_roots,
                        },
                    );
                }
            }
        }
        for child in conflicted {
            owners.remove(&child);
        }
        owners
    }

    /// 저널을 읽어 메모리를 다시 만든다(원본 `open`). 줄 하나라도 깨졌거나 무결성·이력이 어긋나면 통째로 거절한다.
    pub fn open(&self) -> Result<(), String> {
        if let Some(dir) = self.file.parent() {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| io(&e))?;
        }
        let mut inner = self.lock();
        *inner = Inner::default();
        let source = match std::fs::read_to_string(&self.file) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(io(&e)),
        };
        for line in source.split('\n').filter(|l| !l.is_empty()) {
            let row: Value = serde_json::from_str(line).map_err(|_| "Spawn authority journal contains malformed durable evidence.".to_string())?;
            self.replay_row(&mut inner, &row)?;
        }
        if inner.managed_key_aliases.keys().any(|alias| inner.latest.contains_key(alias)) {
            return Err("Spawn authority journal aliases an ordinary claim.".into());
        }
        Ok(())
    }

    fn is_reservation(&self, row: &Value) -> bool {
        let Some(map) = row.as_object() else { return false };
        let aliases = map.get("aliasIdentities").and_then(Value::as_array);
        map.keys().all(|k| matches!(k.as_str(), "version" | "kind" | "aliasIdentities" | "managedIdentity" | "controlRoot" | "integrity"))
            && map.get("version") == Some(&Value::from(1))
            && str_of(map, "kind") == Some("managed_key_reservation")
            && aliases.is_some_and(|a| {
                let names: Vec<&str> = a.iter().filter_map(Value::as_str).collect();
                let mut sorted = names.clone();
                sorted.sort_unstable();
                sorted.dedup();
                !a.is_empty() && names.len() == a.len() && a.iter().all(|v| is_hex64(Some(v))) && sorted == names
            })
            && is_hex64(map.get("managedIdentity"))
            && str_of(map, "controlRoot").is_some_and(|r| Path::new(r).is_absolute() && Path::new(r).components().collect::<PathBuf>() == Path::new(r))
            && str_of(map, "integrity").is_some_and(|i| is_hex64(Some(&Value::from(i))) && equal_hex(i, &reservation_integrity(&self.key, map)))
    }

    fn replay_row(&self, inner: &mut Inner, row: &Value) -> Result<(), String> {
        if self.is_reservation(row) {
            let map = row.as_object().ok_or("Spawn authority journal managed key history is invalid.")?;
            let managed = str_of(map, "managedIdentity").unwrap_or_default().to_string();
            let root = str_of(map, "controlRoot").unwrap_or_default().to_string();
            let aliases: Vec<String> = map.get("aliasIdentities").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
            // 같은 managedIdentity의 두 번째 예약은 원본도 거절한다(`if (prior) return false`).
            if inner.managed_identity_bindings.contains_key(&managed) {
                return Err("Spawn authority journal managed key history is invalid.".into());
            }
            inner.managed_identity_bindings.insert(managed.clone(), (aliases.clone(), root.clone()));
            for alias in aliases {
                inner.managed_key_aliases.entry(alias).or_default().insert(managed.clone(), root.clone());
            }
            return Ok(());
        }
        let bad = || "Spawn authority journal contains invalid durable evidence.".to_string();
        let map = row.as_object().ok_or_else(bad)?;
        let claim = map.get("claim").ok_or_else(bad)?;
        let authority = map.get("authority");
        let valid = map.keys().all(|k| matches!(k.as_str(), "version" | "claim" | "authority" | "integrity"))
            && map.get("version") == Some(&Value::from(1))
            && is_claim(claim)
            && authority.is_none_or(is_authority)
            && authority.is_none_or(|a| matching_authority(claim.as_object().unwrap_or(&Map::new()), a.as_object()))
            && str_of(map, "integrity").is_some_and(|i| is_hex64(Some(&Value::from(i))) && equal_hex(i, &claim_integrity(&self.key, claim, authority)));
        if !valid {
            return Err(bad());
        }
        let identity = claim.get("lifecycleIdentity").and_then(Value::as_str).unwrap_or_default().to_string();
        if let Some(prior) = inner.latest.get(&identity) {
            if prior.get("claimId") != claim.get("claimId") || claim.get("updatedAt").and_then(Value::as_u64) <= prior.get("updatedAt").and_then(Value::as_u64) {
                return Err("Spawn authority journal claim history is invalid.".into());
            }
        } else {
            inner.order.push(identity.clone());
        }
        inner.latest.insert(identity.clone(), claim.clone());
        match authority {
            Some(a) => {
                inner.authorities.insert(identity, a.clone());
            }
            None => {
                inner.authorities.remove(&identity);
            }
        }
        Ok(())
    }

    /// 한 줄을 덧붙이고 파일·폴더를 fsync한다. 실패하면 쓰기 전 길이로 되돌린다(원본 `#appendRow`).
    fn append_row(&self, row: &Value) -> Result<(), String> {
        let prior_size = match std::fs::metadata(&self.file) {
            Ok(meta) => meta.len(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(e) => return Err(io(&e)),
        };
        let mut handle = std::fs::OpenOptions::new().append(true).create(true).mode(0o600).open(&self.file).map_err(|e| io(&e))?;
        let written = (|| -> std::io::Result<()> {
            handle.write_all(format!("{}\n", canonical_json(row)).as_bytes())?;
            handle.sync_all()?;
            if let Some(dir) = self.file.parent() {
                std::fs::File::open(dir)?.sync_all()?;
            }
            Ok(())
        })();
        if let Err(error) = written {
            let rollback = handle.set_len(prior_size).and_then(|()| handle.sync_all());
            return Err(if rollback.is_err() { "Spawn authority journal append failed and its rollback could not be completed.".to_string() } else { io(&error) });
        }
        Ok(())
    }

    fn append(&self, inner: &mut Inner, claim: &Value, authority: Option<&Value>) -> Result<(), String> {
        let claim_map = claim.as_object().ok_or("Refusing to persist invalid spawn authority evidence.")?;
        if !is_claim(claim) || authority.is_some_and(|a| !matching_authority(claim_map, a.as_object())) {
            return Err("Refusing to persist invalid spawn authority evidence.".into());
        }
        let mut row = Map::new();
        row.insert("version".into(), 1.into());
        row.insert("claim".into(), claim.clone());
        if let Some(a) = authority {
            row.insert("authority".into(), a.clone());
        }
        row.insert("integrity".into(), claim_integrity(&self.key, claim, authority).into());
        self.append_row(&Value::Object(row))?;
        let identity = str_of(claim_map, "lifecycleIdentity").unwrap_or_default().to_string();
        if !inner.latest.contains_key(&identity) {
            inner.order.push(identity.clone());
        }
        inner.latest.insert(identity.clone(), claim.clone());
        match authority {
            Some(a) => {
                inner.authorities.insert(identity, a.clone());
            }
            None => {
                inner.authorities.remove(&identity);
            }
        }
        Ok(())
    }
}


impl SpawnStore {
    /// 새 claim을 소유하거나 기존 claim에 합류한다(원본 `claimOrJoin`). `binding_mac`이 없으면 기존 claim에만 합류할 수 있다.
    pub fn claim_or_join(&self, identity: &str, binding_mac: Option<&str>, request_binding_mac: &str) -> Result<Decision, String> {
        let hex64 = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
        if identity.is_empty() || identity.encode_utf16().count() > 512 || binding_mac.is_some_and(|m| !hex64(m)) || !hex64(request_binding_mac) {
            return Err("Invalid opaque spawn claim key.".into());
        }
        let mut inner = self.lock();
        if inner.managed_key_aliases.contains_key(identity) {
            return Ok(Decision::ManagedKeyConflict);
        }
        let Some(current) = inner.latest.get(identity).cloned() else {
            let binding_mac = binding_mac.ok_or("A canonical spawn binding is required for a new claim.")?;
            let now = crate::now_ms();
            let claim = serde_json::json!({
                "version": 2,
                "claimId": crate::rand_base64url(24),
                "lifecycleIdentity": identity,
                "requestBindingMac": request_binding_mac,
                "bindingMac": binding_mac,
                "state": "prepared",
                "preSendLease": {"epoch": crate::rand_base64url(24), "status": "owned"},
                "createdAt": now,
                "updatedAt": now,
            });
            self.append(&mut inner, &claim, None)?;
            inner.active.insert(identity.to_string());
            return Ok(Decision::Owner { claim, recovery: false });
        };
        let cur = current.as_object().ok_or("invalid claim")?;
        let request_matches = match str_of(cur, "requestBindingMac") {
            Some(mac) => equal_hex(mac, request_binding_mac),
            None => equal_hex(str_of(cur, "bindingMac").unwrap_or_default(), request_binding_mac),
        };
        if !request_matches || binding_mac.is_some_and(|m| !equal_hex(str_of(cur, "bindingMac").unwrap_or_default(), m)) {
            return Ok(Decision::IdempotencyConflict);
        }
        if inner.active.contains(identity) {
            return Ok(Decision::InProgress(current));
        }
        let state = str_of(cur, "state").unwrap_or_default();
        if state == "prepared" || (state == "seed_prepared" && seed_phase(cur) == Some("prepared")) {
            // 사전 전송 단계의 claim은 임대를 새로 돌려 이어 받는다.
            let mut rotated = cur.clone();
            rotated.insert("preSendLease".into(), serde_json::json!({"epoch": crate::rand_base64url(24), "status": "owned"}));
            rotated.insert("updatedAt".into(), timestamp_after(cur.get("updatedAt").and_then(Value::as_u64).unwrap_or(0))?.into());
            let rotated = Value::Object(rotated);
            let authority = inner.authorities.get(identity).cloned();
            self.append(&mut inner, &rotated, authority.as_ref())?;
            inner.active.insert(identity.to_string());
            return Ok(Decision::Owner { claim: rotated, recovery: true });
        }
        Ok(match state {
            "uncertain" => Decision::TerminalUncertain(current),
            "accepted" | "pre_send_rejected" | "closed" => Decision::Terminal(current),
            _ => Decision::Replay(current),
        })
    }

    /// 허용된 간선 하나를 fsync한다. 호출자는 claim을 제자리에서 고칠 수 없다(원본 `persistTransition`).
    pub fn persist_transition(&self, identity: &str, t: &Transition) -> Result<Advanced, TransitionError> {
        let mut inner = self.lock();
        let current = inner.latest.get(identity).cloned().ok_or(TransitionError::ClaimNotFound)?;
        let cur = current.as_object().ok_or(TransitionError::InvalidTransition)?;
        if str_of(cur, "claimId") != Some(t.claim_id.as_str()) || str_of(cur, "state") != Some(t.from) {
            return Err(TransitionError::StaleTransition);
        }
        if !edges(t.from).contains(&t.to) {
            return Err(TransitionError::IllegalTransition);
        }
        let invalid = TransitionError::InvalidTransition;
        let current_authority = inner.authorities.get(identity).cloned();
        let mut next_authority = current_authority.clone();
        let mut next = cur.clone();
        let no_extras = |t: &Transition, allow_seed: bool, allow_failure: bool, allow_authority: bool, allow_child: bool| {
            (allow_seed || t.seed.is_none()) && (allow_failure || t.failure.is_none()) && (allow_authority || t.authority.is_none()) && (allow_child || t.child_id.is_none())
        };
        let seed_of = |cur: &Map<String, Value>| cur.get("seed").cloned();
        match t.to {
            "substrate_starting" => {
                let child_ok = t.child_id.as_deref().is_some_and(|c| is_opaque(Some(&Value::from(c))));
                if !child_ok
                    || !no_extras(t, false, false, false, true)
                    || t.substrate_proof.as_ref().is_some_and(|p| !is_substrate_proof(p))
                    || (t.from == "prepared" && t.substrate_proof.is_some())
                    || (t.from == "substrate_starting" && t.substrate_proof.is_none())
                    || (t.from == "substrate_starting" && t.child_id.as_deref() != str_of(cur, "childId"))
                {
                    return Err(invalid);
                }
                next.insert("state".into(), "substrate_starting".into());
                next.insert("childId".into(), t.child_id.clone().unwrap_or_default().into());
                if let Some(proof) = &t.substrate_proof {
                    next.insert("substrateProof".into(), proof.clone());
                }
            }
            "authority_active" => {
                let authority = t.authority.as_ref().filter(|a| is_authority(a)).ok_or(invalid)?;
                let a = authority.as_object().ok_or(invalid)?;
                if !t.child_id.as_deref().is_some_and(|c| is_opaque(Some(&Value::from(c))))
                    || str_of(a, "claimId") != str_of(cur, "claimId")
                    || str_of(a, "lifecycleIdentity") != str_of(cur, "lifecycleIdentity")
                    || str_of(a, "childId") != t.child_id.as_deref()
                    || str_of(a, "closeState") != Some("active")
                    || str_of(cur, "childId") != t.child_id.as_deref()
                    || t.seed.is_some()
                {
                    return Err(invalid);
                }
                next_authority = Some(authority.clone());
                next.insert("state".into(), "authority_active".into());
                next.insert("authorityRef".into(), a.get("authorityId").cloned().unwrap_or(Value::Null));
            }
            "seed_prepared" => {
                let seed = t.seed.as_ref().filter(|s| is_seed(s) && s.get("phase") == Some(&Value::from("prepared"))).ok_or(invalid)?;
                if !matching_authority(cur, current_authority.as_ref().and_then(Value::as_object)) || t.child_id.is_some() || t.authority.is_some() {
                    return Err(invalid);
                }
                next.insert("state".into(), "seed_prepared".into());
                next.insert("seed".into(), seed.clone());
            }
            "dispatching" => {
                let authority = current_authority.as_ref().and_then(Value::as_object).ok_or(invalid)?;
                let lease = cur.get("preSendLease").and_then(Value::as_object);
                let seed = t.seed.as_ref().filter(|s| is_seed(s) && s.get("phase") == Some(&Value::from("dispatching"))).ok_or(invalid)?;
                let current_seed = seed_of(cur).ok_or(invalid)?;
                if !matching_authority(cur, Some(authority))
                    || str_of(authority, "closeState") != Some("active")
                    || lease.and_then(|l| str_of(l, "status")) != Some("owned")
                    || t.lease_epoch.as_deref() != lease.and_then(|l| str_of(l, "epoch"))
                    || t.lease_epoch.as_deref().is_none_or(str::is_empty)
                    || !same_seed_identity(&current_seed, seed)
                    || t.child_id.is_some()
                    || t.authority.is_some()
                {
                    return Err(invalid);
                }
                next.insert("state".into(), "dispatching".into());
                next.insert("preSendLease".into(), serde_json::json!({"epoch": lease.and_then(|l| l.get("epoch")).cloned().unwrap_or(Value::Null), "status": "consumed"}));
                next.insert("seed".into(), seed.clone());
            }
            "accepted" => {
                let seed = t.seed.as_ref().filter(|s| is_seed(s) && s.get("phase") == Some(&Value::from("accepted"))).ok_or(invalid)?;
                let current_seed = seed_of(cur).ok_or(invalid)?;
                if !matching_authority(cur, current_authority.as_ref().and_then(Value::as_object))
                    || cur.get("preSendLease").and_then(Value::as_object).and_then(|l| str_of(l, "status")) != Some("consumed")
                    || !same_seed_identity(&current_seed, seed)
                    || t.child_id.is_some()
                    || t.authority.is_some()
                {
                    return Err(invalid);
                }
                next.insert("state".into(), "accepted".into());
                next.insert("seed".into(), seed.clone());
            }
            "pre_send_rejected" => {
                if t.from == "dispatching" && !t.proven_no_handoff {
                    return Err(invalid);
                }
                if t.child_id.is_some() || t.authority.is_some() || t.failure.as_ref().is_some_and(|f| !is_failure(f)) {
                    return Err(invalid);
                }
                next.insert("state".into(), "pre_send_rejected".into());
                if let Some(current_seed) = seed_of(cur) {
                    let seed = t.seed.as_ref().filter(|s| is_seed(s) && s.get("phase") == Some(&Value::from("pre_send_rejected")) && same_seed_identity(&current_seed, s)).ok_or(invalid)?;
                    next.insert("seed".into(), seed.clone());
                    match &t.failure {
                        Some(f) => next.insert("failure".into(), f.clone()),
                        None => next.shift_remove("failure"),
                    };
                } else {
                    if t.seed.is_some() {
                        return Err(invalid);
                    }
                    if let Some(f) = &t.failure {
                        next.insert("failure".into(), f.clone());
                    }
                }
            }
            "uncertain" => {
                if t.child_id.is_some() || t.authority.is_some() || t.failure.as_ref().is_some_and(|f| !is_failure(f)) {
                    return Err(invalid);
                }
                next.insert("state".into(), "uncertain".into());
                if let Some(current_seed) = seed_of(cur) {
                    let seed = t.seed.as_ref().filter(|s| is_seed(s) && s.get("phase") == Some(&Value::from("uncertain")) && same_seed_identity(&current_seed, s)).ok_or(invalid)?;
                    next.insert("seed".into(), seed.clone());
                } else if t.seed.is_some() {
                    return Err(invalid);
                }
                if let Some(f) = &t.failure {
                    next.insert("failure".into(), f.clone());
                }
            }
            "closed" => {
                if t.child_id.is_some() || t.seed.is_some() {
                    return Err(invalid);
                }
                if let Some(prior) = current_authority.as_ref().and_then(Value::as_object) {
                    let authority = t.authority.as_ref().filter(|a| is_authority(a)).ok_or(invalid)?;
                    let a = authority.as_object().ok_or(invalid)?;
                    if !same_authority_binding(prior, a) || str_of(a, "closeState") != Some("closed") || a.get("updatedAt").and_then(Value::as_u64) <= prior.get("updatedAt").and_then(Value::as_u64) {
                        return Err(invalid);
                    }
                    next_authority = Some(authority.clone());
                } else if t.authority.is_some() {
                    return Err(invalid);
                }
                next.insert("state".into(), "closed".into());
            }
            _ => return Err(TransitionError::IllegalTransition),
        }
        let updated = timestamp_after(cur.get("updatedAt").and_then(Value::as_u64).unwrap_or(0)).map_err(|_| invalid)?;
        next.insert("updatedAt".into(), updated.into());
        let next = Value::Object(next);
        let next_map = next.as_object().ok_or(invalid)?;
        if !is_claim(&next) || next_authority.as_ref().is_some_and(|a| !matching_authority(next_map, a.as_object())) {
            return Err(invalid);
        }
        self.append(&mut inner, &next, next_authority.as_ref()).map_err(|_| invalid)?;
        Ok(Advanced { claim: next, authority: next_authority })
    }

    /// 권한 기록의 닫힘 생명 주기만 갱신한다. 증거(묶음)는 못 바꾼다(원본 `persistAuthority`).
    pub fn persist_authority(&self, identity: &str, authority: &Value) -> Result<Advanced, TransitionError> {
        let mut inner = self.lock();
        let current = inner.latest.get(identity).cloned().ok_or(TransitionError::ClaimNotFound)?;
        let prior = inner.authorities.get(identity).cloned().ok_or(TransitionError::ClaimNotFound)?;
        let (cur, prior_map, a) = (current.as_object().ok_or(TransitionError::InvalidTransition)?, prior.as_object().ok_or(TransitionError::InvalidTransition)?, authority.as_object().ok_or(TransitionError::InvalidTransition)?);
        if !is_authority(authority)
            || !matching_authority(cur, Some(a))
            || !same_authority_binding(prior_map, a)
            || a.get("updatedAt").and_then(Value::as_u64) <= prior_map.get("updatedAt").and_then(Value::as_u64)
            || !allowed_authority_update(prior_map, a)
        {
            return Err(TransitionError::InvalidTransition);
        }
        let mut next = cur.clone();
        next.insert("updatedAt".into(), timestamp_after(cur.get("updatedAt").and_then(Value::as_u64).unwrap_or(0)).map_err(|_| TransitionError::InvalidTransition)?.into());
        let next = Value::Object(next);
        self.append(&mut inner, &next, Some(authority)).map_err(|_| TransitionError::InvalidTransition)?;
        Ok(Advanced { claim: next, authority: Some(authority.clone()) })
    }

    /// 관측한 Q26 상태를 간선 없이 기록한다(원본 `persistSeedObservation`).
    pub fn persist_seed_observation(&self, identity: &str, seed: &Value) -> Result<Advanced, TransitionError> {
        let mut inner = self.lock();
        let current = inner.latest.get(identity).cloned().ok_or(TransitionError::ClaimNotFound)?;
        let authority = inner.authorities.get(identity).cloned();
        let cur = current.as_object().ok_or(TransitionError::InvalidTransition)?;
        let current_seed = cur.get("seed").ok_or(TransitionError::ClaimNotFound)?;
        if !matching_authority(cur, authority.as_ref().and_then(Value::as_object)) {
            return Err(TransitionError::ClaimNotFound);
        }
        let older = seed.get("observedAt").and_then(Value::as_u64).zip(current_seed.get("observedAt").and_then(Value::as_u64)).is_some_and(|(new, old)| new < old);
        if !is_seed(seed) || seed.get("phase") != current_seed.get("phase") || !same_seed_identity(current_seed, seed) || older {
            return Err(TransitionError::InvalidTransition);
        }
        let mut next = cur.clone();
        next.insert("seed".into(), seed.clone());
        next.insert("updatedAt".into(), timestamp_after(cur.get("updatedAt").and_then(Value::as_u64).unwrap_or(0)).map_err(|_| TransitionError::InvalidTransition)?.into());
        let next = Value::Object(next);
        if !is_claim(&next) {
            return Err(TransitionError::InvalidTransition);
        }
        self.append(&mut inner, &next, authority.as_ref()).map_err(|_| TransitionError::InvalidTransition)?;
        Ok(Advanced { claim: next, authority })
    }

    pub fn release_owner(&self, identity: &str) {
        self.lock().active.remove(identity);
    }

}

/// 권한 닫힘 상태의 허용 전이(원본 `#allowedAuthorityUpdate`).
fn allowed_authority_update(prior: &Map<String, Value>, next: &Map<String, Value>) -> bool {
    let ts = |m: &Map<String, Value>, k: &str| m.get(k).and_then(Value::as_u64);
    if ts(next, "orphanedAt").zip(ts(prior, "orphanedAt")).is_some_and(|(n, p)| n < p) {
        return false;
    }
    if ts(next, "orphanRecoveredAt").zip(ts(next, "orphanedAt")).is_some_and(|(r, o)| r < o) {
        return false;
    }
    let to = str_of(next, "closeState").unwrap_or_default();
    match str_of(prior, "closeState") {
        Some("active") => matches!(to, "active" | "close_requested" | "uncertain"),
        Some("close_requested") => matches!(to, "close_requested" | "closed" | "uncertain"),
        Some("uncertain") => matches!(to, "uncertain" | "closed"),
        _ => false,
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const KEY: &str = "0f0e0d0c0b0a09080706050403020100ffeeddccbbaa99887766554433221100";
    const MAC: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn store(dir: &Path) -> SpawnStore {
        let store = SpawnStore::new(dir, KEY).unwrap();
        store.open().unwrap();
        store
    }

    fn authority(claim: &Value, child: &str) -> Value {
        json!({
            "version": 1, "authorityId": "auth1", "claimId": claim["claimId"], "childId": child, "ownerSessionId": "owner", "lifecycleIdentity": claim["lifecycleIdentity"],
            "substrateKind": "headless", "providerIdentity": "prov", "pid": 10, "processIncarnation": "linux:1", "closeState": "active", "createdAt": 5, "updatedAt": 5,
        })
    }

    fn owner(store: &SpawnStore, identity: &str) -> Value {
        match store.claim_or_join(identity, Some(MAC), MAC).unwrap() {
            Decision::Owner { claim, recovery: false } => claim,
            other => panic!("owner가 아니다: {other:?}"),
        }
    }

    /// 원본 0.20.0이 실제로 쓴 저널(`parity/fixtures/spawn-authority`)을 그 브로커 신원 키로 다시 읽어 무결성 HMAC·정렬 규칙이 같음을 보인다.
    #[test]
    fn replays_the_journal_written_by_the_original_broker() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../parity/fixtures/spawn-authority");
        let key = std::fs::read_to_string(fixtures.join("broker.identity")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sdk")).unwrap();
        std::fs::copy(fixtures.join("spawn-authority.jsonl"), dir.path().join("sdk/spawn-authority.jsonl")).unwrap();
        let store = SpawnStore::new(dir.path(), key.trim()).unwrap();
        store.open().unwrap();
        let claims = store.claims();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0]["state"], "accepted");
        let identity = claims[0]["lifecycleIdentity"].as_str().unwrap();
        assert_eq!(store.authority(identity).unwrap()["closeState"], "active");
        assert_eq!(store.spawn_owners_by_child().len(), 1);
        // 다른 키로는 무결성이 어긋나 저널 전체를 거절한다.
        let wrong = SpawnStore::new(dir.path(), KEY).unwrap();
        assert!(wrong.open().is_err());
    }

    #[test]
    fn walks_the_full_state_machine_and_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let claim = owner(&store, "id1");
        let cid = claim["claimId"].as_str().unwrap().to_string();
        // 소유 중에 같은 요청이 오면 진행 중, 다른 묶음이면 충돌.
        assert!(matches!(store.claim_or_join("id1", Some(MAC), MAC).unwrap(), Decision::InProgress(_)));
        let other = "b".repeat(64);
        assert!(matches!(store.claim_or_join("id1", Some(&other), &other).unwrap(), Decision::IdempotencyConflict));
        let mut t = Transition::new(&cid, "prepared", "substrate_starting");
        t.child_id = Some("child".into());
        store.persist_transition("id1", &t).unwrap();
        // 낡은 from·허용 안 되는 간선·잘못된 입력은 각각의 코드로 거절한다.
        assert_eq!(store.persist_transition("id1", &Transition::new(&cid, "prepared", "closed")).unwrap_err(), TransitionError::StaleTransition);
        assert_eq!(store.persist_transition("id1", &Transition::new(&cid, "substrate_starting", "accepted")).unwrap_err(), TransitionError::IllegalTransition);
        assert_eq!(store.persist_transition("nope", &Transition::new(&cid, "prepared", "closed")).unwrap_err(), TransitionError::ClaimNotFound);
        let mut bad = Transition::new(&cid, "substrate_starting", "authority_active");
        bad.child_id = Some("child".into());
        assert_eq!(store.persist_transition("id1", &bad).unwrap_err(), TransitionError::InvalidTransition);
        let proof = json!({"substrateKind": "headless", "providerIdentity": "prov", "pid": 10, "processIncarnation": "linux:1"});
        let mut t = Transition::new(&cid, "substrate_starting", "substrate_starting");
        t.child_id = Some("child".into());
        t.substrate_proof = Some(proof);
        store.persist_transition("id1", &t).unwrap();
        let mut t = Transition::new(&cid, "substrate_starting", "authority_active");
        t.child_id = Some("child".into());
        t.authority = Some(authority(&claim, "child"));
        store.persist_transition("id1", &t).unwrap();
        let seed = json!({"version": 2, "phase": "prepared", "clientRef": "ref"});
        let mut t = Transition::new(&cid, "authority_active", "seed_prepared");
        t.seed = Some(seed.clone());
        let prepared = store.persist_transition("id1", &t).unwrap().claim;
        let epoch = prepared["preSendLease"]["epoch"].as_str().unwrap().to_string();
        // 임대 epoch가 틀리면 dispatching으로 못 간다.
        let mut t = Transition::new(&cid, "seed_prepared", "dispatching");
        t.lease_epoch = Some("wrong".into());
        t.seed = Some(json!({"version": 2, "phase": "dispatching", "clientRef": "ref"}));
        assert_eq!(store.persist_transition("id1", &t).unwrap_err(), TransitionError::InvalidTransition);
        t.lease_epoch = Some(epoch);
        let sent = store.persist_transition("id1", &t).unwrap().claim;
        assert_eq!(sent["preSendLease"]["status"], "consumed");
        // 전달이 끝났을 수 있는 단계의 되돌리기는 proven_no_handoff 없이는 안 된다.
        let reject = Transition::new(&cid, "dispatching", "pre_send_rejected");
        assert_eq!(store.persist_transition("id1", &reject).unwrap_err(), TransitionError::InvalidTransition);
        let mut t = Transition::new(&cid, "dispatching", "accepted");
        t.seed = Some(json!({"version": 2, "phase": "accepted", "clientRef": "ref", "commandId": "c", "turnId": "t", "acceptedAt": 9}));
        let accepted = store.persist_transition("id1", &t).unwrap().claim;
        store.release_owner("id1");
        assert!(matches!(store.claim_or_join("id1", Some(MAC), MAC).unwrap(), Decision::Terminal(_)));
        drop(store);
        let reopened = SpawnStore::new(dir.path(), KEY).unwrap();
        reopened.open().unwrap();
        assert_eq!(reopened.claim("id1").unwrap(), accepted);
        assert_eq!(reopened.spawn_owners_by_child().get("child").map(|r| r.owner_session_id.as_str()), Some("owner"));
        // 같은 요청의 재생은 `claim_or_join`이 터미널로 돌려준다(응답은 저장된 사실에서 만든다).
        assert!(matches!(reopened.claim_or_join("id1", None, MAC).unwrap(), Decision::Terminal(_)));
    }

    #[test]
    fn prepared_claim_is_recovered_with_a_rotated_lease_and_tampering_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let claim = owner(&store, "id2");
        store.release_owner("id2");
        match store.claim_or_join("id2", None, MAC).unwrap() {
            Decision::Owner { claim: recovered, recovery: true } => assert_ne!(recovered["preSendLease"]["epoch"], claim["preSendLease"]["epoch"]),
            other => panic!("복구 소유가 아니다: {other:?}"),
        }
        // 파일을 한 글자 바꾸면 무결성 때문에 열지 못한다.
        let path = dir.path().join("sdk/spawn-authority.jsonl");
        let text = std::fs::read_to_string(&path).unwrap().replacen("\"prepared\"", "\"uncertain\"", 1);
        std::fs::write(&path, text).unwrap();
        assert!(SpawnStore::new(dir.path(), KEY).unwrap().open().is_err());
    }

    #[test]
    fn forbidden_fields_and_bad_shapes_are_not_claims() {
        assert!(!is_claim(&json!({"version": 2, "claimId": "c", "lifecycleIdentity": "l", "bindingMac": MAC, "state": "prepared", "task": "x", "createdAt": 1, "updatedAt": 1})));
        assert!(!is_claim(&json!({"version": 2, "claimId": "c", "lifecycleIdentity": "l", "bindingMac": MAC, "state": "accepted", "createdAt": 1, "updatedAt": 1})));
        assert!(is_claim(&json!({"version": 2, "claimId": "c", "lifecycleIdentity": "l", "bindingMac": MAC, "state": "prepared", "createdAt": 1, "updatedAt": 1})));
    }
}

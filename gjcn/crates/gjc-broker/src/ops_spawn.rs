//! `session.spawn`. 원본 `Broker.#handleSpawn`(1834), `#driveVerifiedSpawn`(1925), `#driveSpawn`(2621), `#reconcileSpawnReplay`(3234), `#recoverSpawnClaims`(3323),
//! `#closeSpawnAuthority`(3799), `#reapSpawnOrphans`(4003)와 `parseSpawnInput`(584)·`spawnBindingMac`(650).
//!
//! 마스터 세션이 자기 메모리의 마스터 권한을 실어 자식 세션 하나를 만들고 첫 작업을 건넨다. 모든 부작용 앞에는 fsync한 전이가 있다:
//! 기판을 띄우기 전 `substrate_starting`, prompt 프레임 앞 `dispatching`(사전 전송 임대 소비), 성공 응답 앞 `accepted`. 진행 중 요청은 같은 신원이면
//! 합쳐지지 않고 `spawn_in_progress`/`idempotency_conflict`로 거절된다. 전부 동기(파일·WebSocket)라서 요청 하나를 `spawn_blocking` 한 덩어리로 돌린다.
//!
//! 옮기지 않은 것(PROGRESS.md의 "spawn 권한" 절): tmux/psmux 기판(항상 headless), `modelPreset`(프로필 검증이 호스트 쪽 몫이라 `unavailable`로 거절),
//! 관리형 작업 DAG(`task.dag`) 시도와의 충돌 검사(등록 색인 파일이 있으면 닫힌 채로 거절), 호스트의 시작 실패 산출물 읽기(실패 사유는 항상 시간 초과).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gjc_sdk::Client;
use gjc_sdk_state::index::IndexedSession;
use gjc_sdk_state::process::{ProcessObservation, observe_process};
use serde_json::{Map, Value, json};

use crate::ledger::{Metadata, canonical_json};
use crate::lifecycle;
use crate::ops_endpoint::is_canonical_session_id;
use crate::ops_lifecycle::js_resolve;
use crate::spawn_authority::{Decision, SpawnStore, Transition, canonical_state_root_identity};
use crate::spawn_substrate::{self, LaunchSpec, Launched, Verdict};
use crate::{Broker, error_reply, now_ms, ok_reply};

pub(crate) const MAX_IDEMPOTENCY_KEY_LENGTH: usize = 512;
const REGISTRATION_POLL: Duration = Duration::from_millis(50);
/// 초기 마감 직후 호스트가 등록을 마쳤을 때 재확인하는 유예(원본 `SPAWN_LATE_REGISTRATION_RECHECK_MS`, #7964/#7977).
pub(crate) const SPAWN_LATE_REGISTRATION_RECHECK_MS: u64 = 20_000;
/// 후기 재확인 한 번의 색인 읽기 시작 한도(원본 `SPAWN_LATE_RECHECK_PROBE_MS`).
pub(crate) const SPAWN_LATE_RECHECK_PROBE_MS: u64 = 250;
const PROMPT_EXCHANGE_TIMEOUT: Duration = Duration::from_millis(10_000);
const CLOSE_EXCHANGE_TIMEOUT: Duration = Duration::from_millis(2_000);
/// 원본 `BROKER_RUNTIME_CLOSE_CAPABILITY_FIELD`.
const CLOSE_CAPABILITY_FIELD: &str = "__gjcBrokerCloseCapability";

/// 후기 등록 재확인 실패 분류(원본 `SpawnRegistrationMiss`, #7964/#7977/#8199).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SpawnRegistrationMiss {
    Absent,
    Mismatch,
    Inconclusive,
    Unconfirmed,
}

/// 브로커가 들고 있는 spawn 상태: 권한 장부(시작 때 연다)와 진행 중 요청.
#[derive(Default)]
pub(crate) struct SpawnState {
    store: Mutex<Option<Arc<SpawnStore>>>,
    flights: Mutex<HashMap<String, Arc<Flight>>>,
    pub(crate) reaping: AtomicBool,
}

/// 진행 중인 `session.spawn` 하나(원본 `SpawnInFlight` + `#spawnTasks`).
struct Flight {
    task: String,
    phase: Mutex<String>,
}

impl Flight {
    fn phase(&self) -> String {
        self.phase.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set_phase(&self, phase: &str) {
        *self.phase.lock().unwrap_or_else(|e| e.into_inner()) = phase.to_string();
    }
}

impl Broker {
    pub(crate) fn spawn_store(&self) -> Option<Arc<SpawnStore>> {
        self.spawn.store.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// 닫히지 않은 spawn 권한이 있는가(원본 `#hasOpenSpawnAuthority`): 버려짐 자기 정리를 막는다.
    pub(crate) fn has_open_spawn_authority(&self) -> bool {
        let Some(store) = self.spawn_store() else { return false };
        store.claims().iter().filter_map(|c| c.get("lifecycleIdentity").and_then(Value::as_str)).any(|identity| store.authority(identity).is_some_and(|a| matches!(a.get("closeState").and_then(Value::as_str), Some("active" | "close_requested"))))
    }

    /// 시작 때 장부를 열고 원장에 거울 행을 맞춘 뒤 끝나지 않은 claim을 복구한다(원본 4445-4460의 spawn 몫). 블로킹.
    pub(crate) fn open_spawn_blocking(self: &Arc<Self>) -> Result<(), String> {
        let key = lifecycle::broker_identity_key(&self.settings.agent_dir)?;
        let store = Arc::new(SpawnStore::new(&self.settings.agent_dir, &key)?);
        store.open()?;
        let ledger = self.ledger()?;
        for claim in store.claims() {
            let identity = claim.get("lifecycleIdentity").and_then(Value::as_str).unwrap_or_default();
            let binding = claim.get("bindingMac").and_then(Value::as_str).unwrap_or_default();
            match ledger.get(identity) {
                None => {
                    ledger.begin(identity, binding, &Metadata { spawn_anchor: true, ..Metadata::default() })?;
                }
                Some(mirror) if mirror.get("requestHash").and_then(Value::as_str) != Some(binding) => {
                    return Err("Spawn claim lifecycle mirror binding differs from durable authority.".into());
                }
                Some(_) => {}
            }
        }
        *self.spawn.store.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&store));
        // 관리형 작업 DAG의 등록 색인이 있으면 이 브로커는 그 소속을 증명할 수 없다. 원본도 증명 못 하는 소속이 있으면 시작하지 않는다.
        if managed_enrollment_present(&self.settings.agent_dir) {
            return Err("Broker cannot establish complete managed enrollment membership.".into());
        }
        self.recover_spawn_claims(&store);
        Ok(())
    }
}

/// 관리형 작업 DAG 등록 색인(`<agentDir>/.gjc/managed-task-enrollments/index.json`)이 있는가.
fn managed_enrollment_present(agent_dir: &Path) -> bool {
    std::fs::symlink_metadata(agent_dir.join(".gjc").join("managed-task-enrollments").join("index.json")).is_ok()
}

fn fail(code: &str, message: &str) -> Map<String, Value> {
    error_reply(code, message)
}

fn text<'a>(map: &'a Value, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Value::as_str)
}

fn spawn_failure_error(failure: &Value) -> Map<String, Value> {
    let mut reply = Map::new();
    reply.insert("ok".into(), json!(false));
    reply.insert("error".into(), json!({"code": "spawn_failed", "message": format!("session.spawn substrate could not be safely established: {}", text(failure, "message").unwrap_or_default()), "details": failure}));
    reply
}

fn failure_of(kind: &str, code: &str, message: &str) -> Value {
    json!({"substrateKind": kind, "code": code, "message": message})
}

/// 검증을 마친 `session.spawn` 입력(원본 `SpawnAdmissionInput`).
struct Admission {
    task: String,
    master_capability: String,
    owner_session_id: String,
    attestation_epoch: String,
    cwd: String,
    model_id: Option<String>,
    model_preset: Option<String>,
}

fn units(value: &str) -> usize {
    value.encode_utf16().count()
}

/// 원본 `parseSpawnInput`. 검사 순서와 문구가 같다.
fn parse(input: &Map<String, Value>, idempotency_key: Option<&str>) -> Result<Admission, Map<String, Value>> {
    if idempotency_key.is_none_or(|k| k.is_empty() || units(k) > MAX_IDEMPOTENCY_KEY_LENGTH) {
        return Err(fail("invalid_input", "idempotencyKey is required for session.spawn"));
    }
    const ALLOWED: [&str; 8] = ["task", "prompt", "masterCapability", "ownerSessionId", "attestationEpoch", "cwd", "modelId", "modelPreset"];
    if input.keys().any(|k| !ALLOWED.contains(&k.as_str())) {
        return Err(fail("invalid_input", "session.spawn input is invalid"));
    }
    let task = input.get("task").or_else(|| input.get("prompt"));
    let task = match task.and_then(Value::as_str) {
        Some(t) if !t.is_empty() && units(t) <= 1_000_000 && !(input.contains_key("task") && input.contains_key("prompt") && input.get("task") != input.get("prompt")) => t,
        _ => return Err(fail("invalid_input", "session.spawn task is invalid")),
    };
    let Some(capability) = input.get("masterCapability").and_then(Value::as_str).filter(|c| !c.is_empty() && units(c) <= 16_384) else {
        return Err(fail("invalid_input", "session.spawn capability is invalid"));
    };
    let invalid = || fail("invalid_input", "session.spawn input is invalid");
    let owner = input.get("ownerSessionId").and_then(Value::as_str).filter(|o| is_canonical_session_id(o)).ok_or_else(invalid)?;
    let epoch = input.get("attestationEpoch").and_then(Value::as_str).filter(|e| !e.is_empty() && units(e) <= 512).ok_or_else(invalid)?;
    let cwd = input.get("cwd").and_then(Value::as_str).filter(|c| !c.is_empty()).ok_or_else(invalid)?;
    if input.get("modelId").is_some_and(|v| v.as_str().is_none_or(|s| s.trim().is_empty())) || input.get("modelPreset").is_some_and(|v| v.as_str().is_none_or(str::is_empty)) {
        return Err(invalid());
    }
    Ok(Admission {
        task: task.to_string(),
        master_capability: capability.to_string(),
        owner_session_id: owner.to_string(),
        attestation_epoch: epoch.to_string(),
        cwd: js_resolve(cwd),
        model_id: input.get("modelId").and_then(Value::as_str).map(|m| m.trim().to_string()),
        model_preset: input.get("modelPreset").and_then(Value::as_str).map(str::to_string),
    })
}

/// 원본 `spawnBindingMac`: 브로커 신원 키로 만든 요청 묶음 HMAC.
fn binding_mac(key_hex: &str, admission: &Admission, model_id: Option<&str>) -> String {
    use hmac::{Hmac, Mac};
    let raw: Vec<u8> = key_hex.as_bytes().chunks(2).map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap_or("0"), 16).unwrap_or(0)).collect();
    let body = json!({
        "version": 1,
        "operation": "session.spawn",
        "ownerSessionId": admission.owner_session_id,
        "attestationEpoch": admission.attestation_epoch,
        "cwd": admission.cwd,
        "modelId": model_id,
        "modelPreset": admission.model_preset,
    });
    let Ok(mut mac) = Hmac::<sha2::Sha256>::new_from_slice(&raw) else { return String::new() };
    mac.update(canonical_json(&body).as_bytes());
    crate::hex(&mac.finalize().into_bytes())
}

/// 원본 `#spawnResult`.
fn spawn_result(store: &SpawnStore, code: &str, claim: &Value) -> Value {
    let identity = text(claim, "lifecycleIdentity").unwrap_or_default();
    let mut result = Map::new();
    result.insert("code".into(), code.into());
    result.insert("claimId".into(), claim.get("claimId").cloned().unwrap_or(Value::Null));
    if let Some(child) = claim.get("childId") {
        result.insert("sessionId".into(), child.clone());
    }
    if let Some(kind) = store.authority(identity).and_then(|a| a.get("substrateKind").cloned()) {
        result.insert("substrateKind".into(), kind);
    }
    if let Some(seed) = claim.get("seed") {
        let mut out = Map::new();
        out.insert("phase".into(), seed.get("phase").cloned().unwrap_or(Value::Null));
        out.insert("clientRef".into(), seed.get("clientRef").cloned().unwrap_or(Value::Null));
        for (from, to) in [("commandId", "commandId"), ("turnId", "turnId"), ("lastQ26Status", "status")] {
            if let Some(v) = seed.get(from) {
                out.insert(to.into(), v.clone());
            }
        }
        result.insert("seed".into(), Value::Object(out));
    }
    Value::Object(result)
}

/// 원본 `#spawnTerminalResponse`.
fn terminal_response(store: &SpawnStore, claim: &Value) -> Map<String, Value> {
    match text(claim, "state") {
        Some("accepted") => ok_reply(spawn_result(store, "spawn_replayed", claim)),
        Some("pre_send_rejected") => match claim.get("failure") {
            Some(failure) => spawn_failure_error(failure),
            None => fail("spawn_failed", "session.spawn was rejected before seed handoff"),
        },
        _ => fail("resource_gone", "session.spawn claim is closed"),
    }
}

/// `session.spawn` 진입(원본 `#handleSpawn`). 나머지는 모두 블로킹이라 한 덩어리로 돌린다.
pub(crate) async fn handle(broker: &Arc<Broker>, input: &Map<String, Value>, idempotency_key: Option<&str>) -> Map<String, Value> {
    let mut admission = match parse(input, idempotency_key) {
        Ok(admission) => admission,
        Err(reply) => return reply,
    };
    let me = Arc::clone(broker);
    let key = idempotency_key.unwrap_or_default().to_string();
    let run = tokio::task::spawn_blocking(move || handle_blocking(&me, &mut admission, &key)).await;
    run.unwrap_or_else(|_| fail("spawn_failed", "session.spawn admission could not be durably established"))
}

/// 원본 `#handleSpawn`의 본문. 신원 결정 → 진행 중 확인 → 마스터 검증 → 관리형 거절 → claim 구동.
fn handle_blocking(broker: &Arc<Broker>, admission: &mut Admission, idempotency_key: &str) -> Map<String, Value> {
    let agent_dir = broker.settings.agent_dir.clone();
    let (Ok(targeted), Ok(legacy)) = (lifecycle::derive_identity(&agent_dir, "session.spawn", idempotency_key, None), lifecycle::derive_legacy_identity(&agent_dir, "session.spawn", idempotency_key)) else {
        return fail("spawn_failed", "session.spawn admission could not be durably established");
    };
    let Some(store) = broker.spawn_store() else { return fail("spawn_failed", "session.spawn admission could not be durably established") };
    let identity = if store.claim(&targeted).is_some() { targeted } else { legacy };
    let flight = {
        let mut flights = broker.spawn.flights.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = flights.get(&identity) {
            return if active.task != admission.task { fail("idempotency_conflict", "idempotency key conflicts with a live session.spawn request") } else { fail("spawn_in_progress", &format!("session.spawn is {}", active.phase())) };
        }
        let flight = Arc::new(Flight { task: admission.task.clone(), phase: Mutex::new("prepared".into()) });
        flights.insert(identity.clone(), Arc::clone(&flight));
        flight
    };
    let mut became_owner = false;
    let reply = admit(broker, &store, admission, &identity, idempotency_key, &flight, &mut became_owner);
    broker.spawn.flights.lock().unwrap_or_else(|e| e.into_inner()).remove(&identity);
    if became_owner {
        store.release_owner(&identity);
    }
    reply
}

fn admit(broker: &Arc<Broker>, store: &Arc<SpawnStore>, admission: &mut Admission, identity: &str, idempotency_key: &str, flight: &Arc<Flight>, became_owner: &mut bool) -> Map<String, Value> {
    let capability = std::mem::take(&mut admission.master_capability);
    let allowed = crate::master_capability::verify_blocking(broker, &admission.owner_session_id, &capability, &admission.attestation_epoch);
    drop(capability);
    if !allowed {
        return fail("spawn_failed", "master capability verification was denied");
    }
    // 원본 `#denyOrdinaryManagedSpawn`: 관리형 작업 DAG 소속 키는 일반 spawn으로 다시 들어올 수 없다. 이 구현은 DAG가 없으므로 등록 색인이 있는 것 자체가 증명 불가다.
    if managed_enrollment_present(&broker.settings.agent_dir) {
        return fail("spawn_failed", "managed enrollment membership is unprovable");
    }
    let _ = idempotency_key;
    drive_verified(broker, store, admission, identity, flight, became_owner)
}

/// 모델 선택을 해석한다(원본 `resolveModels`): 프로필 이름을 먼저 풀고, 그다음 명시 모델을 푼다.
fn resolve_models(broker: &Broker, admission: &mut Admission) -> Option<Map<String, Value>> {
    if let Some(preset) = admission.model_preset.clone() {
        match crate::validate_model_preset(&broker.settings.agent_dir, &preset) {
            Ok(resolved) => admission.model_preset = Some(resolved),
            Err(reply) => return Some(reply),
        }
    }
    let model = admission.model_id.clone()?;
    match crate::ops_control::resolve_model(&broker.settings.agent_dir, Some(&Value::String(model))) {
        Ok(result) if result.get("ok") == Some(&Value::Bool(true)) => match result.get("model").and_then(Value::as_str) {
            Some(resolved) => {
                admission.model_id = Some(resolved.to_string());
                None
            }
            None => Some(fail("unknown_model", "session.spawn modelId could not be resolved.")),
        },
        Ok(result) => Some(fail("unknown_model", result.get("error").and_then(Value::as_str).unwrap_or("session.spawn modelId could not be resolved."))),
        Err(_) => Some(fail("unavailable", "SDK host model resolution is unavailable.")),
    }
}

/// 원본 `#driveVerifiedSpawn`.
fn drive_verified(broker: &Arc<Broker>, store: &Arc<SpawnStore>, admission: &mut Admission, identity: &str, flight: &Arc<Flight>, became_owner: &mut bool) -> Map<String, Value> {
    let Ok(key) = lifecycle::broker_identity_key(&broker.settings.agent_dir) else { return fail("spawn_failed", "session.spawn admission could not be durably established") };
    let request_mac = binding_mac(&key, admission, admission.model_id.as_deref());
    let existing = store.claim(identity);
    let spawn_failed = || fail("spawn_failed", "session.spawn admission could not be durably established");
    let decision = if let Some(existing) = existing {
        let mut existing_mac: Option<String> = None;
        if existing.get("requestBindingMac").is_none() {
            if let Some(model_error) = resolve_models(broker, admission) {
                return model_error;
            }
            existing_mac = Some(binding_mac(&key, admission, admission.model_id.as_deref()));
        }
        let decision = store.claim_or_join(identity, existing_mac.as_deref(), existing_mac.as_deref().unwrap_or(&request_mac));
        let Ok(decision) = decision else { return spawn_failed() };
        if let Decision::Owner { claim, .. } = &decision {
            *became_owner = true;
            if let Some(model_error) = resolve_models(broker, admission) {
                return model_error;
            }
            let recovered = binding_mac(&key, admission, admission.model_id.as_deref());
            if Some(recovered.as_str()) != text(claim, "bindingMac") {
                return fail("idempotency_conflict", "session.spawn model selection differs from its durable claim");
            }
        }
        decision
    } else if let Some(model_error) = resolve_models(broker, admission) {
        // 모델이 틀려도 그 사이 다른 요청이 claim을 만들었으면 그 claim에 합류한다.
        if store.claim(identity).is_none() {
            return model_error;
        }
        let Ok(decision) = store.claim_or_join(identity, None, &request_mac) else { return spawn_failed() };
        if matches!(decision, Decision::Owner { .. }) {
            *became_owner = true;
            return model_error;
        }
        decision
    } else {
        let mac = binding_mac(&key, admission, admission.model_id.as_deref());
        let Ok(decision) = store.claim_or_join(identity, Some(&mac), &request_mac) else { return spawn_failed() };
        decision
    };
    match decision {
        Decision::ManagedKeyConflict => fail("idempotency_conflict", "idempotency key is reserved by a managed task.dag attempt"),
        Decision::IdempotencyConflict => fail("idempotency_conflict", "idempotency key conflicts with an existing session.spawn claim"),
        Decision::InProgress(claim) => fail("spawn_in_progress", &format!("session.spawn is {}", text(&claim, "state").unwrap_or_default())),
        Decision::TerminalUncertain(claim) => {
            if claim.get("substrateProof").is_some() && claim.get("authorityRef").is_none() {
                reconcile_uncertain_registration(store, identity, &claim)
            } else {
                fail("terminal_uncertain", "session.spawn outcome is uncertain")
            }
        }
        Decision::Terminal(claim) => terminal_response(store, &claim),
        Decision::Replay(claim) => reconcile_replay(broker, store, identity, &claim),
        Decision::Owner { claim, recovery } => {
            *became_owner = true;
            flight.set_phase(text(&claim, "state").unwrap_or("prepared"));
            let binding = text(&claim, "bindingMac").unwrap_or_default();
            if let Ok(ledger) = broker.ledger() {
                // 원장 거울 행(원본 `ledger.begin(…, { spawnAnchor: true })`). 결과는 쓰지 않는다.
                let _ = ledger.begin(identity, binding, &Metadata { spawn_anchor: true, ..Metadata::default() });
            }
            drive(broker, store, identity, claim, admission, flight, recovery)
        }
    }
}

/// 자식 호스트가 등록한 끝점의 다섯 칸 고정(원본 `SpawnHostRegistration`).
#[derive(Clone, Debug)]
struct Pin {
    session_id: String,
    endpoint_generation: f64,
    pid: f64,
    incarnation: String,
    cwd: String,
    state_root: String,
}

fn locator(row: &IndexedSession, key: &str) -> String {
    row.locator.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
}

/// 원본 `resolveEquivalentPath`: 링크를 푼 경로가 같으면 같은 경로다(풀 수 없으면 어휘 정규화).
fn same_path(a: &str, b: &str) -> bool {
    let real = |p: &str| std::fs::canonicalize(p).map(|c| c.to_string_lossy().into_owned()).unwrap_or_else(|_| js_resolve(p));
    real(a) == real(b)
}

fn recorded_incarnation(row: &IndexedSession) -> Option<&str> {
    row.host_incarnation.as_ref().or(row.process_incarnation.as_ref()).and_then(Value::as_str)
}

/// 원본 `matchesSpawnPin`.
fn matches_pin(row: &IndexedSession, pin: &Pin) -> bool {
    row.endpoint_generation == pin.endpoint_generation && row.pid == pin.pid && recorded_incarnation(row) == Some(pin.incarnation.as_str()) && same_path(&locator(row, "cwd"), &pin.cwd) && same_path(&locator(row, "stateRoot"), &pin.state_root)
}

/// 원본 `spawnPinFromAuthority`: 다섯 칸이 모두 있어야 쓸 수 있다.
fn pin_from_authority(authority: &Value) -> Option<Pin> {
    Some(Pin {
        session_id: text(authority, "childId")?.to_string(),
        endpoint_generation: authority.get("endpointGeneration")?.as_f64()?,
        pid: authority.get("endpointPid")?.as_f64()?,
        incarnation: text(authority, "endpointIncarnation")?.to_string(),
        cwd: text(authority, "endpointCwd")?.to_string(),
        state_root: text(authority, "endpointStateRoot")?.to_string(),
    })
}

/// 원본 `spawnProofFromAuthority`.
fn proof_from_authority(authority: &Value) -> Value {
    let mut proof = Map::new();
    for key in ["substrateKind", "providerIdentity", "nativeSessionId", "pid", "processIncarnation", "ownerGeneration", "stateFileProof"] {
        if let Some(value) = authority.get(key) {
            proof.insert(key.into(), value.clone());
        }
    }
    Value::Object(proof)
}

/// 원본 `spawnRegistrationMatches`.
fn registration_matches(row: &IndexedSession, child: &str, cwd: &str, state_root: &str, owner: (u32, &str), marker: &str) -> bool {
    row.session_id == child
        && row.pid == f64::from(owner.0)
        && recorded_incarnation(row) == Some(owner.1)
        && row.lifecycle_request_id.as_ref().and_then(Value::as_str) == Some(marker)
        && row.endpoint_generation > 0.0
        && row.live
        && !row.terminal
        && !row.terminal_uncertain
        && same_path(&locator(row, "cwd"), cwd)
        && same_path(&locator(row, "stateRoot"), state_root)
}

/// 특정 세션만 범위 제한하여 색인을 읽는다(원본 `refresh({ readStartDeadlineAt })` + `listSessionIdentities(undefined, sessionIds)`).
fn scoped_identities_started_by(broker: &Broker, session_id: &str, read_start_deadline: Instant) -> Result<Vec<IndexedSession>, String> {
    let mut guard = broker.query.index.lock().map_err(|_| "index mutex poisoned".to_string())?;
    if guard.is_none() {
        *guard = Some(gjc_sdk_state::index::SessionIndex::new(&broker.settings.agent_dir)?);
    }
    let index = guard.as_mut().ok_or("index missing")?;
    index.refresh_started_by(read_start_deadline)?;
    let filter: HashSet<String> = [session_id.to_string()].into_iter().collect();
    Ok(index.list_session_identities_for(None, &filter))
}

type LateSpawnMiss = (SpawnRegistrationMiss, Option<Box<crate::startup_failure::Evidence>>);

/// 원본 `#awaitLateSpawnHostVerdict`(#7964/#7977/#8199): 초기 마감 직후 호스트가 `.lifecycle.committed`/준비 표지를
/// 남겼거나 실패 증거 없이 살아 있으면 유예 구간 동안 색인 재확인을 수행하고, 승격 중이라도 검증된 시작 실패 증거를 보존한다.
fn await_late_spawn_host_verdict(
    broker: &Broker,
    child: &str,
    cwd: &str,
    state_root: &str,
    owner: (u32, &str),
    marker: &str,
    recheck_window: Duration,
) -> Result<(Pin, IndexedSession), LateSpawnMiss> {
    let root_path = Path::new(state_root);
    let mut observed_failure: Option<Box<crate::startup_failure::Evidence>> = None;
    let recheck_deadline = Instant::now() + recheck_window;
    let mut saw_index_error = false;
    loop {
        if observed_failure.is_none()
            && let Some(ev) = crate::startup_failure::read(root_path, child, marker, owner.0, owner.1)
        {
            observed_failure = Some(Box::new(ev));
        }
        let slice_deadline = (Instant::now() + Duration::from_millis(SPAWN_LATE_RECHECK_PROBE_MS)).min(recheck_deadline);
        match scoped_identities_started_by(broker, child, slice_deadline) {
            Ok(rows) => {
                if let Some(row) = rows.into_iter().find(|r| registration_matches(r, child, cwd, state_root, owner, marker))
                    && let Some(incarnation) = recorded_incarnation(&row).map(str::to_string)
                {
                    let pin = Pin {
                        session_id: row.session_id.clone(),
                        endpoint_generation: row.endpoint_generation,
                        pid: row.pid,
                        incarnation,
                        cwd: locator(&row, "cwd"),
                        state_root: locator(&row, "stateRoot"),
                    };
                    return Ok((pin, row));
                }
            }
            Err(_) => {
                saw_index_error = true;
            }
        }
        let committed = lifecycle::has_startup_commit(root_path, child, marker, owner.0, owner.1);
        let ready = lifecycle::has_readiness_marker(root_path, child);
        let has_failure = observed_failure.is_some() || lifecycle::has_failure_evidence(root_path, child, marker);
        let proc_obs = observe_process(f64::from(owner.0), Some(owner.1));
        // 커밋·준비 표지가 없고 실패 증거가 있거나 프로세스가 이미 종료됐으면 더 기다리지 않는다.
        if !committed && !ready && (has_failure || proc_obs == ProcessObservation::Exited) {
            let miss = if observed_failure.is_some() || has_failure {
                SpawnRegistrationMiss::Absent
            } else if saw_index_error {
                SpawnRegistrationMiss::Unconfirmed
            } else {
                SpawnRegistrationMiss::Absent
            };
            return Err((miss, observed_failure));
        }
        if Instant::now() >= recheck_deadline {
            let miss = if saw_index_error {
                SpawnRegistrationMiss::Unconfirmed
            } else if proc_obs == ProcessObservation::Uncertain {
                SpawnRegistrationMiss::Inconclusive
            } else if committed || ready {
                SpawnRegistrationMiss::Mismatch
            } else {
                SpawnRegistrationMiss::Absent
            };
            return Err((miss, observed_failure));
        }
        let left = recheck_deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(REGISTRATION_POLL.min(left));
    }
}

/// 원본 `#awaitSpawnHostRegistration`: 마감까지 50ms마다 색인에서 정확한 행을 찾는다.
fn await_registration(broker: &Broker, child: &str, cwd: &str, state_root: &str, owner: (u32, &str), marker: &str, deadline_at: i64) -> Option<(Pin, IndexedSession)> {
    let past = || i64::try_from(now_ms()).unwrap_or(i64::MAX) >= deadline_at;
    loop {
        if past() {
            return None;
        }
        if let Ok(rows) = broker.index_identities_blocking() {
            if past() {
                return None;
            }
            if let Some(row) = rows.into_iter().find(|r| registration_matches(r, child, cwd, state_root, owner, marker))
                && let Some(incarnation) = recorded_incarnation(&row).map(str::to_string)
            {
                let pin = Pin { session_id: row.session_id.clone(), endpoint_generation: row.endpoint_generation, pid: row.pid, incarnation, cwd: locator(&row, "cwd"), state_root: locator(&row, "stateRoot") };
                return Some((pin, row));
            }
        }
        if past() {
            return None;
        }
        let left = u64::try_from(deadline_at - i64::try_from(now_ms()).unwrap_or(i64::MAX)).unwrap_or(0);
        std::thread::sleep(REGISTRATION_POLL.min(Duration::from_millis(left)));
    }
}

/// 한 번의 프레임 교환 결과(원본 `#spawnChildExchange`).
struct Exchange {
    handed_off: bool,
    frame: Option<Value>,
}

/// 고정한 끝점의 호스트에만 붙어 프레임 하나를 보내고 같은 id의 응답을 기다린다. 보내기 전에 끝점이 달라졌으면 보내지 않는다(`handed_off == false`).
fn child_exchange(broker: &Broker, pin: &Pin, request: impl FnOnce(&IndexedSession) -> Option<(&'static str, Value)>, timeout: Duration) -> Exchange {
    let not_sent = Exchange { handed_off: false, frame: None };
    let Ok(rows) = broker.index_identities_blocking() else { return not_sent };
    let Some(row) = rows.into_iter().find(|r| r.session_id == pin.session_id && r.endpoint_generation > 0.0 && r.live && !r.terminal && !r.terminal_uncertain && matches_pin(r, pin)) else { return not_sent };
    let Some(endpoint) = crate::master_capability::read_row_endpoint(&row) else { return not_sent };
    let Some((reply_type, frame)) = request(&row) else { return not_sent };
    let Ok(mut client) = Client::connect(&endpoint, &[], timeout) else { return not_sent };
    let sent = match frame.get("type").and_then(Value::as_str) {
        Some("control_request") => client.request_control(text(&frame, "operation").unwrap_or_default(), frame.get("input").cloned().unwrap_or(Value::Null), None),
        _ => client.request_query(text(&frame, "query").unwrap_or_default(), frame.get("input").cloned().unwrap_or(Value::Null)),
    };
    let Ok(id) = sent else {
        client.close();
        return not_sent;
    };
    let deadline = Instant::now() + timeout;
    let mut found = None;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        let Ok(reply) = client.next_frame(left) else { break };
        if text(&reply, "type") == Some(reply_type) && text(&reply, "id") == Some(id.as_str()) {
            found = Some(reply);
            break;
        }
    }
    client.close();
    Exchange { handed_off: true, frame: found }
}

fn safe_opaque(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).filter(|s| !s.is_empty() && units(s) <= 512).map(str::to_string)
}

enum Dispatch {
    Accepted { command_id: String, turn_id: String, accepted_at: u64 },
    PreSendRejected,
    Uncertain,
}

/// 원본 `#dispatchSpawnPrompt`: 고정한 호스트에 `turn.prompt`를 보낸다.
fn dispatch_prompt(broker: &Broker, pin: &Pin, task: &str, client_ref: &str) -> Dispatch {
    let exchange = child_exchange(broker, pin, |_| Some(("control_response", json!({"type": "control_request", "operation": "turn.prompt", "input": {"text": task, "clientRef": client_ref}}))), PROMPT_EXCHANGE_TIMEOUT);
    if !exchange.handed_off {
        return Dispatch::PreSendRejected;
    }
    let Some(frame) = exchange.frame else { return Dispatch::Uncertain };
    match frame.get("ok") {
        Some(Value::Bool(true)) => {
            let result = frame.get("result").filter(|r| r.is_object()).unwrap_or(&frame);
            let ref_ok = result.get("clientRef").is_none_or(|r| r.as_str() == Some(client_ref));
            match (result.get("accepted") == Some(&Value::Bool(true)) && ref_ok, safe_opaque(result.get("commandId")), safe_opaque(result.get("turnId"))) {
                (true, Some(command_id), Some(turn_id)) => Dispatch::Accepted { command_id, turn_id, accepted_at: now_ms() },
                _ => Dispatch::Uncertain,
            }
        }
        Some(Value::Bool(false)) => Dispatch::PreSendRejected,
        _ => Dispatch::Uncertain,
    }
}

/// 원본 `q26FromResponse`가 만든 값.
struct Q26 {
    status: &'static str,
    client_ref: Option<String>,
    command_id: Option<String>,
    turn_id: Option<String>,
    accepted_at: Option<u64>,
}

/// 원본 `#reconcileSpawnPrompt`: 고정한 호스트에 `turn.result`(Q26)를 묻는다.
fn reconcile_prompt(broker: &Broker, pin: &Pin, client_ref: &str) -> Q26 {
    let unknown = Q26 { status: "unknown", client_ref: None, command_id: None, turn_id: None, accepted_at: None };
    let exchange = child_exchange(broker, pin, |_| Some(("query_response", json!({"type": "query_request", "query": "turn.result", "input": {"kind": "prompt", "clientRef": client_ref}}))), PROMPT_EXCHANGE_TIMEOUT);
    let Some(frame) = exchange.frame.filter(|f| f.get("ok") == Some(&Value::Bool(true))) else { return unknown };
    let result = frame.get("result").filter(|r| r.is_object()).unwrap_or(&frame);
    let status = match text(result, "status") {
        Some("accepted") => "accepted",
        Some("in_flight") => "in_flight",
        Some("terminal_ok") => "terminal_ok",
        Some("failed") => "failed",
        _ => "unknown",
    };
    Q26 {
        status,
        client_ref: safe_opaque(result.get("clientRef")),
        command_id: safe_opaque(result.get("commandId")),
        turn_id: safe_opaque(result.get("turnId")),
        accepted_at: result.get("acceptedAt").and_then(Value::as_u64).filter(|n| *n <= 9_007_199_254_740_991),
    }
}

/// 원본 `#requestSpawnHostClose`: 고정한 호스트가 자기 끝점으로 `session.close`를 받아들이는가.
fn request_host_close(broker: &Broker, pin: &Pin) -> bool {
    let exchange = child_exchange(
        broker,
        pin,
        |row| row.lifecycle_request_id.as_ref().and_then(Value::as_str).filter(|id| !id.is_empty()).map(|id| ("control_response", json!({"type": "control_request", "operation": "session.close", "input": {CLOSE_CAPABILITY_FIELD: id}}))),
        CLOSE_EXCHANGE_TIMEOUT,
    );
    exchange.frame.is_some_and(|f| f.get("ok") == Some(&Value::Bool(true)))
}

/// 전이 하나를 fsync하고 새 claim을 돌려준다. 거절은 던진 것과 같다(`Err`).
fn advance(store: &SpawnStore, identity: &str, transition: &Transition) -> Result<Value, String> {
    store.persist_transition(identity, transition).map(|advanced| advanced.claim).map_err(|e| format!("{e:?}"))
}

/// 원본 `#releaseUnownedSubstrate`: 권한 행이 없는 기판은 정리할 사람이 이 자리뿐이다.
fn release_unowned(proof: Option<&Value>) -> &'static str {
    let Some(proof) = proof else { return "absent" };
    match spawn_substrate::verify(proof) {
        Verdict::Gone => return "gone",
        Verdict::Mismatch => return "unresolved",
        Verdict::Verified => {}
    }
    if spawn_substrate::close(proof).is_ok() {
        return "closed";
    }
    if spawn_substrate::verify(proof) == Verdict::Gone { "gone" } else { "unresolved" }
}

/// 구동 중 이미 일어난 것(원본 `#driveSpawn`의 지역 변수들).
struct Track {
    current: Value,
    handed_off: bool,
    launched: Option<Value>,
}

fn state_of(claim: &Value) -> &str {
    text(claim, "state").unwrap_or_default()
}

fn drive(broker: &Arc<Broker>, store: &Arc<SpawnStore>, identity: &str, claim: Value, admission: &Admission, flight: &Arc<Flight>, recovered: bool) -> Map<String, Value> {
    let mut track = Track { current: claim, handed_off: false, launched: None };
    match drive_steps(broker, store, identity, &mut track, admission, flight, recovered) {
        Ok(reply) => reply,
        Err(_) => drive_failed(store, identity, &mut track),
    }
}

/// 원본 `#driveSpawn`의 `catch`: 기판이 생긴 뒤의 실패는 모호하다.
fn drive_failed(store: &SpawnStore, identity: &str, track: &mut Track) -> Map<String, Value> {
    let mut ambiguous = track.handed_off || track.launched.is_some();
    if !track.handed_off {
        let release = release_unowned(track.launched.as_ref());
        let starting = state_of(&track.current) == "substrate_starting";
        let kind = track.launched.as_ref().and_then(|p| text(p, "substrateKind")).unwrap_or("headless").to_string();
        let claim_id = text(&track.current, "claimId").unwrap_or_default().to_string();
        if matches!(release, "closed" | "gone") && starting {
            let failure = failure_of(&kind, "child_registration_failed", "session.spawn child host failed before registration");
            let mut t = Transition::new(&claim_id, "substrate_starting", "pre_send_rejected");
            t.failure = Some(failure.clone());
            if advance(store, identity, &t).is_ok() {
                return spawn_failure_error(&failure);
            }
        } else if release == "unresolved" && starting {
            let mut t = Transition::new(&claim_id, "substrate_starting", "uncertain");
            t.failure = Some(failure_of(&kind, "child_registration_release_unproven", "session.spawn child registration could not prove substrate release"));
            if let Ok(next) = advance(store, identity, &t) {
                track.current = next;
                track.launched = None;
            }
        } else if release == "absent" && starting {
            let t = Transition::new(&claim_id, "substrate_starting", "uncertain");
            if let Ok(next) = advance(store, identity, &t) {
                track.current = next;
                ambiguous = true;
            }
        }
    }
    if ambiguous {
        let message = track.current.get("failure").and_then(|f| text(f, "message")).unwrap_or("session.spawn state could not be advanced durably").to_string();
        fail("terminal_uncertain", &message)
    } else {
        fail("spawn_failed", "session.spawn could not be advanced durably")
    }
}

/// 기판을 증명한 대로 닫아 못 풀면 `uncertain`으로 남긴다(등록 단계 실패 공통 처리).
fn reject_or_uncertain(store: &SpawnStore, identity: &str, track: &mut Track, release: &str, failure: Value, uncertain_message: &str) -> Result<Map<String, Value>, String> {
    let claim_id = text(&track.current, "claimId").unwrap_or_default().to_string();
    let kind = text(&failure, "substrateKind").unwrap_or("headless").to_string();
    if matches!(release, "closed" | "gone") {
        let mut t = Transition::new(&claim_id, "substrate_starting", "pre_send_rejected");
        t.failure = Some(failure.clone());
        track.current = advance(store, identity, &t)?;
        track.launched = None;
        return Ok(spawn_failure_error(&failure));
    }
    let mut t = Transition::new(&claim_id, "substrate_starting", "uncertain");
    t.failure = Some(failure_of(&kind, "child_registration_release_unproven", "session.spawn child registration could not prove substrate release"));
    track.current = advance(store, identity, &t)?;
    track.launched = None;
    Ok(fail("terminal_uncertain", uncertain_message))
}

#[allow(clippy::too_many_lines)]
fn drive_steps(broker: &Arc<Broker>, store: &Arc<SpawnStore>, identity: &str, track: &mut Track, admission: &Admission, flight: &Arc<Flight>, recovered: bool) -> Result<Map<String, Value>, String> {
    let claim_id = text(&track.current, "claimId").unwrap_or_default().to_string();
    let mut pinned: Option<Pin> = None;
    if state_of(&track.current) == "prepared" {
        let prep = lifecycle::prepare_spawn_child(broker, Path::new(&admission.cwd), admission.model_id.as_deref(), admission.model_preset.as_deref())?;
        let mut t = Transition::new(&claim_id, "prepared", "substrate_starting");
        t.child_id = Some(prep.id.clone());
        track.current = advance(store, identity, &t)?;
        flight.set_phase(state_of(&track.current));
        let spec = LaunchSpec { child_session_id: prep.id.clone(), cwd: prep.cwd.clone(), argv: prep.argv.clone(), inherited_env: prep.inherited_env.clone(), env: prep.env.clone() };
        let proof = match spawn_substrate::launch(&spec) {
            Launched::Proof(proof) => proof,
            Launched::Failed { code, message } => {
                let failure = failure_of(if code == "substrate_unavailable" { "headless" } else { "tmux" }, code, &message);
                let mut t = Transition::new(&claim_id, "substrate_starting", "pre_send_rejected");
                t.failure = Some(failure.clone());
                track.current = advance(store, identity, &t)?;
                return Ok(spawn_failure_error(&failure));
            }
        };
        track.launched = Some(proof.clone());
        let mut t = Transition::new(&claim_id, "substrate_starting", "substrate_starting");
        t.child_id = Some(prep.id.clone());
        t.substrate_proof = Some(proof.clone());
        track.current = advance(store, identity, &t)?;
        flight.set_phase(state_of(&track.current));
        let kind = text(&proof, "substrateKind").unwrap_or("headless").to_string();
        // 기판 증명은 감독자를 가리키고, 효과 표지·등록은 진짜 SDK 호스트를 가리켜야 한다.
        let owner = match spawn_substrate::resolve_owner(&proof, prep.semantic_ready_deadline_at) {
            Ok(owner) => owner,
            Err(error) => {
                let release = release_unowned(track.launched.as_ref());
                let reason = error.code();
                let failure = failure_of(&kind, "lifecycle_owner_unresolved", &format!("session.spawn lifecycle owner resolution failed ({reason})"));
                let message = format!("session.spawn lifecycle owner resolution failed ({reason}) and substrate release could not be proven");
                return reject_or_uncertain(store, identity, track, release, failure, &message);
            }
        };
        let (pid, incarnation) = owner;
        if i64::try_from(now_ms()).unwrap_or(i64::MAX) >= prep.semantic_ready_deadline_at {
            return Err("Lifecycle owner deadline expired".into());
        }
        lifecycle::write_spawn_effect_marker(&prep.root, &prep.id, pid, &prep.effect_marker, &incarnation)?;
        if i64::try_from(now_ms()).unwrap_or(i64::MAX) >= prep.semantic_ready_deadline_at {
            return Err("Lifecycle marker deadline expired".into());
        }
        let registration = await_registration(broker, &prep.id, &prep.cwd.to_string_lossy(), &prep.root.to_string_lossy(), (pid, &incarnation), &prep.effect_marker, prep.semantic_ready_deadline_at);
        let registration = match registration.filter(|_| i64::try_from(now_ms()).unwrap_or(i64::MAX) < prep.semantic_ready_deadline_at) {
            Some(found) => Ok(found),
            None => await_late_spawn_host_verdict(
                broker,
                &prep.id,
                &prep.cwd.to_string_lossy(),
                &prep.root.to_string_lossy(),
                (pid, &incarnation),
                &prep.effect_marker,
                Duration::from_millis(SPAWN_LATE_REGISTRATION_RECHECK_MS),
            ),
        };
        let (pin, _row) = match registration {
            Ok(found) => found,
            Err((_miss, observed_failure)) => {
                let release = release_unowned(track.launched.as_ref());
                let (code, msg) = match observed_failure.as_ref().and_then(|ev| ev.artifact.get("message").and_then(Value::as_str)) {
                    Some(reason) => ("child_startup_failed", reason.to_string()),
                    None => ("child_registration_timeout", "session.spawn child host did not register before the bounded admission deadline".to_string()),
                };
                let failure = failure_of(&kind, code, &msg);
                return reject_or_uncertain(store, identity, track, release, failure, "session.spawn child registration is uncertain (substrate release could not be proven)");
            }
        };
        pinned = Some(pin.clone());
        let now = now_ms();
        let mut authority = Map::new();
        authority.insert("version".into(), 1.into());
        authority.insert("authorityId".into(), crate::rand_base64url(24).into());
        authority.insert("claimId".into(), claim_id.clone().into());
        authority.insert("childId".into(), prep.id.clone().into());
        authority.insert("ownerSessionId".into(), admission.owner_session_id.clone().into());
        authority.insert("lifecycleIdentity".into(), identity.into());
        for key in ["substrateKind", "providerIdentity", "nativeSessionId", "pid", "processIncarnation", "ownerGeneration", "stateFileProof"] {
            if let Some(value) = proof.get(key) {
                authority.insert(key.into(), value.clone());
            }
        }
        authority.insert("endpointGeneration".into(), gjc_sdk_state::index::js_integer(pin.endpoint_generation));
        authority.insert("endpointPid".into(), gjc_sdk_state::index::js_integer(pin.pid));
        authority.insert("endpointIncarnation".into(), pin.incarnation.clone().into());
        authority.insert("endpointCwd".into(), pin.cwd.clone().into());
        authority.insert("endpointStateRoot".into(), pin.state_root.clone().into());
        if let Some(root_identity) = canonical_state_root_identity(&pin.state_root) {
            authority.insert("endpointStateRootIdentity".into(), root_identity.into());
        }
        authority.insert("closeState".into(), "active".into());
        authority.insert("createdAt".into(), now.into());
        authority.insert("updatedAt".into(), now.into());
        let mut t = Transition::new(&claim_id, "substrate_starting", "authority_active");
        t.child_id = Some(prep.id.clone());
        t.authority = Some(Value::Object(authority));
        track.current = advance(store, identity, &t)?;
        flight.set_phase(state_of(&track.current));
    }
    if state_of(&track.current) == "authority_active" {
        let mut t = Transition::new(&claim_id, "authority_active", "seed_prepared");
        t.seed = Some(json!({"version": 2, "phase": "prepared", "clientRef": crate::rand_base64url(24)}));
        track.current = advance(store, identity, &t)?;
        flight.set_phase(state_of(&track.current));
    }
    let lease_owned = track.current.get("preSendLease").and_then(|l| text(l, "status")) == Some("owned");
    if state_of(&track.current) != "seed_prepared" || !lease_owned || track.current.get("seed").is_none() || track.current.get("childId").is_none() {
        return Ok(fail("terminal_uncertain", "session.spawn cannot proceed from its durable state"));
    }
    let mut prepared_seed = track.current.get("seed").cloned().unwrap_or(Value::Null);
    // 복구 소유자는 이전 프로세스가 띄운 기판을 이어받는다. 씨앗을 건네기 전에 그 기판을 다시 증명한다: 바뀌었거나 사라진 기판에는 prompt를 주지 않는다.
    if recovered {
        let Some(authority) = store.authority(identity) else { return Ok(fail("terminal_uncertain", "session.spawn authority is unavailable after restart")) };
        pinned = pin_from_authority(&authority);
        let verdict = if pinned.is_none() { Verdict::Gone } else { spawn_substrate::verify(&proof_from_authority(&authority)) };
        if verdict != Verdict::Verified {
            let mut t = Transition::new(&claim_id, "seed_prepared", "uncertain");
            set_phase(&mut prepared_seed, "uncertain");
            t.seed = Some(prepared_seed.clone());
            track.current = advance(store, identity, &t)?;
            flight.set_phase(state_of(&track.current));
            return Ok(fail("terminal_uncertain", "session.spawn substrate could not be re-proven after restart"));
        }
    }
    let lease_epoch = track.current.get("preSendLease").and_then(|l| text(l, "epoch")).unwrap_or_default().to_string();
    // 완전한 고정이 없으면 사전 전송 임대를 소비하지 않는다.
    let Some(pin) = pinned else { return Ok(fail("terminal_uncertain", "session.spawn endpoint pin is unavailable before dispatch")) };
    let client_ref = text(&prepared_seed, "clientRef").unwrap_or_default().to_string();
    let mut dispatching = prepared_seed.clone();
    set_phase(&mut dispatching, "dispatching");
    let mut t = Transition::new(&claim_id, "seed_prepared", "dispatching");
    t.lease_epoch = Some(lease_epoch);
    t.seed = Some(dispatching);
    track.current = advance(store, identity, &t)?;
    flight.set_phase(state_of(&track.current));
    track.handed_off = true;
    match dispatch_prompt(broker, &pin, &admission.task, &client_ref) {
        Dispatch::Accepted { command_id, turn_id, accepted_at } => {
            let mut seed = prepared_seed.clone();
            set_phase(&mut seed, "accepted");
            if let Some(map) = seed.as_object_mut() {
                map.insert("commandId".into(), command_id.into());
                map.insert("turnId".into(), turn_id.into());
                map.insert("acceptedAt".into(), accepted_at.into());
                map.insert("lastQ26Status".into(), "accepted".into());
                map.insert("observedAt".into(), now_ms().into());
            }
            let mut t = Transition::new(&claim_id, "dispatching", "accepted");
            t.seed = Some(seed);
            track.current = advance(store, identity, &t)?;
            flight.set_phase(state_of(&track.current));
            Ok(ok_reply(spawn_result(store, "spawn_accepted", &track.current)))
        }
        Dispatch::PreSendRejected => {
            let mut seed = prepared_seed.clone();
            set_phase(&mut seed, "pre_send_rejected");
            let mut t = Transition::new(&claim_id, "dispatching", "pre_send_rejected");
            t.proven_no_handoff = true;
            t.seed = Some(seed);
            track.current = advance(store, identity, &t)?;
            flight.set_phase(state_of(&track.current));
            close_rejected_substrate(broker, store, identity);
            Ok(fail("spawn_failed", "session.spawn seed delivery was rejected before handoff"))
        }
        Dispatch::Uncertain => {
            let mut seed = prepared_seed.clone();
            set_phase(&mut seed, "uncertain");
            let mut t = Transition::new(&claim_id, "dispatching", "uncertain");
            t.seed = Some(seed);
            track.current = advance(store, identity, &t)?;
            flight.set_phase(state_of(&track.current));
            Ok(fail("terminal_uncertain", "session.spawn seed delivery outcome is uncertain"))
        }
    }
}

fn set_phase(seed: &mut Value, phase: &str) {
    if let Some(map) = seed.as_object_mut() {
        map.insert("phase".into(), phase.into());
    }
}

/// 원본 `#closeSpawnSubstrate`: 거절된 claim의 기판을 정확히 증명하고 닫는다(실패는 삼킨다).
fn close_rejected_substrate(_broker: &Broker, store: &SpawnStore, identity: &str) {
    let Some(authority) = store.authority(identity) else { return };
    if text(&authority, "closeState") != Some("active") {
        return;
    }
    let proof = proof_from_authority(&authority);
    if spawn_substrate::verify(&proof) == Verdict::Verified {
        let _ = spawn_substrate::close(&proof);
    }
}

/// 원본 `#reconcileUncertainRegistration`: 등록에 묶이지 못한 발사를 멱등 재시도에서 다시 증명한다.
fn reconcile_uncertain_registration(store: &SpawnStore, identity: &str, claim: &Value) -> Map<String, Value> {
    let (Some(proof), Some(_child)) = (claim.get("substrateProof"), claim.get("childId")) else { return fail("terminal_uncertain", "session.spawn registration authority is unavailable for reconciliation") };
    if state_of(claim) != "uncertain" || claim.get("authorityRef").is_some() {
        return fail("terminal_uncertain", "session.spawn registration authority is unavailable for reconciliation");
    }
    let verdict = spawn_substrate::verify(proof);
    if verdict == Verdict::Mismatch {
        return fail("terminal_uncertain", "session.spawn registration proof no longer matches the launch");
    }
    if verdict == Verdict::Verified && spawn_substrate::close(proof).is_err() {
        return fail("terminal_uncertain", "session.spawn child registration remains unresolved after the bounded close attempt");
    }
    let message = if verdict == Verdict::Gone { "session.spawn child host exited before registration" } else { "session.spawn child host was closed before registration" };
    let failure = failure_of(text(proof, "substrateKind").unwrap_or("headless"), "child_registration_reconciled_failed", message);
    let mut t = Transition::new(text(claim, "claimId").unwrap_or_default(), "uncertain", "pre_send_rejected");
    t.failure = Some(failure.clone());
    match advance(store, identity, &t) {
        Ok(_) => spawn_failure_error(&failure),
        Err(_) => fail("terminal_uncertain", "session.spawn registration reconciliation could not be persisted"),
    }
}

/// 원본 `#reconcileSpawnReplay`: 합류한 non-owner claim을 저장된 사실만으로 푼다. 알 수 없는 결과는 다시 prompt하지 않고 불확실로 남긴다.
fn reconcile_replay(broker: &Broker, store: &SpawnStore, identity: &str, claim: &Value) -> Map<String, Value> {
    match state_of(claim) {
        "dispatching" => {}
        "substrate_starting" => return fail("terminal_uncertain", "session.spawn substrate state requires reconciliation"),
        other => return fail("spawn_in_progress", &format!("session.spawn is {other}")),
    }
    let (Some(_child), Some(seed)) = (text(claim, "childId"), claim.get("seed")) else { return fail("terminal_uncertain", "session.spawn dispatch facts are unavailable") };
    // Q26 재생은 고정한 끝점하고만 말한다: 같은 id의 낯선 호스트가 답해 그 사실이 이 claim의 수락으로 적히면 안 된다.
    let Some(pin) = store.authority(identity).as_ref().and_then(pin_from_authority) else { return fail("terminal_uncertain", "session.spawn endpoint authority is unavailable for replay") };
    let client_ref = text(seed, "clientRef").unwrap_or_default().to_string();
    let q26 = reconcile_prompt(broker, &pin, &client_ref);
    let ref_mismatch = q26.client_ref.as_deref().is_some_and(|r| r != client_ref);
    let observe = |status: &str| {
        let mut next = seed.clone();
        if let Some(map) = next.as_object_mut() {
            map.insert("lastQ26Status".into(), status.into());
            map.insert("observedAt".into(), now_ms().into());
        }
        let _ = store.persist_seed_observation(identity, &next);
    };
    if !ref_mismatch && matches!(q26.status, "accepted" | "in_flight" | "terminal_ok") && let (Some(command_id), Some(turn_id)) = (q26.command_id.clone(), q26.turn_id.clone()) {
        let mut accepted = seed.clone();
        if let Some(map) = accepted.as_object_mut() {
            map.insert("phase".into(), "accepted".into());
            map.insert("commandId".into(), command_id.into());
            map.insert("turnId".into(), turn_id.into());
            map.insert("acceptedAt".into(), q26.accepted_at.unwrap_or_else(now_ms).into());
            map.insert("lastQ26Status".into(), q26.status.into());
            map.insert("observedAt".into(), now_ms().into());
        }
        let mut t = Transition::new(text(claim, "claimId").unwrap_or_default(), "dispatching", "accepted");
        t.seed = Some(accepted);
        return match advance(store, identity, &t) {
            Ok(next) => ok_reply(spawn_result(store, "spawn_replayed", &next)),
            Err(_) => fail("terminal_uncertain", "session.spawn replay could not be advanced durably"),
        };
    }
    if !ref_mismatch && q26.status == "failed" {
        observe("failed");
        return fail("spawn_failed", "session.spawn seed turn failed after handoff");
    }
    observe("unknown");
    fail("terminal_uncertain", "session.spawn outcome is unknown")
}

impl Broker {
    /// 원본 `#recoverSpawnClaims`: 시작 때 끝나지 않은 claim을 정리한다. 대체 자식을 만들거나 prompt를 다시 보내지 않는다. 실패는 닫힌 채 그대로 둔다.
    fn recover_spawn_claims(&self, store: &SpawnStore) {
        for claim in store.claims() {
            let identity = text(&claim, "lifecycleIdentity").unwrap_or_default().to_string();
            let claim_id = text(&claim, "claimId").unwrap_or_default().to_string();
            match state_of(&claim) {
                "substrate_starting" => {
                    let _ = store.persist_transition(&identity, &Transition::new(&claim_id, "substrate_starting", "uncertain"));
                }
                "authority_active" => {
                    // 원래 기판이 아직 살아 있다는 정확한 증거가 있을 때만 전진한다. 증명 못 하면 불확실로 남는다.
                    let authority = store.authority(&identity);
                    let verified = authority.as_ref().is_some_and(|a| pin_from_authority(a).is_some() && spawn_substrate::verify(&proof_from_authority(a)) == Verdict::Verified);
                    if verified {
                        let mut t = Transition::new(&claim_id, "authority_active", "seed_prepared");
                        t.seed = Some(json!({"version": 2, "phase": "prepared", "clientRef": crate::rand_base64url(24)}));
                        let _ = store.persist_transition(&identity, &t);
                    } else {
                        let _ = store.persist_transition(&identity, &Transition::new(&claim_id, "authority_active", "uncertain"));
                    }
                }
                "dispatching" => {
                    let me = self;
                    let _ = reconcile_replay(me, store, &identity, &claim);
                }
                _ => {}
            }
        }
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
pub(crate) enum CloseOutcome {
    Closed,
    Uncertain,
    Retained,
}

fn after(previous: &Value, key: &str) -> u64 {
    now_ms().max(previous.get(key).and_then(Value::as_u64).unwrap_or(0) + 1)
}

fn authority_with(authority: &Value, edit: impl FnOnce(&mut Map<String, Value>)) -> Value {
    let mut next = authority.as_object().cloned().unwrap_or_default();
    edit(&mut next);
    Value::Object(next)
}

/// 원본 `#closeSpawnHostGracefully`: headless 호스트는 자기 끝점으로 먼저 닫혀 끝점을 지우고 세션을 정리한다. 확인 응답이 있어야 정리 유예를 준다.
fn close_host_gracefully(broker: &Broker, authority: &Value, proof: &Value) -> Verdict {
    let Some(pin) = pin_from_authority(authority) else { return Verdict::Verified };
    if !request_host_close(broker, &pin) {
        return Verdict::Verified;
    }
    let grace = Duration::from_millis(broker.settings.spawn_host_close_grace_ms);
    let started = Instant::now();
    loop {
        let verdict = spawn_substrate::verify(proof);
        if verdict != Verdict::Verified {
            return verdict;
        }
        let Some(remaining) = grace.checked_sub(started.elapsed()).filter(|d| !d.is_zero()) else { return Verdict::Verified };
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}

/// 원본 `#closeSpawnAuthority`: 정확히 다시 증명한 기판만 바꾼다. 신원이 어긋나면 불확실을 남기고 이름·PID만으로는 치우지 않는다. 반복 닫기는 안전하게 재생된다.
pub(crate) fn close_spawn_authority(broker: &Broker, store: &SpawnStore, identity: &str) -> CloseOutcome {
    close_spawn_authority_with_proof(broker, store, identity, None)
}

fn close_spawn_authority_with_proof(
    broker: &Broker,
    store: &SpawnStore,
    identity: &str,
    idle_host_exited: Option<&IndexedSession>,
) -> CloseOutcome {
    let Some(claim) = store.claim(identity) else { return CloseOutcome::Retained };
    let authority = store.authority(identity);
    if state_of(&claim) == "closed" && authority.as_ref().is_none_or(|a| text(a, "closeState") == Some("closed")) {
        return CloseOutcome::Closed;
    }
    let claim_id = text(&claim, "claimId").unwrap_or_default().to_string();
    let Some(authority) = authority else {
        // 권한 행 없이 기판 증명만 있는 claim(등록 전에 멈춘 발사).
        let (Some(proof), Some(_child)) = (claim.get("substrateProof"), claim.get("childId")) else { return CloseOutcome::Retained };
        let verdict = spawn_substrate::verify(proof);
        let mut gone = verdict == Verdict::Gone;
        if verdict == Verdict::Verified {
            gone = spawn_substrate::close(proof).is_ok() && spawn_substrate::verify(proof) == Verdict::Gone;
        }
        let from: &'static str = static_state(state_of(&claim));
        if !gone {
            if state_of(&claim) != "uncertain" {
                let mut t = Transition::new(&claim_id, from, "uncertain");
                t.failure = Some(failure_of(text(proof, "substrateKind").unwrap_or("headless"), "child_close_unresolved", "session.spawn child close could not be proven"));
                if store.persist_transition(identity, &t).is_err() {
                    return CloseOutcome::Retained;
                }
            }
            return if verdict == Verdict::Mismatch { CloseOutcome::Uncertain } else { CloseOutcome::Retained };
        }
        return if store.persist_transition(identity, &Transition::new(&claim_id, from, "closed")).is_ok() { CloseOutcome::Closed } else { CloseOutcome::Retained };
    };
    if text(&authority, "closeState") == Some("closed") {
        return CloseOutcome::Closed;
    }
    let proof = proof_from_authority(&authority);
    let verdict = spawn_substrate::verify(&proof);
    if verdict == Verdict::Mismatch {
        if text(&authority, "closeState") != Some("uncertain") {
            let at = after(&authority, "updatedAt");
            let next = authority_with(&authority, |a| {
                a.insert("closeState".into(), "uncertain".into());
                a.insert("updatedAt".into(), at.into());
            });
            let _ = store.persist_authority(identity, &next);
        }
        return CloseOutcome::Uncertain;
    }
    let mut authority = authority;
    if text(&authority, "closeState") == Some("active") {
        let at = after(&authority, "updatedAt");
        let next = authority_with(&authority, |a| {
            a.insert("closeState".into(), "close_requested".into());
            a.insert("closeRequestedAt".into(), at.into());
            a.insert("updatedAt".into(), at.into());
        });
        match store.persist_authority(identity, &next) {
            Ok(advanced) => authority = advanced.authority.unwrap_or(next),
            Err(_) => return CloseOutcome::Retained,
        }
    }
    // headless 자식은 그 정확한 프로세스가 사라졌다는 증명으로 닫힌다: 스스로 먼저 끝난 자식도 신호 없이 닫힌다.
    // `ifIdle: true`로 호스트를 먼저 종료한 경우(`idle_host_exited`)에는 이미 호스트가 유휴 종료했으므로 추가 graceful close를 생략한다.
    let mut current = if verdict == Verdict::Verified && idle_host_exited.is_none() {
        close_host_gracefully(broker, &authority, &proof)
    } else {
        verdict
    };
    if current == Verdict::Verified && idle_host_exited.is_none() {
        let _ = spawn_substrate::close(&proof);
        current = spawn_substrate::verify(&proof);
    }
    if current != Verdict::Gone {
        return CloseOutcome::Retained;
    }
    let at = after(&authority, "updatedAt");
    let closed = authority_with(&authority, |a| {
        a.insert("closeState".into(), "closed".into());
        a.insert("closedAt".into(), at.into());
        a.insert("updatedAt".into(), at.into());
    });
    let Some(latest) = store.claim(identity) else { return CloseOutcome::Retained };
    if state_of(&latest) != "closed" {
        let mut t = Transition::new(text(&latest, "claimId").unwrap_or_default(), static_state(state_of(&latest)), "closed");
        t.authority = Some(closed);
        if store.persist_transition(identity, &t).is_err() {
            return CloseOutcome::Retained;
        }
    }
    CloseOutcome::Closed
}

fn static_state(state: &str) -> &'static str {
    ["prepared", "substrate_starting", "authority_active", "seed_prepared", "dispatching", "accepted", "pre_send_rejected", "uncertain", "closed"].into_iter().find(|s| *s == state).unwrap_or("closed")
}

/// 원본 `#maybeCloseSpawnChild`: spawn으로 만든 자식의 `session.close`는 claim/authority를 거친다. 아니면 `None`(일반 경로).
/// `idle_host_exited`가 주어지면 `ifIdle: true` 호스트 선종료 증명을 사용해 권한을 닫는다(#7540).
pub(crate) fn maybe_close_child(
    broker: &Broker,
    input: &Map<String, Value>,
    idle_host_exited: Option<&IndexedSession>,
) -> Option<Map<String, Value>> {
    let store = broker.spawn_store()?;
    // 일반 정규화가 받아 주는 `id` 별칭도 같은 값으로 읽는다(원본 5550 앞의 주석).
    let supplied: Vec<&Value> = ["sessionId", "id"].iter().filter_map(|k| input.get(*k)).collect();
    let ids: Vec<&str> = supplied.iter().filter_map(|v| v.as_str().filter(|s| !s.is_empty())).collect();
    let session_id = match ids.as_slice() {
        [first, rest @ ..] if ids.len() == supplied.len() && rest.iter().all(|v| v == first) => *first,
        _ => return None,
    };
    let claim = store.claims().into_iter().find(|c| text(c, "childId") == Some(session_id))?;
    let identity = text(&claim, "lifecycleIdentity").unwrap_or_default().to_string();
    Some(match close_spawn_authority_with_proof(broker, &store, &identity, idle_host_exited) {
        CloseOutcome::Closed => ok_reply(json!({"code": "spawn_child_closed", "sessionId": session_id})),
        CloseOutcome::Uncertain => fail("terminal_uncertain", "session.close substrate identity could not be re-proven"),
        CloseOutcome::Retained => fail("close_refused", "session.close could not complete for the spawned child"),
    })
}

impl Broker {
    /// 원본 `#reapSpawnOrphans`: 마스터를 잃은 자식을 유예 뒤 정확한 닫기로 거둔다. 하트비트 틱마다 한 번씩 돈다. 블로킹.
    pub(crate) fn reap_spawn_orphans_blocking(&self) {
        if self.spawn.reaping.swap(true, Ordering::SeqCst) || self.is_stopping() {
            return;
        }
        self.reap_pass();
        self.spawn.reaping.store(false, Ordering::SeqCst);
    }

    fn reap_pass(&self) {
        let Some(store) = self.spawn_store() else { return };
        let grace = self.settings.master_orphan_grace_ms;
        let mut rows: Option<Vec<IndexedSession>> = None;
        for claim in store.claims() {
            let identity = text(&claim, "lifecycleIdentity").unwrap_or_default().to_string();
            let Some(authority) = store.authority(&identity) else { continue };
            let close_state = text(&authority, "closeState").unwrap_or_default();
            if close_state != "active" && close_state != "close_requested" {
                continue;
            }
            if close_state == "close_requested" {
                close_spawn_authority(self, &store, &identity);
                continue;
            }
            if rows.is_none() {
                match self.index_identities_blocking() {
                    Ok(list) => rows = Some(list),
                    Err(_) => return,
                }
            }
            let owner = text(&authority, "ownerSessionId").unwrap_or_default();
            let master_alive = rows.as_ref().is_some_and(|rows| {
                rows.iter().any(|row| {
                    row.endpoint_generation > 0.0 && row.live && !row.terminal && !row.terminal_uncertain && row.master_role.as_ref().is_some_and(|r| text(r, "role") == Some("master") && text(r, "ownerSessionId") == Some(owner))
                })
            });
            let orphaned_at = authority.get("orphanedAt").and_then(Value::as_u64);
            let recovered_at = authority.get("orphanRecoveredAt").and_then(Value::as_u64);
            let orphan_pending = orphaned_at.is_some() && recovered_at.is_none_or(|r| orphaned_at.is_some_and(|o| r < o));
            let now = now_ms();
            if master_alive {
                if orphan_pending {
                    let at = after(&authority, "updatedAt");
                    let next = authority_with(&authority, |a| {
                        a.insert("orphanRecoveredAt".into(), at.into());
                        a.insert("updatedAt".into(), at.into());
                    });
                    let _ = store.persist_authority(&identity, &next);
                }
                continue;
            }
            if !orphan_pending {
                let at = after(&authority, "updatedAt");
                let next = authority_with(&authority, |a| {
                    a.shift_remove("orphanRecoveredAt");
                    a.insert("orphanedAt".into(), at.into());
                    a.insert("updatedAt".into(), at.into());
                });
                let _ = store.persist_authority(&identity, &next);
                continue;
            }
            if orphaned_at.is_some_and(|o| now.saturating_sub(o) >= grace) {
                close_spawn_authority(self, &store, &identity);
            }
        }
    }
}

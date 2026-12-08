//! 수명 주기 연산: `session.create`·`session.resume`·`session.fork`·`session.close`·`session.delete`·`session.reconcile_uncertain`,
//! `session.lookup`, `broker.lookup_lifecycle`. 원본 `Broker.#handleRequest`(broker.ts 5539-5990)·`#lookupLifecycle`(5410-5444)·
//! `normalizeBrokerInput`(5879-5970)·`lifecycleTarget`(1198-1230)·`launchInput`(lifecycle.ts 6091-6280)·`executeLifecycleResponse`(6910-)의 이 구현이 맡는 줄기.
//!
//! 멱등성: 열쇠마다 신원(HMAC)이 하나이고, 같은 열쇠가 같은 요청이면 끝난 결과를 그대로 돌려주고(생성·이어받기·가르기는 endpoint만 새로 읽는다),
//! 다른 요청이면 `idempotency_conflict`다. 같은 대상의 요청은 한 줄로 서고(원본 `#chains`), 끝난 결과는 원장에 적은 뒤 다시 읽어 대조한다.
//!
//! 옮기지 않은 것(요청하면 `unavailable`로 분명히 거절한다): worktree 준비(`worktree`),
//! `mcpServers`·`env`·`unsetEnv`, `modelPreset` 프로필 검증(호스트가 시작할 때 검증한다), 다단계 삭제 정리 영수증(`cleanup_pending`), 강제 정리(`forceRetireStale`),
//! 종료 불확실 은퇴 증명(`session.reconcile_uncertain`은 이 구현이 그런 행을 쓴 적이 없어 원본이 증명 전에 내는 오류까지만 같다), v3 이전 신원 이주.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gjc_sdk_state::index::IndexedSession;
use serde_json::{Map, Value, json};

use crate::ledger::{Begin, Entry, Ledger, Metadata, ReadBack, canonical_json, sha256_hex};
use crate::lifecycle::{self, Launch};
use crate::ops_endpoint::{EndpointAuthority, endpoint_incarnation, expected_authority, is_canonical_session_id, read_endpoint_blocking};
use crate::ownership_probe::OwnerProbeResult;
use crate::{Broker, error_reply, ok_reply};

const RESUME_HELD_WAIT_MS: u64 = 500;
const RESUME_HELD_POLL_MS: u64 = 25;

pub(crate) const LIFECYCLE_OPERATIONS: &[&str] = &["session.create", "session.fork", "session.resume", "session.close", "session.delete", "session.reconcile_uncertain"];

/// 브로커가 들고 있는 수명 주기 상태: 원장(처음 쓸 때 연다)과 대상별 직렬화 줄.
#[derive(Default)]
pub(crate) struct LifecycleState {
    ledger: Mutex<Option<Arc<Ledger>>>,
    chains: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl Broker {
    pub(crate) fn ledger(&self) -> Result<Arc<Ledger>, String> {
        let mut guard = self.lifecycle.ledger.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ledger) = guard.as_ref() {
            return Ok(Arc::clone(ledger));
        }
        let ledger = Arc::new(Ledger::open(&self.settings.agent_dir)?);
        for warning in ledger.warnings() {
            crate::log_warn(&format!("sdk broker: {warning}"));
        }
        *guard = Some(Arc::clone(&ledger));
        Ok(ledger)
    }

    /// 원장을 미리 열어 지난 실행이 남긴 효과 중 행을 `terminal_uncertain`으로 닫는다(브로커 시작 때 부른다).
    pub(crate) fn open_ledger_blocking(&self) -> Result<(), String> {
        self.ledger().map(|_| ())
    }
}

fn invalid(message: &str) -> Map<String, Value> {
    error_reply("invalid_input", message)
}

fn text(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// Node `path.resolve`: 절대 경로로 만들고 `.`·`..`·중복 구분자를 정리한다(링크는 따라가지 않는다).
pub(crate) fn js_resolve(path: &str) -> String {
    let base = if Path::new(path).is_absolute() { PathBuf::from(path) } else { std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(path) };
    let mut out = PathBuf::from("/");
    for part in base.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => out.push(name),
            _ => {}
        }
    }
    out.to_string_lossy().into_owned()
}

/// 원본 `canonicalDeleteLocatorPath`: 있는 경로는 실경로, 아니면 어휘 경로.
fn canonical_existing(path: &str) -> String {
    let lexical = js_resolve(path);
    std::fs::canonicalize(&lexical).map(|p| p.to_string_lossy().into_owned()).unwrap_or(lexical)
}

/// 원본 `normalizeAliasedString`(경로 정규화 인자 포함).
fn aliased_path(entries: &[(&str, Option<&Value>)], canonical: &str, normalize: &dyn Fn(&str) -> String) -> Result<Option<String>, String> {
    let supplied: Vec<&Value> = entries.iter().filter_map(|(_, v)| *v).collect();
    if supplied.is_empty() {
        return Ok(None);
    }
    let mut values = Vec::new();
    for value in supplied {
        match value.as_str() {
            Some(s) if !s.is_empty() => values.push(normalize(s)),
            _ => return Err(format!("{canonical} must be a non-empty string")),
        }
    }
    if values.iter().any(|v| *v != values[0]) {
        return Err(format!("{canonical} aliases conflict"));
    }
    Ok(Some(values.remove(0)))
}

/// 원본 `normalizeBrokerInput`의 수명 주기 연산 몫(5906-5965): `cwd`·`path`·`target.path`와 `stateRoot`의 별칭을 하나로 모은다.
pub(crate) fn normalize_lifecycle(operation: &str, input: &Map<String, Value>, normalized: &mut Map<String, Value>) -> Result<(), Map<String, Value>> {
    let target = input.get("target").and_then(Value::as_object);
    let resolve: &dyn Fn(&str) -> String = if operation == "session.delete" { &canonical_existing } else { &js_resolve };
    let cwd = aliased_path(&[("cwd", input.get("cwd")), ("path", input.get("path")), ("targetPath", target.and_then(|t| t.get("path")))], "cwd", resolve).map_err(|m| invalid(&m))?;
    if let Some(cwd) = &cwd {
        normalized.insert("cwd".into(), json!(cwd));
        normalized.shift_remove("path");
    }
    let root = aliased_path(&[("stateRoot", input.get("stateRoot")), ("targetStateRoot", target.and_then(|t| t.get("stateRoot")))], "stateRoot", resolve).map_err(|m| invalid(&m))?;
    let default_root = |cwd: &str| Path::new(cwd).join(".gjc").join("state").to_string_lossy().into_owned();
    if let Some(root) = &root
        && cwd.as_ref().is_none_or(|c| *root != default_root(c))
    {
        return Err(invalid("stateRoot must be the default .gjc/state for cwd."));
    }
    if let Some(cwd) = &cwd {
        normalized.insert("stateRoot".into(), json!(default_root(cwd)));
    } else if root.is_some() {
        return Err(invalid("stateRoot requires cwd."));
    }
    if operation == "session.delete" {
        const OWNER_FIELDS: &[&str] = &[
            "taskArtifactOwnerDeletionEvidence",
            "taskArtifactOwnerRetirementContinuation",
            "taskArtifactOwnerRetirementOutcome",
            "taskArtifactOwnerPayloadRetired",
            "taskArtifactOwnerNamespaceRetained",
            "taskArtifactOwnerRetired",
            "taskArtifactOwnerTranscriptDeleted",
            "taskArtifactOwnerCleanupError",
        ];
        let has = |v: Option<&Value>| v.and_then(Value::as_object).is_some_and(|o| OWNER_FIELDS.iter().any(|k| o.contains_key(*k)));
        if has(Some(&Value::Object(input.clone()))) || has(input.get("target")) || has(input.get("cleanup")) {
            return Err(invalid("Task-artifact owner cleanup state is broker-managed and cannot be supplied by clients."));
        }
    }
    if let Some(target) = target {
        let mut rest = target.clone();
        rest.shift_remove("path");
        rest.shift_remove("stateRoot");
        if rest.is_empty() {
            normalized.shift_remove("target");
        } else {
            normalized.insert("target".into(), Value::Object(rest));
        }
    }
    if operation == "session.delete"
        && let Some(path) = aliased_path(&[("sessionPath", input.get("sessionPath"))], "sessionPath", &canonical_existing).map_err(|m| invalid(&m))?
    {
        normalized.insert("sessionPath".into(), json!(path));
    }
    Ok(())
}

/// 원본 `lifecycleRequestIdentity`: 부트스트랩 서명 재료는 요청 신원이 아니다.
fn request_identity(input: &Map<String, Value>) -> Value {
    let mut identity = input.clone();
    identity.shift_remove("coordinatorSidecarSigningKey");
    identity.shift_remove("coordinatorSidecarKeyId");
    Value::Object(identity)
}

/// 원본 `lifecycleFingerprint`: `JSON.stringify({operation, input})`의 sha256(키 순서는 삽입 순서).
fn fingerprint(operation: &str, input: &Map<String, Value>) -> String {
    sha256_hex(&json!({"operation": operation, "input": request_identity(input)}).to_string())
}

fn request_hash(operation: &str, input: &Map<String, Value>) -> String {
    sha256_hex(&canonical_json(&json!({"operation": operation, "input": request_identity(input)})))
}

/// 원본 `lifecycleTarget`: 같은 대상의 요청을 한 줄로 세우고 신원에 묶는 값.
fn lifecycle_target(operation: &str, input: &Map<String, Value>) -> Value {
    let target = input.get("target").and_then(Value::as_object);
    let string = |values: &[Option<&Value>]| values.iter().find_map(|v| text(*v)).map(str::to_string);
    let root = string(&[input.get("stateRoot"), target.and_then(|t| t.get("stateRoot"))]).or_else(|| string(&[input.get("cwd"), input.get("path"), target.and_then(|t| t.get("path"))]).map(|cwd| Path::new(&cwd).join(".gjc").join("state").to_string_lossy().into_owned()));
    let id = string(&[input.get("sessionId"), input.get("id")]);
    let mut out = Map::new();
    let mut put = |key: &str, value: Option<String>| {
        if let Some(value) = value {
            out.insert(key.into(), json!(value));
        }
    };
    match operation {
        "session.create" => put("root", root),
        "session.fork" => {
            put("root", root);
            put("sourceSessionId", string(&[input.get("sourceSessionId"), input.get("sourceId")]));
            put("sourceSessionPath", string(&[input.get("sourceSessionPath"), input.get("sourcePath"), input.get("sessionPath")]));
            put("sourceEntryId", string(&[input.get("sourceEntryId")]));
        }
        "session.resume" | "session.delete" | "session.reconcile_uncertain" => put("sessionId", id),
        "session.close" => {
            put("sessionId", id);
            if let (Some(generation), Some(incarnation)) = (input.get("endpointGeneration").and_then(Value::as_f64), input.get("endpointIncarnation").and_then(Value::as_str)) {
                let safe = generation.fract() == 0.0 && generation > 0.0 && generation <= 9_007_199_254_740_991.0;
                if safe && incarnation.len() == 64 && incarnation.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
                    out.insert("endpointGeneration".into(), gjc_sdk_state::index::js_integer(generation));
                    out.insert("endpointIncarnation".into(), json!(incarnation));
                }
            }
        }
        _ => {}
    }
    Value::Object(out)
}

fn lookup_error(code: &str, message: &str) -> Map<String, Value> {
    error_reply(code, message)
}

/// 원본 `#lookupLifecycle`.
fn lookup_lifecycle(broker: &Broker, requested_operation: &str, key: Option<&str>, requested_fingerprint: &str) -> Map<String, Value> {
    let Some(key) = key.filter(|k| !k.is_empty()) else { return invalid("operation, idempotencyKey, and fingerprint are required") };
    if requested_operation == "session.spawn" {
        return invalid("session.spawn does not support lifecycle lookup");
    }
    if !LIFECYCLE_OPERATIONS.contains(&requested_operation) {
        return lookup_error("not_found", "lifecycle operation was not found");
    }
    let ledger = match broker.ledger() {
        Ok(l) => l,
        Err(e) => return error_reply("unavailable", &format!("lifecycle ledger is unavailable: {e}")),
    };
    let identity = match lifecycle::derive_identity(&broker.settings.agent_dir, requested_operation, key, None) {
        Ok(i) => i,
        Err(e) => return error_reply("unavailable", &format!("lifecycle identity is unavailable: {e}")),
    };
    let entry = ledger.get(&identity).or_else(|| ledger.find_by_operation_key(&format!("{requested_operation}\0{key}"), Some(requested_fingerprint)));
    let Some(entry) = entry else { return lookup_error("not_found", "lifecycle operation was not found") };
    if entry.get("fingerprint").and_then(Value::as_str) != Some(requested_fingerprint) {
        return lookup_error("idempotency_conflict", "lifecycle request fingerprint differs");
    }
    match entry.get("state").and_then(Value::as_str) {
        Some("terminal_uncertain") => return lookup_error("terminal_uncertain", "lifecycle outcome is still uncertain"),
        Some("terminal_ok" | "terminal_error") => {}
        _ => return lookup_error("lifecycle_pending", "lifecycle outcome is still pending"),
    }
    match entry.get("response").and_then(Value::as_object) {
        Some(response) if response.get("ok").and_then(Value::as_bool).is_some() => response.clone(),
        _ => lookup_error("terminal_uncertain", "lifecycle outcome has no recorded response"),
    }
}

/// 입구: 정규화를 마친 입력으로 수명 주기 연산 하나를 처리한다.
pub(crate) async fn handle(broker: &Arc<Broker>, operation: &str, input: &Map<String, Value>, key: Option<&str>) -> Map<String, Value> {
    let broker2 = Arc::clone(broker);
    let (operation, input, key) = (operation.to_string(), input.clone(), key.map(str::to_string));
    match operation.as_str() {
        "session.lookup" => tokio::task::spawn_blocking(move || lookup(&broker2, &input, key.as_deref())).await.unwrap_or_else(|_| error_reply("unavailable", "lifecycle lookup was interrupted")),
        "broker.lookup_lifecycle" => {
            let requested_operation = input.get("operation").and_then(Value::as_str);
            let requested_fingerprint = input.get("fingerprint").and_then(Value::as_str);
            let (Some(op), Some(fp)) = (requested_operation, requested_fingerprint) else { return invalid("operation, idempotencyKey, and fingerprint are required") };
            let (op, fp) = (op.to_string(), fp.to_string());
            tokio::task::spawn_blocking(move || lookup_lifecycle(&broker2, &op, key.as_deref(), &fp)).await.unwrap_or_else(|_| error_reply("unavailable", "lifecycle lookup was interrupted"))
        }
        _ => mutate(broker, &operation, input, key.as_deref()).await,
    }
}

/// `session.lookup`: 공개 입력은 `session.create` 대상만 받는다(원본 `publicLifecycleLookupInput`).
fn lookup(broker: &Broker, input: &Map<String, Value>, key: Option<&str>) -> Map<String, Value> {
    if input.get("operation").and_then(Value::as_str) != Some("session.create") {
        return invalid("session.lookup only supports operation session.create");
    }
    let Some(target) = input.get("target").and_then(Value::as_object) else { return invalid("session.lookup target must be an object") };
    let mut normalized = target.clone();
    if let Err(reply) = crate::ops_list::normalize_input("session.create", target).map(|n| normalized = n) {
        return reply;
    }
    lookup_lifecycle(broker, "session.create", key, &fingerprint("session.create", &normalized))
}

/// 응답 하나를 원장에 적을 상태로 옮긴다(원본 `lifecycleResponseState`).
fn response_state(response: &Map<String, Value>) -> &'static str {
    if response.get("ok") == Some(&Value::Bool(true)) {
        "terminal_ok"
    } else if response.get("error").and_then(|e| e.get("code")).and_then(Value::as_str) == Some("terminal_uncertain") {
        "terminal_uncertain"
    } else {
        "terminal_error"
    }
}

/// 원본 `credentialFreeLifecycleResponse`: 토큰·주소·endpoint 객체를 원장에 남기지 않는다.
fn credential_free(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(credential_free).collect()),
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, nested) in map {
                if key == "__gjcBrokerCloseCapability" || key == "__gjcBrokerAbortCapability" || key == "__gjcBrokerReviseCapability" || key == "token" || key == "url" || (key == "endpoint" && nested.is_object()) {
                    continue;
                }
                out.insert(key.clone(), credential_free(nested));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// 원본 `#readLifecycleReplayEndpoint`.
fn replay_endpoint(broker: &Broker, id: &str) -> Result<Map<String, Value>, Map<String, Value>> {
    let list = broker.index_list_blocking(true).map_err(|_| error_reply("unavailable", "session index is unavailable"))?;
    let Some(record) = list.sessions.into_iter().find(|s| s.session_id == id) else { return Err(error_reply("resource_gone", "session endpoint record is gone")) };
    if record.terminal_uncertain {
        return Err(error_reply("terminal_uncertain", "Session ownership is uncertain and cannot be replayed safely"));
    }
    if record.ambiguous || record.terminal || !record.live {
        return Err(error_reply("resource_gone", "session endpoint record is gone"));
    }
    let Some(incarnation) = endpoint_incarnation(&record) else { return Err(error_reply("endpoint_stale", "session endpoint authority is incomplete")) };
    let reply = read_endpoint_blocking(broker, &record, &EndpointAuthority::default());
    if reply.get("ok") != Some(&Value::Bool(true)) {
        return Err(reply);
    }
    let Some(endpoint) = reply.get("result").filter(|v| v.is_object()).cloned() else { return Err(error_reply("endpoint_stale", "session endpoint is malformed")) };
    let mut out = Map::new();
    out.insert("endpoint".into(), endpoint);
    out.insert("endpointGeneration".into(), gjc_sdk_state::index::js_integer(record.endpoint_generation));
    out.insert("endpointIncarnation".into(), incarnation.into());
    out.insert("pid".into(), gjc_sdk_state::index::js_integer(record.pid));
    out.insert("endpointMtimeMs".into(), record.endpoint_mtime_ms.clone().unwrap_or(Value::Null));
    Ok(out)
}

/// 끝난 생성·이어받기·가르기 결과를 재생한다: 호스트가 아직 같은 endpoint 세대로 살아 있어야 한다.
fn replay_launch(broker: &Broker, replay: Map<String, Value>) -> Map<String, Value> {
    let Some(result) = replay.get("result").and_then(Value::as_object).filter(|_| replay.get("ok") == Some(&Value::Bool(true))) else { return replay };
    let Some(id) = result.get("sessionId").and_then(Value::as_str) else { return replay };
    let original = result.get("endpointIncarnation").and_then(Value::as_str).filter(|i| i.len() == 64 && i.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))).map(str::to_string);
    let Some(original) = original else { return error_reply("endpoint_stale", "lifecycle replay lacks original endpoint authority") };
    let refreshed = match replay_endpoint(broker, id) {
        Ok(r) => r,
        Err(reply) => return reply,
    };
    if refreshed.get("endpointIncarnation").and_then(Value::as_str) != Some(original.as_str()) {
        return error_reply("endpoint_stale", "lifecycle replay target was replaced");
    }
    let mut merged = result.clone();
    for key in ["endpointGeneration", "endpointIncarnation", "pid", "endpointMtimeMs", "endpoint"] {
        if let Some(value) = refreshed.get(key) {
            merged.insert(key.into(), value.clone());
        }
    }
    ok_reply(Value::Object(merged))
}

fn serialize_reply_value(response: &Map<String, Value>) -> Value {
    Value::Object(response.clone())
}

async fn mutate(broker: &Arc<Broker>, operation: &str, input: Map<String, Value>, key: Option<&str>) -> Map<String, Value> {
    let Some(key) = key.filter(|k| !k.is_empty()) else { return invalid("idempotencyKey is required for lifecycle operations") };
    if key.chars().count() > 256 || key.chars().any(|c| (c as u32) < 0x20 || c as u32 == 0x7f) {
        return invalid("idempotencyKey must be a bounded non-empty string");
    }
    let ledger = match broker.ledger() {
        Ok(l) => l,
        Err(e) => return error_reply("unavailable", &format!("lifecycle ledger is unavailable: {e}")),
    };
    let target = sha256_hex(&canonical_json(&lifecycle_target(operation, &input)));
    let identity = match lifecycle::derive_identity(&broker.settings.agent_dir, operation, key, (operation != "session.create").then_some(target.as_str())) {
        Ok(i) => i,
        Err(e) => return error_reply("unavailable", &format!("lifecycle identity is unavailable: {e}")),
    };
    let operation_key = format!("{operation}\0{key}");
    let fp = fingerprint(operation, &input);
    let hash = request_hash(operation, &input);
    let close_session_id = (operation == "session.close").then(|| input.get("sessionId").and_then(Value::as_str)).flatten().map(str::to_string);
    let metadata = Metadata {
        operation_key: Some(operation_key.clone()),
        fingerprint: Some(fp.clone()),
        intended_session_id: close_session_id.clone(),
        close_authority_bound: operation == "session.close" && input.get("endpointGeneration").is_some_and(Value::is_number) && input.get("endpointIncarnation").is_some_and(Value::is_string),
        spawn_anchor: false,
    };
    // 원본 `broker.ts` 5785-5822: 위치(cwd·sessionPath) 없이 sessionId만 준 `session.delete`는 원장에 적기 전에 가른다.
    // 같은 신원의 저장된 응답이 있으면 그대로, 색인에 있으면 `terminal_uncertain`, 색인에 없으면(닫힌 세션 포함) 지울 것이 없어 ok.
    if operation == "session.delete"
        && input.get("cwd").is_none()
        && input.get("sessionPath").is_none()
        && let Some(id) = input.get("sessionId").and_then(Value::as_str)
    {
        if let Some(entry) = ledger.get(&identity) {
            return entry.get("response").and_then(Value::as_object).cloned().unwrap_or_else(|| error_reply("terminal_uncertain", "Existing session.delete ledger evidence lacks replayable authority"));
        }
        let broker2 = Arc::clone(broker);
        let listed = tokio::task::spawn_blocking(move || broker2.index_list_blocking(true)).await;
        return match listed {
            Ok(Ok(list)) if list.sessions.iter().any(|s| s.session_id == id) => error_reply("terminal_uncertain", "Indexed session requires durable locator authority before deletion"),
            Ok(Ok(_)) => ok_reply(json!({"sessionId": id})),
            _ => error_reply("unavailable", "session index is unavailable"),
        };
    }
    // 같은 대상의 요청은 한 줄로 선다(원본 `#chains`).
    let gate = Arc::clone(broker.lifecycle.chains.lock().unwrap_or_else(|e| e.into_inner()).entry(target.clone()).or_default());
    let _turn = gate.lock().await;
    let broker2 = Arc::clone(broker);
    let (operation, ledger2) = (operation.to_string(), Arc::clone(&ledger));
    let result = tokio::task::spawn_blocking(move || run_locked(&broker2, &operation, &input, &identity, &hash, &fp, close_session_id.as_deref(), &metadata, &ledger2))
        .await
        .unwrap_or_else(|_| error_reply("terminal_uncertain", "lifecycle operation was interrupted"));
    let mut chains = broker.lifecycle.chains.lock().unwrap_or_else(|e| e.into_inner());
    if chains.get(&target).is_some_and(|g| Arc::strong_count(g) <= 2) {
        chains.remove(&target);
    }
    result
}

struct ExecOutcome {
    reply: Map<String, Value>,
    retryable_refusal: bool,
}

impl ExecOutcome {
    fn settled(reply: Map<String, Value>) -> Self {
        Self { reply, retryable_refusal: false }
    }

    fn retryable(reply: Map<String, Value>) -> Self {
        Self { reply, retryable_refusal: true }
    }
}

/// 줄에 선 뒤의 본체(원본 5868-5985). 블로킹.
#[allow(clippy::too_many_arguments)]
fn run_locked(
    broker: &Arc<Broker>,
    operation: &str,
    input: &Map<String, Value>,
    identity: &str,
    hash: &str,
    fp: &str,
    close_session_id: Option<&str>,
    metadata: &Metadata,
    ledger: &Ledger,
) -> Map<String, Value> {
    let begun = match ledger.begin_checked(identity, hash, metadata, |matching| {
        let same_close = close_session_id.is_some_and(|id| {
            matching.get("intendedSessionId").and_then(Value::as_str) == Some(id)
                || matching.get("resultSessionId").and_then(Value::as_str) == Some(id)
        });
        !same_close
            && (matching.get("fingerprint").and_then(Value::as_str) != Some(fp)
                || matching.get("requestHash").and_then(Value::as_str) != Some(hash))
    }) {
        Ok(b) => b,
        Err(e) => return error_reply("unavailable", &format!("lifecycle ledger could not record the request: {e}")),
    };
    match begun {
        Begin::Replay(entry) => {
            let replay = entry.get("response").and_then(Value::as_object).cloned().unwrap_or_else(|| error_reply("terminal_uncertain", "prior lifecycle operation outcome is uncertain"));
            if matches!(operation, "session.create" | "session.fork" | "session.resume") && entry.get("state").and_then(Value::as_str) != Some("terminal_error") {
                return replay_launch(broker, replay);
            }
            replay
        }
        Begin::IdempotencyConflict => error_reply("idempotency_conflict", "idempotency key was used with a different request"),
        Begin::TerminalUncertain(entry) => entry.get("response").and_then(Value::as_object).cloned().unwrap_or_else(|| error_reply("terminal_uncertain", "prior lifecycle operation outcome is uncertain")),
        Begin::InProgress(_) => error_reply("broker_restarting", "lifecycle operation is in progress"),
        Begin::New(_) => {
            let outcome = execute(broker, operation, input, identity, ledger);
            if outcome.retryable_refusal {
                let _ = ledger.retry_refusal(identity);
                return outcome.reply;
            }
            let response = outcome.reply;
            let stored = credential_free(&serialize_reply_value(&response));
            let state = response_state(&response);
            let mut fields = Entry::new();
            if state == "terminal_uncertain"
                && operation == "session.delete"
                && let Some(id) = input.get("sessionId").and_then(Value::as_str)
            {
                fields.insert("intendedSessionId".into(), json!(id));
            }
            if let Some(id) = response.get("result").and_then(|r| r.get("sessionId")).and_then(Value::as_str).filter(|_| response.get("ok") == Some(&Value::Bool(true))) {
                fields.insert("resultSessionId".into(), json!(id));
            }
            fields.insert("response".into(), stored.clone());
            fields.insert("responseDigest".into(), json!(sha256_hex(&canonical_json(&stored))));
            if let Err(e) = ledger.transition(identity, state, fields) {
                crate::log_warn(&format!("sdk broker: lifecycle terminal row could not be written: {e}"));
                return error_reply("terminal_uncertain", "Lifecycle terminal evidence could not be recorded; retained artifacts require reconciliation.");
            }
            match ledger.read_terminal(identity, hash) {
                ReadBack::Absent => {
                    crate::log_warn("sdk broker terminal persistence read-back was unavailable; preserving settled outcome");
                    response
                }
                ReadBack::Rejected(reason) => {
                    crate::log_warn(&format!("sdk broker terminal persistence verification found conflicting evidence: readBack:{reason}"));
                    uncertain_after_persist(identity, ledger)
                }
                ReadBack::Terminal(entry) => {
                    let persisted = entry.get("response").map(canonical_json);
                    if persisted.as_deref() == Some(canonical_json(&stored).as_str()) {
                        response
                    } else {
                        crate::log_warn("sdk broker terminal persistence verification found conflicting evidence: response");
                        uncertain_after_persist(identity, ledger)
                    }
                }
            }
        }
    }
}

fn uncertain_after_persist(identity: &str, ledger: &Ledger) -> Map<String, Value> {
    let uncertain = error_reply("terminal_uncertain", "Lifecycle terminal evidence could not be verified after persistence; retained artifacts require reconciliation.");
    let value = Value::Object(uncertain.clone());
    let mut fields = Entry::new();
    fields.insert("response".into(), value.clone());
    fields.insert("responseDigest".into(), json!(sha256_hex(&canonical_json(&value))));
    let _ = ledger.transition(identity, "terminal_uncertain", fields);
    uncertain
}

fn fail(code: &str, message: &str) -> Map<String, Value> {
    error_reply(code, message)
}

fn unavailable(what: &str) -> Map<String, Value> {
    fail("unavailable", &format!("{what} is not supported by this broker."))
}

/// 원본 `executeLifecycleResponse`의 연산 분배.
fn execute(broker: &Arc<Broker>, operation: &str, input: &Map<String, Value>, identity: &str, ledger: &Ledger) -> ExecOutcome {
    let requested_id = text(input.get("sessionId")).or_else(|| text(input.get("id")));
    if let Some(id) = requested_id
        && !is_canonical_session_id(id)
    {
        return ExecOutcome::settled(invalid("sessionId must be a canonical safe identifier."));
    }
    match operation {
        "session.create" | "session.fork" | "session.resume" => ExecOutcome::settled(launch(broker, operation, input, identity, ledger)),
        "session.close" => close(broker, input, identity, ledger),
        "session.delete" => delete(broker, input),
        "session.reconcile_uncertain" => ExecOutcome::settled(reconcile_uncertain(broker, input)),
        _ => ExecOutcome::settled(fail("unknown_operation", "unknown broker operation")),
    }
}

fn live_session_held_reply(holder: &gjc_sdk::client_controls::SessionHolder, message: &str) -> Map<String, Value> {
    let mut reply = Map::new();
    reply.insert("ok".into(), Value::Bool(false));
    reply.insert(
        "error".into(),
        json!({
            "code": "live_session",
            "message": message,
            "details": {"holder": holder.to_value()},
        }),
    );
    reply
}

// ---- 기록 파일 검증 ----

/// 관리형 세션 폴더의 기록 파일 하나(원본 `LogicalSessionCandidate`의 이 구현 몫).
struct Transcript {
    path: String,
    id: String,
    identity: Value,
}

fn transcript_identity(path: &Path) -> Option<Value> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let mtime_ns = meta.mtime() as i128 * 1_000_000_000 + i128::from(meta.mtime_nsec());
    let mut out = Map::new();
    out.insert("dev".into(), json!(meta.dev().to_string()));
    out.insert("ino".into(), json!(meta.ino().to_string()));
    out.insert("size".into(), json!(meta.len()));
    out.insert("mtimeMs".into(), json!(mtime_ns as f64 / 1_000_000.0));
    out.insert("mtimeNs".into(), json!(mtime_ns.to_string()));
    out.insert("sha256".into(), json!(crate::hex(&gjc_session::paths::sha256(&bytes))));
    Some(Value::Object(out))
}

/// 첫 줄(상한 1MiB)의 세션 머리글에서 세션 id를 읽는다.
fn transcript_session_id(path: &Path) -> Option<String> {
    use std::io::{BufRead, BufReader, Read};
    let mut line = String::new();
    BufReader::new(std::fs::File::open(path).ok()?.take(1 << 20)).read_line(&mut line).ok().filter(|n| *n > 0)?;
    let header: Value = serde_json::from_str(line.trim()).ok()?;
    (header.get("type").and_then(Value::as_str) == Some("session")).then(|| header.get("id").and_then(Value::as_str).map(str::to_string)).flatten()
}

pub(crate) fn session_paths(broker: &Broker) -> gjc_session::Paths {
    gjc_session::Paths::from_env().ok().filter(|p| p.agent_dir() == broker.settings.agent_dir.as_path()).unwrap_or_else(|| gjc_session::Paths::with_agent_dir(&broker.settings.agent_dir))
}

/// 원본 `validateSavedTranscript`: 요청한 작업 폴더의 관리형 세션 폴더 안에서, 경로와 세션 id가 정확히 하나만 맞는 기록 파일이어야 한다.
fn validate_saved_transcript(broker: &Broker, cwd: &str, supplied_path: Option<&str>, expected_id: Option<&str>, label: &str, expected_identity: Option<&Value>) -> Result<Transcript, Map<String, Value>> {
    let mismatch = || invalid(&format!("{label} saved session does not match the requested workspace and session id."));
    let dir = session_paths(broker).session_dir(Path::new(cwd));
    let canonical_path = supplied_path.map(js_resolve);
    let Ok(entries) = std::fs::read_dir(&dir) else { return Err(mismatch()) };
    let mut matches = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") || !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let Some(id) = transcript_session_id(&path) else { continue };
        let path_text = path.to_string_lossy().into_owned();
        if canonical_path.as_ref().is_none_or(|p| *p == path_text) && expected_id.is_none_or(|e| e == id) {
            matches.push((path_text, id, path));
        }
    }
    if matches.len() != 1 || !is_canonical_session_id(&matches[0].1) {
        return Err(mismatch());
    }
    let (path_text, id, path) = matches.remove(0);
    let Some(identity) = transcript_identity(&path) else { return Err(mismatch()) };
    if let Some(expected) = expected_identity {
        let same = ["dev", "ino", "size", "mtimeNs", "sha256"].iter().all(|k| expected.get(*k) == identity.get(*k));
        if !same {
            return Err(invalid(&format!("{label} saved session does not match the requested workspace, session id, and transcript identity.")));
        }
    }
    Ok(Transcript { path: path_text, id, identity })
}

// ---- 생성·이어받기·가르기 ----

fn launch(broker: &Arc<Broker>, operation: &str, input: &Map<String, Value>, identity: &str, ledger: &Ledger) -> Map<String, Value> {
    if input.contains_key("body") {
        return invalid("body is supported only by session.revise, not lifecycle history operations.");
    }
    let operation: &'static str = match operation {
        "session.create" => "session.create",
        "session.resume" => "session.resume",
        _ => "session.fork",
    };
    // 임시 세션 만들기는 호스트 설정부터 확인한다(원본 `executeLifecycleResponse` 6930-6933: 다른 검증보다 앞).
    if operation == "session.create"
        && input.get("ephemeral") == Some(&Value::Bool(true))
        && let Some(message) = lifecycle::ephemeral_refusal()
    {
        return fail("ephemeral_unsupported", message);
    }
    let Some(requested_cwd) = text(input.get("cwd")).or_else(|| text(input.get("path"))).map(js_resolve) else { return invalid("A target path is required.") };
    let default_root = Path::new(&requested_cwd).join(".gjc").join("state");
    if text(input.get("stateRoot")).is_some_and(|r| Path::new(&js_resolve(r)) != default_root) {
        return invalid("stateRoot must be the default .gjc/state for cwd.");
    }
    match std::fs::metadata(&requested_cwd) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return invalid("Lifecycle worktree must be a directory."),
        Err(_) => return invalid("Lifecycle worktree does not exist."),
    }
    if input.get("modelPreset").is_some_and(|v| !v.as_str().is_some_and(|s| !s.is_empty())) {
        return invalid("modelPreset must be a non-empty exact profile ID.");
    }
    // 원본 launchInput 6112-6116: 모양 검사 바로 뒤에 이름을 풀고(레거시 별칭 포함) 없으면 그 오류를 그대로 낸다.
    let model_preset = match text(input.get("modelPreset")) {
        Some(name) => match crate::validate_model_preset(&broker.settings.agent_dir, name) {
            Ok(resolved) => Some(resolved),
            Err(reply) => return reply,
        },
        None => None,
    };
    let model_id = input.get("modelId").and_then(Value::as_str).map(str::trim);
    if input.contains_key("modelId") && model_id.is_none_or(str::is_empty) {
        return invalid("modelId must be a non-empty explicit provider/model selector.");
    }
    // 임시 세션(원본 launchInput 6125-6133): 불리언이어야 하고 만들기에서만 되며, 내장 호스트만 임시 세션을 지원한다.
    if input.get("ephemeral").is_some_and(|v| !v.is_boolean()) {
        return invalid("ephemeral must be a boolean.");
    }
    let ephemeral = input.get("ephemeral") == Some(&Value::Bool(true));
    if ephemeral && operation != "session.create" {
        return invalid("ephemeral sessions can only be created, not forked or resumed.");
    }
    // 워크트리 대상(원본 `lifecycleWorktreeTarget`): `target.worktree`가 `worktree`보다 앞선다. 모양이 틀리면 invalid_input,
    // 맞더라도 워크트리 준비(`planLaunchWorktree`)는 이식하지 않았으므로 미지원으로 거절한다.
    let worktree = input.get("target").and_then(Value::as_object).and_then(|t| t.get("worktree")).or_else(|| input.get("worktree"));
    if let Some(worktree) = worktree {
        let valid = worktree.as_object().is_some_and(|w| w.get("enabled") == Some(&Value::Bool(true)) && w.get("name").is_none_or(|n| n.as_str().is_some_and(|n| !n.is_empty())));
        if !valid {
            return invalid("Lifecycle worktree target is invalid.");
        }
        return unavailable("worktree");
    }
    for field in ["mcpServers", "env", "unsetEnv"] {
        if input.contains_key(field) {
            return unavailable(field);
        }
    }
    // 대기 준비는 만들기에서만 되는 명시 의도다(원본 6173-6181). 정확히 두 값만 받는다.
    let mut readiness_deferred = false;
    if let Some(readiness) = input.get("readiness") {
        if !matches!(readiness.as_str(), Some("immediate" | "deferred")) {
            return invalid("readiness must be either immediate or deferred.");
        }
        readiness_deferred = readiness.as_str() == Some("deferred");
        if readiness_deferred && operation != "session.create" {
            return invalid("readiness deferred is only supported for session.create.");
        }
    }
    // 조정자 상관·서명 대상(원본 6183-6213). 상태 폴더·서명 키·검증자 id는 짝으로 와야 한다.
    let coordinator_state_dir = text(input.get("coordinatorStateDir"));
    let coordinator_session_id = text(input.get("coordinatorSessionId"));
    let coordinator_session_branch = text(input.get("coordinatorSessionBranch"));
    let signing_key = input.get("coordinatorSidecarSigningKey").and_then(Value::as_str);
    let key_id = input.get("coordinatorSidecarKeyId").and_then(Value::as_str);
    let target_valid = (coordinator_state_dir.is_none() && signing_key.is_none() && key_id.is_none())
        || (coordinator_state_dir.is_some_and(|d| d.encode_utf16().count() <= 4096) && signing_key.is_some_and(|k| !k.is_empty()) && key_id.is_some_and(|k| k.len() == 64 && k.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))));
    if (input.contains_key("coordinatorStateDir") && coordinator_state_dir.is_none()) || (input.contains_key("coordinatorSidecarSigningKey") && signing_key.is_none_or(str::is_empty)) || !target_valid {
        return invalid("Coordinator state directory, signing key, and verifier id must be supplied together as a valid target.");
    }
    let timeout = match input.get("readinessTimeoutMs") {
        None => lifecycle::DEFAULT_READINESS_TIMEOUT_MS,
        Some(v) => match v.as_i64().or_else(|| v.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64)).filter(|t| lifecycle::is_valid_readiness_timeout(*t)) {
            Some(t) => t,
            None => return invalid(&format!("readinessTimeoutMs must be an integer between {} and {}.", lifecycle::MIN_READINESS_TIMEOUT_MS, lifecycle::MAX_READINESS_TIMEOUT_MS)),
        },
    };
    let requested = text(input.get("sessionId")).or_else(|| text(input.get("id")));
    if text(input.get("sourceSessionId")).or_else(|| text(input.get("sourceId"))).is_some_and(|s| !is_canonical_session_id(s)) {
        return invalid("sourceSessionId must be a canonical safe identifier.");
    }
    let mut launch = Launch {
        operation,
        id: String::new(),
        cwd: PathBuf::from(&requested_cwd),
        root: default_root,
        session_path: None,
        session_identity: None,
        source_session_path: None,
        source_session_id: None,
        source_entry_id: None,
        source_session_identity: None,
        model_id: model_id.map(str::to_string),
        model_preset,
        ephemeral,
        readiness_deferred,
        coordinator_state_dir: coordinator_state_dir.map(str::to_string),
        coordinator_session_id: coordinator_session_id.map(str::to_string),
        coordinator_session_branch: coordinator_session_branch.map(str::to_string),
        coordinator_signing_key: signing_key.filter(|k| !k.is_empty()).map(str::to_string),
        coordinator_key_id: key_id.map(str::to_string),
        deadlines: lifecycle::derive_deadlines(0, timeout).unwrap_or_else(|| unreachable!("timeout validated")),
    };
    // 생성·가르기는 새 세션 id를 만든다. 이어받기는 요청한 id를 쓴다.
    if let Err(reply) = broker.index_list_blocking(true).map_err(|_| error_reply("unavailable", "session index is unavailable")) {
        return reply;
    }
    match operation {
        "session.create" => launch.id = uuid_v4(),
        "session.resume" => {
            let Some(id) = requested else { return invalid("sessionId is required to resume a saved session.") };
            let Some(path) = text(input.get("sessionPath")) else { return invalid("sessionPath is required to resume a saved session.") };
            let list = match broker.index_list_blocking(true) {
                Ok(l) => l,
                Err(_) => return error_reply("unavailable", "session index is unavailable"),
            };
            let candidates: Vec<&IndexedSession> = list.sessions.iter().filter(|s| s.session_id == id).collect();
            if candidates.iter().any(|s| s.ephemeral) {
                return fail("ephemeral_unsupported", "Temporary sessions cannot be resumed.");
            }
            if candidates.iter().any(|s| s.ambiguous) || candidates.iter().filter(|s| s.live).count() > 1 {
                return fail("endpoint_stale", "Session authority is ambiguous and cannot be resumed safely.");
            }
            let is_handover_fence = |row: &IndexedSession| {
                gjc_session::ownership::live_session_ownership_mode() == gjc_session::ownership::SessionOwnershipMode::Enforce
                    && row.endpoint_generation == 0.0
                    && row.pid as u32 != std::process::id()
            };
            if let Some(live) = candidates.iter().find(|s| s.live && !is_handover_fence(s)) {
                return resume_live(broker, input, id, path, &requested_cwd, live);
            }
            let saved = match validate_saved_transcript(broker, &requested_cwd, Some(path), Some(id), "Saved", input.get("sessionIdentity")) {
                Ok(t) => t,
                Err(reply) => return reply,
            };
            // 단일 소유자 점유·인계 울타리 대기(single-owner H3 / L1, 5ab2506f03):
            // 다른 프로세스가 세션을 점유 중이거나 세대-0 인계 울타리를 세운 상태면 중복 호스트를 띄우지 않고
            // 짧은 유예 동안 점유자의 실제 endpoint(세대 > 0) 등록 또는 해제를 기다린다.
            let wait_deadline = Instant::now() + Duration::from_millis(RESUME_HELD_WAIT_MS);
            loop {
                let probe_res = broker.settings.ownership_probe.probe_session_owner(Path::new(&saved.path));
                let fresh_list = broker.index_list_blocking(true).ok();
                if let Some(list) = fresh_list.as_ref()
                    && let Some(live) = list.sessions.iter().find(|s| s.session_id == id && s.live && !s.ambiguous && !is_handover_fence(s))
                {
                    return resume_live(broker, input, id, path, &requested_cwd, live);
                }
                let fence_active = fresh_list
                    .as_ref()
                    .and_then(|list| list.sessions.iter().find(|s| s.session_id == id && s.live && is_handover_fence(s)))
                    .map(|row| gjc_sdk::client_controls::SessionHolder { surface: "tui".into(), pid: row.pid as u32 });
                match (probe_res, fence_active) {
                    (OwnerProbeResult::Free, None) => break,
                    (OwnerProbeResult::Uncertain(msg), _) => return fail("unavailable", &msg),
                    (OwnerProbeResult::Held(holder), _) | (OwnerProbeResult::Free, Some(holder)) => {
                        if Instant::now() >= wait_deadline {
                            return live_session_held_reply(
                                &holder,
                                &format!("Session {id} is currently held by {} (pid {}).", holder.surface, holder.pid),
                            );
                        }
                        std::thread::sleep(Duration::from_millis(RESUME_HELD_POLL_MS));
                    }
                }
            }
            launch.id = saved.id;
            launch.session_path = Some(saved.path);
            launch.session_identity = Some(saved.identity);
        }
        _ => {
            let source_id = text(input.get("sourceSessionId")).or_else(|| text(input.get("sourceId")));
            let source_path = text(input.get("sourceSessionPath")).or_else(|| text(input.get("sourcePath"))).or_else(|| text(input.get("sessionPath")));
            if source_id.is_none() && source_path.is_none() {
                return invalid("sourceSessionId or sourceSessionPath is required to fork a session.");
            }
            let source_entry_id = match input.get("sourceEntryId") {
                None | Some(Value::Null) => None,
                Some(v) => match gjc_sdk::revision::valid_revision_entry_id(v) {
                    Some(entry_id) => Some(entry_id.to_string()),
                    None => return invalid("sourceEntryId must be a valid entry ID or null."),
                },
            };
            let source = match validate_saved_transcript(broker, &requested_cwd, source_path, source_id, "Source", input.get("sourceSessionIdentity")) {
                Ok(t) => t,
                Err(reply) => return reply,
            };
            launch.id = uuid_v4();
            launch.source_session_id = Some(source.id);
            launch.source_session_path = Some(source.path);
            launch.source_entry_id = source_entry_id;
            launch.source_session_identity = Some(source.identity);
        }
    }
    // 마감은 요청을 받은 시각에서 세운다(원본 `deriveLifecycleDeadlines(admittedAt, …)`).
    let now = i64::try_from(crate::now_ms()).unwrap_or(i64::MAX);
    launch.deadlines = lifecycle::derive_deadlines(now, timeout).unwrap_or_else(|| unreachable!("timeout validated"));
    match lifecycle::start_host(broker, &launch, ledger, identity) {
        Ok(result) => ok_reply(result),
        Err(reply) => reply,
    }
}

/// 이미 살아 있는 세션을 이어받으려는 요청(원본 6955-7005): 범위가 맞으면 새로 띄우지 않고 그 endpoint를 돌려준다.
fn resume_live(broker: &Broker, input: &Map<String, Value>, id: &str, path: &str, cwd: &str, live: &IndexedSession) -> Map<String, Value> {
    let locator_cwd = live.locator.get("cwd").and_then(Value::as_str).map(js_resolve);
    let locator_root = live.locator.get("stateRoot").and_then(Value::as_str).map(js_resolve);
    let root = Path::new(cwd).join(".gjc").join("state").to_string_lossy().into_owned();
    if locator_cwd.as_deref() != Some(cwd) || locator_root.as_deref() != Some(root.as_str()) {
        return fail("endpoint_stale", "Live session does not match the requested resume scope.");
    }
    let saved = match validate_saved_transcript(broker, cwd, Some(path), Some(id), "Saved", input.get("sessionIdentity")) {
        Ok(t) => t,
        Err(reply) => return reply,
    };
    let _ = saved;
    let Some(incarnation) = endpoint_incarnation(live) else { return fail("live_session", "Session is already live but its endpoint incarnation is unavailable.") };
    let reply = read_endpoint_blocking(broker, live, &EndpointAuthority { generation: Some(live.endpoint_generation as u64), incarnation: Some(incarnation.clone()) });
    if reply.get("ok") != Some(&Value::Bool(true)) {
        return fail("live_session", "Session is already live but its incarnation-bound endpoint is unavailable.");
    }
    let Some(mtime) = live.endpoint_mtime_ms.clone() else { return fail("endpoint_stale", "Live session endpoint authority is incomplete.") };
    let mut result = Map::new();
    result.insert("sessionId".into(), json!(id));
    result.insert("cwd".into(), json!(cwd));
    result.insert("endpointGeneration".into(), gjc_sdk_state::index::js_integer(live.endpoint_generation));
    result.insert("endpointIncarnation".into(), json!(incarnation));
    result.insert("pid".into(), gjc_sdk_state::index::js_integer(live.pid));
    result.insert("endpointMtimeMs".into(), mtime);
    result.insert("endpoint".into(), reply.get("result").cloned().unwrap_or(Value::Null));
    result.insert("reused".into(), json!(true));
    ok_reply(Value::Object(result))
}

/// 새 세션 id: UUID v4 모양(원본 `randomUUID()`). 호스트가 환경 변수 `GJC_SESSION_ID`로 받는다.
pub(crate) fn uuid_v4() -> String {
    let hex = crate::rand_hex(16);
    let mut bytes: Vec<u8> = hex.into_bytes();
    bytes[12] = b'4';
    bytes[16] = b"89ab"[usize::from(bytes[16] % 4)];
    let s = String::from_utf8(bytes).unwrap_or_default();
    format!("{}-{}-{}-{}-{}", &s[0..8], &s[8..12], &s[12..16], &s[16..20], &s[20..32])
}

// ---- 닫기·삭제·조정 ----

fn close(broker: &Arc<Broker>, input: &Map<String, Value>, identity: &str, ledger: &Ledger) -> ExecOutcome {
    let Some(id) = text(input.get("sessionId")).or_else(|| text(input.get("id"))) else {
        return ExecOutcome::settled(invalid("sessionId is required."));
    };
    let if_idle = match input.get("ifIdle") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return ExecOutcome::settled(invalid("ifIdle must be a boolean.")),
    };
    let force_retire = input.get("forceRetireStale") == Some(&Value::Bool(true));
    let force_worktree = input.get("forceReleaseStaleWorktree") == Some(&Value::Bool(true));
    if if_idle && (force_retire || force_worktree) {
        return ExecOutcome::settled(invalid("ifIdle cannot be combined with forceRetireStale or forceReleaseStaleWorktree."));
    }
    if force_retire {
        return ExecOutcome::settled(unavailable("forceRetireStale"));
    }
    let authority = match expected_authority(input) {
        Ok(a) => a,
        Err(reply) => return ExecOutcome::settled(reply),
    };
    let mut fields = Entry::new();
    fields.insert("intendedSessionId".into(), json!(id));
    fields.insert("effectMarker".into(), json!(format!("close-{}", crate::rand_hex(8))));
    // 닫기는 효과가 시작됐다고 적은 뒤에만 신호를 보낸다.
    if let Err(e) = ledger.transition(identity, "effect_started", fields) {
        return ExecOutcome::settled(error_reply("terminal_uncertain", &format!("lifecycle ledger could not record effect_started: {e}")));
    }
    let result = lifecycle::close_session(broker, id, &authority, if_idle);
    if result.retryable {
        return ExecOutcome::retryable(result.reply);
    }
    if if_idle
        && result.reply.get("ok") == Some(&Value::Bool(true))
        && let Some(exited) = result.idle_host_exited.as_ref()
        && let Some(spawn_reply) = crate::ops_spawn::maybe_close_child(broker, input, Some(exited))
        && spawn_reply.get("ok") != Some(&Value::Bool(true))
    {
        return ExecOutcome::settled(spawn_reply);
    }
    ExecOutcome::settled(result.reply)
}

/// POSIX 스크럽 `.removing` 네임스페이스 정리(#7750): 산출물 폴더를 먼저 `.removing-<uuid>-<stem>`으로
/// 원자적 이름 변경한 뒤 제거하고, 같은 stem의 이전 `.removing-*` 잔해도 함께 정리한다.
fn remove_artifacts_scrubbed(artifacts: &Path) -> Result<(), String> {
    let Some(parent) = artifacts.parent() else { return Ok(()) };
    let Some(stem) = artifacts.file_name().and_then(|n| n.to_str()) else { return Ok(()) };
    if let Ok(meta) = std::fs::symlink_metadata(artifacts) {
        if !meta.is_dir() {
            return Err("Artifact cleanup target is not an exact directory.".into());
        }
        let scrubbed = parent.join(format!(".removing-{}-{stem}", uuid_v4()));
        std::fs::rename(artifacts, &scrubbed)
            .map_err(|e| format!("Session artifacts could not be moved to .removing namespace: {}.", e.kind()))?;
        std::fs::remove_dir_all(&scrubbed)
            .map_err(|e| format!("Session artifacts could not be removed: {}. Cleanup receipts are not retained by this broker.", e.kind()))?;
    }
    // 이전 중단에서 남은 같은 stem의 `.removing-*` 잔해도 마저 치운다.
    let suffix = format!("-{stem}");
    if let Ok(entries) = std::fs::read_dir(parent) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with(".removing-") && name.ends_with(&suffix) {
                let path = entry.path();
                if path.is_dir() {
                    let _ = std::fs::remove_dir_all(&path);
                } else {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }
    Ok(())
}

/// `session.delete`(원본 7870-8830의 정상 경로 + 단일 소유자 점유 거절 + #7750 `.removing` 정리):
/// 살아 있지 않은 세션의 기록 파일과 산출물 폴더를 지운다.
fn delete(broker: &Arc<Broker>, input: &Map<String, Value>) -> ExecOutcome {
    let Some(id) = text(input.get("sessionId")).or_else(|| text(input.get("id"))) else {
        return ExecOutcome::settled(invalid("sessionId is required."));
    };
    let list = match broker.index_list_blocking(true) {
        Ok(l) => l,
        Err(_) => return ExecOutcome::retryable(error_reply("unavailable", "session index is unavailable")),
    };
    let record = list.sessions.iter().find(|s| s.session_id == id);
    if let Some(record) = record {
        if record.terminal_uncertain {
            return ExecOutcome::settled(fail("terminal_uncertain", "Session ownership is uncertain and cannot be deleted safely."));
        }
        if record.ambiguous || record.terminal {
            return ExecOutcome::settled(fail("endpoint_stale", "Session authority is ambiguous and cannot be deleted safely."));
        }
        if record.live {
            return ExecOutcome::retryable(fail("live_session", "Refusing to delete a live session; close it first."));
        }
    }
    let (Some(path), Some(cwd)) = (text(input.get("sessionPath")), text(input.get("cwd"))) else {
        return ExecOutcome::settled(invalid("session.delete requires sessionPath and its configured cwd."));
    };
    let root = Path::new(cwd).join(".gjc").join("state");
    if text(input.get("stateRoot")).is_some_and(|r| Path::new(r) != root) {
        return ExecOutcome::settled(invalid("stateRoot must be the default .gjc/state for cwd."));
    }
    if let Some(record) = record
        && (record.locator.get("cwd").and_then(Value::as_str).map(canonical_existing).as_deref() != Some(canonical_existing(cwd).as_str())
            || record.locator.get("stateRoot").and_then(Value::as_str).map(canonical_existing).as_deref() != Some(canonical_existing(&root.to_string_lossy()).as_str()))
    {
        return ExecOutcome::settled(invalid("session.delete locator does not match the indexed session."));
    }
    let transcript = match validate_saved_transcript(broker, &canonical_existing(cwd), Some(path), Some(id), "Saved", None) {
        Ok(t) => t,
        Err(reply) => return ExecOutcome::settled(reply),
    };
    // 단일 소유자 점유 확인: 파일 삭제 전 외부 점유가 있으면 키를 소진하지 않고 재시도 가능하게 거절한다.
    match broker.settings.ownership_probe.probe_session_owner(Path::new(&transcript.path)) {
        OwnerProbeResult::Free => {}
        OwnerProbeResult::Held(holder) => {
            return ExecOutcome::retryable(live_session_held_reply(
                &holder,
                &format!("Refusing to delete session {id} held by {} (pid {}); close it first.", holder.surface, holder.pid),
            ));
        }
        OwnerProbeResult::Uncertain(msg) => {
            return ExecOutcome::retryable(fail("unavailable", &msg));
        }
    }
    let artifacts = transcript.path.strip_suffix(".jsonl").map(PathBuf::from);
    if let Some(artifacts) = &artifacts
        && let Err(msg) = remove_artifacts_scrubbed(artifacts)
    {
        return ExecOutcome::settled(fail("terminal_uncertain", &msg));
    }
    if let Err(e) = std::fs::remove_file(&transcript.path) {
        return ExecOutcome::settled(fail("terminal_uncertain", &format!("Session transcript could not be removed: {}. Cleanup receipts are not retained by this broker.", e.kind())));
    }
    ExecOutcome::settled(ok_reply(json!({"sessionId": id})))
}

/// `session.reconcile_uncertain`(원본 3755-3800의 증명 앞 단계). 이 구현은 은퇴 증명이 필요한 `terminal_uncertain` 생성 행을 쓴 적이 없다.
fn reconcile_uncertain(broker: &Arc<Broker>, input: &Map<String, Value>) -> Map<String, Value> {
    let Some(id) = text(input.get("sessionId")).or_else(|| text(input.get("id"))) else { return invalid("sessionId is required.") };
    let list = match broker.index_list_blocking(true) {
        Ok(l) => l,
        Err(_) => return error_reply("unavailable", "session index is unavailable"),
    };
    let Some(record) = list.sessions.iter().find(|s| s.session_id == id) else { return fail("not_found", "session is not indexed") };
    if record.ambiguous || record.terminal {
        return fail("endpoint_stale", "Session authority is ambiguous and cannot be retired safely.");
    }
    if !record.terminal_uncertain {
        return invalid("session.reconcile_uncertain only accepts terminalUncertain create rows.");
    }
    if text(input.get("remoteCreateKey")).is_none() {
        return invalid("remoteCreateKey must be a bounded non-empty string.");
    }
    fail("not_found", "No complete terminal_uncertain create identity matches this session.")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn 경로_정리는_node_path_resolve와_같다() {
        assert_eq!(js_resolve("/a/b/../c//d/."), "/a/c/d", "..와 중복 구분자를 정리해야 합니다");
        assert_eq!(js_resolve("/"), "/", "루트는 그대로여야 합니다");
    }

    #[test]
    fn 수명_주기_입력은_cwd_별칭을_하나로_모은다() {
        let input = obj(json!({"path": "/w/x/../y", "target": {"path": "/w/y", "kind": "k"}}));
        let mut normalized = input.clone();
        normalize_lifecycle("session.create", &input, &mut normalized).unwrap();
        assert_eq!(normalized.get("cwd"), Some(&json!("/w/y")), "별칭이 하나의 cwd가 되어야 합니다");
        assert_eq!(normalized.get("stateRoot"), Some(&json!("/w/y/.gjc/state")), "기본 stateRoot가 붙어야 합니다");
        assert!(!normalized.contains_key("path"), "별칭 path는 지워져야 합니다");
        assert_eq!(normalized.get("target"), Some(&json!({"kind": "k"})), "target에는 path·stateRoot가 남지 않아야 합니다");
        let conflict = obj(json!({"cwd": "/a", "path": "/b"}));
        let err = normalize_lifecycle("session.create", &conflict, &mut conflict.clone()).unwrap_err();
        assert_eq!(err["error"]["message"], json!("cwd aliases conflict"), "별칭이 다르면 거절해야 합니다");
        let bad_root = obj(json!({"cwd": "/a", "stateRoot": "/z"}));
        let err = normalize_lifecycle("session.create", &bad_root, &mut bad_root.clone()).unwrap_err();
        assert_eq!(err["error"]["message"], json!("stateRoot must be the default .gjc/state for cwd."), "기본이 아닌 stateRoot는 거절해야 합니다");
    }

    #[test]
    fn 대상_값은_연산별로_원본_모양이다() {
        let create = obj(json!({"cwd": "/w", "stateRoot": "/w/.gjc/state"}));
        assert_eq!(canonical_json(&lifecycle_target("session.create", &create)), r#"{"root":"/w/.gjc/state"}"#, "생성 대상은 root 하나여야 합니다");
        let resume = obj(json!({"sessionId": "s1", "cwd": "/w"}));
        assert_eq!(canonical_json(&lifecycle_target("session.resume", &resume)), r#"{"sessionId":"s1"}"#, "이어받기 대상은 세션 id여야 합니다");
        let close = obj(json!({"sessionId": "s1", "endpointGeneration": 3, "endpointIncarnation": "a".repeat(64)}));
        assert!(canonical_json(&lifecycle_target("session.close", &close)).contains("endpointGeneration"), "닫기 권한이 완전하면 대상에 묶여야 합니다");
    }

    #[test]
    fn 자격_증명은_원장_응답에_남지_않는다() {
        let response = json!({"ok": true, "result": {"sessionId": "s", "endpoint": {"url": "ws://x", "token": "t"}, "pid": 3}});
        assert_eq!(credential_free(&response), json!({"ok": true, "result": {"sessionId": "s", "pid": 3}}), "endpoint 객체는 지워져야 합니다");
    }

    #[test]
    fn 새_세션_id는_정규_식별자다() {
        let id = uuid_v4();
        assert!(is_canonical_session_id(&id) && id.len() == 36, "UUID 모양이어야 합니다: {id}");
    }

    #[test]
    fn fork_target_includes_source_entry_id_and_scrubbed_artifact_cleanup_removes_stale() {
        let fork = obj(json!({"cwd": "/w", "stateRoot": "/w/.gjc/state", "sourceSessionId": "s1", "sourceEntryId": "entry-9"}));
        let target_json = canonical_json(&lifecycle_target("session.fork", &fork));
        assert!(target_json.contains("\"sourceEntryId\":\"entry-9\""));

        let dir = tempfile::tempdir().unwrap();
        let artifacts = dir.path().join("sess-1");
        std::fs::create_dir_all(artifacts.join("nested")).unwrap();
        std::fs::write(artifacts.join("nested/a.txt"), b"hi").unwrap();
        let stale = dir.path().join(".removing-old-sess-1");
        std::fs::create_dir_all(&stale).unwrap();
        remove_artifacts_scrubbed(&artifacts).unwrap();
        assert!(!artifacts.exists());
        assert!(!stale.exists());
    }
}

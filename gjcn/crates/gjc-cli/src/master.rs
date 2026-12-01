//! 마스터 모드(`--master [--scope repo|pwd|global]`). 원본 `master-mode/context.ts`·`first-request.ts`·`snapshot.ts`를 옮겼다.
//!
//! 문맥은 시작 때 한 번 만든다: 범위·소유 세션 id·증명 에폭·권한은 프로세스에 묶이고 직렬화되지 않는다. 색인의 `masterRole`
//! 증명(`host_index.rs`)과 호스트의 `master_capability_verify`(원본 `verifyMasterCapabilityFrame`, `host.rs`)가 이 값들을 쓴다.
//! 첫 프로바이더 요청 직전에는 범위로 묶인 피어 스냅숏을 한 번 넣는다(브로커 `session.list`만 읽고 endpoint는 찌르지 않는다).

use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Map, Value, json};

/// 원본 `MASTER_PEER_SNAPSHOT_CUSTOM_TYPE`.
pub(crate) const PEER_SNAPSHOT_TYPE: &str = "master-peer-snapshot";
/// 원본 `prompts/system/master-mode.md`(trim해서 systemPrompt에 덧붙인다).
pub(crate) const PROMPT: &str = include_str!("../prompts/master-mode.md");

/// 원본 `MASTER_PEER_SNAPSHOT_MAX_ROWS`·`MASTER_PEER_SNAPSHOT_MAX_BYTES`.
const MAX_ROWS: usize = 256;
const MAX_BYTES: usize = 64 * 1024;
/// 스냅숏의 브로커 조회는 실행 시작을 붙잡지 않을 만큼만 기다린다(원본은 명시 시간 제한이 없어 클라이언트 기본값을 쓴다).
const LIST_TIMEOUT: Duration = Duration::from_secs(20);

/// 원본 `randomBytes(32).toString("base64url")`(`newMasterAttestationEpoch`·`createMasterModeContext`의 capability).
fn random_secret() -> String {
    use base64::Engine;
    let mut bytes = [0u8; 32];
    for chunk in bytes.chunks_mut(16) {
        chunk.copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// 원본 `MasterModeContext`. 권한 값은 `capability()`로만 꺼낸다.
pub(crate) struct Master {
    pub scope: String,
    pub owner_session_id: String,
    pub attestation_epoch: String,
    capability: String,
    /// 이 프로세스가 소유 세션에 마지막으로 등록한 endpoint 세대(원본 `OwnerEndpointGenerationTracker`).
    owner_generation: Mutex<Option<u64>>,
}

impl Master {
    /// 원본 `createMasterModeContext(scope, ownerSessionId, attestationEpoch)`.
    pub(crate) fn new(scope: &str, owner_session_id: &str) -> Master {
        Master {
            scope: scope.to_string(),
            owner_session_id: owner_session_id.to_string(),
            attestation_epoch: random_secret(),
            capability: random_secret(),
            owner_generation: Mutex::new(None),
        }
    }

    pub(crate) fn capability(&self) -> &str {
        &self.capability
    }

    /// 원본 `masterDirectAttestation`: incarnation을 알 수 없으면 증명이 없다(권한·세대·incarnation 셋이 필요).
    pub(crate) fn direct_attestation(&self, pid: u32, incarnation: Option<&str>) -> Option<Value> {
        let incarnation = incarnation?;
        Some(json!({
            "version": 2,
            "ownerSessionId": self.owner_session_id,
            "launchPid": pid,
            "launchProcessIncarnation": incarnation,
            "role": "master",
            "attestationEpoch": self.attestation_epoch,
        }))
    }

    /// 원본 `OwnerEndpointGenerationTracker.record`: 소유 세션의 등록만 세다.
    pub(crate) fn record_registration(&self, session_id: &str, endpoint_generation: f64) {
        if session_id == self.owner_session_id {
            *self.owner_generation.lock().unwrap_or_else(|p| p.into_inner()) = Some(endpoint_generation as u64);
        }
    }

    /// 원본 `OwnerEndpointGenerationTracker.get`(시작 세대는 수명 주기 전용이라 없다).
    pub(crate) fn owner_endpoint_generation(&self) -> Option<u64> {
        *self.owner_generation.lock().unwrap_or_else(|p| p.into_inner())
    }
}

// ─────────────── 범위 해석(원본 `resolveScopeRequest`) ───────────────

/// 범위 요청을 만든다(원본 `ScopeRequestV1`). 앵커의 worktreeRoot는 해석기가 다시 계산하므로 여기서 넣는다.
fn scope_request(requested: &str, cwd: &Path) -> Value {
    let cwd = gjc_broker::git::canonical_session_cwd(cwd);
    let worktree = gjc_broker::git::session_worktree_root(&cwd);
    json!({
        "version": 1,
        "requested": requested,
        "requestAnchor": {
            "cwd": cwd.to_string_lossy(),
            "worktreeRoot": worktree.map(|w| w.to_string_lossy().into_owned()),
        },
    })
}

/// 원본 `resolveScopeRequest`: `ScopeRequestV1`을 지역에서 해석한 `ResolvedScopeV1`.
fn resolve_scope(request: &Value) -> Result<Value, String> {
    let anchor = &request["requestAnchor"];
    let cwd = gjc_broker::git::canonical_session_cwd(Path::new(anchor["cwd"].as_str().unwrap_or_default()));
    let worktree_root = gjc_broker::git::session_worktree_root(&cwd);
    let supplied = match anchor.get("worktreeRoot") {
        Some(Value::String(s)) => Some(gjc_broker::git::canonical_session_cwd(Path::new(s))),
        _ => None,
    };
    if supplied != worktree_root {
        return Err("scope request anchor does not match its canonical worktree identity".into());
    }
    let cwd = cwd.to_string_lossy().into_owned();
    let worktree = worktree_root.map(|w| w.to_string_lossy().into_owned());
    let anchor = json!({"cwd": cwd, "worktreeRoot": worktree});
    let requested = request["requested"].as_str().unwrap_or("repo");
    let (resolved, resolution) = match requested {
        "global" => (json!({"kind": "global", "visibility": "current-broker"}), "resolved"),
        "pwd" => (json!({"kind": "pwd", "cwd": cwd}), "resolved"),
        _ => match &worktree {
            Some(root) => (json!({"kind": "repo", "worktreeRoot": root}), "resolved"),
            None => (Value::Null, "not-in-git-worktree"),
        },
    };
    Ok(json!({"version": 1, "requested": requested, "requestAnchor": anchor, "resolved": resolved, "resolution": resolution}))
}

// ─────────────── 행 투영(원본 `sessionOwnershipV1`·`searchRowV1`) ───────────────

/// 원본 `scopedSearchRows`의 한 행(`searchRowV1`): 브로커 세션 행을 자격 증명 없는 SdkSearchRowV1로 옮긴다.
/// 로케이터 칸이 깨졌으면 `Err`(원본은 그때 전체 행 목록을 버린다).
fn search_row(session: &Value) -> Result<Value, ()> {
    let locator = session.get("locator").and_then(Value::as_object).ok_or(())?;
    let cwd = locator.get("cwd").and_then(Value::as_str).ok_or(())?;
    let state_root = locator.get("stateRoot").and_then(Value::as_str).ok_or(())?;
    let worktree_root = match locator.get("worktreeRoot") {
        Some(Value::Null) | None => Value::Null,
        Some(Value::String(s)) => json!(s),
        _ => return Err(()),
    };
    let mut row = Map::new();
    row.insert("id".into(), json!(session.get("sessionId").and_then(Value::as_str).unwrap_or_default()));
    row.insert("locator".into(), json!({"cwd": cwd, "worktreeRoot": worktree_root, "stateRoot": state_root}));
    row.insert("live".into(), json!(session.get("live") == Some(&Value::Bool(true))));
    if let Some(g) = session.get("endpointGeneration") {
        row.insert("endpointGeneration".into(), g.clone());
    }
    // 원본 `sessionOwnershipV1`: 마스터 역할과 오직 `masterSessionId`만 가진 `spawnedBy`.
    if session.pointer("/masterRole/role").and_then(Value::as_str) == Some("master") {
        row.insert("role".into(), json!("master"));
    }
    if let Some(spawned) = session.get("spawnedBy").and_then(Value::as_object)
        && spawned.len() == 1
        && let Some(owner) = spawned.get("masterSessionId").and_then(Value::as_str).filter(|s| !s.is_empty())
    {
        row.insert("spawnedBy".into(), json!({"masterSessionId": owner}));
    }
    Ok(Value::Object(row))
}

/// 원본 `withSpawnOwnerSelf`: 행의 spawn 소유자가 보는 마스터 자신인지 덧붙인다.
fn with_spawn_owner_self(mut row: Value, owner_session_id: &str) -> Value {
    if let Some(spawned) = row.get("spawnedBy").and_then(Value::as_object)
        && let Some(owner) = spawned.get("masterSessionId").and_then(Value::as_str)
    {
        row["spawnedBy"] = json!({"masterSessionId": owner, "self": owner == owner_session_id});
    }
    row
}

/// 원본 `isPeerRow`: 현재 행(이 마스터)은 제외하고, 전환 뒤의 소유 행은 세대가 다른 등록일 때만 피어로 본다.
fn is_peer_row(row: &Value, owner_session_id: &str, current_session_id: &str, switched: bool, owner_generation: Option<u64>) -> bool {
    let id = row.get("id").and_then(Value::as_str).unwrap_or_default();
    if id == current_session_id {
        return false;
    }
    if id == owner_session_id {
        if !switched {
            return false;
        }
        let generation = row.get("endpointGeneration").and_then(Value::as_u64);
        return match (owner_generation, generation) {
            (Some(mine), Some(theirs)) => theirs != mine,
            _ => false,
        };
    }
    true
}

/// 원본 `compareRows`: id → cwd → worktreeRoot → stateRoot.
fn compare_rows(left: &Value, right: &Value) -> std::cmp::Ordering {
    let text = |v: &Value, key: &str| v.pointer(key).and_then(Value::as_str).unwrap_or_default().to_string();
    text(left, "/id")
        .cmp(&text(right, "/id"))
        .then_with(|| text(left, "/locator/cwd").cmp(&text(right, "/locator/cwd")))
        .then_with(|| text(left, "/locator/worktreeRoot").cmp(&text(right, "/locator/worktreeRoot")))
        .then_with(|| text(left, "/locator/stateRoot").cmp(&text(right, "/locator/stateRoot")))
}

// ─────────────── 렌더링(원본 `renderMasterPeerSnapshot`) ───────────────

/// 원본 `escapeMasterPeerSnapshotText`: `&` `<` `>` `` ` ``를 HTML 이스케이프한다.
fn escape(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    for c in input.chars() {
        match c {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '`' => output.push_str("&#96;"),
            _ => output.push(c),
        }
    }
    output
}

fn escape_str(v: &Value) -> String {
    v.as_str().map(escape).unwrap_or_default()
}

/// 원본 `renderedScope`: 범위 객체의 글자 칸을 이스케이프해 다시 만든다.
fn rendered_scope(scope: &Value) -> Value {
    let resolved = match scope.get("resolved") {
        Some(Value::Null) | None => Value::Null,
        Some(r) => match r.get("kind").and_then(Value::as_str) {
            Some("repo") => json!({"kind": "repo", "worktreeRoot": escape_str(&r["worktreeRoot"])}),
            Some("pwd") => json!({"kind": "pwd", "cwd": escape_str(&r["cwd"])}),
            _ => json!({"kind": "global", "visibility": r.get("visibility").cloned().unwrap_or(Value::Null)}),
        },
    };
    let anchor = &scope["requestAnchor"];
    let worktree = match anchor.get("worktreeRoot") {
        Some(Value::Null) | None => Value::Null,
        other => json!(escape_str(other.unwrap_or(&Value::Null))),
    };
    json!({
        "version": scope["version"],
        "requested": escape_str(&scope["requested"]),
        "requestAnchor": {"cwd": escape_str(&anchor["cwd"]), "worktreeRoot": worktree},
        "resolved": resolved,
        "resolution": escape_str(&scope["resolution"]),
    })
}

/// 원본 `renderedRows`: 행의 글자 칸을 이스케이프해 다시 만든다.
fn rendered_rows(rows: &[Value]) -> Vec<Value> {
    rows.iter()
        .map(|row| {
            let locator = &row["locator"];
            let mut out = json!({
                "id": escape_str(&row["id"]),
                "locator": {
                    "cwd": escape_str(&locator["cwd"]),
                    "worktreeRoot": match locator.get("worktreeRoot") {
                        Some(Value::Null) | None => Value::Null,
                        other => json!(escape_str(other.unwrap_or(&Value::Null))),
                    },
                    "stateRoot": escape_str(&locator["stateRoot"]),
                },
                "live": row["live"],
            });
            if let Some(o) = out.as_object_mut() {
                for key in ["probe", "endpointGeneration", "role"] {
                    if let Some(v) = row.get(key) {
                        o.insert(key.into(), v.clone());
                    }
                }
                if let Some(spawned) = row.get("spawnedBy").and_then(Value::as_object) {
                    let mut s = json!({"masterSessionId": escape_str(&spawned["masterSessionId"])});
                    if let Some(own) = spawned.get("self") {
                        s["self"] = own.clone();
                    }
                    o.insert("spawnedBy".into(), s);
                }
            }
            out
        })
        .collect()
}

/// 원본 `renderMasterPeerSnapshot`: 고정 프레임의 이스케이프된 프롬프트 블록.
fn render_snapshot(snapshot: &Value) -> String {
    let mut content = Map::new();
    content.insert("scope".into(), rendered_scope(&snapshot["scope"]));
    content.insert("observedAt".into(), json!(escape_str(&snapshot["observedAt"])));
    if let Some(v) = snapshot.get("indexSeq") {
        content.insert("indexSeq".into(), v.clone());
    }
    if let Some(v) = snapshot.get("truncated") {
        content.insert("truncated".into(), v.clone());
    }
    let rows = snapshot["rows"].as_array().cloned().unwrap_or_default();
    content.insert("rows".into(), json!(rendered_rows(&rows)));
    format!(
        "<gjc-master-peer-snapshot>\nstatus: {}\n{}\n</gjc-master-peer-snapshot>",
        escape_str(&snapshot["status"]),
        Value::Object(content)
    )
}

/// 원본 `unavailableSnapshot`.
fn unavailable_snapshot(scope: Value) -> Value {
    json!({"status": "unavailable", "scope": scope, "observedAt": iso_now(), "rows": []})
}

fn iso_now() -> String {
    // JS `Date.prototype.toISOString`(원본 `new Date().toISOString()`; `gjc-broker`의 `iso_string`과 같은 변환).
    let ms = now_ms_f64() as u64;
    let days = (ms / 86_400_000) as i64;
    let rem = ms % 86_400_000;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z", rem / 3_600_000, rem / 60_000 % 60, rem / 1_000 % 60, rem % 1_000)
}

fn now_ms_f64() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_millis() as f64)
}

/// 원본 `boundSnapshotRows`: 마지막 행의 이스케이프된 블록까지 예산(64KiB)에 들어갈 때만 그 접두를 남긴다.
fn bound_rows(mut snapshot: Value, rows: &[Value]) -> (Vec<Value>, bool) {
    let mut retained: Vec<Value> = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        if retained.len() >= MAX_ROWS {
            return (retained, true);
        }
        retained.push(row.clone());
        let will_truncate = index < rows.len() - 1;
        let mut candidate = snapshot.clone();
        candidate["rows"] = json!(retained);
        if will_truncate {
            candidate["truncated"] = json!(true);
        } else if let Some(o) = candidate.as_object_mut() {
            o.shift_remove("truncated");
        }
        if render_snapshot(&candidate).len() > MAX_BYTES {
            retained.pop();
            return (retained, true);
        }
        if will_truncate && retained.len() == MAX_ROWS {
            return (retained, true);
        }
    }
    if let Some(o) = snapshot.as_object_mut() {
        o.shift_remove("truncated");
    }
    (retained, false)
}

/// 브로커 `session.list`의 `result`에서 원본 `SdkSearchResultV1` 봉투를 만든다(범위·status·행 투영). 깨졌으면 `None`.
fn search_result(result: &Value, resolved: &Value) -> Option<Value> {
    let result = result.as_object()?;
    let scope = result.get("scope")?;
    // 원본 `matchesResolvedScope`: 브로커가 해석한 범위가 지역 해석과 같아야 한다.
    if gjc_sdk_state::js::js_json(scope, None) != gjc_sdk_state::js::js_json(resolved, None) {
        return None;
    }
    let sessions = result.get("sessions").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut rows = Vec::with_capacity(sessions.len());
    for session in &sessions {
        rows.push(search_row(session).ok()?);
    }
    let status = if scope.get("resolution").and_then(Value::as_str) == Some("not-in-git-worktree") {
        "not-in-git-worktree"
    } else if rows.is_empty() {
        "empty"
    } else {
        "populated"
    };
    let mut out = Map::new();
    out.insert("status".into(), json!(status));
    out.insert("scope".into(), scope.clone());
    if let Some(v) = result.get("observedAt") {
        out.insert("observedAt".into(), v.clone());
    } else {
        out.insert("observedAt".into(), json!(iso_now()));
    }
    if let Some(v) = result.get("indexSeq") {
        out.insert("indexSeq".into(), v.clone());
    }
    out.insert("rows".into(), json!(rows));
    Some(Value::Object(out))
}

/// 원본 `collectMasterPeerSnapshot` + `renderMasterPeerSnapshot`: 첫 요청에 넣는 피어 스냅숏 블록(막는 호출, `spawn_blocking`에서 부른다).
pub(crate) fn collect_peer_snapshot(agent_dir: &Path, master: &Master, current_session_id: &str, cwd: &Path) -> Option<String> {
    let request = scope_request(&master.scope, cwd);
    let resolved = match resolve_scope(&request) {
        Ok(scope) => scope,
        Err(_) => return None,
    };
    let list = || -> Result<Value, ()> {
        let mut options = gjc_sdk::broker::EnsureOptions::new(agent_dir);
        // 격리 agent-dir에서만 이 실행 파일로 브로커를 띄운다(세대 정책 G1).
        if gjc_broker::guard_operational_dir(agent_dir).is_ok()
            && let Ok(exe) = std::env::current_exe()
        {
            options = options.launcher(gjc_sdk::broker::BrokerLauncher::gjc(exe));
        }
        let discovery = gjc_sdk::broker::ensure_broker(&options).map_err(|_| ())?;
        let mut broker = gjc_sdk::broker::BrokerClient::connect(&discovery, Duration::from_secs(10)).map_err(|_| ())?;
        let response = broker.request_frame("session.list", json!({"scope": request}), None, LIST_TIMEOUT);
        broker.close();
        let response = response.map_err(|_| ())?;
        if response.get("ok") != Some(&Value::Bool(true)) {
            return Err(());
        }
        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    };
    let snapshot = match list().ok().and_then(|result| search_result(&result, &resolved)) {
        Some(base) => {
            let switched = current_session_id != master.owner_session_id;
            let owner_generation = master.owner_endpoint_generation();
            let mut rows: Vec<Value> = base["rows"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|row| is_peer_row(row, &master.owner_session_id, current_session_id, switched, owner_generation))
                .map(|row| with_spawn_owner_self(row, &master.owner_session_id))
                .collect();
            rows.sort_by(compare_rows);
            let (rows, truncated) = bound_rows(base.clone(), &rows);
            let mut snapshot = base;
            snapshot["rows"] = json!(rows);
            if truncated {
                snapshot["truncated"] = json!(true);
            } else if let Some(o) = snapshot.as_object_mut() {
                o.shift_remove("truncated");
            }
            snapshot
        }
        None => unavailable_snapshot(resolved),
    };
    Some(render_snapshot(&snapshot))
}

// ─────────────── 호스트 검증(원본 `verifyMasterCapabilityFrame`) ───────────────

/// 원본 `MASTER_AUTH_VALUE_MAX_LENGTH`·패턴(`/^[A-Za-z0-9_-]+$/`).
const AUTH_VALUE_MAX: usize = 512;
/// 원본 `MASTER_NONCE_REPLAY_MAX_ENTRIES`·`MASTER_NONCE_REPLAY_TTL_MS`.
const NONCE_MAX_ENTRIES: usize = 1_024;
const NONCE_TTL_MS: u64 = 5 * 60_000;

/// 호스트가 쥐는 마스터 검증 상태(권한 기대값·재생 방지표).
pub(crate) struct MasterVerify {
    capability: String,
    epoch: String,
    /// nonce → 소비 만료 시각(ms). 원본 `MasterCapabilityReplayState`.
    nonces: std::collections::HashMap<String, u64>,
}

impl MasterVerify {
    pub(crate) fn new(master: &Master) -> MasterVerify {
        MasterVerify { capability: master.capability().to_string(), epoch: master.attestation_epoch.clone(), nonces: std::collections::HashMap::new() }
    }

    /// 원본 `verifyMasterCapabilityFrame`: `(ok, nonce, attestationEpoch)`. 형이 어긋나거나 에폭·권한이 다르거나 nonce를
    /// 다시 쓰면 `ok:false`다. 성공한 nonce는 TTL 안에서만 재생 방지에 남는다.
    pub(crate) fn verify(&mut self, frame: &Map<String, Value>) -> (bool, String, String) {
        let now = now_ms_f64() as u64;
        self.nonces.retain(|_, expires| *expires > now);
        let bounded = |v: Option<&Value>| {
            v.and_then(Value::as_str).filter(|s| !s.is_empty() && s.len() <= AUTH_VALUE_MAX && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')).map(str::to_string)
        };
        let nonce = bounded(frame.get("nonce")).unwrap_or_default();
        let epoch = bounded(frame.get("attestationEpoch")).unwrap_or_default();
        let capability = bounded(frame.get("capability")).unwrap_or_default();
        let authenticated = bounded(frame.get("nonce")).is_some()
            && bounded(frame.get("attestationEpoch")).is_some()
            && bounded(frame.get("capability")).is_some()
            && epoch == self.epoch;
        let matches = authenticated && capability.len() == self.capability.len() && {
            // 원본 `crypto.timingSafeEqual`의 상수 시간 비교.
            let (a, b) = (capability.as_bytes(), self.capability.as_bytes());
            let mut diff = 0u8;
            for i in 0..a.len() {
                diff |= a[i] ^ b[i];
            }
            diff == 0
        };
        let reusable = matches && !self.nonces.contains_key(&nonce);
        if reusable {
            if self.nonces.len() >= NONCE_MAX_ENTRIES {
                let oldest = self.nonces.keys().next().cloned();
                if let Some(oldest) = oldest {
                    self.nonces.remove(&oldest);
                }
            }
            self.nonces.insert(nonce.clone(), now + NONCE_TTL_MS);
        }
        (reusable, nonce, if authenticated { epoch } else { String::new() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_matches_upstream() {
        assert_eq!(escape("a&b<c>d`e"), "a&amp;b&lt;c&gt;d&#96;e");
        assert_eq!(escape("plain"), "plain");
    }

    #[test]
    fn peer_row_rules() {
        let row = |id: &str, generation: Option<u64>| match generation {
            Some(g) => json!({"id": id, "endpointGeneration": g}),
            None => json!({"id": id}),
        };
        // 전환 전: 소유 행·현재 행은 피어가 아니다.
        assert!(!is_peer_row(&row("owner", Some(3)), "owner", "owner", false, Some(3)));
        assert!(is_peer_row(&row("other", Some(1)), "owner", "cur", false, Some(3)));
        assert!(is_peer_row(&row("peer", Some(1)), "owner", "cur", false, None));
        // 전환 뒤: 소유 행은 세대가 다른 등록일 때만 피어다.
        assert!(!is_peer_row(&row("owner", Some(3)), "owner", "cur", true, Some(3)));
        assert!(is_peer_row(&row("owner", Some(4)), "owner", "cur", true, Some(3)));
        assert!(!is_peer_row(&row("owner", None), "owner", "cur", true, Some(3)));
        assert!(!is_peer_row(&row("owner", Some(4)), "owner", "cur", true, None));
    }

    #[test]
    fn render_fixed_frame() {
        let snapshot = json!({
            "status": "empty",
            "scope": {"version": 1, "requested": "repo", "requestAnchor": {"cwd": "/w", "worktreeRoot": "/w"}, "resolved": {"kind": "repo", "worktreeRoot": "/w"}, "resolution": "resolved"},
            "observedAt": "2026-01-01T00:00:00.000Z",
            "indexSeq": 3,
            "rows": [],
        });
        let out = render_snapshot(&snapshot);
        assert!(out.starts_with("<gjc-master-peer-snapshot>\nstatus: empty\n{"));
        assert!(out.ends_with("</gjc-master-peer-snapshot>"));
        assert!(out.contains("\"indexSeq\":3"));
    }
}

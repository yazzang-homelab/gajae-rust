//! `session.list`와 색인 접근. 원본 `Broker.#sessionListPage`(5313-5408), `#storeSessionListCursor`(5290-5311), `normalizeBrokerInput`의
//! `session.list` 몫(866-910), `sdk/broker/session-scope.ts`의 `scopeRequestV1`·`resolveScopeRequest`·`scopeMatchesLocator`.
//!
//! 쪽(page)마다 색인의 한 순간 사진을 커서 아래에 붙들어 두고(15분, 최대 32개, 가득 차면 가장 오래된 것을 버린다) 다음 쪽은 그 사진에서 자른다.
//! 색인은 연산마다 `replay()`로 새로 읽는다(원본 `index.refresh()`; 커서가 있는 이어받기 요청은 새로 읽지 않는다).
//!
//! `resolveSessionId`와 `cwd`가 함께 오면 원본(5593-5690)대로 관리형 세션 폴더를 읽기 전용으로 훑어 `savedSession`(경로·신원·recap) 또는
//! `savedSessionOmission`(못 고른 사유)을 결과에 덧붙인다(`managed_scope.rs`·`recap.rs`).

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gjc_sdk_state::index::{IndexedSession, SessionIndex, SessionList, js_integer};
use serde_json::{Map, Value, json};

use crate::git::{canonical_session_cwd, session_worktree_root};
use crate::{managed_scope, recap};
use crate::ops_endpoint::{endpoint_incarnation, is_canonical_session_id};
use crate::{Broker, error_reply, now_ms, ok_reply};

const DEFAULT_LIMIT: u64 = 100;
const MAX_LIMIT: u64 = 100;
/// 커서 유효 시간(원본 `SESSION_LIST_CURSOR_TTL_MS`)과 동시에 쥘 수 있는 커서 수(`SESSION_LIST_MAX_CURSORS`).
pub(crate) const CURSOR_TTL: Duration = Duration::from_secs(15 * 60);
pub(crate) const MAX_CURSORS: usize = 32;

/// 브로커가 쥔 색인 하나와 쪽 나누기 커서(원본 `Broker.index`·`#sessionListCursors`).
#[derive(Default)]
pub(crate) struct QueryState {
    pub(crate) index: Mutex<Option<SessionIndex>>,
    /// 삽입 순서를 지키는 커서 표(JS `Map`). 가장 오래된 것이 앞이다.
    cursors: Mutex<Vec<(String, Cursor)>>,
    /// `session.control`을 세션별로 줄 세우는 자리(원본 `#chains`).
    pub(crate) chains: Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// 시험용 시계(밀리초). `None`이면 실제 시각.
    clock_override: Mutex<Option<u64>>,
    /// 주기 체크포인트가 겹쳐 돌지 않게 하는 표시(원본 `#checkpointInFlight`).
    pub(crate) checkpoint_in_flight: std::sync::atomic::AtomicBool,
}

#[derive(Clone)]
struct Cursor {
    sessions: Vec<IndexedSession>,
    index_seq: f64,
    warnings: Vec<String>,
    limit: usize,
    offset: usize,
    expires_at: u64,
    cwd: Option<String>,
    scope: Option<Value>,
    observed_at: Option<String>,
}

impl QueryState {
    fn now(&self) -> u64 {
        self.clock_override.lock().ok().and_then(|c| *c).unwrap_or_else(now_ms)
    }

    #[cfg(test)]
    pub(crate) fn set_clock(&self, ms: u64) {
        *self.clock_override.lock().unwrap() = Some(ms);
    }

    #[cfg(test)]
    pub(crate) fn cursor_count(&self) -> usize {
        self.cursors.lock().unwrap().len()
    }
}

impl Broker {
    /// 색인을 (필요하면 새로 읽어) 공개 행 목록으로 본다. 블로킹.
    pub(crate) fn index_list_blocking(&self, refresh: bool) -> Result<SessionList, String> {
        let mut guard = self.query.index.lock().map_err(|_| "index mutex poisoned".to_string())?;
        let fresh = guard.is_none();
        if guard.is_none() {
            *guard = Some(SessionIndex::new(&self.settings.agent_dir)?);
        }
        let index = guard.as_mut().ok_or("index missing")?;
        if refresh || fresh {
            index.replay()?;
        }
        Ok(index.list_sessions(None))
    }

    /// 살아 있는 세션의 하트비트를 색인에 체크포인트한다(원본 `heartbeatSessions`). 블로킹.
    pub(crate) fn checkpoint_heartbeats_blocking(&self) -> Result<usize, String> {
        let mut guard = self.query.index.lock().map_err(|_| "index mutex poisoned".to_string())?;
        if guard.is_none() {
            *guard = Some(SessionIndex::new(&self.settings.agent_dir)?);
        }
        let index = guard.as_mut().ok_or("index missing")?;
        index.replay()?;
        index.checkpoint_live_heartbeats(now_ms() as f64)
    }
}

/// JS `Date.prototype.toISOString`.
pub(crate) fn iso_string(ms: u64) -> String {
    let days = (ms / 86_400_000) as i64;
    let rem = ms % 86_400_000;
    // Howard Hinnant의 civil_from_days.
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

fn invalid(message: &str) -> Map<String, Value> {
    error_reply("invalid_input", message)
}

/// 원본 `normalizeAliasedString`.
fn aliased(input: &Map<String, Value>, canonical: &str, aliases: &[&str]) -> Result<Option<String>, String> {
    let supplied: Vec<&Value> = std::iter::once(canonical).chain(aliases.iter().copied()).filter_map(|name| input.get(name)).collect();
    if supplied.is_empty() {
        return Ok(None);
    }
    let mut values = Vec::new();
    for value in supplied {
        match value.as_str() {
            Some(s) if !s.is_empty() => values.push(s.to_string()),
            _ => return Err(format!("{canonical} must be a non-empty string")),
        }
    }
    if values.iter().any(|v| *v != values[0]) {
        return Err(format!("{canonical} aliases conflict"));
    }
    Ok(Some(values.remove(0)))
}

/// 원본 `normalizeBrokerInput`의 이 조각 몫: `id`→`sessionId`·`sourceId`→`sourceSessionId` 별칭, `directoryMigration`·`body`·`sourceEntryId` 거절, `session.list` 입력 검사.
pub(crate) fn normalize_input(operation: &str, input: &Map<String, Value>) -> Result<Map<String, Value>, Map<String, Value>> {
    if operation == "session.revise" {
        let Some(normalized) = gjc_sdk::revision::normalize_sdk_revision_input(input) else {
            return Err(invalid("session.revise requires bounded edit content or an exact revision selection."));
        };
        return Ok(normalized.to_value().as_object().cloned().unwrap_or_default());
    }
    if input.contains_key("body") {
        return Err(invalid("body is supported only by session.revise, not lifecycle history operations."));
    }
    if let Some(source_entry_id) = input.get("sourceEntryId") {
        let valid = operation == "session.fork"
            && (source_entry_id.is_null() || gjc_sdk::revision::valid_revision_entry_id(source_entry_id).is_some());
        if !valid {
            return Err(invalid("sourceEntryId is supported only by session.fork and must be a valid entry ID or null."));
        }
    }
    let mut normalized = input.clone();
    for (canonical, alias, label) in [("sessionId", "id", "sessionId"), ("sourceSessionId", "sourceId", "sourceSessionId")] {
        match aliased(input, canonical, &[alias]) {
            Err(message) => return Err(invalid(&message)),
            Ok(Some(value)) => {
                if !is_canonical_session_id(&value) {
                    return Err(invalid(&format!("{label} must be a canonical safe identifier")));
                }
                normalized.insert(canonical.into(), json!(value));
                normalized.shift_remove(alias);
            }
            Ok(None) => {}
        }
    }
    if input.contains_key("directoryMigration") {
        return Err(invalid("directoryMigration is broker-managed and cannot be selected by clients."));
    }
    if crate::ops_lifecycle::LIFECYCLE_OPERATIONS.contains(&operation) {
        crate::ops_lifecycle::normalize_lifecycle(operation, input, &mut normalized)?;
    }
    if operation != "session.list" {
        return Ok(normalized);
    }
    let resolved = input.get("resolveSessionId");
    if resolved.is_some_and(|r| !r.as_str().is_some_and(is_canonical_session_id)) {
        return Err(invalid("resolveSessionId must be a canonical safe identifier"));
    }
    let cwd = input.get("cwd");
    if cwd.is_some_and(|c| !c.as_str().is_some_and(|s| !s.is_empty())) {
        return Err(invalid("cwd must be a non-empty string"));
    }
    let cursor = input.get("cursor");
    if cursor.is_some_and(|c| !c.as_str().is_some_and(|s| !s.is_empty())) {
        return Err(invalid("cursor must be a non-empty opaque string"));
    }
    if cursor.is_some() && resolved.is_some() {
        return Err(invalid("cursor cannot be combined with resolveSessionId"));
    }
    if input.contains_key("scope") && (cwd.is_some() || resolved.is_some()) {
        return Err(invalid("scope cannot be combined with cwd or resolveSessionId"));
    }
    session_list_limit(input)?;
    if let Some(scope) = input.get("scope")
        && scope_request(scope).is_none()
        && cursor.is_none()
    {
        return Err(invalid("scope must be a valid ScopeRequestV1"));
    }
    Ok(normalized)
}

/// 원본 `sessionListLimit`.
fn session_list_limit(input: &Map<String, Value>) -> Result<u64, Map<String, Value>> {
    let Some(limit) = input.get("limit") else { return Ok(DEFAULT_LIMIT) };
    let valid = limit.as_f64().filter(|f| f.fract() == 0.0 && *f >= 1.0 && *f <= MAX_LIMIT as f64);
    valid.map(|f| f as u64).ok_or_else(|| invalid(&format!("limit must be a safe integer from 1 to {MAX_LIMIT}")))
}

/// 해석 전 범위 요청(원본 `ScopeRequestV1`).
struct ScopeRequest {
    requested: String,
    cwd: String,
    worktree_root: Option<String>,
}

/// 원본 `scopeRequestV1`: 알려진 키만, 정해진 모양만 받는다.
fn scope_request(value: &Value) -> Option<ScopeRequest> {
    let request = value.as_object()?;
    let anchor = request.get("requestAnchor")?.as_object()?;
    let requested = request.get("requested")?.as_str()?;
    let cwd = anchor.get("cwd")?.as_str()?;
    let worktree_root = match anchor.get("worktreeRoot")? {
        Value::Null => None,
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        _ => return None,
    };
    let ok = request.get("version").and_then(Value::as_f64) == Some(1.0)
        && matches!(requested, "repo" | "pwd" | "global")
        && !cwd.is_empty()
        && request.keys().all(|k| matches!(k.as_str(), "version" | "requested" | "requestAnchor"))
        && anchor.keys().all(|k| matches!(k.as_str(), "cwd" | "worktreeRoot"));
    ok.then(|| ScopeRequest { requested: requested.to_string(), cwd: cwd.to_string(), worktree_root })
}

/// 원본 `resolveScopeRequest`. 앵커가 정규 worktree 신원과 다르면 `Err(메시지)`.
fn resolve_scope(request: &ScopeRequest) -> Result<Value, String> {
    let cwd = canonical_session_cwd(Path::new(&request.cwd));
    let worktree_root = session_worktree_root(&cwd);
    let supplied = request.worktree_root.as_ref().map(|w| canonical_session_cwd(Path::new(w)));
    if supplied != worktree_root {
        return Err("scope request anchor does not match its canonical worktree identity".into());
    }
    let cwd = cwd.to_string_lossy().into_owned();
    let worktree = worktree_root.map(|w| w.to_string_lossy().into_owned());
    let anchor = json!({"cwd": cwd, "worktreeRoot": worktree});
    let (resolved, resolution) = match request.requested.as_str() {
        "global" => (json!({"kind": "global", "visibility": "current-broker"}), "resolved"),
        "pwd" => (json!({"kind": "pwd", "cwd": cwd}), "resolved"),
        _ => match &worktree {
            Some(root) => (json!({"kind": "repo", "worktreeRoot": root}), "resolved"),
            None => (Value::Null, "not-in-git-worktree"),
        },
    };
    Ok(json!({"version": 1, "requested": request.requested, "requestAnchor": anchor, "resolved": resolved, "resolution": resolution}))
}

/// 원본 `scopeMatchesLocator`.
fn scope_matches(scope: &Value, locator: &Value) -> bool {
    let resolved = &scope["resolved"];
    match resolved["kind"].as_str() {
        None => false,
        Some("global") => true,
        Some("pwd") => locator["cwd"] == resolved["cwd"],
        Some(_) => locator["worktreeRoot"] == resolved["worktreeRoot"],
    }
}

/// 공개 행: 수명 주기 id와 내부 권한(`abortCapability`, `closeCapability`)을 떼고 `endpointIncarnation`을 덧붙인다(원본 5379-5391).
fn public_row(session: &IndexedSession, spawn_owner: Option<&str>) -> Value {
    let mut row = session.to_value();
    if let Some(map) = row.as_object_mut() {
        map.shift_remove("lifecycleRequestId");
        map.shift_remove("abortCapability");
        map.shift_remove("closeCapability");
        if let Some(incarnation) = endpoint_incarnation(session) {
            map.insert("endpointIncarnation".into(), json!(incarnation));
        }
        // 마스터가 `session.spawn`으로 만든 자식이면 소유 마스터를 알린다(원본 5382).
        if let Some(master) = spawn_owner {
            map.insert("spawnedBy".into(), json!({"masterSessionId": master}));
        }
    }
    row
}

/// 원본 `spawnOwnerForRow`(#7958/#7967): 등록 시점의 정규 `endpointStateRootIdentity`가 일치하는 행에만 `spawnedBy`를 단다.
fn spawn_owner_for_row<'a>(
    row: &IndexedSession,
    owners: &'a std::collections::HashMap<String, crate::spawn_authority::SpawnOwnerRecord>,
) -> Option<&'a str> {
    let record = owners.get(&row.session_id)?;
    let state_root = row.locator.get("stateRoot").and_then(Value::as_str)?;
    record.matches_state_root(state_root).then_some(record.owner_session_id.as_str())
}

impl Broker {
    fn store_cursor(&self, cursor: Cursor, replacing: Option<&str>) -> String {
        let now = self.query.now();
        let mut cursors = self.query.cursors.lock().unwrap_or_else(|e| e.into_inner());
        cursors.retain(|(_, stored)| stored.expires_at > now);
        if let Some(token) = replacing {
            cursors.retain(|(t, _)| t != token);
        }
        // 쪽 나누기 커서는 편의일 뿐 지속 상태가 아니다: 가득 차면 가장 오래된 것을 버린다(원본 #5370).
        while cursors.len() >= MAX_CURSORS {
            cursors.remove(0);
        }
        let token = crate::rand_base64url(24);
        cursors.push((token.clone(), cursor));
        token
    }

    /// 만료되지 않은 커서 하나를 꺼내 본다. 만료됐으면 지우고 `None`.
    fn lookup_cursor(&self, token: &str) -> Option<Cursor> {
        let now = self.query.now();
        let mut cursors = self.query.cursors.lock().unwrap_or_else(|e| e.into_inner());
        let position = cursors.iter().position(|(t, _)| t == token)?;
        if cursors[position].1.expires_at <= now {
            cursors.remove(position);
            return None;
        }
        Some(cursors[position].1.clone())
    }

    fn drop_cursor(&self, token: &str) {
        self.query.cursors.lock().unwrap_or_else(|e| e.into_inner()).retain(|(t, _)| t != token);
    }
}

/// `session.list`(원본 `#sessionListPage`).
pub(crate) async fn list(broker: &Arc<Broker>, input: &Map<String, Value>) -> Map<String, Value> {
    let me = Arc::clone(broker);
    let input = input.clone();
    tokio::task::spawn_blocking(move || {
        let mut reply = list_blocking(&me, &input);
        attach_saved_session(&me, &input, &mut reply);
        reply
    })
    .await
    .unwrap_or_else(|_| error_reply("unavailable", "session list failed"))
}

/// 원본 `SESSION_LIST_SAVED_SESSION_OMISSION_DETAIL_CODES`(sdk/session-list.ts 15-42).
const OMISSION_DETAIL_CODES: &[&str] = &[
    "cwd_missing", "cwd_not_directory", "identity_unavailable", "network_unsupported", "sessions_root_unavailable", "binding_conflict", "binding_invalid", "migration_busy", "managed_gc_journal_capacity_exceeded", "atomic_unavailable", "invalid_request", "permission_denied",
    "durability_failed", "durability_not_provable", "capacity_exceeded", "scan_failed", "unsafe_root", "invalid_candidate", "invalid_header", "unreadable_candidate", "source_changed", "cwd_not_found", "cwd_not_utf8", "cwd_network_unsupported", "cwd_identity_unavailable", "cwd_io_error",
];

fn omission(session_id: &str, reason: &str, extra: Option<(&str, Value)>) -> Value {
    let mut out = Map::new();
    out.insert("sessionId".into(), json!(session_id));
    out.insert("reason".into(), json!(reason));
    if let Some((key, value)) = extra {
        out.insert(key.into(), value);
    }
    Value::Object(out)
}

fn detail(code: &str) -> Option<(&'static str, Value)> {
    OMISSION_DETAIL_CODES.iter().find(|c| **c == code).map(|c| ("detailCode", json!(c)))
}

/// 원본 `Broker.#handle`의 `session.list` 꼬리(5593-5690): 응답이 ok이고 `resolveSessionId`와 `cwd`가 함께 왔을 때만 덧붙인다.
fn attach_saved_session(broker: &Broker, input: &Map<String, Value>, reply: &mut Map<String, Value>) {
    let (Some(resolve_id), Some(cwd)) = (input.get("resolveSessionId").and_then(Value::as_str).filter(|s| !s.is_empty()), input.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty())) else { return };
    if reply.get("ok") != Some(&Value::Bool(true)) {
        return;
    }
    let paths = crate::ops_lifecycle::session_paths(broker);
    let home = paths.home().to_path_buf();
    let scope = match managed_scope::resolve_scope(cwd, &broker.settings.agent_dir, &paths.sessions_root()) {
        Ok(scope) => scope,
        Err(error) => return put_saved(reply, None, Some(omission(resolve_id, "scope_unavailable", detail(error.0)))),
    };
    let mut listed = managed_scope::list_candidates(&scope, &home);
    // 미리 읽은 뒤 신원 확인 전에 기록이 바뀔 수 있다. 완전한 스캔을 한 번 다시 한다(원본 5575-5588).
    if let managed_scope::Listing::Complete { invalid, .. } = &listed
        && invalid.iter().any(|(code, id)| code == "source_changed" && id.as_deref() == Some(resolve_id))
    {
        listed = managed_scope::list_candidates(&scope, &home);
    }
    let (owned, invalid) = match listed {
        managed_scope::Listing::Error(code) => return put_saved(reply, None, Some(omission(resolve_id, "candidate_scan_failed", detail(code)))),
        managed_scope::Listing::Complete { owned, invalid } => (owned, invalid),
    };
    if let Some((code, _)) = invalid.iter().find(|(_, id)| id.as_deref() == Some(resolve_id)) {
        return put_saved(reply, None, Some(omission(resolve_id, "candidate_invalid", detail(code))));
    }
    let matches: Vec<&managed_scope::Candidate> = owned.iter().filter(|c| c.session_id == resolve_id).collect();
    match matches.as_slice() {
        [] => put_saved(reply, None, Some(omission(resolve_id, "candidate_not_found", None))),
        [only] => {
            let recap = recap::read_current_recap(Path::new(&only.path), &only.id).and_then(|r| recap::saved_session_recap(&r));
            let mut saved = Map::new();
            saved.insert("id".into(), json!(only.session_id));
            saved.insert("path".into(), json!(only.path));
            saved.insert(
                "identity".into(),
                json!({
                    "dev": only.id.dev.to_string(),
                    "ino": only.id.ino.to_string(),
                    "nlink": only.id.nlink.to_string(),
                    "size": only.id.size,
                    "mtimeMs": only.mtime_ms() as f64,
                    "mtimeNs": only.id.mtime_ns.to_string(),
                    "ctimeNs": only.id.ctime_ns.to_string(),
                    "sha256": only.sha256,
                }),
            );
            if let Some(recap) = recap {
                saved.insert("recap".into(), recap);
            }
            put_saved(reply, Some(Value::Object(saved)), None);
        }
        many => put_saved(reply, None, Some(omission(resolve_id, "candidate_ambiguous", Some(("candidateCount", json!(many.len())))))),
    }
}

fn put_saved(reply: &mut Map<String, Value>, saved: Option<Value>, omitted: Option<Value>) {
    let Some(Value::Object(result)) = reply.get_mut("result") else { return };
    if let Some(saved) = saved {
        result.insert("savedSession".into(), saved);
    }
    if let Some(omitted) = omitted {
        result.insert("savedSessionOmission".into(), omitted);
    }
}

fn list_blocking(broker: &Broker, input: &Map<String, Value>) -> Map<String, Value> {
    let cursor_token = input.get("cursor").and_then(Value::as_str).map(str::to_string);
    // 이어받기 요청은 색인을 새로 읽지 않는다(원본 5575).
    let snapshot_source = match cursor_token {
        None => match broker.index_list_blocking(true) {
            Ok(list) => Some(list),
            Err(_) => return error_reply("unavailable", "session index is unavailable"),
        },
        Some(_) => None,
    };
    let requested_limit = match input.get("limit") {
        None => None,
        Some(_) => match session_list_limit(input) {
            Ok(limit) => Some(limit as usize),
            Err(reply) => return reply,
        },
    };
    let stored = cursor_token.as_deref().and_then(|t| broker.lookup_cursor(t));
    if input.contains_key("cursor") && stored.is_none() {
        if let Some(token) = &cursor_token {
            broker.drop_cursor(token);
        }
        return invalid("cursor is expired or invalid");
    }
    if let Some(stored) = &stored {
        if input.get("cwd").is_some_and(|cwd| cwd.as_str() != stored.cwd.as_deref()) {
            return error_reply("cwd_cursor_mismatch", "cwd must match the cursor snapshot");
        }
        if requested_limit.is_some_and(|l| l != stored.limit) {
            return invalid("limit must match the cursor page shape");
        }
    }
    let mismatch = || error_reply("scope_cursor_mismatch", "scope must match the cursor snapshot");
    let mut scope: Option<Value> = None;
    if let Some(stored_scope) = stored.as_ref().and_then(|s| s.scope.as_ref()) {
        if let Some(supplied) = input.get("scope") {
            let Some(request) = scope_request(supplied) else { return mismatch() };
            let Ok(resolved) = resolve_scope(&request) else { return mismatch() };
            if gjc_sdk_state::js::js_json(&resolved, None) != gjc_sdk_state::js::js_json(stored_scope, None) {
                return mismatch();
            }
        }
        scope = Some(stored_scope.clone());
    } else if let Some(supplied) = input.get("scope") {
        if stored.is_some() {
            return mismatch();
        }
        let Some(request) = scope_request(supplied) else { return invalid("scope must be a valid ScopeRequestV1") };
        match resolve_scope(&request) {
            Ok(resolved) => scope = Some(resolved),
            Err(message) => return invalid(&message),
        }
    }
    let limit = stored.as_ref().map(|s| s.limit).or(requested_limit).unwrap_or(DEFAULT_LIMIT as usize);
    let observed_at = stored.as_ref().and_then(|s| s.observed_at.clone()).or_else(|| scope.as_ref().map(|_| iso_string(broker.query.now())));
    let resolve_session_id = input.get("resolveSessionId").and_then(Value::as_str);
    let snapshot = match stored {
        Some(stored) => stored,
        None => {
            let list = snapshot_source.unwrap_or(SessionList { index_seq: 0.0, sessions: vec![], warnings: vec![] });
            let sessions = list
                .sessions
                .iter()
                .filter(|s| scope.as_ref().is_none_or(|scope| scope_matches(scope, &s.locator)))
                .filter(|s| !s.ephemeral && resolve_session_id.is_none_or(|id| s.session_id == id))
                .cloned()
                .collect();
            Cursor {
                sessions,
                index_seq: list.index_seq,
                warnings: list.warnings,
                limit,
                offset: 0,
                expires_at: broker.query.now() + CURSOR_TTL.as_millis() as u64,
                cwd: input.get("cwd").and_then(Value::as_str).map(str::to_string),
                scope: scope.clone(),
                observed_at: observed_at.clone(),
            }
        }
    };
    let spawn_owners = broker.spawn_store().map(|store| store.spawn_owners_by_child());
    let page: Vec<Value> = snapshot
        .sessions
        .iter()
        .skip(snapshot.offset)
        .take(snapshot.limit)
        .map(|s| public_row(s, spawn_owners.as_ref().and_then(|owners| spawn_owner_for_row(s, owners))))
        .collect();
    let offset = snapshot.offset + page.len();
    if offset >= snapshot.sessions.len()
        && let Some(token) = &cursor_token
    {
        broker.drop_cursor(token);
    }
    let continuation = (offset < snapshot.sessions.len()).then(|| {
        let next = Cursor { offset, expires_at: broker.query.now() + CURSOR_TTL.as_millis() as u64, ..snapshot.clone() };
        broker.store_cursor(next, cursor_token.as_deref())
    });
    let mut result = Map::new();
    result.insert("indexSeq".into(), js_integer(snapshot.index_seq));
    result.insert("sessions".into(), Value::Array(page));
    result.insert("warnings".into(), json!(snapshot.warnings));
    if let Some(scope) = &snapshot.scope {
        result.insert("scope".into(), scope.clone());
        result.insert("observedAt".into(), json!(snapshot.observed_at));
    }
    if let Some(token) = continuation {
        result.insert("continuationCursor".into(), json!(token));
    }
    let mut reply = ok_reply(Value::Object(result));
    // 원본은 응답 틀에 `indexSeq`도 싣는다(`BrokerResponse.indexSeq`). 전송 계층은 이 필드를 그대로 내보낸다.
    reply.insert("indexSeq".into(), js_integer(snapshot.index_seq));
    reply
}

#[cfg(test)]
pub(crate) fn tests_row(session_id: &str) -> IndexedSession {
    IndexedSession {
        session_id: session_id.to_string(),
        ephemeral: false,
        locator: json!({"cwd": "/work", "worktreeRoot": null, "stateRoot": "/work/.gjc"}),
        endpoint_generation: 7.0,
        pid: 4242.0,
        process_incarnation: None,
        endpoint_mtime_ms: Some(json!(1_700_000_000_123.0)),
        endpoint_file_id: Some(json!("64768:12345")),
        live: true,
        index_seq: 3.0,
        lifecycle_request_id: None,
        abort_capability: None,
        close_capability: None,
        host_unregistered_reason: None,
        terminal_uncertain: false,
        forced_stale_release: false,
        host_incarnation: None,
        identity_provenance: "composite",
        activity: None,
        last_heartbeat_at: None,
        master_role: None,
        ambiguous: false,
        terminal: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn iso_string_matches_js() {
        assert_eq!(iso_string(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_string(1_700_000_000_123), "2023-11-14T22:13:20.123Z");
        assert_eq!(iso_string(951_782_400_000), "2000-02-29T00:00:00.000Z");
    }

    #[test]
    fn input_normalization_rules() {
        let message = |v: Value| normalize_input("session.list", &obj(v)).unwrap_err()["error"]["message"].as_str().unwrap().to_string();
        assert_eq!(message(json!({"resolveSessionId": "../x"})), "resolveSessionId must be a canonical safe identifier");
        assert_eq!(message(json!({"cwd": ""})), "cwd must be a non-empty string");
        assert_eq!(message(json!({"cursor": ""})), "cursor must be a non-empty opaque string");
        assert_eq!(message(json!({"cursor": "c", "resolveSessionId": "a"})), "cursor cannot be combined with resolveSessionId");
        assert_eq!(message(json!({"scope": {}, "cwd": "/x"})), "scope cannot be combined with cwd or resolveSessionId");
        assert_eq!(message(json!({"limit": 0})), "limit must be a safe integer from 1 to 100");
        assert_eq!(message(json!({"limit": 101})), "limit must be a safe integer from 1 to 100");
        assert_eq!(message(json!({"limit": 1.5})), "limit must be a safe integer from 1 to 100");
        assert_eq!(message(json!({"scope": {"version": 1}})), "scope must be a valid ScopeRequestV1");
        assert_eq!(message(json!({"id": "a", "sessionId": "b"})), "sessionId aliases conflict");
        assert_eq!(message(json!({"id": ""})), "sessionId must be a non-empty string");
        assert_eq!(message(json!({"id": "a/b"})), "sessionId must be a canonical safe identifier");
        assert_eq!(message(json!({"directoryMigration": "x"})), "directoryMigration is broker-managed and cannot be selected by clients.");
        // 이어받기 요청의 scope는 모양이 틀려도 여기서는 통과한다(커서와 대조하며 거절한다).
        assert!(normalize_input("session.list", &obj(json!({"cursor": "c", "scope": {}}))).is_ok());
        let ok = normalize_input("session.get_endpoint", &obj(json!({"id": "abc"}))).unwrap();
        assert_eq!(ok.get("sessionId"), Some(&json!("abc")));
        assert!(!ok.contains_key("id"));
    }

    #[test]
    fn scope_request_is_strict_and_resolves_a_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("repo/.git")).unwrap();
        std::fs::create_dir_all(root.join("repo/sub")).unwrap();
        let repo = root.join("repo");
        let request = |requested: &str, cwd: &Path, wt: Value| json!({"version": 1, "requested": requested, "requestAnchor": {"cwd": cwd, "worktreeRoot": wt}});
        let resolve = |v: Value| resolve_scope(&scope_request(&v).unwrap());
        let repo_scope = resolve(request("repo", &repo.join("sub"), json!(repo))).unwrap();
        assert_eq!(repo_scope["resolved"], json!({"kind": "repo", "worktreeRoot": repo}));
        assert!(scope_matches(&repo_scope, &json!({"cwd": "/anywhere", "worktreeRoot": repo})));
        assert!(!scope_matches(&repo_scope, &json!({"cwd": "/anywhere", "worktreeRoot": null})));
        let pwd = resolve(request("pwd", &repo.join("sub"), json!(repo))).unwrap();
        assert!(scope_matches(&pwd, &json!({"cwd": repo.join("sub"), "worktreeRoot": null})));
        assert!(resolve(request("repo", &repo, Value::Null)).is_err(), "앵커의 worktree가 다르면 거절");
        let outside = resolve(request("repo", &root, Value::Null)).unwrap();
        assert_eq!((outside["resolved"].clone(), outside["resolution"].clone()), (Value::Null, json!("not-in-git-worktree")));
        assert!(!scope_matches(&outside, &json!({"cwd": "/", "worktreeRoot": null})));
        assert!(scope_matches(&resolve(request("global", &root, Value::Null)).unwrap(), &json!({"cwd": "/x", "worktreeRoot": null})));
        assert!(scope_request(&json!({"version": 1, "requested": "repo", "requestAnchor": {"cwd": "/x", "worktreeRoot": null}, "extra": 1})).is_none());
        assert!(scope_request(&json!({"version": 2, "requested": "repo", "requestAnchor": {"cwd": "/x", "worktreeRoot": null}})).is_none());
        assert!(scope_request(&json!({"version": 1, "requested": "all", "requestAnchor": {"cwd": "/x", "worktreeRoot": null}})).is_none());
        assert!(scope_request(&json!({"version": 1, "requested": "repo", "requestAnchor": {"cwd": "", "worktreeRoot": null}})).is_none());
    }

    #[test]
    fn public_row_hides_capabilities_and_adds_the_incarnation() {
        let mut row = tests_row("s1");
        row.lifecycle_request_id = Some(json!("life"));
        row.abort_capability = Some(json!("cap"));
        row.close_capability = Some(json!("close-cap"));
        let value = public_row(&row, None);
        let map = value.as_object().unwrap();
        assert!(!map.contains_key("lifecycleRequestId") && !map.contains_key("abortCapability") && !map.contains_key("closeCapability"));
        assert_eq!(map.keys().next_back().unwrap(), "endpointIncarnation");
        assert_eq!(map["endpointIncarnation"].as_str().unwrap().len(), 64);

        // `body` rejected on non-revise ops; `sourceEntryId` only on `session.fork`.
        assert!(normalize_input("session.create", &obj(json!({"cwd": "/w", "body": "x"}))).is_err());
        assert!(normalize_input("session.create", &obj(json!({"cwd": "/w", "sourceEntryId": "e1"}))).is_err());
        assert!(normalize_input("session.fork", &obj(json!({"cwd": "/w", "sourceSessionId": "s1", "sourceEntryId": "e1"}))).is_ok());
        assert!(normalize_input("session.fork", &obj(json!({"cwd": "/w", "sourceSessionId": "s1", "sourceEntryId": null}))).is_ok());
        assert!(normalize_input("session.fork", &obj(json!({"cwd": "/w", "sourceSessionId": "s1", "sourceEntryId": "bad\n"}))).is_err());
    }
}

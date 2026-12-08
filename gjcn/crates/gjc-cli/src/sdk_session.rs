//! `gjcn sdk session list|inspect|status|send|raw control|raw query|raw global` (+ 아직 못 하는 `tail`).
//! 원본 `sdk/cli/session-cli.ts`(`runSdkSessionCli` 2450-2627)·`commands/sdk.ts`(1761-1790)·`cli/public-command-entry.ts`의 동작을 옮겼다.
//!
//! 브로커 정책(세대 정책 G1): 운영 agent-dir이거나 `--attach-only`/`GJC_SDK_BROKER_AUTOSTART=0`이면 브로커를 띄우지 않고 살아 있는 브로커에 붙기만 한다
//! (없으면 `broker_unavailable`). 격리 agent-dir에서만 이 실행 파일로 Rust 브로커를 띄울 수 있다. 어느 경우에도 브로커를 죽이거나 은퇴시키지 않는다
//! (원본 클라이언트는 세대가 다른 브로커를 은퇴시킨다).
//!
//! 생애 주기(`raw global`의 session.create/fork/resume/close/delete/reconcile_uncertain/lookup, `retire`)는 원본 `SessionLifecycleService`와 같이
//! 호출자 열쇠를 해시한 멱등성 열쇠로 브로커에 보낸다. 못 하는 것(실패로 정직하게 알린다, 종료 코드 1): `tail`의 실제 따라가기(체크포인트·재생·전사 조각).

use crate::sdk_failure::{self, BrokerLockRefusalInfo, Context, Failure, Kind, Proof};
use crate::sdk_ops::{self, Disposition};
use crate::sdk_scan::{self, Operation, Scan};
use gjc_broker::git;
use gjc_sdk::broker::{BrokerClient, BrokerLauncher, EndpointAuthority, EnsureOptions, ensure_broker};
use gjc_sdk::client_controls::SessionHolder;
use gjc_sdk::protocol::{
    contains_secret_config_key, is_secret_config_key, is_session_lifecycle_mutation,
    validate_adapter_secret_fields,
};
use gjc_sdk::revision::{normalize_sdk_revision_input, valid_revision_entry_id};
use gjc_sdk::{Client, SdkError};
use gjc_sdk_state::js::js_json;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// 원본 `SESSION_REQUEST_TIMEOUT_MS`(2 × 20 s).
const REQUEST_TIMEOUT: Duration = Duration::from_millis(40_000);
/// 원본 `ROUTER_START_TIMEOUT_MS`.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(10_000);
const TAIL_STATUS_POLL: Duration = Duration::from_millis(100);
const JSON_INPUT_FILE_MAX_BYTES: u64 = 4 * 1024 * 1024;
const SESSION_ROWS_VERSION: u64 = 2;
const MAX_SESSION_LIST_PAGES: usize = 10_000;
const CLIENT_REF_MAX: usize = 128;

/// 이 명령의 오류(원본 `SdkSessionCliError`·`SdkClientError`·`PublicCommandFailure`).
enum Fail {
    /// 코드가 있는 오류. `exit == 2`는 사용법 오류.
    Cli { code: String, details: Value, exit: u8, proof: Option<Proof> },
    /// 이미 분류된 공개 실패.
    Public(Failure),
}

type Res<T> = Result<T, Fail>;

fn cli(code: &str, exit: u8) -> Fail {
    Fail::Cli { code: code.into(), details: json!({}), exit, proof: None }
}

fn cli_with(code: &str, exit: u8, details: Value) -> Fail {
    Fail::Cli { code: code.into(), details, exit, proof: None }
}

/// 호스트·브로커 쪽 `SdkError`를 원본 `SdkClientError` 코드로 옮긴다.
fn client_error(error: SdkError) -> Fail {
    match error {
        SdkError::Rejected { code, .. } => cli(&code, 1),
        SdkError::Timeout => cli("timeout", 1),
        SdkError::Closed | SdkError::Uncertain(_) => Fail::Cli { code: "uncertain_after_send".into(), details: json!({}), exit: 1, proof: Some(Proof::Sent) },
        SdkError::Connect(_) | SdkError::Endpoint(_) | SdkError::Protocol(_) => cli("protocol_error", 1),
    }
}

/// 원본 `normalizeSessionFailure`.
fn normalize(error: Fail, context: &Context) -> Failure {
    match error {
        Fail::Public(failure) => sdk_failure::with_context(failure, context),
        Fail::Cli { code, details, exit, proof } => {
            let mut merged = context_details(context);
            if let (Some(base), Some(extra)) = (merged.as_object_mut(), details.as_object()) {
                for (k, v) in extra {
                    base.insert(k.clone(), v.clone());
                }
            }
            let code = if exit == 2 && code != "invalid_json" { "usage" } else { code.as_str() };
            sdk_failure::sdk_failure(code, Some(&merged), if exit == 2 { Some(Proof::PreEffect) } else { proof })
        }
    }
}

fn context_details(context: &Context) -> Value {
    let mut map = Map::new();
    if let Some(v) = &context.session_id {
        map.insert("sessionId".into(), json!(v));
    }
    if let Some(v) = &context.op_ref {
        map.insert("operationRef".into(), json!(v));
    }
    if let Some(v) = &context.idempotency_key {
        map.insert("idempotencyKey".into(), json!(v));
    }
    Value::Object(map)
}

/// 원본 `sdkPublicFailure(code, undefined, "pre-effect")`를 던지는 곳.
fn public(code: &str, proof: Proof) -> Fail {
    Fail::Public(sdk_failure::sdk_failure(code, None, Some(proof)))
}

/// 원본 `throwResponseFailure`: 응답이 `ok:false`면 `error{code,…}`의 참조와 `result`의 참조를 싣는 공개 실패.
fn throw_response_failure(response: &Value) -> Res<()> {
    if response.get("ok") != Some(&Value::Bool(false)) {
        return Ok(());
    }
    let failure = response.get("error").filter(|e| e.is_object());
    let code = failure.and_then(|f| f.get("code")).and_then(Value::as_str).unwrap_or("operation_failed");
    let mut base = sdk_failure::sdk_failure(code, failure, None);
    base.references.extend(sdk_failure::sdk_failure("operation_failed", response.get("result"), None).references);
    Err(Fail::Public(base))
}

/// 플래그와 호출 문맥.
struct Run<'a> {
    op: &'a Operation,
    agent_dir: PathBuf,
    attach_only: bool,
    timeout: Option<Duration>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl Run<'_> {
    fn request_timeout(&self) -> Duration {
        self.timeout.unwrap_or(REQUEST_TIMEOUT)
    }

    fn ensure_detailed(&self) -> Result<gjc_sdk::broker::BrokerDiscovery, Option<BrokerLockRefusalInfo>> {
        let mut options = EnsureOptions::new(&self.agent_dir);
        // 세대 정책 G1: 운영 agent-dir이거나 붙기만 하는 모드면 띄우지 않는다.
        let can_autostart = !self.attach_only && gjc_broker::guard_operational_dir(&self.agent_dir).is_ok();
        if can_autostart && let Ok(exe) = std::env::current_exe() {
            options = options.launcher(BrokerLauncher::gjc(exe));
        }
        let started_at_ms = now_ms();
        ensure_broker(&options).map_err(|_| {
            if can_autostart {
                sdk_failure::detect_broker_lock_refusal(&self.agent_dir, None, Some(started_at_ms))
            } else {
                None
            }
        })
    }

    fn ensure(&self) -> Res<gjc_sdk::broker::BrokerDiscovery> {
        self.ensure_detailed().map_err(|refusal| match refusal {
            Some(info) => Fail::Public(sdk_failure::broker_lock_refusal_failure(info, None)),
            None => cli("broker_unavailable", 1),
        })
    }

    fn broker(&self) -> Res<BrokerClient> {
        let discovery = self.ensure()?;
        BrokerClient::connect(&discovery, CONNECT_TIMEOUT).map_err(|_| cli("broker_unavailable", 1))
    }

    /// 세션 호스트에 붙는다(원본 `withRouter(agentDir, [sessionId], …)`의 시작). 못 붙으면 router의 `pre_send` 실패와 같게 `endpoint_stale`.
    fn session(&self, session_id: &str) -> Res<Client> {
        let mut broker = self.broker()?;
        let endpoint = broker.get_endpoint(session_id, &EndpointAuthority::default(), CONNECT_TIMEOUT);
        broker.close();
        let stale = || cli("endpoint_stale", 1);
        let endpoint = endpoint.map_err(|_| stale())?;
        Client::connect(&endpoint, &[], CONNECT_TIMEOUT).map_err(|_| stale())
    }

    fn require<'b>(&self, value: Option<&'b str>, flag: &str) -> Res<&'b str> {
        match value {
            Some(v) if !v.is_empty() => Ok(v),
            _ => Err(cli_with("usage", 2, json!({"flag": flag}))),
        }
    }
}

// ───────── 입력 ─────────

/// 원본 `SECRET_FIELD`: `gjc_sdk::protocol::is_secret_config_key`.
fn secret_name(key: &str) -> bool {
    is_secret_config_key(key)
}

pub(crate) fn contains_secret_field(value: &Value) -> bool {
    contains_secret_config_key(value)
}

/// 원본 `stripSecretFields`.
fn strip_secret_fields(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(strip_secret_fields).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(k, _)| !secret_name(k))
                .map(|(k, v)| (k.clone(), strip_secret_fields(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn parse_input(raw: &str, source: &str) -> Res<Map<String, Value>> {
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(cli_with("invalid_input", 2, json!({"message": format!("{source} must be a JSON object.")}))),
        Err(_) => Err(cli("invalid_json", 2)),
    }
}

fn unavailable_file() -> Fail {
    cli("input_file_unavailable", 2)
}

/// 원본 `readSecureJsonInputFile`: 0600 일반 파일을 한 기술자로 읽는다. 경로가 링크를 거치거나 읽는 동안 바뀌면 거절한다.
fn read_secure_json_input_file(file: &str) -> Res<String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let resolved = git::resolve(Path::new(file));
    if std::fs::canonicalize(&resolved).map_err(|_| unavailable_file())? != resolved {
        return Err(unavailable_file());
    }
    let ancestors = |path: &Path| -> Res<Vec<(PathBuf, u64, u64, u32)>> {
        let mut out = Vec::new();
        for ancestor in path.ancestors().skip(1) {
            let meta = std::fs::symlink_metadata(ancestor).map_err(|_| unavailable_file())?;
            if !meta.is_dir() {
                return Err(unavailable_file());
            }
            out.push((ancestor.to_path_buf(), meta.dev(), meta.ino(), meta.mode()));
        }
        Ok(out)
    };
    let before_ancestors = ancestors(&resolved)?;
    let mut handle = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(&resolved).map_err(|_| unavailable_file())?;
    let before = handle.metadata().map_err(|_| unavailable_file())?;
    // SAFETY: getuid는 인자 없는 단순 시스템 호출이다.
    let uid = unsafe { libc::getuid() };
    if !before.is_file() || before.mode() & 0o7777 != 0o600 || before.uid() != uid {
        return Err(cli("input_file_permissions", 2));
    }
    if before.len() > JSON_INPUT_FILE_MAX_BYTES {
        return Err(cli("usage", 2));
    }
    let mut bytes = Vec::with_capacity(before.len() as usize);
    handle.read_to_end(&mut bytes).map_err(|_| unavailable_file())?;
    let after = handle.metadata().map_err(|_| unavailable_file())?;
    let path_meta = std::fs::symlink_metadata(&resolved).map_err(|_| unavailable_file())?;
    let same = |a: &std::fs::Metadata, b: &std::fs::Metadata| {
        a.dev() == b.dev() && a.ino() == b.ino() && a.nlink() == b.nlink() && a.mode() == b.mode() && a.size() == b.size() && a.mtime() == b.mtime() && a.mtime_nsec() == b.mtime_nsec() && a.ctime() == b.ctime() && a.ctime_nsec() == b.ctime_nsec()
    };
    if bytes.len() as u64 != before.len() || !same(&before, &after) || !same(&before, &path_meta) || before_ancestors != ancestors(&resolved)? {
        return Err(unavailable_file());
    }
    String::from_utf8(bytes).map_err(|_| unavailable_file())
}

/// 원본 `inputFromArgs`.
fn input_from_args(op: &Operation) -> Res<Map<String, Value>> {
    if let Some(raw) = op.str("json-input") {
        let input = parse_input(raw, "--json-input")?;
        if contains_secret_field(&Value::Object(input.clone())) {
            return Err(cli("secret_field_forbidden", 2));
        }
        return Ok(input);
    }
    if let Some(file) = op.str("json-input-file") {
        return parse_input(&read_secure_json_input_file(file)?, "--json-input-file");
    }
    if op.has("json-input-stdin") {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text).map_err(|_| cli("invalid_json", 2))?;
        return parse_input(&text, "--json-input-stdin");
    }
    Ok(Map::new())
}

// ───────── 세션 행 ─────────

fn optional_string(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

fn safe_integer(value: Option<&Value>) -> Option<i64> {
    let v = value?;
    if let Some(i) = v.as_i64() {
        return (i.unsigned_abs() <= 9_007_199_254_740_991).then_some(i);
    }
    v.as_f64().filter(|f| f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_991.0).map(|f| f as i64)
}

/// 원본 `toSessionRowV1`(+ `withSpawnOwnerSelf`): 브로커 `session.list` 행을 자격 증명 없는 v2 행으로 옮긴다. 깨진 행이면 `None`.
fn to_session_row(value: &Value, viewer: Option<&str>) -> Option<Value> {
    let row = value.as_object()?;
    let session_id = optional_string(row.get("sessionId"))?;
    let locator = row.get("locator").and_then(Value::as_object);
    let cwd = optional_string(locator.and_then(|l| l.get("cwd")))?;
    let state_root = optional_string(locator.and_then(|l| l.get("stateRoot")))?;
    let worktree_root = match locator.and_then(|l| l.get("worktreeRoot")) {
        Some(Value::Null) => Value::Null,
        other => json!(optional_string(other)?),
    };
    let mut out = Map::new();
    out.insert("sessionId".into(), json!(session_id));
    out.insert("locator".into(), json!({"cwd": cwd, "worktreeRoot": worktree_root, "stateRoot": state_root}));
    out.insert("endpointGeneration".into(), json!(safe_integer(row.get("endpointGeneration")).unwrap_or(0)));
    out.insert("pid".into(), json!(safe_integer(row.get("pid")).unwrap_or(0)));
    out.insert("live".into(), json!(row.get("live") == Some(&Value::Bool(true))));
    out.insert("deleted".into(), json!(row.get("deleted") == Some(&Value::Bool(true))));
    out.insert("indexSeq".into(), json!(safe_integer(row.get("indexSeq")).unwrap_or(0)));
    if let Some(v) = optional_string(row.get("hostIncarnation")) {
        out.insert("hostIncarnation".into(), json!(v));
    }
    if row.get("terminalUncertain") == Some(&Value::Bool(true)) {
        out.insert("terminalUncertain".into(), json!(true));
    }
    if let Some(v) = optional_string(row.get("lifecycleRequestId")) {
        out.insert("lifecycleRequestId".into(), json!(v));
    }
    let finite = |v: Option<&Value>| v.filter(|n| n.is_number()).cloned();
    if let Some(v) = finite(row.get("endpointMtimeMs")) {
        out.insert("endpointMtimeMs".into(), v);
    }
    if let Some(activity) = row.get("activity").and_then(Value::as_object) {
        let state = activity.get("state").and_then(Value::as_str).filter(|s| *s == "active" || *s == "idle");
        if let (Some(state), Some(at)) = (state, finite(activity.get("at"))) {
            out.insert("activity".into(), json!({"state": state, "at": at}));
        }
    }
    if let Some(v) = finite(row.get("lastHeartbeatAt")) {
        out.insert("lastHeartbeatAt".into(), v);
    }
    if let Some(p) = row.get("identityProvenance").and_then(Value::as_str).filter(|p| *p == "composite" || *p == "legacy") {
        out.insert("identityProvenance".into(), json!(p));
    }
    if row.get("ambiguous") == Some(&Value::Bool(true)) {
        out.insert("ambiguous".into(), json!(true));
    }
    // 원본 `sessionOwnershipV1`: 마스터 역할과 오직 `masterSessionId`만 가진 `spawnedBy`.
    if row.get("masterRole").and_then(|r| r.get("role")).and_then(Value::as_str) == Some("master") {
        out.insert("role".into(), json!("master"));
    }
    if let Some(spawned) = row.get("spawnedBy").and_then(Value::as_object)
        && let Some(master) = optional_string(spawned.get("masterSessionId")).filter(|_| spawned.len() == 1)
    {
        let mut owner = json!({"masterSessionId": master});
        if let Some(viewer) = viewer.filter(|v| !v.is_empty()) {
            owner["self"] = json!(master == viewer);
        }
        out.insert("spawnedBy".into(), owner);
    }
    Some(Value::Object(out))
}

/// 원본 `paginatedSessionList`: `continuationCursor`를 따라 끝까지 읽고 쪽 결과를 하나로 합친다. 첫 응답 프레임에 합친 `result`를 끼워 돌려준다.
fn paginated_session_list(broker: &mut BrokerClient, input: &Map<String, Value>, timeout: Duration) -> Res<Value> {
    let mut seen: Vec<String> = Vec::new();
    if let Some(first) = input.get("cursor").and_then(Value::as_str).filter(|c| !c.is_empty()) {
        seen.push(first.to_string());
    }
    let mut cursor: Option<String> = None;
    let mut pages: Vec<(Value, Map<String, Value>)> = Vec::new();
    for _ in 0..MAX_SESSION_LIST_PAGES {
        let mut page_input = input.clone();
        if let Some(c) = &cursor {
            page_input.insert("cursor".into(), json!(c));
        }
        let (response, page) = single_session_list_page(broker, &page_input, timeout)?;
        let next = page.get("continuationCursor").cloned();
        pages.push((response, page));
        match next {
            None => return Ok(aggregate_pages(pages)),
            Some(Value::String(next)) if !seen.contains(&next) => {
                seen.push(next.clone());
                cursor = Some(next);
            }
            Some(_) => return Err(cli("protocol_error", 1)),
        }
    }
    Err(cli("protocol_error", 1))
}

pub(crate) fn aggregate_pages(pages: Vec<(Value, Map<String, Value>)>) -> Value {
    let mut aggregate = Map::new();
    let mut sessions: Vec<Value> = Vec::new();
    for (_, page) in &pages {
        for (key, value) in page {
            if key != "sessions" && key != "continuationCursor" {
                aggregate.insert(key.clone(), value.clone());
            }
        }
        sessions.extend(page.get("sessions").and_then(Value::as_array).cloned().unwrap_or_default());
    }
    aggregate.insert("sessions".into(), Value::Array(sessions));
    let mut first = pages.into_iter().next().map(|(r, _)| r).unwrap_or(Value::Null);
    if let Some(frame) = first.as_object_mut()
        && frame.contains_key("result")
    {
        frame.insert("result".into(), Value::Object(aggregate));
        return first;
    }
    Value::Object(aggregate)
}

/// 원본 `singleSessionListPage`: 한 쪽. 응답 프레임과 검사한 쪽(`result`)을 돌려준다.
fn single_session_list_page(broker: &mut BrokerClient, input: &Map<String, Value>, timeout: Duration) -> Res<(Value, Map<String, Value>)> {
    let response = broker.request_frame("session.list", Value::Object(input.clone()), None, timeout).map_err(client_error)?;
    if response.get("ok") == Some(&Value::Bool(false)) {
        let code = response.pointer("/error/code").and_then(Value::as_str).unwrap_or("broker_error");
        return Err(cli(code, 1));
    }
    let page = response.get("result").and_then(Value::as_object).filter(|p| p.get("sessions").is_some_and(Value::is_array)).cloned().ok_or_else(|| cli("protocol_error", 1))?;
    match page.get("continuationCursor") {
        None => {}
        Some(Value::String(c)) if !c.is_empty() => {}
        Some(_) => return Err(cli("protocol_error", 1)),
    }
    Ok((response, page))
}

struct Listing {
    index_seq: Option<Value>,
    warnings: Vec<Value>,
    sessions: Vec<Value>,
}

/// 원본 `sessionRows`.
fn session_rows(run: &Run, input: Map<String, Value>) -> Res<Listing> {
    let mut broker = run.broker()?;
    let response = paginated_session_list(&mut broker, &input, run.request_timeout());
    broker.close();
    let response = response?;
    let result = response.get("result").cloned().unwrap_or_else(|| response.clone());
    let viewer = std::env::var("GJC_MASTER_OWNER_SESSION_ID").ok();
    let rows = result.get("sessions").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut sessions = Vec::with_capacity(rows.len());
    for row in &rows {
        sessions.push(to_session_row(row, viewer.as_deref()).ok_or_else(|| cli("protocol_error", 1))?);
    }
    Ok(Listing {
        index_seq: result.get("indexSeq").filter(|v| v.is_number()).cloned(),
        warnings: result.get("warnings").and_then(Value::as_array).cloned().unwrap_or_default(),
        sessions,
    })
}

// ───────── list ─────────

struct WorkspaceIdentity {
    canonical_path: PathBuf,
    repo_root: Option<PathBuf>,
    common_dir: Option<PathBuf>,
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| git::resolve(path))
}

/// 원본 `workspaceIdentity`.
fn workspace_identity(target: &str, cache: &mut HashMap<PathBuf, (Option<PathBuf>, Option<PathBuf>)>) -> WorkspaceIdentity {
    let canonical_path = canonical(Path::new(target));
    if let Some((repo_root, common_dir)) = cache.get(&canonical_path) {
        return WorkspaceIdentity { canonical_path, repo_root: repo_root.clone(), common_dir: common_dir.clone() };
    }
    let is_dir = target != "unknown" && std::fs::metadata(target).is_ok_and(|m| m.is_dir());
    let (repo_root, common_dir) = match is_dir.then(|| git::resolve_repository(&canonical_path)).flatten() {
        Some(repo) => (Some(canonical(&repo.repo_root)), Some(canonical(&repo.common_dir))),
        None => (None, None),
    };
    cache.insert(canonical_path.clone(), (repo_root.clone(), common_dir.clone()));
    WorkspaceIdentity { canonical_path, repo_root, common_dir }
}

pub(crate) fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn run_list(run: &Run) -> Res<Value> {
    let scope = run.op.str("scope").unwrap_or("repo");
    let mut cache = HashMap::new();
    let cwd = std::env::current_dir().map(|p| path_text(&p)).unwrap_or_else(|_| ".".into());
    let selection = workspace_identity(run.op.str("repo").unwrap_or(&cwd), &mut cache);
    if scope != "cwd" && scope != "all" && selection.repo_root.is_none() {
        return Err(cli("not_a_repository", 1));
    }
    let mut descriptor = json!({"scope": scope, "path": path_text(&selection.canonical_path)});
    if let (Some(root), Some(common)) = (&selection.repo_root, &selection.common_dir) {
        descriptor["worktreeRoot"] = json!(path_text(root));
        descriptor["commonDir"] = json!(path_text(common));
    }
    let listing = session_rows(run, Map::new())?;
    // 원본 `filterSessionRowsByScope`.
    let mut warnings: Vec<Value> = Vec::new();
    let mut sessions: Vec<Value> = Vec::new();
    for row in &listing.sessions {
        if scope == "all" {
            sessions.push(row.clone());
            continue;
        }
        let row_cwd = row.pointer("/locator/cwd").and_then(Value::as_str).unwrap_or_default();
        let identity = workspace_identity(row_cwd, &mut cache);
        let keep = match scope {
            "cwd" => identity.canonical_path == selection.canonical_path,
            "worktree" => identity.repo_root.is_some() && identity.repo_root == selection.repo_root,
            _ => identity.common_dir.is_some() && identity.common_dir == selection.common_dir,
        };
        if keep {
            sessions.push(row.clone());
        } else if identity.repo_root.is_none() && identity.common_dir.is_none() {
            let id = row.get("sessionId").and_then(Value::as_str).unwrap_or_default();
            warnings.push(json!(format!("Session {id} workspace \"{row_cwd}\" is outside Git; excluded by scope {scope}.")));
        }
    }
    let mut result = Map::new();
    result.insert("version".into(), json!(SESSION_ROWS_VERSION));
    result.insert("source".into(), json!("broker"));
    result.insert("scope".into(), json!(scope));
    result.insert("selection".into(), descriptor);
    if let Some(seq) = listing.index_seq {
        result.insert("indexSeq".into(), seq);
    }
    result.insert("sessions".into(), Value::Array(sessions));
    result.insert("warnings".into(), Value::Array(listing.warnings.into_iter().chain(warnings).collect()));
    Ok(json!({"ok": true, "result": Value::Object(result)}))
}

fn find_row(listing: Listing, session_id: &str) -> Option<Value> {
    listing.sessions.into_iter().find(|row| row.get("sessionId").and_then(Value::as_str) == Some(session_id))
}

fn run_inspect(run: &Run, session_id: &str) -> Res<Value> {
    let mut input = Map::new();
    input.insert("resolveSessionId".into(), json!(session_id));
    let session = find_row(session_rows(run, input)?, session_id).ok_or_else(|| cli("session_unavailable", 1))?;
    Ok(json!({"ok": true, "result": {"version": SESSION_ROWS_VERSION, "source": "broker", "session": session}}))
}

// ───────── 제어·조회 ─────────

/// 원본 `createOperationRef`: 소문자 ULID.
fn create_operation_ref() -> String {
    const CROCKFORD: &[u8] = b"0123456789abcdefghjkmnpqrstvwxyz";
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let random = rand::random::<[u8; 10]>().iter().fold(0u128, |acc, b| (acc << 8) | u128::from(*b));
    let value = (now << 80) | random;
    (0..26)
        .map(|i| CROCKFORD.get(((value >> (125 - 5 * i)) & 0x1f) as usize).copied().unwrap_or(b'0') as char)
        .collect()
}

fn assert_client_ref(client_ref: &str) -> Res<()> {
    if client_ref.is_empty() || client_ref.encode_utf16().count() > CLIENT_REF_MAX {
        return Err(cli_with("invalid_input", 2, json!({})));
    }
    Ok(())
}

pub(crate) fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

pub(crate) fn has_usable_image(value: &Value) -> bool {
    let Some(image) = value.as_object() else { return false };
    image.get("data").and_then(Value::as_str).is_some_and(|d| !js_trim(d).is_empty()) && image.get("mimeType").is_none_or(|m| m.as_str().is_some_and(|s| !s.is_empty()))
}

pub(crate) fn has_valid_staged_images(value: Option<&Value>) -> bool {
    let Some(items) = value.and_then(Value::as_array) else { return false };
    if items.is_empty() || items.len() > 16 {
        return false;
    }
    let mut ids: Vec<&str> = Vec::new();
    items.iter().all(|item| {
        let Some(image) = item.as_object() else { return false };
        let Some(id) = image.get("id").and_then(Value::as_str).filter(|id| !js_trim(id).is_empty()) else { return false };
        if image.keys().any(|k| k != "id") || ids.contains(&id) {
            return false;
        }
        ids.push(id);
        true
    })
}

/// 원본 `validateRequiredPromptText("turn.prompt", …)`.
fn validate_prompt(input: &Map<String, Value>) -> Res<()> {
    let invalid = || cli("invalid_input", 2);
    if input.get("stagedImages").is_some() && (input.get("images").is_some() || !has_valid_staged_images(input.get("stagedImages"))) {
        return Err(invalid());
    }
    let usable_image = input.get("images").and_then(Value::as_array).is_some_and(|a| a.iter().any(has_usable_image)) || has_valid_staged_images(input.get("stagedImages"));
    match input.get("text").and_then(Value::as_str) {
        Some(text) if !js_trim(text).is_empty() || usable_image => Ok(()),
        _ => Err(invalid()),
    }
}

/// 원본 `validateAdapterControl`: 프롬프트 텍스트·`runtime.reload` 구성요소·`service_tier.set` 등급 검사.
fn validate_adapter_control(operation: &str, input: &Map<String, Value>, allow_ultrafast_tier: bool) -> Res<()> {
    match operation {
        "turn.prompt" => validate_prompt(input)?,
        "turn.steer" | "turn.follow_up" | "turn.abort_and_prompt" => {
            if !input.get("text").and_then(Value::as_str).is_some_and(|t| !js_trim(t).is_empty()) {
                return Err(cli("invalid_input", 2));
            }
        }
        "runtime.reload" => {
            const ALLOWED: &[&str] = &["config", "models", "skills", "extensions", "tools"];
            let valid = input.get("components").and_then(Value::as_array).is_some_and(|items| {
                items
                    .iter()
                    .all(|item| item.as_str().is_some_and(|s| ALLOWED.contains(&s)))
            });
            if !valid {
                return Err(cli("invalid_reload_component", 2));
            }
        }
        "service_tier.set" => {
            const TIERS: &[&str] = &[
                "none",
                "auto",
                "default",
                "flex",
                "scale",
                "priority",
                "ultrafast",
                "openai-only",
                "claude-only",
            ];
            let valid = input
                .get("tier")
                .and_then(Value::as_str)
                .is_some_and(|t| TIERS.contains(&t) && (allow_ultrafast_tier || t != "ultrafast"));
            if !valid {
                return Err(cli("invalid_input", 2));
            }
        }
        _ => {}
    }
    Ok(())
}

fn control_frame(run: &Run, client: &mut Client, operation: &str, input: Value, confirm: bool) -> Res<Value> {
    let key = run.op.str("idempotency-key").filter(|k| !k.is_empty());
    let response = client.control_frame(operation, input, key, confirm, run.request_timeout()).map_err(client_error)?;
    throw_response_failure(&response)?;
    Ok(response)
}

fn query_frame(client: &mut Client, query: &str, input: Value, cursor: Option<&str>, timeout: Duration) -> Res<Value> {
    let response = client.query_frame(query, input, cursor, timeout).map_err(client_error)?;
    throw_response_failure(&response)?;
    Ok(response)
}

fn result_object(response: &Value) -> Option<&Value> {
    response.get("result").filter(|r| r.is_object())
}

fn run_status(run: &Run, session_id: &str, op_ref: &str) -> Res<Value> {
    assert_client_ref(op_ref)?;
    let mut client = run.session(session_id)?;
    let response = query_frame(&mut client, "turn.result", json!({"kind": "prompt", "clientRef": op_ref}), None, run.request_timeout());
    client.close();
    let response = response?;
    let status = result_object(&response).cloned().unwrap_or_else(|| json!({}));
    let raw = status.get("status").and_then(Value::as_str).unwrap_or("unknown");
    let completed = raw == "terminal_ok" || raw == "failed";
    Ok(json!({"ok": true, "result": {"version": SESSION_ROWS_VERSION, "operationRef": op_ref, "status": status, "summary": {"completed": completed}}}))
}

/// 원본 `waitForTerminalStatus`: 끝난 상태가 되거나 기다림이 끝날 때까지 `turn.result`를 100 ms마다 묻는다. `(끝났나, 상태, 상세)`.
fn wait_for_terminal(client: &mut Client, client_ref: &str, window: Duration) -> Res<(bool, String, Value)> {
    let deadline = Instant::now() + window;
    let mut status = "unknown".to_string();
    let mut detail = json!({});
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1));
        let polled = query_frame(client, "turn.result", json!({"kind": "prompt", "clientRef": client_ref}), None, remaining);
        let response = match polled {
            Ok(response) => response,
            // 기다림 창이 닫혀서 난 시간 초과·불확실은 실패가 아니라 마지막 관측 상태를 가진 `wait_timeout`이다.
            Err(Fail::Cli { code, .. }) if Instant::now() >= deadline && (code == "timeout" || code == "uncertain_after_send") => return Ok((false, status, detail)),
            Err(Fail::Public(failure)) if Instant::now() >= deadline && matches!(failure.kind, Kind::Timeout | Kind::UncertainAfterSend) => return Ok((false, status, detail)),
            Err(other) => return Err(other),
        };
        let result = result_object(&response).cloned().unwrap_or_else(|| json!({}));
        status = result.get("status").and_then(Value::as_str).unwrap_or("unknown").to_string();
        detail = result.clone();
        if status == "terminal_ok" || status == "failed" {
            return Ok((true, status, result));
        }
        if Instant::now() >= deadline {
            return Ok((false, status, result));
        }
        std::thread::sleep(TAIL_STATUS_POLL);
    }
}

fn run_send(run: &Run, session_id: &str) -> Res<Value> {
    let input = input_from_args(run.op)?;
    let text = run.op.str("text");
    if text.is_some() && !input.is_empty() {
        return Err(cli("usage", 2));
    }
    let mut prompt: Map<String, Value> = match text {
        Some(t) => Map::from_iter([("text".to_string(), json!(t))]),
        None => input,
    };
    validate_prompt(&prompt)?;
    let input_ref = prompt.get("clientRef").and_then(Value::as_str).map(|r| js_trim(r).to_string());
    let given = run.op.str("op-ref").map(|r| js_trim(r).to_string());
    let client_ref = input_ref.clone().or_else(|| given.clone()).unwrap_or_else(create_operation_ref);
    if let (Some(given), Some(input_ref)) = (&given, &input_ref)
        && input_ref != js_trim(given)
    {
        return Err(cli("usage", 2));
    }
    assert_client_ref(&client_ref)?;
    if input_ref.is_none() {
        prompt.insert("clientRef".into(), json!(client_ref));
    }
    let mut accepted = false;
    let outcome = (|| -> Res<Value> {
        let mut client = run.session(session_id)?;
        let result = (|| -> Res<Value> {
            let response = control_frame(run, &mut client, "turn.prompt", Value::Object(prompt.clone()), false)?;
            accepted = true;
            let receipt = result_object(&response).cloned().unwrap_or_else(|| response.clone());
            let mut result = Map::new();
            result.insert("version".into(), json!(SESSION_ROWS_VERSION));
            result.insert("operationRef".into(), json!(client_ref));
            result.insert("status".into(), json!("accepted"));
            result.insert("receipt".into(), receipt);
            if run.op.has("wait") {
                let window = run.timeout.unwrap_or(Duration::from_millis(30_000));
                let (terminal, status, detail) = wait_for_terminal(&mut client, &client_ref, window)?;
                if !terminal {
                    return Err(cli_with("wait_timeout", 1, json!({"operationRef": client_ref, "status": status})));
                }
                result.insert("status".into(), json!(status));
                result.insert("statusDetail".into(), detail);
            }
            Ok(json!({"ok": true, "result": Value::Object(result)}))
        })();
        client.close();
        result
    })();
    outcome.map_err(|error| {
        let context = Context { session_id: Some(session_id.to_string()), op_ref: Some(client_ref.clone()), idempotency_key: run.op.str("idempotency-key").map(str::to_string) };
        let mut failure = normalize(error, &context);
        if accepted {
            failure.proof = Some(Proof::Accepted);
            if matches!(failure.kind, Kind::UncertainAfterSend | Kind::Timeout) {
                failure.kind = Kind::WaitTimeout;
            }
        } else if failure.kind == Kind::Busy {
            // turn.prompt는 턴이 도는 동안 거절되고 실행 전에 풀리므로 적용되지 않았음이 확실하다.
            failure.proof = Some(Proof::PreEffect);
        }
        Fail::Public(failure)
    })
}

const OPERATOR_ABORT_FIELDS: [&str; 3] = ["mode", "scope", "operator"];

/// 원본 `operatorAbortBrokerRequest`. `input`에 `operator`가 없으면 `None`.
fn operator_abort_request(session_id: &str, operation: &str, input: &Map<String, Value>, run: &Run) -> Res<Option<Value>> {
    if !input.contains_key("operator") {
        return Ok(None);
    }
    let invalid = || cli("invalid_input", 2);
    if operation != "turn.abort" || input.get("operator") != Some(&Value::Bool(true)) || input.get("mode").and_then(Value::as_str) != Some("terminal") {
        return Err(invalid());
    }
    if input.keys().any(|k| !OPERATOR_ABORT_FIELDS.contains(&k.as_str())) {
        return Err(invalid());
    }
    if input.get("scope").is_some_and(|scope| scope != "turn" && scope != "owned") {
        return Err(invalid());
    }
    if !run.op.has("confirm") || run.op.str("idempotency-key").is_none_or(str::is_empty) {
        return Err(invalid());
    }
    Ok(Some(json!({"sessionId": session_id, "operation": "turn.abort", "input": Value::Object(input.clone()), "confirm": true})))
}

fn run_raw_control(run: &Run, session_id: &str, operation: &str, input: Map<String, Value>) -> Res<Value> {
    validate_adapter_control(operation, &input, true)?;
    if let Some(request) = operator_abort_request(session_id, operation, &input, run)? {
        let key = run.op.str("idempotency-key").unwrap_or_default();
        let mut broker = run.broker()?;
        let response = broker.request_frame("session.control", request, Some(key), run.request_timeout());
        broker.close();
        let response = response.map_err(client_error)?;
        throw_response_failure(&response)?;
        return Ok(response);
    }
    let mut client = run.session(session_id)?;
    let response = control_frame(run, &mut client, operation, Value::Object(input), run.op.has("confirm"));
    client.close();
    response
}

fn run_raw_query(run: &Run, session_id: &str, operation: &str, input: Map<String, Value>) -> Res<Value> {
    let mut client = run.session(session_id)?;
    let response = query_frame(&mut client, operation, Value::Object(input), run.op.str("cursor"), run.request_timeout());
    client.close();
    response
}

// ───────── raw global ─────────

// ───────── 수명 주기(원본 `sdk/lifecycle/service.ts`의 `SessionLifecycleService`와 `session-cli.ts`의 `runRawGlobal` 수명 주기 갈래) ─────────

/// 원본 `SDK_SESSION_CLI_LIFECYCLE_ACTOR`.
const LIFECYCLE_ACTOR_NAMESPACE: &str = "sdk:session-cli";
const LIFECYCLE_ACTOR_ID: &str = "gjc-sdk-session-cli";
/// 원본 `CALLER_DEADLINE_SLACK_MS`.
const CALLER_DEADLINE_SLACK_MS: u64 = 1_000;

fn is_lifecycle_operation(operation: &str) -> bool {
    // 로컬 데몬 CLI는 생명주기 6연산에 더해 `session.revise`(G11)를 전역 경로로 노출한다.
    // `session.spawn`은 `sdk spawn` 전용이므로 raw global에서는 금지된다.
    operation == "session.revise"
        || (operation != "session.spawn" && is_session_lifecycle_mutation(operation))
}

/// 원본 `lifecycleMutationRequest`의 입력 검사.
fn check_lifecycle_input(operation: &str, input: &Map<String, Value>) -> Res<()> {
    if operation == "session.revise" {
        if normalize_sdk_revision_input(input).is_none() {
            return Err(cli("invalid_input", 2));
        }
        return Ok(());
    }
    let key = if operation == "session.create" || operation == "session.fork" { "cwd" } else { "sessionId" };
    match input.get(key).and_then(Value::as_str) {
        Some(v) if !v.is_empty() => Ok(()),
        _ => Err(cli("invalid_input", 2)),
    }
}

/// 원본 `validateSessionLifecycleMutationRequest`의 `sourceEntryId` 검사: `session.fork`에서만 허용되며 `null` 또는 제어문자 없는 1..=128자.
pub(crate) fn valid_source_entry_id(operation: &str, input: &Map<String, Value>) -> bool {
    let Some(value) = input.get("sourceEntryId") else { return true };
    if operation != "session.fork" {
        return false;
    }
    match value {
        Value::Null => true,
        Value::String(s) => {
            let utf16_len = s.encode_utf16().count();
            !s.is_empty()
                && utf16_len <= 128
                && !s.chars().any(|c| matches!(c as u32, 0x00..=0x1f | 0x7f))
        }
        _ => false,
    }
}

/// 원본 `validSessionCloseTarget`의 `ifIdle` 검사: 있으면 불리언이어야 한다.
pub(crate) fn valid_session_close_if_idle(input: &Map<String, Value>) -> bool {
    input.get("ifIdle").is_none_or(Value::is_boolean)
}

/// 원본 `revisionErrorCode`: 안전 식별자이면서 `target.body`를 노출하지 않는 오류 코드만 유지한다.
pub(crate) fn revision_error_code(code: &str, target: &Map<String, Value>) -> String {
    let valid_code = !code.is_empty()
        && code.len() <= 64
        && code.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
        && code
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    let leaks_body = target
        .get("body")
        .and_then(Value::as_str)
        .is_some_and(|body| !body.is_empty() && code.contains(body));
    if valid_code && !leaks_body {
        code.to_string()
    } else {
        "broker_error".to_string()
    }
}

/// 원본 `revisionResult`: `session.revise`(select/edit) 응답을 허용 필드와 고유 ID 규칙으로 엄격 검증한다.
pub(crate) fn revision_result(value: Option<&Value>, target: &Map<String, Value>) -> Option<Value> {
    let obj = value?.as_object()?;
    let expected_session_id = target.get("sessionId").and_then(Value::as_str)?;
    let expected_entry_id = target.get("entryId").and_then(Value::as_str)?;
    if target.get("action").and_then(Value::as_str) == Some("select") {
        const SELECT_FIELDS: &[&str] = &["sessionId", "selected", "entryId", "leafEntryId", "status"];
        if obj.keys().any(|k| !SELECT_FIELDS.contains(&k.as_str())) {
            return None;
        }
        let session_id = valid_revision_entry_id(obj.get("sessionId")?)?;
        let entry_id = valid_revision_entry_id(obj.get("entryId")?)?;
        let leaf_entry_id = valid_revision_entry_id(obj.get("leafEntryId")?)?;
        if session_id != expected_session_id
            || entry_id != expected_entry_id
            || leaf_entry_id == entry_id
            || obj.get("selected") != Some(&Value::Bool(true))
            || obj.get("status").and_then(Value::as_str) != Some("selected")
        {
            return None;
        }
        return Some(json!({
            "sessionId": session_id,
            "entryId": entry_id,
            "leafEntryId": leaf_entry_id,
            "selected": true,
            "status": "selected",
        }));
    }
    const EDIT_FIELDS: &[&str] = &[
        "sessionId",
        "revised",
        "entryId",
        "replacementEntryId",
        "assistantEntryId",
        "status",
    ];
    if obj.keys().any(|k| !EDIT_FIELDS.contains(&k.as_str())) {
        return None;
    }
    let session_id = obj.get("sessionId").and_then(Value::as_str)?;
    let entry_id = valid_revision_entry_id(obj.get("entryId")?)?;
    let replacement_entry_id = valid_revision_entry_id(obj.get("replacementEntryId")?)?;
    let assistant_entry_id = valid_revision_entry_id(obj.get("assistantEntryId")?)?;
    if session_id != expected_session_id
        || entry_id != expected_entry_id
        || obj.get("revised") != Some(&Value::Bool(true))
        || obj.get("status").and_then(Value::as_str) != Some("completed")
        || replacement_entry_id == entry_id
        || assistant_entry_id == entry_id
        || replacement_entry_id == assistant_entry_id
    {
        return None;
    }
    Some(json!({
        "sessionId": session_id,
        "revised": true,
        "entryId": entry_id,
        "replacementEntryId": replacement_entry_id,
        "assistantEntryId": assistant_entry_id,
        "status": "completed",
    }))
}

/// 원본 `deriveSessionLifecycleIdempotencyKey`: 호출자 정체를 브로커 입력에 드러내지 않는 안정적인 멱등성 열쇠.
fn derive_lifecycle_key(request_key: &str, operation: &str) -> String {
    derive_actor_lifecycle_key(LIFECYCLE_ACTOR_NAMESPACE, LIFECYCLE_ACTOR_ID, request_key, operation)
}

/// 행위자(namespace·id)를 받는 `deriveSessionLifecycleIdempotencyKey`. MCP 서버(`sdk:mcp`·`gjc-sdk-mcp`)도 쓴다.
pub(crate) fn derive_actor_lifecycle_key(namespace: &str, id: &str, request_key: &str, operation: &str) -> String {
    gjc_broker::ledger::sha256_hex(&gjc_broker::ledger::canonical_json(&json!({"actorNamespace": namespace, "actorId": id, "requestKey": request_key, "operation": operation})))
}

/// 원본 `certaintyForBrokerCode`.
pub(crate) fn certainty_for_broker_code(code: &str) -> &'static str {
    match code {
        "terminal_uncertain" | "legacy_lifecycle_ambiguous" => "uncertain",
        "cleanup_pending" => "cleanup_pending",
        "busy" | "unavailable" | "broker_restarting" | "readiness_timeout" | "startup_admission_timeout" => "retryable",
        _ => "terminal",
    }
}

/// 전송 단계에서 던져진 오류(원본 `SdkClientError`)의 코드와 `requestSent`.
pub(crate) fn thrown_code(error: &SdkError) -> (String, Option<bool>) {
    match error {
        SdkError::Rejected { code, .. } => (code.clone(), Some(false)),
        SdkError::Timeout => ("timeout".into(), Some(true)),
        SdkError::Closed | SdkError::Uncertain(_) => ("uncertain_after_send".into(), Some(true)),
        SdkError::Connect(_) | SdkError::Endpoint(_) | SdkError::Protocol(_) => ("protocol_error".into(), Some(false)),
    }
}

/// 원본 `certaintyForThrownError`.
pub(crate) fn certainty_for_thrown(code: &str, request_sent: Option<bool>) -> &'static str {
    const TRANSPORT: &[&str] = &["timeout", "connection_closed", "reconnect_exhausted", "uncertain_after_send", "unavailable", "protocol_error"];
    if code == "uncertain_after_send" {
        return "uncertain";
    }
    if code == "protocol_error" {
        return if request_sent == Some(false) { "retryable" } else { "uncertain" };
    }
    if !TRANSPORT.contains(&code) {
        return certainty_for_broker_code(code);
    }
    match request_sent {
        Some(false) => "retryable",
        Some(true) => "uncertain",
        None if code == "connection_closed" => "uncertain",
        None => "retryable",
    }
}

/// 원본 `lifecyclePublicFailure`: `sdk_failure::lifecycle_failure`에 위임한다.
fn lifecycle_public_failure(
    operation: &str,
    code: &str,
    certainty: &str,
    details: Option<&Value>,
    holder: Option<&SessionHolder>,
) -> Fail {
    Fail::Public(sdk_failure::lifecycle_failure(operation, code, certainty, details, holder))
}

pub(crate) fn valid_incarnation(value: Option<&Value>) -> bool {
    value.and_then(Value::as_str).is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

pub(crate) fn valid_generation(value: Option<&Value>) -> bool {
    value.and_then(Value::as_f64).is_some_and(|n| n.fract() == 0.0 && n > 0.0 && n <= 9_007_199_254_740_991.0)
}

/// 원본 `validateSessionReconcileUncertainTarget`.
pub(crate) fn valid_reconcile_target(target: &Map<String, Value>) -> bool {
    let bounded = |key: &str, max: usize| target.get(key).and_then(Value::as_str).is_some_and(|s| !s.is_empty() && s.chars().count() <= max && !s.chars().any(|c| (c as u32) < 0x20 || c as u32 == 0x7f));
    let absolute = |key: &str| target.get(key).and_then(Value::as_str).is_some_and(|s| Path::new(s).is_absolute());
    let id_ok = target.get("sessionId").and_then(Value::as_str).is_some_and(|s| {
        let b = s.as_bytes();
        b.len() <= 128
            && b.first().is_some_and(u8::is_ascii_alphanumeric)
            && b.get(1..)
                .is_some_and(|tail| tail.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-')))
    });
    let (Some(cwd), Some(root)) = (target.get("cwd").and_then(Value::as_str), target.get("stateRoot").and_then(Value::as_str)) else { return false };
    let default_root = Path::new(&js_resolve(cwd)).join(".gjc").join("state");
    bounded("sessionId", 256)
        && id_ok
        && bounded("cwd", 4096)
        && absolute("cwd")
        && bounded("stateRoot", 4096)
        && absolute("stateRoot")
        && Path::new(&js_resolve(root)) == default_root
        && valid_generation(target.get("endpointGeneration"))
        && target.get("endpointMtimeMs").and_then(Value::as_f64).is_some_and(|n| n.is_finite() && n > 0.0)
        && bounded("processIncarnation", 256)
        && bounded("hostIncarnation", 256)
        && bounded("lifecycleRequestId", 128)
        && target.get("lifecycleRequestId").and_then(Value::as_str).is_some_and(|s| s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')))
        && bounded("remoteCreateKey", 256)
}

/// Node `path.resolve`(링크를 따라가지 않는다).
pub(crate) fn js_resolve(path: &str) -> String {
    let base = if Path::new(path).is_absolute() { PathBuf::from(path) } else { std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(path) };
    let mut out = PathBuf::from("/");
    for part in base.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::Normal(name) => out.push(name),
            _ => {}
        }
    }
    path_text(&out)
}

/// 원본 `lifecycleRequestTimeoutMs`: 호출자가 줘야 하는 요청 마감. 시작 연산은 대기+준비 예산에 1초를 더한다.
pub(crate) fn lifecycle_request_timeout(operation: &str, input: &Map<String, Value>) -> Option<Duration> {
    let safe = |v: Option<&Value>| v.and_then(Value::as_f64).filter(|n| n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0).map(|n| n as i64);
    let valid_readiness = |n: i64| (4_000..=60_000).contains(&n);
    let tuple = ["receivedAt", "requestedReadinessTimeoutMs", "semanticReadyDeadlineAt", "terminationStartDeadlineAt", "lifecycleCleanupDeadlineAt"];
    let supplied = if tuple.iter().any(|k| input.contains_key(*k)) {
        if !tuple.iter().all(|k| safe(input.get(*k)).is_some()) {
            return None;
        }
        let readiness = safe(input.get("requestedReadinessTimeoutMs"))?;
        if !valid_readiness(readiness) {
            return None;
        }
        Some(readiness)
    } else {
        match input.get("readinessTimeoutMs") {
            None => None,
            Some(v) => Some(safe(Some(v)).filter(|n| valid_readiness(*n))?),
        }
    };
    if matches!(operation, "session.create" | "session.fork" | "session.resume") {
        // worktree 준비 예산은 이 구현이 worktree를 받지 않으므로 더하지 않는다.
        let readiness = supplied.unwrap_or(10_000) as u64;
        return Some(Duration::from_millis(readiness * 2 + CALLER_DEADLINE_SLACK_MS));
    }
    supplied.map(|s| Duration::from_millis(s as u64 + CALLER_DEADLINE_SLACK_MS))
}

/// 원본 `credentialFreeRecord`: endpoint·token·url을 지운다.
fn credential_free_record(value: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (key, nested) in value {
        if matches!(key.as_str(), "endpoint" | "token" | "url") {
            continue;
        }
        out.insert(
            key.clone(),
            match nested {
                Value::Object(o) => Value::Object(credential_free_record(o)),
                Value::Array(items) => Value::Array(items.iter().map(|i| i.as_object().map_or_else(|| i.clone(), |o| Value::Object(credential_free_record(o)))).collect()),
                other => other.clone(),
            },
        );
    }
    out
}

/// 원본 `sessionResult`: 공개 결과로 줄인다. 세션 id가 기대와 다르면 `None`.
pub(crate) fn lifecycle_session_result(value: Option<&Value>, expected_id: Option<&str>) -> Option<Value> {
    let record = credential_free_record(value?.as_object()?);
    let session_id = record.get("sessionId").and_then(Value::as_str)?;
    if expected_id.is_some_and(|e| e != session_id) {
        return None;
    }
    let mut result = Map::new();
    result.insert("sessionId".into(), json!(session_id));
    if valid_generation(record.get("endpointGeneration"))
        && valid_incarnation(record.get("endpointIncarnation"))
        && let (Some(generation), Some(inc)) = (record.get("endpointGeneration"), record.get("endpointIncarnation"))
    {
        result.insert("endpointGeneration".into(), generation.clone());
        result.insert("endpointIncarnation".into(), inc.clone());
    }
    if let Some(cwd) = record.get("cwd").and_then(Value::as_str) {
        result.insert("cwd".into(), json!(cwd));
    }
    if let Some(reused) = record.get("reused").and_then(Value::as_bool) {
        result.insert("reused".into(), json!(reused));
    }
    if let Some(note) = record.get("note").and_then(Value::as_str) {
        result.insert("note".into(), json!(note));
    }
    Some(Value::Object(result))
}

/// 원본 `reconcileUncertainResult`.
pub(crate) fn reconcile_session_result(value: Option<&Value>, target: &Map<String, Value>) -> Option<Value> {
    let value = value?.as_object()?;
    let same = |key: &str| value.get(key) == target.get(key);
    if !same("sessionId") || value.get("retired") != Some(&json!(true)) || value.get("ledgerState") != Some(&json!("terminal_error")) || value.get("indexType") != Some(&json!("session_closed")) {
        return None;
    }
    if !["stateRoot", "endpointGeneration", "endpointMtimeMs", "processIncarnation", "hostIncarnation", "lifecycleRequestId", "remoteCreateKey"].iter().all(|k| same(k)) {
        return None;
    }
    Some(json!({"sessionId": target.get("sessionId"), "endpointGeneration": target.get("endpointGeneration")}))
}

enum LifecycleTransportErr {
    LockRefusal(BrokerLockRefusalInfo),
    Transport(SdkError),
}

/// 브로커에 전역 요청 하나를 보내 응답 프레임을 돌려준다(원본 `AgentDirSessionLifecycleClient.global`).
fn lifecycle_global(
    run: &Run,
    operation: &str,
    input: &Map<String, Value>,
    key: Option<&str>,
    timeout: Option<Duration>,
) -> Result<Value, LifecycleTransportErr> {
    let discovery = match run.ensure_detailed() {
        Ok(d) => d,
        Err(Some(info)) => return Err(LifecycleTransportErr::LockRefusal(info)),
        Err(None) => {
            return Err(LifecycleTransportErr::Transport(SdkError::Connect(
                "SDK broker discovery is unavailable.".into(),
            )));
        }
    };
    let mut broker = BrokerClient::connect(&discovery, CONNECT_TIMEOUT).map_err(LifecycleTransportErr::Transport)?;
    let response = broker.request_frame(
        operation,
        Value::Object(input.clone()),
        key,
        timeout.unwrap_or_else(|| run.request_timeout()),
    );
    broker.close();
    response.map_err(LifecycleTransportErr::Transport)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BrokerErrorDetail {
    pub code: String,
    pub message: String,
    pub details: Option<Value>,
    pub holder: Option<SessionHolder>,
}

/// 브로커 실패 응답에서 `code`·`message`·`details`·`holder`를 구조화해 꺼낸다.
pub(crate) fn broker_error_detail(response: &Value) -> Option<BrokerErrorDetail> {
    if response.get("ok") != Some(&Value::Bool(false)) {
        return None;
    }
    let error = response.get("error")?.as_object()?;
    let code = error.get("code")?.as_str()?.to_string();
    let message = error.get("message")?.as_str()?.to_string();
    let details = error.get("details").filter(|d| d.is_object()).cloned();
    let holder = error
        .get("holder")
        .and_then(SessionHolder::from_value)
        .or_else(|| {
            details
                .as_ref()
                .and_then(|d| d.get("holder"))
                .and_then(SessionHolder::from_value)
        });
    Some(BrokerErrorDetail { code, message, details, holder })
}

pub(crate) fn broker_error_of(response: &Value) -> Option<(String, String)> {
    broker_error_detail(response).map(|d| (d.code, d.message))
}

/// 원본 `SessionLifecycleService.execute` + `lifecyclePublicFailure`: 변경 연산 하나를 보내고 공개 결과를 돌려준다.
fn run_lifecycle_mutation(run: &Run, operation: &str, input: &Map<String, Value>, request_key: &str) -> Res<Value> {
    check_lifecycle_input(operation, input)?;
    let terminal = |code: &str| lifecycle_public_failure(operation, code, "terminal", None, None);
    if operation == "session.revise"
        && (request_key.trim().is_empty()
            || request_key.chars().any(|c| matches!(c as u32, 0x00..=0x1f | 0x7f)))
    {
        return Err(terminal("invalid_request"));
    }
    if !valid_source_entry_id(operation, input) {
        return Err(terminal("invalid_input"));
    }
    if operation == "session.close" {
        if !valid_session_close_if_idle(input) {
            return Err(terminal("invalid_input"));
        }
        let (has_generation, has_incarnation) = (input.contains_key("endpointGeneration"), input.contains_key("endpointIncarnation"));
        if has_generation != has_incarnation
            || (has_generation
                && !(valid_generation(input.get("endpointGeneration"))
                    && valid_incarnation(input.get("endpointIncarnation"))))
        {
            return Err(terminal("invalid_input"));
        }
    }
    if operation == "session.reconcile_uncertain" && !valid_reconcile_target(input) {
        return Err(terminal("invalid_request"));
    }
    let mut target = if operation == "session.revise" {
        let normalized = normalize_sdk_revision_input(input).ok_or_else(|| terminal("invalid_input"))?;
        normalized
            .to_value()
            .as_object()
            .cloned()
            .ok_or_else(|| terminal("invalid_input"))?
    } else {
        input.clone()
    };
    if operation == "session.reconcile_uncertain"
        && let Some(cwd) = input.get("cwd").and_then(Value::as_str)
    {
        let cwd = js_resolve(cwd);
        target.insert("stateRoot".into(), json!(path_text(&Path::new(&cwd).join(".gjc").join("state"))));
        target.insert("cwd".into(), json!(cwd));
    }
    let key = derive_lifecycle_key(request_key, operation);
    let response = match lifecycle_global(run, operation, &target, Some(&key), lifecycle_request_timeout(operation, input)) {
        Ok(response) => response,
        Err(LifecycleTransportErr::LockRefusal(info)) => {
            return Err(Fail::Public(sdk_failure::broker_lock_refusal_failure(info, None)));
        }
        Err(LifecycleTransportErr::Transport(error)) => {
            let (raw_code, sent) = thrown_code(&error);
            let code = if operation == "session.revise" {
                revision_error_code(&raw_code, &target)
            } else {
                raw_code
            };
            return Err(lifecycle_public_failure(
                operation,
                &code,
                certainty_for_thrown(&code, sent),
                None,
                None,
            ));
        }
    };
    if let Some(detail) = broker_error_detail(&response) {
        let code = if operation == "session.revise" {
            revision_error_code(&detail.code, &target)
        } else {
            detail.code
        };
        return Err(lifecycle_public_failure(
            operation,
            &code,
            certainty_for_broker_code(&code),
            detail.details.as_ref(),
            detail.holder.as_ref(),
        ));
    }
    let uncertain = |code: &str| lifecycle_public_failure(operation, code, "uncertain", None, None);
    if response.get("ok") != Some(&Value::Bool(true)) {
        return Err(uncertain("malformed_response"));
    }
    if operation == "session.revise" {
        let parsed = revision_result(response.get("result"), &target).ok_or_else(|| uncertain("malformed_response"))?;
        return Ok(json!({"ok": true, "operation": operation, "result": parsed}));
    }
    let expected = matches!(operation, "session.resume" | "session.close" | "session.delete" | "session.reconcile_uncertain")
        .then(|| target.get("sessionId").and_then(Value::as_str))
        .flatten();
    let parsed = if operation == "session.reconcile_uncertain" {
        reconcile_session_result(response.get("result"), &target)
    } else {
        lifecycle_session_result(response.get("result"), expected)
    };
    let parsed = parsed.ok_or_else(|| uncertain("malformed_response"))?;
    Ok(json!({"ok": true, "operation": operation, "result": parsed}))
}

/// 원본 `SessionLifecycleService.lookup` + `sanitizedLookupOutcome`: 구조화된 결과를 그대로 돌려준다(공개 오류 봉투를 거치지 않는다).
fn run_lifecycle_lookup(run: &Run, request_key: &str, target: &Map<String, Value>) -> Res<Value> {
    let request = json!({"operation": "session.create", "requestKey": request_key});
    let failure = |status: &str, certainty: &str, code: &str, message: &str| {
        // 충돌은 브로커 메시지가 요청 열쇠·경로를 실을 수 있어 고정 문구로 바꾼다.
        let message = if code == "idempotency_conflict" {
            "The broker reported an idempotency conflict. Reconcile existing lifecycle state before deciding whether another request is safe."
        } else {
            message
        };
        json!({"ok": false, "operation": "session.lookup", "status": status, "request": request, "certainty": certainty, "error": {"code": code, "message": message}})
    };
    let key = derive_lifecycle_key(request_key, "session.create");
    let input = json!({"operation": "session.create", "target": target}).as_object().cloned().unwrap_or_default();
    let response = match lifecycle_global(run, "session.lookup", &input, Some(&key), None) {
        Ok(response) => response,
        Err(LifecycleTransportErr::LockRefusal(info)) => {
            return Err(Fail::Public(sdk_failure::broker_lock_refusal_failure(info, None)));
        }
        Err(LifecycleTransportErr::Transport(error)) => {
            let (code, sent) = thrown_code(&error);
            let mapped = lookup_status(&code);
            return Ok(if matches!(code.as_str(), "timeout" | "connection_closed" | "reconnect_exhausted" | "uncertain_after_send" | "unavailable" | "protocol_error") {
                failure("unavailable", certainty_for_thrown(&code, sent), &code, &error.to_string())
            } else {
                failure(mapped.0, mapped.1, &code, &error.to_string())
            });
        }
    };
    if let Some((code, message)) = broker_error_of(&response) {
        let mapped = lookup_status(&code);
        return Ok(failure(mapped.0, mapped.1, &code, &message));
    }
    if response.get("ok") != Some(&Value::Bool(true)) {
        return Ok(failure("uncertain", "uncertain", "malformed_response", "lifecycle broker returned a malformed lookup result"));
    }
    Ok(match lifecycle_session_result(response.get("result"), None) {
        Some(result) => json!({"ok": true, "operation": "session.lookup", "status": "found", "request": request, "result": result}),
        None => failure("uncertain", "uncertain", "malformed_response", "lifecycle broker returned a malformed session result"),
    })
}

/// 원본 `lookupStatusForError`.
fn lookup_status(code: &str) -> (&'static str, &'static str) {
    match code {
        "not_found" => ("not_found", "uncertain"),
        "idempotency_conflict" => ("conflict", "uncertain"),
        "lifecycle_pending" => ("pending", "uncertain"),
        "terminal_uncertain" => ("uncertain", "uncertain"),
        other => ("terminal", certainty_for_broker_code(other)),
    }
}

/// 원본 `sessionCloseRequestKey`: 기본 닫기 멱등성 키를 현재 세대·인카네이션(+ `:if-idle`)에 묶는다.
pub(crate) fn default_session_close_request_key(
    session_id: &str,
    endpoint_generation: u64,
    endpoint_incarnation: &str,
    if_idle: bool,
) -> String {
    let suffix = if if_idle { ":if-idle" } else { "" };
    format!("{LIFECYCLE_ACTOR_NAMESPACE}:session.close:{session_id}:{endpoint_generation}:{endpoint_incarnation}{suffix}")
}

/// 원본 `resolveCloseAuthority`: 브로커 `session.list` 원본 행에서 `(endpointGeneration, endpointIncarnation)`을 읽는다.
/// 세션 호스트에 붙지 않는다(호스트 유휴 정리 시계를 되돌리지 않기 위해서다).
fn resolve_close_authority(run: &Run, session_id: &str) -> Res<(u64, String)> {
    let mut input = Map::new();
    input.insert("resolveSessionId".into(), json!(session_id));
    let mut broker = run.broker()?;
    let response = paginated_session_list(&mut broker, &input, run.request_timeout());
    broker.close();
    let response = response?;
    let sessions = response
        .pointer("/result/sessions")
        .or_else(|| response.get("sessions"))
        .and_then(Value::as_array)
        .ok_or_else(|| cli("malformed_response", 1))?;
    let row = sessions
        .iter()
        .find(|candidate| candidate.get("sessionId").and_then(Value::as_str) == Some(session_id));
    let Some(row) = row else {
        return Err(Fail::Public(sdk_failure::sdk_failure(
            "not_found",
            Some(&json!({"sessionId": session_id})),
            Some(Proof::PreEffect),
        )));
    };
    if !valid_generation(row.get("endpointGeneration")) || !valid_incarnation(row.get("endpointIncarnation")) {
        return Err(Fail::Public(sdk_failure::sdk_failure(
            "session_unavailable",
            Some(&json!({"sessionId": session_id})),
            Some(Proof::PreSend),
        )));
    }
    let generation = safe_integer(row.get("endpointGeneration"))
        .and_then(|n| u64::try_from(n).ok())
        .ok_or_else(|| {
            Fail::Public(sdk_failure::sdk_failure(
                "session_unavailable",
                Some(&json!({"sessionId": session_id})),
                Some(Proof::PreSend),
            ))
        })?;
    let incarnation = row
        .get("endpointIncarnation")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            Fail::Public(sdk_failure::sdk_failure(
                "session_unavailable",
                Some(&json!({"sessionId": session_id})),
                Some(Proof::PreSend),
            ))
        })?
        .to_string();
    Ok((generation, incarnation))
}

fn run_close(run: &Run, session_id: &str) -> Res<Value> {
    let input = input_from_args(run.op)?;
    if input.get("sessionId").is_some_and(|v| v != session_id) {
        return Err(cli("invalid_input", 2));
    }
    if run.op.has("if-idle") && input.contains_key("ifIdle") && input.get("ifIdle") != Some(&Value::Bool(true)) {
        return Err(cli("invalid_input", 2));
    }
    if let Some((code, _)) = validate_adapter_secret_fields("session.close", &Value::Object(input.clone())) {
        return Err(cli(code, 2));
    }
    let has_explicit = input.contains_key("endpointGeneration") || input.contains_key("endpointIncarnation");
    let (generation, incarnation) = if has_explicit {
        if !valid_generation(input.get("endpointGeneration")) || !valid_incarnation(input.get("endpointIncarnation")) {
            return Err(cli("invalid_input", 2));
        }
        let generation = safe_integer(input.get("endpointGeneration"))
            .and_then(|n| u64::try_from(n).ok())
            .ok_or_else(|| cli("invalid_input", 2))?;
        let inc = input
            .get("endpointIncarnation")
            .and_then(Value::as_str)
            .ok_or_else(|| cli("invalid_input", 2))?
            .to_string();
        (generation, inc)
    } else {
        resolve_close_authority(run, session_id)?
    };
    let mut target = input;
    target.insert("sessionId".into(), json!(session_id));
    target.insert("endpointGeneration".into(), json!(generation));
    target.insert("endpointIncarnation".into(), json!(incarnation));
    if run.op.has("if-idle") {
        target.insert("ifIdle".into(), json!(true));
    }
    let if_idle = target.get("ifIdle") == Some(&Value::Bool(true));
    let request_key = run
        .op
        .str("idempotency-key")
        .filter(|k| !k.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| default_session_close_request_key(session_id, generation, &incarnation, if_idle));
    run_raw_global_with_key(run, "session.close", target, Some(&request_key))
}

fn run_raw_global(run: &Run, operation: &str, input: Map<String, Value>) -> Res<Value> {
    run_raw_global_with_key(run, operation, input, None)
}

fn run_raw_global_with_key(
    run: &Run,
    operation: &str,
    input: Map<String, Value>,
    key_override: Option<&str>,
) -> Res<Value> {
    if run.op.has("page") && operation != "session.list" {
        return Err(cli("usage", 2));
    }
    if operation == "session.list" {
        let mut page_input = input;
        if let Some(cursor) = run.op.str("cursor") {
            if page_input.get("cursor").is_some_and(|c| c != cursor) {
                return Err(cli("usage", 2));
            }
            page_input.insert("cursor".into(), json!(cursor));
        }
        if let Some(limit) = run.op.str("limit") {
            let limit: i64 = limit.parse().unwrap_or(0);
            if page_input.get("limit").is_some_and(|l| l.as_f64() != Some(limit as f64)) {
                return Err(cli("usage", 2));
            }
            page_input.insert("limit".into(), json!(limit));
        }
        let mut broker = run.broker()?;
        let timeout = run.request_timeout();
        let response = if run.op.has("page") {
            single_session_list_page(&mut broker, &page_input, timeout).map(|(response, _)| response)
        } else {
            paginated_session_list(&mut broker, &page_input, timeout)
        };
        broker.close();
        return response;
    }
    let request_key = key_override.or_else(|| run.op.str("idempotency-key")).filter(|k| !k.is_empty());
    if operation == "session.lookup" {
        let Some(request_key) = request_key else {
            return Err(cli("invalid_input", 2));
        };
        return run_lifecycle_lookup(run, request_key, &input);
    }
    if !is_lifecycle_operation(operation) {
        return Err(cli_with("unknown_operation", 1, json!({})));
    }
    let Some(request_key) = request_key else {
        return Err(cli("invalid_input", 2));
    };
    let session_id = input.get("sessionId").and_then(Value::as_str).map(str::to_string);
    let force_retire_stale = input.get("forceRetireStale") == Some(&Value::Bool(true));
    run_lifecycle_mutation(run, operation, &input, request_key).map_err(|error| {
        let mut failure = match error {
            Fail::Public(mut f) => {
                if operation == "session.close" && !force_retire_stale && f.kind == Kind::NotFound {
                    f.proof = Some(Proof::PreEffect);
                }
                if let Some(id) = session_id {
                    f.references.push(("sessionId", id));
                }
                f
            }
            other => {
                let ctx = Context {
                    session_id,
                    op_ref: None,
                    idempotency_key: Some(request_key.to_string()),
                };
                normalize(other, &ctx)
            }
        };
        // `sdk session raw global --op session.close`도 닫기 복구 안내를 받도록 표시한다(#7968).
        if operation == "session.close" {
            failure.session_close = true;
        }
        Fail::Public(failure)
    })
}

// ───────── tail ─────────

fn run_tail(run: &Run, session_id: &str) -> Res<Value> {
    if run.op.str("cursor").is_some() && run.op.str("after-transcript-id").is_none() {
        return Err(cli("usage", 2));
    }
    let mut input = Map::new();
    input.insert("resolveSessionId".into(), json!(session_id));
    let row = find_row(session_rows(run, input)?, session_id).ok_or_else(|| cli("session_unavailable", 1))?;
    if row.get("deleted") == Some(&Value::Bool(true)) {
        return Err(cli("session_deleted", 1));
    }
    let live = row.get("live") == Some(&Value::Bool(true)) && row.get("terminalUncertain") != Some(&json!(true));
    if live && run.op.str("after-transcript-id").is_some() && run.op.str("cursor").is_none() {
        return Err(cli("usage", 2));
    }
    eprintln!("gjcn: session tail is not available in this build (the retained transcript follow is not implemented); nothing was sent.");
    Err(Fail::Cli { code: "unavailable".into(), details: json!({}), exit: 1, proof: Some(Proof::PreSend) })
}

// ───────── 진입 ─────────

fn write_json(value: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(js_json(value, None).as_bytes());
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

fn emit(rendered: sdk_failure::Rendered) -> u8 {
    if !rendered.stdout.is_empty() {
        let _ = std::io::stdout().write_all(rendered.stdout.as_bytes());
    }
    if !rendered.stderr.is_empty() {
        let _ = std::io::stderr().write_all(rendered.stderr.as_bytes());
    }
    rendered.exit_code
}

fn command_vec(command: &[&str]) -> Vec<String> {
    command.iter().map(|s| s.to_string()).collect()
}

/// 원본 `runSdkSessionCli`의 본문. 성공이면 종료 코드(전역 연산이 `ok:false`를 돌려주면 1).
fn execute(op: &Operation) -> Res<u8> {
    let rest = op.command.get(2..).unwrap_or(&[]);
    let action = rest.first().copied();
    let flag_agent_dir = op.str("agent-dir").map(str::to_string);
    let agent_dir = crate::sdk_cmd::resolve_agent_dir(flag_agent_dir).ok_or_else(|| cli("operation_failed", 1))?;
    let attach_only = op.has("attach-only") || gjc_sdk::broker::attach_only();
    let timeout = op.str("timeout-ms").and_then(|v| v.parse::<u64>().ok()).map(Duration::from_millis);
    let run = Run { op, agent_dir, attach_only, timeout };
    let session_id = op.args.get("sessionId").map(String::as_str);
    let warn_repo_ignored = |exact: bool| {
        if exact && op.str("repo").is_some() {
            eprintln!("Warning: --repo is ignored for exact-session commands; the session ID selects the broker target.");
        }
    };
    match action {
        Some("list") => {
            write_json(&strip_secret_fields(&run_list(&run)?));
            Ok(0)
        }
        Some("inspect") => {
            write_json(&strip_secret_fields(&run_inspect(&run, run.require(session_id, "<sessionId>")?)?));
            warn_repo_ignored(true);
            Ok(0)
        }
        Some("send") => {
            write_json(&strip_secret_fields(&run_send(&run, run.require(session_id, "<sessionId>")?)?));
            warn_repo_ignored(true);
            Ok(0)
        }
        Some("status") => {
            let op_ref = op.args.get("opRef").map(String::as_str);
            write_json(&strip_secret_fields(&run_status(&run, run.require(session_id, "<sessionId>")?, run.require(op_ref, "<opRef>")?)?));
            warn_repo_ignored(true);
            Ok(0)
        }
        Some("tail") => {
            write_json(&strip_secret_fields(&run_tail(&run, run.require(session_id, "<sessionId>")?)?));
            Ok(0)
        }
        Some("close") => {
            let session_id = run.require(session_id, "<sessionId>")?;
            write_json(&strip_secret_fields(&run_close(&run, session_id)?));
            Ok(0)
        }
        Some("retire") => {
            let session_id = run.require(session_id, "<sessionId>")?;
            let mut input = input_from_args(op)?;
            if input.get("sessionId").is_some_and(|v| v != session_id) {
                return Err(cli("invalid_input", 2));
            }
            if let Some((code, _)) = validate_adapter_secret_fields("session.reconcile_uncertain", &Value::Object(input.clone())) {
                return Err(cli(code, 2));
            }
            input.insert("sessionId".into(), json!(session_id));
            write_json(&strip_secret_fields(&run_raw_global(&run, "session.reconcile_uncertain", input)?));
            Ok(0)
        }
        Some("raw") => {
            let kind = match rest.get(1).copied() {
                Some("control") => sdk_ops::Kind::Control,
                Some("query") => sdk_ops::Kind::Query,
                Some("global") => sdk_ops::Kind::Global,
                _ => return Err(cli("usage", 2)),
            };
            let operation = if kind == sdk_ops::Kind::Query { run.require(op.str("query"), "--query")? } else { run.require(op.str("op"), "--op")? };
            if kind == sdk_ops::Kind::Global && operation == "session.spawn" {
                return Err(public("adapter_operation_prohibited", Proof::PreEffect));
            }
            match sdk_ops::find(kind, operation) {
                None => return Err(public("unknown_operation", Proof::PreEffect)),
                Some(Disposition::Prohibited) => return Err(public("adapter_operation_prohibited", Proof::PreEffect)),
                Some(_) => {}
            }
            if operation == "session.get_endpoint" {
                return Err(public("endpoint_credential_forbidden", Proof::PreEffect));
            }
            let input = input_from_args(op)?;
            if let Some((code, _)) = validate_adapter_secret_fields(operation, &Value::Object(input.clone())) {
                return Err(cli(code, 2));
            }
            if kind == sdk_ops::Kind::Global {
                let result = run_raw_global(&run, operation, input)?;
                write_json(&strip_secret_fields(&result));
                return Ok(if result.get("ok") == Some(&Value::Bool(false)) { 1 } else { 0 });
            }
            let session_id = run.require(session_id, "<sessionId>")?;
            let response = if kind == sdk_ops::Kind::Control { run_raw_control(&run, session_id, operation, input)? } else { run_raw_query(&run, session_id, operation, input)? };
            write_json(&strip_secret_fields(&response));
            warn_repo_ignored(kind == sdk_ops::Kind::Query);
            Ok(0)
        }
        _ => Err(cli("usage", 2)),
    }
}

/// `gjcn sdk session …`이면 끝까지 실행해 종료 코드를 돌려준다. 도움말이나 다른 `sdk` 하위 명령이면 `None`(기존 경로).
pub fn run(argv: &[String]) -> Option<u8> {
    if argv.first().map(String::as_str) != Some("sdk") || argv.get(1).map(String::as_str) != Some("session") {
        return None;
    }
    let op = match sdk_scan::scan(argv.get(2..).unwrap_or(&[])) {
        Scan::Help => return None,
        Scan::Usage { command, json } => {
            let failure = Failure {
                kind: Kind::Usage,
                proof: Some(Proof::PreEffect),
                references: vec![],
                diagnostics: vec![],
                session_close: false,
            };
            return Some(emit(sdk_failure::render(&failure, &command_vec(&command), json, None)));
        }
        Scan::Operation(op) => op,
    };
    match execute(&op) {
        Ok(code) => Some(code),
        Err(error) => {
            let context = Context {
                session_id: op.args.get("sessionId").cloned(),
                op_ref: op.args.get("opRef").cloned().or_else(|| op.str("op-ref").map(str::to_string)),
                idempotency_key: op.str("idempotency-key").map(str::to_string),
            };
            let failure = normalize(error, &context);
            Some(emit(sdk_failure::render(&failure, &command_vec(&op.command), op.json, op.str("agent-dir"))))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_names_follow_the_original_pattern() {
        for name in ["token", "endpointToken", "Password", "client_secret", "api_key", "API-KEY", "apikey", "Authorization", "credentials"] {
            assert!(secret_name(name), "{name}");
        }
        for name in ["sessionId", "key", "turnId"] {
            assert!(!secret_name(name), "{name}");
        }
        let stripped = strip_secret_fields(&json!({"a": 1, "token": "x", "n": {"apiKey": 1, "ok": [{"password": 2, "v": 3}]}}));
        assert_eq!(stripped, json!({"a": 1, "n": {"ok": [{"v": 3}]}}));
    }

    #[test]
    fn operation_refs_are_26_lowercase_crockford_characters() {
        let a = create_operation_ref();
        assert_eq!(a.len(), 26);
        assert!(a.bytes().all(|b| b"0123456789abcdefghjkmnpqrstvwxyz".contains(&b)), "{a}");
        assert_ne!(a, create_operation_ref());
    }

    #[test]
    fn session_rows_project_like_the_original_row_dto() {
        let raw = json!({
            "sessionId": "s1", "locator": {"cwd": "/w", "worktreeRoot": null, "stateRoot": "/w/.gjc/state"},
            "endpointGeneration": 7, "pid": 42, "live": true, "indexSeq": 3, "terminalUncertain": false,
            "hostIncarnation": "linux:1", "endpointMtimeMs": 1.5, "endpointFileId": "x", "endpointIncarnation": "i",
            "activity": {"state": "idle", "at": 9}, "lastHeartbeatAt": 10, "identityProvenance": "composite", "ambiguous": false, "terminal": false,
            "masterRole": {"role": "master"}, "spawnedBy": {"masterSessionId": "m"},
        });
        let row = to_session_row(&raw, Some("m")).unwrap();
        assert_eq!(
            js_json(&row, None),
            r#"{"sessionId":"s1","locator":{"cwd":"/w","worktreeRoot":null,"stateRoot":"/w/.gjc/state"},"endpointGeneration":7,"pid":42,"live":true,"deleted":false,"indexSeq":3,"hostIncarnation":"linux:1","endpointMtimeMs":1.5,"activity":{"state":"idle","at":9},"lastHeartbeatAt":10,"identityProvenance":"composite","role":"master","spawnedBy":{"masterSessionId":"m","self":true}}"#
        );
        assert!(to_session_row(&json!({"sessionId": "s", "locator": {"cwd": "", "worktreeRoot": null, "stateRoot": "x"}}), None).is_none());
        assert!(to_session_row(&json!({"locator": {}}), None).is_none());
        // 소유자 외의 키가 있으면 spawnedBy를 싣지 않는다.
        let extra = to_session_row(&json!({"sessionId": "s", "locator": {"cwd": "/w", "worktreeRoot": "/w", "stateRoot": "/w/s"}, "spawnedBy": {"masterSessionId": "m", "x": 1}}), None).unwrap();
        assert!(extra.get("spawnedBy").is_none());
    }

    #[test]
    fn prompt_validation_requires_text_or_a_usable_image() {
        let map = |v: Value| v.as_object().unwrap().clone();
        assert!(validate_prompt(&map(json!({"text": "hi"}))).is_ok());
        assert!(validate_prompt(&map(json!({"text": "  "}))).is_err());
        assert!(validate_prompt(&map(json!({}))).is_err());
        assert!(validate_prompt(&map(json!({"text": "", "images": [{"data": "AA=="}]}))).is_ok());
        assert!(validate_prompt(&map(json!({"text": "x", "stagedImages": [{"id": "a"}], "images": []}))).is_err());
        assert!(validate_prompt(&map(json!({"text": "", "stagedImages": [{"id": "a"}]}))).is_ok());
        assert!(validate_prompt(&map(json!({"text": "x", "stagedImages": [{"id": "a"}, {"id": "a"}]}))).is_err());
    }

    #[test]
    fn response_failures_carry_references_from_error_and_result() {
        let response = json!({"ok": false, "error": {"code": "busy", "sessionId": "s"}, "result": {"turnId": "t"}});
        let Err(Fail::Public(failure)) = throw_response_failure(&response) else { panic!("실패여야 한다") };
        assert_eq!(failure.kind, Kind::Busy);
        assert_eq!(failure.references, vec![("sessionId", "s".to_string()), ("turnId", "t".to_string())]);
        assert!(throw_response_failure(&json!({"ok": true})).is_ok());
    }

    #[test]
    fn exit_two_errors_become_usage_except_invalid_json() {
        let ctx = Context { session_id: Some("s".into()), ..Default::default() };
        assert_eq!(normalize(cli("invalid_input", 2), &ctx).kind, Kind::Usage);
        assert_eq!(normalize(cli("invalid_json", 2), &ctx).kind, Kind::InvalidJson);
        let failure = normalize(cli("session_unavailable", 1), &ctx);
        assert_eq!(failure.kind, Kind::EndpointStale);
        assert_eq!(failure.references, vec![("sessionId", "s".to_string())]);
    }

    #[test]
    fn global_operation_gates_follow_the_registry() {
        assert_eq!(sdk_ops::find(sdk_ops::Kind::Global, "session.spawn"), Some(Disposition::Prohibited));
        assert_eq!(sdk_ops::find(sdk_ops::Kind::Global, "session.revise"), Some(Disposition::MachineOnly));
        assert_eq!(sdk_ops::find(sdk_ops::Kind::Control, "session.revise"), Some(Disposition::Prohibited));
        assert_eq!(sdk_ops::find(sdk_ops::Kind::Control, "bash.execute"), Some(Disposition::Prohibited));
        assert_eq!(sdk_ops::find(sdk_ops::Kind::Query, "turn.prompt_status"), Some(Disposition::GenericSafe));
        assert_eq!(sdk_ops::find(sdk_ops::Kind::Query, "Q01"), None);
    }

    #[test]
    fn session_close_default_key_and_if_idle_and_source_entry_id_validation() {
        let inc = "a".repeat(64);
        assert_eq!(
            default_session_close_request_key("s1", 7, &inc, false),
            format!("sdk:session-cli:session.close:s1:7:{inc}")
        );
        assert_eq!(
            default_session_close_request_key("s1", 7, &inc, true),
            format!("sdk:session-cli:session.close:s1:7:{inc}:if-idle")
        );
        assert!(valid_session_close_if_idle(json!({}).as_object().unwrap()));
        assert!(valid_session_close_if_idle(json!({"ifIdle": true}).as_object().unwrap()));
        assert!(valid_session_close_if_idle(json!({"ifIdle": false}).as_object().unwrap()));
        assert!(!valid_session_close_if_idle(json!({"ifIdle": "yes"}).as_object().unwrap()));

        assert!(valid_source_entry_id("session.fork", json!({"sourceEntryId": null}).as_object().unwrap()));
        assert!(valid_source_entry_id("session.fork", json!({"sourceEntryId": "entry-1"}).as_object().unwrap()));
        assert!(!valid_source_entry_id("session.fork", json!({"sourceEntryId": ""}).as_object().unwrap()));
        assert!(!valid_source_entry_id("session.fork", json!({"sourceEntryId": "bad\nid"}).as_object().unwrap()));
        assert!(!valid_source_entry_id("session.create", json!({"sourceEntryId": "entry-1"}).as_object().unwrap()));
    }

    #[test]
    fn session_revise_pre_execution_validation_and_result_checking() {
        assert!(is_lifecycle_operation("session.revise"));
        assert!(!is_lifecycle_operation("session.spawn"));
        assert_eq!(certainty_for_broker_code("busy"), "retryable");

        // Invalid revise input rejected before execution
        let bad = json!({"sessionId": "s1", "entryId": "e1", "action": "select", "body": "illegal"});
        assert!(check_lifecycle_input("session.revise", bad.as_object().unwrap()).is_err());

        // Valid select and edit inputs accepted
        let select_in = json!({"sessionId": "s1", "entryId": "e1", "action": "select"});
        assert!(check_lifecycle_input("session.revise", select_in.as_object().unwrap()).is_ok());
        let edit_in = json!({"sessionId": "s1", "entryId": "e1", "body": "updated prompt"});
        assert!(check_lifecycle_input("session.revise", edit_in.as_object().unwrap()).is_ok());

        // revision_error_code sanitizes body leaks & unsafe chars
        assert_eq!(revision_error_code("busy", edit_in.as_object().unwrap()), "busy");
        assert_eq!(
            revision_error_code("updated", json!({"body": "updated"}).as_object().unwrap()),
            "broker_error"
        );
        assert_eq!(revision_error_code("BAD-CODE", edit_in.as_object().unwrap()), "broker_error");

        // Select result validation
        let good_select = json!({
            "sessionId": "s1",
            "entryId": "e1",
            "leafEntryId": "e2",
            "selected": true,
            "status": "selected",
        });
        assert!(revision_result(Some(&good_select), select_in.as_object().unwrap()).is_some());
        let same_leaf = json!({
            "sessionId": "s1",
            "entryId": "e1",
            "leafEntryId": "e1",
            "selected": true,
            "status": "selected",
        });
        assert!(revision_result(Some(&same_leaf), select_in.as_object().unwrap()).is_none());

        // Edit result validation
        let good_edit = json!({
            "sessionId": "s1",
            "revised": true,
            "entryId": "e1",
            "replacementEntryId": "e2",
            "assistantEntryId": "e3",
            "status": "completed",
        });
        assert!(revision_result(Some(&good_edit), edit_in.as_object().unwrap()).is_some());
        let dup_edit = json!({
            "sessionId": "s1",
            "revised": true,
            "entryId": "e1",
            "replacementEntryId": "e2",
            "assistantEntryId": "e2",
            "status": "completed",
        });
        assert!(revision_result(Some(&dup_edit), edit_in.as_object().unwrap()).is_none());
    }

    #[test]
    fn broker_error_detail_extracts_details_and_holder() {
        let resp = json!({
            "ok": false,
            "error": {
                "code": "live_session",
                "message": "held",
                "details": {"closeDispatched": false},
                "holder": {"surface": "tui", "pid": 4321}
            }
        });
        let detail = broker_error_detail(&resp).unwrap();
        assert_eq!(detail.code, "live_session");
        assert_eq!(detail.details, Some(json!({"closeDispatched": false})));
        assert_eq!(detail.holder, Some(SessionHolder { surface: "tui".into(), pid: 4321 }));

        // Also supports holder nested under details
        let nested = json!({
            "ok": false,
            "error": {
                "code": "live_session",
                "message": "held",
                "details": {"holder": {"surface": "sdk-host", "pid": 99}}
            }
        });
        let nested_detail = broker_error_detail(&nested).unwrap();
        assert_eq!(
            nested_detail.holder,
            Some(SessionHolder { surface: "sdk-host".into(), pid: 99 })
        );
    }
}

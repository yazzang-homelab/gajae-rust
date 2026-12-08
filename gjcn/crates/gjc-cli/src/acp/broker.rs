//! ACP가 SDK 브로커에 말하는 길. 원본 `AcpAgent`는 목록·live attach·수명 주기를 모두 브로커로 처리한다
//! (`acp-agent.ts` `#brokerAdapter` 4602, `listSessions` 2077, `#scopedBrokerSession` 3597, `#resolveSavedSession` 4667,
//! `#launchSessionWithMcp` 6510). 브로커는 호스트 색인(`index.jsonl`)이 정본이라 이미 떠 있는 호스트(TUI·다른 ACP·앱이 띄운 것)를
//! 다시 띄우지 않고 그 endpoint에 붙는다.
//!
//! 블로킹 `gjc_sdk::broker::BrokerClient`를 `spawn_blocking`으로 부른다. 요청마다 연결을 새로 맺는다(`sdk_session.rs`와 같은 방식).

use super::{
    link::{Endpoint, HostError, host_error_from_object},
    rpc::RpcError,
};
use gjc_broker::lock_refusal::{
    BrokerLockRefusalCode, STARTUP_LOCK_REFUSED_REASON, broker_lock_refusal_api_message_with_cleanup,
};
use gjc_sdk::{
    SdkError,
    broker::{BrokerClient, BrokerLauncher, EndpointAuthority, EnsureOptions, connect_broker},
};
use gjc_session::Paths;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::File,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// 원본 `ACP_SESSION_READINESS_TIMEOUT_MS`(`acp-agent.ts` 155).
const READINESS_TIMEOUT_MS: u64 = 22_000;
/// 브로커 연결 한 번의 제한 시간.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// 일반 요청(목록·조회·닫기)의 제한 시간.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// 수명 주기 요청의 제한 시간. 호스트 준비 기다림(22초) 뒤에 브로커의 정리 여유가 붙는다(원본 클라이언트 예산 약 45초).
const LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(45);

/// 원본 `ACP_SESSION_PAGE_SIZE` (`modes/acp/session-history.ts`).
pub const ACP_SESSION_PAGE_SIZE: usize = 50;
/// 원본 `ACP_SESSION_LIST_CURSOR_TTL_MS` (15분).
pub const ACP_SESSION_LIST_CURSOR_TTL_MS: u64 = 15 * 60 * 1_000;
/// 원본 `ACP_SESSION_LIST_MAX_SNAPSHOTS`.
pub const ACP_SESSION_LIST_MAX_SNAPSHOTS: usize = 16;
/// 원본 `ACP_SESSION_TITLE_MAX_CHARS`.
const ACP_SESSION_TITLE_MAX_CHARS: usize = 120;

/// 브로커 요청의 실패.
#[derive(Debug)]
pub enum BrokerError {
    /// 브로커를 보장하지 못했거나 연결하지 못했다(운영 agent-dir에서는 Rust 브로커를 띄우지 않는다, 세대 정책 G1).
    Unavailable(String),
    /// 기존 `broker.lock` 때문에 브로커 시작이 거절됐다(`c2748818ea`, `96d5ccc0dd`, `e036c5c2f4`).
    /// 파일 경로와 stderr를 노출하지 않는 API 문구와 정리 미검증 여부를 보존한다.
    LockRefused {
        refusal_code: Option<BrokerLockRefusalCode>,
        cleanup_unverified: bool,
    },
    /// 브로커가 요청을 거절했거나 응답이 깨졌다.
    Failed(HostError),
}

impl BrokerError {
    pub fn into_host_error(self) -> HostError {
        match self {
            BrokerError::Unavailable(message) => HostError::new("unavailable", message),
            BrokerError::LockRefused { refusal_code, cleanup_unverified } => {
                HostError::new("broker_unavailable", lock_refusal_message(refusal_code, cleanup_unverified))
            }
            BrokerError::Failed(error) => error,
        }
    }
}

/// 잠금 거절 코드별 경로 비노출 API 문구 + 정리 미검증 꼬리(`96d5ccc0dd`, `e036c5c2f4`).
pub fn lock_refusal_message(refusal_code: Option<BrokerLockRefusalCode>, cleanup_unverified: bool) -> String {
    broker_lock_refusal_api_message_with_cleanup(refusal_code, cleanup_unverified)
}

fn now_epoch_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// 브로커 시작이 실패했을 때 `broker.startup-exit.json`·`broker.startup-failure.json`에서
/// 잠금 거절 코드(`refusalCode`/`lockRefusalCode`)와 정리 미검증 여부를 판별한다.
pub fn detect_lock_refusal(agent_dir: &Path, started_at_ms: u64, error_message: &str) -> Option<(Option<BrokerLockRefusalCode>, bool)> {
    let min_written_at = started_at_ms.saturating_sub(1_000);
    let mut lock_refused = false;
    let mut refusal_code: Option<BrokerLockRefusalCode> = None;
    let mut cleanup_unverified = error_message.contains("cleanup was not verified")
        || error_message.contains("cleanup failed")
        || error_message.contains("cleanup_uncertain");

    let exit_path = gjc_broker::discovery::startup_exit_record_path(agent_dir);
    if let Ok(raw) = std::fs::read_to_string(&exit_path)
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
        && val.get("writtenAt").and_then(Value::as_u64).is_some_and(|ts| ts >= min_written_at)
        && val.get("reason").and_then(Value::as_str) == Some(STARTUP_LOCK_REFUSED_REASON)
    {
        lock_refused = true;
        if let Some(code) = val.get("refusalCode").and_then(Value::as_str).and_then(BrokerLockRefusalCode::parse) {
            refusal_code = Some(code);
        }
    }

    let failure_path = gjc_broker::discovery::startup_failure_path(agent_dir);
    if let Ok(raw) = std::fs::read_to_string(&failure_path)
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
        && val.get("writtenAt").and_then(Value::as_u64).is_some_and(|ts| ts >= min_written_at)
    {
        if let Some(code) = val
            .get("lockRefusalCode")
            .or_else(|| val.get("refusalCode"))
            .and_then(Value::as_str)
            .and_then(BrokerLockRefusalCode::parse)
        {
            lock_refused = true;
            if refusal_code.is_none() {
                refusal_code = Some(code);
            }
        } else if val.get("reason").and_then(Value::as_str).is_some_and(|r| r.contains("Broker lock")) {
            lock_refused = true;
        }
        if val.get("cleanupUnverified") == Some(&Value::Bool(true)) {
            cleanup_unverified = true;
        }
    }

    lock_refused.then_some((refusal_code, cleanup_unverified))
}

fn host_error_of(error: SdkError) -> HostError {
    match error {
        SdkError::Rejected { code, message } => HostError::new(&code, message),
        SdkError::Uncertain(message) => HostError::new("terminal_uncertain", message),
        SdkError::Timeout => HostError::new("timeout", "The SDK broker did not answer in time."),
        other => HostError::new("unavailable", format!("{other:?}")),
    }
}

/// 브로커 응답 프레임(`broker_response`)에서 `result`를 꺼내거나 구조화된 `HostError`
/// (`details`·`holder`·`operatorMessage` 보존)를 돌려준다.
fn unwrap_broker_frame(frame: Value) -> Result<Value, HostError> {
    if frame.get("ok") == Some(&Value::Bool(true)) {
        return Ok(frame.get("result").cloned().unwrap_or(Value::Null));
    }
    Err(host_error_from_object(frame.get("error"), "SDK broker request failed."))
}

fn broker_request(client: &mut BrokerClient, operation: &str, input: Value, idempotency_key: Option<&str>, timeout: Duration) -> Result<Value, BrokerError> {
    let frame = client.request_frame(operation, input, idempotency_key, timeout).map_err(|e| BrokerError::Failed(host_error_of(e)))?;
    unwrap_broker_frame(frame).map_err(BrokerError::Failed)
}

/// 저장된 세션 경로 조회 결과(`d00a755926`: `savedSessionOmission.reason` 보존).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SavedSessionResolution {
    Found(String),
    Missing { omission_reason: Option<String> },
}

impl SavedSessionResolution {
    /// 원본 `SavedSessionUnavailableError.gone`: 사유가 없거나 `candidate_not_found`일 때만 영구 부재다.
    /// `scope_unavailable`·`candidate_scan_failed`·`candidate_invalid`·`candidate_ambiguous` 등은 일시적이다.
    pub fn is_gone(omission_reason: Option<&str>) -> bool {
        omission_reason.is_none() || omission_reason == Some("candidate_not_found")
    }
}

/// 한 agent-dir의 브로커.
#[derive(Clone)]
pub struct Broker {
    agent_dir: PathBuf,
}

/// 브로커가 만들거나 되살린 세션의 endpoint.
pub struct Launched {
    pub endpoint: Endpoint,
}

impl Broker {
    pub fn new(agent_dir: PathBuf) -> Broker {
        Broker { agent_dir }
    }

    fn options(&self) -> EnsureOptions {
        let mut options = EnsureOptions::new(&self.agent_dir);
        // 세대 정책 G1: 운영 agent-dir이거나 붙기만 하는 모드면 Rust 브로커를 띄우지 않는다(`sdk_session.rs`와 같다).
        if gjc_broker::guard_operational_dir(&self.agent_dir).is_ok()
            && let Ok(exe) = std::env::current_exe()
        {
            options = options.launcher(BrokerLauncher::gjc(exe));
        }
        options
    }

    /// 브로커에 붙어 `work`를 한 번 돌린다. 잠금 거절은 `LockRefused`, 일반 연결 실패는 `Unavailable`,
    /// `work`의 SDK/브로커 오류는 `Failed`.
    async fn with<T: Send + 'static>(&self, work: impl FnOnce(&mut BrokerClient) -> Result<T, BrokerError> + Send + 'static) -> Result<T, BrokerError> {
        let options = self.options();
        let has_launcher = options.launcher.is_some();
        let agent_dir = self.agent_dir.clone();
        tokio::task::spawn_blocking(move || {
            let started_at_ms = now_epoch_ms();
            let mut client = connect_broker(&options, CONNECT_TIMEOUT).map_err(|e| {
                let message = host_error_of(e).message;
                if has_launcher
                    && let Some((refusal_code, cleanup_unverified)) = detect_lock_refusal(&agent_dir, started_at_ms, &message)
                {
                    return BrokerError::LockRefused { refusal_code, cleanup_unverified };
                }
                BrokerError::Unavailable(format!("SDK broker is unavailable: {message}"))
            })?;
            let result = work(&mut client);
            client.close();
            result
        })
        .await
        .map_err(|e| BrokerError::Unavailable(format!("SDK broker task failed: {e}")))?
    }

    /// 브로커 색인의 세션 전체(`session.list`를 `continuationCursor`로 끝까지, 원본 `collectAcpSessionList`).
    pub async fn list(&self) -> Result<Vec<Value>, BrokerError> {
        self.with(|client| client.session_list_all(json!({}), REQUEST_TIMEOUT).map_err(|e| BrokerError::Failed(host_error_of(e)))).await
    }

    /// 저장된 기록의 경로(원본 `#resolveSavedSession`, `acp-agent.ts` 4667 + `d00a755926`):
    /// `session.list`에 `resolveSessionId`와 `cwd`를 보내 `savedSession`이 맞으면 `Found(path)`,
    /// 없으면 `savedSessionOmission.reason`과 함께 `Missing`을 돌려준다.
    pub async fn saved_path(&self, id: &str, cwd: &str) -> Result<SavedSessionResolution, BrokerError> {
        let input = json!({"resolveSessionId": id, "cwd": cwd});
        let id = id.to_string();
        let (_, aggregate) = self
            .with(move |client| client.session_list_collect(input, REQUEST_TIMEOUT).map_err(|e| BrokerError::Failed(host_error_of(e))))
            .await?;
        let found = aggregate
            .get("savedSession")
            .and_then(|saved| {
                (saved.get("id").and_then(Value::as_str) == Some(id.as_str()))
                    .then(|| saved.get("path").and_then(Value::as_str))
                    .flatten()
            })
            .map(str::to_string);
        match found {
            Some(path) => Ok(SavedSessionResolution::Found(path)),
            None => {
                let omission_reason = aggregate
                    .get("savedSessionOmission")
                    .and_then(|o| o.get("reason"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                Ok(SavedSessionResolution::Missing { omission_reason })
            }
        }
    }

    /// 살아 있는 호스트의 endpoint. `row`는 `session.list` 행이라 endpoint 신원(세대·incarnation)을 싣는다.
    pub async fn endpoint(&self, id: &str, row: &Value) -> Result<Endpoint, BrokerError> {
        let authority = EndpointAuthority::from_row(row);
        let generation = authority.generation;
        let id_owned = id.to_string();
        let mut input = json!({"sessionId": id});
        if let Some(obj) = input.as_object_mut() {
            if let Some(g) = authority.generation {
                obj.insert("endpointGeneration".into(), json!(g));
            }
            if let Some(i) = &authority.incarnation {
                obj.insert("endpointIncarnation".into(), json!(i));
            }
        }
        let raw = self.with(move |client| broker_request(client, "session.get_endpoint", input, None, CONNECT_TIMEOUT)).await?;
        let ep = gjc_sdk::Endpoint::from_value(&raw).map_err(|e| BrokerError::Failed(host_error_of(e)))?;
        if ep.session_id != id_owned {
            return Err(BrokerError::Failed(HostError::new("protocol_error", format!("Broker returned endpoint for another session: {}", ep.session_id))));
        }
        Ok(Endpoint { session_id: ep.session_id, url: ep.url, token: ep.token, pid: ep.pid, generation })
    }

    /// `session.create`·`session.resume`·`session.fork`로 호스트를 띄우거나 되돌려 받고 endpoint를 얻는다(원본 `#launchSessionWithMcp` 뒤 `#attach`).
    pub async fn launch(&self, operation: &'static str, mut input: Value) -> Result<Launched, BrokerError> {
        input["readinessTimeoutMs"] = json!(READINESS_TIMEOUT_MS);
        let key = uuid::Uuid::new_v4().to_string();
        self.with(move |client| {
            let result = broker_request(client, operation, input, Some(&key), LIFECYCLE_TIMEOUT)?;
            let id = result
                .get("sessionId")
                .and_then(Value::as_str)
                .ok_or_else(|| BrokerError::Failed(HostError::new("protocol_error", "SDK lifecycle response omitted a session id.")))?
                .to_string();
            let authority = EndpointAuthority::from_row(&result);
            let generation = authority.generation;
            let mut ep_input = json!({"sessionId": id});
            if let Some(obj) = ep_input.as_object_mut() {
                if let Some(g) = authority.generation {
                    obj.insert("endpointGeneration".into(), json!(g));
                }
                if let Some(i) = &authority.incarnation {
                    obj.insert("endpointIncarnation".into(), json!(i));
                }
            }
            let raw_ep = broker_request(client, "session.get_endpoint", ep_input, None, CONNECT_TIMEOUT)?;
            let ep = gjc_sdk::Endpoint::from_value(&raw_ep).map_err(|e| BrokerError::Failed(host_error_of(e)))?;
            if ep.session_id != id {
                return Err(BrokerError::Failed(HostError::new("protocol_error", format!("Broker returned endpoint for another session: {}", ep.session_id))));
            }
            Ok(Launched { endpoint: Endpoint { session_id: ep.session_id, url: ep.url, token: ep.token, pid: ep.pid, generation } })
        })
        .await
    }

    /// 세션 호스트를 닫는다(원본 `#teardownSession`의 `session.close`).
    pub async fn close(&self, id: &str) -> Result<(), BrokerError> {
        let (input, key) = (json!({"sessionId": id}), uuid::Uuid::new_v4().to_string());
        self.with(move |client| broker_request(client, "session.close", input, Some(&key), LIFECYCLE_TIMEOUT).map(|_| ())).await
    }

    /// 저장된 세션을 지운다(원본 `deleteSession`의 `session.delete`).
    pub async fn delete(&self, id: &str, path: &str, cwd: &str) -> Result<(), BrokerError> {
        let (input, key) = (json!({"sessionId": id, "sessionPath": path, "cwd": cwd, "target": {"path": cwd}}), uuid::Uuid::new_v4().to_string());
        self.with(move |client| broker_request(client, "session.delete", input, Some(&key), LIFECYCLE_TIMEOUT).map(|_| ())).await
    }
}

/// 원본 `canonicalSessionCwd`·`resolveEquivalentPath`: 실제 경로로 푼다. 없는 경로면 절대 경로 그대로.
pub fn canonical_cwd(cwd: &str) -> String {
    std::fs::canonicalize(cwd).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| cwd.to_string())
}

// ───────────── #7728 저장 이력 병합·스냅숏 커서 (`modes/acp/session-history.ts`) ─────────────

/// 이 ACP 연결이 관찰한 실시간 메타데이터(제목·갱신 시각).
#[derive(Debug, Clone, Default)]
pub struct SessionMetadata {
    pub title: Option<String>,
    pub updated_at: Option<String>,
}

/// 브로커 색인 행에서 이력 목록에 필요한 칸만 추린 것(`AcpIndexedSessionRow`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedSessionRow {
    pub session_id: String,
    pub cwd: String,
    pub title: Option<String>,
    pub activity_ms: Option<i64>,
}

/// 읽기 전용으로 훑은 저장 기록 행(`AcpSavedTranscriptRow`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedTranscriptRow {
    pub session_id: String,
    pub cwd: String,
    pub path: PathBuf,
    pub title: Option<String>,
    pub mtime_ms: i64,
}

/// 병합·정렬된 이력 한 행(`AcpSessionHistoryRow`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHistoryRow {
    pub session_id: String,
    pub cwd: String,
    pub title: Option<String>,
    pub activity_ms: Option<i64>,
    pub transcript_path: Option<PathBuf>,
}

fn parse_iso_ms(text: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(text).ok().map(|dt| dt.timestamp_millis())
}

fn system_time_ms(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_millis()).unwrap_or(i64::MAX),
        Err(e) => -(i64::try_from(e.duration().as_millis()).unwrap_or(i64::MAX)),
    }
}

fn format_iso_ms(ms: i64) -> Option<String> {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms).map(|t| t.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}

/// 원본 `acpIndexedSessionRows`: 브로커 색인 행과 라이브 메타데이터를 합쳐 활동 시각을 구한다.
pub fn indexed_session_rows(listed: &[Value], live_metadata: &HashMap<String, SessionMetadata>) -> Vec<IndexedSessionRow> {
    let mut rows = Vec::new();
    for item in listed {
        let (Some(session_id), Some(row_cwd)) = (item.get("sessionId").and_then(Value::as_str), item.pointer("/locator/cwd").and_then(Value::as_str)) else {
            continue;
        };
        let meta = live_metadata.get(session_id);
        let mut activity_ms: Option<i64> = None;
        let candidates = [
            meta.and_then(|m| m.updated_at.as_deref()).and_then(parse_iso_ms),
            item.get("updatedAt").and_then(Value::as_str).and_then(parse_iso_ms),
            item.get("endpointMtimeMs").and_then(Value::as_f64).filter(|m| m.is_finite()).map(|m| m as i64),
        ];
        for candidate in candidates.into_iter().flatten() {
            activity_ms = Some(activity_ms.map_or(candidate, |prev| prev.max(candidate)));
        }
        let title = item.get("title").and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_string);
        rows.push(IndexedSessionRow { session_id: session_id.to_string(), cwd: row_cwd.to_string(), title, activity_ms });
    }
    rows
}

/// 읽기 전용으로 저장된 세션 기록을 훑는다(원본 `listAcpSavedTranscripts` + `resolvableTranscripts`).
/// 같은 작업 폴더 범위 안에서 id가 겹치는(애매한) 후보는 브로커 `resolveSessionId`와 똑같이 제외한다.
pub fn list_saved_transcripts(paths: &Paths, cwd: Option<&str>, canonical_cwd_opt: Option<&str>) -> Vec<SavedTranscriptRow> {
    if let Some(raw_cwd) = cwd {
        let scoped_cwd = canonical_cwd_opt.map(str::to_string).unwrap_or_else(|| canonical_cwd(raw_cwd));
        let infos = gjc_session::session::list(paths, Path::new(raw_cwd));
        return filter_unique_scope_transcripts(infos, Some(&scoped_cwd));
    }
    let infos = gjc_session::session::list_all(paths);
    let mut by_scope: HashMap<String, Vec<gjc_session::session::SessionInfo>> = HashMap::new();
    for info in infos {
        let Some(raw) = info.cwd.as_deref().filter(|c| !c.is_empty()) else { continue };
        let scope_cwd = canonical_cwd(raw);
        by_scope.entry(scope_cwd).or_default().push(info);
    }
    let mut out = Vec::new();
    for (scope_cwd, group) in by_scope {
        out.extend(filter_unique_scope_transcripts(group, Some(&scope_cwd)));
    }
    out
}

fn filter_unique_scope_transcripts(infos: Vec<gjc_session::session::SessionInfo>, scope_cwd: Option<&str>) -> Vec<SavedTranscriptRow> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for info in &infos {
        if !info.id.is_empty() {
            *counts.entry(info.id.clone()).or_insert(0) += 1;
        }
    }
    infos
        .into_iter()
        .filter(|info| !info.id.is_empty() && counts.get(&info.id) == Some(&1))
        .filter_map(|info| {
            let cwd = scope_cwd.map(str::to_string).or_else(|| info.cwd.as_deref().map(canonical_cwd))?;
            Some(SavedTranscriptRow {
                session_id: info.id,
                cwd,
                path: info.path,
                title: info.title.filter(|t| !t.is_empty()),
                mtime_ms: system_time_ms(info.modified),
            })
        })
        .collect()
}

/// 원본 `mergeAcpSessionHistory`: 브로커 색인 행과 저장 기록을 세션 id별로 합친다.
/// 색인 행을 우선하고, `indexed_ids`에 있으나 현재 cwd 범위 밖인 세션은 다른 cwd 기록으로 되살리지 않는다.
/// 정렬은 활동 시각 내림차순(활동 시각 없음은 뒤), 동률은 `session_id` 오름차순이다.
pub fn merge_session_history(
    indexed: &[IndexedSessionRow],
    indexed_ids: &HashSet<String>,
    transcripts: &[SavedTranscriptRow],
) -> Vec<SessionHistoryRow> {
    let mut rows: HashMap<String, SessionHistoryRow> = HashMap::new();
    for row in indexed {
        rows.entry(row.session_id.clone()).or_insert_with(|| SessionHistoryRow {
            session_id: row.session_id.clone(),
            cwd: row.cwd.clone(),
            title: row.title.clone(),
            activity_ms: row.activity_ms,
            transcript_path: None,
        });
    }
    let mut by_id: HashMap<&str, Vec<&SavedTranscriptRow>> = HashMap::new();
    for transcript in transcripts {
        by_id.entry(transcript.session_id.as_str()).or_default().push(transcript);
    }
    for (session_id, group) in by_id {
        if let Some(indexed_row) = rows.get_mut(session_id) {
            let newest = group
                .into_iter()
                .filter(|t| t.cwd == indexed_row.cwd)
                .max_by_key(|t| t.mtime_ms);
            if let Some(newest) = newest {
                indexed_row.transcript_path = Some(newest.path.clone());
                indexed_row.activity_ms = Some(indexed_row.activity_ms.map_or(newest.mtime_ms, |prev| prev.max(newest.mtime_ms)));
            }
            continue;
        }
        if indexed_ids.contains(session_id) {
            continue;
        }
        let Some(newest) = group.into_iter().max_by_key(|t| t.mtime_ms) else { continue };
        rows.insert(
            session_id.to_string(),
            SessionHistoryRow {
                session_id: session_id.to_string(),
                cwd: newest.cwd.clone(),
                title: newest.title.clone(),
                activity_ms: Some(newest.mtime_ms),
                transcript_path: Some(newest.path.clone()),
            },
        );
    }
    let mut merged: Vec<SessionHistoryRow> = rows.into_values().collect();
    merged.sort_by(|left, right| match (left.activity_ms, right.activity_ms) {
        (Some(l), Some(r)) if l != r => r.cmp(&l),
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        _ => left.session_id.cmp(&right.session_id),
    });
    merged
}

fn one_line_title(text: &str) -> Option<String> {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return None;
    }
    let mut chars = line.chars();
    let prefix: String = chars.by_ref().take(ACP_SESSION_TITLE_MAX_CHARS - 1).collect();
    match chars.next() {
        None => Some(line),
        Some(last) if chars.next().is_none() => Some(format!("{prefix}{last}")),
        Some(_) => Some(format!("{prefix}…")),
    }
}

/// 제목이 비어 있는 페이지 행에 대해 저장 기록 파일에서 헤더 패치 제목 또는 첫 사용자 메시지를 읽기 전용으로 꺼낸다.
fn read_transcript_title_read_only(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);
    let mut lines = reader.lines();
    let header_line = lines.next()?.ok()?;
    let header: Value = serde_json::from_str(&header_line).ok()?;
    let overlay = gjc_session::session::list_header_overlay(path, &header);
    if let Some(title) = overlay.title.as_deref().and_then(one_line_title) {
        return Some(title);
    }
    if let Some(title) = header.get("title").and_then(Value::as_str).and_then(one_line_title) {
        return Some(title);
    }
    for line in lines.take(256).flatten() {
        let Ok(rec) = serde_json::from_str::<Value>(&line) else { continue };
        if rec.get("type").and_then(Value::as_str) == Some("header_patch")
            && let Some(title) = rec.pointer("/patch/title").and_then(Value::as_str).and_then(one_line_title)
        {
            return Some(title);
        }
        if rec.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(msg) = rec.get("message") else { continue };
        if msg.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        if let Some(text) = msg.get("content").and_then(Value::as_str).and_then(one_line_title) {
            return Some(text);
        }
        if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
            let joined = blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(" ");
            if let Some(text) = one_line_title(&joined) {
                return Some(text);
            }
        }
    }
    None
}

/// 원본 `acpSessionInfos`: 페이지 행을 ACP `SessionInfo` JSON 배열로 렌더링한다.
pub fn render_session_infos(rows: &[SessionHistoryRow], live_metadata: &HashMap<String, SessionMetadata>) -> Vec<Value> {
    rows.iter()
        .map(|row| {
            let live_title = live_metadata.get(&row.session_id).and_then(|m| m.title.as_deref()).filter(|t| !t.is_empty()).map(str::to_string);
            let title = live_title
                .or_else(|| row.title.as_deref().and_then(one_line_title))
                .or_else(|| row.transcript_path.as_deref().and_then(read_transcript_title_read_only))
                .unwrap_or_else(|| row.session_id.clone());
            let mut info = json!({"sessionId": row.session_id, "cwd": row.cwd, "title": title});
            if let Some(updated) = row.activity_ms.and_then(format_iso_ms) {
                info["updatedAt"] = json!(updated);
            }
            info
        })
        .collect()
}

struct SessionListSnapshot {
    token: String,
    cwd: Option<String>,
    rows: Vec<SessionHistoryRow>,
    expires_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionListPage {
    pub rows: Vec<SessionHistoryRow>,
    pub next_cursor: Option<String>,
}

/// 원본 `AcpSessionListCursors`: 순회별 불변 스냅숏 위의 불투명 커서(`<uuid>.<offset>`).
pub struct SessionListCursors {
    snapshots: VecDeque<SessionListSnapshot>,
}

impl Default for SessionListCursors {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionListCursors {
    pub fn new() -> Self {
        Self { snapshots: VecDeque::new() }
    }

    pub fn start(&mut self, cwd: Option<String>, rows: Vec<SessionHistoryRow>) -> SessionListPage {
        self.start_at(cwd, rows, now_epoch_ms())
    }

    pub fn start_at(&mut self, cwd: Option<String>, rows: Vec<SessionHistoryRow>, now_ms: u64) -> SessionListPage {
        if rows.len() <= ACP_SESSION_PAGE_SIZE {
            return SessionListPage { rows, next_cursor: None };
        }
        self.prune(now_ms);
        let token = uuid::Uuid::new_v4().to_string();
        let page = page_slice(&token, &rows, 0);
        self.snapshots.push_back(SessionListSnapshot {
            token,
            cwd,
            rows,
            expires_at_ms: now_ms.saturating_add(ACP_SESSION_LIST_CURSOR_TTL_MS),
        });
        while self.snapshots.len() > ACP_SESSION_LIST_MAX_SNAPSHOTS {
            self.snapshots.pop_front();
        }
        page
    }

    pub fn resume(&mut self, cursor: &str, cwd: Option<&str>) -> Result<SessionListPage, RpcError> {
        self.resume_at(cursor, cwd, now_epoch_ms())
    }

    pub fn resume_at(&mut self, cursor: &str, cwd: Option<&str>, now_ms: u64) -> Result<SessionListPage, RpcError> {
        let Some((token, offset)) = parse_snapshot_cursor(cursor) else {
            return Err(RpcError::adapter(
                "invalid_input",
                format!("Invalid or expired ACP session cursor: {cursor}. Restart session/list without a cursor."),
            ));
        };
        let pos = self.snapshots.iter().position(|s| s.token == token);
        let Some(index) = pos else {
            return Err(RpcError::adapter(
                "invalid_input",
                format!("Invalid or expired ACP session cursor: {cursor}. Restart session/list without a cursor."),
            ));
        };
        if self.snapshots.get(index).is_none_or(|s| s.expires_at_ms <= now_ms) {
            self.snapshots.remove(index);
            return Err(RpcError::adapter(
                "invalid_input",
                format!("Invalid or expired ACP session cursor: {cursor}. Restart session/list without a cursor."),
            ));
        }
        let Some(snapshot) = self.snapshots.get(index) else {
            return Err(RpcError::adapter(
                "invalid_input",
                format!("Invalid or expired ACP session cursor: {cursor}. Restart session/list without a cursor."),
            ));
        };
        if snapshot.cwd.as_deref() != cwd {
            return Err(RpcError::adapter("invalid_input", "ACP session cursor was issued for a different cwd."));
        }
        if offset == 0 || offset >= snapshot.rows.len() {
            return Err(RpcError::adapter("invalid_input", format!("Invalid ACP session cursor: {cursor}")));
        }
        Ok(page_slice(&snapshot.token, &snapshot.rows, offset))
    }

    pub fn clear(&mut self) {
        self.snapshots.clear();
    }

    fn prune(&mut self, now_ms: u64) {
        self.snapshots.retain(|s| s.expires_at_ms > now_ms);
    }
}

fn parse_snapshot_cursor(cursor: &str) -> Option<(&str, usize)> {
    let (token, raw_offset) = cursor.split_once('.')?;
    if token.len() != 36 || !token.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-')) {
        return None;
    }
    if raw_offset.is_empty() || raw_offset.len() > 9 || !raw_offset.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let offset = raw_offset.parse::<usize>().ok()?;
    Some((token, offset))
}

fn page_slice(token: &str, rows: &[SessionHistoryRow], offset: usize) -> SessionListPage {
    let end = offset.saturating_add(ACP_SESSION_PAGE_SIZE).min(rows.len());
    let slice = rows.get(offset..end).map(<[SessionHistoryRow]>::to_vec).unwrap_or_default();
    let next_cursor = (end < rows.len()).then(|| format!("{token}.{end}"));
    SessionListPage { rows: slice, next_cursor }
}

/// 원본 `paginateAcpSessions`(`acp-agent.ts` 482): 목록 행을 cwd로 좁히고 `offset`부터 `page`건을 ACP `SessionInfo`로 바꾼다. `(쪽, 걸러진 총수)`.
#[cfg(test)]
pub fn paginate(listed: &[Value], cwd: Option<&str>, offset: usize, page: usize) -> (Vec<Value>, usize) {
    let canonical = cwd.map(canonical_cwd);
    let filtered: Vec<(&str, &str, &Value)> = listed
        .iter()
        .filter_map(|row| Some((row.get("sessionId")?.as_str()?, row.pointer("/locator/cwd")?.as_str()?, row)))
        .filter(|(_, row_cwd, _)| canonical.as_deref().is_none_or(|c| c == *row_cwd))
        .collect();
    let total = filtered.len();
    let sessions = filtered
        .into_iter()
        .skip(offset)
        .take(page)
        .map(|(id, row_cwd, row)| {
            let title = row.get("title").and_then(Value::as_str).filter(|t| !t.is_empty()).unwrap_or(id);
            let updated = row.get("updatedAt").and_then(Value::as_str).map(str::to_string).or_else(|| {
                let ms = row.get("endpointMtimeMs").and_then(Value::as_f64).filter(|m| m.is_finite())?;
                chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms as i64).map(|t| t.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
            });
            let mut info = json!({"sessionId": id, "cwd": row_cwd, "title": title});
            if let Some(updated) = updated {
                info["updatedAt"] = json!(updated);
            }
            info
        })
        .collect();
    (sessions, total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, cwd: &str) -> Value {
        json!({"sessionId": id, "locator": {"cwd": cwd}, "title": "", "endpointMtimeMs": 1_700_000_000_123u64})
    }

    #[test]
    fn 목록은_cwd로_좁히고_쪽을_자른다() {
        let rows = vec![row("a", "/x"), row("b", "/y"), row("c", "/x"), json!({"sessionId": "no-locator"})];
        let (page, total) = paginate(&rows, Some("/x"), 0, 50);
        assert_eq!(total, 2);
        assert_eq!(page.iter().map(|s| s["sessionId"].as_str().unwrap()).collect::<Vec<_>>(), ["a", "c"]);
        let (page, total) = paginate(&rows, None, 1, 1);
        assert_eq!((page.len(), total), (1, 3));
        assert_eq!(page[0]["sessionId"], "b");
    }

    #[test]
    fn 제목이_비면_id고_갱신_시각은_endpoint_mtime이다() {
        let (page, _) = paginate(&[row("a", "/x")], None, 0, 50);
        assert_eq!(page[0]["title"], "a");
        assert_eq!(page[0]["updatedAt"], "2023-11-14T22:13:20.123Z");
    }

    #[test]
    fn lock_refusal_messages_are_code_specific_path_free_and_preserve_cleanup_uncertainty() {
        let live = BrokerError::LockRefused { refusal_code: Some(BrokerLockRefusalCode::LiveOwner), cleanup_unverified: false }.into_host_error();
        assert_eq!(live.code, "broker_unavailable");
        assert_eq!(live.message, "SDK broker startup refused existing lock, held by a live owner.");

        let foreign = BrokerError::LockRefused { refusal_code: Some(BrokerLockRefusalCode::ForeignHost), cleanup_unverified: true }.into_host_error();
        assert_eq!(foreign.code, "broker_unavailable");
        assert_eq!(
            foreign.message,
            "SDK broker startup refused existing lock, held by an owner whose liveness cannot be verified. Spawned broker cleanup was not verified."
        );

        let generic = BrokerError::LockRefused { refusal_code: None, cleanup_unverified: true }.into_host_error();
        assert_eq!(
            generic.message,
            "SDK broker startup refused existing lock (held by an owner whose liveness cannot be verified). Spawned broker cleanup was not verified."
        );
    }

    #[test]
    fn detect_lock_refusal_reads_startup_exit_and_failure_markers_without_leaking_paths() {
        let dir = tempfile::tempdir().unwrap();
        let now = now_epoch_ms();
        gjc_broker::discovery::write_startup_exit_record_detailed(
            dir.path(),
            STARTUP_LOCK_REFUSED_REASON,
            1,
            None,
            12,
            Some(BrokerLockRefusalCode::HostUnqualified),
            None,
        )
        .unwrap();
        let detected = detect_lock_refusal(dir.path(), now, "cleanup was not verified").unwrap();
        assert_eq!(detected, (Some(BrokerLockRefusalCode::HostUnqualified), true));
        let msg = lock_refusal_message(detected.0, detected.1);
        assert!(!msg.contains(&dir.path().display().to_string()));
        assert!(msg.ends_with(" Spawned broker cleanup was not verified."));
    }

    #[test]
    fn saved_session_resolution_treats_only_candidate_not_found_or_absent_as_gone() {
        assert!(SavedSessionResolution::is_gone(None));
        assert!(SavedSessionResolution::is_gone(Some("candidate_not_found")));
        for transient in ["scope_unavailable", "candidate_scan_failed", "candidate_invalid", "candidate_ambiguous", "identity_incomplete"] {
            assert!(!SavedSessionResolution::is_gone(Some(transient)), "{transient} must stay transient");
        }
    }

    #[test]
    fn merge_session_history_dedupes_prefers_index_sorts_by_mtime_desc_and_paginates() {
        let indexed = vec![
            IndexedSessionRow { session_id: "live-1".into(), cwd: "/w".into(), title: Some("Live Title".into()), activity_ms: Some(1_000) },
        ];
        let indexed_ids: HashSet<String> = ["live-1".to_string(), "other-cwd".to_string()].into_iter().collect();
        let transcripts = vec![
            SavedTranscriptRow { session_id: "live-1".into(), cwd: "/w".into(), path: PathBuf::from("/p/live-1.jsonl"), title: Some("Old Title".into()), mtime_ms: 2_000 },
            SavedTranscriptRow { session_id: "old-aged-out".into(), cwd: "/w".into(), path: PathBuf::from("/p/old.jsonl"), title: Some("Aged Out".into()), mtime_ms: 500 },
            SavedTranscriptRow { session_id: "newer-aged-out".into(), cwd: "/w".into(), path: PathBuf::from("/p/newer.jsonl"), title: None, mtime_ms: 3_000 },
            // Indexed under another cwd: must not re-appear under /w.
            SavedTranscriptRow { session_id: "other-cwd".into(), cwd: "/w".into(), path: PathBuf::from("/p/other.jsonl"), title: None, mtime_ms: 9_000 },
        ];
        let merged = merge_session_history(&indexed, &indexed_ids, &transcripts);
        let ids: Vec<&str> = merged.iter().map(|r| r.session_id.as_str()).collect();
        assert_eq!(ids, ["newer-aged-out", "live-1", "old-aged-out"]);
        assert_eq!(merged[1].title.as_deref(), Some("Live Title"));
        assert_eq!(merged[1].activity_ms, Some(2_000));

        // Pagination over 55 rows with opaque cwd-bound snapshot cursor.
        let many: Vec<SessionHistoryRow> = (0..55)
            .map(|i| SessionHistoryRow { session_id: format!("s-{i:02}"), cwd: "/w".into(), title: None, activity_ms: Some(1000 - i as i64), transcript_path: None })
            .collect();
        let mut cursors = SessionListCursors::new();
        let p1 = cursors.start_at(Some("/w".into()), many, 10_000);
        assert_eq!(p1.rows.len(), ACP_SESSION_PAGE_SIZE);
        let cursor = p1.next_cursor.clone().unwrap();
        let p2 = cursors.resume_at(&cursor, Some("/w"), 10_001).unwrap();
        assert_eq!(p2.rows.len(), 5);
        assert!(p2.next_cursor.is_none());
        // Different cwd rejected.
        assert_eq!(cursors.resume_at(&cursor, Some("/other"), 10_002).unwrap_err().code, super::super::rpc::INVALID_PARAMS);
        // Expired cursor rejected.
        assert_eq!(
            cursors.resume_at(&cursor, Some("/w"), 10_000 + ACP_SESSION_LIST_CURSOR_TTL_MS + 1).unwrap_err().code,
            super::super::rpc::INVALID_PARAMS
        );
    }

    #[test]
    fn render_session_infos_reads_first_user_message_when_title_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"session","version":5,"id":"old-1","cwd":"/w","timestamp":"2026-01-01T00:00:00Z"}"#,
                "\n",
                r#"{"type":"message","id":"m1","message":{"role":"user","content":[{"type":"text","text":"  Hello\n   old world  "}]}}"#,
                "\n"
            ),
        )
        .unwrap();
        let rows = vec![SessionHistoryRow {
            session_id: "old-1".into(),
            cwd: "/w".into(),
            title: None,
            activity_ms: Some(1_700_000_000_123),
            transcript_path: Some(path),
        }];
        let infos = render_session_infos(&rows, &HashMap::new());
        assert_eq!(infos[0]["title"], "Hello old world");
        assert_eq!(infos[0]["updatedAt"], "2023-11-14T22:13:20.123Z");
    }
}

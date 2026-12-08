//! 런타임 사이드카: 실행 중인 세션이 작업 폴더에 남기는 상태 파일(원본 `.gjc/_session-<id>/` 아래).
//!
//! - `runtime/runtime-state.json`(+ `.lock`, `.lock.transition.owner`): 지금 세션이 무엇을 하는가. 원본 `gjc-runtime/session-state-sidecar.ts`
//!   (`persistCoordinatorRuntimeStateFromEvent`), 호출은 `session/agent-session.ts` `#queueCoordinatorRuntimeStatePersist`.
//! - `token-logs/token-log.jsonl`: LLM 호출마다 한 줄. 원본 `task/token-log.ts`, 호출은 `main.ts` `onChatUsage`.
//! - `locks/`: 상태 파일 바깥의 트랜잭션 잠금이 쓰는 폴더(평소엔 비어 있다).
//!
//! # 언제 쓰는가
//! 원본은 모드와 상관없이 에이전트 세션이 이벤트를 낼 때마다 쓴다(`-p`·`--no-session`·호스트·대화형 모두, 실측). 세션이 만들어지기 전에 끝나는
//! 실행(모델을 못 찾음 등)은 쓰지 않는다. `--no-session`이어도 세션 id는 있어 폴더를 만들고 `session_file`만 `null`이다.
//!
//! # 전이
//! `agent_start`·`turn_start` → `running`. `agent_end` → `completed`(마지막 assistant가 `error`면 `errored`)와 영수증 칸. 도구
//! 이벤트는 `activity`만 고치고 `updated_at`은 건드리지 않는다. `running`→`running` 쓰기는 내용이 같고 1초 안이면 건너뛴다(하트비트).
//! 끝난 뒤 `worker_integration`·`terminal_persistence` 결과를 덧붙인다. 실행되지 않은 도구 호출(없는 도구·인자 오류·멈춤으로 메운 호출)은 기록하지 않는다.
//!
//! # 환경 변수(원본 `GJC_COORDINATOR_*`)
//! `GJC_COORDINATOR_SESSION_STATE_FILE`이 있으면 최상위 세션은 세션 폴더 대신 그 파일에 쓰고, 상태의 `session_id`는
//! `GJC_COORDINATOR_SESSION_ID`를 따른다. `GJC_COORDINATOR_SESSION_BRANCH`는 `branch` 칸이 된다.
//! 네 변수(상태 파일·세션 id·`…_LAUNCH_ID`·`…_READINESS_FILE`)가 모두 있으면 입력 준비 표지를 [`persist_input_ready`]가 쓴다.
//!
//! # 원본과 다른 점
//! - tmux 소유자 격리(`GJC_TMUX_OWNER_*`)와 서명 키 부트스트랩 URL(`GJC_COORDINATOR_SIDECAR_BOOTSTRAP_URL`)은 옮기지 않았다(서명 자체는 `signing.rs`).
//! - 세션 이동(`move_session`) 때 상태 파일을 새 작업 폴더로 옮기는 rescope 트랜잭션은 옮기지 않았다: 새 cwd의 새 파일에 다시 시작한다.
//! - 원본은 쓰기가 몰리면 `agent_end` 쓰기가 사라지는 경쟁이 있다(여러 턴 `-p`에서 마지막 상태가 `running`으로 남는 것을 실측). 재구현은 사건 순서대로
//!   모두 쓴다.

mod activity;
mod lock;
pub mod signing;

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use gjc_core::{AgentEvent, AssistantContent, Message, StopReason};
use serde_json::{Map, Value, json};

use activity::{Observation, Readout};
use lock::Result;

pub const STATE_FILE_ENV: &str = "GJC_COORDINATOR_SESSION_STATE_FILE";
pub const SESSION_ID_ENV: &str = "GJC_COORDINATOR_SESSION_ID";
pub const BRANCH_ENV: &str = "GJC_COORDINATOR_SESSION_BRANCH";
pub const LAUNCH_ID_ENV: &str = "GJC_COORDINATOR_SESSION_LAUNCH_ID";
pub const READINESS_FILE_ENV: &str = "GJC_COORDINATOR_SESSION_READINESS_FILE";
/// 같은 상태에서 하트비트로 보고 쓰기를 건너뛰는 시간(원본 `HEARTBEAT_MS`).
const HEARTBEAT_MS: i64 = 1000;
const MAX_PUBLIC_ERROR: usize = 2000;

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// 한 번의 쓰기가 기준으로 삼는 세션 정체.
struct Context {
    cwd: PathBuf,
    /// 상태 파일에 적는 세션 id. 고정 파일을 쓰는 세션은 조정자가 심은 id를 따른다.
    session_id: String,
    session_file: Option<PathBuf>,
    state_file: PathBuf,
    branch: Option<String>,
    /// 서명이 필요한 실행의 검증자 id(원본 `identity.sidecarKeyId`).
    key_id: Option<String>,
    /// 서명이 필요한데 키 재료가 없을 때의 거절 사유(원본 `resolveRuntimeStateIdentity`가 던지는 `PreviousRuntimeStateReadError`).
    signing_error: Option<String>,
}

struct Inner {
    cwd: PathBuf,
    /// 세션 관리자의 id(토큰 로그 폴더와 세션 폴더의 기준).
    session_id: String,
    session_file: Option<PathBuf>,
    config_root: PathBuf,
    host_id: Option<String>,
    /// 세션별 토큰 로그의 1부터 세는 번호(세션이 바뀌면 되돌린다).
    token_turn: u64,
    /// 실행되지 않은 채 짝만 맞춘 도구 호출 id.
    skipped_calls: HashSet<String>,
    last_error: Option<String>,
    /// 호스트가 연 실행의 `commandId:turnId`(원본 `sdkRunToken`). 있으면 종결 뒤 후속 기록에 `correlation_id`로 붙는다.
    run_token: Option<String>,
    /// 브로커가 띄운 헤드리스 호스트(`--host-form broker`)인가. 원본은 이 자식을 `createLifecycleAgentSession`으로 만들어 `main.ts`의
    /// 토큰 로그 훅(`onChatUsage`)이 없고, 종결 뒤 기록에도 `correlation_id`가 붙지 않는다(실측: TUI 호스트만 둘 다 쓴다).
    broker_form: bool,
}

pub struct Sidecar {
    inner: Mutex<Inner>,
    /// 최상위가 아닌 세션(하위 에이전트)은 환경의 고정 파일을 쓰지 않고 자기 세션 폴더를 쓴다(원본 `#runtimeStateMarkerFile`).
    nested: bool,
}

/// 쓰기 종류.
enum Kind<'a> {
    Lifecycle { event: &'static str, state: &'static str, messages: Option<&'a [Message]> },
    Activity { started: bool, label: &'a str, call_id: &'a str, is_error: bool, observed_at: String },
}

impl Sidecar {
    pub fn new(cwd: &Path, session_id: &str, session_file: Option<&Path>, config_root: &Path) -> Sidecar {
        Sidecar::with_depth(cwd, session_id, session_file, config_root, false)
    }

    pub fn with_depth(cwd: &Path, session_id: &str, session_file: Option<&Path>, config_root: &Path, nested: bool) -> Sidecar {
        Sidecar {
            inner: Mutex::new(Inner {
                cwd: cwd.to_path_buf(),
                session_id: session_id.to_string(),
                session_file: session_file.map(Path::to_path_buf),
                config_root: config_root.to_path_buf(),
                host_id: None,
                token_turn: 0,
                skipped_calls: HashSet::new(),
                last_error: None,
                run_token: None,
                broker_form: false,
            }),
            nested,
        }
    }

    /// 세션이 바뀌었다(새 세션·cwd 이동). 세션 id가 바뀌면 토큰 로그 번호는 1부터 다시 센다.
    pub fn rebind(&self, cwd: &Path, session_id: &str, session_file: Option<&Path>) {
        let mut inner = self.lock();
        if inner.session_id != session_id {
            inner.token_turn = 0;
        }
        inner.cwd = cwd.to_path_buf();
        inner.session_id = session_id.to_string();
        inner.session_file = session_file.map(Path::to_path_buf);
    }

    /// 이어질 실행의 SDK 상관 토큰(`commandId:turnId`)을 정한다. 호스트가 실행을 열 때만 쓴다.
    pub fn set_run_token(&self, token: Option<String>) {
        self.lock().run_token = token;
    }

    /// 브로커가 띄운 헤드리스 호스트로 표시한다(토큰 로그·`correlation_id`를 쓰지 않는다).
    pub fn set_broker_form(&self, broker: bool) {
        self.lock().broker_form = broker;
    }

    /// 마지막 쓰기 실패(시험과 진단용). 원본은 이것을 로그에만 남기고 실행을 막지 않는다.
    #[cfg(test)]
    pub fn last_error(&self) -> Option<String> {
        self.lock().last_error.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn context(&self, inner: &Inner) -> Context {
        let pinned = if self.nested { None } else { env(STATE_FILE_ENV) };
        let session_id = if pinned.is_some() { env(SESSION_ID_ENV).unwrap_or_else(|| inner.session_id.trim().to_string()) } else { inner.session_id.trim().to_string() };
        let state_file = pinned.map(PathBuf::from).unwrap_or_else(|| session_root(&inner.cwd, &inner.session_id).join("runtime").join("runtime-state.json"));
        let required = env(signing::REQUIRED_ENV).as_deref() == Some("true");
        let key_id = if required { env(signing::KEY_ID_ENV) } else { None };
        let signing_error = (required && key_id.as_deref().is_none_or(|k| k.len() != 64 || !k.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) || !signing::has_key()))
            .then(|| "Existing runtime state marker violates the lifecycle contract: this launch requires Coordinator sidecar signing but its signing key material is missing; refusing to overwrite.".to_string());
        Context { cwd: inner.cwd.clone(), session_id, session_file: inner.session_file.clone(), state_file, branch: env(BRANCH_ENV), key_id, signing_error }
    }

    /// 에이전트 이벤트 하나를 사이드카에 반영한다. 이벤트가 낸 시각은 이 호출이 시작될 때 잡는다(잠금 대기가 경과 시간에 섞이지 않게).
    /// 쓰기가 실패해도 실행은 계속한다.
    pub fn observe(&self, event: &AgentEvent) {
        self.observe_at(event, activity::now_iso());
    }

    /// [`Sidecar::observe`]에 이벤트가 난 시각을 직접 준다(뒤로 미룬 쓰기는 이벤트가 난 시각을 가져야 한다).
    pub fn observe_at(&self, event: &AgentEvent, observed_at: String) {
        let mut inner = self.lock();
        let result = match event {
            AgentEvent::AgentStart => self.write(&mut inner, Kind::Lifecycle { event: "agent_start", state: "running", messages: None }),
            AgentEvent::TurnStart => self.write(&mut inner, Kind::Lifecycle { event: "turn_start", state: "running", messages: None }),
            AgentEvent::AgentEnd { messages, .. } => {
                let state = match last_assistant(messages) {
                    Some(a) if a.stop_reason == StopReason::Error => "errored",
                    _ => "completed",
                };
                let written = self.write(&mut inner, Kind::Lifecycle { event: "agent_end", state, messages: Some(messages) });
                self.after_terminal(&mut inner, &written);
                written
            }
            AgentEvent::ToolExecutionStart { tool_call_id, tool_name, non_dispatched, .. } => {
                if *non_dispatched {
                    inner.skipped_calls.insert(tool_call_id.clone());
                    Ok(())
                } else {
                    self.write(&mut inner, Kind::Activity { started: true, label: activity::label_for(tool_name), call_id: tool_call_id, is_error: false, observed_at })
                }
            }
            AgentEvent::ToolExecutionEnd { tool_call_id, is_error, .. } => {
                if inner.skipped_calls.remove(tool_call_id) {
                    Ok(())
                } else {
                    self.write(&mut inner, Kind::Activity { started: false, label: activity::UNPROVEN, call_id: tool_call_id, is_error: *is_error, observed_at })
                }
            }
            AgentEvent::MessageEnd { message: Message::Assistant(a) } => self.token_log(&mut inner, &a.model, &a.usage),
            _ => Ok(()),
        };
        if let Err(error) = result {
            inner.last_error = Some(error);
        }
    }

    // ───────────────────────────── 런타임 상태 ─────────────────────────────

    fn write(&self, inner: &mut Inner, kind: Kind) -> Result<()> {
        let ctx = self.context(inner);
        let host_id = self.host_id(inner)?;
        lock::with_transaction_lock(&ctx.state_file, || {
            lock::with_state_lock(&ctx.state_file, &host_id, || match &kind {
                Kind::Lifecycle { event, state, messages } => lifecycle(&ctx, event, state, *messages),
                Kind::Activity { started, label, call_id, is_error, observed_at } => tool_activity(&ctx, *started, label, call_id, *is_error, observed_at),
            })
        })
    }

    fn host_id(&self, inner: &mut Inner) -> Result<String> {
        if let Some(id) = &inner.host_id {
            return Ok(id.clone());
        }
        let id = lock::installation_host_id(&inner.config_root)?;
        inner.host_id = Some(id.clone());
        Ok(id)
    }

    /// `agent_end` 쓰기가 끝난 뒤의 후속 기록(원본 `#recordPostPublicationOutcome`): 작업자 통합과 종결 저장 결과.
    fn after_terminal(&self, inner: &mut Inner, written: &Result<()>) {
        let ctx = self.context(inner);
        let Ok(host_id) = self.host_id(inner) else { return };
        let failure = written.as_ref().err().map(String::as_str);
        let correlation = inner.run_token.clone().filter(|_| !inner.broker_form);
        for kind in ["worker_integration", "terminal_persistence"] {
            let error = if kind == "terminal_persistence" { failure } else { None };
            let outcome = lock::with_transaction_lock(&ctx.state_file, || lock::with_state_lock(&ctx.state_file, &host_id, || post_publication(&ctx, kind, error, correlation.as_deref())));
            if let Err(e) = outcome {
                inner.last_error = Some(e);
            }
        }
    }

    // ───────────────────────────── 토큰 로그 ─────────────────────────────

    /// LLM 호출 하나의 사용량을 `token-logs/token-log.jsonl`에 덧붙인다. 원본 `taskTokenLogFromUsage`: `input`은 캐시를 뺀 칸이고
    /// 합계는 네 칸의 합, 비용 칸은 비용 추정기가 있을 때만 붙는다(루트 세션에는 없다).
    fn token_log(&self, inner: &mut Inner, model: &str, usage: &gjc_core::Usage) -> Result<()> {
        if inner.broker_form {
            return Ok(());
        }
        inner.token_turn += 1;
        let dir = session_root(&inner.cwd, &inner.session_id).join("token-logs");
        let mut entry = Map::new();
        entry.insert("subagentId".into(), json!("root"));
        entry.insert("agent".into(), json!("main"));
        entry.insert("turn".into(), json!(inner.token_turn));
        entry.insert("at".into(), json!(activity::now_iso()));
        entry.insert("input".into(), json!(usage.input));
        entry.insert("output".into(), json!(usage.output));
        entry.insert("cacheRead".into(), json!(usage.cache_read));
        entry.insert("cacheWrite".into(), json!(usage.cache_write));
        entry.insert("totalTokens".into(), json!(usage.input + usage.output + usage.cache_read + usage.cache_write));
        if !model.is_empty() {
            entry.insert("model".into(), json!(model));
        }
        append_token_log(&dir, &format!("{}\n", Value::Object(entry)))
    }
}

/// `<cwd>/.gjc/_session-<인코딩한 id>`(원본 `session-layout.ts` `sessionRoot`).
pub fn session_root(cwd: &Path, session_id: &str) -> PathBuf {
    cwd.join(".gjc").join(format!("_session-{}", crate::workflow_state::encode_session(session_id)))
}

fn last_assistant(messages: &[Message]) -> Option<&gjc_core::AssistantMessage> {
    messages.iter().rev().find_map(|m| if let Message::Assistant(a) = m { Some(a) } else { None })
}

/// 원본 `assistantText`: 글 블록을 줄바꿈으로 이어 앞뒤를 자른다. 비면 `None`.
fn assistant_text(message: Option<&gjc_core::AssistantMessage>) -> Option<String> {
    let text = message?.content.iter().filter_map(|c| if let AssistantContent::Text(t) = c { Some(t.text.as_str()) } else { None }).collect::<Vec<_>>().join("\n");
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn public_safe(message: &str) -> String {
    let cleaned: String = message.chars().map(|c| if matches!(c, '\u{0}'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}' | '\u{7f}') { ' ' } else { c }).collect();
    let trimmed = cleaned.trim();
    if trimmed.chars().count() <= MAX_PUBLIC_ERROR { trimmed.to_string() } else { format!("{}…", trimmed.chars().take(MAX_PUBLIC_ERROR).collect::<String>()) }
}

fn append_token_log(dir: &Path, line: &str) -> Result<()> {
    lock::ensure_dir(dir)?;
    let file = dir.join("token-log.jsonl");
    let mut handle = fs::OpenOptions::new().append(true).create(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&file).map_err(lock::io)?;
    handle.write_all(line.as_bytes()).map_err(lock::io)
}

// ───────────────────────────── 이전 상태 읽기·정체 확인 ─────────────────────────────

fn read_previous(state_file: &Path) -> Result<Map<String, Value>> {
    let meta = match fs::metadata(state_file) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(format!("Existing runtime state marker is invalid or unreadable; refusing to overwrite. {e}")),
    };
    if !meta.is_file() {
        return Err("Existing runtime state marker violates the lifecycle contract: the marker path is not a regular file; refusing to overwrite.".into());
    }
    let text = fs::read_to_string(state_file).map_err(lock::io)?;
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(map)) => {
            let bad_state = map.get("state").is_some_and(|s| !matches!(s.as_str(), Some("ready_for_input" | "running" | "needs_user_input" | "completed" | "errored")));
            let bad_paths = ["cwd", "workdir"].iter().any(|k| map.get(*k).is_some_and(|v| !v.is_string()));
            if bad_state || bad_paths {
                return Err("Existing runtime state marker violates the lifecycle contract: unexpected field types; refusing to overwrite.".into());
            }
            Ok(map)
        }
        _ => Err(format!("Existing runtime state marker violates the lifecycle contract: the marker is not a JSON object ({} bytes read); refusing to overwrite.", text.len())),
    }
}

fn same_path(a: &str, b: &Path) -> bool {
    Path::new(a) == b
}

fn same_session_file(recorded: Option<&Value>, current: &Option<PathBuf>) -> bool {
    match (recorded, current) {
        (Some(Value::Null) | None, None) => true,
        (Some(Value::String(a)), Some(b)) => Path::new(a) == b.as_path(),
        _ => false,
    }
}

/// 원본 `assertPreviousRuntimeStateIdentity`: 다른 세션의 표지는 덮지 않는다. 다른 작업 폴더의 표지는 끝났고 `live:false`이며 상태 파일이
/// 현재 작업 폴더 안일 때만 이어받는다.
fn assert_identity(previous: &Map<String, Value>, ctx: &Context) -> Result<()> {
    if let Some(reason) = &ctx.signing_error {
        return Err(reason.clone());
    }
    if previous.is_empty() {
        return Ok(());
    }
    let hint = || {
        let file = ctx.session_file.as_ref().map(|f| format!(" with session file {}", signing::quoted(&f.to_string_lossy()))).unwrap_or_default();
        format!("this write targets session {} at cwd {}{file} using marker {}", signing::quoted(&ctx.session_id), signing::quoted(&ctx.cwd.to_string_lossy()), signing::quoted(&ctx.state_file.to_string_lossy()))
    };
    let violation = |detail: String| format!("Existing runtime state marker violates the lifecycle contract: {detail}; refusing to overwrite.");
    if previous.get("session_id").and_then(Value::as_str) != Some(ctx.session_id.as_str()) {
        return Err(violation(format!("session_id must be {} (received {}); {}; {}", signing::quoted(&ctx.session_id), signing::describe(previous.get("session_id")), hint(), signing::payload_digest(previous))));
    }
    // 조정자가 심은 씨앗은 실행 정체 칸과 서명 칸이 없고 턴 울타리만 갖는다.
    let seed = previous.get("source").and_then(Value::as_str) == Some("coordinator") && previous.get("current_turn_id").and_then(Value::as_str).is_some_and(|t| !t.trim().is_empty()) && !previous.contains_key("cwd") && !previous.contains_key("workdir") && !previous.contains_key("session_file") && !previous.contains_key("sidecar_key_id") && !previous.contains_key("sidecar_signature");
    // 서명 모드는 서명 없는 이전 표지를 믿지 않는다(씨앗만 예외).
    if let Some(key_id) = &ctx.key_id {
        if seed {
            return Ok(());
        }
        let recorded = previous.get("sidecar_key_id").and_then(Value::as_str);
        if recorded != Some(key_id.as_str()) || !previous.get("sidecar_signature").is_some_and(Value::is_string) {
            let why = if recorded == Some(key_id.as_str()) {
                format!("the marker's sidecar signature is {}", signing::describe(previous.get("sidecar_signature")))
            } else {
                format!("the marker is not signed by this session's sidecar key (recorded {}, required {key_id})", signing::describe(previous.get("sidecar_key_id")))
            };
            return Err(violation(format!("{why}; {}; {}", hint(), signing::payload_digest(previous))));
        }
        if !signing::verifies(previous) {
            return Err(violation(format!("the marker's sidecar signature does not verify; {}; {}", hint(), signing::payload_digest(previous))));
        }
    }
    if seed {
        return Ok(());
    }
    if let (Some(cwd), Some(workdir)) = (previous.get("cwd").and_then(Value::as_str), previous.get("workdir").and_then(Value::as_str)) {
        let matches = same_path(cwd, &ctx.cwd) && same_path(workdir, &ctx.cwd) && same_session_file(previous.get("session_file"), &ctx.session_file);
        if !matches {
            let terminal = matches!(previous.get("state").and_then(Value::as_str), Some("completed" | "errored"));
            let adoptable = previous.get("live") == Some(&Value::Bool(false)) && terminal && ctx.state_file.starts_with(&ctx.cwd);
            if !adoptable {
                return Err(format!("Existing runtime state marker belongs to a different workspace; refusing to overwrite. recorded cwd {cwd}, current cwd {}", ctx.cwd.display()));
            }
        }
    }
    Ok(())
}

// ───────────────────────────── 쓰기 본체 ─────────────────────────────

fn store(ctx: &Context, payload: Map<String, Value>) -> Result<()> {
    let payload = signing::finalize(&payload, ctx.key_id.as_deref()).ok_or_else(|| ctx.signing_error.clone().unwrap_or_default())?;
    lock::write_atomic(&ctx.state_file, &format!("{}\n", Value::Object(payload)))
}

/// 원본 `basePayload`: 이전 표지에서 턴 id와 활동을 물려받고 나머지를 새로 쓴다. 끝나는 전이는 남은 진행 중 호출을 정리한다.
fn base_payload(ctx: &Context, previous: &Map<String, Value>, state: &str, now: &str, event: &str) -> Map<String, Value> {
    let terminal = matches!(state, "completed" | "errored");
    let classified = activity::classify(previous.get("activity"));
    let readout = if terminal { activity::settle_terminal(classified, now) } else { classified };
    let activity = match readout {
        Readout::Absent => None,
        Readout::Valid(a) => Some(a.to_value()),
        Readout::Malformed => previous.get("activity").cloned(),
    };
    let mut payload = Map::new();
    payload.insert("schema_version".into(), json!(1));
    payload.insert("session_id".into(), json!(ctx.session_id));
    payload.insert("state".into(), json!(state));
    payload.insert("ready_for_input".into(), json!(state == "ready_for_input"));
    payload.insert("updated_at".into(), json!(now));
    for key in ["current_turn_id", "last_turn_id"] {
        payload.insert(key.into(), previous.get(key).filter(|v| v.is_string()).cloned().unwrap_or(Value::Null));
    }
    payload.insert("live".into(), json!(state == "running"));
    payload.insert("reason".into(), Value::Null);
    payload.insert("source".into(), json!("agent_session_event"));
    payload.insert("event".into(), json!(event));
    payload.insert("cwd".into(), json!(ctx.cwd));
    payload.insert("workdir".into(), json!(ctx.cwd));
    payload.insert("branch".into(), json!(ctx.branch));
    payload.insert("session_file".into(), json!(ctx.session_file));
    if let Some(activity) = activity {
        payload.insert("activity".into(), activity);
    }
    payload
}

fn without_updated_at(map: &Map<String, Value>) -> String {
    let mut copy = map.clone();
    copy.shift_remove("updated_at");
    copy.shift_remove("sidecar_key_id");
    copy.shift_remove("sidecar_signature");
    Value::Object(copy).to_string()
}

/// 원본 `shouldSkipRuntimeStateWrite`: 내용이 같은 `running`→`running`은 1초 안이면 쓰지 않는다.
fn is_heartbeat(previous: &Map<String, Value>, payload: &Map<String, Value>, now_ms: i64) -> bool {
    if payload.get("state").and_then(Value::as_str) != Some("running") || previous.get("state").and_then(Value::as_str) != Some("running") {
        return false;
    }
    if without_updated_at(previous) != without_updated_at(payload) {
        return false;
    }
    let Some(at) = previous.get("updated_at").and_then(Value::as_str).and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()) else { return false };
    now_ms - at.timestamp_millis() < HEARTBEAT_MS
}

fn lifecycle(ctx: &Context, event: &str, state: &str, messages: Option<&[Message]>) -> Result<()> {
    let now_ms = chrono::Utc::now();
    let now = activity::iso(now_ms);
    let previous = read_previous(&ctx.state_file)?;
    assert_identity(&previous, ctx)?;
    let mut payload = base_payload(ctx, &previous, state, &now, event);
    if matches!(state, "completed" | "errored") {
        let text = messages.and_then(|m| assistant_text(last_assistant(m)));
        let reportable = text.is_some();
        let (execution, receipt) = match (state, reportable) {
            ("completed", true) => ("terminal_ok", "present"),
            ("completed", false) => ("terminal_ok", "missing"),
            (_, true) => ("failed", "present"),
            (_, false) => ("failed", "absent"),
        };
        payload.insert("execution_state".into(), json!(execution));
        payload.insert("receipt_state".into(), json!(receipt));
        payload.insert("ended_at".into(), json!(now));
        if event == "agent_end" {
            payload.insert("final_response".into(), json!({"text": text, "format": "markdown", "source": "agent_end", "artifact_path": null, "truncated": false}));
        }
        if receipt == "missing" {
            payload.insert("error".into(), json!({"code": "receipt_missing", "message": "Agent completed without reportable final response text or artifact path.", "recoverable": true}));
        } else if state == "errored" {
            payload.insert("error".into(), json!({"code": "agent_error", "message": "GJC agent reported an error", "recoverable": true}));
        }
    }
    if is_heartbeat(&previous, &payload, now_ms.timestamp_millis()) {
        return Ok(());
    }
    store(ctx, payload)
}

/// 원본 `persistCoordinatorRuntimeToolActivity`: 활동은 생애 주기 상태에 붙는 주석이다. 상태 파일을 새로 만들지 않고, 끝난 세션을 건드리지 않으며,
/// `updated_at`을 바꾸지 않는다.
fn tool_activity(ctx: &Context, started: bool, label: &str, call_id: &str, is_error: bool, observed_at: &str) -> Result<()> {
    let mut previous = read_previous(&ctx.state_file)?;
    if previous.is_empty() {
        return Ok(());
    }
    assert_identity(&previous, ctx)?;
    if matches!(previous.get("state").and_then(Value::as_str), Some("completed" | "errored")) {
        return Ok(());
    }
    let prior = match activity::classify(previous.get("activity")) {
        Readout::Malformed => return Err("Refusing to overwrite the coordinator tool-activity snapshot: the persisted snapshot is malformed.".into()),
        Readout::Absent => None,
        Readout::Valid(a) => Some(a),
    };
    let next = activity::next(prior.as_ref(), &Observation { started, label, digest: activity::call_digest(&ctx.session_id, call_id), is_error, observed_at: observed_at.to_string() });
    previous.insert("activity".into(), next.to_value());
    store(ctx, previous)
}

/// 원본 `persistCoordinatorWorkerIntegrationOutcome`: 끝난 표지에 후속 결과를 덧붙인다. 종결 저장이 실패했으면 상태를 `errored`로 되돌린다.
fn post_publication(ctx: &Context, kind: &str, error: Option<&str>, correlation: Option<&str>) -> Result<()> {
    let mut payload = read_previous(&ctx.state_file)?;
    if payload.is_empty() {
        return Ok(());
    }
    assert_identity(&payload, ctx)?;
    let now = activity::now_iso();
    let failed = error.is_some();
    if kind == "terminal_persistence" && failed {
        for (key, value) in [("state", json!("errored")), ("ready_for_input", json!(false)), ("live", json!(false)), ("current_turn_id", Value::Null), ("execution_state", json!("failed")), ("receipt_state", json!("absent")), ("ended_at", json!(now)), ("reason", json!("terminal_persistence_failed")), ("source", json!("agent_session_reconciliation")), ("event", json!("terminal_persistence"))] {
            payload.insert(key.into(), value);
        }
    }
    payload.insert("updated_at".into(), json!(now));
    let mut outcome = Map::new();
    // 원본 키 순서: status·correlation_id·error·observed_at.
    outcome.insert("status".into(), json!(if failed { "failed" } else { "completed" }));
    if let Some(c) = correlation.filter(|c| !c.is_empty()) {
        outcome.insert("correlation_id".into(), json!(c));
    }
    if let Some(e) = error {
        outcome.insert("error".into(), json!(public_safe(e)));
    }
    outcome.insert("observed_at".into(), json!(now));
    payload.insert(kind.into(), Value::Object(outcome));
    if let Some(e) = error {
        payload.insert("error".into(), json!({"code": format!("{kind}_failed"), "message": public_safe(e), "recoverable": true}));
    }
    store(ctx, payload)
}

// ───────────────────────────── 입력 준비 표지 ─────────────────────────────

/// 원본 `persistCoordinatorRuntimeInputReady`(대화형 초기화 직후 `main.ts`): 조정자가 심은 네 환경 변수가 모두 있을 때만
/// `GJC_COORDINATOR_SESSION_READINESS_FILE`에 불변 표지를 하드링크로 올린다. 같은 세션·실행의 표지가 이미 있으면 그대로 두고, 다르면 충돌이다.
pub fn persist_input_ready() -> Result<bool> {
    let (Some(_state), Some(session_id), Some(launch_id), Some(readiness)) = (env(STATE_FILE_ENV), env(SESSION_ID_ENV), env(LAUNCH_ID_ENV), env(READINESS_FILE_ENV)) else { return Ok(false) };
    let readiness = PathBuf::from(readiness);
    let same = |value: &Value| value.get("session_id").and_then(Value::as_str) == Some(session_id.as_str()) && value.get("launch_id").and_then(Value::as_str) == Some(launch_id.as_str());
    let read = |file: &Path| fs::read_to_string(file).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
    if let Some(existing) = read(&readiness) {
        return if same(&existing) { Ok(true) } else { Err("runtime_readiness_marker_conflict".into()) };
    }
    let marker = json!({"schema_version": 1, "session_id": session_id, "launch_id": launch_id, "state": "ready_for_input", "event": "interactive_input_ready", "source": "gjc_interactive_runtime", "ready_for_input": true, "created_at": activity::now_iso()});
    let dir = readiness.parent().ok_or("readiness file has no parent")?;
    lock::ensure_dir(dir)?;
    let name = readiness.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let temporary = dir.join(format!(".{name}.{}.{}.tmp", std::process::id(), uuid::Uuid::new_v4()));
    let mut handle = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary).map_err(lock::io)?;
    handle.write_all(format!("{marker}\n").as_bytes()).and_then(|()| handle.sync_all()).map_err(lock::io)?;
    drop(handle);
    let linked = fs::hard_link(&temporary, &readiness);
    let _ = fs::remove_file(&temporary);
    match linked {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => match read(&readiness) {
            Some(raced) if same(&raced) => Ok(true),
            _ => Err("runtime_readiness_marker_conflict".into()),
        },
        Err(e) => Err(lock::io(e)),
    }
}

// ───────────────────────────── 뒤로 미루는 쓰기 ─────────────────────────────

/// 사이드카 쓰기를 전용 스레드로 보내는 [`Sidecar`] 덮개. 쓰기는 잠금 파일·`fsync`를 거쳐 디스크에 따라 이벤트 하나에 수십 ms가 걸리는데,
/// 대화형 화면은 이벤트를 받는 같은 스레드에서 그려서 그동안 화면이 멈춘다(원본은 쓰기를 큐에 줄 세우고 이벤트 처리는 기다리지 않는다,
/// `agent-session.ts` `#queueCoordinatorRuntimeStatePersist`). 순서는 큐 순서 그대로이고 이벤트가 난 시각은 큐에 넣는 때 잡는다.
/// 호스트처럼 "파일을 쓴 뒤 이벤트를 전달"하는 약속이 있는 쪽은 [`BackgroundSidecar::run_in_background`]를 부르지 않으면 이전과 같이 바로 쓴다.
pub struct BackgroundSidecar {
    inner: std::sync::Arc<Sidecar>,
    worker: Mutex<Option<Worker>>,
}

struct Worker {
    tx: std::sync::mpsc::Sender<Job>,
    handle: Option<std::thread::JoinHandle<()>>,
}

enum Job {
    Event(Box<AgentEvent>, String),
    Barrier(std::sync::mpsc::SyncSender<()>),
}

impl BackgroundSidecar {
    pub fn new(sidecar: Sidecar) -> Self {
        Self { inner: std::sync::Arc::new(sidecar), worker: Mutex::new(None) }
    }

    /// 이 뒤의 쓰기를 전용 스레드로 보낸다.
    pub fn run_in_background(&self) {
        let mut worker = self.worker.lock().unwrap_or_else(|p| p.into_inner());
        if worker.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel::<Job>();
        let sidecar = self.inner.clone();
        let handle = std::thread::Builder::new().name("gjcn-sidecar".into()).spawn(move || {
            for job in rx {
                match job {
                    Job::Event(event, at) => sidecar.observe_at(&event, at),
                    Job::Barrier(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
        if let Ok(handle) = handle {
            *worker = Some(Worker { tx, handle: Some(handle) });
        }
    }

    /// 쓰기를 일으키는 이벤트인가(`MessageUpdate`처럼 쓰기가 없는 것은 복제도 하지 않는다).
    fn writes(event: &AgentEvent) -> bool {
        matches!(
            event,
            AgentEvent::AgentStart | AgentEvent::TurnStart | AgentEvent::AgentEnd { .. } | AgentEvent::ToolExecutionStart { .. } | AgentEvent::ToolExecutionEnd { .. } | AgentEvent::MessageEnd { message: Message::Assistant(_) }
        )
    }

    pub fn observe(&self, event: &AgentEvent) {
        let worker = self.worker.lock().unwrap_or_else(|p| p.into_inner());
        match worker.as_ref() {
            None => self.inner.observe(event),
            Some(w) if Self::writes(event) => {
                let _ = w.tx.send(Job::Event(Box::new(event.clone()), activity::now_iso()));
            }
            Some(_) => {}
        }
    }

    /// 큐에 있는 쓰기가 모두 끝날 때까지 기다린다(종료 직전·세션 정체가 바뀌기 전).
    pub fn flush(&self) {
        let worker = self.worker.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(w) = worker.as_ref() {
            let (done, wait) = std::sync::mpsc::sync_channel(0);
            if w.tx.send(Job::Barrier(done)).is_ok() {
                let _ = wait.recv();
            }
        }
    }

    pub fn rebind(&self, cwd: &Path, session_id: &str, session_file: Option<&Path>) {
        self.flush();
        self.inner.rebind(cwd, session_id, session_file);
    }

    pub fn set_run_token(&self, token: Option<String>) {
        self.flush();
        self.inner.set_run_token(token);
    }

    pub fn set_broker_form(&self, broker: bool) {
        self.flush();
        self.inner.set_broker_form(broker);
    }
}

impl Drop for BackgroundSidecar {
    fn drop(&mut self) {
        let worker = self.worker.get_mut().unwrap_or_else(|p| p.into_inner());
        if let Some(mut w) = worker.take() {
            drop(w.tx);
            if let Some(h) = w.handle.take() {
                let _ = h.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_core::TextContent;
    use serde_json::json;

    fn assistant(text: &str, stop: StopReason, input: u64, output: u64) -> Message {
        let mut a = gjc_core::AssistantMessage::empty("anthropic-messages", "mock", "m");
        a.content.push(AssistantContent::Text(TextContent { text: text.into(), text_signature: None }));
        a.stop_reason = stop;
        a.usage.input = input;
        a.usage.output = output;
        Message::Assistant(a)
    }

    /// 환경의 고정 파일을 보지 않는 하위 세션 모양으로 만든다(시험끼리 환경 변수를 두고 다투지 않게).
    fn fresh(dir: &Path) -> Sidecar {
        Sidecar::with_depth(dir, "11111111-2222-3333-4444-555555555555", None, &dir.join("cfg"), true)
    }

    fn state(dir: &Path) -> Value {
        let file = session_root(dir, "11111111-2222-3333-4444-555555555555").join("runtime").join("runtime-state.json");
        serde_json::from_str(&fs::read_to_string(file).unwrap()).unwrap()
    }

    fn run_text(sc: &Sidecar, stop: StopReason) {
        sc.observe(&AgentEvent::AgentStart);
        sc.observe(&AgentEvent::TurnStart);
        // 오류로 끝난 응답은 본문이 없다(원본 실측: `final_response.text`가 null이고 `receipt_state`는 absent).
        let done = assistant(if stop == StopReason::Error { "" } else { "끝" }, stop, 100, 20);
        sc.observe(&AgentEvent::MessageEnd { message: done.clone() });
        sc.observe(&AgentEvent::AgentEnd { messages: vec![done], stop_reason: None, maintenance_outcome: None });
    }

    #[test]
    fn 한_턴이_끝나면_완료_상태와_종결_기록이_남는다() {
        let dir = tempfile::tempdir().unwrap();
        let sc = fresh(dir.path());
        run_text(&sc, StopReason::Stop);
        assert_eq!(sc.last_error(), None);
        let s = state(dir.path());
        assert_eq!(s["state"], "completed");
        assert_eq!(s["event"], "agent_end");
        assert_eq!(s["live"], false);
        assert_eq!(s["execution_state"], "terminal_ok");
        assert_eq!(s["final_response"]["text"], "끝");
        assert_eq!(s["worker_integration"]["status"], "completed");
        assert_eq!(s["terminal_persistence"]["status"], "completed");
        assert!(s["worker_integration"].get("correlation_id").is_none());
    }

    fn run_text_bg(sc: &BackgroundSidecar) {
        sc.observe(&AgentEvent::AgentStart);
        sc.observe(&AgentEvent::TurnStart);
        let done = assistant("끝", StopReason::Stop, 100, 20);
        sc.observe(&AgentEvent::MessageStart { message: done.clone() });
        sc.observe(&AgentEvent::MessageEnd { message: done.clone() });
        sc.observe(&AgentEvent::AgentEnd { messages: vec![done], stop_reason: None, maintenance_outcome: None });
    }

    #[test]
    fn 뒤로_미룬_쓰기도_같은_파일을_내고_flush하면_보인다() {
        let (sync_dir, bg_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let sync = fresh(sync_dir.path());
        run_text(&sync, StopReason::Stop);
        let bg = BackgroundSidecar::new(fresh(bg_dir.path()));
        bg.run_in_background();
        run_text_bg(&bg);
        bg.flush();
        let (a, b) = (state(sync_dir.path()), state(bg_dir.path()));
        for key in ["state", "event", "live", "execution_state", "receipt_state"] {
            assert_eq!(a[key], b[key], "{key}");
        }
        assert_eq!(a["final_response"]["text"], b["final_response"]["text"]);
        assert_eq!(b["terminal_persistence"]["status"], "completed");
        let log = |d: &Path| fs::read_to_string(session_root(d, "11111111-2222-3333-4444-555555555555").join("token-logs").join("token-log.jsonl")).unwrap();
        assert_eq!(log(bg_dir.path()).lines().count(), 1);
    }

    #[test]
    fn 뒤로_미룬_쓰기는_버리면_모두_비운다() {
        let dir = tempfile::tempdir().unwrap();
        {
            let bg = BackgroundSidecar::new(fresh(dir.path()));
            bg.run_in_background();
            run_text_bg(&bg);
        }
        assert_eq!(state(dir.path())["state"], "completed");
    }

    #[test]
    fn 뒤로_미루지_않으면_이벤트마다_바로_쓴다() {
        let dir = tempfile::tempdir().unwrap();
        let bg = BackgroundSidecar::new(fresh(dir.path()));
        bg.observe(&AgentEvent::AgentStart);
        assert_eq!(state(dir.path())["state"], "running");
    }

    #[test]
    fn 호스트가_준_실행_토큰은_후속_기록의_상관_id가_된다() {
        let dir = tempfile::tempdir().unwrap();
        let sc = fresh(dir.path());
        sc.set_run_token(Some("cmd:turn".into()));
        run_text(&sc, StopReason::Stop);
        let s = state(dir.path());
        assert_eq!(s["worker_integration"]["correlation_id"], "cmd:turn");
        assert_eq!(s["terminal_persistence"]["correlation_id"], "cmd:turn");
    }

    #[test]
    fn 브로커가_띄운_호스트는_토큰_로그와_상관_id를_쓰지_않는다() {
        let dir = tempfile::tempdir().unwrap();
        let sc = fresh(dir.path());
        sc.set_broker_form(true);
        sc.set_run_token(Some("cmd:turn".into()));
        run_text(&sc, StopReason::Stop);
        let s = state(dir.path());
        assert!(s["worker_integration"].get("correlation_id").is_none());
        assert!(s["terminal_persistence"].get("correlation_id").is_none());
        assert!(!session_root(dir.path(), "11111111-2222-3333-4444-555555555555").join("token-logs").exists());
    }

    #[test]
    fn 오류로_끝난_응답은_오류_상태이고_활동_칸이_없다() {
        let dir = tempfile::tempdir().unwrap();
        let sc = fresh(dir.path());
        run_text(&sc, StopReason::Error);
        let s = state(dir.path());
        assert_eq!(s["state"], "errored");
        assert_eq!(s["execution_state"], "failed");
        assert_eq!(s["receipt_state"], "absent");
        assert_eq!(s["error"]["code"], "agent_error");
        assert!(s.get("activity").is_none());
    }

    #[test]
    fn 도구_실행은_시작과_끝이_활동에_짝으로_남는다() {
        let dir = tempfile::tempdir().unwrap();
        let sc = fresh(dir.path());
        sc.observe(&AgentEvent::AgentStart);
        sc.observe(&AgentEvent::TurnStart);
        sc.observe(&AgentEvent::ToolExecutionStart { tool_call_id: "c1".into(), tool_name: "bash".into(), args: json!({}), intent: None, non_dispatched: false });
        let a = state(dir.path())["activity"].clone();
        assert_eq!((a["tool"].as_str(), a["phase"].as_str(), a["active_tool_count"].as_u64()), (Some("bash"), Some("started"), Some(1)));
        sc.observe(&AgentEvent::ToolExecutionEnd { tool_call_id: "c1".into(), tool_name: "bash".into(), result: json!({}), is_error: true });
        let a = state(dir.path())["activity"].clone();
        assert_eq!((a["phase"].as_str(), a["outcome"].as_str(), a["active_tool_count"].as_u64()), (Some("finished"), Some("failure"), Some(0)));
        assert_eq!(a["seq"], 2);
    }

    #[test]
    fn 실행되지_않은_호출은_활동을_바꾸지_않는다() {
        let dir = tempfile::tempdir().unwrap();
        let sc = fresh(dir.path());
        sc.observe(&AgentEvent::AgentStart);
        sc.observe(&AgentEvent::TurnStart);
        let before = state(dir.path());
        sc.observe(&AgentEvent::ToolExecutionStart { tool_call_id: "x".into(), tool_name: "nope".into(), args: json!({}), intent: None, non_dispatched: true });
        sc.observe(&AgentEvent::ToolExecutionEnd { tool_call_id: "x".into(), tool_name: "nope".into(), result: json!({}), is_error: true });
        assert_eq!(state(dir.path()), before);
    }

    #[test]
    fn 토큰_로그는_호출마다_한_줄이고_번호는_세션이_바뀌면_다시_센다() {
        let dir = tempfile::tempdir().unwrap();
        let sc = fresh(dir.path());
        run_text(&sc, StopReason::Stop);
        run_text(&sc, StopReason::Stop);
        let log = session_root(dir.path(), "11111111-2222-3333-4444-555555555555").join("token-logs").join("token-log.jsonl");
        let lines: Vec<Value> = fs::read_to_string(&log).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 2);
        assert_eq!((lines[0]["turn"].as_u64(), lines[1]["turn"].as_u64()), (Some(1), Some(2)));
        assert_eq!((lines[0]["subagentId"].as_str(), lines[0]["agent"].as_str(), lines[0]["totalTokens"].as_u64()), (Some("root"), Some("main"), Some(120)));
        assert!(lines[0].get("cost").is_none());
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&log).unwrap().permissions().mode() & 0o777, 0o600);
        sc.rebind(dir.path(), "99999999-2222-3333-4444-555555555555", None);
        run_text(&sc, StopReason::Stop);
        let other = session_root(dir.path(), "99999999-2222-3333-4444-555555555555").join("token-logs").join("token-log.jsonl");
        let first: Value = serde_json::from_str(fs::read_to_string(other).unwrap().lines().next().unwrap()).unwrap();
        assert_eq!(first["turn"], 1);
    }

    #[test]
    fn 쓴_뒤_잠금_파일은_풀린_표지로_남고_잠금_폴더는_비어_있다() {
        let dir = tempfile::tempdir().unwrap();
        let sc = fresh(dir.path());
        run_text(&sc, StopReason::Stop);
        let root = session_root(dir.path(), "11111111-2222-3333-4444-555555555555");
        let lock: Value = serde_json::from_str(fs::read_to_string(root.join("runtime").join("runtime-state.json.lock")).unwrap().trim()).unwrap();
        assert_eq!(lock["released"], true);
        assert_eq!(fs::read_dir(root.join("locks")).unwrap().count(), 0);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(root.join("runtime")).unwrap().permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn 망가진_활동_스냅숏은_도구_이벤트로_덮어쓰지_않는다() {
        let dir = tempfile::tempdir().unwrap();
        let sc = fresh(dir.path());
        sc.observe(&AgentEvent::AgentStart);
        let file = session_root(dir.path(), "11111111-2222-3333-4444-555555555555").join("runtime").join("runtime-state.json");
        let mut raw: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        raw["activity"] = json!({
            "seq": 1,
            "last_activity_at": "2026-01-01T00:00:00.000Z",
            "tool": "bash",
            "phase": "started",
            "outcome": null,
            "elapsed_ms": null,
            "active_tool_count": 99,
            "active_tools": [],
            "in_flight": []
        });
        fs::write(&file, format!("{raw}\n")).unwrap();
        sc.observe(&AgentEvent::ToolExecutionStart { tool_call_id: "c1".into(), tool_name: "bash".into(), args: json!({}), intent: None, non_dispatched: false });
        assert!(sc.last_error().as_deref().is_some_and(|e| e.contains("malformed")), "{:?}", sc.last_error());
        assert_eq!(state(dir.path())["activity"]["active_tool_count"], 99);
    }
}

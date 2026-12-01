//! `skill_discovery`·`skill` 도구. 원본 `tools/skill-discovery.ts`·`tools/skill.ts`.
//!
//! - `skill_discovery`: 번들 워크플로 스킬 4종과 프로젝트(`.gjc/skills`)·사용자(`<agentDir>/skills`)·`skills.customDirectories`
//!   스킬의 얇은 메타데이터를 JSON(펜스로 감쌈)으로 돌려준다. 발견 규칙은 [`discovery`]에 있다.
//! - `skill`: 이름으로 스킬을 골라 SKILL.md 본문을 펜스로 감싼 사용자 메시지로 만들어 현재 턴에 끼워 넣는다
//!   (원본 `sendCustomMessage(..., {deliverAs: "steer"})`). 전달 통로는 [`SkillBridge`]다.
//!
//! # 네이티브 워크플로 상태
//! 상태 파일·`gjc state` 명령·활성화 심기는 [`WorkflowHooks`]로 호출자(`gjc-cli`의 `workflow_state`)가 맡는다.
//! 연결이 없으면 [`SkillBridge`]로 알려 준 진행 중 스킬·단계에 단계 가드만 적용하고, 상태 넘김 명령
//! (`handoff`·`approve-execution`)은 기본 구현이 실패(status 127)를 돌려준다. 원본도 그 명령이 실패하면 같은 오류 문구로 도구를 실패시킨다.
//!
//! # 미구현(원본이 "없을 때" 하는 동작으로 처리)
//! - GJC 플러그인(서브스킬 활성화 인자 `--<arg>`, 서브스킬 주입 블록, 광고 블록): 설치된 플러그인이 없는 것으로 본다.
//!   원본은 그 경우 인자를 그대로 두고 주입·광고 블록을 붙이지 않는다.
//! - 마켓플레이스 플러그인 스킬, 고립 홈 경로 정규화 — [`discovery`] 머리말 참고.
//! - 등록 조건: 원본은 `skill.enabled === false`이면 `skill_discovery`를, 메시지 통로가 없거나 스킬이 0개면 `skill`을
//!   만들지 않는다. 그 판단은 등록하는 쪽 몫이다.

pub mod bundled;
pub mod discovery;
pub mod frontmatter;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use gjc_core::{AgentTool, ToolContext, ToolError, ToolResult};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::hashline::exec::wrap_untrusted_content;
use crate::hashline::js_trim;
pub use discovery::SkillPolicy;
use discovery::{DiscoverOptions, LoadedSkill, SourceScope};

const DISCOVERY_DESCRIPTION: &str = include_str!("skill/skill_discovery.description.txt");
const SKILL_DESCRIPTION: &str = include_str!("skill/skill.description.txt");

/// 스킬 프롬프트 사용자 메시지의 사용자 지정 종류(`SKILL_PROMPT_MESSAGE_TYPE`).
pub const SKILL_PROMPT_MESSAGE_TYPE: &str = "skill-prompt";

// ───────────────────────────── 환경·통로 ─────────────────────────────

/// 진행 중인 스킬 프롬프트(원본 `getActiveSkillState`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveSkill {
    pub skill: String,
    pub session_id: Option<String>,
}

/// `skill` 도구가 현재 턴에 끼워 넣는 메시지(원본 `sendCustomMessage` 인자). `display: true`, `attribution: "user"`,
/// `triggerTurn: false`, `deliverAs: "steer"`로 전달해야 한다.
#[derive(Debug, Clone)]
pub struct SkillPromptMessage {
    /// 펜스로 감싼 SKILL.md 본문 + `\n\n---\n\nSkill: <경로>[\nUser: <인자>]`.
    pub content: String,
    /// `{name, path, args?, lineCount}`.
    pub details: Value,
}

/// `gjc state …` 실행 결과(원본 `runNativeStateCommand`).
#[derive(Debug, Clone)]
pub struct NativeStateOutcome {
    pub status: i32,
    pub stderr: String,
}

/// 세션과의 연결. 원본 `ToolSession`의 `sendCustomMessage`·`getActiveSkillState`·`getActiveSkillPhase`·`getSessionId`.
pub trait SkillBridge: Send + Sync {
    /// 메시지를 현재 턴에 끼워 넣는다. 실패는 오류 문구.
    fn send_skill_prompt(&self, message: SkillPromptMessage) -> Result<(), String>;
    /// 진행 중인 스킬 프롬프트. 없으면 `None`.
    fn active_skill(&self) -> Option<ActiveSkill> {
        None
    }
    /// 진행 중인 번들 워크플로 스킬의 `current_phase`. 알 수 없으면 `None`(원본은 `running`으로 본다).
    fn active_skill_phase(&self) -> Option<String> {
        None
    }
    /// 네이티브 워크플로 상태 명령 실행. 기본 구현은 이 재구현에 그 상태가 없음을 실패로 알린다.
    fn run_native_state(&self, _args: &[String]) -> NativeStateOutcome {
        NativeStateOutcome { status: 127, stderr: "native workflow state (`gjc state`) is not available in gjc-native".to_string() }
    }
    /// ralplan 최종 승인이 이미 있는지(`hasSanctionedRalplanFinalAdmissionForHandoff`). 상태가 없으니 기본 `false`.
    fn has_sanctioned_ralplan_final_admission(&self, _session_id: &str) -> bool {
        false
    }
}

/// 가장 단순한 통로: 보낸 메시지를 쌓아 두고 실행기가 루프의 steering 시점에 [`SkillPromptQueue::drain`]으로 꺼내 현재 턴에 넣는다.
/// 꺼낸 스킬이 진행 중 스킬이 된다(원본은 그 메시지의 `message_start`에서 `#activeSkillState`를 세운다). 실행이 끝나면
/// 실행기가 [`SkillPromptQueue::clear_active`]로 지운다(원본은 `agent_end`에서 지운다).
#[derive(Default)]
pub struct SkillPromptQueue {
    state: Arc<Mutex<QueueState>>,
}

/// 네이티브 워크플로 상태 연결(원본 `gjc state`·`ensureWorkflowSkillActivationState`·`getActiveSkillPhase`).
/// [`SkillPromptQueue::set_hooks`]로 달면 번들 워크플로 스킬의 활성화가 [`WorkflowHooks::activated`]로 이어진다.
pub trait WorkflowHooks: Send + Sync {
    /// skill-prompt 메시지가 시작됐다(원본 `message_start`): 질문 도구를 바로 붙인다.
    fn prompt_started(&self, skill: &str);
    /// 번들 워크플로 스킬 활성화가 반영됐다(모드 상태 심기). 원본은 skill-prompt가 시작되고 한참 뒤 비동기로 한다.
    fn activated(&self, skill: &str, args: &str);
    /// 모드 상태의 `current_phase`. 상태 파일이 없으면 `None`.
    fn phase(&self, skill: &str) -> Option<String>;
    /// `gjc state …` 실행.
    fn run_state(&self, args: &[String]) -> NativeStateOutcome;
    /// ralplan 최종 승인이 이미 있는지.
    fn has_sanctioned_ralplan_final_admission(&self, session_id: &str) -> bool;
}

#[derive(Default)]
struct QueueState {
    pending: Vec<SkillPromptMessage>,
    active: Option<ActiveSkill>,
    phase: Option<String>,
    session_id: Option<String>,
    hooks: Option<Arc<dyn WorkflowHooks>>,
    /// 워크플로 활성화가 반영되기까지 걸리는 시간(원본은 잠금 파일을 쓰는 비동기 쓰기라 수십~수백 ms가 든다).
    settle: std::time::Duration,
    /// 지연 활성화 묶음의 순번(꺼낼 때 하나씩 늘린다)과 마지막으로 반영한 순번.
    commit_seq: u64,
    applied_seq: u64,
}

fn initial_phase(skill: &str) -> Option<&'static str> {
    match skill {
        "deep-interview" => Some("interviewing"),
        "ultragoal" => Some("goal-planning"),
        "ralplan" => Some("planner"),
        "autoresearch" => Some("intake"),
        _ => None,
    }
}

impl SkillPromptQueue {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    /// 워크플로 상태 연결을 단다. `settle`은 활성화가 반영되기까지의 지연이다: 그 사이에는 진행 중 스킬 표지도 모드 상태도 이전 그대로다
    /// (원본 실측: skill-prompt가 시작되고 약 250ms 뒤에 표지와 상태 파일이 함께 바뀐다).
    pub fn set_hooks(&self, hooks: Arc<dyn WorkflowHooks>, settle: std::time::Duration) {
        let mut s = self.lock();
        s.hooks = Some(hooks);
        s.settle = settle;
    }
    /// 활성화 반영 지연만 바꾼다(시험이 실행 시간보다 긴 지연으로 "실행 끝 → 늦은 활성화" 차례를 고정할 때).
    pub fn set_settle(&self, settle: std::time::Duration) {
        self.lock().settle = settle;
    }
    /// 쌓인 메시지를 보낸 순서대로 꺼낸다. 꺼낸 마지막 스킬이 진행 중 스킬이 되고, 번들 워크플로 스킬이면 단계는 그 초기 단계다
    /// (원본 `ensureWorkflowSkillActivationState`가 모드 상태에 적는 값, `initialPhaseForSkill`).
    /// 워크플로 연결이 달려 있으면 번들 스킬의 활성화는 `settle` 뒤에 따로 반영한다(실행이 끝나도 취소되지 않는다).
    pub fn drain(&self) -> Vec<SkillPromptMessage> {
        let mut s = self.lock();
        let taken = std::mem::take(&mut s.pending);
        let hooked = s.hooks.is_some();
        if let Some(h) = s.hooks.clone() {
            for name in taken.iter().filter_map(|m| m.details.get("name").and_then(Value::as_str)).filter(|n| initial_phase(n).is_some()) {
                h.prompt_started(name);
            }
        }
        let mut last_plain: Option<String> = None;
        let mut delayed: Vec<(String, String)> = Vec::new();
        for m in &taken {
            let Some(name) = m.details.get("name").and_then(Value::as_str) else { continue };
            if hooked && initial_phase(name).is_some() {
                let args = m.details.get("args").and_then(Value::as_str).unwrap_or("").to_string();
                delayed.push((name.to_string(), args));
                last_plain = None;
            } else {
                last_plain = Some(name.to_string());
            }
        }
        // 지연 활성화는 꺼낸 순서대로 한 스레드에서 반영한다(원본 실측: 마지막으로 꺼낸 스킬이 이긴다).
        // 스레드를 스킬마다 띄우면 부하 아래에서 반영 순서가 뒤바뀔 수 있다. 앞 꺼냄의 늦은 반영이 뒤 꺼냄을 덮지 않도록 순번도 단다.
        if !delayed.is_empty() {
            s.commit_seq += 1;
            let (state, settle, seq) = (self.state.clone(), s.settle, s.commit_seq);
            std::thread::spawn(move || {
                std::thread::sleep(settle);
                for (name, args) in &delayed {
                    Self::commit(&state, name, args, seq);
                }
            });
        }
        if let Some(name) = last_plain {
            s.phase = initial_phase(&name).map(str::to_string);
            s.active = Some(ActiveSkill { skill: name, session_id: s.session_id.clone() });
        }
        taken
    }
    /// 활성화를 반영한다: 모드 상태를 심고(훅) 진행 중 스킬 표지를 세운다.
    fn commit(state: &Arc<Mutex<QueueState>>, name: &str, args: &str, seq: u64) {
        let hooks = state.lock().unwrap_or_else(|e| e.into_inner()).hooks.clone();
        if let Some(h) = &hooks {
            h.activated(name, args);
        }
        let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
        if seq < s.applied_seq {
            return;
        }
        s.applied_seq = seq;
        s.active = Some(ActiveSkill { skill: name.to_string(), session_id: s.session_id.clone() });
        s.phase = initial_phase(name).map(str::to_string);
    }
    /// 아직 꺼내지 않은 메시지 수.
    pub fn pending_len(&self) -> usize {
        self.lock().pending.len()
    }
    /// 꺼내지 못한 메시지를 버린다(실행이 끝나도록 남은 steering).
    pub fn clear_pending(&self) {
        self.lock().pending.clear();
    }
    pub fn set_session_id(&self, id: Option<String>) {
        self.lock().session_id = id;
    }
    /// 진행 중 스킬과 단계를 직접 지정한다(호스트가 상태 파일 등에서 읽은 값).
    pub fn set_active(&self, active: Option<ActiveSkill>, phase: Option<String>) {
        let mut s = self.lock();
        s.active = active;
        s.phase = phase;
    }
    pub fn clear_active(&self) {
        self.set_active(None, None);
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl SkillBridge for SkillPromptQueue {
    fn send_skill_prompt(&self, message: SkillPromptMessage) -> Result<(), String> {
        self.lock().pending.push(message);
        Ok(())
    }
    fn active_skill(&self) -> Option<ActiveSkill> {
        self.lock().active.clone()
    }
    fn active_skill_phase(&self) -> Option<String> {
        let (active, hooks, phase) = {
            let s = self.lock();
            (s.active.clone(), s.hooks.clone(), s.phase.clone())
        };
        match (hooks, active) {
            // 번들 워크플로 스킬의 단계는 모드 상태 파일이 정한다(원본 `getActiveSkillPhase`).
            (Some(h), Some(a)) if initial_phase(&a.skill).is_some() => h.phase(&a.skill),
            _ => phase,
        }
    }
    fn run_native_state(&self, args: &[String]) -> NativeStateOutcome {
        let hooks = self.lock().hooks.clone();
        match hooks {
            Some(h) => h.run_state(args),
            None => NativeStateOutcome { status: 127, stderr: "native workflow state (`gjc state`) is not available in gjc-native".to_string() },
        }
    }
    fn has_sanctioned_ralplan_final_admission(&self, session_id: &str) -> bool {
        let hooks = self.lock().hooks.clone();
        hooks.is_some_and(|h| h.has_sanctioned_ralplan_final_admission(session_id))
    }
}

/// 두 도구가 공유하는 실행 환경.
#[derive(Clone, Default)]
pub struct SkillEnv {
    pub cwd: PathBuf,
    /// 에이전트 디렉터리(`GJC_CODING_AGENT_DIR` 등으로 해석된 값). 비어 있으면 `<home>/<설정 디렉터리>/agent`.
    pub agent_dir: PathBuf,
    pub home: PathBuf,
    /// 설정 디렉터리 이름(`.gjc` 기본, `GJC_CONFIG_DIR`로 바뀜). 비어 있으면 `.gjc`.
    pub config_dir_name: String,
    /// `skills.*`·`disabledExtensions` 설정. 기본은 원본 기본값(발견 켜짐, 두 범위 신뢰).
    pub policy: SkillPolicy,
    /// `skill` 도구의 메시지 통로. 없으면 `skill`이 원본과 같은 오류로 실패한다.
    pub bridge: Option<Arc<dyn SkillBridge>>,
}

impl SkillEnv {
    pub fn new(cwd: impl Into<PathBuf>, agent_dir: impl Into<PathBuf>, home: impl Into<PathBuf>) -> Self {
        Self { cwd: cwd.into(), agent_dir: agent_dir.into(), home: home.into(), ..Self::default() }
    }
    pub fn with_policy(mut self, policy: SkillPolicy) -> Self {
        self.policy = policy;
        self
    }
    pub fn with_bridge(mut self, bridge: Arc<dyn SkillBridge>) -> Self {
        self.bridge = Some(bridge);
        self
    }
    pub fn with_config_dir_name(mut self, name: impl Into<String>) -> Self {
        self.config_dir_name = name.into();
        self
    }
}

fn cancelled(ctx: &ToolContext) -> Result<(), ToolError> {
    if ctx.cancel.is_cancelled() { Err(ToolError::new("Operation aborted")) } else { Ok(()) }
}

// ───────────────────────────── skill_discovery ─────────────────────────────

/// `skill_discovery` 도구.
pub struct SkillDiscoveryTool {
    env: SkillEnv,
}

impl SkillDiscoveryTool {
    pub fn new(env: SkillEnv) -> Self {
        Self { env }
    }
    /// 도구 목록에 넣는 형태(원본처럼 결과 마무리로 감싼다).
    pub fn shared(env: SkillEnv) -> Arc<dyn AgentTool> {
        crate::meta::WithMetaNotice::wrap(Arc::new(Self::new(env)))
    }
}

fn discover_text(env: &SkillEnv, cwd: &std::path::Path, args: &Value) -> Result<ToolResult, ToolError> {
    let query = args.get("query").and_then(Value::as_str);
    let source = match args.get("source") {
        None | Some(Value::Null) => SourceScope::All,
        Some(v) => v.as_str().and_then(SourceScope::parse).ok_or_else(|| ToolError::new("Invalid arguments: source must be one of all, project, user"))?,
    };
    let limit = args.get("limit").and_then(Value::as_f64);
    let result = discovery::discover_runtime_skills(&DiscoverOptions {
        cwd,
        home: &env.home,
        agent_dir: &env.agent_dir,
        config_dir_name: &env.config_dir_name,
        query,
        source,
        limit,
        offset: None,
        policy: &env.policy,
    });
    let mut details = Map::new();
    details.insert("candidates".into(), serde_json::to_value(&result.candidates).unwrap_or(Value::Null));
    details.insert("count".into(), json!(result.candidates.len()));
    if !result.diagnostics.is_empty() {
        details.insert("diagnostics".into(), json!(result.diagnostics));
    }
    if result.candidates.is_empty() {
        let notice = discovery::describe_disabled_skill_scopes(source, &env.policy).or_else(|| discovery::describe_no_skill_match(query, result.scanned)).or_else(|| {
            (result.scanned > 0 || !result.diagnostics.is_empty()).then(|| {
                format!(
                    "No skill candidates were returned ({} skill{} scanned); see diagnostics for filtered or skipped skills.",
                    result.scanned,
                    if result.scanned == 1 { "" } else { "s" }
                )
            })
        });
        if let Some(n) = notice {
            details.insert("notice".into(), Value::String(n));
        }
    }
    let details = Value::Object(details);
    let text = wrap_untrusted_content(&serde_json::to_string_pretty(&details).map_err(|e| ToolError::new(e.to_string()))?);
    Ok(ToolResult::text(text).with_details(details))
}

impl AgentTool for SkillDiscoveryTool {
    fn name(&self) -> &str {
        "skill_discovery"
    }

    fn description(&self) -> &str {
        DISCOVERY_DESCRIPTION
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"_i": {"type": "string"}, "query": {"description": "words to match against skill name, description, source, or use conditions; every term must appear (conjunctive substring), or one term must equal the exact skill name", "type": "string"}, "source": {"description": "skill source scope to search", "default": "all", "type": "string", "enum": ["all", "project", "user"]}, "limit": {"description": "maximum results", "default": 20, "type": "number", "minimum": 1, "maximum": 50}}, "additionalProperties": false})
    }

    fn execute<'a>(&'a self, _tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            cancelled(&ctx)?;
            let env = self.env.clone();
            // 원본 `ToolSession.cwd`는 `move_session` 뒤의 세션 cwd를 그대로 따른다: 호출 문맥의 cwd를 쓴다.
            let cwd = ctx.cwd.clone();
            let result = tokio::task::spawn_blocking(move || discover_text(&env, &cwd, &args)).await.map_err(crate::join_err)??;
            cancelled(&ctx)?;
            Ok(result)
        })
    }
}

// ───────────────────────────── skill ─────────────────────────────

/// `skill` 도구.
pub struct SkillTool {
    env: SkillEnv,
}

impl SkillTool {
    pub fn new(env: SkillEnv) -> Self {
        Self { env }
    }
    pub fn shared(env: SkillEnv) -> Arc<dyn AgentTool> {
        crate::meta::WithMetaNotice::wrap(Arc::new(Self::new(env)))
    }
}

const MAX_AVAILABLE_SKILL_NAMES: usize = 50;
const MAX_AVAILABLE_SKILL_CHARS: usize = 2048;

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// 원본 `formatAvailableSkills`.
fn format_available_skills(skills: &[LoadedSkill]) -> String {
    let mut names: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
    names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    names.dedup();
    let mut visible: Vec<&str> = Vec::new();
    let mut visible_chars = 0usize;
    for name in &names {
        if visible.len() >= MAX_AVAILABLE_SKILL_NAMES {
            break;
        }
        let separator = if visible.is_empty() { 0 } else { 2 };
        let omitted_after = names.len() - (visible.len() + 1);
        let marker = if omitted_after > 0 { utf16_len(&format!(", … (+{omitted_after} more)")) } else { 0 };
        if visible_chars + separator + utf16_len(name) + marker > MAX_AVAILABLE_SKILL_CHARS {
            break;
        }
        visible.push(name);
        visible_chars += separator + utf16_len(name);
    }
    let omitted = names.len() - visible.len();
    let marker = if omitted > 0 { format!("… (+{omitted} more)") } else { String::new() };
    if !visible.is_empty() && !marker.is_empty() {
        format!("{}, {marker}", visible.join(", "))
    } else if !visible.is_empty() {
        visible.join(", ")
    } else {
        marker
    }
}

/// 원본 `TERMINAL_PHASES`.
const TERMINAL_PHASES: [&str; 7] = ["complete", "completed", "handoff", "failed", "cancelled", "canceled", "inactive"];

/// 원본 `phasePermitsChain`(번들 워크플로 매니페스트의 종료 상태와 autoresearch 핸드오프 간선).
fn phase_permits_chain(skill: &str, phase: &str) -> bool {
    if TERMINAL_PHASES.contains(&phase) {
        return true;
    }
    let terminal: &[&str] = match skill {
        "deep-interview" => &["handoff", "complete"],
        "ralplan" => &["final", "handoff"],
        "ultragoal" => &["missing", "failed", "complete", "handoff"],
        "autoresearch" => &["complete", "failed", "cancelled", "handoff"],
        _ => return false,
    };
    if terminal.contains(&phase) {
        return true;
    }
    // autoresearch만: `handoff` 간선이 있는 모든 단계에서 넘길 수 있다.
    skill == "autoresearch" && ["intake", "research", "verdict"].contains(&phase)
}

fn is_glob_name(name: &str) -> bool {
    name.chars().any(|c| matches!(c, '*' | '?' | '[' | ']' | '{' | '}'))
}

// ── 스킬 프롬프트 만들기(원본 `buildSkillPromptMessage`·`frameSkillPromptWithinCap`) ──

/// 세션 저장 상한과 같은 글자 수(UTF-16 코드 유닛) 상한.
const SKILL_PROMPT_PERSIST_CAP: usize = 500_000;
const SKILL_FENCE_OVERHEAD: usize = "<untrusted-content>\n".len() + "\n</untrusted-content>".len();
const ESCAPED_CLOSER: &str = "&lt;/untrusted-content>";
const CLOSER_PREFIX: &[u8] = b"</untrusted-content";

fn slice_skill_head(value: &str, max_units: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for c in value.chars() {
        let u = c.len_utf16();
        if used + u > max_units {
            break;
        }
        out.push(c);
        used += u;
    }
    out
}

fn is_closer_whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0c)
}

/// `index`에서 시작하는 닫는 태그의 바이트 길이, 아니면 0. 원본 `measureCloser`.
fn measure_closer(value: &str, index: usize) -> usize {
    let b = value.as_bytes();
    let prefix = CLOSER_PREFIX.len();
    if index + prefix >= b.len() {
        return 0;
    }
    if !b[index..index + prefix].eq_ignore_ascii_case(CLOSER_PREFIX) {
        return 0;
    }
    let mut cursor = index + prefix;
    let first = b[cursor];
    if first == b'>' {
        return prefix + 1;
    }
    if !is_closer_whitespace(first) {
        return 0;
    }
    cursor += 1;
    while cursor < b.len() && is_closer_whitespace(b[cursor]) {
        cursor += 1;
    }
    if cursor < b.len() && b[cursor] == b'>' { cursor + 1 - index } else { 0 }
}

/// 원본 `boundSkillBody`: 닫는 태그를 이스케이프하면서 이스케이프 후 크기가 `budget`을 넘지 않게 앞부분만 남긴다.
fn bound_skill_body(body: &str, budget: usize) -> (String, bool) {
    if budget == 0 || body.is_empty() {
        return (String::new(), body.is_empty());
    }
    let escaped_units = utf16_len(ESCAPED_CLOSER);
    let mut out = String::new();
    let mut used = 0usize;
    let mut index = 0usize;
    while index < body.len() && used < budget {
        let closer = if body.as_bytes()[index] == b'<' { measure_closer(body, index) } else { 0 };
        if closer > 0 {
            if used + escaped_units > budget {
                break;
            }
            out.push_str(ESCAPED_CLOSER);
            used += escaped_units;
            index += closer;
            continue;
        }
        let start = index;
        let mut end = index;
        let mut taken = 0usize;
        while end < body.len() {
            let room = budget.saturating_sub(used + taken);
            if room == 0 {
                break;
            }
            if body.as_bytes()[end] == b'<' && measure_closer(body, end) > 0 {
                break;
            }
            let Some(c) = body[end..].chars().next() else { break };
            let u = c.len_utf16();
            if u > room {
                break;
            }
            end += c.len_utf8();
            taken += u;
        }
        if end == start {
            break;
        }
        out.push_str(&body[start..end]);
        used += taken;
        index = end;
    }
    (out, index >= body.len())
}

/// 원본 `frameSkillPromptWithinCap`: 펜스를 상한 안에 두고 본문과 꼬리말을 남긴다. `(메시지, 남은 본문)`.
fn frame_skill_prompt_within_cap(body: &str, suffix: &str, cap: usize) -> (String, String) {
    let payload = cap.saturating_sub(SKILL_FENCE_OVERHEAD);
    let (mut bounded, consumed_all) = bound_skill_body(body, payload);
    let suffix_kept;
    if consumed_all {
        suffix_kept = slice_skill_head(suffix, payload.saturating_sub(utf16_len(&bounded)));
    } else if utf16_len(suffix) <= payload {
        bounded = bound_skill_body(body, payload - utf16_len(suffix)).0;
        suffix_kept = suffix.to_string();
    } else {
        suffix_kept = slice_skill_head(suffix, payload / 2);
        bounded = bound_skill_body(body, payload - utf16_len(&suffix_kept)).0;
    }
    (format!("{}{}", wrap_untrusted_content(&bounded), suffix_kept), bounded)
}

/// 원본 `buildSkillPromptMessage`(플러그인 서브스킬 주입·광고 없음). `(메시지, lineCount)`.
fn build_skill_prompt_message(skill: &LoadedSkill, args: &str, cap: usize) -> Result<(String, Value), ToolError> {
    let content = skill.load_content().map_err(|e| ToolError::new(format!("skill tool: failed to read {}: {e}", skill.file_path)))?;
    let re = Regex::new(r"(?s)\A---\r?\n.*?\r?\n---\r?\n").map_err(|e| ToolError::new(e.to_string()))?;
    let stripped = re.replace(&content, "");
    let body = js_trim(&stripped);
    let trimmed_args = js_trim(args);
    let mut meta = format!("Skill: {}", skill.file_path);
    if !trimmed_args.is_empty() {
        meta.push_str(&format!("\nUser: {trimmed_args}"));
    }
    let suffix = format!("\n\n---\n\n{meta}");
    let (message, retained) = frame_skill_prompt_within_cap(body, &suffix, cap);
    let line_count = if retained.is_empty() { 0 } else { retained.split('\n').count() };
    let mut details = Map::new();
    details.insert("name".into(), Value::String(skill.name.clone()));
    details.insert("path".into(), Value::String(skill.file_path.clone()));
    if !trimmed_args.is_empty() {
        details.insert("args".into(), Value::String(trimmed_args.to_string()));
    }
    details.insert("lineCount".into(), json!(line_count));
    // 원본은 플러그인이 없어도 빈 `subskillActivationSet`을 메시지 세부에 싣는다(도구 결과 세부에는 없다).
    details.insert("subskillActivationSet".into(), json!([]));
    Ok((message, Value::Object(details)))
}

/// 원본 `AgentSession.invokeSkill`(SDK `skill.invoke`)의 프롬프트: 도구 경로와 같은 펜스·꼬리말·세부(인자는 다듬어 싣는다).
pub fn invocation_prompt(skill: &LoadedSkill, args: &str) -> Result<SkillPromptMessage, String> {
    let (content, details) = build_skill_prompt_message(skill, args, SKILL_PROMPT_PERSIST_CAP).map_err(|e| e.0)?;
    Ok(SkillPromptMessage { content, details })
}

fn run_skill(env: &SkillEnv, args: &Value, ctx: &ToolContext) -> Result<ToolResult, ToolError> {
    let terr = |m: String| ToolError::new(m);
    let Some(bridge) = env.bridge.clone() else {
        return Err(terr("skill tool: session has no custom-message bridge".into()));
    };
    let skills = discovery::session_skills(&ctx.cwd, &env.home, &env.config_dir_name, &env.agent_dir, &env.policy);
    let requested = js_trim(args.get("name").and_then(Value::as_str).unwrap_or("")).to_string();
    if requested.is_empty() {
        return Err(terr("skill tool: `name` is required".into()));
    }
    // 글롭·와일드카드 이름은 디스패치나 상태 변경 전에 즉시 거부한다.
    if is_glob_name(&requested) {
        return Err(terr(format!(
            "skill tool: \"{requested}\" is not a valid skill name. The name must be a single concrete skill (e.g. \"ralplan\"), not a glob or wildcard pattern. Pass one exact skill name as shown in /skill:<name>."
        )));
    }
    if discovery::is_canonical_workflow_alias(&requested) && discovery::skill_filesystem_identity(&requested) != requested.to_lowercase() {
        return Err(terr(format!("skill tool: refusing filesystem alias for bundled workflow skill \"{requested}\"")));
    }
    let active_state = bridge.active_skill();
    let active_skill = active_state.as_ref().map(|a| js_trim(&a.skill).to_string()).unwrap_or_default();
    if !active_skill.is_empty() && requested == active_skill {
        return Err(terr(format!(
            "skill tool: refusing to chain into currently active skill \"{requested}\". Follow the active skill instructions instead of invoking it recursively."
        )));
    }
    let skill = skills
        .iter()
        .find(|s| s.name == requested)
        .cloned()
        .or_else(|| discovery::find_runtime_skill_by_name(&ctx.cwd, &requested, &env.policy, &env.home, &env.config_dir_name, &env.agent_dir));
    let Some(skill) = skill else {
        let available = format_available_skills(&skills);
        let hint = if available.is_empty() {
            " Use skill_discovery to find project/user runtime skills.".to_string()
        } else {
            format!(" Available: {available}. Use skill_discovery to find project/user runtime skills.")
        };
        return Err(terr(format!("skill tool: unknown skill \"{requested}\".{hint}")));
    };

    // 단계 가드와 네이티브 핸드오프는 번들 워크플로 스킬에서 넘길 때만 적용된다.
    if !active_skill.is_empty() && discovery::CANONICAL_WORKFLOW_SKILLS.contains(&active_skill.as_str()) {
        let phase = js_trim(&bridge.active_skill_phase().unwrap_or_else(|| "running".to_string())).to_lowercase();
        if !phase_permits_chain(&active_skill, &phase) {
            return Err(terr(format!(
                "skill tool: refusing to chain from \"{active_skill}\" (phase={phase}) into \"{requested}\". Run gjc state {active_skill} handoff --to {requested} --json directly, or finalize the current skill first (gjc state {active_skill} write --input '{{\"current_phase\":\"handoff\"}}' --json) before chaining."
            )));
        }
        let session_id = active_state.as_ref().and_then(|a| a.session_id.as_deref()).map(|s| js_trim(s).to_string()).filter(|s| !s.is_empty());
        let no_detail = |s: &str| {
            let t = js_trim(s);
            if t.is_empty() { "no detail".to_string() } else { t.to_string() }
        };
        if active_skill == "ralplan" && requested == "ultragoal" {
            let Some(sid) = session_id.as_deref() else {
                return Err(terr("skill tool: Ralplan to Ultragoal handoff requires a session id".into()));
            };
            if !bridge.has_sanctioned_ralplan_final_admission(sid) {
                // 실행 승인 계보(`executionApprovalLineage`)를 알 수 없으므로 원본 기본 분기(`ralplan`)를 쓴다.
                let approval_args: Vec<String> = ["approve-execution", "--mode", "ralplan", "--session-id", sid, "--json"].iter().map(|s| (*s).to_string()).collect();
                let approval = bridge.run_native_state(&approval_args);
                if approval.status != 0 {
                    return Err(terr(format!("skill tool: Ralplan execution approval failed (status={}): {}", approval.status, no_detail(&approval.stderr))));
                }
            }
        }
        let mut handoff_args: Vec<String> = ["handoff", "--mode", &active_skill, "--to", &requested, "--json"].iter().map(|s| (*s).to_string()).collect();
        if let Some(sid) = &session_id {
            handoff_args.push("--session-id".into());
            handoff_args.push(sid.clone());
        }
        let handoff = bridge.run_native_state(&handoff_args);
        if handoff.status != 0 {
            return Err(terr(format!("skill tool: handoff failed (status={}): {}", handoff.status, no_detail(&handoff.stderr))));
        }
    }

    // 플러그인이 없으므로 활성화 인자는 소비되지 않고 인자는 그대로다.
    let call_args = js_trim(args.get("args").and_then(Value::as_str).unwrap_or("")).to_string();
    let (message, details) = build_skill_prompt_message(&skill, &call_args, SKILL_PROMPT_PERSIST_CAP)?;
    // 중단된 실행에는 프롬프트를 보내지 않는다(되살아나 사용자가 멈춘 실행을 재개하는 것을 막는다).
    cancelled(ctx)?;
    bridge.send_skill_prompt(SkillPromptMessage { content: message, details: details.clone() }).map_err(ToolError::new)?;

    let line_count = details.get("lineCount").cloned().unwrap_or(json!(0));
    let mut result_details = Map::new();
    for key in ["name", "path", "args", "lineCount"] {
        if let Some(v) = details.get(key) {
            result_details.insert(key.into(), v.clone());
        }
    }
    let mut summary = Map::new();
    summary.insert("callee".into(), Value::String(skill.name.clone()));
    summary.insert("path".into(), Value::String(skill.file_path.clone()));
    if let Some(a) = details.get("args") {
        summary.insert("args".into(), a.clone());
    }
    summary.insert("lineCount".into(), line_count);
    Ok(ToolResult::text(Value::Object(summary).to_string()).with_details(Value::Object(result_details)))
}

impl AgentTool for SkillTool {
    fn name(&self) -> &str {
        "skill"
    }

    fn description(&self) -> &str {
        SKILL_DESCRIPTION
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"_i": {"type": "string"}, "name": {"type": "string", "description": "skill name as it appears in /skill:<name>"}, "args": {"type": "string", "description": "argument string passed to the skill"}}, "required": ["name"], "additionalProperties": false})
    }

    fn execute<'a>(&'a self, _tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            cancelled(&ctx)?;
            let env = self.env.clone();
            tokio::task::spawn_blocking(move || run_skill(&env, &args, &ctx)).await.map_err(crate::join_err)?
        })
    }
}

#[cfg(test)]
mod tests;

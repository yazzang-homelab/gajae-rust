//! 목표 모드(goal mode): 목표 상태·집계·영속, `goal` 도구, 이어가기 판단, 호스트 제어 `mode.goal.operate`.
//!
//! 원본 대응: `goals/state.ts`(자료형·`normalizeGoal`), `goals/runtime.ts`(`GoalRuntime`: 전이·집계), `goals/tools/goal-tool.ts`
//! (`goal` 도구), `session/agent-session.ts`(`operateGoal` 15438, `#checkGoalCompletion` 26039, `#buildAutomaticGoalModeMessage`
//! 16204), `goals/continuation-timeout-guard.ts`, `modes/controllers/goal-mode-controller.ts`(완료 뒤 정리 `exit` 446, 복원 262).
//!
//! 상태는 [`GoalHandle`] 하나에 모이고 실행기(`runtime.rs`)·`goal` 도구·호스트 제어가 `Arc`로 같이 쓴다. 세션 파일을 쓰는 곳은
//! 실행기 하나뿐이라, 전이가 일으키는 쓰기·이벤트는 [`Effect`]로 쌓아 두었다가 실행기가 차례대로 비운다(원본의
//! `GoalRuntimeHost.persist`·`emit`).
//!
//! 원본과 다른 점:
//! - 사용량은 실행기가 assistant 메시지가 끝날 때마다 합계에 더한다(원본은 세션 통계를 그때그때 읽는다). 도구가 끝나는
//!   경계의 집계는 이벤트를 비우는 쪽이 도구 시작·끝 이벤트를 볼 때 하므로, 도구가 도는 중에 읽는 `goal get`의 토큰 수는
//!   직전 응답을 아직 못 본 값일 수 있다(도구 맨 앞에서 한 번 양보해 줄인다).
//! - 시간 초과 가드(`continuation-timeout-guard.ts`)는 원본에서 TUI 컨트롤러에만 연결돼 있고 호스트·print 경로에는 없다.
//!   여기서는 같은 판정을 호스트·print의 이어가기에도 건다. 같은 도구·같은 인자의 시간 초과가 이어가기 턴마다 두 번 거듭될 때만
//!   발동하므로 그런 일이 없으면 원본과 같다. 컨트롤러의 "도구 호출 없는 이어가기 턴 뒤 한 번 쉬기"는 옮기지 않았다
//!   (실측: 호스트는 글만 답해도 계속 이어 붙인다).
//! - ultragoal 보호 3종(`ultragoal-guard.ts`)은 옮기지 않았다.
//! - 이어가기 고리는 TUI의 800ms 타이머(`scheduleContinuation`)가 아니라 호스트·print 경로의 `#checkGoalCompletion`만 옮겼다.

use crate::print::last_assistant;
use futures::future::BoxFuture;
use gjc_core::{AgentEvent, AgentTool, AssistantContent, AssistantMessage, Concurrency, DeveloperMessage, Message, StopReason, ToolContext, ToolError, ToolResult, UserContent, UserContentBlock, now_ms};
use gjc_session::SessionManager;
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
};

const DESCRIPTION: &str = include_str!("../prompts/goal.md");
const ACTIVE_TEMPLATE: &str = include_str!("../prompts/goal-mode-active.md");
const CONTINUATION_TEMPLATE: &str = include_str!("../prompts/goal-continuation.md");

/// `goal` 도구의 `op` 인자 설명(원본 `goalSchema`).
const OP_DESCRIPTION: &str = "op: get | create | complete | drop | resume | pause — drop clears the active goal without exiting goal mode (tool stays callable for the next create); pause parks an active goal whose remaining work is blocked on human input so the autonomous continuation loop stops until resume";

/// 원본 `Goal["status"]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Active,
    Paused,
    Complete,
    Dropped,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Active => "active",
            Status::Paused => "paused",
            Status::Complete => "complete",
            Status::Dropped => "dropped",
        }
    }

    fn parse(text: &str) -> Option<Status> {
        // `normalizeGoal`: 옛 `budget-limited`는 active로 읽는다.
        match text {
            "active" | "budget-limited" => Some(Status::Active),
            "paused" => Some(Status::Paused),
            "complete" => Some(Status::Complete),
            "dropped" => Some(Status::Dropped),
            _ => None,
        }
    }
}

/// 원본 `GoalProvenance`.
#[derive(Clone, Debug, PartialEq)]
pub enum Provenance {
    User,
    Ultragoal { run_id: String, goal_id: String },
}

impl Provenance {
    fn to_json(&self) -> Value {
        match self {
            Provenance::User => json!({"source": "user"}),
            Provenance::Ultragoal { run_id, goal_id } => json!({"source": "ultragoal", "runId": run_id, "goalId": goal_id}),
        }
    }

    pub(crate) fn from_json(value: &Value) -> Option<Provenance> {
        let object = value.as_object()?;
        match object.get("source")?.as_str()? {
            "user" => Some(Provenance::User),
            "ultragoal" => Some(Provenance::Ultragoal { run_id: object.get("runId")?.as_str()?.to_string(), goal_id: object.get("goalId")?.as_str()?.to_string() }),
            _ => None,
        }
    }
}

/// 원본 `Goal`.
#[derive(Clone, Debug, PartialEq)]
pub struct Goal {
    pub id: String,
    pub objective: String,
    pub status: Status,
    pub tokens_used: u64,
    pub time_used_seconds: u64,
    pub created_at: u64,
    pub updated_at: u64,
    pub provenance: Option<Provenance>,
}

impl Goal {
    /// 원본 키 차례: id, objective, status, tokensUsed, timeUsedSeconds, createdAt, updatedAt, provenance.
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert("id".into(), json!(self.id));
        object.insert("objective".into(), json!(self.objective));
        object.insert("status".into(), json!(self.status.as_str()));
        object.insert("tokensUsed".into(), json!(self.tokens_used));
        object.insert("timeUsedSeconds".into(), json!(self.time_used_seconds));
        object.insert("createdAt".into(), json!(self.created_at));
        object.insert("updatedAt".into(), json!(self.updated_at));
        if let Some(provenance) = &self.provenance {
            object.insert("provenance".into(), provenance.to_json());
        }
        Value::Object(object)
    }

    /// 원본 `normalizeGoal`: 칸의 종류가 하나라도 틀리면 목표로 보지 않는다.
    pub fn from_json(value: &Value) -> Option<Goal> {
        let object = value.as_object()?;
        let number = |key: &str| object.get(key).and_then(Value::as_f64).filter(|n| n.is_finite()).map(|n| n.max(0.0) as u64);
        let provenance = match object.get("provenance") {
            None => None,
            Some(value) => Some(Provenance::from_json(value)?),
        };
        Some(Goal {
            id: object.get("id")?.as_str()?.to_string(),
            objective: object.get("objective")?.as_str()?.to_string(),
            status: Status::parse(object.get("status")?.as_str()?)?,
            tokens_used: number("tokensUsed")?,
            time_used_seconds: number("timeUsedSeconds")?,
            created_at: number("createdAt")?,
            updated_at: number("updatedAt")?,
            provenance,
        })
    }
}

/// 원본 `GoalModeState`.
#[derive(Clone, Debug, PartialEq)]
pub struct ModeState {
    pub enabled: bool,
    /// `mode: "exiting"`(완료한 목표가 정리를 기다린다). 아니면 `"active"`.
    pub exiting: bool,
    /// `reason: "completed"`.
    pub completed: bool,
    pub goal: Goal,
}

impl ModeState {
    /// 키 차례: enabled, mode, goal, reason(있으면).
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert("enabled".into(), json!(self.enabled));
        object.insert("mode".into(), json!(if self.exiting { "exiting" } else { "active" }));
        object.insert("goal".into(), self.goal.to_json());
        if self.completed {
            object.insert("reason".into(), json!("completed"));
        }
        Value::Object(object)
    }
}

/// 전이가 일으키는 쓰기와 이벤트. 실행기가 차례대로 비운다.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    /// `mode_change` 엔트리(`mode`: `goal` | `goal_paused` | `none`, `none`이면 `data`가 없다).
    Persist { mode: &'static str, goal: Option<Goal> },
    /// `goal_updated` 이벤트.
    Updated { goal: Option<Goal>, state: Option<ModeState> },
    /// 완료한 목표를 정리했다: `custom` 엔트리 `goal-completed`.
    Completed(Goal),
}

/// 도구가 끝나는 경계의 사용량 계(원본 `GoalTokenUsage`): input, output, cacheRead, cacheWrite.
type Counters = [u64; 4];

/// 원본 `goalTokenDelta`: cacheRead는 빼고 input·cacheWrite·output의 늘어난 몫만 센다.
fn token_delta(current: Counters, baseline: Counters) -> u64 {
    current[0].saturating_sub(baseline[0]) + current[3].saturating_sub(baseline[3]) + current[1].saturating_sub(baseline[1])
}

struct Turn {
    active_goal: Option<String>,
    baseline: Counters,
}

struct Wall {
    last_accounted_at: u64,
    active_goal: Option<String>,
}

// ───────────────────────── 시간 초과 가드 ─────────────────────────

/// 원본 `ToolOutcomeKind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolOutcomeKind {
    Timeout,
    Success,
    OtherError,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimeoutOutcome {
    pub tool_name: String,
    pub args_key: String,
    pub kind: ToolOutcomeKind,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TimeoutHoldState {
    pub held_snapshot_key: Option<String>,
    pub fingerprint: Option<String>,
    pub streak: u32,
}

/// 원본 `canonicalizeArgs` + `JSON.stringify`: 객체 키를 정렬해 같은 인자는 같은 글이 되게 한다.
pub fn canonical_args_key(args: &Value) -> String {
    fn canonical(value: &Value) -> Value {
        match value {
            Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
            Value::Object(object) => {
                let mut keys: Vec<&String> = object.keys().collect();
                keys.sort();
                Value::Object(keys.into_iter().map(|k| (k.clone(), canonical(&object[k]))).collect())
            }
            other => other.clone(),
        }
    }
    canonical(args).to_string()
}

/// 원본 `classifyToolOutcome`: 오류가 아니면 성공, 오류 글에 `timed out`·`timeout`이 낱말로 있으면 시간 초과.
pub fn classify_tool_outcome(is_error: bool, text: &str) -> ToolOutcomeKind {
    if !is_error {
        return ToolOutcomeKind::Success;
    }
    let lower = text.to_lowercase();
    let word = |needle: &str| {
        lower.match_indices(needle).any(|(at, _)| {
            let before = lower[..at].chars().next_back();
            let after = lower[at + needle.len()..].chars().next();
            let is_word = |c: char| c.is_alphanumeric() || c == '_';
            !before.is_some_and(is_word) && !after.is_some_and(is_word)
        })
    };
    if word("timed out") || word("timeout") { ToolOutcomeKind::Timeout } else { ToolOutcomeKind::OtherError }
}

/// 원본 `turnTimeoutFingerprint`: 턴의 도구 결과가 모두 같은 도구·같은 인자의 시간 초과일 때만 지문이 있다.
pub fn turn_timeout_fingerprint(outcomes: &[TimeoutOutcome]) -> Option<String> {
    let first = outcomes.first()?;
    if outcomes.iter().any(|o| o.kind != ToolOutcomeKind::Timeout || o.tool_name != first.tool_name || o.args_key != first.args_key) {
        return None;
    }
    Some(format!("{}\u{0}{}", first.tool_name, first.args_key))
}

/// 원본 `decideTimeoutHold`: 같은 지문·같은 목표 스냅샷이 두 턴 이어지면 멈춘다.
pub fn decide_timeout_hold(prev: &TimeoutHoldState, snapshot_key: &str, fingerprint: Option<&str>) -> (bool, TimeoutHoldState) {
    let Some(fingerprint) = fingerprint else {
        return (false, TimeoutHoldState::default());
    };
    let continues = prev.streak >= 1 && prev.fingerprint.as_deref() == Some(fingerprint) && prev.held_snapshot_key.as_deref() == Some(snapshot_key);
    let streak = if continues { prev.streak + 1 } else { 1 };
    (streak >= 2, TimeoutHoldState { held_snapshot_key: Some(snapshot_key.to_string()), fingerprint: Some(fingerprint.to_string()), streak })
}

#[derive(Default)]
struct Guard {
    hold: TimeoutHoldState,
    /// 다음 이어가기를 건너뛴다(사용자 프롬프트가 오거나 목표가 바뀌면 풀린다).
    suppress: bool,
    starts: HashMap<String, (String, String)>,
    outcomes: Vec<TimeoutOutcome>,
    unpaired: bool,
    snapshot_key: Option<String>,
    /// 지금 도는 실행이 이어가기 실행인가.
    continuation_in_flight: bool,
}

impl Guard {
    fn reset(&mut self) {
        self.hold = TimeoutHoldState::default();
        self.suppress = false;
    }
}

// ───────────────────────── 상태 ─────────────────────────

struct Inner {
    state: Option<ModeState>,
    usage: Counters,
    turn: Option<Turn>,
    wall: Wall,
    /// 도구 경계에서 메모리에만 더한 사용량이 아직 엔트리로 안 적혔다.
    pending_persist: bool,
    effects: Vec<Effect>,
    last_reminder_timestamp: Option<u64>,
    suppress_after_abort: Option<String>,
    /// 마지막으로 싣은 `goal-mode-context`의 서명(목표 id, 글).
    injected: Option<(String, String)>,
    guard: Guard,
    seq: u64,
}

/// 원본 `Snowflake.next()`의 모양: 16자리 16진수(시각 42비트 + 순번 22비트).
const SNOWFLAKE_EPOCH: u64 = 1_420_070_400_000;
const MAX_SEQ: u64 = 0x3f_ffff;

pub struct GoalHandle {
    inner: Mutex<Inner>,
    /// 시험이 시각을 고정한다.
    clock: Option<Arc<AtomicU64>>,
}

fn lock(inner: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// 원본 `validateGoalObjective`.
fn validate_objective(objective: &str, op: &str) -> Result<String, String> {
    let trimmed = objective.trim();
    if trimmed.is_empty() {
        return Err(format!("objective is required when op={op}"));
    }
    if trimmed == "/goal" {
        return Err("objective must describe the goal; `/goal` is the command name, not a goal objective".into());
    }
    Ok(trimmed.to_string())
}

/// 원본 `escapeXmlText`.
pub fn escape_xml_text(input: &str) -> String {
    input.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn render_prompt(template: &str, goal: &Goal) -> String {
    gjc_session::template::render(template, &json!({"objective": escape_xml_text(&goal.objective)})).unwrap_or_default()
}

impl Inner {
    fn has_accounting(&self) -> bool {
        self.state.as_ref().is_some_and(|s| s.enabled && s.goal.status == Status::Active)
    }

    fn snapshot_key(goal: &Goal) -> String {
        format!("{}\u{0}{}", goal.id, goal.objective)
    }

    /// 원본 `#commitState`. 억제 해제는 컨트롤러의 `goal_updated` 처리(`goal-mode-controller.ts` 209–231)다.
    fn commit(&mut self, state: Option<ModeState>, persist: Option<&'static str>, emit: bool) {
        let key = state.as_ref().map(|s| Self::snapshot_key(&s.goal));
        if self.guard.hold.held_snapshot_key.is_some() && self.guard.hold.held_snapshot_key != key {
            self.guard.reset();
        }
        if !state.as_ref().is_some_and(|s| s.enabled) {
            self.guard.reset();
        }
        self.state = state.clone();
        if let Some(mode) = persist {
            self.pending_persist = false;
            self.effects.push(Effect::Persist { mode, goal: state.as_ref().map(|s| s.goal.clone()) });
        }
        if emit {
            self.effects.push(Effect::Updated { goal: state.as_ref().map(|s| s.goal.clone()), state });
        }
    }

    fn mark_active_accounting(&mut self, goal_id: &str, now: u64) {
        if self.wall.active_goal.as_deref() != Some(goal_id) {
            self.wall = Wall { last_accounted_at: now, active_goal: Some(goal_id.to_string()) };
        }
        let baseline = self.usage;
        match &mut self.turn {
            Some(turn) => {
                turn.active_goal = Some(goal_id.to_string());
                turn.baseline = baseline;
            }
            None => self.turn = Some(Turn { active_goal: Some(goal_id.to_string()), baseline }),
        }
    }

    fn clear_active_accounting(&mut self, now: u64) {
        self.wall = Wall { last_accounted_at: now, active_goal: None };
        if let Some(turn) = &mut self.turn {
            turn.active_goal = None;
        }
    }

    /// 원본 `#flushUsageLocked`. `persist`면 엔트리까지 적고, 아니면 메모리에만 더한다.
    fn flush(&mut self, persist: bool, now: u64) {
        let Some(mut state) = self.state.clone() else { return };
        if !state.enabled || state.goal.status != Status::Active {
            return;
        }
        let turn_active = self.turn.as_ref().is_some_and(|t| t.active_goal.as_deref() == Some(state.goal.id.as_str()));
        let wall_active = self.wall.active_goal.as_deref() == Some(state.goal.id.as_str());
        if !turn_active && !wall_active {
            return;
        }
        let tokens = if turn_active { self.turn.as_ref().map_or(0, |t| token_delta(self.usage, t.baseline)) } else { 0 };
        let seconds = if wall_active { now.saturating_sub(self.wall.last_accounted_at) / 1000 } else { 0 };
        if tokens == 0 && seconds == 0 {
            if persist && self.pending_persist {
                self.pending_persist = false;
                self.effects.push(Effect::Persist { mode: "goal", goal: Some(state.goal) });
            }
            return;
        }
        state.goal.tokens_used += tokens;
        state.goal.time_used_seconds += seconds;
        state.goal.updated_at = now;
        if turn_active && let Some(turn) = &mut self.turn {
            turn.baseline = self.usage;
        }
        if wall_active && seconds > 0 {
            self.wall.last_accounted_at += seconds * 1000;
        }
        self.commit(Some(state), persist.then_some("goal"), true);
        self.pending_persist = !persist;
    }

    fn new_goal(&mut self, objective: String, provenance: Provenance, now: u64) -> ModeState {
        self.seq = (self.seq + 1) & MAX_SEQ;
        let id = format!("{:016x}", (now.saturating_sub(SNOWFLAKE_EPOCH) << 22) | self.seq);
        ModeState {
            enabled: true,
            exiting: false,
            completed: false,
            goal: Goal { id, objective, status: Status::Active, tokens_used: 0, time_used_seconds: 0, created_at: now, updated_at: now, provenance: Some(provenance) },
        }
    }
}

impl GoalHandle {
    /// `usage`는 세션에 이미 쌓인 사용량(input, output, cacheRead, cacheWrite).
    pub fn new(usage: [u64; 4]) -> Arc<GoalHandle> {
        Arc::new(Self::build(usage, None))
    }

    fn build(usage: Counters, clock: Option<Arc<AtomicU64>>) -> GoalHandle {
        let seed = uuid::Uuid::new_v4();
        let seq = u64::from(u32::from_le_bytes([seed.as_bytes()[0], seed.as_bytes()[1], seed.as_bytes()[2], seed.as_bytes()[3]])) & MAX_SEQ;
        let inner = Inner {
            state: None,
            usage,
            turn: None,
            wall: Wall { last_accounted_at: clock.as_ref().map_or_else(now_ms, |c| c.load(Ordering::SeqCst)), active_goal: None },
            pending_persist: false,
            effects: Vec::new(),
            last_reminder_timestamp: None,
            suppress_after_abort: None,
            injected: None,
            guard: Guard::default(),
            seq,
        };
        GoalHandle { inner: Mutex::new(inner), clock }
    }

    #[cfg(test)]
    fn for_test(clock: &Arc<AtomicU64>) -> GoalHandle {
        Self::build([0; 4], Some(clock.clone()))
    }

    fn now(&self) -> u64 {
        self.clock.as_ref().map_or_else(now_ms, |c| c.load(Ordering::SeqCst))
    }

    /// 쌓인 쓰기·이벤트를 꺼낸다.
    pub fn take_effects(&self) -> Vec<Effect> {
        std::mem::take(&mut lock(&self.inner).effects)
    }

    pub fn state(&self) -> Option<ModeState> {
        lock(&self.inner).state.clone()
    }

    // ── 전이 (원본 `GoalRuntime`) ──

    /// 원본 `createGoal`.
    pub fn create(&self, objective: &str) -> Result<ModeState, String> {
        self.create_with(objective, Provenance::User)
    }

    /// 원본 `createGoal({objective, provenance})`: 출처를 정해 만든다(울트라골 목표 모드 요청).
    pub fn create_with(&self, objective: &str, provenance: Provenance) -> Result<ModeState, String> {
        let objective = validate_objective(objective, "create")?;
        let now = self.now();
        let mut inner = lock(&self.inner);
        if inner.state.as_ref().is_some_and(|s| !matches!(s.goal.status, Status::Dropped | Status::Complete)) {
            return Err("cannot create a new goal because this session already has a goal".into());
        }
        let state = inner.new_goal(objective, provenance, now);
        inner.mark_active_accounting(&state.goal.id, now);
        inner.commit(Some(state.clone()), Some("goal"), true);
        Ok(state)
    }

    /// 원본 `replaceGoal`: 활성 목표를 새 목표로 바꾼다(대화형 `/goal set`).
    pub fn replace(&self, objective: &str) -> Result<ModeState, String> {
        let objective = validate_objective(objective, "replace")?;
        let now = self.now();
        let mut inner = lock(&self.inner);
        if !inner.state.as_ref().is_some_and(|s| s.enabled && s.goal.status == Status::Active) {
            return Err("cannot replace goal because no goal is active".into());
        }
        inner.flush(true, now);
        let state = inner.new_goal(objective, Provenance::User, now);
        inner.mark_active_accounting(&state.goal.id, now);
        inner.commit(Some(state.clone()), Some("goal"), true);
        Ok(state)
    }

    /// 원본 `resumeGoal`.
    pub fn resume(&self) -> Result<ModeState, String> {
        let now = self.now();
        let mut inner = lock(&self.inner);
        let Some(mut state) = inner.state.clone() else { return Err("No paused goal.".into()) };
        if state.goal.status == Status::Complete {
            return Err("Goal is already complete.".into());
        }
        state.enabled = true;
        state.exiting = false;
        state.completed = false;
        state.goal.status = Status::Active;
        state.goal.updated_at = now;
        inner.mark_active_accounting(&state.goal.id, now);
        inner.commit(Some(state.clone()), Some("goal"), true);
        Ok(state)
    }

    /// 원본 `pauseGoal`: 목표가 없으면 아무 일도 없다(`None`).
    pub fn pause(&self) -> Result<Option<ModeState>, String> {
        let now = self.now();
        let mut inner = lock(&self.inner);
        inner.flush(false, now);
        let Some(mut state) = inner.state.clone() else { return Ok(None) };
        if state.goal.status != Status::Active {
            return Err(format!("cannot pause a goal that is not active (current status: {})", state.goal.status.as_str()));
        }
        state.enabled = false;
        state.exiting = false;
        state.completed = false;
        state.goal.status = Status::Paused;
        state.goal.updated_at = now;
        inner.clear_active_accounting(now);
        inner.commit(Some(state.clone()), Some("goal_paused"), true);
        Ok(Some(state))
    }

    /// 원본 `dropGoal`: 목표가 없으면 `None`.
    pub fn drop_goal(&self) -> Option<Goal> {
        let now = self.now();
        let mut inner = lock(&self.inner);
        inner.flush(true, now);
        let state = inner.state.clone()?;
        let mut dropped = state.goal.clone();
        dropped.status = Status::Dropped;
        dropped.updated_at = now;
        inner.clear_active_accounting(now);
        let mut shown = state;
        shown.enabled = false;
        shown.goal = dropped.clone();
        inner.effects.push(Effect::Updated { goal: Some(dropped.clone()), state: Some(shown) });
        inner.commit(None, Some("none"), false);
        Some(dropped)
    }

    /// 원본 `completeGoalFromTool`.
    pub fn complete(&self) -> Result<Goal, String> {
        let now = self.now();
        let mut inner = lock(&self.inner);
        inner.flush(false, now);
        let Some(mut state) = inner.state.clone() else { return Err("cannot complete goal because no goal is active".into()) };
        match state.goal.status {
            Status::Complete => return Err("goal is already complete".into()),
            Status::Dropped => return Err("cannot complete a dropped goal".into()),
            _ => {}
        }
        state.enabled = false;
        state.goal.status = Status::Complete;
        state.goal.updated_at = now;
        state.exiting = true;
        state.completed = true;
        inner.clear_active_accounting(now);
        inner.commit(Some(state.clone()), Some("goal"), true);
        Ok(state.goal)
    }

    /// 원본 `onThreadResumed`(복원): 목표를 되살리고 집계를 켠다. 엔트리는 적지 않는다.
    pub fn restore(&self, goal: Goal, enabled: bool) {
        let now = self.now();
        let mut inner = lock(&self.inner);
        let mut state = ModeState { enabled, exiting: false, completed: false, goal };
        if state.goal.status == Status::Active {
            state.enabled = true;
        }
        if state.enabled && state.goal.status == Status::Active {
            inner.mark_active_accounting(&state.goal.id, now);
        } else {
            inner.clear_active_accounting(now);
        }
        inner.commit(Some(state), None, true);
    }

    /// 세션 엔트리에서 마지막 목표 상태를 읽어 되살린다(원본 `restoreFromSession`: `{enabled: mode === "goal", mode: "active", goal}`).
    /// `goal`·`goal_paused`가 아닌 `none`으로 끝났거나 목표가 못 읽히면 아무것도 하지 않는다.
    pub fn restore_from_session(&self, session: &SessionManager) {
        let Some(entry) = session.entries().iter().rev().find(|e| e.kind == "mode_change") else { return };
        let mode = entry.field("mode").and_then(Value::as_str).unwrap_or("");
        if mode != "goal" && mode != "goal_paused" {
            return;
        }
        if let Some(goal) = entry.field("data").and_then(|d| d.get("goal")).and_then(Goal::from_json) {
            self.restore(goal, mode == "goal");
        }
    }

    // ── 호스트 제어 (원본 `operateGoal`) ──

    /// `mode.goal.operate`. 돌려주는 값이 `None`이면 응답에 `result`가 없다. 오류 글은 원본 그대로다.
    pub fn operate(&self, op: Option<&Value>, objective: Option<&Value>) -> Result<Option<Value>, String> {
        match op.and_then(Value::as_str) {
            Some("create") => {
                // 원본은 `objective ?? ""`를 `trim()`한다. 글이 아닌 값은 JS 엔진의 TypeError 문구가 그대로 나간다(실측: Bun).
                let text = match objective {
                    None | Some(Value::Null) => "",
                    Some(Value::String(s)) => s.as_str(),
                    Some(_) => return Err("e.trim is not a function. (In 'e.trim()', 'e.trim' is undefined)".into()),
                };
                self.create(text).map(|s| Some(s.to_json()))
            }
            Some("get") => Ok(self.state().map(|s| s.to_json())),
            Some("resume") => self.resume().map(|s| Some(s.to_json())),
            Some("pause") => self.pause().map(|s| s.map(|s| s.to_json())),
            Some("complete") => self.complete().map(|g| Some(g.to_json())),
            Some("drop") => Ok(self.drop_goal().map(|g| g.to_json())),
            _ => Ok(None),
        }
    }

    // ── 집계 훅 (원본 `GoalRuntime.on*`) ──

    /// 새 실행이 시작된다. 이어가기 실행이면 가드가 그 실행의 도구 결과를 모은다. 사용자 프롬프트는 억제를 푼다
    /// (`goal-mode-controller.ts` 203: 합성이 아닌 사용자 메시지 시작).
    pub fn begin_run(&self, continuation: bool) {
        let mut inner = lock(&self.inner);
        if !continuation {
            inner.guard.reset();
        }
        inner.guard.continuation_in_flight = continuation;
        inner.guard.starts.clear();
        inner.guard.outcomes.clear();
        inner.guard.unpaired = false;
        inner.guard.snapshot_key = inner.state.as_ref().map(|s| Inner::snapshot_key(&s.goal));
    }

    /// 에이전트 이벤트를 보고 집계·가드를 갱신한다. 이벤트를 비우는 쪽이 이벤트마다 부른다.
    pub fn observe(&self, event: &AgentEvent) {
        let now = self.now();
        let mut inner = lock(&self.inner);
        match event {
            // `onTurnStart`: 턴의 바탕 사용량을 잡고 집계를 목표에 건다.
            AgentEvent::TurnStart => {
                let baseline = inner.usage;
                inner.turn = Some(Turn { active_goal: None, baseline });
                if let Some(state) = inner.state.clone()
                    && state.enabled
                    && state.goal.status == Status::Active
                {
                    if let Some(turn) = &mut inner.turn {
                        turn.active_goal = Some(state.goal.id.clone());
                    }
                    if inner.wall.active_goal.as_deref() != Some(state.goal.id.as_str()) {
                        inner.wall = Wall { last_accounted_at: now, active_goal: Some(state.goal.id) };
                    }
                }
            }
            AgentEvent::MessageEnd { message: Message::Assistant(a) } => {
                inner.usage[0] += a.usage.input;
                inner.usage[1] += a.usage.output;
                inner.usage[2] += a.usage.cache_read;
                inner.usage[3] += a.usage.cache_write;
            }
            AgentEvent::ToolExecutionStart { tool_call_id, tool_name, args, .. } => {
                inner.guard.starts.insert(tool_call_id.clone(), (tool_name.clone(), canonical_args_key(args)));
            }
            AgentEvent::ToolExecutionEnd { tool_call_id, result, is_error, .. } => {
                match inner.guard.starts.remove(tool_call_id) {
                    Some((tool_name, args_key)) => {
                        let text = result_text(result);
                        inner.guard.outcomes.push(TimeoutOutcome { tool_name, args_key, kind: classify_tool_outcome(*is_error, &text) });
                    }
                    None => inner.guard.unpaired = true,
                }
                // `onToolCompleted`/`onGoalToolCompleted`: 도구 경계는 메모리에만 더한다(원본 이슈 #5949).
                if inner.has_accounting() {
                    inner.flush(false, now);
                }
            }
            // `onAgentEnd`.
            AgentEvent::AgentEnd { .. } => {
                if inner.has_accounting() {
                    inner.flush(true, now);
                }
                inner.turn = None;
            }
            _ => {}
        }
    }

    /// 실행이 사용자 취소로 끝났다(원본 `onTaskAborted` + `abort()`의 한 번 건너뛰기 표시).
    pub fn on_aborted(&self) {
        let now = self.now();
        let mut inner = lock(&self.inner);
        let Some(state) = inner.state.clone() else {
            inner.turn = None;
            return;
        };
        if !state.enabled || state.goal.status != Status::Active {
            inner.turn = None;
            return;
        }
        inner.suppress_after_abort = Some(state.goal.id.clone());
        inner.flush(false, now);
        inner.turn = None;
        let Some(mut state) = inner.state.clone() else { return };
        if !state.enabled || state.goal.status != Status::Active {
            return;
        }
        state.goal.updated_at = now;
        inner.mark_active_accounting(&state.goal.id, now);
        inner.commit(Some(state), Some("goal"), true);
    }

    // ── 이어가기 ──

    /// 이어가기 실행이 끝났다: 시간 초과 가드를 갱신한다(원본 `goal-mode-controller.ts` 232–256).
    fn settle_guard(inner: &mut Inner) {
        if inner.guard.continuation_in_flight {
            let fingerprint = if !inner.guard.starts.is_empty() || inner.guard.unpaired { None } else { turn_timeout_fingerprint(&inner.guard.outcomes) };
            let snapshot_key = inner.guard.snapshot_key.clone().unwrap_or_default();
            let (hold, next) = decide_timeout_hold(&inner.guard.hold, &snapshot_key, fingerprint.as_deref());
            inner.guard.hold = next;
            if hold {
                inner.guard.suppress = true;
            }
            inner.guard.continuation_in_flight = false;
        } else {
            inner.guard.hold = TimeoutHoldState::default();
        }
    }

    /// 실행이 끝난 뒤 이어갈 일: `assistant`는 실행의 마지막 응답(원본 `#checkGoalCompletion`).
    /// 이어가야 하면 이력에만 붙일 알림 메시지를 낸다(세션에는 적지 않고 이벤트도 없다).
    /// [`GoalHandle::continuation_reminder`]가 이 응답에 알림을 낼지 상태를 바꾸지 않고 미리 본다. 실행 루프가 `agent_end`에서
    /// 할 일 알림이 뒤따를지(그러면 그 `agent_end`를 내지 않는다) 가를 때 쓴다. 판정은 `settle_guard`를 흉내 낸다.
    pub fn would_remind(&self, assistant: &AssistantMessage) -> bool {
        let inner = lock(&self.inner);
        let Some(state) = inner.state.as_ref().filter(|s| s.enabled && s.goal.status == Status::Active) else {
            return false;
        };
        let held = inner.guard.continuation_in_flight && {
            let fingerprint = if !inner.guard.starts.is_empty() || inner.guard.unpaired { None } else { turn_timeout_fingerprint(&inner.guard.outcomes) };
            decide_timeout_hold(&inner.guard.hold, inner.guard.snapshot_key.as_deref().unwrap_or_default(), fingerprint.as_deref()).0
        };
        !(inner.guard.suppress || held || inner.last_reminder_timestamp == Some(assistant.timestamp) || inner.suppress_after_abort.as_ref() == Some(&state.goal.id))
    }

    /// 목표가 일시정지 상태인가(원본 `getGoalModeState()?.goal.status === "paused"`: 할 일 알림을 건너뛴다).
    pub fn is_paused(&self) -> bool {
        lock(&self.inner).state.as_ref().is_some_and(|s| s.goal.status == Status::Paused)
    }

    pub fn continuation_reminder(&self, assistant: &AssistantMessage) -> Option<Message> {
        let mut inner = lock(&self.inner);
        Self::settle_guard(&mut inner);
        let state = inner.state.clone();
        let Some(state) = state.filter(|s| s.enabled && s.goal.status == Status::Active) else {
            inner.last_reminder_timestamp = None;
            inner.suppress_after_abort = None;
            return None;
        };
        if inner.guard.suppress || inner.last_reminder_timestamp == Some(assistant.timestamp) {
            return None;
        }
        inner.last_reminder_timestamp = Some(assistant.timestamp);
        let reminder = [
            "<system-reminder>",
            "You stopped while a goal is still active and uncleared.",
            "Continue working on the active goal until it is verified complete, paused, or dropped.",
            "",
            &render_prompt(CONTINUATION_TEMPLATE, &state.goal),
            "</system-reminder>",
        ]
        .join("\n");
        if let Some(aborted) = inner.suppress_after_abort.take()
            && aborted == state.goal.id
        {
            return None;
        }
        Some(Message::Developer(DeveloperMessage { content: UserContent::Blocks(vec![UserContentBlock::text(reminder)]), attribution: Some("agent".into()), timestamp: now_ms() }))
    }

    /// 원본 `buildContinuationPrompt`: 활성 목표의 이어가기 안내문(대화형 `/goal resume` 뒤 타이머가 쓴다).
    pub fn continuation_prompt(&self) -> Option<String> {
        let state = lock(&self.inner).state.clone().filter(|s| s.enabled && s.goal.status == Status::Active)?;
        Some(render_prompt(CONTINUATION_TEMPLATE, &state.goal))
    }

    /// 완료한 목표의 정리(원본 컨트롤러 `exit({reason: "completed"})`): `mode_change none`과 `goal-completed` 엔트리.
    /// 정리할 것이 있었으면 `true`.
    pub fn exit_if_exiting(&self) -> bool {
        let mut inner = lock(&self.inner);
        let Some(state) = inner.state.clone().filter(|s| s.exiting) else { return false };
        inner.state = None;
        inner.effects.push(Effect::Persist { mode: "none", goal: None });
        inner.effects.push(Effect::Completed(state.goal));
        inner.guard.reset();
        true
    }

    // ── 목표 모드 컨텍스트 ──

    /// 이번 프롬프트에 싣을 `goal-mode-context` 글. 목표가 바뀌었거나 아직 안 실었을 때만 있다(원본 `#buildAutomaticGoalModeMessage`).
    pub fn context_message(&self) -> Option<String> {
        let mut inner = lock(&self.inner);
        let Some(state) = inner.state.clone().filter(|s| s.enabled && s.goal.status == Status::Active) else {
            inner.injected = None;
            return None;
        };
        let content = render_prompt(ACTIVE_TEMPLATE, &state.goal);
        let signature = (state.goal.id.clone(), content.clone());
        if inner.injected.as_ref() == Some(&signature) {
            return None;
        }
        inner.injected = Some(signature);
        Some(content)
    }

    /// 원본 `#buildGoalModeMessage`(→ `buildActivePrompt`): 서명을 건드리지 않고 지금 목표의 컨텍스트 글을 만든다.
    /// steer로 보내는 컨텍스트(`sendGoalModeContext`)가 쓴다. 그래서 다음 프롬프트는 자동 컨텍스트를 따로 싣는다.
    pub fn active_prompt(&self) -> Option<String> {
        let inner = lock(&self.inner);
        inner.state.as_ref().filter(|s| s.enabled && s.goal.status == Status::Active).map(|s| render_prompt(ACTIVE_TEMPLATE, &s.goal))
    }

    /// 압축·정리로 이력이 바뀌어 앞서 실은 컨텍스트가 빠졌을 수 있다: 다음 프롬프트가 다시 싣는다(원본 `#resetInjectedContextSignatures`).
    pub fn reset_context_signature(&self) {
        lock(&self.inner).injected = None;
    }
}

/// 도구 결과(`{content: [{type: "text", text}]}`)의 글(원본 `toResultText`).
fn result_text(result: &Value) -> String {
    let Some(blocks) = result.get("content").and_then(Value::as_array) else { return String::new() };
    blocks.iter().filter(|b| b.get("type").and_then(Value::as_str) == Some("text")).filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n")
}

/// 이어가기 판단에 쓰는 마지막 응답: 오류·취소로 끝났거나 도구 호출이 남았으면 이어가지 않는다.
pub fn settled_assistant(messages: &[Message]) -> Option<&AssistantMessage> {
    let last = last_assistant(messages)?;
    if matches!(last.stop_reason, StopReason::Error | StopReason::Aborted) || last.content.iter().any(|c| matches!(c, AssistantContent::ToolCall(_))) {
        return None;
    }
    Some(last)
}

// ───────────────────────── 도구 ─────────────────────────

/// 원본 `GoalTool`.
pub struct GoalTool {
    goal: Arc<GoalHandle>,
}

impl GoalTool {
    pub fn shared(goal: Arc<GoalHandle>) -> Arc<dyn AgentTool> {
        Arc::new(GoalTool { goal })
    }

    fn response(&self, op: &str, goal: Option<Goal>) -> ToolResult {
        let text = match &goal {
            None => "No active goal.".to_string(),
            Some(g) => format!("Goal: {}\nStatus: {}\nTokens used: {}", g.objective, g.status.as_str(), g.tokens_used),
        };
        ToolResult::text(text).with_details(json!({"op": op, "goal": goal.as_ref().map(Goal::to_json)}))
    }

    /// 원본 `executeGoalOperation`.
    fn run(&self, args: &Value) -> Result<ToolResult, ToolError> {
        let object = args.as_object().ok_or_else(|| ToolError::new("Missing required parameter: op"))?;
        if object.contains_key("token_budget") || object.contains_key("tokenBudget") {
            return Err(ToolError::new("token_budget is not supported for goals"));
        }
        let op = object.get("op").and_then(Value::as_str).ok_or_else(|| ToolError::new("Missing required parameter: op"))?;
        let err = ToolError::new;
        let goal = match op {
            "get" => self.goal.state().map(|s| s.goal),
            "create" => {
                let objective = object.get("objective").and_then(Value::as_str).unwrap_or("");
                Some(self.goal.create(objective).map_err(err)?.goal)
            }
            "resume" => Some(self.goal.resume().map_err(err)?.goal),
            "pause" => self.goal.pause().map_err(err)?.map(|s| s.goal),
            "drop" => self.goal.drop_goal(),
            "complete" => Some(self.goal.complete().map_err(err)?),
            other => return Err(ToolError::new(format!("Invalid goal op: {other}"))),
        };
        Ok(self.response(op, goal))
    }
}

impl AgentTool for GoalTool {
    fn name(&self) -> &str {
        "goal"
    }
    fn description(&self) -> &str {
        DESCRIPTION
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "op": {"type": "string", "enum": ["create", "get", "complete", "resume", "drop", "pause"], "description": OP_DESCRIPTION},
                "objective": {"type": "string", "description": "goal objective"},
            },
            "required": ["op"],
            "additionalProperties": false,
        })
    }
    fn concurrency(&self) -> Concurrency {
        Concurrency::Shared
    }
    fn execute<'a>(&'a self, _tool_call_id: &'a str, args: Value, _ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            // 직전 응답의 사용량을 이벤트를 비우는 쪽이 먼저 더할 틈을 준다.
            tokio::task::yield_now().await;
            self.run(&args)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handle() -> (GoalHandle, Arc<AtomicU64>) {
        let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
        (GoalHandle::for_test(&clock), clock)
    }

    fn persisted(effects: &[Effect]) -> Vec<&'static str> {
        effects.iter().filter_map(|e| if let Effect::Persist { mode, .. } = e { Some(*mode) } else { None }).collect()
    }

    fn assistant_with_stop(stop: StopReason, timestamp: u64) -> AssistantMessage {
        let mut a = AssistantMessage::empty("openai-completions", "mock", "m");
        a.stop_reason = stop;
        a.timestamp = timestamp;
        a
    }

    #[test]
    fn 만들면_활성_상태와_원본_모양의_json이_된다() {
        let (goal, _) = handle();
        let state = goal.create("  시험 목표  ").unwrap();
        assert_eq!(state.goal.objective, "시험 목표", "앞뒤 공백은 잘라야 합니다");
        let json = state.to_json();
        assert_eq!(json.as_object().unwrap().keys().collect::<Vec<_>>(), ["enabled", "mode", "goal"]);
        assert_eq!(json["enabled"], json!(true));
        assert_eq!(json["mode"], json!("active"));
        assert_eq!(json["goal"].as_object().unwrap().keys().collect::<Vec<_>>(), ["id", "objective", "status", "tokensUsed", "timeUsedSeconds", "createdAt", "updatedAt", "provenance"]);
        assert_eq!(json["goal"]["provenance"], json!({"source": "user"}));
        let id = json["goal"]["id"].as_str().unwrap();
        assert!(id.len() == 16 && id.chars().all(|c| c.is_ascii_hexdigit()), "id는 16자리 16진수여야 합니다: {id}");
    }

    #[test]
    fn 만들기_오류_문구는_원본과_같다() {
        let (goal, _) = handle();
        assert_eq!(goal.create("").unwrap_err(), "objective is required when op=create");
        assert_eq!(goal.create("   ").unwrap_err(), "objective is required when op=create");
        assert_eq!(goal.create("/goal").unwrap_err(), "objective must describe the goal; `/goal` is the command name, not a goal objective");
        goal.create("하나").unwrap();
        assert_eq!(goal.create("둘").unwrap_err(), "cannot create a new goal because this session already has a goal");
    }

    #[test]
    fn 일시정지와_재개와_완료의_전이와_오류() {
        let (goal, clock) = handle();
        assert_eq!(goal.resume().unwrap_err(), "No paused goal.");
        assert_eq!(goal.complete().unwrap_err(), "cannot complete goal because no goal is active");
        assert_eq!(goal.pause().unwrap(), None, "목표가 없을 때의 일시정지는 조용히 끝나야 합니다");
        assert_eq!(goal.drop_goal(), None);
        goal.create("목표").unwrap();
        clock.fetch_add(2500, Ordering::SeqCst);
        let paused = goal.pause().unwrap().unwrap();
        assert!(!paused.enabled && paused.goal.status == Status::Paused);
        assert_eq!(paused.goal.time_used_seconds, 2, "경과한 초가 일시정지 때 더해져야 합니다");
        assert_eq!(goal.pause().unwrap_err(), "cannot pause a goal that is not active (current status: paused)");
        let resumed = goal.resume().unwrap();
        assert!(resumed.enabled && resumed.goal.status == Status::Active);
        let done = goal.complete().unwrap();
        assert_eq!(done.status, Status::Complete);
        let state = goal.state().unwrap();
        assert!(state.exiting && state.completed && !state.enabled, "완료하면 정리를 기다리는 exiting이어야 합니다");
        assert_eq!(state.to_json()["reason"], json!("completed"));
        assert_eq!(goal.complete().unwrap_err(), "goal is already complete");
        assert_eq!(goal.resume().unwrap_err(), "Goal is already complete.");
        goal.create("새 목표").expect("완료한 목표 뒤에는 새로 만들 수 있어야 합니다");
    }

    #[test]
    fn 버리면_상태가_없어지고_버린_목표를_돌려준다() {
        let (goal, _) = handle();
        goal.create("목표").unwrap();
        goal.take_effects();
        let dropped = goal.drop_goal().unwrap();
        assert_eq!(dropped.status, Status::Dropped);
        assert!(goal.state().is_none());
        let effects = goal.take_effects();
        assert!(matches!(&effects[0], Effect::Updated { goal: Some(g), state: Some(s) } if g.status == Status::Dropped && !s.enabled), "버림은 goal_updated가 먼저 나가야 합니다");
        assert_eq!(effects[1], Effect::Persist { mode: "none", goal: None });
        goal.create("다시").expect("버린 뒤에는 새로 만들 수 있어야 합니다");
    }

    #[test]
    fn 전이마다_원본_차례로_엔트리와_이벤트가_쌓인다() {
        let (goal, _) = handle();
        goal.create("목표").unwrap();
        assert_eq!(persisted(&goal.take_effects()), ["goal"]);
        goal.pause().unwrap();
        let effects = goal.take_effects();
        assert_eq!(persisted(&effects), ["goal_paused"]);
        assert!(matches!(effects[0], Effect::Persist { .. }) && matches!(effects[1], Effect::Updated { .. }), "엔트리를 적은 다음 이벤트를 냅니다");
        goal.resume().unwrap();
        goal.complete().unwrap();
        assert_eq!(persisted(&goal.take_effects()), ["goal", "goal"]);
        assert!(goal.exit_if_exiting());
        let effects = goal.take_effects();
        assert_eq!(persisted(&effects), ["none"]);
        assert!(matches!(&effects[1], Effect::Completed(g) if g.objective == "목표"));
        assert!(!goal.exit_if_exiting(), "정리는 한 번뿐이어야 합니다");
        assert!(goal.state().is_none());
    }

    #[test]
    fn 토큰은_턴_바탕_뒤에_늘어난_input_output_cache_write만_센다() {
        assert_eq!(token_delta([10, 5, 100, 2], [4, 1, 50, 1]), 6 + 1 + 4, "cacheRead는 빼야 합니다");
        assert_eq!(token_delta([1, 1, 1, 1], [5, 5, 5, 5]), 0, "줄어든 값은 0으로 막아야 합니다");
    }

    #[test]
    fn 집계는_도구_경계에서_메모리에_더하고_실행_끝에서_엔트리를_적는다() {
        let (goal, _) = handle();
        goal.create("목표").unwrap();
        goal.take_effects();
        goal.observe(&AgentEvent::TurnStart);
        let mut a = assistant_with_stop(StopReason::Stop, 1);
        a.usage.input = 30;
        a.usage.output = 12;
        a.usage.cache_read = 999;
        goal.observe(&AgentEvent::MessageEnd { message: Message::Assistant(a) });
        goal.observe(&AgentEvent::ToolExecutionEnd { tool_call_id: "t".into(), tool_name: "bash".into(), result: json!({}), is_error: false });
        let effects = goal.take_effects();
        assert!(persisted(&effects).is_empty(), "도구 경계는 엔트리를 적지 않습니다(원본 이슈 5949)");
        assert_eq!(goal.state().unwrap().goal.tokens_used, 42);
        let mut b = assistant_with_stop(StopReason::Stop, 2);
        b.usage.input = 8;
        goal.observe(&AgentEvent::MessageEnd { message: Message::Assistant(b) });
        goal.observe(&AgentEvent::AgentEnd { messages: Vec::new(), stop_reason: None, maintenance_outcome: None });
        let effects = goal.take_effects();
        assert_eq!(persisted(&effects), ["goal"], "실행 끝에서 적어야 합니다");
        assert_eq!(goal.state().unwrap().goal.tokens_used, 50);
    }

    #[test]
    fn 일시정지한_목표는_집계하지_않는다() {
        let (goal, clock) = handle();
        goal.create("목표").unwrap();
        goal.pause().unwrap();
        goal.take_effects();
        clock.fetch_add(10_000, Ordering::SeqCst);
        goal.observe(&AgentEvent::TurnStart);
        let mut a = assistant_with_stop(StopReason::Stop, 1);
        a.usage.input = 77;
        goal.observe(&AgentEvent::MessageEnd { message: Message::Assistant(a) });
        goal.observe(&AgentEvent::AgentEnd { messages: Vec::new(), stop_reason: None, maintenance_outcome: None });
        let state = goal.state().unwrap();
        assert_eq!((state.goal.tokens_used, state.goal.time_used_seconds), (0, 0));
        assert!(goal.take_effects().is_empty());
    }

    #[test]
    fn 이어가기는_활성일_때만_같은_응답에는_한_번만() {
        let (goal, _) = handle();
        let answer = assistant_with_stop(StopReason::Stop, 10);
        assert!(goal.continuation_reminder(&answer).is_none(), "목표가 없으면 이어가지 않습니다");
        goal.create("유지목표").unwrap();
        let reminder = goal.continuation_reminder(&answer).expect("활성 목표는 이어가야 합니다");
        let Message::Developer(d) = &reminder else { panic!("developer 메시지여야 합니다") };
        let text = d.content.joined_text();
        assert!(text.starts_with("<system-reminder>\nYou stopped while a goal is still active and uncleared.\nContinue working on the active goal until it is verified complete, paused, or dropped.\n\n<!-- Hidden continuation steer."), "{text}");
        assert!(text.contains("<objective>\n유지목표\n</objective>"));
        assert!(text.ends_with("\n</system-reminder>"), "닫는 태그 앞은 개행 하나여야 합니다");
        assert!(goal.continuation_reminder(&answer).is_none(), "같은 응답에는 한 번만 이어갑니다");
        assert!(goal.continuation_reminder(&assistant_with_stop(StopReason::Stop, 11)).is_some(), "새 응답이면 다시 이어갑니다");
    }

    #[test]
    fn 일시정지와_완료_뒤에는_이어가지_않는다() {
        let (goal, _) = handle();
        goal.create("목표").unwrap();
        goal.pause().unwrap();
        assert!(goal.continuation_reminder(&assistant_with_stop(StopReason::Stop, 1)).is_none());
        goal.resume().unwrap();
        assert!(goal.continuation_reminder(&assistant_with_stop(StopReason::Stop, 2)).is_some());
        goal.complete().unwrap();
        assert!(goal.continuation_reminder(&assistant_with_stop(StopReason::Stop, 3)).is_none());
    }

    #[test]
    fn 오류나_취소로_끝난_응답과_도구_호출이_남은_응답은_이어가지_않는다() {
        let stopped = Message::Assistant(assistant_with_stop(StopReason::Stop, 1));
        assert!(settled_assistant(std::slice::from_ref(&stopped)).is_some());
        assert!(settled_assistant(&[Message::Assistant(assistant_with_stop(StopReason::Error, 1))]).is_none());
        assert!(settled_assistant(&[Message::Assistant(assistant_with_stop(StopReason::Aborted, 1))]).is_none());
        assert!(settled_assistant(&[]).is_none());
    }

    #[test]
    fn 취소한_뒤의_첫_이어가기는_한_번_건너뛴다() {
        let (goal, _) = handle();
        goal.create("목표").unwrap();
        goal.observe(&AgentEvent::TurnStart);
        goal.on_aborted();
        assert!(persisted(&goal.take_effects()).contains(&"goal"), "취소는 상태를 한 번 더 적습니다");
        assert!(goal.continuation_reminder(&assistant_with_stop(StopReason::Stop, 1)).is_none(), "취소 직후의 알림은 건너뜁니다");
        assert!(goal.continuation_reminder(&assistant_with_stop(StopReason::Stop, 2)).is_some(), "그다음은 다시 이어갑니다");
    }

    #[test]
    fn 시간_초과가_같은_도구와_인자로_두_번_거듭되면_이어가기를_멈춘다() {
        let timeout = |name: &str| TimeoutOutcome { tool_name: name.into(), args_key: canonical_args_key(&json!({"b": 1, "a": 2})), kind: ToolOutcomeKind::Timeout };
        assert_eq!(canonical_args_key(&json!({"b": 1, "a": {"d": 1, "c": 2}})), r#"{"a":{"c":2,"d":1},"b":1}"#);
        assert_eq!(classify_tool_outcome(true, "Command timed out after 5s"), ToolOutcomeKind::Timeout);
        assert_eq!(classify_tool_outcome(true, "no such file"), ToolOutcomeKind::OtherError);
        assert_eq!(classify_tool_outcome(true, "timeouts everywhere"), ToolOutcomeKind::OtherError, "낱말 경계를 지켜야 합니다");
        assert_eq!(classify_tool_outcome(false, "timeout"), ToolOutcomeKind::Success);
        assert_eq!(turn_timeout_fingerprint(&[]), None);
        assert_eq!(turn_timeout_fingerprint(&[timeout("bash"), timeout("read")]), None, "도구가 다르면 지문이 없습니다");
        let print = turn_timeout_fingerprint(&[timeout("bash"), timeout("bash")]).unwrap();
        let (hold, next) = decide_timeout_hold(&TimeoutHoldState::default(), "k", Some(&print));
        assert!(!hold && next.streak == 1, "첫 번째는 멈추지 않습니다");
        let (hold, next) = decide_timeout_hold(&next, "k", Some(&print));
        assert!(hold && next.streak == 2, "두 번째에서 멈춥니다");
        let (hold, _) = decide_timeout_hold(&next, "다른 목표", Some(&print));
        assert!(!hold, "목표 스냅샷이 다르면 다시 셉니다");
        assert_eq!(decide_timeout_hold(&next, "k", None), (false, TimeoutHoldState::default()));
    }

    #[test]
    fn 이어가기_턴이_같은_시간_초과를_거듭하면_알림을_내지_않고_사용자_프롬프트가_풀어_준다() {
        let (goal, _) = handle();
        goal.create("목표").unwrap();
        let run = |n: u64| {
            goal.begin_run(true);
            goal.observe(&AgentEvent::ToolExecutionStart { tool_call_id: format!("t{n}"), tool_name: "bash".into(), args: json!({"command": "sleep 99"}), intent: None, non_dispatched: false });
            goal.observe(&AgentEvent::ToolExecutionEnd { tool_call_id: format!("t{n}"), tool_name: "bash".into(), result: json!({"content": [{"type": "text", "text": "Command timed out"}]}), is_error: true });
            goal.continuation_reminder(&assistant_with_stop(StopReason::Stop, n))
        };
        assert!(run(1).is_some());
        assert!(run(2).is_none(), "같은 시간 초과가 두 번 거듭되면 멈춰야 합니다");
        assert!(goal.continuation_reminder(&assistant_with_stop(StopReason::Stop, 3)).is_none(), "멈춘 동안은 계속 건너뜁니다");
        goal.begin_run(false);
        assert!(goal.continuation_reminder(&assistant_with_stop(StopReason::Stop, 4)).is_some(), "사용자 프롬프트가 억제를 풉니다");
    }

    #[test]
    fn 목표_컨텍스트는_목표가_바뀔_때만_싣는다() {
        let (goal, _) = handle();
        assert!(goal.context_message().is_none());
        goal.create("<목표> & 더").unwrap();
        let content = goal.context_message().expect("처음에는 싣습니다");
        assert!(content.starts_with("<goal_context>\nGoal mode is active."), "{content}");
        assert!(content.contains("<objective>\n&lt;목표&gt; &amp; 더\n</objective>"), "목표 글은 XML로 이스케이프합니다: {content}");
        assert!(content.ends_with("</goal_context>"));
        assert!(goal.context_message().is_none(), "같은 목표는 다시 싣지 않습니다");
        goal.reset_context_signature();
        assert!(goal.context_message().is_some(), "서명을 비우면 다시 싣습니다");
        goal.pause().unwrap();
        assert!(goal.context_message().is_none(), "일시정지 중에는 싣지 않습니다");
    }

    #[test]
    fn 호스트_제어_응답은_원본_모양이다() {
        let (goal, _) = handle();
        let op = |op: &str, objective: Option<Value>| goal.operate(Some(&json!(op)), objective.as_ref());
        assert_eq!(op("get", None), Ok(None), "목표가 없을 때의 get은 result가 없습니다");
        assert_eq!(goal.operate(Some(&json!("bogus")), None), Ok(None));
        assert_eq!(goal.operate(None, None), Ok(None));
        assert_eq!(op("create", None).unwrap_err(), "objective is required when op=create");
        assert_eq!(op("create", Some(json!(5))).unwrap_err(), "e.trim is not a function. (In 'e.trim()', 'e.trim' is undefined)");
        assert_eq!(op("create", Some(Value::Null)).unwrap_err(), "objective is required when op=create");
        let created = op("create", Some(json!("목표"))).unwrap().unwrap();
        assert_eq!(created["mode"], json!("active"));
        assert_eq!(created["enabled"], json!(true));
        assert_eq!(op("get", None).unwrap().unwrap(), created);
        let paused = op("pause", None).unwrap().unwrap();
        assert_eq!((&paused["enabled"], &paused["goal"]["status"]), (&json!(false), &json!("paused")));
        let resumed = op("resume", None).unwrap().unwrap();
        assert_eq!(resumed["enabled"], json!(true));
        let completed = op("complete", None).unwrap().unwrap();
        assert_eq!(completed["status"], json!("complete"), "complete는 목표 객체만 돌려줍니다");
        assert!(completed.get("enabled").is_none());
        let exiting = op("get", None).unwrap().unwrap();
        assert_eq!((&exiting["mode"], &exiting["reason"], &exiting["enabled"]), (&json!("exiting"), &json!("completed"), &json!(false)));
        let dropped = op("drop", None).unwrap().unwrap();
        assert_eq!(dropped["status"], json!("dropped"), "drop은 목표 객체만 돌려줍니다");
        assert_eq!(op("drop", None), Ok(None));
    }

    #[test]
    fn 세션의_마지막_상태에서_목표를_되살린다() {
        let tmp = tempfile::tempdir().unwrap();
        let mut session = SessionManager::create_in(tmp.path(), tmp.path());
        let (goal, clock) = handle();
        let state = goal.create("이어갈 목표").unwrap();
        clock.fetch_add(1000, Ordering::SeqCst);
        goal.pause().unwrap();
        for effect in goal.take_effects() {
            if let Effect::Persist { mode, goal } = effect {
                let mut fields = vec![("mode", json!(mode))];
                if let Some(g) = goal {
                    fields.push(("data", json!({"goal": g.to_json()})));
                }
                session.append_raw_entry("mode_change", fields).unwrap();
            }
        }
        let (fresh, _) = handle();
        fresh.restore_from_session(&session);
        let restored = fresh.state().expect("되살아나야 합니다");
        assert_eq!(restored.goal.id, state.goal.id);
        assert_eq!(restored.goal.status, Status::Paused);
        assert!(!restored.enabled, "goal_paused로 끝났으면 꺼진 채로 되살아납니다");
        fresh.resume().unwrap();
        assert!(fresh.state().unwrap().enabled);
        session.append_raw_entry("mode_change", vec![("mode", json!("none"))]).unwrap();
        let (none, _) = handle();
        none.restore_from_session(&session);
        assert!(none.state().is_none(), "none으로 끝났으면 되살리지 않습니다");
    }

    #[test]
    fn 읽을_수_없는_목표_json은_되살리지_않는다() {
        let good = json!({"id": "a", "objective": "o", "status": "budget-limited", "tokensUsed": 1, "timeUsedSeconds": 2, "createdAt": 3, "updatedAt": 4});
        assert_eq!(Goal::from_json(&good).unwrap().status, Status::Active, "옛 budget-limited는 active로 읽습니다");
        assert!(Goal::from_json(&json!({"id": "a"})).is_none());
        let mut bad = good.clone();
        bad["status"] = json!("weird");
        assert!(Goal::from_json(&bad).is_none());
        let mut bad = good.clone();
        bad["provenance"] = json!({"source": "ultragoal"});
        assert!(Goal::from_json(&bad).is_none(), "ultragoal 출처는 runId·goalId가 있어야 합니다");
    }

    fn call(tool: &Arc<dyn AgentTool>, args: Value) -> Result<ToolResult, ToolError> {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        runtime.block_on(tool.execute("id", args, ToolContext::new(".")))
    }

    #[test]
    fn goal_도구는_op마다_원본_결과_글과_details를_낸다() {
        let (handle, _) = handle();
        let goal = Arc::new(handle);
        let tool = GoalTool::shared(goal.clone());
        assert_eq!(tool.name(), "goal");
        assert!(!tool.description().ends_with('\n') && tool.description().starts_with("Manage the active goal-mode objective."));
        let schema = tool.parameters();
        assert_eq!(schema["required"], json!(["op"]));
        assert_eq!(schema["properties"].as_object().unwrap().keys().collect::<Vec<_>>(), ["op", "objective"]);
        assert!(schema["properties"].get("_i").is_none(), "goal 도구에는 의도 칸이 없습니다");

        assert_eq!(call(&tool, json!({"op": "get"})).unwrap().joined_text(), "No active goal.");
        assert_eq!(call(&tool, json!({"op": "create"})).unwrap_err().0, "objective is required when op=create");
        assert_eq!(call(&tool, json!({"op": "create", "objective": "x", "token_budget": 5})).unwrap_err().0, "token_budget is not supported for goals");
        assert_eq!(call(&tool, json!({"op": "create", "objective": "x", "tokenBudget": 5})).unwrap_err().0, "token_budget is not supported for goals");
        let created = call(&tool, json!({"op": "create", "objective": "목표 하나"})).unwrap();
        assert_eq!(created.joined_text(), "Goal: 목표 하나\nStatus: active\nTokens used: 0");
        let details = created.details.unwrap();
        assert_eq!(details["op"], json!("create"));
        assert_eq!(details["goal"]["objective"], json!("목표 하나"));
        assert_eq!(call(&tool, json!({"op": "create", "objective": "둘"})).unwrap_err().0, "cannot create a new goal because this session already has a goal");
        assert_eq!(call(&tool, json!({"op": "get"})).unwrap().joined_text(), "Goal: 목표 하나\nStatus: active\nTokens used: 0");
        assert_eq!(call(&tool, json!({"op": "pause"})).unwrap().joined_text(), "Goal: 목표 하나\nStatus: paused\nTokens used: 0");
        assert_eq!(call(&tool, json!({"op": "resume"})).unwrap().joined_text(), "Goal: 목표 하나\nStatus: active\nTokens used: 0");
        assert_eq!(call(&tool, json!({"op": "complete"})).unwrap().joined_text(), "Goal: 목표 하나\nStatus: complete\nTokens used: 0");
        assert_eq!(call(&tool, json!({"op": "complete"})).unwrap_err().0, "goal is already complete");
        assert_eq!(call(&tool, json!({"op": "drop"})).unwrap().joined_text(), "Goal: 목표 하나\nStatus: dropped\nTokens used: 0");
        assert_eq!(call(&tool, json!({"op": "drop"})).unwrap().joined_text(), "No active goal.");
        assert_eq!(call(&tool, json!({"op": "pause"})).unwrap().joined_text(), "No active goal.");
        assert!(call(&tool, json!({})).is_err());
    }
}

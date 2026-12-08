//! 턴 사이 컨텍스트 유지보수(자동 압축). 원본 `agent-session.ts`의 `#runMidRunMaintenance`와 `#runAutoCompactionImpl`,
//! `packages/agent/src/compaction/compaction.ts`의 `compact`.
//!
//! 컨텍스트가 임계를 넘으면 오래된 이력을 요약해 세션에 `compaction` 엔트리로 적고, 요약 + 남긴 이력으로 컨텍스트를
//! 바꾼다. 계산은 `gjc_session::compaction`에 있고 여기서는 모델 호출과 세션 기록, 이벤트 순서만 다룬다.
//!
//! 검사하는 곳은 셋이다(원본과 같다):
//! - 턴 사이: 도구 루프가 다음 모델 요청을 보내기 전(`Maintainer::run`, 원본 `#runMidRunMaintenance`).
//! - 실행 끝과 프롬프트 앞: 마지막 assistant 응답의 사용량으로(`Maintainer::after_assistant`, 원본 `#checkCompaction`의 임계 길).
//! - 프롬프트 앞: 넣으려는 메시지까지 어림해서(`Maintainer::before_prompt`, 원본 `#checkEstimatedContextBeforePromptOnce`).
//!
//! # 원본과 다른 점
//! - 요약의 후보 사슬은 `[현재 모델, modelRoles.default 해석]`뿐이다. 사용 한도의 자격 회전
//!   (`#rotateCompactionCredentialAfterUsageLimit`)은 `credential_rotation::rotate_compaction_credential`이 한다.
//!   역할 모델 해석은 시작·설정 갱신 때 잡은 레지스트리로 한다(원본은 매번 `modelRegistry.getAvailable`을 훑는다).
//! - 턴 가운데를 자를 때의 두 요약(이력, 턴 앞부분)은 차례로 보낸다. 원본은 동시에 보낸다(Codex 웹소켓 세션만 차례로).
//! - 요약 호출은 에이전트의 `requestMaxRetries`·`streamMaxRetries`를 물려받는다. 원본 `compact()`는
//!   `instrumentedCompleteSimple`에 재시도 예산을 넘기지 않아 SDK 기본(요청 5·스트림 `PROVIDER_MAX_RETRIES`)이 그대로 선다.
//!
//! # 미구현(원본에 있음)
//! - 오래된 도구 출력 가지치기는 `prune_tool_outputs`로 구현했다.
//! - 큰 창 모델로 올리기(`try_promotion`, `contextPromotion.enabled` + 모델의 `contextPromotionTarget`)는 실행 가운데 유지보수·
//!   실행 끝·프롬프트 앞의 사용량 검사·오버플로 복구 모두 구현했다. 실행 가운데 올라타면 실행기가 `LiveState::model`로 같은 실행의
//!   다음 요청부터 큰 모델로 보낸다(실측 `parity/compaction_probe.py` promote*).
//! - 자원 한도에 따른 비상 압축은 [`emergency`]에 있다. 원본의 JS 힙(`heapUsed`) 대신 프로세스 상주 메모리를 보고, 원본의
//!   물질화 캐시·화면 렌더 캐시 바이트는 이 구현에 그 캐시가 없어 0으로 본다. 화면 대화 칸 수(`tuiChatChildren`, 바닥 1000)는
//!   대화 칸이 400을 넘으면 접히므로(`interactive::chat`의 `CHAT_CHILD_CAP`, 원본과 같다) 바닥에 닿지 않아 0으로 본다.
//! - 압축 뒤 자동 계속의 미완 작업 판정 가운데 대기 메시지(`Work.queued`는 항상 거짓). 길이 제한으로 끊긴 응답·활성 목표·
//!   열린 할 일·이어 갈 수 있는 활성 워크플로 스킬로는 이어 가라는 프롬프트로 새 실행을 연다. ralplan·ultragoal은 영속 계약 투영
//!   (`workflow_state::recovery`, 원본 #4560)으로 요약 문맥과 이어가기 프롬프트를 만든다.
//! - 압축 뒤 요약된 구간의 본문 덜어 내기(`evictedContent`)는 구현했다(`gjc_session::evict`).
//! - `handoff` 전략에서 프롬프트 앞 사용량 검사(`BeforePrompt`)의 인계. 원본은 이 검사의 인계를 프롬프트 뒤 작업으로 미뤄
//!   막 시작한 실행과 겹쳐 돌린다(실측 `parity/compaction_probe.py`: 시작 이벤트가 `agent_start` 앞에, 인계 요청에 새 프롬프트가
//!   들어간다). 보통은 실행 끝 검사가 이미 인계해 새 세션에 사용량이 없으므로 이 검사가 걸리지 않는다. 여기서는 하지 않는다.
//! - `--no-session` 실행의 유지보수. 원본은 메모리 세션으로 압축한다. 여기서는 세션 파일이 없으면 하지 않는다.
//! - 같은 요약 요청이 창을 넘겨 실패한 뒤 그 요청을 되풀이하지 않는 서명 검사는 구현했다
//!   (`last_oversized_signature`). 사용량 한도 뒤의 자격 회전과 managed fallback 핀은 범위 밖이다.
//! - 원격 압축의 폴백 건강 기록은 원본 `logger.warn`/`logger.info`(파일 전송)로만 나간다. 이 구현은 억제 규칙의
//!   상태(`RemoteCompactionFallbackHealth`)만 가진다.

mod emergency;

use futures::StreamExt;
use gjc_agent::{LoopConfig, Maintenance};
use gjc_core::{
    AgentEvent, AssistantContent, AssistantMessage, Cancel, Context, DeveloperMessage, Message, Model, StopReason, StreamOptions, ToolSpec, UserContent, UserContentBlock, UserMessage, now_ms,
};
use gjc_session::{
    CompactionInput, ModelRegistry, SessionManager,
    session::{SessionEntry, can_continue_persisted_history},
    compaction::{self, CompactionSettings, PrepareOptions, Preparation, Strategy},
    entries_to_messages, pruning,
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use gjc_tools::path::resolve_read_path;

use crate::workflow_state::recovery;

const ACTION: &str = "context-full";
const HANDOFF_ACTION: &str = "handoff";
/// 원본 `AUTO_HANDOFF_THRESHOLD_FOCUS`(`compaction/prompts/auto-handoff-threshold-focus.md`): 자동 인계 문서 요청의 초점.
const AUTO_HANDOFF_THRESHOLD_FOCUS: &str = "Threshold-triggered maintenance: preserve critical implementation state and immediate next actions.";
/// 원본 `#runAutoCompactionImpl`이 오버플로 복구에서 줄일 것이 없고 이력의 끝이 이어 갈 수 있는 모양일 때 내는 오류 문구
/// (같은 요청을 되풀이하지 않는다).
const OVERFLOW_NOOP: &str =
    "Context overflow recovery skipped: nothing eligible to compact. Run /clear to preserve this session ID, or switch to a larger-context model before retrying.";
/// 원본 `AutoCompactionContinuationSkipReason`: 자동 계속이 꺼져 있고 이력의 끝이 이어 갈 수 없는 모양이다.
const SKIP_NON_RESUMABLE: &str = "auto_continue_disabled_non_resumable_tail";
/// 원본 `#runMidRunMaintenance`가 건너뛴 압축 뒤에 내는 오류 문구.
const NOT_COMMITTED: &str = "Context maintenance could not commit a compaction before the next model request.";
/// 원본의 서명 건너뜀 문구(`#runAutoCompactionImpl`의 `skipped` 이벤트 `errorMessage`).
const OVERSIZED_SKIP: &str =
    "Auto-compaction skipped: previous unchanged maintenance request exceeded the model context window; change or reduce the conversation before retrying maintenance.";
/// 30초를 넘는 재시도 지연은 기다리지 않고 다음 후보로 넘긴다(원본 `maxAcceptableDelayMs`).
const MAX_ACCEPTABLE_DELAY_MS: u64 = 30_000;
/// 원본 `#scheduleAutoContinuePrompt`가 이어 갈 일이 없을 때 내는 알림.
const AUTO_CONTINUE_PROMPT: &str = "Resume work on the user's most recent intent. Re-read the kept recent messages above the summary to confirm what the user asked for last; if their latest request supersedes earlier plans recorded in the summary, follow the latest request. If there is nothing left to do, say so briefly instead of inventing further work.\n";
const AUTO_CONTINUE_SKIPPED: &str = "Auto-continue skipped: no unfinished work detected";
/// 가지치기 통지에 넣는 `artifact://{id}` 참조의 보수적 최대 길이(원본 `PRUNED_ARTIFACT_REF_MAX_CHARS`).
const PRUNED_ARTIFACT_REF_MAX_CHARS: usize = 64;
/// 원본 유지보수 실패 기본 문구(`agent-loop.ts`: `maintenance.errorMessage`가 없을 때).
const MAINTENANCE_FAILED: &str = "Context maintenance failed before the next model request; the unchanged context was not resubmitted.";

/// 마지막 assistant 응답의 사용량을 보는 때.
pub enum UsageCheck<'a> {
    /// 실행이 끝났을 때.
    RunEnd(&'a AssistantMessage),
    /// 다음 프롬프트를 넣기 전.
    BeforePrompt(&'a AssistantMessage),
}
/// 원본 `ToolOutputPruneResult`.
#[derive(Debug, Clone, Copy)]
struct PruneOutcome {
    pruned_count: u64,
    tokens_saved: u64,
    committed: bool,
    /// 산출물 저장 장치를 쓰지 못해 닫았다(원본 `failure: "artifact_persistence"`).
    artifact_persistence_failure: bool,
}

// 원본 `resolveReadPath`의 존재 확인 부분은 `gjc_tools::path::resolve_read_path`로 옮겼다(파일 언급도 같은 해석을 쓴다).

/// 원본 `#lastCacheEpochResetCost`: 가장 최근 assistant 사용량의 캐시 읽기+쓰기(캐시 세대를 다시 세우는 비용).
fn last_cache_epoch_reset_cost(context: &[Message]) -> u64 {
    context.iter().rev().find_map(|m| if let Message::Assistant(a) = m { Some(a.usage.cache_read + a.usage.cache_write) } else { None }).unwrap_or(0)
}

/// 압축을 부른 까닭(원본 `AutoCompactionReason`의 `threshold`·`overflow`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reason {
    Threshold,
    Overflow,
    Idle,
}

impl Reason {
    fn as_str(self) -> &'static str {
        match self {
            Reason::Threshold => "threshold",
            Reason::Overflow => "overflow",
            Reason::Idle => "idle",
        }
    }
}

/// 유지보수가 끝난 뒤 실행기가 이어서 돌릴 실행(원본 `#scheduleAgentContinue`·`#scheduleAutoContinuePrompt`).
/// 실행기는 이 실행의 `agent_end`를 내지 않고(원본 `suppressPredecessorAgentEnd`) 바로 이어 간다.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FollowUp {
    /// 이력의 끝에서 프롬프트 없이 루프를 다시 돈다(원본 `agent.continue()`).
    Resume,
    /// 이어 가라는 developer 프롬프트를 넣어 새 실행을 연다(원본 `autoContinuePrompt`).
    Prompt,
}

/// 압축 상태 스냅숏(원본 `CompactionStateSnapshot`에서 메시지로 셀 수 없는 부분). 요약 문맥과 자동 계속 판정에 쓴다.
#[derive(Clone, Debug, Default)]
pub struct Work {
    /// 목표(원본 `snapshot.goal`).
    pub goal: Option<GoalSnapshot>,
    /// 열린 할 일(`pending`·`in_progress`) 글, 앞 10개.
    pub open_todos: Vec<String>,
    /// 대기 중인 메시지가 있다.
    pub queued: bool,
    /// 꺼지지 않은 활성 워크플로 스킬, 앞 5개.
    pub active_skills: Vec<recovery::ActiveSkill>,
    /// 인식한 워크플로의 영속 계약 투영. 목표가 멈춰 있으면 없다.
    pub recovery: Option<recovery::Projection>,
}

/// 원본 `snapshot.goal`.
#[derive(Clone, Debug)]
pub struct GoalSnapshot {
    pub objective: String,
    pub status: &'static str,
    pub enabled: bool,
}

impl Work {
    fn goal_active(&self) -> bool {
        self.goal.as_ref().is_some_and(|g| g.enabled && g.status == "active")
    }

    fn goal_paused(&self) -> bool {
        self.goal.as_ref().is_some_and(|g| g.status == "paused")
    }

    /// 원본 `#compactionStateContext`: 목표·활성 스킬·열린 할 일·최근 파일 변경·워크플로 계약 차례의 요약 문맥 줄.
    fn context_lines(&self, file_lines: Vec<String>) -> Vec<String> {
        let sanitize = compaction::sanitize_state_text;
        let mut lines = Vec::new();
        match &self.goal {
            Some(g) if g.enabled => lines.push(format!("Active goal: {} (status: {})", sanitize(&g.objective, 160), sanitize(g.status, 40))),
            Some(g) if g.status == "paused" => lines.push(format!("Paused goal: {} (status: paused)", sanitize(&g.objective, 160))),
            _ => {}
        }
        for entry in &self.active_skills {
            let skill = sanitize(&entry.skill, 100);
            if !skill.is_empty() {
                lines.push(format!("Active skill: {skill} phase={}", sanitize(&entry.phase, 80)));
            }
        }
        if !self.open_todos.is_empty() {
            lines.push(format!("Open todos: {}", self.open_todos.iter().map(|t| sanitize(t, 120)).collect::<Vec<_>>().join("; ")));
        }
        lines.extend(file_lines);
        if let Some(p) = &self.recovery {
            lines.extend(recovery::render_context(p));
        }
        lines
    }
}

/// 실행기가 요청마다 이력에 붙인 컨텍스트 메시지(`(timestamp, 글, customType)`).
pub type Injected = [(u64, String, &'static str)];

/// 원본 `#withoutEphemeralCustomMessages`: 요청마다 붙는 휘발 컨텍스트·MCP 안내는 빼고, 목표·계획 컨텍스트는 `custom` 메시지로 되돌린다.
pub fn without_ephemeral(history: &[Message], injected: &Injected) -> Vec<Message> {
    history
        .iter()
        .filter_map(|m| {
            let Message::User(u) = m else { return Some(m.clone()) };
            let Some((_, _, custom_type)) = injected.iter().find(|(ts, text, _)| *ts == u.timestamp && u.content.joined_text() == *text) else { return Some(m.clone()) };
            if *custom_type == "volatile-project-context" || *custom_type == crate::mcp::INSTRUCTIONS_TYPE {
                return None;
            }
            let mut user = u.clone();
            user.custom = Some(Box::new(gjc_core::message::CustomMeta { custom_type: (*custom_type).to_string(), display: false, details: None }));
            Some(Message::User(user))
        })
        .collect()
}

/// 지금의 [`Work`]를 읽는 함수. 실행기가 목표·할 일 핸들을 쥐고 만든다.
pub type WorkFn = Arc<dyn Fn() -> Work + Send + Sync>;

/// 압축 한 번의 끝(원본 `AutoCompactionTerminalStatus`).
enum Status {
    Compacted,
    Skipped,
    Aborted,
    Failed(String),
}

/// 수동 압축이 끝내 이력을 줄이지 못한 까닭.
/// `session_before_compact` 처리기의 결정.
enum BeforeCompact {
    Proceed,
    Cancel,
    Compaction(Value),
}

pub enum ManualFailure {
    Skipped,
    Aborted,
    Failed(String),
}

/// 한 세션의 유지보수 상태.
pub struct Maintainer {
    /// 지금 쓰는 압축 설정: 설정 파일의 값(`base_settings`)에 큰 창 모델로 올라탄 뒤의 임계 조정을 얹은 것.
    settings: CompactionSettings,
    base_settings: CompactionSettings,
    /// `contextPromotion.enabled`(원본은 시도할 때마다 읽는다).
    promotion_enabled: bool,
    /// 큰 창 모델로 올라탄 대상(`provider/id`, 원본 `reason: "context-promotion"` 임시 범위). 지금 모델이 이것이면 올라탄 상태다.
    promoted: Option<String>,
    /// 실행기가 옮겨 탈 모델과 그 키(원본 `setModelTemporary`). 실행기가 [`Maintainer::take_promotion`]으로 꺼내 실행 설정에 깐다.
    pending_promotion: Option<(Model, Option<String>)>,
    /// 같은 응답으로 유지보수를 두 번 하지 않는다(원본 `#lastMidRunMaintenanceAnchorSignature`).
    last_anchor_signature: Option<String>,
    /// 아직 보내지 않은 메시지의 어림에 곱하는 값(원본 `#compactionDeltaInflation`).
    delta_inflation: f64,
    /// 프롬프트 앞의 사용량 검사가 걸어 둔 자동 계속 알림. 프롬프트의 사용자 메시지가 나간 뒤에 낸다.
    pending_continue_notice: bool,
    /// 수동 압축(`/compact <지침>`)의 초점 지침(원본 `compact(customInstructions)` → `generateSummary`의 `Additional focus`). 그 호출 동안만 있다.
    manual_instructions: Option<String>,
    /// 사용자 프롬프트 뒤 오버플로 복구를 건 횟수. 둘째부터는 복구하지 않는다(원본 `#overflowMaintenanceAttempts`).
    overflow_attempts: u32,
    /// 방금 끝난 오버플로 복구가 "줄일 것이 없어 끝을 그대로 되풀이"로 건너뛰었는가(원본 `overflowNoopWouldReplay` → `beforeTerminalOverflowNoop`).
    overflow_noop_replay: bool,
    /// 유지보수가 걸어 둔 이어 가기. 실행기가 이 실행이 끝난 뒤 꺼내 돌린다.
    follow_up: Option<FollowUp>,
    /// 미완 작업을 읽는 함수. 없으면 미완 작업이 없는 것으로 본다.
    work: Option<WorkFn>,
    /// 압축 관찰 사이의 워크플로 무진전 기억(원본 `#workflowRecoveryMemory`).
    recovery_memory: Option<recovery::ZeroProgressMemory>,
    /// 이번 압축의 시작에서 찍은 상태 문맥 줄(원본 `stateSnapshot` → `#compactionStateContext`). 요약 요청에 들어간다.
    compaction_state: Vec<String>,
    /// 요약된 구간의 본문을 옮겨 두는 블롭 폴더(`<agent>/blobs`). 없으면 덜어 내지 않는다.
    blobs_dir: Option<PathBuf>,
    /// 확장 사건(`session_before_compact`·`session_compact`)을 받을 확장 관리자.
    extensions: Option<Arc<crate::extension::Extensions>>,
    /// 요약 재시도의 `retry.*` 설정(원본 `settings.getGroup("retry")`). 기본값은 스키마 기본.
    retry: gjc_ai::session_retry::RetrySettings,
    /// 후보 사슬을 만들 레지스트리(`modelRoles.default` 해석·후보별 자격). 없으면 현재 모델만 후보다.
    registry: Option<Arc<ModelRegistry>>,
    /// `modelRoles.default` 선택자. 없으면 원본도 현재 모델로 되돌아가므로 사슬은 한 줄이다.
    role_default: Option<String>,
    /// 창을 넘겨 실패한 요약 요청의 서명. 같은 요청이 다시 오면 보내지 않는다(원본 `#lastOversizedAutoMaintenanceAttemptSignature`).
    last_oversized_signature: Option<String>,
    /// 원본 `RemoteCompactionFallbackHealth`: 원격 압축이 실패해 로컬 요약으로 돌아간 일을 기억한다.
    /// 원본은 `logger.warn`/`logger.info`(파일 전송)로만 내므로 이 상태는 그 억제 규칙을 그대로 흉낼 뿐 출력은 없다.
    remote_health: RemoteCompactionFallbackHealth,
    /// 자동 인계가 만든 문서. 실행기가 꺼내 새 세션으로 갈아탄다(원본 `handoff()`의 세션 교체).
    pending_handoff: Option<String>,
    /// 인계 문서가 비어 맥락 전체 압축으로 넘어가는 중이다: 시작 이벤트·상태 관찰은 인계 쪽에서 이미 했다.
    handoff_fallback: bool,
    /// 원본 `#adaptiveCompactionTracker`: 적응형 임계(`compaction.adaptive.*`)가 보는 호출 빈도. 세션을 바꾸면 실행기와 함께 새로 생긴다.
    adaptive: compaction::AdaptiveTracker,
    /// 원본 `#adaptiveCompactionRecordedMessageKey`: 같은 응답을 두 번 세지 않는다.
    adaptive_recorded_key: Option<String>,
}

/// 압축 뒤 이어 가라는 developer 메시지(일반 문구는 원본 `prompts/system/auto-continue.md`).
fn developer_prompt(text: String) -> Message {
    Message::Developer(DeveloperMessage {
        content: UserContent::Blocks(vec![UserContentBlock::text(text)]),
        attribution: Some("agent".into()),
        timestamp: now_ms(),
    })
}

/// 오버플로로 실패한 마지막 응답을 컨텍스트에서 뺀다(원본 `#stripOverflowFailedTurnForRetry`). 뺐으면 `true`.
pub fn strip_overflow_failed_turn(messages: &mut Vec<Message>, context_window: u64) -> bool {
    let overflowed = matches!(messages.last(), Some(Message::Assistant(a)) if gjc_ai::classify_message_overflow(a, context_window));
    if overflowed {
        messages.pop();
    }
    overflowed
}

impl Maintainer {
    pub fn new(settings: CompactionSettings) -> Self {
        Self {
            base_settings: settings.clone(),
            settings,
            promotion_enabled: false,
            promoted: None,
            pending_promotion: None,
            last_anchor_signature: None,
            delta_inflation: compaction::DEFAULT_DELTA_INFLATION,
            pending_continue_notice: false,
            manual_instructions: None,
            overflow_attempts: 0,
            overflow_noop_replay: false,
            follow_up: None,
            work: None,
            recovery_memory: None,
            compaction_state: Vec::new(),
            blobs_dir: None,
            extensions: None,
            retry: gjc_ai::session_retry::RetrySettings::from_lookup(|_| None),
            registry: None,
            role_default: None,
            last_oversized_signature: None,
            remote_health: RemoteCompactionFallbackHealth::default(),
            pending_handoff: None,
            handoff_fallback: false,
            adaptive: compaction::AdaptiveTracker::new(now_ms()),
            adaptive_recorded_key: None,
        }
    }

    /// 원본 `#compactionSettingsWithAdaptiveState`: 적응형이 켜져 있으면 임계 검사에 쓸 설정에 호출 빈도 상태를 싣는다.
    fn adaptive_settings(&self) -> CompactionSettings {
        let mut settings = self.settings.clone();
        if settings.adaptive.enabled {
            settings.adaptive_state = Some(self.adaptive.decision_state());
        }
        settings
    }

    /// 원본 `#recordAdaptiveCompactionCall`: 응답 하나를 한 번만 호출로 세고(창은 `turnWindow`분) 상태를 실은 설정을 돌려준다.
    fn record_adaptive_call(&mut self, context_tokens: u64, message: &AssistantMessage) -> CompactionSettings {
        if self.settings.adaptive.enabled {
            let now = now_ms();
            self.adaptive.set_window_ms(self.settings.adaptive.turn_window * 60_000.0, now);
            let key = format!("{}\0{}\0{}\0{}", message.provider, message.model, message.timestamp, message.usage.total_tokens);
            if self.adaptive_recorded_key.as_deref() != Some(key.as_str()) {
                self.adaptive_recorded_key = Some(key);
                self.adaptive.record_call(context_tokens, now);
            }
        }
        self.adaptive_settings()
    }

    /// 지금 적응형 상태(원본 `getAutoCompactionThresholdTokens`가 싣는 상태). 적응형이 꺼져 있으면 `None`.
    pub fn adaptive_state(&self) -> Option<compaction::AdaptiveDecisionState> {
        self.settings.adaptive.enabled.then(|| self.adaptive.decision_state())
    }

    /// 자동 계속이 미완 작업을 가릴 때 읽는 세션 상태를 건다.
    pub fn set_work(&mut self, work: WorkFn) {
        self.work = Some(work);
    }

    /// 요약된 구간의 본문을 옮길 블롭 폴더를 건다.
    pub fn set_blobs_dir(&mut self, dir: PathBuf) {
        self.blobs_dir = Some(dir);
    }

    /// 압축 사건을 받을 확장(원본 `#extensionRunner`).
    pub fn set_extensions(&mut self, extensions: Arc<crate::extension::Extensions>) {
        self.extensions = Some(extensions);
    }
    /// 요약 재시도의 `retry.*` 설정을 갱신한다(원본은 압축할 때마다 읽는다).
    pub fn set_retry(&mut self, retry: gjc_ai::session_retry::RetrySettings) {
        self.retry = retry;
    }

    /// 후보 사슬을 만들 레지스트리와 `modelRoles.default` 선택자를 건다(원본 `#getCompactionModelCandidates`의 재료).
    /// 후보 사슬을 만들 레지스트리(`modelRoles.default` 해석·후보별 자격)를 건다(원본 `#getCompactionModelCandidates`의 재료).
    pub fn set_compaction_registry(&mut self, registry: Arc<ModelRegistry>) {
        self.registry = Some(registry);
    }

    /// `modelRoles.default` 선택자를 갱신한다. 없으면 원본도 현재 모델로 되돌아가므로 사슬은 한 줄이다.
    pub fn set_role_default(&mut self, role: Option<String>) {
        self.role_default = role;
    }

    /// 사용자 프롬프트(또는 대기 중이던 사용자 메시지)가 실행을 열 때 오버플로 복구 횟수를 되돌린다(원본 `promptWithMessage`).
    pub fn reset_overflow_attempts(&mut self) {
        self.overflow_attempts = 0;
    }

    /// 걸어 둔 이어 가기를 꺼낸다.
    pub fn take_follow_up(&mut self) -> Option<FollowUp> {
        self.follow_up.take()
    }

    /// 자동 인계가 만든 문서를 꺼낸다. 실행기는 이 문서로 새 세션을 연다.
    pub fn take_handoff(&mut self) -> Option<String> {
        self.pending_handoff.take()
    }

    /// 이어 가기가 걸려 있는가(실행기가 이 실행의 `agent_end`를 낼지 가른다).
    pub fn has_follow_up(&self) -> bool {
        self.follow_up.is_some()
    }

    fn work(&self) -> Work {
        self.work.as_ref().map(|f| f()).unwrap_or_default()
    }

    /// 원본 `#compactionStateSnapshot`: `track`이면 워크플로 무진전 기억을 이 관찰로 갱신하고, 기억이 있으면 투영에 덧씌운다.
    fn snapshot(&mut self, track: bool) -> Work {
        let mut work = self.work();
        if let Some(p) = work.recovery.take() {
            if track {
                self.recovery_memory = Some(p.track(self.recovery_memory.as_ref()));
            }
            work.recovery = Some(match &self.recovery_memory {
                Some(memory) => p.with_memory(memory),
                None => p,
            });
        }
        work
    }

    /// 원본 `#hasUnfinishedWork`: 대기 메시지, 길이 제한으로 끊긴 응답, 활성 목표, 열린 할 일, 이어 갈 수 있는 활성 스킬이 있는가.
    fn has_unfinished_work(&self, last: &AssistantMessage) -> bool {
        let work = self.work();
        if work.queued || last.stop_reason == StopReason::Length {
            return true;
        }
        // 멈춘 목표는 사람을 기다리는 끝이다. 낡은 할 일과 워크플로 활동을 덮는다.
        !work.goal_paused()
            && (work.goal_active() || !work.open_todos.is_empty() || work.active_skills.iter().any(|e| !recovery::continuation_inert(&e.skill, &e.phase)))
    }

    /// 압축 뒤 이어 가라는 프롬프트(원본 `#scheduleAutoContinuePrompt`): 인식한 활성 워크플로는 영속 계약으로, 아니면 일반 문구로.
    pub fn continue_prompt(&mut self) -> Message {
        let work = self.snapshot(false);
        let text = recovery::continuation_prompt(work.recovery.as_ref(), &work.active_skills).unwrap_or_else(|| AUTO_CONTINUE_PROMPT.to_string());
        developer_prompt(text)
    }

    /// 원본 `#checkCompaction`의 오버플로 판정: 같은 모델의 응답이고, 앞선 압축보다 나중의 것이며, 오버플로로 끝났다.
    fn is_overflow(last: &AssistantMessage, session: &SessionManager, cfg: &LoopConfig) -> bool {
        let window = cfg.model.context_window;
        if last.provider != cfg.model.provider || last.model != cfg.model.id {
            return false;
        }
        // 이미 압축한 뒤에 남은 옛 오류는 다시 압축하지 않는다.
        if last.timestamp < session.latest_compaction_timestamp_ms() {
            return false;
        }
        // 사용량이 있는 성공한 빈 `stop`은 사용량만으로는 오버플로 증거가 아니다.
        let empty_stop = last.stop_reason == StopReason::Stop && last.content.is_empty();
        if empty_stop {
            let prompt_tokens = last.usage.input + last.usage.cache_read + last.usage.cache_write;
            let mut probe = last.clone();
            probe.content = vec![AssistantContent::Text(gjc_core::TextContent { text: String::new(), text_signature: None })];
            let other_evidence = gjc_ai::classify_message_overflow(&probe, window);
            if (prompt_tokens + last.usage.output > 0 || last.usage.total_tokens > 0) && prompt_tokens <= window && !other_evidence {
                return false;
            }
        }
        gjc_ai::classify_message_overflow(last, window)
    }

    /// 원본 `#checkCompaction`의 오버플로 길: 실패한 응답을 컨텍스트에서 빼고 압축한 뒤 다시 시도한다. 둘째 오버플로부터는 복구하지 않는다.
    /// 압축으로 이력을 고쳤으면 새 컨텍스트를 돌려준다.
    async fn recover_overflow(&mut self, last: &AssistantMessage, context: &[Message], session: &mut SessionManager, cfg: &LoopConfig, cancel: &Cancel, emit: &mut impl FnMut(&AgentEvent)) -> Option<Vec<Message>> {
        self.overflow_attempts += 1;
        if self.overflow_attempts > 1 {
            return None;
        }
        let mut stripped = context.to_vec();
        let removed = strip_overflow_failed_turn(&mut stripped, cfg.model.context_window);
        // 원본은 압축보다 먼저 큰 창 모델로 올라타 본다. 올라타면 압축하지 않고 그 모델로 이어 보낸다(`#scheduleAgentContinue`).
        if self.try_promotion(last, session, cfg, cancel) {
            self.follow_up = Some(FollowUp::Resume);
            return removed.then_some(stripped);
        }
        if cancel.is_cancelled() {
            return None;
        }
        if self.settings.enabled && self.settings.strategy != Strategy::Off {
            let status = self.auto_compact(Reason::Overflow, true, false, &stripped, session, cfg, cancel, emit).await;
            return match status {
                Status::Compacted => Some(session.messages()),
                // 원본은 줄일 것이 없어 이어 갈 수 있는 끝을 그대로 되풀이하는 건너뛰기에서만
                // 실패한 응답을 컨텍스트에 다시 붙인다(`beforeTerminalOverflowNoop`). 나머지
                // 끝(실패·중단·서명 건너뛰기·재시도 예약)에서는 뺀 채 둔다(`replaceMessages`).
                Status::Skipped if self.overflow_noop_replay => None,
                _ if removed => Some(stripped),
                _ => None,
            };
        }
        // 압축이 꺼져 있어도 실패한 응답만 빼고 한 번 다시 보낸다(원본은 `#scheduleOverflowRetryContinuation`).
        let _ = self.plan_overflow_retry(&stripped, cfg.model.context_window);
        if removed { Some(stripped) } else { None }
    }

    /// 원본 `#detectOverflowRetryContinuationSkip`과 `#scheduleOverflowRetryContinuation`: 다시 시도를 걸고 `(건너뛴 까닭, 걸었는가)`를 돌려준다.
    /// `tail`은 실패한 응답을 뺀 이력이다.
    fn plan_overflow_retry(&mut self, tail: &[Message], window: u64) -> (Option<&'static str>, bool) {
        let mut tail = tail.to_vec();
        strip_overflow_failed_turn(&mut tail, window);
        let resumable = can_continue_persisted_history(&tail);
        if !resumable && !self.settings.auto_continue {
            return (Some(SKIP_NON_RESUMABLE), false);
        }
        let last_stop = tail.iter().rev().find_map(|m| if let Message::Assistant(a) = m { Some(a.stop_reason) } else { None });
        let work = self.work();
        if work.goal_paused() && !work.queued && last_stop != Some(StopReason::Length) {
            return (None, false);
        }
        self.follow_up = Some(if resumable { FollowUp::Resume } else { FollowUp::Prompt });
        (None, true)
    }

    /// 원본 `#runMidRunMaintenance`. `context`는 다음 요청에 보낼 메시지다. 이벤트는 `emit`으로 낸다.
    pub async fn run(&mut self, context: &[Message], session: &mut SessionManager, cfg: &LoopConfig, cancel: &Cancel, mut emit: impl FnMut(&AgentEvent)) -> Maintenance {
        self.sync_promotion_settings(cfg);
        if !self.settings.enabled || self.settings.strategy != Strategy::ContextFull {
            return Maintenance::NotNeeded;
        }
        let window = cfg.model.context_window;
        if window == 0 {
            return Maintenance::NotNeeded;
        }
        let (mut context_tokens, anchor) = compaction::mid_run_context_tokens(context, self.delta_inflation);
        let anchor_message = anchor.as_ref().and_then(|a| match context.get(a.index) {
            Some(Message::Assistant(m)) => Some(m),
            _ => None,
        });
        let adaptive = match anchor_message {
            Some(m) => self.record_adaptive_call(context_tokens, m),
            None => self.adaptive_settings(),
        };
        if !compaction::should_compact(context_tokens, window, &adaptive, 0) {
            return Maintenance::NotNeeded;
        }
        if let Some(anchor) = anchor {
            if self.last_anchor_signature.as_deref() == Some(anchor.signature.as_str()) {
                return Maintenance::NotNeeded;
            }
            self.last_anchor_signature = Some(anchor.signature);
        }
        // 이력을 고치기 전에 지금까지의 엔트리를 디스크에 내린다.
        if let Err(e) = session.flush() {
            return Maintenance::Failed(e.to_string());
        }
        // 원본 `#runMidRunMaintenance`의 도구 출력 가지치기: 임계를 넘은 뒤 먼저 낡은 출력을 줄인다.
        // 어림이 압축을 피하게 할 만큼 크면 실제로 가지치고, 가지친 양을 반영해 다시 임계와 견준다.
        let mut prune_result = None;
        {
            let branch: Vec<SessionEntry> = session.get_branch(None).into_iter().cloned().collect();
            if let Ok(estimate) = pruning::estimate_tool_output_prune_savings(&branch, &pruning::default_prune_config(), &pruning::PruneOptions { relaxed_minimum: Some(0), artifact_ref_max_chars: Some(PRUNED_ARTIFACT_REF_MAX_CHARS) })
                && estimate.tokens_saved > 0
                && !compaction::should_compact(context_tokens.saturating_sub(estimate.tokens_saved), window, &adaptive, 0)
            {
                match self.prune_tool_outputs(session, cfg, cancel, true, None).await {
                    Ok(result) => prune_result = result,
                    Err(e) => return Maintenance::Failed(e),
                }
                if let Some(r) = &prune_result {
                    if r.artifact_persistence_failure {
                        // 산출물 보관이 불가능하면 유지보수를 실패로 끝낸다(바뀌지 않은 컨텍스트를 다시 보내지 않는다).
                        return Maintenance::Failed(MAINTENANCE_FAILED.to_string());
                    }
                    context_tokens = context_tokens.saturating_sub(r.tokens_saved);
                }
            }
        }
        if !compaction::should_compact(context_tokens, window, &self.adaptive_settings(), 0) {
            return match prune_result {
                Some(r) if r.committed => Maintenance::Rewritten(session.messages()),
                _ => Maintenance::NotNeeded,
            };
        }
        // 줄여도 임계를 넘으면 먼저 큰 창 모델로 올라타 본다(원본 2단계): 올라탔으면 고치지 않은 컨텍스트로 같은 실행을 큰 모델로 잇는다.
        if let Some(last) = context.iter().rev().find_map(|m| match m {
            Message::Assistant(a) => Some(a),
            _ => None,
        }) && !matches!(last.stop_reason, StopReason::Aborted | StopReason::Error)
            && self.try_promotion(last, session, cfg, cancel)
        {
            return Maintenance::Rewritten(context.to_vec());
        }
        // 그래도 넘으면 압축한다.

        match self.auto_compact(Reason::Threshold, false, false, context, session, cfg, cancel, &mut emit).await {
            Status::Compacted => Maintenance::Rewritten(session.messages()),
            // 취소되면 루프가 취소를 보고 끝낸다.
            Status::Aborted => Maintenance::NotNeeded,
            // 줄일 것이 없어 건너뛴 경우: 고치지 않은 컨텍스트가 예약분을 두고도 창에 들어가면 그대로 보낸다.
            // 다만 가지치기가 이미 이력을 고쳤으면 실행은 새 컨텍스트로 다시 시작한다(원본 `#runMidRunMaintenance` 25641).
            Status::Skipped if context_tokens + self.settings.reserve_tokens <= window => match prune_result {
                Some(r) if r.committed => Maintenance::Rewritten(session.messages()),
                _ => Maintenance::NotNeeded,
            },
            Status::Skipped => Maintenance::Failed(NOT_COMMITTED.to_string()),
            Status::Failed(message) => Maintenance::Failed(message),
        }
    }

    /// 원본 `#checkCompaction`의 임계 길: 마지막 assistant 응답의 사용량이 임계를 넘으면 압축한다.
    /// 이력을 고쳤으면 새 컨텍스트를 돌려준다.
    #[allow(clippy::too_many_arguments)]
    pub async fn after_assistant(
        &mut self,
        check: UsageCheck<'_>,
        context: &[Message],
        injected: &Injected,
        session: &mut SessionManager,
        cfg: &LoopConfig,
        cancel: &Cancel,
        mut emit: impl FnMut(&AgentEvent),
    ) -> Option<Vec<Message>> {
        let (last, at_run_end) = match check {
            UsageCheck::RunEnd(last) => (last, true),
            UsageCheck::BeforePrompt(last) => (last, false),
        };
        self.sync_promotion_settings(cfg);
        // 원본은 실행 끝에서만 중단된 응답을 건너뛴다(`skipAbortedCheck`).
        if at_run_end && last.stop_reason == StopReason::Aborted {
            return None;
        }
        // 오버플로로 끝난 응답은 실행 끝에서도, 다음 프롬프트 앞에서도 복구한다(원본 `#checkCompaction(lastAssistant, false)`).
        // 프롬프트 앞의 복구가 건 다시 시도는 그 프롬프트가 프롬프트 세대를 바꿔 버려지므로 걸지 않는다(실측 overflowpre2:
        // `willRetry: true`인데 다시 보내는 요청이 없다).
        if Self::is_overflow(last, session, cfg) {
            let mut rewritten = self.recover_overflow(last, context, session, cfg, cancel, &mut emit).await;
            if !at_run_end {
                self.follow_up = None;
                // 실행 끝의 복구는 이어 가기 전에 실행기가 실패한 응답을 뺀다. 프롬프트 앞에서는 여기서 뺀다(압축한 세션의 남긴 구간 끝에 있다).
                if let Some(messages) = rewritten.as_mut() {
                    strip_overflow_failed_turn(messages, cfg.model.context_window);
                }
            }
            return rewritten;
        }
        // 오류로 끝난 응답에는 믿을 사용량이 없다. 인계 전략의 프롬프트 앞 검사는 하지 않는다(모듈 문서 참조).
        if !self.settings.enabled || self.settings.strategy == Strategy::Off || last.stop_reason == StopReason::Error {
            return None;
        }
        if self.settings.strategy == Strategy::Handoff && !at_run_end {
            return None;
        }
        let mut context_tokens = compaction::context_tokens(&last.usage);
        let adaptive = self.record_adaptive_call(context_tokens, last);
        if !compaction::should_compact(context_tokens, cfg.model.context_window, &adaptive, 0) {
            return None;
        }
        // 원본 `#checkCompaction`의 임계 길 1): 줄이면 압축을 피할 수 있으면 먼저 낡은 도구 출력을 가지친다.
        let mut pruned = None;
        {
            let branch: Vec<SessionEntry> = session.get_branch(None).into_iter().cloned().collect();
            if let Ok(estimate) = pruning::estimate_tool_output_prune_savings(&branch, &pruning::default_prune_config(), &pruning::PruneOptions { relaxed_minimum: Some(0), artifact_ref_max_chars: Some(PRUNED_ARTIFACT_REF_MAX_CHARS) })
                && estimate.tokens_saved > 0
                && !compaction::should_compact(context_tokens.saturating_sub(estimate.tokens_saved), cfg.model.context_window, &adaptive, 0)
            {
                match self.prune_tool_outputs(session, cfg, cancel, true, None).await {
                    Ok(result) => pruned = result,
                    Err(e) => emit(&AgentEvent::Notice { level: "error".into(), message: e, source: None }),
                }
                if let Some(r) = &pruned {
                    context_tokens = context_tokens.saturating_sub(r.tokens_saved);
                }
            }
        }
        if !compaction::should_compact(context_tokens, cfg.model.context_window, &self.adaptive_settings(), 0) {
            // 가지치기로 임계 아래에 들어왔다: 압축은 하지 않는다(원본은 `shouldCompact`가 거짓이면 그대로 둔다).
            return match pruned {
                Some(r) if r.committed => Some(session.messages()),
                _ => None,
            };
        }
        // 원본: 압축하기 전에 큰 창 모델로 올라타 본다. 올라타면 압축도 자동 계속도 없다(가지친 이력은 그대로 간다).
        if self.try_promotion(last, session, cfg, cancel) {
            return match pruned {
                Some(r) if r.committed => Some(session.messages()),
                _ => None,
            };
        }
        // 인계 전략: 인계가 되면 이 실행기의 이력은 그대로 두고 실행기가 새 세션으로 갈아탄다. 문서가 비어 맥락 전체 압축으로
        // 넘어갔으면 그 결과로 아래 자동 계속을 따진다.
        let status = if self.settings.strategy == Strategy::Handoff {
            match self.auto_handoff(Reason::Threshold, true, context, injected, session, cfg, cancel, &mut emit).await {
                Some(status) => status,
                None => return None,
            }
        } else {
            self.auto_compact(Reason::Threshold, false, false, context, session, cfg, cancel, &mut emit).await
        };
        // 원본은 압축했거나 줄일 것이 없어 건너뛴 뒤 자동 계속을 따져 본다. 미완 작업(대기 메시지, 길이 제한으로 끊긴 응답, 활성 목표,
        // 열린 할 일)이 있으면 이어 가라는 프롬프트로 새 실행을 열고(실행 끝에서만), 없으면 알림만 낸다.
        // 원본의 자동 계속은 프롬프트 뒤 작업으로 걸려 조금 뒤에 돈다(`#scheduleAutoContinuePrompt`). 그래서 프롬프트 앞의 검사에서
        // 걸린 것은 그 프롬프트의 사용자 메시지가 나간 뒤에 알림을 낸다. 다만 바로 뒤의 어림 검사가 압축을 또 돌리면 알림이 나오지
        // 않는다(실측 `parity/compaction_probe.py`: endcut2·crosscut은 사용자 메시지 뒤에 나오고, crossbig는 나오지 않는다.
        // 걸어 둔 작업은 프롬프트 세대가 바뀌기 전에 끝나야 알림을 내므로 시각에 따라 갈린다. endbig2는 11-12의 원본 빌드에서는
        // 나오지 않았고 고정 사본 `.orig/gjc-0.20.0`에서는 두 번째 검사 뒤·`agent_start` 앞에 3번 모두 나왔다. 여기서는 앞의 관측을
        // 따른다 — `parity.md` 압축 절의 "원본 쪽 경합").
        if matches!(status, Status::Compacted | Status::Skipped) && self.settings.auto_continue {
            if self.has_unfinished_work(last) {
                // 프롬프트 앞에서는 그 프롬프트가 이어 가므로 따로 열지 않는다(원본은 프롬프트 세대가 바뀔 뒤 후속 작업을 건너뛴다).
                if at_run_end {
                    self.follow_up = Some(FollowUp::Prompt);
                }
            } else if at_run_end {
                emit(&AgentEvent::Notice { level: "info".into(), message: AUTO_CONTINUE_SKIPPED.into(), source: None });

            } else {
                self.pending_continue_notice = true;
            }
        }
        matches!(status, Status::Compacted).then(|| session.messages())
    }

    /// 원본 `runIdleCompaction`→`#runAutoCompaction("idle", false, true)`: 대화형 화면이 쉬는 동안 맥락이 유휴 임계를 넘으면 돌린다.
    /// `compaction.enabled`는 보지 않고 `strategy: off`만 건너뛴다. 인계 전략이면 그 자리에서 인계한다(미루지 않는다). 자동 계속은 없다.
    /// 이력을 고쳤으면 새 컨텍스트를 돌려준다(인계는 [`Maintainer::take_handoff`]에 문서를 두고 `None`).
    pub async fn run_idle(
        &mut self,
        context: &[Message],
        injected: &Injected,
        session: &mut SessionManager,
        cfg: &LoopConfig,
        cancel: &Cancel,
        mut emit: impl FnMut(&AgentEvent),
    ) -> Option<Vec<Message>> {
        self.sync_promotion_settings(cfg);
        let status = match self.settings.strategy {
            Strategy::Off => return None,
            Strategy::Handoff => self.auto_handoff(Reason::Idle, false, context, injected, session, cfg, cancel, &mut emit).await?,
            _ => self.auto_compact(Reason::Idle, false, false, context, session, cfg, cancel, &mut emit).await,
        };
        matches!(status, Status::Compacted).then(|| session.messages())
    }

    /// 원본 `#checkEstimatedContextBeforePromptOnce`: 넣으려는 메시지(`pending`)까지 어림해 임계를 넘으면 압축한다.
    /// 결과와 상관없이 프롬프트는 들어간다. 이력을 고쳤으면 새 컨텍스트를 돌려준다.
    #[allow(clippy::too_many_arguments)]
    pub async fn before_prompt(
        &mut self,
        context: &[Message],
        pending: &[Message],
        injected: &Injected,
        session: &mut SessionManager,
        cfg: &LoopConfig,
        cancel: &Cancel,
        mut emit: impl FnMut(&AgentEvent),
    ) -> Option<Vec<Message>> {
        self.sync_promotion_settings(cfg);
        let window = cfg.model.context_window;
        if window == 0 {
            return None;
        }
        // 원본 F6 비상 바닥: 자원 사용이 바닥을 넘으면 압축이 꺼져 있어도(`force`) 오버플로 복구처럼 압축한다. 인계 전략이어도
        // 맥락 전체 압축이고, 이어 가기는 걸지 않는다(`continueAfterMaintenance: false`).
        if emergency::reason(&emergency::sample(context, session), &emergency::Limits::resolve()).is_some() {
            self.pending_continue_notice = false;
            let status = self.auto_compact(Reason::Overflow, false, false, context, session, cfg, cancel, &mut emit).await;
            return matches!(status, Status::Compacted).then(|| session.messages());
        }
        if !self.settings.enabled || self.settings.strategy == Strategy::Off {
            return None;
        }
        let fixed = || {
            let specs: Vec<ToolSpec> =
                cfg.tools.iter().map(|t| ToolSpec::from_tool(t.as_ref())).collect();
            compaction::non_message_tokens(&cfg.system_prompt, &specs)
        };
        let mut tokens = compaction::pre_prompt_context_tokens(context, pending, session.latest_compaction_timestamp_ms(), self.delta_inflation, fixed);
        let adaptive = self.adaptive_settings();
        if !compaction::should_compact(tokens, window, &adaptive, 0) {
            // 원본 `#maybeRunBelowThresholdMaintenancePrune`: 임계 아래라도 켜둔 유지보수 게이트를 넘으면 가지친다.
            return self.maybe_run_below_threshold_maintenance_prune(context, session, cfg, cancel, &mut emit).await;
        }
        // 임계를 넘었다: 어림이 압축을 피하게 할 만큼 크면 먼저 낡은 도구 출력을 가지친다.
        let mut pruned = None;
        {
            let branch: Vec<SessionEntry> = session.get_branch(None).into_iter().cloned().collect();
            if let Ok(estimate) = pruning::estimate_tool_output_prune_savings(&branch, &pruning::default_prune_config(), &pruning::PruneOptions { relaxed_minimum: Some(0), artifact_ref_max_chars: Some(PRUNED_ARTIFACT_REF_MAX_CHARS) })
                && estimate.tokens_saved > 0
                && !compaction::should_compact(tokens.saturating_sub(estimate.tokens_saved), window, &adaptive, 0)
            {
                match self.prune_tool_outputs(session, cfg, cancel, true, None).await {
                    Ok(result) => pruned = result,
                    Err(e) => emit(&AgentEvent::Notice { level: "error".into(), message: e, source: None }),
                }
                if let Some(r) = &pruned {
                    tokens = tokens.saturating_sub(r.tokens_saved);
                }
            }
        }
        if !compaction::should_compact(tokens, window, &self.adaptive_settings(), 0) {
            return match pruned {
                Some(r) if r.committed => Some(session.messages()),
                _ => None,
            };
        }
        // 사용량 검사가 걸어 둔 자동 계속 알림은 여기서 압축을 또 돌리면 나오지 않는다(`after_assistant`의 실측 참조).
        self.pending_continue_notice = false;
        // 원본은 이 검사의 인계를 미루지 않고(`deferHandoffMaintenance: false`) 이어 가기도 걸지 않는다(`continueAfterMaintenance: false`).
        let status = if self.settings.strategy == Strategy::Handoff {
            match self.auto_handoff(Reason::Threshold, false, context, injected, session, cfg, cancel, &mut emit).await {
                Some(status) => status,
                None => return None,
            }
        } else {
            self.auto_compact(Reason::Threshold, false, false, context, session, cfg, cancel, &mut emit).await
        };
        matches!(status, Status::Compacted).then(|| session.messages())
    }

    /// 원본 `#maybeRunBelowThresholdMaintenancePrune`: 임계 아래의 `before_prompt` 길.
    /// 켜둔(`maintenancePruningEnabled`) 유지보수 게이트(`shouldRunMaintenancePrune`)를 넘어야 가지치고,
    /// 실제 절약이 캐시 세대 초기화 비용을 넘지 못하면 commitGate가 커밋을 거절한다.
    async fn maybe_run_below_threshold_maintenance_prune(
        &mut self,
        context: &[Message],
        session: &mut SessionManager,
        cfg: &LoopConfig,
        cancel: &Cancel,
        emit: &mut impl FnMut(&AgentEvent),
    ) -> Option<Vec<Message>> {
        if !self.settings.maintenance_pruning_enabled {
            return None;
        }
        let branch: Vec<SessionEntry> = session.get_branch(None).into_iter().cloned().collect();
        let Ok(estimate) = pruning::estimate_tool_output_prune_savings(&branch, &pruning::default_prune_config(), &pruning::PruneOptions { relaxed_minimum: None, artifact_ref_max_chars: Some(PRUNED_ARTIFACT_REF_MAX_CHARS) }) else {
            return None;
        };
        let cache_epoch_reset_cost = last_cache_epoch_reset_cost(context);
        if !pruning::should_run_maintenance_prune(self.settings.maintenance_pruning_enabled, estimate.tokens_saved, self.settings.maintenance_pruning_min_savings_tokens, cache_epoch_reset_cost) {
            return None;
        }
        // 커밋은 실제 절약으로 가른다: 어림으로 걸고 실제로 가른다.
        let cost = cache_epoch_reset_cost;
        let result = self
            .prune_tool_outputs(session, cfg, cancel, false, Some(&move |_, actual_savings| actual_savings > cost))
            .await;
        let result = match result {
            Ok(result) => result,
            Err(e) => {
                emit(&AgentEvent::Notice { level: "error".into(), message: e, source: None });
                return None;
            }
        };
        let prune_result = result?;
        if prune_result.pruned_count == 0 {
            return None;
        }
        if !prune_result.committed {
            emit(&AgentEvent::Notice {
                level: "info".into(),
                message: format!("Maintenance pruning skipped: actual savings {} tokens <= cache-epoch reset cost {} after artifact notices/publication rollback.", prune_result.tokens_saved, cache_epoch_reset_cost),
                source: Some("maintenance-prune".into()),
            });
            return None;
        }
        let reset_reason = if prune_result.tokens_saved > cache_epoch_reset_cost {
            format!("below-threshold maintenance: reclaimed {} tokens > cache-epoch reset cost {}", prune_result.tokens_saved, cache_epoch_reset_cost)
        } else {
            format!("below-threshold maintenance: reclaimed {} tokens <= cache-epoch reset cost {}", prune_result.tokens_saved, cache_epoch_reset_cost)
        };
        emit(&AgentEvent::Notice {
            level: "info".into(),
            message: format!("Maintenance pruning reclaimed {} tokens from {} stale tool outputs ({}).", prune_result.tokens_saved, prune_result.pruned_count, reset_reason),
            source: Some("maintenance-prune".into()),
        });
        Some(session.messages())
    }

    /// 원본 `#pruneToolOutputs`: 낡은 도구 출력을 산출물로 덜어 낸 뒤 세션 엔트리를 통지로 바꾼다.
    ///
    /// `over_threshold`가 참이면 보통의 최소 절약을 쓰지 않고(이미 임계를 넘었다), 거짓이면
    /// `commitGate`로 실제 절약을 가른다(임계 아래 유지보수). 모든 변경은 하나의 트랜잭션이다:
    /// 산출물을 먼저 내고, 게이트가 거절하면 산출물도 거둔다.
    async fn prune_tool_outputs(
        &mut self,
        session: &mut SessionManager,
        cfg: &LoopConfig,
        cancel: &Cancel,
        over_threshold: bool,
        commit_gate: Option<&dyn Fn(usize, u64) -> bool>,
    ) -> Result<Option<PruneOutcome>, String> {
        let mut branch: Vec<SessionEntry> = session.get_branch(None).into_iter().cloned().collect();
        // 원본 `ensureArtifactManager`: 세션 파일 옆 폴더, 메모리 세션은 임시 폴더. 둘 다 늘 있다.
        let dir = session.artifacts_dir();
        let mut config = pruning::default_prune_config();
        if over_threshold {
            config.minimum_savings = 0;
        }
        let plan = pruning::plan_tool_output_prune(&branch, &config, &pruning::PruneOptions::default())?;

        let remove_published = |published: &HashMap<String, pruning::EvictionHandle>, dir: &Path| {
            for handle in published.values() {
                let _ = gjc_tools::artifact::remove_named_best_effort(dir, &format!("{}.evicted.log", handle.artifact_id));
            }
        };

        // 정확한 원문을 후보 하나씩 게시한다(글뿐인 결과만).
        let mut published: HashMap<String, pruning::EvictionHandle> = HashMap::new();
        for digest in &plan.digests {
            if cancel.is_cancelled() {
                break;
            }
            let Some(proposal) = plan.replacements.iter().find(|c| c.entry_id == digest.entry_id) else { continue };
            if !proposal.complete {
                continue;
            }
            let Some(msg) = branch
                .iter()
                .find(|e| e.id == digest.entry_id)
                .and_then(|e| e.raw.get("message"))
                .filter(|m| m.get("role").and_then(Value::as_str) == Some("toolResult"))
            else {
                continue;
            };
            let (text, _) = pruning::extract_tool_output_text(msg);
            match gjc_tools::artifact::publish_exact_text(&dir, &text, "evicted") {
                gjc_tools::artifact::PublishOutcome::Saved { artifact_id, uri, bytes, sha256 } => {
                    published.insert(digest.entry_id.clone(), pruning::EvictionHandle { artifact_id, uri, bytes, sha256 });
                }
                gjc_tools::artifact::PublishOutcome::Failed { .. } => {
                    remove_published(&published, &dir);
                    return Ok(Some(PruneOutcome { pruned_count: published.len() as u64, tokens_saved: 0, committed: false, artifact_persistence_failure: true }));
                }
                // 커밋할 수 없는 것(너무 큰 것)은 게시 목록에 넣지 않는다.
                gjc_tools::artifact::PublishOutcome::Incomplete { .. } => {}
            }
        }

        let cwd = session.cwd().map(str::to_string).unwrap_or_else(|| cfg.cwd.to_string_lossy().into_owned());
        let resolve = |p: &str| resolve_read_path(p, Path::new(&cwd));

        // 어림(복사본): 실제로 바뀔 엔트리 수와 절약을 가늠한다. 도구 출력의 절약은
        // 게시된 것만 잠근다(게시 못 한 다이제스트는 commit에도 오지 않는다).
        let (estimated_count, estimated_savings) = {
            let mut estimate_entries = branch.clone();
            let arg_est = pruning::prune_assistant_tool_arguments(&mut estimate_entries, &config, 0);
            let file_est = pruning::prune_stale_file_mentions(&mut estimate_entries, &resolve);
            let volatile_est = pruning::prune_superseded_volatile_project_context(&mut estimate_entries);
            let reminder_est = pruning::prune_superseded_maintenance_reminders(&mut estimate_entries);
            let tool_savings: u64 = published
                .iter()
                .map(|(id, handle)| {
                    let Some(proposal) = plan.replacements.iter().find(|c| &c.entry_id == id) else { return 0 };
                    let Some(msg) = branch.iter().find(|e| &e.id == id).and_then(|e| e.raw.get("message")) else { return 0 };
                    let replacement = pruning::create_pruned_notice(proposal.tokens, Some(msg), None, Some(handle.uri.as_str()));
                    proposal.tokens.saturating_sub(compaction::estimate_text_tokens(&[replacement.as_str()]))
                })
                .sum();
            let bytes: u64 = file_est.bytes_saved + volatile_est.bytes_saved + reminder_est.bytes_saved;
            let count = published.len() + arg_est.argument_pruned_count + file_est.changed.len() + volatile_est.changed.len() + reminder_est.changed.len();
            (count, tool_savings + arg_est.argument_tokens_saved + (bytes as f64 / 4.0).round() as u64)
        };
        if estimated_count == 0 || cancel.is_cancelled() {
            remove_published(&published, &dir);
            return Ok(None);
        }
        if let Some(gate) = commit_gate
            && !gate(estimated_count, estimated_savings)
        {
            remove_published(&published, &dir);
            return Ok(Some(PruneOutcome { pruned_count: estimated_count as u64, tokens_saved: estimated_savings, committed: false, artifact_persistence_failure: false }));
        }
        if cancel.is_cancelled() {
            remove_published(&published, &dir);
            return Ok(None);
        }

        // 게시에 성공한 것만 커밋한다.
        let committed_plan = pruning::PrunePlan {
            pruned_count: plan.pruned_count,
            tokens_saved: plan.tokens_saved,
            digests: plan.digests.iter().filter(|d| published.contains_key(&d.entry_id)).cloned().collect(),
            replacements: plan.replacements.iter().filter(|r| published.contains_key(&r.entry_id)).cloned().collect(),
        };
        let mut overrides: HashMap<String, pruning::CommitReplacement> = HashMap::new();
        for digest in &committed_plan.digests {
            let proposal = committed_plan.replacements.iter().find(|c| c.entry_id == digest.entry_id);
            let handle = published.get(&digest.entry_id);
            let msg = branch.iter().find(|e| e.id == digest.entry_id).and_then(|e| e.raw.get("message")).filter(|m| m.get("role").and_then(Value::as_str) == Some("toolResult"));
            if let (Some(proposal), Some(handle), Some(msg)) = (proposal, handle, msg) {
                overrides.insert(
                    digest.entry_id.clone(),
                    pruning::CommitReplacement {
                        replacement_text: Some(pruning::create_pruned_notice(proposal.tokens, Some(msg), None, Some(handle.uri.as_str()))),
                        eviction: Some(handle.clone()),
                    },
                );
            }
        }
        let pruned_at = now_ms();
        let outcomes = pruning::commit_tool_output_prune(&mut branch, &committed_plan, &overrides, pruned_at);
        let mut committed_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        for outcome in &outcomes {
            match outcome {
                pruning::CommitOutcome::Committed { entry_id } => {
                    committed_ids.insert(entry_id.clone());
                }
                other => {
                    if let Some(handle) = published.remove(other.entry_id()) {
                        let _ = gjc_tools::artifact::remove_named_best_effort(&dir, &format!("{}.evicted.log", handle.artifact_id));
                    }
                }
            }
        }

        // 실제 변경: 도구 출력에 이어 인수·파일 언급·휘발 컨텍스트·유지보수 알림을 같은 가지로 가지친다.
        let arg_result = pruning::prune_assistant_tool_arguments(&mut branch, &config, pruned_at);
        let file_result = pruning::prune_stale_file_mentions(&mut branch, &resolve);
        let volatile_result = pruning::prune_superseded_volatile_project_context(&mut branch);
        let reminder_result = pruning::prune_superseded_maintenance_reminders(&mut branch);
        let tool_tokens_saved: u64 = committed_ids
            .iter()
            .filter_map(|id| {
                let proposal = committed_plan.replacements.iter().find(|c| &c.entry_id == id)?;
                let msg = branch.iter().find(|e| &e.id == id).and_then(|e| e.raw.get("message"))?;
                let (text, _) = pruning::extract_tool_output_text(msg);
                Some(proposal.tokens.saturating_sub(compaction::estimate_text_tokens(&[text.as_str()])))
            })
            .sum();
        let pruned_count = committed_ids.len() + arg_result.argument_pruned_count + file_result.changed.len() + volatile_result.changed.len() + reminder_result.changed.len();
        let bytes: u64 = file_result.bytes_saved + volatile_result.bytes_saved + reminder_result.bytes_saved;
        let tokens_saved = tool_tokens_saved + arg_result.argument_tokens_saved + (bytes as f64 / 4.0).round() as u64;
        if pruned_count == 0 || cancel.is_cancelled() {
            remove_published(&published, &dir);
            return Ok(None);
        }

        // 기록: 바뀐 엔트리를 id로 정본에 되돌려 쓰고 세션 파일을 다시 쓴다(원본 `applyEntryMessageUpdates`·`rewriteEntries`).
        let updates: Vec<SessionEntry> = branch
            .iter()
            .filter(|e| {
                committed_ids.contains(&e.id)
                    || arg_result.pruned_entry_ids.contains(&e.id)
                    || file_result.changed.contains(&e.id)
                    || volatile_result.changed.contains(&e.id)
                    || reminder_result.changed.contains(&e.id)
            })
            .cloned()
            .collect();
        if let Err(e) = session.apply_entry_updates(&updates) {
            remove_published(&published, &dir);
            return Err(e.to_string());
        }
        // 이력 재기록으로 프로바이더 세션 상태가 틀어진다(원본 `#closeCodexProviderSessionsForHistoryRewrite`).
        if let Some(state) = &cfg.options.provider_state {
            state.clear();
        }
        Ok(Some(PruneOutcome { pruned_count: pruned_count as u64, tokens_saved, committed: true, artifact_persistence_failure: false }))
    }

    /// 설정 파일이 바뀌어 압축 설정을 다시 읽는다(원본은 압축할 때마다 `settings.get("compaction")`을 읽는다).
    pub fn set_settings(&mut self, settings: CompactionSettings) {
        self.base_settings = settings.clone();
        self.settings = settings;
    }

    /// `contextPromotion.enabled`를 건다(설정을 다시 읽을 때마다).
    pub fn set_context_promotion(&mut self, enabled: bool) {
        self.promotion_enabled = enabled;
    }

    /// 유지보수가 큰 창 모델로 올라탔으면 그 모델과 키를 꺼낸다. 실행기는 다음 요청부터 이 모델로 보낸다.
    /// 걸어 둔 승격(꺼내지 않는다). 실행 가운데 유지보수가 올라탔을 때 실행기가 같은 실행의 다음 요청부터 그 모델로 보내는 데 쓴다.
    pub fn promotion(&self) -> Option<&(Model, Option<String>)> {
        self.pending_promotion.as_ref()
    }

    pub fn take_promotion(&mut self) -> Option<(Model, Option<String>)> {
        self.pending_promotion.take()
    }

    /// 원본 `#compactionSettingsForContextPromotion`: 큰 창 모델로 올라타 있고 기본 임계 천장(300K)이 걸리는 창이면, 올라탄 까닭인
    /// 그 천장 대신 예약 기반 임계(`창 - effectiveReserveTokens`)를 쓴다. 유지보수 진입마다 지금 모델로 다시 맞춘다.
    fn sync_promotion_settings(&mut self, cfg: &LoopConfig) {
        let mut settings = self.base_settings.clone();
        let window = cfg.model.context_window;
        if self.promoted.as_deref() == Some(model_key(&cfg.model).as_str()) && compaction::is_default_ceiling_applied(window, &settings) {
            settings.threshold_tokens = window.saturating_sub(compaction::effective_reserve_tokens(window, &settings, 0)) as f64;
        }
        self.settings = settings;
    }

    /// 원본 `#tryContextPromotion`: `contextPromotion.enabled`이고, 응답이 지금 모델의 것이며, 지금 모델의 `contextPromotionTarget`이
    /// 자격 있는 더 큰 창의 모델이면 그 모델로 옮겨 탄다(세션에 `model_change` temporary를 적고, 모델은 실행기가 깐다). 옮겼으면 `true`.
    /// 대상 해석은 원본 `#resolveContextPromotionConfiguredTarget`: `provider/id`가 가용 모델에 있으면 그것, 아니면 같은 공급자의 id.
    fn try_promotion(&mut self, last: &AssistantMessage, session: &mut SessionManager, cfg: &LoopConfig, cancel: &Cancel) -> bool {
        if cancel.is_cancelled() || !self.promotion_enabled {
            return false;
        }
        let current = &cfg.model;
        if last.provider != current.provider || last.model != current.id || current.context_window == 0 {
            return false;
        }
        let (Some(registry), Some(target)) = (&self.registry, current.context_promotion_target.as_deref().map(str::trim).filter(|t| !t.is_empty())) else {
            return false;
        };
        let available = registry.available_models();
        let explicit = target.split_once('/').and_then(|(provider, id)| available.iter().find(|m| m.provider == provider && m.id == id));
        let Some(candidate) = explicit.or_else(|| available.iter().find(|m| m.provider == current.provider && m.id == target)).map(|m| (*m).clone()) else {
            return false;
        };
        if (candidate.provider == current.provider && candidate.id == current.id) || candidate.context_window <= current.context_window {
            return false;
        }
        let Some(key) = registry.api_key(&candidate) else { return false };
        if let Err(e) = session.append_model_change(&model_key(&candidate), Some("temporary")) {
            eprintln!("Warning: failed to persist session entry: {e}");
        }
        self.promoted = Some(model_key(&candidate));
        self.pending_promotion = Some((candidate, Some(key)));
        true
    }

    /// `compaction.auto.set`: 자동 압축을 켜고 끈다(원본 `setAutoCompactionEnabled`). 수동 압축은 이 값과 상관없다.
    pub fn set_auto_enabled(&mut self, on: bool) {
        self.base_settings.enabled = on;
        self.settings.enabled = on;
    }

    /// `compaction.run`의 압축(원본 `compact()`): 임계와 상관없이 지금 이력을 요약해 `compaction` 엔트리를 적는다. 압축할 것이
    /// 없거나 실패하면 `Err`이다(원본 컨트롤은 그래도 `{started:true}`로 답한다, 실측). 이벤트는 내지 않는다(호스트 프레임이 없다, 실측).
    /// 실패 사유: 압축할 것이 없으면 `Skipped`, 취소는 `Aborted`, 요약 실패는 `Failed(사유)`.
    /// 대화형 `/compact`가 원본 `executeCompaction`의 오류 문구(`Compaction cancelled`·`Compaction failed: …`)를 내는 데 쓴다.
    pub async fn compact_manual_result(&mut self, context: &[Message], session: &mut SessionManager, cfg: &LoopConfig, instructions: Option<&str>, cancel: &Cancel) -> Result<Vec<Message>, ManualFailure> {
        if let Err(e) = session.flush() {
            return Err(ManualFailure::Failed(e.to_string()));
        }
        self.sync_promotion_settings(cfg);
        self.manual_instructions = instructions.filter(|i| !i.is_empty()).map(str::to_string);
        let status = self.auto_compact(Reason::Threshold, false, true, context, session, cfg, cancel, &mut |_: &AgentEvent| {}).await;
        self.manual_instructions = None;
        match status {
            Status::Compacted => Ok(session.messages()),
            Status::Skipped => Err(ManualFailure::Skipped),
            Status::Aborted => Err(ManualFailure::Aborted),
            Status::Failed(message) => Err(ManualFailure::Failed(message)),
        }
    }

    /// 프롬프트 앞의 사용량 검사가 걸어 둔 자동 계속 알림을 꺼낸다. 프롬프트의 사용자 메시지를 낸 뒤에 부른다.
    pub fn take_continue_notice(&mut self) -> Option<AgentEvent> {
        std::mem::take(&mut self.pending_continue_notice).then(|| AgentEvent::Notice { level: "info".into(), message: AUTO_CONTINUE_SKIPPED.into(), source: None })
    }

    /// 원본 `#runAutoCompactionImpl`의 `handoff` 길(`strategy: handoff`, 오버플로가 아닌 까닭)과 `handoff({autoTriggered})`의 문서 만들기:
    /// 지금 대화(휘발 컨텍스트 뺀 이력)로 인계 문서를 만들어 [`Maintainer::take_handoff`]에 둔다. 세션 갈아타기는 실행기가 한다.
    /// 인계했으면 `None`, 아니면 이 유지보수의 끝 상태다. 문서가 비면 시작 이벤트를 다시 내지 않고 맥락 전체 압축으로 넘어간다.
    /// `continue_after`면 인계 뒤 자동 계속을 따진다: 새 세션에는 목표·할 일·활성 워크플로가 없으므로 대기 메시지가 없으면 알림만 낸다.
    #[allow(clippy::too_many_arguments)]
    async fn auto_handoff(
        &mut self,
        reason: Reason,
        continue_after: bool,
        context: &[Message],
        injected: &Injected,
        session: &mut SessionManager,
        cfg: &LoopConfig,
        cancel: &Cancel,
        emit: &mut impl FnMut(&AgentEvent),
    ) -> Option<Status> {
        let end = |aborted: bool, error_message: Option<String>| AgentEvent::AutoCompactionEnd {
            action: HANDOFF_ACTION.into(),
            result: None,
            aborted,
            will_retry: false,
            error_message,
            skipped: None,
            continuation_skip_reason: None,
        };
        if cancel.is_cancelled() {
            return Some(Status::Aborted);
        }
        emit(&AgentEvent::AutoCompactionStart { reason: reason.as_str().into(), action: HANDOFF_ACTION.into() });
        let _ = self.snapshot(true);
        // 원본 `handoff()`가 던지는 오류는 `Auto-compaction failed: …`로 끝난다.
        let fail = |message: String, emit: &mut dyn FnMut(&AgentEvent)| {
            emit(&end(false, Some(format!("Auto-compaction failed: {message}"))));
            Some(Status::Failed(message))
        };
        if session.get_branch(None).iter().filter(|e| e.kind == "message").count() < 2 {
            return fail("Nothing to hand off (no messages yet)".to_string(), emit);
        }
        let Some(api_key) = cfg.options.api_key.clone() else {
            return fail(format!("No API key for {}", cfg.model.provider), emit);
        };
        let tools: Vec<ToolSpec> = cfg.tools.iter().map(|t| ToolSpec::from_tool(t.as_ref())).collect();
        let messages = without_ephemeral(context, injected);
        let extension = self.settings.handoff_prompt_extension.clone();
        let generated = generate_handoff(cfg, messages, cfg.system_prompt.clone(), tools, Some(AUTO_HANDOFF_THRESHOLD_FOCUS), extension.as_deref(), &api_key, cancel).await;
        match generated {
            Err(_) if cancel.is_cancelled() => {
                emit(&end(true, None));
                Some(Status::Aborted)
            }
            Err(message) => fail(message, emit),
            Ok(document) if document.is_empty() => {
                self.handoff_fallback = true;
                Some(self.auto_compact(reason, false, false, context, session, cfg, cancel, emit).await)
            }
            Ok(document) => {
                self.pending_handoff = Some(document);
                emit(&end(false, None));
                if continue_after && self.settings.auto_continue && !self.work().queued {
                    emit(&AgentEvent::Notice { level: "info".into(), message: AUTO_CONTINUE_SKIPPED.into(), source: None });
                }
                None
            }
        }
    }

    /// 원본 `#runAutoCompactionImpl`의 `context-full` 길. `will_retry`는 오버플로 복구라서 압축 뒤 같은 요청을 다시 보내려는 때다.
    /// `manual`이면 원본 수동 압축(`#compactWithFallbackModel`) 갈래다: 후보는 돌되 인증 실패로만 다음 후보로 넘기고 재시도·서명 검사는 없다.
    #[allow(clippy::too_many_arguments)]
    async fn auto_compact(
        &mut self,
        reason: Reason,
        will_retry: bool,
        manual: bool,
        context: &[Message],
        session: &mut SessionManager,
        cfg: &LoopConfig,
        cancel: &Cancel,
        emit: &mut impl FnMut(&AgentEvent),
    ) -> Status {
        let end = |result: Option<Value>, aborted: bool, error_message: Option<String>, skipped: Option<bool>| AgentEvent::AutoCompactionEnd {
            action: ACTION.into(),
            result,
            aborted,
            will_retry: false,
            error_message,
            skipped,
            continuation_skip_reason: None,
        };
        let failed = |message: &str| match reason {
            Reason::Overflow => format!("Context overflow recovery failed: {message}"),
            Reason::Threshold | Reason::Idle => format!("Auto-compaction failed: {message}"),
        };
        self.overflow_noop_replay = false;
        let handoff_fallback = std::mem::take(&mut self.handoff_fallback);
        if cancel.is_cancelled() {
            return Status::Aborted;
        }
        if !handoff_fallback {
            emit(&AgentEvent::AutoCompactionStart { reason: reason.as_str().into(), action: ACTION.into() });
        }
        // 원본은 시작 이벤트 뒤에 상태 스냅숏을 찍는다(무진전 기억은 압축이 줄일 것이 없어도 관찰로 센다). 인계에서 넘어왔으면 이미 찍었다.
        let snapshot = self.snapshot(!handoff_fallback);
        self.compaction_state = snapshot.context_lines(compaction::state_context(context));

        // 프로바이더가 센 토큰과 어림의 비. 남길 양을 줄이는 쪽(1 이상)으로만 쓴다.
        let ratio = compaction::token_correction_ratio(&cfg.system_prompt, context);
        if let Some(observed) = ratio {
            self.delta_inflation = compaction::delta_inflation(observed);
        }
        let options = PrepareOptions { context_window: Some(cfg.model.context_window), token_correction_ratio: ratio.map(|r| r.max(1.0)) };
        let Some(prepared) = compaction::prepare_compaction(&session.get_branch(None), &self.settings, options) else {
            // 오버플로 복구는 실패한 응답을 뺀 뒤라 줄일 이력이 없는 일이 흔하다. 이어 갈 수 있는 끝이면 같은 요청을 되풀이할 뿐이라
            // 다시 시도하지 않고 오류로 끝낸다. 이어 갈 수 없는 끝이면 이어 가라는 프롬프트로 요청을 바꿔 다시 시도한다.
            let mut event = end(None, false, None, Some(true));
            if reason == Reason::Overflow && will_retry {
                let resumable = can_continue_persisted_history(context);
                // 원본 `overflowNoopWouldReplay`: 이어 갈 수 있는 끝이라도 같은 요청을 되풀이하지 않고
                // 뺐던 실패 응답을 컨텍스트에 다시 붙인다(`beforeTerminalOverflowNoop`).
                self.overflow_noop_replay = resumable;
                let (skip, scheduled) = if resumable { (None, false) } else { self.plan_overflow_retry(context, cfg.model.context_window) };
                if let AgentEvent::AutoCompactionEnd { will_retry, error_message, continuation_skip_reason, .. } = &mut event {
                    *will_retry = scheduled;
                    *continuation_skip_reason = skip.map(str::to_string);
                    if resumable {
                        *error_message = Some(OVERFLOW_NOOP.to_string());
                    }
                }
            }
            emit(&event);
            return Status::Skipped;
        };

        // 원본 `session_before_compact`: 처리기가 취소하면 중단으로 끝나고, `compaction`을 돌려주면 요약을 만들지 않고 그것을 적는다.
        let hook_compaction = match self.before_compact_hook(&prepared, session, options).await {
            BeforeCompact::Cancel => {
                emit(&end(None, true, None, None));
                return Status::Aborted;
            }
            BeforeCompact::Compaction(result) => Some(result),
            BeforeCompact::Proceed => None,
        };
        if cancel.is_cancelled() {
            emit(&end(None, true, None, None));
            return Status::Aborted;
        }
        let from_extension = hook_compaction.is_some();
        let input = match hook_compaction {
            Some(hook) => self.hook_compaction_input(&hook),
            None => match self.generated_compaction_input(reason, manual, &prepared, session, cfg, cancel, emit).await {
                Ok(input) => input,
                Err(status) => return status,
            },
        };
        let (summary, short_summary, tokens_before, details, preserve_data) =
            (input.summary.clone(), input.short_summary.clone(), input.tokens_before, input.details.clone(), input.preserve_data.clone());
        let first_kept_entry_id = input.first_kept_entry_id.clone();
        let compaction_id = match session.append_compaction(input).and_then(|id| session.flush().map(|()| id)) {
            Ok(id) => id,
            Err(e) => {
                let message = e.to_string();
                emit(&end(None, false, Some(failed(&message)), None));
                return Status::Failed(message);
            }
        };
        // 원본 `#recordAdaptiveCompactionReset`: 압축 뒤로 호출 빈도를 새로 센다.
        let now = now_ms();
        self.adaptive.reset(now);
        self.adaptive.record_compact(tokens_before, now);
        self.adaptive_recorded_key = None;
        // 요약으로 바뀐 구간의 큰 본문은 블롭으로 옮기고 세션 파일을 다시 쓴다(원본 `#applyCompactionPostAppend`).
        if let Some(blobs) = &self.blobs_dir
            && let Err(e) = session.evict_compacted_content(&first_kept_entry_id, &compaction_id, blobs)
        {
            let message = e.to_string();
            emit(&end(None, false, Some(failed(&message)), None));
            return Status::Failed(message);
        }
        // 이력이 바뀌었으니 프로바이더에 남은 대화 상태를 믿지 않는다(원본 `#closeCodexProviderSessionsForHistoryRewrite`는
        // `openai-codex-responses`일 때만 그 공급자 세션을 닫는다. 다른 api는 재생 상태를 둔다).
        if cfg.model.api == gjc_core::Api::OpenAiCodexResponses
            && let Some(state) = &cfg.options.provider_state
        {
            state.clear();
        }
        self.after_compact_hook(session, &compaction_id, from_extension).await;
        // 성공한 뒤에 지운다(원본 `#applyCompactionPostAppend` 다음의 지우는 지점).
        self.last_oversized_signature = None;
        let mut result = json!({"summary": summary, "firstKeptEntryId": first_kept_entry_id, "tokensBefore": tokens_before});
        for (key, value) in [("shortSummary", short_summary.map(Value::String)), ("details", details), ("preserveData", preserve_data)] {
            if let Some(value) = value {
                result[key] = value;
            }
        }
        // 오버플로 복구는 압축한 이력으로 같은 요청을 다시 보낸다(원본 `#scheduleOverflowRetryContinuation`).
        let (skip, scheduled) = if will_retry { self.plan_overflow_retry(&session.messages(), cfg.model.context_window) } else { (None, false) };
        let mut event = end(Some(result), false, None, None);
        if let AgentEvent::AutoCompactionEnd { will_retry, continuation_skip_reason, .. } = &mut event {
            *will_retry = scheduled;
            *continuation_skip_reason = skip.map(str::to_string);
        }
        emit(&event);
        Status::Compacted
    }

    /// 원본 `#compactWithFallbackModel`(수동)·후보 사슬(자동)로 요약을 만들어 적을 엔트리를 꾸린다. 끝낼 상태면 `Err`이고 끝 이벤트는 이미 냈다.
    #[allow(clippy::too_many_arguments)]
    async fn generated_compaction_input(
        &mut self,
        reason: Reason,
        manual: bool,
        prepared: &Preparation,
        session: &SessionManager,
        cfg: &LoopConfig,
        cancel: &Cancel,
        emit: &mut impl FnMut(&AgentEvent),
    ) -> Result<CompactionInput, Status> {
        let end = |result: Option<Value>, aborted: bool, error_message: Option<String>, skipped: Option<bool>| AgentEvent::AutoCompactionEnd {
            action: ACTION.into(),
            result,
            aborted,
            will_retry: false,
            error_message,
            skipped,
            continuation_skip_reason: None,
        };
        let failed = |message: &str| match reason {
            Reason::Overflow => format!("Context overflow recovery failed: {message}"),
            Reason::Threshold | Reason::Idle => format!("Auto-compaction failed: {message}"),
        };
        // 후보 모델 사슬(원본 `#getCompactionModelCandidates` + `modelSupportsMaintenanceCalls` 거르기).
        let candidates = self.compaction_candidates(cfg);
        if candidates.is_empty() {
            emit(&end(None, false, None, Some(true)));
            return Err(Status::Skipped);
        }
        // 같은 요약 요청이 창을 넘겨 실패한 뒤 요청이 바뀌지 않았으면 되풀이하지 않는다(원본 서명 검사). 수동 압축에는 없다.
        let signature = (!manual).then(|| self.attempt_signature(prepared, session, &candidates, cfg));
        if signature.is_some() && self.last_oversized_signature.as_deref() == signature.as_deref() {
            emit(&AgentEvent::AutoCompactionEnd {
                action: ACTION.into(),
                result: None,
                aborted: false,
                will_retry: false,
                error_message: Some(OVERSIZED_SKIP.into()),
                skipped: Some(true),
                continuation_skip_reason: None,
            });
            return Err(Status::Skipped);
        }
        let (summary, preserve_data) = match self.summarize_candidates(prepared, &candidates, session, cfg, cancel, emit, manual).await {
            Ok(result) => result,
            Err(_) if cancel.is_cancelled() => {
                emit(&end(None, true, None, None));
                return Err(Status::Aborted);
            }
            Err(message) => {
                // 실패가 창을 넘는 오류면 서명을 남겨 바뀌지 않은 같은 요청을 되풀이하지 않는다(원본의 저장 지점).
                if signature.is_some() && is_oversized_maintenance_error(cfg, &message) {
                    self.last_oversized_signature = signature;
                }
                emit(&end(None, false, Some(failed(&message)), None));
                return Err(Status::Failed(message));
            }
        };
        if cancel.is_cancelled() {
            emit(&end(None, true, None, None));
            return Err(Status::Aborted);
        }

        let (read_files, modified_files) = compaction::compute_file_lists(&prepared.file_ops);
        let summary = compaction::upsert_file_operations(&summary, &read_files, &modified_files);
        let short_summary = compaction::derive_short_summary(&summary);
        let details = json!({ "readFiles": read_files, "modifiedFiles": modified_files });
        // `preserve_data`는 `summarize`가 만들어 왔다(이전 몫에서 원격 압축 키를 빼고, 성공한 원격 결과를 더한다).
        let input = CompactionInput {
            summary: summary.clone(),
            short_summary: Some(short_summary.clone()),
            first_kept_entry_id: prepared.first_kept_entry_id.clone(),
            tokens_before: prepared.tokens_before,
            details: Some(details.clone()),
            from_extension: false,
            preserve_data: Some(preserve_data.clone()),
        };
        Ok(input)
    }

    /// 원본 `session_before_compact` 사건(처리기가 있을 때만). 결과의 `cancel`이 참이면 취소, `compaction`이 있으면 그것을 쓴다.
    async fn before_compact_hook(&self, prepared: &Preparation, session: &SessionManager, options: PrepareOptions) -> BeforeCompact {
        let Some(extensions) = self.extensions.clone().filter(|e| e.has_handlers("session_before_compact")) else { return BeforeCompact::Proceed };
        let path = session.get_branch(None);
        let messages = |range: std::ops::Range<usize>| -> Vec<Value> { entries_to_messages(path.get(range).unwrap_or_default()).iter().map(crate::extension::event_message).collect() };
        let first_kept = path.iter().position(|e| e.id == prepared.first_kept_entry_id).unwrap_or(path.len());
        let set = |set: &std::collections::BTreeSet<String>| set.iter().cloned().collect::<Vec<_>>();
        let settings = &self.settings;
        let mut preparation = json!({
            "firstKeptEntryId": prepared.first_kept_entry_id,
            "messagesToSummarize": messages(prepared.summarize.clone()),
            "turnPrefixMessages": messages(prepared.turn_prefix.clone()),
            "recentMessages": messages(first_kept..path.len()),
            "isSplitTurn": prepared.is_split_turn,
            "tokensBefore": prepared.tokens_before,
            "fileOps": {"read": set(&prepared.file_ops.read), "written": set(&prepared.file_ops.written), "edited": set(&prepared.file_ops.edited)},
            "settings": {"enabled": settings.enabled, "reserveTokens": settings.reserve_tokens, "keepRecentTokens": settings.keep_recent_tokens, "autoContinue": settings.auto_continue, "remoteEnabled": settings.remote_enabled},
            "tokenCorrection": {"ratio": options.token_correction_ratio.map_or(1.0, |r| r.clamp(0.5, 2.0)), "keepRecentTokensCorrected": prepared.keep_recent_tokens_corrected},
        });
        if let Some(previous) = &prepared.previous_summary {
            preparation["previousSummary"] = json!(previous);
        }
        if let Some(previous) = &prepared.previous_preserve_data {
            preparation["previousPreserveData"] = previous.clone();
        }
        let mut event = json!({
            "type": "session_before_compact",
            "preparation": preparation,
            "branchEntries": path.iter().map(|e| e.raw.clone()).collect::<Vec<_>>(),
        });
        if let Some(instructions) = &self.manual_instructions {
            event["customInstructions"] = json!(instructions);
        }
        let Some(result) = extensions.emit("session_before_compact", event).await else { return BeforeCompact::Proceed };
        if result.get("cancel").and_then(Value::as_bool) == Some(true) {
            return BeforeCompact::Cancel;
        }
        match result.get("compaction") {
            Some(compaction) if compaction.is_object() => BeforeCompact::Compaction(compaction.clone()),
            _ => BeforeCompact::Proceed,
        }
    }

    /// 원본 `#prepareCompactionFromHooks`의 `fromHook` 갈래: 처리기가 준 요약 끝에 상태 맥락을 붙이고 나머지 칸은 그대로 쓴다.
    fn hook_compaction_input(&self, hook: &Value) -> CompactionInput {
        let text = |key: &str| hook.get(key).and_then(Value::as_str).map(str::to_string);
        let mut summary = text("summary").unwrap_or_default();
        if !self.compaction_state.is_empty() {
            summary = format!("{summary}\n\n<compaction-state>\n{}\n</compaction-state>", self.compaction_state.join("\n"));
        }
        CompactionInput {
            summary,
            short_summary: text("shortSummary"),
            first_kept_entry_id: text("firstKeptEntryId").unwrap_or_default(),
            tokens_before: hook.get("tokensBefore").and_then(Value::as_u64).unwrap_or(0),
            details: hook.get("details").cloned(),
            from_extension: true,
            preserve_data: hook.get("preserveData").cloned(),
        }
    }

    /// 원본 `#applyCompactionPostAppend`의 `session_compact`: 적은 엔트리를 처리기에 보이고 끝나기를 기다린다.
    async fn after_compact_hook(&self, session: &SessionManager, compaction_id: &str, from_extension: bool) {
        let Some(extensions) = self.extensions.clone().filter(|e| e.has_handlers("session_compact")) else { return };
        let Some(entry) = session.entries().iter().find(|e| e.id == compaction_id).map(|e| e.raw.clone()) else { return };
        extensions.emit("session_compact", json!({"type": "session_compact", "compactionEntry": entry, "fromExtension": from_extension})).await;
    }

    /// 원본 `compact`의 요약 만들기. 파일 목록을 붙이기 전의 요약 글을 돌려준다.
    /// `(model, api_key)`는 이 시도의 후보와 그 키다(원본은 후보의 창으로 프롬프트를 맞춘다).
    async fn summarize(&mut self, prepared: &Preparation, session: &SessionManager, cfg: &LoopConfig, (model, api_key): (&Model, &str), cancel: &Cancel) -> Result<(String, Value), String> {
        let path = session.get_branch(None);
        let messages_of = |range: &std::ops::Range<usize>| entries_to_messages(path.get(range.clone()).unwrap_or_default());
        let to_summarize = messages_of(&prepared.summarize);
        let turn_prefix = messages_of(&prepared.turn_prefix);
        let window = model.context_window;
        let previous = prepared.previous_summary.as_deref();
        let history_prompt = || compaction::summary_prompt(&to_summarize, window, &self.settings, previous, &self.compaction_state, self.manual_instructions.as_deref());

        // 원본 `compact()`의 원격 압축(compaction.ts:1571-1621): 성공해도 요약은 로컬에서 만든다. 원격 몫은
        // `preserveData.openaiRemoteCompaction`이며 다음 요청에서 요약 메시지의 `providerPayload`로 되돌아간다.
        let mut preserve_data = gjc_ai::remote_compaction::with_preserved(prepared.previous_preserve_data.as_ref(), None);
        if self.settings.remote_enabled && gjc_ai::remote_compaction::should_use(model) {
            let prev_remote = gjc_ai::remote_compaction::preserved(prepared.previous_preserve_data.as_ref());
            let prev_history = prev_remote.and_then(|p| (p.provider.as_deref() == Some(model.provider.as_str())).then_some(p.replacement_history));
            let recent_start = prepared.summarize.end.max(prepared.turn_prefix.end);
            let recent = messages_of(&(recent_start..path.len()));
            let remote_messages: Vec<Message> = to_summarize.iter().chain(turn_prefix.iter()).chain(recent.iter()).cloned().collect();
            let history = gjc_ai::remote_compaction::build_native_history(&remote_messages, model, prev_history.as_deref());
            if !history.is_empty() {
                let instructions = cfg.system_prompt.join("\n\n");
                let auth_type = self.candidate_credential_type(model, cfg);
                match gjc_ai::remote_compaction::request(model, api_key, history, &instructions, cancel, auth_type).await {
                    Ok(remote) => {
                        preserve_data = gjc_ai::remote_compaction::with_preserved(prepared.previous_preserve_data.as_ref(), Some(&remote));
                        self.remote_health.record_success();
                    }
                    Err(e) => {
                        if cancel.is_cancelled() {
                            return Err(e);
                        }
                        self.remote_health.record_fallback();
                    }
                }
            }
        }

        // 원본 `generateSummary`의 `remoteEndpoint`: 끝점이 있으면 이력 요약을 원격에서 받는다.
        let remote_endpoint = self.settings.remote_enabled.then_some(self.settings.remote_endpoint.as_deref()).flatten();
        let history = async |prompt: String| -> Result<String, String> {
            if let Some(endpoint) = remote_endpoint {
                gjc_ai::remote_compaction::request_generic(endpoint, compaction::summarization_system_prompt(), &prompt, cancel).await
            } else {
                complete(cfg, model, api_key, cancel, prompt, compaction::summary_max_tokens(&self.settings), "Summarization failed").await
            }
        };

        let summary = if prepared.is_split_turn && !turn_prefix.is_empty() {
            let history = if to_summarize.is_empty() {
                compaction::NO_PRIOR_HISTORY.to_string()
            } else {
                history(history_prompt()).await?
            };
            let prefix_prompt = compaction::turn_prefix_prompt(&turn_prefix, window, &self.settings);
            let prefix = complete(cfg, model, api_key, cancel, prefix_prompt, compaction::turn_prefix_max_tokens(&self.settings), "Turn prefix summarization failed").await?;
            compaction::merge_split_turn_summary(&history, &prefix)
        } else if !to_summarize.is_empty() {
            history(history_prompt()).await?
        } else {
            previous.map_or_else(|| compaction::NO_PRIOR_HISTORY.to_string(), str::to_string)
        };
        Ok((summary, preserve_data))
    }

    /// 원본 `#resolveCompactionCandidate`+`getSessionCredentialType`: 후보가 쓸 자격의 종류. 현재 모델이 `--api-key`로
    /// 도는 세션은 `api_key`다(원본 `hasRuntimeApiKey` 갈래).
    fn candidate_credential_type(&self, candidate: &Model, cfg: &LoopConfig) -> Option<&'static str> {
        if candidate.provider == cfg.model.provider && candidate.id == cfg.model.id && cfg.options.api_key.is_some() {
            return Some("api_key");
        }
        self.registry.as_ref().and_then(|r| r.credential_type(&candidate.provider))
    }
    /// 원본 `#getCompactionModelCandidates` + `modelSupportsMaintenanceCalls` 거르기:
    /// 현재 모델이 앞서고 `modelRoles.default`의 해석이 뒤따른다(`provider/id`로 중복 제거).
    /// `modelRoles.default`가 없으면 원본도 현재 모델로 되돌아가므로 사슬은 한 줄이다.
    fn compaction_candidates(&self, cfg: &LoopConfig) -> Vec<Model> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut add = |model: Model| {
            if gjc_ai::session_retry::model_supports_maintenance_calls(&model) && seen.insert((model.provider.clone(), model.id.clone())) {
                out.push(model);
            }
        };
        add(cfg.model.clone());
        if let (Some(registry), Some(selector)) = (&self.registry, &self.role_default)
            && let Ok((model, _effort)) = registry.resolve(selector)
        {
            add(model);
        }
        out
    }

    /// 원본 `#resolveCompactionCandidate`의 자격 해석: 쓸 자격이 없으면 `None`이다.
    /// 원본처럼 부를 때마다 다시 푼다(사용 한도로 막힌 행은 건너뛴다). `--api-key`가 정한 공급자이거나 레지스트리가 키를 못 내면
    /// 실행이 쓰는 키(런타임·호스트가 준 키)를 쓴다(원본 런타임 키 우선).
    fn resolve_candidate_key(&self, candidate: &Model, cfg: &LoopConfig) -> Option<String> {
        let same_provider = candidate.provider == cfg.model.provider;
        let runtime_key = gjc_session::auth_store::runtime_key_providers().lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(&candidate.provider);
        if same_provider && runtime_key && cfg.options.api_key.is_some() {
            return cfg.options.api_key.clone();
        }
        self.registry
            .as_ref()
            .and_then(|r| r.api_key(candidate))
            .or_else(|| (same_provider && candidate.id == cfg.model.id).then(|| cfg.options.api_key.clone()).flatten())
    }

    /// 원본 `#compactionCandidateSource`: notice에 싣는 후보의 출처.
    fn candidate_source(&self, candidate: &Model, cfg: &LoopConfig) -> &'static str {
        if candidate.provider == cfg.model.provider && candidate.id == cfg.model.id {
            "active session model"
        } else {
            "modelRoles.default"
        }
    }

    /// 원본 `#buildAutoMaintenanceAttemptSignature`: 같은 요약 요청인지 가리는 지문.
    /// 해시 알고리즘만 다르다(서명은 안에서만 비교하고 밖으로 나가지 않는다).
    fn attempt_signature(&self, prepared: &Preparation, session: &SessionManager, candidates: &[Model], cfg: &LoopConfig) -> String {
        let path = session.get_branch(None);
        let messages_of = |range: std::ops::Range<usize>| entries_to_messages(path.get(range).unwrap_or_default());
        let recent_start = prepared.summarize.end.max(prepared.turn_prefix.end);
        let source = json!({
            "action": ACTION,
            "model": model_key(&cfg.model),
            "candidates": candidates.iter().map(model_key).collect::<Vec<_>>(),
            "isSplitTurn": prepared.is_split_turn,
            "previousSummary": prepared.previous_summary,
            "previousPreserveData": prepared.previous_preserve_data,
            "hookPrompt": Value::Null,
            "hookContext": Value::Null,
            "messagesToSummarize": messages_of(prepared.summarize.clone()),
            "turnPrefixMessages": messages_of(prepared.turn_prefix.clone()),
            "recentMessages": messages_of(recent_start..path.len()),
        });
        let text = source.to_string();
        format!("{:x}:{}", fnv1a64(&text), text.len())
    }

    /// 원본의 후보별 재시도 루프(`#runAutoCompactionImpl`의 `compact` 호출 갈래).
    /// `manual`이면 원본 `#compactWithFallbackModel`: 재시도 없이 인증 실패로만 다음 후보로 넘긴다.
    #[allow(clippy::too_many_arguments)]
    async fn summarize_candidates(
        &mut self,
        prepared: &Preparation,
        candidates: &[Model],
        session: &SessionManager,
        cfg: &LoopConfig,
        cancel: &Cancel,
        emit: &mut impl FnMut(&AgentEvent),
        manual: bool,
    ) -> Result<(String, Value), String> {
        let mut failures: Vec<(String, String, Vec<String>)> = Vec::new();
        let mut last_error: Option<String> = None;
        let mut previous: Option<(String, String, Vec<String>)> = None;
        for (index, candidate) in candidates.iter().enumerate() {
            let Some(mut api_key) = self.resolve_candidate_key(candidate, cfg) else {
                let auth = compaction_auth_error(Some(candidate));
                last_error = Some(auth.clone());
                previous = Some((model_key(candidate), auth.clone(), Vec::new()));
                failures.push((model_key(candidate), auth, Vec::new()));
                continue;
            };
            // 이전 후보가 실패한 뒤 자격이 풀린 다른 후보로 넘어간다(원본 `#emitCompactionModelSubstitution`).
            if let Some((prev_key, prev_failure, prev_creds)) = &previous {
                let cred_refs: Vec<&str> = prev_creds.iter().map(String::as_str).collect();
                emit(&AgentEvent::Notice {
                    level: "warning".into(),
                    message: format!(
                        "Compaction recovery switched model from {prev_key} to {} ({}) after {}.",
                        model_key(candidate),
                        self.candidate_source(candidate, cfg),
                        gjc_ai::session_retry::compaction_failure_reason_with_credentials(prev_failure, &cred_refs)
                    ),
                    source: Some("compaction-recovery".into()),
                });
            }
            let mut attempt = 0u32;
            // 원본 `usageLimitedRowIds`·`usageLimitedApiKeys`: 여러 행이 같은 키를 낼 수 있어, 아직 실패하지 않은 키로 옮길 때만 회전으로 본다.
            let mut usage_limited_rows = std::collections::HashSet::new();
            let mut usage_limited_keys = std::collections::HashSet::new();
            let mut tried_creds: Vec<String> = vec![api_key.clone()];
            loop {
                if cancel.is_cancelled() {
                    return Err(String::new());
                }
                match self.summarize(prepared, session, cfg, (candidate, &api_key), cancel).await {
                    Ok((summary, preserve)) => return Ok((summary, preserve)),
                    Err(message) => {
                        if cancel.is_cancelled() {
                            return Err(String::new());
                        }
                        if gjc_ai::session_retry::is_compaction_auth_failure(&message) {
                            let auth = compaction_auth_error(Some(candidate));
                            last_error = Some(auth.clone());
                            previous = Some((model_key(candidate), auth.clone(), tried_creds.clone()));
                            failures.push((model_key(candidate), auth, tried_creds.clone()));
                            break;
                        }
                        // 수동 압축은 인증 실패만 다음 후보로 넘긴다(원본 `#compactWithFallbackModel`).
                        if manual {
                            return Err(message);
                        }
                        let hint = gjc_ai::session_retry::parse_retry_after_hint_from_message(&message, now_ms());
                        // 사용 한도: 다른 저장 자격 행으로 옮겨 기다리지 않고 다시 보낸다(재시도 수는 쓰지 않는다).
                        if gjc_ai::session_retry::is_usage_limit_message(&message) {
                            usage_limited_keys.insert(api_key.clone());
                            if let Some(registry) = self.registry.as_deref()
                                && let Some(rotated) = crate::credential_rotation::rotate_compaction_credential(registry, &cfg.model.provider, candidate, &api_key, hint, &mut usage_limited_rows)
                                && !usage_limited_keys.contains(&rotated)
                            {
                                api_key = rotated;
                                tried_creds.push(api_key.clone());
                                continue;
                            }
                        }
                        let should_retry = !gjc_ai::session_retry::is_terminal_provider_compaction_timeout(&candidate.provider, candidate.api.as_str(), &message)
                            && self.retry.enabled
                            && attempt < self.retry.max_retries
                            && (hint.is_some() || gjc_ai::session_retry::is_transient_error_message(&message) || gjc_ai::session_retry::is_usage_limit_message(&message));
                        if !should_retry {
                            last_error = Some(message.clone());
                            previous = Some((model_key(candidate), message.clone(), tried_creds.clone()));
                            failures.push((model_key(candidate), message, tried_creds.clone()));
                            break;
                        }
                        let delay_ms = gjc_ai::session_retry::compaction_retry_delay_ms(self.retry.base_delay_ms, self.retry.max_delay_ms, attempt, hint);
                        // 지연이 길면 기다리지 않고 다음 후보를 본다(남은 후보가 없으면 기다린다).
                        if delay_ms > MAX_ACCEPTABLE_DELAY_MS && index + 1 < candidates.len() {
                            last_error = Some(message.clone());
                            previous = Some((model_key(candidate), message.clone(), tried_creds.clone()));
                            failures.push((model_key(candidate), message, tried_creds.clone()));
                            break;
                        }
                        attempt += 1;
                        tokio::select! {
                            _ = cancel.cancelled() => {}
                            _ = tokio::time::sleep(std::time::Duration::from_millis(delay_ms)) => {}
                        }
                    }
                }
            }
        }
        if manual {
            return Err(last_error.unwrap_or_else(|| compaction_auth_error(None)));
        }
        Err(match last_error {
            Some(_) if failures.len() > 1 => gjc_ai::session_retry::describe_compaction_candidate_failures_with_credentials(&failures),
            Some(e) => {
                let creds: Vec<&str> = failures.iter().flat_map(|(_, _, c)| c.iter().map(String::as_str)).collect();
                gjc_ai::session_retry::sanitize_compaction_candidate_failure_message_with_credentials(&e, &creds)
            }
            None => "Compaction failed: no available model".into(),
        })
    }

}

/// 원본 `#getModelKey`의 `provider/id`.
fn model_key(model: &Model) -> String {
    format!("{}/{}", model.provider, model.id)
}

/// 원본 `#buildCompactionAuthError`: 자격이 없는 후보의 오류 문구.
fn compaction_auth_error(candidate: Option<&Model>) -> String {
    match candidate {
        Some(model) => format!(
            "Compaction requires usable credentials for {}/{}. Configure {} credentials or assign an authenticated fallback via modelRoles.default.",
            model.provider, model.id, model.provider
        ),
        None => "Compaction requires a model with usable credentials, but no authenticated compaction model is available.".into(),
    }
}

/// 원본 `#isOversizedMaintenanceError` (`#8222`): 실패 문구의 분류 접두를 세션 모델의 오버플로 판정에 넣는다.
fn is_oversized_maintenance_error(cfg: &LoopConfig, message: &str) -> bool {
    let classified = gjc_ai::session_retry::compaction_failure_classification_text(message);
    let mut probe = AssistantMessage::empty(cfg.model.api.as_str(), &cfg.model.provider, &cfg.model.id);
    probe.stop_reason = StopReason::Error;
    probe.error_message = Some(classified.to_string());
    gjc_ai::is_context_overflow(&probe, cfg.model.context_window)
}

/// FNV-1a 64비트. 서명은 같은 프로세스 안의 비교에만 쓴다(원본 `Bun.hash.xxHash64` 자리).
fn fnv1a64(text: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in text.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// 원본 `RemoteCompactionFallbackHealth`(agent-session.ts:1435-1460): 원격 압축 실패가 잇따르면 첫 실패만
/// 경고로 세고 복구를 알린다. 원본은 `logger.warn`/`logger.info`(파일 전송)에만 적으므로 여기서는
/// 억제 규칙의 상태만 가진다(gjcn에는 그 전송이 없다).
#[derive(Debug, Default)]
struct RemoteCompactionFallbackHealth {
    /// 원격 실패로 로컬 요약에 돌아가 있는 상태인가.
    fallback: bool,
    /// 이번 fallback 동안 눌러 적힌 추가 실패 수.
    suppressed: u64,
}

impl RemoteCompactionFallbackHealth {
    /// 원본 `record({kind:"success"})`: 돌아가 있던 상태를 푼다.
    fn record_success(&mut self) {
        self.fallback = false;
        self.suppressed = 0;
    }

    /// 원본 `record({kind:"fallback"})`: 이미 돌아가 있으면 억제 수만 늘린다.
    fn record_fallback(&mut self) {
        if self.fallback {
            self.suppressed += 1;
        } else {
            self.fallback = true;
        }
    }
}

/// 요약 요청 하나를 보내고 응답의 글 블록을 줄바꿈으로 이어 돌려준다(원본 `generateSummary`의 `completeSimple` 부분).
/// `model`·`api_key`는 이 시도의 후보다(원본 `compact`는 후보별로 풀린 자격을 넘긴다).
async fn complete(cfg: &LoopConfig, model: &Model, api_key: &str, cancel: &Cancel, prompt: String, max_tokens: u64, failure: &str) -> Result<String, String> {
    let request = Context {
        system_prompt: vec![compaction::summarization_system_prompt().to_string()],
        messages: vec![Message::User(UserMessage { provider_payload: None,
            content: UserContent::Blocks(vec![UserContentBlock::text(prompt)]),
            synthetic: None, custom: None,
            attribution: Some("agent".into()),
            timestamp: now_ms(),
        })],
        // 원본 `completeSimple(model, { systemPrompt, messages })`: 도구를 정하지 않는다.
        tools: None,
    };
    // 원본 `instrumentedCompleteSimple`은 세션의 retry 그룹(`requestMaxRetries`·`streamMaxRetries`·첫 이벤트 시간)과
    // `maxDelayMs`를 넘기지 않는다: 공급자 기본값이 적용된다(실측 sretrydead: 요약 한 번에 재시도 3회, 2·4·8초).
    let options = StreamOptions {
        max_tokens: Some(max_tokens),
        reasoning: compaction::maintenance_reasoning(model),
        tool_choice: None,
        api_key: Some(api_key.to_string()),
        api_key_pinned: true,
        fallback_managed: false,
        request_max_retries: None,
        stream_max_retries: None,
        stream_first_event_timeout_ms: None,
        max_retry_delay_ms: None,
        ..cfg.options.clone()
    };
    let mut stream = (cfg.stream_fn)(model, &request, &options, cancel.clone());
    let mut last = None;
    while let Some(event) = stream.next().await {
        if event.is_terminal() {
            last = event.into_final();
            break;
        }
    }
    let Some(response) = last else {
        return Err(format!("{failure}: Unknown error"));
    };
    if response.stop_reason == StopReason::Error {
        return Err(format!("{failure}: {}", response.error_message.as_deref().filter(|m| !m.is_empty()).unwrap_or("Unknown error")));
    }
    if response.stop_reason == StopReason::Aborted {
        return Err(format!("{failure}: aborted"));
    }
    let texts: Vec<&str> = response.content.iter().filter_map(|block| if let AssistantContent::Text(t) = block { Some(t.text.as_str()) } else { None }).collect();
    Ok(texts.join("\n"))
}

/// 원본 `generateHandoff`(`compaction.ts`): 대화 뒤에 핸드오프 요청 글을 붙여 도구를 쓰지 못하게(`tool_choice: none`) 한 번 부르고 글 조각을 잇는다.
#[allow(clippy::too_many_arguments)]
pub async fn generate_handoff(
    cfg: &LoopConfig,
    mut messages: Vec<Message>,
    system_prompt: Vec<String>,
    tools: Vec<gjc_core::ToolSpec>,
    custom_instructions: Option<&str>,
    prompt_extension: Option<&str>,
    api_key: &str,
    cancel: &Cancel,
) -> Result<String, String> {
    messages.push(Message::User(UserMessage {
        provider_payload: None,
        content: UserContent::Blocks(vec![UserContentBlock::text(compaction::handoff_prompt(custom_instructions, prompt_extension))]),
        synthetic: None,
        custom: None,
        attribution: Some("agent".into()),
        timestamp: now_ms(),
    }));
    let request = Context { system_prompt, messages, tools: Some(tools) };
    let model = &cfg.model;
    // 요약과 같이 세션의 retry 그룹을 넘기지 않는다(원본 `instrumentedCompleteSimple`).
    let options = StreamOptions { reasoning: compaction::maintenance_reasoning(model), tool_choice: Some(gjc_core::ToolChoice::None), api_key: Some(api_key.to_string()), fallback_managed: false, request_max_retries: None, stream_max_retries: None, stream_first_event_timeout_ms: None, max_retry_delay_ms: None, ..cfg.options.clone() };
    let mut stream = (cfg.stream_fn)(model, &request, &options, cancel.clone());
    let mut last = None;
    while let Some(event) = stream.next().await {
        if event.is_terminal() {
            last = event.into_final();
            break;
        }
    }
    if cancel.is_cancelled() {
        return Err("Handoff cancelled".to_string());
    }
    let Some(response) = last else {
        return Err("Handoff generation failed: Unknown error".to_string());
    };
    match response.stop_reason {
        StopReason::Aborted => return Err("Handoff cancelled".to_string()),
        StopReason::Error => return Err(format!("Handoff generation failed: {}", response.error_message.as_deref().filter(|m| !m.is_empty()).unwrap_or("Unknown error"))),
        _ => {}
    }
    let texts: Vec<&str> = response.content.iter().filter_map(|block| if let AssistantContent::Text(t) = block { Some(t.text.as_str()) } else { None }).collect();
    Ok(texts.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 이어받는_preserve_data는_원격_압축_몫을_뺀다() {
        use gjc_ai::remote_compaction::with_preserved;
        assert_eq!(with_preserved(None, None), json!({}), "앞선 압축이 없으면 빈 객체");
        assert_eq!(with_preserved(Some(&json!("x")), None), json!({}), "객체가 아니면 빈 객체");
        let previous = json!({ "openaiRemoteCompaction": { "provider": "openai" }, "keep": 1 });
        assert_eq!(with_preserved(Some(&previous), None), json!({ "keep": 1 }), "원격 압축 몫만 빠져야 한다");
    }

    fn 오버플로_응답() -> AssistantMessage {
        let mut a = AssistantMessage::empty("anthropic-messages", "anthropic", "m");
        a.stop_reason = StopReason::Error;
        a.error_message = Some("prompt is too long: 250000 tokens > 40000 maximum".into());
        a
    }

    fn 정상_응답(stop: StopReason) -> AssistantMessage {
        let mut a = AssistantMessage::empty("anthropic-messages", "anthropic", "m");
        a.stop_reason = stop;
        a.content = vec![AssistantContent::Text(gjc_core::TextContent { text: "답".into(), text_signature: None })];
        a
    }

    fn 일감(work: Work) -> Maintainer {
        let mut m = Maintainer::new(CompactionSettings::default());
        m.set_work(Arc::new(move || work.clone()));
        m
    }

    #[test]
    fn 오버플로로_실패한_마지막_응답만_컨텍스트에서_뺀다() {
        let mut ctx = vec![Message::user_text("질문"), Message::Assistant(오버플로_응답())];
        assert!(strip_overflow_failed_turn(&mut ctx, 40_000), "오버플로 응답은 뺀다");
        assert_eq!(ctx.len(), 1);
        let mut ok = vec![Message::user_text("질문"), Message::Assistant(정상_응답(StopReason::Stop))];
        assert!(!strip_overflow_failed_turn(&mut ok, 40_000), "정상 응답은 그대로");
        assert_eq!(ok.len(), 2);
    }

    #[test]
    fn 미완_작업은_대기_길이제한_활성목표_열린_할일이고_멈춘_목표는_덮는다() {
        let stop = 정상_응답(StopReason::Stop);
        assert!(!일감(Work::default()).has_unfinished_work(&stop), "아무 일감도 없으면 미완이 아니다");
        assert!(일감(Work::default()).has_unfinished_work(&정상_응답(StopReason::Length)), "길이 제한으로 끊김");
        assert!(일감(Work { queued: true, ..Work::default() }).has_unfinished_work(&stop));
        let goal = |status: &'static str| Some(GoalSnapshot { objective: "목표".into(), status, enabled: status == "active" });
        assert!(일감(Work { goal: goal("active"), ..Work::default() }).has_unfinished_work(&stop));
        assert!(일감(Work { open_todos: vec!["할 일".into()], ..Work::default() }).has_unfinished_work(&stop));
        assert!(!일감(Work { goal: goal("paused"), open_todos: vec!["할 일".into()], ..Work::default() }).has_unfinished_work(&stop), "멈춘 목표는 낡은 할 일을 덮는다");
        let skill = |skill: &str, phase: &str| vec![recovery::ActiveSkill { skill: skill.into(), phase: phase.into() }];
        assert!(일감(Work { active_skills: skill("ralplan", "planner"), ..Work::default() }).has_unfinished_work(&stop), "이어 갈 수 있는 워크플로");
        assert!(!일감(Work { active_skills: skill("autoresearch", "verdict"), ..Work::default() }).has_unfinished_work(&stop), "판정 단계는 깨우지 않는다");
        assert!(!일감(Work { active_skills: skill("bogus", "x"), ..Work::default() }).has_unfinished_work(&stop), "모르는 스킬");
    }

    #[test]
    fn 오버플로_다시_시도는_끝이_이어_갈_수_있으면_이어가기_아니면_프롬프트를_건다() {
        let mut m = 일감(Work::default());
        // 끝이 사용자 메시지: 이어 갈 수 있다.
        assert_eq!(m.plan_overflow_retry(&[Message::user_text("질문")], 40_000), (None, true));
        assert_eq!(m.take_follow_up(), Some(FollowUp::Resume));
        // 끝이 assistant: 이어 갈 수 없어 프롬프트로 바꾼다.
        assert_eq!(m.plan_overflow_retry(&[Message::Assistant(정상_응답(StopReason::Stop))], 40_000), (None, true));
        assert_eq!(m.take_follow_up(), Some(FollowUp::Prompt));
        // 자동 계속이 꺼져 있고 끝이 이어 갈 수 없으면 건너뛴다.
        let mut off = 일감(Work::default());
        off.settings.auto_continue = false;
        assert_eq!(off.plan_overflow_retry(&[Message::Assistant(정상_응답(StopReason::Stop))], 40_000), (Some(SKIP_NON_RESUMABLE), false));
        assert!(!off.has_follow_up());
        // 멈춘 목표 + 대기 없음 + 길이 제한 아님: 걸지 않는다.
        let mut paused = 일감(Work { goal: Some(GoalSnapshot { objective: "목표".into(), status: "paused", enabled: true }), ..Work::default() });
        assert_eq!(paused.plan_overflow_retry(&[Message::user_text("질문")], 40_000), (None, false));
        assert!(!paused.has_follow_up());
    }

    #[test]
    fn 오버플로_복구는_한_번만_시도한다() {
        let mut m = 일감(Work::default());
        m.reset_overflow_attempts();
        assert_eq!(m.overflow_attempts, 0);
        m.overflow_attempts += 1;
        assert!(m.overflow_attempts <= 1, "첫 오버플로는 복구한다");
        m.reset_overflow_attempts();
        assert_eq!(m.overflow_attempts, 0, "사용자 프롬프트가 오면 횟수를 지운다");
    }
}

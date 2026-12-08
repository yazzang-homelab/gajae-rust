//! 에이전트 턴 루프. 동작 계약: appclone/recon/02 §3 (원본 agent/src/agent-loop.ts).
//!
//! 구현 범위: 이중 루프(도구 호출/스티어링 → 팔로업), 이벤트 순서, 도구 실행 파이프라인
//! (불완전 인자 거부 → 미존재 → 인자 검증 → 실행 → 결과 방출), shared/exclusive 동시성,
//! 스티어링 인터럽트, 취소, 빈 응답 승격, 오형 도구 호출 5연속 중단.
//!
//! 컨텍스트 유지보수: 도구 루프의 반복 사이(모델이 한 번 응답한 뒤, 다음 모델 요청 전)에 `LoopConfig::maintain`을 부른다
//! (원본 `agent-loop.ts`의 `maintainContext`). 원본은 유지보수가 컨텍스트를 고치면 실행을 끝내고(`agent_end.stopReason ==
//! "maintenance"`) 고친 컨텍스트로 새 실행을 잇는다. 여기서는 같은 루프 안에서 컨텍스트를 바꿔 잇는다. 밖에서 보이는 이벤트는
//! 같다: 원본의 그 `agent_end`와 이어지는 `agent_start`는 json 출력에 나오지 않는다(실측).
//!
//! 원본과 다른 점: 스티어링 메시지가 걸린 반복에서 유지보수가 컨텍스트를 고치면 `turn_start`가 한 번 더 나온다
//! (원본은 앞의 것을 내보내지 않는다. 미검증: 스티어링이 없는 print 모드에서는 일어나지 않는다).
//!
//! 단발 복구(원본 `runLoopBody`의 `pendingRecovery`): 반복 오형 호출 뒤 도구를 끈 복구 턴 1회, composer bash 정책 차단 뒤
//! 복구 턴 1회(재발하면 오류로 끝냄), `\uXXXX`로 이스케이프된 비ASCII 인자 응답의 재샘플(턴당 최대 2회).
//! 복구 프롬프트는 모델에만 보내고 이력에 남기지 않는다.
//!
//! 도구 호출 훅(원본 `agent-loop.ts`의 `beforeToolCall`·`afterToolCall`, `types.ts`): 인자 검증을 지난 호출이 실행되기 전에
//! `LoopConfig::before_tool_call`이 막을 수 있고(오류 결과, 문구는 `reason` 또는 `Tool execution was blocked`), 결과가 정해진 뒤
//! (성공·도구 오류·검증 실패·막힘 모두) `LoopConfig::after_tool_call`이 내용·details·isError를 덮어쓸 수 있다.
//!
//! 미구현(원본에 있음): 관리형 폴백 시도 트랜잭션, 하모니 누출 복구,
//! invalid_prompt/reasoning 재생 1회 수리, intent tracing, shouldPause,
//! 표시 전용 인자 필드를 선언한 도구의 이스케이프 예외(`displaySafeEscapedArgFields`; 이 재구현의 도구는 선언하지 않는다),
//! 시도 스테이징 중 호스트의 임시 이벤트 거절(`onProvisionalAssistantMessageEvent`; 이 재구현에는 그 호스트 훅이 없다).

mod display_safe;
mod prompt_prefix;
pub mod queue_signals;
mod telemetry;
mod validate;

pub use prompt_prefix::PromptPrefixTracker;
pub use queue_signals::AgentQueueSignals;
pub use telemetry::{RunTelemetry, RunTelemetrySlot, map_provider_name_to_otel};
use telemetry::{ChatUsage, RunCollector, Stopwatch, ToolStatus};

pub use validate::{Dialect, validate_tool_arguments, validate_tool_arguments_with, validate_tool_call_arguments};
// 훅 형식은 이 크레이트의 공개 이름으로 쓴다.

use futures::{Stream, StreamExt, future::BoxFuture, stream::FuturesUnordered};
use gjc_ai::composer_discipline::{COMPOSER_BASH_POLICY_RECOVERY_PROMPT, is_current_composer_bash_policy_blocked_error};
use gjc_core::{
    AgentEvent, AgentTool, AssistantContent, AssistantMessage, AssistantMessageEvent, Cancel, Concurrency, Context, Message,
    Model, SessionScope, StopReason, StreamOptions, ToolCall, ToolContext, ToolModel, ToolResult, ToolResultMessage, ToolSpec, UserContentBlock,
    event::AgentFailure, now_ms,
};
use serde_json::{Value, json};
use std::{future::Future, path::PathBuf, pin::Pin, sync::Arc};
use tokio::sync::mpsc::UnboundedSender;

pub type EventStream = Pin<Box<dyn Stream<Item = AssistantMessageEvent> + Send>>;
/// 프로바이더 스트림 함수. 실패도 `Error` 이벤트로 끝나야 한다.
pub type StreamFn = Arc<dyn Fn(&Model, &Context, &StreamOptions, Cancel) -> EventStream + Send + Sync>;
/// 큐에 쌓인 사용자 메시지를 꺼내는 함수(스티어링·팔로업).
pub type QueueFn = Arc<dyn Fn() -> Vec<Message> + Send + Sync>;
/// Re-enqueue deferred steering messages (e.g. IRC-sourced exchanges deferred to the next tool boundary).
pub type RequeueFn = Arc<dyn Fn(Vec<Message>) + Send + Sync>;
/// Predicate that fences steering/step-boundary admission when returning `true`.
pub type FenceFn = Arc<dyn Fn() -> bool + Send + Sync>;
/// Session-owned canonical event acknowledgment hook (`subscribeCanonicalEvents` #7676).
pub type CanonicalEventProcessor = Arc<dyn Fn(&AgentEvent) -> BoxFuture<'static, Result<(), String>> + Send + Sync>;

/// API key paired with the stored credential row id (`packages/ai/src/types.ts::ResolvedApiKey`, #8100).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedApiKey {
    pub api_key: String,
    pub credential_id: Option<i64>,
}

/// Result of a per-request API key lookup (`packages/agent/src/types.ts::ApiKeyResolution`, #8100).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiKeyResolution {
    Bare(String),
    Resolved(ResolvedApiKey),
}

impl ApiKeyResolution {
    pub fn api_key(&self) -> &str {
        match self {
            Self::Bare(k) => k,
            Self::Resolved(r) => &r.api_key,
        }
    }

    pub fn credential_id(&self) -> Option<i64> {
        match self {
            Self::Bare(_) => None,
            Self::Resolved(r) => r.credential_id,
        }
    }
}

/// Detect whether `message` is an IRC-sourced custom message (`irc:incoming` or `irc:autoreply`)
/// and return its peer name from `details.from` (`be88cca5e5`).
pub fn extract_irc_source(message: &Message) -> Option<&str> {
    let Message::User(user) = message else { return None };
    let custom = user.custom.as_deref()?;
    if custom.custom_type != "irc:incoming" && custom.custom_type != "irc:autoreply" {
        return None;
    }
    custom.details.as_ref()?.get("from")?.as_str()
}

/// Determine the source of a steering batch: first IRC peer name if any message is IRC-sourced,
/// otherwise `"user"` (`be88cca5e5`).
pub fn determine_steering_source(messages: &[Message]) -> &str {
    for msg in messages {
        if let Some(peer) = extract_irc_source(msg) {
            return peer;
        }
    }
    "user"
}

/// Format the skipped tool-result message matching upstream `createSkippedToolResult(source)` (`be88cca5e5`).
pub fn skipped_tool_result_message(source: Option<&str>) -> String {
    match source {
        None | Some("user") => SKIPPED_MESSAGE.to_string(),
        Some(peer) => format!("Skipped due to queued incoming IRC message from {peer}."),
    }
}

/// Exact UTF-8 JSON-encoded byte length of `text` (including surrounding quotes) without
/// allocating a serialized copy (`managedChargeStringBytes`, #7780).
pub fn json_string_encoded_bytes(text: &str) -> usize {
    let mut bytes = text.len() + 2;
    for &b in text.as_bytes() {
        // JSON only escapes `"`, `\`, and C0 controls (< 0x20); nothing above 0x5c is escaped.
        if b > 0x5c {
            continue;
        }
        if b == b'"' || b == b'\\' {
            bytes += 1;
        } else if b < 0x20 {
            bytes += if (0x08..=0x0d).contains(&b) && b != 0x0b { 1 } else { 5 };
        }
    }
    bytes
}

/// Measure the serialized JSON byte length of `value` without materializing a JSON string,
/// returning `None` as soon as the running total exceeds `limit` (`managedJsonByteLengthWithin`, #7780).
pub fn json_value_bytes_within(value: &Value, limit: usize) -> Option<usize> {
    fn charge(value: &Value, total: &mut usize, limit: usize) -> bool {
        let add = |n: usize, total: &mut usize| -> bool {
            *total = total.saturating_add(n);
            *total <= limit
        };
        match value {
            Value::Null => add(4, total),
            Value::Bool(true) => add(4, total),
            Value::Bool(false) => add(5, total),
            Value::Number(n) => add(n.to_string().len(), total),
            Value::String(s) => add(json_string_encoded_bytes(s), total),
            Value::Array(items) => {
                if !add(2, total) {
                    return false;
                }
                for (i, item) in items.iter().enumerate() {
                    if i > 0 && !add(1, total) {
                        return false;
                    }
                    if !charge(item, total, limit) {
                        return false;
                    }
                }
                true
            }
            Value::Object(map) => {
                if !add(2, total) {
                    return false;
                }
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 && !add(1, total) {
                        return false;
                    }
                    if !add(json_string_encoded_bytes(k) + 1, total) {
                        return false;
                    }
                    if !charge(v, total, limit) {
                        return false;
                    }
                }
                true
            }
        }
    }
    let mut total = 0usize;
    charge(value, &mut total, limit).then_some(total)
}
/// 컨텍스트 유지보수 함수. 다음 모델 요청에 보낼 컨텍스트를 받아 결과를 돌려준다.
/// 부르는 시점에 앞선 이벤트는 모두 채널에 들어가 있다.
pub type MaintainFn = Arc<dyn Fn(Vec<Message>) -> Pin<Box<dyn Future<Output = Maintenance> + Send>> + Send + Sync>;

/// 스트림 감시 훅(원본 `agent-session.ts`의 TTSR `message_update` 검사). 스트림 이벤트마다 불리고, 스트림을 끊어야 하면
/// 걸린 규칙 값(`ttsr_triggered` 이벤트의 `rules`)을 돌려준다. 끊으면 응답은 `aborted`로 끝나 부분 내용이 남는다.
pub type StreamGuard = Arc<dyn Fn(&AssistantMessageEvent) -> Option<GuardAction> + Send + Sync>;

/// [`StreamGuard`]의 결과. 둘 다 `ttsr_triggered` 이벤트를 낸다.
pub enum GuardAction {
    /// 이벤트만 낸다(끊지 않는 도구 인자 매치).
    Notify(Vec<Value>),
    /// 스트림을 끊는다.
    Abort(Vec<Value>),
}

/// `beforeToolCall`의 인자(원본 `BeforeToolCallContext`). 원본의 `context: AgentContext` 대신 훅이 도구 메타를 읽도록 해석된 도구를 싣는다.
#[derive(Clone)]
pub struct BeforeToolCallContext {
    /// 이 호출을 낸 assistant 메시지(원본은 같은 객체, 여기서는 복사본).
    pub assistant_message: AssistantMessage,
    /// 메시지의 원래 도구 호출 블록.
    pub tool_call: ToolCall,
    /// 호출이 가는 도구(내부 이름·와이어 이름 모두 해석한 것).
    pub tool: Arc<dyn AgentTool>,
    /// 검증을 마친 인자.
    pub args: Value,
    /// 도구 세션의 작업 폴더.
    pub cwd: PathBuf,
    /// 실행 취소 신호(원본 `toolSignal`).
    pub cancel: Cancel,
    /// 루프의 이벤트 채널. 훅이 세션 이벤트(`ttsr_triggered`)를 호출 차례에 맞춰 낼 때 쓴다.
    pub tx: UnboundedSender<AgentEvent>,
}

/// `beforeToolCall`의 결과(원본 `BeforeToolCallResult`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BeforeToolCallResult {
    /// 참이면 도구를 실행하지 않고 오류 결과를 낸다.
    pub block: bool,
    /// 오류 결과의 글. 없으면 `Tool execution was blocked`.
    pub reason: Option<String>,
    /// 원본 훅이 막으면서 하는 두 가지 부수 효과의 대체: `agent.abort()`로 실행을 끊고, 이 메시지를
    /// `stopReason: "aborted"`·`errorMessage: reason`으로 그 자리에서 바꾼다(TTSR의 끊는 매치).
    /// 원본에서는 끊김이 막힘 결과보다 먼저 와서 이 호출의 결과도 `reason`이 아니라 다른 미완 호출처럼
    /// `Tool execution was aborted.`(빈 details)로 채워진다. 실행은 호출자의 취소가 아니라 이 실행만 끝난다.
    pub abort_run: bool,
}

/// 호출 실행 전 훅(원본 `beforeToolCall`). `None`이면 통과.
pub type BeforeToolCallHook = Arc<dyn Fn(BeforeToolCallContext) -> BoxFuture<'static, Option<BeforeToolCallResult>> + Send + Sync>;

/// `afterToolCall`의 인자(원본 `AfterToolCallContext`).
pub struct AfterToolCallContext {
    pub assistant_message: AssistantMessage,
    pub tool_call: ToolCall,
    /// 실제로 실행된(또는 실행하려던) 인자. 검증 전에 실패한 호출은 모델이 보낸 인자다.
    pub args: Value,
    pub result: ToolResult,
    pub is_error: bool,
    /// 도구가 실제로 실행되었는가. 막힘·인자 검증 실패·미존재 도구는 거짓이다(원본 확장 `tool_result`는 실행된 호출에만 온다).
    pub executed: bool,
    /// 실행이 오류를 던졌는가(`Err`·패닉). 원본에서는 던져진 오류의 결과에 details가 없다.
    pub thrown: bool,
    /// 실행 취소 신호. 취소됐으면 이 결과는 루프가 `aborted` 결과로 바꾸므로 덮어쓸 필요가 없다.
    pub cancel: Cancel,
}

/// `afterToolCall`의 부분 덮어쓰기(원본 `AfterToolCallResult`). 칸 단위로 합치고 깊은 합침은 없다: 없는 칸은 실행 결과를 둔다.
#[derive(Debug, Clone, Default)]
pub struct AfterToolCallResult {
    pub content: Option<Vec<UserContentBlock>>,
    /// `Some(Value::Null)`이면 details를 지운다.
    pub details: Option<Value>,
    pub is_error: Option<bool>,
}

/// 호출 결과 후 훅(원본 `afterToolCall`).
pub type AfterToolCallHook = Arc<dyn Fn(AfterToolCallContext) -> BoxFuture<'static, Option<AfterToolCallResult>> + Send + Sync>;

/// 막힘의 기본 문구(원본 `ToolCallBlockedError`).
const TOOL_BLOCKED_DEFAULT_MESSAGE: &str = "Tool execution was blocked";
/// 훅이 기다리는 동안 실행이 취소되었거나 호출이 건너뛰어졌을 때(원본 `agent-loop.ts:5729`).
const CANCELLED_BEFORE_DISPATCH_MESSAGE: &str = "Tool call was cancelled before dispatch";

/// 유지보수 결과(원본 `MidRunMaintenanceOutcome`의 일부).
#[derive(Debug, Clone, PartialEq)]
pub enum Maintenance {
    /// 고칠 것이 없다. 그대로 모델을 부른다.
    NotNeeded,
    /// 이력을 고쳤다(원본 "compacted"). 이 컨텍스트로 잇는다.
    Rewritten(Vec<Message>),
    /// 고치지 못했다. 고치지 않은 컨텍스트는 다시 보내지 않고 이 오류로 끝낸다.
    Failed(String),
}

const MAX_CONSECUTIVE_MALFORMED_TURNS: u32 = 5;
/// 한 턴이 `\uXXXX` 이스케이프된 인자 때문에 다시 요청될 수 있는 횟수(원본 `MAX_ESCAPED_NONASCII_RESAMPLES`).
/// 이 횟수를 넘기면 호출별 거절(`prepare`)이 마지막 답이 된다.
const MAX_ESCAPED_NONASCII_RESAMPLES: u32 = 2;
/// [`EndReason::EscapedDiscarded`]로 끝난 실행의 `agent_end.stopReason`.
pub const ESCAPED_DISCARDED_STOP: &str = "escaped_arguments_discarded";
/// 진단에 싣는 이스케이프 호출 수의 상한(원본 `ESCAPED_NONASCII_DIAGNOSTIC_TOOL_CALL_COUNT_MAX`).
const ESCAPED_NONASCII_DIAGNOSTIC_TOOL_CALL_COUNT_MAX: usize = 8;
/// 반복 오형 호출 뒤 도구를 끈 복구 턴에 보내는 프롬프트(원본 `prompts/repeated-tool-failure-recovery.md`).
pub const REPEATED_TOOL_FAILURE_RECOVERY_PROMPT: &str = include_str!("../prompts/repeated-tool-failure-recovery.md");
/// 이스케이프된 인자 재샘플에 붙이는 프롬프트(원본 `ESCAPED_NONASCII_RECOVERY_PROMPT`).
pub const ESCAPED_NONASCII_RECOVERY_PROMPT: &str = include_str!("../prompts/escaped-nonascii-recovery.md");
/// 복구 턴 뒤에도 차단이 또 나왔을 때 마지막 응답의 `errorMessage`에 붙이는 문구.
const COMPOSER_BASH_POLICY_RECOVERY_LIMIT_MESSAGE: &str =
    "Composer bash policy blocked repository file I/O again after its one automatic recovery turn. Continue with dedicated repository tools.";

/// 원본 `isComposerBashPolicyBlockedToolResult`.
fn is_composer_bash_policy_blocked_result(result: &ToolResultMessage) -> bool {
    result.is_error
        && result.tool_name == "bash"
        && result.content.iter().any(|block| matches!(block, UserContentBlock::Text(t) if is_current_composer_bash_policy_blocked_error(&t.text)))
}
/// 도구 찾기 도구의 이름(원본 `TOOL_DISCOVERY_NAME`).
const TOOL_DISCOVERY_NAME: &str = "search_tool_bm25";
const INCOMPLETE_ARGUMENTS_REISSUE_GUIDANCE: &str =
    "Re-issue the call with complete arguments, splitting the work into smaller steps if needed.";
const SKIPPED_MESSAGE: &str = "Skipped due to queued user message.";

/// 루프가 남기는 디버그 진단(원본 `logger.debug(message, context)`). 글·호출 id·도구 이름·인자는 싣지 않는다(모양만).
#[derive(Debug, Clone, PartialEq)]
pub struct LoopDiagnostic {
    pub message: &'static str,
    /// 원본 컨텍스트 객체와 같은 필드 이름(camelCase).
    pub context: Value,
}

/// 진단을 받는 함수. 원본의 디버그 로그에 해당한다.
pub type DiagnosticSink = Arc<dyn Fn(LoopDiagnostic) + Send + Sync>;

#[derive(Clone)]
pub struct LoopConfig {
    /// `message_update` 이벤트를 낼지 여부. 소비자가 쓰지 않으면(text 출력) 꺼서 진행 중 메시지 스냅샷을
    /// 붙잡지 않게 한다. 다른 이벤트의 순서와 내용은 그대로다.
    pub emit_message_updates: bool,
    pub model: Model,
    pub options: StreamOptions,
    pub system_prompt: Vec<String>,
    pub tools: Vec<Arc<dyn AgentTool>>,
    pub cwd: PathBuf,
    pub artifacts_dir: Option<PathBuf>,
    pub stream_fn: StreamFn,
    pub steering: Option<QueueFn>,
    pub follow_up: Option<QueueFn>,
    /// 방금 꺼낸 follow-up이 `turn_start` 뒤에 나가는가. 꺼내는 쪽이 `follow_up` 안에서 정한다. 비어 있으면 늘 그렇다.
    /// 호스트가 기록 없이 follow-up 줄에 둔 steer는 steer처럼 `turn_start`보다 먼저 나간다(실측: `flow-orig.txt`).
    pub follow_up_after_turn_start: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub maintain: Option<MaintainFn>,
    /// 스트림 감시 훅(TTSR). 없으면 감시하지 않는다.
    pub stream_guard: Option<StreamGuard>,
    /// 인자 검증을 지난 도구 호출을 실행 전에 막을 수 있는 훅(원본 `beforeToolCall`; TTSR `astCondition`).
    pub before_tool_call: Option<BeforeToolCallHook>,
    /// 도구 결과를 덮어쓸 수 있는 훅(원본 `afterToolCall`; TTSR 도구별 알림을 결과 앞에 접는다).
    pub after_tool_call: Option<AfterToolCallHook>,
    /// 모델 요청 하나가 실제 전송 경계에 닿았다는 훅(원본 `nextFallbackAttempt`의 `onAttemptStarted`). 관리형
    /// 폴백 사슬의 시도 충전을 여기서 건다. 유지보수·압축 호출은 `stream_fn`을 직접 부르므로 여기서는 세지 않는다.
    pub on_model_attempt: Option<Arc<dyn Fn() + Send + Sync>>,
    /// 세션 호스트의 임시 이벤트 거절(원본 `setProvisionalAssistantMessageEventInterceptor`): 스트리밍 중 이스케이프 표지가 붙은
    /// 도구 호출 블록의 이벤트는 내보내지 않고 그 응답을 거절된 것으로 둔다. 거절된 응답은 앞서 글이 나갔어도 재샘플한다.
    pub reject_escaped_provisional: bool,
    /// 루프가 내는 이벤트를 내는 그 순간 함께 보는 관찰자(확장 런타임: 원본은 처리기를 이벤트 차례대로 기다려서
    /// 도구 호출 전 `tool_call` 중재가 앞선 `message_start` 뒤에 온다). 채널 소비자보다 먼저 불린다.
    pub on_event: Option<Arc<dyn Fn(&AgentEvent) + Send + Sync>>,
    /// 요청마다 접두사 지문을 매겨 assistant 메시지의 `promptPrefix`에 싣는다(원본 `promptPrefixTracker`). 에이전트 하나에 하나다.
    pub prompt_prefix: Option<Arc<std::sync::Mutex<PromptPrefixTracker>>>,
    /// 도구에 건네는 세션 범위 상태.
    pub scope: Option<Arc<SessionScope>>,
    /// 실행 중에 도구가 바꾸는 요청 구성(`search_tool_bm25`의 도구 활성화, `move_session`의 작업 폴더 이동).
    /// 값이 있으면 이 필드들이 위의 `tools`·`system_prompt`·`cwd`·`artifacts_dir`보다 앞선다.
    pub live: Option<Arc<LiveConfig>>,
    /// 켜져 있으면 steering이 와도 도는 도구 묶음을 끝까지 돌린 뒤에 꺼낸다(원본 `toolInterruptPolicy: "finish_tools"`).
    /// 꺼져 있으면(기본, `abort_tools`) 도구 하나가 끝날 때마다 확인해 오면 남은 호출을 건너뛴다.
    pub finish_tools: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// 루프의 디버그 진단(이스케이프 인자 재샘플·거절)을 받는다. 없으면 버린다.
    pub diagnostics: Option<DiagnosticSink>,
    /// 실행이 끝날 때 `agent_end`의 `telemetry`·`coverage`로 낼 집계를 내려놓는 자리(원본 `buildAgentEndEvent`). 없으면 모으지 않는다.
    pub run_summary: Option<RunTelemetrySlot>,
    /// 이미 불러온 지연 내장 도구의 이름(원본 `LazyAgentTool`의 적재 상태). 세션 하나에 하나다. 없으면 지연 검증을 흉내 내지 않는다.
    pub loaded_tools: Option<Arc<std::sync::Mutex<std::collections::HashSet<String>>>>,
    /// 첫 모델 요청에 이스케이프 비ASCII 복구 지시를 일시 합성 메시지로 붙인다(원본 `transientRecoveryMessage`:
    /// 관리형 폴백이 버린 이스케이프 턴을 다시 낼 때). 이력에는 남지 않는다.
    pub escaped_recovery: bool,
}

/// 원본 도구 카탈로그에서 `loadMode`가 `discoverable`인 내장 도구(`tool-catalog.generated.ts`).
const DEFERRED_BUILTIN_TOOLS: &[&str] = &[
    "ast_grep", "ast_edit", "render_mermaid", "ask", "debug", "bisect", "eval", "python", "calc", "ssh", "github", "find", "search", "lsp", "browser", "computer", "checkpoint", "rewind", "task", "subagent", "job", "monitor", "cron", "recipe", "irc",
    "todo_write", "web_search", "telegram_send", "write",
];

/// [`LiveConfig`]가 들고 있는 덮어쓰기. 비어 있는 칸은 `LoopConfig`의 값을 그대로 쓴다.
#[derive(Default, Clone)]
pub struct LiveState {
    pub tools: Option<Vec<Arc<dyn AgentTool>>>,
    pub system_prompt: Option<Vec<String>>,
    pub cwd: Option<PathBuf>,
    pub artifacts_dir: Option<Option<PathBuf>>,
    /// 실행 가운데 바뀐 모델과 그 키(원본: 실행 가운데 유지보수가 큰 창 모델로 올라타면 같은 실행의 다음 요청부터 그 모델로 간다).
    pub model: Option<(Box<Model>, Option<String>)>,
}

#[derive(Default)]
struct LiveHooks {
    step_boundary_messages: Option<QueueFn>,
    requeue_steering: Option<RequeueFn>,
    steering_admission_fence: Option<FenceFn>,
    canonical_event_processor: Option<CanonicalEventProcessor>,
    credential_id: Option<Option<i64>>,
}

/// 실행 중에 바뀔 수 있는 요청 구성. 루프는 모델 요청과 도구 실행마다 여기를 먼저 본다
/// (원본: 활성 도구 목록·시스템 프롬프트·세션 cwd가 같은 실행 안에서 바뀌면 다음 모델 호출부터 반영된다).
#[derive(Default)]
pub struct LiveConfig {
    state: std::sync::Mutex<LiveState>,
    hooks: std::sync::Mutex<LiveHooks>,
    history_revision: std::sync::atomic::AtomicU64,
}

impl LiveConfig {
    pub fn update(&self, change: impl FnOnce(&mut LiveState)) {
        change(&mut self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
    }

    pub fn snapshot(&self) -> LiveState {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    /// 덮어쓰기를 꺼내 비운다. 실행이 끝난 뒤 `LoopConfig`에 합칠 때 쓴다.
    pub fn take(&self) -> LiveState {
        std::mem::take(&mut *self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    /// Supplies asynchronous messages (e.g. background job results) to deliver at the
    /// next step boundary of the active turn (`setStepBoundaryMessageProvider`, #209818d948).
    pub fn set_step_boundary_messages(&self, provider: Option<QueueFn>) {
        self.hooks.lock().unwrap_or_else(std::sync::PoisonError::into_inner).step_boundary_messages = provider;
    }

    /// Re-enqueues IRC-sourced steering messages deferred to the next tool boundary (`be88cca5e5`).
    pub fn set_requeue_steering(&self, requeue: Option<RequeueFn>) {
        self.hooks.lock().unwrap_or_else(std::sync::PoisonError::into_inner).requeue_steering = requeue;
    }

    /// While returning `true`, the loop does not dequeue steering or step-boundary messages.
    pub fn set_steering_admission_fence(&self, fence: Option<FenceFn>) {
        self.hooks.lock().unwrap_or_else(std::sync::PoisonError::into_inner).steering_admission_fence = fence;
    }

    /// Session-owned canonical event acknowledgment processor (`subscribeCanonicalEvents`, #7676).
    pub fn set_canonical_event_processor(&self, processor: Option<CanonicalEventProcessor>) {
        self.hooks.lock().unwrap_or_else(std::sync::PoisonError::into_inner).canonical_event_processor = processor;
    }

    /// Committed message history revision alone (`Agent::historyRevision`, #7793).
    /// Prompt, tool, and model updates do not advance this counter.
    pub fn history_revision(&self) -> u64 {
        self.history_revision.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Advance the committed message history revision counter and return the new revision.
    pub fn bump_history_revision(&self) -> u64 {
        self.history_revision.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1
    }

    fn step_boundary_messages(&self) -> Option<QueueFn> {
        self.hooks.lock().unwrap_or_else(std::sync::PoisonError::into_inner).step_boundary_messages.clone()
    }

    fn requeue_steering(&self) -> Option<RequeueFn> {
        self.hooks.lock().unwrap_or_else(std::sync::PoisonError::into_inner).requeue_steering.clone()
    }

    fn steering_admission_fence(&self) -> Option<FenceFn> {
        self.hooks.lock().unwrap_or_else(std::sync::PoisonError::into_inner).steering_admission_fence.clone()
    }

    /// Overrides the stored `credentialId` attributed to subsequent requests during this run (`#8100`).
    pub fn set_credential_id(&self, credential_id: Option<i64>) {
        self.hooks.lock().unwrap_or_else(std::sync::PoisonError::into_inner).credential_id = Some(credential_id);
    }

    fn credential_id_override(&self) -> Option<Option<i64>> {
        self.hooks.lock().unwrap_or_else(std::sync::PoisonError::into_inner).credential_id
    }

    fn canonical_event_processor(&self) -> Option<CanonicalEventProcessor> {
        self.hooks.lock().unwrap_or_else(std::sync::PoisonError::into_inner).canonical_event_processor.clone()
    }
}

/// 루프 종료 사유. 원본 `agent_end.stopReason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    Completed,
    Cancelled,
    /// 컨텍스트 유지보수가 실패해 끝났다(원본 `stopReason: "maintenance"`, `maintenanceOutcome: "failed"`).
    MaintenanceFailed,
    /// 관리형 폴백 실행에서 `\uXXXX` 이스케이프 인자 응답을 버리고 끝났다(원본 typed outcome
    /// `escaped_arguments_discarded`). 같은 모델 재시도·사슬 이동은 세션 정책이 정한다. 이 실행의 `agent_end`는
    /// 호스트가 쥐고 버리므로 밖으로 나가지 않는다.
    EscapedDiscarded,
}

impl EndReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::MaintenanceFailed => "maintenance",
            Self::EscapedDiscarded => ESCAPED_DISCARDED_STOP,
        }
    }
}

pub struct LoopOutcome {
    /// 이번 실행에서 새로 생긴 메시지(프롬프트 포함). 유지보수가 이력을 고쳤으면 그 뒤에 생긴 것만 남는다
    /// (원본은 그때 새 실행으로 넘어가며 `newMessages`를 비운다).
    pub new_messages: Vec<Message>,
    /// 끝났을 때의 컨텍스트 전체(받은 이력 또는 유지보수가 고친 이력 + 새 메시지).
    pub context: Vec<Message>,
    pub reason: EndReason,
}

struct Run<'a> {
    cfg: &'a LoopConfig,
    tx: &'a UnboundedSender<AgentEvent>,
    /// 이 실행의 취소 신호: 호출자 신호(`outer`)의 자식이라 호출자가 취소하면 같이 취소되고, 훅의 `abort_run`은 이 실행만 끝낸다.
    cancel: Cancel,
    /// 호출자의 취소 신호. 도구가 실행을 끊는 요청(계획 승인)은 호출자 쪽에 알린다.
    outer: Cancel,
    context: Vec<Message>,
    new_messages: Vec<Message>,
    /// `turn_end` 뒤로 미룬 도구 결과의 `message_end`. 멈춘 실행이 채운 결과다: 원본은 이 `message_end`를 시도 트랜잭션에
    /// 붙잡아 두었다가 `turn_end`(바깥 스트림으로 바로 나감) 뒤에 내보낸다(실측: `tool_execution_end > turn_end > message_end`).
    deferred_ends: Vec<Message>,
    /// 방금 스트림을 감시 훅이 끊었다(원본: TTSR 중단).
    guard_aborted: bool,
    /// 이 실행의 chat·tool 집계(원본 `AgentRunCollector`). 유지보수가 새 실행으로 넘어가면 비운다.
    telemetry: RunCollector,
}

impl Run<'_> {
    /// 마지막 assistant 응답을 `error`로 바꾸고 문구를 `errorMessage` 뒤에 ` | `로 잇는다(원본: `message.errorMessage ? `${old} | ${new}` : new`).
    fn fail_last_assistant(&mut self, limit_message: &str) {
        let mark = |m: &mut AssistantMessage| {
            m.stop_reason = StopReason::Error;
            m.error_message = Some(match m.error_message.take() {
                Some(old) if !old.is_empty() => format!("{old} | {limit_message}"),
                _ => limit_message.to_string(),
            });
        };
        if let Some(Message::Assistant(m)) = self.context.iter_mut().rev().find(|m| matches!(m, Message::Assistant(_))) {
            mark(m);
        }
        if let Some(Message::Assistant(m)) = self.new_messages.iter_mut().rev().find(|m| matches!(m, Message::Assistant(_))) {
            mark(m);
        }
    }

    /// 호출 전 훅이 끊은 메시지를 `aborted`로 바꾸고 `errorMessage`를 `reason`으로 둔다(원본 `ctx.assistantMessage`를 그 자리에서 고친다).
    /// 이미 나간 `message_end`는 그대로이고 이후의 `turn_end`·`agent_end`와 이력이 바뀐 메시지를 싣는다.
    fn abort_last_assistant(&mut self, reason: &str) {
        let mark = |m: &mut AssistantMessage| {
            m.stop_reason = StopReason::Aborted;
            m.error_message = Some(reason.to_string());
        };
        if let Some(Message::Assistant(m)) = self.context.iter_mut().rev().find(|m| matches!(m, Message::Assistant(_))) {
            mark(m);
        }
        if let Some(Message::Assistant(m)) = self.new_messages.iter_mut().rev().find(|m| matches!(m, Message::Assistant(_))) {
            mark(m);
        }
    }

    fn diagnose(&self, message: &'static str, context: Value) {
        if let Some(sink) = &self.cfg.diagnostics {
            sink(LoopDiagnostic { message, context });
        }
    }

    fn emit(&self, e: AgentEvent) {
        if let Some(observer) = &self.cfg.on_event {
            observer(&e);
        }
        // 수신자가 사라져도 루프는 끝까지 진행해 기록을 완결한다.
        let _ = self.tx.send(e);
    }

    async fn emit_canonical(&self, e: AgentEvent) -> Result<(), String> {
        let processor = self.cfg.live.as_ref().and_then(|l| l.canonical_event_processor());
        let ack = processor.as_ref().map(|p| p(&e));
        self.emit(e);
        if let Some(fut) = ack
            && let Err(err) = fut.await
        {
            self.cancel.cancel();
            return Err(err);
        }
        Ok(())
    }

    fn is_steering_fenced(&self) -> bool {
        self.cfg
            .live
            .as_ref()
            .and_then(|l| l.steering_admission_fence())
            .is_some_and(|fence| fence())
    }

    fn take_step_boundary_messages(&self) -> Vec<Message> {
        if self.cancel.is_cancelled() || self.is_steering_fenced() {
            return Vec::new();
        }
        self.cfg
            .live
            .as_ref()
            .and_then(|l| l.step_boundary_messages())
            .map(|q| q())
            .unwrap_or_default()
    }

    fn requeue_steering_if_configured(&self, messages: Vec<Message>) -> Result<(), Vec<Message>> {
        if let Some(requeue) = self.cfg.live.as_ref().and_then(|l| l.requeue_steering()) {
            requeue(messages);
            Ok(())
        } else {
            Err(messages)
        }
    }

    fn bump_history_revision(&self) {
        if let Some(live) = &self.cfg.live {
            live.bump_history_revision();
        }
    }

    async fn commit(&mut self, m: Message) {
        let _ = self.emit_canonical(AgentEvent::MessageStart { message: m.clone() }).await;
        let _ = self.emit_canonical(AgentEvent::MessageEnd { message: m.clone() }).await;
        self.context.push(m.clone());
        self.new_messages.push(m);
        self.bump_history_revision();
    }

    fn finish(self, reason: EndReason) -> LoopOutcome {
        if let Some(slot) = &self.cfg.run_summary {
            *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(RunTelemetry { telemetry: self.telemetry.summary(), coverage: self.telemetry.coverage() });
        }
        let maintenance_outcome = (reason == EndReason::MaintenanceFailed).then(|| "failed".to_string());
        self.emit(AgentEvent::AgentEnd { messages: self.new_messages.clone(), stop_reason: Some(reason.as_str().into()), maintenance_outcome });
        LoopOutcome { new_messages: self.new_messages, context: self.context, reason }
    }

    /// 관리형 이스케이프 폐기로 끝낸다. `agent_end`의 메시지 끝에 버린 응답을 실어 세션 정책이 소진 메시지의
    /// 바탕(원본 `#managedFallbackExhaustionMessage(outcome.message)`)으로 쓰게 한다. 결과의 이력에는 넣지 않는다.
    fn finish_escaped_discarded(self, discarded: AssistantMessage) -> LoopOutcome {
        if let Some(slot) = &self.cfg.run_summary {
            *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(RunTelemetry { telemetry: self.telemetry.summary(), coverage: self.telemetry.coverage() });
        }
        let mut messages = self.new_messages.clone();
        messages.push(Message::Assistant(discarded));
        self.emit(AgentEvent::AgentEnd { messages, stop_reason: Some(ESCAPED_DISCARDED_STOP.into()), maintenance_outcome: None });
        LoopOutcome { new_messages: self.new_messages, context: self.context, reason: EndReason::EscapedDiscarded }
    }

    fn live(&self) -> LiveState {
        self.cfg.live.as_ref().map(|l| l.snapshot()).unwrap_or_default()
    }

    fn tools(&self) -> Vec<Arc<dyn AgentTool>> {
        self.live().tools.unwrap_or_else(|| self.cfg.tools.clone())
    }

    /// 이번 요청의 모델과 요청 옵션: 실행 가운데 바뀐 모델([`LiveState::model`])이 있으면 그것과 그 키.
    fn target(&self) -> (Model, StreamOptions) {
        let cred_override = self.cfg.live.as_ref().and_then(|l| l.credential_id_override());
        let (model, mut opts) = match self.live().model {
            Some((model, api_key)) => (*model, StreamOptions { api_key, ..self.cfg.options.clone() }),
            None => (self.cfg.model.clone(), self.cfg.options.clone()),
        };
        if let Some(cid) = cred_override {
            opts.credential_id = cid;
        }
        (model, opts)
    }

    fn tool_specs(&self) -> Vec<ToolSpec> {
        self.tools()
            .iter()
            .map(|t| ToolSpec::from_tool(t.as_ref()))
            .collect()
    }

    /// 미리보기 도구가 건 대기 동작은 다음 모델 호출 한 번을 `resolve`로 강제한다(원본 도구 선택 큐의 `pending-action`). 보내지 않을 요청에는 쓰지 않는다.
    fn take_forced_tool(&self) -> Option<&'static str> {
        if self.cancel.is_cancelled() { None } else { self.cfg.scope.as_ref().and_then(|scope| scope.take_forced_tool()) }
    }

    /// 모델 응답 하나를 스트리밍한다(`message_update`*까지). 이력에 넣거나 `message_end`를 내는 일은 [`Run::commit_attempt`]가 하므로,
    /// 아직 아무 내용도 내보내지 않은 응답은 호출한 쪽이 통째로 버릴 수 있다(원본 `escapedToolTransaction`의 스테이징).
    async fn stream_assistant(&mut self, mode: &RequestMode) -> Attempt {
        let system_prompt = self.live().system_prompt.unwrap_or_else(|| self.cfg.system_prompt.clone());
        let mut messages = self.context.clone();
        // 복구 프롬프트는 이번 요청에만 붙는다(원본 `recoveryMode.syntheticMessage`): 이력에도 `new_messages`에도 남지 않는다.
        messages.extend(mode.synthetic.clone());
        let tools = if mode.disable_tools { Vec::new() } else { self.tool_specs() };
        // 원본 에이전트 루프는 도구 배열을 늘 넘긴다(`--no-tools`면 빈 배열).
        let ctx = Context { system_prompt, messages, tools: Some(tools) };
        // 모델 요청 하나가 시작된다(원본 `startChatSpan`): 요청에 실린 도구 이름과 모델을 집계에 적는다.
        let chat_clock = Stopwatch::start();
        let (model, base_options) = self.target();
        self.telemetry.begin_chat(&model.id, &model.provider, ctx.tool_list().iter().map(|t| t.name.clone()));
        let request_choice = if mode.disable_tools {
            Some(gjc_core::ToolChoice::None)
        } else if mode.force_auto_tool_choice {
            Some(gjc_core::ToolChoice::Auto)
        } else if mode.force_required_tool_choice {
            Some(gjc_core::ToolChoice::Required)
        } else {
            mode.forced.map(gjc_core::ToolChoice::Named)
        };
        let forced_options = request_choice.map(|choice| StreamOptions { tool_choice: Some(choice), ..base_options.clone() });
        let options = forced_options.as_ref().unwrap_or(&base_options);
        // 실제로 보내는 요청에만 지문을 매긴다(원본: 보내기 전에 멈췄으면 매기지 않는다).
        let prompt_prefix = match &self.cfg.prompt_prefix {
            Some(tracker) if !self.cancel.is_cancelled() => Some(tracker.lock().unwrap_or_else(std::sync::PoisonError::into_inner).observe(&model, &ctx, options)),
            _ => None,
        };
        // 요청이 실제 전송 경계에 닿았다(원본 `nextFallbackAttempt` → `onAttemptStarted`).
        if let Some(hook) = &self.cfg.on_model_attempt {
            hook();
        }
        let mut stream = (self.cfg.stream_fn)(&model, &ctx, options, self.cancel.clone());
        // Venice DeepSeek can reject a text-bearing attempt at EOF (`#7807`). Keep it staged
        // until the terminal decision so a malformed-call retry can discard it cleanly.
        let defer_venice_deepseek_publish = model.provider == "venice" && model.id.to_ascii_lowercase().contains("deepseek");
        // 아직 내보내지 않은 이벤트(원본 시도 트랜잭션의 배치). 첫 내용 이벤트가 오면 내보낸다(`published`).
        let mut staged: Vec<AgentEvent> = Vec::new();
        if mode.leading_turn_start {
            staged.push(AgentEvent::TurnStart);
        }
        let mut published = false;
        // 호스트가 이 응답의 임시 이벤트를 거절했다(원본 `provisionalToolTransaction.reject()`).
        let mut rejected = false;
        let mut last: Option<AssistantMessage> = None;
        let mut last_partial: Option<AssistantMessage> = None;
        let mut guard_aborted = false;
        // 도구 호출 인자 원문과 끝난 호출(끊긴 응답의 미완 호출에 `partialArgs`로 싣는다).
        let mut raw_args: std::collections::HashMap<usize, String> = std::collections::HashMap::new();
        let mut ended: std::collections::HashSet<usize> = std::collections::HashSet::new();
        while let Some(ev) = stream.next().await {
            match ev {
                AssistantMessageEvent::Start { partial } => {
                    last_partial = Some((*partial).clone());
                    let start = AgentEvent::MessageStart { message: Message::Assistant((*partial).clone()) };
                    if published { self.emit(start) } else { staged.push(start) }
                }
                AssistantMessageEvent::Done { message, .. } | AssistantMessageEvent::Error { error: message, .. } => {
                    last = Some(message);
                    break;
                }
                other => {
                    let Some(message) = partial_of(&other).map(std::sync::Arc::clone) else { continue };
                    last_partial = Some((*message).clone());
                    let has_provider_resolved = message.content.iter().any(|b| matches!(b, AssistantContent::ToolCall(c) if c.provider_resolved));
                    if self.cfg.reject_escaped_provisional
                        && let Some(AssistantContent::ToolCall(call)) = event_content_index(&other).and_then(|i| message.content.get(i))
                        && !call.provider_resolved
                        && is_escaped_non_ascii_call(call)
                    {
                        rejected = true;
                        continue;
                    }
                    // 글·생각·도구 호출 이벤트가 나가는 순간 이 응답은 공개된 것이다: 이미 화면에 나간 호출은 조용히 다시 뽑지 않고
                    // 호출별로 거절한다(원본 `commitCallbacksAndUpdates`). Provider-resolved tool calls already ran outside
                    // this process (`#7798`), so publish them immediately rather than keeping them staged.
                    if !published && (!defer_venice_deepseek_publish || has_provider_resolved) {
                        published = true;
                        for event in std::mem::take(&mut staged) {
                            // 원본은 시작 이벤트를 첫 내용 이벤트가 올 때 내보내며, 그때의 부분 메시지를 싣는다(실측: `message_start`의 content에 첫 블록이 이미 있다).
                            // 관리형 폴백 시도는 시도 트랜잭션이 시작 때 떠 둔 사본을 싣는다(원본 `ManagedAttemptTransaction#stage`, 실측: content가 비어 있다).
                            match event {
                                AgentEvent::MessageStart { message: Message::Assistant(_) } if !self.cfg.options.fallback_managed => self.emit(AgentEvent::MessageStart { message: Message::Assistant((*message).clone()) }),
                                other => self.emit(other),
                            }
                        }
                    }
                    match &other {
                        AssistantMessageEvent::ToolCallDelta { content_index, delta, .. } => raw_args.entry(*content_index).or_default().push_str(delta),
                        AssistantMessageEvent::ToolCallEnd { content_index, .. } => {
                            ended.insert(*content_index);
                        }
                        _ => {}
                    }
                    // 감시 훅은 갱신 이벤트를 낸 뒤(원본: 표시 이벤트가 나간 다음 `#ttsrManager.checkDelta`) 같은 이벤트로 부른다.
                    let hit = self.cfg.stream_guard.as_ref().and_then(|guard| guard(&other));
                    if self.cfg.emit_message_updates {
                        let update = AgentEvent::MessageUpdate { message: message.clone(), assistant_message_event: other };
                        if defer_venice_deepseek_publish && !published {
                            staged.push(update);
                        } else {
                            self.emit(update);
                        }
                    }
                    if let Some(GuardAction::Notify(rules)) = &hit {
                        self.emit(AgentEvent::TtsrTriggered { rules: rules.clone(), interrupted: false });
                    }
                    if let Some(GuardAction::Abort(rules)) = hit {
                        // 스트림을 끊는다: 부분 응답이 `aborted` 메시지로 남는다(원본 `agent.abort()`의 결과, 실측 `errorMessage: "Request was aborted"`).
                        self.emit(AgentEvent::TtsrTriggered { rules, interrupted: true });
                        let mut aborted = (*message).clone();
                        aborted.stop_reason = StopReason::Aborted;
                        aborted.error_message = Some("Request was aborted".into());
                        if aborted.credential_id.is_none() {
                            aborted.credential_id = options.credential_id;
                        }
                        // 원본 실측: 끊긴 응답의 시각은 스트림이 시작된 때가 아니라 끝난 때다(그래서 TTSR의 `discard`는 시각이 같은 응답을 찾지 못해 이력을 지우지 못한다).
                        aborted.timestamp = now_ms();
                        for (index, block) in aborted.content.iter_mut().enumerate() {
                            if let AssistantContent::ToolCall(call) = block
                                && !ended.contains(&index)
                                && let Some(raw) = raw_args.get(&index)
                            {
                                call.partial_args = Some(raw.clone());
                            }
                        }
                        last = Some(aborted);
                        guard_aborted = true;
                        break;
                    }
                    if self.cfg.emit_message_updates {
                        // 이벤트 채널에 한도가 없으므로, 스트림이 한꺼번에 준비돼 있어도 소비자가 따라올 틈을 준다.
                        // 그러지 않으면 스냅샷이 큐에 쌓여 긴 응답에서 메모리가 길이의 제곱으로 늘어난다(실측 4.4 GB).
                        tokio::task::yield_now().await;
                    }
                }
            }
        }
        // 종결 이벤트 없이 스트림이 끝난 경우(계약 위반)도 오류 메시지로 수습한다.
        // A partial proves the request reached the provider with that credential (`#8100`);
        // without one the request may never have been sent, so stay unattributed.
        let mut msg = last.unwrap_or_else(|| {
            let m = &model;
            let mut e = AssistantMessage::empty(m.api.as_str(), &m.provider, &m.id);
            let aborted = self.cancel.is_cancelled();
            e.stop_reason = if aborted { StopReason::Aborted } else { StopReason::Error };
            e.error_message = Some(if aborted { "Request was aborted".into() } else { "Provider stream ended without a terminal event".into() });
            if let Some(partial) = &last_partial {
                e.credential_id = partial.credential_id.or(options.credential_id);
            }
            e
        });
        if msg.credential_id.is_none() && last_partial.is_some() {
            msg.credential_id = last_partial.as_ref().and_then(|p| p.credential_id).or(options.credential_id);
        }
        promote_empty_response(&mut msg);
        // 응답이 끝났다(원본 `finishChatSpan`; 뒤따르는 중단·오류 덧씌우기는 집계에 들어가지 않는다).
        self.telemetry.end_chat(
            chat_clock,
            stop_reason_name(msg.stop_reason),
            &ChatUsage { input: msg.usage.input, output: msg.usage.output, cache_read: msg.usage.cache_read, cache_write: msg.usage.cache_write, total_tokens: msg.usage.total_tokens, reasoning_tokens: msg.usage.reasoning_tokens.unwrap_or(0) },
        );
        self.guard_aborted = guard_aborted;
        // 내용 이벤트 없이 끝난 응답의 `message_start`는 끝난 상태의 살아 있는 객체를 싣는다(원본 실측: 사용량·responseId·오류 칸이 이미 있고 `promptPrefix`는 없다).
        let start_message = msg.clone();
        // 감시 훅이 끊은 응답에는 지문을 싣지 않는다(원본 실측: 끊긴 응답 엔트리에 `promptPrefix`가 없다).
        if let Some(prefix) = prompt_prefix.filter(|_| !guard_aborted) {
            msg.extra.insert("promptPrefix".into(), prefix);
        }
        // 원본은 도구가 낸 의도 글(`tool.intent(args)`)을 호출에 적는다: 끝 메시지의 도구 호출에 실린다(실측 `resolve`).
        let tools = self.tools();
        for content in &mut msg.content {
            if let AssistantContent::ToolCall(call) = content
                && !call.provider_resolved
                && call.intent.is_none()
                && let Some(tool) = tools.iter().find(|t| t.name() == call.name || t.custom_wire_name() == Some(call.name.as_str()))
            {
                call.intent = tool.intent(&call.arguments).map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
            }
        }
        let managed_start_staged = self.cfg.options.fallback_managed && staged.iter().any(|event| matches!(event, AgentEvent::MessageStart { message: Message::Assistant(_) }));
        if !published && !managed_start_staged {
            staged.retain(|event| !matches!(event, AgentEvent::MessageStart { message: Message::Assistant(_) }));
            staged.push(AgentEvent::MessageStart { message: Message::Assistant(start_message) });
        }
        Attempt { message: msg, staged, published, rejected }
    }

    /// 받아들인 응답을 이력에 넣고 `message_end`를 낸다. 내보내지 않고 쥐고 있던 이벤트(`message_start` 등)가 먼저 나간다.
    /// 저장·방출되는 메시지에서는 일시 증거(`escaped_unicode_argument_evidence`)를 벗긴다(원본 `stripUnicodeEscapeEvidence`).
    /// 돌려주는 메시지는 증거가 남은 채라 호출 실행이 쓴다.
    async fn commit_attempt(&mut self, attempt: Attempt) -> (AssistantMessage, bool) {
        let Attempt { message: msg, staged, .. } = attempt;
        let mut canonical_failed = false;
        for event in staged {
            if self.emit_canonical(event).await.is_err() {
                canonical_failed = true;
            }
        }
        let mut stored = msg.clone();
        strip_unicode_escape_evidence(&mut stored);
        let message = Message::Assistant(stored);
        if self.emit_canonical(AgentEvent::MessageEnd { message: message.clone() }).await.is_err() {
            canonical_failed = true;
        }
        self.context.push(message.clone());
        self.new_messages.push(message);
        self.bump_history_revision();
        (msg, canonical_failed)
    }

    fn emit_tool_result(&mut self, call: &ToolCall, result: ToolResult, dispatched: bool) -> ToolResultMessage {
        self.emit_tool_result_ending(call, result, dispatched, false)
    }

    /// `defer_end`면 `message_end`를 `turn_end` 뒤로 미룬다(`deferred_ends`).
    fn emit_tool_result_ending(&mut self, call: &ToolCall, result: ToolResult, dispatched: bool, defer_end: bool) -> ToolResultMessage {
        if !dispatched {
            self.emit(AgentEvent::ToolExecutionStart { tool_call_id: call.id.clone(), tool_name: call.name.clone(), args: call.arguments.clone(), intent: None, non_dispatched: true });
        }
        self.emit(AgentEvent::ToolExecutionEnd {
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            result: json!({"content": result.content, "details": result.details}),
            is_error: result.is_error,
        });
        let msg = ToolResultMessage {
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            content: result.content,
            details: result.details,
            is_error: result.is_error,
            timestamp: now_ms(),
        };
        let message = Message::ToolResult(msg.clone());
        self.emit(AgentEvent::MessageStart { message: message.clone() });
        if defer_end {
            self.deferred_ends.push(message);
        } else {
            self.emit(AgentEvent::MessageEnd { message });
        }
        msg
    }

    /// `turn_end`를 내고 미뤄 둔 `message_end`를 내보낸다.
    fn end_turn(&mut self, message: Message, tool_results: Vec<ToolResultMessage>) {
        self.emit(AgentEvent::TurnEnd { message, tool_results });
        for message in std::mem::take(&mut self.deferred_ends) {
            self.emit(AgentEvent::MessageEnd { message });
        }
    }

    /// 도구 호출 묶음을 실행한다.
    async fn execute_tool_calls(&mut self, assistant: &AssistantMessage, calls: &[ToolCall]) -> ToolBatch {
        let mut results: Vec<ToolResultMessage> = Vec::with_capacity(calls.len());
        let mut done = vec![false; calls.len()];
        let mut malformed_signatures: Vec<String> = Vec::new();
        let mut steering: Vec<Message> = Vec::new();
        let mut assistant_abort: Option<String> = None;
        // 실행한 호출의 실제 인자(`afterToolCall`에 넘긴다).
        let mut executed_args: Vec<Option<Value>> = vec![None; calls.len()];
        // 스티어링이 오면 실행 중인 도구를 끊기 위한 자식 취소 토큰(원본 toolInterruptPolicy "abort_tools").
        let tool_cancel = self.cancel.child_token();

        // 연속한 shared 호출은 한 묶음으로 병렬, exclusive 호출은 혼자 실행한다.
        let mut groups: Vec<Vec<usize>> = Vec::new();
        for (i, call) in calls.iter().enumerate() {
            let exclusive = self.find_tool(&call.name).is_some_and(|t| t.concurrency() == Concurrency::Exclusive);
            match groups.last_mut() {
                Some(g) if !exclusive && !g.is_empty() && !self.is_exclusive(calls, g) => g.push(i),
                _ => groups.push(vec![i]),
            }
        }

        // 원본 `hasInvalidEscapedCall`: 표시 전용 예외에 들지 않는 이스케이프 호출이 있으면 나머지 호출은 실행하지 않고 건너뛴 결과를 먼저 낸다
        // (그 이스케이프 호출은 아래에서 호출별 거절을 받는다). 건너뛴 기록(`recordSkippedTool`)은 남기지 않는다.
        if calls.iter().any(|c| self.invalid_escaped_call(c)) {
            for (i, call) in calls.iter().enumerate() {
                if self.invalid_escaped_call(call) {
                    continue;
                }
                let result = ToolResult::error(SKIPPED_MESSAGE).with_details(json!({}));
                results.push(self.emit_tool_result_ending(call, result, false, false));
                if let Some(d) = done.get_mut(i) {
                    *d = true;
                }
            }
        }

        // 실행을 시작한 호출. 멈춤으로 결과를 대신 채울 때 시작 이벤트를 또 내지 않는다.
        let mut dispatched = vec![false; calls.len()];
        // 호출별 집계 시계(원본 `startExecuteToolSpan`은 준비·검증 단계에서 이미 시작한다).
        let mut clocks: Vec<Option<Stopwatch>> = vec![None; calls.len()];
        'groups: for group in groups {
            let mut running = FuturesUnordered::new();
            for &i in &group {
                let Some(call) = calls.get(i) else { continue };
                if done.get(i).copied().unwrap_or(false) {
                    continue;
                }
                if tool_cancel.is_cancelled() {
                    break 'groups;
                }
                let clock = Stopwatch::start();
                if let Some(slot) = clocks.get_mut(i) {
                    *slot = Some(clock);
                }
                self.telemetry.begin_tool(&call.name);
                let prepared = match self.prepare(assistant, call) {
                    Ok((tool, args)) => self.before_tool_call(assistant, call, tool, args, &tool_cancel, &mut assistant_abort).await,
                    Err(failure) => Prepared::Failed(failure.0, failure.1),
                };
                match prepared {
                    Prepared::RunAborted => break 'groups,
                    Prepared::Blocked(text) => {
                        let r = ToolResult::error(text).with_details(json!({"failureKind": "execution"}));
                        let r = self.after_tool_call(assistant, call, &call.arguments, r, false, false).await;
                        results.push(self.emit_tool_result(call, r, false));
                        self.telemetry.end_tool(clock, &call.name, ToolStatus::Blocked, None);
                        if let Some(d) = done.get_mut(i) {
                            *d = true;
                        }
                    }
                    Prepared::Failed(text, arg_failure) => {
                        if arg_failure {
                            malformed_signatures.push(format!("{}:{}", call.name, call.arguments));
                        }
                        let kind = if arg_failure { "argument_validation" } else { "execution" };
                        let r = ToolResult::error(text).with_details(json!({"failureKind": kind}));
                        let r = self.after_tool_call(assistant, call, &call.arguments, r, false, false).await;
                        results.push(self.emit_tool_result(call, r, false));
                        // 인자 검증·미존재 도구 거절은 원본에서 평범한 `Error`로 던져진다.
                        self.telemetry.end_tool(clock, &call.name, ToolStatus::Error, Some("Error"));
                        if let Some(d) = done.get_mut(i) {
                            *d = true;
                        }
                    }
                    Prepared::Ready(tool, args) => {
                        // 시작 이벤트에는 모델이 보낸 인자를 그대로 싣는다. 기본값을 채운 인자는 진행 이벤트와 실행에 쓴다
                        // (원본 `agent-loop.ts`: 시작은 `toolCall.arguments`, 진행은 `effectiveArgs`. 실측 bash `timeout`).
                        let intent = tool.intent(&args).map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
                        self.emit(AgentEvent::ToolExecutionStart { tool_call_id: call.id.clone(), tool_name: call.name.clone(), args: call.arguments.clone(), intent, non_dispatched: false });
                        let id = call.id.clone();
                        let name = call.name.clone();
                        let tx = self.tx.clone();
                        let update_args = args.clone();
                        if let Some(slot) = executed_args.get_mut(i) {
                            *slot = Some(args.clone());
                        }
                        let (uid, uname) = (id.clone(), name.clone());
                        let live = self.live();
                        let ctx = ToolContext {
                            cwd: live.cwd.unwrap_or_else(|| self.cfg.cwd.clone()),
                            artifacts_dir: live.artifacts_dir.unwrap_or_else(|| self.cfg.artifacts_dir.clone()),
                            cancel: tool_cancel.clone(),
                            scope: self.cfg.scope.clone(),
                            model: Some({
                                let (model, _) = self.target();
                                ToolModel { id: format!("{}/{}", model.provider, model.id), provider: model.provider }
                            }),
                            on_update: Some(Arc::new(move |partial: ToolResult| {
                                let _ = tx.send(AgentEvent::ToolExecutionUpdate {
                                    tool_call_id: uid.clone(),
                                    tool_name: uname.clone(),
                                    args: update_args.clone(),
                                    partial_result: json!({"content": sanitized_content(partial.content), "details": partial.details}),
                                });
                            })),
                        };
                        // 도구를 별도 태스크로 돌려 패닉이 프로세스를 죽이지 않고 오류 결과가 되게 한다.
                        let handle = tokio::spawn(async move { tool.execute(&id, args, ctx).await });
                        running.push(async move { (i, handle.await) });
                        if let Some(d) = dispatched.get_mut(i) {
                            *d = true;
                        }
                    }
                }
            }
            loop {
                // 멈추라는 신호가 오면 도는 도구가 끝나기를 기다리지 않는다. 결과는 아래에서 "aborted"로 채운다
                // (원본 `executeToolCalls`: 모든 태스크와 abort 신호를 겨루고, 멈췄으면 결과가 없는 호출을 바로 채운다).
                let next = tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => break 'groups,
                    next = running.next() => next,
                };
                let Some((i, joined)) = next else { break };
                let Some(call) = calls.get(i) else { continue };
                let executed = executed_args.get(i).cloned().flatten().unwrap_or_else(|| call.arguments.clone());
                // 던져진 오류의 이름(원본 `caughtError.name`). 오류 결과를 돌려준 도구에는 없다.
                let mut thrown: Option<&'static str> = None;
                let result = match joined {
                    Ok(Ok(mut r)) => {
                        r.content = sanitized_content(r.content);
                        r
                    }
                    Ok(Err(e)) => {
                        thrown = Some(e.name());
                        ToolResult::error(e.0).with_details(json!({"failureKind": "execution"}))
                    }
                    Err(join) => {
                        thrown = Some("Error");
                        ToolResult::error(if join.is_panic() { format!("Tool {} crashed", call.name) } else { "Tool execution was aborted.".to_string() })
                            .with_details(json!({"failureKind": "execution"}))
                    }
                };
                let result = self.after_tool_call(assistant, call, &executed, result, true, thrown.is_some()).await;
                // 스티어링이 이미 도는 묶음을 끊었으면 이 호출은 `aborted`(원본 `interruptState.triggered`).
                let status = if tool_cancel.is_cancelled() && !self.cancel.is_cancelled() {
                    ToolStatus::Aborted
                } else if result.is_error {
                    ToolStatus::Error
                } else {
                    ToolStatus::Ok
                };
                if let Some(Some(clock)) = clocks.get(i) {
                    self.telemetry.end_tool(*clock, &call.name, status, thrown);
                }
                // 각 도구가 끝날 때마다 스티어링을 확인한다. 원본은 결과를 낸 뒤에 확인하지만, 세션 호스트가 그 결과 이벤트를
                // 확인 뒤에야 처리해 결과부터 꺼낸 프롬프트에도 간다(실측). 결과를 내기 전에 확인해 그 차례를 그대로 만든다.
                let finish_tools = self.cfg.finish_tools.as_ref().is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed));
                if steering.is_empty() && !finish_tools && !self.cancel.is_cancelled() {
                    let polled = self.poll_steering_raw();
                    if !polled.is_empty() {
                        // IRC-only steering batch is deferred to the next tool boundary instead of
                        // interrupting running tools (`be88cca5e5`).
                        let all_irc = polled.iter().all(|m| extract_irc_source(m).is_some());
                        if all_irc {
                            match self.requeue_steering_if_configured(polled) {
                                Ok(()) => {}
                                Err(fallback) => {
                                    self.emit(AgentEvent::SteeringTaken { count: fallback.len() });
                                    steering = fallback;
                                    tool_cancel.cancel();
                                }
                            }
                        } else {
                            self.emit(AgentEvent::SteeringTaken { count: polled.len() });
                            steering = polled;
                            tool_cancel.cancel();
                        }
                    }
                }
                // 도구가 실행을 끊었으면(계획 승인 요청) 결과의 `message_end`는 `turn_end` 뒤로 간다(실측).
                let aborted_by_tool = self.cfg.scope.as_ref().is_some_and(|s| s.take_tool_abort());
                results.push(self.emit_tool_result_ending(call, result, true, aborted_by_tool));
                if aborted_by_tool {
                    self.outer.cancel();
                }
                if let Some(d) = done.get_mut(i) {
                    *d = true;
                }
            }
            if !steering.is_empty() || self.cancel.is_cancelled() {
                break;
            }
        }

        // 결과가 없는 호출을 채운다: 루프 취소면 aborted, 스티어링이면 skipped.
        let skip_source = (!steering.is_empty()).then(|| determine_steering_source(&steering).to_string());
        for (i, call) in calls.iter().enumerate() {
            if done.get(i).copied().unwrap_or(false) {
                continue;
            }
            let aborted = self.cancel.is_cancelled();
            // 스티어링으로 건너뛴 호출은 `skipped`로 센다(원본 `recordSkippedTool`). 루프 취소로 채운 호출은 세지 않는다
            // (원본은 취소 결과를 따로 채우고 집계에 기록하지 않는다).
            if !aborted {
                self.telemetry.orphan_tool(&call.name, ToolStatus::Skipped);
            }
            let text = if aborted {
                "Tool execution was aborted.".to_string()
            } else {
                skipped_tool_result_message(skip_source.as_deref())
            };
            // 원본의 채움 결과(`createAbortedToolExecutionResult`·`createSkippedToolResult`)는 빈 `details`를 싣는다.
            let result = ToolResult::error(text).with_details(json!({}));
            results.push(self.emit_tool_result_ending(call, result, dispatched.get(i).copied().unwrap_or(false), aborted));
        }
        ToolBatch { results, steering, malformed_signatures, assistant_abort }
    }

    /// 호출 전 훅(원본 `agent-loop.ts:5712-5731`). 막히면 훅의 `reason`(없으면 기본 문구)이 오류 결과의 글이다.
    /// 훅이 기다리는 사이 실행이 취소됐으면 호출은 시작하지 않는다.
    async fn before_tool_call(
        &self,
        assistant: &AssistantMessage,
        call: &ToolCall,
        tool: Arc<dyn AgentTool>,
        args: Value,
        tool_cancel: &Cancel,
        assistant_abort: &mut Option<String>,
    ) -> Prepared {
        let Some(hook) = &self.cfg.before_tool_call else { return Prepared::Ready(tool, args) };
        let live = self.live();
        let context = BeforeToolCallContext {
            assistant_message: assistant.clone(),
            tool_call: call.clone(),
            tool: tool.clone(),
            args: args.clone(),
            cwd: live.cwd.unwrap_or_else(|| self.cfg.cwd.clone()),
            cancel: tool_cancel.clone(),
            tx: self.tx.clone(),
        };
        if let Some(result) = hook(context).await
            && result.block
        {
            let reason = result.reason.unwrap_or_else(|| TOOL_BLOCKED_DEFAULT_MESSAGE.to_string());
            if result.abort_run {
                // 원본: 훅이 `agent.abort()`를 부르고 메시지를 `aborted`로 바꾼다. 끊김이 막힘 결과를 앞질러 이 호출도 미완 호출로 채워진다.
                *assistant_abort = Some(reason);
                self.cancel.cancel();
                return Prepared::RunAborted;
            }
            return Prepared::Blocked(reason);
        }
        // Non-abortable tools must also be fenced after asynchronous dispatch waits (`agent-loop.ts:5729`).
        if self.cancel.is_cancelled() || tool_cancel.is_cancelled() {
            return Prepared::Blocked(CANCELLED_BEFORE_DISPATCH_MESSAGE.into());
        }
        Prepared::Ready(tool, args)
    }

    /// 결과 후 훅(원본 `agent-loop.ts:5778-5806`): 칸 단위로 덮어쓴다(`details`는 값이 있을 때만).
    async fn after_tool_call(&self, assistant: &AssistantMessage, call: &ToolCall, args: &Value, result: ToolResult, executed: bool, thrown: bool) -> ToolResult {
        let Some(hook) = &self.cfg.after_tool_call else { return result };
        let context = AfterToolCallContext {
            assistant_message: assistant.clone(),
            tool_call: call.clone(),
            args: args.clone(),
            result: result.clone(),
            is_error: result.is_error,
            executed,
            thrown,
            cancel: self.cancel.clone(),
        };
        match hook(context).await {
            Some(after) => ToolResult {
                content: after.content.unwrap_or(result.content),
                details: match after.details {
                    Some(Value::Null) => None,
                    Some(details) => Some(details),
                    None => result.details,
                },
                is_error: after.is_error.unwrap_or(result.is_error),
                body_truncation_footer: result.body_truncation_footer,
            },
            None => result,
        }
    }

    /// Poll steering queue without emitting `SteeringTaken` (respects `steering_admission_fence`).
    fn poll_steering_raw(&self) -> Vec<Message> {
        if self.is_steering_fenced() {
            return Vec::new();
        }
        self.cfg.steering.as_ref().map(|q| q()).unwrap_or_default()
    }

    /// 스티어링 줄을 비우고, 꺼낸 것이 있으면 그 자리를 이벤트 차례에 남긴다.
    fn take_steering(&self) -> Vec<Message> {
        let taken = self.poll_steering_raw();
        if !taken.is_empty() {
            self.emit(AgentEvent::SteeringTaken { count: taken.len() });
        }
        taken
    }

    fn is_exclusive(&self, calls: &[ToolCall], group: &[usize]) -> bool {
        group
            .first()
            .and_then(|i| calls.get(*i))
            .and_then(|c| self.find_tool(&c.name))
            .is_some_and(|t| t.concurrency() == Concurrency::Exclusive)
    }

    /// 원본 에이전트 루프: 내부 이름과 와이어 이름(`customWireName`, 예: `apply_patch`) 모두로 도구를 찾는다.
    /// 원본 `executeToolCalls`의 호출별 표시 전용 판정: 의도 필드(`_i`)를 벗긴 실행 인자로 본다.
    fn call_display_safe_for_execution(&self, call: &ToolCall) -> bool {
        let Some(tool) = self.find_tool(&call.name) else { return false };
        let mut args = call.arguments.clone();
        if tool.parameters().pointer("/properties/_i").is_some()
            && let Some(map) = args.as_object_mut()
        {
            map.shift_remove("_i");
        }
        display_safe::call_display_safe(tool.display_safe_escaped_arg_fields(), &args, call)
    }

    /// 원본 `isInvalidEscapedRecord`: 증거가 망가졌거나, 이스케이프 호출이 표시 전용 예외에 들지 않는다(모델이 보낸 인자 그대로 본다).
    fn invalid_escaped_call(&self, call: &ToolCall) -> bool {
        if call.escaped_unicode_argument_evidence.as_ref().is_some_and(|e| e.malformed) {
            return true;
        }
        if !is_escaped_non_ascii_call(call) {
            return false;
        }
        let fields = self.find_tool(&call.name).map_or(&[][..], |t| t.display_safe_escaped_arg_fields());
        !display_safe::call_display_safe(fields, &call.arguments, call)
    }

    /// 원본 `allEscapedToolCallsDisplaySafe`: 이스케이프 호출이 하나 이상 있고 모두 표시 전용 예외에 든다.
    fn all_escaped_calls_display_safe(&self, message: &AssistantMessage) -> bool {
        let mut saw = false;
        for call in message.tool_calls().filter(|c| is_escaped_non_ascii_call(c)) {
            if self.invalid_escaped_call(call) {
                return false;
            }
            saw = true;
        }
        saw
    }

    fn find_tool(&self, name: &str) -> Option<Arc<dyn AgentTool>> {
        self.tools().into_iter().find(|t| t.name() == name || t.custom_wire_name() == Some(name))
    }

    /// 실행 전 검사. 실패 시 (오류 문구, 인자 문제 여부).
    fn prepare(&self, assistant: &AssistantMessage, call: &ToolCall) -> Result<(Arc<dyn AgentTool>, Value), (String, bool)> {
        let name = &call.name;
        // 증거가 `malformed`면 인자 원문을 정확히 대응시킬 수 없다는 뜻이라 불완전 인자와 같게 거절한다(원본 `metadata.malformed`).
        let evidence_malformed = call.escaped_unicode_argument_evidence.as_ref().is_some_and(|e| e.malformed);
        if call.incomplete_arguments == Some(true) || evidence_malformed || !call.arguments.is_object() {
            let reason = call.incomplete_arguments_reason.as_deref().or(if call.arguments.is_object() && !evidence_malformed { None } else { Some("malformed") });
            let detail = match reason {
                Some("malformed") => format!("The terminal arguments for tool call \"{name}\" did not decode to a valid JSON object. The arguments cannot be executed. Re-issue the call with valid, complete arguments."),
                Some("conflicting") => format!("The streamed and terminal arguments for tool call \"{name}\" disagree. The arguments cannot be executed safely. Re-issue the call with consistent arguments."),
                Some("ambiguous") => format!("The identity of tool call \"{name}\" was ambiguous on the wire (duplicate call id or id/call_id collision), so its arguments cannot be safely attributed. Re-issue the call."),
                r if r == Some("truncated") || assistant.stop_reason == StopReason::Length => format!("Tool call \"{name}\" was cut off before its arguments finished streaming (the response hit its output token limit). The partial arguments cannot be executed. {INCOMPLETE_ARGUMENTS_REISSUE_GUIDANCE}"),
                _ => format!("Tool call \"{name}\" was incomplete before its arguments finished streaming. The partial arguments cannot be executed. {INCOMPLETE_ARGUMENTS_REISSUE_GUIDANCE}"),
            };
            return Err((detail, true));
        }
        // 인자가 `\uXXXX` 이스케이프로 왔다: 손으로 쓴 16진은 숫자 한 칸이 틀려도 다른 글자가 되어 검증도 복구도 할 수 없다.
        // 재샘플 예산을 다 쓴 뒤(또는 이미 공개된 호출)의 마지막 답이다(원본 `executeToolCalls`).
        if is_escaped_non_ascii_call(call) && !self.call_display_safe_for_execution(call) {
            let tool = self.find_tool(name);
            self.diagnose(
                "agent: rejected a tool call whose arguments were \\uXXXX-escaped",
                json!({"mode": "in_loop", "toolRegistered": tool.is_some(), "displaySafeFieldsDeclared": tool.is_some_and(|t| !t.display_safe_escaped_arg_fields().is_empty())}),
            );
            return Err((
                format!(
                    "Tool call \"{name}\" spelled printable text as \\uXXXX escapes instead of literal UTF-8 characters. Escaped text cannot be verified — a single wrong hex digit silently becomes a different character — so the call was not executed. Re-issue it writing every printable character literally."
                ),
                true,
            ));
        }
        let Some(tool) = self.find_tool(name) else {
            // 원본 `agent-loop.ts:5682-5697`: 도구 찾기 도구를 부를 수 있을 때만 그 안내를 붙인다.
            let base = format!("Tool {name} not found");
            let message = if self.find_tool(TOOL_DISCOVERY_NAME).is_some() {
                format!("{base}. If you are unsure whether this tool exists or how to use it, call `{TOOL_DISCOVERY_NAME}` to discover and activate the matching tool, then retry.")
            } else {
                base
            };
            return Err((message, false));
        };
        // 원본의 지연 도구(`loadMode: "discoverable"`, 도구 찾기가 켜졌을 때)는 첫 실행 전까지 카탈로그 JSON 스키마로 검증해 기본값이 안 채워진다.
        // 불러온 뒤(첫 호출이 끝난 뒤가 아니라 첫 실행을 시작할 때)부터는 Zod 스키마라 채워진다(실측: find 첫 호출 진행 이벤트의 `args`).
        let deferred = DEFERRED_BUILTIN_TOOLS.contains(&name.as_str()) && self.find_tool(TOOL_DISCOVERY_NAME).is_some() && self.cfg.loaded_tools.as_ref().is_some_and(|loaded| !loaded.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(name));
        let args = validate::validate_tool_call_arguments(tool.as_ref(), &call.arguments, if deferred { Dialect::JsonSchema } else { Dialect::Zod }).map_err(|e| (e, true))?;
        if deferred && let Some(loaded) = &self.cfg.loaded_tools {
            loaded.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(name.to_string());
        }
        if self.cancel.is_cancelled() {
            return Err(("Tool call was cancelled before dispatch".into(), false));
        }
        Ok((tool.clone(), args))
    }
}

/// 다음 모델 요청에 붙는 단발 복구의 종류(원본 `SyntheticRecoveryKind`; 제공자 갈래는 이 재구현에 없다).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecoveryKind {
    MalformedToolCall,
    ComposerBashPolicy,
    EscapedNonAscii,
}

impl RecoveryKind {
    fn prompt(self) -> &'static str {
        match self {
            Self::MalformedToolCall => REPEATED_TOOL_FAILURE_RECOVERY_PROMPT,
            Self::ComposerBashPolicy => COMPOSER_BASH_POLICY_RECOVERY_PROMPT,
            Self::EscapedNonAscii => ESCAPED_NONASCII_RECOVERY_PROMPT,
        }
    }
}

/// 대기 중인 복구(원본 `pendingRecovery`). `synthetic`은 처음 요청에 쓸 때 만든다.
struct PendingRecovery {
    kind: RecoveryKind,
    synthetic: Option<Message>,
}

/// 모델 요청 하나의 구성(원본 `streamAssistantResponse`의 `recoveryMode`·`toolChoiceOverride`).
#[derive(Default)]
struct RequestMode {
    /// 이번 요청에만 붙는 합성 사용자 메시지(복구 프롬프트).
    synthetic: Option<Message>,
    /// 도구 목록을 비우고 `tool_choice`를 `none`으로 보낸다(반복 오형 호출 복구 턴).
    disable_tools: bool,
    /// `tool_choice`를 `auto`로 보낸다(composer 정책 복구 턴).
    force_auto_tool_choice: bool,
    /// `tool_choice`를 `required`로 보낸다(Venice DeepSeek 오형 도구 호출 1회 재시도, #7807).
    force_required_tool_choice: bool,
    /// 논리 턴이 잡아 둔 강제 도구(`resolve`). 재샘플은 같은 값을 다시 쓴다.
    forced: Option<&'static str>,
    /// 첫 턴의 재샘플이 시도 트랜잭션에 담는 `turn_start`(원본: 첫 시도만 `firstTurn`이라 `turn_start`를 내지 않고, 재시도는 낸다).
    leading_turn_start: bool,
}

/// [`Run::stream_assistant`]의 결과: 아직 이력에 넣지 않은 응답과 내보내지 않은 이벤트.
struct Attempt {
    message: AssistantMessage,
    staged: Vec<AgentEvent>,
    /// 내용 이벤트가 이미 나갔다(버릴 수 없다).
    published: bool,
    /// 호스트가 임시 이벤트를 거절했다: 내용이 나갔어도 버리고 다시 뽑을 수 있다(원본 `escapedToolTransaction.rejected`).
    rejected: bool,
}

/// 한 호출의 실행 전 준비 결과.
enum Prepared {
    Ready(Arc<dyn AgentTool>, Value),
    /// 오류 결과로 끝난다(문구, 인자 문제 여부).
    Failed(String, bool),
    /// 호출 전 훅이 막았거나 시작 전에 취소됐다(원본 `ToolCallBlockedError`). 결과는 `Failed`와 같고 집계 상태만 `blocked`다.
    Blocked(String),
    /// 호출 전 훅이 실행을 끊었다. 이 호출은 결과 없이 남아 뒤의 채움 단계가 `aborted`로 채운다.
    RunAborted,
}

/// 도구 호출 묶음을 돌린 결과.
struct ToolBatch {
    results: Vec<ToolResultMessage>,
    steering: Vec<Message>,
    /// 인자 검증에 실패한(오류 결과가 난) 호출의 `이름:인자 JSON`(원본 `malformedToolCallSignatures`).
    malformed_signatures: Vec<String>,
    /// 호출 전 훅이 `abort_run`으로 막았다: 이 메시지를 `aborted`로 바꿀 문구(원본 훅이 `errorMessage`에 적는 `reason`).
    assistant_abort: Option<String>,
}

/// 이스케이프 증거를 가진 호출인가(원본 `escapedToolCallMetadata(block).guarded`).
fn is_escaped_non_ascii_call(call: &ToolCall) -> bool {
    call.escaped_non_ascii_arguments == Some(true) || call.escaped_unicode_argument_evidence.is_some()
}

fn has_escaped_non_ascii_tool_call(message: &AssistantMessage) -> bool {
    message.tool_calls().any(is_escaped_non_ascii_call)
}

/// 일시 증거를 벗긴다(원본 `stripUnicodeEscapeEvidence`).
fn strip_unicode_escape_evidence(message: &mut AssistantMessage) {
    for block in &mut message.content {
        if let AssistantContent::ToolCall(call) = block {
            call.escaped_unicode_argument_evidence = None;
        }
    }
}

/// 이벤트가 가리키는 내용 블록(원본 `assistantMessageEvent.contentIndex`).
fn event_content_index(ev: &AssistantMessageEvent) -> Option<usize> {
    use AssistantMessageEvent::*;
    match ev {
        TextStart { content_index, .. }
        | TextDelta { content_index, .. }
        | TextEnd { content_index, .. }
        | ThinkingStart { content_index, .. }
        | ThinkingDelta { content_index, .. }
        | ThinkingEnd { content_index, .. }
        | ReasoningSummaryStart { content_index, .. }
        | ReasoningSummaryDelta { content_index, .. }
        | ReasoningSummaryEnd { content_index, .. }
        | ToolCallStart { content_index, .. }
        | ToolCallDelta { content_index, .. }
        | ToolCallEnd { content_index, .. } => Some(*content_index),
        Start { .. } | Done { .. } | Error { .. } => None,
    }
}

fn partial_of(ev: &AssistantMessageEvent) -> Option<&std::sync::Arc<AssistantMessage>> {
    use AssistantMessageEvent::*;
    match ev {
        Start { partial }
        | TextStart { partial, .. }
        | TextDelta { partial, .. }
        | TextEnd { partial, .. }
        | ThinkingStart { partial, .. }
        | ThinkingDelta { partial, .. }
        | ThinkingEnd { partial, .. }
        | ReasoningSummaryStart { partial, .. }
        | ReasoningSummaryDelta { partial, .. }
        | ReasoningSummaryEnd { partial, .. }
        | ToolCallStart { partial, .. }
        | ToolCallDelta { partial, .. }
        | ToolCallEnd { partial, .. } => Some(partial),
        Done { .. } | Error { .. } => None,
    }
}

/// 내용도 사용량도 없는 `stop` 응답을 오류로 승격한다. (원본 promoteEmptyResponseStop, agent-loop.ts:887-923)
fn promote_empty_response(m: &mut AssistantMessage) {
    let u = &m.usage;
    if m.stop_reason == StopReason::Stop
        && m.content.is_empty()
        && m.error_message.is_none()
        && m.error_status.is_none()
        && !m.extra.contains_key("errorKind")
        && u.input == 0
        && u.output == 0
        && u.cache_read == 0
        && u.cache_write == 0
        && u.total_tokens == 0
    {
        m.stop_reason = StopReason::Error;
        m.error_message = Some("Provider returned an empty response with zero token usage".into());
        m.extra.insert("errorKind".into(), Value::String("local_empty_response".into()));
    }
}

/// 도구가 돌려준 글 블록에서 터미널 제어열과 제어 문자를 지운다(이미지 블록은 그대로).
/// 원본 `coerceToolResult`(`agent-loop.ts:1143`): 정상 반환과 진행 중 부분 결과에만 걸고, 던진 오류의 글에는 걸지 않는다.
fn sanitized_content(content: Vec<UserContentBlock>) -> Vec<UserContentBlock> {
    content
        .into_iter()
        .map(|block| match block {
            UserContentBlock::Text(mut t) => {
                t.text = gjc_core::sanitize_text(&t.text);
                UserContentBlock::Text(t)
            }
            other => other,
        })
        .collect()
}

fn aborted_tool_result(reason_aborted: bool, error_message: Option<&str>) -> ToolResult {
    let base = if reason_aborted { "Tool execution was aborted" } else { "Tool execution failed due to an error" };
    let text = match error_message {
        Some(e) if !e.is_empty() => format!("{base}: {e}"),
        _ => format!("{base}."),
    };
    ToolResult { content: vec![UserContentBlock::text(text)], details: Some(json!({})), is_error: true, body_truncation_footer: None }
}

/// 프롬프트를 더해 에이전트 루프를 실행한다. 이벤트는 `tx`로 순서대로 보낸다.
/// 이벤트 순서: `agent_start` → `turn_start` → (프롬프트별 `message_start`,`message_end`) → 턴 반복 → `agent_end`.
pub async fn agent_loop(prompts: Vec<Message>, history: Vec<Message>, cfg: &LoopConfig, cancel: Cancel, tx: &UnboundedSender<AgentEvent>) -> LoopOutcome {
    let mut run = Run { cfg, tx, cancel: cancel.child_token(), outer: cancel, context: history, new_messages: Vec::new(), deferred_ends: Vec::new(), guard_aborted: false, telemetry: RunCollector::default() };
    run.emit(AgentEvent::AgentStart);
    run.emit(AgentEvent::TurnStart);
    for p in prompts {
        run.commit(p).await;
    }

    let mut pending: Vec<Message> = run.take_steering();
    // `pending`이 follow-up 줄에서 왔는가. follow-up은 `turn_start` 뒤에 나간다(호스트 실측: follow-up의 `turn_start`
    // revision은 그 메시지를 세기 전 값이고, steer는 센 뒤의 값이다).
    let mut pending_follow_up = false;
    let mut first_turn = true;
    let mut consecutive_malformed = 0u32;
    // 직전 오형 턴의 호출 서명(같은 오형 호출이 이어서 되풀이됐는지 보려고).
    let mut previous_malformed_signatures: std::collections::HashSet<String> = std::collections::HashSet::new();
    // 다음 모델 요청에 붙일 단발 복구(원본 `pendingRecovery`).
    let mut pending_recovery: Option<PendingRecovery> = cfg.escaped_recovery.then_some(PendingRecovery { kind: RecoveryKind::EscapedNonAscii, synthetic: None });
    let mut malformed_tool_recovery_attempted = false;
    let mut composer_recovery_attempted = false;
    let mut retried_malformed_venice_call = false;
    // 현재 턴이 `\uXXXX` 인자 때문에 연속으로 다시 샘플된 횟수. 응답이 이 검사를 지나면 0으로 돌아간다(턴마다 따로 본다).
    let mut escaped_resample_attempt = 0u32;
    // 논리 턴이 한 번 꺼낸 강제 도구를 재샘플에도 그대로 쓴다(원본 `escapedNonAsciiToolChoiceCaptured`).
    let mut captured_forced: Option<Option<&'static str>> = None;
    // 방금 응답을 버렸고 같은 논리 턴을 다시 요청하는 중이다.
    let mut resampling = false;
    // 이 논리 턴이 실행의 첫 턴이었는가(첫 턴의 재샘플만 `turn_start`를 한 번 더 낸다).
    let mut logical_turn_is_first = false;
    // 이 실행에서 모델이 한 번이라도 응답했는가. 유지보수는 그 뒤의 반복 사이에서만 본다(원본 `modelHasResponded`):
    // 첫 요청 앞의 검사는 프롬프트를 넣는 쪽의 일이다.
    let mut model_has_responded = false;
    loop {
        let mut has_more_tool_calls = true;
        let mut accepted_final = false;
        while has_more_tool_calls || !pending.is_empty() {
            // 걸린 메시지가 없으면 `turn_start`를 유지보수 뒤로 미룬다: 원본은 유지보수로 실행이 끝나면 이 `turn_start`를 내보내지 않는다.
            let resample_retry = std::mem::take(&mut resampling);
            if !resample_retry {
                logical_turn_is_first = first_turn;
            }
            let turn_started = first_turn || !pending.is_empty();
            // 걸린 steer 메시지는 `turn_start`보다 먼저 나간다: 원본은 `turn_start`를 시도 트랜잭션에 담아 두고
            // 걸린 메시지는 바깥 스트림으로 바로 내보낸다(`agent-loop.ts`의 `commitMessages`, `ManagedAttemptTransaction`).
            if std::mem::take(&mut pending_follow_up) {
                run.emit(AgentEvent::TurnStart);
                for m in std::mem::take(&mut pending) {
                    run.commit(m).await;
                }
            } else {
                for m in std::mem::take(&mut pending) {
                    run.commit(m).await;
                }
                if !first_turn && turn_started {
                    run.emit(AgentEvent::TurnStart);
                }
            }
            if run.cancel.is_cancelled() {
                break;
            }
            first_turn = false;

            let mut rewritten = false;
            if model_has_responded
                && !run.cancel.is_cancelled()
                && let Some(maintain) = &cfg.maintain
            {
                match maintain(run.context.clone()).await {
                    Maintenance::NotNeeded => {}
                    Maintenance::Rewritten(context) => {
                        run.context = context;
                        run.new_messages.clear();
                        // 원본은 유지보수가 컨텍스트를 고치면 실행을 끝내고 새 `agentLoop`를 잇는다: 집계도 새로 시작한다.
                        run.telemetry = RunCollector::default();
                        rewritten = true;
                    }
                    Maintenance::Failed(error) => {
                        let (m, _) = run.target();
                        let m = &m;
                        let mut e = AssistantMessage::empty(m.api.as_str(), &m.provider, &m.id);
                        e.stop_reason = StopReason::Error;
                        e.error_message = Some(error);
                        run.commit(Message::Assistant(e)).await;
                        return run.finish(EndReason::MaintenanceFailed);
                    }
                }
            }
            if (!turn_started && !resample_retry) || rewritten {
                // 가지치기는 유지보수 이벤트를 내지 않아 scope가 멈춘 채다: 재작성 표지가 끝난 실행과 새 실행의 자리를 잡는다.
                if rewritten {
                    run.emit(AgentEvent::MaintenanceRewritten);
                }
                run.emit(AgentEvent::TurnStart);
            }

            // 단발 복구 요청의 구성(원본 `recoveryAttempt`). 합성 프롬프트는 처음 쓸 때 만들고 재샘플에도 같은 것을 쓴다.
            let recovery_kind = pending_recovery.as_ref().map(|r| r.kind);
            let was_malformed_recovery = recovery_kind == Some(RecoveryKind::MalformedToolCall);
            let was_escaped_recovery = recovery_kind == Some(RecoveryKind::EscapedNonAscii);
            if let Some(recovery) = pending_recovery.as_mut()
                && recovery.synthetic.is_none()
            {
                recovery.synthetic = Some(Message::User(gjc_core::UserMessage { provider_payload: None,
                    content: gjc_core::UserContent::Text(recovery.kind.prompt().to_string()),
                    synthetic: Some(true),
                    attribution: None,
                    timestamp: now_ms(),
                    custom: None,
                }));
            }
            // 오형·composer 복구 요청은 대기 중인 도구 선택을 쓰지 않는다. 이스케이프 재샘플은 논리 턴이 잡아 둔 선택을 다시 쓴다.
            let forced = if recovery_kind.is_some() && !was_escaped_recovery { None } else { *captured_forced.get_or_insert_with(|| run.take_forced_tool()) };
            let force_required_tool_choice = retried_malformed_venice_call
                && forced.is_none()
                && matches!(cfg.options.tool_choice, None | Some(gjc_core::ToolChoice::Auto));
            let mode = RequestMode {
                synthetic: pending_recovery.as_ref().and_then(|r| r.synthetic.clone()),
                disable_tools: was_malformed_recovery,
                force_auto_tool_choice: recovery_kind == Some(RecoveryKind::ComposerBashPolicy),
                force_required_tool_choice,
                forced,
                leading_turn_start: resample_retry && logical_turn_is_first,
            };
            let attempt = run.stream_assistant(&mode).await;

            // Retry once when Venice DeepSeek returns a rejected malformed-tool-call completion
            // before offering any tool call for dispatch (`#7807`).
            if !retried_malformed_venice_call
                && !cfg.options.fallback_managed
                && (!attempt.published || attempt.rejected)
                && cfg.options.tool_choice != Some(gjc_core::ToolChoice::None)
                && !run.cancel.is_cancelled()
                && attempt.message.provider == "venice"
                && attempt.message.stop_reason == StopReason::Error
                && attempt.message.error_code.as_deref() == Some("venice_deepseek_malformed_tool_call")
                && attempt.message.tool_calls().next().is_none()
            {
                retried_malformed_venice_call = true;
                resampling = true;
                continue;
            }
            retried_malformed_venice_call = false;

            // `\uXXXX`로 이스케이프된 비ASCII 인자: 이 응답을 이력·이벤트에 남기지 않고 버린 뒤 같은 턴을 다시 요청한다.
            // 손으로 쓴 16진은 숫자 한 칸이 틀려도 다른, 똑같이 유효한 글자가 되어 사후에 검증도 복구도 할 수 없다. 호출별 오류로
            // 돌려주면 턴을 통째로 쓰고 이스케이프 글을 다음 샘플의 컨텍스트에 되먹이므로, 결함을 이름 붙인 일시 합성 메시지와 함께
            // 다시 요청한다(그 메시지도 이스케이프 글도 이력에 남기지 않는다). 예산(턴당 2회)을 다 쓰거나 이미 내용이 나간 응답은
            // `prepare`의 호출별 거절이 마지막 답이다. 관리형 폴백 실행(`fallback_managed`)은 루프 안에서 다시 샘플하지 않고 실행을 끝내
            // 세션 정책에 넘긴다(원본 `escaped_arguments_discarded`). 버려진 응답은 이력·`message_end`에서 사라진다(원본도 같다).
            // 하나뿐인 예외: 이스케이프 호출이 모두 도구가 밝힌 표시 전용 필드에만 떨어졌으면(원본 `allEscapedToolCallsDisplaySafe`)
            // 재샘플 없이 디코드된 호출을 실행하고 경고만 한 번 남긴다.
            let display_safe_turn = !matches!(attempt.message.stop_reason, StopReason::Error | StopReason::Aborted)
                && has_escaped_non_ascii_tool_call(&attempt.message)
                && run.all_escaped_calls_display_safe(&attempt.message);
            if display_safe_turn {
                let count = attempt.message.tool_calls().filter(|c| is_escaped_non_ascii_call(c)).count();
                run.diagnose(
                    "agent: executing a tool-call turn whose display-safe arguments were \\uXXXX-escaped",
                    json!({
                        "mode": "in_loop",
                        "escapedToolCallCount": count.min(ESCAPED_NONASCII_DIAGNOSTIC_TOOL_CALL_COUNT_MAX),
                        "escapedToolCallCountCapped": count > ESCAPED_NONASCII_DIAGNOSTIC_TOOL_CALL_COUNT_MAX,
                    }),
                );
            } else if !matches!(attempt.message.stop_reason, StopReason::Error | StopReason::Aborted)
                && escaped_resample_attempt < MAX_ESCAPED_NONASCII_RESAMPLES
                && (!attempt.published || attempt.rejected)
                && has_escaped_non_ascii_tool_call(&attempt.message)
            {
                escaped_resample_attempt += 1;
                let count = attempt.message.tool_calls().filter(|c| is_escaped_non_ascii_call(c)).count();
                // 관리형 실행은 여기서 끝내고 버린 시도를 세션 정책에 넘긴다(원본 `onManagedAttemptOutcome`의
                // `escaped_arguments_discarded`). 결함은 제공자 증거가 아니라 사슬 판정 재료를 싣지 않는다.
                if cfg.options.fallback_managed {
                    run.diagnose(
                        "agent: discarded a tool-call turn whose arguments were \\uXXXX-escaped",
                        json!({
                            "mode": "managed",
                            "steeringAttached": was_escaped_recovery,
                            "escapedToolCallCount": count.min(ESCAPED_NONASCII_DIAGNOSTIC_TOOL_CALL_COUNT_MAX),
                            "escapedToolCallCountCapped": count > ESCAPED_NONASCII_DIAGNOSTIC_TOOL_CALL_COUNT_MAX,
                        }),
                    );
                    let mut discarded = attempt.message;
                    strip_unicode_escape_evidence(&mut discarded);
                    return run.finish_escaped_discarded(discarded);
                }
                run.diagnose(
                    "agent: discarded a tool-call turn whose arguments were \\uXXXX-escaped",
                    json!({
                        "mode": "in_loop",
                        "resampleAttempt": escaped_resample_attempt,
                        "resampleBudget": MAX_ESCAPED_NONASCII_RESAMPLES,
                        "steeringAttached": was_escaped_recovery,
                        "escapedToolCallCount": count.min(ESCAPED_NONASCII_DIAGNOSTIC_TOOL_CALL_COUNT_MAX),
                        "escapedToolCallCountCapped": count > ESCAPED_NONASCII_DIAGNOSTIC_TOOL_CALL_COUNT_MAX,
                    }),
                );
                // 결함을 이름 붙이는 재요청. 다른 대기 복구(1회 오형 복구 턴)는 밀어내지 않는다: 그 모드와 1회 계산이 재샘플을 거쳐도 살아야 한다.
                if pending_recovery.as_ref().is_none_or(|r| r.kind == RecoveryKind::EscapedNonAscii) {
                    pending_recovery = Some(PendingRecovery { kind: RecoveryKind::EscapedNonAscii, synthetic: None });
                }
                resampling = true;
                continue;
            }
            escaped_resample_attempt = 0;
            captured_forced = None;

            let (mut assistant, canonical_failed) = run.commit_attempt(attempt).await;
            model_has_responded = true;
            // Preserve an accepted stopReason after a post-acceptance drain (#7681);
            // only a canonical admission failure aborts the message before tool dispatch (#7676).
            if canonical_failed && !matches!(assistant.stop_reason, StopReason::Error | StopReason::Aborted) {
                assistant.stop_reason = StopReason::Aborted;
            }
            // 호출 실행은 증거가 남은 복사본(`calls`)을 쓰고, `turn_end`로 나가는 메시지에서는 증거를 벗긴다.
            // Provider-executed tool calls (`#7798`) were already resolved outside this process,
            // so never execute them locally or synthesize aborted placeholders for them.
            let calls: Vec<ToolCall> = assistant.tool_calls().filter(|c| !c.provider_resolved).cloned().collect();
            strip_unicode_escape_evidence(&mut assistant);

            if matches!(assistant.stop_reason, StopReason::Error | StopReason::Aborted) {
                let aborted = assistant.stop_reason == StopReason::Aborted;
                let mut tool_results = Vec::with_capacity(calls.len());
                for call in &calls {
                    let r = aborted_tool_result(aborted, assistant.error_message.as_deref());
                    // 감시 훅이 끊은 응답의 도구 결과 `message_end`는 `turn_end` 뒤로 간다(원본 실측: TTSR 중단).
                    let defer = run.guard_aborted;
                    let msg = run.emit_tool_result_ending(call, r, false, defer);
                    // 실행 기록 없이 채운 호출(원본 `recordSkippedTool`): 끊김이면 aborted, 오류 응답이면 error.
                    run.telemetry.orphan_tool(&call.name, if aborted { ToolStatus::Aborted } else { ToolStatus::Error });
                    run.context.push(Message::ToolResult(msg.clone()));
                    run.new_messages.push(Message::ToolResult(msg.clone()));
                    tool_results.push(msg);
                }
                run.end_turn(Message::Assistant(assistant), tool_results);
                return run.finish(if aborted { EndReason::Cancelled } else { EndReason::Completed });
            }

            has_more_tool_calls = !calls.is_empty();
            accepted_final = !has_more_tool_calls;
            let mut tool_results = Vec::new();
            let mut steering_from_exec = Vec::new();
            let mut repeated_malformed_call = false;
            let mut saw_composer_block = false;
            if has_more_tool_calls {
                if was_malformed_recovery {
                    // 도구를 끈 복구 턴이 그래도 호출을 냈다: 실행하지 않고 오류 결과로 짝만 맞춘다. 오형 횟수·서명은 건드리지 않는다.
                    for call in &calls {
                        let r = aborted_tool_result(false, Some("Tool calls are disabled during repeated malformed tool-call recovery."));
                        let msg = run.emit_tool_result_ending(call, r, false, false);
                        run.telemetry.orphan_tool(&call.name, ToolStatus::Skipped);
                        run.context.push(Message::ToolResult(msg.clone()));
                        run.new_messages.push(Message::ToolResult(msg.clone()));
                        tool_results.push(msg);
                    }
                } else {
                    let batch = run.execute_tool_calls(&assistant, &calls).await;
                    saw_composer_block = batch.results.iter().any(is_composer_bash_policy_blocked_result);
                    // 모든 결과가 인자 검증 실패면 오형 턴이다. 같은 서명이 한 턴 안에서 겹치거나 직전 오형 턴에도 있었으면 '반복'이다.
                    if !batch.results.is_empty() && batch.malformed_signatures.len() == batch.results.len() {
                        consecutive_malformed += 1;
                        let unique: std::collections::HashSet<String> = batch.malformed_signatures.iter().cloned().collect();
                        repeated_malformed_call = unique.len() < batch.malformed_signatures.len() || unique.iter().any(|s| previous_malformed_signatures.contains(s));
                        previous_malformed_signatures = unique;
                    } else {
                        consecutive_malformed = 0;
                        previous_malformed_signatures.clear();
                    }
                    for r in &batch.results {
                        run.context.push(Message::ToolResult(r.clone()));
                        run.new_messages.push(Message::ToolResult(r.clone()));
                    }
                    tool_results = batch.results;
                    steering_from_exec = batch.steering;
                    if let Some(reason) = batch.assistant_abort {
                        run.abort_last_assistant(&reason);
                        assistant.stop_reason = StopReason::Aborted;
                        assistant.error_message = Some(reason);
                    }
                }
            }
            // 복구 요청을 쓴 턴이 끝났다(원본 `if (recoveryAttempt) pendingRecovery = undefined`).
            pending_recovery = None;
            run.end_turn(Message::Assistant(assistant), tool_results);

            let steering = if steering_from_exec.is_empty() { run.take_steering() } else { steering_from_exec };
            if !steering.is_empty() {
                if run.cancel.is_cancelled() {
                    break;
                }
                pending = steering;
                continue;
            }
            if run.cancel.is_cancelled() {
                break;
            }
            if saw_composer_block && !composer_recovery_attempted {
                // composer 정책이 셸을 막았다: 전용 도구로 이어 가라는 프롬프트와 함께 도구를 켠 채(`tool_choice` auto) 한 번만 다시 요청한다.
                pending_recovery = Some(PendingRecovery { kind: RecoveryKind::ComposerBashPolicy, synthetic: None });
                composer_recovery_attempted = true;
            } else if saw_composer_block {
                // 복구 턴 뒤에도 또 막혔다: 마지막 assistant 응답을 오류로 바꿔 끝낸다(원본은 그 메시지 객체를 그 자리에서 바꾼다).
                run.fail_last_assistant(COMPOSER_BASH_POLICY_RECOVERY_LIMIT_MESSAGE);
                return run.finish(EndReason::Completed);
            } else if repeated_malformed_call && !malformed_tool_recovery_attempted {
                // 같은 오형 호출이 되풀이됐다: 도구를 끈 복구 턴을 한 번만 넣는다.
                pending_recovery = Some(PendingRecovery { kind: RecoveryKind::MalformedToolCall, synthetic: None });
                malformed_tool_recovery_attempted = true;
            } else if consecutive_malformed >= MAX_CONSECUTIVE_MALFORMED_TURNS {
                let (m, _) = run.target();
                let m = &m;
                let mut e = AssistantMessage::empty(m.api.as_str(), &m.provider, &m.id);
                e.stop_reason = StopReason::Error;
                e.error_message = Some(format!(
                    "Stopping after {consecutive_malformed} consecutive turns of malformed tool calls; the model did not produce a usable tool call or answer."
                ));
                run.commit(Message::Assistant(e)).await;
                return run.finish(EndReason::Completed);
            }
            // Step boundary: the loop is about to call the model again for this turn,
            // so asynchronous results queued meanwhile ride along now instead of
            // forcing an extra iteration after the final answer (`#209818d948`).
            if has_more_tool_calls {
                let boundary = run.take_step_boundary_messages();
                if !boundary.is_empty() {
                    pending = boundary;
                }
            }
        }

        if run.cancel.is_cancelled() && !accepted_final {
            return run.finish(EndReason::Cancelled);
        }
        let follow_up = cfg.follow_up.as_ref().map(|q| q()).unwrap_or_default();
        if !follow_up.is_empty() {
            run.emit(AgentEvent::FollowUpTaken { count: follow_up.len() });
        }
        if follow_up.is_empty() || run.cancel.is_cancelled() {
            break;
        }
        pending = follow_up;
        pending_follow_up = cfg.follow_up_after_turn_start.as_ref().is_none_or(|f| f.load(std::sync::atomic::Ordering::SeqCst));
    }
    run.finish(EndReason::Completed)
}

fn stop_reason_name(reason: StopReason) -> &'static str {
    match reason {
        StopReason::Stop => "stop",
        StopReason::Length => "length",
        StopReason::ToolUse => "toolUse",
        StopReason::Error => "error",
        StopReason::Aborted => "aborted",
    }
}

/// 루프 밖에서 실패했을 때 쓰는 고정 문구의 오류 메시지. (원본 agent.ts:2429-2456)
/// 원본 오류 텍스트는 자격증명 누출 방지를 위해 메시지에 넣지 않는다.
pub fn agent_failed_message(model: &Model, aborted: bool) -> (AssistantMessage, AgentFailure) {
    let mut e = AssistantMessage::empty(model.api.as_str(), &model.provider, &model.id);
    e.content.push(AssistantContent::Text(gjc_core::TextContent { text: String::new(), text_signature: None }));
    e.stop_reason = if aborted { StopReason::Aborted } else { StopReason::Error };
    e.error_message = Some("Agent run failed.".into());
    e.error_code = Some(if aborted { "aborted" } else { "agent_failed" }.into());
    e.error_status = Some(500);
    (e, AgentFailure { code: "agent_failed".into(), message: "Agent run failed.".into() })
}

#[cfg(test)]
mod tests;

use crate::message::{AssistantMessage, Message, ToolCall, ToolResultMessage};
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum DoneReason {
    #[serde(rename = "stop")]
    Stop,
    #[serde(rename = "length")]
    Length,
    #[serde(rename = "toolUse")]
    ToolUse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ErrorReason {
    #[serde(rename = "aborted")]
    Aborted,
    #[serde(rename = "error")]
    Error,
}

/// 프로바이더 스트림 이벤트. 불변식: `Start` → 블록별 start/delta*/end → 정확히 하나의 `Done` 또는 `Error`.
/// 실패도 예외가 아니라 `Error` 이벤트로 끝난다. (recon/02 §2.1~2.2)
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AssistantMessageEvent {
    Start { #[serde(serialize_with = "serialize_assistant_as_message")]
        partial: std::sync::Arc<AssistantMessage> },
    #[serde(rename_all = "camelCase")]
    TextStart { content_index: usize, #[serde(serialize_with = "serialize_assistant_as_message")]
        partial: std::sync::Arc<AssistantMessage> },
    #[serde(rename_all = "camelCase")]
    TextDelta { content_index: usize, delta: String, #[serde(serialize_with = "serialize_assistant_as_message")]
        partial: std::sync::Arc<AssistantMessage> },
    #[serde(rename_all = "camelCase")]
    TextEnd { content_index: usize, content: String, #[serde(serialize_with = "serialize_assistant_as_message")]
        partial: std::sync::Arc<AssistantMessage> },
    #[serde(rename_all = "camelCase")]
    ThinkingStart { content_index: usize, #[serde(serialize_with = "serialize_assistant_as_message")]
        partial: std::sync::Arc<AssistantMessage> },
    #[serde(rename_all = "camelCase")]
    ThinkingDelta { content_index: usize, delta: String, #[serde(serialize_with = "serialize_assistant_as_message")]
        partial: std::sync::Arc<AssistantMessage> },
    #[serde(rename_all = "camelCase")]
    ThinkingEnd { content_index: usize, content: String, #[serde(serialize_with = "serialize_assistant_as_message")]
        partial: std::sync::Arc<AssistantMessage> },
    /// 원본 `reasoning_summary_start`: 요약된 추론(Anthropic `display: "summarized"` 사고, OpenAI Responses·Codex 추론 요약)이
    /// 열린 사고 블록 안에서 시작된다. 요약 글은 `thinking_delta` 대신 `reasoning_summary_delta`로 온다.
    #[serde(rename_all = "camelCase")]
    ReasoningSummaryStart { content_index: usize, #[serde(serialize_with = "serialize_assistant_as_message")]
        partial: std::sync::Arc<AssistantMessage> },
    #[serde(rename_all = "camelCase")]
    ReasoningSummaryDelta { content_index: usize, delta: String, #[serde(serialize_with = "serialize_assistant_as_message")]
        partial: std::sync::Arc<AssistantMessage> },
    #[serde(rename_all = "camelCase")]
    ReasoningSummaryEnd { content_index: usize, content: String, #[serde(serialize_with = "serialize_assistant_as_message")]
        partial: std::sync::Arc<AssistantMessage> },
    #[serde(rename = "toolcall_start", rename_all = "camelCase")]
    ToolCallStart { content_index: usize, #[serde(serialize_with = "serialize_assistant_as_message")]
        partial: std::sync::Arc<AssistantMessage> },
    #[serde(rename = "toolcall_delta", rename_all = "camelCase")]
    ToolCallDelta { content_index: usize, delta: String, #[serde(serialize_with = "serialize_assistant_as_message")]
        partial: std::sync::Arc<AssistantMessage> },
    #[serde(rename = "toolcall_end", rename_all = "camelCase")]
    ToolCallEnd { content_index: usize, #[serde(serialize_with = "serialize_tool_call_as_block")]
        tool_call: ToolCall, #[serde(serialize_with = "serialize_assistant_as_message")]
        partial: std::sync::Arc<AssistantMessage> },
    Done { reason: DoneReason, message: AssistantMessage },
    Error { reason: ErrorReason, error: AssistantMessage },
}

impl AssistantMessageEvent {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Done { .. } | Self::Error { .. })
    }
    /// 종결 이벤트의 최종 메시지.
    pub fn into_final(self) -> Option<AssistantMessage> {
        match self {
            Self::Done { message, .. } => Some(message),
            Self::Error { error, .. } => Some(error),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentFailure {
    pub code: String,
    pub message: String,
}

/// 에이전트 루프 이벤트. (recon/02 §2.3)
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    AgentStart,
    AgentFailed { error: AgentFailure },
    #[serde(rename_all = "camelCase")]
    AgentEnd {
        messages: Vec<Message>,
        /// "completed" | "paused" | "cancelled" | "maintenance"
        #[serde(skip_serializing_if = "Option::is_none")]
        stop_reason: Option<String>,
        /// `stop_reason`이 "maintenance"일 때의 결과: "pruned" | "compacted" | "promoted" | "failed" | "aborted".
        #[serde(skip_serializing_if = "Option::is_none")]
        maintenance_outcome: Option<String>,
    },
    /// 관리형 폴백 사슬이 다음 셀렉터로 넘어갔다(원본 `model_fallback_switched`, `agent-session.ts`
    /// `#emitFallbackSwitchEvent`). 세션이 내는 이벤트라 scope가 없다. `reason`은 트리거 클래스
    /// (`"server"`·`"rate_limit"`…) 또는 `"resolution"`/`"new_turn"`.
    #[serde(rename_all = "camelCase")]
    ModelFallbackSwitched {
        event_id: String,
        from: String,
        to: String,
        reason: String,
        role: String,
        scope: String,
        active_index: u64,
        chain_length: u64,
        attempts_used: u64,
    },
    /// 자동 컨텍스트 압축 시작. `reason`: "threshold" | "overflow" | "idle", `action`: "context-full" | "handoff".
    AutoCompactionStart { reason: String, action: String },
    /// 자동 컨텍스트 압축 끝. 필드 순서는 원본 json 출력과 같다(실측 `parity/out/compaction`).
    #[serde(rename_all = "camelCase")]
    AutoCompactionEnd {
        action: String,
        /// 성공했을 때의 압축 결과(`summary`, `shortSummary`, `firstKeptEntryId`, `tokensBefore`, `details`, `preserveData`).
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        aborted: bool,
        will_retry: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        error_message: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        skipped: Option<bool>,
        /// 오버플로 복구 뒤 다시 시도를 걸지 않은 까닭(원본 `continuationSkipReason`).
        #[serde(skip_serializing_if = "Option::is_none")]
        continuation_skip_reason: Option<String>,
    },
    /// 목표 모드의 상태가 바뀌었다(원본 `goal_updated`, `agent-session.ts` `#handleGoalRuntimeEvent`). 세션이 내는 이벤트라 scope가 없다.
    /// `goal`은 버려졌거나 없으면 `null`, `state`는 없으면 칸을 내지 않는다.
    GoalUpdated {
        goal: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        state: Option<Value>,
    },
    /// 끝나지 않은 할 일이 남아 이어 가기 알림을 냈다(원본 `todo_reminder`, `agent-session.ts` `#checkTodoCompletion`). 세션이 내는 이벤트라 scope가 없다.
    #[serde(rename_all = "camelCase")]
    TodoReminder { todos: Vec<Value>, attempt: u64, max_attempts: u64 },
    /// TTSR 규칙이 스트림에서 걸렸다(원본 `ttsr_triggered`, `agent-session.ts` `#handleTtsrMatches`). 세션이 내는 이벤트라 scope가 없다.
    /// `rules`는 걸린 규칙 값(원본 `Rule` JSON)이다.
    TtsrTriggered {
        rules: Vec<Value>,
        /// 스트림을 끊었는가(밖으로는 내지 않는다). 끊은 응답의 도구 호출 꼬리 이벤트는 scope 없이 나간다(원본 실측).
        #[serde(skip)]
        interrupted: bool,
    },
    /// 세션 수준 자동 재시도 대기 시작(원본 `auto_retry_start`, `agent-session.ts` `#handleRetryableError`의 `retry()`).
    /// 세션이 내는 이벤트라 scope가 없다. `unbounded`는 legacy 경로의 일시 오류 무제한 재시도다.
    #[serde(rename_all = "camelCase")]
    AutoRetryStart {
        attempt: u64,
        max_attempts: u64,
        delay_ms: u64,
        error_message: String,
        unbounded: bool,
    },
    /// 자동 재시도 결과(원본 `auto_retry_end`). 성공이면 `attempt`만, 실패·취소면 `finalError`도 낸다. scope가 없다.
    #[serde(rename_all = "camelCase")]
    AutoRetryEnd {
        success: bool,
        attempt: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        final_error: Option<String>,
    },
    /// 세션이 사용자에게 알리는 한 줄. `level`: "info" | "warning" | "error".
    Notice { level: String, message: String, #[serde(default, skip_serializing_if = "Option::is_none")] source: Option<String> },
    /// 루프가 스티어링 줄에서 메시지 `count`개를 꺼냈다. 밖으로 내보내는 이벤트가 아니다: 이 자리를 이벤트 차례 안에
    /// 남겨, 세션 호스트가 꺼낸 프롬프트를 실행에 붙이는 시점을 앞뒤 이벤트와 어긋나지 않게 정한다.
    SteeringTaken { count: usize },
    /// 루프가 실행을 끝내려다 follow-up 줄에서 메시지 `count`개를 꺼냈다. `SteeringTaken`과 같이 밖으로 내지 않는다.
    FollowUpTaken { count: usize },
    /// 유지보수가 이력을 고쳤다. 원본은 이력을 고친 실행을 끝내고 이어가기를 새 실행으로 잇는다(그래서 다음 `turn_start`의
    /// generation이 앞 턴보다 2 크다). 압축은 `auto_compaction_*` 이벤트가 scope를 옮기지만 가지치기는 내는 이벤트가 없어
    /// 이 표지가 그 자리를 잡는다. `SteeringTaken`과 같이 밖으로 내지 않는다.
    MaintenanceRewritten,
    TurnStart,
    #[serde(rename_all = "camelCase")]
    TurnEnd {
        message: Message,
        /// 원본처럼 메시지 모양(`role: "toolResult"` 포함)으로 적는다.
        #[serde(serialize_with = "serialize_tool_results_as_messages")]
        tool_results: Vec<ToolResultMessage>,
    },
    MessageStart { message: Message },
    #[serde(rename_all = "camelCase")]
    MessageUpdate {
        /// 진행 중인 메시지. 델타마다 복사하지 않도록 스트림 이벤트의 `partial`과 같은 `Arc`를 나눠 쓴다.
        #[serde(serialize_with = "serialize_assistant_as_message")]
        message: std::sync::Arc<AssistantMessage>,
        assistant_message_event: AssistantMessageEvent,
    },
    MessageEnd { message: Message },
    #[serde(rename_all = "camelCase")]
    ToolExecutionStart {
        tool_call_id: String,
        tool_name: String,
        args: Value,
        /// 호출의 의도 글(원본 `toolCall.intent`: 도구의 `intent(args)`가 낸 값).
        #[serde(skip_serializing_if = "Option::is_none")]
        intent: Option<String>,
        /// 도구 실행에 들어가지 않은 호출(없는 도구·인자 오류·멈춤으로 메운 호출)이 짝만 맞추려고 낸 시작 이벤트인가. 밖으로 내보내지 않고,
        /// 런타임 사이드카가 "지금 도는 도구"에 올리지 않으려고 쓴다(원본 `markNonDispatchedToolEvent`).
        #[serde(skip)]
        non_dispatched: bool,
    },
    #[serde(rename_all = "camelCase")]
    ToolExecutionUpdate { tool_call_id: String, tool_name: String, args: Value, partial_result: Value },
    #[serde(rename_all = "camelCase")]
    ToolExecutionEnd { tool_call_id: String, tool_name: String, result: Value, is_error: bool },
}

/// 도구 결과를 `Message::ToolResult`와 같은 모양(`role:"toolResult"` 포함)으로 쓴다.
fn serialize_tool_results_as_messages<S: serde::Serializer>(results: &[ToolResultMessage], s: S) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Tagged<'a> {
        role: &'static str,
        #[serde(flatten)]
        result: &'a ToolResultMessage,
    }
    s.collect_seq(results.iter().map(|result| Tagged { role: "toolResult", result }))
}

/// 도구 호출을 내용 블록과 같은 모양(`type:"toolCall"` 포함)으로 쓴다(원본 `toolcall_end`의 `toolCall`, 실측 `parity/out/host/wire-orig.txt`).
fn serialize_tool_call_as_block<S: serde::Serializer>(call: &ToolCall, s: S) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Tagged<'a> {
        r#type: &'static str,
        #[serde(flatten)]
        call: &'a ToolCall,
    }
    Tagged { r#type: "toolCall", call }.serialize(s)
}

/// `Arc<AssistantMessage>`를 `Message::Assistant`와 같은 모양(`role:"assistant"` 포함)으로 쓴다.
fn serialize_assistant_as_message<S: serde::Serializer>(m: &std::sync::Arc<AssistantMessage>, s: S) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Tagged<'a> {
        role: &'static str,
        #[serde(flatten)]
        message: &'a AssistantMessage,
    }
    Tagged { role: "assistant", message: m }.serialize(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::UserContentBlock;
    use serde_json::json;

    #[test]
    fn 스트림_이벤트의_partial과_tool_call은_원본_모양이다() {
        let partial = std::sync::Arc::new(AssistantMessage::empty("anthropic-messages", "p", "m"));
        let start = serde_json::to_value(AssistantMessageEvent::TextStart { content_index: 0, partial: partial.clone() }).unwrap();
        assert_eq!(start["partial"]["role"], "assistant", "원본의 partial은 role이 붙은 assistant 메시지다");
        assert_eq!(start["partial"].as_object().unwrap().keys().next().map(String::as_str), Some("role"), "role이 맨 앞에 온다");
        let call = ToolCall { id: "c1".into(), name: "bash".into(), arguments: json!({"command": "ls"}), partial_args: None, thought_signature: None, intent: None, incomplete_arguments: None, incomplete_arguments_reason: None, custom_wire_name: None, ..Default::default() };
        let end = serde_json::to_value(AssistantMessageEvent::ToolCallEnd { content_index: 0, tool_call: call, partial }).unwrap();
        assert_eq!(end["toolCall"], json!({"type": "toolCall", "id": "c1", "name": "bash", "arguments": {"command": "ls"}}), "toolcall_end의 toolCall에는 type이 붙는다");
    }

    #[test]
    fn turn_end의_도구_결과는_메시지_모양이다() {
        let result = ToolResultMessage {
            tool_call_id: "c1".into(),
            tool_name: "bash".into(),
            content: vec![UserContentBlock::text("one\n")],
            details: Some(json!({"timeoutSeconds": 300})),
            is_error: false,
            timestamp: 7,
        };
        let message = Message::Assistant(AssistantMessage::empty("anthropic-messages", "p", "m"));
        let value = serde_json::to_value(AgentEvent::TurnEnd { message, tool_results: vec![result.clone()] }).unwrap();
        assert_eq!(value["type"], "turn_end");
        assert_eq!(value["toolResults"][0], serde_json::to_value(Message::ToolResult(result)).unwrap(), "원본은 toolResults에 role이 붙은 메시지를 싣는다");
        assert_eq!(value["toolResults"][0]["role"], "toolResult");
    }

    #[test]
    fn 자동_압축_이벤트는_원본의_필드_이름과_순서를_쓴다() {
        let start = AgentEvent::AutoCompactionStart { reason: "threshold".into(), action: "context-full".into() };
        assert_eq!(serde_json::to_string(&start).unwrap(), r#"{"type":"auto_compaction_start","reason":"threshold","action":"context-full"}"#);
        let skipped =
            AgentEvent::AutoCompactionEnd { action: "context-full".into(), result: None, aborted: false, will_retry: false, error_message: None, skipped: Some(true), continuation_skip_reason: None };
        assert_eq!(
            serde_json::to_string(&skipped).unwrap(),
            r#"{"type":"auto_compaction_end","action":"context-full","aborted":false,"willRetry":false,"skipped":true}"#,
            "건너뛴 압축에는 result·errorMessage가 없다(실측)"
        );
        let end = AgentEvent::AgentEnd { messages: Vec::new(), stop_reason: Some("maintenance".into()), maintenance_outcome: Some("failed".into()) };
        assert_eq!(serde_json::to_string(&end).unwrap(), r#"{"type":"agent_end","messages":[],"stopReason":"maintenance","maintenanceOutcome":"failed"}"#);
    }
}

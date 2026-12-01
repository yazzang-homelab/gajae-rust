//! 계약 상수: 서버 이름, 프로토콜 버전, 도구 23개, 이벤트 종류 19개, 변경 등급.
//! 원본 `coordinator/contract.ts`와 `coordinator-mcp/server.ts` 441-480(이벤트 종류). 이 값은 이 파일에서만 정의한다.

/// 원본 `COORDINATOR_MCP_SERVER_NAME`.
pub const SERVER_NAME: &str = "gjc-coordinator-mcp";
/// 원본 `COORDINATOR_MCP_PROTOCOL_VERSION`.
pub const PROTOCOL_VERSION: &str = "2024-11-05";

/// 원본 `COORDINATOR_MCP_TOOL_NAMES`(순서까지 같다).
pub const TOOL_NAMES: [&str; 23] = [
    "gjc_coordinator_list_sessions",
    "gjc_coordinator_read_status",
    "gjc_coordinator_read_tail",
    "gjc_coordinator_list_questions",
    "gjc_coordinator_list_artifacts",
    "gjc_coordinator_read_artifact",
    "gjc_coordinator_read_coordination_status",
    "gjc_coordinator_watch_events",
    "gjc_coordinator_register_session",
    "gjc_coordinator_start_session",
    "gjc_coordinator_retire_start_session",
    "gjc_coordinator_activate_session",
    "gjc_coordinator_stop_session",
    "gjc_coordinator_send_prompt",
    "gjc_coordinator_submit_question_answer",
    "gjc_coordinator_read_turn",
    "gjc_coordinator_await_turn",
    "gjc_coordinator_report_status",
    "gjc_coordinator_register_codex_handoff",
    "gjc_coordinator_read_codex_handoff",
    "gjc_coordinator_ack_codex_handoff",
    "gjc_delegate_plan",
    "gjc_delegate_execute",
];

/// 원본 `COORDINATOR_EVENT_KINDS`(server.ts 441-480 순서).
pub const EVENT_KINDS: [&str; 19] = [
    "session.registered",
    "session.started",
    "session.reaped",
    "session.state_changed",
    "turn.queued",
    "turn.delivering",
    "turn.active",
    "turn.acknowledged",
    "turn.waiting_for_answer",
    "turn.completed",
    "turn.failed",
    "turn.cancelled",
    "turn.superseded",
    "question.opened",
    "question.answered",
    "report.written",
    "tmux.delivery_succeeded",
    "tmux.delivery_failed",
    "delegation.started",
];

/// 변경 등급(원본 `CoordinatorMutationClass`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MutationClass {
    Sessions,
    Questions,
    Reports,
}

impl MutationClass {
    /// 오류 문자열에 쓰는 이름(`coordinator_mutation_class_disabled:<이름>`).
    pub fn name(self) -> &'static str {
        match self {
            MutationClass::Sessions => "sessions",
            MutationClass::Questions => "questions",
            MutationClass::Reports => "reports",
        }
    }
}

//! 저장 자격증명 행 ID 귀속 및 원격 전송 전 제거(원본 `utils/credential-id.ts`·`stream.ts`, #8100).

use gjc_core::{AssistantMessage, AssistantMessageEvent, Message, StopReason};
use std::sync::Arc;

/// 원본 `stripCredentialIds`: 원격 게이트웨이/프록시로 컨텍스트를 보내기 전 로컬 `credentialId`를 제거한다.
/// 원본 슬라이스는 건드리지 않는다.
pub fn strip_credential_ids(messages: &[Message]) -> Vec<Message> {
    messages
        .iter()
        .map(|msg| match msg {
            Message::Assistant(a) if a.credential_id.is_some() => {
                let mut cloned = a.clone();
                cloned.credential_id = None;
                Message::Assistant(cloned)
            }
            other => other.clone(),
        })
        .collect()
}

/// 원본 `carriesProviderResponse`:
/// 공급자 응답이 실제로 돌아왔음을 증명하는 사실(비오류 종료, HTTP 상태, `transportFailure.status`, `providerDiagnostic`)이 있는지 판정한다.
pub fn carries_provider_response(msg: &AssistantMessage) -> bool {
    if !matches!(msg.stop_reason, StopReason::Error | StopReason::Aborted) {
        return true;
    }
    msg.error_status.is_some()
        || msg.extra.get("transportFailure").and_then(|v| v.get("status")).and_then(|v| v.as_u64()).is_some()
        || msg.extra.get("providerDiagnostic").is_some_and(|v| !v.is_null())
}

/// 원본 `isProviderResponseEvidence`:
/// `Start`는 요청 전송 전 발행될 수 있으므로 증거가 아니다.
pub fn is_provider_response_evidence(event: &AssistantMessageEvent) -> bool {
    match event {
        AssistantMessageEvent::Start { .. } => false,
        AssistantMessageEvent::Error { error, .. } => carries_provider_response(error),
        _ => true,
    }
}

/// 이벤트의 partial / 최종 메시지에 저장 자격증명 행 ID를 기록한다(원본 `stampCredentialId`).
pub fn stamp_credential_id_on_event(event: &mut AssistantMessageEvent, credential_id: i64) {
    let stamp_arc = |arc: &mut Arc<AssistantMessage>| {
        Arc::make_mut(arc).credential_id = Some(credential_id);
    };
    match event {
        AssistantMessageEvent::Start { partial }
        | AssistantMessageEvent::TextStart { partial, .. }
        | AssistantMessageEvent::TextDelta { partial, .. }
        | AssistantMessageEvent::TextEnd { partial, .. }
        | AssistantMessageEvent::ThinkingStart { partial, .. }
        | AssistantMessageEvent::ThinkingDelta { partial, .. }
        | AssistantMessageEvent::ThinkingEnd { partial, .. }
        | AssistantMessageEvent::ReasoningSummaryStart { partial, .. }
        | AssistantMessageEvent::ReasoningSummaryDelta { partial, .. }
        | AssistantMessageEvent::ReasoningSummaryEnd { partial, .. }
        | AssistantMessageEvent::ToolCallStart { partial, .. }
        | AssistantMessageEvent::ToolCallDelta { partial, .. }
        | AssistantMessageEvent::ToolCallEnd { partial, .. } => stamp_arc(partial),
        AssistantMessageEvent::Done { message, .. } => message.credential_id = Some(credential_id),
        AssistantMessageEvent::Error { error, .. } => error.credential_id = Some(credential_id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_core::ErrorReason;

    #[test]
    fn strip_removes_only_assistant_credential_ids() {
        let mut a = AssistantMessage::empty("anthropic-messages", "anthropic", "m");
        a.credential_id = Some(7);
        let msgs = vec![Message::user_text("hi"), Message::Assistant(a.clone())];
        let stripped = strip_credential_ids(&msgs);
        assert_eq!(a.credential_id, Some(7), "원본은 변하지 않는다");
        let Message::Assistant(out) = &stripped[1] else { panic!() };
        assert_eq!(out.credential_id, None);
    }

    #[test]
    fn response_evidence_gates_pre_response_failures() {
        let mut net_err = AssistantMessage::empty("anthropic-messages", "anthropic", "m");
        net_err.stop_reason = StopReason::Error;
        net_err.error_message = Some("connection refused".into());
        assert!(!carries_provider_response(&net_err));
        assert!(!is_provider_response_evidence(&AssistantMessageEvent::Error {
            reason: ErrorReason::Error,
            error: net_err.clone(),
        }));

        let mut http_err = net_err;
        http_err.error_status = Some(429);
        assert!(carries_provider_response(&http_err));
        assert!(is_provider_response_evidence(&AssistantMessageEvent::Error {
            reason: ErrorReason::Error,
            error: http_err,
        }));

        let start = AssistantMessageEvent::Start {
            partial: Arc::new(AssistantMessage::empty("anthropic-messages", "anthropic", "m")),
        };
        assert!(!is_provider_response_evidence(&start));
    }
}

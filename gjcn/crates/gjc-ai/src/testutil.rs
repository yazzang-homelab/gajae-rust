//! 테스트 전용 보조(모델·컨텍스트 생성, 이벤트 불변식 검사).

use gjc_core::{Api, AssistantMessage, AssistantMessageEvent, Model, ModelCost};

pub(crate) fn model(api: Api, provider: &str, id: &str) -> Model {
    Model {
        id: id.into(),
        name: id.into(),
        api,
        provider: provider.into(),
        base_url: String::new(),
        reasoning: true,
        input: vec!["text".into(), "image".into()],
        cost: ModelCost { input: 3.0, output: 15.0, cache_read: 0.3, cache_write: 3.75 },
        context_window: 200_000,
        max_tokens: 64_000,
        headers: Default::default(),
        compat: serde_json::Value::Null,
        thinking: None,
        wire_model_id: None,
        max_tokens_configured: false,
        apply_patch_tool_type: None, is_oauth: false, long_context_pricing: None, cache_retention: None, stream_idle_timeout_ms: None, request_transform: None, context_promotion_target: None,
    }
}

/// 이벤트 순서 불변식: 첫 이벤트 Start, 마지막이자 유일한 종결 이벤트, 블록은 start → delta* → end 순서.
/// 최종 메시지를 돌려준다.
pub(crate) fn check_invariants(events: &[AssistantMessageEvent]) -> AssistantMessage {
    use AssistantMessageEvent as E;
    assert!(matches!(events.first(), Some(E::Start { .. })), "첫 이벤트는 Start여야 한다");
    let terminals = events.iter().filter(|e| e.is_terminal()).count();
    assert_eq!(terminals, 1, "종결 이벤트는 정확히 하나");
    assert!(events.last().is_some_and(E::is_terminal), "종결 이벤트가 마지막");
    let mut open: std::collections::HashMap<usize, &'static str> = Default::default();
    for e in events {
        match e {
            E::TextStart { content_index, .. } => assert!(open.insert(*content_index, "text").is_none()),
            E::ThinkingStart { content_index, .. } => assert!(open.insert(*content_index, "thinking").is_none()),
            E::ToolCallStart { content_index, .. } => assert!(open.insert(*content_index, "tool").is_none()),
            E::TextDelta { content_index, .. } => assert_eq!(open.get(content_index), Some(&"text")),
            E::ThinkingDelta { content_index, .. }
            | E::ReasoningSummaryStart { content_index, .. }
            | E::ReasoningSummaryDelta { content_index, .. }
            | E::ReasoningSummaryEnd { content_index, .. } => assert_eq!(open.get(content_index), Some(&"thinking")),
            E::ToolCallDelta { content_index, .. } => assert_eq!(open.get(content_index), Some(&"tool")),
            E::TextEnd { content_index, .. } => assert_eq!(open.remove(content_index), Some("text")),
            E::ThinkingEnd { content_index, .. } => assert_eq!(open.remove(content_index), Some("thinking")),
            E::ToolCallEnd { content_index, .. } => assert_eq!(open.remove(content_index), Some("tool")),
            _ => {}
        }
    }
    let last = events.last().cloned();
    match last {
        Some(E::Done { message, .. }) => {
            assert!(open.is_empty(), "정상 종료 시 열린 블록이 없어야 한다: {open:?}");
            message
        }
        Some(E::Error { error, .. }) => error,
        _ => panic!("종결 이벤트 없음"),
    }
}

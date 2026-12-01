//! 트리 이동 때 떠나는 가지를 요약하는 모델 호출(원본 `generateBranchSummary`의 `instrumentedCompleteSimple` 부분).
//! 엔트리 고르기·요청 글·마무리는 `gjc_session::branch_summary`에 있다.

use futures::StreamExt;
use gjc_agent::LoopConfig;
use gjc_core::{AssistantContent, Cancel, Context, Message, StopReason, StreamOptions, UserContent, UserContentBlock, UserMessage, now_ms};
use gjc_session::SessionEntry;
use gjc_session::branch_summary::{self, NO_CONTENT_SUMMARY, SUMMARY_MAX_TOKENS};
use gjc_session::compaction;
use serde_json::{Value, json};

/// 원본 `BranchSummaryResult`.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// 요약 글과 엔트리 `details`(`readFiles`·`modifiedFiles`).
    Summary { summary: String, details: Value },
    Aborted,
    Error(String),
}

/// 원본 `generateBranchSummary`: 예산 안의 메시지를 직렬화해 요약 시스템 프롬프트로 한 번 부른다(최대 2048 토큰, 추론 수준은 정하지 않는다).
pub async fn generate(cfg: &LoopConfig, entries: &[SessionEntry], custom_instructions: Option<&str>, reserve_tokens: u64, api_key: &str, cancel: &Cancel) -> Outcome {
    let model = &cfg.model;
    let prep = branch_summary::prepare_branch_entries(entries, branch_summary::token_budget(model.context_window, reserve_tokens));
    if prep.messages.is_empty() {
        // 원본은 `readFiles`·`modifiedFiles` 없이 돌려주고 호출자가 `|| []`로 채운다.
        return Outcome::Summary { summary: NO_CONTENT_SUMMARY.to_string(), details: json!({"readFiles": [], "modifiedFiles": []}) };
    }
    let request = Context {
        system_prompt: vec![compaction::summarization_system_prompt().to_string()],
        messages: vec![Message::User(UserMessage {
            provider_payload: None,
            content: UserContent::Blocks(vec![UserContentBlock::text(branch_summary::summary_prompt(&prep.messages, custom_instructions))]),
            synthetic: None,
            custom: None,
            attribution: None,
            timestamp: now_ms(),
        })],
        tools: None,
    };
    // 원본 `instrumentedCompleteSimple`은 세션의 retry 그룹과 추론 수준을 넘기지 않는다.
    let options = StreamOptions {
        max_tokens: Some(SUMMARY_MAX_TOKENS),
        reasoning: None,
        tool_choice: None,
        api_key: Some(api_key.to_string()),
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
        return if cancel.is_cancelled() { Outcome::Aborted } else { Outcome::Error("Summarization failed".to_string()) };
    };
    match response.stop_reason {
        StopReason::Aborted => return Outcome::Aborted,
        StopReason::Error => return Outcome::Error(response.error_message.filter(|m| !m.is_empty()).unwrap_or_else(|| "Summarization failed".to_string())),
        _ => {}
    }
    let text: Vec<&str> = response.content.iter().filter_map(|b| if let AssistantContent::Text(t) = b { Some(t.text.as_str()) } else { None }).collect();
    let (summary, read_files, modified_files) = branch_summary::finish_summary(&text.join("\n"), &prep.file_ops);
    Outcome::Summary { summary, details: json!({"readFiles": read_files, "modifiedFiles": modified_files}) }
}

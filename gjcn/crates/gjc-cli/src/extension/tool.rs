//! 확장이 등록한 도구의 에이전트 프락시(원본 `RegisteredToolAdapter`, `extensibility/extensions/wrapper.ts`).
//! 실행은 호스트의 `execute(toolCallId, params, signal, onUpdate, ctx)`로 보내고,
//! 중단은 `abort` 줄로 호스트의 AbortController를 끊는다.

use crate::extension::Extensions;
use futures::future::BoxFuture;
use gjc_core::tool::{AgentTool, Concurrency};
use gjc_core::{ToolContext, ToolError, ToolResult};
use serde_json::Value;
use std::sync::Arc;

pub struct ExtensionTool {
    name: String,
    description: String,
    parameters: Value,
    extensions: Arc<Extensions>,
}

impl ExtensionTool {
    pub fn new(name: String, description: String, parameters: Value, extensions: Arc<Extensions>) -> Arc<dyn AgentTool> {
        Arc::new(ExtensionTool { name, description, parameters, extensions })
    }
}

impl AgentTool for ExtensionTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        self.parameters.clone()
    }

    fn concurrency(&self) -> Concurrency {
        Concurrency::Shared
    }

    fn execute<'a>(&'a self, tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            let Some(host) = self.extensions.host.clone() else {
                return Err(ToolError::new("extension host is not running"));
            };
            let on_update = ctx.on_update.clone().map(|update| {
                Box::new(move |partial: Value| {
                    // 원본 `AgentToolUpdateCallback`은 부분 `content`/`details`를 실은 결과 모양이다.
                    let content = partial
                        .get("content")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|c| serde_json::from_value::<gjc_core::UserContentBlock>(c).ok())
                        .collect();
                    update(ToolResult { content, details: partial.get("details").cloned(), is_error: false, body_truncation_footer: None });
                }) as Box<dyn Fn(Value) + Send>
            });
            let (id, rx) = host.begin_tool(&self.name, tool_call_id, args, self.extensions.ctx_json(), on_update).map_err(|e| ToolError::new(&e))?;
            tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => {
                    host.abort_tool(id);
                    Err(ToolError::new("Operation aborted"))
                }
                answer = host.finish_tool(id, rx) => {
                    match answer {
                        Ok(value) => Ok(map_result(value)),
                        Err(message) => Err(ToolError::new(&message)),
                    }
                }
            }
        })
    }
}

/// 원본의 결과 계약 `{content, details?, isError?}`를 `ToolResult`로 옮긴다.
/// content가 아예 없으면 빈 본문이고, details가 없으면 `{}`다(원본 실측: 결과 메시지의 `details`가 빈 객체).
fn map_result(value: Value) -> ToolResult {
    let content = value
        .get("content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|c| serde_json::from_value::<gjc_core::UserContentBlock>(c).ok())
        .collect();
    ToolResult { content, details: Some(value.get("details").cloned().filter(|d| !d.is_null()).unwrap_or_else(|| serde_json::json!({}))), is_error: value.get("isError").and_then(Value::as_bool).unwrap_or(false), body_truncation_footer: None }
}

//! MCP 도구를 에이전트 도구로 감싼다. 원본 `runtime-mcp/tool-bridge.ts`의 `MCPTool`·`createMCPToolName`·`parseMCPToolName`.

use crate::client::{Connection, ToolDef};
use crate::content::{build_error_result, build_result};
use crate::error::McpError;
use crate::schema::{inject_intent, model_parameters};
use futures::future::BoxFuture;
use gjc_core::{AgentTool, ToolContext, ToolError, ToolResult};
use gjc_tools::prompt_text::wrap_untrusted_content;
use serde_json::Value;
use std::sync::Arc;
use tokio::runtime::Handle;

/// 모델이 채우는 의도 칸(원본 `INTENT_FIELD`). 서버에는 보내지 않는다.
const INTENT_FIELD: &str = "_i";

fn sanitize_part(value: &str, fallback: &str) -> String {
    let mut out = String::new();
    let mut last_underscore = false;
    for c in value.to_lowercase().chars() {
        let c = if c.is_ascii_lowercase() || c == '_' { c } else { '_' };
        if c == '_' {
            if last_underscore {
                continue;
            }
            last_underscore = true;
        } else {
            last_underscore = false;
        }
        out.push(c);
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() { fallback.to_string() } else { trimmed.to_string() }
}

/// 원본 `createMCPToolName`: `mcp__<서버>_<도구>`. 도구 이름이 `<서버>_`로 시작하면 그 접두어를 뗀다.
pub fn create_tool_name(server: &str, tool: &str) -> String {
    let server = sanitize_part(server, "server");
    let tool = sanitize_part(tool, "tool");
    let prefix = format!("{server}_");
    let tool = tool.strip_prefix(&prefix).unwrap_or(&tool).to_string();
    format!("mcp__{server}_{tool}")
}

/// 원본 `parseMCPToolName`.
pub fn parse_tool_name(name: &str) -> Option<(String, String)> {
    let rest = name.strip_prefix("mcp__")?;
    let (server, tool) = rest.split_once('_')?;
    Some((server.to_string(), tool.to_string()))
}

/// 연결된 서버의 도구 하나.
pub struct McpTool {
    name: String,
    label: String,
    description: String,
    parameters: Value,
    server: String,
    mcp_tool: String,
    connection: Arc<Connection>,
    runtime: Handle,
    /// 결과 `details`의 `provider`·`providerName`. 연결의 출처(원본 `connection._source`)다.
    provider: (&'static str, &'static str),
}

impl McpTool {
    pub fn new(connection: Arc<Connection>, def: &ToolDef, runtime: Handle) -> Self {
        let server = connection.name.clone();
        Self {
            name: create_tool_name(&server, &def.name),
            label: format!("{server}/{}", def.name),
            description: wrap_untrusted_content(def.description.as_deref().map(str::to_string).unwrap_or_else(|| format!("MCP tool from {server}")).as_str()),
            // 원본은 에이전트 루프가 `_i`를 스키마에 넣는다. 여기서는 도구가 직접 선언한다(기본 도구와 같다).
            parameters: inject_intent(&model_parameters(&def.input_schema)),
            mcp_tool: def.name.clone(),
            server,
            connection,
            runtime,
            provider: ("native", "GJC"),
        }
    }

    /// `--mcp-config` 정확한 설정 파일에서 온 도구(원본 출처 `mcp-json`, 이름 빈 문자열).
    pub fn from_exact_config(mut self) -> Self {
        self.provider = ("mcp-json", "");
        self
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn server_name(&self) -> &str {
        &self.server
    }

    pub fn mcp_tool_name(&self) -> &str {
        &self.mcp_tool
    }
}

impl AgentTool for McpTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        self.parameters.clone()
    }

    fn execute<'a>(&'a self, _tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            let aborted = || ToolError::new("Operation aborted");
            if ctx.cancel.is_cancelled() {
                return Err(aborted());
            }
            // 원본 `normalizeToolArgs`: 객체가 아니면 빈 객체.
            let mut args = match args {
                Value::Object(map) => map,
                _ => serde_json::Map::new(),
            };
            args.shift_remove(INTENT_FIELD);
            let connection = self.connection.clone();
            let tool = self.mcp_tool.clone();
            let cancel = ctx.cancel.clone();
            // 전송 읽기 작업은 매니저의 런타임에서 돈다. 호출한 쪽 런타임이 먼저 끝나도 연결이 끊기지 않게 한다.
            let task = self.runtime.spawn(async move { connection.call_tool(&tool, Value::Object(args), &cancel).await });
            let outcome = tokio::select! {
                joined = task => joined.map_err(|e| McpError::msg(e.to_string())).and_then(|r| r),
                _ = ctx.cancel.cancelled() => Err(McpError::Aborted),
            };
            match outcome {
                Ok(result) => Ok(build_result(&result, &self.server, &self.mcp_tool, self.provider)),
                Err(McpError::Aborted) => Err(aborted()),
                Err(error) => Ok(build_error_result(error.text(), &self.server, &self.mcp_tool, self.provider)),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 도구_이름은_서버_접두어를_중복하지_않는다() {
        assert_eq!(create_tool_name("mock", "echo"), "mcp__mock_echo");
        assert_eq!(create_tool_name("mock", "Weird-Name.v2"), "mcp__mock_weird_name_v");
        assert_eq!(create_tool_name("puppeteer", "puppeteer_screenshot"), "mcp__puppeteer_screenshot");
        assert_eq!(create_tool_name("123", "456"), "mcp__server_tool");
    }

    #[test]
    fn 이름을_서버와_도구로_가른다() {
        assert_eq!(parse_tool_name("mcp__mock_echo"), Some(("mock".into(), "echo".into())));
        assert_eq!(parse_tool_name("read"), None);
    }
}

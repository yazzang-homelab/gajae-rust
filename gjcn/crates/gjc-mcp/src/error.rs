//! MCP 실패 종류. 원본 `runtime-mcp/types.ts`의 `MCPExpectedFailure`·`MCPHttpRequestError`·`MCPJsonRpcError`.
//! 메시지가 모델에 그대로 나가므로(`MCP error: <message>`) 원본 문구를 그대로 쓴다.

use serde_json::Value;
use std::fmt;

#[derive(Debug, Clone)]
pub enum McpError {
    /// 일반 실패. 메시지만 있다(`MCPExpectedFailure(new Error(message))`).
    Message(String),
    /// JSON-RPC 오류 응답. 메시지는 `MCP error <code>: <message>`.
    JsonRpc { code: i64, message: String, data: Option<Value> },
    /// HTTP 비정상 응답. 메시지는 `HTTP <status>: <본문>[ 인증 힌트]`.
    Http { status: u16, message: String, body: Option<Value> },
    /// 호출 취소(원본 `ToolAbortError`/`AbortError`).
    Aborted,
}

impl McpError {
    pub fn msg(text: impl Into<String>) -> Self {
        McpError::Message(text.into())
    }

    /// 원인 없는 `new MCPExpectedFailure()`의 기본 문구.
    pub fn failed() -> Self {
        McpError::Message("MCP server operation failed".into())
    }

    pub fn json_rpc(code: i64, message: &str, data: Option<Value>) -> Self {
        McpError::JsonRpc { code, message: format!("MCP error {code}: {message}"), data }
    }

    pub fn text(&self) -> &str {
        match self {
            McpError::Message(m) | McpError::JsonRpc { message: m, .. } | McpError::Http { message: m, .. } => m,
            McpError::Aborted => "Operation aborted",
        }
    }
}

impl fmt::Display for McpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.text())
    }
}

impl std::error::Error for McpError {}

/// 서버가 보낸 알림 처리기.
pub type NotificationHandler = std::sync::Arc<dyn Fn(&str, &Value) + Send + Sync>;

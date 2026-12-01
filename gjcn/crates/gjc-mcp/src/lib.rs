//! MCP 클라이언트(원본 `packages/coding-agent/src/runtime-mcp` 대응).

pub mod schema;
pub mod config;
pub mod error;
pub mod rpc;
pub mod stdio;
pub mod protocol;
pub mod sse;
pub mod http;
pub mod http_stream;
pub mod client;
pub mod content;
pub mod tool;
pub mod manager;

pub use manager::{ExactOutcome, LiveState, McpManager, McpOptions, Resolver, ToolsChangedHandler, shutdown_all};
pub use config::{DeclaredServer, DisabledReason};
pub use tool::{McpTool, create_tool_name, parse_tool_name};

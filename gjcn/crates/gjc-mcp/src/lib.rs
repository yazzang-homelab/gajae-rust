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
pub use config::{
    DeclaredServer, DisabledReason, McpOAuthBinding, assert_mcp_oauth_binding_transport_admitted,
    cleartext_token_endpoint_allowed, find_exact_mcp_config_path_symlink, format_exact_mcp_config_symlink_warning,
    is_canonical_mcp_oauth_binding, is_mcp_oauth_binding_transport_admitted, resolve_canonical_http_url,
    resolve_mcp_oauth_resource_origin, resolve_mcp_oauth_token_endpoint, sanitize_display_line,
    validate_mcp_oauth_token_exchange_url,
};
pub use tool::{McpTool, create_tool_name, parse_tool_name};

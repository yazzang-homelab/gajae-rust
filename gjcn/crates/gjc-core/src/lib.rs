//! 공유 계약. 직렬화 형식은 원본 세션 JSONL·프로바이더 변환과 호환되도록
//! 원본 필드명(camelCase)과 태그를 그대로 쓴다. 근거: appclone/recon/02 §1~§2.

pub mod dirtree;
pub mod event;
pub mod jobs;
pub mod message;
pub mod model;
pub mod sanitize;
pub mod scope;
pub mod startup_env;
pub mod tool;

pub use event::{AgentEvent, AssistantMessageEvent, DoneReason, ErrorReason};
pub use message::{
    AssistantContent, AssistantMessage, Cost, CustomMeta, DeveloperMessage, ImageContent, Message, StopReason, TextContent,
    ThinkingContent, ToolCall, ToolResultMessage, UnicodeEscapeEvidence, UnicodeEscapePosition, Usage, UserContent, UserContentBlock, UserMessage, now_ms, CacheTtl, ServerToolUse,
};
pub use model::{
    AntigravityAcpConfig, AntigravityAcpMode, AntigravityAcpPermissionMode, Api, CacheRetention, Context, Effort,
    LongContextPricing, Model, ModelCost, ProviderSessionState, RequestTransform, StreamOptions, ThinkingConfig,
    ToolChoice, ToolSpec,
};
pub use sanitize::sanitize_text;
pub use scope::{BashRestriction, BashRestrictionProfile, PendingAction, Reminder, SessionScope};
pub use tool::{AgentTool, Concurrency, MatcherEntry, RawArgumentValidation, ToolContext, ToolError, ToolModel, ToolResult, ToolUpdate};

/// 취소 신호. 원본의 `AbortSignal`에 대응한다.
pub type Cancel = tokio_util::sync::CancellationToken;

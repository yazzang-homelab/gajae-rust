use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 현재 시각(ms). 원본 `Date.now()`.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextContent {
    pub text: String,
    #[serde(rename = "textSignature", default, skip_serializing_if = "Option::is_none")]
    pub text_signature: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageContent {
    /// base64
    pub data: String,
    #[serde(rename = "mimeType")]
    pub mime_type: String,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingContent {
    pub thinking: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    // 키 순서는 원본이 블록에 값을 다는 순서다(`summaryText` → `rawText` → `provenance`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_text: Option<String>,
    /// "summary" | "raw" | "mixed"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// 항상 JSON 객체.
    pub arguments: Value,
    /// 끝나지 않은 호출의 인자 원문(원본 `ToolCall.partialArgs`). 스트림이 끊긴 응답의 도구 호출에만 남는다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_args: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete_arguments: Option<bool>,
    /// "truncated" | "malformed" | "conflicting" | "ambiguous"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete_arguments_reason: Option<String>,
    /// 원본 `ToolCall.customWireName`: OpenAI의 자유 형식(custom) 도구 호출이면 그 와이어 이름(`apply_patch`). `arguments`는 `{"input": 원문}`이다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_wire_name: Option<String>,
    /// 원본 `ToolCall.escapedNonAsciiArguments`: 인자 원문이 `\uXXXX` 이스케이프로 와서 실행할 수 없다는 표지(공급자가 단다).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escaped_non_ascii_arguments: Option<bool>,
    /// 원본 `ToolCall.escapedUnicodeArgumentEvidence`: 이스케이프 증거. 저장·직렬화되지 않는 일시 값이다(원본은 열거되지 않는 속성).
    #[serde(skip)]
    pub escaped_unicode_argument_evidence: Option<UnicodeEscapeEvidence>,
    /// 원본 `kProviderResolvedToolCall`(#7798, `antigravity-acp` agent 모드): 공급자 쪽에서 이미 실행을 마친 도구 호출.
    /// 저장·직렬화되지 않으며 `gjc-agent`가 로컬에서 다시 실행하지 않도록 막는다.
    #[serde(skip)]
    pub provider_resolved: bool,
}

/// 원본 `UnicodeEscapePositionEvidence`. 문자와 경로는 프로세스 키로 섞은 태그로만 들고 다닌다(복원할 수 없다).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnicodeEscapePosition {
    /// 원본 JSON에서 이스케이프의 역슬래시가 있는 UTF-16 오프셋.
    pub offset: usize,
    pub scalar_tag: u64,
    pub path_tag: u64,
    /// 키 안의 이스케이프(`true`)는 구조를 바꾸므로 표시용으로 안전할 수 없다.
    pub in_key: bool,
    /// 같은 경로를 가진 문자열 값 가운데 이 문자열의 순번.
    pub value_ordinal: usize,
    /// 그 문자열 값 안에서 디코드된 문자의 UTF-16 오프셋.
    pub value_offset: usize,
}

/// 원본 `UnicodeEscapeEvidence`. 수집기(`gjc-ai`)만 만든다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnicodeEscapeEvidence {
    pub positions: Vec<UnicodeEscapePosition>,
    /// 자리 수 상한으로 잘린 것까지 센 전체 이스케이프 수.
    pub total_positions: usize,
    pub truncated: bool,
    /// 원본 JSON을 정확하고 모호하지 않게 대응시킬 수 없다. 검증은 닫힌 쪽으로 실패해야 한다.
    pub malformed: bool,
}

/// user/developer/toolResult 메시지의 블록.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum UserContentBlock {
    #[serde(rename = "text")]
    Text(TextContent),
    #[serde(rename = "image")]
    Image(ImageContent),
}

impl UserContentBlock {
    pub fn text(s: impl Into<String>) -> Self {
        Self::Text(TextContent { text: s.into(), text_signature: None })
    }
}

/// `string | (Text|Image)[]`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UserContent {
    Text(String),
    Blocks(Vec<UserContentBlock>),
}

impl UserContent {
    /// 텍스트 블록만 이어 붙인 문자열.
    pub fn joined_text(&self) -> String {
        match self {
            Self::Text(s) => s.clone(),
            Self::Blocks(b) => b
                .iter()
                .filter_map(|x| if let UserContentBlock::Text(t) = x { Some(t.text.as_str()) } else { None })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum AssistantContent {
    #[serde(rename = "text")]
    Text(TextContent),
    #[serde(rename = "thinking")]
    Thinking(ThinkingContent),
    #[serde(rename = "redactedThinking")]
    RedactedThinking { data: String },
    #[serde(rename = "toolCall")]
    ToolCall(ToolCall),
}

/// JS `JSON.stringify`처럼 정수값 실수는 소수점 없이 쓴다(`0`이지 `0.0`이 아니다).
pub fn serialize_js_number<S: serde::Serializer>(v: &f64, s: S) -> Result<S::Ok, S::Error> {
    if v.is_finite() && v.fract() == 0.0 && v.abs() < 9_007_199_254_740_992.0 {
        s.serialize_i64(*v as i64)
    } else {
        s.serialize_f64(*v)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Cost {
    #[serde(serialize_with = "serialize_js_number")]
    pub input: f64,
    #[serde(serialize_with = "serialize_js_number")]
    pub output: f64,
    #[serde(serialize_with = "serialize_js_number")]
    pub cache_read: f64,
    #[serde(serialize_with = "serialize_js_number")]
    pub cache_write: f64,
    #[serde(serialize_with = "serialize_js_number")]
    pub total: f64,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub total_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    pub cost: Cost,
    /// 원본 `Usage.cttl`: 캐시 쓰기 TTL별 내역(Anthropic만). 보고된 0보다 큰 값만 담는다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cttl: Option<CacheTtl>,
    /// 원본 `Usage.server`: 이 턴의 서버 측 도구 호출 수(Anthropic `server_tool_use`). 토큰이 아니라 요청 수다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<ServerToolUse>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CacheTtl {
    #[serde(rename = "ephemeral5m", default, skip_serializing_if = "Option::is_none")]
    pub ephemeral_5m: Option<u64>,
    #[serde(rename = "ephemeral1h", default, skip_serializing_if = "Option::is_none")]
    pub ephemeral_1h: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerToolUse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_search: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_fetch: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StopReason {
    #[serde(rename = "stop")]
    Stop,
    #[serde(rename = "length")]
    Length,
    #[serde(rename = "toolUse")]
    ToolUse,
    #[serde(rename = "error")]
    Error,
    #[serde(rename = "aborted")]
    Aborted,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserMessage {
    pub content: UserContent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synthetic: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<String>,
    pub timestamp: u64,
    /// 원본 `role: "custom"` 메시지의 표지. 모델에는 사용자 메시지로 가지만(원본 `convertToLlm`), 이벤트·세션에서는
    /// `customType`·`display`·`details`를 가진 custom 메시지로 보인다. 직렬화에는 `custom` 키로 실려 이벤트를 내는 쪽이 바꿔 쓴다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom: Option<Box<CustomMeta>>,
    /// 원본 `providerPayload`: 다음 요청에 그대로 되돌려 보낼 프로바이더 원시 항목 꾸러미
    /// (`openaiResponsesHistory` — 원격 압축의 `preserveData.openaiRemoteCompaction`이 만든다).
    /// 원본처럼 LLM 변환(`convertToLlm`)에서만 붙으며 세션 엔트리에는 적지 않는다.
    #[serde(rename = "providerPayload", default, skip_serializing_if = "Option::is_none")]
    pub provider_payload: Option<Value>,
}

/// [`UserMessage::custom`]의 내용.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomMeta {
    pub custom_type: String,
    pub display: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeveloperMessage {
    pub content: UserContent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<String>,
    pub timestamp: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantMessage {
    pub content: Vec<AssistantContent>,
    pub api: String,
    pub provider: String,
    pub model: String,
    pub usage: Usage,
    pub stop_reason: StopReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft: Option<u64>,
    /// 이 응답을 만든 요청에 쓰인 저장 자격증명 행 ID(원본 `AssistantMessage.credentialId`, #8100).
    /// 불투명한 비비밀 정수 ID만 저장하며 외부·환경변수 키일 때는 생략된다.
    #[serde(rename = "credentialId", default, skip_serializing_if = "Option::is_none")]
    pub credential_id: Option<i64>,
    pub timestamp: u64,
    /// 원본 `thinkingPrefixInvalidated`(#8258): 압축 요약으로 앞 이력이 바뀌어 서명이 무효화된 유지 턴 표지.
    /// 영구 저장되지 않으며 복제 시 그대로 따라간다.
    #[serde(skip)]
    pub thinking_prefix_invalidated: bool,
    /// 이 구현이 모르는 원본 필드(providerPayload 등)를 잃지 않고 왕복시킨다.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl AssistantMessage {
    pub fn empty(api: &str, provider: &str, model: &str) -> Self {
        Self {
            content: Vec::new(),
            api: api.into(),
            provider: provider.into(),
            model: model.into(),
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            response_id: None,
            error_message: None,
            error_code: None,
            error_status: None,
            duration: None,
            ttft: None,
            credential_id: None,
            timestamp: now_ms(),
            thinking_prefix_invalidated: false,
            extra: Default::default(),
        }
    }
    /// 원본 `markThinkingPrefixInvalidated`: 이 어시스턴트 메시지의 서명된 사고가 앞 대화 압축으로 무효화됐음을 표시한다.
    pub fn mark_thinking_prefix_invalidated(&mut self) {
        self.thinking_prefix_invalidated = true;
    }
    /// 원본 `isThinkingPrefixInvalidated`.
    pub fn is_thinking_prefix_invalidated(&self) -> bool {
        self.thinking_prefix_invalidated
    }
    pub fn tool_calls(&self) -> impl Iterator<Item = &ToolCall> {
        self.content.iter().filter_map(|c| if let AssistantContent::ToolCall(t) = c { Some(t) } else { None })
    }
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|c| if let AssistantContent::Text(t) = c { Some(t.text.as_str()) } else { None })
            .collect::<Vec<_>>()
            .join("")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResultMessage {
    pub tool_call_id: String,
    pub tool_name: String,
    pub content: Vec<UserContentBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    pub is_error: bool,
    pub timestamp: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role")]
pub enum Message {
    #[serde(rename = "user")]
    User(UserMessage),
    #[serde(rename = "developer")]
    Developer(DeveloperMessage),
    #[serde(rename = "assistant")]
    Assistant(AssistantMessage),
    #[serde(rename = "toolResult")]
    ToolResult(ToolResultMessage),
}

impl Message {
    pub fn user_text(s: impl Into<String>) -> Self {
        Self::User(UserMessage { provider_payload: None, content: UserContent::Text(s.into()), synthetic: None, custom: None, attribution: None, timestamp: now_ms() })
    }
    pub fn role(&self) -> &'static str {
        match self {
            Self::User(_) => "user",
            Self::Developer(_) => "developer",
            Self::Assistant(_) => "assistant",
            Self::ToolResult(_) => "toolResult",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_matches_original_wire_format() {
        // recon/02 §1.3, §3.5의 원본 직렬화 예시.
        let line = r#"{"role":"assistant","content":[{"type":"text","text":""},{"type":"toolCall","id":"toolu_01A","name":"read","arguments":{"path":"a.ts"}}],"api":"anthropic-messages","provider":"anthropic","model":"m","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},"stopReason":"error","errorMessage":"Agent run failed.","errorCode":"agent_failed","errorStatus":500,"timestamp":0,"providerPayload":{"k":1}}"#;
        let m: Message = serde_json::from_str(line).unwrap();
        let Message::Assistant(a) = &m else { panic!("assistant 아님") };
        assert_eq!(a.stop_reason, StopReason::Error);
        assert_eq!(a.tool_calls().next().unwrap().arguments["path"], "a.ts");
        assert_eq!(a.extra["providerPayload"]["k"], 1, "모르는 필드를 보존해야 한다");
        let back: Value = serde_json::to_value(&m).unwrap();
        let orig: Value = serde_json::from_str(line).unwrap();
        assert_eq!(back, orig);
    }

    #[test]
    fn user_content_string_or_blocks() {
        let a: Message = serde_json::from_str(r#"{"role":"user","content":"hi","timestamp":1}"#).unwrap();
        let b: Message =
            serde_json::from_str(r#"{"role":"user","content":[{"type":"text","text":"hi"},{"type":"image","data":"AA==","mimeType":"image/png"}],"timestamp":1}"#)
                .unwrap();
        let (Message::User(a), Message::User(b)) = (a, b) else { panic!() };
        assert_eq!(a.content.joined_text(), "hi");
        assert_eq!(b.content.joined_text(), "hi");
        let t: Message = serde_json::from_str(
            r#"{"role":"toolResult","toolCallId":"c1","toolName":"read","content":[{"type":"text","text":"x"}],"isError":false,"timestamp":2}"#,
        )
        .unwrap();
        assert_eq!(t.role(), "toolResult");
    }

    #[test]
    fn credential_id_and_ephemeral_marks_serialization() {
        let mut msg = AssistantMessage::empty("anthropic-messages", "anthropic", "claude-fable-5-2");
        msg.credential_id = Some(42);
        msg.mark_thinking_prefix_invalidated();
        msg.content.push(AssistantContent::ToolCall(ToolCall {
            id: "tc1".into(),
            name: "read".into(),
            arguments: serde_json::json!({}),
            provider_resolved: true,
            ..Default::default()
        }));

        let v = serde_json::to_value(&msg).unwrap();
        assert_eq!(v["credentialId"], 42);
        assert!(v.get("thinkingPrefixInvalidated").is_none());
        assert!(v.get("thinking_prefix_invalidated").is_none());
        assert!(v["content"][0].get("providerResolved").is_none());
        assert!(v["content"][0].get("provider_resolved").is_none());

        let cloned = msg.clone();
        assert!(cloned.is_thinking_prefix_invalidated());
        assert_eq!(cloned.credential_id, Some(42));
        let AssistantContent::ToolCall(tc) = &cloned.content[0] else { panic!() };
        assert!(tc.provider_resolved);

        let decoded: AssistantMessage = serde_json::from_value(v).unwrap();
        assert_eq!(decoded.credential_id, Some(42));
        assert!(!decoded.is_thinking_prefix_invalidated());
        let AssistantContent::ToolCall(tc_dec) = &decoded.content[0] else { panic!() };
        assert!(!tc_dec.provider_resolved);

        // Omitted when None
        let empty = AssistantMessage::empty("antigravity-acp", "agy", "gemini-4-neon");
        let empty_v = serde_json::to_value(&empty).unwrap();
        assert!(empty_v.get("credentialId").is_none());
    }
}

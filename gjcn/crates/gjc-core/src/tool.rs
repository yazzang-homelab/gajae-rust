use crate::{Cancel, SessionScope, message::UserContentBlock};
use futures::future::BoxFuture;
use serde_json::Value;
use std::{path::PathBuf, sync::Arc};

/// 도구 실행 결과. 원본 `AgentToolResult {content, details?, isError?}`.
#[derive(Debug, Clone, Default)]
pub struct ToolResult {
    pub content: Vec<UserContentBlock>,
    pub details: Option<Value>,
    pub is_error: bool,
    /// 본문 끝에 도구가 직접 붙인 절단 안내(원본의 숨은 속성 `__bodyTruncationFooter`).
    /// 세션 파일에는 남지 않고, 결과 크기 상한(backstop)이 본문 크기를 잴 때 이 꼬리말을 뺀다.
    pub body_truncation_footer: Option<String>,
}

impl ToolResult {
    pub fn text(s: impl Into<String>) -> Self {
        Self { content: vec![UserContentBlock::text(s)], details: None, is_error: false, body_truncation_footer: None }
    }
    pub fn error(s: impl Into<String>) -> Self {
        Self { content: vec![UserContentBlock::text(s)], details: None, is_error: true, body_truncation_footer: None }
    }
    pub fn with_details(mut self, d: Value) -> Self {
        self.details = Some(d);
        self
    }
    pub fn joined_text(&self) -> String {
        self.content
            .iter()
            .filter_map(|c| if let UserContentBlock::Text(t) = c { Some(t.text.as_str()) } else { None })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// 도구가 던지는 오류. 루프가 `isError: true` 결과로 바꾼다.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ToolError(pub String, pub Option<&'static str>);

impl ToolError {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into(), None)
    }

    /// 원본이 `ToolError`가 아닌 다른 클래스(`Error`·`HashlineMismatchError` 등)로 던지는 오류. 이름은 `agent_end.telemetry.errors.byType`에 쓴다.
    pub fn named(name: &'static str, s: impl Into<String>) -> Self {
        Self(s.into(), Some(name))
    }

    /// 던져진 오류의 이름(원본 `error.name`). 이름을 지정하지 않은 도구 오류는 `ToolError`다.
    pub fn name(&self) -> &'static str {
        self.1.unwrap_or("ToolError")
    }
}

/// 동시성 속성. 기본 shared. exclusive 도구는 혼자 실행된다. (recon/02 §3.4)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Concurrency {
    #[default]
    Shared,
    Exclusive,
}

/// 진행 중 부분 결과 콜백.
pub type ToolUpdate = Arc<dyn Fn(ToolResult) + Send + Sync>;

/// 도구 실행 문맥.
#[derive(Clone)]
pub struct ToolContext {
    /// 상대 경로 해석 기준.
    pub cwd: PathBuf,
    /// 세션 산출물(artifact) 디렉터리. 없으면 잘린 출력을 저장하지 않는다.
    pub artifacts_dir: Option<PathBuf>,
    pub cancel: Cancel,
    pub on_update: Option<ToolUpdate>,
    /// 세션 범위 상태(`local://` 루트·계획 모드). 없으면 둘 다 꺼진 것이다.
    pub scope: Option<Arc<SessionScope>>,
    /// 이번 호출을 낸 활성 모델(원본 `session.getActiveModelString()`·`session.model.provider`). bash 정책이 읽는다. 없으면 모델 규율이 꺼진 것이다.
    pub model: Option<ToolModel>,
}

/// 도구 호출 시점의 활성 모델.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolModel {
    /// `공급자/모델 id` 형태의 모델 문자열.
    pub id: String,
    pub provider: String,
}

impl ToolContext {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self { cwd: cwd.into(), artifacts_dir: None, cancel: Cancel::new(), on_update: None, scope: None, model: None }
    }
}

/// 도구 호출이 만들어 낼 소스 한 조각(원본 `matcherEntries`의 `{path, digest}`). TTSR `astCondition`이 실행 전에 구조 검색한다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatcherEntry {
    pub path: String,
    pub digest: String,
}

/// 원본 `RawArgumentValidationResult`(ai/src/types.ts): 스키마 강제 변환 전에 원시 인자를 보는 도구별 계약.
#[derive(Debug, Clone, PartialEq)]
pub enum RawArgumentValidation {
    /// 그대로 스키마 검증으로 넘긴다.
    Passthrough,
    /// 이 값으로 바꿔 스키마 검증한다.
    Accept(Value),
    /// 거절한다. `code`는 원본 `RawArgumentRejectionCode`, 나머지는 `RawArgumentRejectionDetail`.
    Reject { code: &'static str, rejected_keys: Vec<String>, hint: Option<String> },
}

/// 원본 `RAW_ARGUMENT_REJECTION_MESSAGES`(ask·todo_write 몫). 코드 없는 거절(빈 코드)은 고정 안내만 낸다.
fn raw_rejection_correction(code: &str) -> Option<&'static str> {
    Some(match code {
        "ask-question-body-required" => "ask question bodies must contain non-whitespace text; remove empty extra questions",
        "ask-deep-interview-metadata-required" => "active deep-interview questions require structured deepInterview metadata; question prose and workflowGate do not record an answer",
        "ask-deep-interview-single-question-required" => "active deep-interview asks require exactly one question; include metadata on that question, never as an extra question",
        "ask-deep-interview-question-body-required" => "deep-interview question bodies must contain a specific question, not a placeholder",
        "ask-intent-review-requires-positive-round" => "deepInterview.intent_review is post-Round-0 only and requires a positive round",
        "ask-intent-contract-requires-non-empty-authority" => "deepInterview.intent_contract requires non-empty items and confirmation_options",
        "ask-deep-interview-metadata-requires-deep-interview-gate" => "deepInterview metadata cannot be combined with a non-deep-interview workflowGate",
        "ask-round-zero-metadata-requires-full-topology-fields" => "Round 0 review-topology deepInterview metadata requires every topology field; retry once with the named fields instead of re-sending the incomplete object",
        "todo-write-unknown-root-key" => "todo_write root accepts only an ops array of operation entries",
        "todo-write-unknown-op-entry-key" => "todo_write operation entries accept only op, list, task, phase, items, and text keys",
        "todo-write-unknown-op-value" => "todo_write operation entries require a known op value",
        "todo-write-done-drop-requires-target" => "todo_write done and drop entries require a task or phase target",
        "todo-write-unknown-init-entry-key" => "todo_write init list entries accept only phase and items keys",
        _ => return None,
    })
}

/// 원본 `validateToolArguments`의 원시 거절 문구: 고정 안내 뒤에 길이를 자른 키·힌트를 붙인다.
pub fn raw_rejection_message(tool_name: &str, code: &str, rejected_keys: &[String], hint: Option<&str>) -> String {
    const MAX_REJECTED_KEYS: usize = 8;
    const MAX_REJECTED_KEY_LENGTH: usize = 64;
    const MAX_REJECTION_HINT_LENGTH: usize = 200;
    // 원본 `clamp`: UTF-16 길이로 자르고 말줄임표를 붙인다.
    fn clamp(value: &str, limit: usize) -> String {
        let units: Vec<u16> = value.encode_utf16().collect();
        if units.len() > limit { format!("{}…", String::from_utf16_lossy(&units[..limit])) } else { value.to_string() }
    }
    let base = format!("Validation failed for tool \"{tool_name}\": raw arguments rejected before coercion");
    let Some(correction) = raw_rejection_correction(code) else {
        return base;
    };
    let keys: Vec<&String> = rejected_keys.iter().filter(|k| !k.is_empty()).take(MAX_REJECTED_KEYS).collect();
    let hint = hint.filter(|h| !h.is_empty());
    let detail = if keys.is_empty() {
        hint.map(|h| clamp(h, MAX_REJECTION_HINT_LENGTH))
    } else {
        let label = if keys.len() == 1 { "rejected key" } else { "rejected keys" };
        let rendered = keys.iter().map(|k| format!("\"{}\"", clamp(k, MAX_REJECTED_KEY_LENGTH))).collect::<Vec<_>>().join(", ");
        let suffix = hint.map(|h| format!(" ({})", clamp(h, MAX_REJECTION_HINT_LENGTH))).unwrap_or_default();
        Some(format!("{label}: {rendered}{suffix}"))
    };
    match detail {
        Some(d) => format!("{base}; {correction}; {d}"),
        None => format!("{base}; {correction}"),
    }
}

/// 내장 도구 계약. 원본 `AgentTool`.
pub trait AgentTool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    /// 입력 JSON Schema.
    fn parameters(&self) -> Value;
    fn concurrency(&self) -> Concurrency {
        Concurrency::Shared
    }
    /// 원본 `customWireName`: 모델에 노출하는 이름. 내부 이름 `edit`가 `apply_patch`로 보이는 경우처럼 다를 때만 값이 있다.
    fn custom_wire_name(&self) -> Option<&str> {
        None
    }
    /// 원본 `customFormat`: `{"syntax": "lark", "definition": …}`. 있으면 OpenAI Responses에서 자유 형식(custom) 도구가 된다.
    fn custom_format(&self) -> Option<Value> {
        None
    }
    /// 호출의 의도 글(원본 `tool.intent(args)`). `tool_execution_start`의 `intent`로 나간다.
    fn intent(&self, _args: &Value) -> Option<String> {
        None
    }
    /// 원본 `matcherEntries(args)`: 호출이 파일별로 새로 넣는 소스. 없으면(`None`) `matcher_digest`를 쓴다. `cwd`는 도구 세션의 작업 폴더다.
    fn matcher_entries(&self, _args: &Value, _cwd: &std::path::Path) -> Option<Vec<MatcherEntry>> {
        None
    }
    /// 원본 `matcherDigest(args)`: 호출이 새로 넣는 소스 전체(경로를 가리지 않을 때).
    fn matcher_digest(&self, _args: &Value, _cwd: &std::path::Path) -> Option<String> {
        None
    }
    /// 원본 `rawArgumentValidation`: 스키마 검증 전에 원시 인자를 검사한다(기본은 그대로 넘김).
    fn raw_argument_validation(&self, _args: &Value) -> RawArgumentValidation {
        RawArgumentValidation::Passthrough
    }
    /// 원본 `displaySafeEscapedArgFields`: 사용자에게 글로만 보이는 인자 필드(점으로 이은 경로, 배열 첨자 없음).
    /// 이 필드에만 `\uXXXX` 이스케이프가 있으면 재샘플·거절 대신 경고 한 번으로 실행한다.
    fn display_safe_escaped_arg_fields(&self) -> &'static [&'static str] {
        &[]
    }
    /// `args`는 JSON 객체. 실패는 `Err(ToolError)` 또는 `ToolResult { is_error: true }`.
    fn execute<'a>(&'a self, tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>>;
}

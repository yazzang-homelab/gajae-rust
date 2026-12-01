//! Anthropic Messages의 "거절 뒤 요청을 고쳐 다시 보내기". 근거: 원본 `providers/anthropic.ts` 스트림 재시도 고리(3024–3420)와
//! 판정 함수(`isAnthropicStrictGrammarTooLargeError` 480, `isAnthropicThinkingBlockMutationError` 524,
//! `isAnthropicThinkingSignatureInvalidError` 542, `isAnthropicImageUnprocessableError` 560, `isAnthropicMaskedProxyRejection` 644,
//! `isAnthropicCacheBreakpointOverflowError` 733).
//!
//! 첫 토큰 전에 실패하면 차례대로 본다: strict 문법이 너무 큼 → strict를 끄고, 이미지를 못 읽음 → 이미지를 자리표시 글로 바꾸고,
//! 사고 블록 재전송 거절 → 마지막 assistant(또는 전부)의 사고를 빼고, 캐시 표지 초과 → 우리가 다는 표지를 하나씩 줄인다.
//! 고친 상태는 세션 상태(`ProviderSessionState`)에 남아 다음 요청도 같은 모양으로 나간다.
//!
//! CLIProxyAPI(CPA)가 도구 별칭을 되살리지 못해 스트림을 끊으면(`parseCpaToolAliasRestoreFailure`, 상태 없음·5xx) 마지막 사용자 턴에
//! 도구 이름 교정 글을 붙여 한 번만 다시 보내고, 또 거절되면 다시 보내지 않는 오류로 끝낸다.
//!
//! 관리형 폴백(`fallbackManaged`)이면 여기서 다시 보내지 않는다. 사고 재전송 거절과 CPA 교정 글만 다음 시도가 쓰도록 기록한다.
//!
//! 미구현: 거절 진단 덤프의 `anthropicThinkingRepair` 항목.

use crate::anthropic::{
    Repairs, STATE_CACHE_BUDGET, STATE_CPA_STEERING, STATE_IMAGE_REPAIRS, STATE_OMITTED_IMAGES, STATE_STRICT_DISABLED, STATE_THINKING_ATTEMPTS,
    STATE_THINKING_SCOPE, append_cpa_steering, build_request_with, cpa_turn_fingerprint, has_native_thinking_blocks, select_images_to_omit,
};
use crate::common::RequestParts;
use crate::transform::ThinkingRepair;
use gjc_core::{Context, Model, ProviderSessionState, StreamOptions};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

/// 원본 `ANTHROPIC_MAX_THINKING_REPAIRS`.
const MAX_THINKING_REPAIRS: u32 = 1;
/// 원본 `ANTHROPIC_MAX_IMAGE_OMISSION_REPAIRS`.
const MAX_IMAGE_OMISSION_REPAIRS: u32 = 2;

/// 실패를 보고 정한 다음 걸음.
#[derive(Debug)]
pub(crate) enum Step {
    /// 고친 요청으로 다시 보낸다. `reset_retries`면 공급자 재시도 횟수를 새로 센다.
    /// `keep_error`면 이 거절 문구를 다시 보낸 응답의 `errorMessage`로 남긴다(원본 `strictFallbackErrorMessage`).
    Retry { parts: RequestParts, reset_retries: bool, keep_error: bool },
    /// 다시 보내지 않고 이 문구를 앞에 붙인 오류로 끝낸다(원본 `createAnthropicThinkingRepairNoopError`).
    Terminal(String),
    /// 상태 없는 이 문구의 오류로 바꿔 끝낸다(공급자 재시도도 하지 않는다. 원본 `createCpaToolAliasTerminalError`).
    Replace(String),
    /// 이 수리와 상관없는 실패.
    Pass,
}

/// 한 호출(공급자 재시도 고리) 동안의 수리 상태. 원본 `prepareParams`처럼 수리는 쌓인다.
#[derive(Debug)]
pub(crate) struct Recovery {
    pub repairs: Repairs,
    thinking_attempts: u32,
    /// 원본 `thinkingReplayRepairPersistent`: 성공한 뒤에도 사고 수선 범위를 세션에 남기는가.
    thinking_persistent: bool,
    image_repairs: u32,
    /// 원본 `cpaAliasRepairApplied`: 이 호출에서 CPA 교정 재전송을 이미 했는가.
    cpa_applied: bool,
}

fn is_invalid_request_status(status: Option<u16>) -> bool {
    matches!(status, None | Some(400))
}

static INVALID_REQUEST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)invalid_request_error").expect("정규식"));
static THINKING_WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)thinking|redacted_thinking").expect("정규식"));

/// 원본 `isAnthropicStrictGrammarTooLargeError`.
pub(crate) fn is_strict_grammar_too_large(status: Option<u16>, message: &str) -> bool {
    static GRAMMAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)compiled grammar").expect("정규식"));
    static TOO_LARGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)too large").expect("정규식"));
    static SCHEMA: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)schema").expect("정규식"));
    static COMPLEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)too complex").expect("정규식"));
    static COMPIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)compil").expect("정규식"));
    status == Some(400)
        && INVALID_REQUEST.is_match(message)
        && ((GRAMMAR.is_match(message) && TOO_LARGE.is_match(message))
            || (SCHEMA.is_match(message) && COMPLEX.is_match(message) && COMPIL.is_match(message)))
}

/// 원본 `isAnthropicThinkingBlockMutationError`.
pub(crate) fn is_thinking_block_mutation(status: Option<u16>, message: &str) -> bool {
    static LATEST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)latest assistant message").expect("정규식"));
    static MODIFIED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)cannot be modified").expect("정규식"));
    is_invalid_request_status(status)
        && INVALID_REQUEST.is_match(message)
        && THINKING_WORD.is_match(message)
        && LATEST.is_match(message)
        && MODIFIED.is_match(message)
}

/// 원본 `isAnthropicThinkingSignatureInvalidError`.
pub(crate) fn is_thinking_signature_invalid(status: Option<u16>, message: &str) -> bool {
    static SIGNATURE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)invalid\s+`?signature`?").expect("정규식"));
    is_invalid_request_status(status) && INVALID_REQUEST.is_match(message) && THINKING_WORD.is_match(message) && SIGNATURE.is_match(message)
}

/// 원본 `isAnthropicImageUnprocessableError`.
pub(crate) fn is_image_unprocessable(status: Option<u16>, message: &str) -> bool {
    static IMAGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)could not process image").expect("정규식"));
    is_invalid_request_status(status) && INVALID_REQUEST.is_match(message) && IMAGE.is_match(message)
}

/// 원본 `isAnthropicMaskedProxyRejection`: CLIProxyAPI가 거절 본문을 통째로 바꾼 모양.
pub(crate) fn is_masked_proxy_rejection(status: Option<u16>, message: &str) -> bool {
    static API_ERROR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""type"\s*:\s*"api_error""#).expect("정규식"));
    static PROCESSING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)an error occurred while processing").expect("정규식"));
    is_invalid_request_status(status) && !INVALID_REQUEST.is_match(message) && API_ERROR.is_match(message) && PROCESSING.is_match(message)
}

/// 원본 `isAnthropicCacheBreakpointOverflowError`.
pub(crate) fn is_cache_breakpoint_overflow(status: Option<u16>, message: &str) -> bool {
    static CACHE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)cache_control").expect("정규식"));
    static LIMIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)maximum of \d+ blocks|at most \d+ blocks").expect("정규식"));
    is_invalid_request_status(status) && INVALID_REQUEST.is_match(message) && CACHE.is_match(message) && LIMIT.is_match(message)
}

/// 원본 `CpaToolAliasRestoreFailure`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CpaFailure {
    pub alias: String,
    pub base: Option<String>,
}

/// 원본 `parseCpaToolAliasRestoreFailure`: 상태 없는 SSE 오류나 5xx만 본다.
pub(crate) fn parse_cpa_failure(status: Option<u16>, message: &str) -> Option<CpaFailure> {
    static RESTORE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)cannot restore Claude OAuth MCP tool alias \\?"([^"\\]+)\\?": no unique request-local match"#).expect("정규식")
    });
    static BASE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^mcp__[^_]+__[a-z0-9]{8,16}_(.+)$").expect("정규식"));
    if status.is_some_and(|s| s < 500) {
        return None;
    }
    let alias = RESTORE.captures(message)?.get(1)?.as_str().to_string();
    let base = BASE.captures(&alias).and_then(|c| c.get(1)).map(|m| m.as_str().to_string());
    Some(CpaFailure { alias, base })
}

/// 원본 `resolveCpaCallableToolName`: 요청 도구 중 별칭의 바탕 이름과 정확히 하나만 같은 이름.
fn cpa_callable_name(body: &Value, failure: &CpaFailure) -> Option<String> {
    let base = failure.base.as_deref()?;
    let tools = body.get("tools").and_then(Value::as_array)?;
    let mut found = tools.iter().filter(|t| t.get("name").and_then(Value::as_str) == Some(base));
    let first = found.next()?;
    found.next().is_none().then(|| first.get("name").and_then(Value::as_str).unwrap_or(base).to_string())
}

/// 원본 `buildCpaToolAliasSteering`.
fn cpa_steering(failure: &CpaFailure, callable: Option<&str>) -> String {
    let rejected = format!(
        "Your previous tool call \"{}\" was rejected by the Claude OAuth proxy: the tool name is not callable in this request.",
        failure.alias
    );
    match callable {
        Some(name) => format!(
            "{rejected} The callable tool is \"{name}\". Call it by exactly that name; do not construct or reconstruct prefixed or aliased tool names."
        ),
        None => format!("{rejected} If you need this capability, call `search_tool_bm25` to discover and activate the matching tool, then retry."),
    }
}

/// 원본 `createCpaToolAliasTerminalError`.
fn cpa_terminal(failure: &CpaFailure, callable: Option<&str>) -> String {
    let base = format!(
        "Claude OAuth proxy rejected tool call \"{}\": the proxy cannot restore the Claude OAuth MCP tool alias (no unique request-local match), and the corrective retry was rejected again.",
        failure.alias
    );
    let guidance = match callable {
        Some(name) => format!(" The callable tool name is \"{name}\"; call it by exactly that name."),
        None => " No unique callable tool name could be determined; discover the correct tool name before retrying.".to_string(),
    };
    format!("{base}{guidance} The turn was not re-sent.")
}

/// 원본 `hasStrictAnthropicTools`.
fn has_strict_tools(body: &Value) -> bool {
    body.get("tools").and_then(Value::as_array).is_some_and(|t| t.iter().any(|t| t.get("strict") == Some(&Value::Bool(true))))
}

/// 원본 `fingerprintAnthropicPayload`: `{...params, stream: true}` 직렬화의 sha256과 바이트 수.
fn fingerprint(body: &Value) -> (String, usize) {
    use sha2::Digest;
    let mut b = body.clone();
    if let Some(o) = b.as_object_mut() {
        o.insert("stream".into(), Value::Bool(true));
    }
    let text = serde_json::to_string(&b).unwrap_or_default();
    (sha2::Sha256::digest(text.as_bytes()).iter().map(|x| format!("{x:02x}")).collect(), text.len())
}

fn native_thinking_count(content: Option<&Value>) -> usize {
    content
        .and_then(Value::as_array)
        .map_or(0, |a| a.iter().filter(|b| matches!(b.get("type").and_then(Value::as_str), Some("thinking" | "redacted_thinking"))).count())
}

/// 원본 `describeAnthropicOutgoingPath`.
fn describe_outgoing_path(message: &str, body: &Value) -> String {
    static CITED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)messages\.(\d+)\.content\.(\d+)").expect("정규식"));
    let messages: &[Value] = body.get("messages").and_then(Value::as_array).map_or(&[], Vec::as_slice);
    let latest_index = messages.iter().rposition(|m| m.get("role").and_then(Value::as_str) == Some("assistant"));
    let latest_description = match latest_index {
        None => "GJC's outgoing request has no assistant message".to_string(),
        Some(i) => format!(
            "GJC's latest outgoing assistant message is messages[{i}] with {} native thinking block(s)",
            native_thinking_count(messages[i].get("content"))
        ),
    };
    let Some(c) = CITED.captures(message) else {
        return format!("{latest_description}; the rejection did not contain a messages.N.content.M path");
    };
    let (mi, ci) = (&c[1], &c[2]);
    let Some(outgoing) = mi.parse::<usize>().ok().and_then(|i| messages.get(i)) else {
        return format!(
            "Anthropic cited messages.{mi}.content.{ci}, but GJC's outgoing request has only {} messages; {latest_description}",
            messages.len()
        );
    };
    let blocks = outgoing.get("content").and_then(Value::as_array).map_or(1, Vec::len);
    let role = outgoing.get("role").and_then(Value::as_str).unwrap_or("undefined");
    format!("Anthropic cited messages.{mi}.content.{ci}, but GJC's outgoing messages[{mi}] has role={role} and {blocks} content block(s); {latest_description}")
}

/// 원본 `createAnthropicThinkingRepairNoopError`의 앞 문구(뒤에 원래 오류 문구가 줄을 바꿔 붙는다).
fn noop_message(message: &str, body: &Value, rejected: &(String, usize)) -> String {
    format!(
        "Anthropic thinking-replay repair was not sent because both latest-assistant and all-assistant transforms produced the same {}-byte payload (sha256={}). {}. GJC did not resend the rejected body and did not change thinking mode.",
        rejected.1,
        rejected.0,
        describe_outgoing_path(message, body)
    )
}

fn scope_name(scope: ThinkingRepair) -> Option<&'static str> {
    match scope {
        ThinkingRepair::None => None,
        ThinkingRepair::Latest => Some("latest"),
        ThinkingRepair::All => Some("all"),
    }
}

impl Recovery {
    pub(crate) fn load(model: &Model, context: &Context, options: &StreamOptions) -> Self {
        let state = options.provider_state.as_ref();
        let repairs = Repairs::load(model, context, state);
        let thinking_persistent = repairs.thinking != ThinkingRepair::None;
        Recovery {
            repairs,
            thinking_attempts: state.and_then(|s| s.value(STATE_THINKING_ATTEMPTS)).and_then(|v| v.parse().ok()).unwrap_or(0),
            thinking_persistent,
            image_repairs: state.and_then(|s| s.value(STATE_IMAGE_REPAIRS)).and_then(|v| v.parse().ok()).unwrap_or(0),
            cpa_applied: false,
        }
    }

    pub(crate) fn build(&self, model: &Model, context: &Context, options: &StreamOptions) -> RequestParts {
        build_request_with(model, context, options, &self.repairs)
    }

    /// 원본 fast 모드 거절 갈래: 이 호출의 재구성에서도 `speed`를 뺀다(세션 표시는 부르는 쪽이 남긴다).
    pub(crate) fn drop_fast_mode(&mut self) {
        self.repairs.drop_fast = true;
    }

    /// 첫 토큰 전 실패(`status`가 없으면 SSE `error` 이벤트)를 보고 다음 걸음을 정한다. `body`는 거절된 요청 본문이다.
    /// 관리형 폴백 시도(`options.fallback_managed`)면 수리를 기록만 하고 다시 보내지 않는다.
    pub(crate) fn on_failure(&mut self, model: &Model, context: &Context, options: &StreamOptions, body: &Value, status: Option<u16>, message: &str) -> Step {
        let managed = options.fallback_managed;
        let state = options.provider_state.as_ref();
        if !managed && !self.repairs.disable_strict && has_strict_tools(body) && is_strict_grammar_too_large(status, message) {
            if let Some(s) = state {
                s.set_value(STATE_STRICT_DISABLED, Some("1"));
            }
            self.repairs.disable_strict = true;
            return Step::Retry { parts: self.build(model, context, options), reset_retries: true, keep_error: true };
        }
        // 이미지는 관리형이어도 기록한다(다음 시도가 그 이미지를 빼고 만든다).
        if self.image_repairs < MAX_IMAGE_OMISSION_REPAIRS && is_image_unprocessable(status, message) {
            let digests = select_images_to_omit(body, &self.repairs.omitted_images, self.image_repairs > 0);
            if !digests.is_empty() {
                for d in &digests {
                    self.repairs.omitted_images.insert(d.clone());
                    if let Some(s) = state {
                        s.add_value(STATE_OMITTED_IMAGES, d);
                    }
                }
                self.image_repairs += 1;
                if let Some(s) = state {
                    s.set_value(STATE_IMAGE_REPAIRS, Some(&self.image_repairs.to_string()));
                }
                if !managed {
                    return Step::Retry { parts: self.build(model, context, options), reset_retries: false, keep_error: false };
                }
            }
        }
        let signature_invalid = is_thinking_signature_invalid(status, message);
        let immutable = is_thinking_block_mutation(status, message);
        let masked = is_masked_proxy_rejection(status, message);
        let has_native = body.get("messages").and_then(Value::as_array).is_some_and(|m| has_native_thinking_blocks(m));
        if !managed
            && self.repairs.thinking == ThinkingRepair::None
            && self.thinking_attempts < MAX_THINKING_REPAIRS
            && (signature_invalid || immutable || (masked && has_native))
        {
            let rejected = fingerprint(body);
            let scopes: &[ThinkingRepair] = if signature_invalid { &[ThinkingRepair::All] } else { &[ThinkingRepair::Latest, ThinkingRepair::All] };
            let mut candidate: Option<(ThinkingRepair, RequestParts)> = None;
            for &scope in scopes {
                let trial = Repairs { thinking: scope, ..self.repairs.clone() };
                let parts = build_request_with(model, context, options, &trial);
                if fingerprint(&parts.body) != rejected {
                    candidate = Some((scope, parts));
                    break;
                }
            }
            let Some((scope, parts)) = candidate else {
                return Step::Terminal(noop_message(message, body, &rejected));
            };
            self.thinking_attempts += 1;
            self.repairs.thinking = scope;
            // 가려진 프록시 거절은 원인을 모르므로 이번 스트림에서만 고친다.
            if !masked {
                self.thinking_persistent = true;
            }
            if let Some(s) = state {
                s.set_value(STATE_THINKING_ATTEMPTS, Some(&self.thinking_attempts.to_string()));
                if !masked {
                    s.set_value(STATE_THINKING_SCOPE, scope_name(scope));
                }
            }
            // 원본: 계속 거절되는 수선이 예산을 새로 받지 않도록 공급자 재시도 횟수는 그대로 둔다.
            return Step::Retry { parts, reset_retries: false, keep_error: false };
        }
        // 관리형: 다시 보내지 않고 다음 시도가 모두 고친 요청을 만들도록 세션에 적는다.
        if managed
            && let Some(s) = state
            && s.value(STATE_THINKING_SCOPE).as_deref() != Some("all")
            && (signature_invalid || immutable)
            && has_native
        {
            let rejected = fingerprint(body);
            let trial = Repairs { thinking: ThinkingRepair::All, ..self.repairs.clone() };
            let parts = build_request_with(model, context, options, &trial);
            if fingerprint(&parts.body) == rejected {
                return Step::Terminal(noop_message(message, body, &rejected));
            }
            s.set_value(STATE_THINKING_SCOPE, Some("all"));
        }
        if !managed && self.repairs.cache_budget > 0 && is_cache_breakpoint_overflow(status, message) {
            self.repairs.cache_budget = if self.repairs.cache_budget == 2 { 1 } else { 0 };
            if let Some(s) = state {
                s.set_value(STATE_CACHE_BUDGET, Some(&self.repairs.cache_budget.to_string()));
            }
            return Step::Retry { parts: self.build(model, context, options), reset_retries: true, keep_error: false };
        }
        if let Some(failure) = parse_cpa_failure(status, message) {
            let callable = cpa_callable_name(body, &failure);
            if managed {
                // 관리형: 다시 보내지 않는다. 같은 턴에 이미 교정 글을 실은 시도가 또 거절되면 끝낸다.
                let Some(s) = state else { return Step::Pass };
                let turn = cpa_turn_fingerprint(context);
                if s.value(STATE_CPA_STEERING).is_some_and(|v| v.split_once('\n').is_some_and(|(t, _)| t == turn)) {
                    return Step::Replace(cpa_terminal(&failure, callable.as_deref()));
                }
                s.set_value(STATE_CPA_STEERING, Some(&format!("{turn}\n{}", cpa_steering(&failure, callable.as_deref()))));
                return Step::Pass;
            }
            if self.cpa_applied {
                return Step::Replace(cpa_terminal(&failure, callable.as_deref()));
            }
            self.cpa_applied = true;
            let mut parts = self.build(model, context, options);
            append_cpa_steering(&mut parts.body, &cpa_steering(&failure, callable.as_deref()));
            // 원본: 교정 재전송은 한 번뿐이고 공급자 재시도 횟수는 그대로 둔다.
            return Step::Retry { parts, reset_retries: false, keep_error: false };
        }
        Step::Pass
    }

    /// 스트림이 끝까지 왔을 때(원본 성공 갈래 2994–3021): 추측한 사고 수선은 풀고, 이미지 수리 예산을 다시 채운다.
    pub(crate) fn on_success(&self, state: Option<&ProviderSessionState>) {
        let Some(s) = state else { return };
        if !self.thinking_persistent && (self.repairs.thinking != ThinkingRepair::None || self.thinking_attempts > 0) {
            s.set_value(STATE_THINKING_SCOPE, None);
            s.set_value(STATE_THINKING_ATTEMPTS, None);
        }
        if self.image_repairs > 0 {
            s.set_value(STATE_IMAGE_REPAIRS, None);
        }
        // 원본: 어느 스트림이든 끝까지 오면 기록한 CPA 교정 글은 쓰인 것이다.
        s.set_value(STATE_CPA_STEERING, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 거절_판정() {
        let sig = r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.1.content.0: Invalid `signature` in `thinking` block"}}"#;
        assert!(is_thinking_signature_invalid(Some(400), sig) && is_thinking_signature_invalid(None, sig));
        assert!(!is_thinking_signature_invalid(Some(500), sig));
        let immut = r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.3.content.1: `thinking` or `redacted_thinking` blocks in the latest assistant message cannot be modified. These blocks must remain as they were in the original response."}}"#;
        assert!(is_thinking_block_mutation(Some(400), immut) && !is_thinking_signature_invalid(Some(400), immut));
        let masked = r#"{"type":"error","error":{"type":"api_error","message":"An error occurred while processing the request."}}"#;
        assert!(is_masked_proxy_rejection(None, masked) && !is_masked_proxy_rejection(Some(500), masked));
        assert!(is_image_unprocessable(Some(400), r#"{"error":{"type":"invalid_request_error","message":"Could not process image"}}"#));
        assert!(is_cache_breakpoint_overflow(Some(400), r#"{"error":{"type":"invalid_request_error","message":"A maximum of 4 blocks with cache_control may be provided. Found 5."}}"#));
        assert!(is_strict_grammar_too_large(Some(400), r#"{"error":{"type":"invalid_request_error","message":"The compiled grammar is too large"}}"#));
        assert!(!is_strict_grammar_too_large(None, r#"{"error":{"type":"invalid_request_error","message":"The compiled grammar is too large"}}"#));
    }

    #[test]
    fn 나간_경로_설명() {
        let body = serde_json::json!({"messages": [{"role": "user", "content": "u"}, {"role": "assistant", "content": [{"type": "thinking", "thinking": "a", "signature": "s"}, {"type": "text", "text": "b"}]}]});
        assert_eq!(
            describe_outgoing_path("messages.1.content.0: Invalid `signature`", &body),
            "Anthropic cited messages.1.content.0, but GJC's outgoing messages[1] has role=assistant and 2 content block(s); GJC's latest outgoing assistant message is messages[1] with 1 native thinking block(s)"
        );
        assert!(describe_outgoing_path("x", &body).ends_with("the rejection did not contain a messages.N.content.M path"));
        assert!(describe_outgoing_path("messages.9.content.0", &body).contains("has only 2 messages"));
    }

    #[test]
    fn cpa_별칭_복원_실패는_상태_없거나_5xx만_잡고_바탕_이름을_뽑는다() {
        let msg = r#"upstream: cannot restore Claude OAuth MCP tool alias \"mcp__gjc__yw7zaf6emg3l_todo_write\": no unique request-local match"#;
        let got = parse_cpa_failure(None, msg).expect("상태 없음");
        assert_eq!(got, CpaFailure { alias: "mcp__gjc__yw7zaf6emg3l_todo_write".into(), base: Some("todo_write".into()) });
        assert!(parse_cpa_failure(Some(502), msg).is_some());
        assert!(parse_cpa_failure(Some(400), msg).is_none());
        // 모양이 어긋난 별칭은 바탕 이름 없이 둔다(이름을 지어내지 않는다).
        let odd = parse_cpa_failure(None, r#"cannot restore Claude OAuth MCP tool alias "weird": no unique request-local match"#).expect("잡힘");
        assert_eq!(odd.base, None);
        assert!(parse_cpa_failure(None, "no unique request-local match").is_none());
    }

    #[test]
    fn cpa_호출_이름은_정확히_하나일_때만_쓰고_문구는_원본과_같다() {
        let failure = CpaFailure { alias: "mcp__gjc__abcdefgh_read".into(), base: Some("read".into()) };
        let one = serde_json::json!({"tools": [{"name": "read"}, {"name": "write"}]});
        let two = serde_json::json!({"tools": [{"name": "read"}, {"name": "read"}]});
        assert_eq!(cpa_callable_name(&one, &failure).as_deref(), Some("read"));
        assert_eq!(cpa_callable_name(&two, &failure), None);
        assert_eq!(cpa_callable_name(&serde_json::json!({}), &failure), None);
        assert_eq!(
            cpa_steering(&failure, Some("read")),
            "Your previous tool call \"mcp__gjc__abcdefgh_read\" was rejected by the Claude OAuth proxy: the tool name is not callable in this request. The callable tool is \"read\". Call it by exactly that name; do not construct or reconstruct prefixed or aliased tool names."
        );
        assert!(cpa_steering(&failure, None).ends_with("call `search_tool_bm25` to discover and activate the matching tool, then retry."));
        assert!(cpa_terminal(&failure, None).ends_with(
            "No unique callable tool name could be determined; discover the correct tool name before retrying. The turn was not re-sent."
        ));
        assert!(cpa_terminal(&failure, Some("read")).contains("The callable tool name is \"read\"; call it by exactly that name. The turn"));
    }
}

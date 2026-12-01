//! OpenAI Responses 요청의 보조 변환: 원본 출력 항목 재생(`providerPayload`), 예약 제어 토큰 중화,
//! 도구 스키마 손질, 세션 헤더 판정.
//!
//! 원본: `packages/ai/src/utils.ts`(`sanitizeOpenAIResponsesHistoryItemsForReplay`, `neutralizeReservedControlTokens`,
//! `createOpenAIResponsesHistoryPayload`, `getOpenAIResponsesHistoryPayload`), `utils/schema/normalize.ts`
//! (`sanitizeSchemaForOpenAIResponses`), `providers/openai-responses.ts`(`shouldSendOpenAIResponsesSessionHeaders`),
//! `types.ts`(`KNOWN_PROVIDERS`).
//!
//! 원본과 다른 점:
//! - 객체가 아닌 이력 항목은 재생에서 뺀다(원본은 빈 객체로 보낸다. 프로바이더가 그런 항목을 낸 사례는 확인하지 못했다).
//! - 문자열의 짝 없는 서러게이트 정리(`toWellFormed`)는 없다. Rust 문자열에는 그런 값이 들어올 수 없다.
//! - 캐시 보존 설정(`cacheRetention`)이 없어 세션 헤더 판정은 기본값 `short`로만 한다.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::LazyLock;

use gjc_core::Model;
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::common::{compat_bool, short_hash};

/// 원본 `KNOWN_PROVIDERS`(`types.ts:140`). 이 이름의 프로바이더에는 릴레이용 세션 헤더를 붙이지 않는다.
const KNOWN_PROVIDERS: [&str; 63] = [
    "alibaba-token-plan",
    "amazon-bedrock",
    "kiro",
    "azure-openai",
    "anthropic",
    "google",
    "google-gemini-cli",
    "google-antigravity",
    "google-vertex",
    "openai",
    "openai-codex",
    "opencodex",
    "kimi-code",
    "minimax-code",
    "minimax-code-cn",
    "github-copilot",
    "fireworks",
    "firepass",
    "fugu",
    "gitlab-duo",
    "cursor",
    "devin",
    "jetbrains-junie",
    "deepseek",
    "deepinfra",
    "xai",
    "groq",
    "cerebras",
    "openrouter",
    "kilo",
    "vercel-ai-gateway",
    "zai",
    "glm-zcode",
    "mistral",
    "minimax",
    "opencode-go",
    "commandcode-goat",
    "opencode-zen",
    "opengateway",
    "bizrouter",
    "mara",
    "synthetic",
    "cloudflare-ai-gateway",
    "huggingface",
    "litellm",
    "moonshot",
    "nvidia",
    "nanogpt",
    "ollama",
    "ollama-cloud",
    "qianfan",
    "qwen-portal",
    "sglang",
    "together",
    "venice",
    "vllm",
    "xiaomi",
    "xiaomi-token-plan-sgp",
    "xiaomi-token-plan-ams",
    "xiaomi-token-plan-cn",
    "zenmux",
    "lm-studio",
    "omlx",
];

pub fn is_known_provider(provider: &str) -> bool {
    KNOWN_PROVIDERS.contains(&provider)
}

// ─── 예약 제어 토큰 ─────────────────────────────────────────────────────────

/// 원본 `RESERVED_CONTROL_TOKEN_RE`. 원본은 `<|` 뒤를 미리 보기만 한다. 여기서는 뒤까지 잡고 그대로 되돌려 쓴다
/// (잡힌 부분에는 `<`가 들어갈 수 없어 결과가 같다).
static RESERVED_CONTROL_TOKEN: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"<\|((?:[A-Za-z0-9_]+|(?:system|developer|user|assistant|tool)[ \t]+to=[^\s<>|]+)\|>)").ok());

/// 새어 나온 Harmony 제어 토큰(`<|channel|>` 등)의 `<` 뒤에 폭 없는 공백을 넣어 토큰으로 읽히지 않게 한다.
/// 이런 글이 이력에 남으면 프로바이더가 이후 요청을 모두 `invalid_prompt`로 거절한다(원본 `utils.ts:141-170`).
pub(crate) fn neutralize_reserved_control_tokens(text: &str) -> Cow<'_, str> {
    if !text.contains("<|") {
        return Cow::Borrowed(text);
    }
    match RESERVED_CONTROL_TOKEN.as_ref() {
        Some(re) => re.replace_all(text, "<\u{200b}|$1"),
        None => Cow::Borrowed(text),
    }
}

/// 값 안의 모든 문자열을 중화한다(객체의 열쇠는 그대로). 원본 `deepNeutralizeReservedControlTokens`.
pub(crate) fn deep_neutralize(value: &mut Value) {
    match value {
        Value::String(s) => {
            if let Cow::Owned(fixed) = neutralize_reserved_control_tokens(s) {
                *s = fixed;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(deep_neutralize),
        Value::Object(map) => map.values_mut().for_each(deep_neutralize),
        _ => {}
    }
}

// ─── 원본 출력 항목 재생 ────────────────────────────────────────────────────

/// 응답의 출력 항목을 메시지에 실어 두는 꾸러미(원본 `createOpenAIResponsesHistoryPayload`, 늘 증분 `dt: true`).
pub(crate) fn history_payload(provider: &str, items: Vec<Value>) -> Value {
    json!({"type": "openaiResponsesHistory", "provider": provider, "dt": true, "items": items})
}

/// 메시지의 `providerPayload`에서 재생할 항목과 증분 여부를 꺼낸다(원본 `getOpenAIResponsesHistoryPayload`).
/// 꾸러미의 프로바이더(없으면 메시지의 프로바이더)가 지금 프로바이더와 같을 때만 쓴다.
pub(crate) fn history_items<'a>(extra: &'a Map<String, Value>, current_provider: &str, fallback_provider: &str) -> Option<(&'a [Value], bool)> {
    history_items_of(extra.get("providerPayload")?, current_provider, fallback_provider)
}

/// `providerPayload` 값 하나로 재생할 항목과 증분 여부를 꺼낸다([`history_items`]의 값 부분).
/// `fallback_provider`가 빈 문자열이면 꾸러미에 `provider`가 없을 때 쓰지 않는다(원본은 `undefined`로 둔다).
pub(crate) fn history_items_of<'a>(payload: &'a Value, current_provider: &str, fallback_provider: &str) -> Option<(&'a [Value], bool)> {
    if payload.get("type").and_then(Value::as_str) != Some("openaiResponsesHistory") {
        return None;
    }
    let items = payload.get("items")?.as_array()?;
    // 원본 `providerPayload.provider ?? fallbackProvider`: 문자열이 아닌 값은 같을 수 없으니 쓰지 않는다.
    let provider = match payload.get("provider") {
        None | Some(Value::Null) => fallback_provider,
        Some(Value::String(p)) => p.as_str(),
        Some(_) => return None,
    };
    if provider.is_empty() || provider != current_provider {
        return None;
    }
    // JS의 참 판정: `dt`가 참인 값일 때만 증분이다.
    let incremental = match payload.get("dt") {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
        Some(Value::Null) | None => false,
    };
    Some((items.as_slice(), incremental))
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// 원본 `truncateResponseItemId(value, getIdPrefix(value, "call"))`: 64자를 넘는 id만 `<접두>_<해시>`로 바꾼다.
/// 해시는 원본 `Bun.hash`와 같은 wyhash다(`common::short_hash`).
fn truncate_call_id(value: &str) -> String {
    if utf16_len(value) <= 64 {
        return value.to_string();
    }
    let prefix = value
        .split_once('_')
        .map(|(p, _)| p)
        .filter(|p| p.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) && p.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or("call");
    format!("{prefix}_{}", short_hash(value))
}

/// 원본 `stringifyResponsesStringParamForReplay`.
fn stringify_for_replay(value: &Value) -> String {
    let text = match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    neutralize_reserved_control_tokens(&text).into_owned()
}

/// 원본 `normalizeResponsesMessageTextForReplay`.
fn message_text_for_replay(value: &Value) -> String {
    match value {
        Value::String(s) => neutralize_reserved_control_tokens(s).into_owned(),
        Value::Object(o) => match o.get("text") {
            Some(Value::String(s)) => neutralize_reserved_control_tokens(s).into_owned(),
            _ => stringify_for_replay(value),
        },
        _ => stringify_for_replay(value),
    }
}

fn is_image_detail(v: Option<&Value>) -> bool {
    matches!(v.and_then(Value::as_str), Some("auto" | "low" | "high"))
}

/// 원본 `isProviderSafeResponsesImageUrl`: http(s) 주소이거나 이미지 data URI여야 한다.
fn is_safe_image_url(url: &str) -> bool {
    let url = url.trim();
    url.starts_with("https://") || url.starts_with("http://") || url.starts_with("data:image/")
}

/// 원본 `sanitizeResponsesMessageContentForReplay`.
fn sanitize_message_content(content: &Value) -> Value {
    let parts = match content {
        Value::String(s) => return Value::String(neutralize_reserved_control_tokens(s).into_owned()),
        Value::Array(parts) => parts,
        other => return other.clone(),
    };
    let mut out = Vec::with_capacity(parts.len());
    for part in parts {
        let Value::Object(src) = part else {
            out.push(part.clone());
            continue;
        };
        let mut p = src.clone();
        if let Some(text) = p.get("text").cloned() {
            p.insert("text".into(), Value::String(message_text_for_replay(&text)));
        }
        if let Some(raw) = p.get("image_url").cloned() {
            let (url, detail) = match &raw {
                Value::String(s) => (s.clone(), None),
                Value::Object(o) if o.get("url").is_some_and(Value::is_string) => {
                    let url = o.get("url").and_then(Value::as_str).unwrap_or_default().to_string();
                    (url, o.get("detail").filter(|d| is_image_detail(Some(d))).cloned())
                }
                other => (stringify_for_replay(other), None),
            };
            let is_image_url_part = p.get("type").and_then(Value::as_str) == Some("image_url");
            if !is_safe_image_url(&url) {
                // 프로바이더 file_id가 있으면 그것만으로 남기고, 없으면 이 이미지 조각만 버린다.
                if !p.get("file_id").and_then(Value::as_str).is_some_and(|f| !f.trim().is_empty()) {
                    continue;
                }
                p.shift_remove("image_url");
            } else {
                p.insert("image_url".into(), Value::String(url));
            }
            if is_image_url_part {
                p.insert("type".into(), json!("input_image"));
            }
            match detail {
                Some(d) if p.contains_key("image_url") => {
                    p.insert("detail".into(), d);
                }
                _ => {
                    if p.contains_key("detail") && !is_image_detail(p.get("detail")) {
                        p.shift_remove("detail");
                    }
                }
            }
        }
        out.push(Value::Object(p));
    }
    Value::Array(out)
}

/// 원본 `sanitizeOpenAIResponsesHistoryItemForReplay`: 출력에만 있는 필드(`id` 등)를 떼고 입력 형식에 맞춘다.
fn sanitize_item(item: &Value, normalized_call_ids: &mut HashMap<String, String>) -> Option<Value> {
    let src = item.as_object()?;
    let ty = src.get("type").and_then(Value::as_str);
    if ty == Some("item_reference") {
        return None;
    }
    let dropped: &[&str] = match ty {
        // 수행한 동작은 출력 항목에만 있다. 입력은 호출의 정체와 상태만 받는다.
        Some("computer_call") => &["action", "actions"],
        // 요청 시점의 설정값은 입력 재생 스키마에 없다(`Unknown parameter: input[n].action`).
        Some("image_generation_call") => &["action", "background", "output_format", "quality", "revised_prompt", "size"],
        _ => &[],
    };
    let mut out: Map<String, Value> = src.iter().filter(|(k, _)| k.as_str() != "id" && !dropped.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
    if let Some(call_id) = src.get("call_id").and_then(Value::as_str) {
        let next = normalized_call_ids.entry(call_id.to_string()).or_insert_with(|| truncate_call_id(call_id)).clone();
        out.insert("call_id".into(), Value::String(next));
    }
    match ty {
        Some("message") => {
            if let Some(content) = out.get("content").cloned() {
                out.insert("content".into(), sanitize_message_content(&content));
            }
        }
        Some("function_call") => {
            if let Some(args) = out.get("arguments").filter(|a| !a.is_string()).cloned() {
                out.insert("arguments".into(), Value::String(stringify_for_replay(&args)));
            }
        }
        Some("custom_tool_call") => {
            if let Some(input) = out.get("input").filter(|a| !a.is_string()).cloned() {
                out.insert("input".into(), Value::String(stringify_for_replay(&input)));
            }
        }
        Some("function_call_output" | "custom_tool_call_output") => {
            if let Some(output) = out.get("output").cloned() {
                out.insert("output".into(), Value::String(stringify_for_replay(&output)));
            }
        }
        _ => {}
    }
    Some(Value::Object(out))
}

/// 저장해 둔 출력 항목을 다음 요청의 입력으로 바꾼다(원본 `sanitizeOpenAIResponsesHistoryItemsForReplay`).
pub(crate) fn sanitize_history_items_for_replay(items: &[Value]) -> Vec<Value> {
    let mut normalized = HashMap::new();
    items.iter().filter_map(|item| sanitize_item(item, &mut normalized)).collect()
}

/// 입력 항목에서 도구 호출 id를 모은다(원본 `collectKnownCallIds`).
pub(crate) fn collect_known_call_ids(input: &[Value]) -> Vec<String> {
    input
        .iter()
        .filter(|item| matches!(item.get("type").and_then(Value::as_str), Some("function_call" | "custom_tool_call")))
        .filter_map(|item| item.get("call_id").and_then(Value::as_str).map(str::to_string))
        .collect()
}

// ─── 도구 스키마 ────────────────────────────────────────────────────────────

const SCHEMA_ARRAY_KEYS: [&str; 4] = ["anyOf", "oneOf", "allOf", "prefixItems"];
const SCHEMA_MAP_KEYS: [&str; 6] = ["properties", "patternProperties", "dependencies", "dependentSchemas", "$defs", "definitions"];
const SCHEMA_VALUE_KEYS: [&str; 12] = [
    "items",
    "additionalItems",
    "contains",
    "contentSchema",
    "propertyNames",
    "if",
    "then",
    "else",
    "not",
    "additionalProperties",
    "unevaluatedItems",
    "unevaluatedProperties",
];

fn declares_object_type(ty: Option<&Value>) -> bool {
    match ty {
        Some(Value::String(s)) => s == "object",
        Some(Value::Array(a)) => a.iter().any(|v| v.as_str() == Some("object")),
        _ => false,
    }
}

/// Responses API는 `strict`가 꺼져 있어도 도구 스키마의 `oneOf`를 거절하고, `type: "object"`인 노드에 `properties`가
/// 없으면 거절한다. 스키마 자리만 고치고 `enum`·`const`·`default`·`examples` 아래의 값은 건드리지 않는다
/// (원본 `sanitizeSchemaForOpenAIResponses`, `normalize.ts:1127-1222`).
pub(crate) fn sanitize_schema_for_responses(schema: &Value) -> Value {
    let Value::Object(src) = schema else { return schema.clone() };
    // 빈 스키마 `{}`는 `true`와 같다. 문법 제약 샘플러가 "빈 객체를 만들라"로 읽지 않게 한다.
    if src.is_empty() {
        return Value::Bool(true);
    }
    let node_list = |items: &[Value]| items.iter().map(sanitize_schema_for_responses).collect::<Vec<_>>();
    let mut out = Map::new();
    for (key, child) in src {
        let k = key.as_str();
        // 배열인 `oneOf`는 뒤에서 `anyOf`로 다시 낸다(이웃한 `anyOf`와 이어 붙인다). 배열이 아니면 그대로 둔다.
        if k == "oneOf" && child.is_array() {
            continue;
        }
        let next = match child {
            Value::Object(map) if SCHEMA_MAP_KEYS.contains(&k) => Value::Object(map.iter().map(|(name, v)| (name.clone(), sanitize_schema_for_responses(v))).collect()),
            Value::Array(items) if SCHEMA_ARRAY_KEYS.contains(&k) => Value::Array(node_list(items)),
            Value::Object(_) if SCHEMA_VALUE_KEYS.contains(&k) => sanitize_schema_for_responses(child),
            other => other.clone(),
        };
        out.insert(key.clone(), next);
    }
    if let Some(Value::Array(one_of)) = src.get("oneOf") {
        let rewritten = node_list(one_of);
        match out.get_mut("anyOf") {
            Some(Value::Array(existing)) => existing.extend(rewritten),
            _ => {
                out.insert("anyOf".into(), Value::Array(rewritten));
            }
        }
    }
    if declares_object_type(src.get("type")) && !src.contains_key("properties") {
        out.insert("properties".into(), json!({}));
    }
    Value::Object(out)
}

// ─── 세션 헤더 ──────────────────────────────────────────────────────────────

/// 원본 `isCanonicalOpenAIAffinityOrigin`: 딱 `https://api.openai.com`(경로는 없거나 `/`·`/v1`)인가.
fn is_canonical_openai_origin(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url) else { return false };
    url.scheme() == "https"
        && url.host_str() == Some("api.openai.com")
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(url.path(), "" | "/" | "/v1")
        && url.query().is_none_or(str::is_empty)
        && url.fragment().is_none_or(str::is_empty)
}

/// 원본 `isLoopbackRelayOrigin`: http(s)이고 호스트가 루프백 글자값(`127.0.0.0/8`, `localhost`, `::1`)인가.
/// 이름은 풀어 보지 않는다. 루프백을 가리키는 DNS 별칭은 해당하지 않는다.
fn is_loopback_relay_origin(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url) else { return false };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    // `host_str`은 IPv6를 대괄호로 싸서 준다. 원본 `isLoopbackHostname`처럼 벗겨서 본다.
    let Some(host) = url.host_str() else { return false };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost") || host == "::1" || host.parse::<std::net::Ipv4Addr>().is_ok_and(|a| a.octets().first() == Some(&127))
}

/// 요청에 `session_id`·`x-client-request-id` 헤더를 붙일지(원본 `shouldSendOpenAIResponsesSessionHeaders`,
/// `openai-responses.ts:205-224`). 공식 OpenAI는 늘 붙인다. 그 밖에는 알려진 프로바이더가 아닌 사용자 릴레이 가운데
/// 루프백이거나 `compat.supportsResponsesSessionAffinity: true`인 곳에만 붙이고, `false`면 어디서도 붙이지 않는다.
pub(crate) fn should_send_session_headers(model: &Model, base_url: &str, retention: gjc_core::CacheRetention) -> bool {
    let affinity = compat_bool(model, "supportsResponsesSessionAffinity");
    let no_cache = retention == gjc_core::CacheRetention::None;
    if model.provider == "openai" {
        if is_canonical_openai_origin(base_url) {
            return true;
        }
        if no_cache || affinity == Some(false) {
            return false;
        }
        return affinity == Some(true) || is_loopback_relay_origin(base_url);
    }
    if no_cache || is_known_provider(&model.provider) || affinity == Some(false) {
        return false;
    }
    !base_url.trim().is_empty() && (affinity == Some(true) || is_loopback_relay_origin(base_url)) && !is_canonical_openai_origin(base_url)
}

#[cfg(test)]
mod tests {
    fn should_send_session_headers_short(model: &Model, base_url: &str) -> bool {
        super::should_send_session_headers(model, base_url, gjc_core::CacheRetention::Short)
    }

    use super::*;
    use gjc_core::Api;

    fn model(provider: &str, base_url: &str, compat: Value) -> Model {
        let mut m = crate::testutil::model(Api::OpenAiResponses, provider, "m");
        m.base_url = base_url.into();
        m.compat = compat;
        m
    }

    #[test]
    fn 제어_토큰만_중화하고_보통_글은_그대로_둔다() {
        let z = "\u{200b}";
        assert_eq!(neutralize_reserved_control_tokens("a <|channel|>analysis<|message|> b"), format!("a <{z}|channel|>analysis<{z}|message|> b"));
        assert_eq!(neutralize_reserved_control_tokens("<|assistant to=functions.very.long_name|>x"), format!("<{z}|assistant to=functions.very.long_name|>x"));
        // 원본 주석의 반례: 파이프 연산자와 일반 구분자는 건드리지 않는다.
        for plain in ["value <| f |> g", "sum<|a+b|>c", "<|foo bar|>", "<|foo bar=baz|>", "x < y | z"] {
            assert_eq!(neutralize_reserved_control_tokens(plain), plain);
        }
        // 한 번 중화한 글은 다시 걸리지 않는다.
        let once = neutralize_reserved_control_tokens("<|call|>").into_owned();
        assert_eq!(neutralize_reserved_control_tokens(&once), once);
        let mut v = json!({"<|key|>": ["<|a|>", {"t": "<|b|>", "n": 1}]});
        deep_neutralize(&mut v);
        assert_eq!(v, json!({"<|key|>": [format!("<{z}|a|>"), {"t": format!("<{z}|b|>"), "n": 1}]}));
    }

    #[test]
    fn 재생_항목은_id를_떼고_나머지_열쇠와_순서를_지킨다() {
        // 원본 실측(`parity/out/wire/responses-thinking/orig`): 추론 항목과 함수 호출 항목이 id 없이 그대로 돌아간다.
        let items = vec![
            json!({"type": "reasoning", "id": "rs_0", "summary": [{"type": "summary_text", "text": "생각"}], "encrypted_content": "enc-0"}),
            json!({"type": "function_call", "id": "fc_00", "call_id": "call_00", "name": "read", "arguments": "{\"path\": \"a\"}", "status": "completed"}),
            json!({"type": "item_reference", "id": "x"}),
        ];
        let out = sanitize_history_items_for_replay(&items);
        assert_eq!(
            serde_json::to_string(&out).unwrap(),
            r#"[{"type":"reasoning","summary":[{"type":"summary_text","text":"생각"}],"encrypted_content":"enc-0"},{"type":"function_call","call_id":"call_00","name":"read","arguments":"{\"path\": \"a\"}","status":"completed"}]"#
        );
        assert_eq!(collect_known_call_ids(&out), ["call_00"]);
    }

    #[test]
    fn 재생_항목의_출력_전용_필드와_글_필드를_입력_형식으로_맞춘다() {
        let long = format!("call_{}", "x".repeat(80));
        let items = vec![
            json!({"type": "computer_call", "id": "cu_1", "call_id": long, "action": {"type": "click"}, "actions": [], "status": "completed"}),
            json!({"type": "image_generation_call", "id": "ig_1", "result": "b64", "size": "1024x1024", "quality": "high", "revised_prompt": "p", "background": "auto", "output_format": "png", "action": "generate"}),
            json!({"type": "function_call", "call_id": long, "name": "f", "arguments": {"a": 1}}),
            json!({"type": "function_call_output", "call_id": "call_1", "output": [{"type": "input_text", "text": "x"}]}),
            json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "<|channel|>hi"}, {"type": "output_text", "text": {"text": "안"}}, "raw"]}),
        ];
        let out = sanitize_history_items_for_replay(&items);
        let short = out[0]["call_id"].as_str().unwrap();
        assert!(short.starts_with("call_") && short.len() < 64, "{short}");
        assert_eq!(out[2]["call_id"], short, "같은 id는 같은 값으로 줄인다");
        assert_eq!(out[0], json!({"type": "computer_call", "call_id": short, "status": "completed"}));
        assert_eq!(out[1], json!({"type": "image_generation_call", "result": "b64"}));
        assert_eq!(out[2]["arguments"], "{\"a\":1}");
        assert_eq!(out[3]["output"], "[{\"type\":\"input_text\",\"text\":\"x\"}]");
        assert_eq!(out[4]["content"], json!([{"type": "output_text", "text": "<\u{200b}|channel|>hi"}, {"type": "output_text", "text": "안"}, "raw"]));
    }

    #[test]
    fn 재생_메시지의_이미지_주소는_쓸_수_있는_것만_남긴다() {
        let content = json!([
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA", "detail": "high"}},
            {"type": "input_image", "image_url": "[Session resident imageUrl blob missing: sha256:ab]"},
            {"type": "input_image", "image_url": "[missing]", "file_id": "file_1", "detail": "bogus"},
            {"type": "input_image", "image_url": "https://example.com/a.png", "detail": "bogus"},
        ]);
        assert_eq!(
            sanitize_message_content(&content),
            json!([
                {"type": "input_image", "image_url": "data:image/png;base64,AAAA", "detail": "high"},
                {"type": "input_image", "file_id": "file_1"},
                {"type": "input_image", "image_url": "https://example.com/a.png"},
            ])
        );
    }

    #[test]
    fn 꾸러미는_같은_프로바이더의_것만_쓴다() {
        let mut extra = Map::new();
        extra.insert("providerPayload".into(), history_payload("mock", vec![json!({"type": "reasoning"})]));
        assert_eq!(history_items(&extra, "mock", "other").map(|(i, dt)| (i.len(), dt)), Some((1, true)));
        assert!(history_items(&extra, "openai", "mock").is_none());
        // 꾸러미에 프로바이더가 없으면 메시지의 프로바이더로 본다. `dt`가 없으면 통째 교체다.
        extra.insert("providerPayload".into(), json!({"type": "openaiResponsesHistory", "items": []}));
        assert_eq!(history_items(&extra, "mock", "mock").map(|(i, dt)| (i.len(), dt)), Some((0, false)));
        assert!(history_items(&extra, "mock", "").is_none());
        extra.insert("providerPayload".into(), json!({"type": "other", "items": []}));
        assert!(history_items(&extra, "mock", "mock").is_none());
        assert!(history_items(&Map::new(), "mock", "mock").is_none());
    }

    #[test]
    fn 스키마의_oneof는_anyof로_옮기고_객체에는_properties를_채운다() {
        // 원본 실측: bash 도구의 `env`(`additionalProperties`만 있는 객체)에 `properties: {}`가 붙는다.
        let env = json!({"type": "object", "additionalProperties": {"type": "string"}, "description": "extra env vars"});
        assert_eq!(
            serde_json::to_string(&sanitize_schema_for_responses(&env)).unwrap(),
            r#"{"type":"object","additionalProperties":{"type":"string"},"description":"extra env vars","properties":{}}"#
        );
        let s = json!({
            "type": ["object", "null"],
            "properties": {"a": {"oneOf": [{"type": "string"}, {}], "anyOf": [{"type": "number"}]}, "b": {"oneOf": "not-an-array"}, "c": {"enum": [{"type": "object"}], "default": {"oneOf": [1]}}},
            "items": {},
            "additionalProperties": false,
        });
        assert_eq!(
            sanitize_schema_for_responses(&s),
            json!({
                "type": ["object", "null"],
                "properties": {"a": {"anyOf": [{"type": "number"}, {"type": "string"}, true]}, "b": {"oneOf": "not-an-array"}, "c": {"enum": [{"type": "object"}], "default": {"oneOf": [1]}}},
                "items": true,
                "additionalProperties": false,
            })
        );
        assert_eq!(sanitize_schema_for_responses(&json!({})), json!(true));
    }

    #[test]
    fn 세션_헤더는_공식_openai와_루프백_사용자_릴레이에만_붙인다() {
        let none = json!({});
        // 실측: 127.0.0.1의 사용자 프로바이더(`mock`)에는 붙는다.
        assert!(should_send_session_headers_short(&model("mock", "http://127.0.0.1:18768/v1", none.clone()), "http://127.0.0.1:18768/v1"));
        assert!(should_send_session_headers_short(&model("mock", "http://localhost:1/v1", none.clone()), "http://localhost:1/v1"));
        assert!(should_send_session_headers_short(&model("mock", "http://[::1]:1/v1", none.clone()), "http://[::1]:1/v1"));
        assert!(!should_send_session_headers_short(&model("mock", "https://relay.example.com/v1", none.clone()), "https://relay.example.com/v1"));
        assert!(!should_send_session_headers_short(&model("mock", "http://127.evil.example/v1", none.clone()), "http://127.evil.example/v1"));
        let on = json!({"supportsResponsesSessionAffinity": true});
        let off = json!({"supportsResponsesSessionAffinity": false});
        assert!(should_send_session_headers_short(&model("mock", "https://relay.example.com/v1", on.clone()), "https://relay.example.com/v1"));
        assert!(!should_send_session_headers_short(&model("mock", "http://127.0.0.1:1/v1", off.clone()), "http://127.0.0.1:1/v1"));
        // 알려진 프로바이더 이름은 루프백이어도 붙이지 않는다.
        assert!(!should_send_session_headers_short(&model("openrouter", "http://127.0.0.1:1/v1", on.clone()), "http://127.0.0.1:1/v1"));
        // 공식 OpenAI는 늘 붙인다. 다른 주소의 openai 프로바이더는 루프백이거나 켰을 때만.
        assert!(should_send_session_headers_short(&model("openai", "", off), "https://api.openai.com/v1"));
        assert!(!should_send_session_headers_short(&model("openai", "", none.clone()), "https://api.openai.com/v1?x=1"));
        assert!(!should_send_session_headers_short(&model("openai", "", none.clone()), "https://proxy.example.com/v1"));
        assert!(should_send_session_headers_short(&model("openai", "", none), "http://127.0.0.1:9/v1"));
        assert!(should_send_session_headers_short(&model("openai", "", on), "https://proxy.example.com/v1"));
    }
}

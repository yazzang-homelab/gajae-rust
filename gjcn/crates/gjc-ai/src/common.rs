//! 세 프로바이더가 공유하는 보조 요소: 요청 부품, 어셈블러(이벤트 순서 불변식), 비용 계산, URL·compat 보조.

use gjc_core::{
    AssistantMessage, AssistantMessageEvent, CacheRetention, DoneReason, ErrorReason, Model, StopReason, StreamOptions, Usage,
};
use serde_json::{Value};
use std::time::Instant;

pub(crate) const NON_VISION_IMAGE_PLACEHOLDER: &str = "[image omitted: model does not support vision]";
pub(crate) const DEFAULT_REQUEST_MAX_TOKENS: u64 = 32_000;
pub(crate) const OPENAI_DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

/// 프로바이더가 만든 HTTP 요청의 순수 표현.
#[derive(Debug, Clone)]
pub struct RequestParts {
    pub url: String,
    /// 순서를 유지하는 헤더 목록(이름 대소문자 무시로 중복 없음).
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

impl RequestParts {
    /// 대소문자를 무시하고 헤더 값을 찾는다.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

/// 헤더를 넣는다. 같은 이름(대소문자 무시)이 있으면 값을 덮어쓴다.
pub(crate) fn put_header(headers: &mut Vec<(String, String)>, name: &str, value: impl Into<String>) {
    let value = value.into();
    if let Some(slot) = headers.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(name)) {
        slot.1 = value;
    } else {
        headers.push((name.to_string(), value));
    }
}

/// 원본 `openai-request-transform.ts` `PROTECTED_EXTRA_BODY_KEYS`: `extraBody`가 바꿀 수 없는 핵심 요청 키.
const PROTECTED_EXTRA_BODY_KEYS: [&str; 23] = [
    "model",
    "messages",
    "input",
    "instructions",
    "stream",
    "stream_options",
    "store",
    "max_tokens",
    "max_completion_tokens",
    "max_output_tokens",
    "temperature",
    "top_p",
    "presence_penalty",
    "frequency_penalty",
    "reasoning",
    "reasoning_effort",
    "prompt_cache_key",
    "prompt_cache_retention",
    "service_tier",
    "stop",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
];

/// JS `Object.prototype`의 속성 이름(`key in {}`가 참인 키).
const OBJECT_PROTOTYPE_KEYS: [&str; 12] = [
    "constructor",
    "__defineGetter__",
    "__defineSetter__",
    "hasOwnProperty",
    "__lookupGetter__",
    "__lookupSetter__",
    "isPrototypeOf",
    "propertyIsEnumerable",
    "toString",
    "valueOf",
    "__proto__",
    "toLocaleString",
];

/// 원본 `OPENAI_PROXY_STRIP_HEADERS`(`profile: openai-proxy`가 빼는 OpenAI SDK 원격 측정 헤더).
const OPENAI_PROXY_STRIP_HEADERS: [&str; 13] = [
    "x-stainless-arch",
    "x-stainless-async",
    "x-stainless-lang",
    "x-stainless-os",
    "x-stainless-package-version",
    "x-stainless-retry-count",
    "x-stainless-runtime",
    "x-stainless-runtime-version",
    "x-stainless-timeout",
    "x-stainless-helper-method",
    "openai-organization",
    "openai-project",
    "openai-beta",
];

/// 원본 `Gajae-Code/${packageJson.version}`(`profile: openai-proxy`의 User-Agent).
const PROFILE_USER_AGENT: &str = "Gajae-Code/0.20.0";

/// 원본 `resolveRequestTransform`: `openai-proxy` 프로필의 기본 빼기·User-Agent를 깔고 사용자 값이 이긴다.
/// 빼기 목록은 통째로 바뀌고(`??`), 넣기는 키별로 합친다.
fn resolve_request_transform(t: &gjc_core::RequestTransform) -> (Vec<String>, Vec<(String, Option<String>)>) {
    let proxy = t.profile.as_deref() == Some("openai-proxy");
    let strip = t
        .strip_headers
        .clone()
        .unwrap_or_else(|| if proxy { OPENAI_PROXY_STRIP_HEADERS.iter().map(|s| (*s).to_string()).collect() } else { Vec::new() });
    let mut set: Vec<(String, Option<String>)> = if proxy { vec![("User-Agent".to_string(), Some(PROFILE_USER_AGENT.to_string()))] } else { Vec::new() };
    for (k, v) in t.set_headers.iter().flatten() {
        match set.iter_mut().find(|(ek, _)| ek == k) {
            Some(e) => e.1 = v.clone(),
            None => set.push((k.clone(), v.clone())),
        }
    }
    (strip, set)
}

/// 원본 `applyOpenAIRequestTransformHeaders` + `wrapFetchForOpenAIRequestTransform`: 최종 요청 헤더에서 빼기 목록을
/// 지우고(대소문자 무시) 넣기 목록을 차례로 적용한다(`null`은 지운다).
pub(crate) fn apply_request_transform_headers(headers: &mut Vec<(String, String)>, t: Option<&gjc_core::RequestTransform>) {
    let Some(t) = t else { return };
    let (strip, set) = resolve_request_transform(t);
    for name in &strip {
        headers.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
    }
    for (name, value) in set {
        match value {
            Some(v) => put_header(headers, &name, v),
            None => headers.retain(|(k, _)| !k.eq_ignore_ascii_case(&name)),
        }
    }
}

/// 원본 `applyOpenAIRequestTransformBody`: 보호 키가 아니고 아직 없는 키만 본문 끝에 더한다.
pub(crate) fn apply_request_transform_body(body: &mut serde_json::Map<String, Value>, t: Option<&gjc_core::RequestTransform>) {
    for (k, v) in t.and_then(|t| t.extra_body.as_ref()).into_iter().flatten() {
        // 원본 `!(key in body)`는 `Object.prototype`의 이름(`constructor` 등)도 이미 있는 것으로 본다.
        if !PROTECTED_EXTRA_BODY_KEYS.contains(&k.as_str()) && !body.contains_key(k) && !OBJECT_PROTOTYPE_KEYS.contains(&k.as_str()) {
            body.insert(k.clone(), v.clone());
        }
    }
}

/// 디코더 밖에서(HTTP 오류, 취소, 타임아웃, 스트림 중단) 스트림을 오류로 끝낼 때 쓰는 사유.
#[derive(Debug, Clone, Default)]
pub struct Failure {
    pub aborted: bool,
    pub message: String,
    pub status: Option<u16>,
    pub code: Option<String>,
    /// `transportFailure` 사실(오버플로 판정이 읽는다). 객체이거나 None.
    pub transport: Option<Value>,
    /// `providerDiagnostic`(원본 `provider-diagnostic.ts`): 구조화된 상태·코드에서만 만든 분류.
    pub provider_diagnostic: Option<Value>,
}

impl Failure {
    pub fn error(message: impl Into<String>) -> Self {
        Self { message: message.into(), ..Default::default() }
    }
    pub fn aborted() -> Self {
        Self { aborted: true, message: "Request was aborted".into(), ..Default::default() }
    }
    pub fn interrupted(message: impl Into<String>) -> Self {
        Self { message: message.into(), code: Some("upstream_stream_interrupted".into()), ..Default::default() }
    }
}

/// 이벤트 순서 불변식을 지키는 최종 메시지 조립기. `Start`는 처음 한 번만, 종결 이벤트는 정확히 한 번만 나간다.
pub(crate) struct Assembler {
    pub msg: SharedMessage,
    started: bool,
    terminal: bool,
    t0: Instant,
    first_token_ms: Option<u64>,
}

impl Assembler {
    pub fn new(model: &Model) -> Self {
        Self {
            msg: SharedMessage::new(AssistantMessage::empty(model.api.as_str(), &model.provider, &model.id)),
            started: false,
            terminal: false,
            t0: Instant::now(),
            first_token_ms: None,
        }
    }

    pub fn is_terminal(&self) -> bool {
        self.terminal
    }

    pub fn ensure_start(&mut self, out: &mut Vec<AssistantMessageEvent>) {
        if !self.started {
            self.started = true;
            out.push(AssistantMessageEvent::Start { partial: self.msg.snapshot() });
        }
    }

    pub fn mark_first_token(&mut self) {
        if self.first_token_ms.is_none() {
            self.first_token_ms = Some(self.t0.elapsed().as_millis() as u64);
        }
    }

    /// 정상 종결. `stop_reason`이 error/aborted면 오류 이벤트로 끝낸다.
    pub fn done(&mut self, out: &mut Vec<AssistantMessageEvent>) {
        if self.terminal {
            return;
        }
        self.ensure_start(out);
        self.terminal = true;
        self.msg.duration = Some(self.t0.elapsed().as_millis() as u64);
        self.msg.ttft = self.first_token_ms;
        let reason = match self.msg.stop_reason {
            StopReason::Stop => DoneReason::Stop,
            StopReason::Length => DoneReason::Length,
            StopReason::ToolUse => DoneReason::ToolUse,
            StopReason::Error => {
                out.push(AssistantMessageEvent::Error { reason: ErrorReason::Error, error: self.msg.clone() });
                return;
            }
            StopReason::Aborted => {
                out.push(AssistantMessageEvent::Error { reason: ErrorReason::Aborted, error: self.msg.clone() });
                return;
            }
        };
        out.push(AssistantMessageEvent::Done { reason, message: self.msg.clone() });
    }

    /// 실패 종결.
    pub fn fail(&mut self, out: &mut Vec<AssistantMessageEvent>, f: Failure) {
        if self.terminal {
            return;
        }
        self.ensure_start(out);
        self.terminal = true;
        self.msg.duration = Some(self.t0.elapsed().as_millis() as u64);
        self.msg.ttft = self.first_token_ms;
        self.msg.stop_reason = if f.aborted { StopReason::Aborted } else { StopReason::Error };
        self.msg.error_message = Some(f.message);
        self.msg.error_status = f.status;
        self.msg.error_code = f.code;
        if let Some(d) = f.provider_diagnostic {
            self.msg.extra.insert("providerDiagnostic".into(), d);
        }
        if let Some(t) = f.transport {
            self.msg.extra.insert("transportFailure".into(), t);
        }
        let reason = if f.aborted { ErrorReason::Aborted } else { ErrorReason::Error };
        out.push(AssistantMessageEvent::Error { reason, error: self.msg.clone() });
    }
}

pub use crate::model_pricing::calculate_cost;

/// 요청에 실을 OpenAI 계열 `service_tier` 값(원본 `applyCommonResponsesSamplingParams`·completions·codex의 등급 갈래).
/// codex는 공급자 판정(`shouldSendServiceTier`) 없이 푼 값을 그대로 싣는다. ultrafast는 모델이 명시 지원할 때만 싣는다.
pub(crate) fn wire_service_tier(model: &Model, options: &StreamOptions, codex: bool) -> Option<&'static str> {
    let tier = options.service_tier.as_deref();
    if !codex && !gjc_core::model::should_send_service_tier(tier, &model.provider, model.supports_service_tier(), model.supports_ultrafast_tier()) {
        return None;
    }
    match gjc_core::model::resolve_service_tier(tier, &model.provider)? {
        "flex" => Some("flex"),
        "scale" => Some("scale"),
        "priority" => Some("priority"),
        "ultrafast" if model.supports_ultrafast_tier() => Some("ultrafast"),
        _ => None,
    }
}

/// 원본의 등급별 비용 배수(Responses·Completions: flex 0.5·priority 2·ultrafast 6, Codex: priority 2.5·ultrafast 8)를 적용한다.
pub(crate) fn apply_service_tier_cost(usage: &mut Usage, tier: Option<&str>, codex: bool) {
    let m = match (tier, codex) {
        (Some("flex"), _) => 0.5,
        (Some("priority"), false) => 2.0,
        (Some("priority"), true) => 2.5,
        (Some("ultrafast"), false) => 6.0,
        (Some("ultrafast"), true) => 8.0,
        _ => return,
    };
    let c = &mut usage.cost;
    c.input *= m;
    c.output *= m;
    c.cache_read *= m;
    c.cache_write *= m;
    c.total = c.input + c.output + c.cache_read + c.cache_write;
}

/// `resolveDefaultRequestMaxTokens`: 요청값이 양수면 그 값, 아니면 `min(model.maxTokens, 32000)`, 무효면 32000.
pub(crate) fn resolve_max_tokens(model: &Model, options: &StreamOptions) -> u64 {
    match options.max_tokens {
        Some(v) if v > 0 => v,
        _ => {
            if model.max_tokens_configured && model.max_tokens > 0 {
                model.max_tokens
            } else if model.max_tokens > 0 {
                model.max_tokens.min(DEFAULT_REQUEST_MAX_TOKENS)
            } else {
                DEFAULT_REQUEST_MAX_TOKENS
            }
        }
    }
}

/// `baseUrl` 끝에 경로를 붙인다. 쿼리 문자열은 분리했다가 경로 뒤에 다시 붙인다.
pub(crate) fn join_url(base: &str, suffix: &str) -> String {
    let base = base.trim();
    let (b, q) = match base.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (base, None),
    };
    let mut url = b.trim_end_matches('/').to_string();
    url.push('/');
    url.push_str(suffix.trim_start_matches('/'));
    if let Some(q) = q {
        url.push('?');
        url.push_str(q);
    }
    url
}

/// URL의 호스트명(소문자). 파싱할 수 없으면 None.
pub(crate) fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://").map(|(_, r)| r)?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    let host = if let Some(stripped) = authority.strip_prefix('[') {
        stripped.split(']').next()?
    } else {
        authority.split(':').next()?
    };
    if host.is_empty() { None } else { Some(host.to_ascii_lowercase()) }
}

/// 호스트가 `suffix`와 같거나 그 서브도메인인가.
pub(crate) fn host_matches(host: Option<&str>, suffix: &str) -> bool {
    match host {
        Some(h) => h == suffix || (h.len() > suffix.len() && h.ends_with(suffix) && h.as_bytes().get(h.len() - suffix.len() - 1) == Some(&b'.')),
        None => false,
    }
}

/// 켜짐으로 읽는 환경 변수 값(대소문자 무시). 원본 `packages/utils/src/env.ts:664`의 `TRUTHY`.
const TRUTHY: [&str; 5] = ["1", "Y", "TRUE", "YES", "ON"];

/// 이름들 가운데 값이 있는 첫 환경 변수를 불리언으로 읽는다. 원본 `$pickflag`(`env.ts:675`).
pub fn env_flag(names: &[&str]) -> bool {
    names
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .map(|value| value.trim().to_uppercase())
        .find(|value| !value.is_empty())
        .is_some_and(|value| TRUTHY.contains(&value.as_str()))
}

/// 원본 `resolveCacheRetention`(`utils.ts:526`): 요청·모델 값 → `GJC_CACHE_RETENTION` → `PI_CACHE_RETENTION` → `fallback`.
/// 환경 변수는 `"long"`이면 긴 보존, 다른 값이면 짧은 보존이다.
pub fn resolve_cache_retention(explicit: Option<CacheRetention>, fallback: CacheRetention) -> CacheRetention {
    resolve_cache_retention_with(explicit, fallback, &|n: &str| std::env::var(n).ok())
}

fn resolve_cache_retention_with(explicit: Option<CacheRetention>, fallback: CacheRetention, env: &dyn Fn(&str) -> Option<String>) -> CacheRetention {
    if let Some(r) = explicit {
        return r;
    }
    for name in ["GJC_CACHE_RETENTION", "PI_CACHE_RETENTION"] {
        if let Some(v) = env(name) {
            return if v == "long" { CacheRetention::Long } else { CacheRetention::Short };
        }
    }
    fallback
}

pub(crate) fn compat_bool(model: &Model, key: &str) -> Option<bool> {
    model.compat.get(key).and_then(Value::as_bool)
}

pub(crate) fn compat_str<'a>(model: &'a Model, key: &str) -> Option<&'a str> {
    model.compat.get(key).and_then(Value::as_str)
}

pub(crate) fn data_url(mime: &str, data: &str) -> String {
    format!("data:{mime};base64,{data}")
}

/// `[^a-zA-Z0-9_-]`를 `_`로 바꾸고 `max`자로 자른다(ASCII만 남으므로 바이트 절단이 안전하다).
pub(crate) fn sanitize_id(id: &str, max: usize) -> String {
    let mut s: String = id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect();
    s.truncate(max);
    s
}

/// `normalizeToolCallId`(범용): 허용 문자만 남기고 64자로 자른다.
pub(crate) fn normalize_tool_call_id(id: &str) -> String {
    sanitize_id(id, 64)
}

/// 원본 `Bun.hash(s).toString(36)`: Zig `std.hash.Wyhash`(시드 0)로 UTF-8 바이트를 해시해 36진수로 쓴다.
pub fn short_hash(s: &str) -> String {
    let mut h = wyhash(0, s.as_bytes());
    if h == 0 {
        return "0".into();
    }
    let mut buf = Vec::new();
    while h > 0 {
        let d = (h % 36) as u8;
        buf.push(if d < 10 { b'0' + d } else { b'a' + d - 10 });
        h /= 36;
    }
    buf.reverse();
    String::from_utf8(buf).unwrap_or_default()
}

const WY_SECRET: [u64; 4] = [0xa076_1d64_78bd_642f, 0xe703_7ed1_a0b4_28db, 0x8ebc_6af0_9c88_c6e3, 0x5899_65cc_7537_4cc3];

fn wy_mum(a: u64, b: u64) -> (u64, u64) {
    let x = u128::from(a) * u128::from(b);
    (x as u64, (x >> 64) as u64)
}

fn wy_mix(a: u64, b: u64) -> u64 {
    let (lo, hi) = wy_mum(a, b);
    lo ^ hi
}

fn wy_read(data: &[u8], at: usize, bytes: usize) -> u64 {
    let mut v = 0u64;
    for (i, b) in data[at..at + bytes].iter().enumerate() {
        v |= u64::from(*b) << (8 * i);
    }
    v
}

/// Zig `std.hash.Wyhash.hash(seed, input)`(Bun이 `Bun.hash`에 쓰는 구현).
pub fn wyhash(seed: u64, input: &[u8]) -> u64 {
    let mut state = [seed ^ wy_mix(seed ^ WY_SECRET[0], WY_SECRET[1]); 3];
    let (a, b);
    let len = input.len();
    if len <= 16 {
        if len >= 4 {
            let end = len - 4;
            let quarter = (len >> 3) << 2;
            a = (wy_read(input, 0, 4) << 32) | wy_read(input, quarter, 4);
            b = (wy_read(input, end, 4) << 32) | wy_read(input, end - quarter, 4);
        } else if len > 0 {
            a = (u64::from(input[0]) << 16) | (u64::from(input[len >> 1]) << 8) | u64::from(input[len - 1]);
            b = 0;
        } else {
            a = 0;
            b = 0;
        }
    } else {
        let mut i = 0;
        if len >= 48 {
            while i + 48 < len {
                for k in 0..3 {
                    let x = wy_read(input, i + 16 * k, 8);
                    let y = wy_read(input, i + 16 * k + 8, 8);
                    state[k] = wy_mix(x ^ WY_SECRET[k + 1], y ^ state[k]);
                }
                i += 48;
            }
            state[0] ^= state[1] ^ state[2];
        }
        let rest = &input[i..];
        let mut j = 0;
        while j + 16 < rest.len() {
            state[0] = wy_mix(wy_read(rest, j, 8) ^ WY_SECRET[1], wy_read(rest, j + 8, 8) ^ state[0]);
            j += 16;
        }
        a = wy_read(input, len - 16, 8);
        b = wy_read(input, len - 8, 8);
    }
    let (a, b) = wy_mum(a ^ WY_SECRET[1], b ^ state[0]);
    wy_mix(a ^ WY_SECRET[0] ^ len as u64, b ^ WY_SECRET[1])
}


/// 이미지 base64 데이터로 보이는가(빈 문자열 아님, base64 알파벳만).
pub(crate) fn looks_like_base64(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_' | b'\n' | b'\r'))
}

/// 조립 중인 메시지. 이벤트의 `partial`은 `snapshot()`으로 참조만 나눠 주고, 다음 수정 때
/// 소비자가 이전 스냅샷을 이미 버렸으면 복사 없이 제자리에서 고친다(`Arc::make_mut`).
/// 델타마다 전체 메시지를 복사하면 긴 응답에서 비용이 길이의 제곱으로 늘기 때문이다.
#[derive(Debug)]
pub struct SharedMessage(std::sync::Arc<AssistantMessage>);

impl SharedMessage {
    pub fn new(msg: AssistantMessage) -> Self {
        Self(std::sync::Arc::new(msg))
    }
    pub fn snapshot(&self) -> std::sync::Arc<AssistantMessage> {
        std::sync::Arc::clone(&self.0)
    }
}

impl std::ops::Deref for SharedMessage {
    type Target = AssistantMessage;
    fn deref(&self) -> &AssistantMessage {
        &self.0
    }
}

impl std::ops::DerefMut for SharedMessage {
    fn deref_mut(&mut self) -> &mut AssistantMessage {
        std::sync::Arc::make_mut(&mut self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 캐시_보존은_모델값_env_기본값_순이다() {
        use CacheRetention::*;
        let none = |_: &str| Option::<String>::None;
        assert_eq!(resolve_cache_retention_with(Some(None), Long, &none), None);
        assert_eq!(resolve_cache_retention_with(Option::None, Long, &none), Long);
        let gjc = |n: &str| (n == "GJC_CACHE_RETENTION").then(|| "none".to_string());
        assert_eq!(resolve_cache_retention_with(Option::None, Long, &gjc), Short, "long이 아닌 env 값은 짧은 보존");
        assert_eq!(resolve_cache_retention_with(Some(Long), Short, &gjc), Long, "모델 값이 env보다 앞선다");
        let both = |n: &str| Some(if n == "GJC_CACHE_RETENTION" { "short" } else { "long" }.to_string());
        assert_eq!(resolve_cache_retention_with(Option::None, Long, &both), Short, "GJC_가 PI_보다 앞선다");
        let pi = |n: &str| (n == "PI_CACHE_RETENTION").then(|| "long".to_string());
        assert_eq!(resolve_cache_retention_with(Option::None, Short, &pi), Long);
    }

    #[test]
    fn 설정한_maxtokens는_32000을_넘어도_그대로_보낸다() {
        // 원본 `resolveDefaultRequestMaxTokens`: `maxTokensSource === "configured"`면 모델 값, 아니면 min(모델 값, 32000).
        let mut model = crate::testutil::model(gjc_core::Api::OpenAiCompletions, "p", "m");
        model.max_tokens = 128_000;
        assert_eq!(resolve_max_tokens(&model, &StreamOptions::default()), 32_000);
        model.max_tokens_configured = true;
        assert_eq!(resolve_max_tokens(&model, &StreamOptions::default()), 128_000);
        assert_eq!(resolve_max_tokens(&model, &StreamOptions { max_tokens: Some(500), ..Default::default() }), 500, "요청값이 먼저다");
    }

    #[test]
    fn join_url_keeps_query_after_path() {
        assert_eq!(join_url("https://h/v1/?api-version=2", "chat/completions"), "https://h/v1/chat/completions?api-version=2");
        assert_eq!(join_url("https://h", "/responses"), "https://h/responses");
    }

    #[test]
    fn host_parsing() {
        assert_eq!(host_of("https://User@API.Example.com:8443/x?y").as_deref(), Some("api.example.com"));
        assert_eq!(host_of("http://[::1]:80/").as_deref(), Some("::1"));
        assert_eq!(host_of("nonsense"), None);
        assert!(host_matches(Some("a.openrouter.ai"), "openrouter.ai"));
        assert!(!host_matches(Some("notopenrouter.ai"), "openrouter.ai"));
    }

    #[test]
    fn id_normalization() {
        assert_eq!(normalize_tool_call_id("call|abc.def"), "call_abc_def");
        assert_eq!(normalize_tool_call_id(&"x".repeat(100)).len(), 64);
        // 원본 바이너리에서 `Bun.hash(s).toString(36)`으로 잰 값(BUN_BE_BUN=1).
        for (s, want) in [
            ("", "27k1wwwhf13t"),
            ("a", "mcie3cqm6cz5"),
            ("abc", "1g45uqqks6lu"),
            ("abcd", "13w92m5xe651v"),
            ("toolu_orphan", "c0yac20lpadv"),
            ("0123456789abcdef", "2yrjmtoe4yjah"),
            ("0123456789abcdefg", "2qv5uk3f9j15h"),
            ("가", "18qgvgqtg7squ"),
            ("한글 섞인 문자열 hello 😀", "37k4k59ik2lks"),
        ] {
            assert_eq!(short_hash(s), want, "{s:?}");
        }
        assert_eq!(short_hash(&"x".repeat(48)), "2aqe7o80phxou");
        assert_eq!(short_hash(&"y".repeat(49)), "3fa3ded9vo6wb");
        assert_eq!(short_hash(&"z".repeat(100)), "2a3d37f6lbb0k");
        assert_eq!(short_hash("hello world, this is a longer string over 48 bytes......!!"), "5bx1arwpaa96");
    }
}

#[cfg(test)]
mod service_tier_tests {
    use crate::testutil::model;
    use gjc_core::{Api, Context, Message, StreamOptions, Usage};
    use serde_json::json;

    fn opts(tier: &str) -> StreamOptions {
        StreamOptions { service_tier: Some(tier.into()), ..Default::default() }
    }
    fn ctx() -> Context {
        Context { system_prompt: vec![], messages: vec![Message::user_text("hi")], tools: None }
    }

    #[test]
    fn 등급은_공급자_계열과_명시_지원에_따라_실린다() {
        let openai = model(Api::OpenAiResponses, "openai", "gpt-5");
        let body = |m: &gjc_core::Model, t: &str| crate::openai_responses::build_request(m, &ctx(), &opts(t)).body;
        assert_eq!(body(&openai, "priority")["service_tier"], "priority");
        assert_eq!(body(&openai, "openai-only")["service_tier"], "priority");
        assert!(body(&openai, "claude-only").get("service_tier").is_none());
        assert!(body(&openai, "auto").get("service_tier").is_none());
        // ultrafast는 모델이 명시 지원해야 한다(공급자가 openai여도).
        assert!(body(&openai, "ultrafast").get("service_tier").is_none());
        let mut fast = openai.clone();
        fast.compat = json!({"supportsUltrafastTier": true});
        assert_eq!(body(&fast, "ultrafast")["service_tier"], "ultrafast");
        // 모르는 공급자는 `compat.supportsServiceTier`가 있어야 한다.
        let mut proxy = model(Api::OpenAiCompletions, "my-proxy", "m");
        let cbody = |m: &gjc_core::Model, t: &str| crate::openai_completions::build_request(m, &ctx(), &opts(t)).body;
        assert!(cbody(&proxy, "priority").get("service_tier").is_none());
        proxy.compat = json!({"supportsServiceTier": true});
        assert_eq!(cbody(&proxy, "flex")["service_tier"], "flex");
        // deepinfra는 priority만.
        let deep = model(Api::OpenAiCompletions, "deepinfra", "m");
        assert_eq!(cbody(&deep, "priority")["service_tier"], "priority");
        assert!(cbody(&deep, "flex").get("service_tier").is_none());
        // codex는 공급자 판정 없이 푼 값을 싣는다.
        let codex = model(Api::OpenAiCodexResponses, "openai-codex", "gpt-5.5");
        assert_eq!(crate::codex::build_request(&codex, &ctx(), &opts("scale")).body["service_tier"], "scale");
    }

    #[test]
    fn anthropic은_priority면_speed와_베타를_싣고_거절된_세션은_speed만_뺀다() {
        let m = model(Api::AnthropicMessages, "anthropic", "claude-opus-4-6");
        let mut o = opts("claude-only");
        o.provider_state = Some(gjc_core::ProviderSessionState::new());
        let r = crate::anthropic::build_request(&m, &ctx(), &o);
        assert_eq!(r.body["speed"], "fast");
        assert!(r.headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("anthropic-beta") && v.contains("fast-mode-2026-02-01")));
        o.provider_state.as_ref().unwrap().disable_fast_mode("anthropic");
        let r = crate::anthropic::build_request(&m, &ctx(), &o);
        assert!(r.body.get("speed").is_none());
        assert!(r.headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("anthropic-beta") && v.contains("fast-mode-2026-02-01")));
        // openai-only는 anthropic에 아무것도 싣지 않는다.
        let r = crate::anthropic::build_request(&m, &ctx(), &opts("openai-only"));
        assert!(r.body.get("speed").is_none() && !r.headers.iter().any(|(_, v)| v.contains("fast-mode")));
    }

    #[test]
    fn 등급_비용_배수() {
        let mut u = Usage::default();
        u.cost.input = 1.0;
        u.cost.output = 2.0;
        super::apply_service_tier_cost(&mut u, Some("priority"), false);
        assert_eq!((u.cost.input, u.cost.total), (2.0, 6.0));
        let mut c = Usage::default();
        c.cost.output = 1.0;
        super::apply_service_tier_cost(&mut c, Some("ultrafast"), true);
        assert_eq!(c.cost.total, 8.0);
        let mut d = Usage::default();
        d.cost.output = 1.0;
        super::apply_service_tier_cost(&mut d, Some("default"), false);
        assert_eq!(d.cost.total, 0.0, "배수 1이면 합계를 다시 계산하지 않는다");
    }
}

#[cfg(test)]
mod request_transform_tests {
    use crate::testutil::model;
    use gjc_core::{Api, Context, Effort, Message, RequestTransform, StreamOptions};
    use serde_json::json;

    fn ctx() -> Context {
        Context { system_prompt: vec![], messages: vec![Message::user_text("hi")], tools: None }
    }
    fn rt(v: serde_json::Value) -> Option<RequestTransform> {
        RequestTransform::from_json(&v)
    }

    #[test]
    fn 프록시_프로필은_원격_측정_헤더를_빼고_사용자_값이_이긴다() {
        let mut m = model(Api::OpenAiCompletions, "hub", "m");
        m.headers.insert("X-Stainless-Os".into(), "linux".into());
        m.headers.insert("OpenAI-Beta".into(), "x".into());
        m.headers.insert("X-Keep".into(), "1".into());
        m.request_transform = rt(json!({"profile": "openai-proxy", "setHeaders": {"x-extra": "e", "x-keep": null}}));
        let opts = StreamOptions { api_key: Some("k".into()), ..Default::default() };
        let r = crate::openai_completions::build_request(&m, &ctx(), &opts);
        assert_eq!(r.header("user-agent"), Some("Gajae-Code/0.20.0"));
        assert_eq!(r.header("x-extra"), Some("e"));
        assert!(r.header("x-stainless-os").is_none() && r.header("openai-beta").is_none());
        assert!(r.header("x-keep").is_none(), "null은 그 헤더를 지운다");
        assert_eq!(r.header("authorization"), Some("Bearer k"), "최종 요청 헤더에도 적용되지만 빼기 목록에 없으면 남는다");
        // 사용자 빼기 목록은 프로필 목록을 통째로 바꾼다(`??`), User-Agent 재정의도 사용자 값이 이긴다.
        m.request_transform = rt(json!({"profile": "openai-proxy", "stripHeaders": ["authorization"], "setHeaders": {"User-Agent": "mine"}}));
        let r = crate::openai_completions::build_request(&m, &ctx(), &opts);
        assert!(r.header("authorization").is_none());
        assert_eq!(r.header("x-stainless-os"), Some("linux"));
        assert_eq!(r.header("user-agent"), Some("mine"));
    }

    #[test]
    fn 추가_본문은_보호_키와_이미_있는_키를_건드리지_않는다() {
        let mut m = model(Api::OpenAiResponses, "hub", "m");
        m.request_transform = rt(json!({"extraBody": {"model": "x", "store": true, "temperature": 1, "metadata": {"a": 1}, "constructor": 1, "top_k": 5}}));
        let b = crate::openai_responses::build_request(&m, &ctx(), &StreamOptions::default()).body;
        assert_eq!(b["model"], "m");
        assert_eq!(b["store"], false);
        assert!(b.get("temperature").is_none() && b.get("constructor").is_none());
        assert_eq!(b["metadata"], json!({"a": 1}));
        let keys: Vec<&String> = b.as_object().unwrap().keys().collect();
        assert_eq!(keys[keys.len() - 2..], ["metadata", "top_k"], "기본 본문 뒤에 붙는다");
    }

    #[test]
    fn 완성형_추가_본문과_추론_필드_정리() {
        let mut m = model(Api::OpenAiCompletions, "hub", "m");
        m.reasoning = false;
        m.compat = json!({"extraBody": {"max_tokens": 1, "tool_choice": "auto", "messages": "over", "seed": 7}});
        m.request_transform = rt(json!({"extraBody": {"enable_thinking": true, "seed": 9, "x": 1}}));
        let b = crate::openai_completions::build_request(&m, &ctx(), &StreamOptions { reasoning: Some(Effort::High), ..Default::default() }).body;
        assert_eq!(b["messages"], "over", "compat.extraBody는 덮어쓴다(원본 Object.assign)");
        assert_eq!(b["seed"], 7, "requestTransform은 이미 있는 키를 덮지 않는다");
        assert_eq!(b["x"], 1);
        assert!(b.get("enable_thinking").is_none(), "추론 조절이 없는 모델은 추가 본문의 추론 필드도 지운다");
        assert!(b.get("tool_choice").is_none(), "도구가 없는 턴에는 tool_choice를 채우지 않는다");
        assert_ne!(b["max_tokens"], 1);
    }
}

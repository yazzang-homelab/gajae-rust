//! 재시도 정책(recon/02 §6.1~6.3): 대상 상태 코드, 지수 백오프 상수, Retry-After 파싱, 최대 횟수.

use regex::Regex;
use reqwest::header::HeaderMap;
use std::sync::LazyLock;

/// SDK 요청 재시도의 기본 최대 횟수(`resolveRetryBudget(requestMaxRetries, 5)`).
pub const DEFAULT_REQUEST_MAX_RETRIES: u32 = 5;
/// 스트림 시작 전 재시도의 기본 최대 횟수(`PROVIDER_MAX_RETRIES`).
pub const DEFAULT_STREAM_MAX_RETRIES: u32 = 3;
/// 백오프 기준 지연(ms): 2s, 4s, 8s.
pub const PROVIDER_BASE_DELAY_MS: u64 = 2_000;
/// 이 값보다 긴 서버 힌트(Retry-After 등)는 재시도하지 않는다(`*_RETRY_DELAY_CAP_MS`).
pub const RETRY_DELAY_CAP_MS: u64 = 60_000;

/// `status >= 500 || 408 || 429`.
pub fn is_retryable_status(status: u16) -> bool {
    status >= 500 || status == 408 || status == 429
}

/// 시도 번호(1부터)에 대한 백오프 지연: `2000 * 2^(attempt-1)`. 상한은 `RETRY_DELAY_CAP_MS`.
pub fn backoff_delay_ms(attempt: u32) -> u64 {
    let shift = attempt.saturating_sub(1).min(16);
    (PROVIDER_BASE_DELAY_MS << shift).min(RETRY_DELAY_CAP_MS)
}

/// SDK 요청 재시도 간격(Anthropic·OpenAI JS SDK `calculateDefaultRetryTimeoutMillis`): 0.5·1·2·4·8초에 0.75~1배 지터.
/// 연결 실패와 서버 힌트 없는 HTTP 재시도(5xx·408·429) 모두 이 간격이다(실측: 원본 503·ECONNRESET 간격 0.4~0.5·0.8~1·1.5~2·3.1~3.9·6.1~8초).
pub fn sdk_backoff_ms(attempt: u32) -> u64 {
    let base = (500u64 << attempt.saturating_sub(1).min(4)).min(8000) as f64;
    (base * (1.0 - rand::random::<f64>() * 0.25)) as u64
}

/// `resolveRetryBudget`: 미정이면 기본값.
pub fn resolve_retry_budget(value: Option<u32>, fallback: u32) -> u32 {
    value.unwrap_or(fallback)
}

static USAGE_LIMIT: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)monthly usage limit|usage limit reached|usage_limit_reached|out_of_credits|credits_required|usage credits are required|insufficient_quota|quota[ _]?exceeded|quota.?reached").ok()
});
static ANTHROPIC_ACCOUNT_LIMIT: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)request would exceed your account.?s rate limit|out_of_credits|credits_required|usage credits are required").ok());
static RETRYABLE_MESSAGE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)overloaded|rate.?limit|too many requests|service.?unavailable|server error|internal error|connection.?error|unable to connect|fetch failed|network error|stream stall|other side closed|socket connection (was )?closed unexpectedly").ok()
});
static NON_RETRYABLE_MESSAGE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)invalid|validation|bad request|unsupported|schema|missing required|not found|unauthorized|forbidden").ok()
});
static TIMEOUT_MESSAGE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)timeout|timed out|aborted").ok());

fn is_match(re: &LazyLock<Option<Regex>>, s: &str) -> bool {
    re.as_ref().is_some_and(|r| r.is_match(s))
}

/// 사용량 소진 429(재시도해도 소용없음). OpenAI/Anthropic 공통 본문 패턴.
pub fn is_usage_limit_error(body: &str) -> bool {
    is_match(&USAGE_LIMIT, body)
}

/// Anthropic 전용: 헤더 `anthropic-ratelimit-unified-overage-disabled-reason: out_of_credits`이거나
/// 본문이 `rate_limit_error` + 계정 한도/크레딧 소진.
pub fn is_anthropic_account_limit(headers: &HeaderMap, body: &str) -> bool {
    let overage = headers
        .get("anthropic-ratelimit-unified-overage-disabled-reason")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("out_of_credits"));
    overage || (body.contains("rate_limit_error") && is_match(&ANTHROPIC_ACCOUNT_LIMIT, body))
}

/// 메시지 문구로 일시 오류인지 판정(`isRetryableError`의 메시지 부분; 상태 코드는 `is_retryable_status`).
pub fn is_retryable_message(msg: &str) -> bool {
    if is_match(&TIMEOUT_MESSAGE, msg) {
        return true;
    }
    if is_match(&NON_RETRYABLE_MESSAGE, msg) {
        return false;
    }
    is_match(&RETRYABLE_MESSAGE, msg)
}

/// IMF-fixdate(`Sun, 06 Nov 1994 08:49:37 GMT`)를 epoch ms로.
pub(crate) fn parse_http_date_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    let rest = s.split_once(',').map(|(_, r)| r.trim())?;
    let mut it = rest.split_whitespace();
    let day: i64 = it.next()?.parse().ok()?;
    let month = match it.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = it.next()?.parse().ok()?;
    let mut hms = it.next()?.split(':');
    let h: i64 = hms.next()?.parse().ok()?;
    let m: i64 = hms.next()?.parse().ok()?;
    let sec: i64 = hms.next()?.parse().ok()?;
    // 시민력 → 일수(Howard Hinnant).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 24 + h) * 60 + m) * 60_000 + sec * 1000)
}

/// 응답 헤더에서 재시도 대기(ms)를 뽑는다. `retry-after-ms`, `retry-after`(초 또는 날짜),
/// `x-ratelimit-reset-ms`, `x-ratelimit-reset` 중 양수인 값의 최댓값. 값 크기로 epoch와 상대값을 구분한다.
pub fn retry_after_ms(headers: &HeaderMap, now_ms: u64) -> Option<u64> {
    let get = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).map(str::trim);
    let now = now_ms as f64;
    let mut best: Option<f64> = None;
    let mut consider = |v: f64| {
        if v.is_finite() && v > 0.0 {
            best = Some(best.map_or(v, |b| b.max(v)));
        }
    };
    if let Some(v) = get("retry-after-ms").and_then(|v| v.parse::<f64>().ok()) {
        consider(v);
    }
    if let Some(v) = get("retry-after") {
        if let Ok(secs) = v.parse::<f64>() {
            consider((secs * 1000.0).ceil());
        } else if let Some(date) = parse_http_date_ms(v) {
            consider(date as f64 - now);
        }
    }
    if let Some(v) = get("x-ratelimit-reset-ms").and_then(|v| v.parse::<f64>().ok()) {
        consider(if v > 1e12 { v - now } else { v });
    }
    if let Some(v) = get("x-ratelimit-reset").and_then(|v| v.parse::<f64>().ok()) {
        consider(if v > 1e9 { v * 1000.0 - now } else { v * 1000.0 });
    }
    best.map(|v| v.ceil() as u64)
}

/// 원본 `getShouldRetryFromHeaders`(`utils/retry-after.ts`): 서버의 명시적 `x-should-retry` 판정.
pub fn should_retry_from_headers(headers: &HeaderMap) -> Option<bool> {
    let value = headers.get("x-should-retry")?.to_str().ok()?.trim();
    match value {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

static ANTHROPIC_EXHAUST_MESSAGE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)request would exceed your account.?s rate limit|out_of_credits|credits_required|usage credits are required").ok());
static OPENAI_EXHAUST_BODY: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)monthly usage limit|usage limit reached|usage_limit_reached|out_of_credits|credits_required|usage credits are required|insufficient_quota|quota[ _]?exceeded|quota.?reached").ok()
});
static RATE_LIMIT_TYPE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)rate_limit_error").ok());

/// 원본 `isAnthropicUsageExhaustionResponse`(anthropic.ts): 상한을 넘는 대기·신용 소진·본문 패턴이면
//  429를 영구 사용량 소진으로 보고 `x-should-retry: false`를 심는다(요청 수준 재시도 중단).
pub fn is_anthropic_usage_exhaustion(headers: &HeaderMap, body: &str, retry_after: Option<u64>, cap_ms: u64) -> bool {
    if headers
        .get("anthropic-ratelimit-unified-overage-disabled-reason")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_lowercase() == "out_of_credits")
    {
        return true;
    }
    if retry_after.is_some_and(|ms| ms > cap_ms) {
        return true;
    }
    match serde_json::from_str::<serde_json::Value>(body) {
        Ok(v) => {
            fn get<'a>(o: &'a serde_json::Value, k: &str) -> Option<&'a str> {
                o.get(k).and_then(serde_json::Value::as_str)
            }
            let error = v.get("error").filter(|e| e.is_object());
            let ty = error.and_then(|e| get(e, "type")).or_else(|| get(&v, "type"));
            let msg = error.and_then(|e| get(e, "message")).or_else(|| get(&v, "message")).unwrap_or(body);
            ty.is_some_and(|t| is_match(&RATE_LIMIT_TYPE, t))
                && (is_match(&ANTHROPIC_EXHAUST_MESSAGE, msg) || is_match(&ANTHROPIC_EXHAUST_MESSAGE, body))
        }
        Err(_) => is_match(&ANTHROPIC_EXHAUST_MESSAGE, body),
    }
}

/// 원본 `isOpenAIUsageExhaustionResponse`(openai-bounded-rate-limits.ts). 본문을 고치지는 않는다.
pub fn is_openai_usage_exhaustion(body: &str, retry_after: Option<u64>, cap_ms: u64) -> bool {
    if retry_after.is_some_and(|ms| ms > cap_ms) {
        return true;
    }
    is_match(&OPENAI_EXHAUST_BODY, body)
}

/// 원본 `getSafeAnthropicHeaderEvidence`: `retry-after`·`retry-after-ms`·`anthropic-ratelimit-*`을 `name=value`로 모은다.
fn anthropic_header_evidence(headers: &HeaderMap) -> Vec<String> {
    let mut out = Vec::new();
    for (name, value) in headers {
        let n = name.as_str();
        if (n == "retry-after" || n == "retry-after-ms" || n.starts_with("anthropic-ratelimit-"))
            && let Ok(v) = value.to_str()
        {
            out.push(format!("{n}={v}"));
        }
    }
    out.sort();
    out
}

/// 원본 `appendAnthropicRateLimitEvidence`: 429 본문의 `error.message`(또는 `message`)에 헤더 증거를 붙인다.
pub fn append_anthropic_rate_limit_evidence(body: &str, headers: &HeaderMap) -> String {
    let evidence = anthropic_header_evidence(headers);
    if evidence.is_empty() {
        return body.to_string();
    }
    let suffix = format!(" Anthropic rate-limit evidence: {}", evidence.join(", "));
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(body)
        && let serde_json::Value::Object(parsed) = v
    {
        let error_message = parsed.get("error").and_then(|e| e.get("message")).and_then(serde_json::Value::as_str).map(str::to_string);
        if let Some(message) = error_message
            && parsed.get("error").is_some_and(|e| e.is_object())
            && !message.contains(&suffix)
        {
            // `{...error, message: message + suffix}` — 기존 키 순서를 지킨다(preserve_order).
            let mut parsed = parsed;
            if let Some(serde_json::Value::Object(error)) = parsed.get_mut("error") {
                error.insert("message".into(), serde_json::Value::String(format!("{message}{suffix}")));
            }
            return serde_json::to_string(&serde_json::Value::Object(parsed)).unwrap_or_else(|_| body.to_string());
        }
        let top_message = parsed.get("message").and_then(serde_json::Value::as_str).map(str::to_string);
        if let Some(message) = top_message
            && !message.contains(&suffix)
        {
            let mut parsed = parsed;
            parsed.insert("message".into(), serde_json::Value::String(format!("{message}{suffix}")));
            return serde_json::to_string(&serde_json::Value::Object(parsed)).unwrap_or_else(|_| body.to_string());
        }
    }
    if body.contains(&suffix) { body.to_string() } else { format!("{body}{suffix}") }
}

/// HTTP 오류 응답에 대한 재시도 결정.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryDecision {
    Retry { delay_ms: u64 },
    GiveUp,
}

/// `attempt`는 지금까지 시도한 횟수(첫 실패 직후 1). `max_retries`를 넘으면 포기한다.
/// 사용량 소진 429와 상한을 넘는 서버 힌트는 재시도하지 않는다.
pub fn decide_http_retry(status: u16, headers: &HeaderMap, body: &str, attempt: u32, max_retries: u32, anthropic: bool, now_ms: u64) -> RetryDecision {
    if attempt > max_retries || !is_retryable_status(status) {
        return RetryDecision::GiveUp;
    }
    if should_retry_from_headers(headers) == Some(false) {
        return RetryDecision::GiveUp;
    }
    if status == 429 && (is_usage_limit_error(body) || (anthropic && is_anthropic_account_limit(headers, body))) {
        return RetryDecision::GiveUp;
    }
    match retry_after_ms(headers, now_ms) {
        Some(hint) if hint > RETRY_DELAY_CAP_MS => RetryDecision::GiveUp,
        Some(hint) => RetryDecision::Retry { delay_ms: hint },
        None => RetryDecision::Retry { delay_ms: sdk_backoff_ms(attempt) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::{HeaderName, HeaderValue};

    fn hm(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn retryable_statuses() {
        for s in [408, 429, 500, 502, 529] {
            assert!(is_retryable_status(s), "{s}");
        }
        for s in [200, 400, 401, 403, 404, 413, 422] {
            assert!(!is_retryable_status(s), "{s}");
        }
    }

    #[test]
    fn backoff_is_2s_4s_8s_and_capped() {
        assert_eq!([1, 2, 3, 4].map(backoff_delay_ms), [2000, 4000, 8000, 16000]);
        assert_eq!(backoff_delay_ms(30), RETRY_DELAY_CAP_MS);
        assert_eq!(backoff_delay_ms(0), 2000);
    }

    #[test]
    fn retry_after_header_forms() {
        assert_eq!(retry_after_ms(&hm(&[("retry-after", "3")]), 0), Some(3000));
        assert_eq!(retry_after_ms(&hm(&[("retry-after", "1.2")]), 0), Some(1200));
        assert_eq!(retry_after_ms(&hm(&[("retry-after-ms", "250")]), 0), Some(250));
        assert_eq!(retry_after_ms(&hm(&[("retry-after", "0")]), 0), None);
        // 최댓값 선택
        assert_eq!(retry_after_ms(&hm(&[("retry-after", "1"), ("x-ratelimit-reset-ms", "5000")]), 0), Some(5000));
        // epoch 초(미래) → 상대값
        assert_eq!(retry_after_ms(&hm(&[("x-ratelimit-reset", "1700000010")]), 1_700_000_000_000), Some(10_000));
        // HTTP 날짜: 1994-11-06T08:49:37Z = 784111777 초
        assert_eq!(
            retry_after_ms(&hm(&[("retry-after", "Sun, 06 Nov 1994 08:49:37 GMT")]), 784_111_777_000 - 4_000),
            Some(4000)
        );
        assert_eq!(retry_after_ms(&hm(&[]), 0), None);
    }

    #[test]
    fn decisions() {
        let none = HeaderMap::new();
        assert!(matches!(decide_http_retry(429, &none, "", 1, 5, false, 0), RetryDecision::Retry { delay_ms: 375..=500 }));
        assert!(matches!(decide_http_retry(503, &none, "", 3, 5, false, 0), RetryDecision::Retry { delay_ms: 1500..=2000 }));
        assert_eq!(decide_http_retry(503, &none, "", 6, 5, false, 0), RetryDecision::GiveUp, "횟수 소진");
        assert_eq!(decide_http_retry(400, &none, "", 1, 5, false, 0), RetryDecision::GiveUp);
        assert_eq!(decide_http_retry(429, &none, r#"{"error":{"code":"insufficient_quota"}}"#, 1, 5, false, 0), RetryDecision::GiveUp);
        assert_eq!(decide_http_retry(429, &hm(&[("retry-after", "120")]), "", 1, 5, false, 0), RetryDecision::GiveUp);
        assert_eq!(decide_http_retry(429, &hm(&[("retry-after", "7")]), "", 1, 5, false, 0), RetryDecision::Retry { delay_ms: 7000 });
        assert_eq!(decide_http_retry(500, &hm(&[("x-should-retry", "false")]), "", 1, 5, false, 0), RetryDecision::GiveUp);
        let body = r#"{"type":"error","error":{"type":"rate_limit_error","message":"Request would exceed your account's rate limit"}}"#;
        assert_eq!(decide_http_retry(429, &none, body, 1, 5, true, 0), RetryDecision::GiveUp);
        assert!(matches!(decide_http_retry(429, &none, body, 1, 5, false, 0), RetryDecision::Retry { delay_ms: 375..=500 }));
        assert!(matches!(decide_http_retry(503, &none, "", 5, 5, false, 0), RetryDecision::Retry { delay_ms: 6000..=8000 }));
        assert_eq!(decide_http_retry(500, &none, "", 1, 0, false, 0), RetryDecision::GiveUp, "최대 0회");
    }

    #[test]
    fn message_classification() {
        assert!(is_retryable_message("Request timed out."));
        assert!(is_retryable_message("Overloaded"));
        assert!(is_retryable_message("socket connection closed unexpectedly"));
        assert!(!is_retryable_message("invalid request: bad schema"));
        assert!(!is_retryable_message("something odd"));
    }

    #[test]
    fn anthropic_usage_exhaustion() {
        let body = r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;
        // 상한을 넘는 retry-after는 본문과 무관하게 소진.
        assert!(is_anthropic_usage_exhaustion(&HeaderMap::new(), body, Some(1000), 120));
        assert!(!is_anthropic_usage_exhaustion(&HeaderMap::new(), body, Some(1000), 60_000));
        assert!(!is_anthropic_usage_exhaustion(&HeaderMap::new(), body, None, 120));
        // 신용 소진 헤더.
        let h = hm(&[("anthropic-ratelimit-unified-overage-disabled-reason", "OUT_OF_CREDITS")]);
        assert!(is_anthropic_usage_exhaustion(&h, "{}", None, 120));
        // 본문 패턴: rate_limit_error 타입 + 소진 문구.
        let spent = r#"{"type":"error","error":{"type":"rate_limit_error","message":"Request would exceed your account's rate limit"}}"#;
        assert!(is_anthropic_usage_exhaustion(&HeaderMap::new(), spent, None, 120));
        // 타입이 다르면 소진이 아니다.
        let other = r#"{"type":"error","error":{"type":"server_error","message":"out_of_credits"}}"#;
        assert!(!is_anthropic_usage_exhaustion(&HeaderMap::new(), other, None, 120));
        // 파싱 불가 본문은 정규식만 본다.
        assert!(is_anthropic_usage_exhaustion(&HeaderMap::new(), "oops out_of_credits", None, 120));
    }

    #[test]
    fn openai_usage_exhaustion() {
        assert!(is_openai_usage_exhaustion("slow", Some(1000), 120));
        assert!(!is_openai_usage_exhaustion("slow", Some(1000), 60_000));
        assert!(is_openai_usage_exhaustion(r#"{"error":{"code":"insufficient_quota"}}"#, None, 120));
        assert!(!is_openai_usage_exhaustion("slow down", None, 120));
    }

    #[test]
    fn anthropic_evidence_appends_to_error_message() {
        let body = r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;
        let h = hm(&[("retry-after", "1"), ("content-type", "application/json")]);
        let out = append_anthropic_rate_limit_evidence(body, &h);
        // 원본 JSON.stringify: error.message에 증거가 붙고 키 순서는 유지된다.
        assert_eq!(out, r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down Anthropic rate-limit evidence: retry-after=1"}}"#);
        // 증거 헤더가 없으면 그대로.
        assert_eq!(append_anthropic_rate_limit_evidence(body, &HeaderMap::new()), body);
        // 최상위 message만 있는 본문.
        let flat = r#"{"type":"error","message":"slow"}"#;
        assert_eq!(append_anthropic_rate_limit_evidence(flat, &h), r#"{"type":"error","message":"slow Anthropic rate-limit evidence: retry-after=1"}"#);
        // 파싱 불가 본문은 뒤에 붙인다.
        assert_eq!(append_anthropic_rate_limit_evidence("nope", &h), "nope Anthropic rate-limit evidence: retry-after=1");
    }

    #[test]
    fn credits_required_and_should_retry_header() {
        let h_false = hm(&[("x-should-retry", "false")]);
        let h_true = hm(&[("x-should-retry", "true")]);
        assert_eq!(should_retry_from_headers(&h_false), Some(false));
        assert_eq!(should_retry_from_headers(&h_true), Some(true));
        assert_eq!(should_retry_from_headers(&HeaderMap::new()), None);

        let body = r#"{"type":"error","error":{"type":"rate_limit_error","code":"credits_required","message":"Usage credits are required for this model."}}"#;
        assert!(is_anthropic_usage_exhaustion(&HeaderMap::new(), body, None, 60_000));
        assert!(is_usage_limit_error("Third-party quota reached. Resets in 2h5m54s."));
    }
}

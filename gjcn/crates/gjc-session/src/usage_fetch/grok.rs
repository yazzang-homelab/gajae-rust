//! 원본 `usage/grok-cli.ts`: `{base}/billing`(월 크레딧)과 `{base}/billing?format=credits`(주간 크레딧)를 읽는다.
//! 자격 보호를 위해 주소는 `https://cli-chat-proxy.grok.com`만 쓰고, 다른 주소 재정의는 무시한다.
//! 주 요청의 연결 실패·잘못된 본문은 오류로 던지고, 주간 요청의 오류는 무시한다.

use super::*;

const DEFAULT_BASE_URL: &str = "https://cli-chat-proxy.grok.com/v1";
const ALLOWED_HOST: &str = "cli-chat-proxy.grok.com";
const WEEKLY_WINDOW_MS: f64 = 7.0 * 86_400_000.0;

struct Billing {
    monthly_limit: f64,
    used: f64,
    period_end: f64,
}

struct Weekly {
    percent: f64,
    period_end: f64,
}

fn finite(v: Option<&Value>) -> Option<f64> {
    v?.as_f64().filter(|f| f.is_finite())
}

fn period_end(config: &Map<String, Value>) -> Option<f64> {
    config.get("billingPeriodEnd")?.as_str().and_then(js_date_parse)
}

/// 원본 `parseGrokCliBillingUsage`(실패는 `None`).
fn parse_billing(payload: &Value) -> Option<Billing> {
    let config = payload.get("config")?.as_object()?;
    let val = |k: &str| finite(config.get(k).and_then(|v| v.as_object()).and_then(|o| o.get("val")));
    Some(Billing { monthly_limit: val("monthlyLimit")?, used: val("used")?, period_end: period_end(config)? })
}

/// 원본 `parseGrokCliWeeklyBillingUsage`.
fn parse_weekly(payload: &Value) -> Option<Weekly> {
    let config = payload.get("config")?.as_object()?;
    let period_type = config.get("currentPeriod").and_then(Value::as_object).and_then(|p| p.get("type"));
    if period_type.and_then(Value::as_str) != Some("USAGE_PERIOD_TYPE_WEEKLY") {
        return None;
    }
    let period_end = period_end(config)?;
    let percent = match config.get("creditUsagePercent") {
        None => 0.0,
        v => finite(v)?,
    };
    Some(Weekly { percent, period_end })
}

/// 원본 `normalizeGrokBaseUrl`.
fn normalize_base_url(base_url: Option<&str>) -> String {
    let trimmed = base_url.map(str::trim).filter(|s| !s.is_empty()).unwrap_or(DEFAULT_BASE_URL);
    let normalized = trimmed.trim_end_matches('/');
    let allowed = reqwest::Url::parse(normalized).is_ok_and(|u| u.scheme() == "https" && u.host_str().is_some_and(|h| h.eq_ignore_ascii_case(ALLOWED_HOST)));
    if allowed { normalized.to_string() } else { DEFAULT_BASE_URL.to_string() }
}

/// JS 숫자 문자열.
fn num_text(v: f64) -> String {
    js_num(v).to_string()
}

fn status(percent: f64) -> &'static str {
    if percent >= 95.0 {
        "exhausted"
    } else if percent >= 80.0 {
        "warning"
    } else {
        "ok"
    }
}

/// 원본 `buildMonthlyUsageLimit`.
fn monthly_limit(b: &Billing, now: f64) -> Value {
    let used_fraction = if b.monthly_limit > 0.0 { b.used / b.monthly_limit } else { 0.0 };
    let percent = used_fraction * 100.0;
    let hours = ((b.period_end - now) / 3_600_000.0 + 0.5).floor().max(0.0);
    json!({
        "id": "grok-build:7d",
        "label": "SuperGrok monthly credits",
        "scope": {"provider": "grok-build", "shared": true, "windowId": "7d"},
        "window": {"id": "7d", "label": "Monthly credits", "resetsAt": js_num(b.period_end)},
        "amount": {"unit": "percent", "used": js_num(percent), "limit": 100, "remaining": js_num((100.0 - percent).max(0.0)), "usedFraction": js_num(used_fraction), "remainingFraction": js_num((1.0 - used_fraction).max(0.0))},
        "status": status(percent),
        "notes": [format!("{}/{} credits used", num_text(b.used), num_text(b.monthly_limit)), format!("resets in {}h", num_text(hours))],
    })
}

/// 원본 `buildWeeklyUsageLimit`.
fn weekly_limit(w: &Weekly) -> Value {
    let percent = w.percent.clamp(0.0, 100.0);
    let used_fraction = percent / 100.0;
    json!({
        "id": "grok-build:weekly",
        "label": "SuperGrok weekly credits",
        "scope": {"provider": "grok-build", "shared": true, "windowId": "weekly"},
        "window": {"id": "weekly", "label": "Weekly", "durationMs": js_num(WEEKLY_WINDOW_MS), "resetsAt": js_num(w.period_end)},
        "amount": {"unit": "percent", "used": js_num(percent), "limit": 100, "remaining": js_num(100.0 - percent), "usedFraction": js_num(used_fraction), "remainingFraction": js_num(1.0 - used_fraction)},
        "status": status(percent),
        "notes": [format!("{}% used", num_text(percent))],
    })
}

fn billing_get(url: &str, token: &str) -> reqwest::RequestBuilder {
    client().get(url).header("Authorization", format!("Bearer {token}")).header("x-xai-token-auth", "xai-grok-cli").header("accept", "application/json")
}

/// 원본 `grokCliUsageProvider.fetchUsage`.
pub(super) async fn fetch(request: &UsageRequest) -> ProviderResult {
    // `accessToken ?? apiKey ?? $credentialEnv("GROK_CLI_OAUTH_TOKEN")`, 그 뒤 trim(빈 값은 토큰 없음).
    let env = std::env::var("GROK_CLI_OAUTH_TOKEN").ok();
    let token = data_str(&request.data, "access").or(data_str(&request.data, "key")).or(env.as_deref()).map(str::trim).filter(|t| !t.is_empty());
    let Some(token) = token else { return Ok(None) };
    let base = normalize_base_url(request.base_url.as_deref());
    let resp = billing_get(&format!("{base}/billing"), token).send().await.map_err(|e| net_failed(&e))?;
    if !resp.status().is_success() {
        return Ok(None);
    }
    let payload = json_body(resp).await?;
    let Some(billing) = parse_billing(&payload) else { return Ok(None) };
    let now = now_ms().floor();
    let mut weekly = None;
    if let Ok(resp) = billing_get(&format!("{base}/billing?format=credits"), token).send().await
        && resp.status().is_success()
        && let Ok(body) = json_body(resp).await
    {
        weekly = parse_weekly(&body);
    }
    let mut limits = Vec::new();
    if billing.monthly_limit > 0.0 {
        limits.push(monthly_limit(&billing, now));
    }
    if let Some(w) = &weekly {
        limits.push(weekly_limit(w));
    }
    if limits.is_empty() {
        return Ok(None);
    }
    let metadata = obj(vec![
        ("email", data_str(&request.data, "email").map(|s| json!(s))),
        ("accountId", data_str(&request.data, "accountId").map(|s| json!(s))),
        ("subscription", Some(json!(true))),
    ]);
    Ok(Some(json!({"provider": "grok-build", "fetchedAt": js_num(now), "limits": limits, "metadata": metadata, "raw": payload})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 허용_주소_밖의_재정의는_무시한다() {
        assert_eq!(normalize_base_url(None), DEFAULT_BASE_URL);
        assert_eq!(normalize_base_url(Some("http://127.0.0.1:9/v1")), DEFAULT_BASE_URL);
        assert_eq!(normalize_base_url(Some(" https://CLI-chat-proxy.grok.com/v2// ")), "https://CLI-chat-proxy.grok.com/v2");
    }

    #[test]
    fn 청구_본문을_한도로_옮긴다() {
        let b = parse_billing(&json!({"config": {"monthlyLimit": {"val": 200}, "used": {"val": 170}, "billingPeriodEnd": "2030-01-01T00:00:00Z"}})).unwrap();
        let end = b.period_end;
        let m = monthly_limit(&b, end - 3.4 * 3_600_000.0);
        assert_eq!(m["amount"]["used"], json!(85));
        assert_eq!(m["status"], "warning");
        assert_eq!(m["notes"], json!(["170/200 credits used", "resets in 3h"]));
        assert!(parse_billing(&json!({"config": {"monthlyLimit": {"val": "1"}, "used": {"val": 1}, "billingPeriodEnd": "2030-01-01"}})).is_none());
        let w = parse_weekly(&json!({"config": {"currentPeriod": {"type": "USAGE_PERIOD_TYPE_WEEKLY"}, "billingPeriodEnd": "2030-01-01T00:00:00Z"}})).unwrap();
        assert_eq!(weekly_limit(&w)["notes"], json!(["0% used"]));
        assert!(parse_weekly(&json!({"config": {"currentPeriod": {"type": "USAGE_PERIOD_TYPE_WEEKLY"}, "billingPeriodEnd": "2030-01-01T00:00:00Z", "creditUsagePercent": null}})).is_none());
    }
}

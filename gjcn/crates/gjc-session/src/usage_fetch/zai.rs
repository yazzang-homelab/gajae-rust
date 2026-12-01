//! 원본 `usage/zai.ts`: API 키로 쿼터 한도(`/api/monitor/usage/quota/limit`)를 읽고, 7일 모델 사용량을 메타데이터에 붙인다.
//! 요청 오류는 모두 잡아 `null`로 돌린다.

use super::*;

const DEFAULT_ENDPOINT: &str = "https://api.z.ai";
const QUOTA_PATH: &str = "/api/monitor/usage/quota/limit";
const MODEL_USAGE_PATH: &str = "/api/monitor/usage/model-usage";
const SEVEN_DAYS_MS: f64 = 7.0 * 86_400_000.0;

/// 원본 `normalizeZaiBaseUrl`: 주소의 origin만 쓴다.
fn normalize_base_url(base_url: Option<&str>) -> String {
    let Some(t) = base_url.map(str::trim).filter(|s| !s.is_empty()) else { return DEFAULT_ENDPOINT.into() };
    match reqwest::Url::parse(t) {
        Ok(u) => u.origin().ascii_serialization(),
        Err(_) => DEFAULT_ENDPOINT.into(),
    }
}

fn parse_millis(v: Option<&Value>) -> Option<f64> {
    js_number(v).map(|n| if n > 1_000_000_000_000.0 { n } else { n * 1000.0 })
}

/// 원본 `buildUsageAmount`: (금액, 사용 비율).
fn amount(used: Option<f64>, limit: Option<f64>, remaining: Option<f64>, percentage: Option<f64>, unit: &str) -> (Value, Option<f64>) {
    let frac = match (percentage, used, limit) {
        (Some(p), _, _) => Some((p / 100.0).clamp(0.0, 1.0)),
        (None, Some(u), Some(l)) if l > 0.0 => Some((u / l).min(1.0)),
        _ => None,
    };
    let rem = frac.map(|f| (1.0 - f).max(0.0));
    (
        obj(vec![("used", opt_num(used)), ("limit", opt_num(limit)), ("remaining", opt_num(remaining)), ("usedFraction", opt_num(frac)), ("remainingFraction", opt_num(rem)), ("unit", Some(json!(unit)))]),
        frac,
    )
}

fn status(frac: Option<f64>) -> Option<Value> {
    frac.map(|f| json!(if f >= 1.0 { "exhausted" } else if f >= 0.9 { "warning" } else { "ok" }))
}

/// 원본 `formatDate`: 현지 시각 `YYYY-MM-DD+HH:MM:SS`.
fn format_date(ms: f64) -> String {
    use chrono::TimeZone;
    chrono::Local.timestamp_millis_opt(ms as i64).single().map(|d| d.format("%Y-%m-%d+%H:%M:%S").to_string()).unwrap_or_default()
}

/// `encodeURIComponent`.
fn encode_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn get(url: &str, key: &str) -> reqwest::RequestBuilder {
    client().get(url).header("Authorization", key).header("Content-Type", "application/json").header("User-Agent", "OpenCode-Status-Plugin/1.0")
}

/// 원본 `fetchZaiUsage`.
pub(super) async fn fetch(request: &UsageRequest) -> ProviderResult {
    if request.kind != "api_key" {
        return Ok(None);
    }
    let Some(key) = data_str(&request.data, "key").filter(|k| !k.is_empty()) else { return Ok(None) };
    let base = normalize_base_url(request.base_url.as_deref());
    let url = format!("{base}{QUOTA_PATH}");
    let Ok(resp) = get(&url, key).send().await else { return Ok(None) };
    if !resp.status().is_success() {
        return Ok(None);
    }
    let Ok(payload) = json_body(resp).await else { return Ok(None) };
    if payload.get("success") != Some(&json!(true)) {
        return Ok(None);
    }
    let items = payload.get("data").and_then(|d| d.get("limits")).and_then(Value::as_array).cloned().unwrap_or_default();
    let mut limits = Vec::new();
    for item in &items {
        let Some(item) = item.as_object() else { continue };
        let Some(kind) = item.get("type").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
        let (id, label, unit) = match kind {
            "TOKENS_LIMIT" => ("zai:tokens", "ZAI Token Quota", "tokens"),
            "TIME_LIMIT" => ("zai:requests", "ZAI Request Quota", "requests"),
            _ => continue,
        };
        let (amt, frac) = amount(js_number(item.get("currentValue")), js_number(item.get("usage")), js_number(item.get("remaining")), js_number(item.get("percentage")), unit);
        let window = obj(vec![("id", Some(json!("quota"))), ("label", Some(json!("Quota"))), ("durationMs", Some(js_num(SEVEN_DAYS_MS))), ("resetsAt", opt_num(parse_millis(item.get("nextResetTime"))))]);
        limits.push(obj(vec![
            ("id", Some(json!(id))),
            ("label", Some(json!(label))),
            ("scope", Some(json!({"provider": request.provider, "windowId": "quota", "shared": true}))),
            ("window", Some(window)),
            ("amount", Some(amt)),
            ("status", status(frac)),
        ]));
    }
    if limits.is_empty() {
        return Ok(None);
    }
    let mut metadata = obj(vec![
        ("endpoint", Some(json!(url))),
        ("accountId", data_str(&request.data, "accountId").map(|s| json!(s))),
        ("email", data_str(&request.data, "email").map(|s| json!(s))),
    ]);
    let fetched_at = now_ms().floor();
    let now = now_ms();
    let model_url = format!(
        "{base}{MODEL_USAGE_PATH}?startTime={}&endTime={}",
        encode_component(&format_date(now - SEVEN_DAYS_MS)),
        encode_component(&format_date(now))
    );
    if let Ok(resp) = get(&model_url, key).send().await
        && resp.status().is_success()
        && let Ok(v @ Value::Object(_)) = json_body(resp).await
    {
        metadata["modelUsage"] = v;
    }
    Ok(Some(json!({"provider": request.provider, "fetchedAt": js_num(fetched_at), "limits": limits, "metadata": metadata, "raw": payload})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 주소는_origin만_쓴다() {
        assert_eq!(normalize_base_url(Some("https://api.z.ai/api/coding/paas/v4/")), "https://api.z.ai");
        assert_eq!(normalize_base_url(Some("not a url")), DEFAULT_ENDPOINT);
        assert_eq!(normalize_base_url(None), DEFAULT_ENDPOINT);
    }

    #[test]
    fn 비율은_백분율이_우선이다() {
        let (a, f) = amount(Some(5.0), Some(10.0), None, Some(120.0), "tokens");
        assert_eq!(f, Some(1.0));
        assert_eq!(a, json!({"used": 5, "limit": 10, "usedFraction": 1, "remainingFraction": 0, "unit": "tokens"}));
        assert_eq!(encode_component("2026-01-05+03:04:05"), "2026-01-05%2B03%3A04%3A05");
    }
}

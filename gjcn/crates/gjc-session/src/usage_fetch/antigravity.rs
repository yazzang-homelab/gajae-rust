//! 원본 `usage/google-antigravity.ts`: `fetchAvailableModels`(모델별 쿼터)와 `retrieveUserQuotaSummary`(풀별 5시간·주간 버킷)를
//! 함께 읽어 쿼터 풀(Claude/GPT-OSS·Gemini·Gemini Argon) 한도로 옮긴다. 주 요청의 연결 실패·잘못된 본문은 오류로 던지고,
//! 요약 요청의 오류는 빈 요약으로 접는다.

use super::*;
use crate::usage_rank::antigravity_pool;

const DEFAULT_ENDPOINT: &str = "https://daily-cloudcode-pa.googleapis.com";
const FIVE_HOUR_MS: f64 = 5.0 * 3_600_000.0;
const WEEKLY_MS: f64 = 7.0 * 86_400_000.0;
const FIVE_HOUR_HORIZON_SKEW_MS: f64 = 5.0 * 60_000.0;

/// 원본 `getAntigravityUserAgent`.
pub(crate) fn user_agent() -> String {
    std::env::var("PI_AI_ANTIGRAVITY_USER_AGENT")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "antigravity/cli/1.3.4 (os_type=darwin; arch=arm64; aidev_client; auth_method=oauth)".into())
}

/// 원본 `AntigravityQuotaInfo`.
#[derive(Clone, Default)]
struct QuotaInfo {
    /// 원값(`remainingFraction`): 숫자가 아니면 비율 없음.
    remaining: Option<Value>,
    reset_time: Option<String>,
    tier: Option<String>,
    window_id: Option<String>,
    window_label: Option<Value>,
}

fn quota_info(v: &Value, tier: Option<&str>) -> QuotaInfo {
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    QuotaInfo {
        remaining: v.get("remainingFraction").filter(|x| !x.is_null()).cloned(),
        reset_time: s("resetTime"),
        tier: tier.map(str::to_string).or_else(|| s("tier")),
        window_id: s("windowId"),
        window_label: v.get("windowLabel").filter(|x| !x.is_null()).cloned(),
    }
}

fn is_agent_quota_model(model_id: &str) -> bool {
    !(model_id.starts_with("tab_") || model_id.starts_with("chat_"))
}

/// 원본 `antigravityQuotaPoolLabel`.
fn pool_label(model_id: &str) -> String {
    match antigravity_pool(model_id) {
        Some("claude-gpt") => "Claude / GPT-OSS".into(),
        Some("gemini-argon") => "Gemini Argon".into(),
        Some("gemini") => "Gemini".into(),
        _ => model_id.into(),
    }
}

fn clamp_fraction(v: Option<f64>) -> Option<f64> {
    v.filter(|f| f.is_finite()).map(|f| f.clamp(0.0, 1.0))
}

/// 원본 `parseWindow`.
fn parse_window(info: &QuotaInfo, now: f64) -> Option<Value> {
    let reset = js_date_parse(info.reset_time.as_deref().filter(|s| !s.is_empty())?)?;
    let label = |default: &str| info.window_label.clone().unwrap_or_else(|| json!(default));
    let five = || json!({"id": "5h", "label": label("5 Hour"), "durationMs": js_num(FIVE_HOUR_MS), "resetsAt": js_num(reset)});
    let week = || json!({"id": "7d", "label": label("7 Day"), "durationMs": js_num(WEEKLY_MS), "resetsAt": js_num(reset)});
    let explicit = info.window_id.as_deref().map(str::trim);
    let normalized = explicit.map(str::to_lowercase);
    match normalized.as_deref() {
        Some("5h") => return Some(five()),
        Some("7d") | Some("weekly") => return Some(week()),
        _ => {}
    }
    if let Some(id) = explicit.filter(|id| !id.is_empty() && normalized.as_deref() != Some("default")) {
        return Some(json!({"id": id, "label": info.window_label.clone().unwrap_or_else(|| json!(id)), "resetsAt": js_num(reset)}));
    }
    Some(if reset - now <= FIVE_HOUR_MS + FIVE_HOUR_HORIZON_SKEW_MS { five() } else { week() })
}

/// 원본 `buildAmount`: (금액, 남은 비율).
fn build_amount(info: &QuotaInfo, has_valid_reset: bool) -> (Value, Option<f64>) {
    let reported = match &info.remaining {
        None => has_valid_reset.then_some(0.0),
        Some(Value::Number(n)) => n.as_f64(),
        Some(_) => None,
    };
    let Some(rem) = clamp_fraction(reported) else { return (json!({"unit": "percent"}), None) };
    let used = clamp_fraction(Some(1.0 - rem));
    let amount = obj(vec![
        ("unit", Some(json!("percent"))),
        ("remainingFraction", Some(js_num(rem))),
        ("usedFraction", opt_num(used)),
        ("remaining", Some(js_num(rem * 100.0))),
        ("used", opt_num(used.map(|u| u * 100.0))),
        ("limit", Some(json!(100))),
    ]);
    (amount, Some(rem))
}

fn status(rem: Option<f64>) -> &'static str {
    match rem {
        None => "unknown",
        Some(r) if r <= 0.0 => "exhausted",
        Some(r) if r <= 0.1 => "warning",
        _ => "ok",
    }
}

/// 원본 `normalizeQuotaInfos`.
fn normalize_infos(info: &Value) -> Vec<QuotaInfo> {
    let mut out = Vec::new();
    match info.get("quotaInfo") {
        Some(Value::Array(items)) => out.extend(items.iter().map(|v| quota_info(v, None))),
        Some(v) if is_truthy(v) => out.push(quota_info(v, None)),
        _ => {}
    }
    if let Some(Value::Array(items)) = info.get("quotaInfos") {
        out.extend(items.iter().map(|v| quota_info(v, None)));
    }
    if let Some(Value::Object(by_tier)) = info.get("quotaInfoByTier") {
        for (tier, value) in by_tier {
            let tier = (!tier.is_empty()).then_some(tier.as_str());
            match value {
                Value::Array(items) => out.extend(items.iter().map(|v| quota_info(v, tier))),
                v if is_truthy(v) => out.push(quota_info(v, tier)),
                _ => {}
            }
        }
    }
    out
}

fn is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// 원본 `modelQuotaSignature`.
fn signature(info: &Value, now: f64) -> String {
    normalize_infos(info)
        .iter()
        .map(|q| {
            let win = parse_window(q, now);
            let reset = win.as_ref().and_then(|w| w.get("resetsAt")).and_then(Value::as_f64);
            let (amount, _) = build_amount(q, reset.is_some());
            let used = amount.get("usedFraction").and_then(Value::as_f64).unwrap_or(-1.0);
            format!(
                "{}|{}|{}|{}",
                q.tier.as_deref().unwrap_or(""),
                win.as_ref().and_then(|w| w.get("id")).and_then(Value::as_str).unwrap_or(""),
                reset.map_or_else(|| "0".to_string(), |r| js_num(r).to_string()),
                js_num((used * 10_000.0 + 0.5).floor())
            )
        })
        .collect::<Vec<_>>()
        .join(";")
}

#[derive(Default)]
struct Summary {
    gemini: Vec<QuotaInfo>,
    claude_gpt: Vec<QuotaInfo>,
    gemini_argon: Vec<QuotaInfo>,
}

fn request(url: &str, token: &str, project: &str) -> reqwest::RequestBuilder {
    client()
        .post(url)
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .header("User-Agent", user_agent())
        .body(json!({"project": project}).to_string())
}

/// 원본 `fetchQuotaSummary`: 오류는 빈 요약.
async fn fetch_summary(base: &str, token: &str, project: &str) -> Summary {
    let Ok(resp) = request(&format!("{base}/v1internal:retrieveUserQuotaSummary"), token, project).send().await else { return Summary::default() };
    if !resp.status().is_success() {
        return Summary::default();
    }
    let Ok(data) = json_body(resp).await else { return Summary::default() };
    let mut out = Summary::default();
    let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    for group in data.get("groups").and_then(Value::as_array).into_iter().flatten() {
        let group_name = text(group, "displayName").to_lowercase();
        for bucket in group.get("buckets").and_then(Value::as_array).into_iter().flatten() {
            let bucket_id = text(bucket, "bucketId").to_lowercase();
            let raw_window = text(bucket, "window").trim().to_lowercase();
            let window_id = if raw_window == "5h" || bucket_id.ends_with("-5h") {
                "5h"
            } else if raw_window == "weekly" || raw_window == "7d" || bucket_id.ends_with("-weekly") {
                "7d"
            } else {
                continue;
            };
            let quota = QuotaInfo {
                remaining: bucket.get("remainingFraction").filter(|x| !x.is_null()).cloned(),
                reset_time: bucket.get("resetTime").and_then(Value::as_str).map(str::to_string),
                tier: None,
                window_id: Some(window_id.into()),
                window_label: Some(json!(if window_id == "5h" { "5 Hour" } else { "7 Day" })),
            };
            if bucket_id.starts_with("gemini-argon") || group_name.contains("argon") {
                out.gemini_argon.push(quota);
            } else if bucket_id.starts_with("3p-") || group_name.contains("claude") || group_name.contains("gpt") {
                out.claude_gpt.push(quota);
            } else if bucket_id.starts_with("gemini-") || group_name.contains("gemini") {
                out.gemini.push(quota);
            }
        }
    }
    for list in [&mut out.gemini, &mut out.claude_gpt, &mut out.gemini_argon] {
        list.sort_by_key(|q| q.window_id.as_deref() != Some("5h"));
    }
    out
}

/// 원본 `fetchAntigravityUsage`.
pub(super) async fn fetch(request_: &UsageRequest) -> ProviderResult {
    let data = &request_.data;
    let Some(project) = data_str(data, "projectId").filter(|p| !p.is_empty()) else { return Ok(None) };
    let now = now_ms().floor();
    let Some(token) = data_str(data, "access").filter(|s| !s.is_empty()) else { return Ok(None) };
    if data.get("expires").and_then(Value::as_f64).is_some_and(|e| e <= now_ms()) {
        return Ok(None);
    }
    let base = request_.base_url.as_deref().map(|b| b.trim_end_matches('/')).filter(|b| !b.is_empty()).unwrap_or(DEFAULT_ENDPOINT).to_string();
    let url = format!("{base}/v1internal:fetchAvailableModels");
    let (resp, summary) = tokio::join!(request(&url, token, project).send(), fetch_summary(&base, token, project));
    let resp = resp.map_err(|e| net_failed(&e))?;
    if !resp.status().is_success() {
        return Ok(None);
    }
    let body = json_body(resp).await?;
    let models: Vec<(String, Value)> = body.get("models").and_then(Value::as_object).map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect()).unwrap_or_default();
    let has_summary = !summary.gemini.is_empty() || !summary.claude_gpt.is_empty() || !summary.gemini_argon.is_empty();
    let eligible = |id: &str, info: &Value| info.get("isInternal") != Some(&json!(true)) && is_agent_quota_model(id);
    let general_gemini: std::collections::HashSet<String> =
        models.iter().filter(|(id, info)| eligible(id, info) && antigravity_pool(id) == Some("gemini")).map(|(_, info)| signature(info, now)).collect();
    let account = data_str(data, "accountId");
    let mut limits = Vec::new();
    for (model_id, info) in &models {
        if !eligible(model_id, info) {
            continue;
        }
        let pool = antigravity_pool(model_id);
        let custom = info.get("quotaInfoByTier").is_some_and(is_truthy);
        let mut argon_shares = false;
        let infos = if !custom && pool == Some("claude-gpt") && !summary.claude_gpt.is_empty() {
            summary.claude_gpt.clone()
        } else if !custom && pool == Some("gemini") && !summary.gemini.is_empty() {
            summary.gemini.clone()
        } else if !custom && pool == Some("gemini-argon") && has_summary {
            if !summary.gemini_argon.is_empty() {
                summary.gemini_argon.clone()
            } else if !summary.gemini.is_empty() {
                argon_shares = true;
                summary.gemini.clone()
            } else {
                normalize_infos(info)
            }
        } else {
            if pool == Some("gemini-argon") && general_gemini.contains(&signature(info, now)) {
                argon_shares = true;
            }
            normalize_infos(info)
        };
        for q in &infos {
            let window = parse_window(q, now);
            let reset = window.as_ref().and_then(|w| w.get("resetsAt")).and_then(Value::as_f64);
            let (amount, rem) = build_amount(q, reset.is_some());
            let base_label = if argon_shares { "Gemini".to_string() } else { pool_label(model_id) };
            let label = match &q.tier {
                Some(t) => format!("{base_label} ({t})"),
                None => base_label,
            };
            let window_id = window.as_ref().and_then(|w| w.get("id")).and_then(Value::as_str).unwrap_or("default").to_string();
            let scope = obj(vec![
                ("provider", Some(json!(request_.provider))),
                ("accountId", account.map(|a| json!(a))),
                ("projectId", Some(json!(project))),
                ("modelId", Some(json!(model_id))),
                ("tier", q.tier.as_ref().map(|t| json!(t))),
                ("windowId", Some(json!(window_id))),
            ]);
            limits.push(obj(vec![
                ("id", Some(json!(format!("{model_id}:{}:{window_id}", q.tier.as_deref().unwrap_or("default"))))),
                ("label", Some(json!(label))),
                ("scope", Some(scope)),
                ("window", window),
                ("amount", Some(amount)),
                ("status", Some(json!(status(rem)))),
            ]));
        }
    }
    let metadata = obj(vec![
        ("endpoint", Some(json!(url))),
        ("projectId", Some(json!(project))),
        ("email", data_str(data, "email").filter(|s| !s.is_empty()).map(|s| json!(s))),
        ("accountId", account.filter(|s| !s.is_empty()).map(|s| json!(s))),
    ]);
    Ok(Some(json!({"provider": request_.provider, "fetchedAt": js_num(now), "limits": limits, "metadata": metadata, "raw": body})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 창은_초기화까지_남은_시간으로_가른다() {
        let now = 1_000_000_000_000.0;
        let iso = |ms: f64| chrono::DateTime::from_timestamp_millis(ms as i64).unwrap().to_rfc3339();
        let q = |reset: f64, id: Option<&str>| QuotaInfo { reset_time: Some(iso(reset)), window_id: id.map(str::to_string), ..Default::default() };
        assert_eq!(parse_window(&q(now + FIVE_HOUR_MS + 60_000.0, None), now).unwrap()["id"], "5h");
        assert_eq!(parse_window(&q(now + FIVE_HOUR_MS + 600_000.0, None), now).unwrap()["id"], "7d");
        assert_eq!(parse_window(&q(now, Some(" Weekly ")), now).unwrap()["id"], "7d");
        let custom = parse_window(&q(now, Some("Daily")), now).unwrap();
        assert_eq!(custom, json!({"id": "Daily", "label": "Daily", "resetsAt": now as i64}));
        assert!(parse_window(&QuotaInfo::default(), now).is_none());
    }

    #[test]
    fn 비율이_빠진_소진_풀은_0으로_본다() {
        let q = QuotaInfo { reset_time: Some("2030-01-01T00:00:00Z".into()), ..Default::default() };
        let (a, rem) = build_amount(&q, true);
        assert_eq!(rem, Some(0.0));
        assert_eq!(a, json!({"unit": "percent", "remainingFraction": 0, "usedFraction": 1, "remaining": 0, "used": 100, "limit": 100}));
        assert_eq!(status(rem), "exhausted");
        let (a, rem) = build_amount(&QuotaInfo { remaining: Some(json!("0.5")), ..Default::default() }, false);
        assert_eq!((a, rem), (json!({"unit": "percent"}), None));
        assert_eq!(pool_label("gemini-4-argon"), "Gemini Argon");
        assert_eq!(pool_label("gpt-oss-120b"), "Claude / GPT-OSS");
    }
}

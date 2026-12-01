//! 원본 `usage/github-copilot.ts`: OAuth는 `copilot_internal/user` 쿼터 스냅숏, API 키는 청구 API(`premium_request/usage`)를
//! 먼저 보고 안 되면 쿼터 스냅숏을 본다. 요청 오류는 모두 잡아 보고서 없음으로 돌린다.

use super::*;

const COPILOT_USER_AGENT: &str = "opencode/1.3.15";

/// 원본 `resolveGitHubApiBaseUrl`.
fn api_base(base_url: Option<&str>, enterprise: Option<&str>) -> String {
    let base = base_url.map(|b| b.strip_suffix('/').unwrap_or(b).to_string());
    if let Some(b) = base.filter(|b| !b.is_empty() && !b.contains("githubcopilot.com")) {
        return b;
    }
    let Some(e) = enterprise.map(str::trim).filter(|e| !e.is_empty()) else { return "https://api.github.com".into() };
    if e.starts_with("http://") || e.starts_with("https://") {
        return e.strip_suffix('/').unwrap_or(e).to_string();
    }
    if e.starts_with("api.") { format!("https://{e}") } else { format!("https://api.{e}") }
}

/// 원본 `buildAmount`: (금액, 남은 비율).
fn amount(used: Option<f64>, limit: Option<f64>) -> (Value, Option<f64>) {
    let limit = limit.filter(|f| f.is_finite());
    let used = used.filter(|f| f.is_finite());
    let remaining = match (limit, used) {
        (Some(l), Some(u)) => Some((l - u).max(0.0)),
        _ => None,
    };
    let used_frac = match (limit, used) {
        (Some(l), Some(u)) if l > 0.0 => Some(u / l),
        _ => None,
    };
    let rem_frac = match (limit, remaining) {
        (Some(l), Some(r)) if l > 0.0 => Some(r / l),
        _ => None,
    };
    (
        obj(vec![("used", opt_num(used)), ("limit", opt_num(limit)), ("remaining", opt_num(remaining)), ("usedFraction", opt_num(used_frac)), ("remainingFraction", opt_num(rem_frac)), ("unit", Some(json!("requests")))]),
        rem_frac,
    )
}

/// 원본 `deriveStatus`.
fn status(rem: Option<f64>, unlimited: bool) -> &'static str {
    if unlimited {
        return "ok";
    }
    match rem {
        None => "unknown",
        Some(r) if r <= 0.0 => "exhausted",
        Some(r) if r <= 0.1 => "warning",
        _ => "ok",
    }
}

struct Quota {
    entitlement: f64,
    remaining: f64,
    unlimited: bool,
    overage_count: f64,
}

/// 원본 `parseQuotaDetail`.
fn parse_quota(v: Option<&Value>) -> Option<Quota> {
    let v = v?.as_object()?;
    let entitlement = js_number(v.get("entitlement"))?;
    let remaining = js_number(v.get("remaining"))?;
    js_number(v.get("percent_remaining"))?;
    let unlimited = v.get("unlimited")?.as_bool()?;
    Some(Quota { entitlement, remaining, unlimited, overage_count: js_number(v.get("overage_count")).unwrap_or(0.0) })
}

/// `${response.status} ${response.statusText}: ${text}` 오류를 내는 원본 `fetchJson`.
async fn fetch_json(req: reqwest::RequestBuilder) -> Result<Value, ProviderError> {
    let resp = req.send().await.map_err(|e| net_failed(&e))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(ProviderError::Failed(format!("{} {}: {text}", status.as_u16(), status.canonical_reason().unwrap_or(""))));
    }
    json_body(resp).await
}

fn github_get(url: &str, token: &str) -> reqwest::RequestBuilder {
    client().get(url).header("Accept", "application/vnd.github+json").header("Authorization", format!("Bearer {token}")).header("X-GitHub-Api-Version", "2022-11-28")
}

/// 원본 `resolveGitHubUsername`.
async fn username(base: &str, token: &str) -> Option<String> {
    let data = fetch_json(github_get(&format!("{base}/user"), token)).await.ok()?;
    data.as_object()?.get("login")?.as_str().map(str::to_string)
}

/// 원본 `fetchInternalUsage`.
async fn internal_usage(base: &str, token: &str) -> Result<Value, ProviderError> {
    let req = client()
        .get(format!("{base}/copilot_internal/user"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .header("Authorization", format!("Bearer {token}"))
        .header("User-Agent", COPILOT_USER_AGENT);
    let data = fetch_json(req).await?;
    if !data.is_object() {
        return Err(ProviderError::Failed("Invalid Copilot usage response".into()));
    }
    Ok(data)
}

/// 원본 `buildLimitFromQuota`.
fn quota_limit(key: &str, label: &str, q: &Quota, plan: Option<&Value>, window: Option<&Value>, account: Option<&str>) -> Value {
    let used = (!q.unlimited).then(|| (q.entitlement - q.remaining).max(0.0));
    let limit = (!q.unlimited).then_some(q.entitlement);
    let (amt, rem) = amount(used, limit);
    let mut notes = Vec::new();
    if q.unlimited {
        notes.push(json!("Unlimited"));
    }
    if q.overage_count > 0.0 {
        notes.push(json!(format!("Overage requests: {}", js_num(q.overage_count))));
    }
    let scope = obj(vec![
        ("provider", Some(json!("github-copilot"))),
        ("accountId", account.map(|a| json!(a))),
        ("tier", plan.cloned()),
        ("windowId", window.map(|w| w["id"].clone())),
    ]);
    obj(vec![
        ("id", Some(json!(format!("copilot:{key}")))),
        ("label", Some(json!(label))),
        ("scope", Some(scope)),
        ("window", window.cloned()),
        ("amount", Some(amt)),
        ("status", Some(json!(status(rem, q.unlimited)))),
        ("notes", (!notes.is_empty()).then_some(Value::Array(notes))),
    ])
}

/// 원본 `normalizeQuotaSnapshots`.
fn snapshot_limits(data: &Value, account: Option<&str>) -> Vec<Value> {
    let window = data.get("quota_reset_date").and_then(Value::as_str).filter(|s| !s.is_empty()).and_then(js_date_parse).map(|t| json!({"id": "monthly", "label": "Monthly", "resetsAt": js_num(t)}));
    let snaps = data.get("quota_snapshots");
    let snap = |k: &str| parse_quota(snaps.and_then(|s| s.get(k)));
    let plan = data.get("copilot_plan").filter(|v| !v.is_null());
    let mut out = Vec::new();
    if let Some(p) = snap("premium_interactions") {
        out.push(quota_limit("premium", "Premium Requests", &p, plan, window.as_ref(), account));
    }
    if let Some(c) = snap("chat").filter(|c| !c.unlimited) {
        out.push(quota_limit("chat", "Chat Requests", &c, plan, window.as_ref(), account));
    }
    if let Some(c) = snap("completions").filter(|c| !c.unlimited) {
        out.push(quota_limit("completions", "Completions", &c, plan, window.as_ref(), account));
    }
    out
}

/// 원본 `normalizeBillingUsage`.
fn billing_limits(data: &Value) -> Result<Vec<Value>, ProviderError> {
    let bad = || ProviderError::Failed("undefined is not an object".into());
    let period = data.get("timePeriod").and_then(Value::as_object).ok_or_else(bad)?;
    let year = period.get("year").cloned().unwrap_or(Value::Null);
    let year_s = match &year {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let label = match period.get("month").filter(|m| is_truthy_num(m)) {
        Some(m) => format!("{year_s}-{:0>2}", match m {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        }),
        None => year_s,
    };
    let window = json!({"id": "billing-period", "label": label});
    let items = data.get("usageItems").and_then(Value::as_array).ok_or_else(bad)?;
    let user = data.get("user").cloned().filter(|u| !u.is_null());
    let premium: Vec<&Value> = items.iter().filter(|i| i.get("sku").and_then(Value::as_str).is_some_and(|s| s == "Copilot Premium Request" || s.contains("Premium"))).collect();
    let num = |i: &Value, k: &str| i.get(k).and_then(Value::as_f64);
    let total_used: f64 = premium.iter().map(|i| num(i, "grossQuantity").unwrap_or(f64::NAN)).sum();
    let total_limit: f64 = premium.iter().map(|i| num(i, "limit").unwrap_or(0.0)).sum();
    let (amt, rem) = amount(Some(total_used), (total_limit != 0.0 && !total_limit.is_nan()).then_some(total_limit));
    let mut out = vec![obj(vec![
        ("id", Some(json!("copilot:premium"))),
        ("label", Some(json!("Premium Requests"))),
        ("scope", Some(obj(vec![("provider", Some(json!("github-copilot"))), ("accountId", user.clone()), ("windowId", Some(json!("billing-period")))]))),
        ("window", Some(window.clone())),
        ("amount", Some(amt)),
        ("status", Some(json!(status(rem, false)))),
    ])];
    for item in items {
        let Some(model) = item.get("model").and_then(Value::as_str).filter(|m| !m.is_empty()) else { continue };
        let gross = num(item, "grossQuantity").unwrap_or(f64::NAN);
        if gross.is_nan() || gross <= 0.0 {
            continue;
        }
        let (amt, rem) = amount(Some(gross), num(item, "limit"));
        out.push(obj(vec![
            ("id", Some(json!(format!("copilot:model:{model}")))),
            ("label", Some(json!(format!("Model {model}")))),
            ("scope", Some(obj(vec![("provider", Some(json!("github-copilot"))), ("accountId", user.clone()), ("modelId", Some(json!(model))), ("windowId", Some(json!("billing-period")))]))),
            ("window", Some(window.clone())),
            ("amount", Some(amt)),
            ("status", Some(json!(status(rem, false)))),
        ]));
    }
    Ok(out)
}

fn is_truthy_num(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(false) => false,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// `encodeURIComponent`.
fn encode_component(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// 원본 `githubCopilotUsageProvider.fetchUsage`.
pub(super) async fn fetch(request: &UsageRequest) -> ProviderResult {
    let data = &request.data;
    if !supports(&request.provider, &request.kind, data) {
        return Ok(None);
    }
    let base = api_base(request.base_url.as_deref(), data_str(data, "enterpriseUrl"));
    let now = || js_num(now_ms().floor());
    if request.kind == "api_key" {
        let key = data_str(data, "key").filter(|k| !k.is_empty());
        let mut user = data_str(data, "accountId").map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        if user.is_none()
            && let Some(k) = key
        {
            user = username(&base, k).await;
        }
        let mut report = None;
        if let (Some(u), Some(k)) = (user.as_deref(), key) {
            let url = format!("{base}/users/{}/settings/billing/premium_request/usage", encode_component(u));
            if let Ok(billing) = fetch_json(github_get(&url, k)).await
                && billing.is_object()
                && let Ok(limits) = billing_limits(&billing)
            {
                let user_v = billing.get("user").cloned().filter(|v| !v.is_null());
                let metadata = obj(vec![("accountId", user_v.clone()), ("account", user_v), ("period", billing.get("timePeriod").cloned())]);
                report = Some(json!({"provider": "github-copilot", "fetchedAt": now(), "limits": limits, "metadata": metadata}));
            }
        }
        if report.is_none()
            && let Some(k) = key
            && let Ok(usage) = internal_usage(&base, k).await
        {
            let metadata = obj(vec![
                ("accountId", user.as_ref().map(|u| json!(u))),
                ("plan", usage.get("copilot_plan").cloned()),
                ("quotaResetDate", usage.get("quota_reset_date").cloned()),
            ]);
            report = Some(json!({"provider": "github-copilot", "fetchedAt": now(), "limits": snapshot_limits(&usage, user.as_deref()), "metadata": metadata, "raw": usage}));
        }
        return Ok(report);
    }
    let refresh = data_str(data, "refresh").filter(|s| !s.is_empty());
    let access = data_str(data, "access").filter(|s| !s.is_empty());
    // `refreshToken ?? accessToken`: 빈 문자열 갱신 토큰도 그대로 쓴다.
    let Some(token) = data_str(data, "refresh").or(access) else { return Ok(None) };
    let Ok(usage) = internal_usage(&base, token).await else { return Ok(None) };
    let mut account = data_str(data, "accountId").map(str::to_string);
    if account.as_deref().is_none_or(str::is_empty)
        && let Some(r) = refresh
    {
        account = username(&base, r).await.or(account);
    }
    if account.as_deref().is_none_or(str::is_empty)
        && let Some(a) = access
    {
        account = username(&base, a).await.or(account);
    }
    let metadata = obj(vec![
        ("accountId", account.as_ref().map(|a| json!(a))),
        ("email", data_str(data, "email").map(|e| json!(e))),
        ("plan", usage.get("copilot_plan").cloned()),
        ("quotaResetDate", usage.get("quota_reset_date").cloned()),
    ]);
    Ok(Some(json!({"provider": "github-copilot", "fetchedAt": now(), "limits": snapshot_limits(&usage, account.as_deref()), "metadata": metadata, "raw": usage})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 기업_주소를_api_주소로_바꾼다() {
        assert_eq!(api_base(None, None), "https://api.github.com");
        assert_eq!(api_base(Some("https://api.githubcopilot.com/"), Some("ghe.example.com")), "https://api.ghe.example.com");
        assert_eq!(api_base(None, Some("api.ghe.x")), "https://api.ghe.x");
        assert_eq!(api_base(Some("http://127.0.0.1:9/"), None), "http://127.0.0.1:9");
    }

    #[test]
    fn 쿼터_스냅숏을_한도로_옮긴다() {
        let data = json!({"copilot_plan": "individual", "quota_reset_date": "2030-01-01",
            "quota_snapshots": {"premium_interactions": {"entitlement": 300, "remaining": 30, "percent_remaining": 10, "unlimited": false, "overage_count": 2},
                                "chat": {"entitlement": 0, "remaining": 0, "percent_remaining": 100, "unlimited": true}}});
        let limits = snapshot_limits(&data, Some("me"));
        assert_eq!(limits.len(), 1);
        assert_eq!(limits[0]["amount"], json!({"used": 270, "limit": 300, "remaining": 30, "usedFraction": 0.9, "remainingFraction": 0.1, "unit": "requests"}));
        assert_eq!(limits[0]["status"], "warning");
        assert_eq!(limits[0]["notes"], json!(["Overage requests: 2"]));
        assert_eq!(limits[0]["scope"], json!({"provider": "github-copilot", "accountId": "me", "tier": "individual", "windowId": "monthly"}));
    }
}

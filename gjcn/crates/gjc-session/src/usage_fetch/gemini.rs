//! 원본 `usage/gemini.ts`: Cloud Code Assist `loadCodeAssist`로 프로젝트를 찾고 `retrieveUserQuota` 버킷을 한도로 옮긴다.
//! 원본은 요청·JSON 오류를 잡지 않는다: 연결 실패·잘못된 본문은 그대로 오류가 된다(`/usage check`에서 `failed`).

use super::*;

const DEFAULT_ENDPOINT: &str = "https://cloudcode-pa.googleapis.com";
const DEFAULT_GEMINI_CLI_VERSION: &str = "0.61.0";

const TIER_MAP: &[(&str, &[&str])] = &[
    ("3-Flash", &["gemini-3-flash-preview", "gemini-3-flash"]),
    ("Flash", &["gemini-2.5-flash", "gemini-2.5-flash-lite", "gemini-2.0-flash", "gemini-1.5-flash"]),
    ("Pro", &["gemini-2.5-pro", "gemini-3-pro-preview", "gemini-3.1-pro-preview", "gemini-3-pro", "gemini-1.5-pro"]),
];

/// 원본 `getModelTier`.
fn model_tier(model_id: &str) -> Option<&'static str> {
    if let Some((tier, _)) = TIER_MAP.iter().find(|(_, models)| models.contains(&model_id)) {
        return Some(tier);
    }
    let lower = model_id.to_lowercase();
    if lower.contains("flash") {
        return Some("Flash");
    }
    lower.contains("pro").then_some("Pro")
}

/// 원본 `getGeminiCliUserAgent()`(모델 기본값 `gemini-3.1-pro-preview`).
pub(crate) fn user_agent() -> String {
    let version = ["GJC_AI_GEMINI_CLI_VERSION", "PI_AI_GEMINI_CLI_VERSION"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
        .unwrap_or_else(|| DEFAULT_GEMINI_CLI_VERSION.into());
    let platform = match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    format!("GeminiCLI/{version}/gemini-3.1-pro-preview ({platform}; {arch}; terminal)")
}

fn post(url: &str, token: &str, body: &Value) -> reqwest::RequestBuilder {
    client()
        .post(url)
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .header("User-Agent", user_agent())
        .header("Client-Metadata", "ideType=IDE_UNSPECIFIED,platform=PLATFORM_UNSPECIFIED,pluginType=GEMINI")
        .body(body.to_string())
}

/// 실패 응답은 본문을 읽고 `undefined`, 성공은 JSON(파싱 오류는 던진다).
async fn call(url: &str, token: &str, body: &Value) -> Result<Option<Value>, ProviderError> {
    let resp = post(url, token, body).send().await.map_err(|e| net_failed(&e))?;
    if !resp.status().is_success() {
        let _ = resp.bytes().await;
        return Ok(None);
    }
    json_body(resp).await.map(Some)
}

/// 원본 `parseWindow`.
fn parse_window(reset: Option<&str>) -> Value {
    match reset.filter(|s| !s.is_empty()).and_then(js_date_parse) {
        Some(t) => json!({"id": format!("reset-{}", js_num(t)), "label": "Quota window", "resetsAt": js_num(t)}),
        None => json!({"id": "quota", "label": "Quota window"}),
    }
}

/// 원본 `buildAmount`.
fn build_amount(remaining: Option<f64>) -> Value {
    let Some(r) = remaining.filter(|f| f.is_finite()) else { return json!({"unit": "percent"}) };
    let rem = r.clamp(0.0, 1.0);
    let used = (1.0 - rem).clamp(0.0, 1.0);
    let round10 = |v: f64| (v * 1000.0 + 0.5).floor() / 10.0;
    json!({"unit": "percent", "used": js_num(round10(used)), "remaining": js_num(round10(rem)), "limit": 100, "usedFraction": js_num(used), "remainingFraction": js_num(rem)})
}

/// 원본 `googleGeminiCliUsageProvider.fetchUsage`.
pub(super) async fn fetch(request: &UsageRequest) -> ProviderResult {
    if request.kind != "oauth" {
        return Ok(None);
    }
    let Some(token) = data_str(&request.data, "access").filter(|s| !s.is_empty()) else { return Ok(None) };
    if request.data.get("expires").and_then(Value::as_f64).is_some_and(|e| e <= now_ms()) {
        return Ok(None);
    }
    let base = request.base_url.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(DEFAULT_ENDPOINT);
    let base = base.strip_suffix('/').unwrap_or(base);
    let cred_project = data_str(&request.data, "projectId");
    let mut load_body = Map::new();
    if let Some(p) = cred_project.filter(|p| !p.is_empty()) {
        load_body.insert("cloudaicompanionProject".into(), json!(p));
    }
    load_body.insert("metadata".into(), json!({"ideType": "IDE_UNSPECIFIED", "platform": "PLATFORM_UNSPECIFIED", "pluginType": "GEMINI"}));
    let load = call(&format!("{base}/v1internal:loadCodeAssist"), token, &Value::Object(load_body)).await?;
    let loaded_project = load.as_ref().and_then(|l| match l.get("cloudaicompanionProject") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Object(o)) => o.get("id").and_then(Value::as_str).map(str::to_string),
        _ => None,
    });
    let project = cred_project.map(str::to_string).or(loaded_project);
    let quota_body = match project.as_deref().filter(|p| !p.is_empty()) {
        Some(p) => json!({"project": p}),
        None => json!({}),
    };
    let Some(quota) = call(&format!("{base}/v1internal:retrieveUserQuota"), token, &quota_body).await? else { return Ok(None) };
    let mut limits = Vec::new();
    for bucket in quota.get("buckets").and_then(Value::as_array).into_iter().flatten() {
        let model = bucket.get("modelId").and_then(Value::as_str).filter(|s| !s.is_empty());
        let window = parse_window(bucket.get("resetTime").and_then(Value::as_str));
        let amount = build_amount(bucket.get("remainingFraction").and_then(Value::as_f64));
        let window_id = window["id"].as_str().unwrap_or_default().to_string();
        let scope = obj(vec![
            ("provider", Some(json!(request.provider))),
            ("accountId", data_str(&request.data, "accountId").map(|s| json!(s))),
            ("projectId", project.as_ref().map(|p| json!(p))),
            ("modelId", model.map(|m| json!(m))),
            ("tier", model.and_then(model_tier).map(|t| json!(t))),
            ("windowId", Some(json!(window_id))),
        ]);
        limits.push(json!({
            "id": format!("{}:{window_id}", model.unwrap_or("unknown")),
            "label": model.map_or_else(|| "Gemini quota".to_string(), |m| format!("Gemini {m}")),
            "scope": scope,
            "window": window,
            "amount": amount,
        }));
    }
    let tier = load.as_ref().and_then(|l| l.get("currentTier"));
    let metadata = obj(vec![
        ("currentTierId", tier.and_then(|t| t.get("id")).cloned()),
        ("currentTierName", tier.and_then(|t| t.get("name")).cloned()),
    ]);
    Ok(Some(json!({"provider": request.provider, "fetchedAt": js_num(now_ms().floor()), "limits": limits, "metadata": metadata, "raw": quota})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 버킷_금액과_등급() {
        assert_eq!(build_amount(Some(0.25)), json!({"unit": "percent", "used": 75, "remaining": 25, "limit": 100, "usedFraction": 0.75, "remainingFraction": 0.25}));
        assert_eq!(build_amount(None), json!({"unit": "percent"}));
        assert_eq!(model_tier("gemini-3-flash"), Some("3-Flash"));
        assert_eq!(model_tier("gemini-9-pro-x"), Some("Pro"));
        assert_eq!(model_tier("other"), None);
        assert_eq!(parse_window(Some("bad")), json!({"id": "quota", "label": "Quota window"}));
    }
}

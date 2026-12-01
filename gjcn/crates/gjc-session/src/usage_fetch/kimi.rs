//! 원본 `usage/kimi.ts`: OAuth 액세스 토큰으로 `<base>/usages`를 읽는다. 요청 오류는 잡아 `null`로 돌린다.

use super::*;

const DEFAULT_BASE_URL: &str = "https://api.kimi.com/coding/v1";

/// 원본 `normalizeBaseUrl`: 모델 주소 → 신뢰 환경 `KIMI_CODE_BASE_URL` → 기본값.
fn normalize_base_url(base_url: Option<&str>) -> String {
    let env = std::env::var("KIMI_CODE_BASE_URL").ok().filter(|s| !s.is_empty());
    let candidate = base_url.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).or(env).unwrap_or_else(|| DEFAULT_BASE_URL.into());
    candidate.trim_end_matches('/').to_string()
}

/// 원본 `parseResetTime`.
fn parse_reset_time(data: &Map<String, Value>, now: f64) -> Option<f64> {
    for key in ["reset_at", "resetAt", "reset_time", "resetTime"] {
        match data.get(key) {
            Some(Value::String(s)) if !s.trim().is_empty() => {
                if let Some(t) = js_date_parse(s) {
                    return Some(t);
                }
            }
            Some(Value::Number(n)) => {
                if let Some(v) = n.as_f64().filter(|f| f.is_finite()) {
                    return Some(if v > 1_000_000_000_000.0 { v } else { v * 1000.0 });
                }
            }
            _ => {}
        }
    }
    ["reset_in", "resetIn", "ttl", "window"].iter().find_map(|k| js_number(data.get(*k))).map(|s| now + s * 1000.0)
}

/// JS 숫자를 문자열로(`${duration}`).
fn js_str(n: f64) -> String {
    match js_num(n) {
        Value::Number(v) => v.to_string(),
        other => other.to_string(),
    }
}

/// 원본 `formatDurationLabel`.
fn duration_label(duration: f64, unit: &str) -> Option<String> {
    let upper = unit.to_uppercase();
    if upper.contains("MINUTE") {
        if duration >= 60.0 && duration % 60.0 == 0.0 {
            return Some(format!("{}h limit", js_str(duration / 60.0)));
        }
        return Some(format!("{}m limit", js_str(duration)));
    }
    if upper.contains("HOUR") {
        return Some(format!("{}h limit", js_str(duration)));
    }
    if upper.contains("DAY") {
        return Some(format!("{}d limit", js_str(duration)));
    }
    if upper.contains("SECOND") {
        return Some(format!("{}s limit", js_str(duration)));
    }
    None
}

/// 원본 `buildWindow`.
fn build_window(data: &Map<String, Value>, now: f64) -> Option<Value> {
    let duration = js_number(data.get("duration"));
    let unit = data.get("timeUnit").and_then(Value::as_str).unwrap_or("");
    let label = duration.filter(|_| !unit.is_empty()).and_then(|d| duration_label(d, unit));
    let resets_at = parse_reset_time(data, now);
    // `!resetsAt`: 0도 없는 것으로 본다.
    if duration.is_none() && label.is_none() && resets_at.is_none_or(|r| r == 0.0) {
        return None;
    }
    let upper = unit.to_uppercase();
    let duration_ms = duration.and_then(|d| {
        if upper.contains("MINUTE") {
            Some(d * 60_000.0)
        } else if upper.contains("HOUR") {
            Some(d * 3_600_000.0)
        } else if upper.contains("DAY") {
            Some(d * 86_400_000.0)
        } else if upper.contains("SECOND") {
            Some(d * 1000.0)
        } else {
            None
        }
    });
    let id = match duration {
        Some(d) if !unit.is_empty() => format!("{}{}", js_str(d), unit.to_lowercase()),
        _ => "default".into(),
    };
    Some(obj(vec![
        ("id", Some(json!(id))),
        ("label", Some(json!(label.unwrap_or_else(|| "Usage window".into())))),
        ("durationMs", opt_num(duration_ms)),
        ("resetsAt", opt_num(resets_at)),
    ]))
}

struct Row {
    label: String,
    used: Option<f64>,
    limit: Option<f64>,
    remaining: Option<f64>,
    resets_at: Option<f64>,
    window: Option<Value>,
}

/// 원본 `buildUsageRow`.
fn build_row(data: &Map<String, Value>, default_label: &str, now: f64) -> Option<Row> {
    let limit = js_number(data.get("limit"));
    let remaining = js_number(data.get("remaining"));
    let used = js_number(data.get("used")).or(match (remaining, limit) {
        (Some(r), Some(l)) => Some(l - r),
        _ => None,
    });
    if used.is_none() && limit.is_none() {
        return None;
    }
    let text = |k: &str| data.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    Some(Row {
        label: text("name").or_else(|| text("title")).unwrap_or_else(|| default_label.to_string()),
        used,
        limit,
        remaining,
        resets_at: parse_reset_time(data, now),
        window: None,
    })
}

/// 원본 `toUsageLimit`.
fn to_limit(row: &Row, provider: &str, index: usize, account: Option<&str>) -> Value {
    let window = row.window.clone().or_else(|| row.resets_at.filter(|r| *r != 0.0).map(|r| json!({"id": "default", "label": "Usage window", "resetsAt": js_num(r)})));
    let mut amount = Map::new();
    amount.insert("unit".into(), json!("unknown"));
    if let Some(l) = row.limit {
        amount.insert("limit".into(), js_num(l));
    }
    if let Some(u) = row.used {
        amount.insert("used".into(), js_num(u));
    }
    if let Some(r) = row.remaining {
        amount.insert("remaining".into(), js_num(r));
    }
    let mut frac = None;
    if let (Some(l), Some(u)) = (row.limit, row.used)
        && l > 0.0
    {
        let f = (u / l).clamp(0.0, 1.0);
        frac = Some(f);
        amount.insert("usedFraction".into(), js_num(f));
        amount.insert("remainingFraction".into(), js_num(((l - u) / l).clamp(0.0, 1.0)));
        if row.remaining.is_none() {
            amount.insert("remaining".into(), js_num(l - u));
        }
    }
    let status = match frac {
        None => "unknown",
        Some(f) if f >= 1.0 => "exhausted",
        Some(f) if f >= 0.9 => "warning",
        _ => "ok",
    };
    let scope = obj(vec![
        ("provider", Some(json!(provider))),
        ("accountId", account.map(|a| json!(a))),
        ("windowId", window.as_ref().and_then(|w| w.get("id")).cloned()),
        ("shared", Some(json!(true))),
    ]);
    obj(vec![
        ("id", Some(json!(format!("{provider}:{index}")))),
        ("label", Some(json!(row.label))),
        ("scope", Some(scope)),
        ("window", window),
        ("amount", Some(Value::Object(amount))),
        ("status", Some(json!(status))),
    ])
}

/// 원본 `parseUsagePayload`.
fn parse_rows(payload: &Value, now: f64) -> Vec<Row> {
    let mut rows = Vec::new();
    if let Some(usage) = payload.get("usage").and_then(Value::as_object)
        && let Some(r) = build_row(usage, "Total quota", now)
    {
        rows.push(r);
    }
    let empty = Map::new();
    for (idx, item) in payload.get("limits").and_then(Value::as_array).into_iter().flatten().enumerate() {
        let Some(item) = item.as_object() else { continue };
        let detail = item.get("detail").and_then(Value::as_object).unwrap_or(item);
        let window_data = item.get("window").and_then(Value::as_object).unwrap_or(&empty);
        let text = |m: &Map<String, Value>, k: &str| m.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        // `String(windowData.timeUnit || "")`
        let unit = match window_data.get("timeUnit") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) if n.as_f64() == Some(0.0) => String::new(),
            Some(other) => other.to_string(),
        };
        let label = text(item, "name")
            .or_else(|| text(item, "title"))
            .or_else(|| text(item, "scope"))
            .or_else(|| text(detail, "name"))
            .or_else(|| text(detail, "title"))
            .or_else(|| duration_label(js_number(window_data.get("duration")).unwrap_or(0.0), &unit))
            .unwrap_or_else(|| format!("Limit #{}", idx + 1));
        if let Some(mut row) = build_row(detail, &label, now) {
            row.window = build_window(window_data, now);
            rows.push(row);
        }
    }
    rows
}

/// 원본 `kimiUsageProvider.fetchUsage`.
pub(super) async fn fetch(request: &UsageRequest) -> ProviderResult {
    if request.kind != "oauth" {
        return Ok(None);
    }
    let Some(token) = data_str(&request.data, "access").filter(|s| !s.is_empty()) else { return Ok(None) };
    let now = now_ms().floor();
    if request.data.get("expires").and_then(Value::as_f64).is_some_and(|e| e <= now) {
        return Ok(None);
    }
    let base = normalize_base_url(request.base_url.as_deref());
    let url = format!("{base}/usages");
    let agent_dir = crate::Paths::from_env().map(|p| p.agent_dir().to_path_buf()).unwrap_or_default();
    let mut req = client().get(&url);
    for (k, v) in gjc_ai::oauth::kimi_common_headers(&agent_dir) {
        req = req.header(k, v);
    }
    let Ok(resp) = req.header("Authorization", format!("Bearer {token}")).send().await else { return Ok(None) };
    if !resp.status().is_success() {
        return Ok(None);
    }
    let Ok(payload) = json_body(resp).await else { return Ok(None) };
    if !payload.is_object() {
        return Ok(None);
    }
    let rows = parse_rows(&payload, now);
    if rows.is_empty() {
        return Ok(None);
    }
    let account = data_str(&request.data, "accountId");
    let limits: Vec<Value> = rows.iter().enumerate().map(|(i, r)| to_limit(r, &request.provider, i, account)).collect();
    Ok(Some(json!({"provider": request.provider, "fetchedAt": js_num(now), "limits": limits, "metadata": {"endpoint": url}, "raw": payload})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 한도_행과_창을_원본처럼_만든다() {
        let payload = json!({
            "usage": {"limit": 100, "remaining": 40},
            "limits": [
                {"window": {"duration": 300, "timeUnit": "TIME_UNIT_MINUTE"}, "detail": {"limit": 10, "used": 10, "reset_in": 60}},
                {"window": {}, "used": 3},
                {"name": "", "window": {"duration": 7, "timeUnit": "x"}, "detail": {"remaining": 5}}
            ]
        });
        let rows = parse_rows(&payload, 1_000.0);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2].label, "Limit #2");
        let a = to_limit(&rows[0], "kimi-code", 0, None);
        assert_eq!(a["label"], "Total quota");
        assert_eq!(a["amount"], json!({"unit": "unknown", "limit": 100, "used": 60, "remaining": 40, "usedFraction": 0.6, "remainingFraction": 0.4}));
        assert_eq!(a["status"], "ok");
        assert!(a.get("window").is_none());
        let b = to_limit(&rows[1], "kimi-code", 1, Some("acc"));
        assert_eq!(b["label"], "5h limit");
        assert_eq!(b["window"], json!({"id": "300time_unit_minute", "label": "5h limit", "durationMs": 18_000_000}));
        assert_eq!(b["scope"], json!({"provider": "kimi-code", "accountId": "acc", "windowId": "300time_unit_minute", "shared": true}));
        assert_eq!(b["status"], "exhausted");
    }
}

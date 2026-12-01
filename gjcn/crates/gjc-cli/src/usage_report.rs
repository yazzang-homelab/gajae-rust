//! `/usage` 보고서 문자열(원본 `slash-commands/helpers/usage-report.ts`)과 그래픽 패널
//! (원본 `command-controller.ts`의 `renderUsageReports`)의 이식. 화면 문자열은 원본과 한 줄씩 같게 맞춘다.
//!
//! 사용량 접힘 규칙은 원본 `packages/ai/src/usage.ts`의 `collapseUsageLimitsForDisplay`다
//! (Antigravity 모델-범위 행을 할당 풀 단위로 묶는다).

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::account_inventory::{AccountRow, InventorySnapshot, UsageLimit, UsageReport, UsageWindow};

// ─────────────────────────────────────────────────────────────────────────────
// 시간·수치 서식(원본 `helpers/format.ts`의 `formatDuration`, `toLocaleString` 열)
// ─────────────────────────────────────────────────────────────────────────────

/// 원본 `formatDuration`(`helpers/format.ts`, 밀리초 → 가장 큰 뭉튼 단위 하나).
pub fn format_duration(ms: f64) -> String {
    let seconds = ((ms / 1000.0).round()).max(0.0);
    if seconds < 60.0 {
        return format!("{seconds}s");
    }
    let minutes = (seconds / 60.0).round();
    if minutes < 60.0 {
        return format!("{minutes}m");
    }
    let hours = (minutes / 60.0).round();
    if hours < 48.0 {
        return format!("{hours}h");
    }
    format!("{}d", (hours / 24.0).round())
}

/// 원본 `@gajae-code/utils`의 `formatDuration`(두 단위 조밀형: `50.9s`·`1h30m`·`2d8h`). 패널 서식은 이 쪽이다.
fn format_duration_compact(ms: f64) -> String {
    if ms < 1_000.0 {
        return format!("{ms}ms");
    }
    if ms < 60_000.0 {
        // 60.0s 미만은 올림하지 않고 아래로 맞춘다(원본 `roundBelow(ms/100, 600)/10`).
        let tenths = ((ms / 100.0).round()).min(599.0) / 10.0;
        return format!("{tenths:.1}s");
    }
    if ms < 3_600_000.0 {
        let mins = (ms / 60_000.0).floor() as i64;
        let secs = ((ms % 60_000.0) / 1_000.0).floor() as i64;
        return if secs > 0 { format!("{mins}m{secs}s") } else { format!("{mins}m") };
    }
    if ms < 86_400_000.0 {
        let hours = (ms / 3_600_000.0).floor() as i64;
        let mins = ((ms % 3_600_000.0) / 60_000.0).floor() as i64;
        return if mins > 0 { format!("{hours}h{mins}m") } else { format!("{hours}h") };
    }
    let days = (ms / 86_400_000.0).floor() as i64;
    let hours = ((ms % 86_400_000.0) / 3_600_000.0).floor() as i64;
    if hours > 0 {
        format!("{days}d{hours}h")
    } else {
        format!("{days}d")
    }
}

/// 원본 `new Date(ms).toLocaleString(undefined, {hour:"2-digit", minute:"2-digit"})`(en-US).
fn local_time_ampm(ms: f64) -> String {
    let secs = (ms / 1000.0).floor() as libc::time_t;
    // SAFETY: `tm`은 0으로 채운 값이고 `localtime_r`은 두 인자를 모두 유효한 포인터로 받는다.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        tm
    };
    let hour12 = match tm.tm_hour % 12 {
        0 => 12,
        h => h,
    };
    format!("{hour12:02}:{:02} {}", tm.tm_min, if tm.tm_hour < 12 { "AM" } else { "PM" })
}

const MONTH_ABBR: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// 원본 `toLocaleString(undefined, {month:"short", day:"numeric", hour, minute})`(en-US): `Nov 25, 09:15 PM`.
fn local_datetime_ampm(ms: f64) -> String {
    let secs = (ms / 1000.0).floor() as libc::time_t;
    // SAFETY: `local_time_ampm`과 같다.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        tm
    };
    format!("{} {}, {}", MONTH_ABBR[tm.tm_mon.clamp(0, 11) as usize], tm.tm_mday, local_time_ampm(ms))
}

// ─────────────────────────────────────────────────────────────────────────────
// `sanitizeAndTruncateOutput`(`truncateHead` 32KiB/1000줄)
// ─────────────────────────────────────────────────────────────────────────────

const TRUNCATE_MAX_LINES: usize = 1_000;
const TRUNCATE_MAX_BYTES: usize = 32_768;

/// 원본 `truncateHead`: 앞 줄부터 줄 단위로만 자른다. 첫 줄이 바이트 상한을 넘으면 빈 문자열.
fn truncate_head(content: &str, max_lines: usize, max_bytes: usize) -> String {
    let total_bytes = content.len();
    let total_lines = content.matches('\n').count() + 1;
    if total_lines <= max_lines && total_bytes <= max_bytes {
        return content.to_string();
    }
    let mut included = 0usize;
    let mut bytes_used = 0usize;
    let mut cut = 0usize; // 자르는 바이트 위치(마지막으로 포함한 줄 끝, 개행 제외).
    let mut cursor = 0usize;
    while included < max_lines {
        let line_end = content[cursor..].find('\n').map(|i| cursor + i).unwrap_or(content.len());
        let sep = usize::from(included > 0);
        let Some(remaining) = max_bytes.checked_sub(bytes_used + sep) else {
            break;
        };
        let line = &content[cursor..line_end];
        if line.len() > remaining {
            if included == 0 {
                return String::new();
            }
            break;
        }
        bytes_used += sep + line.len();
        included += 1;
        cut = line_end;
        if line_end == content.len() {
            break;
        }
        cursor = line_end + 1;
    }
    content[..cut].to_string()
}

/// 원본 `sanitizeAndTruncateOutput`.
fn sanitize_and_truncate(text: &str) -> String {
    truncate_head(&gjc_core::sanitize::sanitize_text(text), TRUNCATE_MAX_LINES, TRUNCATE_MAX_BYTES)
}

// ─────────────────────────────────────────────────────────────────────────────
// `collapseUsageLimitsForDisplay`(`usage.ts`, Antigravity 풀 접힘)
// ─────────────────────────────────────────────────────────────────────────────

const ANTIGRAVITY_FIVE_HOUR_MS: f64 = 5.0 * 60.0 * 60.0 * 1000.0;
const ANTIGRAVITY_WEEK_MS: f64 = 7.0 * 24.0 * 60.0 * 60.0 * 1000.0;
const ANTIGRAVITY_SKEW_MS: f64 = 5.0 * 60.0 * 1000.0;

/// 원본 `isAntigravityAgentQuotaModel`: 편집기 전용(`tab_`·`chat_`) 모델은 에이전트 할당량이 아니다.
fn is_agent_quota_model(model_id: &str) -> bool {
    !(model_id.starts_with("tab_") || model_id.starts_with("chat_"))
}

/// 원본 `resolveAntigravityQuotaPool`.
fn antigravity_pool(model_id: &str) -> Option<&'static str> {
    let id = model_id.trim().to_lowercase();
    if id.is_empty() || !is_agent_quota_model(&id) {
        return None;
    }
    if id.starts_with("claude") || id.starts_with("gpt-oss") || id.starts_with("gpt-") {
        return Some("claude-gpt");
    }
    if id.starts_with("gemini") && id.contains("argon") {
        return Some("gemini-argon");
    }
    if id.starts_with("gemini") {
        return Some("gemini");
    }
    None
}

/// 원본 `antigravityQuotaPoolLabel`.
fn pool_label(model_id: &str) -> String {
    match antigravity_pool(model_id) {
        Some("claude-gpt") => "Claude / GPT-OSS".to_string(),
        Some("gemini-argon") => "Gemini Argon".to_string(),
        Some("gemini") => "Gemini".to_string(),
        _ => model_id.to_string(),
    }
}

/// 원본 `normalizeAntigravityDisplayWindow`(지금 시각 의존 부분도 동일).
fn normalize_antigravity_window(window: &UsageWindow, scope_window_id: Option<&str>, now_ms: f64) -> UsageWindow {
    let raw_id = if window.id.is_empty() {
        scope_window_id.unwrap_or_default().trim().to_lowercase()
    } else {
        window.id.trim().to_lowercase()
    };
    if raw_id == "5h" {
        let mut w = window.clone();
        w.id = "5h".to_string();
        if w.label.is_empty() || w.label == "Default" {
            w.label = "5 Hour".to_string();
        }
        if w.duration_ms.is_none() {
            w.duration_ms = Some(ANTIGRAVITY_FIVE_HOUR_MS);
        }
        return w;
    }
    if raw_id == "7d" || raw_id == "weekly" {
        let mut w = window.clone();
        w.id = "7d".to_string();
        if w.label.is_empty() || w.label == "Default" || w.label == "Weekly" {
            w.label = "7 Day".to_string();
        }
        if w.duration_ms.is_none() {
            w.duration_ms = Some(ANTIGRAVITY_WEEK_MS);
        }
        return w;
    }
    if (raw_id.is_empty() || raw_id == "default")
        && let Some(resets) = window.resets_at
        && resets.is_finite()
    {
        let mut w = window.clone();
        if resets - now_ms <= ANTIGRAVITY_FIVE_HOUR_MS + ANTIGRAVITY_SKEW_MS {
            w.id = "5h".to_string();
            w.label = "5 Hour".to_string();
            w.duration_ms = Some(ANTIGRAVITY_FIVE_HOUR_MS);
        } else {
            w.id = "7d".to_string();
            w.label = "7 Day".to_string();
            w.duration_ms = Some(ANTIGRAVITY_WEEK_MS);
        }
        return w;
    }
    window.clone()
}

/// 원본 `displayLimit`: google-antigravity의 모델-범위 행을 풀 라벨로 바꾼다. `None`이면 표시하지 않는다.
fn display_limit(limit: &UsageLimit, collapse_argon: bool, now_ms: f64) -> Option<UsageLimit> {
    let model_id = limit.scope.model_id.as_deref();
    let Some(model_id) = model_id.filter(|_| limit.scope.provider == "google-antigravity") else {
        return Some(limit.clone());
    };
    if !is_agent_quota_model(model_id) {
        return None;
    }
    let mut out = limit.clone();
    let resets = out.window.as_ref().and_then(|w| w.resets_at).is_some_and(f64::is_finite);
    if out.amount.remaining_fraction.is_none() && out.amount.used_fraction.is_none() && resets {
        out.amount.used = Some(100.0);
        out.amount.limit = Some(100.0);
        out.amount.remaining = Some(0.0);
        out.amount.used_fraction = Some(1.0);
        out.amount.remaining_fraction = Some(0.0);
        out.amount.unit = "percent".to_string();
        out.status = Some("exhausted".to_string());
    }
    if let Some(window) = out.window.clone() {
        let w = normalize_antigravity_window(&window, out.scope.window_id.as_deref(), now_ms);
        out.scope.window_id = Some(w.id.clone());
        out.window = Some(w);
    }
    let raw = pool_label(model_id);
    out.label = if raw == "Gemini Argon" && (limit.label == "Gemini" || collapse_argon) { "Gemini".to_string() } else { raw };
    Some(out)
}

/// 원본 `usedFractionOf`.
fn used_fraction_of(limit: &UsageLimit) -> f64 {
    if let Some(f) = limit.amount.used_fraction {
        return f;
    }
    if let Some(f) = limit.amount.remaining_fraction {
        return 1.0 - f;
    }
    if let (Some(u), Some(l)) = (limit.amount.used, limit.amount.limit)
        && l > 0.0
    {
        return u / l;
    }
    -1.0
}

/// 원본 `quotaSignature`.
fn quota_signature(limit: &UsageLimit, now_ms: f64) -> String {
    let window = limit.window.as_ref().map(|w| normalize_antigravity_window(w, limit.scope.window_id.as_deref(), now_ms));
    let window_id = window.as_ref().map(|w| w.id.clone()).or_else(|| limit.scope.window_id.clone()).unwrap_or_else(|| "default".to_string());
    let resets = window.and_then(|w| w.resets_at).unwrap_or(0.0);
    let used = (used_fraction_of(limit).max(0.0) * 10_000.0).round() as i64;
    format!("{}|{}|{}|{}", limit.scope.tier.clone().unwrap_or_default(), window_id, resets, used)
}

/// 원본 `collapseUsageLimitsForDisplay`: 같은 표시 미터로 접힌다(라벨|티어|창 키마다 사용량이 가장 큰 행).
pub fn collapse_limits(limits: &[UsageLimit], now_ms: f64) -> Vec<UsageLimit> {
    let mut gemini_signatures: HashSet<String> = HashSet::new();
    for raw in limits {
        let Some(model_id) = raw.scope.model_id.as_deref() else { continue };
        if raw.scope.provider != "google-antigravity" {
            continue;
        }
        if antigravity_pool(model_id) == Some("gemini") {
            gemini_signatures.insert(quota_signature(raw, now_ms));
        }
    }
    let mut order: Vec<String> = Vec::new();
    let mut by_key: HashMap<String, UsageLimit> = HashMap::new();
    for raw in limits {
        let is_shared_argon = raw.scope.provider == "google-antigravity"
            && raw.scope.model_id.as_deref().is_some_and(|m| antigravity_pool(m) == Some("gemini-argon"))
            && gemini_signatures.contains(&quota_signature(raw, now_ms));
        let Some(limit) = display_limit(raw, is_shared_argon, now_ms) else { continue };
        let window_id = limit.window.as_ref().map(|w| w.id.clone()).or_else(|| limit.scope.window_id.clone()).unwrap_or_else(|| "default".to_string());
        let key = format!("{}|{}|{}", limit.label, limit.scope.tier.clone().unwrap_or_default(), window_id);
        let replace = match by_key.get(&key) {
            None => true,
            Some(existing) => used_fraction_of(&limit) > used_fraction_of(existing),
        };
        if replace {
            if !by_key.contains_key(&key) {
                order.push(key.clone());
            }
            by_key.insert(key, limit);
        }
    }
    order.into_iter().filter_map(|k| by_key.remove(&k)).collect()
}

// ─────────────────────────────────────────────────────────────────────────────
// 텍스트 경로(`usage-report.ts`)
// ─────────────────────────────────────────────────────────────────────────────

/// 원본 `formatUsageAmount`.
fn format_usage_amount(limit: &UsageLimit) -> String {
    let amount = &limit.amount;
    let used = amount.used.or_else(|| amount.used_fraction.map(|f| f * 100.0));
    let remaining_fraction = amount.remaining_fraction.or_else(|| amount.used_fraction.map(|f| (1.0 - f).max(0.0)));
    let unit = if amount.unit == "percent" { "%" } else { "" };
    let unit = if amount.unit == "percent" { unit.to_string() } else { format!(" {}", amount.unit) };
    let used_text = match used {
        None => "unknown used".to_string(),
        Some(u) => format!("{u:.2}{unit} used"),
    };
    let remaining_text = remaining_fraction.map(|f| format!(" ({:.1}% left)", f * 100.0)).unwrap_or_default();
    format!("{used_text}{remaining_text}")
}

/// 원본 `healthLabel`.
fn health_label(row: &AccountRow) -> String {
    if row.disabled {
        return format!("disabled{}", row.disabled_cause.map(|c| format!(": {c}")).unwrap_or_default());
    }
    match row.health.status {
        "ok" => "ok".to_string(),
        "failed" => format!("failed{}", row.health.reason.as_deref().map(|r| format!(": {r}")).unwrap_or_default()),
        "unverifiable" => format!("unverifiable{}", row.health.reason.as_deref().map(|r| format!(": {r}")).unwrap_or_default()),
        _ => "unknown".to_string(),
    }
}

/// 원본 `formatLimitReset`의 카운트다운(절대 시각은 `reset_at`으로 별도 출력).
fn reset_countdown(resets_at: f64, now_ms: f64) -> String {
    let total_minutes = ((resets_at - now_ms) / 60_000.0).floor() as i64;
    let total_hours = total_minutes / 60;
    if total_minutes < 1 {
        "<1m".to_string()
    } else if total_minutes < 60 {
        format!("{total_minutes}m")
    } else if total_hours < 48 {
        let minutes = total_minutes % 60;
        if minutes > 0 { format!("{total_hours}h {minutes}m") } else { format!("{total_hours}h") }
    } else {
        let days = total_hours / 24;
        let hours = total_hours % 24;
        if hours > 0 { format!("{days}d {hours}h") } else { format!("{days}d") }
    }
}

/// 원본 `formatLimitReset`: `, resets in <카운트다운> (<로컬 시각>)`.
fn format_limit_reset(limit: &UsageLimit, now_ms: f64) -> String {
    let Some(resets_at) = limit.window.as_ref().and_then(|w| w.resets_at).filter(|r| r.is_finite() && *r > now_ms) else {
        return String::new();
    };
    let within_day = resets_at - now_ms < 24.0 * 3_600_000.0;
    let at = if within_day { local_time_ampm(resets_at) } else { local_datetime_ampm(resets_at) };
    format!(", resets in {} ({at})", reset_countdown(resets_at, now_ms))
}

/// 원본 `formatLimitDetail`.
pub fn format_limit_detail(limit: &UsageLimit, now_ms: f64) -> String {
    format!("{}{}", format_usage_amount(limit), format_limit_reset(limit, now_ms))
}

/// 원본 `collectCachedUsageReports`: 행의 캐시 보고서만 모으고, 이메일·계정 메타가 없으면 행 식별 라벨을 넣는다.
pub fn collect_cached_reports(snapshot: &InventorySnapshot) -> Vec<UsageReport> {
    let mut out = Vec::new();
    for row in &snapshot.rows {
        let Some(usage) = &row.usage else { continue };
        let mut report = usage.report.clone();
        if let Some(identity) = row.identity_label.as_deref()
            && !report.metadata.contains_key("email")
            && !report.metadata.contains_key("accountId")
        {
            report.metadata.insert("email".to_string(), Value::String(identity.to_string()));
        }
        out.push(report);
    }
    out
}

/// 원본 `renderAccountRows`.
fn render_account_rows(rows: &[AccountRow], now_ms: f64, checked: bool) -> String {
    let mut lines = vec![format!("Accounts{}", if checked { " (checked)" } else { " (cache only)" })];
    if rows.is_empty() {
        lines.push("No configured accounts or API-key sources discovered.".to_string());
        return lines.join("\n");
    }
    for row in rows {
        let identity = row.identity_label.as_deref().map(|l| format!(" — {l}")).unwrap_or_default();
        let marker = match row.marker {
            "active" => " [active]",
            "selected" => " [selected]",
            _ => "",
        };
        let cache = row
            .usage
            .as_ref()
            .map(|u| {
                let ago = format_duration((now_ms - u.fetched_at).max(0.0));
                if ago.is_empty() { format!(", usage {}", u.freshness) } else { format!(", usage {} {ago} ago", u.freshness) }
            })
            .unwrap_or_default();
        lines.push(format!(
            "- {}: {}/{} ({}){}{} — {}{}",
            row.id,
            row.provider,
            row.credential_kind,
            row.source_label,
            identity,
            marker,
            health_label(row),
            cache
        ));
        if let Some(usage) = &row.usage
            && !usage.report.limits.is_empty()
        {
            for limit in collapse_limits(&usage.report.limits, now_ms).iter().take(8) {
                let window_label = limit.window.as_ref().map(|w| w.label.as_str());
                let show_window = window_label.is_some_and(|w| {
                    !["default", "quota window", "usage window"].contains(&w.to_lowercase().as_str()) && !limit.label.to_lowercase().contains(&w.to_lowercase())
                });
                let title = match (window_label, show_window) {
                    (Some(w), true) => format!("{} ({w})", limit.label),
                    _ => limit.label.clone(),
                };
                lines.push(format!("  {}: {}", gjc_core::sanitize::sanitize_text(&title), format_limit_detail(limit, now_ms)));
            }
        }
    }
    lines.join("\n")
}

/// 세션 사용량 통계(원본 `getUsageStatistics`의 합계 부분).
#[derive(Debug, Clone, Copy, Default)]
pub struct LegacyUsage {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub premium_requests: f64,
    pub cost: f64,
}

/// JS 숫자 표시: 정수면 소수점 없이.
fn js_num(v: f64) -> String {
    if v.is_finite() && v.fract() == 0.0 && v.abs() < 9_007_199_254_740_992.0 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

/// 원본 `buildLegacyUsage`.
fn build_legacy_usage(stats: &LegacyUsage) -> String {
    [
        "Usage".to_string(),
        format!("Input tokens: {}", js_num(stats.input)),
        format!("Output tokens: {}", js_num(stats.output)),
        format!("Cache read tokens: {}", js_num(stats.cache_read)),
        format!("Cache write tokens: {}", js_num(stats.cache_write)),
        format!("Premium requests: {}", js_num(stats.premium_requests)),
        format!("Cost: ${:.6}", stats.cost),
    ]
    .join("\n")
}

/// 원본 `buildUsageReportText`의 출력 부분.
pub fn build_usage_report_text(snapshot: &InventorySnapshot, stats: &LegacyUsage, now_ms: f64, checked: bool) -> String {
    let report = render_account_rows(&snapshot.rows, now_ms, checked);
    let legacy = build_legacy_usage(stats);
    sanitize_and_truncate(&format!("{report}\n\n{legacy}"))
}

// ─────────────────────────────────────────────────────────────────────────────
// 그래픽 패널(원본 `renderUsageReports` + 도우미)
// ─────────────────────────────────────────────────────────────────────────────

const BAR_WIDTH_MAX: usize = 24;
const BAR_WIDTH_MIN: usize = 4;

/// ANSI 색을 제외한 보이는 폭(원본 `visibleWidth`의 근사 — 글자 폭표는 `gjc_unicode`).
fn visible_width(text: &str) -> usize {
    gjc_tui::utils::visible_width(text)
}

/// 원본 `truncateJobLabel`: 폭을 넘으면 앞에서 자르고 `…`를 붙인다.
fn truncate_job_label(label: &str, max_width: usize) -> String {
    if visible_width(label) <= max_width {
        return label.to_string();
    }
    if max_width <= 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    for c in gjc_tui::unicode::graphemes_str(label) {
        let next = format!("{out}{c}");
        if visible_width(&format!("{next}…")) > max_width {
            break;
        }
        out = next;
    }
    format!("{out}…")
}

/// 원본 `squeezeMiddle`: 가운데를 오려 양 끝을 남긴다.
fn squeeze_middle(label: &str, max_width: usize) -> String {
    if visible_width(label) <= max_width {
        return label.to_string();
    }
    if max_width <= 3 {
        return truncate_job_label(label, max_width);
    }
    let chars: Vec<&str> = gjc_tui::unicode::graphemes_str(label).collect();
    let head_budget = (max_width - 1).div_ceil(2);
    let tail_budget = max_width - 1 - head_budget;
    let mut head = String::new();
    for c in &chars {
        if visible_width(&format!("{head}{c}")) > head_budget {
            break;
        }
        head.push_str(c);
    }
    let mut tail = String::new();
    for c in chars.iter().rev() {
        let next = format!("{c}{tail}");
        if visible_width(&next) > tail_budget {
            break;
        }
        tail = next;
    }
    format!("{head}…{tail}")
}

/// 원본 `accountLocalPart`: 메일 주소의 로컬 부분.
fn account_local_part(label: &str) -> String {
    match label.rfind('@') {
        Some(at) if at > 0 => label[..at].to_string(),
        _ => label.to_string(),
    }
}

/// 원본 `truncateAccountLabels`: 구별 가능한 가장 읽기 쉬운 표현을 골라 `maxWidth`에 맞춘다.
fn truncate_account_labels(labels: &[String], max_width: usize) -> Vec<String> {
    let distinct = labels.iter().collect::<HashSet<_>>().len();
    let strategies: [fn(&str, usize) -> String; 4] = [
        |l, _| l.to_string(),
        |l, _| account_local_part(l),
        |l, w| truncate_job_label(&account_local_part(l), w),
        |l, w| squeeze_middle(&account_local_part(l), w),
    ];
    for strategy in strategies {
        let candidate: Vec<String> = labels.iter().map(|l| strategy(l, max_width)).collect();
        if candidate.iter().all(|c| visible_width(c) <= max_width) && candidate.iter().collect::<HashSet<_>>().len() == distinct {
            return candidate;
        }
    }
    labels
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let tag = format!("#{}", i + 1);
            let budget = (max_width.saturating_sub(visible_width(&tag))).max(1);
            format!("{}{tag}", truncate_job_label(&account_local_part(l), budget))
        })
        .collect()
}

/// 원본 `formatProviderName`: `-`·`_`를 띄어쓰기로 나눠 각 조각 첫 글자를 대문자로.
fn format_provider_name(provider: &str) -> String {
    provider
        .split(['-', '_'])
        .map(|part| {
            let mut ch = part.chars();
            match ch.next() {
                Some(first) => first.to_uppercase().collect::<String>() + ch.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// 원본 `formatNumber`(Intl en-US, 최대 소수 1자리).
fn format_number(v: f64) -> String {
    let s = format!("{v:.1}");
    s.strip_suffix(".0").unwrap_or(&s).to_string()
}

/// 원본 `resolveFraction`.
fn resolve_fraction(limit: &UsageLimit) -> Option<f64> {
    let amount = &limit.amount;
    if let Some(f) = amount.used_fraction {
        return Some(f);
    }
    if let (Some(u), Some(l)) = (amount.used, amount.limit)
        && l > 0.0
    {
        return Some(u / l);
    }
    if amount.unit == "percent"
        && let Some(u) = amount.used
    {
        return Some(u / 100.0);
    }
    None
}

/// 원본 `formatLimitTitle`.
fn limit_title(limit: &UsageLimit) -> String {
    match &limit.scope.tier {
        Some(tier) if !limit.label.to_lowercase().contains(&tier.to_lowercase()) => format!("{} ({tier})", limit.label),
        _ => limit.label.clone(),
    }
}

/// 원본 `formatWindowSuffix`.
fn window_suffix(label: &str, window_label: &str) -> String {
    let (label, window) = (label.to_lowercase(), window_label.to_lowercase());
    if window == "quota window" || label.contains(&window) {
        String::new()
    } else {
        gjc_ui::theme_state::theme().fg(gjc_ui::theme_keys::ThemeColor::Dim, &format!("({window_label})"))
    }
}

/// 원본 `formatAccountLabel`(리포트 메타의 이메일 → 한도 범위의 계정 → `account N`).
fn account_label(limit: &UsageLimit, report: &UsageReport, report_index: usize) -> String {
    if let Some(email) = report.metadata.get("email").and_then(Value::as_str).or(limit.scope.account_id.as_deref()) {
        return email.to_string();
    }
    if let Some(account) = report.metadata.get("accountId").and_then(Value::as_str) {
        return account.to_string();
    }
    format!("account {}", report_index + 1)
}

/// 원본 `formatUnlimitedReportLabel`.
fn unlimited_label(report: &UsageReport, report_index: usize) -> String {
    if let Some(email) = report.metadata.get("email").and_then(Value::as_str) {
        return email.to_string();
    }
    if let Some(account) = report.metadata.get("accountId").and_then(Value::as_str) {
        return account.to_string();
    }
    format!("account {}", report_index + 1)
}

/// 원본 `formatResetAt`: 하루 안이면 시각만, 아니면 날짜+시각(en-US).
fn format_reset_at(resets_at: f64, now_ms: f64) -> String {
    if resets_at - now_ms < 24.0 * 3_600_000.0 {
        local_time_ampm(resets_at)
    } else {
        local_datetime_ampm(resets_at)
    }
}

/// 원본 `formatResetShort`(헤더 행의 `(남은시간)` 꼬리표).
fn format_reset_short(limit: &UsageLimit, now_ms: f64) -> Option<String> {
    limit.window.as_ref().and_then(|w| w.resets_at).map(|r| format_duration_compact(r - now_ms))
}

/// 원본 `resolveResetRange`: 창 하나의 리셋 줄(계정마다 다르면 범위).
fn resolve_reset_range(limits: &[&UsageLimit], now_ms: f64) -> Option<String> {
    let absolute: Vec<f64> = limits
        .iter()
        .filter_map(|l| l.window.as_ref().and_then(|w| w.resets_at))
        .filter(|r| r.is_finite() && *r > now_ms)
        .collect();
    if absolute.is_empty() {
        return None;
    }
    let earliest = absolute.iter().copied().fold(f64::INFINITY, f64::min);
    let latest = absolute.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let at = format_reset_at(earliest, now_ms);
    if latest - earliest > 60_000.0 {
        Some(format!("resets in {}–{} (first {at})", reset_countdown(earliest, now_ms), reset_countdown(latest, now_ms)))
    } else {
        Some(format!("resets in {} ({at})", reset_countdown(earliest, now_ms)))
    }
}

/// 원본 `resolveAggregateStatus`.
fn aggregate_status(limits: &[&UsageLimit]) -> &'static str {
    let has_ok = limits.iter().any(|l| l.status.as_deref() == Some("ok"));
    let has_warning = limits.iter().any(|l| l.status.as_deref() == Some("warning"));
    let has_exhausted = limits.iter().any(|l| l.status.as_deref() == Some("exhausted"));
    if !has_ok && !has_warning && !has_exhausted {
        return "unknown";
    }
    if has_ok {
        return if has_warning || has_exhausted { "warning" } else { "ok" };
    }
    if has_warning {
        "warning"
    } else {
        "exhausted"
    }
}

/// 한 쌍으로 미터링하는 창(원본 `SIBLING_USAGE_WINDOWS`).
fn sibling_window(window_id: &str) -> Option<&'static str> {
    match window_id {
        "5h" => Some("7d"),
        "7d" => Some("5h"),
        _ => None,
    }
}

/// 원본 `usagePoolKey`: 창 지평과 무관하게 할당 풀 이름을 꺼낸다.
fn usage_pool_key(label: &str, window_label: &str) -> String {
    let window_text = window_label.trim().to_lowercase();
    let title = label.trim();
    if window_text.is_empty() {
        return title.to_string();
    }
    let lower = title.to_lowercase();
    if lower.len() != title.len() {
        return title.to_string();
    }
    let Some(index) = lower.rfind(&window_text) else {
        return title.to_string();
    };
    let mut stripped = format!("{}{}", &title[..index], &title[index + window_text.len()..]);
    stripped = stripped.split_whitespace().collect::<Vec<_>>().join(" ").trim().to_string();
    if stripped.is_empty() { title.to_string() } else { stripped }
}

/// 원본 `formatAggregateAmount`.
fn aggregate_amount(known: &[&UsageLimit], not_reported_count: usize) -> String {
    let suffix = if not_reported_count > 0 { format!(" · {not_reported_count} not reported") } else { String::new() };
    let fractions: Vec<f64> = known.iter().filter_map(|l| resolve_fraction(l)).collect();
    if fractions.len() == known.len() && !fractions.is_empty() {
        let sum: f64 = fractions.iter().sum();
        let avg_remaining = ((known.len() as f64 - sum) / known.len() as f64 * 100.0).max(0.0);
        return format!("{}% free{suffix}", format_number(avg_remaining));
    }
    let amounts: Vec<_> = known.iter().filter(|l| l.amount.used.is_some() && l.amount.limit.is_some_and(|l| l > 0.0)).collect();
    if amounts.len() == known.len() && !amounts.is_empty() {
        let total_used: f64 = amounts.iter().filter_map(|l| l.amount.used).sum();
        let total_limit: f64 = amounts.iter().filter_map(|l| l.amount.limit).sum();
        let remaining = if total_limit > 0.0 { (100.0 - total_used / total_limit * 100.0).max(0.0) } else { 0.0 };
        return format!("{}% free{suffix}", format_number(remaining));
    }
    format!("{} accts", known.len() + not_reported_count)
}

/// 원본 `resolveStatusIcon`·`resolveStatusColor`.
fn status_icon(status: &str) -> String {
    let theme = gjc_ui::theme_state::theme();
    match status {
        "exhausted" => theme.fg(gjc_ui::theme_keys::ThemeColor::Error, theme.symbol("status.error")),
        "warning" => theme.fg(gjc_ui::theme_keys::ThemeColor::Warning, theme.symbol("status.warning")),
        "ok" => theme.fg(gjc_ui::theme_keys::ThemeColor::Success, theme.symbol("status.success")),
        _ => theme.fg(gjc_ui::theme_keys::ThemeColor::Dim, theme.symbol("status.pending")),
    }
}

fn status_color(status: Option<&str>) -> gjc_ui::theme_keys::ThemeColor {
    match status {
        Some("exhausted") => gjc_ui::theme_keys::ThemeColor::Error,
        Some("warning") => gjc_ui::theme_keys::ThemeColor::Warning,
        Some("ok") => gjc_ui::theme_keys::ThemeColor::Success,
        _ => gjc_ui::theme_keys::ThemeColor::Dim,
    }
}

/// 원본 `renderUsageBar`.
fn render_usage_bar(limit: &UsageLimit, bar_width: usize) -> String {
    let theme = gjc_ui::theme_state::theme();
    let Some(fraction) = resolve_fraction(limit) else {
        return theme.fg(gjc_ui::theme_keys::ThemeColor::Dim, &"·".repeat(bar_width));
    };
    let clamped = fraction.clamp(0.0, 1.0);
    let exact = clamped * bar_width as f64;
    let full = exact.floor() as usize;
    let remainder = exact - full as f64;
    let partial = if remainder >= 2.0 / 3.0 {
        "▓"
    } else if remainder >= 1.0 / 3.0 {
        "▒"
    } else {
        ""
    };
    let leading = format!("{}{}", "█".repeat(full), partial);
    let empty = "░".repeat(bar_width.saturating_sub(full + usize::from(!partial.is_empty())));
    format!("{}{}", theme.fg(status_color(limit.status.as_deref()), &leading), theme.fg(gjc_ui::theme_keys::ThemeColor::Dim, &empty))
}

/// 원본 `resolveColumnWidth`.
fn resolve_column_width(count: usize, available: usize, trailing: usize) -> usize {
    if count == 0 {
        return BAR_WIDTH_MAX;
    }
    let indent = 2;
    let gaps = count - 1;
    let space = available.saturating_sub(indent + gaps + usize::from(trailing > 0) * (trailing + 1));
    let ideal = space / count;
    ideal.clamp(BAR_WIDTH_MIN, BAR_WIDTH_MAX)
}

/// 원본 `padColumn`: 보이는 폭이 부족하면 공백으로 채운다.
fn pad_column(text: &str, width: usize) -> String {
    let visible = visible_width(text);
    if visible >= width {
        return text.to_string();
    }
    format!("{text}{}", " ".repeat(width - visible))
}

/// 원본 `formatAccountHeaderRow`.
fn format_account_header_row(entries: &[(&UsageLimit, &UsageReport, usize)], now_ms: f64, column_width: usize) -> Vec<String> {
    let parts: Vec<(String, String)> = entries
        .iter()
        .map(|(limit, report, report_index)| {
            let reset = format_reset_short(limit, now_ms);
            (account_label(limit, report, *report_index), reset.map(|r| format!("({r})")).unwrap_or_default())
        })
        .collect();
    let max_suffix = parts.iter().map(|(_, s)| visible_width(s)).fold(0, usize::max);
    let gap = usize::from(max_suffix > 0);
    let prefix_budget = column_width.saturating_sub(max_suffix + gap);
    // 꼬리표가 최소 `x…` 자리와 같은 칸에 못 들어가면 라벨 전체를 자른다(원본 주석과 같다).
    if prefix_budget < 2 {
        return parts
            .iter()
            .map(|(label, suffix)| {
                let full = if suffix.is_empty() { label.clone() } else { format!("{label} {suffix}") };
                pad_column(&truncate_job_label(&full, column_width), column_width)
            })
            .collect();
    }
    let prefixes = truncate_account_labels(&parts.iter().map(|(l, _)| l.clone()).collect::<Vec<_>>(), prefix_budget);
    parts
        .iter()
        .enumerate()
        .map(|(i, (_, suffix))| {
            let prefix = &prefixes[i];
            let cell = format!("{prefix}{}", " ".repeat(prefix_budget.saturating_sub(visible_width(prefix))));
            if suffix.is_empty() {
                return format!("{cell}{}", " ".repeat(max_suffix + gap));
            }
            let suffix_pad = " ".repeat(max_suffix - visible_width(suffix));
            format!("{cell} {suffix_pad}{}", gjc_ui::theme_state::theme().fg(gjc_ui::theme_keys::ThemeColor::Dim, suffix))
        })
        .collect()
}

struct LimitGroup {
    label: String,
    pool_key: String,
    window_id: String,
    window_label: String,
    /// (한도, 리포트 인덱스, 표시 순서에서의 "보고 안 함" 표시)
    entries: Vec<(UsageLimit, usize, bool)>,
}

/// 원본 `renderUsageReports`: 사용량 패널 문자열.
pub fn render_usage_reports(reports: &[UsageReport], now_ms: f64, available_width: usize) -> String {
    let theme = gjc_ui::theme_state::theme();
    let mut lines: Vec<String> = Vec::new();
    let latest = reports.iter().map(|r| r.fetched_at).fold(0.0f64, f64::max);
    let suffix = if latest > 0.0 { format!(" ({} ago)", format_duration_compact(now_ms - latest)) } else { String::new() };
    lines.push(theme.bold(&theme.fg(gjc_ui::theme_keys::ThemeColor::Accent, &format!("Usage{suffix}"))));

    let mut grouped: Vec<(&str, Vec<&UsageReport>)> = Vec::new();
    for report in reports {
        match grouped.iter_mut().find(|(p, _)| *p == report.provider.as_str()) {
            Some((_, list)) => list.push(report),
            None => grouped.push((report.provider.as_str(), vec![report])),
        }
    }
    // 원본: 풀 사용량 합계 오름차순, 같으면 공급자 이름순(localeCompare 근사로 바이트 순).
    grouped.sort_by(|a, b| {
        let total = |rs: &[&UsageReport]| rs.iter().flat_map(|r| collapse_limits(&r.limits, now_ms)).map(|l| resolve_fraction(&l).unwrap_or(0.0)).sum::<f64>();
        total(&a.1).partial_cmp(&total(&b.1)).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.0.cmp(b.0))
    });

    for (provider, provider_reports) in &grouped {
        lines.push(String::new());
        lines.push(theme.bold(&theme.fg(gjc_ui::theme_keys::ThemeColor::Accent, &format_provider_name(provider))));
        let display_limits: Vec<Vec<UsageLimit>> = provider_reports.iter().map(|r| collapse_limits(&r.limits, now_ms)).collect();
        let reported_windows: Vec<HashSet<String>> = display_limits
            .iter()
            .map(|limits| {
                limits
                    .iter()
                    .map(|l| {
                        let window_id = l.window.as_ref().map(|w| w.id.clone()).or_else(|| l.scope.window_id.clone()).unwrap_or_else(|| "default".to_string());
                        let window_label = l.window.as_ref().map(|w| w.label.clone()).unwrap_or_else(|| window_id.clone());
                        format!("{}|{}", usage_pool_key(&limit_title(l), &window_label), window_id)
                    })
                    .collect()
            })
            .collect();

        let mut groups: Vec<LimitGroup> = Vec::new();
        let mut group_index: HashMap<String, usize> = HashMap::new();
        for (report_index, limits) in display_limits.iter().enumerate() {
            for limit in limits {
                let window_id = limit.window.as_ref().map(|w| w.id.clone()).or_else(|| limit.scope.window_id.clone()).unwrap_or_else(|| "default".to_string());
                let title = limit_title(limit);
                let window_label = limit.window.as_ref().map(|w| w.label.clone()).unwrap_or_else(|| window_id.clone());
                let key = format!("{title}|{window_id}");
                let index = *group_index.entry(key).or_insert_with(|| {
                    groups.push(LimitGroup {
                        label: title.clone(),
                        pool_key: usage_pool_key(&title, &window_label),
                        window_id: window_id.clone(),
                        window_label: window_label.clone(),
                        entries: Vec::new(),
                    });
                    groups.len() - 1
                });
                groups[index].entries.push((limit.clone(), report_index, false));
            }
        }

        // 한 창만 보고하는 리포트도 형제 행에서 칸이 사라지지 않게 "보고 안 함" 한도를 보탠다(원본 notReportedLimits).
        let mut siblings: Vec<(usize, UsageLimit, usize)> = Vec::new();
        for (gi, group) in groups.iter().enumerate() {
            let Some(sibling_id) = sibling_window(&group.window_id) else { continue };
            let sibling_key = format!("{}|{}", group.pool_key, sibling_id);
            for (report_index, reported) in reported_windows.iter().enumerate() {
                if reported.contains(&format!("{}|{}", group.pool_key, group.window_id)) || !reported.contains(&sibling_key) {
                    continue;
                }
                siblings.push((gi, UsageLimit {
                    id: format!("not-reported:{}:{}:{}", group.pool_key, group.window_id, report_index),
                    label: group.label.clone(),
                    scope: crate::account_inventory::UsageScope { provider: provider.to_string(), window_id: Some(group.window_id.clone()), ..Default::default() },
                    window: None,
                    amount: crate::account_inventory::UsageAmount { unit: "percent".to_string(), ..Default::default() },
                    status: Some("unknown".to_string()),
                    notes: None,
                }, report_index));
            }
        }
        for (gi, limit, report_index) in siblings {
            groups[gi].entries.push((limit, report_index, true));
        }

        // 계정 열 순서: 창 그룹 전체에서 같은 위치에 오도록 리포트를 순위 매긴다(합계 사용량 내림, 라벨 오름).
        let mut ranked: Vec<(f64, String, usize)> = provider_reports
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let total = display_limits[i].iter().map(|l| resolve_fraction(l).unwrap_or(0.0)).sum::<f64>();
                let label = match r.limits.first() {
                    Some(first) => account_label(first, r, i),
                    None => unlimited_label(r, i),
                };
                (total, label, i)
            })
            .collect();
        ranked.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.1.cmp(&b.1)));
        let account_rank: HashMap<usize, usize> = ranked.iter().enumerate().map(|(rank, (_, _, i))| (*i, rank)).collect();

        let mut label_order: HashMap<String, usize> = HashMap::new();
        for group in &groups {
            if !label_order.contains_key(&group.label) {
                label_order.insert(group.label.clone(), label_order.len());
            }
        }
        let window_order = |label: &str| {
            let lower = label.to_lowercase();
            if lower.contains("5 hour") || lower == "5h" {
                0
            } else if lower.contains("7 day") || lower.contains("weekly") || lower == "7d" {
                1
            } else {
                2
            }
        };
        let mut ordered: Vec<&LimitGroup> = groups.iter().collect();
        ordered.sort_by_key(|g| (*label_order.get(&g.label).unwrap_or(&0), window_order(&g.window_label)));

        struct RenderGroup<'a> {
            group: &'a LimitGroup,
            sorted: Vec<(UsageLimit, usize, bool)>,
        }
        let mut renderables: Vec<RenderGroup> = Vec::new();
        for group in &ordered {
            let mut entries = group.entries.clone();
            entries.sort_by(|a, b| {
                let (ra, rb) = (account_rank.get(&a.1).copied().unwrap_or(usize::MAX), account_rank.get(&b.1).copied().unwrap_or(usize::MAX));
                ra.cmp(&rb)
            });
            renderables.push(RenderGroup { group, sorted: entries });
        }

        let section_count = renderables.iter().map(|g| g.sorted.len()).fold(0, usize::max);
        let amount_texts: Vec<String> = renderables
            .iter()
            .map(|g| {
                let known: Vec<&UsageLimit> = g.sorted.iter().filter(|(_, _, nr)| !*nr).map(|(l, _, _)| l).collect();
                let not_reported = g.sorted.len() - known.len();
                aggregate_amount(&known, not_reported)
            })
            .collect();
        let section_trailing = amount_texts.iter().map(|t| visible_width(t)).fold(0, usize::max);
        let column_width = resolve_column_width(section_count, available_width, section_trailing);

        for (gi, g) in renderables.iter().enumerate() {
            let known: Vec<&UsageLimit> = g.sorted.iter().filter(|(_, _, nr)| !*nr).map(|(l, _, _)| l).collect();
            let not_reported = g.sorted.len() - known.len();
            let reported_status = aggregate_status(&known);
            // 보고 안 된 창은 자료가 없을 뿐 고갈 증거가 아니다.
            let status = if reported_status == "exhausted" && not_reported > 0 { "warning" } else { reported_status };
            let icon = status_icon(status);
            let window_suffix = window_suffix(&g.group.label, &g.group.window_label);
            lines.push(format!("{icon} {} {window_suffix}", theme.bold(&g.group.label)).trim().to_string());

            let limit_refs: Vec<&UsageLimit> = g.sorted.iter().map(|(l, _, _)| l).collect();
            let entries: Vec<(&UsageLimit, &UsageReport, usize)> = g.sorted.iter().map(|(l, i, _)| (l, provider_reports[*i], *i)).collect();
            let header = format_account_header_row(&entries, now_ms, column_width);
            lines.push(format!("  {}", header.join(" ")).trim_end().to_string());
            let bars: Vec<String> = g.sorted.iter().map(|(l, _, _)| pad_column(&render_usage_bar(l, column_width), column_width)).collect();
            lines.push(format!("  {} {}", bars.join(" "), amount_texts[gi]).trim_end().to_string());
            if let Some(reset) = resolve_reset_range(&limit_refs, now_ms) {
                lines.push(format!("  {}", theme.fg(gjc_ui::theme_keys::ThemeColor::Dim, &reset)).trim_end().to_string());
            }
            let notes: Vec<String> = g.sorted.iter().filter_map(|(l, _, _)| l.notes.clone()).flatten().collect();
            if !notes.is_empty() {
                lines.push(format!("  {}", theme.fg(gjc_ui::theme_keys::ThemeColor::Dim, &notes.join(" • "))).trim_end().to_string());
            }
        }

        // 한도가 없는 계정(사업/기업 요금제 등).
        for (i, report) in provider_reports.iter().enumerate() {
            if !report.limits.is_empty() {
                continue;
            }
            let label = unlimited_label(report, i);
            lines.push(format!(
                "{} {label} {}",
                theme.fg(gjc_ui::theme_keys::ThemeColor::Success, theme.symbol("status.success")),
                theme.fg(gjc_ui::theme_keys::ThemeColor::Dim, "-- no limits")
            ));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account_inventory::{UsageAmount, UsageScope};

    fn limit(label: &str, window_id: &str, used_fraction: Option<f64>) -> UsageLimit {
        UsageLimit {
            id: label.to_string(),
            label: label.to_string(),
            scope: UsageScope { provider: "cp".to_string(), window_id: Some(window_id.to_string()), ..Default::default() },
            window: Some(UsageWindow { id: window_id.to_string(), label: window_id.to_string(), duration_ms: None, resets_at: None }),
            amount: UsageAmount { used_fraction, unit: "percent".to_string(), ..Default::default() },
            status: Some("ok".to_string()),
            notes: None,
        }
    }

    #[test]
    fn format_duration은_원본과_같다() {
        assert_eq!(format_duration(0.0), "0s");
        assert_eq!(format_duration(59_500.0), "1m");
        assert_eq!(format_duration(60_000.0), "1m");
        assert_eq!(format_duration(3_599_000.0), "1h");
        assert_eq!(format_duration(3_600_000.0), "1h");
        assert_eq!(format_duration(47.4 * 3_600_000.0), "47h");
        assert_eq!(format_duration(48.1 * 3_600_000.0), "2d");
    }
    #[test]
    fn format_duration_compact는_두_단위다() {
        assert_eq!(format_duration_compact(999.0), "999ms");
        assert_eq!(format_duration_compact(50_900.0), "50.9s");
        assert_eq!(format_duration_compact(59_999.0), "59.9s");
        assert_eq!(format_duration_compact(60_000.0), "1m");
        assert_eq!(format_duration_compact(5_430_000.0), "1h30m");
        assert_eq!(format_duration_compact(7_200_000.0), "2h");
        assert_eq!(format_duration_compact(201_600_000.0), "2d8h");
        assert_eq!(format_duration_compact(86_400_000.0), "1d");
    }

    #[test]
    fn 사용량_금액_서식이_원본과_같다() {
        let l = limit("L", "5h", Some(0.425));
        assert_eq!(format_usage_amount(&l), "42.50% used (57.5% left)");
        let mut l2 = limit("L", "5h", None);
        l2.amount.used = Some(13.0);
        l2.amount.unit = "tokens".to_string();
        assert_eq!(format_usage_amount(&l2), "13.00 tokens used");
        let mut l3 = limit("L", "5h", None);
        l3.amount.used = None;
        l3.amount.unit = "percent".to_string();
        assert_eq!(format_usage_amount(&l3), "unknown used");
    }

    #[test]
    fn 접힘은_키마다_가장_큰_사용률을_남긴다() {
        let a = limit("Gemini", "5h", Some(0.2));
        let b = limit("Gemini", "5h", Some(0.8));
        let c = limit("Gemini", "7d", Some(0.1));
        let out = collapse_limits(&[a, b, c], 0.0);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].amount.used_fraction, Some(0.8));
    }

    #[test]
    fn 안티그래비티_모델_행은_풀_라벨로_묶인다() {
        let mut l = limit("gemini-2.5-pro", "5h", Some(0.5));
        l.scope.provider = "google-antigravity".to_string();
        l.scope.model_id = Some("gemini-2.5-pro".to_string());
        let mut e = limit("tab_gemini-inline", "5h", Some(0.1));
        e.scope.provider = "google-antigravity".to_string();
        e.scope.model_id = Some("tab_gemini-inline".to_string());
        let out = collapse_limits(&[l, e], 0.0);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].label, "Gemini");
    }

    #[test]
    fn pool_key는_창_문구를_지운다() {
        assert_eq!(usage_pool_key("Claude 7 Day", "7 Day"), "Claude");
        assert_eq!(usage_pool_key("Gemini", "Weekly"), "Gemini");
        assert_eq!(usage_pool_key("5 Hour", "5 Hour"), "5 Hour");
    }

    #[test]
    fn truncate_head는_줄_단위로만_자른다() {
        let s = "a\nb\nc";
        assert_eq!(truncate_head(s, 2, 100), "a\nb");
        assert_eq!(truncate_head(&"x".repeat(40_000), 10, 32_768), "");
        assert_eq!(truncate_head("a\n", 100, 1), "a");
    }
}

//! OAuth 사용량 기반 자격 순위(원본 `AuthStorage.#rankOAuthSelections`·`#tryOAuthCredential`의 사용량 검사, `auth-storage.ts` 6134·6847).
//!
//! 저장 OAuth 행이 둘 이상이고 공급자에 순위 전략(`DEFAULT_RANKING_STRATEGIES`: openai-codex·anthropic·grok-build·google-antigravity)이
//! 있으면, 세션이 이미 쓸 수 있는 행에 붙어 있지 않은 한 사용량 보고서로 행을 다시 세운다. 소진된 보고서는 그 행을 막는다
//! (`#markExhaustedUsageBlocks`, 프로세스 메모리의 `auth_store::mark_blocked`).
//!
//! 보고서는 `agent.db` `cache` 표의 `usage_cache:report:…` 행에서 읽는다(원본 `cache-only` 모드의 `#peekFreshUsageReport`:
//! 한 번 실행하고 끝나는 print·RPC 실행은 사용량 끝점을 두드리지 않고 오래 사는 호스트가 남긴 보고서만 쓴다, `main.ts` 2343).

use crate::sqlite_ro::{Db, Val};
use serde_json::{Map, Value};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::Path;

/// 원본 `MODEL_FAMILY_TIERS`: 모델 범위로 보는 `scope.tier` 값.
const MODEL_FAMILY_TIERS: [&str; 3] = ["opus", "sonnet", "haiku"];
/// 원본 `AuthStorage.#defaultBackoffMs`: 풀리는 시각을 모를 때의 막힘 길이.
pub const DEFAULT_BACKOFF_MS: u64 = 60_000;
const HOUR_MS: f64 = 3_600_000.0;

/// 원본 `CredentialRankingMode`(`auth.credentialRankingMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RankingMode {
    #[default]
    Balanced,
    EarliestReset,
}

impl RankingMode {
    /// 원본 `resolveRankingMode`.
    pub fn parse(v: &str) -> Option<RankingMode> {
        match v {
            "balanced" => Some(RankingMode::Balanced),
            "earliest-reset" => Some(RankingMode::EarliestReset),
            _ => None,
        }
    }
}

/// 이 프로세스의 순위 방식. 시작할 때 `GJC_CREDENTIAL_RANKING_MODE` → 전역 `auth.credentialRankingMode` → `balanced` 순으로 정한다.
pub fn ranking_mode() -> &'static std::sync::Mutex<RankingMode> {
    static MODE: std::sync::OnceLock<std::sync::Mutex<RankingMode>> = std::sync::OnceLock::new();
    MODE.get_or_init(Default::default)
}

/// 원본 `#buildUsageCacheIdentity`. `data`는 저장 자격 JSON, `kind`는 `oauth`|`api_key`.
pub fn usage_credential_identity(data: &Map<String, Value>, kind: &str) -> String {
    let get = |k: &str| data.get(k).and_then(Value::as_str);
    let mut parts = vec![kind.to_string()];
    let account_id = get("accountId").map(str::trim).filter(|s| !s.is_empty());
    if let Some(v) = account_id {
        parts.push(format!("account:{v}"));
    }
    let email = get("email").map(|e| e.trim().to_lowercase()).filter(|s| !s.is_empty());
    if let Some(v) = email.as_ref() {
        parts.push(format!("email:{v}"));
    }
    let project = get("projectId").map(str::trim).filter(|s| !s.is_empty());
    if let Some(v) = project {
        parts.push(format!("project:{v}"));
    }
    let enterprise = get("enterpriseUrl").map(|e| e.trim().to_lowercase()).filter(|s| !s.is_empty());
    if let Some(v) = enterprise {
        parts.push(format!("enterprise:{v}"));
    }
    let profile = get("profileArn").map(str::trim).filter(|s| !s.is_empty());
    if let Some(v) = profile {
        parts.push(format!("profile:{v}"));
    }
    let org = get("organizationId").map(str::trim).filter(|s| !s.is_empty());
    if let Some(v) = org {
        parts.push(format!("org:{v}"));
    }
    // 안정 식별자가 없을 때만 비밀 해시로 대체한다(토큰 회전마다 캐시가 어긋나지 않게).
    if !(account_id.is_some() || email.is_some() || profile.is_some()) {
        let secret = [get("key"), get("refresh"), get("access")].into_iter().flatten().map(str::trim).find(|s| !s.is_empty());
        match secret {
            Some(s) => parts.push(format!("secret:{:x}", gjc_ai::common::wyhash(0, s.as_bytes()))),
            None => parts.push("anonymous".to_string()),
        }
    }
    parts.join("|")
}

/// 원본 `usageReportSchemaTag`(google-antigravity만 `|schema:2`).
pub fn usage_schema_tag(provider: &str) -> &'static str {
    if provider == "google-antigravity" { "|schema:2" } else { "" }
}

/// 원본 `USAGE_CACHE_PREFIX` + `#buildUsageReportCacheKey`. `base_url`은 모델의 `baseUrl`(없으면 `default`).
pub fn usage_report_cache_key(provider: &str, base_url: Option<&str>, data: &Map<String, Value>, kind: &str) -> String {
    let base = base_url.map(str::trim).map(|b| b.trim_end_matches('/').to_string()).filter(|b| !b.is_empty()).unwrap_or_else(|| "default".to_string());
    format!("usage_cache:report:{provider}:{base}:{}{}", usage_credential_identity(data, kind), usage_schema_tag(provider))
}

/// `cache` 표에서 아직 살아 있는 사용량 캐시 행(`key → value`). 원본 `getCache`는 `expires_at > 지금(초)`인 행만 본다.
pub fn read_usage_cache(agent_db: &Path) -> HashMap<String, String> {
    let now_sec = (now_ms() / 1000.0) as i64;
    let mut out = HashMap::new();
    let Some(db) = Db::open(agent_db) else { return out };
    for row in db.table_rows("cache").into_iter().flatten() {
        let (Some(k), Some(v)) = (row.cols.first().and_then(Val::as_text), row.cols.get(1).and_then(Val::as_text)) else { continue };
        if !k.starts_with("usage_cache:report:") || row.cols.get(2).and_then(Val::as_int).unwrap_or(0) <= now_sec {
            continue;
        }
        out.insert(k.to_string(), v.to_string());
    }
    out
}

/// 원본 `#peekFreshUsageReport`(로컬 저장소): 내부 `expiresAt`이 아직 지나지 않은 보고서. 실패를 기억한 `null` 값은 보고서가 없다.
pub fn peek_fresh_report(cache: &HashMap<String, String>, key: &str, now_ms: f64) -> Option<Value> {
    let entry = serde_json::from_str::<Value>(cache.get(key)?).ok()?;
    let expires_at = entry.get("expiresAt").and_then(Value::as_f64).filter(|e| e.is_finite() && *e != 0.0)?;
    if expires_at <= now_ms {
        return None;
    }
    entry.get("value").filter(|v| v.is_object()).cloned()
}

pub fn now_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_millis() as f64)
}

fn limits(report: &Value) -> &[Value] {
    report.get("limits").and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn num(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|n| n.is_finite())
}

fn scope_str<'a>(limit: &'a Value, key: &str) -> Option<&'a str> {
    limit.get("scope")?.get(key)?.as_str()
}

fn amount(limit: &Value, key: &str) -> Option<f64> {
    num(limit.get("amount").and_then(|a| a.get(key)))
}

fn window_reset(limit: &Value) -> Option<f64> {
    num(limit.get("window").and_then(|w| w.get("resetsAt")))
}

/// 원본 `#isUsageLimitExhausted`.
fn is_exhausted(limit: &Value) -> bool {
    if limit.get("status").and_then(Value::as_str) == Some("exhausted") {
        return true;
    }
    let get = |k: &str| limit.get("amount").and_then(|a| a.get(k)).and_then(Value::as_f64);
    if get("usedFraction").is_some_and(|f| f >= 1.0) || get("remainingFraction").is_some_and(|f| f <= 0.0) {
        return true;
    }
    if let (Some(used), Some(lim)) = (get("used"), get("limit"))
        && used >= lim
    {
        return true;
    }
    if get("remaining").is_some_and(|r| r <= 0.0) {
        return true;
    }
    limit.get("amount").and_then(|a| a.get("unit")).and_then(Value::as_str) == Some("percent") && get("used").is_some_and(|u| u >= 100.0)
}

fn family_tier(limit: &Value) -> Option<String> {
    scope_str(limit, "tier").map(|t| t.trim().to_lowercase()).filter(|t| MODEL_FAMILY_TIERS.contains(&t.as_str()))
}

fn scoped_model(limit: &Value) -> Option<&str> {
    scope_str(limit, "modelId").map(str::trim).filter(|m| !m.is_empty())
}

/// 원본 `#isModelScopedLimit`.
fn is_model_scoped(limit: &Value) -> bool {
    scoped_model(limit).is_some() || family_tier(limit).is_some()
}

/// 원본 `resolveAntigravityQuotaPool`.
pub(crate) fn antigravity_pool(model_id: &str) -> Option<&'static str> {
    let id = model_id.trim().to_lowercase();
    if id.is_empty() || id.starts_with("tab_") || id.starts_with("chat_") {
        return None;
    }
    if id.starts_with("claude") || id.starts_with("gpt-oss") || id.starts_with("gpt-") {
        return Some("claude-gpt");
    }
    if id.starts_with("gemini") && id.contains("argon") {
        return Some("gemini-argon");
    }
    id.starts_with("gemini").then_some("gemini")
}

/// 원본 `#limitAppliesToModel`.
fn applies_to_model(limit: &Value, model_id: Option<&str>, all: &[Value]) -> bool {
    let Some(wanted) = model_id.map(str::trim) else { return true };
    let wanted_lower = wanted.to_lowercase();
    if let Some(scoped) = scoped_model(limit) {
        if wanted_lower == scoped.to_lowercase() {
            return true;
        }
        if scope_str(limit, "provider") == Some("google-antigravity") {
            let exact = all.iter().any(|e| scoped_model(e).is_some_and(|m| m.to_lowercase() == wanted_lower));
            if !exact && let Some(pool) = antigravity_pool(wanted) && Some(pool) == antigravity_pool(scoped) {
                return true;
            }
        }
        return false;
    }
    match family_tier(limit) {
        Some(tier) => wanted_lower.contains(&tier),
        None => true,
    }
}

/// 원본 `#isUsageLimitReached`.
pub fn is_usage_limit_reached(report: &Value, model_id: Option<&str>) -> bool {
    let all = limits(report);
    match model_id.map(str::trim) {
        None => {
            if all.iter().any(|l| !is_model_scoped(l) && is_exhausted(l)) {
                return true;
            }
            let scoped: Vec<&Value> = all.iter().filter(|l| is_model_scoped(l)).collect();
            !scoped.is_empty() && scoped.iter().all(|l| is_exhausted(l))
        }
        Some(m) => all.iter().any(|l| applies_to_model(l, Some(m), all) && is_exhausted(l)),
    }
}

/// 원본 `#getUsageResetAtMs`.
fn usage_reset_at(report: &Value, now: f64, model_id: Option<&str>) -> Option<f64> {
    let all = limits(report);
    all.iter().filter(|l| applies_to_model(l, model_id, all) && is_exhausted(l)).filter_map(window_reset).filter(|r| *r > now).reduce(f64::min)
}

/// 원본 `#markExhaustedUsageBlocks`(+ `#exhaustedLimitBlockTargets`).
pub fn mark_exhausted_blocks(storage: &str, row: i64, report: &Value, now: f64, fallback_until: f64) {
    let mut wide: Option<f64> = None;
    let mut wide_without_reset = false;
    let mut scoped: Vec<(String, f64)> = Vec::new();
    for limit in limits(report).iter().filter(|l| is_exhausted(l)) {
        let usable = window_reset(limit).filter(|r| *r > now);
        let model = scoped_model(limit).map(str::to_string).or_else(|| family_tier(limit));
        match model {
            None => match usable {
                None => wide_without_reset = true,
                Some(r) => wide = Some(wide.map_or(r, |w| w.min(r))),
            },
            Some(m) => scoped.push((m, usable.unwrap_or(fallback_until))),
        }
    }
    if wide.is_none() && wide_without_reset {
        wide = Some(fallback_until);
    }
    if wide.is_some() || scoped.is_empty() {
        crate::auth_store::mark_blocked(storage, "oauth", row, wide.unwrap_or(fallback_until) as u64, None);
    }
    for (model, until) in scoped {
        crate::auth_store::mark_blocked(storage, "oauth", row, until as u64, Some(&model));
    }
}

/// 원본 `CredentialRankingStrategy` 가운데 쓰는 부분: 주·보조 창 고르기와 창 기본 길이, 우선 가산.
#[derive(Clone, Copy)]
pub struct Strategy {
    provider: &'static str,
    primary_ms: f64,
    secondary_ms: f64,
}

/// 원본 `resolveDefaultRankingStrategy`(`DEFAULT_RANKING_STRATEGIES`).
pub fn strategy_for(provider: &str) -> Option<Strategy> {
    let (provider, primary_ms, secondary_ms) = match provider {
        "openai-codex" => ("openai-codex", HOUR_MS, 7.0 * 24.0 * HOUR_MS),
        "anthropic" => ("anthropic", 5.0 * HOUR_MS, 7.0 * 24.0 * HOUR_MS),
        "grok-build" => ("grok-build", 5.0 * HOUR_MS, 30.0 * 24.0 * HOUR_MS),
        "google-antigravity" => ("google-antigravity", 5.0 * HOUR_MS, 7.0 * 24.0 * HOUR_MS),
        _ => return None,
    };
    Some(Strategy { provider, primary_ms, secondary_ms })
}

fn window_id(limit: &Value) -> Option<String> {
    limit.get("window").and_then(|w| w.get("id")).and_then(Value::as_str).or_else(|| scope_str(limit, "windowId")).map(str::to_lowercase)
}

impl Strategy {
    /// 원본 `findWindowLimits`.
    fn find_windows(&self, all: &[Value]) -> (Option<Value>, Option<Value>) {
        let by_id = |id: &str| all.iter().find(|l| l.get("id").and_then(Value::as_str) == Some(id)).cloned();
        match self.provider {
            "openai-codex" => {
                let find = |key: &str| {
                    by_id(&format!("openai-codex:{key}"))
                        .or_else(|| all.iter().find(|l| l.get("id").and_then(Value::as_str).is_some_and(|i| i.to_lowercase().contains(key))).cloned())
                        .or_else(|| {
                            let wid = if key == "secondary" { "7d" } else { "1h" };
                            all.iter().find(|l| scope_str(l, "windowId").map(str::to_lowercase).as_deref() == Some(wid)).cloned()
                        })
                };
                (find("primary"), find("secondary"))
            }
            "anthropic" => (by_id("anthropic:5h"), by_id("anthropic:7d")),
            "grok-build" => (None, by_id("grok-build:weekly").or_else(|| by_id("grok-build:7d"))),
            _ => {
                let five = all.iter().find(|l| window_id(l).as_deref() == Some("5h")).cloned();
                let weekly = all.iter().find(|l| matches!(window_id(l).as_deref(), Some("7d" | "weekly"))).cloned();
                let fallback = all.first().cloned();
                let primary = five.clone().or_else(|| weekly.clone()).or_else(|| fallback.clone());
                let secondary = weekly.or(five).or(fallback);
                // 손대지 않은 5시간 창은 `지금 + 5시간`으로 미끄러지는 지평이라 `resetsAt`을 지운다.
                let normalize = |l: Option<Value>| {
                    l.map(|mut l| {
                        let untouched = window_id(&l).as_deref() == Some("5h") && amount(&l, "usedFraction") == Some(0.0);
                        if untouched && let Some(w) = l.get_mut("window").and_then(Value::as_object_mut) {
                            w.remove("resetsAt");
                        }
                        l
                    })
                };
                (normalize(primary), normalize(secondary))
            }
        }
    }

    /// 원본 `hasPriorityBoost`(openai-codex만): 손대지 않은 5시간 주 창.
    fn priority_boost(&self, primary: Option<&Value>) -> bool {
        if self.provider != "openai-codex" {
            return false;
        }
        let Some(p) = primary else { return false };
        let five_hour = scope_str(p, "windowId").map(str::to_lowercase).as_deref() == Some("5h")
            || num(p.get("window").and_then(|w| w.get("durationMs"))).is_some_and(|d| (d - 5.0 * HOUR_MS).abs() <= 60_000.0);
        five_hour && amount(p, "usedFraction") == Some(0.0)
    }
}

/// 원본 `#normalizeUsageFraction`: 모르면 0.5.
fn used_fraction(limit: Option<&Value>) -> f64 {
    limit.and_then(|l| amount(l, "usedFraction")).map_or(0.5, |f| f.clamp(0.0, 1.0))
}

/// 원본 `#computeWindowDrainRate`: 창 안에서 시간당 소모율.
fn drain_rate(limit: Option<&Value>, now: f64, fallback_ms: f64) -> f64 {
    let used = used_fraction(limit);
    let duration = limit.and_then(|l| num(l.get("window").and_then(|w| w.get("durationMs")))).unwrap_or(fallback_ms);
    if !duration.is_finite() || duration <= 0.0 {
        return used;
    }
    let Some(reset) = limit.and_then(window_reset) else { return used };
    let remaining = (reset - now).clamp(0.0, duration);
    let elapsed = duration - remaining;
    if elapsed <= 0.0 {
        return used;
    }
    used / (elapsed / HOUR_MS)
}

/// 순위 매길 후보 하나.
pub struct Ranked<T> {
    pub item: T,
    /// 순위에서 본 보고서(원본 `usage`). `checked`가 참이면 시도 때 다시 읽지 않는다(`usagePrechecked`).
    pub usage: Option<Value>,
    pub checked: bool,
}

/// 원본 `#rankOAuthSelections`. `items`는 해시 순서(`#getCredentialOrder`)로 들어온다. 막히지 않은 행은 보고서를 읽고,
/// 이 모델에 소진된 보고서는 그 행을 막는다. 정렬: 막히지 않은 행 먼저(막힌 행끼리는 풀리는 시각 순), 우선 가산,
/// `earliest-reset`이면 이른 초기화, 보조 창 소모율·사용률, 주 창 소모율·사용률, 원래 순서.
pub fn rank<T>(items: Vec<T>, id_of: impl Fn(&T) -> i64, report_of: impl Fn(&T) -> Option<Value>, storage: &str, model_id: Option<&str>, strategy: Strategy) -> Vec<Ranked<T>> {
    struct Entry<T> {
        r: Ranked<T>,
        blocked: bool,
        blocked_until: f64,
        boost: bool,
        sec_drain: f64,
        sec_used: f64,
        pri_drain: f64,
        pri_used: f64,
        reset_at: f64,
        pos: usize,
    }
    let now = now_ms();
    let mode = *ranking_mode().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut entries: Vec<Entry<T>> = Vec::new();
    for (pos, item) in items.into_iter().enumerate() {
        let id = id_of(&item);
        let mut blocked_until = crate::auth_store::blocked_until(storage, "oauth", id, model_id).map(|u| u as f64);
        let (usage, checked) = if blocked_until.is_some() { (None, false) } else { (report_of(&item), true) };
        if blocked_until.is_none()
            && let Some(u) = usage.as_ref()
            && is_usage_limit_reached(u, model_id)
        {
            let fallback = now_ms() + DEFAULT_BACKOFF_MS as f64;
            blocked_until = Some(usage_reset_at(u, now, model_id).unwrap_or(fallback));
            mark_exhausted_blocks(storage, id, u, now, fallback);
        }
        // 이 모델에 걸리는 창으로만 순위를 매긴다.
        let scoped: Vec<Value> = match (usage.as_ref(), model_id) {
            (Some(u), Some(m)) => limits(u).iter().filter(|l| applies_to_model(l, Some(m), limits(u))).cloned().collect(),
            (Some(u), None) => limits(u).to_vec(),
            (None, _) => Vec::new(),
        };
        let (primary, secondary) = if usage.is_some() { strategy.find_windows(&scoped) } else { (None, None) };
        let sec_target = secondary.as_ref().or(primary.as_ref());
        let reset_at = primary.as_ref().and_then(window_reset).or_else(|| secondary.as_ref().and_then(window_reset)).unwrap_or(f64::INFINITY);
        entries.push(Entry {
            boost: strategy.priority_boost(primary.as_ref()),
            sec_used: used_fraction(sec_target),
            sec_drain: drain_rate(sec_target, now, strategy.secondary_ms),
            pri_used: used_fraction(primary.as_ref()),
            pri_drain: drain_rate(primary.as_ref(), now, strategy.primary_ms),
            reset_at,
            blocked: blocked_until.is_some(),
            blocked_until: blocked_until.unwrap_or(f64::INFINITY),
            pos,
            r: Ranked { item, usage, checked },
        });
    }
    let cmp = |a: f64, b: f64| a.partial_cmp(&b).unwrap_or(Ordering::Equal);
    entries.sort_by(|l, r| {
        if l.blocked != r.blocked {
            return if l.blocked { Ordering::Greater } else { Ordering::Less };
        }
        if l.blocked {
            return cmp(l.blocked_until, r.blocked_until).then(l.pos.cmp(&r.pos));
        }
        if l.boost != r.boost {
            return if l.boost { Ordering::Less } else { Ordering::Greater };
        }
        if mode == RankingMode::EarliestReset && l.reset_at != r.reset_at {
            return cmp(l.reset_at, r.reset_at);
        }
        cmp(l.sec_drain, r.sec_drain)
            .then(cmp(l.sec_used, r.sec_used))
            .then(cmp(l.pri_drain, r.pri_drain))
            .then(cmp(l.pri_used, r.pri_used))
            .then(l.pos.cmp(&r.pos))
    });
    entries.into_iter().map(|e| e.r).collect()
}

/// 요청 하나의 OAuth 후보 차례(원본 `#resolveOAuthSelection`의 후보 준비 + `#tryOAuthCredential`의 사용량 검사).
///
/// 1. 세션 id 해시 차례(`#getCredentialOrder`).
/// 2. 순위 전략이 있고 행이 둘 이상(또는 고정 행)이면 사용량을 본다(`checkUsage`). 고정이 없고 세션이 쓸 수 있는 행에 붙어 있지 않으면
///    사용량으로 순위를 매긴다(`shouldRank`: 세션 도중 계정을 바꾸면 서버 쪽 프롬프트 캐시가 식는다).
/// 3. 세션 포인터 행, `--prefer-credential` 행을 앞으로(`auth_store::order_oauth_candidates`와 같은 차례).
/// 4. 차례대로 시도하며 이 모델에 소진된 보고서를 가진 행은 막고 건너뛴다. 쓸 수 있는 첫 행에서 멈춘다.
///
/// 막힌 행을 빼거나 모두 막혔을 때 맨 앞 행을 남기는 일은 부르는 쪽(`ModelRegistry::provider_api_key`)이 한다.
#[allow(clippy::too_many_arguments)]
pub fn order_for_request<T>(
    mut rows: Vec<T>,
    provider: &str,
    storage: &str,
    model_id: Option<&str>,
    base_url: Option<&str>,
    agent_db: &Path,
    pinned: bool,
    id_of: impl Fn(&T) -> i64,
    data_of: impl Fn(&T) -> Option<Map<String, Value>>,
) -> Vec<T> {
    crate::auth_store::rotate_for_session(&mut rows);
    let strategy = strategy_for(provider);
    let check_usage = strategy.is_some() && (pinned || rows.len() > 1);
    // 전역 `auth.credentialPreferences`(고정 행이 있으면 보지 않는다). 상한이 있는 항목은 순위 전략이 없어도 사용량을 읽는다.
    let configured = if pinned { None } else { crate::auth_store::configured_preferences().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(storage).cloned() };
    let wants_usage = check_usage || configured.as_ref().is_some_and(|p| p.iter().any(|e| e.max_used_fraction.is_some()));
    let cache = if wants_usage && !agent_db.as_os_str().is_empty() { read_usage_cache(agent_db) } else { HashMap::new() };
    // 대화형·ACP(원본 `usageProbeMode: network`)는 캐시가 없으면 끝점을 조회한다(`#getUsageReport` → `#fetchUsageCached`).
    let network = wants_usage && crate::usage_fetch::network() && !agent_db.as_os_str().is_empty();
    let fetched: std::cell::RefCell<HashMap<i64, Option<Value>>> = Default::default();
    let request_of = |item: &T| -> Option<crate::usage_fetch::UsageRequest> {
        Some(crate::usage_fetch::UsageRequest { provider: provider.to_string(), base_url: base_url.map(str::to_string), data: data_of(item)?, kind: "oauth".into(), row_id: Some(id_of(item)) })
    };
    let report_of = |item: &T| -> Option<Value> {
        if network {
            let id = id_of(item);
            if let Some(v) = fetched.borrow().get(&id) {
                return v.clone();
            }
            let v = request_of(item).and_then(|r| fetch_reports(agent_db, vec![r]).pop().flatten());
            fetched.borrow_mut().insert(id, v.clone());
            return v;
        }
        let data = data_of(item)?;
        peek_fresh_report(&cache, &usage_report_cache_key(provider, base_url, &data, "oauth"), now_ms())
    };
    let session = crate::auth_store::session_row(storage);
    let session_available = session.is_some_and(|s| crate::auth_store::blocked_until(storage, "oauth", s, model_id).is_none());
    let mut prechecked: HashMap<i64, Option<Value>> = HashMap::new();
    if let Some(strategy) = strategy.filter(|_| !pinned && check_usage && !session_available) {
        if network {
            // 원본 `#rankOAuthSelections`: 막히지 않은 후보의 보고서를 한꺼번에 조회한다.
            let todo: Vec<(i64, crate::usage_fetch::UsageRequest)> = rows
                .iter()
                .filter(|r| crate::auth_store::blocked_until(storage, "oauth", id_of(*r), model_id).is_none())
                .filter_map(|r| Some((id_of(r), request_of(r)?)))
                .collect();
            let (ids, requests): (Vec<i64>, Vec<_>) = todo.into_iter().unzip();
            let reports = fetch_reports(agent_db, requests);
            fetched.borrow_mut().extend(ids.into_iter().zip(reports));
        }
        let ranked = rank(rows, &id_of, report_of, storage, model_id, strategy);
        rows = Vec::with_capacity(ranked.len());
        for r in ranked {
            if r.checked {
                prechecked.insert(id_of(&r.item), r.usage);
            }
            rows.push(r.item);
        }
    }
    let preferred = crate::auth_store::preferences().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(storage).copied();
    // 원본: 설정한 선호는 `--prefer-credential`이 없고 세션이 쓸 수 있는 행에 붙어 있지 않을 때만 자격을 고른다.
    if let Some(prefs) = configured.filter(|_| preferred.is_none() && !session_available) {
        let usage_of = |item: &T| match prechecked.get(&id_of(item)) {
            Some(u) => u.clone(),
            None => {
                let u = report_of(item);
                prechecked.insert(id_of(item), u.clone());
                u
            }
        };
        apply_configured_preferences(&mut rows, &prefs, storage, model_id, strategy, &id_of, &data_of, usage_of);
    }
    crate::auth_store::prefer_first(&mut rows, session, &id_of);
    crate::auth_store::prefer_first(&mut rows, preferred, &id_of);
    if check_usage {
        let now = now_ms();
        for item in &rows {
            let id = id_of(item);
            if crate::auth_store::blocked_until(storage, "oauth", id, model_id).is_some() {
                continue;
            }
            let usage = match prechecked.remove(&id) {
                Some(u) => u,
                None => report_of(item),
            };
            match usage {
                Some(u) if is_usage_limit_reached(&u, model_id) => mark_exhausted_blocks(storage, id, &u, now, now + DEFAULT_BACKOFF_MS as f64),
                _ => break,
            }
        }
    }
    rows
}

/// 원본 `#applyConfiguredCredentialPreferences`: 상한 아래의 쓸 수 있는 선호 항목을 목록 순서로 맨 앞에, 나머지 후보는 순위 순서 그대로,
/// 상한에 닿은 항목은 목록 순서로 맨 뒤에 둔다. 없거나 막힌 항목은 건너뛰고 제자리에 남는다. 두 항목이 한 저장 행을 가리키면
/// (시작 검사 뒤 로그인으로 생길 수 있다) 목록 전체를 무시하고 보통 순위를 쓴다. 사용량을 모르면 상한을 넘은 것으로 보지 않는다.
#[allow(clippy::too_many_arguments)]
fn apply_configured_preferences<T>(
    rows: &mut Vec<T>,
    prefs: &[crate::startup_auth::Preference],
    storage: &str,
    model_id: Option<&str>,
    strategy: Option<Strategy>,
    id_of: &impl Fn(&T) -> i64,
    data_of: &impl Fn(&T) -> Option<Map<String, Value>>,
    mut usage_of: impl FnMut(&T) -> Option<Value>,
) {
    // `#findCredentialBySelector`: 저장 순서(id 순)에서 처음 맞는 행. 후보는 모두 OAuth 행이다.
    let designated = |p: &crate::startup_auth::Preference| -> Option<i64> {
        rows.iter().filter(|r| data_of(r).is_some_and(|d| p.selector.matches_data(id_of(r), true, &d))).map(id_of).min()
    };
    let mut seen = std::collections::HashSet::new();
    let mut matched: Vec<(usize, Option<f64>)> = Vec::new();
    for p in prefs {
        let Some(id) = designated(p) else { continue };
        if !seen.insert(id) {
            return;
        }
        if crate::auth_store::blocked_until(storage, "oauth", id, model_id).is_some() {
            continue;
        }
        if let Some(at) = rows.iter().position(|r| id_of(r) == id) {
            matched.push((at, p.max_used_fraction));
        }
    }
    if matched.is_empty() {
        return;
    }
    let mut capped_flags = Vec::with_capacity(matched.len());
    for (at, cap) in &matched {
        let over = cap.is_some_and(|cap| {
            let usage = usage_of(&rows[*at]);
            max_known_used_fraction(usage.as_ref(), model_id, strategy).is_some_and(|used| used >= cap)
        });
        capped_flags.push(over);
    }
    let mut slots: Vec<Option<T>> = std::mem::take(rows).into_iter().map(Some).collect();
    let mut preferred = Vec::new();
    let mut capped = Vec::new();
    for ((at, _), over) in matched.iter().zip(capped_flags) {
        let item = slots[*at].take().expect("선호 항목은 서로 다른 행이다");
        if over { capped.push(item) } else { preferred.push(item) }
    }
    rows.extend(preferred);
    rows.extend(slots.into_iter().flatten());
    rows.extend(capped);
}

/// 원본 `#maxKnownUsedFraction`(이 모델에 걸리는 창으로 좁힌 보고서): 순위 전략이 있으면 주·보조 창, 없으면 모든 창에서 가장 큰 사용 비율.
fn max_known_used_fraction(usage: Option<&Value>, model_id: Option<&str>, strategy: Option<Strategy>) -> Option<f64> {
    let usage = usage?;
    let all = limits(usage);
    let scoped: Vec<Value> = all.iter().filter(|l| model_id.is_none() || applies_to_model(l, model_id, all)).cloned().collect();
    let windows: Vec<Value> = match strategy {
        Some(s) => {
            let (primary, secondary) = s.find_windows(&scoped);
            primary.into_iter().chain(secondary).collect()
        }
        None => scoped,
    };
    windows.iter().filter_map(|l| amount(l, "usedFraction")).filter(|f| f.is_finite()).reduce(f64::max)
}

/// 동기 문맥에서 여러 자격의 보고서를 한꺼번에 조회한다. 원본 `#rankOAuthSelections`처럼 전체 제한은 `max(5초, 요청 제한×1.5)`이고,
/// 넘으면 모두 보고서 없음으로 본다.
fn fetch_reports(agent_db: &Path, requests: Vec<crate::usage_fetch::UsageRequest>) -> Vec<Option<Value>> {
    let n = requests.len();
    if n == 0 {
        return Vec::new();
    }
    let path = agent_db.to_path_buf();
    let limit = std::time::Duration::from_millis((crate::usage_fetch::REQUEST_TIMEOUT_MS * 3 / 2).max(5_000));
    crate::usage_fetch::block_on(async move {
        let db = crate::auth_store::AuthDb::new(&path);
        let all = futures::future::join_all(requests.iter().map(|r| crate::usage_fetch::fetch_cached(&db, r)));
        tokio::time::timeout(limit, all).await.ok()
    })
    .flatten()
    .unwrap_or_else(|| vec![None; n])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn lim(id: &str, wid: &str, dur: f64, used: f64, reset: f64, tier: Option<&str>) -> Value {
        let mut scope = json!({"provider": "anthropic", "windowId": wid});
        if let Some(t) = tier {
            scope["tier"] = json!(t);
        }
        json!({"id": id, "scope": scope, "window": {"id": wid, "durationMs": dur, "resetsAt": reset},
               "amount": {"used": used * 100.0, "limit": 100, "usedFraction": used, "remainingFraction": 1.0 - used, "unit": "percent"}})
    }

    #[test]
    fn 모델_계열_창은_다른_모델을_막지_않는다() {
        let now = now_ms();
        let r = json!({"limits": [lim("anthropic:5h", "5h", 5.0 * HOUR_MS, 0.1, now + HOUR_MS, None), lim("anthropic:7d:opus", "7d", 168.0 * HOUR_MS, 1.0, now + HOUR_MS, Some("opus"))]});
        assert!(!is_usage_limit_reached(&r, Some("claude-sonnet-4-5")));
        assert!(is_usage_limit_reached(&r, Some("claude-opus-4-5")));
        // 모델을 모르면 모델 범위 창이 모두 소진됐을 때만 막힌다.
        assert!(is_usage_limit_reached(&r, None));
    }

    #[test]
    fn 소모율이_낮은_행이_앞선다() {
        let now = now_ms();
        let heavy = json!({"limits": [lim("anthropic:5h", "5h", 5.0 * HOUR_MS, 0.8, now + HOUR_MS, None), lim("anthropic:7d", "7d", 168.0 * HOUR_MS, 0.5, now + 72.0 * HOUR_MS, None)]});
        let light = json!({"limits": [lim("anthropic:5h", "5h", 5.0 * HOUR_MS, 0.1, now + HOUR_MS, None), lim("anthropic:7d", "7d", 168.0 * HOUR_MS, 0.1, now + 72.0 * HOUR_MS, None)]});
        let items = vec![(9001_i64, Some(heavy)), (9002, Some(light)), (9003, None)];
        let out = rank(items, |i| i.0, |i| i.1.clone(), "usage-rank-test", Some("claude-sonnet-4-5"), strategy_for("anthropic").unwrap());
        assert_eq!(out.iter().map(|r| r.item.0).collect::<Vec<_>>(), vec![9002, 9001, 9003]);
    }

    #[test]
    fn 설정한_선호는_상한_아래를_앞에_넘은_항목을_뒤에_둔다() {
        use crate::startup_auth::{Preference, Selector};
        let now = now_ms();
        let used = |f: f64| json!({"limits": [lim("anthropic:5h", "5h", 5.0 * HOUR_MS, f, now + HOUR_MS, None)]});
        let row = |id: i64, email: &str, usage: Option<Value>| (id, json!({"email": email}).as_object().cloned().unwrap(), usage);
        let pref = |email: &str, cap: Option<f64>| Preference { selector: Selector { kind: "email", value: email.into() }, max_used_fraction: cap };
        let order = |rows: Vec<(i64, Map<String, Value>, Option<Value>)>, prefs: &[Preference]| {
            let mut rows = rows;
            let usage: HashMap<i64, Option<Value>> = rows.iter().map(|r| (r.0, r.2.clone())).collect();
            apply_configured_preferences(&mut rows, prefs, "pref-test", Some("m"), strategy_for("anthropic"), &|r: &(i64, Map<String, Value>, Option<Value>)| r.0, &|r: &(i64, Map<String, Value>, Option<Value>)| Some(r.1.clone()), |r: &(i64, Map<String, Value>, Option<Value>)| usage[&r.0].clone());
            rows.iter().map(|r| r.0).collect::<Vec<_>>()
        };
        let rows = || vec![row(9203, "c@b.c", None), row(9201, "a@b.c", Some(used(0.1))), row(9202, "B@b.c", Some(used(0.8)))];
        // b는 상한 50%를 넘어 맨 뒤, a가 앞, 나머지(c)는 순위 자리 그대로.
        assert_eq!(order(rows(), &[pref("b@b.c", Some(0.5)), pref("a@b.c", None)]), vec![9201, 9203, 9202]);
        // 상한이 없거나 사용량을 모르면 앞세운다.
        assert_eq!(order(rows(), &[pref("b@b.c", None), pref("c@b.c", Some(0.1))]), vec![9202, 9203, 9201]);
        // 없는 계정은 건너뛴다.
        assert_eq!(order(rows(), &[pref("z@b.c", None), pref("a@b.c", None)]), vec![9201, 9203, 9202]);
        // 두 항목이 한 행을 가리키면 목록을 통째로 무시한다.
        let dup = Preference { selector: Selector { kind: "email", value: "b@B.c".into() }, max_used_fraction: None };
        assert_eq!(order(rows(), &[pref("a@b.c", None), pref("b@b.c", None), dup]), vec![9203, 9201, 9202]);
    }

    #[test]
    fn 소진된_보고서는_행을_막고_뒤로_보낸다() {
        let now = now_ms();
        let gone = json!({"limits": [lim("anthropic:5h", "5h", 5.0 * HOUR_MS, 1.0, now + HOUR_MS, None)]});
        let items = vec![(9101_i64, Some(gone)), (9102, None)];
        let out = rank(items, |i| i.0, |i| i.1.clone(), "usage-rank-test2", Some("m"), strategy_for("anthropic").unwrap());
        assert_eq!(out.iter().map(|r| r.item.0).collect::<Vec<_>>(), vec![9102, 9101]);
        let until = crate::auth_store::blocked_until("usage-rank-test2", "oauth", 9101, Some("m")).unwrap() as f64;
        assert!((until - (now + HOUR_MS)).abs() < 2_000.0);
    }
}

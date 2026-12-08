//! 사용량 끝점 실제 조회(원본 `AuthStorage.fetchUsageReports`·`#fetchUsageCached`·`#fetchAndCacheUsageReport`·`#fetchUsageUncached`,
//! 공급자 구현 `usage/claude.ts`).
//!
//! 원본은 대화형·ACP에서만 끝점을 두드린다(`main.ts`: 그 밖의 모드는 `setUsageProbeMode("cache-only")`). 그래서 이 모듈의 조회는
//! [`set_network`]로 켠 프로세스에서만 쓰이고, 꺼져 있으면 자격 순위는 `agent.db` 캐시만 읽는다(`usage_rank`).
//!
//! 캐시 형식(원본 `AuthStorageUsageCache`): `cache` 표의 `usage_cache:report:<공급자>:<주소>:<신원>` 행에
//! `{"value": 보고서(raw 제외) | null, "expiresAt": ms}`. 행 만료는 성공이면 `max(expiresAt, 지금+24시간)`, 실패 기억(null)이면 `expiresAt`.
//! - 성공: 5분 ± 25% 뒤 다시 조회한다(계정마다 갱신 시각을 흩는다).
//! - 실패: 24시간 안의 마지막 성공 보고가 있으면 그것을 10초 ± 25%, 없으면 null을 60초 ± 25% 기억한다.
//! - 여러 프로세스: 같은 키를 `usage_fetch_lease:<키>` 임대 행(15초)으로 한 프로세스만 조회하고, 나머지는 그 결과를 기다린다.
//!   한 프로세스 안에서는 같은 키의 조회를 하나로 합친다.
//! - 전체 조회(`fetchUsageReports`)는 결과 목록을 `usage_cache:reports:<해시>`에 임대 길이(15초)만큼 남긴다.
//!
//! 원본과 다른 점: 임대 대기 중 캐시 확인 간격이 25ms가 아니라 250ms다(행 읽기마다 sqlite3 실행 파일을 띄운다).
//! `accept-encoding`은 HTTP 클라이언트가 푸는 gzip만 알린다. 지금 공급자 구현은 anthropic 하나다.

use crate::auth_store::AuthDb;
use crate::usage_rank::{usage_credential_identity, usage_report_cache_key, usage_schema_tag};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

const REPORT_TTL_MS: f64 = 5.0 * 60_000.0;
const LAST_GOOD_RETENTION_MS: f64 = 24.0 * 3_600_000.0;
const FAILURE_BACKOFF_MS: f64 = 10_000.0;
const FAILURE_NEGATIVE_TTL_MS: f64 = 60_000.0;
/// 원본 `DEFAULT_USAGE_REQUEST_TIMEOUT_MS`.
pub const REQUEST_TIMEOUT_MS: u64 = 10_000;
/// 원본 `#usageFetchLeaseMs` = 요청 제한 + `USAGE_FETCH_LEASE_GRACE_MS`(5초).
const LEASE_MS: i64 = REQUEST_TIMEOUT_MS as i64 + 5_000;
const WAIT_POLL: Duration = Duration::from_millis(250);

static NETWORK: AtomicBool = AtomicBool::new(false);

/// 원본 `setUsageProbeMode`: 켜면(대화형·ACP) 자격 순위·사용량 표시가 끝점을 조회한다.
pub fn set_network(on: bool) {
    NETWORK.store(on, Ordering::SeqCst);
}

pub fn network() -> bool {
    NETWORK.load(Ordering::SeqCst)
}

/// 만료가 가까운 OAuth 행을 갱신해 새 자격 JSON을 돌려주는 훅(원본 `#fetchUsageUncached`·`checkCredentials`의 선갱신).
/// 갱신 조율은 `gjc-cli`에 있다. 실패는 오류 문구.
/// 마지막 인자가 참이면 아직 만료되지 않은 토큰도 갱신한다(원본 401 복구의 `expires: 0`).
pub type RowRefreshHook = fn(&Path, &str, i64, bool) -> Result<String, String>;
static ROW_REFRESH_HOOK: OnceLock<RowRefreshHook> = OnceLock::new();

pub fn set_row_refresh_hook(hook: RowRefreshHook) {
    let _ = ROW_REFRESH_HOOK.set(hook);
}

fn now_ms() -> f64 {
    crate::usage_rank::now_ms()
}

fn rand_unit() -> f64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
    (h.finish() >> 11) as f64 / (1u64 << 53) as f64
}

/// JS 숫자처럼 쓴다: 정수 값은 정수로(`JSON.stringify(80)`은 `80`).
fn js_num(v: f64) -> Value {
    if v.is_finite() && v.fract() == 0.0 && v.abs() < 9_007_199_254_740_992.0 { json!(v as i64) } else { json!(v) }
}

fn lease_owner() -> &'static str {
    static OWNER: OnceLock<String> = OnceLock::new();
    OWNER.get_or_init(|| format!("gjcn-usage-{}-{:08x}", std::process::id(), (rand_unit() * u32::MAX as f64) as u32))
}

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        // 원본 Bun `fetch`는 공급자가 정하지 않으면 `User-Agent: Bun/1.4.0`을 보낸다(GitHub API는 UA 없는 요청을 거절한다).
        reqwest::Client::builder()
            .user_agent("Bun/1.4.0")
            .danger_accept_invalid_certs(std::env::var("NODE_TLS_REJECT_UNAUTHORIZED").is_ok_and(|v| v == "0"))
            .build()
            .unwrap_or_default()
    })
}

// ── 공급자 구현 공용 ─────────────────────────────────────────────────────────────

mod copilot;
mod grok;
mod kimi;
mod zai;

/// 공급자 구현이 던진 오류: 원본 `UsageAuthenticationError`(HTTP 401, 한 번 강제 갱신해 다시 묻는다)와 그 밖의 오류.
enum ProviderError {
    Auth(String),
    Failed(String),
}

impl ProviderError {
    fn message(self) -> String {
        match self {
            ProviderError::Auth(m) | ProviderError::Failed(m) => m,
        }
    }
}

type ProviderResult = Result<Option<Value>, ProviderError>;

/// Bun `fetch`가 던지는 네트워크 오류 문구.
fn net_failed(e: &reqwest::Error) -> ProviderError {
    ProviderError::Failed(gjc_ai::bedrock::network_message(e))
}

/// `await response.json()`: 본문이 JSON이 아니면 Bun 문구로 던진다.
async fn json_body(resp: reqwest::Response) -> Result<Value, ProviderError> {
    let bytes = resp.bytes().await.map_err(|e| net_failed(&e))?;
    if bytes.is_empty() {
        return Err(ProviderError::Failed("Unexpected end of JSON input".into()));
    }
    serde_json::from_slice(&bytes).map_err(|_| ProviderError::Failed("Failed to parse JSON".into()))
}

/// 원본 `utils.toNumber`: 유한한 숫자, 또는 `Number()`로 유한하게 읽히는 비어 있지 않은 문자열.
fn js_number(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return None;
            }
            let lower = t.to_ascii_lowercase();
            let radix = [("0x", 16), ("0o", 8), ("0b", 2)].into_iter().find(|(p, _)| lower.starts_with(p));
            if let Some((p, r)) = radix {
                return u64::from_str_radix(&lower[p.len()..], r).ok().map(|n| n as f64);
            }
            if lower.contains("inf") || lower.contains("nan") || t.contains('_') {
                return None;
            }
            t.parse::<f64>().ok().filter(|f| f.is_finite())
        }
        _ => None,
    }
}

/// `Date.parse`: ISO(시간대 없으면 날짜만은 UTC, 시각이 있으면 현지)·RFC 2822.
fn js_date_parse(s: &str) -> Option<f64> {
    use chrono::{NaiveDate, NaiveDateTime, TimeZone};
    let t = s.trim();
    if let Ok(d) = chrono::DateTime::parse_from_rfc3339(t) {
        return Some(d.timestamp_millis() as f64);
    }
    if let Ok(d) = chrono::DateTime::parse_from_rfc2822(t) {
        return Some(d.timestamp_millis() as f64);
    }
    if let Ok(d) = NaiveDate::parse_from_str(t, "%Y-%m-%d") {
        return d.and_hms_opt(0, 0, 0).map(|n| n.and_utc().timestamp_millis() as f64);
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(n) = NaiveDateTime::parse_from_str(t, fmt) {
            return chrono::Local.from_local_datetime(&n).earliest().map(|d| d.timestamp_millis() as f64);
        }
    }
    None
}

/// `undefined` 필드를 빼고 JSON 객체를 만든다(원본 객체 리터럴의 키 순서 그대로).
fn obj(fields: Vec<(&str, Option<Value>)>) -> Value {
    Value::Object(fields.into_iter().filter_map(|(k, v)| v.map(|v| (k.to_string(), v))).collect())
}

fn opt_num(v: Option<f64>) -> Option<Value> {
    v.map(js_num)
}

/// 자격 JSON의 문자열 필드(빈 문자열 포함, 원본 `credential.x`).
fn data_str<'a>(data: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    data.get(key).and_then(Value::as_str)
}

/// 사용량 조회 하나(원본 `UsageRequestDescriptor`): 공급자, 모델 주소, 저장 자격 JSON과 종류, 저장 행 id.
#[derive(Clone)]
pub struct UsageRequest {
    pub provider: String,
    pub base_url: Option<String>,
    pub data: Map<String, Value>,
    pub kind: String,
    pub row_id: Option<i64>,
}

impl UsageRequest {
    fn cache_key(&self) -> String {
        usage_report_cache_key(&self.provider, self.base_url.as_deref(), &self.data, &self.kind)
    }

    /// 원본 `#buildUsageReportsCacheKey`의 한 줄.
    fn snapshot_line(&self) -> String {
        let base = self.base_url.as_deref().map(|b| b.trim().trim_end_matches('/').to_string()).filter(|b| !b.is_empty()).unwrap_or_else(|| "default".into());
        format!("{}:{base}:{}{}", self.provider, usage_credential_identity(&self.data, &self.kind), usage_schema_tag(&self.provider))
    }
}

/// 원본 `DEFAULT_USAGE_PROVIDER_DESCRIPTORS`의 공급자(차례 그대로, #8197).
pub const PROVIDERS: [&str; 6] = ["openai-codex", "kimi-code", "anthropic", "zai", "github-copilot", "grok-build"];

/// 사용량 구현이 있는 공급자인가(원본 `#usageProviderResolver`).
pub fn has_impl(provider: &str) -> bool {
    PROVIDERS.contains(&provider)
}

/// 원본 기술자의 `supports`. `data`는 저장 자격 JSON(API 키는 `{"key": …}`).
pub fn supports(provider: &str, kind: &str, data: &Map<String, Value>) -> bool {
    let truthy = |k: &str| data_str(data, k).is_some_and(|s| !s.is_empty());
    match provider {
        "openai-codex" | "kimi-code" | "anthropic" => kind == "oauth",
        "grok-build" => true,
        "zai" => kind == "api_key",
        "github-copilot" => if kind == "oauth" { truthy("refresh") || truthy("access") } else { truthy("key") },
        _ => false,
    }
}

/// 원본 `scrubHealthReason`: 비밀 원문(사이 공백 허용)·Bearer·키=값·제어 글자를 지우고 256자로 자른다.
pub fn scrub_health_reason(reason: &str, secrets: &[&str]) -> String {
    use regex::Regex;
    static RES: OnceLock<[Regex; 5]> = OnceLock::new();
    let res = RES.get_or_init(|| {
        [
            Regex::new("\u{1b}\\[[0-?]*[ -/]*[@-~]").unwrap(),
            Regex::new("(?i)bearer\\s+[^\\s,;]+").unwrap(),
            Regex::new("(?i)(api[_-]?key|token|secret|authorization)[=:]\\s*[^\\s,;]+").unwrap(),
            Regex::new("[\u{0}-\u{1f}\u{7f}-\u{9f}]+").unwrap(),
            Regex::new("[\r\n\t ]+").unwrap(),
        ]
    });
    let mut value = res[0].replace_all(reason, "").into_owned();
    for secret in secrets.iter().filter(|s| !s.is_empty()) {
        value = value.split(secret).collect::<Vec<_>>().join("[redacted]");
        let pattern = secret.chars().map(|c| regex::escape(&c.to_string())).collect::<Vec<_>>().join("\\s*");
        if let Ok(re) = Regex::new(&pattern) {
            value = re.replace_all(&value, "[redacted]").into_owned();
        }
    }
    let value = res[1].replace_all(&value, "Bearer [redacted]");
    let value = res[2].replace_all(&value, "$1=[redacted]");
    let value = res[3].replace_all(&value, " ");
    let value = res[4].replace_all(&value, " ");
    let value = value.trim();
    // `slice(0, 253)`은 UTF-16 단위다.
    let value = if value.encode_utf16().count() > 256 { format!("{}...", String::from_utf16_lossy(&value.encode_utf16().take(253).collect::<Vec<_>>())) } else { value.to_string() };
    if value.is_empty() { "credential check failed".into() } else { value }
}

// ── 캐시 ─────────────────────────────────────────────────────────────────────

fn parse_entry(raw: &str) -> Option<(Value, f64)> {
    let entry = serde_json::from_str::<Value>(raw).ok()?;
    let exp = entry.get("expiresAt").and_then(Value::as_f64)?;
    Some((entry.get("value").cloned().unwrap_or(Value::Null), exp))
}

/// 원본 `persistedUsageCacheValue`: 보고서(와 보고서 목록)에서 `raw`를 뺀다.
fn persisted(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(persisted).collect()),
        Value::Object(m) if m.get("provider").is_some_and(Value::is_string) && m.get("fetchedAt").is_some_and(Value::is_number) && m.get("limits").is_some_and(Value::is_array) => {
            let mut m = m.clone();
            m.shift_remove("raw");
            Value::Object(m)
        }
        other => other.clone(),
    }
}

/// 원본 `AuthStorageUsageCache.set`. `key`는 `usage_cache:` 접두어를 포함한다.
fn cache_set(db: &AuthDb, key: &str, value: &Value, expires_at: f64) {
    let payload = json!({"value": persisted(value), "expiresAt": js_num(expires_at)}).to_string();
    let durable = if value.is_null() { expires_at } else { expires_at.max(now_ms() + LAST_GOOD_RETENTION_MS) };
    let _ = db.set_cache(&[(key.to_string(), payload, (durable / 1000.0).floor() as i64)]);
}

/// 신선한 캐시 값(보고서 또는 실패 기억 null). 없거나 지났으면 `None`.
fn cache_fresh(db: &AuthDb, key: &str) -> Option<Value> {
    let (value, exp) = parse_entry(&db.get_cache(key, false)?)?;
    (exp > now_ms()).then_some(value)
}

/// 원본 `#readRetainedLastGoodUsage`: 만료와 관계없이 마지막 성공 보고서가 `fetchedAt` 기준 24시간 안이면.
fn retained_last_good(db: &AuthDb, key: &str) -> Option<Value> {
    let (value, _) = parse_entry(&db.get_cache(key, true)?)?;
    let fetched = value.get("fetchedAt")?.as_f64().filter(|f| f.is_finite()).unwrap_or(0.0);
    (value.is_object() && fetched + LAST_GOOD_RETENTION_MS > now_ms()).then_some(value)
}

// ── 한 자격 조회 ───────────────────────────────────────────────────────────────

type Cell = Arc<tokio::sync::OnceCell<Option<Value>>>;

fn inflight() -> &'static Mutex<HashMap<String, Cell>> {
    static MAP: OnceLock<Mutex<HashMap<String, Cell>>> = OnceLock::new();
    MAP.get_or_init(Default::default)
}

/// 원본 `#fetchUsageCached`: 신선한 캐시 → 같은 프로세스의 진행 중 조회 → 임대(다른 프로세스가 쥐었으면 그 결과를 기다림) → 조회·기록.
pub async fn fetch_cached(db: &AuthDb, request: &UsageRequest) -> Option<Value> {
    let key = request.cache_key();
    if let Some(v) = cache_fresh(db, &key) {
        return v.is_object().then_some(v);
    }
    let cell = inflight().lock().unwrap_or_else(std::sync::PoisonError::into_inner).entry(key.clone()).or_default().clone();
    let out = cell.get_or_init(|| fetch_with_lease(db, request, &key)).await.clone();
    let mut map = inflight().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if map.get(&key).is_some_and(|c| Arc::ptr_eq(c, &cell)) {
        map.remove(&key);
    }
    out
}

async fn fetch_with_lease(db: &AuthDb, request: &UsageRequest, key: &str) -> Option<Value> {
    let lease_key = key.strip_prefix("usage_cache:").unwrap_or(key);
    let claim = db.try_claim_cache_lease(lease_key, lease_owner(), now_ms() as i64, LEASE_MS);
    if claim == Some(false) {
        // 다른 프로세스가 조회 중이다: 그 결과(캐시)가 오거나 임대가 풀릴 때까지 기다린다.
        let deadline = now_ms() + LEASE_MS as f64;
        let mut acquired = false;
        while now_ms() < deadline {
            tokio::time::sleep(WAIT_POLL).await;
            if let Some(v) = cache_fresh(db, key) {
                return v.is_object().then_some(v);
            }
            if db.try_claim_cache_lease(lease_key, lease_owner(), now_ms() as i64, LEASE_MS) == Some(true) {
                acquired = true;
                break;
            }
        }
        if !acquired {
            return retained_last_good(db, key);
        }
    }
    let out = fetch_and_cache(db, request, key).await;
    if claim.is_some() {
        db.release_cache_lease(lease_key, lease_owner());
    }
    out
}

/// 원본 `#fetchAndCacheUsageReport`.
async fn fetch_and_cache(db: &AuthDb, request: &UsageRequest, key: &str) -> Option<Value> {
    let agent_db = db.path().to_path_buf();
    if let Some(report) = fetch_uncached(&agent_db, request).await {
        let ttl = REPORT_TTL_MS + REPORT_TTL_MS * (rand_unit() * 0.5 - 0.25);
        cache_set(db, key, &report, now_ms() + ttl);
        return Some(report);
    }
    let last_good = retained_last_good(db, key);
    let backoff = if last_good.is_some() { FAILURE_BACKOFF_MS } else { FAILURE_NEGATIVE_TTL_MS };
    let jitter = backoff * (rand_unit() * 0.5 - 0.25);
    cache_set(db, key, last_good.as_ref().unwrap_or(&Value::Null), now_ms() + backoff + jitter);
    last_good
}

/// 원본 `#fetchUsageUncached`: 만료가 가까운 OAuth 자격은 먼저 갱신하고(실패하면 원래 자격으로), 공급자 구현을 부른다. 전체 10초 제한.
async fn fetch_uncached(agent_db: &Path, request: &UsageRequest) -> Option<Value> {
    let mut request = request.clone();
    let expires = request.data.get("expires").and_then(Value::as_f64);
    if request.kind == "oauth"
        && let (Some(exp), Some(id), Some(hook)) = (expires, request.row_id, ROW_REFRESH_HOOK.get().copied())
        && now_ms() + gjc_ai::oauth::REFRESH_SKEW_MS as f64 >= exp
        && request.data.get("access").is_some()
        && request.data.get("refresh").is_some()
    {
        let (db, provider) = (agent_db.to_path_buf(), request.provider.clone());
        if let Ok(Ok(data)) = tokio::task::spawn_blocking(move || hook(&db, &provider, id, false)).await
            && let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&data)
        {
            request.data = m;
        }
    }
    if !supports(&request.provider, &request.kind, &request.data) {
        return None;
    }
    let provider = request.provider.clone();
    fetch_provider_timed(fetch_with_auth_recovery(agent_db, &mut request), &provider).await.ok().flatten()
}

/// 공급자 구현(원본 `provider.fetchUsage`, #8197).
async fn fetch_provider(request: &UsageRequest) -> ProviderResult {
    match request.provider.as_str() {
        "anthropic" => Ok(claude::fetch(request).await),
        "openai-codex" => codex::fetch(request).await,
        "kimi-code" => kimi::fetch(request).await,
        "zai" => zai::fetch(request).await,
        "github-copilot" => copilot::fetch(request).await,
        "grok-build" => grok::fetch(request).await,
        _ => Ok(None),
    }
}

/// 원본 `AbortSignal.timeout`: 제한 시간이 지나면 오류를 잡는 구현은 `null`, 그대로 던지는 구현은 그 오류가 된다.
async fn fetch_provider_timed(fut: impl std::future::Future<Output = Result<Option<Value>, ProviderError>>, provider: &str) -> Result<Option<Value>, ProviderError> {
    match tokio::time::timeout(Duration::from_millis(REQUEST_TIMEOUT_MS), fut).await {
        Ok(r) => r,
        Err(_) if provider == "grok-build" => Err(ProviderError::Failed("The operation timed out.".into())),
        Err(_) => Ok(None),
    }
}

/// 원본 `#fetchUsageWithAuthRecovery`: 401이면 이 행의 OAuth를 한 번 강제로 갱신해 다시 묻는다(두 번째 401은 오류).
/// 갱신하면 `request.data`가 새 자격으로 바뀐다.
async fn fetch_with_auth_recovery(agent_db: &Path, request: &mut UsageRequest) -> ProviderResult {
    let err = match fetch_provider(request).await {
        Err(ProviderError::Auth(e)) if request.kind == "oauth" => ProviderError::Auth(e),
        other => return other,
    };
    let text = |k: &str| request.data.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    let (Some(access), Some(refresh)) = (text("access"), text("refresh")) else { return Err(err) };
    let (Some(id), Some(hook)) = (request.row_id, ROW_REFRESH_HOOK.get().copied()) else { return Err(err) };
    let (db, provider) = (agent_db.to_path_buf(), request.provider.clone());
    match tokio::task::spawn_blocking(move || hook(&db, &provider, id, true)).await.unwrap_or_else(|e| Err(e.to_string())) {
        Ok(data) => {
            if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&data) {
                request.data = m;
            }
            fetch_provider(request).await
        }
        Err(msg) => Err(ProviderError::Failed(format!("OAuth refresh after usage HTTP 401 failed: {}", scrub_health_reason(&msg, &[&access, &refresh])))),
    }
}

// ── 명시 점검(`/usage check`) ──────────────────────────────────────────────────

/// 원본 `CredentialHealthResult`의 판정 몫.
pub struct CheckResult {
    pub ok: Option<bool>,
    pub reason: Option<String>,
    /// 성공한 보고서(`raw` 제외).
    pub report: Option<Value>,
}

/// 원본 `checkCredentials`의 저장 행 하나(지원 여부는 부르는 쪽이 먼저 본다): 만료된 OAuth는 먼저 갱신하고,
/// 캐시를 거치지 않고 끝점을 조회해 성공하면 보고서를 5분(흩지 않음) 캐시에 쓴다. 전체 10초 제한.
pub async fn check_credential(agent_db: &Path, request: &UsageRequest) -> CheckResult {
    let mut request = request.clone();
    let original = request.data.clone();
    let secret = |m: &Map<String, Value>, k: &str| m.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    let expires = request.data.get("expires").and_then(Value::as_f64);
    if request.kind == "oauth"
        && let (Some(exp), Some(id)) = (expires, request.row_id)
        && now_ms() >= exp
        && request.data.get("access").and_then(Value::as_str).is_some()
        && request.data.get("refresh").and_then(Value::as_str).is_some()
        && let Some(hook) = ROW_REFRESH_HOOK.get().copied()
    {
        let (db, provider) = (agent_db.to_path_buf(), request.provider.clone());
        match tokio::task::spawn_blocking(move || hook(&db, &provider, id, false)).await.unwrap_or_else(|e| Err(e.to_string())) {
            Ok(data) => {
                if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&data) {
                    request.data = m;
                }
            }
            Err(msg) => {
                let reason = format!("oauth refresh failed: {}", scrub_health_reason(&msg, &[&secret(&original, "access"), &secret(&original, "refresh")]));
                return CheckResult { ok: Some(false), reason: Some(scrub_health_reason(&reason, &[])), report: None };
            }
        }
    }
    let provider = request.provider.clone();
    let result = fetch_provider_timed(fetch_with_auth_recovery(agent_db, &mut request), &provider).await;
    match result {
        Err(e) => {
            let msg = e.message();
            let secrets = [secret(&original, "access"), secret(&original, "refresh"), secret(&request.data, "access"), secret(&request.data, "refresh")];
            let reason = scrub_health_reason(&msg, &secrets.iter().map(String::as_str).collect::<Vec<_>>());
            CheckResult { ok: Some(false), reason: Some(reason), report: None }
        }
        Ok(None) => CheckResult { ok: None, reason: Some("usage probe returned no data for this credential".into()), report: None },
        Ok(Some(report)) => {
            cache_set(&AuthDb::new(agent_db), &request.cache_key(), &report, now_ms() + REPORT_TTL_MS);
            CheckResult { ok: Some(true), reason: None, report: Some(persisted(&report)) }
        }
    }
}

/// 원본 `checkApiKeyCredential`: 환경·설정·런타임 API 키 하나를 캐시 없이 조회한다(키는 결과에 남기지 않는다).
/// 구현이 없거나 지원하지 않는 공급자면 `None`(부르는 쪽이 `unsupported API-key probe for <공급자>`를 단다).
pub async fn check_api_key(provider: &str, base_url: Option<String>, key: &str) -> Option<CheckResult> {
    let data: Map<String, Value> = [("type".to_string(), json!("api_key")), ("key".to_string(), json!(key))].into_iter().collect();
    if !has_impl(provider) || !supports(provider, "api_key", &data) {
        return None;
    }
    let request = UsageRequest { provider: provider.to_string(), base_url, data, kind: "api_key".into(), row_id: None };
    Some(match fetch_provider_timed(fetch_provider(&request), provider).await {
        Err(e) => CheckResult { ok: Some(false), reason: Some(scrub_health_reason(&e.message(), &[key])), report: None },
        Ok(None) => CheckResult { ok: None, reason: Some("API-key probe returned no verifiable data".into()), report: None },
        Ok(Some(report)) => CheckResult { ok: Some(true), reason: None, report: Some(persisted(&report)) },
    })
}

// ── 전체 조회 ────────────────────────────────────────────────────────────────

fn runtime_keys() -> &'static Mutex<HashMap<String, String>> {
    static MAP: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    MAP.get_or_init(Default::default)
}

/// `--api-key`로 받은 공급자의 런타임 키(원본 `#runtimeOverrides`): 저장 자격이 없는 공급자의 사용량 조회에 쓴다.
pub fn set_runtime_key(provider: &str, key: &str) {
    runtime_keys().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(provider.to_string(), key.to_string());
}

/// `set_runtime_key`로 둔 런타임 키(원본 `peekApiKey`의 런타임 몫).
pub fn runtime_key(provider: &str) -> Option<String> {
    runtime_keys().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(provider).cloned()
}

/// 원본 `#collectUsageRequests`: 저장 자격이 있는 공급자(행 `id` 순으로 처음 나온 차례) 다음 기본 공급자 차례로,
/// 구현이 있는 공급자의 활성 저장 자격마다 하나(지원하지 않는 자격은 뺀다). 저장 자격이 없는 공급자는 런타임 키, 없으면
/// 환경 키(`env_key_of`, 원본 `getEnvApiKey`)를 API 키 자격으로 쓴다.
pub fn collect_requests(db: &AuthDb, base_url_of: &dyn Fn(&str) -> Option<String>, env_key_of: &dyn Fn(&str) -> Option<String>) -> Vec<UsageRequest> {
    let active = db.list_active_all().unwrap_or_default();
    let mut providers: Vec<String> = Vec::new();
    for name in active.iter().map(|r| r.provider.as_str()).chain(PROVIDERS) {
        if !providers.iter().any(|p| p == name) {
            providers.push(name.to_string());
        }
    }
    let mut out = Vec::new();
    for provider in providers.iter().filter(|p| has_impl(p)) {
        let base_url = base_url_of(provider);
        let rows: Vec<_> = active.iter().filter(|r| &r.provider == provider).collect();
        if rows.is_empty() {
            let runtime = runtime_keys().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(provider.as_str()).cloned();
            let Some(key) = runtime.or_else(|| env_key_of(provider)) else { continue };
            let data: Map<String, Value> = [("type".to_string(), json!("api_key")), ("key".to_string(), json!(key))].into_iter().collect();
            if supports(provider, "api_key", &data) {
                out.push(UsageRequest { provider: provider.clone(), base_url, data, kind: "api_key".into(), row_id: None });
            }
            continue;
        }
        for row in rows {
            let Ok(Value::Object(data)) = serde_json::from_str::<Value>(&row.data) else { continue };
            if !supports(provider, &row.kind, &data) {
                continue;
            }
            out.push(UsageRequest { provider: provider.clone(), base_url: base_url.clone(), data, kind: row.kind.clone(), row_id: Some(row.id) });
        }
    }
    out
}

type ListCell = Arc<tokio::sync::OnceCell<Vec<Value>>>;

fn aggregate_inflight() -> &'static Mutex<HashMap<String, ListCell>> {
    static MAP: OnceLock<Mutex<HashMap<String, ListCell>>> = OnceLock::new();
    MAP.get_or_init(Default::default)
}

fn read_aggregate(db: &AuthDb, key: &str) -> Option<Vec<Value>> {
    match cache_fresh(db, key)? {
        Value::Array(a) => Some(a),
        _ => None,
    }
}

/// 원본 `fetchUsageReports`(공급자 지정 없음): 모든 자격의 보고서를 조회해 같은 계정끼리 합친다.
pub async fn fetch_usage_reports(agent_db: &Path, base_url_of: &dyn Fn(&str) -> Option<String>, env_key_of: &dyn Fn(&str) -> Option<String>) -> Vec<Value> {
    let db = AuthDb::new(agent_db);
    let requests = collect_requests(&db, base_url_of, env_key_of);
    if requests.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<String> = requests.iter().map(UsageRequest::snapshot_line).collect();
    lines.sort();
    let short = format!("reports:{:x}", gjc_ai::common::wyhash(0, lines.join("\n").as_bytes()));
    let key = format!("usage_cache:{short}");
    let cell = aggregate_inflight().lock().unwrap_or_else(std::sync::PoisonError::into_inner).entry(key.clone()).or_default().clone();
    let out = cell
        .get_or_init(|| async {
            let mut lease_owned = false;
            if let Some(claimed) = db.try_claim_cache_lease(&short, lease_owner(), now_ms() as i64, LEASE_MS) {
                lease_owned = claimed;
                if !claimed {
                    let deadline = now_ms() + LEASE_MS as f64;
                    while now_ms() < deadline {
                        if let Some(cached) = read_aggregate(&db, &key) {
                            return cached;
                        }
                        if db.try_claim_cache_lease(&short, lease_owner(), now_ms() as i64, LEASE_MS) == Some(true) {
                            lease_owned = true;
                            break;
                        }
                        tokio::time::sleep(WAIT_POLL).await;
                    }
                    if !lease_owned {
                        if let Some(cached) = read_aggregate(&db, &key) {
                            return cached;
                        }
                        lease_owned = db.try_claim_cache_lease(&short, lease_owner(), now_ms() as i64, LEASE_MS) == Some(true);
                    }
                }
            }
            let results = futures::future::join_all(requests.iter().map(|r| fetch_cached(&db, r))).await;
            let resolved = dedupe(results.into_iter().flatten().collect());
            cache_set(&db, &key, &Value::Array(resolved.clone()), now_ms() + LEASE_MS as f64);
            if lease_owned {
                db.release_cache_lease(&short, lease_owner());
            }
            resolved
        })
        .await
        .clone();
    let mut map = aggregate_inflight().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if map.get(&key).is_some_and(|c| Arc::ptr_eq(c, &cell)) {
        map.remove(&key);
    }
    out
}

/// 동기 문맥(자격 순위)에서 부르는 판: 별도 스레드의 현재 스레드 런타임에서 돌린다.
pub fn block_on<T: Send + 'static>(fut: impl std::future::Future<Output = T> + Send + 'static) -> Option<T> {
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
        Some(rt.block_on(fut))
    })
    .join()
    .ok()
    .flatten()
}

// ── 같은 계정 합치기 ───────────────────────────────────────────────────────────

fn meta_str(report: &Value, key: &str) -> Option<String> {
    report.get("metadata")?.get(key)?.as_str().map(|s| s.trim().to_string())
}

/// 원본 `#getUsageReportScopeAccountId`.
fn scope_account_id(report: &Value) -> Option<String> {
    let mut ids: Vec<String> = Vec::new();
    for limit in report.get("limits").and_then(Value::as_array).into_iter().flatten() {
        if let Some(a) = limit.get("scope").and_then(|s| s.get("accountId")).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
            && !ids.iter().any(|i| i == a)
        {
            ids.push(a.to_string());
        }
    }
    (ids.len() == 1).then(|| ids.remove(0))
}

/// 원본 `#getUsageReportIdentifiers`.
fn identifiers(report: &Value) -> Vec<String> {
    let provider = report.get("provider").and_then(Value::as_str).unwrap_or("");
    let mut ids = Vec::new();
    if let Some(email) = meta_str(report, "email").filter(|s| !s.is_empty()) {
        ids.push(format!("email:{}", email.to_lowercase()));
    }
    if provider == "openai-codex" || provider == "anthropic" {
        // #8007: 하나의 계정이 여러 Anthropic 조직 또는 ChatGPT 워크스페이스에 로그인할 수 있으며 각각 독립 한도를 가진다.
        let org = meta_str(report, "orgId").filter(|s| !s.is_empty());
        return match org {
            Some(org) => ids.iter().map(|i| format!("{provider}:{i}|org:{org}").to_lowercase()).collect(),
            None => ids.iter().map(|i| format!("{provider}:{}", i.to_lowercase())).collect(),
        };
    }
    for key in ["accountId", "account", "user", "username"] {
        if let Some(v) = meta_str(report, key).filter(|s| !s.is_empty()) {
            ids.push(format!("account:{v}"));
        }
    }
    if let Some(a) = scope_account_id(report) {
        ids.push(format!("account:{a}"));
    }
    ids.iter().map(|i| format!("{provider}:{}", i.to_lowercase())).collect()
}

/// 원본 `#mergeUsageReportGroup`.
fn merge_group(mut reports: Vec<Value>) -> Value {
    if reports.len() == 1 {
        return reports.remove(0);
    }
    let count = |r: &Value| r.get("limits").and_then(Value::as_array).map_or(0, Vec::len);
    let fetched = |r: &Value| r.get("fetchedAt").and_then(Value::as_f64).unwrap_or(0.0);
    reports.sort_by(|a, b| count(b).cmp(&count(a)).then(fetched(b).partial_cmp(&fetched(a)).unwrap_or(std::cmp::Ordering::Equal)));
    let mut base = reports.remove(0);
    let mut limits = base.get("limits").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut metadata = base.get("metadata").and_then(Value::as_object).cloned().unwrap_or_default();
    let mut fetched_at = fetched(&base);
    for report in &reports {
        fetched_at = fetched_at.max(fetched(report));
        for limit in report.get("limits").and_then(Value::as_array).into_iter().flatten() {
            let id = limit.get("id");
            if !limits.iter().any(|l| l.get("id") == id) {
                limits.push(limit.clone());
            }
        }
        if let Some(m) = report.get("metadata").and_then(Value::as_object) {
            for (k, v) in m {
                if !metadata.contains_key(k) {
                    metadata.insert(k.clone(), v.clone());
                }
            }
        }
    }
    if let Value::Object(b) = &mut base {
        b.insert("fetchedAt".into(), js_num(fetched_at));
        b.insert("limits".into(), Value::Array(limits));
        if metadata.is_empty() {
            b.shift_remove("metadata");
        } else {
            b.insert("metadata".into(), Value::Object(metadata));
        }
    }
    base
}

/// 원본 `#dedupeUsageReports`.
pub fn dedupe(reports: Vec<Value>) -> Vec<Value> {
    let mut groups: Vec<Vec<Value>> = Vec::new();
    let mut id_to_group: HashMap<String, usize> = HashMap::new();
    for report in reports {
        let ids = identifiers(&report);
        let index = ids.iter().find_map(|i| id_to_group.get(i).copied()).unwrap_or_else(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[index].push(report);
        for i in ids {
            id_to_group.insert(i, index);
        }
    }
    groups.into_iter().map(merge_group).collect()
}

// ── 공급자: anthropic(`usage/claude.ts`) ─────────────────────────────────────

mod codex {
    use super::*;
    use base64::Engine as _;

    const JWT_AUTH_CLAIM: &str = "https://api.openai.com/auth";
    const JWT_PROFILE_CLAIM: &str = "https://api.openai.com/profile";
    const DEFAULT_BASE: &str = "https://chatgpt.com/backend-api";

    fn jwt(token: &str) -> Option<Value> {
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() != 3 {
            return None;
        }
        let cleaned: String = parts[1].chars().filter(|c| *c != '=').map(|c| match c { '-' => '+', '_' => '/', c => c }).collect();
        let bytes = base64::engine::general_purpose::STANDARD_NO_PAD.decode(cleaned).ok()?;
        serde_json::from_str(&String::from_utf8_lossy(&bytes)).ok()
    }

    fn normalize_email(email: Option<&str>) -> Option<String> {
        email.map(|e| e.trim().to_lowercase()).filter(|e| !e.is_empty())
    }

    /// 원본 `normalizeCodexBaseUrl`.
    pub(super) fn normalize_base_url(base_url: Option<&str>) -> String {
        let trimmed = base_url.map(str::trim).filter(|s| !s.is_empty()).unwrap_or(DEFAULT_BASE);
        let base = trimmed.trim_end_matches('/');
        let lower = base.to_lowercase();
        if (lower.starts_with("https://chatgpt.com") || lower.starts_with("https://chat.openai.com")) && !lower.contains("/backend-api") {
            return format!("{base}/backend-api");
        }
        base.to_string()
    }

    /// 원본 `toNumber`.
    fn to_number(v: Option<&Value>) -> Option<f64> {
        match v? {
            Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
            Value::String(s) if !s.trim().is_empty() => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
            _ => None,
        }
    }

    #[derive(Clone, Copy, Default)]
    struct Window {
        used_percent: Option<f64>,
        limit_window_seconds: Option<f64>,
        reset_after_seconds: Option<f64>,
        reset_at: Option<f64>,
    }

    fn parse_window(v: Option<&Value>) -> Option<Window> {
        let p = v?.as_object()?;
        let w = Window {
            used_percent: to_number(p.get("used_percent")),
            limit_window_seconds: to_number(p.get("limit_window_seconds")),
            reset_after_seconds: to_number(p.get("reset_after_seconds")),
            reset_at: to_number(p.get("reset_at")),
        };
        (w.used_percent.is_some() || w.limit_window_seconds.is_some() || w.reset_after_seconds.is_some() || w.reset_at.is_some()).then_some(w)
    }

    struct Extra {
        limit_name: Option<String>,
        metered_feature: Option<String>,
        limit_reached: Option<bool>,
        primary: Option<Window>,
        secondary: Option<Window>,
    }

    fn parse_extra(v: &Value) -> Option<Extra> {
        let p = v.as_object()?;
        let rl = p.get("rate_limit").and_then(Value::as_object)?;
        let primary = parse_window(rl.get("primary_window"));
        let secondary = parse_window(rl.get("secondary_window"));
        let allowed = rl.get("allowed").and_then(Value::as_bool);
        let limit_reached = rl.get("limit_reached").and_then(Value::as_bool);
        if primary.is_none() && secondary.is_none() && allowed.is_none() && limit_reached.is_none() {
            return None;
        }
        let s = |k: &str| p.get(k).and_then(Value::as_str).map(str::to_string);
        Some(Extra { limit_name: s("limit_name"), metered_feature: s("metered_feature"), limit_reached, primary, secondary })
    }

    fn js_round(v: f64) -> f64 {
        (v + 0.5).floor()
    }

    fn window_label(seconds: f64) -> (String, String) {
        let label = |n: f64, unit: &str| format!("{n} {unit}{}", if n == 1.0 { "" } else { "s" });
        if seconds >= 86_400.0 {
            let days = js_round(seconds / 86_400.0);
            return (format!("{days}d"), label(days, "day"));
        }
        let hours = js_round(seconds / 3600.0).max(1.0);
        (format!("{hours}h"), label(hours, "hour"))
    }

    /// 원본 `buildUsageWindow`.
    fn usage_window(w: &Window, key: &str, now: f64) -> Value {
        let resets_at = match w.reset_at {
            Some(r) => Some(if r > 1_000_000_000_000.0 { r } else { r * 1000.0 }),
            None => w.reset_after_seconds.map(|s| now + s * 1000.0),
        };
        let mut out = match w.limit_window_seconds {
            Some(secs) => {
                let (id, label) = window_label(secs);
                json!({"id": id, "label": label, "durationMs": js_num(secs * 1000.0)})
            }
            None => json!({"id": key, "label": if key == "primary" { "Primary window" } else { "Secondary window" }}),
        };
        if let Some(r) = resets_at {
            out["resetsAt"] = js_num(r);
        }
        out
    }

    /// 원본 `buildUsageAmount`: (금액, 사용 비율).
    fn usage_amount(w: &Window) -> (Value, Option<f64>) {
        let Some(used) = w.used_percent else { return (json!({"unit": "percent"}), None) };
        let clamped = used.clamp(0.0, 100.0);
        let frac = clamped / 100.0;
        (
            json!({"used": js_num(clamped), "limit": 100, "remaining": js_num((100.0 - clamped).max(0.0)), "usedFraction": js_num(frac),
                   "remainingFraction": js_num((1.0 - frac).max(0.0)), "unit": "percent"}),
            Some(frac),
        )
    }

    fn status(frac: Option<f64>, limit_reached: Option<bool>) -> &'static str {
        if limit_reached == Some(true) {
            return "exhausted";
        }
        match frac {
            None => "unknown",
            Some(f) if f >= 1.0 => "exhausted",
            Some(f) if f >= 0.9 => "warning",
            _ => "ok",
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn limit(id: String, label_suffix: Option<&str>, w: &Window, key: &str, account: Option<&str>, tier: Option<&str>, model_id: Option<&str>, limit_reached: Option<bool>, now: f64) -> Value {
        let window = usage_window(w, key, now);
        let (amount, frac) = usage_amount(w);
        let base_label = window["label"].as_str().unwrap_or_default().to_string();
        let label = label_suffix.map_or(base_label.clone(), |s| format!("{base_label} ({s})"));
        let mut scope = Map::new();
        scope.insert("provider".into(), json!("openai-codex"));
        if let Some(a) = account {
            scope.insert("accountId".into(), json!(a));
        }
        if let Some(t) = tier {
            scope.insert("tier".into(), json!(t));
        }
        if let Some(m) = model_id {
            scope.insert("modelId".into(), json!(m));
        }
        scope.insert("windowId".into(), window["id"].clone());
        scope.insert("shared".into(), json!(true));
        json!({"id": id, "label": label, "scope": scope, "window": window, "amount": amount, "status": status(frac, limit_reached)})
    }

    /// 원본 `additionalLimitSlug`.
    pub(super) fn slug(limit_name: Option<&str>, metered: Option<&str>) -> String {
        let probe = format!("{} {}", limit_name.unwrap_or(""), metered.unwrap_or("")).to_lowercase();
        if probe.contains("spark") || probe.contains("bengalfox") {
            return "spark".into();
        }
        let source = metered.or(limit_name).unwrap_or("extra").to_lowercase();
        let source = source.strip_prefix("codex-").or_else(|| source.strip_prefix("codex_")).unwrap_or(&source);
        let mut out = String::new();
        for c in source.chars() {
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                out.push(c);
            } else if !out.ends_with('-') || out.is_empty() {
                out.push('-');
            }
        }
        let out = out.trim_matches('-').to_string();
        if out.is_empty() { "extra".into() } else { out }
    }

    /// 원본 `additionalDisplayName`.
    pub(super) fn display_name(slug: &str, limit_name: Option<&str>) -> String {
        if slug == "spark" {
            return "Spark".into();
        }
        if let Some(n) = limit_name {
            return n.to_string();
        }
        let mut out = String::new();
        let chars: Vec<char> = slug.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let at_start = i == 0 && chars[0].is_ascii_lowercase();
            let after_dash = chars[i] == '-' && chars.get(i + 1).is_some_and(char::is_ascii_lowercase);
            if at_start {
                out.push(chars[0].to_ascii_uppercase());
            } else if after_dash {
                out.push(' ');
                out.push(chars[i + 1].to_ascii_uppercase());
                i += 1;
            } else {
                out.push(chars[i]);
            }
            i += 1;
        }
        out
    }

    /// 원본 `openaiCodexUsageProvider.fetchUsage`.
    pub(super) async fn fetch(request: &UsageRequest) -> ProviderResult {
        let Some(token) = request.data.get("access").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return Ok(None) };
        let now = now_ms().floor();
        if request.data.get("expires").and_then(Value::as_f64).is_some_and(|e| e <= now) {
            return Ok(None);
        }
        let claims = jwt(token);
        let account = request.data.get("accountId").and_then(Value::as_str).map(str::to_string).or_else(|| {
            claims.as_ref().and_then(|c| c.get(JWT_AUTH_CLAIM)?.get("chatgpt_account_id")?.as_str().map(str::to_string))
        });
        let email = normalize_email(
            request.data.get("email").and_then(Value::as_str).or_else(|| claims.as_ref().and_then(|c| c.get(JWT_PROFILE_CLAIM)?.get("email")?.as_str())),
        );
        let base = normalize_base_url(request.base_url.as_deref());
        let url = format!("{base}/wham/usage");
        let mut req = client().get(&url).header("authorization", format!("Bearer {token}")).header("user-agent", "OpenCode-Status-Plugin/1.0");
        if let Some(a) = &account {
            req = req.header("chatgpt-account-id", a);
        }
        let Ok(resp) = req.send().await else { return Ok(None) };
        if resp.status().as_u16() == 401 {
            return Err(ProviderError::Auth(format!("{} usage request rejected authentication (HTTP 401)", request.provider)));
        }
        if !resp.status().is_success() {
            return Ok(None);
        }
        let Ok(payload) = resp.bytes().await.map_err(|_| ()).and_then(|b| serde_json::from_slice::<Value>(&b).map_err(|_| ())) else { return Ok(None) };
        let obj = payload.as_object();
        let plan = obj.and_then(|p| p.get("plan_type")).and_then(Value::as_str).map(str::to_string);
        let rate = obj.and_then(|p| p.get("rate_limit")).and_then(Value::as_object);
        let extras: Vec<Extra> = obj.and_then(|p| p.get("additional_rate_limits")).and_then(Value::as_array).map(|a| a.iter().filter_map(parse_extra).collect()).unwrap_or_default();
        let allowed = rate.and_then(|r| r.get("allowed")).and_then(Value::as_bool);
        let limit_reached = rate.and_then(|r| r.get("limit_reached")).and_then(Value::as_bool);
        let primary = rate.and_then(|r| parse_window(r.get("primary_window")));
        let secondary = rate.and_then(|r| parse_window(r.get("secondary_window")));
        // 원본 `parseUsagePayload`가 null이면 창도 추가 한도도 없다.
        let parsed = obj.is_some() && (rate.is_some() || !extras.is_empty()) && (primary.is_some() || secondary.is_some() || allowed.is_some() || limit_reached.is_some() || !extras.is_empty());
        let (primary, secondary, extras, allowed, limit_reached) = if parsed { (primary, secondary, extras, allowed, limit_reached) } else { (None, None, Vec::new(), None, None) };
        let mut limits = Vec::new();
        for (key, w) in [("primary", primary), ("secondary", secondary)] {
            if let Some(w) = w {
                limits.push(limit(format!("openai-codex:{key}"), None, &w, key, account.as_deref(), plan.as_deref(), None, limit_reached, now));
            }
        }
        for extra in &extras {
            let slug = slug(extra.limit_name.as_deref(), extra.metered_feature.as_deref());
            let name = display_name(&slug, extra.limit_name.as_deref());
            for (key, w) in [("primary", extra.primary), ("secondary", extra.secondary)] {
                if let Some(w) = w {
                    limits.push(limit(format!("openai-codex:{slug}:{key}"), Some(&name), &w, key, account.as_deref(), Some(&slug), extra.limit_name.as_deref(), extra.limit_reached, now));
                }
            }
        }
        let mut metadata = Map::new();
        if let Some(p) = &plan {
            metadata.insert("planType".into(), json!(p));
        }
        if let Some(a) = allowed {
            metadata.insert("allowed".into(), json!(a));
        }
        if let Some(l) = limit_reached {
            metadata.insert("limitReached".into(), json!(l));
        }
        if let Some(e) = &email {
            metadata.insert("email".into(), json!(e));
        }
        if let Some(a) = &account {
            metadata.insert("accountId".into(), json!(a));
            // #8007: ChatGPT workspace id를 orgId로 실어 워크스페이스별 사용량 보고서가 합쳐지지 않게 한다.
            metadata.insert("orgId".into(), json!(a));
        }
        Ok(Some(json!({"provider": "openai-codex", "fetchedAt": js_num(now), "limits": limits, "metadata": metadata, "raw": payload})))
    }
}

mod claude {
    use super::*;

    const DEFAULT_ENDPOINT: &str = "https://api.anthropic.com/api/oauth";
    const FIVE_HOURS_MS: f64 = 5.0 * 3_600_000.0;
    const SEVEN_DAYS_MS: f64 = 7.0 * 86_400_000.0;
    const MAX_ATTEMPTS: u32 = 3;
    const BASE_RETRY_DELAY_MS: f64 = 500.0;
    const MAX_RETRY_DELAY_MS: f64 = 60_000.0;
    const BETA: &str = "claude-code-20250219,oauth-2025-04-20,interleaved-thinking-2025-05-14,context-management-2025-06-27,prompt-caching-scope-2026-01-05";

    /// 원본 `normalizeClaudeBaseUrl`.
    pub(super) fn normalize_base_url(base_url: Option<&str>) -> String {
        let Some(trimmed) = base_url.map(str::trim).filter(|s| !s.is_empty()).map(|s| s.trim_end_matches('/')) else {
            return DEFAULT_ENDPOINT.to_string();
        };
        if trimmed.to_lowercase().ends_with("/api/oauth") {
            return trimmed.to_string();
        }
        let Ok(url) = reqwest::Url::parse(trimmed) else { return DEFAULT_ENDPOINT.to_string() };
        let origin = url.origin().ascii_serialization();
        let mut path = url.path().trim_end_matches('/').to_string();
        if path.to_lowercase().ends_with("/v1") {
            path.truncate(path.len() - 3);
        }
        if path.is_empty() { format!("{origin}/api/oauth") } else { format!("{origin}{path}/api/oauth") }
    }

    fn parse_iso(v: Option<&Value>) -> Option<f64> {
        let s = v?.as_str().filter(|s| !s.is_empty())?;
        chrono::DateTime::parse_from_rfc3339(s).ok().map(|d| d.timestamp_millis() as f64)
    }

    /// 원본 `toNumber`: 유한한 숫자, 또는 숫자로 읽히는 비어 있지 않은 문자열.
    fn to_number(v: Option<&Value>) -> Option<f64> {
        match v? {
            Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
            Value::String(s) if !s.trim().is_empty() => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
            _ => None,
        }
    }

    /// 원본 `parseBucket`: (사용률, 초기화 시각).
    fn parse_bucket(b: Option<&Value>) -> Option<(Option<f64>, Option<f64>)> {
        let b = b?.as_object()?;
        let util = to_number(b.get("utilization"));
        let reset = parse_iso(b.get("resets_at"));
        (util.is_some() || reset.is_some()).then_some((util, reset))
    }

    fn has_usage_data(p: &Value) -> bool {
        ["five_hour", "seven_day", "seven_day_opus", "seven_day_sonnet"].iter().any(|k| parse_bucket(p.get(*k)).is_some_and(|b| b.0.is_some()))
    }

    fn retry_delay_ms(attempt: u32, retry_after: Option<&str>) -> f64 {
        let baseline = BASE_RETRY_DELAY_MS * 2f64.powi(attempt as i32);
        let clamp = |hint: f64| baseline.max(if hint.is_finite() { hint.max(0.0) } else { 0.0 }).min(MAX_RETRY_DELAY_MS);
        let Some(ra) = retry_after.map(str::trim).filter(|s| !s.is_empty()) else { return baseline };
        if let Some(secs) = js_parse_float(ra) {
            return clamp(secs * 1000.0);
        }
        match chrono::DateTime::parse_from_rfc2822(ra) {
            Ok(d) => clamp(d.timestamp_millis() as f64 - now_ms()),
            Err(_) => baseline,
        }
    }

    /// `Number.parseFloat`: 앞쪽의 숫자 부분만 읽는다.
    fn js_parse_float(s: &str) -> Option<f64> {
        let end = s.char_indices().take_while(|(i, c)| c.is_ascii_digit() || *c == '.' || ((*c == '-' || *c == '+') && *i == 0)).last().map(|(i, c)| i + c.len_utf8())?;
        s[..end].parse::<f64>().ok().filter(|f| f.is_finite())
    }

    /// 원본 `waitBeforeRetry`: 마지막 시도 뒤에는 기다리지 않고 멈춘다.
    async fn wait_before_retry(attempt: u32, retry_after: Option<&str>) -> bool {
        if attempt >= MAX_ATTEMPTS - 1 {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(retry_delay_ms(attempt, retry_after) as u64)).await;
        true
    }

    fn request(url: &str, token: &str) -> reqwest::RequestBuilder {
        client()
            .get(url)
            .header("accept", "application/json, text/plain, */*")
            .header("anthropic-beta", BETA)
            .header("content-type", "application/json")
            .header("connection", "keep-alive")
            .header("user-agent", format!("claude-cli/{} (external, cli)", gjc_ai::claude_code::version()))
            .header("authorization", format!("Bearer {token}"))
    }

    /// 원본 `fetchUsagePayload`: (본문, 조직 id).
    async fn fetch_payload(url: &str, token: &str) -> Option<(Value, Option<String>)> {
        let mut last: Option<Value> = None;
        let mut last_org: Option<String> = None;
        for attempt in 0..MAX_ATTEMPTS {
            match request(url, token).send().await {
                Ok(resp) => {
                    let org = resp.headers().get("anthropic-organization-id").and_then(|v| v.to_str().ok()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
                    if org.is_some() {
                        last_org = org.clone();
                    }
                    let status = resp.status().as_u16();
                    if !(200..300).contains(&status) {
                        if !(status == 429 || (500..600).contains(&status)) {
                            return None;
                        }
                        let ra = resp.headers().get("retry-after").and_then(|v| v.to_str().ok()).map(str::to_string);
                        if !wait_before_retry(attempt, ra.as_deref()).await {
                            break;
                        }
                        continue;
                    }
                    match resp.bytes().await.map_err(|_| ()).and_then(|b| serde_json::from_slice::<Value>(&b).map_err(|_| ())) {
                        Ok(parsed) => {
                            if parsed.is_object() {
                                let has = has_usage_data(&parsed);
                                last = Some(parsed.clone());
                                if has {
                                    return Some((parsed, org));
                                }
                            }
                            if !wait_before_retry(attempt, None).await {
                                break;
                            }
                        }
                        Err(_) => {
                            if !wait_before_retry(attempt, None).await {
                                break;
                            }
                        }
                    }
                }
                Err(_) => {
                    if !wait_before_retry(attempt, None).await {
                        break;
                    }
                }
            }
        }
        last.map(|p| (p, last_org))
    }

    fn pstr(p: &Value, key: &str) -> Option<String> {
        p.get(key)?.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
    }

    fn nested(p: &Value, key: &str, inner: &str) -> Option<String> {
        p.get(key).filter(|v| v.is_object()).and_then(|v| pstr(v, inner))
    }

    /// 원본 `extractUsageIdentity`.
    fn usage_identity(p: &Value, org: Option<&str>) -> (Option<String>, Option<String>) {
        let account = pstr(p, "account_id")
            .or_else(|| pstr(p, "accountId"))
            .or_else(|| pstr(p, "user_id"))
            .or_else(|| pstr(p, "userId"))
            .or_else(|| pstr(p, "org_id"))
            .or_else(|| pstr(p, "orgId"))
            .or_else(|| nested(p, "account", "uuid"))
            .or_else(|| nested(p, "account", "id"))
            .or_else(|| nested(p, "organization", "uuid"))
            .or_else(|| nested(p, "organization", "id"))
            .or_else(|| nested(p, "user", "uuid"))
            .or_else(|| nested(p, "user", "id"))
            .or_else(|| org.map(str::to_string));
        let email = pstr(p, "email")
            .or_else(|| pstr(p, "user_email"))
            .or_else(|| pstr(p, "userEmail"))
            .or_else(|| nested(p, "account", "email"))
            .or_else(|| nested(p, "user", "email"));
        (account, email)
    }

    /// 원본 `fetchProfile` + `extractProfileIdentity`.
    async fn profile_identity(base: &str, token: &str) -> (Option<String>, Option<String>) {
        let Ok(resp) = request(&format!("{base}/profile"), token).send().await else { return (None, None) };
        if !resp.status().is_success() {
            return (None, None);
        }
        let Ok(p) = resp.bytes().await.map_err(|_| ()).and_then(|b| serde_json::from_slice::<Value>(&b).map_err(|_| ())) else { return (None, None) };
        if !p.is_object() {
            return (None, None);
        }
        (pstr(&p, "uuid").or_else(|| nested(&p, "account", "uuid")), pstr(&p, "email").or_else(|| nested(&p, "account", "email")))
    }

    #[allow(clippy::too_many_arguments)]
    fn limit(id: &str, label: &str, window_id: &str, window_label: &str, duration: f64, bucket: Option<(Option<f64>, Option<f64>)>, tier: Option<&str>, shared: bool) -> Option<Value> {
        let (util, reset) = bucket?;
        let used = util?.clamp(0.0, 100.0);
        let frac = used / 100.0;
        let mut window = json!({"id": window_id, "label": window_label, "durationMs": js_num(duration)});
        if let Some(r) = reset {
            window["resetsAt"] = js_num(r);
        }
        let mut scope = json!({"provider": "anthropic", "windowId": window_id});
        if let Some(t) = tier {
            scope["tier"] = json!(t);
        }
        if shared {
            scope["shared"] = json!(true);
        }
        let status = if frac >= 1.0 { "exhausted" } else if frac >= 0.9 { "warning" } else { "ok" };
        Some(json!({
            "id": id, "label": label, "scope": scope, "window": window,
            "amount": {"used": js_num(used), "limit": 100, "remaining": js_num((100.0 - used).max(0.0)), "usedFraction": js_num(frac),
                       "remainingFraction": js_num((1.0 - frac).max(0.0)), "unit": "percent"},
            "status": status,
        }))
    }

    /// 원본 `fetchClaudeUsage`.
    pub(super) async fn fetch(request: &UsageRequest) -> Option<Value> {
        let token = request.data.get("access").and_then(Value::as_str).filter(|s| !s.is_empty())?;
        let base = normalize_base_url(request.base_url.as_deref());
        let url = format!("{base}/usage");
        let (payload, org_header) = fetch_payload(&url, token).await?;
        if !payload.is_object() {
            return None;
        }
        let cred_str = |k: &str| request.data.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        let org = org_header.clone().or_else(|| cred_str("organizationId"));
        let limits: Vec<Value> = [
            limit("anthropic:5h", "Claude 5 Hour", "5h", "5 Hour", FIVE_HOURS_MS, parse_bucket(payload.get("five_hour")), None, true),
            limit("anthropic:7d", "Claude 7 Day", "7d", "7 Day", SEVEN_DAYS_MS, parse_bucket(payload.get("seven_day")), None, true),
            limit("anthropic:7d:opus", "Claude 7 Day (Opus)", "7d", "7 Day", SEVEN_DAYS_MS, parse_bucket(payload.get("seven_day_opus")), Some("opus"), false),
            limit("anthropic:7d:sonnet", "Claude 7 Day (Sonnet)", "7d", "7 Day", SEVEN_DAYS_MS, parse_bucket(payload.get("seven_day_sonnet")), Some("sonnet"), false),
        ]
        .into_iter()
        .flatten()
        .collect();
        if limits.is_empty() {
            return None;
        }
        let (id_account, id_email) = usage_identity(&payload, org_header.as_deref());
        let mut account = id_account.or_else(|| cred_str("accountId"));
        let mut email = id_email.or_else(|| cred_str("email"));
        if account.is_none() || email.is_none() {
            let (pa, pe) = profile_identity(&base, token).await;
            account = account.or(pa);
            email = email.or(pe);
        }
        let mut metadata = Map::new();
        metadata.insert("endpoint".into(), json!(url));
        if let Some(a) = account {
            metadata.insert("accountId".into(), json!(a));
        }
        if let Some(e) = email {
            metadata.insert("email".into(), json!(e));
        }
        if let Some(o) = org {
            metadata.insert("orgId".into(), json!(o));
        }
        Some(json!({"provider": "anthropic", "fetchedAt": js_num(now_ms().floor()), "limits": limits, "metadata": metadata, "raw": payload}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_추가_한도_이름을_원본처럼_만든다() {
        assert_eq!(codex::slug(Some("GPT-5.3-Codex-Spark"), None), "spark");
        assert_eq!(codex::slug(None, Some("codex_bengalfox")), "spark");
        assert_eq!(codex::slug(Some("x"), Some("codex-Fast  Mode!")), "fast-mode");
        assert_eq!(codex::slug(None, Some("!!")), "extra");
        assert_eq!(codex::display_name("fast-mode", None), "Fast Mode");
        assert_eq!(codex::display_name("a-1x-b", None), "A-1x B");
        assert_eq!(codex::display_name("x", Some("Named")), "Named");
        assert_eq!(codex::normalize_base_url(Some("https://chatgpt.com/")), "https://chatgpt.com/backend-api");
        assert_eq!(codex::normalize_base_url(Some("http://127.0.0.1:9/v1")), "http://127.0.0.1:9/v1");
    }

    #[test]
    fn 건강_사유에서_비밀을_지운다() {
        assert_eq!(scrub_health_reason("bad tok-abc\n and t o k-abc Bearer xyz token=q", &["tok-abc"]), "bad [redacted] and [redacted] Bearer [redacted] token=[redacted]");
        assert_eq!(scrub_health_reason("  ", &[]), "credential check failed");
        assert_eq!(scrub_health_reason(&"x".repeat(300), &[]).len(), 256);
    }

    #[test]
    fn claude_주소는_api_oauth로_맞춘다() {
        assert_eq!(claude::normalize_base_url(None), "https://api.anthropic.com/api/oauth");
        assert_eq!(claude::normalize_base_url(Some("http://127.0.0.1:9/")), "http://127.0.0.1:9/api/oauth");
        assert_eq!(claude::normalize_base_url(Some("https://x.y/proxy/v1")), "https://x.y/proxy/api/oauth");
        assert_eq!(claude::normalize_base_url(Some("https://x.y/api/oauth/")), "https://x.y/api/oauth");
        assert_eq!(claude::normalize_base_url(Some("not a url")), "https://api.anthropic.com/api/oauth");
    }

    #[test]
    fn 같은_이메일_보고서는_하나로_합친다() {
        let a = json!({"provider": "anthropic", "fetchedAt": 1, "limits": [{"id": "anthropic:5h"}], "metadata": {"email": "A@b.c", "user": "u"}});
        let b = json!({"provider": "anthropic", "fetchedAt": 2, "limits": [{"id": "anthropic:5h"}, {"id": "anthropic:7d"}], "metadata": {"email": "a@b.c", "accountId": "acc"}});
        let c = json!({"provider": "anthropic", "fetchedAt": 3, "limits": [], "metadata": {"email": "z@b.c"}});
        let out = dedupe(vec![a, b, c]);
        assert_eq!(out.len(), 2);
        // 한도가 많은 보고서가 바탕이고, 메타데이터는 빈 키만 채운다.
        assert_eq!(out[0]["limits"].as_array().unwrap().len(), 2);
        assert_eq!(out[0]["fetchedAt"], json!(2));
        assert_eq!(out[0]["metadata"]["accountId"], json!("acc"));
        assert_eq!(out[0]["metadata"]["user"], json!("u"));
        // #8007: OpenAI Codex reports with same email and different workspace orgIds stay separate.
        let ws1 = json!({"provider": "openai-codex", "fetchedAt": 1, "limits": [{"id": "openai-codex:primary"}], "metadata": {"email": "u@x.io", "accountId": "ws-1", "orgId": "ws-1"}});
        let ws2 = json!({"provider": "openai-codex", "fetchedAt": 2, "limits": [{"id": "openai-codex:primary"}], "metadata": {"email": "u@x.io", "accountId": "ws-2", "orgId": "ws-2"}});
        assert_eq!(dedupe(vec![ws1, ws2]).len(), 2);
    }

    #[test]
    fn 저장값에서_raw를_뺀다() {
        let r = json!({"provider": "anthropic", "fetchedAt": 1, "limits": [], "raw": {"x": 1}});
        assert!(persisted(&r).get("raw").is_none());
        assert!(persisted(&json!([r]))[0].get("raw").is_none());
        assert_eq!(js_num(80.0), json!(80));
        assert_eq!(js_num(0.5), json!(0.5));
    }
}

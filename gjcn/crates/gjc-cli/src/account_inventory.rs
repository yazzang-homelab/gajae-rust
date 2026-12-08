//! 계정 인벤토리 스냅샷(원본 `session/account-inventory.ts`의 `buildAccountInventorySnapshot`·`checkAccountInventory`).
//! `/usage` 텍스트 경로·그래픽 패널이 쓰는 행을 만든다. 읽기는 `sqlite_ro`로 하고 `/usage check`의
//! 정적 결과는 `AuthDb`로 건강 캐시를 갱신한다.
//!
//! # 원본과 다른 점
//! - 실제 공급자 탐침(`UsageProvider.fetchUsage`, 만료 OAuth 선갱신·401 복구)은 `gjc_session::usage_fetch`가 한다
//!   (원본 기본 공급자 8개 전부). 원격 저장소(auth broker) 갈래는 없다.
//! - `generation`은 원본 `AuthStorage` 세대 카운터를 다시 세지 않고 처음 불러오기의 값(1 + 활성 저장 행이 있는 공급자 수)만 낸다.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use gjc_session::auth_store::{AuthDb, pins, session_rows};
use gjc_session::models::{CredentialEnv, ModelRegistry, provider_env_names};
use gjc_session::sqlite_ro::{Db, Val};
use gjc_session::usage_rank::{usage_credential_identity, usage_schema_tag};
use serde_json::{Map, Value};

use crate::credential_selector::storage_provider;

/// 24시간 건강 표시 유지(`PRESENTATION_RETENTION_MS`).
const PRESENTATION_RETENTION_MS: f64 = 24.0 * 60.0 * 60_000.0;

/// 원본 `UsageWindow`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageWindow {
    pub id: String,
    pub label: String,
    pub duration_ms: Option<f64>,
    pub resets_at: Option<f64>,
}

/// 원본 `UsageAmount`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageAmount {
    pub used: Option<f64>,
    pub limit: Option<f64>,
    pub remaining: Option<f64>,
    pub used_fraction: Option<f64>,
    pub remaining_fraction: Option<f64>,
    /// 원본 `UsageUnit`: "percent"|"tokens"|"requests"|"usd"|"minutes"|"bytes"|"unknown".
    pub unit: String,
}

/// 원본 `UsageScope`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageScope {
    pub provider: String,
    pub account_id: Option<String>,
    pub project_id: Option<String>,
    pub org_id: Option<String>,
    pub model_id: Option<String>,
    pub tier: Option<String>,
    pub window_id: Option<String>,
    pub shared: Option<bool>,
}

/// 원본 `UsageLimit`.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageLimit {
    pub id: String,
    pub label: String,
    pub scope: UsageScope,
    pub window: Option<UsageWindow>,
    pub amount: UsageAmount,
    /// "ok"|"warning"|"exhausted"|"unknown".
    pub status: Option<String>,
    pub notes: Option<Vec<String>>,
}

/// 원본 `UsageReport`(`raw` 필드는 캐시에 쓰지 않아 두지 않는다).
#[derive(Debug, Clone, PartialEq)]
pub struct UsageReport {
    pub provider: String,
    pub fetched_at: f64,
    pub limits: Vec<UsageLimit>,
    /// 다듬은 `metadata`의 표시 부분(email/accountId/account/user/projectId/orgId만).
    pub metadata: Map<String, Value>,
}

/// 원본 `CachedUsageReport`/`AccountUsageCache`(표시는 보고서와 신선도만 쓴다).
#[derive(Debug, Clone)]
pub struct AccountUsage {
    pub report: UsageReport,
    pub fetched_at: f64,
    pub fresh_until: f64,
    pub retain_until: f64,
    /// "fresh"|"stale-last-good".
    pub freshness: &'static str,
}

impl AccountUsage {
    /// 원본 `freshUsageCache`: 방금 조회한 보고서는 15분 신선, 24시간 보존.
    fn fresh(report: UsageReport) -> AccountUsage {
        let now = now_ms();
        AccountUsage { fetched_at: report.fetched_at, fresh_until: now + 15.0 * 60_000.0, retain_until: now + PRESENTATION_RETENTION_MS, freshness: "fresh", report }
    }
}

/// 원본 `CachedCredentialHealth`/`AccountHealthCache`.
#[derive(Debug, Clone)]
pub struct AccountHealth {
    /// "ok"|"failed"|"unverifiable"|"unknown".
    pub status: &'static str,
    pub reason: Option<String>,
    pub checked_at: Option<f64>,
    pub retain_until: Option<f64>,
}

impl AccountHealth {
    pub fn new(status: &'static str, reason: Option<String>) -> AccountHealth {
        AccountHealth { status, reason, checked_at: None, retain_until: None }
    }
}

/// 원본 `AccountInventoryRow`의 표시 부분.
#[derive(Debug, Clone)]
pub struct AccountRow {
    pub id: String,
    pub credential_id: Option<i64>,
    pub provider: String,
    /// "oauth"|"api_key".
    pub credential_kind: &'static str,
    /// "stored"|"env"|"config"|"runtime".
    pub source: &'static str,
    pub source_label: &'static str,
    pub identity_label: Option<String>,
    pub disabled: bool,
    /// "auth_failure"|"user_removed"|"duplicate"|"replaced"|"unknown".
    pub disabled_cause: Option<&'static str>,
    pub health: AccountHealth,
    pub usage: Option<AccountUsage>,
    /// 원본 `capabilities.canPin`: 활성 OAuth 저장 행이고 API 키 덮어쓰기(런타임·설정·환경)가 없을 때.
    pub can_pin: bool,
    /// 원본 `capabilities.canRemove`: 저장 행이면 참(`listCredentialRemovalTargets`는 비활성 행도 낸다).
    pub can_remove: bool,
    /// "active"|"selected"|"available".
    pub marker: &'static str,
}

/// 원본 `AccountInventorySnapshot`.
#[derive(Debug, Clone)]
pub struct InventorySnapshot {
    pub rows: Vec<AccountRow>,
    /// 원본 `generatedAt`.
    pub generated_at: f64,
    /// 원본 `AuthStorage.getGeneration()`: 처음 폴백 해석기 등록(1) + 활성 저장 행을 처음 읽어 들인 공급자마다 1.
    pub generation: i64,
}

/// 스냅샷 재료(원본 `AccountInventoryInput`): `authStorage`는 `agent.db` 파일로, `modelRegistry`는 레지스트리로.
pub struct InventoryInput<'a> {
    pub agent_db: &'a Path,
    pub registry: &'a ModelRegistry,
    pub env: &'a CredentialEnv,
    pub home: &'a Path,
    /// `--api-key`가 덮어쓴 공급자(`launch.runtime_key_provider()`).
    pub runtime_key_provider: Option<&'a str>,
    /// 지정하면 이 공급자 행만 돌려준다(원본 `input.provider`).
    pub provider: Option<&'a str>,
    /// 없으면 지금.
    pub now_ms: Option<f64>,
}

fn now_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_millis() as f64)
}

// ─────────────────────────────────────────────────────────────────────────────
// `asSafeLabel`·`classifyDisabledCause`·`sourceId`/`sourceLabel`
// ─────────────────────────────────────────────────────────────────────────────

/// 원본 `asSafeLabel`: 제어열·비밀·URL 쿼리·양방향 제어 글자를 정리한 표시 문자열(비면 None, 160 UTF-16 단위 잘라냄).
pub(crate) fn as_safe_label(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    Some(as_safe_label_str(text))
}

/// [`as_safe_label`]의 문자열 부분.
fn as_safe_label_str(value: &str) -> String {
    use regex::Regex;
    use std::sync::OnceLock;
    static RES: OnceLock<[Regex; 7]> = OnceLock::new();
    let res = RES.get_or_init(|| {
        [
            // OSC 제어열
            Regex::new("\u{1b}\\][^\u{7}]*(?:\u{7}|\u{1b}\\\\)").unwrap(),
            // CSI 제어열
            Regex::new("\u{1b}\\[[0-?]*[ -/]*[@-~]").unwrap(),
            Regex::new("(?i)bearer\\s+[^\\s,;]+").unwrap(),
            Regex::new("(?i)(api[_-]?key|token|secret|authorization)[=:]\\s*[^\\s,;]+").unwrap(),
            Regex::new("(?i)https?://[^\\s?#]+(?:\\?[^\\s#]*)?").unwrap(),
            Regex::new("[\u{0}-\u{1f}\u{7f}-\u{9f}]").unwrap(),
            Regex::new("\\s+").unwrap(),
        ]
    });
    let s = res[0].replace_all(value, " ");
    let s = res[1].replace_all(&s, " ");
    let s = res[2].replace_all(&s, "Bearer [redacted]");
    // 원본: `(api[_-]?key|token|secret|authorization)[=:]\s*[^\s,;]+` → `$1=[redacted]`
    let s = res[3].replace_all(&s, "$1=[redacted]");
    let s = res[4].replace_all(&s, |c: &regex::Captures| c[0].split('?').next().unwrap_or("[redacted URL]").to_string());
    let s = res[5].replace_all(&s, " ");
    // 양방향·서식 제어 글자는 지운다.
    let s: String = s
        .chars()
        .filter(|c| {
            !matches!(
                *c,
                '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{200b}'..='\u{200d}' | '\u{2060}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}'
            )
        })
        .collect();
    let s = res[6].replace_all(&s, " ");
    let s = s.trim().to_string();
    // `slice(0, 160)`은 UTF-16 단위다.
    let mut out = String::new();
    let mut units = 0usize;
    for c in s.chars() {
        let w = c.len_utf16();
        if units + w > 160 {
            break;
        }
        out.push(c);
        units += w;
    }
    out
}

/// 원본 `safeProvider`: 다듬은 공급자 id, 못 다듬으면 `unknown-provider`.
fn safe_provider(value: &str) -> String {
    let safe = as_safe_label_str(value);
    if safe.is_empty() {
        "unknown-provider".to_string()
    } else {
        safe
    }
}

/// 원본 `classifyDisabledCause`: 비활성 사유 문자열을 표시 범주로 접는다.
fn classify_disabled_cause(value: Option<&str>, disabled: bool) -> Option<&'static str> {
    if !disabled {
        return None;
    }
    let Some(cause) = value else { return Some("unknown") };
    let cause = cause.trim();
    use regex::Regex;
    use std::sync::OnceLock;
    static RES: OnceLock<[Regex; 7]> = OnceLock::new();
    let res = RES.get_or_init(|| {
        [
            Regex::new("(?i)^(?:deleted|logged out) by user(?:$|\\b)").unwrap(),
            Regex::new("(?i)^disabled via auth-broker$").unwrap(),
            Regex::new("(?i)^deduplicated duplicate credential$").unwrap(),
            Regex::new("(?i)^replaced by newer credential$").unwrap(),
            Regex::new("(?i)^(?:oauth|auth-broker) refresh failed:").unwrap(),
            Regex::new("(?i)invalid_grant|grant is invalid|invalid_token|revoked|unauthorized|expired.*refresh|refresh.*expired").unwrap(),
            Regex::new("(?i)timeout|network|fetch failed|ECONNREFUSED").unwrap(),
        ]
    });
    if res[0].is_match(cause) || res[1].is_match(cause) {
        return Some("user_removed");
    }
    if res[2].is_match(cause) {
        return Some("duplicate");
    }
    if res[3].is_match(cause) {
        return Some("replaced");
    }
    let has_4xx = regex::Regex::new("\\b(401|403)\\b").unwrap().is_match(cause);
    if res[4].is_match(cause) || res[5].is_match(cause) || (has_4xx && !res[6].is_match(cause)) {
        return Some("auth_failure");
    }
    Some("unknown")
}

/// 원본 `sourceId`: 저장 행은 `provider:stored:id`, 가짜 행은 `provider:source`.
fn source_id(provider: &str, source: &str, credential_id: Option<i64>) -> String {
    let safe = safe_provider(provider);
    match credential_id {
        Some(id) => format!("{safe}:stored:{id}"),
        None => format!("{safe}:{source}"),
    }
}

/// 원본 `sourceLabel`.
fn source_label(source: &str) -> &'static str {
    match source {
        "stored" => "stored credential",
        "env" => "environment API key",
        "config" => "config API key",
        _ => "runtime API key",
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// `agent.db` 읽기: `auth_credentials` 전체 인벤토리 + `cache` 맵
// ─────────────────────────────────────────────────────────────────────────────

/// `auth_credentials`의 한 행(비활성 포함, 원본 `listCredentialInventory`의 결과에 `data`를 더한 것).
pub struct StoredRecord {
    pub id: i64,
    pub provider: String,
    pub credential_type: String,
    pub data: Map<String, Value>,
    pub disabled: bool,
    pub disabled_cause: Option<String>,
}

/// 원본 `listCredentialInventory`+행 `data`(역직렬화 실패 행은 건너뛴다).
fn credential_inventory(db: &Db) -> Vec<StoredRecord> {
    let mut out = Vec::new();
    for row in db.table_rows("auth_credentials").into_iter().flatten() {
        // 열 순서: id(rowid), provider, credential_type, data, disabled_cause, identity_key, revision, created_at, updated_at.
        let (provider, kind, data_s, cause) = (
            row.cols.get(1).and_then(Val::as_text).unwrap_or_default().to_string(),
            row.cols.get(2).and_then(Val::as_text).unwrap_or_default().to_string(),
            row.cols.get(3).and_then(Val::as_text).unwrap_or_default().to_string(),
            row.cols.get(4).and_then(Val::as_text).map(str::to_string),
        );
        let Ok(Value::Object(data)) = serde_json::from_str::<Value>(&data_s) else { continue };
        // 원본 `deserializeCredential`: api_key는 `data.key` 문자열이 있어야 한다.
        if kind == "api_key" && !data.get("key").is_some_and(Value::is_string) {
            continue;
        }
        if kind != "api_key" && kind != "oauth" {
            continue;
        }
        out.push(StoredRecord { id: row.rowid, provider, credential_type: kind, data, disabled: cause.is_some(), disabled_cause: cause });
    }
    out
}

/// 원본 `AuthStorage.hasOAuth`: 이 공급자에 활성 OAuth 저장 자격이 있는지(상태줄 비용의 `(sub)` 표시).
pub fn has_oauth(agent_db: &Path, provider: &str) -> bool {
    let storage = storage_provider(provider);
    Db::open(agent_db).is_some_and(|db| credential_inventory(&db).iter().any(|r| !r.disabled && r.credential_type == "oauth" && r.provider == storage))
}

/// `cache` 테이블을 `key → (value, expires_at_sec)` 맵으로 읽는다.
fn read_cache(db: &Db) -> HashMap<String, (String, i64)> {
    let mut out = HashMap::new();
    for row in db.table_rows("cache").into_iter().flatten() {
        if let (Some(k), Some(v)) = (row.cols.first().and_then(Val::as_text), row.cols.get(1).and_then(Val::as_text)) {
            let expires = row.cols.get(2).and_then(Val::as_int).unwrap_or(0);
            out.insert(k.to_string(), (v.to_string(), expires));
        }
    }
    out
}

// ─────────────────────────────────────────────────────────────────────────────
// 환경 키(`getEnvApiKey`)·공급자 집합(`providerSet`)
// ─────────────────────────────────────────────────────────────────────────────

fn no_control(value: &str) -> bool {
    !value.chars().any(|c| matches!(c, '\u{0}'..='\u{1f}' | '\u{7f}'))
}

/// 원본 `hasVertexAdcCredentials`: `GOOGLE_APPLICATION_CREDENTIALS` 파일 또는 기본 ADC 파일이 있으면 참.
fn has_vertex_adc(env: &CredentialEnv, home: &Path) -> bool {
    if let Some(path) = env.get("GOOGLE_APPLICATION_CREDENTIALS") {
        return Path::new(&path).is_file();
    }
    home.join(".config/gcloud/application_default_credentials.json").is_file()
}

/// AWS INI 파일 하나(원본 `parseAwsIni`): `[profile]` 구획의 `k=v` 맵.
fn parse_aws_ini(text: &str) -> HashMap<String, HashMap<String, String>> {
    let mut out: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let mut name = line[1..line.len() - 1].trim().to_string();
            if let Some(rest) = name.strip_prefix("profile ") {
                name = rest.trim().to_string();
            }
            if let Some(rest) = name.strip_prefix("sso-session ") {
                name = format!("sso-session:{}", rest.trim());
            }
            current = Some(name.clone());
            out.entry(name).or_default();
            continue;
        }
        let Some(section) = &current else { continue };
        let Some(eq) = line.find('=') else { continue };
        let (k, v) = (line[..eq].trim(), line[eq + 1..].trim());
        if !k.is_empty() {
            out.get_mut(section).unwrap().insert(k.to_string(), v.to_string());
        }
    }
    out
}

/// 원본 `hasResolvableAwsProfileSource`(캐시·인스턴스 프로필 제외, 파일 두 개만 본다).
fn has_resolvable_aws_profile(env: &CredentialEnv, home: &Path) -> bool {
    let profile = env.get("AWS_PROFILE").unwrap_or_else(|| "default".to_string());
    let read = |path: PathBuf| std::fs::read(&path).ok().and_then(|b| (b.len() <= 1024 * 1024).then(|| parse_aws_ini(&String::from_utf8_lossy(&b))));
    let creds = env.get("AWS_SHARED_CREDENTIALS_FILE").map(PathBuf::from).unwrap_or_else(|| home.join(".aws/credentials"));
    let config = env.get("AWS_CONFIG_FILE").map(PathBuf::from).unwrap_or_else(|| home.join(".aws/config"));
    let (creds, config) = (read(creds).unwrap_or_default(), read(config).unwrap_or_default());
    let merged = {
        let mut m = config.get(&profile).cloned().unwrap_or_default();
        m.extend(creds.get(&profile).cloned().unwrap_or_default());
        m
    };
    if merged.contains_key("aws_access_key_id") && merged.contains_key("aws_secret_access_key") {
        return true;
    }
    if merged.contains_key("sso_account_id") && merged.contains_key("sso_role_name") {
        if merged.contains_key("sso_start_url") && merged.contains_key("sso_region") {
            return true;
        }
        if let Some(session) = merged.get("sso_session").and_then(|n| config.get(&format!("sso-session:{n}")))
            && session.contains_key("sso_start_url")
            && session.contains_key("sso_region")
        {
            return true;
        }
    }
    merged.contains_key("credential_process")
}

/// 원본 `getEnvApiKey`: 환경·파일 기반 자격이 있으면 `Some`(값이 쓰이는 곳은 없다).
pub(crate) fn env_api_key(provider: &str, env: &CredentialEnv, home: &Path) -> Option<String> {
    match provider {
        "kiro" => {
            let key = env.get("KIRO_API_KEY");
            if key.as_deref().is_some_and(|v| v.trim().starts_with("ksk_") && no_control(v)) {
                key
            } else {
                env.get("AWS_BEARER_TOKEN_KIRO")
            }
        }
        "google-vertex" => env.get("GOOGLE_CLOUD_API_KEY").or_else(|| {
            (has_vertex_adc(env, home)
                && (env.get("GOOGLE_CLOUD_PROJECT").is_some() || env.get("GCLOUD_PROJECT").is_some())
                && env.get("GOOGLE_CLOUD_LOCATION").is_some())
            .then(|| "<authenticated>".to_string())
        }),
        "amazon-bedrock" => match env.get("AWS_BEARER_TOKEN_BEDROCK") {
            Some(token) => no_control(&token).then(|| "<authenticated>".to_string()),
            None => (env.get("AWS_ACCESS_KEY_ID").is_some() && env.get("AWS_SECRET_ACCESS_KEY").is_some()
                || has_resolvable_aws_profile(env, home))
            .then(|| "<authenticated>".to_string()),
        },
        _ => provider_env_names(provider).iter().find_map(|n| env.get(n)),
    }
}

/// 원본 `listProvidersWithEnvKey()`: `serviceProviderMap`의 키 전부(`grok-build`는 확장 등록이라 들어있지 않다).
const ENV_KEY_PROVIDERS: &[&str] = &[
    "alibaba-token-plan", "openai", "google", "groq", "cerebras", "xai", "fireworks", "firepass", "fugu",
    "openrouter", "kilo", "vercel-ai-gateway", "zai", "glm-zcode", "jetbrains-junie", "mistral", "minimax",
    "minimax-code", "commandcode-goat", "minimax-code-cn", "opencode-go", "opencode-zen", "cursor", "deepseek",
    "deepinfra", "openai-codex", "azure-openai", "azure-openai-responses", "exa", "jina", "brave", "perplexity",
    "tavily", "parallel", "kagi", "keenable", "kiro", "github-copilot", "anthropic", "gitlab-duo", "google-vertex",
    "amazon-bedrock", "synthetic", "cloudflare-ai-gateway", "huggingface", "litellm", "moonshot", "nvidia",
    "nanogpt", "lm-studio", "omlx", "rapid-mlx", "ollama", "ollama-cloud", "llama.cpp", "qianfan", "qwen-portal",
    "together", "zenmux", "opengateway", "bizrouter", "mara", "venice", "vllm", "sglang", "xiaomi",
];

/// 원본 `providerSet`: 인벤토리 공급자 + 가용 모델의 공급자 + env 키가 있는 알려진 공급자.
fn provider_set(input: &InventoryInput, inventory: &[StoredRecord]) -> BTreeSet<String> {
    let mut providers: BTreeSet<String> = inventory.iter().map(|r| r.provider.clone()).collect();
    for model in input.registry.all() {
        providers.insert(model.provider.clone());
    }
    for provider in ENV_KEY_PROVIDERS {
        if env_api_key(provider, input.env, input.home).is_some() {
            providers.insert((*provider).to_string());
        }
    }
    providers
}

// ─────────────────────────────────────────────────────────────────────────────
// 건강·사용량 캐시(`getCachedCredentialHealth`·`peekCachedCredentialHealthForSource`·`getCachedUsageReport`)
// ─────────────────────────────────────────────────────────────────────────────

fn finite(v: &Value) -> Option<f64> {
    v.as_f64().filter(|n| n.is_finite())
}

fn health_status(v: &Value) -> &'static str {
    match v.as_str() {
        Some("ok") => "ok",
        Some("failed") => "failed",
        Some("unverifiable") => "unverifiable",
        _ => "unknown",
    }
}

/// 원본 `getCachedCredentialHealth`의 로컬 갈래(원격 저장소는 이 실행기에 없다): `account_health:v1:local:row:<id>`.
fn cached_credential_health(cache: &HashMap<String, (String, i64)>, credential_id: i64, disabled: bool, now_ms: f64) -> AccountHealth {
    if disabled {
        return AccountHealth::new("failed", None);
    }
    let Some((raw, _)) = cache.get(&format!("account_health:v1:local:row:{credential_id}")) else {
        return AccountHealth::new("unknown", None);
    };
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return AccountHealth::new("unknown", None);
    };
    let retain = finite(value.get("retainUntil").unwrap_or(&Value::Null));
    if !retain.is_some_and(|r| r > now_ms) {
        return AccountHealth::new("unknown", None);
    }
    AccountHealth {
        status: health_status(value.get("status").unwrap_or(&Value::Null)),
        reason: value.get("reason").and_then(as_safe_label),
        checked_at: value.get("checkedAt").and_then(finite),
        retain_until: value.get("retainUntil").and_then(finite),
    }
}

/// 원본 `peekCachedCredentialHealthForSource`: `account_health:v1:source:<provider>:<source>`(읽기는 행 공급자 이름 그대로).
fn cached_source_health(cache: &HashMap<String, (String, i64)>, provider: &str, source: &str, now_ms: f64) -> AccountHealth {
    let Some((raw, _)) = cache.get(&format!("account_health:v1:source:{provider}:{source}")) else {
        return AccountHealth::new("unknown", None);
    };
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return AccountHealth::new("unknown", None);
    };
    if !finite(value.get("retainUntil").unwrap_or(&Value::Null)).is_some_and(|r| r > now_ms) {
        return AccountHealth::new("unknown", None);
    }
    AccountHealth {
        status: health_status(value.get("status").unwrap_or(&Value::Null)),
        reason: value.get("reason").and_then(as_safe_label),
        checked_at: value.get("checkedAt").and_then(finite),
        retain_until: value.get("retainUntil").and_then(finite),
    }
}

fn safe_usage_unit(v: Option<&Value>) -> String {
    match v.and_then(Value::as_str) {
        Some(u @ ("percent" | "tokens" | "requests" | "usd" | "minutes" | "bytes" | "unknown")) => u.to_string(),
        _ => "unknown".to_string(),
    }
}

fn redact_usage_window(v: Option<&Value>) -> Option<UsageWindow> {
    let w = v?.as_object()?;
    Some(UsageWindow {
        id: w.get("id").and_then(as_safe_label).unwrap_or_else(|| "usage-window".to_string()),
        label: w.get("label").and_then(as_safe_label).unwrap_or_else(|| "usage window".to_string()),
        duration_ms: w.get("durationMs").and_then(finite),
        resets_at: w.get("resetsAt").and_then(finite),
    })
}

fn redact_usage_limit(v: &Value, report_provider: &str) -> Option<UsageLimit> {
    let l = v.as_object()?;
    let scope = l.get("scope").and_then(Value::as_object);
    let amount = l.get("amount").and_then(Value::as_object);
    let notes = l.get("notes").and_then(Value::as_array).map(|ns| ns.iter().filter_map(as_safe_label).collect::<Vec<String>>());
    let status = l.get("status").and_then(Value::as_str).filter(|s| matches!(*s, "ok" | "warning" | "exhausted" | "unknown")).map(str::to_string);
    let label_of = |k: &str| scope.and_then(|s| s.get(k)).and_then(as_safe_label);
    Some(UsageLimit {
        id: l.get("id").and_then(as_safe_label).unwrap_or_else(|| "usage-limit".to_string()),
        label: l.get("label").and_then(as_safe_label).unwrap_or_else(|| "usage limit".to_string()),
        scope: UsageScope {
            provider: safe_provider(scope.and_then(|s| s.get("provider")).and_then(Value::as_str).unwrap_or(report_provider)),
            account_id: label_of("accountId"),
            project_id: label_of("projectId"),
            org_id: label_of("orgId"),
            model_id: label_of("modelId"),
            tier: label_of("tier"),
            window_id: label_of("windowId"),
            shared: scope.and_then(|s| s.get("shared")).and_then(Value::as_bool),
        },
        window: redact_usage_window(l.get("window")),
        amount: UsageAmount {
            used: amount.and_then(|a| a.get("used")).and_then(finite),
            limit: amount.and_then(|a| a.get("limit")).and_then(finite),
            remaining: amount.and_then(|a| a.get("remaining")).and_then(finite),
            used_fraction: amount.and_then(|a| a.get("usedFraction")).and_then(finite),
            remaining_fraction: amount.and_then(|a| a.get("remainingFraction")).and_then(finite),
            unit: safe_usage_unit(amount.and_then(|a| a.get("unit"))),
        },
        status,
        notes,
    })
}

/// 원본 `redactUsageReport`.
fn redact_usage_report(v: &Value) -> Option<UsageReport> {
    let r = v.as_object()?;
    let provider = safe_provider(r.get("provider").and_then(Value::as_str).unwrap_or_default());
    let metadata = r
        .get("metadata")
        .and_then(Value::as_object)
        .map(|m| {
            ["email", "accountId", "account", "user", "projectId", "orgId"]
                .iter()
                .filter_map(|k| m.get(*k).and_then(as_safe_label).map(|s| ((*k).to_string(), Value::String(s))))
                .collect::<Map<String, Value>>()
        })
        .unwrap_or_default();
    let limits = r.get("limits").and_then(Value::as_array).cloned().unwrap_or_default();
    Some(UsageReport {
        provider,
        fetched_at: r.get("fetchedAt").and_then(finite).unwrap_or(0.0),
        limits: limits.iter().filter_map(|l| redact_usage_limit(l, r.get("provider").and_then(Value::as_str).unwrap_or("unknown-provider"))).collect(),
        metadata,
    })
}

/// 원본 `getCachedUsageReport`(로컬 갈래): 비활성·역직렬화 실패 행은 캐시를 보지 않는다.
fn stored_usage(cache: &HashMap<String, (String, i64)>, record: &StoredRecord, base_url: Option<&str>, now_ms: f64) -> Option<AccountUsage> {
    if record.disabled {
        return None;
    }
    let storage = storage_provider(&record.provider);
    let base = base_url.map(str::trim).map(|b| b.trim_end_matches('/').to_string()).filter(|b| !b.is_empty()).unwrap_or_else(|| "default".to_string());
    let identity = usage_credential_identity(&record.data, &record.credential_type);
    let key = format!("usage_cache:report:{storage}:{base}:{identity}{}", usage_schema_tag(storage));
    let (raw, _) = cache.get(&key)?;
    let Ok(entry) = serde_json::from_str::<Value>(raw) else { return None };
    let expires_at = finite(entry.get("expiresAt").unwrap_or(&Value::Null))?;
    let value = entry.get("value")?;
    if value.is_null() || expires_at + PRESENTATION_RETENTION_MS <= now_ms {
        return None;
    }
    // 원본은 읽은 즉시 `safeUsageReport`로 `raw`를 벗긴다(이 쪽 구조에는 원래 `raw`가 없다).
    let report = redact_usage_report(value)?;
    Some(AccountUsage {
        fetched_at: report.fetched_at,
        fresh_until: expires_at,
        retain_until: expires_at + PRESENTATION_RETENTION_MS,
        freshness: if expires_at > now_ms { "fresh" } else { "stale-last-good" },
        report,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// `getEffectiveCredentialType`
// ─────────────────────────────────────────────────────────────────────────────

struct Ctx<'a> {
    input: &'a InventoryInput<'a>,
    inventory: &'a [StoredRecord],
    cache: &'a HashMap<String, (String, i64)>,
    now_ms: f64,
}

impl<'a> Ctx<'a> {
    fn active_rows(&self, provider: &str) -> Vec<&StoredRecord> {
        self.inventory.iter().filter(|r| r.provider == provider && !r.disabled).collect()
    }

    fn has_runtime_key(&self, provider: &str) -> bool {
        self.input.runtime_key_provider.is_some_and(|p| p == storage_provider(provider))
    }

    fn has_config_key(&self, provider: &str) -> bool {
        self.input.registry.config_key_override(provider).is_some()
    }

    /// 원본 `getEffectiveCredentialType`: 이 공급자가 첫 디스패치로 쓸 자격 종류("api_key"|"oauth"|없음).
    /// 선택기 검증 실패(고정 행 없음)는 `undefined`로 접는다. `resolveFallback`(커스텀 폴백)은 env 키로 근사한다.
    fn effective_credential_type(&self, provider: &str) -> Option<&'static str> {
        let storage = storage_provider(provider);
        // #8013 / e4fcb26802: 런타임 키나 리터럴 models.yml 키만 사용 불가 고정(pin)을 이긴다.
        let literal_config = self.input.registry.config_key_override(provider) == Some(false);
        if self.has_runtime_key(provider) || literal_config {
            return Some("api_key");
        }
        if gjc_session::auth_store::unavailable_pin(storage).is_some() {
            return None;
        }
        if self.has_config_key(provider) {
            return Some("api_key");
        }
        let pins = pins().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        if let Some(pin) = pins.get(storage) {
            // 원본 `#resolveSelectedStoredCredential`: 고정 행이 없으면 예외 → `undefined`.
            return self.inventory.iter().find(|r| r.id == *pin && !r.disabled).map(|r| match r.credential_type.as_str() {
                "oauth" => "oauth",
                _ => "api_key",
            });
        }
        let sessions = session_rows().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        if let Some(&id) = sessions.get(storage)
            && self.active_rows(provider).iter().any(|r| r.id == id && r.credential_type == "oauth")
        {
            return Some("oauth");
        }
        let active = self.active_rows(provider);
        // `apiKeys.some(usability !== false)`: `!명령` 키는 원본이 이번 세션에서 실패를 기록해야만 거짓이 되고,
        // 그 기록은 이 실행기에 없어 "모름"이면 쓸 수 있는 쪽으로 친다.
        let usable_api_key = active.iter().any(|r| r.credential_type == "api_key");
        if usable_api_key {
            return Some("api_key");
        }
        if active.iter().any(|r| r.credential_type == "oauth") {
            return Some("oauth");
        }
        if active.iter().any(|r| r.credential_type == "api_key") {
            return Some("api_key");
        }
        if env_api_key(provider, self.input.env, self.input.home).is_some() {
            return Some("api_key");
        }
        None
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 스냅샷
// ─────────────────────────────────────────────────────────────────────────────

/// 원본 `buildAccountInventorySnapshot`: 저장 행 + 가짜(환경/설정/런타임) 행, id 오름차순.
pub fn build_inventory(input: &InventoryInput) -> InventorySnapshot {
    let now = input.now_ms.unwrap_or_else(now_ms);
    let Some(db) = Db::open(input.agent_db) else {
        // db가 없으면 저장 행·캐시는 없고 가짜 행만 낸다.
        let inventory = Vec::new();
        let cache = HashMap::new();
        let ctx = Ctx { input, inventory: &inventory, cache: &cache, now_ms: now };
        return build_with(ctx);
    };
    let inventory = credential_inventory(&db);
    let cache = read_cache(&db);
    let ctx = Ctx { input, inventory: &inventory, cache: &cache, now_ms: now };
    build_with(ctx)
}

fn build_with(ctx: Ctx) -> InventorySnapshot {
    let sessions = session_rows().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    let mut rows: Vec<AccountRow> = Vec::new();
    for record in ctx.inventory {
        let kind: &'static str = if record.credential_type == "oauth" { "oauth" } else { "api_key" };
        let identity_label = if kind == "oauth" {
            let (email, account, project, org) = (
                record.data.get("email").and_then(Value::as_str),
                record.data.get("accountId").and_then(Value::as_str),
                record.data.get("projectId").and_then(Value::as_str),
                record.data.get("organizationName").and_then(Value::as_str),
            );
            // 원본 `formatOAuthIdentityLabel`: `email ?? accountId ?? projectId` + ` (organizationName)`.
            let base = email.or(account).or(project);
            let org = org.map(str::trim).filter(|s| !s.is_empty());
            let label = match (base, org) {
                (Some(b), Some(o)) => format!("{b} ({o})"),
                (Some(b), None) => b.to_string(),
                (None, Some(o)) => o.to_string(),
                (None, None) => String::new(),
            };
            as_safe_label_str(&label)
        } else {
            String::new()
        };
        let identity_label = if identity_label.is_empty() { None } else { Some(identity_label) };
        let storage = storage_provider(&record.provider);
        let active = sessions.get(storage).copied() == Some(record.id);
        let can_pin = kind == "oauth"
            && !record.disabled
            && !ctx.has_runtime_key(&record.provider)
            && !ctx.has_config_key(&record.provider)
            && env_api_key(&record.provider, ctx.input.env, ctx.input.home).is_none();
        rows.push(AccountRow {
            id: source_id(&record.provider, "stored", Some(record.id)),
            credential_id: Some(record.id),
            provider: safe_provider(&record.provider),
            credential_kind: kind,
            source: "stored",
            source_label: source_label("stored"),
            identity_label,
            disabled: record.disabled,
            disabled_cause: classify_disabled_cause(record.disabled_cause.as_deref(), record.disabled),
            health: cached_credential_health(ctx.cache, record.id, record.disabled, ctx.now_ms),
            usage: stored_usage(ctx.cache, record, ctx.input.registry.provider_base_url(&record.provider).as_deref(), ctx.now_ms),
            can_pin,
            can_remove: true,
            marker: if active { "active" } else { "available" },
        });
    }

    let providers = provider_set(ctx.input, ctx.inventory);
    // 원본 `addSyntheticRows`: `[...providers].sort(localeCompare)` 순서로 순회한다(최종 행 정렬은 id 순서라 영향 없음).
    for provider in &providers {
        let runtime = ctx.has_runtime_key(provider);
        let config = ctx.has_config_key(provider);
        let env = env_api_key(provider, ctx.input.env, ctx.input.home).is_some();
        let effective = ctx.effective_credential_type(provider);
        let mut add = |source: &'static str| {
            let selected = match source {
                "runtime" => runtime && effective == Some("api_key"),
                "config" => config && effective == Some("api_key") && !runtime,
                _ => env && effective == Some("api_key") && !runtime && !config,
            };
            rows.push(AccountRow {
                id: source_id(provider, source, None),
                credential_id: None,
                provider: safe_provider(provider),
                credential_kind: "api_key",
                source,
                source_label: source_label(source),
                identity_label: None,
                disabled: false,
                disabled_cause: None,
                health: cached_source_health(ctx.cache, provider, source, ctx.now_ms),
                usage: None,
                can_pin: false,
                can_remove: false,
                marker: if selected { "selected" } else { "available" },
            });
        };
        if runtime {
            add("runtime");
        }
        if config {
            add("config");
        }
        if env {
            add("env");
        }
    }
    rows.sort_by(|a, b| a.id.cmp(&b.id));
    if let Some(only) = ctx.input.provider {
        rows.retain(|r| r.provider == only);
    }
    let loaded: BTreeSet<&str> = ctx.inventory.iter().filter(|r| !r.disabled).map(|r| r.provider.as_str()).collect();
    InventorySnapshot { rows, generated_at: ctx.now_ms, generation: 1 + loaded.len() as i64 }
}

// ─────────────────────────────────────────────────────────────────────────────
// JSON 표기(`gjc accounts list --json`): 원본 `AccountInventoryRow`의 키 차례 그대로
// ─────────────────────────────────────────────────────────────────────────────

/// JS 수: 정수 값은 정수로 쓴다.
fn num(v: f64) -> Value {
    if v.fract() == 0.0 && v.abs() <= 9_007_199_254_740_991.0 { Value::from(v as i64) } else { Value::from(v) }
}

fn put_opt(m: &mut Map<String, Value>, key: &str, v: Option<f64>) {
    if let Some(v) = v {
        m.insert(key.into(), num(v));
    }
}

fn put_label(m: &mut Map<String, Value>, key: &str, v: &Option<String>) {
    if let Some(v) = v {
        m.insert(key.into(), Value::from(v.as_str()));
    }
}

fn limit_json(l: &UsageLimit) -> Value {
    let mut scope = Map::new();
    scope.insert("provider".into(), Value::from(l.scope.provider.as_str()));
    put_label(&mut scope, "accountId", &l.scope.account_id);
    put_label(&mut scope, "projectId", &l.scope.project_id);
    put_label(&mut scope, "orgId", &l.scope.org_id);
    put_label(&mut scope, "modelId", &l.scope.model_id);
    put_label(&mut scope, "tier", &l.scope.tier);
    put_label(&mut scope, "windowId", &l.scope.window_id);
    if let Some(shared) = l.scope.shared {
        scope.insert("shared".into(), Value::from(shared));
    }
    let mut m = Map::new();
    m.insert("id".into(), Value::from(l.id.as_str()));
    m.insert("label".into(), Value::from(l.label.as_str()));
    m.insert("scope".into(), Value::Object(scope));
    if let Some(w) = &l.window {
        let mut wm = Map::new();
        wm.insert("id".into(), Value::from(w.id.as_str()));
        wm.insert("label".into(), Value::from(w.label.as_str()));
        put_opt(&mut wm, "durationMs", w.duration_ms);
        put_opt(&mut wm, "resetsAt", w.resets_at);
        m.insert("window".into(), Value::Object(wm));
    }
    let mut amount = Map::new();
    put_opt(&mut amount, "used", l.amount.used);
    put_opt(&mut amount, "limit", l.amount.limit);
    put_opt(&mut amount, "remaining", l.amount.remaining);
    put_opt(&mut amount, "usedFraction", l.amount.used_fraction);
    put_opt(&mut amount, "remainingFraction", l.amount.remaining_fraction);
    amount.insert("unit".into(), Value::from(l.amount.unit.as_str()));
    m.insert("amount".into(), Value::Object(amount));
    if let Some(status) = &l.status {
        m.insert("status".into(), Value::from(status.as_str()));
    }
    if let Some(notes) = &l.notes {
        m.insert("notes".into(), Value::from(notes.clone()));
    }
    Value::Object(m)
}

/// 원본 `redactUsageReport`의 결과 모양.
fn report_json(r: &UsageReport) -> Value {
    let mut m = Map::new();
    m.insert("provider".into(), Value::from(r.provider.as_str()));
    m.insert("fetchedAt".into(), num(r.fetched_at));
    m.insert("limits".into(), Value::Array(r.limits.iter().map(limit_json).collect()));
    if !r.metadata.is_empty() {
        m.insert("metadata".into(), Value::Object(r.metadata.clone()));
    }
    Value::Object(m)
}

/// 원본 `AccountInventoryRow` 한 줄.
pub fn row_json(row: &AccountRow) -> Value {
    let mut m = Map::new();
    m.insert("id".into(), Value::from(row.id.as_str()));
    if let Some(id) = row.credential_id {
        m.insert("credentialId".into(), Value::from(id));
    }
    m.insert("provider".into(), Value::from(row.provider.as_str()));
    m.insert("credentialKind".into(), Value::from(row.credential_kind));
    m.insert("source".into(), Value::from(row.source));
    m.insert("sourceLabel".into(), Value::from(row.source_label));
    m.insert("identityLabel".into(), row.identity_label.as_deref().map_or(Value::Null, Value::from));
    if row.credential_kind == "oauth"
        && let Some(label) = &row.identity_label
    {
        m.insert("oauthIdentity".into(), serde_json::json!({ "label": label }));
    }
    m.insert("disabled".into(), Value::from(row.disabled));
    m.insert("disabledCause".into(), row.disabled_cause.map_or(Value::Null, Value::from));
    let mut health = Map::new();
    health.insert("status".into(), Value::from(row.health.status));
    health.insert("reason".into(), row.health.reason.as_deref().map_or(Value::Null, Value::from));
    put_opt(&mut health, "checkedAt", row.health.checked_at);
    put_opt(&mut health, "retainUntil", row.health.retain_until);
    m.insert("health".into(), Value::Object(health));
    if let Some(u) = &row.usage {
        let mut um = Map::new();
        um.insert("report".into(), report_json(&u.report));
        um.insert("fetchedAt".into(), num(u.fetched_at));
        um.insert("freshUntil".into(), num(u.fresh_until));
        um.insert("retainUntil".into(), num(u.retain_until));
        um.insert("freshness".into(), Value::from(u.freshness));
        m.insert("usage".into(), Value::Object(um));
    }
    m.insert(
        "capabilities".into(),
        serde_json::json!({ "canCheck": true, "canPin": row.can_pin, "canRemove": row.can_remove, "hasCachedUsage": row.usage.is_some() }),
    );
    let active = row.marker == "active";
    m.insert("routing".into(), serde_json::json!({ "active": active, "selected": row.marker != "available", "marker": row.marker }));
    Value::Object(m)
}

// ─────────────────────────────────────────────────────────────────────────────
// `/usage check`: 원본 `checkAccountInventory`(탐침 지원 없는 분기는 문구 그대로, 라이브 탐침은 라벨만).
// ─────────────────────────────────────────────────────────────────────────────

fn write_health_rows(agent_db: &Path, rows: &[(String, String, i64)]) {
    if rows.is_empty() {
        return;
    }
    let db = AuthDb::new(agent_db);
    // 원본은 저장소가 스키마를 항상 보장한 뒤 쓴다(`#initializeSchema`).
    if db.ensure_schema().is_ok() {
        let _ = db.set_cache(rows);
    }
}

/// 원본 `health.status`: `ok === true ? "ok" : ok === false ? "failed" : "unverifiable"`.
fn health_label(ok: Option<bool>) -> &'static str {
    match ok {
        Some(true) => "ok",
        Some(false) => "failed",
        None => "unverifiable",
    }
}

/// 건강 기록 JSON(원본 `#recordCredentialHealth`·`recordCredentialHealthForSource`: 이유가 없으면 `null`).
fn health_json(v: Option<i64>, status: &str, reason: Option<&str>, checked_at: Value, retain_until: Value) -> String {
    let mut m = Map::new();
    if let Some(v) = v {
        m.insert("v".into(), Value::from(v));
    }
    m.insert("status".into(), Value::from(status));
    m.insert("reason".into(), reason.map_or(Value::Null, Value::from));
    m.insert("checkedAt".into(), checked_at);
    m.insert("retainUntil".into(), retain_until);
    Value::Object(m).to_string()
}

/// 원본 `checkAccountInventory`. 저장 행은 `checkCredentials`, 합성 행(환경·설정·런타임 키)은 `checkApiKeyCredential`과
/// 같은 순서로 끝점을 차례로 조회해 판정하고 건강 캐시에 남긴다.
pub fn check_inventory(input: &InventoryInput) -> InventorySnapshot {
    let mut snapshot = build_inventory(input);
    let mut writes: Vec<(String, String, i64)> = Vec::new();
    // `agent.db`가 아직 없어도 원본은 저장소를 만들어 쓰므로 합성 행 검사와 건강 기록은 멈추지 않는다.
    let inventory = Db::open(input.agent_db).map(|db| credential_inventory(&db)).unwrap_or_default();
    for row in &mut snapshot.rows {
        let Some(id) = row.credential_id else { continue };
        if row.disabled {
            continue;
        }
        let Some(record) = inventory.iter().find(|r| r.id == id) else {
            row.health = AccountHealth::new("unverifiable", None);
            continue;
        };
        // 원본 `checkCredentials`: 탐침 구현이 없거나 자격 종류를 지원하지 않으면 `unverifiable` 이유만 달고 건강 행은 남기지 않는다.
        let provider = record.provider.as_str();
        let unsupported = if !gjc_session::usage_fetch::has_impl(provider) {
            Some(format!("no usage probe configured for provider {provider}"))
        } else if !gjc_session::usage_fetch::supports(provider, &record.credential_type, &record.data) {
            Some(format!("usage probe does not support {} credentials for {provider}", record.credential_type))
        } else {
            None
        };
        if let Some(reason) = unsupported {
            row.health = AccountHealth::new("unverifiable", Some(as_safe_label_str(&reason)).filter(|s| !s.is_empty()));
            continue;
        }
        // 원본처럼 끝점을 차례로 조회해 판정하고, 결과를 `account_health:v1:local:row:<id>`에 남긴다.
        let request = gjc_session::usage_fetch::UsageRequest {
            provider: provider.to_string(),
            base_url: input.registry.provider_base_url(&record.provider),
            data: record.data.clone(),
            kind: record.credential_type.clone(),
            row_id: Some(id),
        };
        let agent_db = input.agent_db.to_path_buf();
        let result = gjc_session::usage_fetch::block_on(async move { gjc_session::usage_fetch::check_credential(&agent_db, &request).await });
        let (ok, reason, report) = result.map_or((None, Some("usage probe returned no data for this credential".to_string()), None), |r| (r.ok, r.reason, r.report));
        let status = health_label(ok);
        let reason = reason.as_deref().map(as_safe_label_str).filter(|s| !s.is_empty());
        row.health = AccountHealth::new(status, reason.clone());
        if let Some(report) = report.as_ref().and_then(redact_usage_report) {
            row.usage = Some(AccountUsage::fresh(report));
        }
        let checked_at = now_ms().floor() as i64;
        let retain = checked_at + PRESENTATION_RETENTION_MS as i64;
        writes.push((format!("account_health:v1:local:row:{id}"), health_json(Some(1), status, reason.as_deref(), Value::from(checked_at), Value::from(retain)), retain.div_euclid(1000)));
    }

    for row in &mut snapshot.rows {
        if row.source == "stored" {
            continue;
        }
        // 원본 `checkAccountInventory`의 합성 행: 출처별 키를 찾아 `checkApiKeyCredential`로 조회한다.
        let provider = row.provider.clone();
        let storage = storage_provider(&provider);
        let runtime = input.runtime_key_provider.is_some_and(|p| p == storage);
        let key = match row.source {
            "env" => env_api_key(&provider, input.env, input.home),
            "runtime" if runtime => gjc_session::usage_fetch::runtime_key(storage),
            "config" if !runtime => input.registry.config_api_key(&provider),
            _ => None,
        };
        let (ok, reason, report) = match key {
            None => (None, Some("API-key source is unavailable".to_string()), None),
            Some(key) => {
                let base_url = input.registry.provider_base_url(&provider);
                let probe_provider = provider.clone();
                let result = gjc_session::usage_fetch::block_on(async move { gjc_session::usage_fetch::check_api_key(&probe_provider, base_url, &key).await }).flatten();
                match result {
                    None => (None, Some(format!("unsupported API-key probe for {provider}")), None),
                    Some(r) => (r.ok, r.reason, r.report),
                }
            }
        };
        let status = health_label(ok);
        let reason = reason.as_deref().map(as_safe_label_str).filter(|s| !s.is_empty());
        row.health = AccountHealth::new(status, reason.clone());
        if let Some(report) = report.as_ref().and_then(redact_usage_report) {
            row.usage = Some(AccountUsage::fresh(report));
        }
        // 원본 `recordCredentialHealthForSource`: `account_health:v1:source:<저장 공급자>:<source>`(`v` 필드 없음).
        let checked_at = now_ms();
        let retain = checked_at + PRESENTATION_RETENTION_MS;
        let payload = health_json(None, status, reason.as_deref(), serde_json::json!(checked_at as i64), serde_json::json!(retain as i64));
        writes.push((format!("account_health:v1:source:{storage}:{}", row.source), payload, (retain / 1000.0).floor() as i64));
    }
    write_health_rows(input.agent_db, &writes);
    snapshot
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn env(pairs: &[(&str, &str)]) -> CredentialEnv {
        CredentialEnv::from_map(pairs.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect())
    }

    #[test]
    fn as_safe_label은_비밀과_제어열을_지운다() {
        let v = as_safe_label_str("  Bearer sk-secret api_key=abc123 https://x.io/a?token=9 \u{1b}[31m hi \u{202e}x ");
        assert_eq!(v, "Bearer [redacted] api_key=[redacted] https://x.io/a hi x");
        assert!(as_safe_label_str(" \u{1b}[31m").is_empty());
        let long = "x".repeat(200);
        assert_eq!(as_safe_label_str(&long).chars().count(), 160);
    }

    #[test]
    fn 비활성_사유는_분류된다() {
        assert_eq!(classify_disabled_cause(Some("disabled via auth-broker"), true), Some("user_removed"));
        assert_eq!(classify_disabled_cause(Some("oauth refresh failed: token expired"), true), Some("auth_failure"));
        assert_eq!(classify_disabled_cause(Some("deduplicated duplicate credential"), true), Some("duplicate"));
        assert_eq!(classify_disabled_cause(Some("HTTP 403 network timeout"), true), Some("unknown"));
        assert_eq!(classify_disabled_cause(None, true), Some("unknown"));
        assert_eq!(classify_disabled_cause(Some("x"), false), None);
    }

    #[test]
    fn 사용량_캐시_식별자는_원본과_같다() {
        // Bun.hash("refresh-token-xyz") = 0xb38b70848b19edb1
        let data = json!({"type": "oauth", "access": "a", "refresh": "refresh-token-xyz"});
        let id = usage_credential_identity(data.as_object().unwrap(), "oauth");
        assert_eq!(id, "oauth|secret:b38b70848b19edb1");
        let data = json!({"type": "api_key", "key": "sk-test-key-123"});
        assert_eq!(usage_credential_identity(data.as_object().unwrap(), "api_key"), "api_key|secret:6f37b642279b0e2a");
        let data = json!({"type": "oauth", "access": "a", "email": "A@B.C", "accountId": "acc", "organizationId": "org1"});
        assert_eq!(usage_credential_identity(data.as_object().unwrap(), "oauth"), "oauth|account:acc|email:a@b.c|org:org1");
    }

    #[test]
    fn env_api_key는_프로바이더별_규칙을_따른다() {
        let home = Path::new("/nonexistent-home-xyz");
        let e = env(&[("KIRO_API_KEY", "bad"), ("AWS_BEARER_TOKEN_KIRO", "tok")]);
        assert_eq!(env_api_key("kiro", &e, home).as_deref(), Some("tok"));
        let e = env(&[("KIRO_API_KEY", "ksk_abc")]);
        assert_eq!(env_api_key("kiro", &e, home).as_deref(), Some("ksk_abc"));
        let e = env(&[("AWS_BEARER_TOKEN_BEDROCK", "a\nb")]);
        assert!(env_api_key("amazon-bedrock", &e, home).is_none());
        let e = env(&[("GOOGLE_CLOUD_API_KEY", "k")]);
        assert_eq!(env_api_key("google-vertex", &e, home).as_deref(), Some("k"));
        assert!(env_api_key("google-vertex", &env(&[]), home).is_none());
    }
}

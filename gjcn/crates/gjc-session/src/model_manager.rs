//! 모델 관리자. 원본 `ai/src/model-manager.ts`(`resolveProviderModels`)와 `provider-models/openai-compat.ts`의
//! models.dev·동적 `/models` 조회, `utils/discovery/openai-compatible.ts`(`fetchOpenAICompatibleModels`),
//! `coding-agent/src/config/model-registry.ts`의 `#discoverWithModelManager`(출처 지문·재조회 결정).
//!
//! 출처 우선순위는 정적(번들) → models.dev → 캐시(`models.db`) → 동적 목록이고, 뒤가 앞을 모델 id로 덮는다.
//!
//! 이 구현이 다루는 공급자: `anthropic`(models.dev + `/models`), `openai`, 그리고 `createSimpleOpenAICompletionsOptions`를 쓰는
//! groq·cerebras·huggingface·nvidia·xai·deepseek·deepinfra·fugu·mistral·mara·together·qwen-portal·qianfan. 나머지 공급자의 전용 조회기
//! (openrouter·github-copilot·google·ollama 등)는 옮기지 않았다 — 그 공급자는 번들 카탈로그를 그대로 쓴다.
//!
//! 원본과 다른 점(근거):
//! - `localeCompare`는 ICU 정렬이라, 구두점 < 숫자 < 문자(대소문자 무시, 같으면 소문자 먼저)의 근사로 비교한다.
//! - `createTrustedStrippedModelClone`(모델 `baseUrl`의 쿼리 제거)은 하지 않는다: 이 구현이 다루는 공급자의 기본 주소에는 쿼리가 없다.
//! - 같은 공급자의 동시 갱신을 한 번으로 합치는 `legacyDynamicRefreshes`는 없다: 한 프로세스에서 공급자마다 한 번만 부른다.

use crate::catalog;
use crate::model_cache::{self, CacheEntry, CacheWrite};
use crate::model_json::{ModelObj, fingerprint_static, js_stringify, num, sanitize_model_display_name};
use crate::model_policy::{apply_final_codex_cap, apply_generated_model_policies, bundled_models, enrich_model_thinking, normalize_model_list, pass_model_list};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// 원본 `DEFAULT_CACHE_TTL_MS`(2시간).
pub const DEFAULT_CACHE_TTL_MS: i64 = 2 * 60 * 60 * 1000;
/// 원본 `NON_AUTHORITATIVE_RETRY_MS`(5분).
pub const NON_AUTHORITATIVE_RETRY_MS: i64 = 5 * 60 * 1000;
/// 원본 `MODELS_DEV_URL`.
pub const MODELS_DEV_URL: &str = "https://models.dev/api.json";
const MODELS_DEV_TIMEOUT: Duration = Duration::from_secs(5);
const MODELS_DEV_PAYLOAD_TTL: Duration = Duration::from_secs(60);
/// 원본 `MODELS_LIST_REQUEST_TIMEOUT_MS`.
pub(crate) const MODELS_LIST_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const MAX_MODELS_RESPONSE_BYTES: usize = 1_000_000;
/// Anthropic transport origin; the Messages client appends `/v1/messages` itself.
const ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
const OPENAI_DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
const ANTHROPIC_OAUTH_BETA: &str = "claude-code-20250219,oauth-2025-04-20,interleaved-thinking-2025-05-14,context-management-2025-06-27,prompt-caching-scope-2026-01-05";
/// 원본 `UNK_CONTEXT_WINDOW`·`UNK_MAX_TOKENS`.
pub const UNK_CONTEXT_WINDOW: f64 = 222_222.0;
pub const UNK_MAX_TOKENS: f64 = 8_888.0;

/// 새로 고침 전략(원본 `ModelRefreshStrategy`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Strategy {
    Online,
    Offline,
    OnlineIfUncached,
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
    /// 응답 헤더(재시도 힌트 `Retry-After` 등). 시험 모의는 비워 둔다.
    pub headers: reqwest::header::HeaderMap,
}

impl HttpResponse {
    pub fn new(status: u16, body: Vec<u8>) -> Self {
        Self { status, body, headers: reqwest::header::HeaderMap::new() }
    }
}

/// HTTP 요청 추상화. 운영은 `ReqwestHttp`, 시험은 로컬 모의 서버를 가리키는 같은 구현을 쓴다(URL을 인자로 주입).
pub trait Http: Send + Sync {
    /// 응답 본문이 `max_body`를 넘으면 오류. `timeout`은 본문 읽기까지 포함한 전체 기한(원본 `AbortSignal.timeout`).
    fn get(&self, url: &str, headers: &[(String, String)], timeout: Duration, max_body: Option<usize>) -> Result<HttpResponse, String>;
    /// 리다이렉트를 따라가지 않는 GET(원본 `redirect: "error"` — 로컬 rapid-mlx/vllm/sglang 발견이 bearer 키를 호스트 밖으로 보내지 않게 막는다).
    fn get_no_redirect(&self, url: &str, headers: &[(String, String)], timeout: Duration, max_body: Option<usize>) -> Result<HttpResponse, String> {
        self.get(url, headers, timeout, max_body)
    }
    /// 본문을 실은 POST. POST를 흉내 내지 않는 시험 모의는 기본값(전송 실패)을 쓴다.
    fn post(&self, url: &str, headers: &[(String, String)], body: &[u8], timeout: Duration, max_body: Option<usize>) -> Result<HttpResponse, String> {
        let _ = (url, headers, body, timeout, max_body);
        Err("POST를 지원하지 않는 HTTP 구현".to_string())
    }
}

pub struct ReqwestHttp;

impl ReqwestHttp {
    fn send(method: reqwest::Method, url: &str, headers: &[(String, String)], body: Option<&[u8]>, timeout: Duration, max_body: Option<usize>, follow_redirects: bool) -> Result<HttpResponse, String> {
        // 호출자가 이미 tokio 런타임 안일 수 있어 요청마다 새 스레드에서 자기 런타임을 만든다.
        std::thread::scope(|s| {
            s.spawn(|| {
                let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
                rt.block_on(async {
                    let work = async {
                        let mut map = reqwest::header::HeaderMap::new();
                        for (k, v) in headers {
                            let name = reqwest::header::HeaderName::from_bytes(k.as_bytes()).map_err(|e| e.to_string())?;
                            let value = reqwest::header::HeaderValue::from_str(v).map_err(|e| e.to_string())?;
                            map.append(name, value);
                        }
                        // #8208: 루프백 모델 발견은 모든 공급자에서 프록시를 우회해 직접 연결하고 리다이렉트를 따라가지 않는다.
                        let client = if gjc_ai::loopback_transport::is_direct_loopback_endpoint_url(url) {
                            gjc_ai::loopback_transport::discovery_client_for_url(url)
                        } else if !follow_redirects {
                            reqwest::Client::builder()
                                .redirect(reqwest::redirect::Policy::none())
                                .danger_accept_invalid_certs(std::env::var("NODE_TLS_REJECT_UNAUTHORIZED").is_ok_and(|v| v == "0"))
                                .build()
                                .map_err(|e| e.to_string())?
                        } else {
                            gjc_ai::loopback_transport::discovery_client_for_url(url)
                        };
                        let mut rb = client.request(method, url).headers(map);
                        if let Some(body) = body {
                            rb = rb.body(body.to_vec());
                        }
                        let mut resp = rb.send().await.map_err(|e| e.to_string())?;
                        let status = resp.status().as_u16();
                        let headers = resp.headers().clone();
                        if let (Some(max), Some(len)) = (max_body, resp.content_length())
                            && len as usize > max
                        {
                            return Err("응답이 크기 한도를 넘는다".to_string());
                        }
                        let mut body = Vec::new();
                        while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
                            body.extend_from_slice(&chunk);
                            if max_body.is_some_and(|m| body.len() > m) {
                                return Err("응답이 크기 한도를 넘는다".to_string());
                            }
                        }
                        Ok(HttpResponse { status, body, headers })
                    };
                    match tokio::time::timeout(timeout, work).await {
                        Ok(r) => r,
                        Err(_) => Err("요청 시간 초과".to_string()),
                    }
                })
            })
            .join()
            .unwrap_or_else(|_| Err("HTTP 스레드 비정상 종료".to_string()))
        })
    }
}

impl Http for ReqwestHttp {
    fn get(&self, url: &str, headers: &[(String, String)], timeout: Duration, max_body: Option<usize>) -> Result<HttpResponse, String> {
        Self::send(reqwest::Method::GET, url, headers, None, timeout, max_body, true)
    }

    fn get_no_redirect(&self, url: &str, headers: &[(String, String)], timeout: Duration, max_body: Option<usize>) -> Result<HttpResponse, String> {
        Self::send(reqwest::Method::GET, url, headers, None, timeout, max_body, false)
    }

    fn post(&self, url: &str, headers: &[(String, String)], body: &[u8], timeout: Duration, max_body: Option<usize>) -> Result<HttpResponse, String> {
        Self::send(reqwest::Method::POST, url, headers, Some(body), timeout, max_body, true)
    }
}

/// 원본 `fetchWithRetry`(`utils/fetch-retry.ts`)의 GET 갈래. 최대 5회 시도하고, 전송 오류와 재시도할 상태(5xx·408·429)는
/// 서버 힌트(`Retry-After`·`x-ratelimit-reset(-after)`·본문 문구) 또는 `delays`(시도 번호로 고르고 끝 값을 되풀이)만큼
/// 기다린 뒤 다시 보낸다. 힌트가 상한(60초)을 넘거나 마지막 시도면 그 응답을 그대로 돌려준다(호출자가 상태를 본다).
pub fn get_with_retry(
    http: &dyn Http,
    url: &str,
    headers: &[(String, String)],
    timeout: Duration,
    max_body: Option<usize>,
    delays: &[u64],
    sleep: &dyn Fn(Duration),
) -> Result<HttpResponse, String> {
    const MAX_ATTEMPTS: usize = 5;
    const MAX_DELAY_MS: f64 = 60_000.0;
    let default_delay = |attempt: usize| delays.get(attempt.min(delays.len().saturating_sub(1))).copied().unwrap_or(0) as f64;
    for attempt in 0.. {
        let resp = match http.get(url, headers, timeout, max_body) {
            Ok(r) => r,
            Err(e) => {
                if attempt + 1 >= MAX_ATTEMPTS {
                    return Err(e);
                }
                sleep(Duration::from_millis(default_delay(attempt).min(MAX_DELAY_MS) as u64));
                continue;
            }
        };
        let retryable = resp.status >= 500 || resp.status == 408 || resp.status == 429;
        if !retryable || attempt + 1 >= MAX_ATTEMPTS {
            return Ok(resp);
        }
        let hint = gjc_ai::extract_retry_hint(Some(&resp.headers), None)
            .or_else(|| gjc_ai::extract_retry_hint(None, Some(&String::from_utf8_lossy(&resp.body))));
        if hint.is_some_and(|h| h > MAX_DELAY_MS) {
            return Ok(resp);
        }
        let delay = hint.unwrap_or_else(|| default_delay(attempt)).clamp(0.0, MAX_DELAY_MS);
        sleep(Duration::from_millis(delay as u64));
    }
    unreachable!("시도 반복은 반환으로만 끝난다")
}

/// models.dev 본문 조회기. 원본 `fetchModelsDevPayload`: 같은 조회기에서 60초 안의 성공 응답은 다시 받지 않고, 실패는 남기지 않는다.
pub struct ModelsDev {
    http: Arc<dyn Http>,
    url: String,
    cache: Mutex<Option<(Instant, Arc<Value>)>>,
}

impl ModelsDev {
    pub fn new(http: Arc<dyn Http>, url: &str) -> Self {
        Self { http, url: url.to_string(), cache: Mutex::new(None) }
    }

    /// 운영 기본(전 프로세스 공유).
    pub fn global() -> &'static ModelsDev {
        static G: OnceLock<ModelsDev> = OnceLock::new();
        G.get_or_init(|| ModelsDev::new(Arc::new(ReqwestHttp), MODELS_DEV_URL))
    }

    pub fn fetch(&self) -> Result<Arc<Value>, String> {
        // 잠금을 쥔 채 받아, 같은 시점에 여러 공급자가 불러도 한 번만 내려받는다.
        let mut slot = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, payload)) = slot.as_ref()
            && at.elapsed() < MODELS_DEV_PAYLOAD_TTL
        {
            return Ok(payload.clone());
        }
        *slot = None;
        let resp = self.http.get(&self.url, &[("Accept".to_string(), "application/json".to_string())], MODELS_DEV_TIMEOUT, None)?;
        if !(200..300).contains(&resp.status) {
            return Err(format!("models.dev fetch failed: {}", resp.status));
        }
        let payload: Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
        let payload = Arc::new(payload);
        *slot = Some((Instant::now(), payload.clone()));
        Ok(payload)
    }
}

// ---------------------------------------------------------------------------
// 보조
// ---------------------------------------------------------------------------

/// 현재 시각(ms).
pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

pub(crate) fn st<'a>(m: &'a ModelObj, k: &str) -> &'a str {
    m.get(k).and_then(Value::as_str).unwrap_or("")
}

pub(crate) fn nf(m: &ModelObj, k: &str) -> f64 {
    m.get(k).and_then(Value::as_f64).unwrap_or(0.0)
}

/// 원본 `toNumber`: 유한한 숫자이거나 숫자로 읽히는 비어 있지 않은 문자열.
pub(crate) fn to_number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) if !s.trim().is_empty() => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
    }
}

/// 원본 `toPositiveNumber`: 숫자 형만 받는다(문자열은 폴백).
pub(crate) fn to_positive(v: Option<&Value>, fallback: f64) -> f64 {
    match v.and_then(Value::as_f64) {
        Some(f) if f.is_finite() && f > 0.0 => f,
        _ => fallback,
    }
}

pub(crate) fn to_model_name(v: Option<&Value>, fallback: &str) -> String {
    match v.and_then(Value::as_str) {
        Some(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => fallback.to_string(),
    }
}

/// ICU `localeCompare`의 근사: 1차는 (구두점 < 숫자 < 문자, 대소문자 무시), 2차는 소문자 먼저.
pub fn locale_compare(a: &str, b: &str) -> Ordering {
    fn primary(c: char) -> (u8, u32) {
        const PUNCT: &str = "_-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";
        if c.is_whitespace() {
            return (0, 0);
        }
        if let Some(i) = PUNCT.find(c) {
            return (1, i as u32);
        }
        if c.is_ascii_digit() {
            return (2, c as u32);
        }
        (3, c.to_lowercase().next().unwrap_or(c) as u32)
    }
    let pa = a.chars().map(primary);
    let pb = b.chars().map(primary);
    match pa.cmp(pb) {
        Ordering::Equal => {}
        o => return o,
    }
    // 3차: 같은 자리에서 소문자가 대문자보다 앞.
    for (x, y) in a.chars().zip(b.chars()) {
        if x != y {
            return match (x.is_lowercase(), y.is_lowercase()) {
                (true, false) => Ordering::Less,
                (false, true) => Ordering::Greater,
                _ => x.cmp(&y),
            };
        }
    }
    Ordering::Equal
}

pub(crate) fn obj(pairs: Vec<(&str, Value)>) -> ModelObj {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

pub(crate) fn cost_obj(input: f64, output: f64, cache_read: f64, cache_write: f64) -> Value {
    Value::Object(obj(vec![("input", num(input)), ("output", num(output)), ("cacheRead", num(cache_read)), ("cacheWrite", num(cache_write))]))
}

fn model_to_value(m: &ModelObj) -> Value {
    Value::Object(m.clone())
}

fn to_values(models: &[ModelObj]) -> Vec<Value> {
    models.iter().map(model_to_value).collect()
}

fn forced_tool_choice_incapable(id: &str) -> bool {
    static R: OnceLock<regex::Regex> = OnceLock::new();
    R.get_or_init(|| regex::Regex::new(r"(?i)(?:^|[/.])claude-mythos(?:-|$)").expect("정규식")).is_match(id)
}

// ---------------------------------------------------------------------------
// models.dev 변환(Anthropic)
// ---------------------------------------------------------------------------

/// 원본 `mapAnthropicModelsDev`.
pub fn map_anthropic_models_dev(payload: &Value, base_url: &str) -> Vec<ModelObj> {
    let Some(models) = payload.get("anthropic").and_then(|a| a.get("models")).and_then(Value::as_object) else { return Vec::new() };
    let mut out: Vec<ModelObj> = Vec::new();
    for (id, raw) in models {
        let Some(raw) = raw.as_object() else { continue };
        if raw.get("tool_call") != Some(&Value::Bool(true)) {
            continue;
        }
        let input_has_image = raw.get("modalities").and_then(|m| m.get("input")).and_then(Value::as_array).is_some_and(|a| a.iter().any(|x| x.as_str() == Some("image")));
        let cost = |k: &str| raw.get("cost").and_then(|c| c.get(k)).and_then(to_number).unwrap_or(0.0);
        let limit = |k: &str| raw.get("limit").and_then(|l| l.get(k));
        let mut m = obj(vec![
            ("id", Value::from(id.as_str())),
            ("name", Value::from(to_model_name(raw.get("name"), id))),
            ("api", Value::from("anthropic-messages")),
            ("provider", Value::from("anthropic")),
            ("baseUrl", Value::from(base_url)),
            ("reasoning", Value::Bool(raw.get("reasoning") == Some(&Value::Bool(true)))),
            ("input", if input_has_image { serde_json::json!(["text", "image"]) } else { serde_json::json!(["text"]) }),
            ("cost", cost_obj(cost("input"), cost("output"), cost("cache_read"), cost("cache_write"))),
            ("contextWindow", num(to_positive(limit("context"), UNK_CONTEXT_WINDOW))),
            ("maxTokens", num(to_positive(limit("output"), UNK_MAX_TOKENS))),
        ]);
        if forced_tool_choice_incapable(id) {
            m.insert("compat".into(), serde_json::json!({"toolChoiceSupport": "auto"}));
        }
        out.push(m);
    }
    out.sort_by(|l, r| locale_compare(st(l, "id"), st(r, "id")));
    out
}

// ---------------------------------------------------------------------------
// `/models` 조회(fetchOpenAICompatibleModels)
// ---------------------------------------------------------------------------

pub(crate) type Entry = Map<String, Value>;

/// 원본 `extractModelEntriesFromNode`: 배열이면 id가 비지 않은 문자열이고 `name`이 문자열·null·없음인 항목만,
/// 객체이면 `data`·`models`·`result`·`items`를 차례로 풀어 처음 성공하는 것.
pub(crate) fn extract_entries(node: &Value) -> Option<Vec<Entry>> {
    match node {
        Value::Array(items) => Some(
            items
                .iter()
                .filter_map(|e| {
                    let m = e.as_object()?;
                    let id_ok = m.get("id").and_then(Value::as_str).is_some_and(|s| !s.is_empty());
                    let name_ok = matches!(m.get("name"), None | Some(Value::Null | Value::String(_)));
                    (id_ok && name_ok).then(|| m.clone())
                })
                .collect(),
        ),
        Value::Object(m) => {
            for key in ["data", "models", "result", "items"] {
                if let Some(c) = m.get(key)
                    && let Some(nested) = extract_entries(c)
                {
                    return Some(nested);
                }
            }
            None
        }
        _ => None,
    }
}

/// 원본 `firstPositiveModelNumber`(안전한 양의 정수만).
pub(crate) fn first_positive_int(fallback: f64, candidates: &[Option<&Value>]) -> f64 {
    for c in candidates.iter().flatten() {
        if let Some(v) = to_number(c)
            && v.fract() == 0.0
            && v > 0.0
            && v <= 9_007_199_254_740_991.0
        {
            return v;
        }
    }
    fallback
}

fn normalize_base_url(base_url: &str) -> String {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    match reqwest::Url::parse(trimmed) {
        Ok(mut u) => {
            let p = u.path().trim_end_matches('/').to_string();
            u.set_path(&p);
            u.to_string()
        }
        Err(_) => trimmed.strip_suffix('/').unwrap_or(trimmed).to_string(),
    }
}

fn build_models_url(base_url: &str) -> String {
    match reqwest::Url::parse(base_url) {
        Ok(mut u) => {
            let p = format!("{}/models", u.path().trim_end_matches('/'));
            u.set_path(&p);
            u.to_string()
        }
        Err(_) => format!("{base_url}/models"),
    }
}

pub type MapModel<'a> = &'a dyn Fn(&Entry, ModelObj) -> Option<ModelObj>;
/// 원본 `filterModel(entry, model)`: 응답 항목과 변환한 모델을 함께 본다.
pub type FilterModel<'a> = &'a dyn Fn(&Entry, &ModelObj) -> bool;

pub struct FetchOpts<'a> {
    pub api: &'a str,
    pub provider: &'a str,
    pub base_url: &'a str,
    pub api_key: Option<&'a str>,
    pub headers: Vec<(String, String)>,
    pub map_model: Option<MapModel<'a>>,
    pub filter_model: Option<FilterModel<'a>>,
    /// 요청 전체 기한. 루프백 vllm·sglang은 0.5초(원본 `AbortSignal.timeout(500)`), 나머지는 [`MODELS_LIST_TIMEOUT`].
    pub timeout: Duration,
}

/// 원본 `fetchOpenAICompatibleModels`: 전송·프로토콜 실패는 `None`, 성공했지만 쓸 모델이 없으면 `Some(빈 목록)`.
pub fn fetch_openai_compatible_models(http: &dyn Http, o: &FetchOpts<'_>) -> Option<Vec<ModelObj>> {
    fetch_openai_compatible_models_inner(http, o, false)
}

/// 리다이렉트를 따라가지 않는 [`fetch_openai_compatible_models`](로컬 rapid-mlx·vllm·sglang용).
pub fn fetch_openai_compatible_models_no_redirect(http: &dyn Http, o: &FetchOpts<'_>) -> Option<Vec<ModelObj>> {
    fetch_openai_compatible_models_inner(http, o, true)
}

fn fetch_openai_compatible_models_inner(http: &dyn Http, o: &FetchOpts<'_>, no_redirect: bool) -> Option<Vec<ModelObj>> {
    let base_url = normalize_base_url(o.base_url);
    if base_url.is_empty() {
        return None;
    }
    let mut headers: Vec<(String, String)> = vec![("Accept".into(), "application/json".into())];
    for (k, v) in &o.headers {
        // 객체 전개처럼 같은 이름은 뒤가 앞을 덮는다.
        headers.retain(|(hk, _)| !hk.eq_ignore_ascii_case(k));
        headers.push((k.clone(), v.clone()));
    }
    if let Some(key) = o.api_key.filter(|k| !k.is_empty()) {
        headers.retain(|(hk, _)| !hk.eq_ignore_ascii_case("authorization"));
        headers.push(("Authorization".into(), format!("Bearer {key}")));
    }
    let url = build_models_url(&base_url);
    let resp = if no_redirect {
        http.get_no_redirect(&url, &headers, o.timeout, Some(MAX_MODELS_RESPONSE_BYTES)).ok()?
    } else {
        http.get(&url, &headers, o.timeout, Some(MAX_MODELS_RESPONSE_BYTES)).ok()?
    };
    if !(200..300).contains(&resp.status) {
        return None;
    }
    let payload: Value = serde_json::from_str(&String::from_utf8_lossy(&resp.body)).ok()?;
    let entries = extract_entries(&payload)?;
    let mut deduped: Vec<ModelObj> = Vec::new();
    for entry in entries {
        let Some(id) = entry.get("id").and_then(Value::as_str).filter(|s| catalog::is_safe_model_id(s)) else { continue };
        let ctx = first_positive_int(
            UNK_CONTEXT_WINDOW,
            &[entry.get("max_model_len"), entry.get("context_length"), entry.get("context_window"), entry.get("max_context_length"), entry.get("max_position_embeddings")],
        );
        let max_tokens = first_positive_int(UNK_MAX_TOKENS, &[entry.get("max_tokens"), entry.get("max_output_tokens")]);
        let name = match entry.get("name").and_then(Value::as_str) {
            Some(n) if !n.is_empty() => n.to_string(),
            _ => id.to_string(),
        };
        let defaults = obj(vec![
            ("id", Value::from(id)),
            ("name", Value::from(name)),
            ("api", Value::from(o.api)),
            ("provider", Value::from(o.provider)),
            ("baseUrl", Value::from(base_url.as_str())),
            ("reasoning", Value::Bool(false)),
            ("input", serde_json::json!(["text"])),
            ("cost", cost_obj(0.0, 0.0, 0.0, 0.0)),
            ("contextWindow", num(ctx)),
            ("maxTokens", num(max_tokens)),
        ]);
        let mapped = match o.map_model {
            Some(f) => f(&entry, defaults),
            None => Some(defaults),
        };
        let Some(mapped) = mapped else { continue };
        if !catalog::is_safe_model_id(st(&mapped, "id")) {
            continue;
        }
        if o.filter_model.is_some_and(|f| !f(&entry, &mapped)) {
            continue;
        }
        let id = st(&mapped, "id").to_string();
        if let Some(pos) = deduped.iter().position(|m| st(m, "id") == id) {
            deduped[pos] = mapped;
        } else {
            deduped.push(mapped);
        }
    }
    deduped.sort_by(|l, r| locale_compare(st(l, "id"), st(r, "id")));
    Some(deduped)
}

/// 원본 `mapWithBundledReference`.
pub(crate) fn map_with_bundled_reference(entry: &Entry, defaults: ModelObj, reference: Option<&ModelObj>) -> ModelObj {
    let name = to_model_name(entry.get("name"), reference.map_or_else(|| st(&defaults, "name"), |r| st(r, "name")));
    let Some(reference) = reference else {
        let mut d = defaults;
        d.insert("name".into(), Value::from(name));
        return d;
    };
    let mut m = reference.clone();
    m.insert("id".into(), defaults.get("id").cloned().unwrap_or(Value::Null));
    m.insert("name".into(), Value::from(name));
    m.insert("baseUrl".into(), defaults.get("baseUrl").cloned().unwrap_or(Value::Null));
    m.insert("contextWindow".into(), num(to_positive(entry.get("context_length"), nf(reference, "contextWindow"))));
    m.insert("maxTokens".into(), num(to_positive(entry.get("max_completion_tokens"), nf(reference, "maxTokens"))));
    m
}

pub(crate) fn reference_map(provider: &str) -> HashMap<String, ModelObj> {
    bundled_models(provider).into_iter().map(|m| (st(&m, "id").to_string(), m)).collect()
}

/// 원본 `isLikelyOpenAIResponsesModelId`.
fn is_likely_openai_responses_model_id(id: &str, references: &HashMap<String, ModelObj>) -> bool {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return false;
    }
    if references.contains_key(trimmed) {
        return true;
    }
    let n = trimmed.to_lowercase();
    const NON: [&str; 8] = ["text-embedding", "whisper-", "tts-", "omni-moderation", "omni-transcribe", "omni-speech", "gpt-image-", "gpt-realtime"];
    if NON.iter().any(|p| n.starts_with(p)) || n.contains("embedding") {
        return false;
    }
    n.starts_with("gpt-") || n.starts_with("o1") || n.starts_with("o3") || n.starts_with("o4") || n.starts_with("chatgpt")
}

/// 원본 `buildAnthropicDiscoveryHeaders`.
pub(crate) fn anthropic_discovery_headers(api_key: &str) -> Vec<(String, String)> {
    let mut h = vec![("anthropic-version".to_string(), "2023-06-01".to_string()), ("anthropic-dangerous-direct-browser-access".to_string(), "true".to_string())];
    if api_key.contains("sk-ant-oat") {
        h.push(("anthropic-beta".into(), ANTHROPIC_OAUTH_BETA.into()));
        h.push(("Authorization".into(), format!("Bearer {api_key}")));
    } else {
        h.push(("x-api-key".into(), api_key.to_string()));
    }
    h
}

/// 원본 `buildAnthropicReferenceMap`: models.dev 변환 결과 위에 번들 모델(도구 선택 호환 보정 포함)을 덮는다.
fn anthropic_reference_map(models_dev: &[ModelObj]) -> HashMap<String, ModelObj> {
    let mut merged: HashMap<String, ModelObj> = models_dev.iter().map(|m| (st(m, "id").to_string(), m.clone())).collect();
    for m in bundled_models("anthropic") {
        if st(&m, "api") != "anthropic-messages" {
            continue;
        }
        let mut c = m.get("compat").and_then(Value::as_object).cloned().unwrap_or_default();
        if forced_tool_choice_incapable(st(&m, "id")) {
            c.insert("toolChoiceSupport".into(), Value::from("auto"));
        }
        let mut with = m.clone();
        with.insert("compat".into(), Value::Object(c));
        merged.insert(st(&m, "id").to_string(), with);
    }
    merged
}

/// 일반 Claude 출시 id(제품 변형 접미 없음, 선택적 YYYYMMDD 날짜만 허용).
fn is_plain_claude_model_id(id: &str) -> bool {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"^claude-(?:opus|sonnet|fable|haiku)-\d{1,2}(?:[.-]\d{1,2}){0,2}(?:-\d{8})?$").expect("정규식"))
        .is_match(id)
}

/// 원본 `findAnthropicFamilyReference`(`6c860c7331`): 번들·models.dev에 아직 없는 Claude 모델에 같은 계열의
/// 발견 버전 이하 최신 형제 모델 메타데이터를 빌려 준다(`thinking`·`longContextPricing` 제거, `toolChoiceSupport`는 발견 id로 재계산).
pub fn find_anthropic_family_reference(model_id: &str, references: &HashMap<String, ModelObj>) -> Option<ModelObj> {
    if !is_plain_claude_model_id(model_id) {
        return None;
    }
    let (kind, version) = gjc_ai::model_family::get_anthropic_model_family(model_id)?;
    let mut best: Option<(&ModelObj, [u32; 3], &str)> = None;
    for candidate in references.values() {
        let cand_id = st(candidate, "id");
        if !is_plain_claude_model_id(cand_id) {
            continue;
        }
        if candidate.get("reasoning") != Some(&Value::Bool(true)) {
            continue;
        }
        let Some((cand_kind, cand_ver)) = gjc_ai::model_family::get_anthropic_model_family(cand_id) else {
            continue;
        };
        if cand_kind != kind || cand_ver > version {
            continue;
        }
        let take = match best {
            None => true,
            Some((_, best_ver, best_id)) => {
                cand_ver > best_ver
                    || (cand_ver == best_ver && (cand_id.len() < best_id.len() || (cand_id.len() == best_id.len() && cand_id < best_id)))
            }
        };
        if take {
            best = Some((candidate, cand_ver, cand_id));
        }
    }
    let (chosen, _, _) = best?;
    let mut capabilities = chosen.clone();
    capabilities.shift_remove("thinking");
    capabilities.shift_remove("longContextPricing");
    let mut own_compat = capabilities.get("compat").and_then(Value::as_object).cloned().unwrap_or_default();
    own_compat.shift_remove("toolChoiceSupport");
    if forced_tool_choice_incapable(model_id) {
        own_compat.insert("toolChoiceSupport".into(), Value::from("auto"));
    }
    if own_compat.is_empty() {
        capabilities.shift_remove("compat");
    } else {
        capabilities.insert("compat".into(), Value::Object(own_compat));
    }
    Some(capabilities)
}

/// 경로 끝 `/`만 떼고 서명 쿼리(`?`/`#`)는 유지한다(원본 `normalizeAnthropicBaseUrl`).
fn normalize_anthropic_base_url(base_url: Option<&str>, fallback: &str) -> String {
    let Some(value) = base_url.map(str::trim).filter(|s| !s.is_empty()) else {
        return fallback.to_string();
    };
    let split = value.find(['?', '#']).unwrap_or(value.len());
    let (path, suffix) = value.split_at(split);
    format!("{}{suffix}", path.trim_end_matches('/'))
}

/// Anthropic 전송 origin에 `/v1`을 붙여 `/v1/models` 발견 주소를 만든다(원본 `toAnthropicDiscoveryBaseUrl`).
fn to_anthropic_discovery_base_url(base_url: &str) -> String {
    if let Ok(mut parsed) = reqwest::Url::parse(base_url) {
        let pathname = parsed.path().trim_end_matches('/').to_string();
        if !pathname.ends_with("/v1") {
            parsed.set_path(&format!("{pathname}/v1"));
        } else {
            parsed.set_path(&pathname);
        }
        return parsed.to_string();
    }
    if base_url.ends_with("/v1") { base_url.to_string() } else { format!("{base_url}/v1") }
}

// ---------------------------------------------------------------------------
// 공급자 옵션
// ---------------------------------------------------------------------------

/// 이 구현이 모델 관리자를 거쳐 새로 고치는 공급자인가.
pub fn is_refresh_provider(provider: &str) -> bool {
    simple_default_base(provider).is_some()
        || matches!(provider, "anthropic" | "openai" | "glm-zcode" | "openai-codex" | "vllm" | "sglang" | "rapid-mlx" | "opencodex" | "firepass" | "zai" | "jetbrains-junie" | "devin" | "agy")
        || crate::descriptor_routers::PROVIDERS.contains(&provider)
        || crate::descriptor_vendors::PROVIDERS.contains(&provider)
        || crate::descriptor_special::PROVIDERS.contains(&provider)
}

/// `createSimpleOpenAICompletionsOptions`를 쓰는 공급자의 기본 주소.
fn simple_default_base(provider: &str) -> Option<&'static str> {
    Some(match provider {
        "groq" => "https://api.groq.com/openai/v1",
        "cerebras" => "https://api.cerebras.ai/v1",
        "huggingface" => "https://router.huggingface.co/v1",
        "nvidia" => "https://integrate.api.nvidia.com/v1",
        "xai" => "https://api.x.ai/v1",
        "deepseek" => "https://api.deepseek.com",
        "deepinfra" => "https://api.deepinfra.com/v1/openai",
        "fugu" => "https://api.sakana.ai/v1",
        "mistral" => "https://api.mistral.ai/v1",
        "mara" => "https://api.cloud.mara.com/v1",
        "together" => "https://api.together.xyz/v1",
        "qwen-portal" => "https://portal.qwen.ai/v1",
        "qianfan" => "https://qianfan.baidubce.com/v2",
        _ => return None,
    })
}

/// 모델 관리자 옵션(원본 `ModelManagerOptions` 중 쓰는 것).
pub struct ManagerOptions<'a> {
    pub provider_id: String,
    pub static_models: Vec<Value>,
    /// models.dev 변환 결과(`map(payload)`). 조회·변환이 실패하면 `None`.
    pub models_dev: Option<Box<dyn Fn() -> Option<Vec<ModelObj>> + Send + Sync + 'a>>,
    /// 동적 조회. 실패하면 `None`.
    pub fetch_dynamic: Option<Box<dyn Fn() -> Option<Vec<ModelObj>> + Send + Sync + 'a>>,
    pub cache_db_path: PathBuf,
    pub cache_dynamic_model_provenance: Option<String>,
    pub discovery_user_agent: Option<String>,
    pub now: Box<dyn Fn() -> i64 + Send + Sync + 'a>,
    pub cache_ttl_ms: i64,
}

/// 원본 `ModelResolutionResult`.
pub struct Resolution {
    pub models: Vec<ModelObj>,
    pub stale: bool,
    pub cache_fresh: bool,
    pub cache_authoritative: bool,
    pub fetched: bool,
    pub dynamic_model_ids: Option<Vec<String>>,
}

/// 모델 목록 조회기(원본의 `fetchDynamicModels`/`fetchModelsDev` 꼴).
pub type ModelFetcher<'a> = Box<dyn Fn() -> Option<Vec<ModelObj>> + Send + Sync + 'a>;

/// 원본 `anthropicModelManagerOptions`.
pub fn anthropic_options<'a>(http: Arc<dyn Http>, models_dev: &'a ModelsDev, api_key: Option<String>, base_url: Option<String>) -> (Option<ModelFetcher<'a>>, Option<ModelFetcher<'a>>) {
    let base = normalize_anthropic_base_url(base_url.as_deref(), ANTHROPIC_BASE_URL);
    let discovery_base = to_anthropic_discovery_base_url(&base);
    let base_a = base.clone();
    let dev: Box<dyn Fn() -> Option<Vec<ModelObj>> + Send + Sync + 'a> = Box::new(move || models_dev.fetch().ok().map(|p| map_anthropic_models_dev(&p, &base_a)));
    let dynamic: Option<Box<dyn Fn() -> Option<Vec<ModelObj>> + Send + Sync + 'a>> = api_key.filter(|k| !k.is_empty()).map(|key| {
        let f: Box<dyn Fn() -> Option<Vec<ModelObj>> + Send + Sync + 'a> = Box::new(move || {
            let dev_models = models_dev.fetch().map(|p| map_anthropic_models_dev(&p, &base)).unwrap_or_default();
            let references = anthropic_reference_map(&dev_models);
            let base_c = base.clone();
            let map = move |entry: &Entry, defaults: ModelObj| -> Option<ModelObj> {
                let discovered = entry.get("display_name").and_then(Value::as_str).map_or_else(|| st(&defaults, "name").to_string(), str::to_string);
                let id = st(&defaults, "id").to_string();
                let reference = references.get(&id).cloned().or_else(|| find_anthropic_family_reference(&id, &references));
                let Some(mut m) = reference else {
                    let mut d = defaults;
                    d.insert("name".into(), Value::from(discovered));
                    d.insert("baseUrl".into(), Value::from(base_c.as_str()));
                    return Some(d);
                };
                m.insert("id".into(), defaults.get("id").cloned().unwrap_or(Value::Null));
                m.insert("name".into(), Value::from(discovered));
                m.insert("api".into(), Value::from("anthropic-messages"));
                m.insert("provider".into(), Value::from("anthropic"));
                m.insert("baseUrl".into(), Value::from(base_c.as_str()));
                Some(m)
            };
            fetch_openai_compatible_models(
                http.as_ref(),
                &FetchOpts { api: "anthropic-messages", provider: "anthropic", base_url: &discovery_base, api_key: None, headers: anthropic_discovery_headers(&key), map_model: Some(&map), filter_model: None, timeout: MODELS_LIST_TIMEOUT },
            )
        });
        f
    });
    (Some(dev), dynamic)
}

/// 모델 걸러내기 술어.
type ModelFilter = Box<dyn Fn(&Entry, &ModelObj) -> bool>;

/// 원본 `openaiModelManagerOptions`/`createSimpleOpenAICompletionsOptions`의 동적 조회기.
pub fn openai_style_fetcher<'a>(http: Arc<dyn Http>, provider: &str, api_key: String, base_url: String) -> Box<dyn Fn() -> Option<Vec<ModelObj>> + Send + Sync + 'a> {
    let provider = provider.to_string();
    Box::new(move || {
        let references = reference_map(&provider);
        let (api, filter): (&str, Option<ModelFilter>) = if provider == "openai" {
            let refs = references.clone();
            ("openai-responses", Some(Box::new(move |_: &Entry, m: &ModelObj| is_likely_openai_responses_model_id(st(m, "id"), &refs))))
        } else {
            ("openai-completions", None)
        };
        let map = |entry: &Entry, defaults: ModelObj| -> Option<ModelObj> {
            let reference = references.get(st(&defaults, "id"));
            Some(map_with_bundled_reference(entry, defaults, reference))
        };
        let filter_ref = filter.as_deref();
        fetch_openai_compatible_models(
            http.as_ref(),
            &FetchOpts { api, provider: &provider, base_url: &base_url, api_key: Some(&api_key), headers: Vec::new(), map_model: Some(&map), filter_model: filter_ref, timeout: MODELS_LIST_TIMEOUT },
        )
    })
}

/// 원본 `glmZcodeModelManagerOptions`(`provider-models/special.ts:131`)의 동적 조회기. 주소는 디스커버리 설정과 무관하게
/// `resolveGlmZcodeAnthropicBaseUrl`로 고정하고, 기준 모델은 `glm-zcode` 번들 뒤에 같은 계열 `zai` 번들을 찾는다.
pub fn glm_zcode_fetcher<'a>(http: Arc<dyn Http>, api_key: String) -> ModelFetcher<'a> {
    Box::new(move || {
        let base = gjc_ai::zcode::resolve_base_url();
        let list_base = if base.ends_with("/v1") { base.clone() } else { format!("{base}/v1") };
        let provider_refs = reference_map("glm-zcode");
        let family_refs = reference_map("zai");
        let mut headers = gjc_ai::zcode::source_headers();
        headers.push(("anthropic-version".into(), "2023-06-01".into()));
        headers.push(("anthropic-dangerous-direct-browser-access".into(), "true".into()));
        let map = |entry: &Entry, defaults: ModelObj| -> Option<ModelObj> {
            // 원격 이름은 공급자가 정한 글이라 제어열을 지우고 공백을 하나로, 200자까지만 쓴다.
            let remote = match entry.get("name").and_then(Value::as_str) {
                Some(n) if !n.is_empty() => {
                    let cleaned = crate::model_json::sanitize_text(n).split_whitespace().collect::<Vec<_>>().join(" ");
                    cleaned.encode_utf16().take(200).collect::<Vec<u16>>()
                }
                _ => Vec::new(),
            };
            let remote = String::from_utf16_lossy(&remote);
            let id = st(&defaults, "id").to_string();
            let Some(reference) = provider_refs.get(&id).or_else(|| family_refs.get(&id)) else {
                let mut d = defaults;
                let name = if remote.is_empty() { id } else { remote };
                d.insert("name".into(), Value::from(name));
                return Some(d);
            };
            let mut m = reference.clone();
            m.insert("id".into(), Value::from(id));
            m.insert("provider".into(), Value::from("glm-zcode"));
            let name = if remote.is_empty() { st(reference, "name").to_string() } else { remote };
            m.insert("name".into(), Value::from(name));
            m.insert("baseUrl".into(), Value::from(base.as_str()));
            let ctx = if nf(&defaults, "contextWindow") == UNK_CONTEXT_WINDOW { nf(reference, "contextWindow") } else { nf(&defaults, "contextWindow") };
            let max = if nf(&defaults, "maxTokens") == UNK_MAX_TOKENS { nf(reference, "maxTokens") } else { nf(&defaults, "maxTokens") };
            m.insert("contextWindow".into(), num(ctx));
            m.insert("maxTokens".into(), num(max));
            Some(m)
        };
        fetch_openai_compatible_models(
            http.as_ref(),
            &FetchOpts { api: "anthropic-messages", provider: "glm-zcode", base_url: &list_base, api_key: Some(&api_key), headers, map_model: Some(&map), filter_model: None, timeout: MODELS_LIST_TIMEOUT },
        )
    })
}

const CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api";
const CODEX_DEFAULT_CLIENT_VERSION: &str = "0.99.0";
const CODEX_NPM_LATEST_URL: &str = "https://registry.npmjs.org/@openai%2Fcodex/latest";
const CODEX_DEFAULT_MAX_TOKENS: f64 = 128_000.0;

/// 원본 `normalizeClientVersion`: `숫자.숫자.숫자`만 받는다.
fn codex_client_version(value: Option<&Value>) -> Option<String> {
    let trimmed = value?.as_str()?.trim();
    let parts: Vec<&str> = trimmed.split('.').collect();
    (parts.len() == 3 && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))).then(|| trimmed.to_string())
}

/// 원본 `fetchCodexModels`(`utils/discovery/codex.ts`): npm에서 최신 `@openai/codex` 판을 얻어 `client_version`으로 붙이고
/// `/codex/models` → `/models` 순서로 조회한다. 어느 경로도 읽지 못하면 `None`이다.
/// 원본 `vllmModelManagerOptions`·`sglangModelManagerOptions`(`openai-compat.ts:1922`·`1966`): 두 공급자 모두 자격 없이도 찾는다.
/// 루프백 주소면 0.5초 안에 끝내고 리다이렉트를 따라가지 않으며, Rapid-MLX 고유 필드를 가진 응답은 거른다(#7882).
pub fn local_openai_fetcher<'a>(http: Arc<dyn Http>, provider: &'static str, api_key: Option<String>, base_url: String) -> ModelFetcher<'a> {
    Box::new(move || {
        let references = reference_map(provider);
        let loopback = gjc_ai::loopback_transport::is_direct_loopback_endpoint_url(&base_url);
        let map = |entry: &Entry, defaults: ModelObj| -> Option<ModelObj> {
            let reference = references.get(st(&defaults, "id"));
            let mut model = map_with_bundled_reference(entry, defaults, reference);
            if let Some(ctx) = entry.get("max_model_len").and_then(to_number).filter(|n| *n > 0.0 && n.fract() == 0.0 && *n <= 9_007_199_254_740_991.0) {
                model.insert("contextWindow".into(), num(ctx));
            }
            Some(model)
        };
        let filter = |entry: &Entry, _model: &ModelObj| !(loopback && gjc_ai::model_family::is_rapid_mlx_catalog_record(entry));
        fetch_openai_compatible_models_no_redirect(
            http.as_ref(),
            &FetchOpts {
                api: "openai-completions",
                provider,
                base_url: &base_url,
                api_key: api_key.as_deref(),
                headers: Vec::new(),
                map_model: Some(&map),
                filter_model: Some(&filter),
                timeout: if loopback { Duration::from_millis(500) } else { MODELS_LIST_TIMEOUT },
            },
        )
    })
}

/// 원본 `rapidMlxModelManagerOptions`(#7882): 루프백 전용 500ms 기한 + 리다이렉트 금지 + 프록시 우회 직접 소켓.
pub fn rapid_mlx_fetcher<'a>(http: Arc<dyn Http>, api_key: Option<String>, base_url: Option<String>) -> ModelFetcher<'a> {
    let base = crate::discovery::loopback_base_url(
        base_url.or_else(|| gjc_core::startup_env::credential_var("RAPID_MLX_BASE_URL")),
        "http://localhost:8000/v1",
    );
    Box::new(move || {
        fetch_openai_compatible_models_no_redirect(
            http.as_ref(),
            &FetchOpts {
                api: "openai-completions",
                provider: "rapid-mlx",
                base_url: &base,
                api_key: api_key.as_deref(),
                headers: Vec::new(),
                map_model: None,
                filter_model: None,
                timeout: Duration::from_millis(500),
            },
        )
    })
}

/// 원본 `agyModelManagerOptions`(#8171): `gjc_ai::antigravity_acp::fetch_antigravity_acp_models`로 모델을 발견한다.
fn fetch_agy_acp_models() -> Option<Vec<ModelObj>> {
    let models = std::thread::scope(|s| {
        s.spawn(|| {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
            rt.block_on(gjc_ai::antigravity_acp::fetch_antigravity_acp_models(None, &[], None))
        })
        .join()
        .ok()
        .flatten()
    })?;
    Some(
        models
            .into_iter()
            .map(|m| {
                let mut pairs = vec![
                    ("id", Value::from(m.id)),
                    ("name", Value::from(m.name)),
                    ("api", Value::from(m.api.as_str())),
                    ("provider", Value::from(m.provider)),
                    ("baseUrl", Value::from(m.base_url)),
                    ("reasoning", Value::Bool(m.reasoning)),
                    ("input", Value::Array(m.input.into_iter().map(Value::from).collect())),
                    ("cost", cost_obj(m.cost.input, m.cost.output, m.cost.cache_read, m.cost.cache_write)),
                    ("contextWindow", num(m.context_window as f64)),
                    ("maxTokens", num(m.max_tokens as f64)),
                ];
                if let Some(t) = m.thinking {
                    let mut tobj = Map::new();
                    if let Some(mode) = t.mode {
                        tobj.insert("mode".into(), Value::from(mode));
                    }
                    if let (Some(first), Some(last)) = (t.levels.first(), t.levels.last()) {
                        tobj.insert("minLevel".into(), Value::from(first.as_str()));
                        tobj.insert("maxLevel".into(), Value::from(last.as_str()));
                        tobj.insert("levels".into(), Value::Array(t.levels.into_iter().map(Value::from).collect()));
                    }
                    if let Some(d) = t.default_level {
                        tobj.insert("defaultLevel".into(), Value::from(d));
                    }
                    pairs.push(("thinking", Value::Object(tobj)));
                }
                obj(pairs)
            })
            .collect(),
    )
}

/// 원본 `OPENCODEX_DEFAULT_PORT`·`OPENCODEX_PROBE_TIMEOUT_MS`·`OPENCODEX_MODEL_CACHE_TTL_MS`.
const OPENCODEX_DEFAULT_PORT: u16 = 10100;
const OPENCODEX_PROBE_TIMEOUT: Duration = Duration::from_millis(750);
pub const OPENCODEX_MODEL_CACHE_TTL_MS: i64 = 5 * 60 * 1000;

/// 원본 `normalizeEndpoint`: 루프백(IPv4 `127.*`·`::1`)과 1~65535 포트만 받는다.
fn opencodex_endpoint(hostname: &str, port: f64) -> Option<(String, u16)> {
    if port.fract() != 0.0 || !(1.0..=65535.0).contains(&port) {
        return None;
    }
    let host = hostname.trim().to_lowercase();
    let loopback = host.parse::<std::net::Ipv4Addr>().is_ok_and(|_| host.starts_with("127.")) || host == "::1";
    if !loopback {
        return None;
    }
    let shown = if host.contains(':') { format!("[{host}]") } else { host };
    Some((format!("http://{shown}:{}", port as u16), port as u16))
}

/// 원본 `readRuntimeEndpoint`: `$OPENCODEX_HOME`(없으면 `~/.opencodex`)의 `runtime-port.json`.
fn opencodex_runtime_endpoint(env: &dyn Fn(&str) -> Option<String>) -> Option<(String, u16)> {
    let home = env("OPENCODEX_HOME").map(|h| h.trim().to_string()).filter(|h| !h.is_empty()).map(PathBuf::from).or_else(|| env("HOME").map(|h| PathBuf::from(h).join(".opencodex")))?;
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(home.join("runtime-port.json")).ok()?).ok()?;
    let hostname = raw.get("hostname").and_then(Value::as_str).or_else(|| raw.get("host").and_then(Value::as_str)).unwrap_or("127.0.0.1");
    let port = match raw.get("port") {
        Some(Value::Number(n)) => n.as_f64()?,
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(f64::NAN),
        _ => f64::NAN,
    };
    opencodex_endpoint(hostname, port)
}

/// 750ms 기한의 JSON GET(원본 `fetchJson`). 2xx가 아니면 `None`.
fn opencodex_json(http: &dyn Http, url: &str) -> Option<Value> {
    let resp = http.get(url, &[("Accept".into(), "application/json".into())], OPENCODEX_PROBE_TIMEOUT, Some(MAX_MODELS_RESPONSE_BYTES)).ok()?;
    if !(200..300).contains(&resp.status) {
        return None;
    }
    serde_json::from_slice(&resp.body).ok()
}

/// 원본 `resolveOpenCodexEndpoint`: 런타임 포트 파일의 주소, 이어서 `127.0.0.1:10100`을 `/healthz`로 신원 확인한다.
pub fn resolve_opencodex_endpoint(http: &dyn Http, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let mut candidates: Vec<(String, u16)> = opencodex_runtime_endpoint(env).into_iter().collect();
    if let Some(fallback) = opencodex_endpoint("127.0.0.1", f64::from(OPENCODEX_DEFAULT_PORT))
        && !candidates.contains(&fallback)
    {
        candidates.push(fallback);
    }
    candidates.into_iter().find_map(|(base, port)| {
        let health = opencodex_json(http, &format!("{base}/healthz"))?;
        let h = health.as_object()?;
        let identity = (h.get("ok") == Some(&Value::Bool(true)) && h.get("version").and_then(Value::as_str) == Some("opencodex"))
            || (h.get("status").and_then(Value::as_str) == Some("ok") && h.get("service").and_then(Value::as_str) == Some("opencodex"));
        // 원본 `healthPort`는 `new URL(...).port`라 http 기본 포트 80은 0이 된다.
        let expected = if port == 80 { 0.0 } else { f64::from(port) };
        (identity && h.get("port").and_then(Value::as_f64) == Some(expected)).then_some(base)
    })
}

/// 원본 `fetchOpenCodexModels`: 신원을 확인한 로컬 opencodex 허브의 `/v1/models`를 `opencodex/<id>` 모델로 바꾼다(요청에는
/// 원래 id를 `wireModelId`로 싣는다). 허브가 없거나 쓸 모델이 없으면 `None`.
pub fn fetch_opencodex_models(http: &dyn Http, env: &dyn Fn(&str) -> Option<String>) -> Option<Vec<ModelObj>> {
    let base = resolve_opencodex_endpoint(http, env)?;
    let payload = opencodex_json(http, &format!("{base}/v1/models"))?;
    let rows = match &payload {
        Value::Array(a) => a.clone(),
        Value::Object(o) => o.get("data").and_then(Value::as_array).or_else(|| o.get("models").and_then(Value::as_array)).cloned().unwrap_or_default(),
        _ => Vec::new(),
    };
    let positive = |v: Option<&Value>, fallback: f64| v.and_then(Value::as_f64).filter(|f| f.is_finite() && *f > 0.0).unwrap_or(fallback);
    let models: Vec<ModelObj> = rows
        .iter()
        .filter_map(|row| {
            let row = row.as_object()?;
            let raw = match (row.get("id"), row.get("model")) {
                (Some(Value::String(s)), _) => s.trim(),
                (_, Some(Value::String(s))) => s.trim(),
                _ => "",
            };
            if raw.is_empty() || raw.contains('\n') {
                return None;
            }
            let caps = row.get("capabilities").and_then(Value::as_object);
            // 원본 `a ?? b`: null·없음이면 뒤를 본다.
            let coalesce = |k: &str, ck: &str| row.get(k).filter(|v| !v.is_null()).or_else(|| caps.and_then(|c| c.get(ck)).filter(|v| !v.is_null()));
            let modalities = coalesce("input", "input_modalities");
            let input = match modalities.and_then(Value::as_array) {
                Some(a) if a.iter().all(|v| v == "text" || v == "image") => Value::Array(a.clone()),
                _ => serde_json::json!(["text"]),
            };
            let reasoning = coalesce("reasoning", "supports_reasoning") != Some(&Value::Bool(false));
            let name = row.get("displayName").and_then(Value::as_str).or_else(|| row.get("name").and_then(Value::as_str)).unwrap_or(raw);
            let compat = if reasoning { serde_json::json!({"supportsServiceTier": true, "supportsReasoningEffort": true}) } else { serde_json::json!({"supportsServiceTier": true}) };
            Some(obj(vec![
                ("id", Value::from(format!("opencodex/{raw}"))),
                ("wireModelId", Value::from(raw)),
                ("name", Value::from(name)),
                ("api", Value::from("openai-responses")),
                ("provider", Value::from("opencodex")),
                ("baseUrl", Value::from(format!("{base}/v1"))),
                ("compat", compat),
                ("reasoning", Value::Bool(reasoning)),
                ("input", input),
                ("cost", cost_obj(0.0, 0.0, 0.0, 0.0)),
                ("contextWindow", num(positive(coalesce("contextWindow", "context_length"), 128_000.0))),
                ("maxTokens", num(positive(row.get("maxTokens"), 16_384.0))),
            ]))
        })
        .collect();
    (!models.is_empty()).then_some(models)
}

/// 원본 `fetchDevinAcpModels`(`providers/devin-acp.ts:1065`): `$GJC_DEVIN_CLI_PATH`(없으면 `devin`)를 `acp`로 띄워 ACP 세션의
/// 모델 목록을 받는다. 띄울 수 없으면 찾은 모델이 없다(`null`).
/// 미구현: ACP 모델 목록 교환과 `devin-acp` 전송. CLI가 떠도 바로 끝내고 `None`이다.
fn fetch_devin_acp_models() -> Option<Vec<ModelObj>> {
    let cli = std::env::var("GJC_DEVIN_CLI_PATH").ok().map(|v| v.trim().to_string()).unwrap_or_else(|| "devin".to_string());
    let mut child = std::process::Command::new(cli)
        .arg("acp")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let _ = child.kill();
    let _ = child.wait();
    None
}

pub fn fetch_codex_models(http: &dyn Http, access_token: &str, account_id: Option<&str>) -> Option<Vec<ModelObj>> {
    let version = http
        .get(CODEX_NPM_LATEST_URL, &[("Accept".into(), "application/json".into())], MODELS_LIST_TIMEOUT, None)
        .ok()
        .filter(|r| (200..300).contains(&r.status))
        .and_then(|r| serde_json::from_slice::<Value>(&r.body).ok())
        .and_then(|v| codex_client_version(v.get("version")))
        .unwrap_or_else(|| CODEX_DEFAULT_CLIENT_VERSION.to_string());
    let mut headers: Vec<(String, String)> = vec![("Authorization".into(), format!("Bearer {access_token}"))];
    if let Some(account) = account_id.filter(|a| !a.trim().is_empty()) {
        headers.push(("chatgpt-account-id".into(), account.to_string()));
    }
    headers.push(("OpenAI-Beta".into(), "responses=experimental".into()));
    headers.push(("originator".into(), "codex_cli_rs".into()));
    headers.push(("accept".into(), "application/json".into()));
    for path in ["/codex/models", "/models"] {
        let url = match reqwest::Url::parse(&format!("{CODEX_BASE_URL}{path}")) {
            Ok(mut u) => {
                u.query_pairs_mut().append_pair("client_version", &version);
                u.to_string()
            }
            Err(_) => continue,
        };
        let Ok(resp) = http.get(&url, &headers, MODELS_LIST_TIMEOUT, None) else { continue };
        if !(200..300).contains(&resp.status) {
            continue;
        }
        let Ok(payload) = serde_json::from_slice::<Value>(&resp.body) else { continue };
        if let Some(models) = normalize_codex_models(&payload) {
            return Some(models);
        }
    }
    None
}

/// 원본 `normalizeCodexModels`: 객체가 아니거나 `models`·`data`가 배열이 아니면 실패(`None`), 우선순위 → id 순으로 정렬한다.
fn normalize_codex_models(payload: &Value) -> Option<Vec<ModelObj>> {
    let obj = payload.as_object()?;
    let list = |k: &str| -> Result<Option<&Vec<Value>>, ()> {
        match obj.get(k) {
            None => Ok(None),
            Some(Value::Array(a)) => Ok(Some(a)),
            Some(_) => Err(()),
        }
    };
    let (models, data) = (list("models").ok()?, list("data").ok()?);
    let empty = Vec::new();
    let entries = models.or(data).unwrap_or(&empty);
    let mut out: Vec<(f64, ModelObj)> = entries.iter().filter_map(normalize_codex_entry).collect();
    out.sort_by(|(lp, lm), (rp, rm)| lp.partial_cmp(rp).unwrap_or(Ordering::Equal).then_with(|| locale_compare(st(lm, "id"), st(rm, "id"))));
    Some(out.into_iter().map(|(_, m)| m).collect())
}

fn codex_text(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

/// 원본 `normalizeCodexModelEntry`.
fn normalize_codex_entry(entry: &Value) -> Option<(f64, ModelObj)> {
    let e = entry.as_object()?;
    let slug = codex_text(e.get("slug")).or_else(|| codex_text(e.get("id")))?;
    if e.get("supported_in_api").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let name = codex_text(e.get("display_name")).unwrap_or_else(|| slug.clone());
    let context = crate::model_policy::codex_discovery_context(&slug, e.get("context_window"));
    let max_tokens = CODEX_DEFAULT_MAX_TOKENS.min(context);
    let reasoning = {
        let default_level = codex_text(e.get("default_reasoning_level")).map(|s| s.to_lowercase());
        default_level.is_some_and(|l| l != "none")
            || e.get("supported_reasoning_levels").and_then(Value::as_array).is_some_and(|levels| {
                levels.iter().any(|l| l.as_object().and_then(|o| codex_text(o.get("effort"))).is_some_and(|eff| eff.to_lowercase() != "none"))
            })
    };
    let input: Vec<&str> = match e.get("input_modalities").and_then(Value::as_array) {
        None => vec!["text", "image"],
        Some(list) => {
            let has = |want: &str| list.iter().any(|m| codex_text(Some(m)).is_some_and(|s| s.to_lowercase() == want));
            let picked: Vec<&str> = ["text", "image"].into_iter().filter(|m| has(m)).collect();
            if picked.is_empty() { vec!["text", "image"] } else { picked }
        }
    };
    let priority = e.get("priority").and_then(Value::as_f64).filter(|p| p.is_finite());
    let mut fields = vec![
        ("id", Value::from(slug.as_str())),
        ("name", Value::from(name)),
        ("api", Value::from("openai-codex-responses")),
        ("provider", Value::from("openai-codex")),
        ("baseUrl", Value::from(CODEX_BASE_URL)),
        ("reasoning", Value::Bool(reasoning)),
        ("input", serde_json::json!(input)),
        ("cost", cost_obj(0.0, 0.0, 0.0, 0.0)),
        ("contextWindow", num(context)),
        ("maxTokens", num(max_tokens)),
    ];
    if e.get("prefer_websockets").and_then(Value::as_bool) == Some(true) {
        fields.push(("preferWebsockets", Value::Bool(true)));
    }
    if let Some(p) = priority.filter(|p| *p != 9_007_199_254_740_991.0) {
        fields.push(("priority", e.get("priority").cloned().unwrap_or_else(|| num(p))));
    }
    Some((priority.unwrap_or(9_007_199_254_740_991.0), obj(fields)))
}

// ---------------------------------------------------------------------------
// 병합
// ---------------------------------------------------------------------------

/// 원본 `mergeModelSources`: id가 같으면 뒤가 이기되 자리는 처음 나온 곳.
fn merge_model_sources(sources: &[&[ModelObj]]) -> Vec<ModelObj> {
    let non_empty: Vec<&&[ModelObj]> = sources.iter().filter(|s| !s.is_empty()).collect();
    if non_empty.is_empty() {
        return Vec::new();
    }
    if non_empty.len() == 1 {
        return non_empty[0].to_vec();
    }
    let mut merged: Vec<ModelObj> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for src in non_empty {
        for m in src.iter() {
            let id = st(m, "id");
            if id.is_empty() {
                continue;
            }
            match index.get(id) {
                Some(&i) => merged[i] = m.clone(),
                None => {
                    index.insert(id.to_string(), merged.len());
                    merged.push(m.clone());
                }
            }
        }
    }
    merged
}

fn prefer_discovery_cost(discovery: f64, fallback: f64) -> f64 {
    if discovery.is_finite() && discovery > 0.0 { discovery } else { fallback }
}

fn prefer_discovery_limit(discovery: f64, fallback: f64) -> f64 {
    if !discovery.is_finite() || discovery <= 0.0 {
        return fallback;
    }
    if discovery == 4096.0 && fallback > discovery {
        return fallback;
    }
    discovery
}

fn prefer_discovery_name(discovery: &str, fallback: &str, id: &str) -> String {
    let d = discovery.trim();
    if d.is_empty() {
        return fallback.to_string();
    }
    if d == id && fallback != id {
        return fallback.to_string();
    }
    d.to_string()
}

fn supports_image(m: &ModelObj) -> bool {
    m.get("input").and_then(Value::as_array).is_some_and(|a| a.iter().any(|x| x.as_str() == Some("image")))
}

fn cost_of(m: &ModelObj, k: &str) -> f64 {
    m.get("cost").and_then(|c| c.get(k)).and_then(Value::as_f64).unwrap_or(0.0)
}

/// 원본 `mergeDynamicModel`.
fn merge_dynamic_model(existing: &ModelObj, dynamic: &ModelObj) -> ModelObj {
    let image = supports_image(existing) || supports_image(dynamic);
    let opencode_pre_review = ((st(existing, "provider") == "opencode-go" && st(existing, "id") == "muse-spark-1.3-contributor" && st(existing, "api") == "openai-responses")
        || ((st(existing, "provider") == "opencode-go" || st(existing, "provider") == "opencode-zen") && st(existing, "id") == "union-alpha" && st(existing, "api") == "anthropic-messages"))
        && existing.get("reasoning") == Some(&Value::Bool(true))
        && st(dynamic, "api") == "openai-completions"
        && dynamic.get("reasoning") != Some(&Value::Bool(true))
        && nf(dynamic, "contextWindow") == UNK_CONTEXT_WINDOW
        && nf(dynamic, "maxTokens") == UNK_MAX_TOKENS;
    let base_url = if st(existing, "api") == st(dynamic, "api") { dynamic.get("baseUrl").cloned().unwrap_or(Value::Null) } else { existing.get("baseUrl").cloned().unwrap_or(Value::Null) };
    let mut m = existing.clone();
    for (k, v) in dynamic {
        m.insert(k.clone(), v.clone());
    }
    m.insert("api".into(), existing.get("api").cloned().unwrap_or(Value::Null));
    m.insert("baseUrl".into(), base_url);
    m.insert("name".into(), Value::from(sanitize_model_display_name(&prefer_discovery_name(st(dynamic, "name"), st(existing, "name"), st(dynamic, "id")), st(dynamic, "id"))));
    m.insert("reasoning".into(), Value::Bool(existing.get("reasoning") == Some(&Value::Bool(true)) || dynamic.get("reasoning") == Some(&Value::Bool(true))));
    m.insert("input".into(), if image { serde_json::json!(["text", "image"]) } else { serde_json::json!(["text"]) });
    m.insert(
        "cost".into(),
        cost_obj(
            prefer_discovery_cost(cost_of(dynamic, "input"), cost_of(existing, "input")),
            prefer_discovery_cost(cost_of(dynamic, "output"), cost_of(existing, "output")),
            prefer_discovery_cost(cost_of(dynamic, "cacheRead"), cost_of(existing, "cacheRead")),
            prefer_discovery_cost(cost_of(dynamic, "cacheWrite"), cost_of(existing, "cacheWrite")),
        ),
    );
    m.insert("contextWindow".into(), if opencode_pre_review { existing.get("contextWindow").cloned().unwrap_or(Value::Null) } else { num(prefer_discovery_limit(nf(dynamic, "contextWindow"), nf(existing, "contextWindow"))) });
    m.insert("maxTokens".into(), if opencode_pre_review { existing.get("maxTokens").cloned().unwrap_or(Value::Null) } else { num(prefer_discovery_limit(nf(dynamic, "maxTokens"), nf(existing, "maxTokens"))) });
    let headers = match dynamic.get("headers").filter(|h| !h.is_null()) {
        Some(Value::Object(dh)) => {
            let mut h = existing.get("headers").and_then(Value::as_object).cloned().unwrap_or_default();
            for (k, v) in dh {
                h.insert(k.clone(), v.clone());
            }
            Value::Object(h)
        }
        _ => existing.get("headers").cloned().unwrap_or(Value::Null),
    };
    m.insert("headers".into(), headers);
    let pick = |k: &str| dynamic.get(k).filter(|v| !v.is_null()).or_else(|| existing.get(k)).cloned().unwrap_or(Value::Null);
    m.insert("compat".into(), pick("compat"));
    m.insert("contextPromotionTarget".into(), pick("contextPromotionTarget"));
    let merged = enrich_model_thinking(m);
    let mut policy = [merged];
    apply_generated_model_policies(&mut policy);
    let [out] = policy;
    out
}

/// 원본 `mergeDynamicModels`.
fn merge_dynamic_models(base: &[ModelObj], dynamic: &[ModelObj]) -> Vec<ModelObj> {
    if dynamic.is_empty() {
        return base.to_vec();
    }
    if base.is_empty() {
        return dynamic.to_vec();
    }
    let mut merged: Vec<ModelObj> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for m in base {
        let id = st(m, "id").to_string();
        match index.get(&id) {
            Some(&i) => merged[i] = m.clone(),
            None => {
                index.insert(id, merged.len());
                merged.push(m.clone());
            }
        }
    }
    for d in dynamic {
        let id = st(d, "id");
        if id.is_empty() {
            continue;
        }
        match index.get(id) {
            Some(&i) => merged[i] = merge_dynamic_model(&merged[i], d),
            None => {
                index.insert(id.to_string(), merged.len());
                merged.push(d.clone());
            }
        }
    }
    merged
}

fn has_static_transport_drift(static_models: &[ModelObj], cached: &[ModelObj]) -> bool {
    if static_models.is_empty() || cached.is_empty() {
        return false;
    }
    let by_id: HashMap<&str, &ModelObj> = cached.iter().map(|m| (st(m, "id"), m)).collect();
    static_models.iter().any(|s| by_id.get(st(s, "id")).is_some_and(|c| st(c, "api") != st(s, "api")))
}

/// 원본 `cacheRowMatchesBoundDynamicProvenance`.
fn cache_row_matches_bound(cache: Option<&CacheEntry>, expected: Option<&str>) -> bool {
    let Some(c) = cache else { return false };
    let (Some(ids), Some(prov), Some(expected)) = (c.dynamic_model_ids.as_ref(), c.dynamic_model_provenance.as_deref(), expected) else { return false };
    if prov != expected {
        return false;
    }
    let present: std::collections::HashSet<&str> = c.models.iter().filter_map(|m| m.get("id").and_then(Value::as_str)).collect();
    ids.iter().all(|i| present.contains(i.as_str()))
}

fn should_fetch_remote(strategy: Strategy, has_fresh: bool, has_authoritative: bool, cache_age_ms: Option<i64>) -> bool {
    match strategy {
        Strategy::Offline => false,
        Strategy::Online => true,
        Strategy::OnlineIfUncached => {
            if !has_fresh {
                return true;
            }
            if !has_authoritative {
                return cache_age_ms.is_none_or(|a| a >= NON_AUTHORITATIVE_RETRY_MS);
            }
            false
        }
    }
}

fn model_ids(models: &[ModelObj]) -> Vec<String> {
    models.iter().map(|m| st(m, "id").to_string()).collect()
}

/// 원본 `resolveProviderModels`(`resolveProviderModelsUncoalesced`).
pub fn resolve_provider_models(o: &ManagerOptions<'_>, strategy: Strategy) -> Resolution {
    let now = &o.now;
    let ttl = o.cache_ttl_ms;
    let db = o.cache_db_path.as_path();
    let static_models = pass_model_list(&o.static_models);
    let cache = model_cache::read_model_cache(&o.provider_id, ttl, now(), db, o.discovery_user_agent.as_deref());
    let has_fetcher = o.fetch_dynamic.is_some();
    let prov = o.cache_dynamic_model_provenance.as_deref();
    let ids_defined = cache.as_ref().is_some_and(|c| c.dynamic_model_ids.is_some());
    let ids_current = ids_defined && cache.as_ref().and_then(|c| c.dynamic_model_provenance.as_deref()).is_some() && cache.as_ref().and_then(|c| c.dynamic_model_provenance.as_deref()) == prov;
    let requires_bound = has_fetcher && prov.is_some();
    let provenance_mismatch = cache.as_ref().is_some_and(|_| if ids_defined { !ids_current } else { requires_bound });
    let needs_initial_refresh = has_fetcher && prov.is_some_and(|p| !p.starts_with("gajae:non-cacheable-")) && !ids_defined;
    let cache_authoritative = cache.as_ref().is_some_and(|c| c.authoritative);
    let has_authoritative_cache = !has_fetcher || (cache_authoritative && (if !needs_initial_refresh && requires_bound { ids_current } else { !ids_defined || ids_current }));
    let cache_age = cache.as_ref().map(|c| now() - c.updated_at);
    let should_fetch = if (needs_initial_refresh || (provenance_mismatch && ids_defined)) && strategy != Strategy::Offline {
        true
    } else {
        should_fetch_remote(strategy, cache.as_ref().is_some_and(|c| c.fresh), has_authoritative_cache, cache_age)
    };
    let static_fp = fingerprint_static(&static_models);

    // 신선한 권위 캐시와 정적 조각 지문이 같으면 캐시 행이 곧 병합 결과다.
    if let Some(c) = cache.as_ref()
        && !should_fetch
        && c.fresh
        && has_authoritative_cache
        && c.static_fingerprint == static_fp
        && !c.static_fingerprint.is_empty()
    {
        let cached = pass_model_list(&c.models);
        let dyn_ids = if strategy == Strategy::OnlineIfUncached && ids_current { c.dynamic_model_ids.clone() } else { None };
        if !has_static_transport_drift(&static_models, &cached) {
            return Resolution { models: cached, stale: false, cache_fresh: true, cache_authoritative: true, fetched: false, dynamic_model_ids: dyn_ids };
        }
        let repaired = merge_dynamic_models(&static_models, &cached);
        model_cache::write_model_cache(
            db,
            &CacheWrite {
                provider_id: &o.provider_id,
                updated_at: now(),
                models: &repaired,
                authoritative: true,
                static_fingerprint: &static_fp,
                dynamic_model_ids: c.dynamic_model_ids.as_deref(),
                dynamic_model_provenance: c.dynamic_model_provenance.as_deref(),
                discovery_user_agent: o.discovery_user_agent.as_deref(),
            },
        );
        return Resolution { models: repaired, stale: false, cache_fresh: true, cache_authoritative: true, fetched: false, dynamic_model_ids: dyn_ids };
    }

    // models.dev와 동적 목록을 동시에 받는다(원본 `Promise.all`).
    let (fetched_dev, fetched_dynamic) = if should_fetch {
        std::thread::scope(|s| {
            let dev = s.spawn(|| o.models_dev.as_ref().and_then(|f| f()).map(|m| normalize_model_list(&to_values(&m))));
            let dynamic = s.spawn(|| o.fetch_dynamic.as_ref().and_then(|f| f()).map(|m| normalize_model_list(&to_values(&m))));
            (dev.join().ok().flatten(), dynamic.join().ok().flatten())
        })
    } else {
        (None, None)
    };
    let fetched_models_dev_ok = fetched_dev.is_some();
    let models_dev_models = fetched_dev.unwrap_or_default();
    let cache_fresh = cache.as_ref().is_some_and(|c| c.fresh);
    let use_fresh_cache_authoritative = strategy == Strategy::OnlineIfUncached && cache_fresh && has_authoritative_cache;
    let dynamic_ok = fetched_dynamic.is_some();
    let cache_serves_current = !provenance_mismatch || strategy == Strategy::Offline;
    let mut cache_models: Vec<ModelObj> = if dynamic_ok || !cache_serves_current { Vec::new() } else { normalize_model_list(&cache.as_ref().map(|c| c.models.clone()).unwrap_or_default()) };
    let dynamic_models = fetched_dynamic.unwrap_or_default();
    let base = merge_model_sources(&[&static_models, &models_dev_models]);
    let merged_with_cache = merge_dynamic_models(&base, &cache_models);
    let models = apply_final_codex_cap(merge_dynamic_models(&merged_with_cache, &dynamic_models));
    let dynamic_authoritative = !has_fetcher || dynamic_ok || (use_fresh_cache_authoritative && cache_serves_current);
    if should_fetch {
        if dynamic_ok {
            let snapshot = apply_final_codex_cap(merge_dynamic_models(&base, &dynamic_models));
            let ids = model_ids(&dynamic_models);
            model_cache::write_model_cache(
                db,
                &CacheWrite {
                    provider_id: &o.provider_id,
                    updated_at: now(),
                    models: &snapshot,
                    authoritative: true,
                    static_fingerprint: &static_fp,
                    dynamic_model_ids: Some(&ids),
                    dynamic_model_provenance: prov,
                    discovery_user_agent: o.discovery_user_agent.as_deref(),
                },
            );
        } else {
            // 동적 조회 실패 또는 미시도: 비권위 스냅샷으로 캐시를 갱신해 재시도 대기(5분)를 건다. 지금 행을 다시 읽어 그 행만 믿는다.
            let latest = model_cache::read_model_cache(&o.provider_id, ttl, now(), db, o.discovery_user_agent.as_deref());
            let latest_matches = if prov.is_none() { latest.as_ref().is_some_and(|l| l.dynamic_model_ids.is_none()) } else { cache_row_matches_bound(latest.as_ref(), prov) };
            let latest_is_legacy = !ids_defined && latest.as_ref().is_some_and(|l| l.dynamic_model_ids.is_none());
            let serves_legacy = latest_is_legacy && prov.is_none();
            // #7754(a8f06ec8d9): 동시 작성자가 행을 바꿨다면 models.dev 성공 후에도 덮어쓰지 않는다.
            let modified_by_concurrent_writer = model_cache::modified_by_concurrent_writer(cache.as_ref(), latest.as_ref());
            let fallback: Vec<ModelObj> = match latest.as_ref() {
                Some(l) if latest_matches || serves_legacy => normalize_model_list(&l.models),
                _ => Vec::new(),
            };
            cache_models = fallback.clone();
            let snapshot = apply_final_codex_cap(merge_dynamic_models(&base, &fallback));
            let empty: [String; 0] = [];
            let ids: Option<&[String]> = if prov.is_none() { None } else { Some(&empty) };
            let w = CacheWrite {
                provider_id: &o.provider_id,
                updated_at: now(),
                models: &snapshot,
                authoritative: false,
                static_fingerprint: &static_fp,
                dynamic_model_ids: ids,
                dynamic_model_provenance: prov,
                discovery_user_agent: o.discovery_user_agent.as_deref(),
            };
            match latest.as_ref() {
                Some(l) if (latest_matches || latest_is_legacy) && !modified_by_concurrent_writer => {
                    if !model_cache::update_model_cache_if_unchanged(db, l, &w) {
                        cache_models = Vec::new();
                    }
                }
                None => {
                    if !model_cache::insert_model_cache_if_absent(db, &w) {
                        cache_models = Vec::new();
                    }
                }
                // #7754: 출처 불일치 행이라도 models.dev 조회가 성공했고 동시 변경이 없으면 CAS로 다시 쓴다.
                Some(l) if fetched_models_dev_ok && !modified_by_concurrent_writer && !model_cache::update_model_cache_if_unchanged(db, l, &w) => {
                    cache_models = Vec::new();
                }
                _ => {}
            }
        }
    }
    let returned = if should_fetch && !dynamic_ok { apply_final_codex_cap(merge_dynamic_models(&base, &cache_models)) } else { models };
    let dynamic_model_ids = if dynamic_ok {
        Some(model_ids(&dynamic_models))
    } else if use_fresh_cache_authoritative && ids_current {
        cache.as_ref().and_then(|c| c.dynamic_model_ids.clone())
    } else {
        None
    };
    Resolution { models: returned, stale: !dynamic_authoritative, cache_fresh, cache_authoritative, fetched: should_fetch && dynamic_ok, dynamic_model_ids }
}

// ---------------------------------------------------------------------------
// 출처 지문(model-registry.ts `fingerprintDescriptorDiscoveryProvenance`)
// ---------------------------------------------------------------------------

/// 원본 `#normalizeDiscoveryEvidenceEndpoint`.
pub fn normalize_discovery_evidence_endpoint(endpoint: &str) -> String {
    match reqwest::Url::parse(endpoint) {
        Ok(u) => {
            let host = match u.port() {
                Some(p) => format!("{}:{p}", u.host_str().unwrap_or("")),
                None => u.host_str().unwrap_or("").to_string(),
            };
            // URL `search`는 빈 질의(`?`만)일 때 빈 문자열이다.
            let search = u.query().filter(|q| !q.is_empty()).map(|q| format!("?{q}")).unwrap_or_default();
            format!("{}://{}{}{}", u.scheme(), host, u.path().trim_end_matches('/'), search)
        }
        Err(_) => endpoint.trim_end_matches('/').to_string(),
    }
}

/// 원본 `#urlContainsUserinfo`.
pub fn url_contains_userinfo(endpoint: &str) -> bool {
    reqwest::Url::parse(endpoint).is_ok_and(|u| !u.username().is_empty() || u.password().is_some())
}

/// 원본 `fingerprintDescriptorDiscoveryProvenance`(구글 전용 식별자·프로젝트 없는 갈래).
pub fn descriptor_provenance(auth_evidence: &str, endpoint: &str) -> Option<String> {
    descriptor_provenance_for("", auth_evidence, endpoint, None)
}

/// 원본 `RAPID_MLX_IDENTITY_GUARD_VERSION`(#7882): 루프백 vllm·sglang 캐시를 Rapid-MLX 상호 신원 가드 버전에 묶는다.
const RAPID_MLX_IDENTITY_GUARD_VERSION: &str = "rapid-mlx-identity-v1";

/// 원본 `localIdentityGuardVersion`: 루프백 vllm·sglang만 신원 가드 버전을 반환한다.
pub fn local_identity_guard_version(provider: &str, endpoint: &str) -> Option<&'static str> {
    if provider != "vllm" && provider != "sglang" {
        return None;
    }
    gjc_ai::loopback_transport::is_direct_loopback_endpoint_url(endpoint).then_some(RAPID_MLX_IDENTITY_GUARD_VERSION)
}

/// 원본 `fingerprintDescriptorDiscoveryProvenance`의 전체 형태.
pub fn descriptor_provenance_for(provider: &str, auth_evidence: &str, endpoint: &str, project_id: Option<&str>) -> Option<String> {
    let u = reqwest::Url::parse(endpoint).ok()?;
    if !u.username().is_empty() || u.password().is_some() || u.query().is_some() {
        return None;
    }
    let mut fields = vec![("authEvidence", Value::from(auth_evidence)), ("endpoint", Value::from(endpoint))];
    if let Some(p) = project_id {
        fields.push(("projectId", Value::from(p)));
    }
    if let Some(guard) = local_identity_guard_version(provider, endpoint) {
        fields.push(("localIdentityGuard", Value::from(guard)));
    }
    let ctx = js_stringify(&Value::Object(obj(fields)));
    let mut h = Sha256::new();
    h.update(b"gajae:model-discovery-provenance\0");
    h.update(ctx.as_bytes());
    Some(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// 원본 `getProviderEvidenceGeneration`의 환경변수 키 갈래: 세대 1, 저장 자격 없음.
pub fn env_auth_evidence(key: &str) -> String {
    sha256_hex(&format!("1\u{0}{key}\u{0}\u{0}\u{0}{key}"))
}

/// 원본 `getProviderEvidenceGeneration`의 저장된 리터럴 API 키 갈래(`stored-literal`). 저장 자격을 읽으면 그 공급자의 세대가
/// 한 번 올라 2다(원본 gjc-0.20.0이 쓴 `models.db`의 출처 지문을 세대 0~11로 대입해 확인).
pub fn stored_literal_auth_evidence(provider: &str, key: &str) -> String {
    sha256_hex(&format!("2\u{0}stored-literal\u{0}{provider}\u{0}{key}"))
}

/// 원본 `parseStructuredOAuthKey`: `{`로 시작하는 JSON 키의 `token`·`projectId`·`profileArn`.
fn structured_oauth_key(key: &str) -> Option<(String, Option<String>, Option<String>)> {
    if !key.starts_with('{') {
        return None;
    }
    let v: Value = serde_json::from_str(key).ok()?;
    let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    Some((text("token")?, text("projectId"), text("profileArn")))
}

/// JS `String(number)`의 정수 표기(만료 시각은 밀리초 정수다).
fn js_number(v: &Value) -> String {
    match v.as_f64() {
        Some(f) if f.fract() == 0.0 && f.abs() < 1e21 => format!("{}", f as i64),
        Some(f) => format!("{f}"),
        None => "undefined".to_string(),
    }
}

/// 원본 `AuthStorage.getProviderEvidenceGeneration`의 저장 자격 갈래(선택자 없음, 설정·런타임 재정의 없음).
/// `rows`는 그 공급자의 비활성 아닌 저장 행(`id`, `api_key`|`oauth`, 자격 JSON)이고 `api_key`는 디스커버리가 엿본 키다.
/// 저장 자격을 읽으면 공급자 세대가 2가 된다(원본 gjc-0.20.0이 쓴 `models.db`의 anthropic·openai-codex·glm-zcode OAuth 행과
/// 저장 리터럴 행으로 확인). `!명령` 키는 원본이 풀린 값의 지문을 섞으므로 재사용 불가(`None`)로 둔다.
pub fn stored_auth_evidence(
    provider: &str,
    rows: &[(i64, &str, Value)],
    api_key: &str,
    env: &dyn Fn(&str) -> Option<String>,
    env_api_key: Option<String>,
    now_ms: f64,
) -> Option<String> {
    let literal = rows.iter().find(|(_, kind, c)| {
        *kind == "api_key" && c.get("key").and_then(Value::as_str).is_some_and(|k| k == api_key && !k.starts_with('!') && env(k).is_none())
    });
    if literal.is_some() {
        return Some(stored_literal_auth_evidence(provider, api_key));
    }
    let mut key_parts = Vec::new();
    for (_, kind, c) in rows {
        if *kind != "api_key" {
            continue;
        }
        let key = c.get("key").and_then(Value::as_str).unwrap_or("");
        if key.starts_with('!') {
            return None;
        }
        key_parts.push(format!("{key}\0{}", env(key).unwrap_or_else(|| key.to_string())));
    }
    let has_api_key = rows.iter().any(|(_, kind, _)| *kind == "api_key");
    let expires = |c: &Value| c.get("expires").and_then(Value::as_f64);
    let has_usable_oauth = rows.iter().any(|(_, kind, c)| *kind == "oauth" && expires(c).is_some_and(|e| e.is_finite() && e > now_ms));
    let env_key = if has_api_key || has_usable_oauth { String::new() } else { env_api_key.unwrap_or_default() };
    let mut oauth_parts = Vec::new();
    let mut identity_rows: Vec<(i64, &Value)> = Vec::new();
    for (id, kind, c) in rows {
        if *kind != "oauth" {
            continue;
        }
        let usability = if expires(c).is_some_and(|e| e > now_ms) { "usable" } else { "expired" };
        let identity = c.as_object().and_then(|m| crate::auth_store::identity_key(provider, m));
        let text = |k: &str| c.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let mcp = |k: &str| c.get("mcpBinding").and_then(|b| b.get(k)).and_then(Value::as_str).unwrap_or("").to_string();
        match identity {
            Some(ik) => {
                identity_rows.push((*id, c));
                oauth_parts.push([id.to_string(), ik, usability.to_string(), text("projectId"), text("enterpriseUrl"), text("profileArn"), mcp("resourceOrigin"), mcp("tokenEndpoint")].join("\0"));
            }
            None => oauth_parts.push(format!("{}\0{usability}", c.get("expires").map_or_else(|| "undefined".to_string(), js_number))),
        }
    }
    // 신원 있는 OAuth 행의 현재 액세스 토큰과 맞는 키는 토큰 대신 행 번호로 지문을 만든다(갱신해도 증거가 유지된다).
    let structured = structured_oauth_key(api_key);
    let token = structured.as_ref().map_or(api_key, |(t, _, _)| t.as_str());
    let row = (!token.is_empty())
        .then(|| {
            identity_rows.iter().find(|(_, c)| {
                c.get("access").and_then(Value::as_str) == Some(token)
                    && structured.as_ref().is_none_or(|(_, project, arn)| {
                        project.as_deref().is_none_or(|p| c.get("projectId").and_then(Value::as_str) == Some(p))
                            && arn.as_deref().is_none_or(|a| c.get("profileArn").and_then(Value::as_str) == Some(a))
                    })
            })
        })
        .flatten();
    let key_fingerprint = row.map_or_else(|| api_key.to_string(), |(id, _)| format!("oauth-row:{id}"));
    Some(sha256_hex(&format!("2\0{env_key}\0{}\0{}\0{key_fingerprint}", key_parts.join("\u{1}"), oauth_parts.join("\u{1}"))))
}

/// 설정 공급자(`models.yml`)의 인증 증거. 원본 `AuthStorage.getProviderEvidenceGeneration`이 설정 소유자 포크의 세대(8)·소유자 세대(7)·
/// 소유자 fallback(0)과 키를 섞은 값이다. 원본 gjc-0.20.0이 쓴 `models.db` 행 5종과 운영 행으로 확인했다. 저장 자격이 있는 공급자나
/// `!명령` 키는 식이 달라지므로 호출자가 재사용 불가 출처로 다룬다.
pub fn configured_auth_evidence(key: &str) -> String {
    sha256_hex(&format!("8\u{0}7\u{0}0\u{0}\u{0}\u{0}\u{0}{key}"))
}

/// 원본 `#getProviderEvidenceGeneration`의 자격 없는 공급자 갈래(`auth: none`).
pub fn credentialless_evidence(provider: &str) -> String {
    format!("credentialless:{provider}")
}

pub fn sha256_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// 공급자 하나의 새로 고침 입력(레지스트리가 자격·주소를 풀어 준다).
#[derive(Clone, Debug)]
pub struct ProviderDiscovery {
    pub provider: String,
    pub api_key: String,
    /// `#getProviderBaseUrlForDiscovery(provider)`: 환경 → 번들 모델의 첫 주소. 없으면 `None`.
    pub base_url: Option<String>,
    /// 출처 지문에 넣을 인증 증거. `None`이면 재사용 불가 출처(`gajae:non-cacheable-endpoint:<uuid>`)로 쓴다.
    pub auth_evidence: Option<String>,
    /// `openai-codex`의 `chatgpt-account-id`(원본 `resolveOAuthAccountIdForAccessToken`). 다른 공급자는 `None`.
    pub account_id: Option<String>,
    /// google-antigravity·google-gemini-cli의 프로젝트 id(원본 `resolveGoogleOAuthProjectId`)와 발견 요청 주소
    /// (원본 `getProviderBaseUrl`, 증거 주소 `base_url`과 따로 푼다). 다른 공급자는 `None`.
    pub project_id: Option<String>,
    pub fetch_endpoint: Option<String>,
}

/// 원본 `#discoverWithModelManager` + `anthropicModelManagerOptions`/`openaiModelManagerOptions`/단순 완성 공급자 옵션.
/// 공급자의 모델 목록(모델 id로 합친 최종 목록)을 돌려준다. 새로 고침 전략은 첫 실행이라 증거가 없어 `Online`이다.
pub fn discover_provider(http: Arc<dyn Http>, models_dev: &ModelsDev, db_path: &Path, d: &ProviderDiscovery, strategy: Strategy) -> Option<Vec<ModelObj>> {
    if !is_refresh_provider(&d.provider) {
        return None;
    }
    let endpoint = normalize_discovery_evidence_endpoint(d.base_url.as_deref().unwrap_or(""));
    let reusable = if url_contains_userinfo(d.base_url.as_deref().unwrap_or("")) { None } else { d.auth_evidence.as_deref().and_then(|a| descriptor_provenance_for(&d.provider, a, &endpoint, d.project_id.as_deref())) };
    let provenance = reusable.unwrap_or_else(|| format!("gajae:non-cacheable-endpoint:{}", uuid::Uuid::new_v4()));
    let (models_dev_fn, fetch_dynamic) = match d.provider.as_str() {
        "anthropic" => anthropic_options(http.clone(), models_dev, Some(d.api_key.clone()), d.base_url.clone()),
        "openai" => {
            let base = d.base_url.clone().filter(|b| !b.trim().is_empty()).unwrap_or_else(|| OPENAI_DEFAULT_BASE_URL.to_string());
            (None, Some(openai_style_fetcher(http.clone(), "openai", d.api_key.clone(), base)))
        }
        "glm-zcode" => (None, (!d.api_key.is_empty()).then(|| glm_zcode_fetcher(http.clone(), d.api_key.clone()))),
        "openai-codex" => {
            let fetcher: Option<ModelFetcher<'_>> = (!d.api_key.is_empty()).then(|| {
                let (http, key, account) = (http.clone(), d.api_key.clone(), d.account_id.clone());
                let f: ModelFetcher<'_> = Box::new(move || fetch_codex_models(http.as_ref(), &key, account.as_deref()));
                f
            });
            (None, fetcher)
        }
        "vllm" | "sglang" => {
            let (provider, default): (&'static str, &str) = if d.provider == "vllm" { ("vllm", "http://127.0.0.1:8000/v1") } else { ("sglang", "http://127.0.0.1:30000/v1") };
            let base = d.base_url.clone().unwrap_or_else(|| default.to_string());
            // 원본 `isVllmNoAuthToken`: vllm의 로컬 토큰 `vllm-local`은 요청에 싣지 않는다.
            let key = Some(d.api_key.clone()).filter(|k| !k.is_empty() && !(provider == "vllm" && k == "vllm-local"));
            (None, Some(local_openai_fetcher(http.clone(), provider, key, base)))
        }
        "rapid-mlx" => {
            let key = Some(d.api_key.clone()).filter(|k| !k.is_empty());
            (None, Some(rapid_mlx_fetcher(http.clone(), key, d.base_url.clone())))
        }
        // 원본 `firepass`·`zai`·`jetbrains-junie` 옵션은 공급자 id뿐이다(동적 조회 없음): 번들 모델로 행만 남는다.
        "firepass" | "zai" | "jetbrains-junie" => (None, None),
        "devin" => {
            let f: ModelFetcher<'_> = Box::new(fetch_devin_acp_models);
            (None, Some(f))
        }
        "agy" => {
            let f: ModelFetcher<'_> = Box::new(fetch_agy_acp_models);
            (None, Some(f))
        }
        "opencodex" => {
            let http = http.clone();
            let f: ModelFetcher<'_> = Box::new(move || fetch_opencodex_models(http.as_ref(), &|name| std::env::var(name).ok()));
            (None, Some(f))
        }
        p if crate::descriptor_special::PROVIDERS.contains(&p) => {
            let key = Some(d.api_key.clone()).filter(|k| !k.is_empty());
            (None, crate::descriptor_special::fetcher(http.clone(), p, key, d.base_url.clone())?)
        }
        p if crate::descriptor_routers::PROVIDERS.contains(&p) || crate::descriptor_vendors::PROVIDERS.contains(&p) => {
            let key = Some(d.api_key.clone()).filter(|k| !k.is_empty());
            let f = crate::descriptor_routers::fetcher(http.clone(), models_dev, p, key.clone(), d.base_url.clone())
                .or_else(|| crate::descriptor_vendors::fetcher(http.clone(), models_dev, p, key, d.base_url.clone()))?;
            (None, f)
        }
        p => {
            let default = simple_default_base(p)?;
            // 원본 `fugu`는 `config?.baseUrl ?? 기본` 두 번 같은 값이라 결과가 같다.
            let base = d.base_url.clone().unwrap_or_else(|| default.to_string());
            (None, Some(openai_style_fetcher(http.clone(), p, d.api_key.clone(), base)))
        }
    };
    let options = ManagerOptions {
        provider_id: d.provider.clone(),
        static_models: to_values(&bundled_models(&d.provider)),
        models_dev: models_dev_fn,
        fetch_dynamic,
        cache_db_path: db_path.to_path_buf(),
        cache_dynamic_model_provenance: Some(provenance),
        discovery_user_agent: None,
        now: Box::new(now_ms),
        cache_ttl_ms: if d.provider == "opencodex" { OPENCODEX_MODEL_CACHE_TTL_MS } else { DEFAULT_CACHE_TTL_MS },
    };
    Some(resolve_provider_models(&options, strategy).models)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering as AtOrd};

    #[test]
    fn 저장_oauth_인증_증거는_행_번호_지문을_쓴다() {
        let now = 2_000.0;
        let codex = serde_json::json!({"email": "A@b.c", "access": "tok", "refresh": "r", "expires": 5_000});
        let rows = vec![(7, "oauth", codex)];
        let none = |_: &str| None;
        // 원본 공식 sha256("2\0\0\0<id\0신원\0usable\0…>\0oauth-row:<id>")(운영 models.db의 원본 행 3종으로 확인한 식).
        assert_eq!(
            stored_auth_evidence("openai-codex", &rows, "tok", &none, None, now).as_deref(),
            Some("b910cdb0e7bf26519b436f943500e0393384323e911062b49453505b7816f9b0")
        );
        // 신원 없는 만료 행: 환경 키가 살아나고 지문은 만료 시각·상태, 키는 그대로 섞인다.
        let opaque = vec![(3, "oauth", serde_json::json!({"access": "x", "expires": 1_000}))];
        assert_eq!(
            stored_auth_evidence("glm-zcode", &opaque, "rawkey", &none, Some("ENVK".into()), now).as_deref(),
            Some("349b225496f219b1698a85d876556e49cc0c1a67a8d5543215c5bffb7953bc8c")
        );
        // `!명령` 키는 재사용 불가 출처다.
        let cmd = vec![(1, "api_key", serde_json::json!({"key": "!pass show k"}))];
        assert_eq!(stored_auth_evidence("openai", &cmd, "resolved", &none, None, now), None);
        // 저장 리터럴 키는 기존 갈래와 같다.
        let lit = vec![(1, "api_key", serde_json::json!({"key": "sk-1"}))];
        assert_eq!(stored_auth_evidence("openai", &lit, "sk-1", &none, None, now), Some(stored_literal_auth_evidence("openai", "sk-1")));
    }

    #[test]
    fn codex_목록_정규화는_원본_규칙을_따른다() {
        let payload = serde_json::json!({"models": [
            {"slug": "gpt-b", "priority": 2, "context_window": 400000, "default_reasoning_level": "medium", "input_modalities": ["TEXT"]},
            {"slug": "gpt-hidden", "supported_in_api": false},
            {"id": "gpt-5.6-sol", "priority": 1, "context_window": 272000, "supported_reasoning_levels": [{"effort": "none"}], "prefer_websockets": true},
            {"slug": "gpt-a", "display_name": " A ", "input_modalities": ["audio"]},
            {"slug": "  "}
        ]});
        let got = normalize_codex_models(&payload).unwrap();
        let ids: Vec<&str> = got.iter().map(|m| st(m, "id")).collect();
        assert_eq!(ids, ["gpt-5.6-sol", "gpt-b", "gpt-a"]);
        assert_eq!(nf(&got[0], "contextWindow"), 372_000.0);
        assert_eq!(nf(&got[0], "maxTokens"), 128_000.0);
        assert_eq!(got[0]["reasoning"], false);
        assert_eq!(got[0]["preferWebsockets"], true);
        assert_eq!(got[0]["priority"], 1);
        assert_eq!(got[1]["reasoning"], true);
        assert_eq!(got[1]["input"], serde_json::json!(["text"]));
        assert_eq!(nf(&got[1], "contextWindow"), 400_000.0);
        assert_eq!(st(&got[2], "name"), "A");
        assert_eq!(got[2]["input"], serde_json::json!(["text", "image"]));
        assert_eq!(nf(&got[2], "contextWindow"), 272_000.0);
        assert!(got[2].get("priority").is_none());
        assert!(normalize_codex_models(&serde_json::json!({"models": 3})).is_none());
        assert!(normalize_codex_models(&serde_json::json!([])).is_none());
    }

    /// 요청을 기록하고 경로별로 답하는 가짜 HTTP.
    /// 본 요청(주소, 헤더)과 경로별 응답.
    type Seen = Mutex<Vec<(String, Vec<(String, String)>)>>;
    type Reply = Box<dyn Fn(&str) -> (u16, String) + Send + Sync>;

    struct FakeHttp {
        seen: Seen,
        reply: Reply,
    }

    impl Http for FakeHttp {
        fn get(&self, url: &str, headers: &[(String, String)], _: Duration, _: Option<usize>) -> Result<HttpResponse, String> {
            self.seen.lock().unwrap().push((url.to_string(), headers.to_vec()));
            let (status, body) = (self.reply)(url);
            Ok(HttpResponse::new(status, body.into_bytes()))
        }
    }

    #[test]
    fn opencodex_조회는_신원_확인한_루프백_허브의_모델을_접두사_id로_바꾼다() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("runtime-port.json"), r#"{"host":"127.0.0.9","port":"4321"}"#).unwrap();
        let fake = FakeHttp {
            seen: Mutex::new(Vec::new()),
            reply: Box::new(|url| match url {
                // 런타임 파일의 허브는 포트가 달라 신원 확인에 실패하고, 기본 포트 허브가 뽑힌다.
                "http://127.0.0.9:4321/healthz" => (200, r#"{"ok":true,"version":"opencodex","port":1}"#.into()),
                "http://127.0.0.1:10100/healthz" => (200, r#"{"status":"ok","service":"opencodex","port":10100}"#.into()),
                "http://127.0.0.1:10100/v1/models" => (
                    200,
                    r#"{"data":{},"models":[{"id":" m1 ","input":null,"capabilities":{"input_modalities":["text","image"],"supports_reasoning":false}},{"model":"m2","input":["audio"],"contextWindow":-1},{"id":"bad\nid"},7]}"#.into(),
                ),
                _ => (404, String::new()),
            }),
        };
        let home = dir.path().to_string_lossy().to_string();
        let env = move |k: &str| (k == "OPENCODEX_HOME").then(|| home.clone());
        let models = fetch_opencodex_models(&fake, &env).unwrap();
        let urls: Vec<String> = fake.seen.lock().unwrap().iter().map(|(u, _)| u.clone()).collect();
        assert_eq!(urls, ["http://127.0.0.9:4321/healthz", "http://127.0.0.1:10100/healthz", "http://127.0.0.1:10100/v1/models"]);
        assert_eq!(models.len(), 2);
        assert_eq!((st(&models[0], "id"), st(&models[0], "wireModelId"), st(&models[0], "baseUrl")), ("opencodex/m1", "m1", "http://127.0.0.1:10100/v1"));
        // `input ?? capabilities`: null이면 능력 목록을 보고, 추론을 끄면 compat에 추론 단계가 없다.
        assert_eq!(models[0]["input"], serde_json::json!(["text", "image"]));
        assert_eq!(models[0]["reasoning"], Value::Bool(false));
        assert_eq!(models[0]["compat"], serde_json::json!({"supportsServiceTier": true}));
        // 모르는 입력 종류는 text로, 양수가 아닌 한도는 기본값으로.
        assert_eq!((st(&models[1], "id"), models[1]["input"].clone(), nf(&models[1], "contextWindow"), nf(&models[1], "maxTokens")), ("opencodex/m2", serde_json::json!(["text"]), 128_000.0, 16_384.0));
        // 루프백이 아닌 호스트·포트 범위 밖은 후보가 아니다.
        assert_eq!(opencodex_endpoint("10.0.0.1", 10100.0), None);
        assert_eq!(opencodex_endpoint(" ::1 ", 80.0), Some(("http://[::1]:80".into(), 80)));
        assert_eq!(opencodex_endpoint("127.0.0.1", 70000.0), None);
    }

    #[test]
    fn codex_조회는_npm_판과_계정_헤더를_싣고_경로를_차례로_시도한다() {
        let fake = FakeHttp {
            seen: Mutex::new(Vec::new()),
            reply: Box::new(|url| {
                if url.starts_with("https://registry.npmjs.org/") {
                    (200, r#"{"version":"1.2.3"}"#.into())
                } else if url.contains("/codex/models") {
                    (404, String::new())
                } else {
                    (200, r#"{"data":[{"slug":"gpt-x"}]}"#.into())
                }
            }),
        };
        let got = fetch_codex_models(&fake, "tok", Some("acct")).unwrap();
        assert_eq!(st(&got[0], "id"), "gpt-x");
        let seen = fake.seen.lock().unwrap();
        assert_eq!(seen[1].0, "https://chatgpt.com/backend-api/codex/models?client_version=1.2.3");
        assert_eq!(seen[2].0, "https://chatgpt.com/backend-api/models?client_version=1.2.3");
        let h = &seen[1].1;
        let get = |k: &str| h.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!(get("Authorization"), Some("Bearer tok"));
        assert_eq!(get("chatgpt-account-id"), Some("acct"));
        assert_eq!(get("originator"), Some("codex_cli_rs"));
        assert_eq!(get("OpenAI-Beta"), Some("responses=experimental"));
    }

    #[test]
    fn glm_zcode_조회는_고정_끝점과_zcode_헤더로_zai_기준을_빌린다() {
        let fake = Arc::new(FakeHttp {
            seen: Mutex::new(Vec::new()),
            reply: Box::new(|_| (200, r#"{"data":[{"id":"glm-4.6","name":"G\u001b[31m 4.6"},{"id":"glm-new"}]}"#.into())),
        });
        let got = glm_zcode_fetcher(fake.clone(), "zkey".into())().unwrap();
        let seen = fake.seen.lock().unwrap();
        assert_eq!(seen[0].0, "https://api.z.ai/api/anthropic/v1/models");
        let get = |k: &str| seen[0].1.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(get("X-ZCode-Agent").as_deref(), Some("glm"));
        assert_eq!(get("Authorization").as_deref(), Some("Bearer zkey"));
        assert_eq!(get("anthropic-version").as_deref(), Some("2023-06-01"));
        let known = got.iter().find(|m| st(m, "id") == "glm-4.6").unwrap();
        assert_eq!(st(known, "provider"), "glm-zcode");
        assert_eq!(st(known, "name"), "G 4.6");
        assert_eq!(st(known, "baseUrl"), "https://api.z.ai/api/anthropic");
        assert!(nf(known, "contextWindow") > 0.0 && nf(known, "contextWindow") != UNK_CONTEXT_WINDOW);
        let unknown = got.iter().find(|m| st(m, "id") == "glm-new").unwrap();
        assert_eq!(st(unknown, "name"), "glm-new");
    }

    const FIXTURE: &str = include_str!("../../../../parity/fixtures/models-dev-anthropic.json");

    /// 경로별 응답을 주는 로컬 HTTP 서버. (상태, 본문)을 돌려주는 함수와 요청 헤더·횟수를 기록한다.
    struct Mock {
        base: String,
        hits: Arc<AtomicUsize>,
        requests: Arc<Mutex<Vec<String>>>,
    }

    fn mock(handler: impl Fn(&str) -> (u16, String) + Send + 'static) -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (h, r) = (hits.clone(), requests.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                let mut buf = [0u8; 8192];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                h.fetch_add(1, AtOrd::SeqCst);
                r.lock().unwrap().push(req);
                let (status, body) = handler(&path);
                let _ = write!(s, "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
        });
        Mock { base, hits, requests }
    }

    fn http() -> Arc<dyn Http> {
        Arc::new(ReqwestHttp)
    }

    fn have_sqlite() -> bool {
        std::process::Command::new("sqlite3").arg("--version").output().is_ok()
    }

    #[test]
    fn locale_compare는_구두점_숫자_문자_순이고_대소문자를_무시한다() {
        let mut v = vec!["claude-3-5-haiku", "claude-3.5", "claude-b", "Claude-a", "claude-3-5-haiku-latest", "claude_x"];
        v.sort_by(|a, b| locale_compare(a, b));
        assert_eq!(v, vec!["claude_x", "claude-3-5-haiku", "claude-3-5-haiku-latest", "claude-3.5", "Claude-a", "claude-b"]);
        assert_eq!(locale_compare("a", "A"), Ordering::Less);
    }

    #[test]
    fn models_dev_변환은_tool_call만_받고_id로_정렬한다() {
        let payload: Value = serde_json::from_str(FIXTURE).unwrap();
        let models = map_anthropic_models_dev(&payload, "https://api.anthropic.com");
        let ids: Vec<&str> = models.iter().map(|m| st(m, "id")).collect();
        assert!(ids.contains(&"claude-fable-5-2"));
        assert!(ids.windows(2).all(|w| locale_compare(w[0], w[1]) != Ordering::Greater));
        let fable = models.iter().find(|m| st(m, "id") == "claude-fable-5-2").unwrap();
        assert_eq!((nf(fable, "contextWindow"), nf(fable, "maxTokens")), (1_000_000.0, 128_000.0));
        assert_eq!(st(fable, "baseUrl"), "https://api.anthropic.com");
        let non_tool = payload["anthropic"]["models"].as_object().unwrap().iter().filter(|(_, v)| v["tool_call"] != Value::Bool(true)).count();
        assert_eq!(models.len() + non_tool, payload["anthropic"]["models"].as_object().unwrap().len());
        let sonnet = models.iter().find(|m| st(m, "id") == "claude-sonnet-4-5").unwrap();
        assert_eq!(nf(sonnet, "contextWindow"), 200_000.0);
    }

    #[test]
    fn 출처_지문은_원본이_남긴_값과_같다() {
        // 원본 gjc-0.20.0이 ANTHROPIC_API_KEY=x 로 격리 HOME에서 쓴 `models.db`의 anthropic 행.
        let prov = descriptor_provenance(&env_auth_evidence("x"), &normalize_discovery_evidence_endpoint("https://api.anthropic.com")).unwrap();
        assert_eq!(prov, "84a2a0cc576a51551ec8fbfca45f7ec6b24c39189371554458f75534ffba71b1");
        assert_eq!(normalize_discovery_evidence_endpoint("https://a.b:8443/v1/?q=1"), "https://a.b:8443/v1?q=1");
        // 쿼리·userinfo가 있거나 파싱이 안 되는 주소는 재사용 불가.
        assert!(descriptor_provenance("e", "https://a.b/v1?x=1").is_none());
        assert!(descriptor_provenance("e", "https://u:p@a.b").is_none());
        assert!(descriptor_provenance("e", "").is_none());
    }

    #[test]
    fn models_dev는_60초_안_성공을_합치고_실패는_남기지_않는다() {
        let fail = Arc::new(AtomicUsize::new(1));
        let f = fail.clone();
        let srv = mock(move |_| if f.swap(0, AtOrd::SeqCst) == 1 { (500, "{}".into()) } else { (200, FIXTURE.to_string()) });
        let dev = ModelsDev::new(http(), &format!("{}/api.json", srv.base));
        assert!(dev.fetch().is_err());
        assert!(dev.fetch().is_ok());
        assert!(dev.fetch().is_ok());
        assert_eq!(srv.hits.load(AtOrd::SeqCst), 2, "실패 1회 + 성공 1회, 세 번째는 합쳐진다");
        let req = srv.requests.lock().unwrap()[0].to_lowercase();
        assert!(req.contains("accept: application/json"));
    }

    #[test]
    fn 동적_목록은_봉투_변형을_풀고_나쁜_항목과_실패를_거른다() {
        let body = serde_json::json!({"data": null, "models": {"items": [{"id":"b","max_model_len":8192},{"id":"a","name":"A","context_window":"32768","max_tokens":1.5},{"id":"bad id\u{7}"},{"id":""},{"id":7},{"id":"b","name":"B2"}]}}).to_string();
        let srv = mock(move |p| if p == "/models" { (200, body.clone()) } else if p == "/err/models" { (401, "{}".into()) } else { (200, "not json".into()) });
        let h = http();
        fn o<'a>(base: &'a str, key: Option<&'a str>) -> FetchOpts<'a> {
            FetchOpts { api: "openai-completions", provider: "p", base_url: base, api_key: key, headers: Vec::new(), map_model: None, filter_model: None, timeout: MODELS_LIST_TIMEOUT }
        }
        let got = fetch_openai_compatible_models(h.as_ref(), &o(&format!("{}/", srv.base), Some("sk-1"))).unwrap();
        let summary: Vec<(String, String, f64, f64)> = got.iter().map(|m| (st(m, "id").to_string(), st(m, "name").to_string(), nf(m, "contextWindow"), nf(m, "maxTokens"))).collect();
        // 같은 id는 뒤가 이긴다. 정수가 아닌 max_tokens는 UNK, 문자열 숫자는 받는다.
        assert_eq!(summary, vec![("a".into(), "A".into(), 32768.0, UNK_MAX_TOKENS), ("b".into(), "B2".into(), UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS)]);
        assert_eq!(st(&got[0], "baseUrl"), format!("{}/", srv.base));
        assert!(srv.requests.lock().unwrap()[0].to_lowercase().contains("authorization: bearer sk-1"));
        assert!(fetch_openai_compatible_models(h.as_ref(), &o(&format!("{}/err", srv.base), None)).is_none());
        assert!(fetch_openai_compatible_models(h.as_ref(), &o(&format!("{}/junk", srv.base), None)).is_none());
        assert!(fetch_openai_compatible_models(h.as_ref(), &o("", None)).is_none());
    }

    #[test]
    fn 응답이_크기_한도를_넘으면_실패다() {
        let big = format!("{{\"data\":[{{\"id\":\"{}\"}}]}}", "x".repeat(1_100_000));
        let srv = mock(move |_| (200, big.clone()));
        let o = FetchOpts { api: "openai-completions", provider: "p", base_url: &srv.base, api_key: None, headers: Vec::new(), map_model: None, filter_model: None, timeout: MODELS_LIST_TIMEOUT };
        assert!(fetch_openai_compatible_models(http().as_ref(), &o).is_none());
    }

    /// anthropic 한 공급자의 전체 흐름: models.dev가 번들(1M)을 덮어 200K가 되고, 동적 조회 실패면 비권위 행, 성공이면 권위 행.
    #[test]
    fn anthropic_흐름은_정적_models_dev_캐시_동적_순으로_합친다() {
        if !have_sqlite() {
            return;
        }
        let dynamic_ok = Arc::new(AtomicUsize::new(0));
        let d = dynamic_ok.clone();
        let srv = mock(move |p| match p {
            "/api.json" => (200, FIXTURE.to_string()),
            "/v1/models" if d.load(AtOrd::SeqCst) == 1 => (200, r#"{"data":[{"id":"claude-sonnet-4-5","display_name":"Sonnet 4.5 Live"},{"id":"claude-new-9","display_name":"New Nine"}]}"#.into()),
            _ => (401, "{}".into()),
        });
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("models.db");
        let dev = ModelsDev::new(http(), &format!("{}/api.json", srv.base));
        let d1 = ProviderDiscovery { provider: "anthropic".into(), api_key: "x".into(), base_url: Some(srv.base.clone()), auth_evidence: Some(env_auth_evidence("x")), account_id: None, project_id: None, fetch_endpoint: None };
        let find = |models: &[ModelObj], id: &str| models.iter().find(|m| st(m, "id") == id).cloned();

        // 1) 동적 조회 실패: models.dev가 번들을 덮는다.
        let models = discover_provider(http(), &dev, &db, &d1, Strategy::Online).unwrap();
        assert_eq!(nf(&find(&models, "claude-sonnet-4-5").unwrap(), "contextWindow"), 200_000.0);
        assert!(find(&models, "claude-fable-5-2").is_some());
        let row = model_cache::read_model_cache("anthropic", DEFAULT_CACHE_TTL_MS, now_ms(), &db, None).unwrap();
        assert!(!row.authoritative);
        assert_eq!(row.dynamic_model_ids, Some(vec![]));
        assert!(row.dynamic_model_provenance.as_deref().is_some_and(|p| p.len() == 64), "재사용 가능한 sha256 출처");

        // 2) 같은 주소로 재조회: 비권위 행이 5분 안이면(online-if-uncached) 네트워크를 다시 치지 않는다.
        let hits = srv.hits.load(AtOrd::SeqCst);
        let again = discover_provider(http(), &dev, &db, &d1, Strategy::OnlineIfUncached).unwrap();
        assert_eq!(srv.hits.load(AtOrd::SeqCst), hits, "5분 재시도 대기");
        assert_eq!(again.len(), models.len());

        // 3) 동적 조회 성공(online): 권위 행, 동적 id가 기록되고 동적 이름이 이긴다.
        dynamic_ok.store(1, AtOrd::SeqCst);
        let live = discover_provider(http(), &dev, &db, &d1, Strategy::Online).unwrap();
        assert_eq!(st(&find(&live, "claude-sonnet-4-5").unwrap(), "name"), "Sonnet 4.5 Live");
        assert!(find(&live, "claude-new-9").is_some());
        let row = model_cache::read_model_cache("anthropic", DEFAULT_CACHE_TTL_MS, now_ms(), &db, None).unwrap();
        assert!(row.authoritative);
        assert_eq!(row.dynamic_model_ids, Some(vec!["claude-new-9".to_string(), "claude-sonnet-4-5".to_string()]));

        // 4) 신선한 권위 행 + 같은 정적 조각이면 네트워크 없이 행이 곧 결과다(`dynamicModelIds`도 돌려준다).
        let hits = srv.hits.load(AtOrd::SeqCst);
        let cached = discover_provider(http(), &dev, &db, &d1, Strategy::OnlineIfUncached).unwrap();
        assert_eq!(srv.hits.load(AtOrd::SeqCst), hits);
        assert_eq!(cached.len(), live.len());

        // 5) 다른 인증 증거(다른 키): 행의 출처가 달라 동적 id 행은 믿지 않고 다시 조회한다.
        let d2 = ProviderDiscovery { auth_evidence: Some(env_auth_evidence("y")), api_key: "y".into(), ..d1.clone() };
        let hits = srv.hits.load(AtOrd::SeqCst);
        let _ = discover_provider(http(), &dev, &db, &d2, Strategy::OnlineIfUncached).unwrap();
        assert!(srv.hits.load(AtOrd::SeqCst) > hits, "출처 불일치는 즉시 재조회");
    }

    #[test]
    fn openai_스타일_조회는_번들_참조로_한도를_채우고_응답_모델을_거른다() {
        let srv = mock(|_| (200, r#"{"data":[{"id":"gpt-5.4","context_length":123456},{"id":"text-embedding-3-small"},{"id":"gpt-brand-new"}]}"#.into()));
        let f = openai_style_fetcher(http(), "openai", "sk".into(), srv.base.clone());
        let got = f().unwrap();
        let ids: Vec<&str> = got.iter().map(|m| st(m, "id")).collect();
        assert_eq!(ids, vec!["gpt-5.4", "gpt-brand-new"], "임베딩 모델은 거르고 gpt-* 는 받는다");
        assert_eq!(nf(&got[0], "contextWindow"), 123_456.0);
        assert_eq!(st(&got[0], "api"), "openai-responses");
        assert_eq!(nf(&got[1], "contextWindow"), UNK_CONTEXT_WINDOW);
    }

    #[test]
    fn anthropic_형제_계열_참조와_주소_정규화가_원본과_같다() {
        let mut refs = HashMap::new();
        let sonnet_55 = obj(vec![
            ("id", Value::from("claude-sonnet-5-5")),
            ("name", Value::from("Claude Sonnet 5.5")),
            ("api", Value::from("anthropic-messages")),
            ("provider", Value::from("anthropic")),
            ("baseUrl", Value::from("https://api.anthropic.com")),
            ("reasoning", Value::Bool(true)),
            ("thinking", serde_json::json!({"mode": "anthropic-adaptive", "minLevel": "minimal", "maxLevel": "max"})),
            ("longContextPricing", serde_json::json!({"threshold": 200000, "cost": {"input": 6, "output": 22.5, "cacheRead": 0.6, "cacheWrite": 7.5}})),
            ("compat", serde_json::json!({"toolChoiceSupport": "auto", "supportsStore": false})),
            ("input", serde_json::json!(["text", "image"])),
            ("cost", cost_obj(3.0, 15.0, 0.3, 3.75)),
            ("contextWindow", num(1_000_000.0)),
            ("maxTokens", num(128_000.0)),
        ]);
        let sonnet_55_dated = obj(vec![
            ("id", Value::from("claude-sonnet-5-5-20260901")),
            ("reasoning", Value::Bool(true)),
            ("contextWindow", num(500_000.0)),
        ]);
        refs.insert("claude-sonnet-5-5".into(), sonnet_55);
        refs.insert("claude-sonnet-5-5-20260901".into(), sonnet_55_dated);
        // 같은 계열의 상위 버전은 날짜 없는 최신 형제(5.5)의 능력을 상속하고 thinking/longContextPricing/toolChoiceSupport는 버린다.
        let sib = find_anthropic_family_reference("claude-sonnet-5-6", &refs).unwrap();
        assert_eq!(nf(&sib, "contextWindow"), 1_000_000.0);
        assert!(sib.get("thinking").is_none());
        assert!(sib.get("longContextPricing").is_none());
        assert_eq!(sib.get("compat"), Some(&serde_json::json!({"supportsStore": false})));
        // 제품 변형 접미나 하위 버전은 상속하지 않는다.
        assert!(find_anthropic_family_reference("claude-sonnet-5-6-fast", &refs).is_none());
        assert!(find_anthropic_family_reference("claude-sonnet-4-5", &refs).is_none());
        assert!(find_anthropic_family_reference("claude-opus-5-6", &refs).is_none());
        // 주소 정규화: 경로 끝 슬래시만 제거, 쿼리 보존, /v1 부여.
        assert_eq!(normalize_anthropic_base_url(Some("https://proxy.example/a/?sig=1/"), ANTHROPIC_BASE_URL), "https://proxy.example/a?sig=1/");
        assert_eq!(to_anthropic_discovery_base_url("https://api.anthropic.com"), "https://api.anthropic.com/v1");
        assert_eq!(to_anthropic_discovery_base_url("https://proxy.example/custom?k=1"), "https://proxy.example/custom/v1?k=1");
        assert_eq!(to_anthropic_discovery_base_url("https://proxy.example/v1?k=1"), "https://proxy.example/v1?k=1");
    }

    #[test]
    fn vllm과_sglang은_루프백에서_rapid_mlx_카탈로그를_거절하고_가드_지문을_붙인다() {
        let fake = Arc::new(FakeHttp {
            seen: Mutex::new(Vec::new()),
            reply: Box::new(|_| {
                (
                    200,
                    r#"{"data":[{"id":"mlx-model","reasoning_parser":null},{"id":"vllm-model","max_model_len":32768}]}"#.into(),
                )
            }),
        });
        let got = local_openai_fetcher(fake.clone(), "vllm", None, "http://127.0.0.1:8000/v1".into())().unwrap();
        let ids: Vec<&str> = got.iter().map(|m| st(m, "id")).collect();
        assert_eq!(ids, vec!["vllm-model"]);
        // 원격 vllm은 Rapid-MLX 가드가 적용되지 않는다.
        let remote = local_openai_fetcher(fake, "vllm", None, "https://vllm.example.com/v1".into())().unwrap();
        assert_eq!(remote.len(), 2);
        // 루프백 vllm/sglang만 localIdentityGuard 지문이 달라진다.
        let loop_prov = descriptor_provenance_for("vllm", "ev", "http://127.0.0.1:8000/v1", None).unwrap();
        let plain_prov = descriptor_provenance("ev", "http://127.0.0.1:8000/v1").unwrap();
        assert_ne!(loop_prov, plain_prov);
        assert_eq!(local_identity_guard_version("vllm", "http://127.0.0.1:8000/v1"), Some("rapid-mlx-identity-v1"));
        assert_eq!(local_identity_guard_version("sglang", "http://mlx.localhost:30000/v1"), Some("rapid-mlx-identity-v1"));
        assert_eq!(local_identity_guard_version("vllm", "https://remote.example/v1"), None);
        assert!(is_refresh_provider("agy"));
        assert!(is_refresh_provider("rapid-mlx"));
        assert!(!is_refresh_provider("google-antigravity"));
        assert!(!is_refresh_provider("google-gemini-cli"));
    }
}

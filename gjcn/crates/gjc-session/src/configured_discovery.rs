//! `models.yml` 사용자 공급자의 `/v1/models` 디스커버리와 암묵 로컬 공급자 4종(ollama·llama.cpp·lm-studio·omlx)의 디스커버리.
//! 원본 `coding-agent/src/config/model-registry.ts`의 설정·암묵 디스커버리
//! (`discoverableProviders`·`#addImplicitDiscoverableProviders`·`#loadCachedDiscoverableModels`·`#discoverProviderModels`·
//! `#discoverOllamaModels`·`#discoverLlamaCppModels`·`#discoverOpenAIModelsList`)를 옮긴 것이다.
//!
//! 흐름: ① 공급자에서 디스커버리 입력을 만든다(설정: 명시 `discovery` 또는 OpenAI 계열 `api`+`baseUrl`이면 암묵
//! `openai-models-list`; 암묵 4종: `implicit_input`이 env 주소를 정규화해 discoveryType=공급자명을 쓴다).
//! ② 레지스트리를 읽을 때 출처 지문이 맞는 `models.db` `model_cache` 행의 모델을 더한다. ③ `online-if-uncached`로
//! 새로 고친다: 신선+권위+출처 일치 행이면 요청하지 않고, 아니면 조회해 행을 쓴다. 조회에 실패하면 쓸 수 있는
//! 캐시 모델을 유지하고, 행이 없으면 비권위 빈 행을 남긴다(원본 `ModelManager.refresh`와 같다).
//!
//! 캐시 행 읽기·쓰기·병합 규칙은 `model_manager::resolve_provider_models`(원본 `ModelManager.refresh`)를 그대로 쓴다.
//!
//! 미구현(비목표): `discovery.type`을 models.yml에 명시한 `ollama`·`llama.cpp`·`lm-studio`·`omlx`·`vllm`·`sglang`·`models-dev`
//! 설정 공급자, `requestTransform`·`cacheRetention`, 런타임 공급자 재정의, 확장 `registerProvider`, `openaiCompat`(로컬 프록시)
//! 공급자. 저장 자격(`agent.db`)이 있는 공급자·`!명령` 키·환경 표 키는 원본의 인증 증거 식이 달라 재사용 불가 출처로 쓴다
//! (틀린 캐시를 쓰지 않는 쪽).

use crate::catalog::{self, ListedModel};
use crate::model_cache;
use crate::model_json::{ModelObj, js_stringify, num};
use crate::model_manager::{self, Http, ManagerOptions, ReqwestHttp, Strategy, UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS};
use crate::model_policy::{apply_final_codex_cap, apply_generated_model_policies, bundled_models, enrich_model_thinking, finalize_model_thinking};
use gjc_core::{Api, Model};
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// 원본 디스커버리 관리자의 캐시 수명(`24 * 60 * 60 * 1000`).
const CACHE_TTL_MS: i64 = 24 * 60 * 60 * 1000;
/// 원본 `MODELS_LIST_REQUEST_TIMEOUT_MS`(`ai/src/utils/discovery/openai-compatible.ts:16`).
const MODELS_LIST_TIMEOUT: Duration = Duration::from_millis(10_000);
/// 원본 `readBoundedModelsJson`의 1MB 상한.
const MAX_BODY: usize = 1_000_000;
/// 원본 `#normalizeOpenAIModelsListBaseUrl`의 기본 주소.
const DEFAULT_BASE_URL: &str = "http://127.0.0.1:1234/v1";

// ---------------------------------------------------------------------------
// 입력
// ---------------------------------------------------------------------------

/// `models.yml` 공급자 한 건에서 디스커버리가 쓰는 원본 설정.
#[derive(Debug, Clone, Default)]
pub struct ConfiguredSpec {
    /// 공급자 `api`.
    pub api: Option<String>,
    /// 공급자 `baseUrl`.
    pub base_url: Option<String>,
    /// 공급자 `headers`(해석 전 원문; 원본 디스커버리도 원문을 그대로 보낸다).
    pub headers: Vec<(String, String)>,
    /// 공급자 `compat`.
    pub compat: Option<Map<String, Value>>,
    /// 공급자 `discovery` 원본(없으면 암묵 디스커버리 판정).
    pub discovery: Option<Value>,
    /// `openaiCompat`가 있는가(로컬 프록시 공급자는 이 경로를 쓰지 않는다).
    pub openai_compat: bool,
    /// 정적 모델의 `api`(없으면 `None`). 우세 OpenAI 계열 api를 정한다.
    pub model_apis: Vec<Option<String>>,
    /// `modelOverrides`(소문자 id → 재정의 객체).
    pub model_overrides: Map<String, Value>,
    /// 공급자 `requestTransform`(발견 모델에 싣는다, 원본 `#normalizeDiscoverableModels`).
    pub request_transform: Option<gjc_core::RequestTransform>,
}
/// 원본 `ProviderOverride`(`model-registry.ts:1011`) 중 `gjc_core::Model`에 실리는 부분.
/// `api`·`apiKey`·`authHeader`·`transport`는 싣지 않는다(`authHeader: true`+`apiKey`의 Authorization
/// 주입은 openai·google 계열에서 원본이 `Cannot convert a symbol to a string`으로 멈추고 anthropic에서는 이미 Bearer가 나가
/// 요청이 같아서 따로 두지 않는다).
#[derive(Debug, Clone, Default)]
pub struct ProviderOverride {
    /// 공급자 `baseUrl`(없으면 `<NAME>_BASE_URL` 환경 값, `resolveProviderOverride`가 채운다).
    pub base_url: Option<String>,
    /// 공급자 `headers`(해석 전 원문; 번들 모델에 실을 때 레지스트리가 푼다).
    pub headers: Vec<(String, String)>,
    /// 공급자 `compat`에 `disableStrictTools`(와 `openaiCompat` 기본값)를 원본 순서로 합친 것.
    pub compat: Option<Map<String, Value>>,
    /// 공급자 `cacheRetention`(모델에 값이 없을 때만 쓴다).
    pub cache_retention: Option<gjc_core::model::CacheRetention>,
    /// 공급자 `streamIdleTimeoutMs`(openai-completions·openai-responses 모델에 값이 없을 때만 쓴다).
    pub stream_idle_timeout_ms: Option<u64>,
    /// 공급자 `requestTransform`(모델 값 뒤에 `mergeRequestTransform`으로 합친다).
    pub request_transform: Option<gjc_core::RequestTransform>,
}
impl ProviderOverride {
    /// 원본 `#mergeProviderOverride`(`model-registry.ts:6224`): 필드별 `??`로 뒤가 이기고, 헤더는
    /// `mergeCaseInsensitiveHeaders`(Authorization은 대소문자 무시로 하나), compat은 깊은 합치기다.
    pub fn merged(self, over: ProviderOverride) -> ProviderOverride {
        ProviderOverride {
            base_url: over.base_url.or(self.base_url),
            headers: merge_ci_headers(&self.headers, &over.headers),
            compat: match over.compat {
                Some(o) => merge_compat_obj(self.compat, Some(o)),
                None => self.compat,
            },
            cache_retention: over.cache_retention.or(self.cache_retention),
            stream_idle_timeout_ms: over.stream_idle_timeout_ms.or(self.stream_idle_timeout_ms),
            request_transform: gjc_core::RequestTransform::merge(self.request_transform.as_ref(), over.request_transform.as_ref()),
        }
    }
}
/// 원본 `mergeCaseInsensitiveHeaders`(`model-registry.ts:1777`): 뒤 조각이 이기되 Authorization은 대소문자 무시로 하나만 남긴다.
fn merge_ci_headers(base: &[(String, String)], over: &[(String, String)]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::with_capacity(base.len() + over.len());
    for (k, v) in base.iter().chain(over) {
        if k.eq_ignore_ascii_case("authorization") {
            out.retain(|(ek, _)| !ek.eq_ignore_ascii_case("authorization"));
        }
        if let Some(e) = out.iter_mut().find(|(ek, _)| ek == k) {
            e.1 = v.clone();
        } else {
            out.push((k.clone(), v.clone()));
        }
    }
    out
}
fn merge_compat_obj(base: Option<Map<String, Value>>, over: Option<Map<String, Value>>) -> Option<Map<String, Value>> {
    let b = base.map(Value::Object);
    let o = over.map(Value::Object);
    merge_compat(b.as_ref(), o.as_ref()).and_then(|v| v.as_object().cloned())
}
/// 원본 `#applyProviderTransportOverride`(`model-registry.ts:6239`)의 `Model`에 실리는 부분: `baseUrl` 덮기,
/// 헤더 합치기(재정의가 이기고 Authorization은 대소문자 무시로 하나), `mergeProviderCompat`으로 compat 합치기.
/// `headers`는 해석이 끝난 값이다. transport·requestTransform·cacheRetention·streamIdleTimeoutMs(뒤 둘과 requestTransform은 [`apply_provider_retention_idle`])와
/// `authHeader`+`apiKey`의 Authorization 주입은 `Model`에 필드가 없어 건너뛴다.
pub fn apply_provider_transport(lm: &mut ListedModel, base_url: Option<&str>, headers: &BTreeMap<String, String>, compat: Option<&Map<String, Value>>) {
    let Some(m) = &mut lm.model else { return };
    if let Some(b) = base_url {
        m.base_url = b.to_string();
    }
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("authorization") {
            m.headers.retain(|ek, _| !ek.eq_ignore_ascii_case("authorization"));
        }
        m.headers.insert(k.clone(), v.clone());
    }
    let over = compat.map(|c| Value::Object(c.clone()));
    if let Some(c) = merge_provider_compat(if m.compat.is_null() { None } else { Some(&m.compat) }, over.as_ref()) {
        m.compat = c;
    }
}

/// 원본 `#applyProviderTransportOverride`의 `cacheRetention: entry.cacheRetention ?? override.cacheRetention`과
/// `streamIdleTimeoutMs: entry.streamIdleTimeoutMs ?? (isRequestTransformApi(entry.api) ? override.streamIdleTimeoutMs : undefined)`.
/// `requestTransform: mergeRequestTransform(entry.requestTransform, override.requestTransform)`도 여기서 한다.
pub fn apply_provider_retention_idle(
    lm: &mut ListedModel,
    retention: Option<gjc_core::model::CacheRetention>,
    idle: Option<u64>,
    request_transform: Option<&gjc_core::RequestTransform>,
) {
    let Some(m) = &mut lm.model else { return };
    if m.cache_retention.is_none() {
        m.cache_retention = retention;
    }
    if m.stream_idle_timeout_ms.is_none() && is_request_transform_api(m.api) {
        m.stream_idle_timeout_ms = idle;
    }
    m.request_transform = gjc_core::RequestTransform::merge(m.request_transform.as_ref(), request_transform);
}

/// models.yml 정적 모델에서 직접 적은 필드(원본 `CustomModelOverlay`의 `undefined` 여부).
#[derive(Debug, Clone, Copy, Default)]
pub struct StaticSpec {
    pub name: bool,
    pub reasoning: bool,
    pub thinking: bool,
    pub input: bool,
    pub cost: bool,
    pub context_window: bool,
    pub max_tokens: bool,
}

/// 레지스트리가 풀어 주는 인증·주소 정보.
#[derive(Default)]
pub struct InputEnv {
    /// 요청에 실을 키(`peekApiKey`).
    pub api_key: Option<String>,
    /// `auth: none`.
    pub keyless: bool,
    /// `agent.db`에 이 공급자의 저장 자격이 있는가.
    pub has_stored_credential: bool,
    /// models.yml이 정한 키(`apiKey`가 `!명령`이 아니면 그 값, 아니면 `apiKeyEnv`의 값). 요청 키와 같을 때만 증거를 쓴다.
    pub yml_key: Option<String>,
    /// `#getProviderBaseUrlForDiscovery`의 환경·번들 갈래(공급자 `baseUrl`이 없을 때).
    pub fallback_base_url: Option<String>,
    /// 모델에 싣는 해석 끝난 공급자 헤더.
    pub resolved_headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default)]
struct DiscoveryCfg {
    /// 선언 순서 그대로(접두 매칭은 최장 일치, 동률은 먼저).
    api_by_model_prefix: Vec<(String, String)>,
    models_dev_provider: Option<String>,
    output_modalities: Option<Vec<String>>,
    input_modalities: Option<Vec<String>>,
}

/// 새로 고침·캐시 읽기 한 건의 입력(원본 `DiscoveryProviderConfig` + 인증 증거).
#[derive(Clone)]
pub struct ConfiguredInput {
    pub provider: String,
    /// 발견한 모델의 기본 api(공급자 `api` 또는 정적 모델의 우세 OpenAI 계열 api).
    pub api: String,
    /// `#effectiveDiscoveryProviderConfig`가 `/v1`로 정규화한 주소.
    pub base_url: String,
    pub headers: Vec<(String, String)>,
    pub compat: Option<Map<String, Value>>,
    cfg: DiscoveryCfg,
    /// 원본 `providerConfig.discovery.type`. 설정 공급자는 `openai-models-list` 또는 `rapid-mlx`, 암묵 로컬 공급자는
    /// `ollama`·`llama.cpp`·`lm-studio`·`omlx`·`rapid-mlx`다(출처 지문의 `discoveryType`과 조회기 분기에 쓴다).
    discovery_type: String,
    /// Set only by the registry's own implicit Rapid-MLX probe, never by models.yml.
    implicit_probe: bool,
    model_overrides: Map<String, Value>,
    api_key: Option<String>,
    keyless: bool,
    /// `None`이면 출처 지문을 만들 수 없다(재사용 불가 출처).
    auth_evidence: Option<String>,
    resolved_headers: BTreeMap<String, String>,
    request_transform: Option<gjc_core::RequestTransform>,
}

impl ConfiguredInput {
    pub fn discovery_type(&self) -> &str {
        &self.discovery_type
    }

    pub fn is_implicit_probe(&self) -> bool {
        self.implicit_probe
    }

    pub fn requires_wire_admission(&self) -> bool {
        self.discovery_type == "rapid-mlx" && self.implicit_probe
    }
}

/// Structured discovery error preserving timeout/transport codes while scrubbing secrets (#8194).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryError {
    pub name: String,
    pub message: String,
    pub code: Option<String>,
    pub transport_code: Option<String>,
}

impl DiscoveryError {
    pub fn scrubbed(&self, secrets: &[&str]) -> Self {
        Self {
            name: self.name.clone(),
            message: scrub_discovery_error(&self.message, secrets),
            code: self.code.clone(),
            transport_code: self.transport_code.clone(),
        }
    }
}

/// Scrub resolved credential material from a discovery failure message (#8194).
pub fn scrub_discovery_error(message: &str, secrets: &[&str]) -> String {
    let mut scrubbed = message.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            scrubbed = scrubbed.replace(secret, "[REDACTED]");
        }
    }
    scrubbed
}

impl std::fmt::Debug for ConfiguredInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfiguredInput").field("provider", &self.provider).field("api", &self.api).field("base_url", &self.base_url).finish_non_exhaustive()
    }
}

/// 원본 `OPENAI_FAMILY_APIS`(`model-registry.ts:390~`).
const OPENAI_FAMILY_APIS: [&str; 4] = ["openai-completions", "openai-responses", "openai-codex-responses", "azure-openai-responses"];

/// 원본 `isOpenAIFamilyApi`(`model-registry.ts:401`).
pub fn is_openai_family_api(api: &str) -> bool {
    OPENAI_FAMILY_APIS.contains(&api)
}

/// 원본 `dominantOpenAIFamilyModelApi`(`model-registry.ts:412`): 정적 모델 중 가장 많은 OpenAI 계열 api(동률은 먼저 나온 것).
pub fn dominant_openai_family_api(model_apis: &[Option<String>]) -> Option<String> {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for api in model_apis.iter().flatten() {
        if !is_openai_family_api(api) {
            continue;
        }
        match counts.iter_mut().find(|(a, _)| a == api) {
            Some((_, c)) => *c += 1,
            None => counts.push((api.as_str(), 1)),
        }
    }
    let mut best: Option<(&str, usize)> = None;
    for (api, count) in counts {
        if count > best.map_or(0, |b| b.1) {
            best = Some((api, count));
        }
    }
    best.map(|b| b.0.to_string())
}

fn parse_cfg(v: Option<&Value>) -> Option<(String, DiscoveryCfg)> {
    let mut cfg = DiscoveryCfg::default();
    let Some(Value::Object(o)) = v else { return Some(("openai-models-list".to_string(), cfg)) };
    let discovery_type = match o.get("type").and_then(Value::as_str) {
        Some(t @ ("openai-models-list" | "rapid-mlx")) => t.to_string(),
        _ => return None,
    };
    if let Some(Value::Object(map)) = o.get("apiByModelPrefix") {
        cfg.api_by_model_prefix = map.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect();
    }
    cfg.models_dev_provider = o.get("modelsDevProvider").and_then(Value::as_str).map(str::to_string);
    let list = |k: &str| o.get(k).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>());
    cfg.output_modalities = list("outputModalities");
    cfg.input_modalities = list("inputModalities");
    Some((discovery_type, cfg))
}

/// 설정 공급자에서 디스커버리 입력을 만든다. 디스커버리 대상이 아니면 `None`.
/// 원본 `#loadCustomModels`(`model-registry.ts:4195~4245`): 명시 `discovery`가 있으면 그대로, 없으면 `openaiCompat`가 아니고 vllm/sglang이
/// 아니며 providerApi(공급자 `api` ?? 정적 모델의 우세 OpenAI 계열 api)가 OpenAI 계열이고 `baseUrl`이 있을 때 `{type: "openai-models-list"}`.
pub fn build_input(provider: &str, spec: &ConfiguredSpec, env: InputEnv) -> Option<ConfiguredInput> {
    if spec.openai_compat {
        return None;
    }
    let provider_api = spec.api.clone().or_else(|| dominant_openai_family_api(&spec.model_apis))?;
    let implicit = spec.discovery.is_none() && provider != "vllm" && provider != "sglang" && is_openai_family_api(&provider_api) && spec.base_url.is_some();
    if spec.discovery.is_none() && !implicit {
        return None;
    }
    let (discovery_type, cfg) = parse_cfg(spec.discovery.as_ref())?;
    let base = spec.base_url.clone().or(env.fallback_base_url);
    let base_url = normalize_models_list_base_url(base.as_deref());
    let auth_evidence = if env.keyless {
        Some(model_manager::credentialless_evidence(provider))
    } else if env.has_stored_credential {
        None
    } else {
        match (&env.yml_key, &env.api_key) {
            (Some(k), Some(used)) if k == used => Some(model_manager::configured_auth_evidence(k)),
            _ => None,
        }
    };
    Some(ConfiguredInput {
        provider: provider.to_string(),
        api: provider_api,
        base_url,
        headers: spec.headers.clone(),
        compat: spec.compat.clone(),
        cfg,
        model_overrides: spec.model_overrides.clone(),
        api_key: env.api_key.filter(|k| !k.is_empty()),
        keyless: env.keyless,
        auth_evidence,
        resolved_headers: env.resolved_headers,
        discovery_type,
        implicit_probe: false,
        request_transform: spec.request_transform.clone(),
    })
}

/// 암묵 로컬 공급자 5종(ollama·llama.cpp·lm-studio·omlx·rapid-mlx)의 디스커버리 입력. 원본 `#addImplicitDiscoverableProviders`(`model-registry.ts:3993`)의
/// 공급자 설정에 `#effectiveDiscoveryProviderConfig`(5110)의 주소 정규화까지 적용한 결과다 — `resolved_base`는
/// env·기본값까지 해석한 주소 원문이다(호출자가 `OLLAMA_BASE_URL` 등을 읽어 준다).
///
/// `credentialless`가 거짓이면(저장·환경 자격이 하나라도 있으면, 원본 `#isCredentiallessProvider`의 반대)
/// 원본은 `authStorage.getProviderEvidenceGeneration`의 세대 해시를 쓰는데 그 식은 저장 자격 상태에 달려
/// 재현하지 않는다 — `auth_evidence`를 `None`으로 둬 재사용 불가 출처로 만든다(틀린 캐시를 쓰지 않는 쪽).
pub fn implicit_input(provider: &str, resolved_base: &str, api_key: Option<String>, credentialless: bool) -> Option<ConfiguredInput> {
    let (api, base_url) = match provider {
        "ollama" => ("openai-responses", crate::discovery::ollama_base(resolved_base)),
        "llama.cpp" => ("openai-responses", crate::discovery::llama_base(resolved_base)),
        "lm-studio" | "omlx" | "rapid-mlx" => ("openai-completions", normalize_models_list_base_url(Some(resolved_base))),
        _ => return None,
    };
    Some(ConfiguredInput {
        provider: provider.to_string(),
        api: api.to_string(),
        base_url,
        headers: Vec::new(),
        compat: None,
        cfg: DiscoveryCfg::default(),
        discovery_type: provider.to_string(),
        implicit_probe: provider == "rapid-mlx",
        model_overrides: Map::new(),
        api_key: api_key.filter(|k| !k.is_empty()),
        keyless: credentialless,
        auth_evidence: credentialless.then(|| model_manager::credentialless_evidence(provider)),
        resolved_headers: BTreeMap::new(),
        request_transform: None,
    })
}

/// 원본 `#normalizeOpenAIModelsListBaseUrl`(`model-registry.ts:6164`): 경로 끝에 `/v1`을 보장하고 해시를 뗀다.
pub fn normalize_models_list_base_url(base_url: Option<&str>) -> String {
    let raw = base_url.filter(|b| !b.is_empty()).unwrap_or(DEFAULT_BASE_URL);
    match reqwest::Url::parse(raw) {
        Ok(mut u) => {
            let trimmed = u.path().trim_end_matches('/').to_string();
            let path = if trimmed.ends_with("/v1") { if trimmed.is_empty() { "/v1".to_string() } else { trimmed } } else { format!("{trimmed}/v1") };
            u.set_path(&path);
            u.set_fragment(None);
            let s = u.to_string();
            s.strip_suffix('/').map(str::to_string).unwrap_or(s)
        }
        Err(_) => raw.to_string(),
    }
}

// ---------------------------------------------------------------------------
// 출처 지문
// ---------------------------------------------------------------------------

/// 원본 `REUSABLE_DISCOVERY_HEADER_NAMES`(`model-registry.ts:1269`).
const REUSABLE_HEADER_NAMES: [&str; 9] = ["accept", "content-type", "openai-organization", "openai-project", "x-organization-id", "x-project-id", "x-routing-id", "x-tenant-id", "x-workspace-id"];

/// 원본 `isSensitiveDiscoveryHeader`(`model-registry.ts:1280`): 허용 목록 밖 헤더는 값을 저장하지 않는다(자격이 실릴 수 있다).
pub fn is_sensitive_discovery_header(name: &str) -> bool {
    !REUSABLE_HEADER_NAMES.contains(&name.to_lowercase().as_str())
}

fn sorted_pairs(pairs: &[(String, String)]) -> Vec<(String, String)> {
    let mut v = pairs.to_vec();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

fn pair_array(pairs: Vec<(String, String)>, lower_name: bool) -> Value {
    Value::Array(pairs.into_iter().map(|(k, v)| Value::Array(vec![Value::from(if lower_name { k.to_lowercase() } else { k }), Value::from(v)])).collect())
}

fn string_array_sorted(v: &[String]) -> Value {
    let mut s = v.to_vec();
    s.sort();
    Value::Array(s.into_iter().map(Value::from).collect())
}

/// 원본 `fingerprintConfiguredDiscoveryRequestShape`(`model-registry.ts:1299`): 인증 증거·정규화한 주소·헤더·요청 모양의 sha256.
/// 쿼리·userinfo가 있는 주소, 허용 목록 밖 헤더가 있으면 `None`(재사용 불가).
pub fn fingerprint(input: &ConfiguredInput, auth_evidence: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(&input.base_url).ok()?;
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.query().is_some() {
        return None;
    }
    if input.headers.iter().any(|(k, _)| is_sensitive_discovery_header(k)) {
        return None;
    }
    let endpoint = model_manager::normalize_discovery_evidence_endpoint(&input.base_url);
    let mut ctx = Map::new();
    ctx.insert("authEvidence".into(), Value::from(auth_evidence));
    ctx.insert("endpoint".into(), Value::from(endpoint));
    ctx.insert("headers".into(), pair_array(sorted_pairs(&input.headers), true));
    ctx.insert("discoveryType".into(), Value::from(input.discovery_type.as_str()));
    ctx.insert("api".into(), Value::from(input.api.as_str()));
    ctx.insert("apiByModelPrefix".into(), pair_array(sorted_pairs(&input.cfg.api_by_model_prefix), false));
    ctx.insert("modelsDevProvider".into(), Value::from(input.cfg.models_dev_provider.clone().unwrap_or_default()));
    if let Some(o) = &input.cfg.output_modalities {
        ctx.insert("outputModalities".into(), string_array_sorted(o));
    }
    if let Some(i) = &input.cfg.input_modalities {
        ctx.insert("inputModalities".into(), string_array_sorted(i));
    }
    if input.discovery_type == "rapid-mlx" {
        let policy = if input.implicit_probe { "identity-required" } else { "operator-selected" };
        ctx.insert("rapidMlxAdmission".into(), Value::from(policy));
    }
    Some(model_manager::sha256_hex(&format!("gajae:model-discovery-provenance\0{}", js_stringify(&Value::Object(ctx)))))
}

fn expected_provenance(input: &ConfiguredInput) -> Option<String> {
    fingerprint(input, input.auth_evidence.as_deref()?)
}

// ---------------------------------------------------------------------------
// 보조: JSON 모델 다루기
// ---------------------------------------------------------------------------

fn st<'a>(m: &'a ModelObj, k: &str) -> &'a str {
    m.get(k).and_then(Value::as_str).unwrap_or("")
}

fn is_record(v: &Value) -> bool {
    v.is_object()
}

/// 원본 `mergeCompat`(`model-registry.ts:1559`): 객체끼리는 깊게 합치고 나머지는 뒤가 이긴다.
fn merge_compat(base: Option<&Value>, over: Option<&Value>) -> Option<Value> {
    let base = base.filter(|v| !v.is_null());
    let over = over.filter(|v| !v.is_null());
    match (base, over) {
        (None, o) => o.cloned(),
        (b, None) => b.cloned(),
        (Some(b), Some(o)) => {
            let (Some(bm), Some(om)) = (b.as_object(), o.as_object()) else { return Some(o.clone()) };
            let mut merged = bm.clone();
            for (k, ov) in om {
                let next = match bm.get(k) {
                    Some(bv) if is_record(bv) && is_record(ov) => merge_compat(Some(bv), Some(ov)).unwrap_or(Value::Null),
                    _ => ov.clone(),
                };
                merged.insert(k.clone(), next);
            }
            Some(Value::Object(merged))
        }
    }
}

/// 원본 `mergeProviderCompat`(`model-registry.ts:1575`): 모델 쪽 명시적 `false` 선택은 공급자 쪽 `true`보다 앞선다.
fn merge_provider_compat(base: Option<&Value>, over: Option<&Value>) -> Option<Value> {
    let mut merged = merge_compat(base, over)?;
    let (Some(b), Some(o)) = (base.and_then(Value::as_object), over.and_then(Value::as_object)) else { return Some(merged) };
    for key in ["supportsResponsesSessionAffinity", "supportsReasoningEffort"] {
        if b.get(key) == Some(&Value::Bool(false)) && o.get(key).is_some_and(|v| !v.is_null())
            && let Some(m) = merged.as_object_mut()
        {
            m.insert(key.into(), Value::Bool(false));
        }
    }
    Some(merged)
}

fn set_opt(m: &mut ModelObj, key: &str, v: Option<Value>) {
    match v {
        Some(v) => {
            m.insert(key.into(), v);
        }
        None => {
            m.shift_remove(key);
        }
    }
}

/// 원본 `firstPositiveDiscoveryNumber`(`model-registry.ts:150`): 안전한 양의 정수(숫자 문자열 포함)만.
fn first_positive(values: &[Option<&Value>]) -> Option<u64> {
    for v in values.iter().flatten() {
        let n = match v {
            Value::Number(n) => n.as_f64(),
            Value::String(s) if !s.trim().is_empty() => s.trim().parse::<f64>().ok(),
            _ => None,
        };
        if let Some(n) = n
            && n.fract() == 0.0
            && n > 0.0
            && n <= 9_007_199_254_740_991.0
        {
            return Some(n as u64);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// 번들 참조(`resolveCustomModelReference`)
// ---------------------------------------------------------------------------

fn f(m: &ModelObj, k: &str) -> f64 {
    m.get(k).and_then(Value::as_f64).unwrap_or(0.0)
}

/// 원본 `shouldReplaceCustomReference`(`model-registry.ts:1920`).
fn should_replace_reference(existing: Option<&ModelObj>, candidate: &ModelObj) -> bool {
    let Some(existing) = existing else { return true };
    if f(candidate, "contextWindow") != f(existing, "contextWindow") {
        return f(candidate, "contextWindow") > f(existing, "contextWindow");
    }
    if f(candidate, "maxTokens") != f(existing, "maxTokens") {
        return f(candidate, "maxTokens") > f(existing, "maxTokens");
    }
    let cache = |m: &ModelObj| m.get("cost").is_some_and(|c| c.get("cacheRead").and_then(Value::as_f64).unwrap_or(0.0) > 0.0 || c.get("cacheWrite").and_then(Value::as_f64).unwrap_or(0.0) > 0.0);
    if cache(candidate) != cache(existing) {
        return cache(candidate);
    }
    st(existing, "provider") != "openai" && st(candidate, "provider") == "openai"
}

/// 원본 `buildCustomReferenceMap`(`model-registry.ts:1932`): 번들 전체 공급자의 모델 id별 대표 모델.
fn reference_map() -> &'static HashMap<String, ModelObj> {
    static MAP: OnceLock<HashMap<String, ModelObj>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut providers: Vec<&str> = Vec::new();
        for m in catalog::bundled() {
            if providers.last() != Some(&m.provider.as_str()) && !providers.contains(&m.provider.as_str()) {
                providers.push(m.provider.as_str());
            }
        }
        let mut map: HashMap<String, ModelObj> = HashMap::new();
        for provider in providers {
            for model in bundled_models(provider) {
                let id = st(&model, "id").to_string();
                if should_replace_reference(map.get(&id), &model) {
                    map.insert(id, model);
                }
            }
        }
        map
    })
}

/// 원본 `getCustomReferenceCandidateIds`(`model-registry.ts:1946`).
fn reference_candidates(model_id: &str) -> Vec<String> {
    static MINIMAX: OnceLock<Option<Regex>> = OnceLock::new();
    let re = MINIMAX.get_or_init(|| Regex::new(r"(?i)^minimax-m(\d+(?:\.\d+)*)$").ok());
    let trimmed = model_id.trim().to_string();
    let mut queue: Vec<String> = match re.as_ref().and_then(|r| r.captures(&trimmed)) {
        Some(c) => vec![format!("MiniMax-M{}", &c[1]), trimmed.clone()],
        None => vec![trimmed.clone()],
    };
    if let Some(slash) = trimmed.rfind('/')
        && slash < trimmed.len() - 1
    {
        let leaf = trimmed[slash + 1..].trim().to_string();
        if !leaf.is_empty() && leaf != trimmed {
            queue.push(leaf);
        }
    }
    let mut seen: Vec<String> = Vec::new();
    let mut index = 0;
    while index < queue.len() {
        let candidate = queue[index].trim().to_string();
        index += 1;
        if candidate.is_empty() || seen.contains(&candidate) {
            continue;
        }
        seen.push(candidate.clone());
        for suffix in [":cloud", "-cloud"] {
            if candidate.to_lowercase().ends_with(suffix) {
                queue.push(candidate[..candidate.len() - suffix.len()].to_string());
            }
        }
        let dashed = candidate.replace(':', "-");
        if dashed != candidate {
            queue.push(dashed);
        }
    }
    seen
}

/// 원본 `resolveCustomModelReference`(`model-registry.ts:1987`).
pub fn custom_reference(model_id: &str) -> Option<&'static ModelObj> {
    let map = reference_map();
    reference_candidates(model_id).iter().find_map(|c| map.get(c))
}

// ---------------------------------------------------------------------------
// api 판정
// ---------------------------------------------------------------------------

/// 원본 `detectDiscoveredApiFamily`(`ai/src/utils/discovery/openai-compatible.ts:89`).
pub fn detect_api_family(id: &str, owned_by: &str) -> Option<&'static str> {
    static RES: OnceLock<[Option<Regex>; 4]> = OnceLock::new();
    let r = RES.get_or_init(|| {
        [
            Regex::new(r"(?i)\banthropic\b").ok(),
            Regex::new(r"(?i)\b(openai|open-ai)\b").ok(),
            Regex::new(r"(?i)(^|[/:])claude[-.]").ok(),
            Regex::new(r"(?i)(^|[/:])(gpt[-.]?|o[1-9]|codex|text-|chatgpt|davinci|dall-e|gpt-image|whisper|tts-)").ok(),
        ]
    });
    if r[0].as_ref().is_some_and(|re| re.is_match(owned_by)) {
        return Some("anthropic-messages");
    }
    if r[1].as_ref().is_some_and(|re| re.is_match(owned_by)) {
        return Some("openai-completions");
    }
    if r[2].as_ref().is_some_and(|re| re.is_match(id)) {
        return Some("anthropic-messages");
    }
    if r[3].as_ref().is_some_and(|re| re.is_match(id)) {
        return Some("openai-completions");
    }
    None
}

/// 원본 `resolveModelApiFromDiscovery`(`model-registry.ts:529`): 접두 라우팅 → 응답 항목의 계열 판정 → 공급자 기본 api.
fn resolve_model_api(provider_api: &str, cfg: &DiscoveryCfg, model_id: &str, owned_by: &str) -> String {
    let normalized = model_id.to_lowercase();
    let mut matched_len: i64 = -1;
    let mut prefix_api: Option<&str> = None;
    for (prefix, api) in &cfg.api_by_model_prefix {
        let p = prefix.to_lowercase();
        if normalized.starts_with(&p) && p.encode_utf16().count() as i64 > matched_len {
            prefix_api = Some(api);
            matched_len = p.encode_utf16().count() as i64;
        }
    }
    if let Some(a) = prefix_api {
        return a.to_string();
    }
    match detect_api_family(model_id, owned_by) {
        Some("anthropic-messages") => "anthropic-messages".to_string(),
        Some(_) if is_openai_family_api(provider_api) => provider_api.to_string(),
        Some(_) => "openai-completions".to_string(),
        None => provider_api.to_string(),
    }
}

// ---------------------------------------------------------------------------
// 조회·변환
// ---------------------------------------------------------------------------

/// 원본 `admitsAdvertisedModalities`(`model-registry.ts:479`).
fn admits_modalities(allowed: Option<&Vec<String>>, advertised: Option<&Value>) -> bool {
    let Some(allowed) = allowed else { return true };
    advertised.and_then(Value::as_array).is_some_and(|a| !a.is_empty() && a.iter().all(|m| m.as_str().is_some_and(|s| allowed.iter().any(|x| x == s))))
}

/// 원본 `advertisedDiscoveryInput`(`e9765ff542`): `input_modalities` 또는 `capabilities.input_modalities`에서
/// 모델이 광고한 입력 모달리티를 읽는다(비어 있거나 문자열 배열이 아니면 `None`으로 참조 모델에 폴백).
fn advertised_discovery_input(item: &Map<String, Value>) -> Option<Value> {
    let advertised = item
        .get("input_modalities")
        .and_then(Value::as_array)
        .or_else(|| item.get("capabilities").and_then(Value::as_object).and_then(|c| c.get("input_modalities")).and_then(Value::as_array))?;
    if advertised.is_empty() || !advertised.iter().all(Value::is_string) {
        return None;
    }
    if advertised.iter().any(|m| m.as_str() == Some("image")) {
        Some(serde_json::json!(["text", "image"]))
    } else {
        Some(serde_json::json!(["text"]))
    }
}

const EFFORT_ORDER: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];

/// 원본 `#extractEndpointReasoningEffort`(`model-registry.ts:5766`): 응답이 알린 `reasoning_efforts`를 thinking·compat로 옮긴다.
/// 공급자 compat의 `supportsReasoningEffort`가 참일 때만 본다.
fn endpoint_reasoning_effort(item: &Map<String, Value>, supports: bool) -> Option<(Value, Value)> {
    if !supports {
        return None;
    }
    let efforts = item.get("reasoning_efforts")?.as_array()?;
    if efforts.is_empty() {
        return None;
    }
    let mut parsed: Vec<(String, bool)> = Vec::new();
    let mut default_effort: Option<String> = None;
    for e in efforts {
        let Some(o) = e.as_object() else { continue };
        let Some(value) = o.get("value").and_then(Value::as_str).map(str::to_lowercase).filter(|v| !v.is_empty()) else { continue };
        let is_default = o.get("default") == Some(&Value::Bool(true));
        parsed.push((value.clone(), is_default));
        if is_default {
            default_effort = Some(value);
        }
    }
    if parsed.is_empty() {
        return None;
    }
    let mut map = Map::new();
    let mut mapped: Vec<(&'static str, String)> = Vec::new();
    for (value, _) in &parsed {
        let base = value.strip_suffix("-think").unwrap_or(value);
        let Some(level) = EFFORT_ORDER.iter().find(|l| **l == base) else { continue };
        if !map.contains_key(*level) {
            map.insert((*level).into(), Value::from(value.as_str()));
        }
        mapped.push((level, value.clone()));
    }
    if mapped.is_empty() {
        return None;
    }
    let supported: Vec<&str> = EFFORT_ORDER.iter().copied().filter(|l| mapped.iter().any(|(m, _)| m == l)).collect();
    let (Some(&min), Some(&max)) = (supported.first(), supported.last()) else {
        return None;
    };
    let mut default_level: Option<&str> = None;
    if let Some(d) = &default_effort
        && let Some((m, _)) = mapped.iter().find(|(_, o)| o == d)
        && supported.contains(m)
    {
        default_level = Some(m);
    }
    let default_level = default_level.unwrap_or_else(|| {
        if supported.contains(&"medium") {
            "medium"
        } else {
            supported.get(supported.len() / 2).copied().unwrap_or(min)
        }
    });
    let mut thinking = Map::new();
    thinking.insert("mode".into(), Value::from("effort"));
    thinking.insert("minLevel".into(), Value::from(min));
    thinking.insert("maxLevel".into(), Value::from(max));
    thinking.insert("defaultLevel".into(), Value::from(default_level));
    thinking.insert("levels".into(), Value::Array(supported.iter().map(|s| Value::from(*s)).collect()));
    let mut compat = Map::new();
    compat.insert("reasoningEffortMap".into(), Value::Object(map));
    Some((Value::Object(thinking), Value::Object(compat)))
}

fn strip_url_query(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(mut u) if u.query().is_some() => {
            u.set_query(None);
            u.to_string()
        }
        _ => url.to_string(),
    }
}

/// 원본 `#stripUrlUserinfo`(`model-registry.ts:3924`): 파싱이 안 되면 버린다.
fn strip_userinfo(url: &str) -> Option<String> {
    match reqwest::Url::parse(url) {
        Ok(mut u) => {
            if u.username().is_empty() && u.password().is_none() {
                return Some(url.to_string());
            }
            let _ = u.set_username("");
            let _ = u.set_password(None);
            Some(u.to_string())
        }
        Err(_) => None,
    }
}

/// 원본 `#sanitizeDiscoverableModelsForCache`(`model-registry.ts:3917`): 캐시에는 헤더·쿼리를 남기지 않는다.
fn sanitize_for_cache(mut m: ModelObj) -> ModelObj {
    m.shift_remove("headers");
    m.shift_remove("streamIdleTimeoutMs");
    if let Some(base) = m.get("baseUrl").and_then(Value::as_str) {
        let stripped = strip_url_query(base);
        m.insert("baseUrl".into(), Value::from(stripped));
    }
    m
}

/// 원본 `#discoverOpenAIModelsList`(`model-registry.ts:5933`): `/models`를 조회해 모델 객체 목록으로 바꾼다.
fn discover_models_list(http: &dyn Http, input: &ConfiguredInput) -> Result<Vec<ModelObj>, String> {
    let base_url = normalize_models_list_base_url(Some(&input.base_url));
    let mut url = reqwest::Url::parse(&base_url).map_err(|e| e.to_string())?;
    let path = format!("{}/models", url.path().trim_end_matches('/'));
    url.set_path(&path);
    let mut headers: Vec<(String, String)> = input.headers.clone();
    if let Some(key) = input.api_key.as_deref().filter(|k| !input.keyless && *k != "lm-studio-local" && *k != "N/A")
        && !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
    {
        headers.push(("Authorization".into(), format!("Bearer {key}")));
    }
    let no_redirect = matches!(input.discovery_type.as_str(), "rapid-mlx" | "vllm" | "sglang");
    let hardened_local = no_redirect && gjc_ai::loopback_transport::is_loopback_endpoint_url(&base_url);
    let timeout = if hardened_local { Duration::from_millis(500) } else { MODELS_LIST_TIMEOUT };
    let resp = if no_redirect {
        http.get_no_redirect(url.as_str(), &headers, timeout, Some(MAX_BODY))?
    } else {
        http.get(url.as_str(), &headers, timeout, Some(MAX_BODY))?
    };
    if !(200..300).contains(&resp.status) {
        return Err(format!("HTTP {} from {}", resp.status, input.provider));
    }
    let payload: Value = serde_json::from_slice(&resp.body).map_err(|_| "Malformed OpenAI models-list response".to_string())?;
    let Some(items) = payload.get("data").and_then(Value::as_array) else { return Err("Malformed OpenAI models-list response".into()) };
    let provider_compat = input.compat.as_ref().map(|c| Value::Object(c.clone()));
    let supports_effort = input.compat.as_ref().and_then(|c| c.get("supportsReasoningEffort")) == Some(&Value::Bool(true));
    let mut out = Vec::new();
    for item in items {
        let Some(item) = item.as_object() else { continue };
        let Some(raw_id) = item.get("id").and_then(Value::as_str).filter(|s| catalog::is_safe_model_id(s)) else { continue };
        if !admits_modalities(input.cfg.output_modalities.as_ref(), item.get("output_modalities")) || !admits_modalities(input.cfg.input_modalities.as_ref(), item.get("input_modalities")) {
            continue;
        }
        if input.discovery_type == "rapid-mlx" && input.implicit_probe && !gjc_ai::model_family::is_rapid_mlx_catalog_record(item) {
            continue;
        }
        let id = raw_id.trim().to_string();
        let reference = custom_reference(&id);
        let raw_name = item.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        let name = if !raw_name.is_empty() && catalog::is_safe_model_id(raw_name) { raw_name.to_string() } else { reference.map_or_else(|| id.clone(), |r| st(r, "name").to_string()) };
        let discovered_max = first_positive(&[item.get("max_completion_tokens"), item.get("max_tokens"), item.get("max_output_tokens")]);
        let owned_by = item.get("owned_by").and_then(Value::as_str).unwrap_or("");
        let api = resolve_model_api(&input.api, &input.cfg, raw_id, owned_by);
        let endpoint = endpoint_reasoning_effort(item, supports_effort);
        let has_endpoint = endpoint.is_some();
        let ref_ctx = reference.and_then(|r| r.get("contextWindow"));
        let unk_ctx = Value::from(UNK_CONTEXT_WINDOW as u64);
        let context_window = first_positive(&[item.get("max_model_len"), item.get("context_length"), item.get("context_window"), item.get("max_context_length"), ref_ctx, Some(&unk_ctx)]).unwrap_or(UNK_CONTEXT_WINDOW as u64);
        let ref_compat = reference.and_then(|r| r.get("compat"));
        // 원본 `providerConfig.provider === "omlx"`의 기본 compat·reasoning·thinking 고정값.
        let omlx = input.provider == "omlx";
        let defaults = if omlx {
            serde_json::json!({"supportsStore": false, "supportsDeveloperRole": false, "supportsReasoningEffort": true, "thinkingFormat": "qwen-chat-template", "reasoningContentField": "reasoning_content"})
        } else {
            serde_json::json!({"supportsStore": false, "supportsDeveloperRole": false, "supportsReasoningEffort": false})
        };
        let inner = merge_provider_compat(provider_compat.as_ref(), ref_compat);
        let compat = merge_compat(merge_provider_compat(Some(&defaults), inner.as_ref()).as_ref(), endpoint.as_ref().map(|e| &e.1));

        let mut m = ModelObj::new();
        m.insert("id".into(), Value::from(id.as_str()));
        m.insert("name".into(), Value::from(name));
        m.insert("api".into(), Value::from(api));
        m.insert("provider".into(), Value::from(input.provider.as_str()));
        m.insert("baseUrl".into(), Value::from(base_url.as_str()));
        m.insert("reasoning".into(), Value::Bool(omlx || has_endpoint || reference.and_then(|r| r.get("reasoning")).and_then(Value::as_bool).unwrap_or(false)));
        set_opt(&mut m, "thinking", if omlx { Some(serde_json::json!({"mode": "effort", "minLevel": "low", "maxLevel": "high", "defaultLevel": "medium"})) } else if let Some(e) = &endpoint { Some(e.0.clone()) } else { reference.and_then(|r| r.get("thinking")).filter(|v| !v.is_null()).cloned() });
        m.insert(
            "input".into(),
            advertised_discovery_input(item)
                .or_else(|| reference.and_then(|r| r.get("input")).filter(|v| !v.is_null()).cloned())
                .unwrap_or_else(|| serde_json::json!(["text"])),
        );
        set_opt(&mut m, "output", reference.and_then(|r| r.get("output")).filter(|v| !v.is_null()).cloned());
        m.insert("cost".into(), reference.and_then(|r| r.get("cost")).filter(|v| !v.is_null()).cloned().unwrap_or_else(|| serde_json::json!({"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0})));
        m.insert("contextWindow".into(), num(context_window as f64));
        let max_tokens = discovered_max.map(|v| v as f64).or_else(|| reference.and_then(|r| r.get("maxTokens")).and_then(Value::as_f64)).unwrap_or(UNK_MAX_TOKENS);
        m.insert("maxTokens".into(), num(max_tokens));
        set_opt(
            &mut m,
            "maxTokensSource",
            if discovered_max.is_none() { reference.and_then(|r| r.get("maxTokensSource")).filter(|v| !v.is_null()).cloned() } else { Some(Value::from("discovered")) },
        );
        set_opt(&mut m, "compat", compat);
        let m = if has_endpoint { m } else { enrich_model_thinking(m) };
        out.push(m);
    }
    let out = apply_overrides_to_list(&input.model_overrides, out);
    // 원본 `#discoverModelsByProviderType`: openai-models-list만 빈 목록을 실패로 센다(lm-studio·omlx는 빈 목록도 성공).
    if out.is_empty() && input.discovery_type == "openai-models-list" {
        return Err("returned no models".into());
    }
    Ok(out)
}

/// 원본 `isRequestTransformApi`(`model-registry.ts:439`): `requestTransform`·`streamIdleTimeoutMs`를 받는 api.
pub fn is_request_transform_api(api: Api) -> bool {
    matches!(api, Api::OpenAiCompletions | Api::OpenAiResponses)
}

// ---------------------------------------------------------------------------
// modelOverrides(`applyModelOverride`)
// ---------------------------------------------------------------------------

/// 원본 `applyModelOverride`(`model-registry.ts:1623`)의 JSON 판. 지원하지 않는 필드(`streamIdleTimeoutMs`·`cacheRetention`)는 뺀다.
pub fn apply_model_override(model: &mut ModelObj, ov: &Map<String, Value>) {
    for key in ["name", "reasoning", "thinking", "input", "output", "contextPromotionTarget", "wireModelId", "premiumMultiplier"] {
        if let Some(v) = ov.get(key).filter(|v| !v.is_null()) {
            model.insert(key.into(), v.clone());
        }
    }
    if let Some(ctx) = ov.get("contextWindow").and_then(Value::as_f64).filter(|v| *v > 0.0 && v.is_finite()) {
        model.insert("contextWindow".into(), num(ctx));
    }
    if let Some(mt) = ov.get("maxTokens").and_then(Value::as_f64).filter(|v| v.fract() == 0.0 && *v > 0.0 && *v <= 9_007_199_254_740_991.0) {
        model.insert("maxTokens".into(), num(mt));
        model.insert("maxTokensSource".into(), Value::from("configured"));
    }
    if let Some(cost) = ov.get("cost").and_then(Value::as_object) {
        let mut merged = Map::new();
        for k in ["input", "output", "cacheRead", "cacheWrite"] {
            let v = cost.get(k).filter(|v| !v.is_null()).cloned().or_else(|| model.get("cost").and_then(|c| c.get(k)).cloned()).unwrap_or(Value::from(0));
            merged.insert(k.into(), v);
        }
        model.insert("cost".into(), Value::Object(merged));
    }
    if let Some(h) = ov.get("headers").and_then(Value::as_object) {
        let mut merged = model.get("headers").and_then(Value::as_object).cloned().unwrap_or_default();
        for (k, v) in h {
            merged.insert(k.clone(), v.clone());
        }
        model.insert("headers".into(), Value::Object(merged));
    }
    // 원본 `result.requestTransform = mergeRequestTransform(model.requestTransform, override.requestTransform)`.
    let base_rt = model.get("requestTransform").and_then(gjc_core::RequestTransform::from_json);
    let over_rt = ov.get("requestTransform").and_then(gjc_core::RequestTransform::from_json);
    if let Some(rt) = gjc_core::RequestTransform::merge(base_rt.as_ref(), over_rt.as_ref()) {
        model.insert("requestTransform".into(), rt.to_json());
    }
    let compat = merge_compat(model.get("compat"), ov.get("compat"));
    set_opt(model, "compat", compat);
    let has_effort_map = model.get("compat").and_then(|c| c.get("reasoningEffortMap")).and_then(Value::as_object).is_some_and(|m| !m.is_empty());
    if !has_effort_map {
        let taken = std::mem::take(model);
        *model = enrich_model_thinking(taken);
    }
}

fn override_for<'a>(overrides: &'a Map<String, Value>, id: &str) -> Option<&'a Map<String, Value>> {
    overrides.get(&id.to_lowercase()).and_then(Value::as_object)
}

/// 원본 `#applyProviderModelOverrides`(`model-registry.ts:6205`).
fn apply_overrides_to_list(overrides: &Map<String, Value>, models: Vec<ModelObj>) -> Vec<ModelObj> {
    if overrides.is_empty() {
        return models;
    }
    models
        .into_iter()
        .map(|mut m| {
            if let Some(ov) = override_for(overrides, st(&m, "id")).cloned() {
                apply_model_override(&mut m, &ov);
            }
            m
        })
        .collect()
}
/// 원본 `applyModelOverride`의 `gjc_core::Model` 판 + `#restoreDeclaredThinking`·`#finalizeModels`의 thinking 단계.
/// `declared`는 `#restoreDeclaredThinking`이 되살리는 선언 thinking 원문이다: 덮어쓰기에 `thinking`이 있으면 그것이 앞서고,
/// 없으면 `declared`(정적 models.yml이 적은 값, 번들·발견 모델은 이미 정한 `model.thinking`)를 쓴다.
/// `Model`에 필드가 없는 키(`output`·`contextPromotionTarget`·`premiumMultiplier`)는 목록 표현에서도
/// 버려지므로 JSON 판과 같이 적용하지 않는다. `streamIdleTimeoutMs`는 openai-completions·openai-responses 모델에만 싣는다.
pub fn apply_override_to_model(m: &mut Model, ov: &Map<String, Value>, declared: Option<Value>) {
    if let Some(v) = ov.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        m.name = v.to_string();
    }
    if let Some(v) = ov.get("reasoning").and_then(Value::as_bool) {
        m.reasoning = v;
    }
    if let Some(v) = ov.get("input").and_then(Value::as_array) {
        m.input = v.iter().filter_map(Value::as_str).map(str::to_string).collect();
    }
    if let Some(r) = ov.get("cacheRetention").and_then(Value::as_str).and_then(gjc_core::model::CacheRetention::parse) {
        m.cache_retention = Some(r);
    }
    if let Some(t) = ov.get("streamIdleTimeoutMs").and_then(Value::as_u64)
        && is_request_transform_api(m.api)
    {
        m.stream_idle_timeout_ms = Some(t);
    }
    if let Some(ctx) = ov.get("contextWindow").and_then(Value::as_f64).filter(|v| *v > 0.0 && v.is_finite()) {
        m.context_window = ctx as u64;
    }
    if let Some(mt) = ov.get("maxTokens").and_then(Value::as_f64).filter(|v| v.fract() == 0.0 && *v > 0.0 && *v <= 9_007_199_254_740_991.0) {
        m.max_tokens = mt as u64;
        m.max_tokens_configured = true;
    }
    if let Some(cost) = ov.get("cost").and_then(Value::as_object) {
        let keep = |k: &str, cur: f64| cost.get(k).and_then(Value::as_f64).unwrap_or(cur);
        m.cost.input = keep("input", m.cost.input);
        m.cost.output = keep("output", m.cost.output);
        m.cost.cache_read = keep("cacheRead", m.cost.cache_read);
        m.cost.cache_write = keep("cacheWrite", m.cost.cache_write);
    }
    if let Some(h) = ov.get("headers").and_then(Value::as_object) {
        for (k, v) in h {
            if let Some(s) = v.as_str() {
                m.headers.insert(k.clone(), s.to_string());
            }
        }
    }
    if let Some(c) = merge_compat(if m.compat.is_null() { None } else { Some(&m.compat) }, ov.get("compat")) {
        m.compat = c;
    }
    if let Some(w) = ov.get("wireModelId").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        m.wire_model_id = Some(w.to_string());
    }
    // 원본 `applyModelOverride`(`model-registry.ts:1661`): 값이 있으면 덮는다.
    if let Some(t) = ov.get("contextPromotionTarget").and_then(Value::as_str) {
        m.context_promotion_target = Some(t.to_string());
    }
    let over_rt = ov.get("requestTransform").and_then(gjc_core::RequestTransform::from_json);
    m.request_transform = gjc_core::RequestTransform::merge(m.request_transform.as_ref(), over_rt.as_ref());
    let declared = ov.get("thinking").filter(|v| !v.is_null()).cloned().or(declared);
    m.thinking = finalize_thinking(m, declared);
}

/// 원본 `#applyModelOverrides`(`model-registry.ts:6482`)의 `ListedModel` 판. `model`이 있으면 `Model`에 적용한 뒤 목록
/// 필드를 다시 맞추고, 해석 불가 api의 항목(`model` 없음)은 목록 필드만 덮는다.
pub fn apply_override_to_listed(lm: &mut ListedModel, ov: &Map<String, Value>) {
    if let Some(m) = lm.model.as_mut() {
        let declared = m.thinking.as_ref().map(thinking_to_value);
        apply_override_to_model(m, ov, declared);
        lm.name = m.name.clone();
        lm.context_window = m.context_window;
        lm.max_tokens = m.max_tokens;
        lm.reasoning = m.reasoning;
        lm.images = m.supports_images();
        lm.cost_input = m.cost.input;
        lm.cost_cache_read = m.cost.cache_read;
        lm.thinking = m.thinking.clone();
        lm.thinking_levels = m.thinking.as_ref().map(|t| t.levels.clone()).unwrap_or_default();
        if let Some(t) = ov.get("thinking").filter(|v| !v.is_null()) {
            lm.explicit_levels = t.get("levels").is_some();
        }
        if lm.thinking.is_none() {
            lm.explicit_levels = false;
        }
        return;
    }
    if let Some(v) = ov.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        lm.name = v.to_string();
    }
    if let Some(v) = ov.get("reasoning").and_then(Value::as_bool) {
        lm.reasoning = v;
        // 원본 enrich: reasoning을 끄면 thinking도 사라진다.
        if !v {
            lm.thinking = None;
            lm.thinking_levels = Vec::new();
            lm.explicit_levels = false;
        }
    }
    if let Some(a) = ov.get("input").and_then(Value::as_array) {
        lm.images = a.iter().any(|x| x.as_str() == Some("image"));
    }
    if let Some(ctx) = ov.get("contextWindow").and_then(Value::as_f64).filter(|v| *v > 0.0 && v.is_finite()) {
        lm.context_window = ctx as u64;
    }
    if let Some(mt) = ov.get("maxTokens").and_then(Value::as_f64).filter(|v| v.fract() == 0.0 && *v > 0.0 && *v <= 9_007_199_254_740_991.0) {
        lm.max_tokens = mt as u64;
    }
    if let Some(cost) = ov.get("cost").and_then(Value::as_object) {
        if let Some(v) = cost.get("input").and_then(Value::as_f64) {
            lm.cost_input = v;
        }
        if let Some(v) = cost.get("cacheRead").and_then(Value::as_f64) {
            lm.cost_cache_read = v;
        }
    }
    if let Some(t) = ov.get("thinking").filter(|v| !v.is_null()) {
        lm.thinking = catalog::thinking_of(t);
        lm.thinking_levels = lm.thinking.as_ref().map(|x| x.levels.clone()).unwrap_or_default();
        lm.explicit_levels = t.get("levels").is_some();
    }
}

// ---------------------------------------------------------------------------
// 후처리·목록 표현
// ---------------------------------------------------------------------------

/// 원본 `#applyProviderCompat` + `#normalizeDiscoverableModels` + `#applyProviderModelOverrides`(`model-registry.ts:3897~3935`, 6205).
/// `from_cache`면 원본 `#loadCachedDiscoverableModels`처럼 생성 정책도 다시 적용한다.
fn post_process(models: Vec<ModelObj>, input: &ConfiguredInput, from_cache: bool) -> Vec<ModelObj> {
    let provider_compat = input.compat.as_ref().map(|c| Value::Object(c.clone()));
    let live = Some(input.base_url.as_str());
    let mut out: Vec<ModelObj> = models
        .into_iter()
        .map(|mut m| {
            if provider_compat.is_some() {
                let compat = merge_compat(m.get("compat"), provider_compat.as_ref());
                set_opt(&mut m, "compat", compat);
            }
            // 원본 `#normalizeDiscoverableModels`: ollama 설정 api가 openai-responses면 openai-completions 모델의 api를 교정한다.
            if input.provider == "ollama" && input.api == "openai-responses" && st(&m, "api") == "openai-completions" {
                m.insert("api".into(), Value::from("openai-responses"));
            }
            // 원본 `#restoreLiveDiscoveryBaseUrl`: 같은 엔드포인트면 살아 있는 주소로 돌리고 userinfo는 뗀다.
            let model_base = m.get("baseUrl").and_then(Value::as_str).map(str::to_string);
            let restored = match (model_base.as_deref().filter(|b| !b.is_empty()), live.filter(|l| !l.is_empty())) {
                (Some(mb), Some(lb)) => {
                    let same = model_manager::normalize_discovery_evidence_endpoint(&strip_url_query(mb)) == model_manager::normalize_discovery_evidence_endpoint(&strip_url_query(lb));
                    strip_userinfo(if same { lb } else { mb })
                }
                (Some(mb), None) => strip_userinfo(mb),
                _ => model_base,
            };
            set_opt(&mut m, "baseUrl", restored.map(Value::from));
            // 원본: `requestTransform: providerConfig.requestTransform ? mergeRequestTransform(undefined, …) : undefined`.
            set_opt(&mut m, "requestTransform", input.request_transform.as_ref().map(gjc_core::RequestTransform::to_json));
            m
        })
        .collect();
    out = apply_overrides_to_list(&input.model_overrides, out);
    if from_cache {
        apply_generated_model_policies(&mut out);
    }
    out
}

/// 원본 `#applyHardcodedModelPolicies`(`model-registry.ts:6492`) → `#applyModelOverrides` → `#finalizeModels`의 enrich → 목록 표현.
fn to_listed(models: Vec<ModelObj>, input: &ConfiguredInput) -> Vec<ListedModel> {
    let mut out = Vec::new();
    for mut m in models {
        let id = st(&m, "id").to_string();
        if id == "gpt-5.4" && input.provider != "github-copilot" && input.provider != "jetbrains-junie" {
            let mut ov = override_for(&input.model_overrides, &id).cloned().unwrap_or_default();
            if !ov.get("contextWindow").is_some_and(|v| v.as_f64().is_some_and(|f| f > 0.0)) {
                ov.insert("contextWindow".into(), Value::from(1_000_000));
            }
            apply_model_override(&mut m, &ov);
        }
        if let Some(ov) = override_for(&input.model_overrides, &id).cloned() {
            apply_model_override(&mut m, &ov);
        }
        m.insert("provider".into(), Value::from(input.provider.as_str()));
        m.retain(|_, v| !v.is_null());
        // 원본 `#finalizeModels`: 캐시 행에는 thinking이 없고 `compat.reasoningEffortMap`만 남는다(끝점이 알린 단계).
        let m = finalize_model_thinking(m);
        let wire = m.get("wireModelId").and_then(Value::as_str).filter(|w| !w.is_empty()).map(str::to_string);
        let configured_max = m.get("maxTokensSource").and_then(Value::as_str) == Some("configured");
        let Some(mut lm) = catalog::convert_value(&Value::Object(m)) else { continue };
        if let Some(model) = lm.model.as_mut() {
            model.headers = input.resolved_headers.clone();
            model.wire_model_id = wire;
            model.max_tokens_configured = configured_max;
        }
        out.push(lm);
    }
    out
}

// ---------------------------------------------------------------------------
// 캐시 읽기·새로 고침
// ---------------------------------------------------------------------------

/// 원본 `#loadCachedDiscoverableModels`(`model-registry.ts:3833`): 신선도와 무관하게 출처 지문이 맞는 행의 모델만 쓴다.
pub fn cached_models(input: &ConfiguredInput, models_db: &Path) -> Vec<ListedModel> {
    to_listed(post_process(read_cached(input, models_db), input, true), input)
}

fn read_cached(input: &ConfiguredInput, models_db: &Path) -> Vec<ModelObj> {
    let Some(expected) = expected_provenance(input) else { return Vec::new() };
    let Some(cache) = model_cache::read_model_cache(&input.provider, CACHE_TTL_MS, model_manager::now_ms(), models_db, None) else { return Vec::new() };
    if cache.dynamic_model_ids.is_none() || cache.dynamic_model_provenance.as_deref() != Some(expected.as_str()) {
        return Vec::new();
    }
    let objs: Vec<ModelObj> = cache.models.iter().filter_map(|v| v.as_object().cloned()).collect();
    apply_final_codex_cap(objs)
}

/// 원본 `#discoverOllamaModels`·`#discoverLlamaCppModels`가 보내는 Bearer 키.
/// 자격이 필요한 공급자에서만 쓰고, 원본이 무시하는 두 고정 토큰(`DEFAULT_LOCAL_TOKEN`·`kNoAuth`)은 보내지 않는다.
fn implicit_bearer(input: &ConfiguredInput) -> Option<&str> {
    input.api_key.as_deref().filter(|k| !input.keyless && *k != "lm-studio-local" && *k != "N/A")
}

/// 원본 `#discoverProviderModels`(`model-registry.ts:4771`)를 전략에 따라 돈다.
/// `Strategy::Offline`일 때: 재사용 가능 출처가 없거나, 암묵 `rapid-mlx` 프로브처럼 와이어 입장이 필요한데
/// 현재 출처와 일치하는 캐시 행이 없으면 캐시 행을 게시하지 않고 빈 목록을 돌려준다(#7882).
pub fn refresh_with_strategy(http: Arc<dyn Http>, models_db: &Path, input: &ConfiguredInput, requested_strategy: Strategy) -> Vec<ListedModel> {
    if !input.keyless && input.api_key.is_none() {
        return to_listed(post_process(read_cached(input, models_db), input, false), input);
    }
    let reusable = expected_provenance(input);
    if requested_strategy == Strategy::Offline {
        let Some(expected) = reusable.as_deref() else {
            return Vec::new();
        };
        if input.requires_wire_admission() {
            let admitted = model_cache::read_model_cache(&input.provider, CACHE_TTL_MS, model_manager::now_ms(), models_db, None)
                .is_some_and(|c| c.dynamic_model_ids.is_some() && c.dynamic_model_provenance.as_deref() == Some(expected));
            if !admitted {
                return Vec::new();
            }
        }
    }
    let strategy = match requested_strategy {
        Strategy::Offline => Strategy::Offline,
        Strategy::Online => Strategy::Online,
        Strategy::OnlineIfUncached => {
            if reusable.is_some() {
                Strategy::OnlineIfUncached
            } else {
                Strategy::Online
            }
        }
    };
    let provenance = reusable.unwrap_or_else(|| format!("gajae:non-cacheable-configured:{}", uuid::Uuid::new_v4()));
    let fetch = {
        let http = http.clone();
        let input = input.clone();
        move || -> Option<Vec<ModelObj>> {
            let models = match input.discovery_type.as_str() {
                "ollama" => crate::discovery::ollama_model_objs(&input.base_url, implicit_bearer(&input))?,
                "llama.cpp" => crate::discovery::llama_cpp_model_objs(&input.base_url, implicit_bearer(&input))?,
                _ => discover_models_list(http.as_ref(), &input).ok()?,
            };
            Some(models.into_iter().map(sanitize_for_cache).collect())
        }
    };
    let options = ManagerOptions {
        provider_id: input.provider.clone(),
        static_models: Vec::new(),
        models_dev: None,
        fetch_dynamic: Some(Box::new(fetch)),
        cache_db_path: models_db.to_path_buf(),
        cache_dynamic_model_provenance: Some(provenance),
        discovery_user_agent: None,
        now: Box::new(model_manager::now_ms),
        cache_ttl_ms: CACHE_TTL_MS,
    };
    let resolution = model_manager::resolve_provider_models(&options, strategy);
    to_listed(post_process(resolution.models, input, false), input)
}

/// 원본 `#discoverProviderModels`(`model-registry.ts:4771`)를 `online-if-uncached`로 돈다. 지문이 없으면 `online`이다.
/// 키가 없는 공급자(자격 필요)는 조회하지 않고 쓸 수 있는 캐시 모델만 돌려준다(원본 `unauthenticated`).
/// 조회기는 `discovery_type`으로 고른다(원본 `#discoverModelsByProviderType`): `ollama`·`llama.cpp`는 전용 조회기,
/// 나머지는 OpenAI `/models` 목록이다.
pub fn refresh(http: Arc<dyn Http>, models_db: &Path, input: &ConfiguredInput) -> Vec<ListedModel> {
    refresh_with_strategy(http, models_db, input, Strategy::OnlineIfUncached)
}

/// 설정 공급자를 모두 새로 고친다(공급자마다 한 스레드, 원본 `Promise.all`).
pub fn refresh_all(models_db: &Path, inputs: &[ConfiguredInput]) -> Vec<ListedModel> {
    if inputs.is_empty() {
        return Vec::new();
    }
    let http: Arc<dyn Http> = Arc::new(ReqwestHttp);
    std::thread::scope(|s| {
        let handles: Vec<_> = inputs.iter().map(|i| s.spawn(|| refresh(http.clone(), models_db, i))).collect();
        handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
    })
}

// ---------------------------------------------------------------------------
// 정적 모델과 합치기
// ---------------------------------------------------------------------------

/// 원본 `#mergeCustomModels`(`model-registry.ts:3744`)의 같은 provider/id 갈래: models.yml이 직접 적은 필드는 정적이 이기고,
/// 적지 않은 필드는 발견한(또는 캐시) 모델의 값을 쓴다. `api`·`baseUrl`·`headers`·`compat`·`wireModelId`는 항상 정적이다.
pub fn overlay_static(existing: &Model, stat: &Model, spec: &StaticSpec) -> Model {
    let mut out = existing.clone();
    out.api = stat.api;
    out.base_url = stat.base_url.clone();
    out.headers = stat.headers.clone();
    out.compat = stat.compat.clone();
    out.wire_model_id = stat.wire_model_id.clone();
    out.request_transform = stat.request_transform.clone();
    out.stream_idle_timeout_ms = if is_request_transform_api(stat.api) { stat.stream_idle_timeout_ms.or(existing.stream_idle_timeout_ms) } else { None };
    if spec.name {
        out.name = stat.name.clone();
    } else if let Some(r) = custom_reference(&stat.id) {
        out.name = st(r, "name").to_string();
    }
    if spec.reasoning {
        out.reasoning = stat.reasoning;
    }
    if spec.thinking {
        out.thinking = stat.thinking.clone();
    }
    if spec.input {
        out.input = stat.input.clone();
    }
    if spec.cost {
        out.cost = stat.cost;
    }
    if spec.context_window {
        out.context_window = stat.context_window;
    }
    if spec.max_tokens {
        out.max_tokens = stat.max_tokens;
        out.max_tokens_configured = stat.max_tokens_configured;
    }
    // 원본 `#finalizeModels`: 합친 뒤 선언된 thinking(정적이 적었으면 그것, 아니면 발견한 값)으로 thinking을 다시 정한다.
    let declared = out.thinking.as_ref().map(thinking_to_value);
    out.thinking = finalize_thinking(&out, declared);
    out
}

/// [`ThinkingConfig`]를 원본 thinking 객체 모양으로 되돌린다(`minLevel`·`maxLevel`은 단계 목록의 양 끝).
fn thinking_to_value(t: &gjc_core::ThinkingConfig) -> Value {
    let mut o = Map::new();
    if let Some(mode) = &t.mode {
        o.insert("mode".into(), Value::from(mode.as_str()));
    }
    if let (Some(first), Some(last)) = (t.levels.first(), t.levels.last()) {
        o.insert("minLevel".into(), Value::from(first.as_str()));
        o.insert("maxLevel".into(), Value::from(last.as_str()));
        o.insert("levels".into(), Value::Array(t.levels.iter().map(|l| Value::from(l.as_str())).collect()));
    }
    if let Some(d) = &t.default_level {
        o.insert("defaultLevel".into(), Value::from(d.as_str()));
    }
    Value::Object(o)
}

/// 원본 `#finalizeModels`(`model-registry.ts:6353`)의 thinking 단계를 [`Model`]에 적용한다. `declared`는 되살린 선언 thinking 원문이다.
/// `reasoningEffortMap`이 있으면 그 키로, 없으면 `enrichModelThinking`으로 정한다(조절이 없는 전송이면 버리고, 없으면 추론).
pub fn finalize_thinking(model: &Model, declared: Option<Value>) -> Option<gjc_core::ThinkingConfig> {
    let mut obj = Map::new();
    obj.insert("id".into(), Value::from(model.id.as_str()));
    obj.insert("name".into(), Value::from(model.name.as_str()));
    obj.insert("api".into(), Value::from(model.api.as_str()));
    obj.insert("provider".into(), Value::from(model.provider.as_str()));
    obj.insert("baseUrl".into(), Value::from(model.base_url.as_str()));
    obj.insert("reasoning".into(), Value::Bool(model.reasoning));
    if !model.compat.is_null() {
        obj.insert("compat".into(), model.compat.clone());
    }
    if let Some(t) = declared {
        obj.insert("thinking".into(), t);
    }
    finalize_model_thinking(obj).get("thinking").and_then(catalog::thinking_of)
}

/// 원본 `#mergeResolvedModels`(`model-registry.ts:3621`)의 한 건: 발견한 한도가 `UNK_*`면 기존 값을 유지한다.
pub fn keep_known_limits(repl: &mut Model, existing: &Model) {
    if repl.context_window == UNK_CONTEXT_WINDOW as u64 {
        repl.context_window = existing.context_window;
    }
    if repl.max_tokens == UNK_MAX_TOKENS as u64 {
        repl.max_tokens = existing.max_tokens;
    }
}

/// 이 api 문자열이 해석 가능한 전송인가(시험·검증용).
pub fn api_supported(api: &str) -> bool {
    Api::parse(api).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn spec(api: Option<&str>, base: Option<&str>, models: &[Option<&str>]) -> ConfiguredSpec {
        ConfiguredSpec { api: api.map(str::to_string), base_url: base.map(str::to_string), model_apis: models.iter().map(|m| m.map(str::to_string)).collect(), ..Default::default() }
    }

    fn env(key: &str) -> InputEnv {
        InputEnv { api_key: Some(key.into()), yml_key: Some(key.into()), ..Default::default() }
    }

    fn input(api: &str, base: &str, key: &str) -> ConfiguredInput {
        build_input("hub", &spec(Some(api), Some(base), &[]), env(key)).unwrap()
    }

    #[test]
    fn 인증_증거와_출처_지문은_원본이_쓴_값과_같다() {
        // 원본 gjc-0.20.0이 격리 HOME에서 포트 45079 mock으로 쓴 `models.db` 행(`/tmp/cd-orig.json`)의 출처 지문.
        assert_eq!(model_manager::configured_auth_evidence("lit-key-123"), "d0fa6be1dce57d360bb54fe7e16a5178d204e1a0babbbf4fa9d0ff23fe0089d4");
        let a = input("openai-completions", "http://127.0.0.1:45079/v1", "lit-key-123");
        assert_eq!(expected_provenance(&a).unwrap(), "ff81cfdd54cafd78af3a51940211c07df4d5f8dd053338f715989873716f834d");
        // `/v1`이 없는 주소도 정규화해 같은 지문이다.
        let b = input("openai-completions", "http://127.0.0.1:45079", "lit-key-123");
        assert_eq!(expected_provenance(&b), expected_provenance(&a));
        let c = input("openai-completions", "http://127.0.0.1:45079/v1", "env-key-456");
        assert_eq!(expected_provenance(&c).unwrap(), "2edd502f43075afe9e95e244e7d656bcece46d45ac1e2ac0d8938e703cce61f6");
        let d = input("openai-responses", "http://127.0.0.1:45079/v1", "lit-key-123");
        assert_eq!(expected_provenance(&d).unwrap(), "3245d69468a33f7a44a243c8852c45b516dc92c39b47d95d0420d18bcf17d7ea");
    }

    #[test]
    fn 지문은_허용_헤더만_싣고_밖의_헤더나_쿼리면_없다() {
        let mut s = spec(Some("openai-completions"), Some("http://127.0.0.1:45079/v1"), &[]);
        s.headers = vec![("X-Tenant-Id".into(), "t1".into())];
        let allowed = build_input("hub", &s, env("lit-key-123")).unwrap();
        assert_eq!(expected_provenance(&allowed).unwrap(), "e361605e174ba19167689bc665c6e3423a7bd78b1e1e928c6da2925d235fe201");
        assert!(is_sensitive_discovery_header("X-Tenant"));
        assert!(is_sensitive_discovery_header("CF-Access-Jwt-Assertion"));
        assert!(!is_sensitive_discovery_header("X-Tenant-ID"));
        s.headers = vec![("X-Tenant".into(), "t1".into())];
        assert!(expected_provenance(&build_input("hub", &s, env("k")).unwrap()).is_none());
        let query = build_input("hub", &spec(Some("openai-completions"), Some("http://h:1/v1?x=1"), &[]), env("k")).unwrap();
        assert!(expected_provenance(&query).is_none());
        // 허용 헤더는 소문자 이름으로 지문에 들어가므로 대소문자만 다르면 같다.
        s.headers = vec![("x-tenant-id".into(), "t1".into())];
        assert_eq!(expected_provenance(&build_input("hub", &s, env("lit-key-123")).unwrap()), expected_provenance(&allowed));
    }

    #[test]
    fn 저장_자격이나_명령_키면_재사용_불가_출처다() {
        let s = spec(Some("openai-completions"), Some("http://h:1/v1"), &[]);
        let stored = build_input("hub", &s, InputEnv { has_stored_credential: true, ..env("k") }).unwrap();
        assert!(expected_provenance(&stored).is_none());
        let command = build_input("hub", &s, InputEnv { api_key: Some("out".into()), yml_key: None, ..Default::default() }).unwrap();
        assert!(expected_provenance(&command).is_none());
        let keyless = build_input("hub", &s, InputEnv { keyless: true, ..Default::default() }).unwrap();
        assert!(expected_provenance(&keyless).is_some());
    }

    #[test]
    fn 암묵_디스커버리는_openai_계열_api와_baseurl이_있을_때만_켜진다() {
        assert!(build_input("hub", &spec(Some("anthropic-messages"), Some("http://h/v1"), &[]), env("k")).is_none());
        assert!(build_input("hub", &spec(Some("openai-responses"), None, &[]), env("k")).is_none());
        assert!(build_input("vllm", &spec(Some("openai-completions"), Some("http://h/v1"), &[]), env("k")).is_none());
        assert!(build_input("hub", &ConfiguredSpec { openai_compat: true, ..spec(Some("openai-completions"), Some("http://h/v1"), &[]) }, env("k")).is_none());
        assert!(build_input("hub", &spec(Some("openai-responses"), Some("http://h/v1"), &[]), env("k")).is_some());
        // 모델별 api만 있으면 가장 많은 OpenAI 계열 api가 기본이다(동률은 먼저 나온 것).
        let m = [Some("anthropic-messages"), Some("openai-responses"), Some("openai-completions"), Some("openai-completions"), None];
        assert_eq!(dominant_openai_family_api(&m.iter().map(|a| a.map(str::to_string)).collect::<Vec<_>>()).as_deref(), Some("openai-completions"));
        let only_anthropic = [Some("anthropic-messages".to_string())];
        assert!(dominant_openai_family_api(&only_anthropic).is_none());
        assert_eq!(build_input("hub", &spec(None, Some("http://h/v1"), &m), env("k")).unwrap().api, "openai-completions");
        // 명시 discovery가 openai-models-list가 아니면 이 경로가 아니다.
        let explicit = ConfiguredSpec { discovery: Some(serde_json::json!({"type": "ollama"})), ..spec(Some("openai-completions"), Some("http://h/v1"), &[]) };
        assert!(build_input("hub", &explicit, env("k")).is_none());
        let explicit = ConfiguredSpec { discovery: Some(serde_json::json!({"type": "openai-models-list"})), ..spec(Some("openai-completions"), None, &[]) };
        assert_eq!(build_input("hub", &explicit, env("k")).unwrap().base_url, "http://127.0.0.1:1234/v1");
    }

    #[test]
    fn 기본_주소는_v1로_정규화하고_해시를_뗀다() {
        assert_eq!(normalize_models_list_base_url(Some("http://h:1")), "http://h:1/v1");
        assert_eq!(normalize_models_list_base_url(Some("http://h:1/v1/")), "http://h:1/v1");
        assert_eq!(normalize_models_list_base_url(Some("http://h:1/api#x")), "http://h:1/api/v1");
        assert_eq!(normalize_models_list_base_url(None), "http://127.0.0.1:1234/v1");
    }

    #[test]
    fn api_계열_판정은_접두_라우팅_소유자_id_순이다() {
        assert_eq!(detect_api_family("x", "Anthropic"), Some("anthropic-messages"));
        assert_eq!(detect_api_family("claude-3", ""), Some("anthropic-messages"));
        assert_eq!(detect_api_family("vendor/claude.5", ""), Some("anthropic-messages"));
        assert_eq!(detect_api_family("gpt-5", ""), Some("openai-completions"));
        assert_eq!(detect_api_family("text-embedding-3-small", ""), Some("openai-completions"));
        assert_eq!(detect_api_family("deepseek/deepseek-v4", "hub"), None);
        let cfg = DiscoveryCfg { api_by_model_prefix: vec![("deep".into(), "openai-responses".into()), ("deepseek/".into(), "anthropic-messages".into())], ..Default::default() };
        assert_eq!(resolve_model_api("openai-completions", &cfg, "deepseek/deepseek-v4", ""), "anthropic-messages");
        let none = DiscoveryCfg::default();
        assert_eq!(resolve_model_api("openai-responses", &none, "gpt-5", ""), "openai-responses");
        assert_eq!(resolve_model_api("anthropic-messages", &none, "gpt-5", ""), "openai-completions");
        assert_eq!(resolve_model_api("openai-responses", &none, "anthropic/claude-sonnet-4-6", ""), "anthropic-messages");
    }

    fn mock(handler: impl Fn(&str) -> (u16, String) + Send + 'static) -> (String, Arc<AtomicUsize>, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let reqs = Arc::new(Mutex::new(Vec::new()));
        let (h, r) = (hits.clone(), reqs.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                let mut buf = [0u8; 8192];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                h.fetch_add(1, Ordering::SeqCst);
                r.lock().unwrap().push(req);
                let (status, body) = handler(&path);
                let _ = write!(s, "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
        });
        (base, hits, reqs)
    }

    const LIST: &str = r#"{"data":[{"id":"gpt-5.5","owned_by":"hub"},{"id":"anthropic/claude-sonnet-4-6","context_length":1000000,"max_output_tokens":128000},{"id":"deepseek/deepseek-v4"},{"id":"text-embedding-3-small"},{"id":"bad\u0001id"}]}"#;

    #[test]
    fn 응답은_참조_모델과_알_수_없는_한도_anthropic_계열로_바뀐다() {
        let (base, _, reqs) = mock(|_| (200, LIST.to_string()));
        let i = input("openai-completions", &format!("{base}/v1"), "lit-key-123");
        let got = discover_models_list(&ReqwestHttp, &i).unwrap();
        let ids: Vec<&str> = got.iter().map(|m| st(m, "id")).collect();
        assert_eq!(ids, vec!["gpt-5.5", "anthropic/claude-sonnet-4-6", "deepseek/deepseek-v4", "text-embedding-3-small"], "안전하지 않은 id는 버리고 응답 순서를 지킨다");
        let by = |id: &str| got.iter().find(|m| st(m, "id") == id).unwrap();
        let sonnet = by("anthropic/claude-sonnet-4-6");
        assert_eq!(st(sonnet, "api"), "anthropic-messages");
        assert_eq!(st(sonnet, "name"), "Anthropic Sonnet 4.6");
        assert_eq!(f(sonnet, "contextWindow"), 1_000_000.0);
        assert_eq!(f(sonnet, "maxTokens"), 128_000.0);
        assert_eq!(st(sonnet, "maxTokensSource"), "discovered");
        assert_eq!(sonnet["thinking"]["mode"], "anthropic-adaptive");
        let gpt = by("gpt-5.5");
        assert_eq!((st(gpt, "name"), gpt["reasoning"].as_bool()), ("GPT-5.5", Some(true)));
        let unknown = by("deepseek/deepseek-v4");
        assert_eq!((f(unknown, "contextWindow"), f(unknown, "maxTokens")), (222_222.0, 8_888.0));
        assert_eq!(st(unknown, "api"), "openai-completions");
        assert_eq!(unknown["compat"], serde_json::json!({"supportsDeveloperRole": false, "supportsReasoningEffort": false, "supportsStore": false}));
        assert_eq!(st(unknown, "baseUrl"), format!("{base}/v1"));
        let request = reqs.lock().unwrap()[0].to_lowercase();
        assert!(request.starts_with("get /v1/models "), "{request}");
        assert!(request.contains("authorization: bearer lit-key-123"));
    }

    #[test]
    fn 공급자_compat의_reasoning_effort_참은_모델_쪽_거짓에_막힌다() {
        let (base, _, _) = mock(|_| (200, LIST.to_string()));
        let mut s = spec(Some("openai-responses"), Some(&format!("{base}/v1")), &[]);
        s.compat = serde_json::json!({"supportsReasoningEffort": true}).as_object().cloned();
        let i = build_input("hub", &s, env("k")).unwrap();
        let got = discover_models_list(&ReqwestHttp, &i).unwrap();
        assert!(got.iter().all(|m| m["compat"]["supportsReasoningEffort"] == Value::Bool(false)), "캐시에는 방어 병합 결과가 남는다");
        // 레지스트리 단계의 평범한 병합은 공급자 값이 이긴다.
        let done = post_process(got, &i, false);
        assert!(done.iter().all(|m| m["compat"]["supportsReasoningEffort"] == Value::Bool(true)));
    }

    fn bare_model(api: Api, base_url: &str, compat: Value) -> Model {
        Model {
            id: "m".into(),
            name: "m".into(),
            api,
            provider: "p".into(),
            base_url: base_url.into(),
            reasoning: true,
            input: vec!["text".into()],
            cost: Default::default(),
            context_window: 1000,
            max_tokens: 100,
            max_tokens_configured: false,
            headers: BTreeMap::new(),
            compat,
            thinking: None,
            wire_model_id: None,
            apply_patch_tool_type: None, is_oauth: false, long_context_pricing: None, cache_retention: None, stream_idle_timeout_ms: None, request_transform: None, context_promotion_target: None,
        }
    }

    #[test]
    fn 끝점_단계표가_있으면_그_키로_thinking을_다시_만든다() {
        // 원본 `#finalizeModels`: 캐시 행(thinking 없음)의 `reasoningEffortMap` 키가 단계가 된다. 기본은 medium, 없으면 가운데.
        let m = bare_model(Api::OpenAiResponses, "http://h/v1", serde_json::json!({"supportsReasoningEffort": false, "reasoningEffortMap": {"max": "max", "low": "low", "high": "high"}}));
        let t = finalize_thinking(&m, None).unwrap();
        assert_eq!(t.levels, ["low", "high", "max"]);
        assert_eq!(t.default_level.as_deref(), Some("high"));
        let m = bare_model(Api::OpenAiResponses, "http://h/v1", serde_json::json!({"reasoningEffortMap": {"low": "l", "medium": "m", "high": "h"}}));
        assert_eq!(finalize_thinking(&m, None).unwrap().default_level.as_deref(), Some("medium"));
        // 선언된 thinking이 있으면 그대로 둔다.
        let declared = serde_json::json!({"mode": "effort", "minLevel": "low", "maxLevel": "medium"});
        assert_eq!(finalize_thinking(&m, Some(declared)).unwrap().levels, ["low", "medium"]);
    }

    #[test]
    fn 단계표가_없으면_조절이_되는_추론_모델의_thinking을_추론한다() {
        // 운영 gpd-local 모양: 감사되지 않은 호스트라도 compat가 effort를 켜면 원본 `--list-models`는 minimal~xhigh를 보인다.
        let m = bare_model(Api::OpenAiCompletions, "http://10.0.0.1:8790/v1", serde_json::json!({"supportsReasoningEffort": true}));
        assert_eq!(finalize_thinking(&m, None).unwrap().levels, ["minimal", "low", "medium", "high", "xhigh"]);
        let off = bare_model(Api::OpenAiCompletions, "http://10.0.0.1:8790/v1", serde_json::json!({"supportsReasoningEffort": false}));
        assert!(finalize_thinking(&off, Some(serde_json::json!({"mode": "effort", "minLevel": "low", "maxLevel": "high"}))).is_none());
    }

    #[test]
    fn 새로_고침은_캐시_행을_쓰고_신선하면_다시_요청하지_않는다() {
        let (base, hits, _) = mock(|_| (200, LIST.to_string()));
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("models.db");
        let i = input("openai-completions", &format!("{base}/v1"), "lit-key-123");
        let http: Arc<dyn Http> = Arc::new(ReqwestHttp);
        let first = refresh(http.clone(), &db, &i);
        assert_eq!(first.len(), 4);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let row = model_cache::read_model_cache("hub", CACHE_TTL_MS, model_manager::now_ms(), &db, None).unwrap();
        assert!(row.authoritative && row.fresh);
        assert_eq!(row.dynamic_model_provenance, expected_provenance(&i));
        assert_eq!(row.dynamic_model_ids.as_deref().map(<[String]>::len), Some(4));
        // 신선 + 권위 + 출처 일치: 요청하지 않는다.
        let second = refresh(http.clone(), &db, &i);
        assert_eq!(second.len(), 4);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        // 읽기 경로도 같은 행을 쓴다.
        assert_eq!(cached_models(&i, &db).len(), 4);
        // 키가 다르면 출처가 달라 캐시를 안 쓴다(읽기) / 다시 조회한다(새로 고침).
        let other = input("openai-completions", &format!("{base}/v1"), "other-key");
        assert!(cached_models(&other, &db).is_empty());
        let _ = refresh(http, &db, &other);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn 조회_실패면_출처가_맞는_캐시_모델을_유지한다() {
        let ok = Arc::new(AtomicUsize::new(1));
        let o = ok.clone();
        let (base, hits, _) = mock(move |_| if o.load(Ordering::SeqCst) == 1 { (200, LIST.to_string()) } else { (500, "{}".into()) });
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("models.db");
        let i = input("openai-completions", &format!("{base}/v1"), "k");
        let http: Arc<dyn Http> = Arc::new(ReqwestHttp);
        assert_eq!(refresh(http.clone(), &db, &i).len(), 4);
        // 같은 행을 5분보다 오래된 것처럼 만들 수는 없으니, 지문이 없는 입력으로 새 출처를 만들어 실패 경로를 본다.
        ok.store(0, Ordering::SeqCst);
        let mut s = spec(Some("openai-completions"), Some(&format!("{base}/v1")), &[]);
        s.headers = vec![("X-Secret".into(), "v".into())];
        let unreusable = build_input("hub", &s, env("k")).unwrap();
        assert!(refresh(http.clone(), &db, &unreusable).is_empty(), "재사용 불가 출처는 다른 출처의 행을 믿지 않는다");
        assert!(hits.load(Ordering::SeqCst) >= 2);
        // 재사용 가능한 입력은 실패해도 쓸 수 있는 행(같은 출처)의 모델을 유지한다.
        let hits_before = hits.load(Ordering::SeqCst);
        assert_eq!(refresh(http, &db, &i).len(), 4);
        assert_eq!(hits.load(Ordering::SeqCst), hits_before, "행이 신선·권위라 요청하지 않는다");
    }

    #[test]
    fn modalities_목록은_분류할_수_없거나_밖인_행을_거른다() {
        let body = r#"{"data":[{"id":"a","output_modalities":["text"]},{"id":"b","output_modalities":["image"]},{"id":"c"}]}"#;
        let (base, _, _) = mock(move |_| (200, body.to_string()));
        let mut s = ConfiguredSpec { discovery: Some(serde_json::json!({"type": "openai-models-list", "outputModalities": ["text"]})), ..spec(Some("openai-completions"), Some(&format!("{base}/v1")), &[]) };
        s.model_overrides = Map::new();
        let i = build_input("hub", &s, env("k")).unwrap();
        let got = discover_models_list(&ReqwestHttp, &i).unwrap();
        assert_eq!(got.iter().map(|m| st(m, "id")).collect::<Vec<_>>(), vec!["a"]);
    }

    #[test]
    fn 정적_모델은_직접_적은_필드만_이기고_나머지는_발견한_값을_쓴다() {
        let stat = Model { id: "static-one".into(), name: "Static One".into(), api: Api::OpenAiResponses, provider: "hub".into(), base_url: "http://h/v1".into(), reasoning: false, input: vec!["text".into()], cost: Default::default(), context_window: 128_000, max_tokens: 16_384, max_tokens_configured: false, headers: Default::default(), compat: Value::Null, thinking: None, wire_model_id: None, apply_patch_tool_type: None, is_oauth: false, long_context_pricing: None, cache_retention: None, stream_idle_timeout_ms: None, request_transform: None, context_promotion_target: None };
        let found = Model { api: Api::OpenAiCompletions, name: "static-one".into(), context_window: 222_222, max_tokens: 8_888, ..stat.clone() };
        let merged = overlay_static(&found, &stat, &StaticSpec { name: true, ..Default::default() });
        assert_eq!((merged.api, merged.name.as_str(), merged.context_window, merged.max_tokens), (Api::OpenAiResponses, "Static One", 222_222, 8_888));
        let mut repl = found.clone();
        keep_known_limits(&mut repl, &stat);
        assert_eq!((repl.context_window, repl.max_tokens), (128_000, 16_384), "알 수 없는 한도는 기존 값을 유지한다");
        let explicit = overlay_static(&found, &stat, &StaticSpec { context_window: true, max_tokens: true, ..Default::default() });
        assert_eq!((explicit.context_window, explicit.max_tokens), (128_000, 16_384));
    }

    #[test]
    fn model_overrides는_이름과_컨텍스트를_덮고_다시_적용된다() {
        let mut s = spec(Some("openai-responses"), Some("http://h/v1"), &[]);
        s.model_overrides = serde_json::json!({"gpt-5.5": {"name": "Hub GPT", "contextWindow": 400000}}).as_object().cloned().unwrap();
        let i = build_input("hub", &s, env("k")).unwrap();
        let mut m = ModelObj::new();
        for (k, v) in [("id", "gpt-5.5"), ("name", "GPT-5.5"), ("api", "openai-responses"), ("provider", "hub"), ("baseUrl", "http://h/v1")] {
            m.insert(k.into(), Value::from(v));
        }
        m.insert("reasoning".into(), Value::Bool(true));
        m.insert("input".into(), serde_json::json!(["text", "image"]));
        m.insert("cost".into(), serde_json::json!({"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}));
        m.insert("contextWindow".into(), Value::from(1_000_000));
        m.insert("maxTokens".into(), Value::from(130_000));
        let listed = to_listed(vec![m], &i);
        assert_eq!((listed[0].name.as_str(), listed[0].context_window), ("Hub GPT", 400_000));
    }

    #[test]
    fn 암묵_공급자의_출처_지문은_원본이_쓴_값과_같다() {
        // 원본 gjc-0.20.0이 쓴 `models.db` 행의 출처 지문(운영 사본 `/tmp/lmcp-h`·`/tmp/mc-probe-*-orig`).
        let l = implicit_input("llama.cpp", "http://127.0.0.1:8080", None, true).unwrap();
        assert_eq!(expected_provenance(&l).unwrap(), "d210910e280038803e5f47771f767c64333e6381f80c5f5c1531297bd7dca39f");
        let o = implicit_input("omlx", "http://127.0.0.1:8080/v1", None, true).unwrap();
        assert_eq!(expected_provenance(&o).unwrap(), "27d661e8b926def07efa903f3b4f9e42940fb729492a1f886c593fc541ea146d");
        let ol = implicit_input("ollama", "http://127.0.0.1:11434", None, true).unwrap();
        assert_eq!(expected_provenance(&ol).unwrap(), "97db84524b7d575e1ff935383cf2319760b03e8758f35116989b5e7d65de53de");
        let lm = implicit_input("lm-studio", "http://127.0.0.1:1234/v1", None, true).unwrap();
        assert_eq!(expected_provenance(&lm).unwrap(), "aeeaad04f731866d0eeef9447a9ddd797ad8aea03dae4a1099db43d152aaaec4");
        // `/v1`이 없는 주소도 정규화해 같은 지문이고, userinfo는 재사용 불가다.
        let o2 = implicit_input("omlx", "http://127.0.0.1:8080", None, true).unwrap();
        assert_eq!(expected_provenance(&o2), expected_provenance(&o));
        let user = implicit_input("lm-studio", "http://user@127.0.0.1:1234/v1", None, true).unwrap();
        assert!(expected_provenance(&user).is_none());
        // 저장 자격이 있는 공급자는 증거가 없어 지문도 없다(재사용 불가 출처).
        let keyed = implicit_input("ollama", "http://127.0.0.1:11434", Some("k".into()), false).unwrap();
        assert!(expected_provenance(&keyed).is_none());
    }

    #[test]
    fn 암묵_llama_cpp는_행을_쓰고_신선_행은_다시_두드리지_않는다() {
        let (base, hits, _) = mock(|path| match path {
            "/models" => (200, r#"{"data":[{"id":"/m/q.gguf"}]}"#.into()),
            "/props" => (200, r#"{"default_generation_settings":{"n_ctx":4096},"modalities":{"vision":true}}"#.into()),
            _ => (404, "{}".into()),
        });
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("models.db");
        let i = implicit_input("llama.cpp", &base, None, true).unwrap();
        let http: Arc<dyn Http> = Arc::new(ReqwestHttp);
        let first = refresh(http.clone(), &db, &i);
        assert_eq!(first.len(), 1);
        assert_eq!((first[0].context_window, first[0].max_tokens, first[0].images, first[0].api.as_str()), (4096, 4096, true, "openai-responses"));
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        let row = model_cache::read_model_cache("llama.cpp", CACHE_TTL_MS, model_manager::now_ms(), &db, None).unwrap();
        assert!(row.authoritative && row.fresh);
        assert_eq!(row.static_fingerprint, "empty");
        assert_eq!(row.dynamic_model_provenance.as_deref(), expected_provenance(&i).as_deref());
        assert_eq!(row.dynamic_model_ids.as_deref().map(<[String]>::len), Some(1));
        // 캐시 모델 객체는 원본 행과 같은 키 순서·값이다.
        let m = &row.models[0];
        let keys: Vec<&str> = m.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["id", "name", "api", "provider", "baseUrl", "reasoning", "input", "cost", "contextWindow", "maxTokens", "compat"]);
        assert_eq!(m["input"], serde_json::json!(["text", "image"]));
        // 신선 + 권위 + 출처 일치: 두 번째는 요청하지 않는다(서버가 꺼져 있어도 같은 목록이다).
        let second = refresh(http.clone(), &db, &i);
        assert_eq!(second.len(), 1);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(cached_models(&i, &db).len(), 1);
    }

    #[test]
    fn 암묵_공급자는_조회가_실패해도_비권위_빈_행을_남긴다() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("models.db");
        let i = implicit_input("llama.cpp", "http://127.0.0.1:1", None, true).unwrap();
        let http: Arc<dyn Http> = Arc::new(ReqwestHttp);
        assert!(refresh(http, &db, &i).is_empty());
        // 원본이 서버 없는 첫 실행에 남기는 행과 같다(version 6·비권위·빈 ids·정상 지문·빈 모델).
        let row = model_cache::read_model_cache("llama.cpp", CACHE_TTL_MS, model_manager::now_ms(), &db, None).unwrap();
        assert!(!row.authoritative && row.fresh);
        assert_eq!(row.static_fingerprint, "empty");
        assert_eq!(row.dynamic_model_ids.as_deref().map(<[String]>::len), Some(0));
        assert_eq!(row.dynamic_model_provenance.as_deref(), expected_provenance(&i).as_deref());
        assert!(row.models.is_empty());
    }

    #[test]
    fn omlx는_고정_thinking과_compat를_lm_studio는_없이_단다() {
        let (base, _, _) = mock(|_| (200, r#"{"data":[{"id":"x"},{"id":"y","max_model_len":"32768","max_tokens":1024}]}"#.into()));
        let i = implicit_input("omlx", &base, None, true).unwrap();
        let got = discover_models_list(&ReqwestHttp, &i).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!((f(&got[0], "contextWindow"), f(&got[0], "maxTokens")), (222_222.0, 8_888.0));
        assert_eq!((f(&got[1], "contextWindow"), f(&got[1], "maxTokens")), (32_768.0, 1_024.0));
        assert_eq!(got[0]["reasoning"], Value::Bool(true));
        assert_eq!(got[0]["thinking"]["minLevel"], Value::from("low"));
        assert_eq!(got[0]["thinking"]["maxLevel"], Value::from("high"));
        assert_eq!(got[0]["compat"]["supportsReasoningEffort"], Value::Bool(true));
        assert_eq!(got[0]["compat"]["thinkingFormat"], Value::from("qwen-chat-template"));
        assert_eq!(got[0]["compat"]["reasoningContentField"], Value::from("reasoning_content"));
        let lm = implicit_input("lm-studio", &base, None, true).unwrap();
        let got = discover_models_list(&ReqwestHttp, &lm).unwrap();
        assert_eq!(got[0]["reasoning"], Value::Bool(false));
        assert!(!got[0].contains_key("thinking"));
        assert_eq!(got[0]["compat"]["supportsReasoningEffort"], Value::Bool(false));
    }

    #[test]
    fn lm_studio의_빈_목록도_권위_행으로_남는다() {
        let (base, _, _) = mock(|_| (200, r#"{"data":[]}"#.into()));
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("models.db");
        let i = implicit_input("lm-studio", &base, None, true).unwrap();
        let http: Arc<dyn Http> = Arc::new(ReqwestHttp);
        assert!(refresh(http, &db, &i).is_empty());
        let row = model_cache::read_model_cache("lm-studio", CACHE_TTL_MS, model_manager::now_ms(), &db, None).unwrap();
        assert!(row.authoritative && row.fresh && row.models.is_empty());
        assert_eq!(row.dynamic_model_ids.as_deref().map(<[String]>::len), Some(0));
        assert_eq!(row.dynamic_model_provenance.as_deref(), expected_provenance(&i).as_deref());
    }

    #[test]
    fn advertised_input_modalities_drive_discovered_model_input() {
        let body = r#"{"data":[
            {"id":"top-level-vision","input_modalities":["text","image"]},
            {"id":"nested-vision","capabilities":{"input_modalities":["text","image"]}},
            {"id":"text-only-override","input_modalities":["text"]},
            {"id":"invalid-empty","input_modalities":[]},
            {"id":"invalid-non-string","input_modalities":["text",42]}
        ]}"#;
        let (base, _, _) = mock(move |_| (200, body.to_string()));
        let i = input("openai-completions", &format!("{base}/v1"), "k");
        let got = discover_models_list(&ReqwestHttp, &i).unwrap();
        let by = |id: &str| got.iter().find(|m| st(m, "id") == id).unwrap();
        assert_eq!(by("top-level-vision")["input"], serde_json::json!(["text", "image"]));
        assert_eq!(by("nested-vision")["input"], serde_json::json!(["text", "image"]));
        assert_eq!(by("text-only-override")["input"], serde_json::json!(["text"]));
        assert_eq!(by("invalid-empty")["input"], serde_json::json!(["text"]));
        assert_eq!(by("invalid-non-string")["input"], serde_json::json!(["text"]));
    }

    #[test]
    fn rapid_mlx_implicit_requires_identity_while_explicit_trusts_operator() {
        let body = r#"{"data":[
            {"id":"mlx-community/Qwen3.5-4B-MLX-4bit","context_window":32768,"reasoning_parser":"qwen3"},
            {"id":"bare-vllm-model","owned_by":"vllm"}
        ]}"#;
        let (base, _, _) = mock(move |_| (200, body.to_string()));
        let implicit = implicit_input("rapid-mlx", &base, None, true).unwrap();
        assert!(implicit.requires_wire_admission());
        let implicit_got = discover_models_list(&ReqwestHttp, &implicit).unwrap();
        assert_eq!(implicit_got.iter().map(|m| st(m, "id")).collect::<Vec<_>>(), vec!["mlx-community/Qwen3.5-4B-MLX-4bit"]);

        let explicit_spec = ConfiguredSpec {
            discovery: Some(serde_json::json!({"type": "rapid-mlx"})),
            ..spec(Some("openai-completions"), Some(&format!("{base}/v1")), &[])
        };
        let explicit = build_input("rapid-mlx", &explicit_spec, InputEnv { keyless: true, ..Default::default() }).unwrap();
        assert!(!explicit.requires_wire_admission());
        let explicit_got = discover_models_list(&ReqwestHttp, &explicit).unwrap();
        assert_eq!(explicit_got.iter().map(|m| st(m, "id")).collect::<Vec<_>>(), vec!["mlx-community/Qwen3.5-4B-MLX-4bit", "bare-vllm-model"]);
        assert_ne!(expected_provenance(&implicit), expected_provenance(&explicit));

        // Offline refresh with implicit probe refuses a cache written under operator-selected provenance.
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("models.db");
        let http: Arc<dyn Http> = Arc::new(ReqwestHttp);
        assert_eq!(refresh(http.clone(), &db, &explicit).len(), 2);
        assert!(refresh_with_strategy(http, &db, &implicit, Strategy::Offline).is_empty());
    }

    #[test]
    fn scrub_discovery_error_redacts_secrets_and_preserves_codes() {
        let err = DiscoveryError {
            name: "TimeoutError".into(),
            message: "request to https://api.example.com?key=sk-secret-123 timed out using tok-999".into(),
            code: Some("ETIMEDOUT".into()),
            transport_code: Some("TIMEOUT".into()),
        };
        let scrubbed = err.scrubbed(&["sk-secret-123", "", "tok-999"]);
        assert_eq!(scrubbed.name, "TimeoutError");
        assert_eq!(scrubbed.code.as_deref(), Some("ETIMEDOUT"));
        assert_eq!(scrubbed.transport_code.as_deref(), Some("TIMEOUT"));
        assert!(!scrubbed.message.contains("sk-secret-123"));
        assert!(!scrubbed.message.contains("tok-999"));
        assert!(scrubbed.message.contains("[REDACTED]"));
    }
}

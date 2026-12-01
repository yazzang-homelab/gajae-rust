//! 원본 `PROVIDER_DESCRIPTORS`(`ai/src/provider-models/descriptors.ts`) 중 일부 공급자의 동적 모델 조회기.
//! 계약: [`fetcher`]는 이 파일이 맡은 공급자가 아니면 `None`, 맡았지만 동적 조회가 없으면(예: 키 없음) `Some(None)`.
//!
//! 미구현(`Http`가 GET만 지원해 옮기지 못한 부분):
//! - `ollama-cloud`: `fetchWithRetry`의 지연 재시도(2s·5s·10s, 최대 5회)와 `/api/show` POST 메타데이터
//!   (`capabilities`·`model_info`로 추론·시야·컨텍스트·`thinking` 보강). 참조 번들 폴백 경로만 있다.
//! - `xiaomi` 계열: `throwOnStatus`(401/403 즉시 실패) — 공통 조회가 상태 코드를 삼키므로 인증 실패도
//!   다음 리전 주소를 시도한다.

use crate::catalog;
use crate::model_json::{ModelObj, num};
use crate::model_manager::{
    Entry, FetchOpts, Http, MAX_MODELS_RESPONSE_BYTES, MODELS_LIST_TIMEOUT, ModelFetcher,
    ModelsDev, anthropic_discovery_headers, cost_obj, fetch_openai_compatible_models,
    locale_compare, map_with_bundled_reference, nf, obj, reference_map, st, to_model_name,
    to_positive,
};
use crate::model_policy::bundled_models;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// 이 파일이 맡은 공급자 id.
/// 공통 변환 뒤 공급자별로 모델을 더 고치는 함수.
type PostMap<'a> = Box<dyn Fn(&Entry, &mut ModelObj) + Send + Sync + 'a>;

pub(crate) const PROVIDERS: &[&str] = &[
    "alibaba-token-plan",
    "ollama-cloud",
    "cloudflare-ai-gateway",
    "kimi-code",
    "synthetic",
    "venice",
    "litellm",
    "moonshot",
    "xiaomi",
    "xiaomi-token-plan-ams",
    "xiaomi-token-plan-cn",
    "xiaomi-token-plan-sgp",
];

const ALIBABA_TOKEN_PLAN_BASE_URL: &str =
    "https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1";
const CLOUDFLARE_AI_GATEWAY_BASE_URL: &str =
    "https://gateway.ai.cloudflare.com/v1/<account>/<gateway>/anthropic";
const KIMI_CODE_BASE_URL: &str = "https://api.kimi.com/coding/v1";
const SYNTHETIC_BASE_URL: &str = "https://api.synthetic.new/openai/v1";
const VENICE_BASE_URL: &str = "https://api.venice.ai/api/v1";
const LITELLM_BASE_URL: &str = "http://localhost:4000/v1";
const MOONSHOT_BASE_URL: &str = "https://api.moonshot.ai/v1";
const XIAOMI_STANDARD_BASE_URL: &str = "https://api.xiaomimimo.com/v1";
/// 원본 `XIAOMI_TOKEN_PLAN_BASE_URLS`·`XIAOMI_TOKEN_PLAN_FALLBACK_BASE_URLS`(sgp → ams → cn 순).
const XIAOMI_TOKEN_PLAN_FALLBACK_BASE_URLS: [&str; 3] = [
    "https://token-plan-sgp.xiaomimimo.com/v1",
    "https://token-plan-ams.xiaomimimo.com/v1",
    "https://token-plan-cn.xiaomimimo.com/v1",
];
const OLLAMA_CLOUD_BASE_URL: &str = "https://ollama.com";
/// 원본 `OLLAMA_CLOUD_UNKNOWN_MAX_TOKENS`.
const OLLAMA_CLOUD_UNKNOWN_MAX_TOKENS: f64 = 32_000.0;

pub(crate) fn fetcher<'a>(
    http: Arc<dyn Http>,
    _models_dev: &'a ModelsDev,
    provider: &str,
    api_key: Option<String>,
    base_url: Option<String>,
) -> Option<Option<ModelFetcher<'a>>> {
    // `...(apiKey && {...})`인 공급자는 빈 문자열도 거짓이라 여기서 한 번 더 걸러 둔다.
    let key = api_key.filter(|k| !k.is_empty());
    match provider {
        // 원본 `alibabaTokenPlanModelManagerOptions`: 키 유무와 무관하게 조회기가 항상 있다.
        "alibaba-token-plan" => {
            let base = base_url.unwrap_or_else(|| ALIBABA_TOKEN_PLAN_BASE_URL.to_string());
            Some(Some(bundled_ref_fetcher(
                http,
                "alibaba-token-plan",
                key,
                base,
                None,
            )))
        }
        // 원본 `ollamaCloudModelManagerOptions`: 조회기는 항상 있고 키가 없으면 빈 목록을 돌려준다.
        "ollama-cloud" => Some(Some(ollama_cloud_fetcher(http, key, base_url))),
        // 원본 `cloudflareAiGatewayModelManagerOptions` → `createSimpleAnthropicProviderOptions`: 키가 있을 때만 조회.
        "cloudflare-ai-gateway" => Some(key.map(|k| {
            let base =
                normalize_anthropic_base_url(base_url.as_deref(), CLOUDFLARE_AI_GATEWAY_BASE_URL);
            anthropic_style_fetcher(http, "cloudflare-ai-gateway", k, base)
        })),
        // 원본 `kimiCodeModelManagerOptions`의 `...(apiKey && {...})`.
        "kimi-code" => Some(key.map(|k| {
            kimi_code_fetcher(
                http,
                k,
                base_url.unwrap_or_else(|| KIMI_CODE_BASE_URL.to_string()),
            )
        })),
        // 원본 `syntheticModelManagerOptions`의 `...(apiKey && {...})`.
        "synthetic" => Some(key.map(|k| {
            synthetic_fetcher(
                http,
                k,
                base_url.unwrap_or_else(|| SYNTHETIC_BASE_URL.to_string()),
            )
        })),
        // 원본 `veniceModelManagerOptions`: 키 유무와 무관하게 조회기가 항상 있다.
        "venice" => {
            let base = base_url.unwrap_or_else(|| VENICE_BASE_URL.to_string());
            Some(Some(venice_fetcher(http, key, base)))
        }
        // 원본 `litellmModelManagerOptions`: 키 유무와 무관하게 조회기가 항상 있다.
        "litellm" => {
            let base = base_url.unwrap_or_else(|| LITELLM_BASE_URL.to_string());
            Some(Some(bundled_ref_fetcher(http, "litellm", key, base, None)))
        }
        // 원본 `moonshotModelManagerOptions`의 `...(apiKey && {...})`.
        "moonshot" => Some(key.map(|k| {
            moonshot_fetcher(
                http,
                k,
                base_url.unwrap_or_else(|| MOONSHOT_BASE_URL.to_string()),
            )
        })),
        // 원본 `xiaomiModelManagerOptions`의 `...(apiKey && {...})`. 네 설명자가 같은 옵션을 공급자 id·리전만 바꿔 공유한다.
        "xiaomi" | "xiaomi-token-plan-ams" | "xiaomi-token-plan-cn" | "xiaomi-token-plan-sgp" => {
            Some(key.map(|k| xiaomi_fetcher(http, provider, k, base_url)))
        }
        _ => None,
    }
}

/// `mapWithBundledReference`만 적용하는 `openai-completions` 조회기(원본 `createSimpleOpenAICompletionsOptions`의
/// 키 선택형 판: 키가 없어도 조회하고, 있으면 `Authorization: Bearer`를 단다). `post_map`은 변환 뒤 추가 손질이다.
fn bundled_ref_fetcher<'a>(
    http: Arc<dyn Http>,
    provider: &str,
    api_key: Option<String>,
    base_url: String,
    post_map: Option<PostMap<'a>>,
) -> ModelFetcher<'a> {
    let provider = provider.to_string();
    Box::new(move || {
        let references = reference_map(&provider);
        let map = |entry: &Entry, defaults: ModelObj| -> Option<ModelObj> {
            let reference = references.get(st(&defaults, "id"));
            let mut model = map_with_bundled_reference(entry, defaults, reference);
            if let Some(post) = &post_map {
                post(entry, &mut model);
            }
            Some(model)
        };
        fetch_openai_compatible_models(
            http.as_ref(),
            &FetchOpts {
                api: "openai-completions",
                provider: &provider,
                base_url: &base_url,
                api_key: api_key.as_deref(),
                headers: Vec::new(),
                map_model: Some(&map),
                filter_model: None,
                timeout: MODELS_LIST_TIMEOUT,
            },
        )
    })
}

/// 원본 `veniceModelManagerOptions`의 `mapModel`: 번들 참조 변환 뒤 `compat.supportsUsageInStreaming`을 끈다.
fn venice_fetcher<'a>(
    http: Arc<dyn Http>,
    api_key: Option<String>,
    base_url: String,
) -> ModelFetcher<'a> {
    let post: PostMap<'static> =
        Box::new(|_: &Entry, model: &mut ModelObj| {
            let mut compat = model
                .get("compat")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            compat.insert("supportsUsageInStreaming".into(), Value::Bool(false));
            model.insert("compat".into(), Value::Object(compat));
        });
    bundled_ref_fetcher(http, "venice", api_key, base_url, Some(post))
}

/// 원본 `kimiCodeModelManagerOptions`의 `fetchDynamicModels`.
fn kimi_code_fetcher<'a>(
    http: Arc<dyn Http>,
    api_key: String,
    base_url: String,
) -> ModelFetcher<'a> {
    Box::new(move || {
        let map = |entry: &Entry, defaults: ModelObj| -> Option<ModelObj> {
            let id = st(&defaults, "id").to_string();
            let mut m = defaults;
            if let Some(name) = entry.get("display_name").and_then(Value::as_str) {
                m.insert("name".into(), Value::from(name));
            }
            let reasoning = entry.get("supports_reasoning") == Some(&Value::Bool(true))
                || id.contains("thinking");
            m.insert("reasoning".into(), Value::Bool(reasoning));
            let sees_image =
                entry.get("supports_image_in") == Some(&Value::Bool(true)) || id.contains("k2.5");
            m.insert(
                "input".into(),
                if sees_image {
                    serde_json::json!(["text", "image"])
                } else {
                    serde_json::json!(["text"])
                },
            );
            // 원본은 `typeof === "number"`만 본다(양수 판정 없음).
            let ctx = entry
                .get("context_length")
                .and_then(Value::as_f64)
                .unwrap_or(262_144.0);
            m.insert("contextWindow".into(), num(ctx));
            m.insert("maxTokens".into(), num(32_000.0));
            m.insert(
                "compat".into(),
                serde_json::json!({"thinkingFormat": "zai", "reasoningContentField": "reasoning_content", "supportsDeveloperRole": false}),
            );
            Some(m)
        };
        fetch_openai_compatible_models(
            http.as_ref(),
            &FetchOpts {
                api: "openai-completions",
                provider: "kimi-code",
                base_url: &base_url,
                api_key: Some(&api_key),
                headers: vec![
                    ("User-Agent".to_string(), "KimiCLI/1.0".to_string()),
                    ("X-Msh-Platform".to_string(), "kimi_cli".to_string()),
                ],
                map_model: Some(&map),
                filter_model: None,
                timeout: MODELS_LIST_TIMEOUT,
            },
        )
    })
}

/// 원본 `syntheticModelManagerOptions`의 `mapModel`: 번들 참조가 있으면 참조를 펼쳐 id·주소만 바꾸고,
/// 추론·시야·한도는 응답 플래그와 참조를 섞어 정한다.
fn synthetic_fetcher<'a>(
    http: Arc<dyn Http>,
    api_key: String,
    base_url: String,
) -> ModelFetcher<'a> {
    Box::new(move || {
        let references = reference_map("synthetic");
        let base = base_url.clone();
        let map = move |entry: &Entry, defaults: ModelObj| -> Option<ModelObj> {
            let reference = references.get(st(&defaults, "id"));
            let defaults_name = st(&defaults, "name").to_string();
            let defaults_ctx = nf(&defaults, "contextWindow");
            let defaults_id = defaults.get("id").cloned().unwrap_or(Value::Null);
            let reference_supports_image = reference.is_some_and(|r| {
                r.get("input")
                    .and_then(Value::as_array)
                    .is_some_and(|a| a.iter().any(|x| x.as_str() == Some("image")))
            });
            let mut m = match reference {
                Some(r) => {
                    let mut m = r.clone();
                    m.insert("id".into(), defaults_id);
                    m.insert("baseUrl".into(), Value::from(base.as_str()));
                    m
                }
                None => defaults,
            };
            // `reference?.name ?? defaults.name`: 참조가 있어도 이름이 없으면 기본 이름이다.
            let name_fallback = match reference {
                Some(r) if r.get("name").is_some_and(|v| !v.is_null()) => st(r, "name").to_string(),
                _ => defaults_name,
            };
            m.insert(
                "name".into(),
                Value::from(to_model_name(entry.get("name"), &name_fallback)),
            );
            let reasoning = entry.get("supports_reasoning") == Some(&Value::Bool(true))
                || reference
                    .and_then(|r| r.get("reasoning"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            m.insert("reasoning".into(), Value::Bool(reasoning));
            let sees_image = entry.get("supports_vision") == Some(&Value::Bool(true))
                || reference_supports_image;
            m.insert(
                "input".into(),
                if sees_image {
                    serde_json::json!(["text", "image"])
                } else {
                    serde_json::json!(["text"])
                },
            );
            // `reference?.contextWindow ?? defaults.contextWindow`(nullish 폴백).
            let ctx_fallback = reference
                .and_then(|r| r.get("contextWindow"))
                .filter(|v| !v.is_null())
                .and_then(Value::as_f64)
                .unwrap_or(defaults_ctx);
            m.insert(
                "contextWindow".into(),
                num(to_positive(entry.get("context_length"), ctx_fallback)),
            );
            let tok_fallback = reference
                .and_then(|r| r.get("maxTokens"))
                .filter(|v| !v.is_null())
                .and_then(Value::as_f64)
                .unwrap_or(8_192.0);
            m.insert(
                "maxTokens".into(),
                num(to_positive(entry.get("max_tokens"), tok_fallback)),
            );
            Some(m)
        };
        fetch_openai_compatible_models(
            http.as_ref(),
            &FetchOpts {
                api: "openai-completions",
                provider: "synthetic",
                base_url: &base_url,
                api_key: Some(&api_key),
                headers: Vec::new(),
                map_model: Some(&map),
                filter_model: None,
                timeout: MODELS_LIST_TIMEOUT,
            },
        )
    })
}

/// 원본 `moonshotModelManagerOptions`의 `mapModel`: 번들 참조 변환 뒤 id 접미로 추론·시야를 덧바른다.
fn moonshot_fetcher<'a>(
    http: Arc<dyn Http>,
    api_key: String,
    base_url: String,
) -> ModelFetcher<'a> {
    Box::new(move || {
        let references = reference_map("moonshot");
        let map = |entry: &Entry, defaults: ModelObj| -> Option<ModelObj> {
            let reference = references.get(st(&defaults, "id"));
            let mut model = map_with_bundled_reference(entry, defaults, reference);
            let id = st(&model, "id").to_lowercase();
            let is_thinking = id.contains("thinking");
            let is_vision = id.contains("vision") || id.contains("vl") || id.contains("k2.5");
            let reasoning = is_thinking
                || model
                    .get("reasoning")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            model.insert("reasoning".into(), Value::Bool(reasoning));
            if is_vision {
                model.insert("input".into(), serde_json::json!(["text", "image"]));
            }
            Some(model)
        };
        fetch_openai_compatible_models(
            http.as_ref(),
            &FetchOpts {
                api: "openai-completions",
                provider: "moonshot",
                base_url: &base_url,
                api_key: Some(&api_key),
                headers: Vec::new(),
                map_model: Some(&map),
                filter_model: None,
                timeout: MODELS_LIST_TIMEOUT,
            },
        )
    })
}

/// 원본 `normalizeAnthropicBaseUrl`: 공백을 다듬고 비면 대체값, 끝 `/` 하나를 뗀다.
fn normalize_anthropic_base_url(base_url: Option<&str>, fallback: &str) -> String {
    let Some(v) = base_url.map(str::trim).filter(|v| !v.is_empty()) else {
        return fallback.to_string();
    };
    v.strip_suffix('/').unwrap_or(v).to_string()
}

/// 원본 `createSimpleAnthropicProviderOptions`: 조회는 발견 주소(`<base>/v1`)로, 모델의 `baseUrl`은 발견 전 주소로 둔다.
/// 인증 헤더는 `buildAnthropicDiscoveryHeaders`가 만들어 `apiKey` 베어러는 따로 싣지 않는다.
fn anthropic_style_fetcher<'a>(
    http: Arc<dyn Http>,
    provider: &str,
    api_key: String,
    base_url: String,
) -> ModelFetcher<'a> {
    let provider = provider.to_string();
    // 원본 `toAnthropicDiscoveryBaseUrl`.
    let discovery_base = if base_url.ends_with("/v1") {
        base_url.clone()
    } else {
        format!("{base_url}/v1")
    };
    Box::new(move || {
        let references = reference_map(&provider);
        let base = base_url.clone();
        let map = move |entry: &Entry, defaults: ModelObj| -> Option<ModelObj> {
            let reference = references.get(st(&defaults, "id"));
            let mut model = map_with_bundled_reference(entry, defaults, reference);
            let name = to_model_name(entry.get("display_name"), st(&model, "name"));
            model.insert("name".into(), Value::from(name));
            model.insert("baseUrl".into(), Value::from(base.as_str()));
            Some(model)
        };
        fetch_openai_compatible_models(
            http.as_ref(),
            &FetchOpts {
                api: "anthropic-messages",
                provider: &provider,
                base_url: &discovery_base,
                api_key: None,
                headers: anthropic_discovery_headers(&api_key),
                map_model: Some(&map),
                filter_model: None,
                timeout: MODELS_LIST_TIMEOUT,
            },
        )
    })
}

/// 원본 `inferXiaomiTokenPlanRegion`.
fn xiaomi_token_plan_region(provider: &str) -> Option<&'static str> {
    match provider {
        "xiaomi-token-plan-sgp" => Some("sgp"),
        "xiaomi-token-plan-ams" => Some("ams"),
        "xiaomi-token-plan-cn" => Some("cn"),
        _ => None,
    }
}

/// 원본 `XIAOMI_TOKEN_PLAN_BASE_URLS[region]`.
fn xiaomi_token_plan_base_url(region: &str) -> &'static str {
    match region {
        "sgp" => XIAOMI_TOKEN_PLAN_FALLBACK_BASE_URLS[0],
        "ams" => XIAOMI_TOKEN_PLAN_FALLBACK_BASE_URLS[1],
        _ => XIAOMI_TOKEN_PLAN_FALLBACK_BASE_URLS[2],
    }
}

/// 원본 `xiaomiModelManagerOptions`의 `fetchDynamicModels`.
/// `throwOnStatus`: 한 리전이 401/403이면 `Authentication failed`를 던져 나머지 리전을 시도하지 않는다(관리자는 실패로 본다).
/// 공통 조회가 상태 코드를 삼키므로 `StatusTap`으로 마지막 응답 상태를 엿본다.
/// `config.fetch` 주입은 시험 심이라 `Http` 주입으로 갈음한다.
fn xiaomi_fetcher<'a>(
    http: Arc<dyn Http>,
    provider_id: &str,
    api_key: String,
    base_url: Option<String>,
) -> ModelFetcher<'a> {
    let provider_id = provider_id.to_string();
    let region = xiaomi_token_plan_region(&provider_id);
    let plan_urls: Vec<String> = region
        .map(|r| vec![xiaomi_token_plan_base_url(r).to_string()])
        .unwrap_or_else(|| {
            XIAOMI_TOKEN_PLAN_FALLBACK_BASE_URLS
                .iter()
                .map(|u| u.to_string())
                .collect()
        });
    let is_plan_provider = region.is_some() || provider_id.starts_with("xiaomi-token-plan-");
    let is_plan_key = is_plan_provider || api_key.starts_with("tp-");
    // 토큰 플랜 키는 항상 TP 클러스터를 쓴다(설정 주소가 표준 엔드포인트로 고정하는 것을 막는다).
    let base = if is_plan_key {
        plan_urls[0].clone()
    } else {
        base_url.unwrap_or_else(|| XIAOMI_STANDARD_BASE_URL.to_string())
    };
    Box::new(move || {
        let references = reference_map("xiaomi");
        let provider = provider_id.clone();
        let tap = StatusTap { inner: http.as_ref(), last: std::sync::Mutex::new(None) };
        let fetch_one = |url: &str| -> Option<Vec<ModelObj>> {
            let map = |entry: &Entry, defaults: ModelObj| -> Option<ModelObj> {
                let reference = references.get(st(&defaults, "id"));
                let mut model = map_with_bundled_reference(entry, defaults, reference);
                model.insert("api".into(), Value::from("openai-completions"));
                model.insert("provider".into(), Value::from(provider.as_str()));
                let name = to_model_name(entry.get("display_name"), st(&model, "name"));
                model.insert("name".into(), Value::from(name));
                Some(model)
            };
            // 원본 `filterModel: (_entry, model) => !model.id.includes("-tts")`.
            let filter = |_: &Entry, model: &ModelObj| !st(model, "id").contains("-tts");
            fetch_openai_compatible_models(
                &tap,
                &FetchOpts {
                    api: "openai-completions",
                    provider: &provider,
                    base_url: url,
                    api_key: Some(&api_key),
                    headers: Vec::new(),
                    map_model: Some(&map),
                    filter_model: Some(&filter),
                    timeout: MODELS_LIST_TIMEOUT,
                },
            )
        };
        if !is_plan_key {
            return fetch_one(&base);
        }
        for url in &plan_urls {
            // 원본은 성공(빈 목록 포함)이면 곧 돌려준다.
            if let Some(models) = fetch_one(url) {
                return Some(models);
            }
            // 인증 실패(401/403)는 다른 리전을 시도하지 않고 곧 실패한다. 전송·형식 실패는 다음 주소로 넘어간다.
            if tap.last.lock().ok().and_then(|mut g| g.take()).is_some_and(|s| s == 401 || s == 403) {
                return None;
            }
        }
        None
    })
}

/// 응답 상태를 기록하는 `Http` 덮개(원본 `throwOnStatus`가 보는 `response.status`). 전송 오류는 상태 없음.
struct StatusTap<'a> {
    inner: &'a dyn Http,
    last: std::sync::Mutex<Option<u16>>,
}

impl Http for StatusTap<'_> {
    fn get(
        &self,
        url: &str,
        headers: &[(String, String)],
        timeout: Duration,
        max_body: Option<usize>,
    ) -> Result<crate::model_manager::HttpResponse, String> {
        let r = self.inner.get(url, headers, timeout, max_body);
        if let Ok(mut g) = self.last.lock() {
            *g = r.as_ref().ok().map(|r| r.status);
        }
        r
    }
}

/// 원본 `normalizeOllamaCloudBaseUrl`: 공백을 다듬고 비면 `https://ollama.com`, 끝 `/` 하나와 `/api` 꼬리를 뗀다.
fn normalize_ollama_cloud_base_url(base_url: Option<&str>) -> String {
    let Some(v) = base_url.map(str::trim).filter(|v| !v.is_empty()) else {
        return OLLAMA_CLOUD_BASE_URL.to_string();
    };
    let v = v.strip_suffix('/').unwrap_or(v);
    v.strip_suffix("/api").unwrap_or(v).to_string()
}

/// 원본 `createReferenceResolver`: 공급자 번들 맵을 먼저 보고 없으면 전체 번들에서 찾는다.
/// 전체 맵은 같은 id를 컨텍스트 창 → 출력 한도 → `openai` 공급자 우선으로 다툰다.
fn reference_resolver(provider: &str) -> impl Fn(&str) -> Option<ModelObj> + Send + Sync {
    let provider_refs = reference_map(provider);
    let mut global: HashMap<String, ModelObj> = HashMap::new();
    for p in catalog::bundled_providers() {
        for candidate in bundled_models(p) {
            let id = st(&candidate, "id").to_string();
            let replace = match global.get(&id) {
                None => true,
                Some(existing) => {
                    let (c_ctx, e_ctx) = (
                        nf(&candidate, "contextWindow"),
                        nf(existing, "contextWindow"),
                    );
                    let (c_max, e_max) = (nf(&candidate, "maxTokens"), nf(existing, "maxTokens"));
                    if c_ctx != e_ctx {
                        c_ctx > e_ctx
                    } else if c_max != e_max {
                        c_max > e_max
                    } else {
                        st(existing, "provider") != "openai"
                            && st(&candidate, "provider") == "openai"
                    }
                }
            };
            if replace {
                global.insert(id, candidate);
            }
        }
    }
    move |id| {
        provider_refs
            .get(id)
            .cloned()
            .or_else(|| global.get(id).cloned())
    }
}

/// 원본 `ollamaCloudModelManagerOptions`의 `fetchDynamicModels`. 조회기는 항상 만들고 키가 없으면 빈 목록이다.
fn ollama_cloud_fetcher<'a>(
    http: Arc<dyn Http>,
    api_key: Option<String>,
    base_url: Option<String>,
) -> ModelFetcher<'a> {
    let base = normalize_ollama_cloud_base_url(base_url.as_deref());
    Box::new(move || {
        let Some(key) = api_key.as_deref().filter(|k| !k.is_empty()) else {
            return Some(Vec::new());
        };
        ollama_cloud_models(http.as_ref(), key, &base)
    })
}

/// 원본 `OLLAMA_RETRY_DELAYS_MS`: `/api/tags` 재시도 기본 지연(시도 번호로 고르고 끝 값을 되풀이).
const OLLAMA_RETRY_DELAYS_MS: [u64; 3] = [2_000, 5_000, 10_000];

/// 원본 `ollamaCloudModelManagerOptions`의 `fetchDynamicModels` 본체(`provider-models/ollama.ts:94`).
/// `fetchWithRetry`로 GET `<base>/api/tags`를 받아 항목의 `model ?? name`을 id로 쓰고, 모델마다(동시에) POST `/api/show`로
/// 능력·컨텍스트를 채운다. `/api/show`가 실패하면 번들 참조로 폴백한다.
fn ollama_cloud_models(http: &dyn Http, api_key: &str, base_url: &str) -> Option<Vec<ModelObj>> {
    ollama_cloud_models_with(http, api_key, base_url, &std::thread::sleep)
}

fn ollama_cloud_models_with(
    http: &dyn Http,
    api_key: &str,
    base_url: &str,
    sleep: &dyn Fn(Duration),
) -> Option<Vec<ModelObj>> {
    let headers = vec![
        ("Accept".to_string(), "application/json".to_string()),
        ("Authorization".to_string(), format!("Bearer {api_key}")),
    ];
    let resp = crate::model_manager::get_with_retry(
        http,
        &format!("{base_url}/api/tags"),
        &headers,
        MODELS_LIST_TIMEOUT,
        Some(MAX_MODELS_RESPONSE_BYTES),
        &OLLAMA_RETRY_DELAYS_MS,
        sleep,
    )
    .ok()?;
    // 원본은 비2xx면 `HTTP {status}`를 던진다 — 조회 실패와 같으므로 `None`.
    if !(200..300).contains(&resp.status) {
        return None;
    }
    let payload: Value = serde_json::from_slice(&resp.body).ok()?;
    // `payload.models ?? []`: 없으면 빈 목록, 배열이 아니면 `.map`이 없어 전체 실패.
    let entries = match payload.get("models") {
        None => Vec::new(),
        Some(Value::Array(a)) => a.clone(),
        Some(_) => return None,
    };
    let mut ids: Vec<Option<(String, Option<String>)>> = Vec::new();
    for entry in &entries {
        // `null.model`은 TypeError로 전체 조회가 실패한다.
        if entry.is_null() {
            return None;
        }
        // 비객체 원시값의 `entry.model`은 `undefined`라 건너뛴다.
        let Some(e) = entry.as_object() else {
            ids.push(None);
            continue;
        };
        // `entry.model ?? entry.name`(nullish 폴백). `!id`가 거짓값(`""`·`0`·`false`)을 걸러내고,
        // truthy인데 문자열이 아닌 id는 뒤의 `id.localeCompare`에서 TypeError가 나 조회 실패다.
        let raw_id = e
            .get("model")
            .filter(|v| !v.is_null())
            .or_else(|| e.get("name").filter(|v| !v.is_null()));
        let Some(v) = raw_id else {
            ids.push(None);
            continue;
        };
        let falsy = *v == Value::Bool(false)
            || v.as_f64() == Some(0.0)
            || v.as_str().is_some_and(|s| s.is_empty());
        if falsy {
            ids.push(None);
            continue;
        }
        let id = v.as_str()?.to_string();
        let name = e
            .get("name")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty() && *n != id)
            .map(str::to_string);
        ids.push(Some((id, name)));
    }
    // 원본 `Promise.all(entries.map(...))`: `/api/show`는 모델마다 동시에 나간다.
    let metas: Vec<Option<Value>> = std::thread::scope(|s| {
        let handles: Vec<_> = ids
            .iter()
            .map(|slot| {
                let headers = &headers;
                s.spawn(move || {
                    slot.as_ref()
                        .and_then(|(id, _)| ollama_show(http, headers, base_url, id))
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().ok().flatten())
            .collect()
    });
    let resolve = reference_resolver("ollama-cloud");
    let mut models: Vec<ModelObj> = Vec::new();
    for (slot, meta) in ids.into_iter().zip(metas) {
        let Some((id, live_name)) = slot else { continue };
        let reference = resolve(&id);
        let rf = |k: &str| reference.as_ref().and_then(|r| r.get(k));
        // `metadata?.capabilities`: 거짓값이면 참조 갈래. 배열·문자열은 `includes`가 되고, 그 밖의 truthy 값은
        // `includes`가 없어 TypeError — `Promise.all` 전체가 거부되어 조회 실패다.
        let caps = meta
            .as_ref()
            .and_then(|m| m.get("capabilities"))
            .filter(|c| js_truthy(c));
        let has = |c: &Value, k: &str| -> Option<bool> {
            match c {
                Value::Array(a) => Some(a.iter().any(|x| x.as_str() == Some(k))),
                Value::String(s) => Some(s.contains(k)),
                _ => None,
            }
        };
        let model_info = meta
            .as_ref()
            .and_then(|m| m.get("model_info"))
            .filter(|v| js_truthy(v));
        let context_window = model_info
            .and_then(ollama_context_window)
            .or_else(|| rf("contextWindow").and_then(Value::as_f64))
            .unwrap_or(128_000.0);
        let (reasoning, thinking, input) = match caps {
            Some(c) => {
                let thinks = has(c, "thinking")?;
                let vision = has(c, "vision")?;
                let thinking = thinks.then(|| {
                    serde_json::json!({"mode": "effort", "minLevel": "minimal", "maxLevel": "high"})
                });
                let input = if vision {
                    serde_json::json!(["text", "image"])
                } else {
                    serde_json::json!(["text"])
                };
                (thinks, thinking, input)
            }
            None => (
                rf("reasoning").and_then(Value::as_bool).unwrap_or(false),
                rf("thinking").cloned(),
                rf("input")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!(["text"])),
            ),
        };
        let max_tokens = rf("maxTokens")
            .and_then(Value::as_f64)
            .unwrap_or_else(|| context_window.min(OLLAMA_CLOUD_UNKNOWN_MAX_TOKENS));
        // `entry.name && entry.name !== id ? entry.name : (reference?.name ?? id)`.
        let name = match live_name {
            Some(n) => n,
            None => reference
                .as_ref()
                .map_or_else(|| id.clone(), |r| st(r, "name").to_string()),
        };
        let cost = rf("cost")
            .cloned()
            .unwrap_or_else(|| cost_obj(0.0, 0.0, 0.0, 0.0));
        let mut fields = vec![
            ("id", Value::from(id)),
            ("name", Value::from(name)),
            ("api", Value::from("ollama-chat")),
            ("provider", Value::from("ollama-cloud")),
            ("baseUrl", Value::from(base_url)),
            ("reasoning", Value::Bool(reasoning)),
        ];
        // 원본 객체 리터럴 순서: `reasoning` 다음 `thinking`(없으면 JSON에서 빠진다).
        if let Some(thinking) = thinking {
            fields.push(("thinking", thinking));
        }
        fields.extend([
            ("input", input),
            ("cost", cost),
            ("contextWindow", num(context_window)),
            ("maxTokens", num(max_tokens)),
        ]);
        models.push(obj(fields));
    }
    models.sort_by(|l, r| locale_compare(st(l, "id"), st(r, "id")));
    Some(models)
}

/// 원본 `fetchShowMetadata`: POST `<base>/api/show` `{model}`. 비2xx·전송 오류·JSON 오류는 모두 `undefined`(참조 폴백).
fn ollama_show(
    http: &dyn Http,
    headers: &[(String, String)],
    base_url: &str,
    model: &str,
) -> Option<Value> {
    let mut headers = headers.to_vec();
    headers.push(("Content-Type".to_string(), "application/json".to_string()));
    let body = serde_json::to_vec(&serde_json::json!({ "model": model })).ok()?;
    let resp = http
        .post(
            &format!("{base_url}/api/show"),
            &headers,
            &body,
            MODELS_LIST_TIMEOUT,
            Some(MAX_MODELS_RESPONSE_BYTES),
        )
        .ok()?;
    if !(200..300).contains(&resp.status) {
        return None;
    }
    serde_json::from_slice(&resp.body).ok()
}

/// 원본 `getContextWindow`: `model_info`의 첫 숫자 값 중 키가 `.context_length`·`.num_ctx`·`.context_window`로 끝나는 것.
fn ollama_context_window(info: &Value) -> Option<f64> {
    info.as_object()?.iter().find_map(|(k, v)| {
        let n = v.as_f64()?;
        (k.ends_with(".context_length") || k.ends_with(".num_ctx") || k.ends_with(".context_window"))
            .then_some(n)
    })
}

/// JS 참·거짓 판정(`null`·`false`·`0`·`""`가 거짓).
fn js_truthy(v: &Value) -> bool {
    !(v.is_null()
        || *v == Value::Bool(false)
        || v.as_f64() == Some(0.0)
        || v.as_str().is_some_and(str::is_empty))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_manager::HttpResponse;
    use std::sync::Mutex;

    struct FakeHttp {
        seen: Mutex<Vec<(String, String)>>,
        pages: Vec<(u16, &'static str)>,
    }

    impl Http for FakeHttp {
        fn get(
            &self,
            url: &str,
            headers: &[(String, String)],
            _: Duration,
            _: Option<usize>,
        ) -> Result<HttpResponse, String> {
            let mut seen = self.seen.lock().unwrap();
            let (status, body) = self.pages[seen.len().min(self.pages.len() - 1)];
            let heads = headers
                .iter()
                .map(|(k, v)| format!("{k}: {v}"))
                .collect::<Vec<_>>()
                .join("; ")
                .to_lowercase();
            seen.push((url.to_string(), heads));
            Ok(HttpResponse::new(status, body.as_bytes().to_vec()))
        }
    }

    fn http(pages: Vec<(u16, &'static str)>) -> Arc<FakeHttp> {
        Arc::new(FakeHttp {
            seen: Mutex::new(Vec::new()),
            pages,
        })
    }

    /// `fetcher`를 거쳐 조회기를 실행한다(`Some(None)`이면 `None`).
    fn run(
        h: Arc<FakeHttp>,
        provider: &str,
        api_key: Option<&str>,
        base_url: Option<&str>,
    ) -> Option<Vec<ModelObj>> {
        let dev = ModelsDev::new(h.clone(), "http://models.dev.invalid/api.json");
        let d: Arc<dyn Http> = h;
        let f = fetcher(
            d,
            &dev,
            provider,
            api_key.map(str::to_string),
            base_url.map(str::to_string),
        )??;
        f()
    }

    #[test]
    fn 맡지_않은_공급자와_키_게이트() {
        let h = http(vec![(200, "{}")]);
        let dev = ModelsDev::new(h.clone(), "http://models.dev.invalid/api.json");
        let d: Arc<dyn Http> = h;
        assert!(fetcher(d.clone(), &dev, "openai", Some("k".into()), None).is_none());
        for p in [
            "cloudflare-ai-gateway",
            "kimi-code",
            "synthetic",
            "moonshot",
            "xiaomi",
            "xiaomi-token-plan-ams",
            "xiaomi-token-plan-cn",
            "xiaomi-token-plan-sgp",
        ] {
            assert!(
                matches!(fetcher(d.clone(), &dev, p, None, None), Some(None)),
                "{p}는 키 없으면 조회기 없음"
            );
        }
        for p in ["alibaba-token-plan", "ollama-cloud", "venice", "litellm"] {
            assert!(
                matches!(fetcher(d.clone(), &dev, p, None, None), Some(Some(_))),
                "{p}는 키 없어도 조회기 있음"
            );
        }
    }

    #[test]
    fn alibaba_token_plan은_번들_참조로_채운다() {
        let h = http(vec![(
            200,
            r#"{"data":[{"id":"MiniMax-M2.5","name":"MM Live","context_length":999999},{"id":"fresh-model"}]}"#,
        )]);
        let got = run(h.clone(), "alibaba-token-plan", None, None).unwrap();
        assert_eq!(
            h.seen.lock().unwrap()[0].0,
            "https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1/models"
        );
        let fresh = got.iter().find(|m| st(m, "id") == "fresh-model").unwrap();
        assert_eq!(
            nf(fresh, "contextWindow"),
            crate::model_manager::UNK_CONTEXT_WINDOW
        );
        let mm = got.iter().find(|m| st(m, "id") == "MiniMax-M2.5").unwrap();
        assert_eq!(st(mm, "name"), "MM Live");
        assert_eq!(nf(mm, "contextWindow"), 999_999.0);
        assert_eq!(st(mm, "provider"), "alibaba-token-plan");
        assert!(nf(mm, "maxTokens") > 0.0, "번들 참조의 출력 한도");
    }

    #[test]
    fn ollama_cloud는_tags를_읽고_참조로_채운다() {
        let h = http(vec![(
            200,
            r#"{"models":[{"name":"OSS Live","model":"gpt-oss:120b"},{"model":"custom:1b"},{"name":null}]}"#,
        )]);
        let got = run(
            h.clone(),
            "ollama-cloud",
            Some("oc-key"),
            Some("https://ollama.example/api/"),
        )
        .unwrap();
        let (url, heads) = &h.seen.lock().unwrap()[0];
        assert_eq!(url.as_str(), "https://ollama.example/api/tags");
        assert!(heads.contains("authorization: bearer oc-key"));
        assert_eq!(got.len(), 2, "id 없는 항목은 버린다");
        let (a, b) = (&got[0], &got[1]);
        assert_eq!((st(a, "id"), st(a, "name")), ("custom:1b", "custom:1b"));
        assert_eq!(
            (nf(a, "contextWindow"), nf(a, "maxTokens")),
            (128_000.0, 32_000.0)
        );
        assert_eq!(a["input"], serde_json::json!(["text"]));
        assert_eq!((st(b, "id"), st(b, "name")), ("gpt-oss:120b", "OSS Live"));
        assert_eq!(
            (nf(b, "contextWindow"), nf(b, "maxTokens")),
            (131_072.0, 16_384.0)
        );
        assert_eq!(b["input"], serde_json::json!(["text", "image"]));
        assert!(b.get("thinking").is_some(), "번들 참조의 thinking 유지");
        assert_eq!(st(b, "baseUrl"), "https://ollama.example");
        // 키가 없으면 빈 목록(요청도 나가지 않는다).
        let h2 = http(vec![(200, r#"{}"#)]);
        assert_eq!(
            run(h2.clone(), "ollama-cloud", None, None),
            Some(Vec::new())
        );
        assert!(h2.seen.lock().unwrap().is_empty());
    }

    /// GET은 순서대로 `gets`를 돌려주고, POST `/api/show`는 본문의 모델 id로 `shows`에서 찾는다.
    struct ShowHttp {
        gets: Mutex<Vec<HttpResponse>>,
        shows: HashMap<&'static str, (u16, &'static str)>,
        posts: Mutex<Vec<(String, String, String)>>,
    }

    impl Http for ShowHttp {
        fn get(&self, _: &str, _: &[(String, String)], _: Duration, _: Option<usize>) -> Result<HttpResponse, String> {
            let mut gets = self.gets.lock().unwrap();
            if gets.is_empty() { Err("연결 거부".into()) } else { Ok(gets.remove(0)) }
        }

        fn post(&self, url: &str, headers: &[(String, String)], body: &[u8], _: Duration, _: Option<usize>) -> Result<HttpResponse, String> {
            let body = String::from_utf8(body.to_vec()).unwrap();
            let model: Value = serde_json::from_str(&body).unwrap();
            let heads = headers.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join("; ");
            self.posts.lock().unwrap().push((url.to_string(), heads, body));
            match self.shows.get(model["model"].as_str().unwrap()) {
                Some((status, b)) => Ok(HttpResponse::new(*status, b.as_bytes().to_vec())),
                None => Err("연결 거부".into()),
            }
        }
    }

    fn retry_after(status: u16, secs: &str, body: &str) -> HttpResponse {
        let mut r = HttpResponse::new(status, body.as_bytes().to_vec());
        r.headers.insert("retry-after", secs.parse().unwrap());
        r
    }

    #[test]
    fn ollama_cloud는_tags를_재시도하고_show로_능력을_채운다() {
        let tags = r#"{"models":[{"model":"gpt-oss:120b"},{"model":"live:7b"},{"model":"plain:1b"},{"model":"broken:1b"}]}"#;
        let h = ShowHttp {
            // 503(Retry-After 0초) → 429(본문 힌트 250ms) → 성공.
            gets: Mutex::new(vec![
                retry_after(503, "0", ""),
                HttpResponse::new(429, b"Please retry in 250ms".to_vec()),
                HttpResponse::new(200, tags.as_bytes().to_vec()),
            ]),
            shows: HashMap::from([
                // 번들 참조가 있어도 능력이 있으면 능력이 이긴다(출력 한도는 참조).
                ("gpt-oss:120b", (200, r#"{"capabilities":["completion"],"model_info":{"general.architecture":"x","gptoss.context_length":65536}}"#)),
                ("live:7b", (200, r#"{"capabilities":["thinking","vision"],"model_info":{"a.num_ctx":"8","qwen.context_window":40960}}"#)),
                ("plain:1b", (500, "{}")),
            ]),
            posts: Mutex::new(Vec::new()),
        };
        let slept = Mutex::new(Vec::new());
        let got = ollama_cloud_models_with(&h, "oc-key", "https://ollama.example", &|d| slept.lock().unwrap().push(d.as_millis())).unwrap();
        assert_eq!(*slept.lock().unwrap(), vec![0, 250]);
        let posts = h.posts.lock().unwrap();
        assert_eq!(posts.len(), 4, "모델마다 /api/show");
        let (url, heads, body) = posts.iter().find(|p| p.2.contains("live:7b")).unwrap();
        assert_eq!(url, "https://ollama.example/api/show");
        assert_eq!(heads, "Accept: application/json; Authorization: Bearer oc-key; Content-Type: application/json");
        assert_eq!(body, r#"{"model":"live:7b"}"#);
        let by = |id: &str| got.iter().find(|m| st(m, "id") == id).unwrap().clone();
        let oss = by("gpt-oss:120b");
        assert_eq!((oss["reasoning"].as_bool(), oss.get("thinking")), (Some(false), None));
        assert_eq!(oss["input"], serde_json::json!(["text"]));
        assert_eq!((nf(&oss, "contextWindow"), nf(&oss, "maxTokens")), (65_536.0, 16_384.0));
        let live = by("live:7b");
        assert_eq!(live["thinking"], serde_json::json!({"mode":"effort","minLevel":"minimal","maxLevel":"high"}));
        assert_eq!(live["input"], serde_json::json!(["text","image"]));
        assert_eq!((nf(&live, "contextWindow"), nf(&live, "maxTokens")), (40_960.0, 32_000.0));
        let keys: Vec<&str> = live.keys().map(String::as_str).collect();
        assert_eq!(keys, ["id", "name", "api", "provider", "baseUrl", "reasoning", "thinking", "input", "cost", "contextWindow", "maxTokens"]);
        // `/api/show` 실패(비2xx·전송 오류)는 참조 폴백.
        for id in ["plain:1b", "broken:1b"] {
            let m = by(id);
            assert_eq!((m["reasoning"].as_bool(), nf(&m, "contextWindow")), (Some(false), 128_000.0));
        }
    }

    #[test]
    fn ollama_cloud_tags_재시도_한계와_힌트_상한() {
        let run = |gets: Vec<HttpResponse>| {
            let h = ShowHttp { gets: Mutex::new(gets), shows: HashMap::new(), posts: Mutex::new(Vec::new()) };
            let slept = Mutex::new(Vec::new());
            let got = ollama_cloud_models_with(&h, "k", "https://o.example", &|d| slept.lock().unwrap().push(d.as_millis()));
            let left = h.gets.lock().unwrap().len();
            (got.map(|v| v.len()), slept.into_inner().unwrap(), left)
        };
        // 전송 오류는 기본 지연 2s·5s·10s·10s로 5번까지 시도한다.
        assert_eq!(run(Vec::new()), (None, vec![2_000, 5_000, 10_000, 10_000], 0));
        // 힌트가 60초를 넘으면 기다리지 않고 그 응답(429)으로 끝난다.
        assert_eq!(run(vec![retry_after(429, "61", ""), HttpResponse::new(200, b"{}".to_vec())]), (None, vec![], 1));
        // 재시도하지 않는 상태(404)는 곧바로 실패.
        assert_eq!(run(vec![HttpResponse::new(404, Vec::new()), HttpResponse::new(200, b"{}".to_vec())]), (None, vec![], 1));
        // 다섯 번째 503은 그대로 돌려받아 실패.
        let five = (0..5).map(|_| HttpResponse::new(503, Vec::new())).collect();
        assert_eq!(run(five), (None, vec![2_000, 5_000, 10_000, 10_000], 0));
    }

    #[test]
    fn cloudflare는_발견_주소로_조회하고_모델_주소는_그대로다() {
        let h = http(vec![(
            200,
            r#"{"data":[{"id":"alibaba/qwen3-max","display_name":"Qwen3 Live"},{"id":"new-one"}]}"#,
        )]);
        let got = run(h.clone(), "cloudflare-ai-gateway", Some("cf-key"), None).unwrap();
        let (url, heads) = &h.seen.lock().unwrap()[0];
        assert_eq!(
            url.as_str(),
            // 원본 `new URL`처럼 경로의 꺾쇠는 퍼센트 인코딩된다.
            "https://gateway.ai.cloudflare.com/v1/%3Caccount%3E/%3Cgateway%3E/anthropic/v1/models"
        );
        assert!(
            heads.contains("x-api-key: cf-key") && heads.contains("anthropic-version: 2023-06-01")
        );
        let q = &got[0];
        assert_eq!(st(q, "name"), "Qwen3 Live");
        assert_eq!(st(q, "api"), "anthropic-messages");
        assert_eq!(
            st(q, "baseUrl"),
            "https://gateway.ai.cloudflare.com/v1/<account>/<gateway>/anthropic"
        );
        assert_eq!(nf(q, "contextWindow"), 262_144.0, "번들 참조 한도 유지");
        assert_eq!(st(&got[1], "id"), "new-one");
    }

    #[test]
    fn kimi_code는_응답_플래그로_추론과_시야를_정한다() {
        let h = http(vec![(
            200,
            r#"{"data":[{"id":"kimi-k2.5","display_name":"K2.5","supports_reasoning":true,"supports_image_in":true,"context_length":100000},{"id":"plain"}]}"#,
        )]);
        let got = run(h.clone(), "kimi-code", Some("k"), None).unwrap();
        let (url, heads) = &h.seen.lock().unwrap()[0];
        assert_eq!(url.as_str(), "https://api.kimi.com/coding/v1/models");
        assert!(
            heads.contains("user-agent: kimicli/1.0") && heads.contains("x-msh-platform: kimi_cli")
        );
        let m = &got[0];
        assert_eq!((st(m, "id"), st(m, "name")), ("kimi-k2.5", "K2.5"));
        assert_eq!(
            (m["reasoning"].clone(), m["input"].clone()),
            (Value::Bool(true), serde_json::json!(["text", "image"]))
        );
        assert_eq!(
            (nf(m, "contextWindow"), nf(m, "maxTokens")),
            (100_000.0, 32_000.0)
        );
        assert_eq!(m["compat"]["thinkingFormat"], Value::from("zai"));
        let plain = &got[1];
        assert_eq!(
            (
                plain["reasoning"].clone(),
                plain["input"].clone(),
                nf(plain, "contextWindow")
            ),
            (Value::Bool(false), serde_json::json!(["text"]), 262_144.0)
        );
    }

    #[test]
    fn synthetic은_참조를_펼치고_플래그로_덮는다() {
        let h = http(vec![(
            200,
            r#"{"data":[{"id":"hf:MiniMaxAI/MiniMax-M2.1","name":"   ","supports_reasoning":true,"supports_vision":true,"context_length":5000,"max_tokens":4000},{"id":"brand-new","name":"New"}]}"#,
        )]);
        let got = run(h, "synthetic", Some("k"), None).unwrap();
        let m = got
            .iter()
            .find(|m| st(m, "id") == "hf:MiniMaxAI/MiniMax-M2.1")
            .unwrap();
        assert_eq!(
            st(m, "name"),
            "MiniMaxAI/MiniMax-M2.1",
            "공백 이름은 참조 이름 폴백"
        );
        assert_eq!(
            (m["reasoning"].clone(), m["input"].clone()),
            (Value::Bool(true), serde_json::json!(["text", "image"]))
        );
        assert_eq!(
            (nf(m, "contextWindow"), nf(m, "maxTokens")),
            (5_000.0, 4_000.0)
        );
        assert_eq!(st(m, "baseUrl"), "https://api.synthetic.new/openai/v1");
        let fresh = got.iter().find(|m| st(m, "id") == "brand-new").unwrap();
        assert_eq!(nf(fresh, "maxTokens"), 8_192.0, "참조 없으면 폴백 8192");
    }

    #[test]
    fn venice는_스트리밍_사용량_호환을_끈다() {
        let h = http(vec![(
            200,
            r#"{"data":[{"id":"no-ref-model","name":"N"}]}"#,
        )]);
        let got = run(h, "venice", None, None).unwrap();
        assert_eq!(
            got[0]["compat"]["supportsUsageInStreaming"],
            Value::Bool(false)
        );
        assert_eq!(st(&got[0], "name"), "N");
    }

    #[test]
    fn litellm은_로컬_기본_주소로_키_없이_조회한다() {
        let h = http(vec![(
            200,
            r#"{"data":[{"id":"Baichuan-M2","name":"B2"}]}"#,
        )]);
        let got = run(h.clone(), "litellm", None, None).unwrap();
        assert_eq!(
            h.seen.lock().unwrap()[0].0,
            "http://localhost:4000/v1/models"
        );
        assert_eq!(st(&got[0], "name"), "B2");
        assert_eq!(st(&got[0], "provider"), "litellm");
    }

    #[test]
    fn moonshot은_id_접미로_추론과_시야를_바른다() {
        let h = http(vec![(
            200,
            r#"{"data":[{"id":"kimi-k2.5"},{"id":"x-thinking"},{"id":"plain"}]}"#,
        )]);
        let got = run(h, "moonshot", Some("k"), None).unwrap();
        let k25 = got.iter().find(|m| st(m, "id") == "kimi-k2.5").unwrap();
        assert_eq!(
            k25["input"],
            serde_json::json!(["text", "image"]),
            "k2.5는 시야 모델"
        );
        assert_eq!(k25["reasoning"], Value::Bool(true), "번들 참조의 추론 유지");
        let thinking = got.iter().find(|m| st(m, "id") == "x-thinking").unwrap();
        assert_eq!(thinking["reasoning"], Value::Bool(true));
        let plain = got.iter().find(|m| st(m, "id") == "plain").unwrap();
        assert_eq!(
            (plain["reasoning"].clone(), plain["input"].clone()),
            (Value::Bool(false), serde_json::json!(["text"]))
        );
    }

    #[test]
    fn xiaomi_표준_키는_표준_주소를_쓰고_tts를_거른다() {
        let h = http(vec![(
            200,
            r#"{"data":[{"id":"mimo-v2-flash","display_name":"Flash Live"},{"id":"mimo-tts"},{"id":"a-tts-9"}]}"#,
        )]);
        let got = run(h.clone(), "xiaomi", Some("sk-1"), None).unwrap();
        assert_eq!(
            h.seen.lock().unwrap()[0].0,
            "https://api.xiaomimimo.com/v1/models"
        );
        let ids: Vec<&str> = got.iter().map(|m| st(m, "id")).collect();
        assert_eq!(ids, ["mimo-v2-flash"], "-tts가 id 어디든 있으면 걸러진다");
        let m = &got[0];
        assert_eq!(
            (st(m, "name"), st(m, "provider"), st(m, "api")),
            ("Flash Live", "xiaomi", "openai-completions")
        );
        assert!(m.get("thinking").is_some(), "번들 참조의 thinking 유지");
    }

    #[test]
    fn xiaomi_토큰_플랜은_리전_주소를_순서대로_시도한다() {
        // xiaomi-token-plan-sgp는 sgp 주소 하나만 쓴다(설정 주소를 무시).
        let h = http(vec![(200, r#"{"data":[{"id":"mimo-v2.5"}]}"#)]);
        let got = run(
            h.clone(),
            "xiaomi-token-plan-sgp",
            Some("sk-1"),
            Some("https://ignored.example/v1"),
        )
        .unwrap();
        assert_eq!(
            h.seen.lock().unwrap()[0].0,
            "https://token-plan-sgp.xiaomimimo.com/v1/models"
        );
        assert_eq!(st(&got[0], "provider"), "xiaomi-token-plan-sgp");
        assert_eq!(
            st(&got[0], "baseUrl"),
            "https://token-plan-sgp.xiaomimimo.com/v1"
        );

        // xiaomi + tp- 키: sgp 실패 → ams 성공이면 ams 결과를 돌려준다.
        let h2 = http(vec![(500, "{}"), (200, r#"{"data":[{"id":"mimo-v2.5"}]}"#)]);
        let got = run(h2.clone(), "xiaomi", Some("tp-9"), None).unwrap();
        let seen = h2.seen.lock().unwrap();
        assert_eq!(seen[0].0, "https://token-plan-sgp.xiaomimimo.com/v1/models");
        assert_eq!(seen[1].0, "https://token-plan-ams.xiaomimimo.com/v1/models");
        assert_eq!(
            st(&got[0], "baseUrl"),
            "https://token-plan-ams.xiaomimimo.com/v1"
        );
        drop(seen);

        // 401·403은 다른 리전을 시도하지 않고 실패한다.
        for status in [401, 403] {
            let h3 = http(vec![(status, "{}"), (200, r#"{"data":[{"id":"mimo-v2.5"}]}"#)]);
            assert_eq!(run(h3.clone(), "xiaomi", Some("tp-9"), None), None);
            assert_eq!(h3.seen.lock().unwrap().len(), 1, "{status}는 첫 리전에서 멈춘다");
        }
        // 404는 다음 리전으로 넘어간다.
        let h4 = http(vec![(404, "{}"), (404, "{}"), (200, r#"{"data":[{"id":"mimo-v2.5"}]}"#)]);
        let got = run(h4.clone(), "xiaomi", Some("tp-9"), None).unwrap();
        assert_eq!(h4.seen.lock().unwrap().len(), 3);
        assert_eq!(st(&got[0], "baseUrl"), "https://token-plan-cn.xiaomimimo.com/v1");
    }
}

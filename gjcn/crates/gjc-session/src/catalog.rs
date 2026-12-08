//! 번들 모델 카탈로그(`data/models.json`, 원본 `ai/src/models.json`)와 그 목록용 모델 표현.
//!
//! 원본: `ai/src/model-manager.ts:120-136`(안전한 id 거르기·퇴역 제외 뒤 등록), `ai/src/model-retirements.ts`.
//!
//! 목록 표현(`bundled()`)은 번들에 적힌 값을 그대로 쓴다. 모델 관리자 경로(`model_policy::bundled_models`)는 `enrichModelThinking`·
//! `applyGeneratedModelPolicies`·표시 이름 정리를 거친 값을 쓴다(캐시·새로 고침 결과가 이쪽).

use gjc_core::{Api, LongContextPricing, Model, ModelCost, ThinkingConfig};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::OnceLock;

const BUNDLED: &str = include_str!("../data/models.json");
const MAX_MODEL_ID_LENGTH: usize = 200;
const THINKING_ORDER: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];
const RETIRED: &[&str] = gjc_ai::model_family::RETIRED_MODEL_KEYS;

/// `--list-models`와 선택자 해석이 함께 쓰는 모델. api가 3종 밖이면 `model`은 `None`.
#[derive(Debug, Clone)]
pub struct ListedModel {
    pub provider: String,
    pub id: String,
    pub name: String,
    pub api: String,
    pub context_window: u64,
    pub max_tokens: u64,
    pub reasoning: bool,
    pub thinking_levels: Vec<String>,
    pub images: bool,
    /// $/1M 토큰: 입력·캐시 읽기(대표 변형 비교에 쓴다).
    pub cost_input: f64,
    pub cost_cache_read: f64,
    /// 카탈로그가 적은 thinking(모드·단계). 호스트 모델 조회가 `model`이 없는 항목에도 쓴다.
    pub thinking: Option<ThinkingConfig>,
    /// 카탈로그 thinking에 `levels`가 명시됐는가(호스트 모델 조회가 그대로 되돌려 준다).
    pub explicit_levels: bool,
    pub model: Option<Model>,
}

impl ListedModel {
    /// 이미 해석된 `gjc_core::Model`의 목록 표현.
    pub fn from_model(m: &Model) -> ListedModel {
        ListedModel {
            provider: m.provider.clone(),
            id: m.id.clone(),
            name: m.name.clone(),
            api: m.api.as_str().to_string(),
            context_window: m.context_window,
            max_tokens: m.max_tokens,
            reasoning: m.reasoning,
            thinking_levels: m.thinking.as_ref().map(|t| t.levels.clone()).unwrap_or_default(),
            images: m.supports_images(),
            cost_input: m.cost.input,
            cost_cache_read: m.cost.cache_read,
            thinking: m.thinking.clone(),
            explicit_levels: false,
            model: Some(m.clone()),
        }
    }
}

const AUDITED_REASONING_HOSTS: [&str; 34] = [
    "api.openai.com",
    "chatgpt.com",
    "openai.azure.com",
    "models.inference.ai.azure.com",
    "api.githubcopilot.com",
    "openrouter.ai",
    "api.cerebras.ai",
    "api.together.xyz",
    "fireworks.ai",
    "api.groq.com",
    "deepseek.com",
    "deepinfra.com",
    "mistral.ai",
    "api.x.ai",
    "api.z.ai",
    "api.kilo.ai",
    "opencode.ai",
    "api.moonshot.ai",
    "api.kimi.com",
    "maas.aliyuncs.com",
    "dashscope.aliyuncs.com",
    "dashscope-intl.aliyuncs.com",
    "bizrouter.ai",
    "cloud.gitlab.com",
    "huggingface.co",
    "labs.jb.gg",
    "mara.com",
    "nano-gpt.com",
    "nvidia.com",
    "opengateway.ai",
    "baidubce.com",
    "venice.ai",
    "xiaomimimo.com",
    "zenmux.ai",
];

fn hostname_of(base_url: &str) -> Option<String> {
    let rest = base_url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if authority.starts_with('[') { authority.split(']').next()?.trim_start_matches('[') } else { authority.split(':').next()? };
    (!host.is_empty()).then(|| host.to_lowercase())
}

fn host_matches(host: Option<&str>, suffix: &str) -> bool {
    host.is_some_and(|h| h == suffix || h.ends_with(&format!(".{suffix}")))
}

/// 원본 `isAuditedOpenAIReasoningTransport`(`openai-completions-compat.ts:103`).
fn is_audited_reasoning_transport(m: &Model) -> bool {
    if m.base_url.is_empty() && (m.provider == "openai" || m.provider == "azure-openai") {
        return true;
    }
    let host = hostname_of(&m.base_url);
    AUDITED_REASONING_HOSTS.iter().any(|s| host_matches(host.as_deref(), s))
}

/// `parseGrokGeneration`을 쓰는 곳은 "grok 4.5 이상" 판정뿐이다.
fn is_grok_id(id: &str) -> bool {
    let id = id.strip_prefix("x-ai/").unwrap_or(id);
    id.strip_prefix("grok-").and_then(|r| r.chars().next()).is_some_and(|c| c.is_ascii_digit() && c != '0')
}

pub fn is_direct_xai_effort_model(m: &Model) -> bool {
    if m.provider != "xai" || m.base_url.trim_end_matches('/') != "https://api.x.ai/v1" && m.base_url.trim_end_matches('/') != "https://api.x.ai" {
        return false;
    }
    let id = m.id.strip_prefix("x-ai/").unwrap_or(&m.id);
    let Some(rest) = id.strip_prefix("grok-") else { return false };
    let mut parts = rest.split(['.', '-']);
    let major: u32 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let minor: u32 = rest.split_once('.').and_then(|(_, r)| r.split(['-']).next()?.parse().ok()).unwrap_or(0);
    major > 4 || (major == 4 && minor >= 5)
}

/// 원본 `resolveOpenAICompat`의 추론 관련 두 값: (`thinkingFormat`, `supportsReasoningEffort`). 감사된 전송 판정까지 포함한다.
pub fn completions_compat(m: &Model) -> (String, bool) {
    let explicit = m.compat.get("supportsReasoningEffort").and_then(Value::as_bool);
    let audited = is_audited_reasoning_transport(m);
    let host = hostname_of(&m.base_url);
    let is_zai = host_matches(host.as_deref(), "api.z.ai");
    let is_openrouter = host_matches(host.as_deref(), "openrouter.ai");
    let is_grok = m.provider == "xai" || m.base_url.contains("api.x.ai") || is_grok_id(&m.id);
    let is_kimi = m.id.contains("moonshotai/kimi") || m.id.rsplit('/').next().is_some_and(|t| { let l = t.to_lowercase(); l.starts_with("kimi-") || l.starts_with("kimi.") });
    let moonshot = is_kimi && (host_matches(host.as_deref(), "api.moonshot.ai") || host_matches(host.as_deref(), "api.kimi.com"));
    let alibaba = ["maas.aliyuncs.com", "dashscope.aliyuncs.com", "dashscope-intl.aliyuncs.com"].iter().any(|s| host_matches(host.as_deref(), s));
    let detected_format = if audited && (is_zai || moonshot) {
        "zai"
    } else if audited && is_openrouter {
        "openrouter"
    } else if audited && alibaba && m.id.to_lowercase().contains("qwen") {
        "qwen"
    } else {
        "openai"
    };
    let format = m.compat.get("thinkingFormat").and_then(Value::as_str).unwrap_or(detected_format).to_string();
    let effort = explicit.unwrap_or(audited && ((!is_grok && !is_zai) || is_openrouter || is_direct_xai_effort_model(m)));
    (format, effort)
}

/// 원본 `modelSupportsReasoningControl`(`model-thinking.ts:296`). 사용자에게 보이는 reasoning 조절이 있는 전송인지.
/// MiniMax 직통 경로는 M3 스위치만 조절로 친다(`getMiniMaxThinkingMode`).
pub fn supports_reasoning_control(m: &Model) -> bool {
    if !m.reasoning {
        return false;
    }
    if let Some(mode) = gjc_ai::model_family::minimax_thinking_mode(m) {
        return mode == gjc_ai::model_family::MiniMaxThinkingMode::Toggle;
    }
    let explicit = m.compat.get("supportsReasoningEffort").and_then(Value::as_bool);
    match m.api {
        Api::OpenAiCompletions => {
            if explicit == Some(false) {
                return false;
            }
            let audited = is_audited_reasoning_transport(m);
            if explicit != Some(true) && !audited {
                return false;
            }
            let (format, effort) = completions_compat(m);
            format != "openai" || effort
        }
        Api::OpenAiResponses | Api::OpenAiCodexResponses | Api::AzureOpenAiResponses => explicit.unwrap_or_else(|| is_audited_reasoning_transport(m)),
        // 원본은 위 분기에 안 걸린 전송은 모두 `true`.
        Api::AnthropicMessages | Api::BedrockConverseStream | Api::GoogleGenerativeAi | Api::GoogleVertex | Api::OllamaChat | Api::GrokCliResponses | Api::AntigravityAcp => true,
    }
}

/// 원본 `isRetiredModelKey`.
pub fn is_retired(provider: &str, id: &str) -> bool {
    RETIRED.contains(&format!("{provider}/{id}").as_str())
}

/// 원본 `isSafeCatalogModelId`: 공백뿐이거나 200자 초과이거나 제어 문자가 있으면 버린다.
pub fn is_safe_model_id(id: &str) -> bool {
    !id.trim().is_empty() && id.chars().count() <= MAX_MODEL_ID_LENGTH && !id.chars().any(|c| matches!(c as u32, 0..=0x1f | 0x7f..=0x9f))
}

pub(crate) fn thinking_of(v: &Value) -> Option<ThinkingConfig> {
    let t = v.as_object()?;
    let rank = |k: &str| t.get(k).and_then(Value::as_str).and_then(|s| THINKING_ORDER.iter().position(|x| *x == s));
    let levels: Vec<String> = match t.get("levels").and_then(Value::as_array) {
        Some(l) => l.iter().filter_map(Value::as_str).map(str::to_string).collect(),
        None => {
            let lo = rank("minLevel").unwrap_or(0);
            let hi = rank("maxLevel").unwrap_or(THINKING_ORDER.len() - 1);
            THINKING_ORDER.iter().enumerate().filter(|(i, _)| *i >= lo && *i <= hi).map(|(_, s)| (*s).to_string()).collect()
        }
    };
    Some(ThinkingConfig {
        mode: t.get("mode").and_then(Value::as_str).map(str::to_string),
        levels,
        default_level: t.get("defaultLevel").and_then(Value::as_str).map(str::to_string),
    })
}

fn num(v: &Value, key: &str) -> f64 {
    v.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

fn cost_of(c: &Value) -> ModelCost {
    ModelCost { input: num(c, "input"), output: num(c, "output"), cache_read: num(c, "cacheRead"), cache_write: num(c, "cacheWrite") }
}

fn convert(provider: &str, id: &str, v: &Value) -> Option<ListedModel> {
    let obj = v.as_object()?;
    let api = obj.get("api")?.as_str()?.to_string();
    let name = obj.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or(id).to_string();
    let reasoning = obj.get("reasoning").and_then(Value::as_bool).unwrap_or(false);
    let input: Vec<String> = obj.get("input").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    let context_window = obj.get("contextWindow").and_then(Value::as_u64).unwrap_or(0);
    let max_tokens = obj.get("maxTokens").and_then(Value::as_u64).unwrap_or(0);
    let thinking = obj.get("thinking").and_then(thinking_of);
    let cost = obj.get("cost").map(cost_of).unwrap_or_default();
    let headers: BTreeMap<String, String> =
        obj.get("headers").and_then(Value::as_object).map(|h| h.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect()).unwrap_or_default();
    let model = Api::parse(&api).map(|api_enum| Model {
        id: id.to_string(),
        name: name.clone(),
        api: api_enum,
        provider: provider.to_string(),
        base_url: obj.get("baseUrl").and_then(Value::as_str).unwrap_or_default().to_string(),
        reasoning,
        input: input.clone(),
        cost,
        context_window,
        max_tokens,
        headers,
        compat: obj.get("compat").cloned().unwrap_or(Value::Null),
        thinking: thinking.clone(),
        // 발견 모델(예: opencodex `opencodex/<id>`)은 요청에 실을 원래 id를 `wireModelId`로 나른다.
        wire_model_id: obj.get("wireModelId").and_then(Value::as_str).filter(|w| !w.is_empty()).map(str::to_string),
        // 원본 `Model.applyPatchToolType`: 번들 카탈로그가 정한 `"freeform"`만 받는다.
        max_tokens_configured: false,
        apply_patch_tool_type: obj.get("applyPatchToolType").and_then(Value::as_str).filter(|v| *v == "freeform").map(str::to_string),
        is_oauth: obj.get("isOAuth").and_then(Value::as_bool).unwrap_or(false),
        long_context_pricing: obj.get("longContextPricing").and_then(|p| {
            Some(LongContextPricing { threshold: p.get("threshold")?.as_f64()?, cost: cost_of(p.get("cost")?) })
        }),
        cache_retention: obj.get("cacheRetention").and_then(Value::as_str).and_then(gjc_core::model::CacheRetention::parse),
        stream_idle_timeout_ms: obj.get("streamIdleTimeoutMs").and_then(Value::as_u64),
        request_transform: obj.get("requestTransform").and_then(gjc_core::model::RequestTransform::from_json),
        context_promotion_target: obj.get("contextPromotionTarget").and_then(Value::as_str).map(str::to_string),
    });
    Some(ListedModel {
        provider: provider.to_string(),
        id: id.to_string(),
        name,
        api,
        context_window,
        max_tokens,
        reasoning,
        thinking_levels: thinking.as_ref().map(|t| t.levels.clone()).unwrap_or_default(),
        images: input.iter().any(|i| i == "image"),
        cost_input: cost.input,
        cost_cache_read: cost.cache_read,
        thinking,
        explicit_levels: obj.get("thinking").and_then(|t| t.get("levels")).is_some(),
        model,
    })
}

/// 모델 JSON 객체의 목록 표현(`provider`·`id`는 객체 안의 값을 쓴다). api가 없으면 `None`.
pub fn convert_value(v: &Value) -> Option<ListedModel> {
    let id = v.get("id")?.as_str()?;
    let provider = v.get("provider")?.as_str()?;
    convert(provider, id, v)
}

/// 번들 `models.json`(약 2 MB)의 공급자 하나. 파일은 한 번만 해석하고(조회마다 따로 해석하면 시작에서 십수 ms씩 더 든다),
/// 목록 표현으로의 변환은 공급자별로 처음 조회할 때 한 번만 한다. 자격 없는 공급자는 시작에서 변환하지 않는다.
struct ProviderSlot {
    id: String,
    models: serde_json::Map<String, Value>,
    listed: OnceLock<Vec<ListedModel>>,
}

fn raw_catalog() -> &'static [ProviderSlot] {
    static RAW: OnceLock<Vec<ProviderSlot>> = OnceLock::new();
    RAW.get_or_init(|| {
        let Ok(Value::Object(providers)) = serde_json::from_str::<Value>(BUNDLED) else { return Vec::new() };
        providers
            .into_iter()
            .map(|(id, models)| ProviderSlot { id, models: match models { Value::Object(m) => m, _ => serde_json::Map::new() }, listed: OnceLock::new() })
            .collect()
    })
}

fn slot(provider: &str) -> Option<&'static ProviderSlot> {
    raw_catalog().iter().find(|s| s.id == provider)
}

fn slot_models(slot: &'static ProviderSlot) -> &'static serde_json::Map<String, Value> {
    &slot.models
}

/// 번들 카탈로그의 공급자 id(파일 순서).
pub fn bundled_providers() -> impl Iterator<Item = &'static str> {
    raw_catalog().iter().map(|s| s.id.as_str())
}

/// 번들 `models.json`의 한 공급자 항목(파일 순서 그대로, 원본 `getBundledCatalog()[provider]`). 없으면 빈 목록.
pub fn bundled_raw(provider: &str) -> Vec<(&'static str, &'static Value)> {
    slot(provider).map(|s| slot_models(s).iter().map(|(k, v)| (k.as_str(), v)).collect()).unwrap_or_default()
}

/// 원본 `isImageOnlyModel`(`ai/src/models.ts:148`): 출력이 이미지 하나뿐인 번들 모델인가. models.yml 모델은 `output`을 싣지 않으므로 해당 없다.
pub fn is_image_only(provider: &str, id: &str) -> bool {
    bundled_raw(provider).iter().any(|(key, v)| {
        v.get("id").and_then(Value::as_str).unwrap_or(key) == id
            && v.get("output").and_then(Value::as_array).is_some_and(|o| o.len() == 1 && o[0].as_str() == Some("image"))
    })
}

/// 번들 카탈로그의 한 공급자 목록(퇴역·안전하지 않은 id 제외, 파일 순서). 처음 부를 때 한 번만 변환한다.
pub fn bundled_provider(provider: &str) -> &'static [ListedModel] {
    slot(provider).map(slot_listed).unwrap_or_default()
}

fn slot_listed(slot: &'static ProviderSlot) -> &'static [ListedModel] {
    slot.listed.get_or_init(|| {
        let provider = slot.id.as_str();
        let mut out = Vec::new();
        for (key, v) in slot_models(slot) {
            let id = v.get("id").and_then(Value::as_str).unwrap_or(key);
            if !is_safe_model_id(id) || is_retired(provider, id) {
                continue;
            }
            if let Some(mut m) = convert(provider, id, v) {
                // 원본 `#applyHardcodedModelPolicies`(`model-registry.ts:6492`): github-copilot·jetbrains-junie 말고는 gpt-5.4를 1M으로 둔다.
                if id == "gpt-5.4" && provider != "github-copilot" && provider != "jetbrains-junie" {
                    m.context_window = 1_000_000;
                    if let Some(model) = m.model.as_mut() {
                        model.context_window = 1_000_000;
                    }
                }
                out.push(m);
            }
        }
        out
    })
}

/// [`bundled`]와 같은 순서·같은 거르기의 모델 id만(모델 변환 없이). 공식 id 집합처럼 id만 필요한 곳이 쓴다.
pub fn bundled_ids() -> impl Iterator<Item = &'static str> {
    raw_catalog().iter().flat_map(|slot| {
        slot_models(slot).iter().filter_map(move |(key, v)| {
            let id = v.get("id").and_then(Value::as_str).unwrap_or(key);
            let listed = v.get("api").is_some_and(Value::is_string) && is_safe_model_id(id) && !is_retired(&slot.id, id);
            listed.then_some(id)
        })
    })
}

/// 번들 카탈로그 전체(퇴역·안전하지 않은 id 제외, 공급자·모델 모두 파일 순서). 처음 부를 때 한 번만 모은다.
pub fn bundled() -> &'static [ListedModel] {
    static CATALOG: OnceLock<Vec<ListedModel>> = OnceLock::new();
    CATALOG.get_or_init(|| raw_catalog().iter().flat_map(slot_listed).cloned().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 번들_id_목록은_변환_목록과_같은_순서다() {
        let ids: Vec<&str> = bundled_ids().collect();
        let listed: Vec<&str> = bundled().iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, listed);
        let per_provider: Vec<&str> = bundled_providers().flat_map(bundled_provider).map(|m| m.id.as_str()).collect();
        assert_eq!(per_provider, listed);
        assert!(is_image_only("openai", "gpt-image-2"));
        assert!(!is_image_only("openai", "gpt-5.4"));
        assert!(!is_image_only("없는-공급자", "gpt-image-2"));
    }

    #[test]
    fn 번들_카탈로그는_퇴역_모델을_빼고_모든_공급자를_담는다() {
        let all = bundled();
        assert!(all.len() > 4000);
        assert!(all.iter().all(|m| !is_retired(&m.provider, &m.id)));
        let m = all.iter().find(|m| m.provider == "anthropic" && m.id == "claude-sonnet-4-6").unwrap();
        assert_eq!((m.context_window, m.max_tokens, m.images), (1_000_000, 128_000, true));
        assert_eq!(m.thinking_levels.join(","), "minimal,low,medium,high");
        assert_eq!(m.model.as_ref().unwrap().api, Api::AnthropicMessages);
    }

    #[test]
    fn 지원하지_않는_api의_모델은_목록용으로만_남는다() {
        let m = bundled().iter().find(|m| Api::parse(&m.api).is_none()).expect("번들에 해석 못 하는 api의 모델이 있어야 한다");
        assert!(m.model.is_none());
        // bedrock은 이제 지원하는 api다.
        let b = bundled().iter().find(|m| m.api == "bedrock-converse-stream").unwrap();
        assert_eq!(b.model.as_ref().map(|x| x.api), Some(Api::BedrockConverseStream));
    }

    #[test]
    fn gpt_5_4는_컨텍스트_1m_정책을_받는다_copilot은_제외() {
        let get = |p: &str| bundled().iter().find(|m| m.provider == p && m.id == "gpt-5.4").map(|m| (m.context_window, m.model.as_ref().map(|x| x.context_window)));
        assert_eq!(get("openai"), Some((1_000_000, Some(1_000_000))));
        let copilot = get("github-copilot");
        assert!(copilot.is_none() || copilot.unwrap().0 != 1_000_000);
    }

    #[test]
    fn 명시한_levels는_범위_계산보다_앞선다() {
        let m = bundled().iter().find(|m| m.provider == "anthropic" && m.id == "claude-opus-4-6").unwrap();
        assert_eq!(m.thinking_levels.join(","), "minimal,low,medium,high,max");
    }

    #[test]
    fn 번들_모델의_thinking은_reasoning_조절_판정과_어긋나지_않는다() {
        let bad: Vec<String> = bundled()
            .iter()
            .filter_map(|m| {
                let model = m.model.as_ref()?;
                (!m.thinking_levels.is_empty() && !supports_reasoning_control(model)).then(|| format!("{}/{}", m.provider, m.id))
            })
            .collect();
        // 남는 10개는 원본의 생성 정책이 따로 손보는 모델(grok 계열 라우팅, MiniMax M3 스위치)이다.
        assert!(bad.len() <= 10, "{} {:?}", bad.len(), &bad[..bad.len().min(10)]);
    }

    #[test]
    fn 감사되지_않은_호환_엔드포인트는_reasoning_조절이_없다() {
        let mut m = bundled().iter().find(|m| m.provider == "anthropic").unwrap().model.clone().unwrap();
        m.api = Api::OpenAiCompletions;
        m.base_url = "http://127.0.0.1:9/v1".into();
        m.reasoning = true;
        m.compat = Value::Null;
        assert!(!supports_reasoning_control(&m));
        m.compat = serde_json::json!({"supportsReasoningEffort": true});
        assert!(supports_reasoning_control(&m));
        m.compat = serde_json::json!({"thinkingFormat": "zai"});
        assert!(!supports_reasoning_control(&m), "감사 안 된 호스트는 thinkingFormat만으로 켜지지 않는다");
        m.compat = Value::Null;
        m.base_url = "https://api.openai.com/v1".into();
        assert!(supports_reasoning_control(&m));
    }

    #[test]
    fn 안전하지_않은_id는_버린다() {
        assert!(!is_safe_model_id("  "));
        assert!(!is_safe_model_id("a\u{7}b"));
        assert!(!is_safe_model_id(&"x".repeat(201)));
        assert!(is_safe_model_id("gpt-5"));
    }

    #[test]
    fn 최신_번들_모델과_제거된_공급자를_반영한다() {
        let all = bundled();
        let has = |p: &str, id: &str| all.iter().any(|m| m.provider == p && m.id == id);
        // #7778: Claude Fable 5.2 (Bedrock us./global. profile-only; no bare Fable 5.2, no retired EU Fable 5.1)
        assert!(has("anthropic", "claude-fable-5-2"));
        assert!(has("amazon-bedrock", "us.anthropic.claude-fable-5-2"));
        assert!(has("amazon-bedrock", "global.anthropic.claude-fable-5-2"));
        assert!(!has("amazon-bedrock", "anthropic.claude-fable-5-2"));
        assert!(!has("amazon-bedrock", "eu.anthropic.claude-fable-5-2"));
        assert!(!has("amazon-bedrock", "eu.anthropic.claude-fable-5-1"));
        assert!(is_retired("amazon-bedrock", "eu.anthropic.claude-fable-5-1"));
        // #7862: GPT-6.2 Astra & Sol
        assert!(has("openai", "gpt-6.2-astra"));
        assert!(has("openai", "gpt-6.2-sol"));
        assert!(has("openai-codex", "gpt-6.2-astra"));
        assert!(has("openai-codex", "gpt-6.2-sol"));
        // #7755: Gemini 4 Carbon
        assert!(has("google", "gemini-4-carbon"));
        assert!(has("google-vertex", "gemini-4-carbon"));
        // #8197: google-antigravity & google-gemini-cli removed
        assert!(!bundled_providers().any(|p| p == "google-antigravity" || p == "google-gemini-cli"));
    }
}

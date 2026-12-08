//! 공급자 사슬 해석(원본 `web/search/provider.ts`의 `resolveProviderChain`와 그 보조 판정들).

use std::collections::BTreeMap;

use super::{SearchError, SearchParams, SearchResponse, compat, providers};

/// 원본 `CONFIGURABLE_SEARCH_PROVIDER_IDS`.
pub const CONFIGURABLE: [&str; 18] = [
    "duckduckgo", "insane", "exa", "brave", "jina", "kimi", "zai", "anthropic", "perplexity", "gemini", "codex", "xai", "tavily", "parallel", "kagi", "synthetic", "searxng", "keenable",
];

/// 설정에서 읽은 검색 정책(원본 `searchPolicyFromSettings`).
#[derive(Debug, Clone, Default)]
pub struct SearchSettings {
    /// `providers.webSearch`(설정돼 있거나 `auto`가 아니면) 아니면 `web_search.provider`. `auto`가 기본.
    pub preferred: String,
    /// `web_search.fallback`에서 설정 가능한 id만.
    pub fallback: Vec<String>,
    /// `web_search.timeout`을 사용자가 정했을 때만(밀리초).
    pub hard_timeout_ms: Option<u64>,
}

/// 활성 모델의 검색용 맥락(원본 `ActiveSearchModelContext` + 해석된 자격).
#[derive(Debug, Clone, Default)]
pub struct ActiveModel {
    pub provider: String,
    pub model_id: String,
    pub wire_model_id: Option<String>,
    pub api: String,
    pub base_url: String,
    pub headers: BTreeMap<String, String>,
    pub api_key: Option<String>,
    pub owner_auth_override: bool,
    pub web_search: Option<String>,
}

/// 사슬의 공급자 하나.
#[derive(Debug, Clone)]
pub enum Provider {
    DuckDuckGo,
    Keenable,
    OpenAiCompatible,
    Brave,
    Jina,
    Tavily,
    /// 이 재구현이 검색하지 못하는 공급자.
    Unsupported(String),
}

pub fn label_of(id: &str) -> String {
    match id {
        "exa" => "Exa",
        "brave" => "Brave",
        "jina" => "Jina",
        "perplexity" => "Perplexity",
        "kimi" => "Kimi",
        "zai" => "Z.AI",
        "anthropic" => "Anthropic",
        "gemini" => "Gemini",
        "codex" => "OpenAI",
        "xai" => "xAI",
        "tavily" => "Tavily",
        "parallel" => "Parallel",
        "kagi" => "Kagi",
        "synthetic" => "Synthetic",
        "searxng" => "SearXNG",
        "keenable" => "Keenable",
        "duckduckgo" => "DuckDuckGo",
        "insane" => "Insane",
        "openai-compatible" => "OpenAI-compatible",
        other => other,
    }
    .to_string()
}

impl Provider {
    pub fn id(&self) -> &str {
        match self {
            Self::DuckDuckGo => "duckduckgo",
            Self::Keenable => "keenable",
            Self::OpenAiCompatible => "openai-compatible",
            Self::Brave => "brave",
            Self::Jina => "jina",
            Self::Tavily => "tavily",
            Self::Unsupported(id) => id,
        }
    }

    pub fn label(&self) -> String {
        label_of(self.id())
    }

    pub async fn search(&self, p: &SearchParams) -> Result<SearchResponse, SearchError> {
        match self {
            Self::DuckDuckGo => providers::duckduckgo(p).await,
            Self::Keenable => providers::keenable(p).await,
            Self::OpenAiCompatible => compat::search(p).await,
            Self::Brave => providers::brave(p).await,
            Self::Jina => providers::jina(p).await,
            Self::Tavily => providers::tavily(p).await,
            Self::Unsupported(id) => Err(SearchError::provider(id, format!("{id}: web search provider is not supported by gjcn"), None)),
        }
    }

    fn from_id(id: &str) -> Self {
        match id {
            "duckduckgo" => Self::DuckDuckGo,
            "keenable" => Self::Keenable,
            "openai-compatible" => Self::OpenAiCompatible,
            "brave" => Self::Brave,
            "jina" => Self::Jina,
            "tavily" => Self::Tavily,
            other => Self::Unsupported(other.to_string()),
        }
    }
}

/// 공급자 키는 원본 `getEnvApiKey`(`$credentialEnv`)로, 쿠키·엔드포인트(`PERPLEXITY_COOKIES`·`SEARXNG_ENDPOINT`)는 병합 환경(`$env`)으로 본다.
fn env(name: &str) -> bool {
    if matches!(name, "PERPLEXITY_COOKIES" | "SEARXNG_ENDPOINT") {
        return std::env::var(name).is_ok_and(|v| !v.trim().is_empty());
    }
    gjc_core::startup_env::credential_var(name).is_some()
}

/// 공급자가 지금 쓸 수 있는가(원본 `isAvailable`). 저장된 자격(`agent.db`)은 보지 않고 환경 변수만 본다.
fn is_available(id: &str, settings_exa: bool) -> bool {
    match id {
        "duckduckgo" | "insane" | "keenable" => true,
        "brave" => env("BRAVE_API_KEY"),
        "jina" => env("JINA_API_KEY"),
        "tavily" => env("TAVILY_API_KEY"),
        "exa" => settings_exa && env("EXA_API_KEY"),
        "parallel" => env("PARALLEL_API_KEY"),
        "perplexity" => env("PERPLEXITY_API_KEY") || env("PERPLEXITY_COOKIES"),
        "kimi" => env("MOONSHOT_SEARCH_API_KEY") || env("KIMI_SEARCH_API_KEY"),
        "zai" => env("ZAI_API_KEY"),
        "synthetic" => env("SYNTHETIC_API_KEY"),
        "anthropic" => env("ANTHROPIC_SEARCH_API_KEY"),
        "searxng" => env("SEARXNG_ENDPOINT"),
        _ => false,
    }
}

fn append_available(chain: &mut Vec<String>, id: &str) {
    if chain.iter().any(|c| c == id) {
        return;
    }
    if is_available(id, true) {
        chain.push(id.to_string());
    }
}

fn model_provider_to_search(provider: &str) -> Option<&'static str> {
    Some(match provider {
        "openai" | "openai-codex" | "openai-responses" => "codex",
        "xai" => "xai",
        "anthropic" => "anthropic",
        "google" | "gemini" => "gemini",
        "moonshot" | "kimi-code" | "kimi" => "kimi",
        "zai" => "zai",
        "perplexity" => "perplexity",
        "synthetic" => "synthetic",
        _ => return None,
    })
}

fn is_anthropic_wire(api: &str) -> bool {
    api == "anthropic-messages"
}

fn is_google_wire(api: &str) -> bool {
    matches!(api, "google-generative-ai" | "google-generative-language" | "gemini-wire" | "google-vertex")
}

fn is_generative_language_wire(api: &str) -> bool {
    matches!(api, "google-generative-ai" | "google-generative-language" | "gemini-wire")
}

fn is_openai_compat_wire(api: &str) -> bool {
    matches!(api, "openai-responses" | "openai-completions" | "azure-openai-responses")
}

fn looks_hosted_model_id(id: &str) -> bool {
    let id = id.to_lowercase();
    ["gpt-", "o-", "chatgpt-", "text-", "davinci", "babbage", "curie"].iter().any(|p| id.starts_with(p)) || (id.starts_with('o') && id.as_bytes().get(1).is_some_and(u8::is_ascii_digit))
}

fn looks_xai_model_id(id: &str) -> bool {
    let id = id.to_lowercase();
    id.starts_with("grok-") || id.starts_with("x-ai/grok-") || id.starts_with("xai/grok-")
}

fn looks_xai_family(ctx: &ActiveModel) -> bool {
    looks_xai_model_id(ctx.wire_model_id.as_deref().unwrap_or_default()) || looks_xai_model_id(&ctx.model_id)
}

fn looks_openai_family(ctx: &ActiveModel) -> bool {
    looks_hosted_model_id(ctx.wire_model_id.as_deref().unwrap_or_default()) || looks_hosted_model_id(&ctx.model_id)
}

/// URL의 호스트(소문자, 대괄호·끝점 제거). 파싱하지 못하면 `None`.
fn normalized_host(base_url: &str) -> Option<String> {
    let rest = base_url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next()?;
    let host = if let Some(v6) = authority.strip_prefix('[') { v6.split(']').next()?.to_string() } else { authority.split(':').next()?.to_string() };
    Some(host.to_lowercase().trim_end_matches('.').to_string())
}

fn is_official_gemini_base_url(base: &str) -> bool {
    if base.trim().is_empty() {
        return true;
    }
    normalized_host(base).is_some_and(|h| h == "generativelanguage.googleapis.com")
}

fn is_official_xai_base_url(base: &str) -> bool {
    base.trim().is_empty() || normalized_host(base).is_some_and(|h| h == "api.x.ai")
}

fn is_openai_official_base_url(base: &str) -> bool {
    if base.trim().is_empty() {
        return true;
    }
    normalized_host(base).is_some_and(|h| h == "api.openai.com" || h == "chatgpt.com" || h.ends_with(".openai.com") || h.ends_with(".chatgpt.com"))
}

fn has_custom_gemini_context(ctx: &ActiveModel) -> bool {
    if !is_google_wire(&ctx.api) {
        return false;
    }
    if ctx.owner_auth_override {
        return true;
    }
    !is_official_gemini_base_url(&ctx.base_url)
}

fn has_custom_xai_context(ctx: &ActiveModel) -> bool {
    if !is_openai_compat_wire(&ctx.api) {
        return false;
    }
    if ctx.owner_auth_override {
        return true;
    }
    let provider = ctx.provider.to_lowercase();
    if provider == "xai" && !is_official_xai_base_url(&ctx.base_url) {
        return true;
    }
    if !looks_xai_family(ctx) {
        return false;
    }
    if !is_official_xai_base_url(&ctx.base_url) {
        return true;
    }
    provider != "xai"
}

fn infer_native_provider(ctx: &ActiveModel) -> Option<&'static str> {
    if ctx.web_search.as_deref() == Some("off") {
        return None;
    }
    let model_id = ctx.wire_model_id.as_deref().unwrap_or(&ctx.model_id).to_lowercase();
    if model_id.starts_with("claude-") && is_anthropic_wire(&ctx.api) {
        return Some("anthropic");
    }
    if model_id.starts_with("gemini-") && is_google_wire(&ctx.api) && !has_custom_gemini_context(ctx) {
        return Some("gemini");
    }
    if looks_xai_family(ctx) && is_openai_compat_wire(&ctx.api) && ctx.provider.to_lowercase() == "xai" && !has_custom_xai_context(ctx) {
        return Some("xai");
    }
    if !ctx.owner_auth_override && looks_openai_family(ctx) && is_openai_compat_wire(&ctx.api) && is_openai_official_base_url(&ctx.base_url) {
        return Some("codex");
    }
    None
}

fn can_use_direct_mapping(ctx: &ActiveModel, id: &str) -> bool {
    if ctx.web_search.as_deref() == Some("off") {
        return false;
    }
    if id == "gemini" && has_custom_gemini_context(ctx) {
        return false;
    }
    if id == "xai" && has_custom_xai_context(ctx) {
        return false;
    }
    if id != "codex" {
        return true;
    }
    if ctx.owner_auth_override {
        return false;
    }
    is_openai_official_base_url(&ctx.base_url)
}

/// 활성 모델 자체의 자격으로 직접 쓰는 공급자(원본 `activeContextNativeId`).
fn active_context_native_id(ctx: &ActiveModel) -> Option<&'static str> {
    if ctx.web_search.as_deref() == Some("off") {
        return None;
    }
    let model_id = ctx.wire_model_id.as_deref().unwrap_or(&ctx.model_id).to_lowercase();
    if is_anthropic_wire(&ctx.api) && model_id.starts_with("claude-") {
        return Some("anthropic");
    }
    if is_generative_language_wire(&ctx.api) && model_id.starts_with("gemini-") {
        return Some("gemini");
    }
    if is_openai_compat_wire(&ctx.api) && has_custom_xai_context(ctx) && (looks_xai_family(ctx) || ctx.provider.to_lowercase() == "xai") {
        return Some("xai");
    }
    if ctx.api == "openai-responses" || ctx.api == "openai-completions" {
        return Some("openai-compatible");
    }
    None
}

fn can_use_generic_credentials(ctx: &ActiveModel) -> bool {
    ctx.api_key.as_deref().is_some_and(|k| !k.is_empty()) || ctx.headers.keys().any(|k| matches!(k.to_lowercase().as_str(), "authorization" | "x-api-key" | "x-goog-api-key"))
}

/// 원본 `resolveProviderChain`(사슬 캐시 제외).
pub fn resolve_chain(settings: &SearchSettings, ctx: Option<&ActiveModel>) -> Vec<Provider> {
    let mut chain: Vec<String> = Vec::new();
    let preferred = if settings.preferred.is_empty() { "auto" } else { settings.preferred.as_str() };
    if preferred != "auto" && CONFIGURABLE.contains(&preferred) {
        append_available(&mut chain, preferred);
    } else if let Some(ctx) = ctx {
        if let Some(direct) = model_provider_to_search(&ctx.provider.to_lowercase()).filter(|d| can_use_direct_mapping(ctx, d)) {
            append_available(&mut chain, direct);
        }
        if let Some(inferred) = infer_native_provider(ctx) {
            append_available(&mut chain, inferred);
        }
        if chain.is_empty()
            && let Some(native) = active_context_native_id(ctx)
            && can_use_generic_credentials(ctx)
        {
            chain.push(native.to_string());
        }
    }
    for id in &settings.fallback {
        if CONFIGURABLE.contains(&id.as_str()) {
            append_available(&mut chain, id);
        }
    }
    if !chain.iter().any(|c| c == "duckduckgo") {
        chain.push("duckduckgo".to_string());
    }
    chain.iter().map(|id| Provider::from_id(id)).collect()
}

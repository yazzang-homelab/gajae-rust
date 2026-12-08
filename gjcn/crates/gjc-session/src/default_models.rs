//! 공급자별 큐레이트 기본 모델 표. 원본 `DEFAULT_MODEL_PER_PROVIDER`(`ai/src/provider-models/descriptors.ts` 386: 공급자 설명자 순서 +
//! 설명자에 없는 특수 공급자 덮어쓰기)를 bun으로 실제 모듈에서 뽑은 값이다(`Object.entries` 순서 그대로). 모델 자동 선택(`findInitialModel`·
//! `orderByProviderDefaultFirst`)이 이 순서대로 공급자의 기본 모델을 훑는다.

pub const DEFAULT_MODEL_PER_PROVIDER: &[(&str, &str)] = &[
    ("anthropic", "claude-sonnet-5"),
    ("alibaba-token-plan", "deepseek-v4-pro"),
    ("openai", "gpt-5.4"),
    ("opencodex", "gpt-5.4"),
    ("groq", "openai/gpt-oss-120b"),
    ("huggingface", "deepseek-ai/DeepSeek-R1"),
    ("cerebras", "zai-glm-4.6"),
    ("fireworks", "kimi-k2.6"),
    ("firepass", "kimi-k2.6-turbo"),
    ("fugu", "fugu"),
    ("xai", "grok-4-fast-non-reasoning"),
    ("deepseek", "deepseek-v4-pro"),
    ("deepinfra", "deepseek-ai/DeepSeek-V3.2"),
    ("mistral", "devstral-medium-latest"),
    ("nvidia", "nvidia/llama-3.1-nemotron-70b-instruct"),
    ("nanogpt", "openai/gpt-5.4"),
    ("opencode-zen", "claude-sonnet-4-6"),
    ("opencode-go", "kimi-k2.5"),
    ("commandcode-goat", "zai-org/GLM-5.3"),
    ("openrouter", "openai/gpt-5.4"),
    ("kilo", "anthropic/claude-sonnet-4.5"),
    ("vercel-ai-gateway", "anthropic/claude-sonnet-4-6"),
    ("ollama", "gpt-oss:20b"),
    ("ollama-cloud", "gpt-oss:120b"),
    ("cloudflare-ai-gateway", "claude-sonnet-4-5"),
    ("kimi-code", "kimi-k2.5"),
    ("qwen-portal", "coder-model"),
    ("synthetic", "hf:moonshotai/Kimi-K2.5"),
    ("venice", "llama-3.3-70b"),
    ("litellm", "claude-opus-4-6"),
    ("lm-studio", "llama-3-8b"),
    ("omlx", "Qwen3.5-122B-A10B-Q4"),
    ("rapid-mlx", "mlx-community/Qwen3.5-4B-MLX-4bit"),
    ("vllm", "gpt-oss-20b"),
    ("sglang", "gpt-oss-20b"),
    ("moonshot", "kimi-k2.5"),
    ("qianfan", "deepseek-v3.2"),
    ("together", "moonshotai/Kimi-K2.5"),
    ("xiaomi", "mimo-v2-flash"),
    ("xiaomi-token-plan-ams", "mimo-v2.5"),
    ("xiaomi-token-plan-cn", "mimo-v2.5"),
    ("xiaomi-token-plan-sgp", "mimo-v2.5"),
    ("zenmux", "anthropic/claude-opus-4.6"),
    ("opengateway", "openai/gpt-4o"),
    ("bizrouter", "anthropic/claude-sonnet-4.5"),
    ("mara", "DeepSeek-V3.1"),
    ("zai", "glm-5.3"),
    ("glm-zcode", "glm-5.2"),
    ("jetbrains-junie", "claude-sonnet-4-6"),
    ("devin", "adaptive"),
    ("agy", "gemini-4-neon"),
    ("github-copilot", "gpt-4o"),
    ("google", "gemini-2.5-pro"),
    ("cursor", "claude-sonnet-4-6"),
    ("kiro", "auto"),
    ("azure-openai", "gpt-4.1"),
    ("amazon-bedrock", "us.anthropic.claude-opus-4-6-v1"),
    ("google-vertex", "gemini-3-pro-preview"),
    ("minimax", "MiniMax-M3"),
    ("minimax-code", "MiniMax-M3"),
    ("minimax-code-cn", "MiniMax-M3"),
    ("openai-codex", "gpt-5.5"),
    ("gitlab-duo", "duo-chat-sonnet-4-5"),
];

/// 원본 `orderByProviderDefaultFirst`(`sdk/session.ts:1572`): 공급자 우선순위(`provider_order`, 뒤에 표 순서가 이어진다)대로 각 공급자의
/// 큐레이트 기본 모델을 앞세우고, 나머지는 원래 순서를 지킨다. 기본 모델이 하나도 없으면 후보 그대로다.
pub fn order_by_provider_default_first<'a>(candidates: &[&'a gjc_core::Model], provider_order: &[String]) -> Vec<&'a gjc_core::Model> {
    let mut preferred: Vec<&gjc_core::Model> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let table_order = DEFAULT_MODEL_PER_PROVIDER.iter().map(|(p, _)| (*p).to_string());
    for raw in provider_order.iter().cloned().chain(table_order) {
        let provider = raw.trim().to_lowercase();
        if provider.is_empty() || seen.contains(&provider) {
            continue;
        }
        let Some((_, default_id)) = DEFAULT_MODEL_PER_PROVIDER.iter().find(|(p, _)| *p == provider) else { continue };
        seen.push(provider.clone());
        preferred.extend(candidates.iter().copied().filter(|c| c.provider.trim().to_lowercase() == provider && c.id == *default_id));
    }
    if preferred.is_empty() {
        return candidates.to_vec();
    }
    let rest = candidates.iter().copied().filter(|c| !preferred.iter().any(|p| std::ptr::eq(*p, *c)));
    preferred.iter().copied().chain(rest.collect::<Vec<_>>()).collect()
}

/// 원본 `f721ce735e`(`AgentSession.setModel`의 `role === "default"` 분기):
/// 기본 역할은 물려받을 부모 수준이 없으므로 선택기가 `inherit`를 건네면 "명시적 수준 없음(`None`)"으로 풀어
/// 모델 기본값(`model.thinking.default_level`) → 현재 세션 수준 순으로 정한다.
pub fn normalize_default_thinking_level(requested: Option<&str>) -> Option<&str> {
    let trimmed = requested?.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("inherit") {
        None
    } else {
        Some(trimmed)
    }
}

/// 기본 모델 선택 시 실제 적용할 thinking 수준을 결정한다(`f721ce735e`).
/// `requested`가 `Some("inherit")`이거나 `None`이면 `model_default`, 없으면 `session_current`를 쓴다.
pub fn resolve_default_thinking_level<'a>(
    requested: Option<&'a str>,
    model_default: Option<&'a str>,
    session_current: &'a str,
) -> &'a str {
    normalize_default_thinking_level(requested)
        .or_else(|| model_default.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or(session_current)
}

/// 기본 모델 선택 시 저장할 선택자 문자열을 만든다(`f721ce735e`).
/// `requested_thinking`이 `Some("inherit")`이면 `:inherit` 꼬리를 붙이지 않고 `explicit_selector` 또는
/// `"{provider}/{model_id}"`를 그대로 돌려준다.
pub fn format_default_selector(
    provider: &str,
    model_id: &str,
    explicit_selector: Option<&str>,
    requested_thinking: Option<&str>,
) -> String {
    let base = explicit_selector
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{provider}/{model_id}"));
    let Some(level) = normalize_default_thinking_level(requested_thinking) else {
        return base;
    };
    if base.ends_with(&format!(":{level}")) {
        base
    } else {
        format!("{base}:{level}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_model_table_has_agy_and_rapid_mlx_without_removed_google_providers() {
        assert!(DEFAULT_MODEL_PER_PROVIDER.contains(&("rapid-mlx", "mlx-community/Qwen3.5-4B-MLX-4bit")));
        assert!(DEFAULT_MODEL_PER_PROVIDER.contains(&("agy", "gemini-4-neon")));
        assert!(!DEFAULT_MODEL_PER_PROVIDER.iter().any(|(p, _)| *p == "google-antigravity" || *p == "google-gemini-cli"));
    }

    #[test]
    fn default_model_accepts_inherited_thinking_level() {
        assert_eq!(normalize_default_thinking_level(Some("inherit")), None);
        assert_eq!(normalize_default_thinking_level(Some(" INHERIT ")), None);
        assert_eq!(normalize_default_thinking_level(Some("high")), Some("high"));
        assert_eq!(resolve_default_thinking_level(Some("inherit"), Some("medium"), "high"), "medium");
        assert_eq!(resolve_default_thinking_level(Some("inherit"), None, "high"), "high");
        assert_eq!(resolve_default_thinking_level(Some("low"), Some("medium"), "high"), "low");
        assert_eq!(
            format_default_selector("openai", "gpt-6.2-sol", None, Some("inherit")),
            "openai/gpt-6.2-sol"
        );
        assert_eq!(
            format_default_selector("openai", "gpt-6.2-sol", Some("gpt-6.2-sol"), Some("inherit")),
            "gpt-6.2-sol"
        );
        assert_eq!(
            format_default_selector("openai", "gpt-6.2-sol", None, Some("high")),
            "openai/gpt-6.2-sol:high"
        );
    }
}

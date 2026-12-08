//! 원본 `model-thinking.ts`·`openai-completions-compat.ts`의 모델 id·주소 판정 가운데 전송 어댑터가 함께 쓰는 것.
//! (Anthropic 세대 판정, MiniMax 직통 추론 스위치, xAI 직통 Grok 세대.)

use std::sync::LazyLock;

use gjc_core::{Api, Model};
use regex::Regex;

/// 원본 `RETIRED_MODEL_KEYS`(`model-retirements.ts`, #7778, #8197).
pub const RETIRED_MODEL_KEYS: &[&str] = &["amazon-bedrock/eu.anthropic.claude-fable-5-1"];

/// 원본 `precomputeTable`(`parseSemVer`): `M`, `M.m`, `M-m`, `M.m.p`만 받는다(M 0–9, m/p 0–10).
fn parse_semver(v: &str) -> Option<(u32, u32, u32)> {
    let mut parts = v.split(['.', '-']);
    let small = |s: &str, max: u32| (s.len() == 1 || (s.len() == 2 && !s.starts_with('0'))).then(|| s.parse::<u32>().ok()).flatten().filter(|n| *n <= max);
    let major = small(parts.next()?, 9)?;
    let minor = match parts.next() {
        Some(m) => small(m, 10)?,
        None => 0,
    };
    let patch = match parts.next() {
        Some(p) => small(p, 10)?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// 원본 `getCanonicalModelId`: 마지막 `/` 뒤.
fn canonical_id(id: &str) -> &str {
    id.rsplit_once('/').map_or(id, |(_, t)| t)
}

/// 원본 `parseAnthropicModel(getCanonicalModelId(id))`: (종류, `(major, minor, patch)`). Haiku는 5세대부터만 알아본다.
fn anthropic_model(id: &str) -> Option<(&'static str, (u32, u32, u32))> {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"claude-(opus|sonnet|fable|haiku)-([0-9]{1,2}(?:[.-][0-9]{1,2}){0,2})\b").expect("정규식"));
    let c = RE.captures(canonical_id(id))?;
    let version = parse_semver(&c[2])?;
    let kind = match &c[1] {
        "opus" => "opus",
        "sonnet" => "sonnet",
        "fable" => "fable",
        _ => "haiku",
    };
    if kind == "haiku" && version < (5, 0, 0) {
        return None;
    }
    Some((kind, version))
}

/// 원본 `getAnthropicModelFamily`(`model-thinking.ts`, #7700/6c860c73): Claude 계열과 `[major, minor, patch]`.
pub fn get_anthropic_model_family(id: &str) -> Option<(&'static str, [u32; 3])> {
    anthropic_model(id).map(|(k, (ma, mi, pa))| (k, [ma, mi, pa]))
}

/// 원본 `hasOpus47ApiRestrictions`: Opus 4.7 이상.
pub fn has_opus47_api_restrictions(id: &str) -> bool {
    anthropic_model(id).is_some_and(|(k, v)| k == "opus" && v >= (4, 7, 0))
}

/// 원본 `isAnthropicHaikuAdaptiveModel`: Haiku 5 이상.
fn is_haiku_adaptive(id: &str) -> bool {
    anthropic_model(id).is_some_and(|(k, v)| k == "haiku" && v >= (5, 0, 0))
}

/// 원본 `isAnthropicFableModel`: Claude Fable 계열.
pub fn is_anthropic_fable_model(id: &str) -> bool {
    anthropic_model(id).is_some_and(|(k, _)| k == "fable")
}

/// 원본 `isAnthropicThinkingAlwaysOn`(#7778):
/// Fable 5.2+는 `thinking`을 생략해도 어댑티브 사고가 켜지고 명시적 `type: "disabled"`를 거절한다.
pub fn is_anthropic_thinking_always_on(id: &str) -> bool {
    anthropic_model(id).is_some_and(|(k, v)| k == "fable" && v >= (5, 2, 0))
}

/// 원본 `requiresAnthropicThinkingDisableWhenOff`: 필드를 빼면 어댑티브 사고가 켜지는 모델(Haiku 5+)은 끔을 명시해야 한다.
pub fn requires_thinking_disable_when_off(id: &str) -> bool {
    is_haiku_adaptive(id)
}

/// 원본 `hasAnthropicModelSamplingRestrictions`(#7778): Fable 5+·Opus 4.7+·Haiku 5+는 `temperature`·`top_p`·`top_k`를 거절한다.
pub fn has_sampling_restrictions(id: &str) -> bool {
    has_opus47_api_restrictions(id) || is_haiku_adaptive(id) || is_anthropic_fable_model(id)
}

/// 원본 `supportsAnthropicAdaptiveThinkingDisplay`: 어댑티브 사고에 `display`를 받는 모델(Fable·Sonnet 5+·Opus 4.7+·Haiku 5+).
pub fn supports_adaptive_thinking_display(id: &str) -> bool {
    static FABLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"claude-fable-[0-9]").expect("정규식"));
    if FABLE.is_match(id) {
        return true;
    }
    if anthropic_model(id).is_some_and(|(k, v)| k == "sonnet" && v >= (5, 0, 0)) {
        return true;
    }
    has_opus47_api_restrictions(id) || is_haiku_adaptive(id)
}

/// 원본 `hasBedrockEuInferenceProfile`(#7778): Fable 5.1/5.2는 AWS Bedrock EU Geo 프로파일이 없다.
pub fn has_bedrock_eu_inference_profile(model_id: &str) -> bool {
    model_id.starts_with("anthropic.claude-")
        && !matches!(model_id, "anthropic.claude-fable-5-1" | "anthropic.claude-fable-5-2")
}

/// 원본 `isBedrockProfileOnlyModel`(#7778): AWS가 `us.`/`global.` 프로파일 ID만 제공하는 모델(베어 ID 불가).
pub fn is_bedrock_profile_only_model(model_id: &str) -> bool {
    model_id == "anthropic.claude-fable-5-2"
}

/// 원본 `parseGeminiModel`(#7755: `pro | flash | argon | carbon`).
pub fn parse_gemini_model(id: &str) -> Option<(&'static str, (u32, u32, u32))> {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"gemini-(\d+(?:\.\d+){0,2})-(pro|flash|argon|carbon)\b").expect("정규식"));
    let lower = canonical_id(id).to_ascii_lowercase();
    let trimmed = lower.strip_suffix("-latest").unwrap_or(&lower);
    let c = RE.captures(trimmed)?;
    let version = parse_semver(&c[1])?;
    let kind = match &c[2] {
        "pro" => "pro",
        "flash" => "flash",
        "argon" => "argon",
        _ => "carbon",
    };
    Some((kind, version))
}

/// 원본 `isRapidMlxCatalogRecord`(#7882): `/v1/models` 응답 항목이 Rapid-MLX 고유 필드를 갖는지 판정한다.
pub fn is_rapid_mlx_catalog_record(entry: &serde_json::Map<String, serde_json::Value>) -> bool {
    const FIELDS: &[&str] = &[
        "context_window",
        "reasoning_parser",
        "tool_call_parser",
        "recommended_sampling",
        "is_hybrid",
        "is_moe",
    ];
    FIELDS.iter().any(|k| entry.contains_key(*k))
}

/// 원본 `getMiniMaxThinkingMode`의 두 값.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MiniMaxThinkingMode {
    /// MiniMax-M3: `thinking: adaptive|disabled` 스위치만 받는다(강도·예산 없음).
    Toggle,
    /// MiniMax-M2.x: 늘 생각한다. 추론 조절이 없다.
    AlwaysOn,
}

/// 원본 `getMiniMaxThinkingMode`: MiniMax 직통 경로(Messages는 `minimax`·`minimax-cn`, completions는 `minimax-code`·`minimax-code-cn`)이고
/// 주소가 정확히 공식 끝점일 때만 판정한다. 공급자 이름이나 비슷한 호스트만으로는 정하지 않는다.
pub fn minimax_thinking_mode(model: &Model) -> Option<MiniMaxThinkingMode> {
    let provider = model.provider.as_str();
    let direct = (model.api == Api::AnthropicMessages && matches!(provider, "minimax" | "minimax-cn"))
        || (model.api == Api::OpenAiCompletions && matches!(provider, "minimax-code" | "minimax-code-cn"));
    if !direct {
        return None;
    }
    let url = reqwest::Url::parse(&model.base_url).ok()?;
    let host = if provider.ends_with("-cn") { "api.minimaxi.com" } else { "api.minimax.io" };
    let path = url.path().trim_end_matches('/');
    let valid_path = if model.api == Api::AnthropicMessages { path == "/anthropic" || path == "/anthropic/v1" } else { path == "/v1" };
    // 원본 `endpoint.origin !== https://host`: 기본 포트(443)는 origin에서 빠진다.
    let origin_ok = url.scheme() == "https" && url.host_str() == Some(host) && url.port().is_none();
    let clean = url.username().is_empty() && url.password().is_none() && url.query().is_none_or(str::is_empty) && url.fragment().is_none_or(str::is_empty);
    if !origin_ok || !valid_path || !clean {
        return None;
    }
    static M2: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^MiniMax-M2(?:[.\-\[]|$)").expect("정규식"));
    if model.id == "MiniMax-M3" || model.id == "MiniMax-M3[1m]" {
        Some(MiniMaxThinkingMode::Toggle)
    } else if M2.is_match(&model.id) {
        Some(MiniMaxThinkingMode::AlwaysOn)
    } else {
        None
    }
}

/// 원본 `parseGrokGeneration`: `[x-ai/]grok-M[.m][-접미]`의 (M, m).
pub fn parse_grok_generation(id: &str) -> Option<(u32, u32)> {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^grok-([1-9][0-9]?)(?:\.(0|[1-9][0-9]?))?(?:-(latest|preview|[0-9]{8}|reasoning|[0-9]{4}-reasoning|beta-latest-reasoning|multi-agent-beta-latest))?$").expect("정규식")
    });
    let c = RE.captures(id.strip_prefix("x-ai/").unwrap_or(id))?;
    Some((c[1].parse().ok()?, c.get(2).map_or(Some(0), |m| m.as_str().parse().ok())?))
}

/// 원본 `isProductionXaiApiUrl`: `https://api.x.ai`(포트 생략·`:443`)이고 자격·질의·조각이 없는 주소.
fn is_production_xai_api_url(base_url: &str) -> bool {
    if base_url.chars().any(|c| (c as u32) <= 0x20 || c as u32 == 0x7f || matches!(c, '?' | '#' | '\\')) {
        return false;
    }
    let tail = base_url.get("https://".len()..).unwrap_or("");
    let authority = tail.split(['/', '?', '#']).next().unwrap_or("");
    let a = authority.to_ascii_lowercase();
    if a != "api.x.ai" && a != "api.x.ai:443" {
        return false;
    }
    reqwest::Url::parse(base_url).is_ok_and(|u| u.scheme() == "https" && u.host_str() == Some("api.x.ai") && u.port().is_none() && u.username().is_empty() && u.password().is_none())
}

/// 원본 `isDirectXaiReasoningEffortModel`: xAI 공식 API의 Grok 4.5 이상은 `reasoning_effort`를 받는다.
pub fn is_direct_xai_reasoning_effort_model(model: &Model) -> bool {
    if model.provider != "xai" || model.api != Api::OpenAiCompletions || !is_production_xai_api_url(&model.base_url) || model.id.contains('/') {
        return false;
    }
    parse_grok_generation(&model.id).is_some_and(|(major, minor)| major > 4 || (major == 4 && minor >= 5))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anthropic_세대_판정() {
        assert!(has_opus47_api_restrictions("claude-opus-4-7"));
        assert!(has_opus47_api_restrictions("anthropic/claude-opus-5"));
        assert!(has_opus47_api_restrictions("claude-opus-4-7-20260101"));
        assert!(!has_opus47_api_restrictions("claude-opus-4-20250514"), "4-20은 날짜라 세대는 4");
        assert!(!has_opus47_api_restrictions("claude-opus-4-6"));
        assert!(requires_thinking_disable_when_off("claude-haiku-5"));
        assert!(!requires_thinking_disable_when_off("claude-haiku-4-5"));
        assert!(has_sampling_restrictions("us.anthropic.claude-haiku-5-5-v1:0"));
        assert!(!has_sampling_restrictions("claude-sonnet-4-5"));
        assert!(supports_adaptive_thinking_display("claude-fable-1"));
        assert!(supports_adaptive_thinking_display("claude-sonnet-5"));
        assert!(!supports_adaptive_thinking_display("claude-sonnet-4-6"));
        assert!(!supports_adaptive_thinking_display("claude-opus-10"), "세대 표는 9까지");
        // Fable 5.x restrictions (#7778)
        assert!(is_anthropic_fable_model("claude-fable-5-2"));
        assert!(has_sampling_restrictions("claude-fable-5"));
        assert!(has_sampling_restrictions("claude-fable-5-1"));
        assert!(has_sampling_restrictions("claude-fable-5-2"));
        assert!(is_anthropic_thinking_always_on("claude-fable-5-2"));
        assert!(!is_anthropic_thinking_always_on("claude-fable-5-1"));
        assert!(!is_anthropic_thinking_always_on("claude-fable-5"));
        assert_eq!(get_anthropic_model_family("claude-fable-5-2-20261115"), Some(("fable", [5, 2, 0])));
        assert!(!has_bedrock_eu_inference_profile("anthropic.claude-fable-5-1"));
        assert!(!has_bedrock_eu_inference_profile("anthropic.claude-fable-5-2"));
        assert!(has_bedrock_eu_inference_profile("anthropic.claude-fable-5"));
        assert!(is_bedrock_profile_only_model("anthropic.claude-fable-5-2"));
        assert!(!is_bedrock_profile_only_model("anthropic.claude-fable-5-1"));
        // Gemini 4 Carbon (#7755)
        assert_eq!(parse_gemini_model("gemini-4-carbon"), Some(("carbon", (4, 0, 0))));
        assert_eq!(parse_gemini_model("google/gemini-4-carbon"), Some(("carbon", (4, 0, 0))));
    }

    #[test]
    fn minimax_직통_판정() {
        let mut m = crate::testutil::model(Api::OpenAiCompletions, "minimax-code", "MiniMax-M3");
        m.base_url = "https://api.minimax.io/v1/".into();
        assert_eq!(minimax_thinking_mode(&m), Some(MiniMaxThinkingMode::Toggle));
        m.id = "MiniMax-M2.7".into();
        assert_eq!(minimax_thinking_mode(&m), Some(MiniMaxThinkingMode::AlwaysOn));
        m.id = "MiniMax-M2x".into();
        assert_eq!(minimax_thinking_mode(&m), None);
        m.id = "MiniMax-M3".into();
        for bad in ["https://api.minimax.io/v1?x=1", "https://u@api.minimax.io/v1", "http://api.minimax.io/v1", "https://api.minimax.io:8443/v1", "https://api.minimaxi.com/v1", "https://api.minimax.io/anthropic"] {
            m.base_url = bad.into();
            assert_eq!(minimax_thinking_mode(&m), None, "{bad}");
        }
        m.base_url = "https://api.minimax.io:443/v1".into();
        assert_eq!(minimax_thinking_mode(&m), Some(MiniMaxThinkingMode::Toggle));
        let mut a = crate::testutil::model(Api::AnthropicMessages, "minimax-cn", "MiniMax-M3");
        a.base_url = "https://api.minimaxi.com/anthropic/v1".into();
        assert_eq!(minimax_thinking_mode(&a), Some(MiniMaxThinkingMode::Toggle));
        a.provider = "minimax-code-cn".into();
        assert_eq!(minimax_thinking_mode(&a), None, "API와 공급자가 함께 맞아야 한다");
    }

    #[test]
    fn xai_직통_세대() {
        let mut m = crate::testutil::model(Api::OpenAiCompletions, "xai", "grok-4.5");
        m.base_url = "https://api.x.ai/v1".into();
        assert!(is_direct_xai_reasoning_effort_model(&m));
        m.id = "grok-4".into();
        assert!(!is_direct_xai_reasoning_effort_model(&m));
        m.id = "grok-5-latest".into();
        assert!(is_direct_xai_reasoning_effort_model(&m));
        m.base_url = "https://api.x.ai.evil/v1".into();
        assert!(!is_direct_xai_reasoning_effort_model(&m));
        assert_eq!(parse_grok_generation("x-ai/grok-4.1-reasoning"), Some((4, 1)));
        assert_eq!(parse_grok_generation("grok-code-fast-1"), None);
    }
}

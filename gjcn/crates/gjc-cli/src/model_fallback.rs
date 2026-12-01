//! 모델이 정해지지 않았을 때(설정 기본 모델·`--model`·이어받은 세션이 모두 없을 때) 쓸 수 있는 첫 모델 고르기.
//! 원본 `sdk/session.ts` 4755–4825(`orderByProviderDefaultFirst` + `hasModelApiKey` 훑기)와 `formatNoModelsAvailableFallback`.

use gjc_core::Model;
use gjc_session::{ModelRegistry, Settings, default_models::order_by_provider_default_first};

use crate::args::Args;

/// 원본 `formatModelOnboardingGuidance`(`setup/model-onboarding-guidance.ts:9`).
pub(crate) fn onboarding_guidance() -> String {
    [
        "Model selection only shows configured providers.",
        "Assignment targets are DEFAULT plus the GJC role agents: EXECUTOR, ARCHITECT, PLANNER, and CRITIC.",
        "Legacy model-role aliases are compatibility-only and are not shown as assignment targets.",
        "Provider presets: /provider add --preset <id> (or gjc setup provider --preset <preset>).",
        "API-compatible custom providers: /provider add --compat <openai|anthropic> --provider <id> --base-url <url> --api-key-env <ENV> (--model <model> | --discover).",
        "OAuth/subscription providers: /provider login [provider-id] or /login [provider-id].",
        "Then run /model to select a configured model or assign it to a target.",
    ]
    .join("\n")
}

/// 원본 `formatNoModelOnboardingError`(`NoModelSelectedError`의 문구): 모델 없이 프롬프트를 보냈을 때의 오류.
pub(crate) fn no_model_selected() -> String {
    format!("No model selected.\n\n{}", onboarding_guidance())
}

/// 자동 선택이 한 공급자에 묶이는지: 이어받은 세션의 저장 공급자(`restrict`), `--credential 공급자/…`, `--prefer-credential`이 가리키는 공급자.
/// 원본은 `savedDefaultModelProvider`가 있으면 그것으로, 아니면 `preferredCredentialProvider`로 좁힌다(`else if`). 고정 자격의 공급자는 `hasModelApiKey`가 거른다.
pub(crate) fn provider_restriction(args: &Args, registry: &ModelRegistry) -> (Option<String>, Option<String>) {
    let preferred = args
        .prefer_credential
        .as_deref()
        .and_then(|raw| crate::credential_selector::parse(raw).ok())
        .and_then(|selector| crate::credential_selector::preference_provider(registry, &selector).ok());
    let pinned = args.credential.as_deref().and_then(|raw| crate::credential_selector::parse(raw).ok()).and_then(|selector| selector.provider);
    (preferred, pinned)
}

/// 쓸 수 있는 첫 모델. `saved_provider`가 있으면(저장된 모델을 못 되살렸을 때) 같은 공급자로만 좁힌다(결제 종류가 바뀌지 않게).
/// 모델이 없으면 원본의 안내 문구(`enabledModels`가 있으면 그 접두)를 오류로 돌려준다.
pub(crate) fn first_available(args: &Args, registry: &ModelRegistry, settings: &Settings, saved_provider: Option<&str>) -> Result<Model, String> {
    let (preferred, pinned) = provider_restriction(args, registry);
    let patterns: Vec<String> = settings.get("enabledModels").and_then(serde_json::Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
    // `resolveAllowedModels`: `enabledModels`가 있으면 그 범위에 든 가용 모델만(범위가 비면 아무것도 쓸 수 없다).
    let mut candidates: Vec<&Model> = registry.available_models();
    if !patterns.is_empty() {
        let scoped = registry.resolve_scope(&patterns, &mut Vec::new());
        candidates.retain(|m| scoped.iter().any(|s| s.model.provider == m.provider && s.model.id == m.id));
    }
    if let Some(saved) = saved_provider {
        let saved = saved.to_lowercase();
        candidates.retain(|m| m.provider.to_lowercase() == saved);
    } else if let Some(provider) = &preferred {
        candidates.retain(|m| m.provider == *provider);
    }
    if let Some(provider) = &pinned {
        candidates.retain(|m| m.provider == *provider);
    }
    let order = registry.automatic_provider_order();
    let found = order_by_provider_default_first(&candidates, &order).into_iter().find(|m| registry.provider_authenticated(&m.provider) || registry.api_key(m).is_some());
    found.cloned().ok_or_else(|| {
        let fallback = format!("No models available. {}", onboarding_guidance());
        if patterns.is_empty() { fallback } else { format!("No model available matching enabledModels ({}) with usable credentials. {fallback}", patterns.join(", ")) }
    })
}

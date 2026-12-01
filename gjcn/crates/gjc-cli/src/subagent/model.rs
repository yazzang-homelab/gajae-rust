//! 자식 에이전트의 모델 결정(원본 0.20.0 `upstream/packages/coding-agent/src`).
//!
//! - 역할 지정 고르기: `task/index.ts` 1944–1991. `session.getAgentModelOverrides()`(= 설정 `task.agentModelOverrides`에 세션 범위
//!   프로필이 깐 값을 덮은 것)에서 에이전트 이름의 값을 집는다. 세션이 그 읽기 함수를 가지면 그 값만 쓴다(프로필 묶음은 따로 보지 않는다).
//! - 패턴 목록: `config/model-resolver.ts` `resolveAgentModelPatterns`(901–921). 역할 지정 → 에이전트 정의의 `model` → 부모의 지금 모델.
//!   `pi/default`는 설정 `modelRoles.default`로 풀고(`resolveConfiguredRolePattern` 850–872), 풀 곳이 없으면 그 패턴은 버린다.
//!   에이전트의 단일 패턴이 `default`·`pi/default`면 세션 상속이라 부모 모델로 간다.
//! - 인증을 따진 풀이: `resolveModelOverrideWithAuthFallback`(1272–1380). 후보는 `getAvailable()`(인증이 있는 모델·끄지 않은 공급자) 안에서만
//!   찾고, 처음 풀린 모델을 쓴다. 하나도 못 풀면 `provider/model` 꼴만으로 된 목록은 부모로 새지 않고 닫아 버린다(`task/executor.ts` 1949–1972의
//!   오류 문구). 그 밖에는 부모의 지금 모델로 간다.
//! - 사고 단계: 선택자에 `:단계`가 붙었으면 그것, 아니면 에이전트 정의의 `thinking-level`, 아니면 기존 기본값(`task/executor.ts` 2026–2028).
//!
//! 원본과 다른 점: 별칭·정규 모델 변형(`resolveCanonicalModel`·`aliasIntent: preset-equivalent`), 모델 사용 순서 선호(`getModelUsageOrder`),
//! 대안 사슬의 회로 차단(`isSelectorCircuitOpen`)·프록시 공급자 재작성은 따르지 않는다. 선택자 해석은 이 재구현의 `ModelRegistry::resolve`가 한다.
//! 자동 라우팅(`task.autorouting`)의 티어는 [`route_tier`]가 고르는 선택자 한 개까지만 따른다(결과 글의 `<routing/>` 증거는 낸다. 사전 점검·재개 규칙은 없다).

use super::agents::AgentDef;
use gjc_core::Model;
use gjc_session::{CredentialEnv, ModelRegistry, Paths, Settings};
use serde_json::Value;
use std::collections::BTreeMap;

/// 선택자 끝에 붙을 수 있는 사고 단계(원본 `THINKING_LEVELS`: `inherit`·`off`·노력 단계).
const LEVELS: [&str; 8] = ["inherit", "off", "minimal", "low", "medium", "high", "xhigh", "max"];
/// 원본 `MODEL_ROLE_IDS`(`config/model-registry.ts` 293): 역할 별칭은 `pi/default` 하나다.
const ROLE_ALIAS: &str = "pi/default";
/// 원본 `DEFAULT_AUTOROUTING_TIER`.
const DEFAULT_TIER: &str = "balanced";

/// 세션 범위 모델 프로필이 까는 자식 역할 지정(원본 `settings.override("task.agentModelOverrides", …)`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProfileView {
    /// 활성 프로필 이름.
    pub name: String,
    /// 에이전트 역할 이름 → 선택자 사슬(공급자 재작성·사고 단계 보정을 거친 것).
    pub agents: BTreeMap<String, Vec<String>>,
}

/// 자식을 띄우는 순간의 부모 상태(원본 `session.getActiveModelString()`·`getAgentModelOverrides()`).
#[derive(Clone)]
pub struct ParentView {
    pub model: Model,
    pub api_key: Option<String>,
    pub profile: Option<ProfileView>,
    /// 시작 때 `--model`을 줬다면 그 선택자. 원본 `main.ts` 1632는 이때 메모리 설정 `modelRoles.default`를 그 값으로 덮는다(`pi/default`가 그것으로 풀린다).
    pub startup_default: Option<String>,
    /// 부모 세션의 요청 등급(원본 `session.serviceTier`; `task.serviceTier: inherit`이 물려받는다).
    pub service_tier: Option<String>,
}

/// 결정 결과.
#[derive(Debug, Clone)]
pub struct Decision {
    pub model: Model,
    /// 고른 선택자에 붙은 사고 단계(없으면 `None`).
    pub level: Option<String>,
    pub api_key: Option<String>,
    /// 요청한 모델 대신 다른 모델로 갔다면 그 기록(원본 `modelFellBack`+`requestedModel`: 인증 없는 모델을 부모 모델로 갈아 끼운 경우,
    /// 또는 사슬의 앞 항목을 못 풀어 뒤 항목으로 시작한 경우 — `agent-session.ts` `#emitResolutionFallbackSwitch`).
    pub fell_back: Option<FellBack>,
    /// 자동 라우팅이 켜져 있었다면 그 증거(원본 `TaskRoutingEvidence`: 결과 글 `<routing …/>`의 재료).
    pub routing: Option<RoutingEvidence>,
}

/// `Model: <실제> (requested <요청>, fell back — no credentials)` 줄의 재료(원본 `updateSubagentModel`의 `effectiveModel`·`requestedModel`).
#[derive(Debug, Clone)]
pub struct FellBack {
    pub requested: String,
    pub effective: String,
}

/// 결과 글 `<routing tier model note/>`의 재료(원본 `projectRoutingForSummary`). 모델은 실제로 돈 모델이라 호출한 쪽이 채운다.
#[derive(Debug, Clone)]
pub struct RoutingEvidence {
    pub tier: String,
    /// `<티어>[ (default)][; <수동 폴백 사유>]`(원본 `routeEvidence`의 `noteParts`).
    pub note: String,
}

/// 원본 `resolveTaskRouting`의 결과(꺼져 있으면 호출 자체가 `None`).
pub struct Routing {
    pub tier: String,
    pub default_applied: bool,
    /// 티어에서 고른 선택자. 없으면 수동 모델 사슬로 가며 `reason`이 까닭이다.
    pub pinned: Option<String>,
    pub reason: Option<&'static str>,
}

impl Routing {
    fn evidence(&self) -> RoutingEvidence {
        let mut note = format!("{}{}", self.tier, if self.default_applied { " (default)" } else { "" });
        if let Some(reason) = self.reason {
            note = format!("{note}; {reason}");
        }
        RoutingEvidence { tier: self.tier.clone(), note }
    }
}

/// 원본 `normalizeModelSelectorValue`: 문자열은 쉼표로 쪼개고 배열은 문자열만 쪼개 이어 붙인다. 빈 조각은 버린다.
pub fn normalize_selector_value(value: Option<&Value>) -> Vec<String> {
    let split = |s: &str| s.split(',').map(str::trim).filter(|p| !p.is_empty()).map(str::to_string).collect::<Vec<_>>();
    match value {
        Some(Value::String(s)) => split(s),
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).flat_map(split).collect(),
        _ => Vec::new(),
    }
}

/// 원본 `splitSelectorThinkingSuffix`: 마지막 `:` 뒤가 사고 단계면 `(앞, Some(단계))`, 아니면 `(앞, None)`이되 뒤 글이 있었다는 표시로 `invalid`를 켠다.
fn split_suffix(selector: &str) -> (&str, Option<&str>) {
    match selector.rfind(':') {
        None => (selector, None),
        Some(i) => {
            let suffix = &selector[i + 1..];
            (&selector[..i], LEVELS.contains(&suffix).then_some(suffix))
        }
    }
}

/// 원본 `resolveConfiguredRolePattern`: 역할 별칭이 아니면 그대로, 별칭이면 설정 `modelRoles.default`의 사슬(단계가 붙었으면 각각에 이어 붙임). 풀 곳이 없으면 `None`.
fn configured_role_pattern(value: &str, settings: &Settings) -> Option<Vec<String>> {
    let normalized = value.trim();
    if normalized.is_empty() {
        return None;
    }
    let (head, level) = split_suffix(normalized);
    let candidate = if level.is_some() { head } else { normalized };
    if candidate.trim() != ROLE_ALIAS {
        return Some(vec![normalized.to_string()]);
    }
    let configured = normalize_selector_value(settings.get("modelRoles").and_then(|r| r.get("default")));
    if configured.is_empty() {
        return None;
    }
    Some(match level {
        Some(level) => configured.into_iter().map(|p| format!("{p}:{level}")).collect(),
        None => configured,
    })
}

/// 원본 `resolveConfiguredModelPatterns`.
pub fn configured_patterns(patterns: &[String], settings: &Settings) -> Vec<String> {
    patterns.iter().flat_map(|p| configured_role_pattern(p, settings).unwrap_or_default()).collect()
}

fn is_session_inherited(pattern: &str) -> bool {
    pattern == "default" || pattern == ROLE_ALIAS
}

/// 원본 `resolveAgentModelPatterns`: 역할 지정 → 에이전트 정의 → 부모의 지금 모델(없으면 `modelRoles.default` 첫 선택자).
pub fn agent_model_patterns(binding: &[String], agent_model: &[String], settings: &Settings, active: Option<&str>) -> Vec<String> {
    let overrides = configured_patterns(binding, settings);
    if !overrides.is_empty() {
        return overrides;
    }
    let configured_agent = configured_patterns(agent_model, settings);
    let inherits = agent_model.len() == 1 && is_session_inherited(&agent_model[0]);
    if !configured_agent.is_empty() && !inherits {
        return configured_agent;
    }
    let default_head = normalize_selector_value(settings.get("modelRoles").and_then(|r| r.get("default"))).into_iter().next();
    let fallback = active.map(str::trim).filter(|a| !a.is_empty()).map(str::to_string).or(default_head).unwrap_or_default();
    configured_patterns(&[fallback], settings)
}

/// 원본 `isExplicitProviderModelSelector`: `provider/model` 꼴이고 별칭·glob이 아닌 선택자.
fn is_explicit_selector(pattern: &str) -> bool {
    let normalized = pattern.trim();
    if normalized.is_empty() || is_session_inherited(normalized) {
        return false;
    }
    let (head, level) = split_suffix(normalized);
    let selector = if level.is_some() { head } else { normalized };
    if selector.trim() == ROLE_ALIAS || selector.contains(['*', '?', '[']) {
        return false;
    }
    // `parseModelString`: 첫 `/` 앞이 공급자, 뒤가 모델 id(둘 다 비어 있지 않아야 한다).
    selector.split_once('/').is_some_and(|(provider, id)| !provider.is_empty() && !id.is_empty())
}

/// 원본 `isExplicitProviderModelOverride`.
pub fn is_explicit_override(patterns: &[String]) -> bool {
    !patterns.is_empty() && patterns.iter().all(|p| is_explicit_selector(p))
}

/// 원본 `getAvailable()`: 끄지 않은 공급자의 인증 있는 모델만 담은 레지스트리.
fn available(registry: &ModelRegistry, settings: &Settings, paths: &Paths, cwd: &std::path::Path) -> ModelRegistry {
    let disabled: Vec<String> = settings.disabled_providers(cwd, paths.home()).into_iter().map(|p| p.to_lowercase()).collect();
    let models = registry.all().iter().filter(|m| !disabled.contains(&m.provider.to_lowercase()) && registry.provider_authenticated(&m.provider)).cloned().collect();
    ModelRegistry::from_models(models, CredentialEnv::from_paths(paths))
}

/// 원본 `resolveModelRoleValue`: 역할 별칭을 푼 패턴을 차례로 해석해 처음 풀린 모델과 그 선택자의 사고 단계를 돌려준다.
fn resolve_value(pattern: &str, candidates: &ModelRegistry, settings: &Settings) -> Option<(Model, Option<String>)> {
    for effective in configured_role_pattern(pattern, settings).unwrap_or_default() {
        if let Ok((model, effort)) = candidates.resolve(&effective) {
            let level = effort.map(|e| e.as_str().to_string()).or_else(|| (split_suffix(&effective).1 == Some("off")).then(|| "off".to_string()));
            return Some((model, level));
        }
    }
    None
}

/// 세션의 역할 모델 풀이(원본 `resolveRoleModelWithThinking`·`#resolveRoleModelFull`): 설정 `modelRoles.<역할>`을 쓸 수 있는 모델 가운데서 풀어
/// 모델과, 선택자가 명시한 사고 단계를 돌려준다. 역할이 없거나 풀리지 않으면 `None`.
pub fn resolve_role_model(role: &str, registry: &ModelRegistry, settings: &Settings, paths: &Paths, cwd: &std::path::Path) -> Option<(Model, Option<String>)> {
    let patterns = normalize_selector_value(settings.get("modelRoles").and_then(|r| r.get(role)));
    let candidates = available(registry, settings, paths, cwd);
    patterns.iter().find_map(|p| resolve_value(p, &candidates, settings))
}

fn same_model(a: &Model, b: &Model) -> bool {
    a.provider == b.provider && a.id == b.id
}

/// 원본 `resolveModelOverrideWithAuthFallback` + `task/executor.ts`의 닫힘 오류. 풀 수 없고 닫아야 하면 오류 글을 돌려준다.
pub fn resolve_with_auth(patterns: &[String], parent: &ParentView, registry: &ModelRegistry, settings: &Settings, paths: &Paths, cwd: &std::path::Path) -> Result<Decision, String> {
    let candidates = available(registry, settings, paths, cwd);
    let key_for = |model: &Model| -> Option<String> {
        if same_model(model, &parent.model) { parent.api_key.clone().or_else(|| registry.api_key(model)) } else { registry.api_key(model) }
    };
    let mut skips: Vec<&'static str> = Vec::new();
    let mut requested: Option<Model> = None;
    for (index, pattern) in patterns.iter().enumerate() {
        let Some((model, level)) = resolve_value(pattern, &candidates, settings) else {
            skips.push("unknown_model");
            continue;
        };
        requested.get_or_insert_with(|| model.clone());
        // 후보는 이미 인증이 있는 공급자의 모델이라 키가 없는 경우는 키 없이 쓰는 공급자다(`isAuthenticatedOrKeyless`).
        let api_key = key_for(&model);
        // 앞 항목을 건너뛰고 시작하면 세션이 `resolution` 전환 알림(`from`=앞 항목, `to`=고른 항목의 선택자)을 낸다. 실행기는 그것을
        // `modelFellBack`으로 기록하고 실제 모델 칸을 `to`(선택자 글 그대로)로 바꾼다(`task/executor.ts` 2493–2510).
        let fell_back = (index > 0 && patterns[index - 1] != *pattern).then(|| FellBack { requested: format!("{}/{}", model.provider, model.id), effective: pattern.clone() });
        return Ok(Decision { model, level, api_key, fell_back, routing: None });
    }
    if is_explicit_override(patterns) {
        let reason = if skips.contains(&"unauthenticated") {
            "authentication failed"
        } else if skips.contains(&"unknown_model") {
            "is missing from the catalog"
        } else {
            "could not be resolved"
        };
        return Err(format!(
            "Requested model {} {reason}. Explicit provider/model selectors fail closed and do not fall back to the parent session model.",
            patterns.join(", ")
        ));
    }
    // 부모의 지금 모델로 간다(`provider/id`를 다시 풀어 인증을 본다).
    let active = format!("{}/{}", parent.model.provider, parent.model.id);
    let fallback = resolve_value(&active, &candidates, settings).unwrap_or((parent.model.clone(), None));
    let api_key = key_for(&fallback.0);
    let substituted = requested.as_ref().is_some_and(|r| !same_model(r, &fallback.0));
    let fell_back = requested.as_ref().filter(|_| substituted).map(|r| FellBack { requested: format!("{}/{}", r.provider, r.id), effective: format!("{}/{}", fallback.0.provider, fallback.0.id) });
    Ok(Decision { model: fallback.0, level: fallback.1, api_key, fell_back, routing: None })
}

/// 자식 하나의 모델 결정(원본 `TaskTool.execute`의 `modelOverride` 계산 + 실행기의 풀이).
/// `tier`가 있고 자동 라우팅이 켜져 있으면 티어의 선택자가 패턴을 대신한다(`effectivePatterns`).
pub fn decide(agent: &AgentDef, tier: Option<&str>, parent: &ParentView, settings: &Settings, registry: &ModelRegistry, paths: &Paths, cwd: &std::path::Path) -> Result<Decision, String> {
    let overridden;
    let settings = match &parent.startup_default {
        Some(selector) => {
            overridden = settings.clone().with_overrides(serde_json::json!({"modelRoles": {"default": selector}}));
            &overridden
        }
        None => settings,
    };
    let overrides = effective_overrides(settings, parent.profile.as_ref());
    let binding = overrides.get(&agent.name).cloned().unwrap_or_default();
    let active = format!("{}/{}", parent.model.provider, parent.model.id);
    let routing = route_tier(settings, registry, tier);
    let patterns = match routing.as_ref().and_then(|r| r.pinned.clone()) {
        Some(selector) => vec![selector],
        None => agent_model_patterns(&binding, &agent.model, settings, Some(&active)),
    };
    let mut decision = resolve_with_auth(&patterns, parent, registry, settings, paths, cwd)?;
    decision.routing = routing.as_ref().map(Routing::evidence);
    Ok(decision)
}

/// 원본 `getAgentModelOverrides()`: 설정의 `task.agentModelOverrides`에 세션 범위 프로필 값을 덮은 에이전트별 사슬.
pub fn effective_overrides(settings: &Settings, profile: Option<&ProfileView>) -> BTreeMap<String, Vec<String>> {
    let mut merged: BTreeMap<String, Vec<String>> = settings
        .get("task.agentModelOverrides")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(role, value)| (role.clone(), normalize_selector_value(Some(value))))
        .collect();
    if let Some(profile) = profile {
        for (role, chain) in &profile.agents {
            merged.insert(role.clone(), chain.clone());
        }
    }
    merged
}

/// 원본 `config/task-delegation.ts` `resolveEagerTaskDelegation`: 일꾼 역할(`executor`·`planner`)의 첫 선택자가 `default` 역할과 다른 공급자로
/// 못 박혀 있으면(맨 별칭은 공급자를 못 박지 않는다) 위임 지시문이 켜지고 숨은 `task` 도구가 처음부터 활성이다. `task.eager`를 명시했으면
/// 그 값이 이긴다. `default_chain`은 `modelRoles.default`(없으면 `--model`이 깐 값), `overrides`는 [`effective_overrides`]다.
pub fn eager_tasks(settings: &Settings, default_chain: &[String], overrides: &BTreeMap<String, Vec<String>>) -> bool {
    fn provider(chain: &[String]) -> Option<&str> {
        let primary = chain.first()?;
        primary.find('/').filter(|i| *i > 0).map(|i| &primary[..i])
    }
    let configured = settings.get_bool("task.eager").unwrap_or(false);
    let default_provider = provider(default_chain);
    let separated = default_provider.is_some()
        && ["executor", "planner"].iter().any(|role| overrides.get(*role).and_then(|chain| provider(chain)).is_some_and(|p| Some(p) != default_provider));
    configured || (!settings.has_explicit("task.eager") && separated)
}

/// 자동 라우팅(`task.autorouting`)이 켜져 있으면 티어(없으면 `balanced`)의 선택자 가운데 `provider/model` 꼴로 카탈로그에 있는 첫 것
/// (원본 `resolveTaskRouting`·`normalizeTierSelector`의 고정 선택자). 꺼져 있으면 `None`. 티어가 비거나 맞는 모델이 없으면
/// `pinned`가 없는 수동 폴백(`tier_missing_in_map`·`tier_unmatched`)이다.
pub fn route_tier(settings: &Settings, registry: &ModelRegistry, tier: Option<&str>) -> Option<Routing> {
    if settings.get("task.autorouting.enabled").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let name = tier.unwrap_or(DEFAULT_TIER).to_string();
    let default_applied = tier.is_none();
    let selectors = normalize_selector_value(settings.get("task.autorouting.tiers").and_then(Value::as_object).and_then(|t| t.get(&name)));
    if selectors.is_empty() {
        return Some(Routing { tier: name, default_applied, pinned: None, reason: Some("tier_missing_in_map") });
    }
    let pinned = selectors.into_iter().find(|s| {
        let (head, _) = split_suffix(s);
        let head = if split_suffix(s).1.is_some() { head } else { s.as_str() };
        head.split_once('/').is_some_and(|(provider, id)| registry.find(provider, id).is_some())
    });
    let reason = pinned.is_none().then_some("tier_unmatched");
    Some(Routing { tier: name, default_applied, pinned, reason })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn settings(config: Value) -> Settings {
        Settings::from_layers(config, json!({}), Vec::new())
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn 선택자_값은_쉼표와_배열을_펴고_빈_조각을_버린다() {
        assert_eq!(normalize_selector_value(Some(&json!("a/x, b/y,,"))), ["a/x", "b/y"]);
        assert_eq!(normalize_selector_value(Some(&json!(["a/x,b/y", 3, "c/z"]))), ["a/x", "b/y", "c/z"]);
        assert!(normalize_selector_value(Some(&json!(5))).is_empty());
        assert!(normalize_selector_value(None).is_empty());
    }

    #[test]
    fn 역할_별칭은_model_roles_default로_풀리고_단계를_잇는다() {
        let s = settings(json!({"modelRoles": {"default": ["p/one", "p/two"]}}));
        assert_eq!(configured_patterns(&strings(&["pi/default"]), &s), ["p/one", "p/two"]);
        assert_eq!(configured_patterns(&strings(&["pi/default:high"]), &s), ["p/one:high", "p/two:high"]);
        assert_eq!(configured_patterns(&strings(&["x/y:low"]), &s), ["x/y:low"]);
        // 별칭을 풀 곳이 없으면 그 패턴은 버린다.
        assert!(configured_patterns(&strings(&["pi/default"]), &settings(json!({}))).is_empty());
    }

    #[test]
    fn 패턴_순서는_역할_지정_에이전트_모델_부모_모델이다() {
        let s = settings(json!({"modelRoles": {"default": "d/def"}}));
        assert_eq!(agent_model_patterns(&strings(&["o/ver"]), &strings(&["a/gent"]), &s, Some("p/arent")), ["o/ver"]);
        assert_eq!(agent_model_patterns(&[], &strings(&["a/gent:low"]), &s, Some("p/arent")), ["a/gent:low"]);
        // 에이전트의 단일 패턴이 default류면 세션을 물려받는다.
        assert_eq!(agent_model_patterns(&[], &strings(&["default"]), &s, Some("p/arent")), ["p/arent"]);
        assert_eq!(agent_model_patterns(&[], &strings(&["pi/default"]), &s, Some("p/arent")), ["p/arent"]);
        assert_eq!(agent_model_patterns(&[], &[], &s, Some(" p/arent ")), ["p/arent"]);
        // 부모 모델이 없으면 modelRoles.default의 첫 선택자.
        assert_eq!(agent_model_patterns(&[], &[], &s, None), ["d/def"]);
        // 역할 지정이 풀리지 않는 별칭뿐이면 다음 단계로 간다.
        assert_eq!(agent_model_patterns(&strings(&["pi/default"]), &[], &settings(json!({})), Some("p/arent")), ["p/arent"]);
    }

    #[test]
    fn 명시한_공급자_모델_꼴만_닫힌_목록이다() {
        assert!(is_explicit_override(&strings(&["a/x", "b/y:high"])));
        assert!(!is_explicit_override(&strings(&["a/x", "alias"])));
        assert!(!is_explicit_override(&strings(&["a/*"])));
        assert!(!is_explicit_override(&strings(&["pi/default"])));
        assert!(!is_explicit_override(&strings(&["default"])));
        assert!(!is_explicit_override(&[]));
    }

    fn registry() -> (ModelRegistry, Paths) {
        let yaml = "providers:\n  mock:\n    baseUrl: http://x/v1\n    api: openai-completions\n    apiKey: k\n    models:\n    - id: m\n    - id: r\n      reasoning: true\n  nokey:\n    baseUrl: http://y/v1\n    api: openai-completions\n    apiKeyEnv: ZZ_UNSET_KEY_FOR_TEST\n    models:\n    - id: z\n";
        let env = CredentialEnv::from_map(Default::default());
        (ModelRegistry::from_yaml(yaml, env).unwrap(), Paths::with_agent_dir("/nonexistent-gjc-test/agent"))
    }

    fn parent(registry: &ModelRegistry) -> ParentView {
        ParentView { model: registry.find("mock", "m").unwrap().clone(), api_key: None, profile: None, startup_default: None, service_tier: None }
    }

    #[test]
    fn 결정은_역할_지정을_쓰고_풀리지_않으면_부모로_간다() {
        let (reg, paths) = registry();
        let parent = parent(&reg);
        let cwd = std::path::Path::new("/tmp");
        let agent = super::super::agents::find("executor").unwrap();
        // 지정 없음: 부모 모델.
        let plain = settings(json!({}));
        assert_eq!(decide(&agent, None, &parent, &plain, &reg, &paths, cwd).unwrap().model.id, "m");
        // 설정의 역할 지정.
        let set = settings(json!({"task": {"agentModelOverrides": {"executor": "mock/r:high"}}}));
        let d = decide(&agent, None, &parent, &set, &reg, &paths, cwd).unwrap();
        assert_eq!((d.model.id.as_str(), d.level.as_deref()), ("r", Some("high")));
        // 다른 역할의 지정은 영향이 없다.
        let other = settings(json!({"task": {"agentModelOverrides": {"planner": "mock/r"}}}));
        assert_eq!(decide(&agent, None, &parent, &other, &reg, &paths, cwd).unwrap().model.id, "m");
        // 사슬: 앞이 없으면 다음.
        let chain = settings(json!({"task": {"agentModelOverrides": {"executor": ["mock/none", "mock/r"]}}}));
        let d = decide(&agent, None, &parent, &chain, &reg, &paths, cwd).unwrap();
        assert_eq!(d.model.id, "r");
        // 앞 항목을 건너뛴 시작은 `fell back`이고 실제 모델 칸은 고른 선택자 글이다.
        let f = d.fell_back.unwrap();
        assert_eq!((f.requested.as_str(), f.effective.as_str()), ("mock/r", "mock/r"));
        let first = settings(json!({"task": {"agentModelOverrides": {"executor": ["mock/r", "mock/none"]}}}));
        assert!(decide(&agent, None, &parent, &first, &reg, &paths, cwd).unwrap().fell_back.is_none());
        // 별칭(맨 id)이 풀리지 않으면 부모로 새고, 명시한 꼴은 닫힌다.
        let alias = settings(json!({"task": {"agentModelOverrides": {"executor": "nothing"}}}));
        assert_eq!(decide(&agent, None, &parent, &alias, &reg, &paths, cwd).unwrap().model.id, "m");
        let closed = settings(json!({"task": {"agentModelOverrides": {"executor": "mock/none"}}}));
        let err = decide(&agent, None, &parent, &closed, &reg, &paths, cwd).unwrap_err();
        assert_eq!(err, "Requested model mock/none is missing from the catalog. Explicit provider/model selectors fail closed and do not fall back to the parent session model.");
        // 인증 없는 공급자의 모델은 후보에 없어 명시해도 카탈로그에 없다고 닫힌다.
        let nokey = settings(json!({"task": {"agentModelOverrides": {"executor": "nokey/z"}}}));
        assert!(decide(&agent, None, &parent, &nokey, &reg, &paths, cwd).unwrap_err().contains("is missing from the catalog"));
    }

    #[test]
    fn 세션_프로필의_지정은_설정을_덮는다() {
        let (reg, paths) = registry();
        let mut parent = parent(&reg);
        let cwd = std::path::Path::new("/tmp");
        let agent = super::super::agents::find("executor").unwrap();
        let set = settings(json!({"task": {"agentModelOverrides": {"executor": "mock/m", "critic": "mock/m"}}}));
        parent.profile = Some(ProfileView { name: "p".into(), agents: BTreeMap::from([("executor".to_string(), strings(&["mock/r:low"]))]) });
        let d = decide(&agent, None, &parent, &set, &reg, &paths, cwd).unwrap();
        assert_eq!((d.model.id.as_str(), d.level.as_deref()), ("r", Some("low")));
        let merged = effective_overrides(&set, parent.profile.as_ref());
        assert_eq!(merged["executor"], ["mock/r:low"]);
        assert_eq!(merged["critic"], ["mock/m"]);
    }

    #[test]
    fn 티어는_자동_라우팅이_켜졌을_때만_선택자를_고른다() {
        let (reg, paths) = registry();
        let parent = parent(&reg);
        let cwd = std::path::Path::new("/tmp");
        let agent = super::super::agents::find("executor").unwrap();
        let tiers = json!({"fast": ["mock/none", "mock/m"], "balanced": ["mock/r"], "strong": ["mock/r:high"]});
        let off = settings(json!({"task": {"autorouting": {"enabled": false, "tiers": tiers}}}));
        assert_eq!(decide(&agent, Some("strong"), &parent, &off, &reg, &paths, cwd).unwrap().model.id, "m");
        let on = settings(json!({"task": {"autorouting": {"enabled": true, "tiers": tiers}}}));
        assert_eq!(decide(&agent, Some("fast"), &parent, &on, &reg, &paths, cwd).unwrap().model.id, "m");
        assert_eq!(decide(&agent, None, &parent, &on, &reg, &paths, cwd).unwrap().model.id, "r");
        let d = decide(&agent, Some("strong"), &parent, &on, &reg, &paths, cwd).unwrap();
        assert_eq!((d.model.id.as_str(), d.level.as_deref()), ("r", Some("high")));
        // 증거 글: 기본 티어 표시와 수동 폴백 사유(원본 `routeEvidence`의 note).
        assert_eq!(d.routing.unwrap().note, "strong");
        assert_eq!(decide(&agent, None, &parent, &on, &reg, &paths, cwd).unwrap().routing.unwrap().note, "balanced (default)");
        let none = settings(json!({"task": {"autorouting": {"enabled": true, "tiers": {"fast": ["mock/none"]}}}}));
        assert_eq!(decide(&agent, Some("fast"), &parent, &none, &reg, &paths, cwd).unwrap().routing.unwrap().note, "fast; tier_unmatched");
        assert_eq!(decide(&agent, Some("strong"), &parent, &none, &reg, &paths, cwd).unwrap().routing.unwrap().note, "strong; tier_missing_in_map");
        assert!(decide(&agent, Some("fast"), &parent, &off, &reg, &paths, cwd).unwrap().routing.is_none());
    }
}

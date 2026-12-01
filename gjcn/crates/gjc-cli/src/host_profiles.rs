//! 호스트 조회 `models.profiles.list`(Q27)의 모델 프로필 목록(0.20.0 `upstream/packages/coding-agent/src`).
//!
//! - 항목 모양: `config/model-profile-contract.ts` `projectModelProfileCatalog`(129–150): `{id, displayName, source, providerGroup,
//!   providerGroupRank?, available}`, `source`는 `user`·`registry` 출처면 `configured`, 아니면 `builtin`. 목록은 `id`의 `localeCompare` 차례다.
//! - 가용성: `sdk/host/session-runtime.ts` `getModelProfiles`(2792–2815)와 `resolveProfileAvailability`(2397–2496):
//!   `isModelProfileProviderAvailable`(`model-profile-contract.ts` 152–160)이 참이고, 기본 선택자 사슬이 풀리고(`isDefault`),
//!   사용자 프로필이거나 맨 선택자(`provider/` 없음)를 쓰는 역할 배정도 풀려야 한다(`requiresQualifiedModelProfileRoleResolution`).
//! - 내장 63종의 표는 `config/model-profiles.ts`(`PROFILE_PRESENTATION`·`profile(...)`)를 그대로 옮긴 `data/model-profiles.json`이다
//!   (`id`·`group`·`rank`·`required`·`alternatives`·`default`·`roles`).
//!
//! 따르지 않는 것: 프록시 공급자 경로(`tryResolveProxyProviderId`·`rewriteSelectorForProxy`)와 별칭·정규 모델 해석(`resolveModelChainWithAuth`의
//! 퍼지·정규 변형 규칙). 선택자는 `provider/id` 정확 일치나 맨 id 일치로만 푼다.

use gjc_session::ModelRegistry;
use gjc_session::catalog::ListedModel;
use serde_json::{Value, json};

use gjc_session::profile_names::{self, BUILTIN_PROFILES_JSON as BUILTIN};
/// 선택자 끝의 사고 단계(`splitSelectorThinkingSuffix`).
const LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
/// 사용자 프로필의 역할 자리(`GJC_MODEL_ASSIGNMENT_TARGET_IDS`: 기본 + 에이전트 넷).
const ROLES: [&str; 5] = ["default", "executor", "architect", "planner", "critic"];

/// 원본 `ModelProfileDefinition.source`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Builtin,
    /// 수락된 모델 프리셋 레지스트리(`<agentDir>/model-presets`)의 프로필.
    Registry,
    /// `models.yml`의 `profiles`.
    User,
}

/// 원본 `PROFILE_GROUP_ORDER`(`config/model-profiles.ts` 656). 순번(`modelProfileGroupRank`)은 이 표의 위치다.
const GROUP_ORDER: [&str; 14] = [
    "CODEX",
    "OPENCODEGO",
    "COMMAND CODE GOAT",
    "macOS Local (oMLX)",
    "OPEN WEIGHT MODELS (PROVIDER AGNOSTIC)",
    "CLAUDE",
    "GLM",
    "KIMI CODING PLAN",
    "MIMO",
    "GROK",
    "CURSOR",
    "MINIMAX",
    "ALIBABA TOKEN PLAN",
    "COMBOS",
];

fn group_rank(group: &str) -> Option<u64> {
    GROUP_ORDER.iter().position(|g| *g == group).map(|i| i as u64)
}

/// 원본 `ModelProfileRegistryError`의 문구.
pub use gjc_session::profile_names::REGISTRY_ERROR_MESSAGE;

struct Profile {
    id: String,
    display_name: String,
    group: String,
    rank: Option<u64>,
    required: Vec<String>,
    alternatives: Vec<Vec<String>>,
    /// 역할 이름과 선택자 사슬. 첫 항목이 `default`다.
    mapping: Vec<(String, Vec<String>)>,
    source: Source,
}

fn strings(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(str::to_string).collect(),
        _ => Vec::new(),
    }
}

/// 원본 `sanitizeModelProfileLabel`의 근사: 제어열을 지우고 한 줄로 줄여 앞뒤 공백을 뗀다.
fn label(text: &str) -> String {
    let flat: String = text.chars().map(|c| if c == '\n' || c == '\r' { ' ' } else { c }).collect();
    gjc_core::sanitize_text(&flat).trim().to_string()
}

/// 원본 `formatModelProfileDisplayLabel({ name, displayName })`.
pub fn display_label(name: &str, display_name: Option<&str>) -> String {
    let shown = label(display_name.unwrap_or(name));
    if !shown.is_empty() {
        return shown;
    }
    let fallback = label(name);
    if fallback.is_empty() { "Unnamed profile".to_string() } else { fallback }
}

fn builtin() -> Vec<Profile> {
    let table: Value = serde_json::from_str(BUILTIN).unwrap_or(Value::Null);
    table
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let id = p.get("id")?.as_str()?.to_string();
            let mut mapping = vec![("default".to_string(), strings(p.get("default")))];
            for (role, chain) in p.get("roles").and_then(Value::as_object).into_iter().flatten() {
                mapping.push((role.clone(), strings(Some(chain))));
            }
            Some(Profile {
                display_name: p.get("displayName").and_then(Value::as_str).map_or_else(|| id.clone(), str::to_string),
                group: p.get("group")?.as_str()?.to_string(),
                rank: p.get("rank").and_then(Value::as_u64),
                required: strings(p.get("required")),
                alternatives: p.get("alternatives").and_then(Value::as_array).into_iter().flatten().map(|g| strings(Some(g))).collect(),
                mapping,
                source: Source::Builtin,
                id,
            })
        })
        .collect()
}

/// `models.yml`의 `profiles`(`ProfilesSchema`): 같은 이름이면 내장을 덮는다. 그룹은 `CUSTOM`, 순번은 없다.
fn configured(raw: Option<&Value>) -> Vec<Profile> {
    raw.and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(name, def)| {
            let mut mapping = Vec::new();
            for role in ROLES {
                let chain = strings(def.get("model_mapping").and_then(|m| m.get(role)));
                if !chain.is_empty() {
                    mapping.push((role.to_string(), chain));
                }
            }
            let shown = def.get("display_name").and_then(Value::as_str).map(label).filter(|l| !l.is_empty());
            Profile {
                id: name.clone(),
                display_name: shown.unwrap_or_else(|| if label(name).is_empty() { "Unnamed profile".to_string() } else { label(name) }),
                group: "CUSTOM".into(),
                rank: None,
                required: strings(def.get("required_providers")),
                alternatives: Vec::new(),
                mapping,
                source: Source::User,
            }
        })
        .collect()
}

/// `isModelProfileProviderAvailable`.
fn providers_ready(profile: &Profile, authed: &dyn Fn(&str) -> bool) -> bool {
    let alternative = |p: &str| profile.alternatives.iter().flatten().any(|a| a == p);
    profile.required.iter().all(|p| alternative(p) || authed(p)) && profile.alternatives.iter().all(|g| g.iter().any(|p| authed(p)))
}

/// `rewriteSelectorProvider`: 인증이 없는 공급자가 대안 묶음에 있으면 그 묶음에서 인증된 첫 공급자로 바꾼다.
fn rewrite(profile: &Profile, authed: &dyn Fn(&str) -> bool, selector: &str) -> String {
    let Some((provider, rest)) = selector.split_once('/') else { return selector.to_string() };
    if authed(provider) {
        return selector.to_string();
    }
    let Some(group) = profile.alternatives.iter().find(|g| g.iter().any(|p| p == provider)) else { return selector.to_string() };
    match group.iter().find(|p| authed(p)) {
        Some(replacement) => format!("{replacement}/{rest}"),
        None => selector.to_string(),
    }
}

/// 선택자 끝의 `:단계`를 뗀다.
fn strip_level(selector: &str) -> &str {
    match selector.rsplit_once(':') {
        Some((head, tail)) if LEVELS.contains(&tail) => head,
        _ => selector,
    }
}

/// 사슬의 선택자 가운데 쓸 수 있는 모델로 풀리는 것이 있는가.
fn resolves(chain: &[String], profile: &Profile, models: &[ListedModel], authed: &dyn Fn(&str) -> bool) -> bool {
    chain.iter().map(|s| rewrite(profile, authed, s)).any(|selector| {
        let identity = strip_level(&selector);
        match identity.split_once('/') {
            Some((provider, id)) => models.iter().any(|m| m.provider == provider && m.id == id),
            None => models.iter().any(|m| m.id.eq_ignore_ascii_case(identity)),
        }
    })
}

fn available(profile: &Profile, models: &[ListedModel], authed: &dyn Fn(&str) -> bool) -> bool {
    if !providers_ready(profile, authed) {
        return false;
    }
    profile.mapping.iter().all(|(role, chain)| {
        let is_default = role == "default";
        let bare = chain.iter().any(|s| !strip_level(&rewrite(profile, authed, s)).contains('/'));
        // 원본 `requiresQualifiedModelProfileRoleResolution`: 사용자·레지스트리 프로필은 모든 역할이 풀려야 한다.
        if !is_default && profile.source == Source::Builtin && !bare {
            return true;
        }
        resolves(chain, profile, models, authed)
    })
}

/// 정렬 전 목록. 호출자가 `id`의 `localeCompare` 차례로 정렬한다.
/// 레지스트리를 읽지 못했으면 원본 `projectModelProfileCatalog`처럼 `ModelProfileRegistryError` 문구로 실패한다.
pub fn catalog(registry: &ModelRegistry) -> Result<Vec<Value>, &'static str> {
    if registry.preset_registry().error.is_some() {
        return Err(REGISTRY_ERROR_MESSAGE);
    }
    let profiles = merged(registry);
    let models = registry.listing();
    let authed = |provider: &str| registry.provider_authenticated(provider);
    let items = profiles
        .iter()
        .map(|p| {
            let source = if p.source == Source::Builtin { "builtin" } else { "configured" };
            let mut item = json!({"id": p.id, "displayName": p.display_name, "source": source, "providerGroup": p.group});
            if let Some(rank) = p.rank {
                item["providerGroupRank"] = json!(rank);
            }
            item["available"] = json!(available(p, &models, &authed));
            item
        })
        .collect::<Vec<_>>();
    Ok(items)
}

/// 수락된 레지스트리 프로필(원본 `generationProfiles`): `roleBindings`가 역할 사슬이 되고 `requiredProviders`는 그대로 쓴다.
fn registry_profiles(raw: &[Value]) -> Vec<Profile> {
    raw.iter()
        .filter_map(|p| {
            let id = p.get("id")?.as_str()?.to_string();
            let bindings = p.get("roleBindings").and_then(Value::as_object);
            let mut mapping = Vec::new();
            if let Some(chain) = bindings.and_then(|b| b.get("default")) {
                mapping.push(("default".to_string(), strings(Some(chain))));
            }
            for (role, chain) in bindings.into_iter().flatten().filter(|(role, _)| *role != "default") {
                mapping.push((role.clone(), strings(Some(chain))));
            }
            // 원본 `formatModelProfileDisplayLabel`: `displayName ?? name`을 다듬고, 비면 이름, 그것도 비면 "Unnamed profile".
            let shown = p.get("displayName").and_then(Value::as_str).map(label).filter(|l| !l.is_empty());
            Some(Profile {
                display_name: shown.unwrap_or_else(|| if label(&id).is_empty() { "Unnamed profile".to_string() } else { label(&id) }),
                group: p.get("providerGroup").and_then(Value::as_str).unwrap_or("CUSTOM").to_string(),
                rank: None,
                required: strings(p.get("requiredProviders")),
                alternatives: p.get("alternativeProviderGroups").and_then(Value::as_array).into_iter().flatten().map(|g| strings(Some(g))).collect(),
                mapping,
                source: Source::Registry,
                id,
            })
        })
        .collect()
}

/// 원본 `createRegistrySelectorIndex`: 소문자 `id`·`provider/id`, 공급자별 id, id의 `/` 뒤 꼬리들.
struct SelectorIndex {
    exact: std::collections::HashSet<String>,
    ids: std::collections::HashSet<String>,
    provider_ids: std::collections::HashSet<(String, String)>,
    suffixes: std::collections::HashSet<String>,
}

impl SelectorIndex {
    fn new(models: &[(String, String)]) -> SelectorIndex {
        let mut index = SelectorIndex { exact: Default::default(), ids: Default::default(), provider_ids: Default::default(), suffixes: Default::default() };
        for (provider, id) in models {
            let (provider, id) = (provider.to_lowercase(), id.to_lowercase());
            index.exact.insert(format!("{provider}/{id}"));
            index.exact.insert(id.clone());
            for (i, _) in id.match_indices('/') {
                index.suffixes.insert(id[i + 1..].to_string());
            }
            index.ids.insert(id.clone());
            index.provider_ids.insert((provider, id));
        }
        index
    }

    /// 원본 `registrySelectorResolvesToModel`.
    fn resolves(&self, selector: &str) -> bool {
        let normalized = selector.trim().to_lowercase();
        if self.exact.contains(&normalized) {
            return true;
        }
        let base = split_level(&normalized).map_or(normalized.as_str(), |(head, _)| head);
        match parse_model_string(base) {
            Some((provider, id)) => self.provider_ids.contains(&(provider.to_string(), id.to_string())),
            None => self.ids.contains(base) || self.suffixes.contains(base),
        }
    }
}

/// 원본 `splitSelectorThinkingSuffix`가 단계를 알아본 경우만: `(앞부분, 단계)`.
fn split_level(selector: &str) -> Option<(&str, &str)> {
    selector.rsplit_once(':').filter(|(_, tail)| LEVELS.contains(tail))
}

/// 원본 `parseModelString`: 첫 `/` 앞이 공급자(비면 없음), 끝의 사고 단계는 뗀다.
fn parse_model_string(selector: &str) -> Option<(&str, &str)> {
    let slash = selector.find('/').filter(|i| *i > 0)?;
    let provider = &selector[..slash];
    let rest = match split_level(selector) {
        Some((head, _)) => &head[slash + 1..],
        None => &selector[slash + 1..],
    };
    Some((provider, rest))
}

/// 원본 `filterMaterializedRegistryProfiles`(`model-registry.ts:1112`): 어떤 역할 사슬도 이 빌드의 모델(또는 동적 공급자)로
/// 풀리지 않는 레지스트리 프로필은 뺀다.
fn materialized(profile: &Profile, index: &SelectorIndex, dynamic: &[String]) -> bool {
    !profile.mapping.iter().any(|(_, chain)| {
        !chain.is_empty()
            && !chain.iter().any(|selector| {
                if index.resolves(selector) {
                    return true;
                }
                let base = split_level(selector).map_or(selector.as_str(), |(head, _)| head);
                parse_model_string(base).is_some_and(|(provider, _)| dynamic.iter().any(|d| d == provider))
            })
    })
}

/// 선택 가능한 프로필의 전체 목록(원본 `mergeModelProfiles`): 내장 → 레지스트리 → `models.yml`의 `profiles` 차례로 같은 이름을 덮는다.
/// 그룹은 원본 `getModelProfilePresentation`처럼 내장 표에 있는 이름이면 그 그룹을 쓰고, 순번은 그룹 차례다.
fn merged(registry: &ModelRegistry) -> Vec<Profile> {
    let mut profiles = builtin();
    let presentation: std::collections::HashMap<String, String> = profiles.iter().map(|p| (p.id.clone(), p.group.clone())).collect();
    let accepted = registry.preset_registry();
    if !accepted.profiles.is_empty() {
        let index = SelectorIndex::new(&registry.registry_selector_models());
        for profile in registry_profiles(&accepted.profiles).into_iter().filter(|p| materialized(p, &index, &accepted.dynamic_providers)) {
            profiles.retain(|p| p.id != profile.id);
            profiles.push(profile);
        }
    }
    for user in configured(registry.profiles()) {
        profiles.retain(|p| p.id != user.id);
        profiles.push(user);
    }
    for profile in &mut profiles {
        if let Some(group) = presentation.get(&profile.id) {
            profile.group = group.clone();
        }
        profile.rank = group_rank(&profile.group);
    }
    profiles
}

/// 활성화에 쓰는 프로필 하나를 푼 결과.
pub struct Ready {
    /// 레거시 별칭을 푼 정식 이름.
    pub id: String,
    /// 기본 역할 사슬 원문 선택자(대안 공급자 재작성·사고 단계 보정을 거친 것, 원본 `defaultChain`).
    pub chain: Vec<String>,
    /// 사슬에서 처음 풀린 모델과 그 선택자의 사고 단계(맨 선택자에 단계가 없으면 `None`).
    pub model: gjc_core::Model,
    pub level: Option<String>,
    /// 기본이 아닌 역할(executor·architect·planner·critic)의 사슬: 세션이 깔 `task.agentModelOverrides`(원본 `resolveProfileBindings`의 `agentModelOverrides`).
    pub roles: Vec<(String, Vec<String>)>,
}

/// `model.profile.set`의 판정.
pub enum Pick {
    /// 없는 이름(`invalid_input`과 그 문구).
    Unknown(String),
    /// 있지만 쓸 수 없다: 필수 공급자 인증 없음·기본 사슬이 풀리지 않음 등(분류 없는 실패).
    Unusable,
    Ready(Box<Ready>),
}

/// 원본 `validateModelProfileName` → `prepareModelProfileActivation`의 자격 사전검사.
pub fn pick(registry: &ModelRegistry, name: &str, clamp: &dyn Fn(&gjc_core::Model, &str) -> Option<String>) -> Pick {
    // 원본 `validateModelProfileName`: 레지스트리 오류가 있으면 이름을 보기 전에 실패한다(호출자는 `invalid_input`으로 낸다).
    if registry.preset_registry().error.is_some() {
        return Pick::Unknown(REGISTRY_ERROR_MESSAGE.to_string());
    }
    let profiles = merged(registry);
    let resolved = profile_names::resolve_alias(name, &|candidate| profiles.iter().any(|p| p.id == candidate));
    let Some(profile) = profiles.iter().find(|p| p.id == resolved) else {
        let ids: Vec<String> = profiles.iter().map(|p| p.id.clone()).collect();
        return Pick::Unknown(profile_names::ProfileError::unknown(name, &ids).message);
    };
    let models = registry.listing();
    let authed = |provider: &str| registry.provider_authenticated(provider);
    if !available(profile, &models, &authed) {
        return Pick::Unusable;
    }
    let default_chain = profile.mapping.iter().find(|(role, _)| role == "default").map(|(_, chain)| chain.clone()).unwrap_or_default();
    let chain: Vec<String> = default_chain.iter().map(|s| rewrite(profile, &authed, s)).collect();
    // `resolveModelChainWithAuth`: 사슬 앞에서부터 쓸 수 있는 모델로 풀리고 인증이 있는 첫 선택자.
    let mut picked = None;
    for selector in &chain {
        let identity = strip_level(selector);
        let found = match identity.split_once('/') {
            Some((provider, id)) => registry.find(provider, id),
            None => registry.all().iter().find(|m| m.id.eq_ignore_ascii_case(identity)),
        };
        if let Some(model) = found.filter(|m| authed(&m.provider)) {
            let level = selector.rsplit_once(':').map(|(_, tail)| tail).filter(|tail| LEVELS.contains(tail)).map(str::to_string);
            picked = Some((model.clone(), level));
            break;
        }
    }
    let Some((model, level)) = picked else {
        return Pick::Unusable;
    };
    // 원본 `formatMaterializedSelector`/`formatClampedModelSelector`: `provider/id:단계`의 단계를 모델이 받는 단계로 맞춘다.
    let clamp_chain = |chain: &[String]| -> Vec<String> {
        chain
        .iter()
        .map(|selector| {
            let identity = strip_level(selector);
            let Some(tail) = selector.strip_prefix(identity).and_then(|t| t.strip_prefix(':')) else { return selector.clone() };
            if !identity.contains('/') {
                return selector.clone();
            }
            let target = match identity.split_once('/') {
                Some((provider, id)) => registry.find(provider, id),
                None => None,
            };
            match target {
                Some(m) => match clamp(m, tail) {
                    Some(clamped) if clamped != "inherit" => format!("{identity}:{clamped}"),
                    // 모델이 단계를 받지 않아 보정이 비면 원본은 적힌 단계를 그대로 다시 붙인다(`formatMaterializedSelector` 끝줄).
                    _ => selector.clone(),
                },
                None => selector.clone(),
            }
        })
        .collect()
    };
    let entries = clamp_chain(&chain);
    // 역할 지정도 같은 재작성·보정을 거친다(`rewriteBindingsProviders` → `resolveAndClampSelectorValue`).
    let roles = profile
        .mapping
        .iter()
        .filter(|(role, _)| role != "default")
        .map(|(role, roles_chain)| (role.clone(), clamp_chain(&roles_chain.iter().map(|s| rewrite(profile, &authed, s)).collect::<Vec<_>>())))
        .collect();
    Pick::Ready(Box::new(Ready { id: profile.id.clone(), chain: entries, model, level, roles }))
}

/// 원본 `ModelProfileCredentialError`의 문구(`formatModelProfileCredentialError`): 쓸 수 없는 프로필이 모자란 공급자를 알려 준다.
/// 모자란 공급자는 대안 묶음에 들지 않은 필수 공급자(`strictMissing`), 없으면 인증이 하나도 없는 첫 대안 묶음이다.
/// 원본과 다른 점: 프록시 공급자 경로(`modelProfile.proxyProvider`)는 이 구현에 없어 보지 않는다. 풀이 실패한 원인이 공급자 인증이
/// 아니면(맨 선택자가 카탈로그에 없음 등) `None`이다.
pub fn credential_message(registry: &ModelRegistry, name: &str) -> Option<String> {
    let profiles = merged(registry);
    let resolved = profile_names::resolve_alias(name, &|candidate| profiles.iter().any(|p| p.id == candidate));
    let profile = profiles.iter().find(|p| p.id == resolved)?;
    let authed = |provider: &str| registry.provider_authenticated(provider);
    let alternative = |p: &str| profile.alternatives.iter().flatten().any(|a| a == p);
    // 이 빌드가 모르는 공급자(내장 목록에도 models.yml에도 없음)는 자격 문제가 아니라 빌드·설정 불일치다(원본 `ModelProfileUnknownProviderError`,
    // `formatModelProfileUnknownProviderError`): `/login`으로 보내지 않는다. 필수 공급자 중 대안 묶음에 없는 것, 그리고 아는 공급자가 하나도 없는 묶음의 공급자를 모아 정렬한다.
    let known = |p: &str| gjc_ai::is_known_provider(p) || registry.all().iter().any(|m| m.provider == p);
    let mut unknown: Vec<String> = profile.required.iter().filter(|p| !alternative(p) && !known(p)).cloned().collect();
    for group in &profile.alternatives {
        if !group.iter().any(|p| known(p)) {
            unknown.extend(group.iter().filter(|p| !known(p)).cloned());
        }
    }
    unknown.sort();
    unknown.dedup();
    if !unknown.is_empty() {
        let shown = if label(&profile.display_name).is_empty() { "Unnamed profile".to_string() } else { label(&profile.display_name) };
        return Some(format!("Model profile \"{shown}\" requires provider(s) this build does not know: {}. The profile likely targets a newer or custom build; declare the provider(s) in models.yml or use a build that ships them.", unknown.join(", ")));
    }
    let mut missing: Vec<String> = profile.required.iter().filter(|p| !alternative(p) && !authed(p)).cloned().collect();
    if missing.is_empty() {
        missing = profile.alternatives.iter().find(|g| !g.iter().any(|p| authed(p))).cloned().unwrap_or_default();
    }
    if missing.is_empty() {
        return None;
    }
    let shown = if label(&profile.display_name).is_empty() { "Unnamed profile".to_string() } else { label(&profile.display_name) };
    Some(format!("Model profile \"{shown}\" requires credentials for: {}. Run /login and configure the missing provider(s), then retry.", missing.join(", ")))
}

/// 원본 `prepareModelProfileActivation`의 기본 선택자 실패 문구(`model-profile-activation.ts:1904`): 공급자 자격은 있으나 기본 사슬이
/// 어떤 모델로도 풀리지 않을 때. 선택자가 하나면 그 선택자를 적고, 여럿이면 인증된 모델로 풀리지 않았다고 적는다. 기본 사슬이 없으면 `None`.
pub fn unresolved_default_message(registry: &ModelRegistry, name: &str) -> Option<String> {
    let profiles = merged(registry);
    let resolved = profile_names::resolve_alias(name, &|candidate| profiles.iter().any(|p| p.id == candidate));
    let profile = profiles.iter().find(|p| p.id == resolved)?;
    let chain = profile.mapping.iter().find(|(role, _)| role == "default").map(|(_, chain)| chain)?;
    let shown = display_label(&profile.id, Some(profile.display_name.as_str()).filter(|d| !d.trim().is_empty()));
    match chain.as_slice() {
        [] => None,
        [only] => Some(format!("Model profile \"{shown}\" default selector did not resolve: {only}")),
        _ => Some(format!("Model profile \"{shown}\" default selectors did not resolve to an authenticated model")),
    }
}

/// 원본 `OPEN_WEIGHT_PROFILE_ORDER`(`config/model-profiles.ts` 683).
const OPEN_WEIGHT_ORDER: [&str; 12] = [
    "open-weights-glm",
    "open-weights-deepseek",
    "open-weights-kimi",
    "open-weights-luna",
    "open-weights-spark",
    "open-weights-spark-deepseek",
    "open-weights-spark-luna",
    "open-weights-glm-deepseek",
    "open-weights-kimi-deepseek",
    "open-weights-kimi-glm",
    "open-weights-kimi-glm-deepseek",
    "open-weights-all",
];
/// 원본 `MACOS_OMLX_PROFILE_ORDER`.
const MACOS_OMLX_ORDER: [&str; 5] = ["macos-omlx-fast", "macos-omlx-balanced", "macos-omlx-quality", "macos-omlx-abliterated-fast", "macos-omlx-abliterated-balanced"];

/// 프리셋 첫 화면이 보는 프리셋 하나(원본 `ModelProfileDefinition` + 인증 판정).
pub struct LandingProfile {
    pub name: String,
    /// 원본 `getModelProfilePresentation(profile).displayName`: 내장 표에 있는 이름이면 그 표시 이름이 이긴다.
    pub display_name: String,
    /// 원본 `formatModelProfileDisplayLabel(definition)`: 정의의 `displayName ?? name`(상태 문구에 쓴다).
    pub label: String,
    /// 원본 `#isPresetAuthenticated`.
    pub usable: bool,
    /// 원본 `#getMissingProviders`(정렬 전).
    pub missing: Vec<String>,
    /// `models.yml`의 사용자 프리셋(원본 `source === "user"`).
    pub custom: bool,
    /// 역할 이름과 선택자 사슬(원본 `modelMapping`).
    pub mapping: Vec<(String, Vec<String>)>,
    /// 중복을 두지 않은 필수 공급자(원본 `aggregateModelProfileRequiredProviders`).
    pub required: Vec<String>,
}

/// 원본 `groupModelProfilesForPresetLanding`: `PROFILE_GROUP_ORDER` 차례의 묶음, 모르는 묶음은 처음 나온 차례로 뒤에 붙고 빈 묶음은 빼다.
/// 묶음 안은 오픈 웨이트·oMLX는 고정 차례, 나머지는 이름의 `localeCompare` 차례다.
pub fn landing(registry: &ModelRegistry, locale: fn(&str, &str) -> std::cmp::Ordering) -> Vec<(String, Vec<LandingProfile>)> {
    let table: Value = serde_json::from_str(BUILTIN).unwrap_or(Value::Null);
    let presentation: std::collections::HashMap<&str, &str> = table
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| Some((p.get("id")?.as_str()?, p.get("presentation")?.as_str()?)))
        .collect();
    let models = registry.listing();
    let authed = |provider: &str| registry.provider_authenticated(provider);
    let mut groups: Vec<(String, Vec<LandingProfile>)> = GROUP_ORDER.iter().map(|g| (g.to_string(), Vec::new())).collect();
    for profile in merged(registry) {
        let mut required: Vec<String> = Vec::new();
        for p in &profile.required {
            if !required.contains(p) {
                required.push(p.clone());
            }
        }
        let entry = LandingProfile {
            display_name: presentation.get(profile.id.as_str()).map_or_else(|| profile.display_name.clone(), |s| s.to_string()),
            label: profile.display_name.clone(),
            usable: available(&profile, &models, &authed),
            missing: missing_providers(&profile, &authed),
            custom: profile.source == Source::User,
            mapping: profile.mapping.clone(),
            required,
            name: profile.id.clone(),
        };
        match groups.iter_mut().find(|(g, _)| *g == profile.group) {
            Some((_, list)) => list.push(entry),
            None => groups.push((profile.group.clone(), vec![entry])),
        }
    }
    groups.retain(|(_, list)| !list.is_empty());
    for (group, list) in &mut groups {
        let rank = |order: &[&str], name: &str| order.iter().position(|n| *n == name).unwrap_or(usize::MAX);
        match group.as_str() {
            "OPEN WEIGHT MODELS (PROVIDER AGNOSTIC)" => list.sort_by_key(|p| rank(&OPEN_WEIGHT_ORDER, &p.name)),
            "macOS Local (oMLX)" => list.sort_by_key(|p| rank(&MACOS_OMLX_ORDER, &p.name)),
            _ => list.sort_by(|a, b| locale(&a.name, &b.name)),
        }
    }
    groups
}

/// 원본 `#getMissingProviders(profile)`: 필수 공급자 중 대안 묶음에 없고 인증도 없는 것, 그리고 인증된 것이 하나도 없는 대안 묶음 전체.
fn missing_providers(profile: &Profile, authed: &dyn Fn(&str) -> bool) -> Vec<String> {
    if providers_ready(profile, authed) {
        return Vec::new();
    }
    let alternative = |p: &str| profile.alternatives.iter().flatten().any(|a| a == p);
    let mut missing: Vec<String> = Vec::new();
    let mut add = |p: &String| {
        if !missing.contains(p) {
            missing.push(p.clone());
        }
    };
    for p in profile.required.iter().filter(|p| !alternative(p) && !authed(p)) {
        add(p);
    }
    for group in profile.alternatives.iter().filter(|g| !g.iter().any(|p| authed(p))) {
        group.iter().for_each(&mut add);
    }
    missing
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(provider: &str, id: &str) -> ListedModel {
        ListedModel {
            provider: provider.into(),
            id: id.into(),
            name: id.into(),
            api: "openai-completions".into(),
            context_window: 0,
            max_tokens: 0,
            reasoning: false,
            thinking_levels: Vec::new(),
            images: false,
            cost_input: 0.0,
            cost_cache_read: 0.0,
            thinking: None,
            explicit_levels: false,
            model: None,
        }
    }

    fn profile(required: &[&str], alternatives: &[&[&str]]) -> Profile {
        Profile {
            id: "p".into(),
            display_name: "p".into(),
            group: "CUSTOM".into(),
            rank: None,
            required: required.iter().map(|s| s.to_string()).collect(),
            alternatives: alternatives.iter().map(|g| g.iter().map(|s| s.to_string()).collect()).collect(),
            mapping: vec![("default".into(), vec!["b/m:high".into()])],
            source: Source::Builtin,
        }
    }

    #[test]
    fn 내장_표는_예순세_종이고_모두_순번이_있다() {
        let table = builtin();
        assert_eq!(table.len(), 63);
        assert!(table.iter().all(|p| p.rank.is_some() && p.source == Source::Builtin));
        // 내장 순번은 그룹 차례와 같다.
        assert!(table.iter().all(|p| p.rank == group_rank(&p.group)));
    }

    #[test]
    fn 필수_공급자가_하나라도_없으면_쓸_수_없다() {
        let p = profile(&["a", "b"], &[]);
        assert!(!providers_ready(&p, &|n| n == "a"));
        assert!(providers_ready(&p, &|n| n == "a" || n == "b"));
    }

    #[test]
    fn 대안_묶음은_하나만_인증돼도_충족하고_필수에서_빠진다() {
        let p = profile(&["x", "y"], &[&["x", "y"]]);
        assert!(providers_ready(&p, &|n| n == "y"));
        assert!(!providers_ready(&p, &|_| false));
    }

    #[test]
    fn 기본_선택자는_사고_단계를_떼고_공급자_일치로_푼다() {
        let p = profile(&["b"], &[]);
        let models = [model("b", "m")];
        assert!(available(&p, &models, &|n| n == "b"));
        assert!(!available(&p, &[model("b", "other")], &|n| n == "b"));
    }

    #[test]
    fn 대안_공급자로_선택자를_바꿔_푼다() {
        let mut p = profile(&[], &[&["a", "b"]]);
        p.mapping = vec![("default".into(), vec!["a/m".into()])];
        let models = [model("b", "m")];
        assert!(available(&p, &models, &|n| n == "b"));
    }

    #[test]
    fn 내장_프로필은_맨_선택자가_아닌_역할_배정을_보지_않는다() {
        let mut p = profile(&["b"], &[]);
        p.mapping.push(("executor".into(), vec!["b/missing".into()]));
        assert!(available(&p, &[model("b", "m")], &|n| n == "b"));
        p.source = Source::Registry;
        assert!(!available(&p, &[model("b", "m")], &|n| n == "b"));
        p.source = Source::User;
        assert!(!available(&p, &[model("b", "m")], &|n| n == "b"));
    }

    #[test]
    fn 사용자_프로필은_이름이_같은_내장을_덮고_맞춤_그룹이다() {
        let raw = json!({"claude-opus": {"required_providers": ["anthropic"], "display_name": " 내 것 ", "model_mapping": {"default": "anthropic/x"}}});
        let user = configured(Some(&raw));
        assert_eq!(user.len(), 1);
        assert_eq!(user[0].display_name, "내 것");
        assert_eq!(user[0].group, "CUSTOM");
        assert!(user[0].rank.is_none() && user[0].source == Source::User);
    }
}

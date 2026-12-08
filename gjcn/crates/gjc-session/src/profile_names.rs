//! 모델 프로필 이름 계약(원본 `config/model-profile-contract.ts`의 이름 풀이·오류 부분).
//!
//! 호스트(`model.profile.set`·`--mpreset`)와 브로커(`session.create`·`session.spawn`의 `modelPreset`)가 같은 규칙으로
//! 이름을 검사하도록 여기 한 곳에 둔다. 내장 63종의 표(`data/model-profiles.json`)도 여기서 내보낸다.

use serde_json::{Value, json};

use crate::ModelRegistry;

/// 내장 프로필 표(원본 `config/model-profiles.ts`의 `PROFILE_PRESENTATION`·`profile(...)`을 옮긴 것).
pub const BUILTIN_PROFILES_JSON: &str = include_str!("../data/model-profiles.json");
/// 원본 `MODEL_PROFILE_DISCOVERY_QUERY`.
pub const DISCOVERY_QUERY: &str = "models.profiles.list";
/// 원본 `ModelProfileRegistryError`의 문구(#8262/#8263).
pub const REGISTRY_ERROR_MESSAGE: &str = "The model profile registry is unavailable. Query models.profiles.list after fixing models.yml or the model preset registry.";

/// 원본 `LEGACY_MODEL_PROFILE_ALIASES`.
const LEGACY_ALIASES: [(&str, &str); 2] = [("codex-standard", "codex-medium"), ("codex-sol61", "codex-pro")];
/// 원본 `MODEL_PROFILE_ERROR_DETAIL_MAX_BYTES`·`REQUESTED_PROFILE_MAX_BYTES`와 오류 문구의 바이트 한도(512).
const DETAIL_MAX_BYTES: usize = 2048;
const REQUESTED_MAX_BYTES: usize = 256;
const MESSAGE_MAX_BYTES: usize = 512;

/// 원본 `truncateUtf8`: 바이트 한도 안에 들어올 때까지 뒤에서 한 글자씩 뗀다.
/// (원본은 UTF-16 단위로 떼므로 짝 잃은 대리쌍이 남을 수 있으나 `String`에서는 만들 수 없는 경우다.)
fn truncate_utf8(value: &str, max: usize) -> String {
    let mut out = value.to_string();
    while out.len() > max {
        out.pop();
    }
    out
}

/// 원본 `diagnosticProfileEcho`: NFKC로 정규화하고 제어·서식 문자(`Cc`·`Cf`)의 연속을 공백 하나로 바꾼 뒤 256바이트로 자른다.
fn diagnostic_echo(value: &str) -> String {
    use std::sync::OnceLock;
    use unicode_normalization::UnicodeNormalization;
    static CONTROLS: OnceLock<Option<regex::Regex>> = OnceLock::new();
    let normalized: String = value.nfkc().collect();
    let cleaned = match CONTROLS.get_or_init(|| regex::Regex::new(r"[\p{Cc}\p{Cf}]+").ok()) {
        Some(controls) => controls.replace_all(&normalized, " ").into_owned(),
        None => normalized,
    };
    truncate_utf8(&cleaned, REQUESTED_MAX_BYTES)
}

/// 원본 `boundedAvailableProfiles`: 정렬한 이름을 차례로 담되, 세부 JSON이 2048바이트를 넘기게 하는 것은 건너뛴다.
fn bounded_available(echoed: &str, ids: &[String]) -> Vec<String> {
    let mut taken: Vec<String> = Vec::new();
    for id in ids {
        let mut candidate = taken.clone();
        candidate.push(id.clone());
        let detail = json!({"requestedProfile": echoed, "availableProfiles": candidate, "discoveryQuery": DISCOVERY_QUERY});
        if detail.to_string().len() > DETAIL_MAX_BYTES {
            continue;
        }
        taken.push(id.clone());
    }
    taken
}

/// 원본 `UnknownModelProfileError`·`ModelProfileRegistryError`(코드·문구·세부).
#[derive(Clone, Debug, PartialEq)]
pub struct ProfileError {
    pub code: &'static str,
    pub message: String,
    pub details: Value,
}

impl ProfileError {
    /// 원본 `ModelProfileRegistryError(requestedProfile)`.
    pub fn registry(requested: Option<&str>) -> Self {
        let mut details = serde_json::Map::new();
        if let Some(echoed) = requested.map(diagnostic_echo).filter(|e| !e.is_empty()) {
            details.insert("requestedProfile".into(), Value::String(echoed));
        }
        details.insert("availableProfiles".into(), json!([]));
        details.insert("discoveryQuery".into(), json!(DISCOVERY_QUERY));
        ProfileError { code: "model_profile_registry_error", message: REGISTRY_ERROR_MESSAGE.to_string(), details: Value::Object(details) }
    }

    /// 원본 `UnknownModelProfileError(requestedProfile, profiles)`. `ids`는 아무 순서로 줘도 된다.
    pub fn unknown(requested: &str, ids: &[String]) -> Self {
        let mut sorted = ids.to_vec();
        sorted.sort_by(|a, b| crate::locale_compare(a, b));
        sorted.dedup();
        let echoed = diagnostic_echo(requested);
        let available = bounded_available(&echoed, &sorted);
        let listed = if available.is_empty() { "none".to_string() } else { available.join(", ") };
        let quoted = serde_json::to_string(&echoed).unwrap_or_default();
        let message = truncate_utf8(&format!("Unknown model profile {quoted}. Available profiles: {listed}. Query {DISCOVERY_QUERY} for the complete catalog."), MESSAGE_MAX_BYTES);
        ProfileError { code: "unknown_model_profile", message, details: json!({"requestedProfile": echoed, "availableProfiles": available, "discoveryQuery": DISCOVERY_QUERY}) }
    }
}

/// 원본 `resolveModelProfileName`: 있는 이름이면 그대로, 없으면 레거시 별칭의 새 이름이 있을 때 그것으로 바꾼다.
pub fn resolve_alias<'a>(name: &'a str, has: &dyn Fn(&str) -> bool) -> &'a str {
    if has(name) {
        return name;
    }
    LEGACY_ALIASES.iter().find(|(old, new)| *old == name && has(new)).map_or(name, |(_, new)| new)
}

/// 원본 `validateModelProfileName`(#8262/#8263): 별칭을 먼저 풀고 알려진 프로필이면 레지스트리 오류가 있어도 수락한다.
/// 없는 이름일 때만 `registry_error`이면 레지스트리 오류, 아니면 알 수 없는 프로필 오류로 실패한다.
pub fn validate(name: &str, ids: &[String], registry_error: bool) -> Result<String, ProfileError> {
    let resolved = resolve_alias(name, &|candidate| ids.iter().any(|id| id == candidate));
    if !ids.iter().any(|id| id == resolved) {
        if registry_error {
            return Err(ProfileError::registry(Some(name)));
        }
        return Err(ProfileError::unknown(name, ids));
    }
    Ok(resolved.to_string())
}

/// 원본 `projectModelProfileCatalog`(#8262/#8263): 레지스트리 오류가 있어도 표시할 프로필이 남아 있으면 목록을 돌려준다.
pub fn should_reject_profile_catalog(ids: &[String], registry_error: bool) -> bool {
    registry_error && ids.is_empty()
}

/// 내장 프로필의 이름들(표 차례).
pub fn builtin_ids() -> Vec<String> {
    let table: Value = serde_json::from_str(BUILTIN_PROFILES_JSON).unwrap_or(Value::Null);
    table.as_array().into_iter().flatten().filter_map(|p| p.get("id")?.as_str().map(str::to_string)).collect()
}

/// 원본 `mergeModelProfiles(models.yml profiles, accepted.profiles)`의 이름 집합: 내장 → 수락된 레지스트리 → `models.yml`.
/// 레지스트리 프로필은 실체화 거르기 없이 모두 들어간다(원본 브로커 검증 경로와 같다).
pub fn merged_ids(registry: &ModelRegistry) -> Vec<String> {
    let mut ids = builtin_ids();
    ids.extend(registry.preset_registry().profiles.iter().filter_map(|p| p.get("id")?.as_str().map(str::to_string)));
    ids.extend(registry.profiles().and_then(Value::as_object).into_iter().flatten().map(|(name, _)| name.clone()));
    ids.sort();
    ids.dedup();
    ids
}

/// 원본 `validateBrokerModelPresetSync`: `models.yml`을 새로 읽고(읽기 실패는 레지스트리 오류로 본다) 수락된 레지스트리와 합친 이름으로 검사한다.
pub fn validate_for_agent_dir(agent_dir: &std::path::Path, name: &str) -> Result<String, ProfileError> {
    let paths = crate::Paths::with_agent_dir(agent_dir);
    match ModelRegistry::load(&paths) {
        // 깨진 `models.yml`은 레지스트리 오류(`config_error`)로 남는다. 수락된 레지스트리 오류와 결과는 같다.
        Ok(registry) => validate(name, &merged_ids(&registry), registry.config_error().is_some()),
        Err(_) => Err(ProfileError::registry(Some(name))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn 이름_검사는_별칭을_풀고_없으면_정렬된_목록을_보인다() {
        let known = ids(&["codex-pro", "b", "a"]);
        assert_eq!(validate("codex-sol61", &known, false).unwrap(), "codex-pro");
        assert_eq!(validate("a", &known, false).unwrap(), "a");
        let error = validate("zz\u{0007}\u{200b}x", &known, false).unwrap_err();
        assert_eq!(error.code, "unknown_model_profile");
        assert_eq!(error.message, "Unknown model profile \"zz x\". Available profiles: a, b, codex-pro. Query models.profiles.list for the complete catalog.");
        assert_eq!(error.details, json!({"requestedProfile": "zz x", "availableProfiles": ["a", "b", "codex-pro"], "discoveryQuery": DISCOVERY_QUERY}));
    }

    #[test]
    fn 레지스트리_오류가_있어도_알려진_프로필은_수락하고_없는_이름만_거절한다() {
        let known = ids(&["codex-pro", "a"]);
        assert_eq!(validate("a", &known, true).unwrap(), "a");
        assert_eq!(validate("codex-sol61", &known, true).unwrap(), "codex-pro");
        let error = validate("missing", &known, true).unwrap_err();
        assert_eq!(error.code, "model_profile_registry_error");
        assert_eq!(error.message, REGISTRY_ERROR_MESSAGE);
        assert_eq!(error.details, json!({"requestedProfile": "missing", "availableProfiles": [], "discoveryQuery": DISCOVERY_QUERY}));
        assert!(!should_reject_profile_catalog(&known, true));
        assert!(should_reject_profile_catalog(&[], true));
        assert!(!should_reject_profile_catalog(&[], false));
    }

    #[test]
    fn 내장_표는_63종이다() {
        assert_eq!(builtin_ids().len(), 63);
    }
}

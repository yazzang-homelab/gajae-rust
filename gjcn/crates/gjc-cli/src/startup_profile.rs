//! 시작 때 `--mpreset <이름>`·`--default`가 하는 일(원본 `main.ts`의 `applyStartupModelProfilesWithPolicy`와
//! `config/model-profile-activation.ts`의 `activateModelProfile`).
//!
//! - `--mpreset`: 프로필을 이름으로 찾아 쓸 수 있는지(`host_profiles::pick`: 공급자 인증·사슬 풀이) 따진다. 없는 이름은
//!   `UnknownModelProfileError`, 쓸 수 없으면 `ModelProfileCredentialError`이며 둘 다 원본에서는 시작을 막고
//!   `chalk.red("Error: <메시지>")`를 stderr에 낸 뒤 종료 코드 1이다(`exitForStartupModelProfileError`).
//! - 쓸 수 있으면 프로필의 기본 모델·thinking이 이번 세션의 모델이 되고(`--model`·`--thinking`이 명시되면 그쪽이 이긴다:
//!   `main.ts` "Explicit CLI --model/--thinking must win"), 에이전트 역할 사슬이 세션에 깔린다(`Runtime::set_profile_roles`).
//! - `--default`: 활성화에 성공하면 전역 설정에 영속한다(`persistPreparedModelProfileActivation`):
//!   `modelProfile.ownership`(버전+1, 표지 `profile`)·`modelProfile.default`·`modelRoles={}`·`task.agentModelOverrides={}`와,
//!   프로필 기본 선택자에 thinking 단계가 있으면 `defaultThinkingLevel`을 한 번에 쓴다.
//!
//! - 설정의 `modelProfile.default`는 `--mpreset`보다 먼저 같은 방식으로 켠다(`applyConfiguredProfiles`의 첫 갈래, 영속 없음, thinking은
//!   설정에 `defaultThinkingLevel`이 명시돼 있으면 그 값). 명시한 `--mpreset`·`--model`이 있으면 이 프로필의 실패(자격·낡은 이름)는 경고로
//!   넘어가고, 없으면 시작 오류다(`tolerateDefaultProfileFailure`).
//!
//! 원본과 다른 점: 온라인 프로필 카탈로그 새로고침·`ModelProfileOwnershipConflictError` 같은 동시 쓰기 충돌 검사는 하지 않는다
//! (쓰기는 `config set`과 같은 원자적 파일 교체).

use crate::host_profiles::{self, Pick, Ready};
use gjc_session::{ModelRegistry, Paths, Settings};
use serde_json::{Value, json};
use std::path::Path;

/// 원본 `chalk.red`가 아니라 호출자(`main.rs`의 `red`)가 입히도록 `Error: <메시지>`만 만든다.
fn startup_error(message: &str) -> String {
    format!("Error: {message}")
}

/// 프로필을 못 켠 이유: 없는 이름(`UnknownModelProfileError`)이거나 쓸 수 없는 프로필(`ModelProfileCredentialError`). 값은 원본 오류 메시지.
pub enum Failure {
    Unknown(String),
    Credential(String),
}

/// 프로필을 이름으로 찾아 쓸 수 있는지 따진다.
pub fn pick_or_failure(registry: &ModelRegistry, name: &str) -> Result<Ready, Failure> {
    match host_profiles::pick(registry, name, &|m, level| crate::host::meta::resolve_thinking(Some(m), level)) {
        Pick::Ready(ready) => Ok(*ready),
        Pick::Unknown(message) => Err(Failure::Unknown(message)),
        Pick::Unusable => Err(Failure::Credential(
            host_profiles::credential_message(registry, name).or_else(|| host_profiles::unresolved_default_message(registry, name)).unwrap_or_else(|| format!("Model profile \"{name}\" could not be activated with the available models.")),
        )),
    }
}

/// `--mpreset` 프로필을 고른다(없는 이름·쓸 수 없는 프로필은 시작 오류).
pub fn pick(registry: &ModelRegistry, name: &str) -> Result<Ready, String> {
    pick_or_failure(registry, name).map_err(|f| match f {
        Failure::Unknown(message) | Failure::Credential(message) => startup_error(&message),
    })
}

/// 설정의 `modelProfile.default`가 낡았을 때의 경고 글(원본 `staleDefaultProfileMessage`; 온라인 카탈로그 새로고침이 없어 꼬리 문장은 붙지 않는다).
pub fn stale_default_message(name: &str) -> String {
    format!("Configured modelProfile.default is stale: unknown model profile {}. Select a replacement in the UI. To clear it, remove modelProfile.default from the project's .gjc/config.yml or .gjc/settings.json if set there, or run gjc config reset modelProfile.default for the global setting.", Value::String(name.to_string()))
}

/// 프로필 기본 선택자의 thinking 단계를 모델이 받는 단계로 맞춘 값(`prepared.defaultThinkingLevel`).
pub fn default_level(ready: &Ready) -> Option<String> {
    ready.level.as_deref().and_then(|l| crate::host::meta::resolve_thinking(Some(&ready.model), l))
}

/// `modelProfile.ownership`의 지금 값(없으면 레거시 `modelProfile.default`에서 유도한 버전 0). 원본 `readDurableModelProfileOwnership`.
fn current_version(global: &Value) -> Result<u64, String> {
    let default = global.pointer("/modelProfile/default").and_then(Value::as_str);
    let Some(configured) = global.pointer("/modelProfile/ownership") else { return Ok(0) };
    let invalid = || "Persisted model-profile ownership state is invalid; refusing to infer an owner.".to_string();
    let obj = configured.as_object().ok_or_else(invalid)?;
    let version = obj.get("version").and_then(Value::as_u64).ok_or_else(invalid)?;
    let marker = obj.get("marker").and_then(Value::as_object).ok_or_else(invalid)?;
    if obj.get("schemaVersion").and_then(Value::as_u64) != Some(1) || obj.keys().any(|k| !["schemaVersion", "version", "marker"].contains(&k.as_str())) {
        return Err(invalid());
    }
    let owner = match marker.get("kind").and_then(Value::as_str) {
        Some("inherit" | "cleared") if marker.len() == 1 => None,
        Some("profile") if marker.len() == 2 => marker.get("profile").and_then(Value::as_str).filter(|p| !p.trim().is_empty()).map(Some).ok_or_else(invalid)?,
        _ => return Err(invalid()),
    };
    // 표지와 `modelProfile.default`가 어긋나면 주인을 추측하지 않는다(`assertLegacyDefaultMatchesOwnership`).
    if owner != default {
        return Err(invalid());
    }
    Ok(version)
}

/// `--default`: 활성화한 프로필을 전역 설정에 영속한다. 이미 같은 주인·같은 값이면 쓰지 않는다(원본 `extraPatchesAlreadyApplied`).
pub fn persist_default(paths: &Paths, cwd: &Path, ready: &Ready) -> Result<(), String> {
    let settings = Settings::load(paths, cwd);
    let global = settings.global_layer();
    let version = current_version(global).map_err(|e| startup_error(&e))?;
    let mut patches: Vec<(String, Option<Value>)> = vec![
        ("modelRoles".into(), Some(json!({}))),
        ("task.agentModelOverrides".into(), Some(json!({}))),
    ];
    // 영속하는 단계는 선택자에서 읽은 그대로의 단계다(원본 `defaultResolution.thinkingLevel`; 모델에 맞춘 값이 아니다).
    if let Some(level) = ready.level.clone().filter(|l| l != "inherit") {
        patches.push(("defaultThinkingLevel".into(), Some(json!(level))));
    }
    let same_owner = version > 0 && global.pointer("/modelProfile/ownership/marker/profile").and_then(Value::as_str) == Some(ready.id.as_str());
    let applied = patches.iter().all(|(path, value)| {
        let actual = path.split('.').try_fold(global, |node, seg| node.get(seg));
        actual == value.as_ref()
    });
    if same_owner && applied {
        return Ok(());
    }
    patches.insert(0, ("modelProfile.ownership".into(), Some(json!({"schemaVersion": 1, "version": version + 1, "marker": {"kind": "profile", "profile": ready.id}}))));
    patches.insert(1, ("modelProfile.default".into(), Some(json!(ready.id))));
    crate::subcmd::config::persist(paths, &patches)
        .map_err(|e| startup_error(&format!("Failed to persist model profile \"{}\" as the default: {e}", ready.id)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 소유권이_없으면_버전_0이고_표지와_기본값이_어긋나면_추측하지_않는다() {
        assert_eq!(current_version(&json!({})), Ok(0));
        let ok = json!({"modelProfile": {"default": "mp", "ownership": {"schemaVersion": 1, "version": 4, "marker": {"kind": "profile", "profile": "mp"}}}});
        assert_eq!(current_version(&ok), Ok(4));
        let mismatch = json!({"modelProfile": {"default": "other", "ownership": {"schemaVersion": 1, "version": 4, "marker": {"kind": "profile", "profile": "mp"}}}});
        assert!(current_version(&mismatch).unwrap_err().starts_with("Persisted model-profile ownership state is invalid"));
        let schema = json!({"modelProfile": {"ownership": {"schemaVersion": 2}}});
        assert!(current_version(&schema).is_err());
        let inherit = json!({"modelProfile": {"ownership": {"schemaVersion": 1, "version": 2, "marker": {"kind": "inherit"}}}});
        assert_eq!(current_version(&inherit), Ok(2));
    }
}

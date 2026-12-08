//! `/model` 프리셋 첫 화면을 앱에 붙이는 층(원본 `components/model-selector.ts` viewMode `presets`의 자료와
//! `controllers/selector-controller.ts` `showModelSelector`의 `onSelect` 중 `profile` 분기·`#applyModelProfile`).
//!
//! 화면 컴포넌트는 `gjc_ui::components::model_preset_landing`이고, 여기서는 프리셋 묶음(`host_profiles::landing`)·`Current:` 줄·
//! 사용자 프리셋 만들기 행의 상태(원본 `#buildCustomModelProfileSnapshot`·`#findDuplicateGeneratedProfile`)를 만들고,
//! 고른 프리셋을 세션에 켠다(원본 `activateModelProfile`).

use std::cell::RefCell;
use std::rc::Rc;

use gjc_core::Model;
use gjc_session::{ModelRegistry, Settings, custom_profiles, locale_compare};
use gjc_tui::component::ComponentRef;
use gjc_ui::components::custom_model_preset_wizard::CustomModelPresetWizard;
use gjc_ui::components::model_preset_landing::{CreateRow, PresetGroup, PresetLandingData, PresetProfile};
use gjc_ui::components::model_selector::{
    ROLES, RoleAssign, ScopedCatalogReader, model_supports_thinking_off,
};

use super::driver::App;
use super::model_picker::{format_assigned, role_selectors, role_values};
use crate::host_profiles::LandingProfile;
use crate::runtime::Runtime;

/// 원본 `PROFILE_ROLE_PREVIEW_ORDER`.
const PREVIEW_ORDER: [&str; 5] = ["default", "executor", "planner", "critic", "architect"];
/// 선택자 끝의 사고 단계(`splitSelectorThinkingSuffix`).
const LEVELS: [&str; 8] = ["inherit", "off", "minimal", "low", "medium", "high", "xhigh", "max"];

fn tag(role: &str) -> &'static str {
    ROLES.iter().find(|r| r.0 == role).map_or("", |r| r.1)
}

fn role_index(role: &str) -> Option<usize> {
    ROLES.iter().position(|r| r.0 == role)
}

/// 원본 `formatClampedModelSelector`: `provider/id:단계`의 단계를 모델이 받는 단계로 맞춘다. 맞출 수 없으면 단계를 뗀다.
fn clamped_selector(selector: &str, model: Option<&Model>) -> String {
    let Some(slash) = selector.find('/').filter(|i| *i > 0) else { return selector.to_string() };
    let (head, id) = selector.split_at(slash + 1);
    let Some((base, level)) = id.rsplit_once(':').filter(|(_, l)| LEVELS.contains(l)) else { return selector.to_string() };
    // 원본 `clampExplicitThinkingLevelForModel`: `inherit`는 그대로, `off`는 모델이 끌 수 있을 때만 유지(#7778),
    // 모델이 없으면 그대로, 단계를 받지 않는 모델은 비운다.
    let clamped = match model {
        _ if level == "inherit" => Some(level.to_string()),
        Some(m) if level == "off" => model_supports_thinking_off(&m.id).then(|| "off".to_string()),
        None if level == "off" => Some("off".to_string()),
        None => Some(level.to_string()),
        Some(m) if !gjc_ai::reasoning_endpoint_allowed(m) => None,
        Some(m) => crate::host::meta::resolve_thinking(Some(m), level),
    };
    match clamped {
        Some(level) if level != "inherit" => format!("{head}{base}:{level}"),
        _ => format!("{head}{base}"),
    }
}

/// 원본 `#renderPresetPreview`의 역할 줄들.
fn preview_lines(registry: &ModelRegistry, profile: &LandingProfile) -> Vec<String> {
    PREVIEW_ORDER
        .iter()
        .filter_map(|role| {
            let chain = profile.mapping.iter().find(|(r, _)| r == role).map(|(_, c)| c)?;
            let head = chain.first()?;
            let model = registry.resolve(head).ok().map(|(m, _)| m);
            Some(format!("{}: {}", tag(role), clamped_selector(head, model.as_ref())))
        })
        .collect()
}

/// 원본 `#formatCurrentModelSelector`: `provider/id`와 현재 사고 단계(`inherit`가 아니면 `:단계`).
fn current_selector(app: &App, rt: &Runtime) -> Option<String> {
    if !rt.has_model() {
        return None;
    }
    let base = format!("{}/{}", rt.cfg.model.provider, rt.cfg.model.id);
    Some(if app.thinking_label == "inherit" { base } else { format!("{base}:{}", app.thinking_label) })
}

/// 원본 `#resolveProfileModelSelector`: 상속 선택자(`default`·`pi/default`)는 빼고,
/// 한 번의 스냅샷 패스 안에서 공유 카탈로그(`ScopedCatalogReader`, `#7971`)를 재사용해 선택자를 푼다.
fn resolved_selectors<F: FnOnce() -> Vec<gjc_session::catalog::ListedModel>>(
    registry: &ModelRegistry,
    catalog: &mut ScopedCatalogReader<gjc_session::catalog::ListedModel, F>,
    values: &[String],
) -> Vec<String> {
    let mut out = Vec::new();
    for selector in values {
        if matches!(selector.as_str(), "default" | "pi/default") {
            continue;
        }
        // 빠른 경로: 정확한 `provider/id[:level]`가 이미 읽은 스냅샷 카탈로그에 있으면 레지스트리 전체 탐색을 생략한다.
        let (base_part, explicit_lvl) = match selector.rsplit_once(':').filter(|(_, l)| LEVELS.contains(l)) {
            Some((b, l)) => (b, Some(l)),
            None => (selector.as_str(), None),
        };
        if let Some((prov, id)) = base_part.split_once('/')
            && let Some(lm) = catalog.get().iter().find(|m| m.provider == prov && m.id == id)
        {
            let base = format!("{}/{}", lm.provider, lm.id);
            out.push(match explicit_lvl {
                Some(l) if l != "inherit" => format!("{base}:{l}"),
                _ => base,
            });
            continue;
        }
        if let Ok((model, level)) = registry.resolve(selector) {
            let base = format!("{}/{}", model.provider, model.id);
            out.push(match level {
                Some(level) => format!("{base}:{}", level.as_str()),
                None => base,
            });
        }
    }
    out
}

/// 원본 `#buildCustomModelProfileSnapshot`: (역할 → 선택자들, 필수 공급자). 역할은 원본 차례(`default` 다음 `GJC_MODEL_ASSIGNMENT_TARGET_IDS`)이고
/// 공급자는 이름 차례다(`deriveRequiredProviders`).
fn snapshot(app: &App, rt: &Runtime, registry: &ModelRegistry, settings: &Settings) -> (Vec<(String, Vec<String>)>, Vec<String>) {
    let mut catalog = ScopedCatalogReader::new(|| registry.listing());
    let mut mapping: Vec<(String, Vec<String>)> = Vec::new();
    let default = match current_selector(app, rt) {
        Some(selector) => vec![selector],
        None => resolved_selectors(registry, &mut catalog, &role_selectors(settings, "default")),
    };
    if !default.is_empty() {
        mapping.push(("default".into(), default));
    }
    for role in ROLES.iter().filter(|r| r.4).map(|r| r.0) {
        let resolved = resolved_selectors(registry, &mut catalog, &role_values(settings, rt, role));
        if !resolved.is_empty() {
            mapping.push((role.to_string(), resolved));
        }
    }
    let mut required: Vec<String> = Vec::new();
    for selector in mapping.iter().flat_map(|(_, chain)| chain) {
        if let Some(provider) = selector.find('/').filter(|i| *i > 0).map(|i| &selector[..i])
            && !required.iter().any(|p| p == provider)
        {
            required.push(provider.to_string());
        }
    }
    required.sort_by(|a, b| locale_compare(a, b));
    (mapping, required)
}

/// 원본 `#getPresetRows`의 만들기 행: 지금 배정으로 만들 수 있는가, 같은 프리셋이 이미 있는가(`sameModelSelectorRecord`·`sameStringArray`).
fn create_row(groups: &[(String, Vec<LandingProfile>)], mapping: &[(String, Vec<String>)], required: &[String]) -> CreateRow {
    if mapping.is_empty() || required.is_empty() {
        return CreateRow::Unavailable;
    }
    let mut ours = mapping.to_vec();
    ours.sort_by(|a, b| locale_compare(&a.0, &b.0));
    let same = |profile: &LandingProfile| {
        let mut theirs: Vec<(String, Vec<String>)> = profile.mapping.iter().filter(|(_, c)| !c.is_empty()).cloned().collect();
        theirs.sort_by(|a, b| locale_compare(&a.0, &b.0));
        theirs == ours && profile.required == required
    };
    match groups.iter().flat_map(|(_, list)| list).find(|p| same(p)) {
        Some(p) => CreateRow::AlreadySaved { name: p.name.clone(), display_name: p.display_name.clone() },
        None => CreateRow::Create,
    }
}

/// 프리셋 첫 화면의 자료. 내장·레지스트리·사용자 프리셋이 하나도 없으면(원본 `getModelProfiles().size === 0`) `None`이다.
pub(super) fn landing_data(app: &App, rt: &Runtime, registry: &ModelRegistry, settings: &Settings, roles: &[Option<RoleAssign>]) -> Option<PresetLandingData> {
    let groups = crate::host_profiles::landing(registry, locale_compare);
    if groups.is_empty() {
        return None;
    }
    let (mapping, required) = snapshot(app, rt, registry, settings);
    let create = create_row(&groups, &mapping, &required);
    // 원본: `session.getActiveModelProfile() ?? settings.get("modelProfile.default")`.
    let active = super::model_picker::active_profile_name(rt, settings);
    let active_display = active.as_ref().map(|name| groups.iter().flat_map(|(_, l)| l).find(|p| &p.name == name).map_or_else(|| name.clone(), |p| p.display_name.clone()));
    let current_model = rt.has_model().then(|| {
        format_assigned(registry, &RoleAssign { provider: rt.cfg.model.provider.clone(), model_id: rt.cfg.model.id.clone(), level: super::model_picker::session_level(app, rt) })
    });
    let role_lines = PREVIEW_ORDER
        .iter()
        .filter_map(|role| {
            let assigned = roles.get(role_index(role)?)?.as_ref()?;
            Some((tag(role).to_string(), format_assigned(registry, assigned)))
        })
        .collect();
    let groups: Vec<PresetGroup> = groups
        .iter()
        .map(|(id, list)| PresetGroup {
            id: id.clone(),
            profiles: list
                .iter()
                .map(|p| PresetProfile {
                    name: p.name.clone(),
                    display_name: p.display_name.clone(),
                    usable: p.usable,
                    missing: p.missing.clone(),
                    custom: p.custom,
                    preview: preview_lines(registry, p),
                })
                .collect(),
        })
        .collect();
    Some(PresetLandingData {
        groups,
        active_profile: active,
        active_display,
        current_model,
        roles: role_lines,
        create,
        image_role: role_selectors(settings, "image").into_iter().next(),
        smart_routing_label: if super::routing_panel::is_stale_now(registry, settings) { "Smart routing (stale)" } else { "Smart routing setup" }.to_string(),
        error: None,
        locale_compare,
    })
}

/// 원본 `#applyModelProfile`: 프리셋을 이 세션에 켜고(`activateModelProfile`), `setDefault`면 기본 프로필로도 적는다.
pub(super) fn apply_profile(app: &mut App, rt: &mut Runtime, name: &str, set_default: bool) -> Result<String, String> {
    let registry = super::model_picker::load_registry(app)?;
    let ready = match crate::startup_profile::pick_or_failure(&registry, name) {
        Ok(ready) => ready,
        Err(crate::startup_profile::Failure::Unknown(message) | crate::startup_profile::Failure::Credential(message)) => return Err(message),
    };
    if set_default {
        crate::startup_profile::persist_default(&app.paths, &app.cwd, &ready)?;
    }
    // 원본 `commitPreparedProfileModelSelection`: 사고 단계는 선택자의 단계 → 모델 기본 → 이전 단계 차례로 정해 모델에 맞춘다.
    let wanted = ready.level.clone().or_else(|| ready.model.thinking.as_ref().and_then(|t| t.default_level.clone())).unwrap_or_else(|| app.thinking_level.clone());
    let level = crate::host::meta::resolve_thinking(Some(&ready.model), &wanted);
    let key = registry.api_key(&ready.model);
    let label = registry_display(&registry, &ready.id);
    if let Some(Err(e)) = rt.activate_profile(ready.model, &ready.chain, ready.id, level, ready.roles, key) {
        return Err(super::ownership_ui::session_error_message(&e));
    }
    super::pickers::sync_status(app, rt);
    Ok(if set_default { format!("Default model profile: {label}") } else { format!("Model profile: {label}") })
}

/// 원본 `formatModelProfileDisplayLabel(getModelProfile(name) ?? {name})`.
fn registry_display(registry: &ModelRegistry, name: &str) -> String {
    profile_entry(registry, name).map_or_else(|| name.to_string(), |p| p.label)
}

fn profile_entry(registry: &ModelRegistry, name: &str) -> Option<LandingProfile> {
    crate::host_profiles::landing(registry, locale_compare).into_iter().flat_map(|(_, l)| l).find(|p| p.name == name)
}

/// (표시 이름, 같은 이름의 내장·레지스트리 프리셋이 있는가). 레지스트리를 읽지 못하면 이름 그대로다.
fn profile_info(app: &App, name: &str) -> (String, bool) {
    match super::model_picker::load_registry(app) {
        Ok(registry) => match profile_entry(&registry, name) {
            Some(p) => (p.label, !p.custom),
            None => (name.to_string(), false),
        },
        Err(_) => (name.to_string(), false),
    }
}

/// 스냅샷을 원본 `ModelProfileConfig` 모양으로: 선택자가 하나면 문자열, 여럿이면 배열(`#resolveProfileModelSelector`).
fn profile_definition(name: &str, mapping: &[(String, Vec<String>)], required: &[String]) -> serde_json::Value {
    let mut model_mapping = serde_json::Map::new();
    for (role, chain) in mapping {
        let value = if chain.len() == 1 { serde_json::json!(chain[0]) } else { serde_json::json!(chain) };
        model_mapping.insert(role.clone(), value);
    }
    serde_json::json!({ "required_providers": required, "display_name": name, "model_mapping": model_mapping })
}

/// 원본 `showCustomModelPresetWizard`: 지금 배정을 보여 주고 id를 받아 `models.yml`에 저장한다(`saveCustomModelProfile`). 저장이 실패하면
/// 마법사에 오류를 띄우고 다시 기다린다. 레지스트리는 `/model`을 열 때마다 새로 읽으므로 따로 고칠 것이 없다.
pub(super) async fn create(app: &mut App, rt: &mut Runtime) {
    let registry = match super::model_picker::load_registry(app) {
        Ok(r) => r,
        Err(e) => {
            app.shared.chat.borrow_mut().show_error(&e);
            return;
        }
    };
    let settings = Settings::load(&app.paths, &app.cwd);
    let (mapping, required) = snapshot(app, rt, &registry, &settings);
    let slot: Rc<RefCell<Option<Option<String>>>> = Rc::new(RefCell::new(None));
    let (submitted, cancelled) = (slot.clone(), slot.clone());
    let wizard = Rc::new(RefCell::new(CustomModelPresetWizard::new(
        mapping.clone(),
        required.clone(),
        Box::new(move |name| *submitted.borrow_mut() = Some(Some(name))),
        Box::new(move || *cancelled.borrow_mut() = Some(None)),
    )));
    let comp: ComponentRef = wizard.clone();
    app.open_selector(comp.clone(), comp, Box::new(|_, _| {}));
    while let Some(Some(name)) = app.wait_slot(&slot).await {
        match custom_profiles::save(&app.paths, &name, &profile_definition(&name, &mapping, &required)) {
            Ok((saved, display)) => {
                app.close_selector();
                let label = crate::host_profiles::display_label(&saved, display.as_deref());
                app.shared.chat.borrow_mut().show_status(&format!("Custom model preset created: {label}"));
                app.dirty.set(true);
                return;
            }
            Err(e) => {
                wizard.borrow_mut().set_submit_error(&format!("Preset creation failed: {e}"));
                app.dirty.set(true);
            }
        }
    }
    app.close_selector();
    app.dirty.set(true);
}

/// 원본 `#renameCustomModelPreset`: 지금 표시 이름을 채운 한 줄 입력으로 새 표시 이름을 받는다(`renameCustomModelProfile`).
pub(super) async fn rename(app: &mut App, name: &str) {
    let (current, bundled) = profile_info(app, name);
    let Some(input) = app.hook_input(&format!("Rename custom model preset: {current}"), Some(&current)).await else {
        app.shared.chat.borrow_mut().show_status("Preset rename cancelled.");
        return;
    };
    match custom_profiles::rename(&app.paths, name, &input, bundled) {
        Ok(display) => {
            let label = crate::host_profiles::display_label(name.trim(), Some(&display));
            app.shared.chat.borrow_mut().show_status(&format!("Custom model preset renamed: {label}"));
        }
        Err(e) => app.shared.chat.borrow_mut().show_error(&format!("Preset rename failed: {e}")),
    }
}

/// 원본 `readDurableModelProfileOwnershipFromRaw`: 전역 설정에 적힌 소유 프로필(`modelProfile.ownership`이 없으면 `modelProfile.default`).
fn durable_owner(app: &App) -> Option<String> {
    let text = std::fs::read_to_string(app.paths.config_yml()).ok()?;
    let root: serde_json::Value = serde_yaml_ng::from_str(&text).ok()?;
    let section = root.get("modelProfile")?;
    if let Some(ownership) = section.get("ownership") {
        let marker = ownership.get("marker")?;
        return (marker.get("kind")?.as_str()? == "profile").then(|| marker.get("profile")?.as_str().map(str::to_string)).flatten();
    }
    section.get("default")?.as_str().filter(|p| !p.trim().is_empty()).map(str::to_string)
}

/// 원본 `#deleteCustomModelPreset`: 확인을 받고, 이 세션에 켜져 있거나 설정이 소유한 프리셋이면 거절한다
/// (`ModelProfileReplacementRequiredError`). 아니면 `models.yml`에서 지운다(`deleteCustomModelProfile`).
pub(super) async fn delete(app: &mut App, rt: &Runtime, name: &str) {
    let (label, bundled) = profile_info(app, name);
    let confirmed = app
        .hook_confirm(
            &format!("Delete custom model preset: {label}"),
            "Saved sessions keep references to deleted presets and will fail closed until an explicit replacement is selected.",
        )
        .await;
    if !confirmed {
        app.shared.chat.borrow_mut().show_status("Preset delete cancelled.");
        return;
    }
    let trimmed = name.trim();
    let active = rt.active_profile().is_some_and(|p| p.name == name) || durable_owner(app).as_deref() == Some(trimmed);
    let result = if active {
        Err(format!("Choose a replacement profile before deleting the active profile \"{name}\"."))
    } else {
        custom_profiles::delete(&app.paths, name, bundled).map(|_| ())
    };
    match result {
        Ok(()) => app.shared.chat.borrow_mut().show_status(&format!("Custom model preset deleted: {label}")),
        Err(e) => app.shared.chat.borrow_mut().show_error(&format!("Preset delete failed: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 단계는_모델이_받는_단계로_맞추고_못_받으면_뗀다() {
        assert_eq!(clamped_selector("a/b", None), "a/b");
        assert_eq!(clamped_selector("bare:high", None), "bare:high");
        assert_eq!(clamped_selector("a/b:high", None), "a/b:high");
        assert_eq!(clamped_selector("a/b:off", None), "a/b:off");
        let plain = Model { id: "b".into(), provider: "a".into(), ..crate::runtime::unselected_model() };
        assert_eq!(clamped_selector("a/b:high", Some(&plain)), "a/b");
        let mut fable = crate::runtime::unselected_model();
        fable.provider = "anthropic".into();
        fable.api = gjc_core::Api::AnthropicMessages;
        fable.id = "claude-fable-5-2".into();
        fable.reasoning = true;
        fable.thinking = Some(gjc_core::ThinkingConfig {
            levels: vec!["low".into(), "medium".into(), "high".into()],
            default_level: Some("high".into()),
            mode: Some("adaptive".into()),
        });
        assert_ne!(clamped_selector("anthropic/claude-fable-5-2:off", Some(&fable)), "anthropic/claude-fable-5-2:off");
    }
}

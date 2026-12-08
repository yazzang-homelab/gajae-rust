//! 설정 원문 마이그레이션(원본 `Settings#migrateRawSettings`). 전역 config.yml과 병합한 프로젝트 레이어가 모두 거친다.
//! `configSchemaVersion`이 현재(2) 이상이면 손대지 않고, 낮거나 없으면 단계별로 옮긴 뒤 버전을 적는다.

use serde_json::{Map, Value, json};
use std::path::Path;

/// 원본 `CONFIG_SCHEMA_VERSION`.
pub const CONFIG_SCHEMA_VERSION: i64 = 2;

fn is_plain_object(v: &Value) -> bool {
    v.is_object()
}

/// JS `String.prototype.trim` 공백 집합.
fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'))
}

pub fn normalize_config_schema_version(v: Option<&Value>) -> Option<i64> {
    match v {
        None => None,
        Some(Value::Number(n)) => match n.as_f64() {
            Some(f) if f.is_finite() => Some(f.floor().max(0.0) as i64),
            _ => Some(0),
        },
        Some(_) => Some(0),
    }
}

fn normalize_session_directory_migration(raw: &mut Value) {
    if let Some(session) = raw.get_mut("session").and_then(Value::as_object_mut)
        && !matches!(session.get("directoryMigration").and_then(Value::as_str), Some("copy-retain" | "disabled"))
    {
        session.shift_remove("directoryMigration");
    }
}

/// 원본 `isThemeJsonLight`(상대 휘도 > 0.5). 내장 테마 7종은 모두 어두운 쪽이다(`isLightTheme` 실측).
fn custom_theme_is_light(agent_dir: &Path, name: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(agent_dir.join("themes").join(format!("{name}.json"))) else { return false };
    let Ok(theme) = serde_json::from_str::<Value>(&text) else { return false };
    let vars = theme.get("vars").and_then(Value::as_object);
    let mut value = match theme.get("colors").and_then(|c| c.get("userMessageBg")) {
        Some(v) => v.clone(),
        None => return false,
    };
    let mut visited = std::collections::HashSet::new();
    loop {
        let Some(s) = value.as_str().map(str::to_string) else { return false };
        if s.is_empty() || s.starts_with('#') {
            value = Value::String(s);
            break;
        }
        if !visited.insert(s.clone()) {
            return false;
        }
        match vars.and_then(|v| v.get(&s)) {
            Some(next) => value = next.clone(),
            None => return false,
        }
    }
    let Some(hex) = value.as_str().filter(|h| h.starts_with('#') && h.len() == 7) else { return false };
    let channel = |range: std::ops::Range<usize>| u8::from_str_radix(&hex[range], 16).map(|c| f64::from(c) / 255.0).unwrap_or(f64::NAN);
    let luminance = 0.2126 * channel(1..3) + 0.7152 * channel(3..5) + 0.0722 * channel(5..7);
    luminance > 0.5
}

const BUILTIN_THEMES: [&str; 7] = ["blue-crab", "claude-code", "codex", "gruvbox-dark", "opencode", "ouroboros", "red-claw"];

fn theme_slot(agent_dir: &Path, name: &str) -> &'static str {
    if BUILTIN_THEMES.contains(&name) {
        return "dark";
    }
    if custom_theme_is_light(agent_dir, name) { "light" } else { "dark" }
}

fn migrate_legacy_theme_name(agent_dir: &Path, name: &str) -> String {
    let has_custom = agent_dir.join("themes").join(format!("{name}.json")).exists();
    match name {
        "dark" if !has_custom => "red-claw".into(),
        "light" if !has_custom => "blue-crab".into(),
        _ => name.to_string(),
    }
}

/// 원본 `#migrateRawSettingsV0ToV1`.
fn migrate_v0_to_v1(raw: &mut Value, agent_dir: &Path) {
    normalize_session_directory_migration(raw);
    let Some(map) = raw.as_object_mut() else { return };
    if map.contains_key("queueMode") && !map.contains_key("steeringMode") {
        let v = map.shift_remove("queueMode").unwrap_or(Value::Null);
        map.insert("steeringMode".into(), v);
    }
    if let Some(ask) = map.get_mut("ask").and_then(Value::as_object_mut)
        && let Some(old) = ask.get("timeout").and_then(Value::as_f64)
        && old > 1000.0
    {
        ask.insert("timeout".into(), Value::from((old / 1000.0).round() as i64));
    }
    match map.get("theme").cloned() {
        Some(Value::String(old)) => {
            let migrated = migrate_legacy_theme_name(agent_dir, &old);
            let slot = if old == "dark" && migrated == "red-claw" {
                "dark"
            } else if old == "light" && migrated == "blue-crab" {
                "light"
            } else {
                theme_slot(agent_dir, &migrated)
            };
            map.insert("theme".into(), json!({ slot: migrated }));
        }
        Some(Value::Object(_)) => {
            if let Some(theme) = map.get_mut("theme").and_then(Value::as_object_mut) {
                for key in ["dark", "light"] {
                    if let Some(name) = theme.get(key).and_then(Value::as_str).map(str::to_string) {
                        theme.insert(key.into(), Value::String(migrate_legacy_theme_name(agent_dir, &name)));
                    }
                }
            }
        }
        _ => {}
    }
    if let Some(task) = map.get_mut("task").and_then(Value::as_object_mut) {
        if let Some(isolation) = task.get_mut("isolation").and_then(Value::as_object_mut) {
            if isolation.contains_key("enabled") {
                if let Some(enabled) = isolation.get("enabled").and_then(Value::as_bool) {
                    isolation.insert("mode".into(), Value::String(if enabled { "auto" } else { "none" }.into()));
                }
                isolation.shift_remove("enabled");
            }
            if let Some(mode) = isolation.get("mode").and_then(Value::as_str) {
                let mapped = match mode {
                    "worktree" => Some("rcopy"),
                    "fuse-overlay" => Some("overlayfs"),
                    "fuse-projfs" => Some("projfs"),
                    _ => None,
                };
                if let Some(m) = mapped {
                    isolation.insert("mode".into(), Value::String(m.into()));
                }
            }
        }
        // Drop malformed (non-object) task.isolation before merging so it doesn't mask the global value (#8034).
        if task.contains_key("isolation") && !task.get("isolation").is_some_and(is_plain_object) {
            task.shift_remove("isolation");
        }
    }
    // edit.mode: removed "atom" variant is now "replace" (#8103).
    if let Some(edit) = map.get_mut("edit").and_then(Value::as_object_mut) {
        if edit.get("mode").and_then(Value::as_str) == Some("atom") {
            edit.insert("mode".into(), Value::String("replace".into()));
        }
        if let Some(variants) = edit.get_mut("modelVariants").and_then(Value::as_object_mut) {
            for v in variants.values_mut() {
                if v.as_str() == Some("atom") {
                    *v = Value::String("replace".into());
                }
            }
        }
    }
    if map.get("edit.mode").and_then(Value::as_str) == Some("atom") {
        map.insert("edit.mode".into(), Value::String("replace".into()));
    }
    if let Some(status) = map.get_mut("statusLine").and_then(Value::as_object_mut) {
        for key in ["leftSegments", "rightSegments"] {
            if let Some(Value::Array(segments)) = status.get_mut(key) {
                for seg in segments.iter_mut() {
                    if seg.as_str() == Some("plan_mode") {
                        *seg = Value::String("mode".into());
                    }
                }
            }
        }
        if let Some(options) = status.get_mut("segmentOptions").and_then(Value::as_object_mut)
            && options.contains_key("plan_mode")
            && !options.contains_key("mode")
        {
            let v = options.shift_remove("plan_mode").unwrap_or(Value::Null);
            options.insert("mode".into(), v);
        }
    }
    let memory_backend_set = map.get("memory").and_then(Value::as_object).is_some_and(|m| m.get("backend").is_some_and(Value::is_string));
    if !memory_backend_set
        && let Some(enabled) = map.get("memories").and_then(Value::as_object).and_then(|m| m.get("enabled")).and_then(Value::as_bool)
    {
        let next = Value::String(if enabled { "local" } else { "off" }.into());
        match map.get_mut("memory").and_then(Value::as_object_mut) {
            Some(memory) => {
                memory.insert("backend".into(), next);
            }
            None => {
                map.insert("memory".into(), json!({"backend": next}));
            }
        }
    }
    if let Some(hindsight) = map.get_mut("hindsight").and_then(Value::as_object_mut) {
        if hindsight.contains_key("dynamicBankId") {
            if !hindsight.contains_key("scoping") && hindsight.get("dynamicBankId") == Some(&Value::Bool(true)) {
                hindsight.insert("scoping".into(), Value::String("per-project".into()));
            }
            hindsight.shift_remove("dynamicBankId");
        }
        if hindsight.contains_key("agentName") {
            let agent = hindsight.get("agentName").and_then(Value::as_str).map(str::to_string);
            if !hindsight.contains_key("bankId")
                && let Some(a) = agent.filter(|a| !js_trim(a).is_empty() && a != "gjc")
            {
                hindsight.insert("bankId".into(), Value::String(a));
            }
            hindsight.shift_remove("agentName");
        }
    }
    let image = map.get("providers").and_then(Value::as_object).and_then(|p| p.get("image")).and_then(Value::as_str).map(str::to_string);
    if let Some(image_provider) = image
        && image_provider != "custom"
    {
        let image_model = map.get("providers").and_then(|p| p.get("imageModel")).and_then(Value::as_str).map(str::to_string);
        if image_provider != "auto" {
            let has_image_role = map.get("modelRoles").and_then(Value::as_object).and_then(|r| r.get("image")).is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false)) && v.as_str() != Some(""));
            if !has_image_role {
                let selector = match image_model.as_deref() {
                    Some(m) if !m.is_empty() => format!("{image_provider}/{m}"),
                    _ => image_provider.clone(),
                };
                if !map.get("modelRoles").is_some_and(is_plain_object) {
                    map.insert("modelRoles".into(), Value::Object(Map::new()));
                }
                if let Some(roles) = map.get_mut("modelRoles").and_then(Value::as_object_mut) {
                    roles.insert("image".into(), Value::String(selector));
                }
            }
        }
        if let Some(providers) = map.get_mut("providers").and_then(Value::as_object_mut) {
            for key in ["image", "imageModel", "imageCustomUrl", "imageCustomKey", "imageCustomKeyEnv"] {
                providers.shift_remove(key);
            }
        }
    }
}

/// 원본 `#migrateRawSettings`. 반환 값은 마이그레이션이 일어났는가가 아니라 최종 `raw`다(제자리 변경).
pub fn migrate_raw(raw: &mut Value, agent_dir: &Path) {
    let configured = normalize_config_schema_version(raw.get("configSchemaVersion"));
    if configured == Some(CONFIG_SCHEMA_VERSION) || configured.is_some_and(|v| v > CONFIG_SCHEMA_VERSION) {
        return;
    }
    let from = configured.unwrap_or(0);
    if from < 1 {
        migrate_v0_to_v1(raw, agent_dir);
    }
    if from < 2
        && let Some(map) = raw.as_object_mut()
        && map.contains_key("interruptMode")
    {
        if !map.contains_key("toolInterruptPolicy") {
            match map.get("interruptMode").and_then(Value::as_str) {
                Some("wait") => {
                    map.insert("toolInterruptPolicy".into(), Value::String("finish_tools".into()));
                }
                Some("immediate") => {
                    map.insert("toolInterruptPolicy".into(), Value::String("abort_tools".into()));
                }
                _ => {}
            }
        }
        map.shift_remove("interruptMode");
    }
    if let Some(map) = raw.as_object_mut() {
        map.insert("configSchemaVersion".into(), Value::from(CONFIG_SCHEMA_VERSION));
    }
}

/// Coercion diagnostic produced when reconciling retired settings on load (#8103).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsCoercion {
    pub path: String,
    pub detail: String,
}

/// Always-on reconciliation pass run on every load (including `configSchemaVersion >= 2`):
/// - `edit.mode: "hashline"` -> `"auto"`
/// - `edit.modelVariants.<key>: "hashline"` -> `"replace"`
/// - drops retired `readHashLines` and `edit.hashlineAutoDropPureInsertDuplicates`
pub fn reconcile_removed_settings(raw: &mut Value) -> Vec<SettingsCoercion> {
    let mut issues = Vec::new();
    let Some(map) = raw.as_object_mut() else {
        return issues;
    };
    if map.shift_remove("readHashLines").is_some() {
        issues.push(SettingsCoercion {
            path: "readHashLines".into(),
            detail: "Retired setting 'readHashLines' removed.".into(),
        });
    }
    if map.get("edit.mode").and_then(Value::as_str) == Some("hashline") {
        map.insert("edit.mode".into(), Value::String("auto".into()));
        issues.push(SettingsCoercion {
            path: "edit.mode".into(),
            detail: "Retired edit mode 'hashline' mapped to 'auto' (routed by model family).".into(),
        });
    }
    if let Some(edit) = map.get_mut("edit").and_then(Value::as_object_mut) {
        if edit.get("mode").and_then(Value::as_str) == Some("hashline") {
            edit.insert("mode".into(), Value::String("auto".into()));
            issues.push(SettingsCoercion {
                path: "edit.mode".into(),
                detail: "Retired edit mode 'hashline' mapped to 'auto' (routed by model family).".into(),
            });
        }
        if edit.shift_remove("hashlineAutoDropPureInsertDuplicates").is_some() {
            issues.push(SettingsCoercion {
                path: "edit.hashlineAutoDropPureInsertDuplicates".into(),
                detail: "Retired setting 'edit.hashlineAutoDropPureInsertDuplicates' removed.".into(),
            });
        }
        if let Some(variants) = edit.get_mut("modelVariants").and_then(Value::as_object_mut) {
            for (key, val) in variants.iter_mut() {
                if val.as_str() == Some("hashline") {
                    *val = Value::String("replace".into());
                    issues.push(SettingsCoercion {
                        path: format!("edit.modelVariants.{key}"),
                        detail: "Retired edit mode 'hashline' mapped to 'replace'.".into(),
                    });
                }
            }
        }
    }
    issues
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrate_v0_maps_atom_to_replace_and_drops_malformed_task_isolation() {
        let dir = tempfile::tempdir().unwrap();
        let mut raw = json!({
            "edit": { "mode": "atom", "modelVariants": { "claude*": "atom" } },
            "task": { "isolation": "bad-string" }
        });
        migrate_raw(&mut raw, dir.path());
        assert_eq!(raw["configSchemaVersion"], CONFIG_SCHEMA_VERSION);
        assert_eq!(raw["edit"]["mode"], "replace");
        assert_eq!(raw["edit"]["modelVariants"]["claude*"], "replace");
        assert!(raw["task"].get("isolation").is_none());
    }

    #[test]
    fn reconcile_removed_settings_maps_hashline_even_at_schema_v2() {
        let mut raw = json!({
            "configSchemaVersion": 2,
            "readHashLines": true,
            "edit": {
                "mode": "hashline",
                "hashlineAutoDropPureInsertDuplicates": true,
                "modelVariants": { "glm*": "hashline", "gpt*": "apply_patch" }
            }
        });
        let issues = reconcile_removed_settings(&mut raw);
        assert_eq!(raw["edit"]["mode"], "auto");
        assert_eq!(raw["edit"]["modelVariants"]["glm*"], "replace");
        assert_eq!(raw["edit"]["modelVariants"]["gpt*"], "apply_patch");
        assert!(raw.get("readHashLines").is_none());
        assert!(raw["edit"].get("hashlineAutoDropPureInsertDuplicates").is_none());
        assert!(issues.iter().any(|i| i.path == "edit.mode" && i.detail.contains("mapped to 'auto'")));
        assert!(issues.iter().any(|i| i.path == "edit.modelVariants.glm*" && i.detail.contains("mapped to 'replace'")));
    }
}


//! 호스트 제어 `config.patch`의 검증(원본 `config/settings-schema.ts` `validateSettingPatch` 4522, `sdk/host/session-runtime.ts` `patchConfig` 5057).
//!
//! 스키마 표 `data/settings-schema.json`은 원본 `SETTINGS_SCHEMA`에서 `parity/gen_settings_schema.ts`로 뽑는다(경로 420개: 종류·열거값·숫자 범위·
//! 배열 원소 열거·레코드 값 종류). 숫자 검증식은 추출한 범위가 원본 함수와 같은지 그 스크립트가 표본으로 확인한다.
//!
//! 따르지 않는 것: `auth.credentialPins`·`auth.credentialPreferences`는 키 이름이 비밀 키 검사(`credential`)에 먼저 걸려 거절되므로
//! 레코드 값 검사(`credential-selector`·`credential-preference-list`)에 닿지 않는다. `modelProfile.ownership`은 원본이 따로 거절한다.

use regex::Regex;
use serde_json::{Map, Value};
use std::sync::LazyLock;

static SCHEMA: LazyLock<Map<String, Value>> = LazyLock::new(|| serde_json::from_str(include_str!("../data/settings-schema.json")).expect("설정 스키마 표"));
/// 원본 `AUTOROUTING_SELECTOR_PATTERN`(`\x00-\x1F\x7F-\x9F\u2028\u2029`는 공백류와 함께 막는다).
static SELECTOR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[^/\s*?\[\x00-\x1F\x7F-\x{9F}\x{2028}\x{2029}]+/[^\s*?\[\x00-\x1F\x7F-\x{9F}\x{2028}\x{2029}]+(?::(?:minimal|low|medium|high|xhigh))?$").expect("정규식")
});
static FINGERPRINT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-f]{64}$").expect("정규식"));

const SELECTOR_DESCRIPTION: &str = "provider/modelId with an optional valid thinking suffix (:minimal|low|medium|high|xhigh), no globs, no bare model ids, no pi/<role> role aliases.";
const NOTIFICATION_BINDING: [&str; 7] = [
    "notifications.telegram.chatId", "notifications.discord.applicationId", "notifications.discord.guildId", "notifications.discord.parentChannelId",
    "notifications.slack.workspaceId", "notifications.slack.channelId", "notifications.slack.authorizedUserId",
];

/// 원본 `containsSecretConfigKey`: 키 이름이 비밀처럼 생긴 것이 (중첩 포함) 하나라도 있는가.
pub(super) fn contains_secret_key(value: &Value) -> bool {
    gjc_sdk::protocol::contains_secret_config_key(value)
}

fn is_record(value: &Value) -> bool {
    value.is_object()
}

/// 원본 `isValidAutoroutingSelector`.
pub(crate) fn valid_selector(value: &Value) -> bool {
    let Some(s) = value.as_str() else { return false };
    // JS `length`는 UTF-16 코드 유닛 수다.
    if s.is_empty() || s.trim() != s || s.encode_utf16().count() > 256 || s.contains(['*', '?', '[']) || !SELECTOR.is_match(s) {
        return false;
    }
    s.find('/').is_some_and(|at| at > 0 && !s[..at].eq_ignore_ascii_case("pi"))
}

fn selector_issue(path: String) -> (String, String) {
    (path, format!("Expected {SELECTOR_DESCRIPTION}"))
}

/// 원본 `validateSelectorValue`: 정한 모양의 이슈 `(경로, 상세)`를 모은다.
fn selector_value(path: &str, value: &Value, issues: &mut Vec<(String, String)>) {
    let list: Option<Vec<&Value>> = match value {
        Value::String(_) => Some(vec![value]),
        Value::Array(items) => Some(items.iter().collect()),
        _ => None,
    };
    let Some(list) = list.filter(|l| !l.is_empty() && l.iter().all(|s| s.is_string())) else {
        issues.push((path.to_string(), "Expected a non-empty selector string or array of selector strings.".into()));
        return;
    };
    for (index, selector) in list.iter().enumerate() {
        if !valid_selector(selector) {
            issues.push(selector_issue(if value.is_array() { format!("{path}.{index}") } else { path.to_string() }));
        }
    }
}

/// 원본 `validateAutoroutingSetup`가 이슈 없이 끝나는가(경로는 쓰지 않는다).
pub(crate) fn setup_valid(value: &Value) -> bool {
    let Some(map) = value.as_object() else { return false };
    if map.keys().any(|k| !matches!(k.as_str(), "schema" | "providers" | "models")) || map.get("schema") != Some(&Value::from(1)) {
        return false;
    }
    let Some(providers) = map.get("providers").and_then(Value::as_array).filter(|p| !p.is_empty()) else { return false };
    let mut seen = std::collections::HashSet::new();
    for provider in providers {
        match provider.as_str() {
            Some(p) if !p.is_empty() && p.trim() == p && seen.insert(p) => {}
            _ => return false,
        }
    }
    match map.get("models") {
        None => true,
        Some(Value::Array(models)) => models.iter().all(valid_selector),
        Some(_) => false,
    }
}

/// 원본 `validateAutoroutingProvenance`가 이슈 없이 끝나는가.
pub(crate) fn provenance_valid(value: &Value) -> bool {
    let Some(map) = value.as_object() else { return false };
    if map.keys().any(|k| !matches!(k.as_str(), "schema" | "source" | "declarationFingerprint" | "tiersFingerprint")) || map.get("schema") != Some(&Value::from(1)) {
        return false;
    }
    let fingerprint = |v: Option<&Value>| v.and_then(Value::as_str).is_some_and(|s| FINGERPRINT.is_match(s));
    let Some(source) = map.get("source").and_then(Value::as_object) else { return false };
    if source.keys().any(|k| !matches!(k.as_str(), "catalogFingerprint" | "mapFingerprint" | "generatorVersion")) {
        return false;
    }
    let version_ok = source.get("generatorVersion").and_then(Value::as_f64).is_some_and(|n| n.fract() == 0.0 && (1.0..=9_007_199_254_740_991.0).contains(&n));
    fingerprint(source.get("catalogFingerprint")) && fingerprint(source.get("mapFingerprint")) && version_ok && fingerprint(map.get("declarationFingerprint")) && fingerprint(map.get("tiersFingerprint"))
}

/// 원본 `validRecordValue`(레코드 값 종류 하나).
fn record_value(kind: &str, values: Option<&Vec<Value>>, value: &Value) -> bool {
    match kind {
        "model-selector-value" => value.is_string() || value.as_array().is_some_and(|a| a.iter().all(Value::is_string)),
        _ => value.as_str().is_some_and(|s| values.is_some_and(|v| v.iter().any(|x| x.as_str() == Some(s)))),
    }
}

fn number_ok(def: &Map<String, Value>, value: &Value) -> bool {
    let Some(n) = value.as_f64().filter(|n| n.is_finite()) else { return false };
    let Some(range) = def.get("n").and_then(Value::as_object) else { return true };
    let bound = |key: &str| range.get(key).and_then(Value::as_f64);
    (range.get("int") != Some(&Value::Bool(true)) || n.fract() == 0.0)
        && bound("min").is_none_or(|m| n >= m)
        && bound("gt").is_none_or(|m| n > m)
        && bound("max").is_none_or(|m| n <= m)
}

/// 원본 `validSettingValue`.
fn setting_value_ok(def: &Map<String, Value>, value: &Value) -> bool {
    let kind = def.get("t").and_then(Value::as_str).unwrap_or("");
    match kind {
        "boolean" => value.is_boolean(),
        "string" => value.is_string(),
        "number" => number_ok(def, value),
        "enum" => value.as_str().is_some_and(|s| def.get("v").and_then(Value::as_array).is_some_and(|v| v.iter().any(|x| x.as_str() == Some(s)))),
        "array" => value.as_array().is_some_and(|items| match def.get("ie").and_then(Value::as_array) {
            Some(allowed) => items.iter().all(|i| i.as_str().is_some_and(|s| allowed.iter().any(|a| a.as_str() == Some(s)))),
            None => true,
        }),
        "record" | "constrained-record" => is_record(value),
        _ => false,
    }
}

/// 원본 `validateSettingPatch`: 패치 전체를 훑어 거절 사유 `(경로, 상세)`를 모은다. 비면 통과다.
pub(crate) fn patch_issues(patch: &Map<String, Value>) -> Vec<(String, String)> {
    let mut issues: Vec<(String, String)> = Vec::new();
    for (path, value) in patch {
        let mut push = |detail: &str| issues.push((path.clone(), detail.to_string()));
        if path == "modelProfile.default" {
            push("Model-profile defaults must be changed through profile selection, not config.patch.");
            continue;
        }
        if path == "modelProfile.ownership" {
            push("The versioned model-profile ownership record is internal and cannot be patched generically.");
            continue;
        }
        if NOTIFICATION_BINDING.contains(&path.as_str()) {
            push("Notification binding fields cannot be changed through config.patch.");
            continue;
        }
        if path == "session.ownership" || path.starts_with("session.ownership.") {
            push("Session ownership settings require direct operator consent and cannot be changed through config.patch.");
            continue;
        }
        if path == "edit.hashlineAutoDropPureInsertDuplicates" || path == "readHashLines" {
            push("Setting is not recognized by this version.");
            continue;
        }
        if path == "edit.mode" && value.as_str() == Some("hashline") {
            push("Expected enum.");
            continue;
        }
        let Some(def) = SCHEMA.get(path).and_then(Value::as_object) else {
            // 레코드 설정의 하위 경로(`modelRoles.default`)는 그 레코드의 값 검사로 본다.
            let parent = SCHEMA.keys().find(|known| *known != path && path.starts_with(&format!("{known}.")));
            let Some(parent) = parent else {
                push("Setting is not recognized by this version.");
                continue;
            };
            let parent_def = SCHEMA[parent].as_object().expect("스키마 항목");
            let Some(kind) = parent_def.get("t").and_then(Value::as_str).filter(|t| *t == "record").and_then(|_| parent_def.get("vs")).and_then(Value::as_str) else {
                push("Setting is not a valid record sub-path.");
                continue;
            };
            if !record_value(kind, parent_def.get("vv").and_then(Value::as_array), value) {
                push(&format!("Expected {kind}."));
            }
            continue;
        };
        let kind = def.get("t").and_then(Value::as_str).unwrap_or("");
        let optional_object_ok = |valid: fn(&Value) -> bool| is_record(value) && valid(value);
        let ok = match (kind, path.as_str()) {
            ("optional-object", "task.autorouting.setup") => optional_object_ok(setup_valid),
            ("optional-object", "task.autorouting.provenance") => optional_object_ok(provenance_valid),
            ("optional-object", _) => is_record(value),
            _ => setting_value_ok(def, value),
        };
        if !ok {
            let allowed = def.get("ie").and_then(Value::as_array);
            let detail = match (kind, value.is_array(), allowed) {
                ("array", true, Some(allowed)) => format!("Expected array items to be one of: {}.", allowed.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")),
                ("array", true, None) => "Expected array items to be strings.".to_string(),
                _ => format!("Expected {kind}."),
            };
            issues.push((path.clone(), detail));
            continue;
        }
        if kind == "constrained-record" && path == "task.autorouting.tiers" {
            let tiers = value.as_object().expect("레코드");
            let mut nested = Vec::new();
            for (key, selector) in tiers {
                if matches!(key.as_str(), "fast" | "balanced" | "strong") {
                    selector_value(&format!("tiers.{key}"), selector, &mut nested);
                } else {
                    nested.push((format!("tiers.{key}"), "Unknown tier key; expected fast, balanced, or strong.".to_string()));
                }
            }
            for (inner, detail) in nested {
                let rest = inner.strip_prefix("tiers.").unwrap_or(&inner);
                issues.push((if rest.is_empty() { path.clone() } else { format!("{path}.{rest}") }, detail));
            }
            continue;
        }
        if kind == "record"
            && let Some(vs) = def.get("vs").and_then(Value::as_str)
        {
            for (key, entry) in value.as_object().into_iter().flatten() {
                if !record_value(vs, def.get("vv").and_then(Value::as_array), entry) {
                    issues.push((format!("{path}.{key}"), format!("Expected {vs}.")));
                }
            }
        }
    }
    issues
}

/// 이슈 목록을 원본 오류 문구(`config.patch rejects invalid settings: a (b); c (d)`)로 잇는다.
pub(super) fn issues_message(issues: &[(String, String)]) -> String {
    format!("config.patch rejects invalid settings: {}", issues.iter().map(|(p, d)| format!("{p} ({d})")).collect::<Vec<_>>().join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn issues(patch: Value) -> Vec<(String, String)> {
        patch_issues(patch.as_object().unwrap())
    }

    #[test]
    fn 모르는_설정과_종류_틀림을_거절한다() {
        assert_eq!(issues(json!({"x": 1})), vec![("x".to_string(), "Setting is not recognized by this version.".to_string())]);
        assert_eq!(issues(json!({"tasks.todoClearDelay": "a"}))[0].1, "Expected number.");
        assert!(issues(json!({"tasks.todoClearDelay": 5})).is_empty());
    }

    #[test]
    fn 숫자_범위와_열거는_원본_검증식을_따른다() {
        assert_eq!(issues(json!({"sdk.promptDeadlineMs": 59999}))[0].1, "Expected number.");
        assert!(issues(json!({"sdk.promptDeadlineMs": 60000})).is_empty());
        assert_eq!(issues(json!({"gjc.ralplan.maxIterations": 2.5}))[0].1, "Expected number.");
        assert!(issues(json!({"session.ownership.mode": "off"}))[0].1.contains("operator consent"));
        assert_eq!(issues(json!({"edit.mode": "hashline"}))[0].1, "Expected enum.");
        assert_eq!(issues(json!({"readHashLines": true}))[0].1, "Setting is not recognized by this version.");
    }

    #[test]
    fn 레코드_하위_경로는_값_종류로_검사한다() {
        assert!(issues(json!({"modelRoles.default": "a/b"})).is_empty());
        assert_eq!(issues(json!({"modelRoles.default": 1}))[0].1, "Expected model-selector-value.");
        assert_eq!(issues(json!({"modelRoles": {"default": 1}}))[0].0, "modelRoles.default");
    }

    #[test]
    fn 비밀_키는_재귀로_찾는다() {
        assert!(contains_secret_key(&json!({"a": [{"apiKey": 1}]})));
        assert!(!contains_secret_key(&json!({"a": {"b": 1}})));
    }

    #[test]
    fn 자동_라우팅_층은_선택자_문법을_본다() {
        assert!(issues(json!({"task.autorouting.tiers": {"fast": "p/m:low"}})).is_empty());
        assert_eq!(issues(json!({"task.autorouting.tiers": {"fast": "m"}}))[0].0, "task.autorouting.tiers.fast");
        assert_eq!(issues(json!({"task.autorouting.tiers": {"x": "p/m"}}))[0].1, "Unknown tier key; expected fast, balanced, or strong.");
        assert_eq!(issues(json!({"task.autorouting.setup": {"schema": 1}}))[0].1, "Expected optional-object.");
    }
}

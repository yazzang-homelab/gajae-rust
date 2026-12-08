//! `models.yml`의 사용자 프리셋 쓰기(원본 `config/model-registry.ts`의 `saveCustomModelProfile`·`renameCustomModelProfile`·
//! `deleteCustomModelProfile`·`#loadCustomProfileForMutation`·`#writeCheckedModelsConfig`).
//!
//! 원본은 읽은 설정을 스키마(`ModelsConfigSchema`, zod 4)로 통과시킨 값(`checkedConfig.data`)을 `Bun.YAML.stringify(…, null, 2)`로 파일 전체에
//! 다시 쓴다. 그래서 객체 키는 스키마 차례로 다시 놓이고, 엄격하지 않은 객체(`compat`·`discovery`·`equivalence`·`modelBindings`·`thinking`·
//! `cost` 등)의 모르는 키는 빠지며, 모델 선택자 문자열은 앞뒤 공백이 잘린다. 레코드(`providers`·`headers`·`profiles`·`model_mapping` 등)는
//! 읽은 차례를 지킨다(zod 4.4.3 실측). 이 모듈은 그 정규화(`canonical`)를 재현한다.
//!
//! 이식하지 않은 것(이유): 원본 `deleteCustomModelProfile`의 설정 원자 묶음(`commitAtomicBatchWithCurrent`) — 이 이식에는 다른 쓰기 주체가
//! 같은 순간에 소유권을 바꾸는 경로가 없다. 소유권 검사 자체는 호출 쪽(`durable_owner`)이 쓰기 전에 한다.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use serde_json::{Map, Number, Value};

use crate::models::{parse_models_yml, CredentialEnv};
use crate::models_schema::profile_issues;
use crate::paths::Paths;
use crate::settings_write::stringify;

/// 원본 `MODEL_PROFILE_NAME_PATTERN`.
pub fn valid_profile_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}


// ---- 스키마 정규화(`checkedConfig.data`) ----

type Conv = fn(&Value) -> Value;

/// 스키마가 모양을 정하지 않는 값(`z.unknown`·스칼라). 숫자는 JS 숫자로 맞춘다(`1.0` → `1`).
fn plain(v: &Value) -> Value {
    match v {
        Value::Number(n) => Value::Number(js_number(n)),
        Value::Array(a) => Value::Array(a.iter().map(plain).collect()),
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (k.clone(), plain(x))).collect()),
        other => other.clone(),
    }
}

fn js_number(n: &Number) -> Number {
    if n.is_f64()
        && let Some(f) = n.as_f64()
        && f.fract() == 0.0
        && f.abs() < 9_007_199_254_740_992.0
    {
        return Number::from(f as i64);
    }
    n.clone()
}

/// `z.object`: 스키마 키 차례로, 스키마에 없는 키는 뺀다.
fn obj(v: &Value, keys: &[(&str, Conv)]) -> Value {
    let Some(m) = v.as_object() else { return plain(v) };
    let mut out = Map::new();
    for (k, f) in keys {
        if let Some(x) = m.get(*k) {
            out.insert((*k).to_string(), f(x));
        }
    }
    Value::Object(out)
}

/// `z.record`: 읽은 차례 그대로.
fn rec(v: &Value, f: Conv) -> Value {
    match v.as_object() {
        Some(m) => Value::Object(m.iter().map(|(k, x)| (k.clone(), f(x))).collect()),
        None => plain(v),
    }
}

fn arr(v: &Value, f: Conv) -> Value {
    match v.as_array() {
        Some(a) => Value::Array(a.iter().map(f).collect()),
        None => plain(v),
    }
}

/// `stringOrNonEmptyArray(z.string().trim()…)`.
fn selector(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(s.trim().to_string()),
        Value::Array(a) => Value::Array(a.iter().map(selector).collect()),
        other => plain(other),
    }
}

fn selectors(v: &Value) -> Value {
    rec(v, selector)
}

fn routing(v: &Value) -> Value {
    obj(v, &[("only", plain), ("order", plain)])
}

fn effort_map(v: &Value) -> Value {
    obj(v, &[("minimal", plain), ("low", plain), ("medium", plain), ("high", plain), ("xhigh", plain), ("max", plain)])
}

/// `ModelCompatSchema`.
fn compat(v: &Value) -> Value {
    obj(
        v,
        &[
            ("supportsStore", plain),
            ("supportsDeveloperRole", plain),
            ("sendSessionHeaders", plain),
            ("supportsResponsesSessionAffinity", plain),
            ("supportsServiceTier", plain),
            ("supportsUltrafastTier", plain),
            ("supportsMultipleSystemMessages", plain),
            ("supportsReasoningEffort", plain),
            ("reasoningEffortMap", effort_map),
            ("maxTokensField", plain),
            ("supportsUsageInStreaming", plain),
            ("requiresToolResultName", plain),
            ("requiresMistralToolIds", plain),
            ("requiresAssistantAfterToolResult", plain),
            ("requiresThinkingAsText", plain),
            ("reasoningContentField", plain),
            ("requiresReasoningContentForToolCalls", plain),
            ("allowsSyntheticReasoningContentForToolCalls", plain),
            ("requiresAssistantContentForToolCalls", plain),
            ("supportsToolChoice", plain),
            ("supportsForcedToolChoice", plain),
            ("toolChoiceSupport", plain),
            ("disableReasoningOnForcedToolChoice", plain),
            ("disableReasoningOnToolChoice", plain),
            ("thinkingFormat", plain),
            ("openRouterRouting", routing),
            ("vercelGatewayRouting", routing),
            ("extraBody", plain),
            ("supportsStrictMode", plain),
            ("toolStrictMode", plain),
            ("supportsLongCacheRetention", plain),
            ("promptCacheMode", plain),
        ],
    )
}

fn thinking(v: &Value) -> Value {
    obj(v, &[("minLevel", plain), ("maxLevel", plain), ("mode", plain), ("defaultLevel", plain), ("levels", plain)])
}

fn cost(v: &Value) -> Value {
    obj(v, &[("input", plain), ("output", plain), ("cacheRead", plain), ("cacheWrite", plain)])
}

fn request_transform(v: &Value) -> Value {
    obj(v, &[("profile", plain), ("stripHeaders", plain), ("setHeaders", plain), ("extraBody", plain)])
}

/// `ModelDefinitionSchema`.
fn model(v: &Value) -> Value {
    obj(
        v,
        &[
            ("id", plain),
            ("name", plain),
            ("api", plain),
            ("baseUrl", plain),
            ("reasoning", plain),
            ("thinking", thinking),
            ("input", plain),
            ("output", plain),
            ("cost", cost),
            ("premiumMultiplier", plain),
            ("contextWindow", plain),
            ("maxTokens", plain),
            ("headers", plain),
            ("compat", compat),
            ("contextPromotionTarget", plain),
            ("wireModelId", plain),
            ("requestTransform", request_transform),
            ("cacheRetention", plain),
            ("streamIdleTimeoutMs", plain),
        ],
    )
}

/// `ModelOverrideSchema`.
fn model_override(v: &Value) -> Value {
    obj(
        v,
        &[
            ("name", plain),
            ("reasoning", plain),
            ("thinking", thinking),
            ("input", plain),
            ("output", plain),
            ("cost", cost),
            ("premiumMultiplier", plain),
            ("contextWindow", plain),
            ("maxTokens", plain),
            ("headers", plain),
            ("compat", compat),
            ("contextPromotionTarget", plain),
            ("wireModelId", plain),
            ("requestTransform", request_transform),
            ("cacheRetention", plain),
            ("streamIdleTimeoutMs", plain),
        ],
    )
}

fn discovery(v: &Value) -> Value {
    obj(
        v,
        &[("type", plain), ("apiByModelPrefix", plain), ("modelsDevProvider", plain), ("outputModalities", plain), ("inputModalities", plain)],
    )
}

fn local_compat(v: &Value) -> Value {
    obj(v, &[("baseUrl", plain), ("apiKey", plain), ("apiKeyEnv", plain)])
}

fn models(v: &Value) -> Value {
    arr(v, model)
}

fn overrides(v: &Value) -> Value {
    rec(v, model_override)
}

/// `ProviderConfigSchema`.
fn provider(v: &Value) -> Value {
    obj(
        v,
        &[
            ("baseUrl", plain),
            ("apiKey", plain),
            ("apiKeyEnv", plain),
            ("credential", plain),
            ("api", plain),
            ("headers", plain),
            ("compat", compat),
            ("webSearch", plain),
            ("authHeader", plain),
            ("auth", plain),
            ("discovery", discovery),
            ("requestTransform", request_transform),
            ("models", models),
            ("modelOverrides", overrides),
            ("disableStrictTools", plain),
            ("transport", plain),
            ("cacheRetention", plain),
            ("streamIdleTimeoutMs", plain),
            ("openaiCompat", local_compat),
        ],
    )
}

fn providers(v: &Value) -> Value {
    rec(v, provider)
}

fn bindings(v: &Value) -> Value {
    obj(v, &[("modelRoles", selectors), ("agentModelOverrides", selectors)])
}

fn equivalence(v: &Value) -> Value {
    obj(v, &[("overrides", plain), ("exclude", plain)])
}

/// `ProfileDefinitionSchema`.
fn profile(v: &Value) -> Value {
    obj(v, &[("required_providers", plain), ("display_name", plain), ("model_mapping", selectors)])
}

fn profiles(v: &Value) -> Value {
    rec(v, profile)
}

/// `ModelsConfigSchema.safeParse(config).data`의 모양(키 차례·모르는 키 제거·선택자 공백 자르기).
pub fn canonical(config: &Value) -> Value {
    obj(config, &[("providers", providers), ("modelBindings", bindings), ("equivalence", equivalence), ("profiles", profiles)])
}

// ---- 프로필 검증(`ProfileDefinitionSchema`, 첫 위반만) ----

/// 원본 `ProfileDefinitionSchema.safeParse(definition).error.issues[0]`: (경로, 문구). 경로는 `/a/b` 꼴이고 뿌리는 빈 문자열이다.
pub fn profile_issue(v: &Value) -> Option<(String, String)> {
    let mut out = Vec::new();
    profile_issues(v, "", &mut out);
    out.into_iter().next()
}

/// 원본 `first?.path.length ? `/${path.join("/")}` : "root"`.
fn location(path: &str) -> String {
    if path.is_empty() { "root".into() } else { path.to_string() }
}

// ---- 읽기·쓰기 ----

fn pin_absolute_path(path: &Path) -> std::path::PathBuf {
    if path.as_os_str().is_empty() || path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir().map(|cwd| cwd.join(path)).unwrap_or_else(|_| path.to_path_buf())
}

/// 원본 `#withModelsConfigLock`(`4472e21464`): `models.yml`의 읽기-수정-쓰기를 파일 잠금 안에서 수행해
/// 공급자 설정·온보딩·동시 프리셋 쓰기가 서로 덮어쓰지 않게 직렬화한다.
fn with_models_config_lock<T>(paths: &Paths, op: impl FnOnce(&Path) -> Result<T, String>) -> Result<T, String> {
    let file = pin_absolute_path(&paths.models_yml());
    let parent = file.parent().unwrap_or(Path::new("."));
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(parent).map_err(|e| e.to_string())?;
    let options = gjc_sdk_state::file_lock::FileLockOptions::default();
    match gjc_sdk_state::file_lock::with_file_lock(&file, &options, || op(&file)) {
        Ok(res) => res,
        Err(err) if matches!(err.kind, gjc_sdk_state::file_lock::LockErrorKind::AcquireTimeout | gjc_sdk_state::file_lock::LockErrorKind::OrphanTransition) => {
            Err("Model settings are being saved; try again in a moment.".to_string())
        }
        Err(err) => Err(err.message),
    }
}

/// 원본 `#modelsConfigFile.tryLoad()`: 없으면 빈 설정(`createDefault()`), 읽히지 않거나 스키마·검증을 통과하지 못하면 `Err`.
fn load_current(paths: &Paths, file: &Path) -> Result<Map<String, Value>, ()> {
    let text = match std::fs::read_to_string(file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(_) => return Err(()),
    };
    parse_models_yml(&text, &CredentialEnv::from_paths(paths)).map_err(|_| ())?;
    match serde_yaml_ng::from_str::<Value>(&text) {
        Ok(Value::Object(root)) => Ok(root),
        _ => Err(()),
    }
}

/// 원본 `#writeCheckedModelsConfig`: 부모 폴더(0700)를 만들고, 부모만 실제 경로로 풀어 파일 이름은 심링크를 따르지 않고(`O_NOFOLLOW`)
/// 소유자 전용(0600)으로 통째로 쓴다.
fn write_config(file: &Path, config: &Value) -> Result<(), String> {
    let parent = file.parent().unwrap_or(Path::new("."));
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(parent).map_err(|e| e.to_string())?;
    let parent = std::fs::canonicalize(parent).map_err(|e| e.to_string())?;
    let target = parent.join(file.file_name().unwrap_or_default());
    let data = canonical(config);
    let text = if data.as_object().is_some_and(Map::is_empty) { "{}".to_string() } else { stringify(&data) };
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&target)
        .map_err(|e| e.to_string())?;
    f.set_permissions(std::fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    f.write_all(text.as_bytes()).map_err(|e| e.to_string())
}

/// 원본 `saveCustomModelProfile`: 새 프리셋을 덧붙인다. 돌려주는 값은 (이름, 표시 이름).
pub fn save(paths: &Paths, name: &str, definition: &Value) -> Result<(String, Option<String>), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Profile name is required.".into());
    }
    if let Some((path, message)) = profile_issue(definition) {
        return Err(format!("Custom model profile is invalid at {}: {message}", location(&path)));
    }
    with_models_config_lock(paths, |file| {
        let Ok(mut current) = load_current(paths, file) else {
            return Err(format!(
                "Cannot create custom model profile because {} is invalid. Fix the existing config before saving a new preset.",
                file.display()
            ));
        };
        let profiles = current.entry("profiles").or_insert_with(|| Value::Object(Map::new()));
        let Some(map) = profiles.as_object_mut() else {
            return Err(format!(
                "Cannot create custom model profile because {} is invalid. Fix the existing config before saving a new preset.",
                file.display()
            ));
        };
        if map.contains_key(name) {
            return Err(format!("Custom model profile already exists: {name}. Choose a unique preset id."));
        }
        map.insert(name.to_string(), definition.clone());
        write_config(file, &Value::Object(current))?;
        Ok((name.to_string(), definition.get("display_name").and_then(Value::as_str).map(str::to_string)))
    })
}

/// 원본 `#loadCustomProfileForMutation`. `bundled`는 같은 이름의 내장·레지스트리 프리셋이 있는가.
fn load_for_mutation(paths: &Paths, file: &Path, name: &str, action: &str, bundled: bool) -> Result<Map<String, Value>, String> {
    let Ok(current) = load_current(paths, file) else {
        return Err(format!(
            "Cannot {action} custom model profile because {} is invalid. Fix the existing config before modifying presets.",
            file.display()
        ));
    };
    if current.get("profiles").and_then(|p| p.get(name)).is_none() {
        if bundled {
            return Err(format!("Cannot {action} bundled model profile: {name}."));
        }
        return Err(format!("Custom model profile does not exist: {name}."));
    }
    Ok(current)
}

/// 원본 `renameCustomModelProfile`: 표시 이름만 바꾼다. 돌려주는 값은 새 표시 이름.
pub fn rename(paths: &Paths, name: &str, display_name: &str, bundled: bool) -> Result<String, String> {
    let name = name.trim();
    let display = display_name.trim();
    if name.is_empty() {
        return Err("Profile name is required.".into());
    }
    if display.is_empty() {
        return Err("Profile display name is required.".into());
    }
    with_models_config_lock(paths, |file| {
        let mut current = load_for_mutation(paths, file, name, "rename", bundled)?;
        let Some(profile) = current.get_mut("profiles").and_then(|p| p.get_mut(name)).and_then(Value::as_object_mut) else {
            return Err(format!("Custom model profile does not exist: {name}."));
        };
        profile.insert("display_name".into(), Value::String(display.to_string()));
        write_config(file, &Value::Object(current))?;
        Ok(display.to_string())
    })
}

/// 원본 `deleteCustomModelProfile`: 프리셋을 지우고, 남은 것이 없으면 `profiles` 키도 뺀다. 지운 정의를 돌려준다.
pub fn delete(paths: &Paths, name: &str, bundled: bool) -> Result<Value, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Profile name is required.".into());
    }
    with_models_config_lock(paths, |file| {
        let mut current = load_for_mutation(paths, file, name, "delete", bundled)?;
        let Some(profiles) = current.get_mut("profiles").and_then(Value::as_object_mut) else {
            return Err(format!("Custom model profile does not exist: {name}."));
        };
        let Some(removed) = profiles.shift_remove(name) else {
            return Err(format!("Custom model profile does not exist: {name}."));
        };
        if profiles.is_empty() {
            current.shift_remove("profiles");
        }
        write_config(file, &Value::Object(current))?;
        Ok(removed)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models_schema::SELECTOR_MESSAGE;
    use serde_json::json;


    #[test]
    fn 프리셋_이름_패턴() {
        assert!(valid_profile_name("my-fast.coder_1"));
        assert!(valid_profile_name("0a"));
        assert!(!valid_profile_name("Bad Id"));
        assert!(!valid_profile_name("-a"));
        assert!(!valid_profile_name("a/b"));
        assert!(!valid_profile_name(""));
    }

    #[test]
    fn 정규화는_스키마_차례이고_모르는_키를_빼고_선택자를_자른다() {
        // zod 4.4.3 실측(`ModelsConfigSchema.safeParse(input).data`)과 같은 결과.
        let input = json!({
            "profiles": {"b": {"model_mapping": {"executor": " x/y ", "default": ["a/b", " c/d:high "]}, "display_name": "B", "required_providers": ["x"]}},
            "providers": {"p": {"models": [{"name": "N", "id": "i", "contextWindow": 1.0, "cost": {"cacheWrite": 1, "input": 2, "output": 3, "cacheRead": 4}, "compat": {"zzz": 1, "supportsStore": true}}], "api": "openai-completions", "baseUrl": "u", "discovery": {"inputModalities": ["t"], "type": "ollama", "extra": 1}}},
            "equivalence": {"exclude": ["q"], "overrides": {"a": "b"}, "junk": 1},
            "modelBindings": {"agentModelOverrides": {"executor": " e "}, "modelRoles": {"default": " d "}}
        });
        let want = r#"{"providers":{"p":{"baseUrl":"u","api":"openai-completions","discovery":{"type":"ollama","inputModalities":["t"]},"models":[{"id":"i","name":"N","cost":{"input":2,"output":3,"cacheRead":4,"cacheWrite":1},"contextWindow":1,"compat":{"supportsStore":true}}]}},"modelBindings":{"modelRoles":{"default":"d"},"agentModelOverrides":{"executor":"e"}},"equivalence":{"overrides":{"a":"b"},"exclude":["q"]},"profiles":{"b":{"required_providers":["x"],"display_name":"B","model_mapping":{"executor":"x/y","default":["a/b","c/d:high"]}}}}"#;
        assert_eq!(canonical(&input).to_string(), want);
    }

    #[test]
    fn 프로필_검증_첫_위반() {
        // zod 4.4.3 실측 문구.
        let cases = [
            (json!({"required_providers": ["x"], "model_mapping": {"default": "a,b"}}), "/model_mapping/default", SELECTOR_MESSAGE),
            (json!({"required_providers": ["x"], "model_mapping": {"default": "  "}}), "/model_mapping/default", "Too small: expected string to have >=1 characters"),
            (json!({"required_providers": ["x"], "model_mapping": {"default": []}}), "/model_mapping/default", "Too small: expected array to have >=1 items"),
            (json!({"required_providers": ["x"], "model_mapping": {"default": ["a/b", "a,b"]}}), "/model_mapping/default/1", SELECTOR_MESSAGE),
            (json!({"required_providers": ["x"], "model_mapping": {"bogus": "a/b"}}), "/model_mapping/bogus", "Invalid key in record"),
            (json!({"required_providers": [""], "model_mapping": {}}), "/required_providers/0", "Too small: expected string to have >=1 characters"),
            (json!({"model_mapping": {}}), "/required_providers", "Invalid input: expected array, received undefined"),
            (json!({"required_providers": ["x"], "model_mapping": {}, "extra": 1, "display_name": ""}), "/display_name", "Too small: expected string to have >=1 characters"),
            (json!({"required_providers": ["x"], "model_mapping": {}, "extra": 1}), "root", "Unrecognized key: \"extra\""),
            (json!("str"), "root", "Invalid input: expected object, received string"),
            (json!({"required_providers": ["x"], "model_mapping": {"default": 5}}), "/model_mapping/default", "Invalid input"),
        ];
        for (v, at, msg) in cases {
            let (path, m) = profile_issue(&v).expect("위반");
            assert_eq!((location(&path).as_str(), m.as_str()), (at, msg), "{v}");
        }
        assert_eq!(profile_issue(&json!({"required_providers": ["mock"], "display_name": "x", "model_mapping": {"default": "mock/m"}})), None);
    }

    #[test]
    fn 만들기_이름바꾸기_지우기() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_agent_dir(tmp.path().join(".gjc").join("agent"));
        let yml = paths.models_yml();
        std::fs::create_dir_all(yml.parent().unwrap()).unwrap();
        std::fs::write(&yml, "providers:\n  mock:\n    api: openai-completions\n    baseUrl: http://x/v1\n    auth: none\n    models:\n      - id: m\n        name: mock\n").unwrap();
        let def = json!({"required_providers": ["mock"], "display_name": "mine", "model_mapping": {"default": "mock/m"}});
        assert_eq!(save(&paths, " mine ", &def).unwrap(), ("mine".to_string(), Some("mine".to_string())));
        let text = std::fs::read_to_string(&yml).unwrap();
        assert_eq!(
            text,
            "providers: \n  mock: \n    baseUrl: http://x/v1\n    api: openai-completions\n    auth: none\n    models: \n      - id: m\n        name: mock\nprofiles: \n  mine: \n    required_providers: \n      - mock\n    display_name: mine\n    model_mapping: \n      default: mock/m"
        );
        assert_eq!(std::fs::metadata(&yml).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(save(&paths, "mine", &def).unwrap_err(), "Custom model profile already exists: mine. Choose a unique preset id.");
        assert_eq!(rename(&paths, "mine", "  ", false).unwrap_err(), "Profile display name is required.");
        assert_eq!(rename(&paths, "mine", " My Mock ", false).unwrap(), "My Mock");
        assert!(std::fs::read_to_string(&yml).unwrap().contains("    display_name: My Mock\n"));
        assert_eq!(rename(&paths, "nope", "x", false).unwrap_err(), "Custom model profile does not exist: nope.");
        assert_eq!(delete(&paths, "claude-opus", true).unwrap_err(), "Cannot delete bundled model profile: claude-opus.");
        assert_eq!(delete(&paths, "mine", false).unwrap()["display_name"], "My Mock");
        assert!(!std::fs::read_to_string(&yml).unwrap().contains("profiles"));
        // 읽을 수 없는 설정에는 쓰지 않는다.
        std::fs::write(&yml, "providers: 3\n").unwrap();
        let err = save(&paths, "x", &def).unwrap_err();
        assert!(err.starts_with("Cannot create custom model profile because ") && err.ends_with(" is invalid. Fix the existing config before saving a new preset."), "{err}");
        assert_eq!(std::fs::read_to_string(&yml).unwrap(), "providers: 3\n");
    }

    #[test]
    fn concurrent_profile_saves_serialize_under_file_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_agent_dir(tmp.path().join(".gjc").join("agent"));
        let yml = paths.models_yml();
        std::fs::create_dir_all(yml.parent().unwrap()).unwrap();
        std::fs::write(
            &yml,
            "providers:\n  hub:\n    api: openai-completions\n    baseUrl: http://x/v1\n    credential: store\n    models:\n      - id: m\n",
        )
        .unwrap();
        std::thread::scope(|scope| {
            for idx in 0..4 {
                let p = paths.clone();
                scope.spawn(move || {
                    let def = json!({"required_providers": ["hub"], "display_name": format!("P{idx}"), "model_mapping": {"default": "hub/m"}});
                    save(&p, &format!("p{idx}"), &def).unwrap();
                });
            }
        });
        let text = std::fs::read_to_string(&yml).unwrap();
        assert!(text.contains("credential: store"), "canonical preserves credential: store: {text}");
        for idx in 0..4 {
            assert!(text.contains(&format!("p{idx}:")), "missing p{idx} in {text}");
        }
    }
}

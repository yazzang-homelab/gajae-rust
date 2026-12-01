//! `gjc config [list|get|set|reset|path|init-xdg|doctor] [키] [값…] [--json] [--show-secrets]`.
//! 원본 `commands/config.ts`·`cli/config-cli.ts`·`config/settings.ts`(읽기·마이그레이션·쓰기)·`config/settings-schema.ts`(스키마 점검).
//!
//! 스키마 표는 `data/settings-schema.json`(종류·열거값·범위, `host_config.rs`와 같은 표)과 `data/config-meta.json`(기본값·탭·설명, `parity/gen_config_meta.ts`).
//! 값 검사는 SDK `config.patch`와 같은 `host_config.rs`의 검사기를 쓴다.
//!
//! 읽기: `<agentDir>/config.yml`을 읽어 마이그레이션(`configSchemaVersion` 2: v0→v1 변환, `interruptMode`→`toolInterruptPolicy`)하고 스키마와 맞춘다
//! (`reconcileSettingsSchema`: 모르는 키·문자열→불리언/숫자 강제 변환·형식 위반). 프로젝트 층(`<cwd>/.gjc/settings.json`·`config.yml`)은 `gjc-session`의 `Settings`를 쓴다.
//! 쓰기: 원본은 디바운스된 원자 YAML 교체로 저장한다. 여기서는 같은 결과(파일을 다시 읽어 마이그레이션하고 패치를 얹은 `YAML.stringify(…, null, 2)`)를 바로 쓴다.
//! 버전 표지(`configSchemaVersion`)가 없거나 낮은 기존 파일은 읽기만 해도 마이그레이션되어 다시 쓰인다(원본 `#schemaMigrationPending`).
//!
//! 따르지 않는 것: `agent.db` 열기와 `settings.json`·DB 행의 옛 설정 흡수(`#migrateAgentDirAndDatabaseLegacy`)·워크플로 설정 이전(`#migrateConfigRootWorkflowSettings`),
//! `retry.fallbackChains` 옛 체인 이전, 모델 프로필 정의에서 오는 `config doctor` 권고(설정의 역할 선택자만 본다), 자동 라우팅 3종(`task.autorouting.*`)의 세부 이슈 문구
//! (`host_config.rs` 검사기 수준: 유효/무효만), 테마 기호 자동 감지(`✔` 고정).

use super::chalk;
use crate::host::config as host_config;
use super::{ArgDef, CliParseError, CommandDef, FlagDef, Io, parse};
use gjc_session::settings_migrate::{CONFIG_SCHEMA_VERSION, migrate_raw, normalize_config_schema_version};
use gjc_session::{Paths, Settings, settings::deep_merge, settings_write};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

const ACTIONS: &[&str] = &["list", "get", "set", "reset", "path", "init-xdg", "doctor"];
const APP_NAME: &str = crate::APP_NAME;

pub fn def() -> CommandDef {
    let mut d = CommandDef::new("config", "Manage configuration settings");
    d.args = vec![
        ArgDef::new("action", "Config action").options(ACTIONS),
        ArgDef::new("key", "Setting key"),
        ArgDef::new("value", "Value (for set/reset)").multiple(),
    ];
    d.flags = vec![FlagDef::boolean("json", "Output JSON"), FlagDef::boolean("show-secrets", "Show secret-like setting values without redaction (unsafe)")];
    d
}

// ───────────────────────────── JS 값 표기 ─────────────────────────────

/// JS `String(number)`.
pub(super) fn js_number(n: f64) -> String {
    if n == 0.0 {
        return "0".into();
    }
    if !n.is_finite() {
        return if n.is_nan() { "NaN".into() } else if n > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    let sign = if n < 0.0 { "-" } else { "" };
    let sci = format!("{:e}", n.abs());
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let e: i32 = exp.parse().unwrap_or(0);
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    let body = if (0..21).contains(&e) {
        if k <= e + 1 { format!("{digits}{}", "0".repeat((e + 1 - k) as usize)) } else { format!("{}.{}", &digits[..(e + 1) as usize], &digits[(e + 1) as usize..]) }
    } else if (-6..0).contains(&e) {
        format!("0.{}{digits}", "0".repeat((-e - 1) as usize))
    } else {
        let sign_e = if e < 0 { "-" } else { "+" };
        if k == 1 { format!("{digits}e{sign_e}{}", e.abs()) } else { format!("{}.{}e{sign_e}{}", &digits[..1], &digits[1..], e.abs()) }
    };
    format!("{sign}{body}")
}

fn number_text(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        i.to_string()
    } else if let Some(u) = n.as_u64() {
        u.to_string()
    } else {
        js_number(n.as_f64().unwrap_or(0.0))
    }
}

/// JS `JSON.stringify(value, null, indent)`(`indent`가 `None`이면 한 줄).
pub(super) fn js_json(value: &Value, indent: Option<usize>) -> String {
    fn go(v: &Value, indent: Option<usize>, depth: usize, out: &mut String) {
        match v {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Number(n) => out.push_str(&number_text(n)),
            Value::String(s) => out.push_str(&serde_json::to_string(s).unwrap_or_default()),
            Value::Array(items) => {
                if items.is_empty() {
                    out.push_str("[]");
                    return;
                }
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    newline(indent, depth + 1, out);
                    go(item, indent, depth + 1, out);
                }
                newline(indent, depth, out);
                out.push(']');
            }
            Value::Object(map) => {
                if map.is_empty() {
                    out.push_str("{}");
                    return;
                }
                out.push('{');
                for (i, (k, item)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    newline(indent, depth + 1, out);
                    out.push_str(&serde_json::to_string(k).unwrap_or_default());
                    out.push(':');
                    if indent.is_some() {
                        out.push(' ');
                    }
                    go(item, indent, depth + 1, out);
                }
                newline(indent, depth, out);
                out.push('}');
            }
        }
    }
    fn newline(indent: Option<usize>, depth: usize, out: &mut String) {
        if let Some(n) = indent {
            out.push('\n');
            out.push_str(&" ".repeat(n * depth));
        }
    }
    let mut out = String::new();
    go(value, indent, 0, &mut out);
    out
}

/// 불러온 YAML의 정수 값 부동소수(`3.0`)를 정수로 맞춘다(Bun은 둘 다 JS number).
fn normalize_numbers(v: &mut Value) {
    match v {
        Value::Number(n) if !n.is_i64() && !n.is_u64() => {
            if let Some(f) = n.as_f64()
                && f.fract() == 0.0
                && f.abs() <= 9_007_199_254_740_991.0
            {
                *v = Value::from(f as i64);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(normalize_numbers),
        Value::Object(map) => map.values_mut().for_each(normalize_numbers),
        _ => {}
    }
}

// ───────────────────────────── 스키마 ─────────────────────────────

static SCHEMA: LazyLock<Map<String, Value>> = LazyLock::new(|| serde_json::from_str(include_str!("../../data/settings-schema.json")).expect("설정 스키마 표"));
static META: LazyLock<Map<String, Value>> = LazyLock::new(|| serde_json::from_str(include_str!("../../data/config-meta.json")).expect("설정 메타 표"));

fn schema_type(path: &str) -> &'static str {
    SCHEMA.get(path).and_then(|d| d.get("t")).and_then(Value::as_str).unwrap_or("string")
}

fn enum_values(path: &str) -> Option<Vec<&'static str>> {
    SCHEMA.get(path).and_then(|d| d.get("v")).and_then(Value::as_array).map(|v| v.iter().filter_map(Value::as_str).collect())
}

fn default_of(path: &str) -> Option<&'static Value> {
    META.get(path).and_then(|m| m.get("d"))
}

fn is_plain_object(v: &Value) -> bool {
    v.is_object()
}

fn get_by_path<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = v;
    for seg in path.split('.') {
        cur = cur.as_object()?.get(seg)?;
    }
    Some(cur)
}

fn set_by_path(root: &mut Value, path: &str, value: Value) {
    let parts: Vec<&str> = path.split('.').collect();
    let mut cur = root;
    for (i, part) in parts.iter().enumerate() {
        if !cur.is_object() {
            *cur = Value::Object(Map::new());
        }
        let map = cur.as_object_mut().expect("맵");
        if i + 1 == parts.len() {
            map.insert((*part).to_string(), value);
            return;
        }
        if !map.get(*part).is_some_and(is_plain_object) {
            map.insert((*part).to_string(), Value::Object(Map::new()));
        }
        cur = map.get_mut(*part).expect("방금 넣음");
    }
}

fn delete_by_path(root: &mut Value, path: &str) {
    let mut parts: Vec<&str> = path.split('.').collect();
    let Some(last) = parts.pop() else { return };
    let mut cur = root;
    for part in parts {
        match cur.as_object_mut().and_then(|m| m.get_mut(part)).filter(|v| is_plain_object(v)) {
            Some(next) => cur = next,
            None => return,
        }
    }
    if let Some(m) = cur.as_object_mut() {
        m.shift_remove(last);
    }
}

// ───────────────────────────── 스키마 맞춤 ─────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Issue {
    pub(super) path: String,
    pub(super) kind: &'static str,
    pub(super) detail: String,
}

/// 원본 `schemaPaths`.
fn schema_paths(value: &Map<String, Value>, prefix: &str, out: &mut Vec<String>) {
    for (key, child) in value {
        let path = if prefix.is_empty() { key.clone() } else { format!("{prefix}.{key}") };
        let t = SCHEMA.get(&path).and_then(|d| d.get("t")).and_then(Value::as_str);
        if matches!(t, Some("record" | "constrained-record" | "optional-object")) {
            out.push(path);
        } else if let Some(obj) = child.as_object() {
            schema_paths(obj, &path, out);
        } else {
            out.push(path);
        }
    }
}

/// `host_config.rs`가 `config.patch`에서 따로 거절하는 경로(비밀·바인딩): 스키마 맞춤에서는 일반 검사를 한다.
const PATCH_SPECIAL: [&str; 9] = [
    "modelProfile.default", "modelProfile.ownership", "notifications.telegram.chatId", "notifications.discord.applicationId", "notifications.discord.guildId",
    "notifications.discord.parentChannelId", "notifications.slack.workspaceId", "notifications.slack.channelId", "notifications.slack.authorizedUserId",
];

fn valid_plain(def: &Map<String, Value>, value: &Value) -> bool {
    let kind = def.get("t").and_then(Value::as_str).unwrap_or("");
    match kind {
        "boolean" => value.is_boolean(),
        "string" => value.is_string(),
        "number" => number_ok(def, value),
        "enum" => value.as_str().is_some_and(|s| def.get("v").and_then(Value::as_array).is_some_and(|v| v.iter().any(|x| x.as_str() == Some(s)))),
        "array" => value.as_array().is_some_and(|items| def.get("ie").and_then(Value::as_array).is_none_or(|a| items.iter().all(|i| i.as_str().is_some_and(|s| a.iter().any(|x| x.as_str() == Some(s)))))),
        "record" | "constrained-record" | "optional-object" => value.is_object(),
        _ => false,
    }
}

fn number_ok(def: &Map<String, Value>, value: &Value) -> bool {
    let Some(n) = value.as_f64().filter(|n| n.is_finite()) else { return false };
    let Some(range) = def.get("n").and_then(Value::as_object) else { return true };
    let bound = |key: &str| range.get(key).and_then(Value::as_f64);
    (range.get("int") != Some(&Value::Bool(true)) || n.fract() == 0.0) && bound("min").is_none_or(|m| n >= m) && bound("gt").is_none_or(|m| n > m) && bound("max").is_none_or(|m| n <= m)
}

/// 원본 `reconcileSettingsSchema`: 강제 변환을 적용한 사본과 이슈 목록.
pub(super) fn reconcile(raw: &Value) -> (Value, Vec<Issue>) {
    let mut settings = raw.clone();
    let mut issues = Vec::new();
    let mut paths = Vec::new();
    if let Some(map) = settings.as_object() {
        schema_paths(map, "", &mut paths);
    }
    for path in &paths {
        if path == "configSchemaVersion" || SCHEMA.contains_key(path) {
            continue;
        }
        let prefix = format!("{path}.");
        if !SCHEMA.keys().any(|known| known.starts_with(&prefix)) {
            issues.push(Issue { path: path.clone(), kind: "unknown", detail: "Setting is not recognized by this version.".into() });
        }
    }
    for (path, def) in SCHEMA.iter() {
        let Some(def) = def.as_object() else { continue };
        let Some(value) = get_by_path(&settings, path).cloned() else { continue };
        let kind = def.get("t").and_then(Value::as_str).unwrap_or("");
        let mut next = value.clone();
        if kind == "boolean" && matches!(value.as_str(), Some("true" | "false")) {
            next = Value::Bool(value.as_str() == Some("true"));
        }
        if kind == "number"
            && let Some(s) = value.as_str()
            && !super::quick_lane::js_trim(s).is_empty()
            && let Some(n) = js_to_number(s).filter(|n| n.is_finite())
        {
            next = number_value(n);
        }
        if next != value {
            let from = match value {
                Value::String(_) => "string",
                _ => "object",
            };
            set_by_path(&mut settings, path, next.clone());
            issues.push(Issue { path: path.clone(), kind: "coerced", detail: format!("Coerced {from} to {kind}.") });
        }
        let ok_plain = valid_plain(def, &next);
        if PATCH_SPECIAL.contains(&path.as_str()) {
            if !ok_plain {
                issues.push(Issue { path: path.clone(), kind: "invalid", detail: format!("Expected {kind}.") });
            }
            continue;
        }
        let mut patch = Map::new();
        patch.insert(path.clone(), next);
        for (p, d) in host_config::patch_issues(&patch) {
            issues.push(Issue { path: p, kind: "invalid", detail: d });
        }
    }
    (settings, issues)
}

fn number_value(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0 { Value::from(n as i64) } else { serde_json::Number::from_f64(n).map(Value::Number).unwrap_or(Value::Null) }
}

/// JS `Number(string)`(앞뒤 공백 무시, 0x·0o·0b 접두, 빈 문자열은 0, `Infinity`).
pub(crate) fn js_to_number(s: &str) -> Option<f64> {
    let t = super::quick_lane::js_trim(s);
    if t.is_empty() {
        return Some(0.0);
    }
    for (prefix, radix) in [("0x", 16), ("0X", 16), ("0o", 8), ("0O", 8), ("0b", 2), ("0B", 2)] {
        if let Some(rest) = t.strip_prefix(prefix) {
            return u64::from_str_radix(rest, radix).ok().map(|n| n as f64);
        }
    }
    match t {
        "Infinity" | "+Infinity" => return Some(f64::INFINITY),
        "-Infinity" => return Some(f64::NEG_INFINITY),
        _ => {}
    }
    // Rust의 `inf`/`nan`/`infinity` 표기는 JS 숫자가 아니다.
    if t.chars().any(|c| c.is_ascii_alphabetic() && !matches!(c, 'e' | 'E')) || t.contains('_') {
        return None;
    }
    t.parse::<f64>().ok()
}

// ───────────────────────────── 불러오기 ─────────────────────────────

struct Loaded {
    global: Value,
    project: Value,
    merged: Value,
    issues: Vec<Issue>,
    cwd: PathBuf,
    home: PathBuf,
    /// 파일이 있고 버전이 낮거나 없을 때: 읽기만 해도 `configSchemaVersion`을 써 넣는다.
    pending_version: bool,
    recovered_syntax: bool,
    /// 읽는 중 정리한 옛 `retry` 흔적: (경로, 값 또는 삭제).
    legacy_patches: Vec<(String, Option<Value>)>,
}

fn read_config(paths: &Paths, cwd: &Path) -> Loaded {
    let agent_dir = paths.agent_dir();
    let mut loaded = Loaded {
        global: Value::Object(Map::new()),
        project: Value::Object(Map::new()),
        merged: Value::Object(Map::new()),
        issues: Vec::new(),
        cwd: cwd.to_path_buf(),
        home: paths.home().to_path_buf(),
        pending_version: false,
        recovered_syntax: false,
        legacy_patches: Vec::new(),
    };
    let mut future = false;
    match std::fs::read_to_string(paths.config_yml()) {
        Err(_) => {}
        Ok(text) if text.trim().is_empty() => {}
        Ok(text) => match serde_yaml_ng::from_str::<Value>(&text) {
            Err(_) => {
                loaded.recovered_syntax = true;
                loaded.issues = vec![Issue { path: "config.yml".into(), kind: "invalid", detail: "Configuration YAML syntax is invalid; repair config.yml before changing settings.".into() }];
            }
            Ok(mut parsed) => {
                if !parsed.is_object() {
                    loaded.issues = vec![Issue { path: "config.yml".into(), kind: "invalid", detail: "Configuration root must be a YAML mapping.".into() }];
                } else {
                    normalize_numbers(&mut parsed);
                    let version = normalize_config_schema_version(parsed.get("configSchemaVersion"));
                    future = version.is_some_and(|v| v > CONFIG_SCHEMA_VERSION);
                    loaded.pending_version = version.is_none_or(|v| v < CONFIG_SCHEMA_VERSION);
                    migrate_raw(&mut parsed, agent_dir);
                    let (settings, mut issues) = reconcile(&parsed);
                    if let Some(v) = version.filter(|v| *v > CONFIG_SCHEMA_VERSION) {
                        issues.push(Issue { path: "configSchemaVersion".into(), kind: "pending-migration", detail: format!("Configuration requires schema version {v}.") });
                    }
                    loaded.issues = issues;
                    loaded.global = settings;
                }
            }
        },
    }
    if loaded.pending_version {
        loaded.legacy_patches.push(("configSchemaVersion".into(), Some(Value::from(CONFIG_SCHEMA_VERSION))));
    }
    // 프로젝트 층: `gjc-session`의 `Settings`가 이미 전역 전용·거부 키를 걸러 준다.
    let project = Settings::load(paths, cwd);
    loaded.project = project.project_layer().clone();
    normalize_after_load(&mut loaded, future);
    rebuild_merged(&mut loaded);
    loaded
}

/// 원본 `#normalizeAfterLoad`의 설정 쪽: 모델 선택자 레코드 정리와 옛 `retry` 흔적 정리.
fn normalize_after_load(loaded: &mut Loaded, future: bool) {
    fn selector_ok(v: &Value) -> bool {
        match v {
            Value::String(s) => !super::quick_lane::js_trim(s).is_empty(),
            Value::Array(items) => !items.is_empty() && items.iter().all(|i| i.as_str().is_some_and(|s| !super::quick_lane::js_trim(s).is_empty())),
            _ => false,
        }
    }
    for layer in [&mut loaded.global, &mut loaded.project] {
        for path in ["modelRoles", "task.agentModelOverrides"] {
            let Some(raw) = get_by_path(layer, path).cloned() else { continue };
            let Some(map) = raw.as_object() else {
                set_by_path(layer, path, Value::Object(Map::new()));
                continue;
            };
            let sanitized: Map<String, Value> = map.iter().filter(|(_, v)| selector_ok(v)).map(|(k, v)| (k.clone(), v.clone())).collect();
            set_by_path(layer, path, Value::Object(sanitized));
        }
    }
    if future {
        return;
    }
    // `#migrateRetryFallbackChains`에서 체인이 없을 때 남는 정리(체인 이전 자체는 따르지 않는다: 머리말).
    {
        let layer = &mut loaded.project;
        delete_by_path(layer, "retry.fallbackChains");
        delete_by_path(layer, "retry.fallbackRevertPolicy");
    }
    if get_by_path(&loaded.global, "retry.fallbackChains").is_some() {
        return;
    }
    if get_by_path(&loaded.global, "retry.fallbackRevertPolicy").is_some() {
        delete_by_path(&mut loaded.global, "retry.fallbackRevertPolicy");
        loaded.legacy_patches.push(("retry.fallbackRevertPolicy".into(), None));
    }
    if loaded.global.get("retry").and_then(Value::as_object).is_some_and(Map::is_empty) {
        if let Some(m) = loaded.global.as_object_mut() {
            m.shift_remove("retry");
        }
        loaded.legacy_patches.push(("retry".into(), None));
    }
}

fn rebuild_merged(loaded: &mut Loaded) {
    let mut merged = Value::Object(Map::new());
    deep_merge(&mut merged, &loaded.global);
    deep_merge(&mut merged, &loaded.project);
    loaded.merged = merged;
}

/// 원본 `Settings.get`: 병합 값, 없으면 스키마 기본값. `enabledModels`·`disabledProviders`는 경로 범위 항목을 풀어 준다.
fn setting_get(loaded: &Loaded, path: &str) -> Option<Value> {
    match get_by_path(&loaded.merged, path) {
        Some(value) => {
            if matches!(path, "enabledModels" | "disabledProviders") && value.is_array() {
                let settings = Settings::from_layers(loaded.merged.clone(), Value::Object(Map::new()), Vec::new());
                let list = settings.string_list(path, &loaded.cwd, &loaded.home);
                return Some(Value::Array(list.into_iter().map(Value::String).collect()));
            }
            Some(value.clone())
        }
        None => default_of(path).cloned(),
    }
}

// ───────────────────────────── 쓰기 ─────────────────────────────

/// 파일을 다시 읽어 마이그레이션하고 패치를 얹어 쓴다(원본 `#queueSave`의 `apply`). `patches`가 비면 쓰지 않는다.
pub(crate) fn persist(paths: &Paths, patches: &[(String, Option<Value>)]) -> Result<(), String> {
    if patches.is_empty() {
        return Ok(());
    }
    let file = paths.config_yml();
    let mut current = match std::fs::read_to_string(&file) {
        Ok(text) if text.trim().is_empty() => Value::Object(Map::new()),
        Ok(text) => match serde_yaml_ng::from_str::<Value>(&text) {
            Ok(Value::Object(o)) => {
                let mut v = Value::Object(o);
                normalize_numbers(&mut v);
                v
            }
            _ => return Err("EINVAL".into()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Object(Map::new()),
        Err(e) => return Err(e.raw_os_error().map(errno_name).unwrap_or_else(|| "unknown persistence failure".into())),
    };
    migrate_raw(&mut current, paths.agent_dir());
    for (path, value) in patches {
        match value {
            Some(v) => set_by_path(&mut current, path, v.clone()),
            None => delete_by_path(&mut current, path),
        }
    }
    let text = settings_write::stringify(&current);
    write_atomic(&file, &text).map_err(|e| e.raw_os_error().map(errno_name).unwrap_or_else(|| "unknown persistence failure".into()))
}

/// 원본 `Settings.init()` 뒤 `commitAtomicBatchWithCurrent`가 보여 주는 전역 층(옮김 적용)과, 파일이 있는데 버전 표지가
/// 밀렸는지(그러면 원본은 읽기만 해도 `configSchemaVersion`을 써 넣는다). YAML이 깨졌으면 쓰지 않도록 오류다.
pub(crate) fn read_raw_global(paths: &Paths) -> Result<(Value, bool), String> {
    let mut current = match std::fs::read_to_string(paths.config_yml()) {
        Ok(text) if text.trim().is_empty() => return Ok((Value::Object(Map::new()), false)),
        Ok(text) => match serde_yaml_ng::from_str::<Value>(&text) {
            Ok(Value::Object(o)) => Value::Object(o),
            _ => return Err("Cannot change settings while config.yml has invalid YAML syntax. Repair config.yml and reload settings.".into()),
        },
        Err(_) => return Ok((Value::Object(Map::new()), false)),
    };
    normalize_numbers(&mut current);
    let pending = normalize_config_schema_version(current.get("configSchemaVersion")).is_none_or(|v| v < CONFIG_SCHEMA_VERSION);
    migrate_raw(&mut current, paths.agent_dir());
    Ok((current, pending))
}

fn errno_name(code: i32) -> String {
    match code {
        libc::EACCES => "EACCES",
        libc::EPERM => "EPERM",
        libc::ENOENT => "ENOENT",
        libc::ENOTDIR => "ENOTDIR",
        libc::EISDIR => "EISDIR",
        libc::EROFS => "EROFS",
        libc::ENOSPC => "ENOSPC",
        libc::EEXIST => "EEXIST",
        _ => "unknown persistence failure",
    }
    .to_string()
}

fn write_atomic(file: &Path, text: &str) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if let Some(dir) = file.parent()
        && !dir.exists()
    {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    let tmp = file.with_extension(format!("yml.tmp-{}", std::process::id()));
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(text.as_bytes())?;
    }
    // 원본은 이미 있던 파일도 0600으로 다시 쓴다(실측: 0644 파일이 재기록 뒤 0600).
    std::fs::rename(&tmp, file).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// 읽기만 한 명령도 버전 표지 같은 이전 흔적을 쓴다(원본은 종료 시 flush).
fn flush_pending(paths: &Paths, loaded: &Loaded) {
    if !loaded.recovered_syntax {
        let _ = persist(paths, &loaded.legacy_patches);
    }
}

// ───────────────────────────── 값 표기 ─────────────────────────────

static SECRET_SUFFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:token|secret|password|passwd|pwd|credentials?)$").expect("정규식"));
static API_KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)api[-_]?key").expect("정규식"));
const SECRET_WORDS: [&str; 7] = ["token", "secret", "password", "passwd", "pwd", "credential", "credentials"];

fn is_secret_segment(segment: &str) -> bool {
    let normalized = segment.to_lowercase();
    if SECRET_SUFFIX.is_match(&normalized) || API_KEY.is_match(segment) {
        return true;
    }
    normalized.split(['-', '_']).filter(|w| !w.is_empty()).any(|w| SECRET_WORDS.contains(&w))
}

pub(super) fn is_secret_path(path: &str) -> bool {
    path.split('.').any(is_secret_segment)
}

fn redact(path: &str, value: Option<Value>, show: bool) -> Option<Value> {
    match value {
        Some(Value::Null) | None => value,
        Some(_) if show || !is_secret_path(path) => value,
        Some(_) => Some(Value::String("<redacted>".into())),
    }
}

fn format_value(value: &Option<Value>) -> String {
    match value {
        None | Some(Value::Null) => chalk::dim("(not set)"),
        Some(Value::Bool(true)) => chalk::green("true"),
        Some(Value::Bool(false)) => chalk::red("false"),
        Some(Value::Number(n)) => chalk::cyan(&number_text(n)),
        Some(Value::String(s)) => chalk::yellow(s),
        Some(other) => chalk::yellow(&js_json(other, None)),
    }
}

fn type_display(path: &str) -> String {
    if schema_type(path) == "enum"
        && let Some(values) = enum_values(path)
        && !values.is_empty()
    {
        return format!("({})", values.join("|"));
    }
    match schema_type(path) {
        "boolean" => "(boolean)",
        "number" => "(number)",
        "array" => "(array)",
        "record" | "constrained-record" => "(record)",
        "optional-object" => "(object)",
        _ => "(string)",
    }
    .to_string()
}

fn description_of(path: &str) -> &'static str {
    META.get(path).and_then(|m| m.get("desc")).and_then(Value::as_str).unwrap_or("")
}

fn tab_of(path: &str) -> &'static str {
    META.get(path).and_then(|m| m.get("tab")).and_then(Value::as_str).unwrap_or("internal")
}

/// 원본 `findSettingDef`: 있으면 경로 그대로.
fn find_setting_def(loaded: &Loaded, path: &str) -> bool {
    if path == "modelProfile.ownership" {
        return false;
    }
    if path == "modelProfile.default" && get_by_path(&loaded.global, "modelProfile.ownership").is_some() {
        return false;
    }
    SCHEMA.contains_key(path)
}

// ───────────────────────────── 명령 ─────────────────────────────

pub fn run(def: &CommandDef, argv: &[String], io: &mut Io) -> Result<(), CliParseError> {
    let parsed = parse(def, argv)?;
    let action = parsed.arg("action").unwrap_or("list").to_string();
    let key = parsed.arg("key").map(str::to_string);
    let value = parsed.arg_all("value").map(|v| v.join(" "));
    let json_out = parsed.flag_bool("json") == Some(true);
    let show_secrets = parsed.flag_bool("show-secrets") == Some(true);

    let paths = match Paths::from_env() {
        Ok(p) => p,
        Err(e) => {
            io.eprintln(&e);
            io.code = 1;
            return Ok(());
        }
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let loaded = read_config(&paths, &cwd);
    flush_pending(&paths, &loaded);
    match action.as_str() {
        "list" => handle_list(&loaded, json_out, show_secrets, io),
        "get" => handle_get(&loaded, key.as_deref(), json_out, show_secrets, io),
        "set" => handle_set(&paths, &cwd, loaded, key.as_deref(), value.as_deref(), json_out, show_secrets, io),
        "reset" => handle_reset(&paths, &cwd, loaded, key.as_deref(), json_out, io),
        "path" => io.println(&paths.agent_dir().to_string_lossy()),
        "doctor" => handle_doctor(&loaded, json_out, io),
        "init-xdg" => init_xdg(io),
        _ => {}
    }
    Ok(())
}

fn handle_list(loaded: &Loaded, json_out: bool, show: bool, io: &mut Io) {
    let defs: Vec<&String> = SCHEMA.keys().filter(|p| find_setting_def(loaded, p)).collect();
    if json_out {
        let mut result = Map::new();
        for path in defs {
            let mut entry = Map::new();
            if let Some(v) = redact(path, setting_get(loaded, path), show) {
                entry.insert("value".into(), v);
            }
            entry.insert("type".into(), Value::String(schema_type(path).into()));
            entry.insert("description".into(), Value::String(description_of(path).into()));
            result.insert(path.clone(), Value::Object(entry));
        }
        io.println(&js_json(&Value::Object(result), Some(2)));
        return;
    }
    io.println(&chalk::bold("Settings:\n"));
    let mut groups: Vec<(&str, Vec<&String>)> = Vec::new();
    for path in defs {
        let tab = tab_of(path);
        match groups.iter_mut().find(|(t, _)| *t == tab) {
            Some((_, list)) => list.push(path),
            None => groups.push((tab, vec![path])),
        }
    }
    groups.sort_by(|(a, _), (b, _)| match (*a == "config", *b == "config") {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        _ => a.cmp(b),
    });
    for (group, list) in groups {
        io.println(&chalk::bold_blue(&format!("[{group}]")));
        for path in list {
            let display = redact(path, setting_get(loaded, path), show);
            io.println(&format!("  {} = {} {}", chalk::white(path), format_value(&display), chalk::dim(&type_display(path))));
        }
        io.println("");
    }
}

fn unknown_hint(io: &mut Io) {
    io.eprintln(&chalk::dim(&format!("\nRun '{APP_NAME} config list' to see available keys")));
}

fn handle_get(loaded: &Loaded, key: Option<&str>, json_out: bool, show: bool, io: &mut Io) {
    let Some(key) = key else {
        io.eprintln(&chalk::red(&format!("Usage: {APP_NAME} config get <key>")));
        unknown_hint(io);
        io.code = 1;
        return;
    };
    if !find_setting_def(loaded, key) {
        io.eprintln(&chalk::red(&format!("Unknown setting: {key}")));
        unknown_hint(io);
        io.code = 1;
        return;
    }
    let display = redact(key, setting_get(loaded, key), show);
    if json_out {
        let mut out = Map::new();
        out.insert("key".into(), Value::String(key.into()));
        if let Some(v) = display {
            out.insert("value".into(), v);
        }
        out.insert("type".into(), Value::String(schema_type(key).into()));
        out.insert("description".into(), Value::String(description_of(key).into()));
        io.println(&js_json(&Value::Object(out), Some(2)));
        return;
    }
    io.println(&format_value(&display));
}

/// 원본 `parseAndSetValue`의 값 해석(오류는 `Error: …` 문구).
fn parse_value(path: &str, raw: &str) -> Result<Value, String> {
    let trimmed = super::quick_lane::js_trim(raw);
    let def = SCHEMA.get(path).and_then(Value::as_object).expect("스키마 항목");
    let parsed = match schema_type(path) {
        "boolean" => match trimmed.to_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Value::Bool(true),
            "false" | "0" | "no" | "off" => Value::Bool(false),
            _ => return Err(format!("Invalid boolean value: {raw}. Use true/false, yes/no, on/off, or 1/0")),
        },
        "number" => {
            let n = js_to_number(trimmed).filter(|n| n.is_finite()).ok_or_else(|| format!("Invalid number: {raw}"))?;
            let value = number_value(n);
            if def.get("n").is_some() && !number_ok(def, &value) {
                return Err(format!("Invalid number for {path}: {raw}"));
            }
            value
        }
        "enum" => {
            let valid = enum_values(path).unwrap_or_default();
            if !valid.contains(&trimmed) {
                return Err(format!("Invalid value: {raw}. Valid values: {}", valid.join(", ")));
            }
            Value::String(trimmed.into())
        }
        "array" => {
            let parsed: Value = serde_json::from_str(trimmed).map_err(|_| format!("Invalid array JSON: {raw}"))?;
            if !parsed.is_array() {
                return Err(format!("Invalid array JSON: {raw}"));
            }
            parsed
        }
        "record" | "constrained-record" | "optional-object" => {
            let parsed: Value = serde_json::from_str(trimmed).map_err(|_| format!("Invalid record JSON: {raw}"))?;
            if !parsed.is_object() {
                return Err(format!("Invalid record JSON: {raw}"));
            }
            parsed
        }
        _ => Value::String(trimmed.into()),
    };
    // 자동 라우팅 3종은 값 검사를 한 번 더 한다(`validateAutoroutingLocal`·`Setup`·`Provenance`).
    if matches!(path, "task.autorouting.tiers" | "task.autorouting.setup" | "task.autorouting.provenance") {
        let mut patch = Map::new();
        patch.insert(path.to_string(), parsed.clone());
        let issues = host_config::patch_issues(&patch);
        if !issues.is_empty() {
            return Err(format!("Invalid value for {path}: {}", issues.iter().map(|(p, d)| format!("{p}: {d}")).collect::<Vec<_>>().join("; ")));
        }
    }
    Ok(parsed)
}

fn assert_writable(loaded: &Loaded) -> Result<(), String> {
    if loaded.recovered_syntax {
        return Err("Cannot change settings while config.yml has invalid YAML syntax. Repair config.yml and reload settings.".into());
    }
    Ok(())
}

fn persist_or_exit(paths: &Paths, patches: &[(String, Option<Value>)], io: &mut Io) -> bool {
    match persist(paths, patches) {
        Ok(()) => true,
        Err(diag) => {
            io.eprintln(&chalk::red(&format!("Failed to persist setting: {diag}")));
            io.code = 1;
            false
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_set(paths: &Paths, cwd: &Path, loaded: Loaded, key: Option<&str>, value: Option<&str>, json_out: bool, show: bool, io: &mut Io) {
    let (Some(key), Some(value)) = (key, value) else {
        io.eprintln(&chalk::red(&format!("Usage: {APP_NAME} config set <key> <value>")));
        unknown_hint(io);
        io.code = 1;
        return;
    };
    if !find_setting_def(&loaded, key) {
        io.eprintln(&chalk::red(&format!("Unknown setting: {key}")));
        unknown_hint(io);
        io.code = 1;
        return;
    }
    let parsed = match parse_value(key, value).and_then(|v| assert_writable(&loaded).map(|()| v)) {
        Ok(v) => v,
        Err(message) => {
            io.eprintln(&chalk::red(&format!("Error: {message}")));
            io.code = 1;
            return;
        }
    };
    let mut patches = loaded.legacy_patches.clone();
    patches.push((key.to_string(), Some(parsed)));
    if !persist_or_exit(paths, &patches, io) {
        return;
    }
    let reloaded = read_config(paths, cwd);
    let display = redact(key, setting_get(&reloaded, key), show);
    if json_out {
        let mut out = Map::new();
        out.insert("key".into(), Value::String(key.into()));
        if let Some(v) = display {
            out.insert("value".into(), v);
        }
        io.println(&js_json(&Value::Object(out), None));
    } else {
        io.println(&chalk::green(&format!("✔ Set {key} = {}", format_value(&display))));
    }
}

fn handle_reset(paths: &Paths, cwd: &Path, loaded: Loaded, key: Option<&str>, json_out: bool, io: &mut Io) {
    let Some(key) = key else {
        io.eprintln(&chalk::red(&format!("Usage: {APP_NAME} config reset <key>")));
        unknown_hint(io);
        io.code = 1;
        return;
    };
    if !find_setting_def(&loaded, key) {
        io.eprintln(&chalk::red(&format!("Unknown setting: {key}")));
        unknown_hint(io);
        io.code = 1;
        return;
    }
    // 원본 `reset`은 `assertDurableConfigWritable`의 오류를 잡지 않는다: 처리 안 된 예외로 끝난다.
    if let Err(message) = assert_writable(&loaded) {
        io.eprintln(&format!("error: {message}"));
        io.code = 1;
        return;
    }
    let default = default_of(key).cloned();
    let mut patches = loaded.legacy_patches.clone();
    patches.push((key.to_string(), default.clone()));
    if !persist_or_exit(paths, &patches, io) {
        return;
    }
    let _ = (cwd,);
    if json_out {
        let mut out = Map::new();
        out.insert("key".into(), Value::String(key.into()));
        if let Some(v) = default {
            out.insert("value".into(), v);
        }
        io.println(&js_json(&Value::Object(out), None));
    } else {
        io.println(&chalk::green(&format!("✔ Reset {key} to {}", format_value(&default))));
    }
}

fn handle_doctor(loaded: &Loaded, json_out: bool, io: &mut Io) {
    let advisories = collect_advisories(loaded);
    let valid = !loaded.issues.iter().any(|i| i.kind == "invalid");
    if json_out {
        let issues: Vec<Value> = loaded.issues.iter().map(|i| json!({"path": i.path, "kind": i.kind, "detail": i.detail})).collect();
        io.println(&js_json(&json!({"issues": issues, "valid": valid, "advisories": advisories}), Some(2)));
        return;
    }
    if loaded.issues.is_empty() && advisories.is_empty() {
        io.println(&chalk::green("Settings schema is healthy."));
        return;
    }
    for i in &loaded.issues {
        io.println(&format!("{}\t{}\t{}", i.kind, i.path, i.detail));
    }
    for a in &advisories {
        io.println(&chalk::yellow(&format!("advisory\ttask.eager\t{a}")));
    }
}

/// 원본 `collectConfigAdvisories`: 명시적 `task.eager false`가 공급자가 갈린 작업자를 놀리는가(설정의 역할 선택자만 본다: 머리말).
fn collect_advisories(loaded: &Loaded) -> Vec<String> {
    let eager_explicit = get_by_path(&loaded.merged, "task.eager").is_some();
    let configured = setting_get(loaded, "task.eager").and_then(|v| v.as_bool()).unwrap_or(false);
    let provider = |v: Option<&Value>| -> Option<String> {
        let first = match v? {
            Value::String(s) => s.split(',').map(str::trim).find(|p| !p.is_empty())?.to_string(),
            Value::Array(items) => items.iter().filter_map(Value::as_str).flat_map(|s| s.split(',')).map(str::trim).find(|p| !p.is_empty())?.to_string(),
            _ => return None,
        };
        first.find('/').filter(|i| *i > 0).map(|i| first[..i].to_string())
    };
    let default_role = get_by_path(&loaded.merged, "modelRoles.default");
    let Some(default_provider) = provider(default_role) else { return Vec::new() };
    let overrides = setting_get(loaded, "task.agentModelOverrides").unwrap_or(Value::Object(Map::new()));
    let separated: Vec<&str> = ["executor", "planner"].into_iter().filter(|role| provider(overrides.get(*role)).is_some_and(|p| p != default_provider)).collect();
    let eager = configured || (!eager_explicit && !separated.is_empty());
    if eager || separated.is_empty() {
        return Vec::new();
    }
    vec![format!(
        "task.eager is false while {} run on a different provider than the default role; those workers will not be used. Run `{APP_NAME} config set task.eager true` or reset task.eager to delegate by default.",
        separated.join(" and ")
    )]
}

fn init_xdg(io: &mut Io) {
    let home = std::env::var("HOME").unwrap_or_default();
    let pick = |var: &str, fallback: &str| std::env::var(var).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| format!("{home}/{fallback}"));
    let dirs = [
        Path::new(&pick("XDG_DATA_HOME", ".local/share")).join("gjc"),
        Path::new(&pick("XDG_STATE_HOME", ".local/state")).join("gjc"),
        Path::new(&pick("XDG_CACHE_HOME", ".cache")).join("gjc"),
    ];
    for dir in dirs {
        if let Err(e) = std::fs::create_dir_all(&dir) {
            io.eprintln(&format!("error: {e}"));
            io.code = 1;
            return;
        }
        let shown = dir.to_string_lossy().replacen(&home, "~", 1);
        io.println(&format!("Created {shown}"));
    }
    io.println("\nXDG directories initialized.");
    io.println("Ensure XDG_DATA_HOME, XDG_STATE_HOME, and XDG_CACHE_HOME");
    io.println("are set in your shell profile for gjc to use them.");
}

/// 두 칸 들여쓰기 `JSON.stringify`(다른 명령 모듈에서 쓴다).
pub(super) fn js_json_pretty(value: &Value) -> String {
    js_json(value, Some(2))
}

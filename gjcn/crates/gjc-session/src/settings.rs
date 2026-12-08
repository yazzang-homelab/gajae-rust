//! 설정 로딩·병합(계약 §4). 값은 `serde_json::Value`로 보존한다.
//!
//! 우선순위(낮음→높음): 스키마 기본값 < 전역 `<agentDir>/config.yml` < 프로젝트
//! (`<cwd>/.gjc/settings.json` → `<cwd>/.gjc/config.yml`, cwd만 보고 상위 탐색은 하지 않는다) < 런타임 오버라이드.
//! 병합은 `deepMerge`(객체는 재귀, 배열·스칼라는 교체)다. 프로젝트·오버라이드 레이어에서는 전역 전용 키와
//! 거부 키를 제거한다.
//!
//! 미구현:
//! - 설정 저장(디바운스 저장, `SettingsPatch`)과 일회성 마이그레이션(레거시 `settings.json`, `agent.db` 설정 행).
//! - 전체 스키마 기본값 표(여기서는 `defaultThinkingLevel`만 기본값을 가진다) 및 스키마 검증.
//! - config.yml 구문 오류 시의 읽기 전용 모드(경고만 남기고 해당 파일을 건너뛴다).

use crate::paths::Paths;
use serde_json::{Map, Value};
use std::path::Path;
use std::sync::Mutex;

/// 이 프로세스의 런타임 오버라이드(원본 `settings.override(path, value)`/`overrideModelRoles`). 영속하지 않으며
/// `Settings::load`가 읽을 때마다 최상위 계층으로 얹는다(원본은 싱글턴이라 한 번 얹으면 계속 보이는 것과 같다).
static RUNTIME_OVERRIDES: Mutex<Vec<(String, Value)>> = Mutex::new(Vec::new());

/// 점 경로 하나를 이 프로세스 동안 덮어쓴다(같은 경로는 마지막 값이 이긴다).
pub fn set_runtime_override(path: &str, value: Value) {
    let mut all = RUNTIME_OVERRIDES.lock().unwrap_or_else(|e| e.into_inner());
    all.retain(|(p, _)| p != path);
    all.push((path.to_string(), value));
}

/// Session ownership settings (`session.ownership.*`) are global-only as a namespace.
pub const SESSION_OWNERSHIP_SETTINGS_NAMESPACE: &str = "session.ownership";

/// Default `fallback.concurrencyWaitMs` (5 minutes = 300,000 ms).
pub const DEFAULT_FALLBACK_CONCURRENCY_WAIT_MS: u64 = 5 * 60 * 1000;
/// Default `tools.bashOutputTailBytes` (1 KB).
pub const DEFAULT_BASH_OUTPUT_TAIL_BYTES_KB: f64 = 1.0;
/// Default `tools.bashOutputHeadBytes` (0 KB).
pub const DEFAULT_BASH_OUTPUT_HEAD_BYTES_KB: f64 = 0.0;

/// Exact operator-consent refusal when `config.patch` targets `session.ownership` or `session.ownership.*`.
pub const SESSION_OWNERSHIP_PATCH_REFUSAL: &str =
    "Session ownership settings need operator consent: use gjc config set or the config file, not config.patch.";

/// Valid web search provider identifiers including `"keenable"`.
pub const WEB_SEARCH_PROVIDERS: &[&str] = &[
    "auto",
    "anthropic",
    "codex",
    "exa",
    "gemini",
    "perplexity",
    "tavily",
    "brave",
    "kagi",
    "synthetic",
    "parallel",
    "searxng",
    "keenable",
];

/// Updated Gemini web search provider description (OAuth + API key).
pub const GEMINI_WEB_SEARCH_DESCRIPTION: &str =
    "Google Search grounding via Gemini (uses Google API key or OAuth)";

/// Whether `path` targets the global-only `session.ownership` namespace.
pub fn is_session_ownership_settings_path(path: &str) -> bool {
    path == SESSION_OWNERSHIP_SETTINGS_NAMESPACE
        || path.starts_with("session.ownership.")
}

/// Validation issue returned by [`validate_setting_patch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingPatchIssue {
    pub path: String,
    pub detail: String,
}

/// Validate an external (`config.patch`) setting map before any durable write.
pub fn validate_setting_patch(patch: &Map<String, Value>) -> Vec<SettingPatchIssue> {
    let mut issues = Vec::new();
    for (path, value) in patch {
        if path == "modelProfile.default" {
            issues.push(SettingPatchIssue {
                path: path.clone(),
                detail: "Model-profile defaults must be changed through profile selection, not config.patch.".into(),
            });
            continue;
        }
        if path == "modelProfile.ownership" {
            issues.push(SettingPatchIssue {
                path: path.clone(),
                detail: "The versioned model-profile ownership record is internal and cannot be patched generically.".into(),
            });
            continue;
        }
        if is_session_ownership_settings_path(path) {
            issues.push(SettingPatchIssue {
                path: path.clone(),
                detail: SESSION_OWNERSHIP_PATCH_REFUSAL.into(),
            });
            continue;
        }
        if path == "fallback.concurrencyWaitMs" {
            let valid = value.as_f64().is_some_and(|n| n.is_finite() && n >= 0.0);
            if !valid {
                issues.push(SettingPatchIssue {
                    path: path.clone(),
                    detail: "Expected finite number >= 0.".into(),
                });
            }
            continue;
        }
        if path == "tools.bashOutputTailBytes" || path == "tools.bashOutputHeadBytes" {
            let valid = value.as_f64().is_some_and(|n| n.is_finite() && n >= 0.0);
            if !valid {
                issues.push(SettingPatchIssue {
                    path: path.clone(),
                    detail: "Expected number.".into(),
                });
            }
            continue;
        }
        if path == "providers.webSearch" {
            let valid = value.as_str().is_some_and(|s| WEB_SEARCH_PROVIDERS.contains(&s));
            if !valid {
                issues.push(SettingPatchIssue {
                    path: path.clone(),
                    detail: format!("Expected one of: {}.", WEB_SEARCH_PROVIDERS.join(", ")),
                });
            }
            continue;
        }
        if path == "edit.mode" {
            let valid = value.as_str().is_some_and(|s| matches!(s, "auto" | "replace" | "patch" | "vim" | "apply_patch"));
            if !valid {
                issues.push(SettingPatchIssue {
                    path: path.clone(),
                    detail: "Expected one of: auto, replace, patch, vim, apply_patch.".into(),
                });
            }
            continue;
        }
    }
    issues
}

/// 전역 전용 키(프로젝트·오버라이드 레이어에서 삭제).
const GLOBAL_ONLY: &[&str] = &[
    "crashReport.upstream",
    "crashReport.upstreamDsn",
    "paseo.autoImport",
    "ui.language",
    "telemetry.enabled",
    "hindsight.apiUrl",
    "compaction.remoteEndpoint",
    "searxng.endpoint",
    "skills.trustProjectSkills",
    "skills.enablePiProject",
    "edit.blockAutoGenerated",
    "plan.enabled",
];
/// 프로젝트 레이어에서 거부되는 키.
const PROJECT_DENIED: &[&str] = &["task.agentModelOverrides", "clipboard.transport", "clipboard.sshHost", "disabledExtensions"];
const PROJECT_AUTH_KEYS: &[&str] = &["auth.credentialPins", "auth.credentialPinStoreIdentity", "auth.credentialPreferences"];
const PROJECT_NOTIFICATION_ALLOWED: &[&str] = &["terminalBell", "bellOnComplete", "bellOnApproval", "bellOnAsk"];

/// 병합된 설정.
#[derive(Debug, Clone)]
pub struct Settings {
    merged: Value,
    global: Value,
    project: Value,
    warnings: Vec<String>,
}

/// 객체 병합(`deepMerge`). 양쪽이 객체면 재귀, 그 외는 `over`가 통째 교체한다.
pub fn deep_merge(base: &mut Value, over: &Value) {
    if let (Some(b), Value::Object(o)) = (base.as_object_mut(), over) {
        for (k, v) in o {
            match b.get_mut(k) {
                Some(slot) if slot.is_object() && v.is_object() => deep_merge(slot, v),
                _ => {
                    b.insert(k.clone(), v.clone());
                }
            }
        }
        return;
    }
    *base = over.clone();
}

fn get_path<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = v;
    for seg in path.split('.') {
        cur = cur.as_object()?.get(seg)?;
    }
    Some(cur)
}

/// 점 경로의 키를 삭제한다. 삭제했으면 `true`.
fn remove_path(v: &mut Value, path: &str) -> bool {
    let mut segs: Vec<&str> = path.split('.').collect();
    let Some(last) = segs.pop() else { return false };
    let mut cur = v;
    for seg in segs {
        let Some(next) = cur.as_object_mut().and_then(|o| o.get_mut(seg)) else { return false };
        cur = next;
    }
    cur.as_object_mut().is_some_and(|o| o.remove(last).is_some())
}

fn set_path_value(v: &mut Value, path: &str, value: Value) {
    let segs: Vec<&str> = path.split('.').collect();
    if segs.is_empty() {
        return;
    }
    let mut cur = v;
    for seg in &segs[..segs.len() - 1] {
        if !cur.is_object() {
            *cur = Value::Object(Map::new());
        }
        let map = cur.as_object_mut().expect("object");
        cur = map.entry((*seg).to_string()).or_insert_with(|| Value::Object(Map::new()));
    }
    if !cur.is_object() {
        *cur = Value::Object(Map::new());
    }
    if let Some(map) = cur.as_object_mut() {
        map.insert(segs[segs.len() - 1].to_string(), value);
    }
}

/// Put back protected global values that a merged layer erased by replacing an ancestor with a
/// non-object (`null`, a scalar, or an array). Mirrors upstream `restoreProtectedGlobalValues`.
fn restore_protected_global_values(merged: &mut Value, global: &Value, protected_paths: &[&str]) {
    for &path in protected_paths {
        let Some(global_val) = get_path(global, path) else { continue };
        if get_path(merged, path).is_some() {
            continue;
        }
        set_path_value(merged, path, global_val.clone());
    }
}

fn project_protected_paths() -> Vec<&'static str> {
    let mut paths = Vec::with_capacity(GLOBAL_ONLY.len() + 1 + PROJECT_DENIED.len() + PROJECT_AUTH_KEYS.len());
    paths.extend_from_slice(GLOBAL_ONLY);
    paths.push(SESSION_OWNERSHIP_SETTINGS_NAMESPACE);
    paths.extend_from_slice(PROJECT_DENIED);
    paths.extend_from_slice(PROJECT_AUTH_KEYS);
    paths
}

fn runtime_protected_paths() -> Vec<&'static str> {
    let mut paths = Vec::with_capacity(GLOBAL_ONLY.len() + 1);
    paths.extend_from_slice(GLOBAL_ONLY);
    paths.push(SESSION_OWNERSHIP_SETTINGS_NAMESPACE);
    paths
}

fn defaults() -> Value {
    serde_json::json!({
        "defaultThinkingLevel": "high",
        "session": {
            "ownership": {
                "mode": "enforce"
            }
        },
        "fallback": {
            "concurrencyWaitMs": DEFAULT_FALLBACK_CONCURRENCY_WAIT_MS
        },
        "tools": {
            "bashOutputTailBytes": DEFAULT_BASH_OUTPUT_TAIL_BYTES_KB,
            "bashOutputHeadBytes": DEFAULT_BASH_OUTPUT_HEAD_BYTES_KB
        }
    })
}

/// Sanitize a runtime override layer: strip global-only keys, `session.ownership.*`, and malformed sections.
fn sanitize_runtime(layer: &mut Value) {
    for k in GLOBAL_ONLY {
        remove_path(layer, k);
    }
    remove_path(layer, SESSION_OWNERSHIP_SETTINGS_NAMESPACE);
    if let Some(o) = layer.as_object_mut() {
        for section in ["hindsight", "compaction"] {
            if let Some(v) = o.get(section)
                && !v.is_null()
                && !v.is_object()
            {
                o.remove(section);
            }
        }
        if let Some(task) = o.get_mut("task").and_then(Value::as_object_mut)
            && task.get("isolation").is_some_and(|v| !v.is_null() && !v.is_object())
        {
            task.remove("isolation");
        }
    }
}

/// 프로젝트 레이어 정화: 전역 전용·거부 키 제거와 경고.
fn sanitize_project(layer: &mut Value, warnings: &mut Vec<String>) {
    for k in GLOBAL_ONLY.iter().chain(PROJECT_DENIED) {
        remove_path(layer, k);
    }
    remove_path(layer, SESSION_OWNERSHIP_SETTINGS_NAMESPACE);
    let mut auth_removed = false;
    for k in PROJECT_AUTH_KEYS {
        auth_removed |= remove_path(layer, k);
    }
    if auth_removed {
        warnings.push("Settings: ignoring project auth credential pins/preferences; credential selection is global-only".to_string());
    }
    if let Some(n) = layer.as_object_mut().and_then(|o| o.get_mut("notifications")).and_then(Value::as_object_mut) {
        let before = n.len();
        n.retain(|k, _| PROJECT_NOTIFICATION_ALLOWED.contains(&k.as_str()));
        if n.len() != before {
            warnings.push("Settings: ignoring project notification settings".to_string());
        }
    }
    if let Some(o) = layer.as_object_mut() {
        for k in ["clipboard", "searxng"] {
            if o.get(k).is_some_and(|v| !v.is_object()) {
                o.remove(k);
            }
        }
        // Non-object section tolerance (#8034/#8035): drop malformed non-object values while
        // preserving explicit `null` section resets (protected global children are restored after merge).
        for section in ["hindsight", "compaction"] {
            if let Some(v) = o.get(section)
                && !v.is_null()
                && !v.is_object()
            {
                o.remove(section);
            }
        }
        if let Some(task) = o.get_mut("task").and_then(Value::as_object_mut)
            && task.get("isolation").is_some_and(|v| !v.is_null() && !v.is_object())
        {
            task.remove("isolation");
        }
    }
}

/// 설정 파일 하나를 읽는다. 없으면 `None`, 파싱 실패면 경고를 남기고 `None`.
fn read_layer(path: &Path, yaml: bool, warnings: &mut Vec<String>) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    let parsed: Result<Value, String> = if yaml {
        serde_yaml_ng::from_str::<Value>(&text).map_err(|e| e.to_string())
    } else {
        serde_json::from_str::<Value>(&text).map_err(|e| e.to_string())
    };
    match parsed {
        Ok(Value::Object(o)) => Some(Value::Object(o)),
        Ok(Value::Null) => Some(Value::Object(Map::new())),
        Ok(_) | Err(_) => {
            warnings.push(format!("Failed to parse {}", path.display()));
            None
        }
    }
}

impl Settings {
    /// 전역·프로젝트 파일을 읽어 병합한다.
    pub fn load(paths: &Paths, cwd: &Path) -> Settings {
        let mut warnings = Vec::new();
        // 원본은 전역 파일과 합친 프로젝트 레이어를 각각 `#migrateRawSettings`로 옮긴다(옛 테마 이름·`edit.mode: atom` 등).
        let mut global = read_layer(&paths.config_yml(), true, &mut warnings).unwrap_or_else(|| Value::Object(Map::new()));
        crate::settings_migrate::migrate_raw(&mut global, paths.agent_dir());
        let mut project = Value::Object(Map::new());
        if let Some(v) = read_layer(&Paths::project_settings_json(cwd), false, &mut warnings) {
            deep_merge(&mut project, &v);
        }
        if let Some(v) = read_layer(&Paths::project_config_yml(cwd), true, &mut warnings) {
            deep_merge(&mut project, &v);
        }
        crate::settings_migrate::migrate_raw(&mut project, paths.agent_dir());
        sanitize_project(&mut project, &mut warnings);
        let mut settings = Self::from_layers(global, project, warnings);
        let overrides = RUNTIME_OVERRIDES.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for (path, value) in overrides {
            settings = settings.override_path(&path, value);
        }
        settings
    }

    /// 이미 파싱된 계층으로 만든다(`project`는 정화되지 않은 값이어도 된다).
    pub fn from_layers(mut global: Value, mut project: Value, mut warnings: Vec<String>) -> Settings {
        crate::settings_migrate::reconcile_removed_settings(&mut global);
        crate::settings_migrate::reconcile_removed_settings(&mut project);
        sanitize_project(&mut project, &mut warnings);
        let mut merged = defaults();
        deep_merge(&mut merged, &global);
        deep_merge(&mut merged, &project);
        restore_protected_global_values(&mut merged, &global, &project_protected_paths());
        // Ensure default `session.ownership.mode` survives even if project set `session: null` and global omitted it.
        if get_path(&merged, "session.ownership.mode").is_none() {
            set_path_value(&mut merged, "session.ownership.mode", Value::String("enforce".into()));
        }
        Settings { merged, global, project, warnings }
    }

    /// 런타임 오버라이드를 최상위 계층으로 얹는다. 전역 전용·거부 키는 무시된다.
    pub fn with_overrides(mut self, mut overrides: Value) -> Settings {
        crate::settings_migrate::reconcile_removed_settings(&mut overrides);
        sanitize_runtime(&mut overrides);
        sanitize_project(&mut overrides, &mut self.warnings);
        deep_merge(&mut self.merged, &overrides);
        restore_protected_global_values(&mut self.merged, &self.global, &runtime_protected_paths());
        if get_path(&self.merged, "session.ownership.mode").is_none() {
            set_path_value(&mut self.merged, "session.ownership.mode", Value::String("enforce".into()));
        }
        self
    }

    /// 점 경로 하나를 런타임 오버라이드로 얹는다(원본 `settings.override(path, value)`/`overrideModelRoles`). 프로젝트 계층 정화를 거치지 않는다:
    /// 명령줄이 준 값이라 `clipboard.transport`처럼 프로젝트 파일이 못 쓰는 키도 쓸 수 있다. 영속하지 않는다.
    /// 단 `GLOBAL_ONLY` 및 `session.ownership.*` 보호 경로는 런타임 오버라이드로 내릴 수 없다.
    pub fn override_path(mut self, path: &str, value: Value) -> Settings {
        if GLOBAL_ONLY.contains(&path) || is_session_ownership_settings_path(path) {
            return self;
        }
        let mut node = value;
        for seg in path.rsplit('.') {
            let mut map = Map::new();
            map.insert(seg.to_string(), node);
            node = Value::Object(map);
        }
        sanitize_runtime(&mut node);
        deep_merge(&mut self.merged, &node);
        restore_protected_global_values(&mut self.merged, &self.global, &runtime_protected_paths());
        if get_path(&self.merged, "session.ownership.mode").is_none() {
            set_path_value(&mut self.merged, "session.ownership.mode", Value::String("enforce".into()));
        }
        self
    }

    /// Global `session.ownership.mode` setting value (default `"enforce"`).
    pub fn session_ownership_mode(&self) -> &str {
        get_path(&self.global, "session.ownership.mode")
            .and_then(Value::as_str)
            .or_else(|| self.get_str("session.ownership.mode"))
            .unwrap_or("enforce")
    }

    /// Wire this `Settings`' global `session.ownership.mode` into the process-wide
    /// `ownership::mode` setting source hook (used by CLI startup).
    pub fn install_session_ownership_setting_source(&self) {
        let configured = get_path(&self.global, "session.ownership.mode")
            .and_then(Value::as_str)
            .map(str::to_string);
        crate::ownership::mode::set_session_ownership_setting_source(Some(std::sync::Arc::new(
            move |_bypass_cache| configured.clone(),
        )));
    }

    /// Effective `fallback.concurrencyWaitMs` (default `300_000`, finite >= 0).
    pub fn fallback_concurrency_wait_ms(&self) -> u64 {
        self.get("fallback.concurrencyWaitMs")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && *n >= 0.0)
            .map(|n| n.floor() as u64)
            .unwrap_or(DEFAULT_FALLBACK_CONCURRENCY_WAIT_MS)
    }

    /// Effective `tools.bashOutputTailBytes` in KB (default `1.0`).
    pub fn bash_output_tail_bytes_kb(&self) -> f64 {
        self.get("tools.bashOutputTailBytes")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && *n >= 0.0)
            .unwrap_or(DEFAULT_BASH_OUTPUT_TAIL_BYTES_KB)
    }

    /// Effective `tools.bashOutputHeadBytes` in KB (default `0.0`).
    pub fn bash_output_head_bytes_kb(&self) -> f64 {
        self.get("tools.bashOutputHeadBytes")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && *n >= 0.0)
            .unwrap_or(DEFAULT_BASH_OUTPUT_HEAD_BYTES_KB)
    }

    /// 병합된 전체 값(미지의 키 포함).
    pub fn raw(&self) -> &Value {
        &self.merged
    }
    pub fn global_layer(&self) -> &Value {
        &self.global
    }
    pub fn project_layer(&self) -> &Value {
        &self.project
    }
    /// 로딩 중 생긴 경고.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// 점 경로 조회(`"compaction.enabled"`).
    pub fn get(&self, path: &str) -> Option<&Value> {
        get_path(&self.merged, path)
    }
    pub fn get_str(&self, path: &str) -> Option<&str> {
        self.get(path).and_then(Value::as_str)
    }
    pub fn get_bool(&self, path: &str) -> Option<bool> {
        self.get(path).and_then(Value::as_bool)
    }
    pub fn get_i64(&self, path: &str) -> Option<i64> {
        self.get(path).and_then(Value::as_i64)
    }
    /// 사용자·프로젝트가 값을 명시했는가(기본값은 제외).
    pub fn has_explicit(&self, path: &str) -> bool {
        get_path(&self.global, path).is_some() || get_path(&self.project, path).is_some()
    }

    /// `modelRoles.<role>`의 첫 selector(문자열 또는 문자열 배열). 원본 `selectorChain`처럼
    /// 콤마로 이은 선택지는 첫 항목이 현재 값이다.
    pub fn model_role(&self, role: &str) -> Option<&str> {
        match self.get("modelRoles")?.as_object()?.get(role)? {
            Value::String(s) => s.split(',').map(str::trim).find(|p| !p.is_empty()),
            Value::Array(a) => a.iter().filter_map(Value::as_str).flat_map(|s| s.split(',').map(str::trim)).find(|p| !p.is_empty()),
            _ => None,
        }
    }
    /// 원본 `normalizeModelSelectorValue`: 선택지 값 하나를 항목 목록으로 정규화한다(문자열은 콤마로 나누고
    /// 각 항목을 트림, 배열은 항목별로 펼쳐 같은 규칙을 적용한다).
    fn selector_chain(value: Option<&Value>) -> Vec<String> {
        match value {
            Some(Value::String(s)) => s.split(',').map(str::trim).filter(|p| !p.is_empty()).map(str::to_string).collect(),
            Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).flat_map(|s| s.split(',').map(str::trim).filter(|p| !p.is_empty()).map(str::to_string)).collect(),
            _ => Vec::new(),
        }
    }

    /// `modelRoles.<role>`의 관리형 폴백 사슬 전체(원본 `#defaultFallbackChain`의 settingsEntries):
    /// `modelRoles.<role>` 정규화 값에 레거시 `retry.fallbackChains.<role>` 꼬리를 dedup해 붙인다
    /// (원본 `Settings#migrateRetryFallbackChains`의 머지 결과와 같다). 꼬리만 있고 머리가 없으면 꼬리는 무시된다.
    pub fn model_role_chain(&self, role: &str) -> Vec<String> {
        let primary = Self::selector_chain(self.get("modelRoles").and_then(|r| r.as_object()).and_then(|r| r.get(role)));
        let tail = Self::selector_chain(self.get("retry.fallbackChains").and_then(|r| r.as_object()).and_then(|r| r.get(role)));
        if primary.is_empty() || tail.is_empty() {
            return primary;
        }
        let mut chain = primary;
        for s in tail {
            if !chain.contains(&s) {
                chain.push(s);
            }
        }
        chain
    }

    /// 원본의 `retry.fallbackRevertPolicy`는 글로벌 `retry.fallbackChains`가 프로젝트·오버라이드 계층의
    /// `modelRoles`에 이주해 글로벌에 남았을 때만 살아남는다(그 외에는 이주기가 지운다 → 스키마 기본값 `cooldown-expiry`).
    /// 살아 있는지는 세 계층 값으로 판정한다.
    /// 이 실행기에는 오버라이드 계층이 따로 없으므로(런타임 오버라이드는 merged에만 녹는다) 프로젝트 소유 조건만 본다.
    pub fn fallback_revert_policy(&self) -> &str {
        fn get<'a>(layer: &'a Value, path: &str) -> Option<&'a Value> {
            get_path(layer, path)
        }
        let chains = get(&self.global, "retry.fallbackChains").and_then(Value::as_object);
        let retained = chains.is_some_and(|c| {
            c.keys().any(|role| {
                get(&self.project, &format!("modelRoles.{role}")).is_some() || get(&self.project, &format!("retry.fallbackChains.{role}")).is_some()
            })
        });
        if !retained {
            return "cooldown-expiry";
        }
        self.get_str("retry.fallbackRevertPolicy").unwrap_or("cooldown-expiry")
    }
    /// 기본 모델 selector(`modelRoles.default`).
    pub fn default_model(&self) -> Option<&str> {
        self.model_role("default")
    }
    /// 기본 thinking 수준. 명시하지 않았으면 스키마 기본 `"high"`.
    pub fn default_thinking_level(&self) -> &str {
        self.get_str("defaultThinkingLevel").unwrap_or("high")
    }
    /// 문자열 배열 설정. 경로 범위 객체 항목은 cwd가 접두에 속할 때만 값을 펼친다.
    pub fn string_list(&self, key: &str, cwd: &Path, home: &Path) -> Vec<String> {
        let Some(Value::Array(items)) = self.get(key) else { return Vec::new() };
        let mut out = Vec::new();
        for item in items {
            match item {
                Value::String(s) => out.push(s.clone()),
                Value::Object(o) => {
                    let prefixes = ["path", "paths", "pathPrefix", "pathPrefixes"]
                        .iter()
                        .filter_map(|k| o.get(*k))
                        .flat_map(|v| match v {
                            Value::String(s) => vec![s.as_str()],
                            Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
                            _ => Vec::new(),
                        })
                        .collect::<Vec<_>>();
                    let applies = prefixes.iter().any(|p| {
                        let expanded = match p.strip_prefix("~/") {
                            Some(rest) => home.join(rest),
                            None if *p == "~" => home.to_path_buf(),
                            None => Path::new(p).to_path_buf(),
                        };
                        cwd.starts_with(expanded)
                    });
                    if applies {
                        for k in ["values", "items", "models", "providers"] {
                            if let Some(Value::Array(a)) = o.get(k) {
                                out.extend(a.iter().filter_map(Value::as_str).map(str::to_string));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        out
    }
    pub fn enabled_models(&self, cwd: &Path, home: &Path) -> Vec<String> {
        self.string_list("enabledModels", cwd, home)
    }
    pub fn disabled_providers(&self, cwd: &Path, home: &Path) -> Vec<String> {
        self.string_list("disabledProviders", cwd, home)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn setup() -> (tempfile::TempDir, Paths, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_agent_dir(tmp.path().join(".gjc").join("agent"));
        fs::create_dir_all(paths.agent_dir()).unwrap();
        let cwd = tmp.path().join("proj");
        fs::create_dir_all(cwd.join(".gjc")).unwrap();
        (tmp, paths, cwd)
    }

    #[test]
    fn 우선순위는_기본값_전역_settings_json_config_yml_순으로_덮는다() {
        let (_t, paths, cwd) = setup();
        fs::write(
            paths.config_yml(),
            "defaultThinkingLevel: low\nmodelRoles:\n  default: a/one\n  smol: a/two\ncompaction:\n  enabled: true\n  threshold: 5\nextraUnknown: {x: 1}\n",
        )
        .unwrap();
        fs::write(cwd.join(".gjc/settings.json"), r#"{"modelRoles":{"default":"b/three"},"compaction":{"threshold":7}}"#).unwrap();
        fs::write(cwd.join(".gjc/config.yml"), "compaction:\n  threshold: 9\n").unwrap();
        let s = Settings::load(&paths, &cwd);
        assert_eq!(s.default_model(), Some("b/three"));
        assert_eq!(s.model_role("smol"), Some("a/two"), "객체는 재귀 병합");
        assert_eq!(s.get_i64("compaction.threshold"), Some(9), "config.yml이 settings.json을 덮는다");
        assert_eq!(s.get_bool("compaction.enabled"), Some(true));
        assert_eq!(s.default_thinking_level(), "low");
        assert_eq!(s.raw()["extraUnknown"]["x"], 1, "모르는 키도 보존");
        assert!(s.warnings().is_empty());
    }

    #[test]
    fn 기본_thinking은_high이고_명시_여부를_구분한다() {
        let (_t, paths, cwd) = setup();
        let s = Settings::load(&paths, &cwd);
        assert_eq!(s.default_thinking_level(), "high");
        assert!(!s.has_explicit("defaultThinkingLevel"));
        assert_eq!(s.default_model(), None);
    }

    #[test]
    fn 배열은_교체되고_모델_역할_배열은_첫_selector를_쓴다() {
        let s = Settings::from_layers(
            json!({"enabledModels":["a","b"],"modelRoles":{"default":["x/y:high","z/w"]}}),
            json!({"enabledModels":["c"]}),
            Vec::new(),
        );
        assert_eq!(s.get("enabledModels"), Some(&json!(["c"])));
        assert_eq!(s.default_model(), Some("x/y:high"));
    }

    #[test]
    fn 프로젝트_레이어의_전역_전용_키와_거부_키는_제거되고_경고한다() {
        let (_t, paths, cwd) = setup();
        fs::write(paths.config_yml(), "ui:\n  language: ko\nclipboard:\n  transport: osc52\n").unwrap();
        fs::write(
            cwd.join(".gjc/config.yml"),
            "ui:\n  language: en\nclipboard:\n  transport: x\n  other: 1\ndisabledExtensions: [a]\nauth:\n  credentialPins: {p: 1}\nnotifications:\n  terminalBell: true\n  command: evil\nsearxng: 5\n",
        )
        .unwrap();
        let s = Settings::load(&paths, &cwd);
        assert_eq!(s.get_str("ui.language"), Some("ko"));
        assert_eq!(s.get_str("clipboard.transport"), Some("osc52"));
        assert_eq!(s.get_i64("clipboard.other"), Some(1));
        assert!(s.get("disabledExtensions").is_none());
        assert!(s.get("auth.credentialPins").is_none());
        assert_eq!(s.get_bool("notifications.terminalBell"), Some(true));
        assert!(s.get("notifications.command").is_none());
        assert!(s.get("searxng").is_none(), "객체가 아닌 searxng는 부모째 삭제");
        assert!(s.warnings().contains(&"Settings: ignoring project notification settings".to_string()));
        assert!(s.warnings().iter().any(|w| w.contains("credential selection is global-only")));
    }

    #[test]
    fn 파싱_실패한_파일은_건너뛰고_경고한다() {
        let (_t, paths, cwd) = setup();
        fs::write(paths.config_yml(), "a: [1\n").unwrap();
        fs::write(cwd.join(".gjc/settings.json"), "{깨짐").unwrap();
        let s = Settings::load(&paths, &cwd);
        assert_eq!(s.warnings().len(), 2);
        assert!(s.warnings()[0].starts_with("Failed to parse "));
        assert_eq!(s.default_thinking_level(), "high");
    }

    #[test]
    fn 오버라이드가_최상위이고_전역_전용_키는_무시된다() {
        let s = Settings::from_layers(json!({"ui":{"language":"ko"},"a":1}), json!({}), Vec::new())
            .with_overrides(json!({"a":2,"ui":{"language":"en"}}));
        assert_eq!(s.get_i64("a"), Some(2));
        assert_eq!(s.get_str("ui.language"), Some("ko"));
    }

    #[test]
    fn 경로_범위_enabled_models는_cwd가_접두일_때만_적용된다() {
        let s = Settings::from_layers(
            json!({"enabledModels":["g/all",{"pathPrefix":"/work/a","models":["a/only"]},{"paths":["~/b"],"values":["b/only"]}]}),
            json!({}),
            Vec::new(),
        );
        let home = Path::new("/home/u");
        assert_eq!(s.enabled_models(Path::new("/work/a/sub"), home), ["g/all", "a/only"]);
        assert_eq!(s.enabled_models(Path::new("/home/u/b"), home), ["g/all", "b/only"]);
        assert_eq!(s.enabled_models(Path::new("/work/ab"), home), ["g/all"]);
    }

    #[test]
    fn restore_protected_global_values_survives_non_object_ancestor_replacement() {
        let global = json!({
            "session": { "ownership": { "mode": "enforce" } },
            "hindsight": { "apiUrl": "https://global.invalid", "scoping": "global" },
            "compaction": { "remoteEndpoint": "https://compact.invalid", "enabled": true },
            "auth": { "credentialPins": { "anthropic": 7 } },
            "ui": { "language": "ko" }
        });
        // Project tries to wipe ancestors with null / scalar / array.
        let project = json!({
            "session": null,
            "hindsight": null,
            "compaction": "bad-scalar",
            "auth": 42,
            "ui": ["not-an-object"]
        });
        let s = Settings::from_layers(global, project, Vec::new());
        assert_eq!(s.get_str("session.ownership.mode"), Some("enforce"));
        assert_eq!(s.get_str("hindsight.apiUrl"), Some("https://global.invalid"));
        assert!(s.get("hindsight.scoping").is_none(), "explicit null resets non-protected sibling");
        assert_eq!(s.get_str("compaction.remoteEndpoint"), Some("https://compact.invalid"));
        assert_eq!(s.get_bool("compaction.enabled"), Some(true), "malformed scalar section was dropped");
        assert_eq!(s.get("auth.credentialPins"), Some(&json!({ "anthropic": 7 })));
        assert_eq!(s.get_str("ui.language"), Some("ko"));

        // Runtime layer also cannot lower session.ownership.mode or replace `session` with null.
        let s2 = s.override_path("session.ownership.mode", json!("off")).with_overrides(json!({"session": null}));
        assert_eq!(s2.get_str("session.ownership.mode"), Some("enforce"));
    }

    #[test]
    fn validate_setting_patch_refuses_session_ownership_and_accepts_new_keys() {
        let bad: Map<String, Value> = serde_json::from_value(json!({
            "session.ownership.mode": "off",
            "session.ownership": { "mode": "off" },
            "fallback.concurrencyWaitMs": -1
        }))
        .unwrap();
        let issues = validate_setting_patch(&bad);
        assert_eq!(issues.len(), 3);
        assert!(issues.iter().any(|i| i.path == "session.ownership.mode" && i.detail == SESSION_OWNERSHIP_PATCH_REFUSAL));
        assert!(issues.iter().any(|i| i.path == "session.ownership" && i.detail == SESSION_OWNERSHIP_PATCH_REFUSAL));
        assert!(issues.iter().any(|i| i.path == "fallback.concurrencyWaitMs"));

        let good: Map<String, Value> = serde_json::from_value(json!({
            "fallback.concurrencyWaitMs": 300000,
            "tools.bashOutputTailBytes": 2.5,
            "tools.bashOutputHeadBytes": 0,
            "providers.webSearch": "keenable",
            "edit.mode": "auto"
        }))
        .unwrap();
        assert!(validate_setting_patch(&good).is_empty());
    }

    #[test]
    fn defaults_include_ownership_concurrency_wait_and_bash_output_caps() {
        let s = Settings::from_layers(json!({}), json!({}), Vec::new());
        assert_eq!(s.session_ownership_mode(), "enforce");
        assert_eq!(s.fallback_concurrency_wait_ms(), 300_000);
        assert_eq!(s.bash_output_tail_bytes_kb(), 1.0);
        assert_eq!(s.bash_output_head_bytes_kb(), 0.0);
    }
}

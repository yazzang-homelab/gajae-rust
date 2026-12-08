//! edit 모드 해석기와 파일 표시 모드. 원본 `utils/edit-mode.ts`·`utils/file-display-mode.ts`를 그대로 옮겼다.
//!
//! 우선순위(원본 `resolveEditModeDetails`): `GJC_EDIT_VARIANT`/`PI_EDIT_VARIANT` 환경 변수(무효 값은 오류) →
//! 맞는 `edit.modelVariants` 규칙(무효 값은 오류) → `auto`가 아닌 `edit.mode` 설정 → 모델 계열 → `replace`.
//! 모델 카탈로그 추천(`getCatalogEditMode`)은 원본도 연결하지 않은 확장 지점이라 없다.
//!
//! [`EditModeContext`]는 edit·read·search·write 도구가 같이 쥐는 공유 상태다. 모델이 바뀌면 [`EditModeContext::set_model`]만
//! 부르면 되고, 도구는 설명·스키마·표시 형식을 호출 때마다 다시 해석한다(원본 `EditTool.description`·`parameters` getter와 같다).

use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};

use regex::Regex;
use serde_json::Value;

/// 실행할 수 있는 edit 모드(원본 `EditMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EditMode {
    /// 기본 편집 모드(원본 `DEFAULT_EDIT_MODE`).
    #[default]
    Replace,
    Patch,
    Vim,
    ApplyPatch,
}

/// 원본 `EDIT_MODES` 순서(`Object.keys(EDIT_MODE_IDS)`): 오류 문구에 이 차례로 나온다.
pub const EDIT_MODES: [EditMode; 4] = [EditMode::ApplyPatch, EditMode::Patch, EditMode::Replace, EditMode::Vim];

impl EditMode {
    /// 설정·환경 변수에 쓰는 이름.
    pub fn id(self) -> &'static str {
        match self {
            EditMode::Replace => "replace",
            EditMode::Patch => "patch",
            EditMode::Vim => "vim",
            EditMode::ApplyPatch => "apply_patch",
        }
    }
}

/// 원본 `normalizeEditMode`: 빈 값과 모르는 이름은 `None`.
pub fn normalize_edit_mode(mode: &str) -> Option<EditMode> {
    EDIT_MODES.iter().copied().find(|m| !mode.is_empty() && m.id() == mode)
}

/// 원본 `ModelEditFamily`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelEditFamily {
    Gpt,
    Codex,
    Claude,
    Deepseek,
    Qwen,
    Minimax,
    Glm,
    Kimi,
    Unknown,
}

impl ModelEditFamily {
    /// 원본 `FAMILY_EDIT_MODES`; `Unknown`은 `None`.
    pub fn builtin_mode(self) -> Option<EditMode> {
        match self {
            ModelEditFamily::Gpt | ModelEditFamily::Codex => Some(EditMode::ApplyPatch),
            ModelEditFamily::Claude | ModelEditFamily::Deepseek | ModelEditFamily::Qwen | ModelEditFamily::Minimax | ModelEditFamily::Glm | ModelEditFamily::Kimi => Some(EditMode::Replace),
            ModelEditFamily::Unknown => None,
        }
    }
}

fn family_regex(pattern: &str) -> Regex {
    // 원본 정규식의 `\d`·`\w`는 ASCII 전용이라 문자 집합으로 풀어 쓴다.
    Regex::new(pattern).expect("edit family regex")
}

static CODEX: LazyLock<Regex> = LazyLock::new(|| family_regex(r"^codex(?:$|[-_.0-9])|^(?:gpt|(?:duo-chat|openai)-gpt)-[0-9]+(?:[-_.][A-Za-z0-9_]+)*[-_.]codex(?:$|[-_.0-9])"));
static GPT: LazyLock<Regex> = LazyLock::new(|| {
    family_regex(r"^(?:gpt-[0-9]+(?:$|[-_.])|gpt-oss(?:$|[-_.0-9])|chatgpt(?:$|[-_.][0-9]))|(?:^|\.)openai\.(?:gpt|chatgpt)(?:$|[-_.0-9])")
});
static CLAUDE: LazyLock<Regex> = LazyLock::new(|| family_regex(r"^claude(?:$|[-_.0-9])|(?:^|\.)anthropic\.claude(?:$|[-_.0-9])"));
static DEEPSEEK: LazyLock<Regex> = LazyLock::new(|| family_regex(r"^deepseek(?:$|[-_.0-9])|(?:^|\.)deepseek(?:$|[-_.0-9])"));
static QWEN: LazyLock<Regex> = LazyLock::new(|| family_regex(r"^qwen(?:$|[-_.0-9])|(?:^|\.)qwen\.qwen(?:$|[-_.0-9])"));
static MINIMAX: LazyLock<Regex> = LazyLock::new(|| family_regex(r"^minimax(?:$|[-_.0-9])"));
static GLM: LazyLock<Regex> = LazyLock::new(|| family_regex(r"^glm(?:$|[-_.0-9])"));
static KIMI: LazyLock<Regex> = LazyLock::new(|| family_regex(r"^(?:kimi|moonshot)(?:$|[-_.0-9])"));

/// 원본 `detectModelEditFamily`: 공급자 접두를 무시하고 마지막 경로 조각만 본다.
pub fn detect_model_edit_family(model_id: Option<&str>) -> ModelEditFamily {
    let Some(model_id) = model_id.filter(|m| !m.is_empty()) else { return ModelEditFamily::Unknown };
    let normalized = crate::js_trim(model_id).to_lowercase();
    let model = normalized.split('/').rfind(|s| !s.is_empty()).unwrap_or(&normalized);
    let table: [(&LazyLock<Regex>, ModelEditFamily); 8] = [
        (&CODEX, ModelEditFamily::Codex),
        (&GPT, ModelEditFamily::Gpt),
        (&CLAUDE, ModelEditFamily::Claude),
        (&DEEPSEEK, ModelEditFamily::Deepseek),
        (&QWEN, ModelEditFamily::Qwen),
        (&MINIMAX, ModelEditFamily::Minimax),
        (&GLM, ModelEditFamily::Glm),
        (&KIMI, ModelEditFamily::Kimi),
    ];
    table.iter().find(|(re, _)| re.is_match(model)).map_or(ModelEditFamily::Unknown, |(_, f)| *f)
}

/// 원본 `EditModeSource`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditModeSource {
    Environment,
    ModelOverride,
    Setting,
    BuiltinFamily,
    Fallback,
}

/// 원본 `ResolvedEditModeDetails`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedEditMode {
    pub mode: EditMode,
    pub source: EditModeSource,
    pub model_id: Option<String>,
    pub family: Option<ModelEditFamily>,
    pub matched_rule: Option<String>,
}

/// 원본 `UNSAFE_EDIT_VARIANT_PATTERNS`.
const UNSAFE_VARIANT_PATTERNS: [&str; 3] = ["__proto__", "constructor", "prototype"];

/// edit 모드 해석에 쓰는 설정 한 벌(원본 `settings.get("edit.mode")` 등).
#[derive(Debug, Clone, PartialEq)]
pub struct EditSettings {
    /// `edit.mode`(기본 `auto`). 원본은 문자열이 아니면 무시한다.
    pub mode: Option<String>,
    /// `edit.modelVariants`: (패턴, 값) 순서 그대로. 값은 JS `String(value)`로 이미 바꾼 것이다.
    pub model_variants: Vec<(String, String)>,
    /// `readLineNumbers`(기본 false).
    pub read_line_numbers: bool,
    /// `edit.fuzzyMatch`(기본 true).
    pub fuzzy_match: bool,
    /// `edit.fuzzyThreshold`(기본 0.95).
    pub fuzzy_threshold: f64,
    /// `read.summarize.*`·`read.summaryMaxBytes`.
    pub read_summary: ReadSummarySettings,
    /// `fetch.enabled`(기본 true): 꺼지면 read가 URL을 읽지 않는다.
    pub fetch_enabled: bool,
    /// 원본 `images.autoResize`(기본 true): read 도구가 읽은 이미지를 줄인다.
    pub auto_resize_images: bool,
}

/// read의 구조 요약 설정(원본 `read.summarize.enabled`·`prose`·`minBodyLines`·`minCommentLines`, `read.summaryMaxBytes`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReadSummarySettings {
    /// `read.summarize.enabled`(기본 true).
    pub enabled: bool,
    /// `read.summarize.prose`(기본 false): 켜면 Markdown·텍스트도 요약한다.
    pub prose: bool,
    /// `read.summarize.minBodyLines`(기본 4).
    pub min_body_lines: u32,
    /// `read.summarize.minCommentLines`(기본 6).
    pub min_comment_lines: u32,
    /// `read.summaryMaxBytes`(KB, 기본 20).
    pub max_kib: f64,
}

impl Default for ReadSummarySettings {
    fn default() -> Self {
        Self { enabled: true, prose: false, min_body_lines: 4, min_comment_lines: 6, max_kib: 20.0 }
    }
}

impl Default for EditSettings {
    fn default() -> Self {
        Self { mode: None, model_variants: Vec::new(), read_line_numbers: false, fuzzy_match: true, fuzzy_threshold: crate::fuzzy::DEFAULT_FUZZY_THRESHOLD, read_summary: ReadSummarySettings::default(), fetch_enabled: true, auto_resize_images: true }
    }
}

/// JS `String(value)`.
fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        Value::Array(a) => a.iter().map(|x| if x.is_null() { String::new() } else { js_string(x) }).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
        other => other.to_string(),
    }
}

impl EditSettings {
    /// 병합된 설정 객체(`edit.*`, `readLineNumbers`)에서 읽는다. `get`은 점 경로 조회다.
    pub fn from_lookup<'a>(get: impl Fn(&str) -> Option<&'a Value>) -> Self {
        let mut s = Self { mode: get("edit.mode").and_then(Value::as_str).map(str::to_string), ..Self::default() };
        // 원본 `#editModelVariants`: 평범한 객체만 받는다.
        if let Some(Value::Object(map)) = get("edit.modelVariants") {
            s.model_variants = map.iter().map(|(k, v)| (k.clone(), js_string(v))).collect();
        }
        s.read_line_numbers = get("readLineNumbers").and_then(Value::as_bool) == Some(true);
        if let Some(b) = get("edit.fuzzyMatch").and_then(Value::as_bool) {
            s.fuzzy_match = b;
        }
        if let Some(t) = get("edit.fuzzyThreshold").and_then(Value::as_f64) {
            s.fuzzy_threshold = t;
        }
        if let Some(b) = get("read.summarize.enabled").and_then(Value::as_bool) {
            s.read_summary.enabled = b;
        }
        if let Some(b) = get("read.summarize.prose").and_then(Value::as_bool) {
            s.read_summary.prose = b;
        }
        // 숫자 설정은 정수로 받는다(음수·소수는 기본값).
        if let Some(n) = get("read.summarize.minBodyLines").and_then(Value::as_u64) {
            s.read_summary.min_body_lines = n.min(u32::MAX as u64) as u32;
        }
        if let Some(n) = get("read.summarize.minCommentLines").and_then(Value::as_u64) {
            s.read_summary.min_comment_lines = n.min(u32::MAX as u64) as u32;
        }
        if let Some(b) = get("fetch.enabled").and_then(Value::as_bool) {
            s.fetch_enabled = b;
        }
        if let Some(b) = get("images.autoResize").and_then(Value::as_bool) {
            s.auto_resize_images = b;
        }
        if let Some(n) = get("read.summaryMaxBytes").and_then(Value::as_f64).filter(|n| n.is_finite()) {
            s.read_summary.max_kib = n;
        }
        s
    }

    /// 원본 `matchEditVariantForModel`: 모델 문자열이 패턴을 포함하는 첫 규칙.
    fn match_variant(&self, model: Option<&str>) -> Option<(&str, &str)> {
        let model = model.filter(|m| !m.is_empty())?;
        self.model_variants.iter().find(|(p, _)| !UNSAFE_VARIANT_PATTERNS.contains(&p.as_str()) && model.contains(p.as_str())).map(|(p, v)| (p.as_str(), v.as_str()))
    }
}

/// 원본 `resolveForcedEnvEditMode`: 환경 변수 강제. 비었거나 `auto`면 `None`, 무효 값은 오류.
pub fn resolve_forced_env_edit_mode() -> Result<Option<EditMode>, String> {
    let raw = ["GJC_EDIT_VARIANT", "PI_EDIT_VARIANT"].iter().find_map(|k| std::env::var(k).ok().map(|v| crate::js_trim(&v).to_string()).filter(|v| !v.is_empty()));
    match raw {
        None => Ok(None),
        Some(raw) if raw == "auto" => Ok(None),
        Some(raw) => normalize_edit_mode(&raw).map(Some).ok_or_else(|| format!("Invalid GJC_EDIT_VARIANT: {raw}")),
    }
}

/// 원본 `resolveEditModeDetails`.
pub fn resolve_edit_mode_details(settings: &EditSettings, model_id: Option<&str>) -> Result<ResolvedEditMode, String> {
    let model = model_id.map(str::to_string);
    if let Some(mode) = resolve_forced_env_edit_mode()? {
        return Ok(ResolvedEditMode { mode, source: EditModeSource::Environment, model_id: model, family: None, matched_rule: None });
    }
    if let Some((pattern, value)) = settings.match_variant(model_id) {
        let Some(mode) = normalize_edit_mode(value) else {
            let expected = EDIT_MODES.iter().map(|m| m.id()).collect::<Vec<_>>().join(", ");
            return Err(format!("Invalid edit.modelVariants value \"{value}\" for pattern \"{pattern}\" (expected one of: {expected})"));
        };
        return Ok(ResolvedEditMode { mode, source: EditModeSource::ModelOverride, model_id: model, family: None, matched_rule: Some(pattern.to_string()) });
    }
    if let Some(setting) = settings.mode.as_deref().filter(|s| !s.is_empty() && *s != "auto")
        && let Some(mode) = normalize_edit_mode(setting)
    {
        return Ok(ResolvedEditMode { mode, source: EditModeSource::Setting, model_id: model, family: None, matched_rule: None });
    }
    let family = detect_model_edit_family(model_id);
    if let Some(mode) = family.builtin_mode() {
        return Ok(ResolvedEditMode { mode, source: EditModeSource::BuiltinFamily, model_id: model, family: Some(family), matched_rule: None });
    }
    Ok(ResolvedEditMode { mode: EditMode::Replace, source: EditModeSource::Fallback, model_id: model, family: Some(family), matched_rule: None })
}

/// 원본 `FileDisplayMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileDisplayMode {
    pub line_numbers: bool,
    /// Wave 1 compat shim for `gjc-cli/src/runtime.rs` (#8103: always `false`; drop in Wave 2).
    pub hash_lines: bool,
}

impl FileDisplayMode {
    pub const fn new(line_numbers: bool) -> Self {
        Self { line_numbers, hash_lines: false }
    }
}

/// 원본 `resolveFileDisplayMode`의 호출 옵션.
#[derive(Debug, Clone, Copy, Default)]
pub struct DisplayOptions {
    /// `:raw` 읽기.
    pub raw: bool,
    /// 내부 URL 등 고칠 길이 없는 출처.
    pub immutable: bool,
}

/// 읽기·검색 도구 설명의 표시 모드별 변형 캐시.
pub(crate) type DescriptionCache = [OnceLock<String>; 2];

/// 원본 `read.md`·`search.md`는 표시 모드에 따라 줄 번호 설명 줄만 다르다:
/// 줄 번호가 켜져 있으면 `anchor_marker` 줄을 `numbers_bullet`로 바꾸고, 꺼져 있으면 그 줄을 뺀다.
pub(crate) fn display_description(cache: &'static DescriptionCache, base: &'static str, anchor_marker: &str, numbers_bullet: &str, display: FileDisplayMode) -> &'static str {
    let index = usize::from(!display.line_numbers);
    cache[index].get_or_init(|| {
        let mut out: Vec<&str> = Vec::new();
        for line in base.split('\n') {
            if line.starts_with(anchor_marker) {
                if index == 0 {
                    out.push(numbers_bullet);
                }
            } else {
                out.push(line);
            }
        }
        out.join("\n")
    })
}

#[derive(Debug)]
struct Inner {
    settings: EditSettings,
    model: Option<String>,
    has_edit_tool: bool,
}

/// edit 모드 해석에 필요한 세션 상태(설정·현재 모델·edit 도구 유무)를 도구들이 같이 쥔다.
#[derive(Debug)]
pub struct EditModeContext {
    inner: Mutex<Inner>,
}

impl Default for EditModeContext {
    fn default() -> Self {
        Self { inner: Mutex::new(Inner { settings: EditSettings::default(), model: None, has_edit_tool: true }) }
    }
}

impl EditModeContext {
    pub fn new(settings: EditSettings, model: Option<String>) -> Arc<Self> {
        Arc::new(Self { inner: Mutex::new(Inner { settings, model, has_edit_tool: true }) })
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 현재 모델을 바꾼다(`공급자/id`, 원본 `formatModelString`). 도구 설명은 다음 조회 때 다시 맞춰진다.
    pub fn set_model(&self, model: Option<String>) {
        self.inner().model = model;
    }

    pub fn model(&self) -> Option<String> {
        self.inner().model.clone()
    }

    /// edit 도구가 이 세션에 있는가. 없으면 해시 앵커를 쓰지 않는다(원본 `session.hasEditTool`).
    pub fn set_has_edit_tool(&self, has: bool) {
        self.inner().has_edit_tool = has;
    }

    pub fn settings(&self) -> EditSettings {
        self.inner().settings.clone()
    }

    /// 지금 모델·설정·환경에서의 edit 모드.
    pub fn resolve_details(&self) -> Result<ResolvedEditMode, String> {
        let inner = self.inner();
        resolve_edit_mode_details(&inner.settings, inner.model.as_deref())
    }

    /// 해석에 실패하면(무효 환경 변수·무효 규칙) 원본은 던진다. 시작 때 한 번 검사하는 데 쓴다.
    pub fn resolve(&self) -> Result<EditMode, String> {
        self.resolve_details().map(|d| d.mode)
    }

    /// 설명·스키마 조회처럼 오류를 낼 수 없는 자리: 실패하면 기본 replace.
    pub fn mode_or_default(&self) -> EditMode {
        self.resolve().unwrap_or_default()
    }

    /// 원본 `resolveFileDisplayMode`.
    pub fn display(&self, options: DisplayOptions) -> FileDisplayMode {
        let inner = self.inner();
        FileDisplayMode::new(!options.raw && inner.settings.read_line_numbers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 환경 변수를 만지는 시험은 서로 겹치지 않게 줄 세운다.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn lock() -> MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn clear_env() {
        // SAFETY: 시험은 ENV_LOCK으로 직렬화되어 있다.
        unsafe {
            std::env::remove_var("GJC_EDIT_VARIANT");
            std::env::remove_var("PI_EDIT_VARIANT");
        }
    }

    fn settings(v: Value) -> EditSettings {
        EditSettings::from_lookup(|path| {
            let mut cur = &v;
            for part in path.split('.') {
                cur = cur.get(part)?;
            }
            Some(cur)
        })
    }

    #[test]
    fn family_detection_follows_original_regexes() {
        let f = |m: &str| detect_model_edit_family(Some(m));
        assert_eq!(f("claude-sonnet-4"), ModelEditFamily::Claude);
        assert_eq!(f("anthropic/claude-opus-4-1"), ModelEditFamily::Claude);
        assert_eq!(f("us.anthropic.claude-sonnet-4"), ModelEditFamily::Claude);
        assert_eq!(f("openrouter/openai/gpt-5.4"), ModelEditFamily::Gpt);
        assert_eq!(f("gpt-oss-120b"), ModelEditFamily::Gpt);
        assert_eq!(f("chatgpt-4o"), ModelEditFamily::Gpt);
        assert_eq!(f("gpt-5.3-codex"), ModelEditFamily::Codex);
        assert_eq!(f("codex-mini"), ModelEditFamily::Codex);
        assert_eq!(f("openai.gpt-4"), ModelEditFamily::Gpt);
        assert_eq!(f("DeepSeek-V3"), ModelEditFamily::Deepseek);
        assert_eq!(f("qwen3-coder"), ModelEditFamily::Qwen);
        assert_eq!(f("MiniMax-M2"), ModelEditFamily::Minimax);
        assert_eq!(f("glm-4.6"), ModelEditFamily::Glm);
        assert_eq!(f("moonshot-v1"), ModelEditFamily::Kimi);
        assert_eq!(f("kimi-k2"), ModelEditFamily::Kimi);
        // 마지막 조각만 본다: 임의 부분 문자열은 추측하지 않는다.
        assert_eq!(f("my-claude-thing"), ModelEditFamily::Unknown);
        assert_eq!(f("gpt"), ModelEditFamily::Unknown);
        assert_eq!(f("claude/"), ModelEditFamily::Claude);
        assert_eq!(detect_model_edit_family(None), ModelEditFamily::Unknown);
        assert_eq!(detect_model_edit_family(Some("")), ModelEditFamily::Unknown);
    }

    #[test]
    fn precedence_env_then_variants_then_setting_then_family() {
        let _g = lock();
        clear_env();
        let s = settings(json!({"edit": {"mode": "replace", "modelVariants": {"sonnet": "apply_patch"}}}));
        let r = resolve_edit_mode_details(&s, Some("anthropic/claude-sonnet-4")).unwrap();
        assert_eq!((r.mode, r.source, r.matched_rule.as_deref()), (EditMode::ApplyPatch, EditModeSource::ModelOverride, Some("sonnet")));
        let r = resolve_edit_mode_details(&s, Some("glm-4.6")).unwrap();
        assert_eq!((r.mode, r.source), (EditMode::Replace, EditModeSource::Setting));
        let none = EditSettings::default();
        assert_eq!(resolve_edit_mode_details(&none, Some("gpt-5.4")).unwrap().mode, EditMode::ApplyPatch);
        assert_eq!(resolve_edit_mode_details(&none, Some("claude-3")).unwrap().mode, EditMode::Replace);
        let r = resolve_edit_mode_details(&none, Some("mystery")).unwrap();
        assert_eq!((r.mode, r.source), (EditMode::Replace, EditModeSource::Fallback));
        assert_eq!(resolve_edit_mode_details(&none, None).unwrap().mode, EditMode::Replace);
        assert_eq!(resolve_edit_mode_details(&none, Some("MiniMax-M2")).unwrap().mode, EditMode::Replace);
        assert_eq!(resolve_edit_mode_details(&none, Some("glm-4.6")).unwrap().mode, EditMode::Replace);
        assert_eq!(resolve_edit_mode_details(&none, Some("kimi-k2")).unwrap().mode, EditMode::Replace);
        // `auto`와 무효 설정값(`hashline` 포함)은 계열로 넘어간다.
        assert_eq!(resolve_edit_mode_details(&settings(json!({"edit": {"mode": "auto"}})), Some("gpt-5")).unwrap().source, EditModeSource::BuiltinFamily);
        assert_eq!(resolve_edit_mode_details(&settings(json!({"edit": {"mode": "hashline"}})), Some("gpt-5")).unwrap().mode, EditMode::ApplyPatch);
        assert_eq!(resolve_edit_mode_details(&settings(json!({"edit": {"mode": "bogus"}})), Some("gpt-5")).unwrap().mode, EditMode::ApplyPatch);
        // 환경 변수가 전부를 이긴다. PI_는 GJC_ 다음이다.
        unsafe { std::env::set_var("PI_EDIT_VARIANT", "patch") };
        let r = resolve_edit_mode_details(&s, Some("claude-sonnet-4")).unwrap();
        assert_eq!((r.mode, r.source), (EditMode::Patch, EditModeSource::Environment));
        unsafe { std::env::set_var("GJC_EDIT_VARIANT", "vim") };
        assert_eq!(resolve_edit_mode_details(&s, None).unwrap().mode, EditMode::Vim);
        unsafe { std::env::set_var("GJC_EDIT_VARIANT", "auto") };
        // 첫 비어 있지 않은 값이 `auto`면 강제가 없다(뒤의 `PI_EDIT_VARIANT=patch`는 보지 않는다).
        assert_eq!(resolve_edit_mode_details(&none, Some("gpt-5")).unwrap().source, EditModeSource::BuiltinFamily);
        clear_env();
    }

    #[test]
    fn invalid_values_fail_with_original_messages() {
        let _g = lock();
        clear_env();
        unsafe { std::env::set_var("GJC_EDIT_VARIANT", "bogus") };
        assert_eq!(resolve_edit_mode_details(&EditSettings::default(), None).unwrap_err(), "Invalid GJC_EDIT_VARIANT: bogus");
        unsafe { std::env::set_var("GJC_EDIT_VARIANT", "hashline") };
        assert_eq!(resolve_edit_mode_details(&EditSettings::default(), None).unwrap_err(), "Invalid GJC_EDIT_VARIANT: hashline");
        clear_env();
        let s = settings(json!({"edit": {"modelVariants": {"claude": "bogus"}}}));
        assert_eq!(
            resolve_edit_mode_details(&s, Some("claude-sonnet-4")).unwrap_err(),
            "Invalid edit.modelVariants value \"bogus\" for pattern \"claude\" (expected one of: apply_patch, patch, replace, vim)"
        );
        let hs = settings(json!({"edit": {"modelVariants": {"claude": "hashline"}}}));
        assert_eq!(
            resolve_edit_mode_details(&hs, Some("claude-sonnet-4")).unwrap_err(),
            "Invalid edit.modelVariants value \"hashline\" for pattern \"claude\" (expected one of: apply_patch, patch, replace, vim)"
        );
        // 맞지 않는 모델에는 영향이 없고, 위험한 패턴은 건너뛴다.
        assert!(resolve_edit_mode_details(&s, Some("gpt-5")).is_ok());
        let s = settings(json!({"edit": {"modelVariants": {"constructor": "bogus"}}}));
        assert!(resolve_edit_mode_details(&s, Some("my-constructor-model")).is_ok());
    }

    #[test]
    fn display_mode_follows_edit_mode_and_settings() {
        let _g = lock();
        clear_env();
        let ctx = EditModeContext::new(EditSettings::default(), Some("glm-4.6".into()));
        assert_eq!(ctx.display(DisplayOptions::default()), FileDisplayMode::new(false));
        assert_eq!(ctx.display(DisplayOptions { raw: true, immutable: false }), FileDisplayMode::new(false));
        ctx.set_model(Some("claude-sonnet-4".into()));
        assert_eq!(ctx.display(DisplayOptions::default()), FileDisplayMode::new(false));
        let ln = EditModeContext::new(settings(json!({"readLineNumbers": true})), Some("claude-sonnet-4".into()));
        assert_eq!(ln.display(DisplayOptions::default()), FileDisplayMode::new(true));
        assert_eq!(ln.display(DisplayOptions { raw: true, immutable: false }), FileDisplayMode::new(false));
        assert_eq!(ln.display(DisplayOptions { raw: false, immutable: true }), FileDisplayMode::new(true));
        let off = EditModeContext::new(settings(json!({"readHashLines": false})), Some("glm-4.6".into()));
        assert_eq!(off.display(DisplayOptions::default()), FileDisplayMode::new(false));
    }
}

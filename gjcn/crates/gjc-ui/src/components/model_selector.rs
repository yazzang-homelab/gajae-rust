//! 모델 선택기(원본 `components/model-selector.ts`의 모델 보기 `ModelSelectorComponent`, viewMode `models`).
//!
//! 이식한 것: 공급자 탭(ALL·CANONICAL·공급자별)·검색창(퍼지 거르기와 순위)·목록(역할 배지·과금 경로·`(n/m)`)·`Model Name:` 줄·
//! 역할 배정 메뉴(역할 6종·"Set for all role agents"·"Set for all targets")·추론 수준 메뉴·임시 모델 전용(`temporaryOnly`) 빠른 선택.
//! 프리셋 첫 화면(`presets`)은 [`super::model_preset_landing`]이 그리고 키를 받는다(`with_presets`). 스마트 라우팅 패널은 호스트가 따로 연다.
//! 이식하지 않은 것: 빠른 모드 `⚡` 글리프,
//! 공급자 탭 전환 때의 실시간 디스커버리 갱신, 결제 안내 해제(`d`). 자료는 호스트가 `ModelSelectorData`로 미리 만들어 준다.
//!
//! 선택 결과는 `ModelSelection`으로 `on_select`에 넘긴다. 화면 상태(배지)는 원본처럼 `role`이 정해진 다중 배정에서 곧바로 바꾸고,
//! 단일 배정은 호스트가 설정을 쓴 뒤 `refresh_roles`로 다시 알려 준다.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::rc::Rc;

use gjc_tui::component::Component;
use gjc_tui::components::tab_bar::{Tab, TabBar, TabBarTheme};
use gjc_tui::components::{Input, Text};
use gjc_tui::fuzzy::{fuzzy_filter, fuzzy_match};
use gjc_tui::key_input::matches_key;

use super::keybinding_matchers::matches_select_cancel;
use super::dynamic_border::DynamicBorder;
use super::model_preset_landing::{PresetAction, PresetLanding, PresetLandingData};
use crate::theme_keys::{ThemeBg, ThemeColor};
use crate::theme_state::theme;

const ALL_TAB: &str = "ALL";
const CANONICAL_TAB: &str = "CANONICAL";
const MAX_VISIBLE: usize = 10;

/// 역할 6종(원본 `GJC_MODEL_ASSIGNMENT_TARGETS`): (id, 태그, 이름, 배지 색, 하위 에이전트 여부).
pub const ROLES: [(&str, &str, &str, ThemeColor, bool); 6] = [
    ("default", "DEFAULT", "Default", ThemeColor::Success, false),
    ("executor", "EXECUTOR", "Executor", ThemeColor::Accent, true),
    ("architect", "ARCHITECT", "Architect", ThemeColor::Muted, true),
    ("planner", "PLANNER", "Planner", ThemeColor::Warning, true),
    ("critic", "CRITIC", "Critic", ThemeColor::Error, true),
    ("image", "IMAGE", "Image", ThemeColor::Accent, false),
];
const ROLE_AGENTS: [&str; 4] = ["executor", "architect", "planner", "critic"];

fn role_index(id: &str) -> Option<usize> {
    ROLES.iter().position(|r| r.0 == id)
}

/// 목록 한 줄의 모델(공급자 모델 또는 canonical 모델). canonical이면 `variants`가 `Some`이고 `provider`·`model_id`는 대표 변형이다.
/// 모델과 단계로 (표시 이름, 설명)을 내는 함수.
pub type ThinkingMetaFn = Rc<dyn Fn(&ModelItem, &str) -> (String, String)>;

#[derive(Clone, Debug, Default)]
pub struct ModelItem {
    pub provider: String,
    /// 보이는 id(canonical이면 canonical id).
    pub id: String,
    /// 대표(실제) 모델의 id.
    pub model_id: String,
    pub name: String,
    /// `provider/id`(canonical이면 canonical id).
    pub selector: String,
    pub variants: Option<usize>,
    /// canonical 검색 글(원본 `searchText`·`normalizedSearchText`·`compactSearchText`).
    pub search_text: String,
    pub output: Option<Vec<String>>,
    pub priority: Option<i64>,
    /// 범위 지정(`--models`)이 정한 수준.
    pub thinking_level: Option<String>,
    pub explicit_thinking: bool,
    /// `modelSupportsReasoningControl`.
    pub reasoning_control: bool,
    /// 역할과 무관하게 수준을 꼭 물어야 하는 모델(MiniMax toggle·OpenAI·직접 xAI).
    pub always_explicit: bool,
    /// MiniMax가 늘 켜진 추론이라 수준 조절이 없는가.
    pub always_on: bool,
    /// 고를 수 있는 수준(`getSelectableThinkingLevels`).
    pub levels: Vec<String>,
    /// Whether "off" is a valid thinking level for this model (`None` infers from `model_id`, e.g. Fable 5.2+ always-on).
    pub supports_thinking_off: Option<bool>,
    /// 과금 경로 글(`metered API` 등).
    pub billing: Option<String>,
    pub fuzzy: Option<f64>,
}

/// Read-once catalog cache scoped to a single synchronous pass (upstream `#scopedCatalogReader`, #7971).
pub struct ScopedCatalogReader<T, F> {
    loader: Option<F>,
    cached: Option<Vec<T>>,
}

impl<T, F: FnOnce() -> Vec<T>> ScopedCatalogReader<T, F> {
    pub fn new(loader: F) -> Self {
        Self { loader: Some(loader), cached: None }
    }

    pub fn get(&mut self) -> &[T] {
        if self.cached.is_none() {
            let loaded = self.loader.take().map(|f| f()).unwrap_or_default();
            self.cached = Some(loaded);
        }
        self.cached.as_deref().unwrap_or(&[])
    }

    pub fn is_loaded(&self) -> bool {
        self.cached.is_some()
    }
}

fn parse_anthropic_semver(version: &str) -> Option<(u8, u8)> {
    let mut parts = version.split(['.', '-']);
    let major: u8 = parts.next()?.parse().ok()?;
    let minor: u8 = match parts.next() {
        Some(m) => m.parse().ok()?,
        None => 0,
    };
    if parts.next().is_some() || major > 9 || minor > 10 {
        return None;
    }
    Some((major, minor))
}

/// Fable 5.2+ thinks adaptively whenever `thinking` is omitted and rejects an explicit
/// `type: "disabled"`, so selectors must not offer `"off"` for these models (#7778).
pub fn is_anthropic_thinking_always_on(model_id: &str) -> bool {
    static ANTHROPIC_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"claude-(opus|sonnet|fable|haiku)-(\d{1,2}(?:[.-]\d{1,2}){0,2})\b")
            .expect("정규식")
    });
    let canonical = model_id.rsplit_once('/').map_or(model_id, |(_, tail)| tail);
    let Some(caps) = ANTHROPIC_RE.captures(canonical) else { return false };
    if &caps[1] != "fable" {
        return false;
    }
    let Some((major, minor)) = parse_anthropic_semver(&caps[2]) else { return false };
    (major, minor) >= (5, 2)
}

/// Whether `"off"` is an honest selectable thinking level for `model_id` (#7778).
pub fn model_supports_thinking_off(model_id: &str) -> bool {
    !is_anthropic_thinking_always_on(model_id)
}

/// Build selectable thinking levels for a model, omitting `"off"` when unsupported (#7778).
pub fn selectable_thinking_levels(
    model_id: &str,
    supported_efforts: &[&str],
    supports_thinking_off: Option<bool>,
) -> Vec<String> {
    let allow_off = supports_thinking_off.unwrap_or_else(|| model_supports_thinking_off(model_id));
    let mut levels = Vec::with_capacity(supported_efforts.len() + usize::from(allow_off));
    if allow_off {
        levels.push("off".to_string());
    }
    for &effort in supported_efforts {
        if effort == "off" && !allow_off {
            continue;
        }
        if !levels.iter().any(|existing| existing == effort) {
            levels.push(effort.to_string());
        }
    }
    levels
}

impl ModelItem {
    fn is_text_model(&self) -> bool {
        self.output.as_ref().is_none_or(|o| o.iter().any(|m| m == "text"))
    }
    fn mru_key(&self) -> String {
        format!("{}/{}", self.provider, self.model_id)
    }
}

/// 역할에 배정된 모델과 수준.
#[derive(Clone, Debug, PartialEq)]
pub struct RoleAssign {
    pub provider: String,
    pub model_id: String,
    pub level: String,
}

/// 호스트가 만들어 주는 선택기 자료.
pub struct ModelSelectorData {
    pub items: Vec<ModelItem>,
    pub canonical: Vec<ModelItem>,
    /// 공급자 탭 id(순위 순). 항목이 없는 디스커버리 공급자도 든다.
    pub providers: Vec<String>,
    /// `ROLES` 순서의 배정.
    pub roles: Vec<Option<RoleAssign>>,
    /// `ROLES` 순서의 "지금 묶인 모델" 글(원본 `#formatRoleBinding`).
    pub role_bindings: Vec<String>,
    /// 모델 사용 최근순(`provider/id`).
    pub mru: Vec<String>,
    /// 맨 위 안내 글(범위 지정이면 `Showing models from --models scope`).
    pub top_hint: String,
    /// 빈 목록에 덧붙이는 온보딩 안내(원본 `formatModelOnboardingInlineHint`).
    pub onboarding_hint: String,
    pub error: Option<String>,
    /// 공급자 id → 목록이 비었을 때 보일 안내(원본 `#getProviderEmptyStateMessage`).
    pub empty_state: HashMap<String, String>,
    /// 현재 세션 모델(`provider`, `id`).
    pub current: Option<(String, String)>,
    pub locale_compare: fn(&str, &str) -> Ordering,
    /// `(모델, 수준) -> (라벨, 설명)`(원본 `getThinkingLevelMetadata`).
    pub thinking_meta: ThinkingMetaFn,
}

/// 선택 결과(원본 `ModelSelectorSelection`의 `assignment`).
#[derive(Clone, Debug, PartialEq)]
pub struct ModelSelection {
    pub provider: String,
    pub model_id: String,
    /// 임시 모델이면 `None`.
    pub role: Option<&'static str>,
    pub roles: Option<Vec<&'static str>>,
    pub thinking_level: Option<String>,
    pub selector: String,
}

struct PendingThinking {
    item: ModelItem,
    role: Option<&'static str>,
    roles: Option<Vec<&'static str>>,
    levels: Vec<String>,
}

pub struct ModelSelector {
    data: ModelSelectorData,
    search: Input,
    tabs: Vec<(String, String)>,
    active_tab: usize,
    filtered: Vec<ModelItem>,
    filtered_canonical: Vec<ModelItem>,
    selected: usize,
    temporary_only: bool,
    pending_action: Option<ModelItem>,
    action_index: usize,
    pending_thinking: Option<PendingThinking>,
    thinking_index: usize,
    on_select: Box<dyn FnMut(ModelSelection)>,
    on_cancel: Box<dyn FnMut()>,
    tab_bar: TabBar,
    /// 프리셋 첫 화면(원본 viewMode `presets`). `None`이면 모델 보기다.
    landing: Option<PresetLanding>,
    /// 첫 화면의 동작(적용·만들기·이름 바꾸기·지우기·스마트 라우팅)을 받는 쪽.
    on_preset: Option<Box<dyn FnMut(PresetAction)>>,
    /// 원본 `#imageRoleFilter`: `Image Role` 행에서 넘어오면 이미지 출력 모델만 보인다.
    image_filter: bool,
    /// 모델 보기로 넘어갈 때 만드는 canonical 탭 자료(원본 `#initializeCatalogView`의 늦은 적재).
    canonical_loader: Option<Box<dyn FnOnce() -> Vec<ModelItem>>>,
}

fn tab_bar_theme() -> TabBarTheme {
    TabBarTheme {
        label: Rc::new(|s: &str| theme().bold(&theme().fg(ThemeColor::Accent, s))),
        active_tab: Rc::new(|s: &str| theme().bold(&theme().bg(ThemeBg::SelectedBg, &theme().fg(ThemeColor::Text, s)))),
        inactive_tab: Rc::new(|s: &str| theme().fg(ThemeColor::Muted, s)),
        hint: Rc::new(|s: &str| theme().fg(ThemeColor::Dim, s)),
    }
}

fn tab_label(provider: &str) -> String {
    provider.replace(['-', '_'], " ").to_uppercase()
}

fn normalize_search(value: &str) -> String {
    let lowered = value.to_lowercase();
    let mut out = String::new();
    let mut gap = false;
    for c in lowered.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            if gap && !out.is_empty() {
                out.push(' ');
            }
            gap = false;
            out.push(c);
        } else {
            gap = true;
        }
    }
    out
}

fn compact_search(value: &str) -> String {
    value.to_lowercase().chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit()).collect()
}

/// 원본 `getAlphaSearchTokens`: 정규화한 질의에서 알파벳 덩어리들.
fn alpha_tokens(query: &str) -> Vec<String> {
    let norm = normalize_search(query);
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in norm.chars() {
        if c.is_ascii_lowercase() {
            cur.push(c);
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// 원본 `fuzzyTokensScore`.
fn fuzzy_tokens_score(query: &str, text: &str) -> Option<f64> {
    let tokens: Vec<&str> = query.split_whitespace().collect();
    if tokens.is_empty() {
        return None;
    }
    let mut total = 0.0;
    for token in tokens {
        let m = fuzzy_match(token, text);
        if !m.matches {
            return None;
        }
        total += m.score;
    }
    Some(total)
}

/// 원본 `extractVersionNumber`.
fn extract_version(id: &str) -> f64 {
    // 정렬 비교마다 불리므로 정규식은 한 번만 짓는다.
    static RES: std::sync::LazyLock<[regex::Regex; 3]> = std::sync::LazyLock::new(|| {
        [r"(?:^|[-_])(\d+\.\d+)", r"(?:^|[-_])(\d{1,2})-(\d{1,2})(?:-|$)", r"(?:^|[-_])(\d+)"].map(|p| regex::Regex::new(p).expect("정규식"))
    });
    if let Some(c) = RES[0].captures(id) {
        return c[1].parse().unwrap_or(0.0);
    }
    if let Some(c) = RES[1].captures(id) {
        return format!("{}.{}", &c[1], &c[2]).parse().unwrap_or(0.0);
    }
    if let Some(c) = RES[2].captures(id) {
        return c[1].parse().unwrap_or(0.0);
    }
    0.0
}

struct RankCtx<'a> {
    default_key: Option<(&'a str, &'a str)>,
    mru: HashMap<&'a str, usize>,
    provider_rank: HashMap<&'a str, usize>,
    locale: fn(&str, &str) -> Ordering,
}

impl RankCtx<'_> {
    fn model_rank(&self, item: &ModelItem) -> u8 {
        u8::from(self.default_key != Some((item.provider.as_str(), item.model_id.as_str())))
    }
    fn mru_of(&self, item: &ModelItem) -> usize {
        self.mru.get(item.mru_key().as_str()).copied().unwrap_or(usize::MAX)
    }
    fn provider_of(&self, item: &ModelItem) -> usize {
        self.provider_rank.get(item.provider.as_str()).copied().unwrap_or(usize::MAX)
    }
    fn fuzzy_cmp(a: &ModelItem, b: &ModelItem) -> Ordering {
        if a.fuzzy.is_some() || b.fuzzy.is_some() {
            let (x, y) = (a.fuzzy.unwrap_or(f64::MAX), b.fuzzy.unwrap_or(f64::MAX));
            if x != y {
                return x.partial_cmp(&y).unwrap_or(Ordering::Equal);
            }
        }
        Ordering::Equal
    }

    /// 원본 `compareModelItemsForRanking`.
    fn compare_provider(&self, a: &ModelItem, b: &ModelItem) -> Ordering {
        let ord = Self::fuzzy_cmp(a, b)
            .then_with(|| self.model_rank(a).cmp(&self.model_rank(b)))
            .then_with(|| self.mru_of(a).cmp(&self.mru_of(b)))
            .then_with(|| self.provider_of(a).cmp(&self.provider_of(b)))
            .then_with(|| a.priority.unwrap_or(i64::MAX).cmp(&b.priority.unwrap_or(i64::MAX)));
        if ord != Ordering::Equal {
            return ord;
        }
        let (av, bv) = (extract_version(&a.id), extract_version(&b.id));
        if av != bv {
            return bv.partial_cmp(&av).unwrap_or(Ordering::Equal);
        }
        static DATE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"-(\d{8})$").expect("정규식"));
        let date = |id: &str| DATE.captures(id).map(|c| c[1].to_string()).unwrap_or_default();
        let (a_latest, b_latest) = (a.id.ends_with("-latest"), b.id.ends_with("-latest"));
        let (a_date, b_date) = (date(&a.id), date(&b.id));
        let (a_rec, b_rec) = (a_latest || !a_date.is_empty(), b_latest || !b_date.is_empty());
        if a_rec != b_rec {
            return if a_rec { Ordering::Less } else { Ordering::Greater };
        }
        if !a_rec {
            return (self.locale)(&a.id, &b.id);
        }
        if a_latest != b_latest {
            return if a_latest { Ordering::Less } else { Ordering::Greater };
        }
        if !a_date.is_empty() && !b_date.is_empty() {
            return (self.locale)(&b_date, &a_date);
        }
        if a_latest {
            Ordering::Less
        } else if b_latest {
            Ordering::Greater
        } else {
            (self.locale)(&a.id, &b.id)
        }
    }

    /// 원본 `compareCanonicalModelItemsForRanking`.
    fn compare_canonical(&self, a: &ModelItem, b: &ModelItem) -> Ordering {
        Self::fuzzy_cmp(a, b)
            .then_with(|| self.model_rank(a).cmp(&self.model_rank(b)))
            .then_with(|| self.mru_of(a).cmp(&self.mru_of(b)))
            .then_with(|| self.provider_of(a).cmp(&self.provider_of(b)))
            .then_with(|| (self.locale)(&a.id, &b.id))
    }
}

impl ModelSelector {
    pub fn new(data: ModelSelectorData, temporary_only: bool, initial_search: Option<&str>, on_select: Box<dyn FnMut(ModelSelection)>, on_cancel: Box<dyn FnMut()>) -> Self {
        let mut tabs = vec![(ALL_TAB.to_string(), ALL_TAB.to_string()), (CANONICAL_TAB.to_string(), CANONICAL_TAB.to_string())];
        tabs.extend(data.providers.iter().map(|p| (p.clone(), tab_label(p))));
        let tab_bar = Self::make_tab_bar(&tabs, 0);
        let mut me = Self {
            data,
            search: Input::new(),
            tabs,
            active_tab: 0,
            filtered: Vec::new(),
            filtered_canonical: Vec::new(),
            selected: 0,
            temporary_only,
            pending_action: None,
            action_index: 0,
            pending_thinking: None,
            thinking_index: 0,
            on_select,
            on_cancel,
            tab_bar,
            landing: None,
            on_preset: None,
            image_filter: false,
            canonical_loader: None,
        };
        let mut items = std::mem::take(&mut me.data.items);
        let mut canonical = std::mem::take(&mut me.data.canonical);
        me.sort_items(&mut items);
        me.sort_canonical(&mut canonical);
        me.data.items = items;
        me.data.canonical = canonical;
        if let Some(seed) = initial_search {
            me.search.set_value(seed);
        }
        let query = me.search.value().to_string();
        me.filter_models(&query);
        me
    }

    /// 프리셋 첫 화면으로 연다(원본: 임시 전용·검색 씨앗·`--models` 범위가 없으면 `presets`로 시작).
    pub fn with_presets(mut self, landing: PresetLanding, on_preset: Box<dyn FnMut(PresetAction)>) -> Self {
        self.landing = Some(landing);
        self.on_preset = Some(on_preset);
        self
    }

    /// canonical 탭 자료를 모델 보기로 넘어갈 때 만든다(`data.canonical`은 비워 둔다).
    pub fn with_lazy_canonical(mut self, loader: Box<dyn FnOnce() -> Vec<ModelItem>>) -> Self {
        self.canonical_loader = Some(loader);
        self
    }

    /// 첫 화면이 열려 있으면 그 자료를 새로 받는다(원본 `refreshPresetProfiles`).
    pub fn refresh_presets(&mut self, data: PresetLandingData, profile: Option<&str>) {
        if let Some(landing) = &mut self.landing {
            landing.refresh(data, profile);
        }
    }

    /// 원본 `#switchToModelMode`.
    fn switch_to_models(&mut self, seed: Option<String>, image_filter: bool) {
        self.landing = None;
        self.image_filter = image_filter;
        if let Some(loader) = self.canonical_loader.take() {
            let mut canonical = loader();
            self.sort_canonical(&mut canonical);
            self.data.canonical = canonical;
        }
        self.active_tab = 0;
        self.selected = 0;
        self.tab_bar = Self::make_tab_bar(&self.tabs, 0);
        if let Some(seed) = seed {
            self.search.set_value(&seed);
        }
        let query = self.search.value().to_string();
        self.filter_models(&query);
    }

    fn make_tab_bar(tabs: &[(String, String)], active: usize) -> TabBar {
        let list = tabs.iter().map(|(id, label)| Tab { id: id.clone(), label: label.clone() }).collect();
        TabBar::new("Models", list, tab_bar_theme(), active as i64, None)
    }

    /// 역할 배정과 현재 모델을 새로 받아 배지를 다시 그린다(원본 `refreshRoleAssignments`).
    pub fn refresh_roles(&mut self, roles: Vec<Option<RoleAssign>>, bindings: Vec<String>, current: Option<(String, String)>) {
        self.data.roles = roles;
        self.data.role_bindings = bindings;
        self.data.current = current;
        let mut items = std::mem::take(&mut self.data.items);
        let mut canonical = std::mem::take(&mut self.data.canonical);
        self.sort_items(&mut items);
        self.sort_canonical(&mut canonical);
        self.data.items = items;
        self.data.canonical = canonical;
        let query = self.search.value().to_string();
        self.filter_models(&query);
    }

    fn ctx(&self) -> RankCtx<'_> {
        let default_key = self.data.roles.first().and_then(Option::as_ref).map(|r| (r.provider.as_str(), r.model_id.as_str()));
        RankCtx {
            default_key,
            mru: self.data.mru.iter().enumerate().map(|(i, k)| (k.as_str(), i)).collect(),
            provider_rank: self.data.providers.iter().enumerate().map(|(i, p)| (p.as_str(), i)).collect(),
            locale: self.data.locale_compare,
        }
    }

    fn sort_items(&self, items: &mut [ModelItem]) {
        let ctx = self.ctx();
        items.sort_by(|a, b| ctx.compare_provider(a, b));
    }

    fn sort_canonical(&self, items: &mut [ModelItem]) {
        let ctx = self.ctx();
        items.sort_by(|a, b| ctx.compare_canonical(a, b));
    }

    fn active_id(&self) -> &str {
        &self.tabs[self.active_tab].0
    }

    fn is_canonical_tab(&self) -> bool {
        self.active_id() == CANONICAL_TAB
    }

    /// 활성 탭이 공급자 탭이면 그 공급자 id.
    fn active_provider(&self) -> Option<String> {
        (self.active_tab >= 2).then(|| self.tabs[self.active_tab].0.clone())
    }

    fn set_active_tab(&mut self, index: usize) {
        self.active_tab = index;
        self.selected = 0;
        self.tab_bar = Self::make_tab_bar(&self.tabs, index);
        let query = self.search.value().to_string();
        self.filter_models(&query);
    }

    /// 원본 `#filterModels`.
    fn filter_models(&mut self, query: &str) {
        let active_provider = self.active_provider();
        let canonical_tab = self.is_canonical_tab();
        let keep = |m: &ModelItem| if self.image_filter { m.output.as_ref().is_some_and(|o| o.iter().any(|x| x == "image")) } else { m.is_text_model() };
        let mut base: Vec<ModelItem> = self.data.items.iter().filter(|m| keep(m)).cloned().collect();
        let base_canonical: Vec<ModelItem> = self.data.canonical.iter().filter(|m| keep(m)).cloned().collect();
        if let Some(p) = &active_provider {
            base.retain(|m| &m.provider == p);
        }
        if query.trim().is_empty() {
            self.filtered = base;
            self.filtered_canonical = base_canonical;
        } else {
            // 공급자 탭에서 검색하면 전체(ALL)로 옮겨 전역 결과를 보인다.
            if active_provider.is_some() && !canonical_tab {
                self.set_active_tab(0);
                return;
            }
            if canonical_tab {
                let tokens = alpha_tokens(query);
                let alpha: Vec<ModelItem> = if tokens.is_empty() {
                    base_canonical.clone()
                } else {
                    base_canonical.iter().filter(|i| tokens.iter().all(|t| normalize_search(&i.search_text).contains(t.as_str()))).cloned().collect()
                };
                let compact = compact_search(query);
                let substring: Vec<ModelItem> = if compact.is_empty() { alpha.clone() } else { alpha.iter().filter(|i| compact_search(&i.search_text).contains(&compact)).cloned().collect() };
                let source = if !substring.is_empty() {
                    substring
                } else if !alpha.is_empty() {
                    alpha
                } else {
                    base_canonical
                };
                let mut matches = fuzzy_filter(&source, query, |i| i.search_text.clone());
                for m in &mut matches {
                    m.fuzzy = fuzzy_tokens_score(query, &m.search_text);
                }
                self.sort_canonical(&mut matches);
                self.filtered_canonical = matches;
            } else {
                let mut matches = fuzzy_filter(&base, query, |i| format!("{} {}", i.id, i.provider));
                for m in &mut matches {
                    m.fuzzy = fuzzy_tokens_score(query, &format!("{} {}", m.id, m.provider));
                }
                self.sort_items(&mut matches);
                self.filtered = matches;
            }
        }
        let count = if canonical_tab { self.filtered_canonical.len() } else { self.filtered.len() };
        self.selected = self.selected.min(count.saturating_sub(1));
    }

    fn visible(&self) -> &[ModelItem] {
        if self.is_canonical_tab() { &self.filtered_canonical } else { &self.filtered }
    }

    fn selected_item(&self) -> Option<ModelItem> {
        self.visible().get(self.selected).cloned()
    }
}

/// 원본 `makeInvertedBadge`: 색을 배경으로, 글자는 검정.
fn inverted_badge(label: &str, color: ThemeColor) -> String {
    let fg = theme().get_fg_ansi(color).to_string();
    let bg = fg.replace("\x1b[38;", "\x1b[48;");
    format!("{bg}\x1b[30m {label} \x1b[39m\x1b[49m")
}

fn format_selector(selector: &str, level: Option<&str>) -> String {
    match level {
        Some(l) if l != "inherit" => format!("{selector}:{l}"),
        _ => selector.to_string(),
    }
}

impl ModelSelector {
    /// 원본 `requiresExplicitThinkingChoice`.
    fn requires_explicit(item: &ModelItem, role: Option<&str>) -> bool {
        if !item.reasoning_control {
            return false;
        }
        if item.always_explicit {
            return true;
        }
        match role {
            None => false,
            Some("default") => true,
            Some(r) => ROLES.iter().any(|x| x.0 == r && x.4),
        }
    }

    fn assigned_for(&self, item: &ModelItem, idx: usize) -> Option<&RoleAssign> {
        self.data.roles.get(idx).and_then(Option::as_ref).filter(|a| a.provider == item.provider && a.model_id == item.model_id)
    }

    /// 원본 `#updateList`가 그리는 줄들(폭에 맞춰 줄바꿈 전의 논리 줄).
    fn list_lines(&self) -> Vec<String> {
        let t = theme();
        let items = self.visible();
        let canonical_tab = self.is_canonical_tab();
        let show_provider = self.active_id() == ALL_TAB;
        let start = (self.selected as i64 - (MAX_VISIBLE / 2) as i64).min(items.len() as i64 - MAX_VISIBLE as i64).max(0) as usize;
        let end = (start + MAX_VISIBLE).min(items.len());
        let mut lines = Vec::new();
        for (i, item) in items.iter().enumerate().take(end).skip(start) {
            let mut tokens: Vec<String> = Vec::new();
            for (idx, role) in ROLES.iter().enumerate() {
                if let Some(a) = self.assigned_for(item, idx) {
                    let label = (self.data.thinking_meta)(item, &a.level).0;
                    tokens.push(format!("{} {}", inverted_badge(role.1, role.3), t.fg(ThemeColor::Dim, &format!("({label})"))));
                }
            }
            if let Some(b) = &item.billing {
                tokens.push(t.fg(ThemeColor::Warning, &format!("[{b}]")));
            }
            let badges = if tokens.is_empty() { String::new() } else { format!(" {}", tokens.join(" ")) };
            let selected = i == self.selected;
            let prefix = if selected { t.fg(ThemeColor::Accent, &format!("{} ", t.symbol("nav.cursor"))) } else { "  ".to_string() };
            let name = |s: &str| if selected { t.fg(ThemeColor::Accent, s) } else { s.to_string() };
            let line = if canonical_tab {
                let variants = t.fg(ThemeColor::Dim, &format!(" [{}]", item.variants.unwrap_or(0)));
                let backing = t.fg(ThemeColor::Dim, &format!(" -> {}/{}", item.provider, item.model_id));
                format!("{prefix}{}{variants}{backing}{badges}", name(&item.id))
            } else if show_provider {
                format!("{prefix}{}{}{badges}", t.fg(ThemeColor::Dim, &format!("{}/", item.provider)), name(&item.id))
            } else {
                format!("{prefix}{}{badges}", name(&item.id))
            };
            lines.push(line);
        }
        if start > 0 || end < items.len() {
            lines.push(t.fg(ThemeColor::Muted, &format!("  ({}/{})", self.selected + 1, items.len())));
        }
        if let Some(e) = &self.data.error {
            lines.extend(e.split('\n').map(|l| t.fg(ThemeColor::Error, l)));
        } else if items.is_empty() {
            let message = self.active_provider().and_then(|p| if self.search.value().trim().is_empty() { self.data.empty_state.get(&p).cloned() } else { None });
            lines.push(t.fg(ThemeColor::Muted, &message.unwrap_or_else(|| format!("  No matching models. {}", self.data.onboarding_hint))));
        } else if let Some(sel) = items.get(self.selected) {
            lines.push(String::new());
            let suffix = if canonical_tab { format!(" ({}/{}, {} variants)", sel.provider, sel.model_id, sel.variants.unwrap_or(0)) } else { String::new() };
            lines.push(t.fg(ThemeColor::Muted, &format!("  Model Name: {}{suffix}", sel.name)));
            if let Some(choice) = &self.pending_thinking {
                self.render_thinking_menu(choice, &mut lines);
            } else if let Some(item) = &self.pending_action {
                self.render_action_menu(item, &mut lines);
            }
        }
        lines
    }

    fn render_action_menu(&self, item: &ModelItem, lines: &mut Vec<String>) {
        let t = theme();
        lines.push(String::new());
        lines.push(t.fg(ThemeColor::Muted, &format!("  Action for: {}", item.model_id)));
        if item.always_on {
            lines.push(t.fg(ThemeColor::Muted, "  Reasoning: always on; effort control is unsupported"));
        }
        lines.push(String::new());
        for i in 0..ROLES.len() + 2 {
            let prefix = if i == self.action_index { t.fg(ThemeColor::Accent, &format!("{} ", t.symbol("nav.cursor"))) } else { "  ".to_string() };
            let label = match ROLES.get(i) {
                Some(r) => format!("Set as {} ({}) — now: {}", r.1, r.2, self.data.role_bindings.get(i).cloned().unwrap_or_default()),
                None if i == ROLES.len() => "Set for all role agents".to_string(),
                None => "Set for all targets".to_string(),
            };
            lines.push(format!("{prefix}{}", if i == self.action_index { t.fg(ThemeColor::Accent, &label) } else { label }));
        }
    }

    fn render_thinking_menu(&self, choice: &PendingThinking, lines: &mut Vec<String>) {
        let t = theme();
        let target = match (&choice.roles, choice.role) {
            (Some(roles), _) => if roles.contains(&"default") { "all targets".to_string() } else { "all role agents".to_string() },
            (None, None) => "temporary model".to_string(),
            (None, Some(r)) => ROLES.iter().find(|x| x.0 == r).map_or(r.to_string(), |x| x.2.to_string()),
        };
        let selected = choice.levels.get(self.thinking_index).map_or("—".to_string(), |l| (self.data.thinking_meta)(&choice.item, l).0);
        lines.push(String::new());
        lines.push(t.fg(ThemeColor::Muted, &format!("  Reasoning for {target}: {selected}")));
        lines.push(String::new());
        for (i, level) in choice.levels.iter().enumerate() {
            let (label, description) = (self.data.thinking_meta)(&choice.item, level);
            let prefix = if i == self.thinking_index { t.fg(ThemeColor::Accent, &format!("{} ", t.symbol("nav.cursor"))) } else { "  ".to_string() };
            let text = format!("{label} — {description}");
            lines.push(format!("{prefix}{}", if i == self.thinking_index { t.fg(ThemeColor::Accent, &text) } else { text }));
        }
    }

    /// 원본 `#beginActionMenuOrSelect`.
    fn begin_action_or_select(&mut self, item: ModelItem) {
        if self.temporary_only {
            self.handle_select(item, None, None, None);
            return;
        }
        self.pending_action = Some(item);
        self.action_index = 0;
    }

    /// 원본 `#getAssignedThinkingLevelForModel`.
    fn assigned_level(&self, item: &ModelItem, role: Option<&str>, roles: Option<&[&'static str]>) -> Option<String> {
        if let Some(roles) = roles.filter(|r| !r.is_empty()) {
            let levels: Vec<&str> = roles
                .iter()
                .filter_map(|r| role_index(r).and_then(|i| self.assigned_for(item, i)))
                .filter(|a| a.level != "inherit")
                .map(|a| a.level.as_str())
                .collect();
            let first = levels.first()?;
            return levels.iter().all(|l| l == first).then(|| (*first).to_string());
        }
        let idx = role_index(role?)?;
        self.assigned_for(item, idx).map(|a| a.level.clone())
    }

    /// 원본 `#getInitialThinkingChoiceIndex`.
    fn initial_thinking_index(&self, item: &ModelItem, levels: &[String], role: Option<&str>, roles: Option<&[&'static str]>) -> usize {
        let preferred = self.assigned_level(item, role, roles).filter(|l| l != "inherit").or_else(|| item.thinking_level.clone().filter(|l| l != "inherit"));
        preferred.and_then(|p| levels.iter().position(|l| *l == p)).unwrap_or(0)
    }

    fn effective_levels(item: &ModelItem) -> Vec<String> {
        let allow_off = item.supports_thinking_off.unwrap_or_else(|| model_supports_thinking_off(&item.model_id));
        if allow_off {
            item.levels.clone()
        } else {
            item.levels.iter().filter(|l| l.as_str() != "off").cloned().collect()
        }
    }

    /// 원본 `#handleSelect`.
    fn handle_select(&mut self, item: ModelItem, role: Option<&'static str>, thinking: Option<String>, roles: Option<Vec<&'static str>>) {
        let item_level = thinking.clone().or_else(|| item.thinking_level.clone());
        let explicit = thinking.is_some() || item.explicit_thinking;
        let needs = match &roles {
            Some(rs) => rs.iter().any(|r| Self::requires_explicit(&item, Some(r))),
            None => Self::requires_explicit(&item, role),
        };
        let levels = Self::effective_levels(&item);
        if !explicit && needs && !levels.is_empty() {
            self.thinking_index = self.initial_thinking_index(&item, &levels, role, roles.as_deref());
            self.pending_thinking = Some(PendingThinking { item, role, roles, levels });
            return;
        }
        let Some(role_id) = role else {
            (self.on_select)(ModelSelection { provider: item.provider.clone(), model_id: item.model_id.clone(), role: None, roles: None, thinking_level: item_level, selector: item.selector.clone() });
            return;
        };
        let current = role_index(role_id).and_then(|i| self.data.roles.get(i).and_then(Option::as_ref)).map_or("inherit".to_string(), |a| a.level.clone());
        let selected = item_level.unwrap_or_else(|| if current == "inherit" || levels.contains(&current) { current } else { "inherit".to_string() });
        let selector = if roles.is_some() || role_id != "default" { format_selector(&item.selector, Some(&selected)) } else { item.selector.clone() };
        let selection = ModelSelection { provider: item.provider.clone(), model_id: item.model_id.clone(), role: Some(role_id), roles: roles.clone(), thinking_level: Some(selected.clone()), selector };
        if roles.is_none() {
            (self.on_select)(selection);
            return;
        }
        for target in roles.as_deref().unwrap_or_default() {
            if let Some(i) = role_index(target) {
                if self.data.roles.len() <= i {
                    self.data.roles.resize(ROLES.len(), None);
                }
                self.data.roles[i] = Some(RoleAssign { provider: item.provider.clone(), model_id: item.model_id.clone(), level: selected.clone() });
            }
        }
        (self.on_select)(selection);
    }

    fn handle_action_input(&mut self, data: &str) {
        let Some(item) = self.pending_action.clone() else { return };
        let count = ROLES.len() + 2;
        if matches_key(data, "up") {
            self.action_index = if self.action_index == 0 { count - 1 } else { self.action_index - 1 };
        } else if matches_key(data, "down") {
            self.action_index = (self.action_index + 1) % count;
        } else if matches_key(data, "enter") || matches_key(data, "return") || data == "\n" {
            self.pending_action = None;
            if let Some(r) = ROLES.get(self.action_index) {
                self.handle_select(item, Some(r.0), None, None);
                return;
            }
            let roles: Vec<&'static str> = if self.action_index == ROLES.len() { ROLE_AGENTS.to_vec() } else { ROLES.iter().map(|r| r.0).collect() };
            self.handle_select(item, Some("default"), None, Some(roles));
        } else if matches_select_cancel(data) {
            self.pending_action = None;
        }
    }

    fn handle_thinking_input(&mut self, data: &str) {
        let Some(count) = self.pending_thinking.as_ref().map(|c| c.levels.len()) else { return };
        if matches_key(data, "up") {
            self.thinking_index = if self.thinking_index == 0 { count - 1 } else { self.thinking_index - 1 };
        } else if matches_key(data, "down") {
            self.thinking_index = (self.thinking_index + 1) % count;
        } else if matches_key(data, "enter") || matches_key(data, "return") || data == "\n" {
            let Some(choice) = self.pending_thinking.take() else { return };
            match choice.levels.get(self.thinking_index).cloned() {
                Some(level) => self.handle_select(choice.item, choice.role, Some(level), choice.roles),
                None => self.pending_thinking = Some(choice),
            }
        } else if matches_select_cancel(data) {
            let Some(choice) = self.pending_thinking.take() else { return };
            if let Some(role) = choice.role {
                self.action_index = match &choice.roles {
                    Some(rs) => ROLES.len() + usize::from(rs.contains(&"default")),
                    None => role_index(role).unwrap_or(0),
                };
                self.pending_action = Some(choice.item);
            }
        }
    }
}

impl Component for ModelSelector {
    fn render(&mut self, width: usize) -> Vec<String> {
        let width = width.max(1);
        let t = theme();
        let text = |s: &str| Text::new(s, 0, 0, None).render(width);
        let mut out = DynamicBorder::new(None).render(width);
        out.push(String::new());
        out.extend(text(&t.fg(ThemeColor::Warning, &self.data.top_hint)));
        out.push(String::new());
        match &self.landing {
            Some(landing) => {
                for line in landing.header_lines() {
                    out.extend(text(&line));
                }
            }
            None => out.extend(self.tab_bar.render(width)),
        }
        out.push(String::new());
        out.extend(self.search.render(width));
        out.push(String::new());
        let list = match &self.landing {
            Some(landing) => landing.list_lines(),
            None => self.list_lines(),
        };
        for line in list {
            if line.is_empty() {
                out.push(String::new());
            } else {
                out.extend(text(&line));
            }
        }
        out.push(String::new());
        out.extend(DynamicBorder::new(None).render(width));
        out
    }

    fn handle_input(&mut self, data: &str) -> bool {
        if self.pending_thinking.is_some() {
            self.handle_thinking_input(data);
            return true;
        }
        if self.pending_action.is_some() {
            self.handle_action_input(data);
            return true;
        }
        if let Some(landing) = &mut self.landing {
            match landing.handle_input(data) {
                PresetAction::Stay => {}
                PresetAction::Cancel => (self.on_cancel)(),
                PresetAction::Models { seed, image_filter } => self.switch_to_models(seed, image_filter),
                action => {
                    if let Some(on_preset) = &mut self.on_preset {
                        on_preset(action);
                    }
                }
            }
            return true;
        }
        let before = self.tab_bar.active_index();
        if self.tab_bar.handle_input(data) {
            let after = self.tab_bar.active_index();
            if after != before {
                self.set_active_tab(after as usize);
            }
            return true;
        }
        let count = self.visible().len();
        if matches_key(data, "up") {
            if count > 0 {
                self.selected = if self.selected == 0 { count - 1 } else { self.selected - 1 };
            }
        } else if matches_key(data, "down") {
            if count > 0 {
                self.selected = if self.selected == count - 1 { 0 } else { self.selected + 1 };
            }
        } else if matches_key(data, "enter") || matches_key(data, "return") || data == "\n" {
            if let Some(item) = self.selected_item() {
                self.begin_action_or_select(item);
            }
        } else if matches_select_cancel(data) {
            (self.on_cancel)();
        } else {
            self.search.handle_input(data);
            let query = self.search.value().to_string();
            self.filter_models(&query);
        }
        true
    }

    fn invalidate(&mut self) {}

    fn name(&self) -> &'static str {
        "ModelSelectorComponent"
    }
}

//! 모델 선택기를 앱에 붙이는 층(원본 `controllers/selector-controller.ts` `showModelSelector` 1655).
//!
//! 선택기 화면은 `gjc-ui`의 `model_selector`다. 여기서는 모델 레지스트리(models.yml + 번들 카탈로그 + 로컬 디스커버리)와 설정(`modelRoles`·
//! `task.agentModelOverrides`)에서 자료를 만들고, 고른 결과를 실행기에 반영한다: 임시 모델은 세션에만, DEFAULT는 설정과 세션 기본에,
//! 역할 에이전트는 설정에 쓴다(원본 `setModelTemporary`·`setModel`·`commitModelAssignments`).
//!
//! 원본과 다른 점: 프리셋 첫 화면·스마트 라우팅·빠른 모드 글리프·모델 사용 최근순(MRU)·`--models` 범위·프로필 소유권 표식은 없다.
//! 공급자 순위의 인증 상태는 저장 자격·환경변수만 본다(원본의 저장 자격 검증 결과 `valid/invalid`는 없다).

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use gjc_session::catalog::{ListedModel, is_direct_xai_effort_model, supports_reasoning_control};
use gjc_session::{ModelRegistry, Settings, canonical_rows, locale_compare};
use gjc_tui::component::ComponentRef;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::truncate_to_width;
use gjc_ui::components::model_preset_landing::{PresetAction, PresetLanding};
use gjc_ui::components::model_selector::{
    ModelItem, ModelSelection, ModelSelector, ModelSelectorData, ROLES, RoleAssign,
    ScopedCatalogReader, model_supports_thinking_off, selectable_thinking_levels,
};
use serde_json::{Value, json};

use super::driver::App;
use super::selector::SelectorEvent;
use crate::runtime::Runtime;

/// 원본 `ROLE_BINDING_MAX_WIDTH`.
const ROLE_BINDING_MAX_WIDTH: usize = 48;
/// 원본 `formatModelOnboardingInlineHint`.
pub(super) const ONBOARDING_HINT: &str = "Add MiniMax/GLM presets with /provider add --preset <id>; custom API providers with /provider add --compat <openai|anthropic> --provider <id> --base-url <url> --api-key-env <ENV> (--model <model> | --discover) (or gjc setup provider); OAuth/subscription with /provider login [provider-id] or /login [provider-id]; then run /model for DEFAULT, EXECUTOR, ARCHITECT, PLANNER, and CRITIC.";
/// 항목이 없어도 탭이 있는 암묵 로컬 공급자(원본 디스커버리 매니저의 기본 공급자).
const LOCAL_PROVIDERS: [&str; 4] = ["ollama", "llama.cpp", "lm-studio", "omlx"];
/// 원본 `FAMOUS_PROVIDER_ORDER`(`config/provider-ranking.ts`).
const FAMOUS: [&str; 25] = [
    "openai-codex", "openai-codex-device", "anthropic", "xai", "opencode-go", "zai", "glm-zcode", "cline-pass", "commandcode-goat", "alibaba-token-plan", "qwen-portal", "kimi-code", "moonshot",
    "minimax-code", "minimax-code-cn", "xiaomi", "xiaomi-token-plan-sgp", "xiaomi-token-plan-ams", "xiaomi-token-plan-cn", "opengateway", "bizrouter", "mara", "github-copilot", "jetbrains-junie", "cursor",
];
const LEVELS: [&str; 8] = ["inherit", "off", "minimal", "low", "medium", "high", "xhigh", "max"];

thread_local! {
    /// 열려 있는 선택기(배정 뒤 배지를 다시 알리려고 쥔다).
    static OPEN: RefCell<Option<Rc<RefCell<ModelSelector>>>> = const { RefCell::new(None) };
    /// 선택기가 낸 선택(`SelectorEvent`는 글만 나르므로 따로 쌓는다).
    static PICKED: RefCell<VecDeque<ModelSelection>> = const { RefCell::new(VecDeque::new()) };
    /// 프리셋 첫 화면이 낸 동작.
    static PRESET_ACTIONS: RefCell<VecDeque<PresetAction>> = const { RefCell::new(VecDeque::new()) };
}

/// 레지스트리: models.yml + 번들 카탈로그 + 로컬 디스커버리(원본 `modelRegistry.refresh("offline")`의 모델 목록).
pub(super) fn load_registry(app: &App) -> Result<ModelRegistry, String> {
    let mut registry = ModelRegistry::load(&app.paths)?;
    registry.discover_local();
    Ok(registry)
}

fn provider_tier(registry: &ModelRegistry, provider: &str) -> (u8, usize) {
    let famous = FAMOUS.iter().position(|f| *f == provider);
    let tier = if registry.stored_or_env_auth(provider) {
        0
    } else if famous.is_some() {
        2
    } else {
        3
    };
    (tier, famous.unwrap_or(usize::MAX))
}

/// 원본 `compareRankedProviders`: 단계 → 유명 목록 위치 → 탭 라벨 → id.
fn ranked_providers(registry: &ModelRegistry, mut providers: Vec<String>) -> Vec<String> {
    let label = |p: &str| p.replace(['-', '_'], " ").to_uppercase();
    providers.sort_by(|a, b| {
        provider_tier(registry, a)
            .cmp(&provider_tier(registry, b))
            .then_with(|| locale_compare(&label(a), &label(b)))
            .then_with(|| locale_compare(a, b))
    });
    providers
}

/// 원본 `inferFallbackEfforts`(`ai/src/model-thinking.ts:1101`): 모델 계열을 모르는 모델의 추정 단계. models.yml 모델은 `thinking`이 없어
/// 레지스트리가 단계를 모르므로(`inferModelThinking` 미구현) 여기서 같은 규칙으로 잡는다. 알려진 계열(openai·gemini·anthropic) 추정은 없다.
fn fallback_efforts(m: &gjc_core::Model) -> Vec<&'static str> {
    const DEFAULT: [&str; 4] = ["minimal", "low", "medium", "high"];
    const WITH_XHIGH: [&str; 5] = ["minimal", "low", "medium", "high", "xhigh"];
    let compat_effort = m.compat.get("supportsReasoningEffort").and_then(Value::as_bool) != Some(false);
    let openai_format = m.compat.get("thinkingFormat").and_then(Value::as_str).is_none_or(|f| f == "openai");
    match m.api.as_str() {
        _ if m.id.rsplit('/').next().is_some_and(|t| t.eq_ignore_ascii_case("muse-spark-1.2")) => WITH_XHIGH.to_vec(),
        "anthropic-messages" => WITH_XHIGH.to_vec(),
        _ if m.name.contains("deepseek-v4") => WITH_XHIGH.to_vec(),
        "bedrock-converse-stream" => DEFAULT.to_vec(),
        "openai-completions" if m.provider == "omlx" => vec!["low", "medium", "high"],
        "openai-completions" if openai_format && compat_effort => WITH_XHIGH.to_vec(),
        "openai-responses" | "openai-codex-responses" => WITH_XHIGH.to_vec(),
        _ => DEFAULT.to_vec(),
    }
}

/// 원본 `getSelectableThinkingLevels`: `off`(Fable 5.2+ 등 항상 켜짐 모델은 생략, #7778) + 모델이 받는 단계.
fn selectable_levels(lm: &ListedModel) -> Vec<String> {
    let efforts: Vec<&str> = match &lm.model {
        Some(m) => match crate::host::meta::supported_efforts(m) {
            Ok(v) => v,
            Err(_) if m.thinking.is_none() && supports_reasoning_control(m) => fallback_efforts(m),
            Err(_) => Vec::new(),
        },
        None => Vec::new(),
    };
    selectable_thinking_levels(&lm.id, &efforts, None)
}

/// 모델이 추론 단계를 가지는가: 카탈로그의 `thinking`이 있거나, 없어도 추론 제어가 있으면 원본이 단계를 추정해 채운다(`inferModelThinking`).
pub fn has_thinking(m: &gjc_core::Model) -> bool {
    m.thinking.is_some() || supports_reasoning_control(m)
}

/// 원본 `deriveBillingPath`: 키 자격이면 `metered API`, 클라우드 전송이면 `cloud-project billing`.
pub(super) fn billing_label(registry: &ModelRegistry, lm: &ListedModel) -> Option<String> {
    if registry.effective_credential(&lm.provider) != "key" {
        return None;
    }
    Some(if matches!(lm.api.as_str(), "google-vertex" | "bedrock-converse-stream") { "cloud-project billing" } else { "metered API" }.to_string())
}

fn item_of(registry: &ModelRegistry, lm: &ListedModel) -> ModelItem {
    let m = lm.model.as_ref();
    ModelItem {
        provider: lm.provider.clone(),
        id: lm.id.clone(),
        model_id: lm.id.clone(),
        name: lm.name.clone(),
        selector: format!("{}/{}", lm.provider, lm.id),
        reasoning_control: m.is_some_and(supports_reasoning_control),
        always_explicit: matches!(lm.provider.as_str(), "openai" | "openai-codex") || m.is_some_and(is_direct_xai_effort_model),
        levels: selectable_levels(lm),
        supports_thinking_off: Some(model_supports_thinking_off(&lm.id)),
        billing: billing_label(registry, lm),
        ..Default::default()
    }
}

/// canonical 탭 항목: 대표 변형을 뒤에 두고 변형 수·검색 글을 붙인다.
fn canonical_items(registry: &ModelRegistry, listing: &[ListedModel]) -> Vec<ModelItem> {
    let refs: Vec<&ListedModel> = listing.iter().collect();
    let rank = |p: &str| registry.provider_rank(p);
    let catalog_order = registry.catalog_order();
    canonical_rows(&refs, &rank, &|sel| catalog_order.get(sel).copied().unwrap_or(usize::MAX), &gjc_session::canonical_labels(&registry.host_listing()))
        .into_iter()
        .filter_map(|row| {
            let (provider, id) = row.selected.split_once('/')?;
            let lm = listing.iter().find(|m| m.provider == provider && m.id == id)?;
            let mut item = item_of(registry, lm);
            let mut search = vec![row.canonical.clone(), lm.name.clone(), lm.provider.clone(), lm.id.clone(), lm.name.clone()];
            for (selector, name) in &row.variant_names {
                search.push(selector.clone());
                search.push(name.clone());
            }
            item.id = row.canonical.clone();
            item.selector = row.canonical;
            item.variants = Some(row.variants);
            item.search_text = search.join(" ");
            Some(item)
        })
        .collect()
}

/// 설정에 적힌 역할 값(문자열 또는 문자열 배열)의 앞 선택자.
pub(super) fn role_selectors(settings: &Settings, role: &str) -> Vec<String> {
    let container = if matches!(role, "default" | "image") { "modelRoles" } else { "task.agentModelOverrides" };
    match settings.get(container).and_then(Value::as_object).and_then(|o| o.get(role)) {
        Some(Value::String(s)) if !s.trim().is_empty() => vec![s.trim().to_string()],
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
        _ => Vec::new(),
    }
}

/// 역할 값의 선택자들. 에이전트 역할은 세션 범위 프로필이 깔 지정이 설정을 덮는다(원본 `settings.override("task.agentModelOverrides", …)`
/// 뒤의 `settings.get`).
pub(super) fn role_values(settings: &Settings, rt: &Runtime, role: &str) -> Vec<String> {
    if let Some(chain) = rt.active_profile().and_then(|p| p.agents.get(role)).filter(|c| !c.is_empty()) {
        return chain.clone();
    }
    role_selectors(settings, role)
}

/// 원본 선택기의 `activeModelProfile`: `session.getActiveModelProfile() ?? settings.get("modelProfile.default")`.
pub(super) fn active_profile_name(rt: &Runtime, settings: &Settings) -> Option<String> {
    rt.active_profile().map(|p| p.name.clone()).or_else(|| settings.get_str("modelProfile.default").filter(|n| !n.is_empty()).map(str::to_string))
}

/// 원본 `session.thinkingLevel`(`resolveThinkingLevelForModel`의 결과): 사고를 못 다루는 모델이면 정해지지 않아 `inherit`이다.
pub(super) fn session_level(app: &App, rt: &Runtime) -> String {
    if has_thinking(&rt.cfg.model) { app.thinking_level.clone() } else { "inherit".to_string() }
}

/// 원본 `#isActiveDefaultFallback`: 설정 기본 사슬이 둘 이상이고 지금 모델이 그 뒤쪽(대체) 선택자 하나로 풀린다.
fn is_active_default_fallback(rt: &Runtime, registry: &ModelRegistry, settings: &Settings) -> bool {
    let chain = role_selectors(settings, "default");
    chain.len() >= 2
        && chain[1..].iter().any(|s| registry.resolve(s).is_ok_and(|(m, _)| m.provider == rt.cfg.model.provider && m.id == rt.cfg.model.id))
}

/// `provider/id:level`에서 명시한 수준(없으면 `inherit`).
pub(super) fn explicit_level(selector: &str) -> String {
    selector.rsplit_once(':').map(|(_, l)| l).filter(|l| LEVELS.contains(l)).unwrap_or("inherit").to_string()
}

/// 원본 `#loadRoleModels`: 설정의 역할 값을 모델로 풀어 `ROLES` 순서로 돌려준다. DEFAULT가 설정에 없으면 현재 세션 모델이다.
pub(super) fn load_roles(app: &App, rt: &Runtime, registry: &ModelRegistry, settings: &Settings) -> Vec<Option<RoleAssign>> {
    // 원본: 프리셋이 켜져 있거나(세션 프로필 또는 `modelProfile.default`) 기본 사슬의 대체 모델로 돌고 있으면 DEFAULT는 지금 세션 모델·사고 단계다.
    let session_default = rt.has_model() && (active_profile_name(rt, settings).is_some() || is_active_default_fallback(rt, registry, settings));
    ROLES
        .iter()
        .map(|r| {
            if session_default && r.0 == "default" {
                return Some(RoleAssign { provider: rt.cfg.model.provider.clone(), model_id: rt.cfg.model.id.clone(), level: session_level(app, rt) });
            }
            let resolved = role_values(settings, rt, r.0).first().and_then(|head| {
                let (model, _) = registry.resolve(head).ok()?;
                Some(RoleAssign { provider: model.provider, model_id: model.id, level: explicit_level(head) })
            });
            // 모델 없이 연 세션(원본 `currentModel === undefined`)은 DEFAULT가 비어 `unset`으로 보인다.
            if resolved.is_none() && r.0 == "default" && rt.has_model() {
                return Some(RoleAssign { provider: rt.cfg.model.provider.clone(), model_id: rt.cfg.model.id.clone(), level: app.thinking_label.clone() });
            }
            resolved
        })
        .collect()
}

fn level_label(level: &str) -> &'static str {
    super::cmd_effort::metadata(level).0
}

pub(super) fn format_assigned(registry: &ModelRegistry, a: &RoleAssign) -> String {
    let mut label = format!("{}/{}", a.provider, a.model_id).split_whitespace().collect::<Vec<_>>().join(" ");
    if a.level != "inherit" {
        label.push_str(&format!(" ({})", level_label(&a.level)));
    }
    if let Some(m) = registry.find(&a.provider, &a.model_id)
        && let Some(b) = billing_label(registry, &ListedModel::from_model(m))
    {
        label.push_str(&format!(" [{b}]"));
    }
    truncate_to_width(&label, ROLE_BINDING_MAX_WIDTH, Ellipsis::Unicode, false)
}

/// 원본 `#formatRoleBinding`: 역할이 지금 무엇에 묶여 있는지.
fn role_bindings(registry: &ModelRegistry, settings: &Settings, rt: &Runtime, roles: &[Option<RoleAssign>]) -> Vec<String> {
    ROLES
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let selectors = role_values(settings, rt, r.0);
            let assigned = roles.get(i).and_then(Option::as_ref);
            let Some(head) = selectors.first() else {
                return assigned.map_or_else(|| if r.0 == "default" { "unset" } else { "inherits default" }.to_string(), |a| format_assigned(registry, a));
            };
            let inherited_level = head.strip_prefix("pi/default:").filter(|l| LEVELS.contains(l));
            let inherited = head == "pi/default" || inherited_level.is_some();
            if r.0 != "default" && selectors.len() == 1 && inherited {
                return inherited_level.map_or("inherits default".to_string(), |l| format!("inherits default ({l})"));
            }
            if let Some(a) = assigned {
                return format_assigned(registry, a);
            }
            let clean = head.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ");
            format!("{} (unavailable)", truncate_to_width(&clean, ROLE_BINDING_MAX_WIDTH, Ellipsis::Unicode, false))
        })
        .collect()
}

/// 한 번의 선택기 구성 패스 안에서 `registry.listing()`을 한 번만 읽는다(`#7971`, `ScopedCatalogReader`).
fn selector_data<F: FnOnce() -> Vec<ListedModel>>(
    app: &App,
    rt: &Runtime,
    registry: &ModelRegistry,
    catalog: &mut ScopedCatalogReader<ListedModel, F>,
    settings: &Settings,
    lazy_canonical: bool,
) -> ModelSelectorData {
    let listing = catalog.get();
    let items: Vec<ModelItem> = listing.iter().map(|lm| item_of(registry, lm)).collect();
    // 프리셋 첫 화면으로 열면 canonical 탭 자료는 모델 보기로 넘어갈 때 만든다(원본 `#initializeCatalogView`의 늦은 적재).
    let canonical = if lazy_canonical { Vec::new() } else { canonical_items(registry, listing) };
    let mut providers: Vec<String> = items.iter().map(|i| i.provider.clone()).collect();
    providers.extend(LOCAL_PROVIDERS.iter().map(|p| (*p).to_string()));
    providers.sort();
    providers.dedup();
    let roles = load_roles(app, rt, registry, settings);
    let bindings = role_bindings(registry, settings, rt, &roles);
    ModelSelectorData {
        items,
        canonical,
        providers: ranked_providers(registry, providers),
        roles,
        role_bindings: bindings,
        mru: Vec::new(),
        top_hint: ONBOARDING_HINT.to_string(),
        onboarding_hint: ONBOARDING_HINT.to_string(),
        error: None,
        empty_state: HashMap::new(),
        current: Some((rt.cfg.model.provider.clone(), rt.cfg.model.id.clone())),
        locale_compare,
        thinking_meta: Rc::new(|_, level| {
            let (label, description) = super::cmd_effort::metadata(level);
            (label.to_string(), description.to_string())
        }),
    }
}

/// 선택이 DEFAULT 대상을 포함하는가(`#8162/#8163`).
pub(super) fn selection_includes_default(selection: &ModelSelection) -> bool {
    selection.role == Some("default")
        || selection
            .roles
            .as_ref()
            .is_some_and(|roles| roles.contains(&"default"))
}

const DEFAULT_MODEL_QUEUED_STATUS: &str = "Default model change queued until the agent is idle.";
const DEFAULT_MODEL_ALREADY_PENDING_STATUS: &str =
    "A default model change is already queued until the agent is idle; pick again after it applies.";

/// 원본 `showModelSelector`(`/model`·Ctrl+L·Alt+P). `temporary`면 임시 전용(`temporaryOnly`)이다.
pub fn open(app: &mut App, rt: &Runtime, temporary: bool) {
    open_with(app, rt, temporary, false);
}

/// 프리셋 첫 화면에서 연 스마트 라우팅 패널을 닫은 뒤 첫 화면을 그 행에 커서를 둔 채 다시 연다.
pub fn open_presets_at_smart_routing(app: &mut App, rt: &mut Runtime) {
    open_with(app, rt, false, true);
}

fn open_with(app: &mut App, rt: &Runtime, temporary: bool, focus_smart_routing: bool) {
    let registry = match load_registry(app) {
        Ok(r) => r,
        Err(e) => {
            app.shared.chat.borrow_mut().show_error(&e);
            return;
        }
    };
    let settings = Settings::load(&app.paths, &app.cwd);
    let mut scoped_catalog = ScopedCatalogReader::new(|| registry.listing());
    // 원본 첫 보기: 임시 전용·검색 씨앗·`--models` 범위가 없으면 프리셋 첫 화면(`presets`), 프리셋이 하나도 없으면 모델 보기.
    let roles = load_roles(app, rt, &registry, &settings);
    let landing = if temporary { None } else { super::model_presets::landing_data(app, rt, &registry, &settings, &roles) };
    let data = selector_data(app, rt, &registry, &mut scoped_catalog, &settings, landing.is_some());
    let events = app.selector_events();
    let (e_sel, e_cancel) = (events.clone(), events.clone());
    let e_preset = events.clone();
    let mut selector = ModelSelector::new(
        data,
        temporary,
        None,
        Box::new(move |selection| {
            PICKED.with(|q| q.borrow_mut().push_back(selection));
            e_sel.borrow_mut().push_back(SelectorEvent::Select(String::new()));
        }),
        Box::new(move || e_cancel.borrow_mut().push_back(SelectorEvent::Cancel)),
    );
    if let Some(landing) = landing {
        let lazy_registry = registry.clone();
        selector = selector.with_lazy_canonical(Box::new(move || {
            let mut lazy_catalog = ScopedCatalogReader::new(|| lazy_registry.listing());
            canonical_items(&lazy_registry, lazy_catalog.get())
        }));
        let mut landing = PresetLanding::new(landing);
        if focus_smart_routing {
            landing.focus_smart_routing();
        }
        selector = selector.with_presets(
            landing,
            Box::new(move |action| {
                PRESET_ACTIONS.with(|q| q.borrow_mut().push_back(action));
                e_preset.borrow_mut().push_back(SelectorEvent::Select(String::new()));
            }),
        );
    }
    let typed = Rc::new(RefCell::new(selector));
    OPEN.with(|o| *o.borrow_mut() = Some(typed.clone()));
    let component: ComponentRef = typed;
    let gen_cell = Rc::new(std::cell::Cell::new(0u64));
    let gen_for_handler = gen_cell.clone();
    let generation = app.open_selector(
        component.clone(),
        component,
        Box::new(move |app, ev| {
            let selector_gen = gen_for_handler.get();
            match ev {
                SelectorEvent::Select(_) => {
                    while let Some(selection) = PICKED.with(|q| q.borrow_mut().pop_front()) {
                        // `#8162/#8163`: DEFAULT 변경이 이미 대기 중이면 중복 선택을 동기적으로 거절하고 선택기를 닫는다.
                        // 턴이 도는 중에 DEFAULT를 고르면 선택기를 먼저 닫고 상태 줄에 알린 뒤 유휴 시 적용되도록 큐에 넣는다.
                        if selection_includes_default(&selection) {
                            if app.default_model_change_pending {
                                close_generation(app, selector_gen);
                                app.shared
                                    .chat
                                    .borrow_mut()
                                    .show_status(DEFAULT_MODEL_ALREADY_PENDING_STATUS);
                                app.dirty.set(true);
                                continue;
                            }
                            if app.shared.busy.get() {
                                app.default_model_change_pending = true;
                                close_generation(app, selector_gen);
                                app.shared.chat.borrow_mut().show_status(DEFAULT_MODEL_QUEUED_STATUS);
                                app.dirty.set(true);
                                app.cmds.push_back(super::commands::Cmd::ModelApply(selection));
                                continue;
                            }
                        }
                        app.cmds.push_back(super::commands::Cmd::ModelApply(selection));
                    }
                    while let Some(action) = PRESET_ACTIONS.with(|q| q.borrow_mut().pop_front()) {
                        app.cmds.push_back(super::commands::Cmd::ModelPreset(action));
                    }
                }
                _ => {
                    close_generation(app, selector_gen);
                    PRESET_ACTIONS.with(|q| q.borrow_mut().clear());
                }
            }
        }),
    );
    gen_cell.set(generation);
}

pub(super) fn close(app: &mut App) {
    OPEN.with(|o| o.borrow_mut().take());
    app.close_selector();
}

fn close_generation(app: &mut App, generation: u64) {
    if app.active_selector_generation() == Some(generation) {
        OPEN.with(|o| o.borrow_mut().take());
    }
    app.close_selector_if_generation(generation);
}

/// 고른 모델을 실행기에 반영한다(요청의 모델·키·추론 수준·도구 설명, 세션 엔트리).
fn switch_runtime(app: &App, rt: &mut Runtime, registry: &ModelRegistry, selection: &ModelSelection, entries: &[&str]) -> Result<(), String> {
    let listed = registry.listing().into_iter().find(|m| m.provider == selection.provider && m.id == selection.model_id);
    let levels = listed.as_ref().map(selectable_levels).unwrap_or_default();
    let model = listed.and_then(|m| m.model).ok_or_else(|| format!("Model {}/{} is not supported by this build", selection.provider, selection.model_id))?;
    let api_key = registry.api_key(&model);
    if api_key.is_none() && !registry.provider_authenticated(&model.provider) {
        return Err(format!("No API key for {}/{}", model.provider, model.id));
    }
    let model_ref = format!("{}/{}", model.provider, model.id);
    // 기본 모델 체인 항목: 명시한 수준이 있으면 `선택자:수준` (`f721ce735e`: `inherit` 수용).
    let chain_entry = gjc_session::default_models::format_default_selector(
        &model.provider,
        &model.id,
        Some(&selection.selector),
        selection.thinking_level.as_deref(),
    );
    let level = gjc_session::default_models::resolve_default_thinking_level(
        selection.thinking_level.as_deref(),
        None,
        &app.thinking_level,
    )
    .to_string();
    let mut resolved = if levels.contains(&level) { Some(level.clone()) } else { crate::host::meta::resolve_thinking(Some(&model), &level) };
    if !model_supports_thinking_off(&model.id) && resolved.as_deref().is_none_or(|l| l == "off") {
        resolved = model
            .thinking
            .as_ref()
            .and_then(|t| t.default_level.clone())
            .filter(|l| l != "off")
            .or_else(|| levels.iter().find(|l| l.as_str() != "off").cloned());
    }
    let changed = resolved.as_deref().unwrap_or("off") != app.thinking_level;
    rt.cfg.options.api_key = api_key;
    rt.cfg.options.reasoning = resolved.as_deref().and_then(gjc_core::Effort::parse);
    rt.cfg.model = model;
    rt.sync_edit_mode_after_model_change();
    let Some(s) = rt.session.as_mut() else { return Ok(()) };
    let write = |r: gjc_session::session::Result<String>| {
        r.map(|_| ()).map_err(|e| super::ownership_ui::session_error_message(&e))
    };
    for entry in entries {
        match *entry {
            "temporary" => write(s.append_model_change(&model_ref, Some("temporary")))?,
            "thinking" => {
                if changed || selection.thinking_level.as_deref().is_some_and(|l| l != "inherit") {
                    write(s.append_thinking_level_change(Some(resolved.as_deref().unwrap_or("off"))))?;
                }
            }
            "chain" => write(s.append_raw_entry(
                "configured_model_chain",
                vec![
                    ("role", json!("default")),
                    ("entries", json!([chain_entry])),
                    ("origin", json!("model_selection")),
                    ("explicitHead", json!(true)),
                    ("cleared", json!(false)),
                ],
            ))?,
            _ => write(s.append_model_change(&model_ref, Some("default")))?,
        }
    }
    Ok(())
}

fn write_role(app: &App, role: &str, value: &str) -> Result<(), String> {
    let path = if matches!(role, "default" | "image") { format!("modelRoles.{role}") } else { format!("task.agentModelOverrides.{role}") };
    gjc_session::settings_write::set_global(&app.paths, &path, json!(value))
}

fn check_key(registry: &ModelRegistry, selection: &ModelSelection) -> Result<(), String> {
    let listed = registry.listing().into_iter().find(|m| m.provider == selection.provider && m.id == selection.model_id);
    match listed.and_then(|m| m.model) {
        Some(m) if registry.api_key(&m).is_some() || registry.provider_authenticated(&m.provider) => Ok(()),
        _ => Err(format!("No API key for {}/{}", selection.provider, selection.model_id)),
    }
}

/// 선택을 처리한다. 성공하면 선택기를 닫을지(임시·다중 배정)를 돌려준다.
fn apply_selection(app: &mut App, rt: &mut Runtime, registry: &ModelRegistry, selection: &ModelSelection) -> Result<bool, String> {
    let selector = &selection.selector;
    let Some(role) = selection.role else {
        switch_runtime(app, rt, registry, selection, &["temporary", "thinking"])?;
        super::pickers::sync_status(app, rt);
        app.shared.chat.borrow_mut().show_status(&format!("Temporary model: {selector}"));
        return Ok(true);
    };
    let level = selection.thinking_level.as_deref();
    if let Some(roles) = &selection.roles {
        let includes_default = roles.contains(&"default");
        check_key(registry, selection)?;
        if includes_default && level == Some("inherit") {
            return Err("Default model selection cannot inherit a thinking level".into());
        }
        if includes_default {
            // 기본 모델은 세션에도 반영한다(`setModel(model, "default")`).
            let plain = level.filter(|l| *l != "inherit").and_then(|l| selector.strip_suffix(&format!(":{l}"))).unwrap_or(selector);
            let default_selection = ModelSelection { selector: plain.to_string(), ..selection.clone() };
            switch_runtime(app, rt, registry, &default_selection, &["thinking", "chain", "default"])?;
        }
        for target in roles {
            write_role(app, target, selector)?;
        }
        super::pickers::sync_status(app, rt);
        let labels: Vec<&str> = roles.iter().filter_map(|t| ROLES.iter().find(|r| r.0 == *t)).map(|r| r.1).collect();
        let head = if includes_default { "All model targets set to" } else { "Role-agent models set to" };
        app.shared.chat.borrow_mut().show_status(&format!("{head} {selector} for {}.", labels.join(", ")));
        return Ok(true);
    }
    if role == "default" {
        check_key(registry, selection)?;
        if level == Some("inherit") {
            return Err("Default model selection cannot inherit a thinking level".into());
        }
        switch_runtime(app, rt, registry, selection, &["thinking", "chain", "default"])?;
        let value = match level {
            Some(l) => format!("{}:{l}", selection.selector),
            None => selection.selector.clone(),
        };
        write_role(app, "default", &value)?;
        super::pickers::sync_status(app, rt);
        app.shared.chat.borrow_mut().show_status(&format!("Default model: {selector}"));
        return Ok(false);
    }
    check_key(registry, selection)?;
    write_role(app, role, selector)?;
    app.shared.chat.borrow_mut().show_status(&format!("{role} agent model: {selector}"));
    Ok(false)
}

/// 선택기가 낸 선택을 반영하고 배지를 갱신한다(원본 `showModelSelector`의 `onSelect`).
pub fn apply(app: &mut App, rt: &mut Runtime, selection: ModelSelection) {
    let includes_default = selection_includes_default(&selection);
    let registry = match load_registry(app) {
        Ok(r) => r,
        Err(e) => {
            if includes_default {
                app.default_model_change_pending = false;
            }
            app.shared.chat.borrow_mut().show_error(&e);
            return;
        }
    };
    let outcome = apply_selection(app, rt, &registry, &selection);
    if includes_default {
        app.default_model_change_pending = false;
    }
    let settings = Settings::load(&app.paths, &app.cwd);
    let roles = load_roles(app, rt, &registry, &settings);
    let bindings = role_bindings(&registry, &settings, rt, &roles);
    let current = Some((rt.cfg.model.provider.clone(), rt.cfg.model.id.clone()));
    if let Some(selector) = OPEN.with(|o| o.borrow().clone()) {
        selector.borrow_mut().refresh_roles(roles, bindings, current);
    }
    match outcome {
        Ok(true) => close(app),
        Ok(false) => app.dirty.set(true),
        Err(e) => app.shared.chat.borrow_mut().show_error(&e),
    }
    app.dirty.set(true);
}

/// 프리셋 첫 화면의 동작(원본 `showModelSelector`의 `onSelect` 중 `profile`·`createProfile`·`renameProfile`·`deleteProfile` 분기와
/// `#enterSmartRoutingMode`).
pub async fn preset_action(app: &mut App, rt: &mut Runtime, action: PresetAction) {
    match action {
        PresetAction::Apply { name, set_default } => {
            // 원본: 켜기 전에 선택기를 먼저 닫는다(Enter가 소리 없이 남지 않게).
            close(app);
            match super::model_presets::apply_profile(app, rt, &name, set_default) {
                Ok(status) => app.shared.chat.borrow_mut().show_status(&status),
                Err(e) => app.shared.chat.borrow_mut().show_error(&e),
            }
        }
        PresetAction::SmartRouting => {
            close(app);
            super::routing_panel::open(app, rt, true);
        }
        PresetAction::CreateProfile => {
            // 원본: 선택기를 닫고(`done()`) 마법사를 연다.
            close(app);
            super::model_presets::create(app, rt).await;
        }
        PresetAction::RenameProfile(name) => {
            // 원본은 선택기를 닫지 않고 입력창 자리를 한 줄 입력으로 바꾼다. 닫히면 작성기가 돌아오므로 화면은 같다.
            close(app);
            super::model_presets::rename(app, &name).await;
        }
        PresetAction::DeleteProfile(name) => {
            close(app);
            super::model_presets::delete(app, rt, &name).await;
        }
        PresetAction::Stay | PresetAction::Cancel | PresetAction::Models { .. } => {}
    }
    app.dirty.set(true);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fable_5_2_omits_off_thinking_level_while_standard_thinking_model_keeps_it() {
        let mut fable = crate::runtime::unselected_model();
        fable.provider = "anthropic".into();
        fable.id = "claude-fable-5-2".into();
        fable.reasoning = true;
        fable.thinking = Some(gjc_core::ThinkingConfig {
            levels: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into(), "max".into()],
            default_level: Some("high".into()),
            mode: Some("adaptive".into()),
        });
        assert!(!model_supports_thinking_off(&fable.id));
        let fable_levels = selectable_thinking_levels(
            &fable.id,
            &["low", "medium", "high", "xhigh", "max"],
            None,
        );
        assert!(!fable_levels.iter().any(|l| l == "off"), "Fable 5.2 must omit off: {fable_levels:?}");
        assert!(fable_levels.iter().any(|l| l == "high"));

        let std_levels = selectable_thinking_levels(
            "claude-sonnet-4",
            &["low", "medium", "high"],
            None,
        );
        assert!(std_levels.iter().any(|l| l == "off"), "standard model keeps off: {std_levels:?}");
    }

    #[test]
    fn selection_includes_default_detects_single_and_multi_role_default() {
        let base = ModelSelection {
            provider: "anthropic".into(),
            model_id: "claude-sonnet-4".into(),
            selector: "anthropic/claude-sonnet-4".into(),
            role: Some("default"),
            roles: None,
            thinking_level: None,
        };
        assert!(selection_includes_default(&base));
        let worker = ModelSelection { role: Some("executor"), ..base.clone() };
        assert!(!selection_includes_default(&worker));
        let multi = ModelSelection { role: Some("executor"), roles: Some(vec!["executor", "default"]), ..base };
        assert!(selection_includes_default(&multi));
    }
}

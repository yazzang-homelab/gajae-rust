//! `/routing`(인자 없음)의 스마트 라우팅 패널 호스트(원본 `SelectorController#showModelSelector({smartRoutingOnly:true})`
//! 경로: `components/model-selector.ts`의 `smart-routing` viewMode + `RoutingSettingsService` 연결 +
//! `#runSmartRoutingIntent`의 상태·오류 표시 + `#refreshSmartRoutingUi`).
//!
//! 패널 컴포넌트는 `gjc_ui::components::smart_routing_panel`, 쓰기는 `crate::routing_settings`가 한다.
//! 인텐트는 `SelectorEvent::Select`를 통해 처리기로 오고 처리기가 서비스를 부른다(모델 선택기와 같은 흐름).

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use serde_json::{Map, Value};

use gjc_session::Settings;
use gjc_tui::component::ComponentRef;
use gjc_ui::components::smart_routing_panel::{
    PanelOptions, PanelState, PendingRefresh, PreviewTiers, RoutingSetup, SmartRoutingIntent, SmartRoutingPanel,
};

use super::driver::App;
use super::selector::SelectorEvent;
use crate::runtime::Runtime;
use crate::routing_settings as svc;

thread_local! {
    /// 열려 있는 패널(인텐트 결과·갱신을 다시 알리려고 쥔다).
    static OPEN: RefCell<Option<Rc<RefCell<SmartRoutingPanel>>>> = const { RefCell::new(None) };
    /// 패널이 낸 인텐트(`SelectorEvent::Select`는 신호만 나른다).
    static INTENTS: RefCell<VecDeque<SmartRoutingIntent>> = const { RefCell::new(VecDeque::new()) };
}

/// 손편집 확인이 뜰 때 패널에 돌린 가드 스냅샷(확인 뒤 재시도에 쓴다).
struct Host {
    svc: svc::Service,
    scoped: bool,
    guard: Option<svc::ConfirmGuard>,
}

/// `RoutingSetup` ↔ 원본 `AutoroutingSetup` JSON.
fn setup_value(draft: &RoutingSetup) -> Value {
    let mut setup = Map::new();
    setup.insert("schema".into(), Value::from(1));
    setup.insert("providers".into(), Value::Array(draft.providers.iter().map(|p| Value::from(p.clone())).collect()));
    if let Some(models) = &draft.models {
        setup.insert("models".into(), Value::Array(models.iter().map(|m| Value::from(m.clone())).collect()));
    }
    Value::Object(setup)
}

fn setup_draft(value: &Value) -> RoutingSetup {
    RoutingSetup {
        providers: value.get("providers").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default(),
        models: value.get("models").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()),
    }
}

fn preview_tiers(tiers: &Value) -> PreviewTiers {
    let chain = |name: &str| tiers.get(name).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    PreviewTiers { fast: chain("fast"), balanced: chain("balanced"), strong: chain("strong") }
}

fn get_path<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = value;
    for seg in path.split('.') {
        cur = cur.get(seg)?;
    }
    Some(cur)
}

/// 원본 `#smartRoutingIsStale`: 출처가 있고 setup이 유효한데 생성이 깨지거나 map/catalog/hand-edit이면 stale.
fn is_stale(svc: &svc::Service, settings: &Settings, setup: &Value) -> bool {
    let Some(provenance) = settings.get("task.autorouting.provenance") else { return false };
    if !crate::host::config::setup_valid(setup) {
        return false;
    }
    let Ok(preview) = svc.preview(setup) else { return true };
    // 원본은 tiers 부재에 `{}`를 넘긴다(지문 계산의 입력).
    let empty = Value::Object(Map::new());
    let tiers = settings.get("task.autorouting.tiers").unwrap_or(&empty);
    match svc::provenance_state(provenance, &preview.catalog_fingerprint, Some(tiers)) {
        Ok((stale_map, stale_catalog, hand_edited)) => stale_map || stale_catalog || hand_edited,
        Err(()) => true,
    }
}

/// 원본 `#enterSmartRoutingMode`의 패널 초기값 + `refreshSmartRoutingState`의 갱신값을 한 함수로:
/// `committed`가 있으면 커밋된 preview의 값을, 없으면 설정을 다시 읽어 만든다.
fn panel_state(host: &Host, settings: &Settings, committed: Option<(&Value, &svc::Generated)>) -> PanelState {
    let setup_v = match committed {
        Some((setup, _)) => setup.clone(),
        None => svc::stored_or_default_setup(settings, &host.svc.order),
    };
    let draft = setup_draft(&setup_v);
    let enabled = settings.get("task.autorouting.enabled") == Some(&Value::Bool(true));
    let generated = settings.get("task.autorouting.setup").is_some()
        || settings.get("task.autorouting.provenance").is_some()
        || settings.get("task.autorouting.tiers").and_then(Value::as_object).is_some_and(|m| !m.is_empty());
    let provenance_recorded = committed.is_some() || settings.get("task.autorouting.provenance").is_some();
    let stale = if committed.is_some() { false } else { is_stale(&host.svc, settings, &setup_v) };
    let (reordered, missing) = svc::provider_order_hint(&draft.providers, &host.svc.order);
    // 원본 `effectiveDiffersFromSaved`: 커밋된 선언과 병합(유효) 설정이 다른가.
    let effective_differs = match committed {
        Some((setup, generated)) => {
            settings.get("task.autorouting.setup") != Some(setup)
                || settings.get("task.autorouting.tiers") != Some(&generated.tiers)
                || settings.get("task.autorouting.provenance") != Some(&generated.provenance)
        }
        None => false,
    };
    let preview = match committed {
        Some((_, generated)) => Ok(preview_tiers(&generated.tiers)),
        None => host.svc.preview(&setup_v).map(|preview| preview_tiers(&preview.tiers)),
    };
    PanelState {
        setup: draft,
        enabled,
        generated_setup: generated,
        provenance_recorded,
        stale,
        order_reordered: reordered,
        order_missing: missing,
        effective_differs,
        preview,
    }
}

/// 프리셋 첫 화면의 스마트 라우팅 행이 `(stale)`인가(원본 `#smartRoutingIsStale()`, 저장된 setup이나 공급자 순위의 기본값으로 판정).
pub(super) fn is_stale_now(registry: &gjc_session::ModelRegistry, settings: &Settings) -> bool {
    let listing: Vec<(String, String)> = registry.autorouting_listing().iter().map(|m| (m.provider.clone(), m.id.clone())).collect();
    let order = svc::order_of(&listing, settings);
    let setup_v = svc::stored_or_default_setup(settings, &order);
    is_stale(&svc::Service { catalog: listing, order }, settings, &setup_v)
}

/// `/routing` → `showModelSelector({smartRoutingOnly:true})`(원본 `handleTui`의 `arg === ""` 경로).
/// `from_presets`면 `/model` 프리셋 첫 화면의 `Smart routing setup` 행에서 들어온 것이다: 닫으면 첫 화면으로 돌아간다(원본 `#switchToPresetMode`).
pub fn open(app: &mut App, rt: &Runtime, from_presets: bool) {
    let registry = match super::model_picker::load_registry(app) {
        Ok(r) => r,
        Err(e) => {
            app.shared.chat.borrow_mut().show_error(&e);
            return;
        }
    };
    let settings = Settings::load(&app.paths, &app.cwd);
    let listing: Vec<(String, String)> = registry.autorouting_listing().iter().map(|m| (m.provider.clone(), m.id.clone())).collect();
    let order = svc::order_of(&listing, &settings);
    let setup_v = svc::stored_or_default_setup(&settings, &order);
    if setup_v.get("providers").and_then(Value::as_array).is_none_or(|p| p.is_empty()) {
        // 원본: 생성할 공급자가 없으면 진입을 거절한다(그냥 닫는다).
        return;
    }
    let scoped = super::cmd_routing::scoped_session(app, rt);
    let host = Rc::new(RefCell::new(Host { scoped, guard: None, svc: svc::Service { catalog: listing, order } }));
    let read_only = scoped || !svc::durable_ok(&app.paths);
    let (reordered, missing) = svc::provider_order_hint(&setup_draft(&setup_v).providers, &host.borrow().svc.order);
    let events = app.selector_events();
    let (e_intent, e_cancel) = (events.clone(), events);
    let g = host.clone();
    let panel = SmartRoutingPanel::new(PanelOptions {
        hint: if scoped { "Showing models from --models scope".to_string() } else { super::model_picker::ONBOARDING_HINT.to_string() },
        setup: setup_draft(&setup_v),
        enabled: settings.get("task.autorouting.enabled") == Some(&Value::Bool(true)),
        generated_setup: settings.get("task.autorouting.setup").is_some()
            || settings.get("task.autorouting.provenance").is_some()
            || settings.get("task.autorouting.tiers").and_then(Value::as_object).is_some_and(|m| !m.is_empty()),
        provenance_recorded: settings.get("task.autorouting.provenance").is_some(),
        stale: is_stale(&host.borrow().svc, &settings, &setup_v),
        order_reordered: reordered,
        order_missing: missing,
        read_only,
        effective_differs: false,
        preview: host.borrow().svc.preview(&setup_v).map(|p| preview_tiers(&p.tiers)),
        generate_preview: Box::new(move |draft| g.borrow().svc.preview(&setup_value(draft)).map(|p| preview_tiers(&p.tiers))),
        on_intent: Box::new(move |intent| {
            INTENTS.with(|q| q.borrow_mut().push_back(intent));
            e_intent.borrow_mut().push_back(SelectorEvent::Select(String::new()));
        }),
        on_cancel: Box::new(move || e_cancel.borrow_mut().push_back(SelectorEvent::Cancel)),
    });
    let typed = Rc::new(RefCell::new(panel));
    OPEN.with(|o| *o.borrow_mut() = Some(typed.clone()));
    let component: ComponentRef = typed;
    app.open_selector(
        component.clone(),
        component,
        Box::new(move |app, ev| match ev {
            SelectorEvent::Select(_) => {
                while let Some(intent) = INTENTS.with(|q| q.borrow_mut().pop_front()) {
                    run_intent(app, &host, intent);
                }
            }
            _ => {
                OPEN.with(|o| o.borrow_mut().take());
                INTENTS.with(|q| q.borrow_mut().clear());
                app.close_selector();
                if from_presets {
                    app.cmds.push_back(super::commands::Cmd::ModelPresetsBack);
                }
            }
        }),
    );
}

/// 인텐트 실행(원본 `onSelect` → `applySmartRouting`/`refreshSmartRouting`/`clearGeneratedSetup`/`setAutoroutingEnabled`
/// + `#runSmartRoutingIntent`의 `<Label> smart-routing settings saved.`·오류 표시).
fn run_intent(app: &mut App, host: &Rc<RefCell<Host>>, intent: SmartRoutingIntent) {
    type Written = Option<(Value, svc::Generated)>;
    let (label, result): (&str, Result<Written, svc::Fail>) = {
        let mut host = host.borrow_mut();
        let settings = Settings::load(&app.paths, &app.cwd);
        match &intent {
            SmartRoutingIntent::Apply { draft, confirm_hand_edit } => {
                let confirm = confirm_hand_edit.then(|| host.guard.take()).flatten();
                let setup = setup_value(draft);
                ("Apply", host.svc.apply(&app.paths, &settings, &setup, confirm, host.scoped).map(|g| Some((setup, g))))
            }
            SmartRoutingIntent::Refresh { confirm_hand_edit } => {
                let confirm = confirm_hand_edit.then(|| host.guard.take()).flatten();
                ("Refresh", host.svc.refresh(&app.paths, &settings, confirm, host.scoped).map(|g| {
                    // 커밋된 setup은 서비스가 전역에 다시 쓴 값이다.
                    let setup = get_path(settings.global_layer(), "task.autorouting.setup").cloned().unwrap_or_default();
                    Some((setup, g))
                }))
            }
            SmartRoutingIntent::Clear => ("Clear", host.svc.clear(&app.paths, host.scoped).map(|_| None)),
            SmartRoutingIntent::Toggle { enabled } => ("Toggle", host.svc.set_enabled(&app.paths, host.scoped, *enabled).map(|_| None)),
        }
    };
    let Some(panel) = OPEN.with(|o| o.borrow().clone()) else { return };
    match result {
        Ok(committed) => {
            let settings = Settings::load(&app.paths, &app.cwd);
            let mut chat = app.shared.chat.borrow_mut();
            chat.show_status(&format!("{label} smart-routing settings saved."));
            // 원본 hot-reload watcher: 적힌 병합 설정의 자동 라우팅 범위가 무효면 검증 실패 경고가 붙는다.
            if crate::autorouting::invalid(settings.get("task.autorouting")) {
                chat.show_warning("Configuration hot reload validate failed (SETTINGS_INVALID). Repair the configuration file and save again.");
            }
            drop(chat);
            let state = panel_state(&host.borrow(), &settings, committed.as_ref().map(|(s, g)| (s, g)));
            panel.borrow_mut().committed(state, &intent);
        }
        Err(svc::Fail::ConfirmRequired(confirmation)) => {
            let svc::Confirmation { pending_refresh, global, effective } = *confirmation;
            host.borrow_mut().guard = Some(svc::ConfirmGuard { global, effective });
            app.shared.chat.borrow_mut().show_error("Generated autorouting tiers were hand-edited; explicit confirmation is required.");
            panel.borrow_mut().ask_hand_edit(pending_refresh.map(|p| PendingRefresh {
                providers: p.setup.get("providers").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default(),
                models: p.setup.get("models").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()),
                tiers: preview_tiers(&p.preview.tiers),
            }));
        }
        Err(svc::Fail::Message(message)) => {
            app.shared.chat.borrow_mut().show_error(&message);
            panel.borrow_mut().intent_failed(&message, &intent);
        }
    }
}

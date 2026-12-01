//! `/effort [단계]`(원본 `showEffortSelector`·`ThinkingSelectorComponent`·`thinking-metadata.ts`).
//!
//! 이식하지 않은 것(이유): MiniMax M2.x의 always-on/toggle 문구(이 빌드는 해당 공급자 메타데이터를 쓰지 않는다), 선택기 위아래
//! `DynamicBorder` 사이의 단계 목록 대신 `framed_select`를 쓴 점(테두리·목록 모양은 같다), 설정 변경 알림(`notifyConfigChanged`: 구독자 없음).

use std::cell::RefCell;
use std::rc::Rc;

use gjc_tui::component::{ComponentRef, Container, component_ref};
use gjc_tui::components::SelectItem;
use gjc_ui::components::chrome::{FramedSelectOptions, framed_select};
use gjc_ui::components::dynamic_border::DynamicBorder;
use gjc_ui::components::dynamic_theme_text::DynamicThemeText;
use gjc_ui::theme_keys::ThemeColor;

use super::commands::Cmd;
use super::driver::App;
use super::selector::SelectorEvent;
use crate::runtime::Runtime;

/// 원본 `THINKING_LEVEL_METADATA`.
pub(super) fn metadata(level: &str) -> (&'static str, &'static str) {
    match level {
        "inherit" => ("inherit", "Inherit session default"),
        "off" => ("off", "No reasoning"),
        "minimal" => ("min", "Very brief reasoning (~1k tokens)"),
        "low" => ("low", "Light reasoning (~2k tokens)"),
        "medium" => ("medium", "Moderate reasoning (~8k tokens)"),
        "high" => ("high", "Deep reasoning (~16k tokens)"),
        "xhigh" => ("xhigh", "Maximum reasoning (~32k tokens)"),
        _ => ("max", "Absolute maximum reasoning"),
    }
}

fn available_levels(rt: &Runtime) -> Vec<&'static str> {
    let mut levels = vec!["inherit", "off"];
    levels.extend(crate::host::meta::supported_efforts(&rt.cfg.model).unwrap_or_default());
    levels
}

/// `/effort`(인자 없음): 단계 선택기를 연다. 단계를 고르면 적용 범위(세션/기본값) 선택기로 넘어간다.
pub fn selector(app: &mut App, rt: &mut Runtime) {
    let current = app.thinking_level.clone();
    let t = gjc_ui::theme_state::theme();
    let items: Vec<SelectItem> = available_levels(rt)
        .into_iter()
        .map(|l| {
            let (label, description) = metadata(l);
            let label = if l == current { format!("{label}{}", t.fg(gjc_ui::theme_keys::ThemeColor::Muted, " (current)")) } else { label.to_string() };
            SelectItem { value: l.to_string(), label, description: Some(description.to_string()), ..Default::default() }
        })
        .collect();
    let len = items.len();
    app.open_framed_select(
        None,
        &items,
        len,
        Some(&current),
        Box::new(move |app, ev| match ev {
            SelectorEvent::Cancel => app.close_selector(),
            SelectorEvent::Select(level) => scope_selector(app, level),
            _ => {}
        }),
    );
}

fn scope_selector(app: &mut App, level: String) {
    let items = vec![
        SelectItem { value: "session".into(), label: "Apply for this session".into(), description: Some("Use this effort until the session changes it again".into()), ..Default::default() },
        SelectItem { value: "default".into(), label: "Set as default".into(), description: Some("Save this effort for future sessions".into()), ..Default::default() },
    ];
    // 원본 `#renderScopeList`: 테두리 · 흐린 설명줄(`  Reasoning effort: …`, 들여쓰기 두 칸) · 목록 · 테두리.
    let events = app.selector_events();
    let (e1, e2) = (events.clone(), events);
    let framed = framed_select(
        None,
        &items,
        FramedSelectOptions {
            max_visible: Some(2),
            on_select: Some(Box::new(move |item| e1.borrow_mut().push_back(SelectorEvent::Select(item.value.clone())))),
            on_cancel: Some(Box::new(move || e2.borrow_mut().push_back(SelectorEvent::Cancel))),
            ..Default::default()
        },
    );
    let caption = format!("  Reasoning effort: {}", metadata(&level).0);
    let mut container = Container::new();
    container.add_child(component_ref(DynamicBorder::new(None)));
    container.add_child(component_ref(DynamicThemeText::new(move || gjc_ui::theme_state::theme().fg(ThemeColor::Muted, &caption))));
    let focus: ComponentRef = framed.select_list.clone();
    container.add_child(focus.clone());
    container.add_child(component_ref(DynamicBorder::new(None)));
    let component: ComponentRef = Rc::new(RefCell::new(container));
    app.open_selector(
        component,
        focus,
        Box::new(move |app, ev| match ev {
            SelectorEvent::Cancel => app.close_selector(),
            SelectorEvent::Select(scope) => {
                app.close_selector();
                app.cmds.push_back(Cmd::SetThinking { level: level.clone(), persist: scope == "default" });
            }
            _ => {}
        }),
    );
}

/// `/effort <단계>`: 모르는 단계는 사용법을 보인다.
pub fn effort(app: &mut App, rt: &mut Runtime, arg: &str) {
    let level = arg.to_lowercase();
    if available_levels(rt).contains(&level.as_str()) {
        set_thinking(app, rt, &level, false);
    } else {
        let list = available_levels(rt).join(", ");
        app.shared.chat.borrow_mut().show_warning(&format!("Unknown effort \"{arg}\". Available: {list}"));
    }
}

/// 원본 `setThinkingLevelForControl`: 요청에 반영하고 세션에 `thinking_level_change`를 적는다.
pub fn set_thinking(app: &mut App, rt: &mut Runtime, level: &str, persist: bool) {
    if let Some((requested, effective)) = apply_thinking(app, rt, level, persist) {
        let scope = if persist { "Default reasoning effort" } else { "Reasoning effort" };
        app.shared.chat.borrow_mut().show_status(&format!("{scope} set to {requested}. Effective effort: {}.", metadata(&effective).0));
    }
}

/// `/settings`의 `defaultThinkingLevel`(원본 `session.setThinkingLevel(level, true)`): 알림 없이 적용한다.
pub fn apply_level(app: &mut App, rt: &mut Runtime, level: &str) {
    apply_thinking(app, rt, level, true);
}

/// 적용하고 `(요청 이름, 실제 단계)`를 돌려준다. 저장에 실패하면 `None`.
pub(super) fn apply_thinking(app: &mut App, rt: &mut Runtime, level: &str, persist: bool) -> Option<(String, String)> {
    let resolved = crate::host::meta::resolve_thinking(Some(&rt.cfg.model), level);
    rt.cfg.options.reasoning = resolved.as_deref().and_then(gjc_core::Effort::parse);
    // 원본 `setThinkingLevelForControl`이 적는 엔트리: 세션 범위는 `operatorIntent`가 붙은 하나(단계가 그대로이거나 inherit면 요청 단계로),
    // 기본값 범위는 고른 단계 하나 뒤에 `inherit`를 하나 더 적는다(실측: 단계가 그대로인 경우만 확인).
    let effective_level = if level == "inherit" { resolved.clone().unwrap_or_else(|| "off".into()) } else { level.to_string() };
    let written = rt.session.as_mut().map(|s| {
        if persist {
            s.append_thinking_level_change(Some(&effective_level)).and_then(|_| s.append_thinking_level_change(Some("inherit")))
        } else {
            s.append_raw_entry("thinking_level_change", vec![("thinkingLevel", serde_json::json!(effective_level)), ("operatorIntent", serde_json::json!(true))])
        }
    });
    if let Some(Err(e)) = written {
        app.shared.chat.borrow_mut().show_error(&format!("Failed to persist session entry: {e}"));
    }
    if persist && let Err(e) = gjc_session::settings_write::set_global(&app.paths, "defaultThinkingLevel", serde_json::json!(level)) {
        app.shared.chat.borrow_mut().show_error(&e);
        return None;
    }
    let effective = resolved.unwrap_or_else(|| "off".to_string());
    app.thinking_level = effective.clone();
    app.status_data.borrow_mut().session.thinking_level = Some(effective.clone());
    app.update_chrome();
    let requested = if level == "inherit" { "inherit".to_string() } else { metadata(level).0.to_string() };
    Some((requested, effective))
}

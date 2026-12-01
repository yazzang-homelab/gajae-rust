//! `/fast [on|off|status]`(원본 `builtin-registry.ts` `fast`의 `handleTui`와 `helpers/fast-status-report.ts`).

use std::cell::RefCell;
use std::rc::Rc;

use gjc_session::Settings;
use gjc_tui::components::{Spacer, Text};
use gjc_ui::components::dynamic_border::DynamicBorder;
use gjc_ui::components::model_selector::ROLES;
use gjc_ui::theme_keys::ThemeColor;
use gjc_ui::theme_state::theme;

use super::driver::App;
use crate::runtime::Runtime;

pub fn fast(app: &mut App, rt: &mut Runtime, args: &str) {
    let arg = args.trim().to_lowercase();
    let message = match arg.as_str() {
        "" | "toggle" => {
            let enabled = rt.toggle_fast_mode();
            format!("Fast mode {}.", if enabled { "enabled" } else { "disabled" })
        }
        "on" => {
            rt.set_fast_mode(true);
            "Fast mode enabled.".to_string()
        }
        "off" => {
            rt.set_fast_mode(false);
            "Fast mode disabled.".to_string()
        }
        "status" => {
            let report = status_report(app, rt);
            let mut chat = app.shared.chat.borrow_mut();
            chat.add(Rc::new(RefCell::new(Spacer::new(1))));
            chat.add(Rc::new(RefCell::new(DynamicBorder::new(None))));
            chat.add(Rc::new(RefCell::new(Text::new(report, 1, 0, None))));
            chat.add(Rc::new(RefCell::new(DynamicBorder::new(None))));
            return;
        }
        _ => {
            app.shared.chat.borrow_mut().show_status("Usage: /fast [on|off|status]");
            return;
        }
    };
    // 원본 `refreshStatusLine`: 모델 칸의 fast 표시를 바로 고친다.
    app.status_data.borrow_mut().session.fast_mode_active = rt.is_fast_mode_active();
    app.shared.chat.borrow_mut().show_status(&message);
}

/// 원본 `#subagentServiceTier`: `task.serviceTier`(`inherit`이면 세션 등급, `none`이면 없음).
fn subagent_tier(settings: &Settings, main: Option<&str>) -> Option<String> {
    match settings.get_str("task.serviceTier").unwrap_or("inherit") {
        "inherit" => main.map(str::to_string),
        "none" => None,
        t => Some(t.to_string()),
    }
}

/// 원본 `buildFastStatusReport` + `formatFastStatusReport`: 현재 모델 줄과 지정된 역할 줄(풀리지 않는 역할은 뺀다).
fn status_report(app: &App, rt: &Runtime) -> String {
    let t = theme();
    let icon = t.icon().fast.to_string();
    let off = t.fg(ThemeColor::Dim, "off");
    let settings = Settings::load(&app.paths, &app.cwd);
    let registry = gjc_session::ModelRegistry::load(&app.paths).ok();
    let current = &rt.cfg.model;
    let current_fast = rt.is_fast_mode_active();
    let main_tier = rt.service_tier();
    let sub_tier = subagent_tier(&settings, main_tier);
    let mut lines = vec!["Fast 모드 상태".to_string()];
    let row = |label: &str, provider: &str, id: &str, fast: bool| format!("{label}: {provider}/{id} {}", if fast { icon.as_str() } else { off.as_str() });
    lines.push(row("현재 모델", &current.provider, &current.id, current_fast));
    for (role, tag, _, _, is_subagent) in ROLES {
        let selector = super::model_picker::role_selectors(&settings, role).into_iter().next();
        let model = match (&selector, &registry) {
            (Some(s), Some(r)) => r.resolve(s).ok().map(|(m, _)| m),
            (None, _) if role == "default" => Some(current.clone()),
            _ => None,
        };
        let Some(model) = model else { continue };
        let fast = if is_subagent {
            gjc_core::model::is_fast_mode_effective_for_provider(sub_tier.as_deref(), &model.provider, model.supports_service_tier())
        } else if model.provider == current.provider && model.id == current.id {
            current_fast
        } else {
            gjc_core::model::is_fast_mode_effective_for_provider(main_tier, &model.provider, model.supports_service_tier())
        };
        lines.push(row(tag, &model.provider, &model.id, fast));
    }
    lines.join("\n")
}

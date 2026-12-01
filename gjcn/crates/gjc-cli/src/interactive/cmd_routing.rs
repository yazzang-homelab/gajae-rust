//! `/routing [on|off|status]`(원본 `builtin-registry.ts` 1447 `routing`의 `handleTui`와 `handle`).
//!
//! 인자 없는 `/routing`은 원본처럼 스마트 라우팅 패널(`showModelSelector({smartRoutingOnly: true})`)을 연다
//! (`routing_panel.rs` + `gjc_ui::components::smart_routing_panel` + `crate::routing_settings`).

use std::cell::RefCell;
use std::rc::Rc;

use gjc_session::Settings;
use gjc_tui::components::{Spacer, Text};
use gjc_ui::components::dynamic_border::DynamicBorder;
use serde_json::Value;

use super::driver::App;
use crate::runtime::Runtime;

pub fn routing(app: &mut App, rt: &mut Runtime, args: &str) {
    let arg = args.trim().to_lowercase();
    let mut toggled = false;
    match arg.as_str() {
        "on" | "off" => {
            // 원본 `#runSmartRoutingIntent`는 진행 상태를 먼저 띄운다(성공하면 "saved."가 덮어쓴다).
            app.shared.chat.borrow_mut().show_status("Toggle smart-routing settings…");
            if let Err(message) = set_enabled(app, rt, arg == "on") {
                // 원본은 서비스가 `ctx.showError`로 띄운 뒤 같은 오류를 다시 던지고, 명령 발송 경로가
                // 한 번 더 띄워 화면에는 Error 줄이 두 번 남는다.
                let mut chat = app.shared.chat.borrow_mut();
                chat.show_error(&message);
                chat.show_error(&message);
                return;
            }
            // 원본: durable 저장이 되면 "saved"(메모리만이면 "updated in memory").
            // 이 재구현은 TUI에서 config.yml에 항상 쓰므로 persisted 분기다.
            app.shared.chat.borrow_mut().show_status("Toggle smart-routing settings saved.");
            toggled = true;
        }
        // 원본 `handleTui`: 인자 없는 `/routing`은 스마트 라우팅 패널을 연다(보고는 띄우지 않는다).
        "" => {
            super::routing_panel::open(app, rt, false);
            return;
        }
        "status" => {}
        _ => {
            app.shared.chat.borrow_mut().show_status("Usage: /routing [on|off|status]");
            return;
        }
    }
    // 원본 `handleTui`의 보고 배치: Spacer(1) + DynamicBorder + Text(report, 1, 0) + DynamicBorder.
    let settings = Settings::load(&app.paths, &app.cwd);
    let report = crate::autorouting::status_report(settings.get("task.autorouting"));
    let mut chat = app.shared.chat.borrow_mut();
    chat.add(Rc::new(RefCell::new(Spacer::new(1))));
    chat.add(Rc::new(RefCell::new(DynamicBorder::new(None))));
    chat.add(Rc::new(RefCell::new(Text::new(report, 1, 0, None))));
    chat.add(Rc::new(RefCell::new(DynamicBorder::new(None))));
    // 원본 hot-reload watcher: 토글로 적힌 병합 설정이 무효면 검증 실패 경고가 보고 뒤에 붙는다
    // (유효하고 변화가 없으면 아무 말도 없다). 자동 라우팅 범위의 무효만 본다.
    if toggled && crate::autorouting::invalid(settings.get("task.autorouting")) {
        chat.show_warning("Configuration hot reload validate failed (SETTINGS_INVALID). Repair the configuration file and save again.");
    }
}

/// 원본 `SelectorController#setAutoroutingEnabled` → `RoutingSettingsService#assertWritable` +
/// `buildAutoroutingEnabledPatch`: 범위 세션이거나 durable 설정을 못 쓰면 원문 오류를 돌려주고,
/// 아니면 `task.autorouting.enabled`를 전역 `config.yml`에 쓴다.
pub(super) fn set_enabled(app: &App, rt: &Runtime, enabled: bool) -> Result<(), String> {
    if scoped_session(app, rt) {
        return Err("Smart-routing settings are read-only in a --models-scoped session.".to_string());
    }
    // 원본 `canWriteDurableConfig` 거절: durable `config.yml`이 읽히지 않으면 쓰기 자체를 거절한다.
    let file = app.paths.config_yml();
    if let Ok(text) = std::fs::read_to_string(&file) {
        match serde_yaml_ng::from_str::<Value>(&text) {
            Ok(Value::Object(_)) | Ok(Value::Null) => {}
            _ => return Err("Cannot change smart-routing settings while durable config is unavailable.".to_string()),
        }
    }
    gjc_session::settings_write::set_global(&app.paths, "task.autorouting.enabled", serde_json::json!(enabled))
}

/// 원본 `session.scopedModels.length > 0` 판정: 시작 인자 `--models`, 없으면 설정 `enabledModels`의 패턴을
/// 레지스트리에서 풀어(`main.ts` 2450 `resolveModelScope`) 하나라도 맞으면 범위 세션이다.
pub(super) fn scoped_session(app: &App, rt: &Runtime) -> bool {
    let patterns: Vec<String> = match rt.launch_models() {
        Some(models) => models.to_vec(),
        None => {
            let settings = Settings::load(&app.paths, &app.cwd);
            settings
                .get("enabledModels")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default()
        }
    };
    if patterns.is_empty() {
        return false;
    }
    let Ok(registry) = gjc_session::ModelRegistry::load(&app.paths) else { return false };
    !registry.resolve_scope(&patterns, &mut Vec::new()).is_empty()
}

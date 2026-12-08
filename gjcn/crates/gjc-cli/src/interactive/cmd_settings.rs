//! `/settings`·`/language`(원본 `showSettingsSelector`·`handleSettingChange`와 `/language`의 `handleTui`).
//!
//! 선택기 본체는 `gjc-ui`의 `SettingsSelector`다. 여기서는 콜백을 이 앱에 이어 준다: 값은 전역 `config.yml`에 쓰고(`settings_write`),
//! 부수 효과는 큐에 쌓아 두었다가 메인 루프가 `Cmd::SettingChange`로 실행기와 함께 적용한다(원본 `handleSettingChange`).
//!
//! 이식하지 않은 것(이유): 상태줄 맞춤 편집기와 `statusLine.*`의 실시간 반영(이 구현의 상태줄은 기본 프리셋 고정이다), 펫(`pet.mode`: 펫 위젯이 없다),
//! `modelProfile.default`의 즉시 적용(모델 프로필 활성화가 없다), 공급자 순서 편집기, 알림·플러그인·GJC 번들 탭(바탕 기능이 없다),
//! `irc.*`·`mcp.notifications`·`stt.enabled`·검색 공급자 설정의 실행 중 반영(해당 기능이 없다). 이 값들은 파일에는 원본처럼 쓰인다.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use gjc_session::models::ModelRegistry;
use gjc_session::settings_write::set_global;
use gjc_session::Settings;
use gjc_ui::components::settings_selector::{
    SettingsCallbacks, SettingsRuntimeContext, SettingsSelector, ThinkingCommitOutcome, ValueWriter,
};
use gjc_ui::theme_state;
use gjc_ui::ui_language::{UI_LANGUAGES, parse_ui_language, resolve_ui_language, ui_language_label, ui_string};
use serde_json::{Value, json};

use super::commands::Cmd;
use super::driver::App;
use super::selector::SelectorEvent;
use super::status::StatusLine;
use crate::runtime::Runtime;

/// 콜백이 쌓는 일. 콜백은 `&mut App`을 빌릴 수 없어 큐를 거친다.
enum Ev {
    Change(String, Value),
    ThinkingCommit(String),
    Error(String),
    ThemeRefresh,
}

type Queue = Rc<RefCell<VecDeque<Ev>>>;

thread_local! {
    /// 현재 열려 있는 설정 선택기(`defaultThinkingLevel` 비동기 커밋 완료를 `finish_thinking_commit`으로 알리기 위해 쥔다).
    static ACTIVE_SELECTOR: RefCell<Option<Rc<RefCell<SettingsSelector>>>> = const { RefCell::new(None) };
}

const CONFIG_BROKEN: &str = "Cannot change settings while config.yml has invalid YAML syntax. Repair config.yml and reload settings.";

/// `/settings`: 설정 선택기를 연다(원본 `showSettingsSelector`).
pub fn open(app: &mut App, rt: &mut Runtime) {
    let paths = app.paths.clone();
    let cwd = app.cwd.clone();
    let settings = Rc::new(RefCell::new(Settings::load(&paths, &cwd)));
    let themes = gjc_ui::theme::get_available_themes(&paths.agent_dir().join("themes"));
    let levels: Vec<String> = crate::host::meta::supported_efforts(&rt.cfg.model).unwrap_or_default().into_iter().map(str::to_string).collect();
    let profiles: Vec<String> = ModelRegistry::load(&paths).ok().and_then(|r| r.profiles().and_then(Value::as_object).map(|o| o.keys().cloned().collect())).unwrap_or_default();
    let image_protocol = gjc_tui::terminal_capabilities::resolve_terminal(&gjc_tui::terminal_capabilities::process_env, true).image_protocol.is_some();

    let queue: Queue = Rc::new(RefCell::new(VecDeque::new()));
    let events = app.selector_events();
    let wake = {
        let events = events.clone();
        move || events.borrow_mut().push_back(SelectorEvent::Select(String::new()))
    };

    let (get_settings, write_settings) = (settings.clone(), settings.clone());
    let write: ValueWriter = {
        let (paths, cwd) = (paths.clone(), cwd.clone());
        Rc::new(move |path, value| {
            set_global(&paths, path, value.clone())?;
            // 원본 `SETTING_HOOKS`: 저장하면서 자동 테마 대응표를 바꾼다.
            match (path, value.as_str()) {
                ("theme.dark", Some(name)) => drop(theme_state::set_auto_theme_mapping(theme_state::Appearance::Dark, name)),
                ("theme.light", Some(name)) => drop(theme_state::set_auto_theme_mapping(theme_state::Appearance::Light, name)),
                _ => {}
            }
            *write_settings.borrow_mut() = Settings::load(&paths, &cwd);
            Ok(())
        })
    };
    let (q_change, q_error, q_prev, q_prev_cancel, q_commit) = (queue.clone(), queue.clone(), queue.clone(), queue.clone(), queue.clone());
    let (w_change, w_error, w_prev, w_prev_cancel, w_commit, w_cancel) = (wake.clone(), wake.clone(), wake.clone(), wake.clone(), wake.clone(), events.clone());
    let write_commit = write.clone();
    let preview = {
        let (term, editor, data) = (app.term.clone(), app.editor.clone(), app.status_data.clone());
        Rc::new(move || {
            use gjc_tui::component::Component;
            use gjc_tui::terminal::Terminal;
            let columns = term.columns();
            let width = editor.borrow().inner.get_top_border_available_width(columns);
            StatusLine::new(data.clone(), crate::VERSION).render(width).join("\n")
        }) as Rc<dyn Fn() -> String>
    };
    let mut selector = SettingsSelector::new(
        SettingsRuntimeContext {
            get: Rc::new(move |path| get_settings.borrow().get(path).cloned()),
            available_thinking_levels: levels,
            available_themes: themes,
            available_model_profiles: profiles,
            image_protocol,
        },
        SettingsCallbacks {
            write,
            on_change: Rc::new(move |id, value| {
                q_change.borrow_mut().push_back(Ev::Change(id.to_string(), value.clone()));
                w_change();
            }),
            on_error: Rc::new(move |m| {
                q_error.borrow_mut().push_back(Ev::Error(m.to_string()));
                w_error();
            }),
            on_theme_preview: Rc::new(move |name| {
                if let Err(e) = theme_state::preview_theme(name) {
                    q_prev.borrow_mut().push_back(Ev::Error(format!("Failed to preview theme: {e}")));
                }
                q_prev.borrow_mut().push_back(Ev::ThemeRefresh);
                w_prev();
            }),
            on_theme_preview_cancel: Rc::new(move |name| {
                if let Err(e) = theme_state::restore_theme_preview(name) {
                    q_prev_cancel.borrow_mut().push_back(Ev::Error(format!("Failed to restore theme preview: {e}")));
                }
                q_prev_cancel.borrow_mut().push_back(Ev::ThemeRefresh);
                w_prev_cancel();
            }),
            // 원본 `onThemeCommit`: 적용해 보고, 저장하고, 실패하면 이전 테마로 되돌리고 하위 메뉴를 열어 둔다.
            on_theme_commit: Rc::new(move |path, name, previous| {
                let ok = (|| {
                    if let Err(e) = theme_state::restore_theme_preview(name) {
                        q_commit.borrow_mut().push_back(Ev::Error(format!("Failed to apply theme \"{name}\": {e}")));
                        let _ = theme_state::restore_theme_preview(previous);
                        return false;
                    }
                    if let Err(e) = write_commit(path, json!(name)) {
                        let _ = theme_state::restore_theme_preview(previous);
                        q_commit.borrow_mut().push_back(Ev::Error(e));
                        return false;
                    }
                    true
                })();
                q_commit.borrow_mut().push_back(Ev::ThemeRefresh);
                w_commit();
                ok
            }),
            get_status_line_preview: Some(preview),
            on_cancel: Rc::new(move || w_cancel.borrow_mut().push_back(SelectorEvent::Cancel)),
        },
    );
    // `defaultThinkingLevel`은 세션 제어(`try_apply_thinking`)가 영속·반영을 소유한다.
    // 완료 전까지 하위 메뉴를 열어 두고 `finish_thinking_commit`으로 정착시킨다(`#7778` / `267d918df3`).
    let (q_think, w_think, dirty_for_render) = (queue.clone(), wake, app.dirty.clone());
    selector.set_on_render_requested(Rc::new(move || dirty_for_render.set(true)));
    selector.set_thinking_commit_hook(Rc::new(move |level| {
        q_think.borrow_mut().push_back(Ev::ThinkingCommit(level.to_string()));
        w_think();
        ThinkingCommitOutcome::Pending
    }));
    let typed = Rc::new(RefCell::new(selector));
    ACTIVE_SELECTOR.with(|slot| *slot.borrow_mut() = Some(typed.clone()));
    let component: gjc_tui::component::ComponentRef = typed;
    app.open_selector(
        component.clone(),
        component,
        Box::new(move |app, ev| match ev {
            SelectorEvent::Cancel => {
                ACTIVE_SELECTOR.with(|slot| slot.borrow_mut().take());
                app.close_selector();
            }
            _ => drain(app, &queue),
        }),
    );
}

fn drain(app: &mut App, queue: &Queue) {
    loop {
        let Some(ev) = queue.borrow_mut().pop_front() else { return };
        match ev {
            Ev::Change(id, value) => app.cmds.push_back(Cmd::SettingChange { id, value }),
            Ev::ThinkingCommit(level) => app.cmds.push_back(Cmd::SettingThinkingCommit(level)),
            Ev::Error(m) => app.shared.chat.borrow_mut().show_error(&m),
            Ev::ThemeRefresh => {
                app.tui.invalidate();
                app.dirty.set(true);
            }
        }
    }
}

/// `SettingsSelector`의 `defaultThinkingLevel` 비동기 커밋을 실행기에서 적용하고 선택기에 결과를 돌려준다.
pub fn commit_thinking(app: &mut App, rt: &mut Runtime, level: &str) {
    let result = super::cmd_effort::try_apply_thinking(app, rt, level, true).map(|_| ());
    let settled_in_selector = ACTIVE_SELECTOR.with(|slot| {
        if let Some(sel) = slot.borrow().as_ref()
            && sel.borrow().is_thinking_commit_pending()
        {
            sel.borrow_mut().finish_thinking_commit(result.clone());
            return true;
        }
        false
    });
    if !settled_in_selector
        && let Err(err) = result
    {
        app.shared.chat.borrow_mut().show_error(&err);
    }
    app.dirty.set(true);
}

/// 원본 `handleSettingChange`에서 이 구현에 바탕 동작이 있는 것과, 원본이 설정을 실행 중에 읽는 것(`busyPromptMode`·`display.shimmer`·`compaction.*`).
pub fn apply(app: &mut App, rt: &mut Runtime, id: &str, value: &Value) {
    let text = || value.as_str().map(str::to_string).unwrap_or_else(|| gjc_ui::components::settings_selector::js_string(value));
    match id {
        "defaultThinkingLevel" => super::cmd_effort::apply_level(app, rt, &text()),
        "symbolPreset" => {
            if let Some(preset) = gjc_ui::theme_json::SymbolPreset::parse(&text()) {
                theme_state::set_symbol_preset(preset);
                app.tui.invalidate();
                app.dirty.set(true);
            }
        }
        "colorBlindMode" => {
            theme_state::set_color_blind_mode(text() == "true");
            app.tui.invalidate();
            app.dirty.set(true);
        }
        "theme.dark" | "theme.light" => {
            if let Err(e) = theme_state::restore_theme_preview(&text()) {
                app.shared.chat.borrow_mut().show_error(&format!("Failed to apply theme \"{}\": {e}", text()));
            }
            app.tui.invalidate();
            app.dirty.set(true);
        }
        "clearOnShrink" => app.tui.set_clear_on_shrink(value == &Value::Bool(true)),
        "autocompleteMaxVisible" => {
            if let Ok(n) = text().trim().parse::<usize>() {
                app.editor.borrow_mut().inner.set_autocomplete_max_visible(n);
            }
        }
        // 원본 `case "pet.mode"`: 하위 메뉴가 이미 저장한 값을 위젯 미리보기 경로로 적용한다(선택기가 열려 있는 동안 재마운트를 하지 않는다).
        "pet.mode" => app.preview_pet_mode(&text()),
        "busyPromptMode" => {
            app.busy_queue_mode = text() == "queue";
            app.update_chrome();
        }
        "display.shimmer" => app.shared.set_shimmer(super::shimmer::Mode::parse(Some(&text()))),
        id if id.starts_with("compaction.") => {
            rt.reload_compaction(&Settings::load(&app.paths, &app.cwd));
            app.refresh_status(rt);
        }
        _ => {}
    }
}

/// `/language [코드]`(원본 `builtin-registry.ts`의 `language.handleTui`).
pub fn language(app: &mut App, args: &str) {
    let requested = args.trim();
    let settings = Settings::load(&app.paths, &app.cwd);
    let current = resolve_ui_language(settings.get_str("ui.language"));
    let list = UI_LANGUAGES.join("|");
    if requested.is_empty() {
        app.shared.chat.borrow_mut().show_status(&format!("{} {} · /language [{list}]", ui_string(Some(current), "language.current"), ui_language_label(current)));
        return;
    }
    let Some(selected) = parse_ui_language(requested) else {
        let available = UI_LANGUAGES.iter().map(|c| format!("{c} ({})", ui_language_label(c))).collect::<Vec<_>>().join(", ");
        app.shared.chat.borrow_mut().show_error(&format!("{}: \"{requested}\". {available}", ui_string(Some(current), "language.unknown")));
        return;
    };
    if let Err(e) = set_global(&app.paths, "ui.language", json!(selected)) {
        app.shared.chat.borrow_mut().show_error(if e.starts_with("Cannot change settings") { CONFIG_BROKEN } else { &e });
        return;
    }
    app.tui.invalidate();
    app.dirty.set(true);
    app.shared.chat.borrow_mut().show_status(&format!("{} {}", ui_string(Some(selected), "language.changed"), ui_language_label(selected)));
}

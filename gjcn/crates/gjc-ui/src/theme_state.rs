//! 전역 테마 상태(원본 theme.ts의 `theme`, `initTheme`·`setTheme`·자동 밝기 전환 등).
//!
//! 이식 범위: 동기 상태 기계 전부. 이식하지 않은 것: 사용자 테마 파일 감시(`fs.watch`), SIGWINCH 재평가,
//! macOS 외관 관찰자(네이티브 애드온) — 모두 운영체제 이벤트 연결이라 화면 루프 층에서 붙이고,
//! 그쪽이 `on_terminal_appearance_change`·`reevaluate_auto_theme` 같은 아래 함수를 부른다.
//! `themeLoadRequestId`(비동기 로드 경쟁 방지)는 로드가 동기라 필요 없다.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use crate::theme::{CreateThemeOptions, Theme, load_theme};
use crate::theme_json::SymbolPreset;

type EnvFn = Rc<dyn Fn(&str) -> Option<String>>;

/// 밝기 감지에 쓰는 값(원본은 `Bun.env`·`process.platform`을 직접 읽는다).
#[derive(Clone)]
pub struct ThemeEnv {
    pub get: EnvFn,
    pub is_macos: bool,
}

impl ThemeEnv {
    pub fn from_process() -> Self {
        ThemeEnv { get: Rc::new(|k| std::env::var(k).ok()), is_macos: cfg!(target_os = "macos") }
    }
}

struct State {
    theme: Option<Rc<Theme>>,
    current_theme_name: Option<String>,
    symbol_preset_override: Option<SymbolPreset>,
    color_blind_mode: bool,
    auto_detected: bool,
    auto_dark: String,
    auto_light: String,
    syntax_highlighting_enabled: bool,
    on_theme_change: Option<Rc<dyn Fn()>>,
    preview_active: bool,
    terminal_reported_appearance: Option<Appearance>,
    mac_reported_appearance: Option<Appearance>,
    appearance_demand: Option<Rc<dyn Fn(bool)>>,
    reported_demand: Option<bool>,
    custom_themes_dir: PathBuf,
    env: ThemeEnv,
}

/// 터미널 밝기.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Appearance {
    Dark,
    Light,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State {
        theme: None,
        current_theme_name: None,
        symbol_preset_override: None,
        color_blind_mode: false,
        auto_detected: false,
        auto_dark: "red-claw".into(),
        auto_light: "blue-crab".into(),
        syntax_highlighting_enabled: true,
        on_theme_change: None,
        preview_active: false,
        terminal_reported_appearance: None,
        mac_reported_appearance: None,
        appearance_demand: None,
        reported_demand: None,
        custom_themes_dir: PathBuf::new(),
        env: ThemeEnv::from_process(),
    });
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|s| f(&mut s.borrow_mut()))
}

/// 사용자 테마 폴더(`<agentDir>/themes`)와 환경 접근자를 정한다. 다른 함수보다 먼저 부른다.
pub fn configure(custom_themes_dir: impl Into<PathBuf>, env: ThemeEnv) {
    with(|s| {
        s.custom_themes_dir = custom_themes_dir.into();
        s.env = env;
    });
}

fn should_use_macos_appearance_fallback(s: &State) -> bool {
    s.env.is_macos && (s.env.get)("ZELLIJ").is_some_and(|v| !v.is_empty())
}

fn detect_terminal_background(s: &State) -> Appearance {
    if !should_use_macos_appearance_fallback(s)
        && let Some(a) = s.terminal_reported_appearance
    {
        return a;
    }
    if let Some(c) = (s.env.get)("COLORFGBG").filter(|v| !v.is_empty()) {
        let parts: Vec<&str> = c.split(';').collect();
        if parts.len() >= 2
            && let Some(bg) = js_parse_int(parts[1])
        {
            return if bg < 8 { Appearance::Dark } else { Appearance::Light };
        }
    }
    if should_use_macos_appearance_fallback(s)
        && let Some(a) = s.mac_reported_appearance
    {
        return a;
    }
    Appearance::Dark
}

/// `parseInt(s, 10)`: 앞쪽 공백을 건너뛰고 부호·숫자만 읽는다. 숫자가 없으면 `None`(NaN).
fn js_parse_int(s: &str) -> Option<i64> {
    let t = s.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    let (neg, rest) = match t.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let v: i64 = digits.parse().unwrap_or(i64::MAX);
    Some(if neg { -v } else { v })
}

fn default_theme_name(s: &State) -> String {
    if detect_terminal_background(s) == Appearance::Light { s.auto_light.clone() } else { s.auto_dark.clone() }
}

/// 감지된 밝기에 맞는 설정 경로(원본 `getDetectedThemeSettingsPath`).
pub fn get_detected_theme_settings_path() -> &'static str {
    with(|s| if detect_terminal_background(s) == Appearance::Light { "theme.light" } else { "theme.dark" })
}

fn terminal_appearance_selects_theme(s: &State) -> bool {
    s.auto_detected && s.auto_dark != s.auto_light && !should_use_macos_appearance_fallback(s)
}

fn sync_appearance_demand() {
    let (cb, needed) = with(|s| {
        let Some(cb) = s.appearance_demand.clone() else { return (None, false) };
        let needed = terminal_appearance_selects_theme(s);
        if Some(needed) == s.reported_demand {
            return (None, false);
        }
        s.reported_demand = Some(needed);
        (Some(cb), needed)
    });
    if let Some(cb) = cb {
        cb(needed);
    }
}

/// 터미널 밝기 질의가 필요한지 알리는 수신자를 등록한다. 지금 값으로 한 번 호출한다.
pub fn on_terminal_appearance_demand_change(callback: Rc<dyn Fn(bool)>) {
    with(|s| {
        s.appearance_demand = Some(callback);
        s.reported_demand = None;
    });
    sync_appearance_demand();
}

fn current_options(s: &State) -> CreateThemeOptions {
    CreateThemeOptions { mode: None, symbol_preset_override: s.symbol_preset_override, color_blind_mode: s.color_blind_mode }
}

fn load(s: &State, name: &str) -> Result<Theme, String> {
    let env = s.env.get.clone();
    load_theme(name, &s.custom_themes_dir, current_options(s), &*env)
}

fn notify_change() {
    let cb = with(|s| s.on_theme_change.clone());
    if let Some(cb) = cb {
        cb();
    }
}

/// 원본 `initTheme`(감시자·SIGWINCH 연결 제외, `enable_watcher`는 그 부수 효과인 보고 밝기 초기화만 반영).
pub fn init_theme(enable_watcher: bool, symbol_preset: Option<SymbolPreset>, color_blind_mode: Option<bool>, dark_theme: Option<&str>, light_theme: Option<&str>, syntax_highlighting_enabled: bool) {
    if syntax_highlighting_enabled {
        gjc_tui::highlight::warm_up();
    }
    with(|s| {
        s.auto_detected = true;
        s.auto_dark = dark_theme.unwrap_or("red-claw").to_string();
        s.auto_light = light_theme.unwrap_or("blue-crab").to_string();
    });
    sync_appearance_demand();
    with(|s| {
        let name = default_theme_name(s);
        s.preview_active = false;
        s.current_theme_name = Some(name.clone());
        s.symbol_preset_override = symbol_preset;
        s.color_blind_mode = color_blind_mode.unwrap_or(false);
        s.syntax_highlighting_enabled = syntax_highlighting_enabled;
        // 감시자 시작은 `stopThemeWatcher`를 거치며 터미널이 보고한 밝기를 잊는다.
        let loaded = load(s, &name);
        if enable_watcher && loaded.is_ok() {
            s.terminal_reported_appearance = None;
        }
        match loaded {
            Ok(t) => s.theme = Some(Rc::new(t)),
            Err(_) => {
                s.current_theme_name = Some("red-claw".into());
                s.theme = Some(Rc::new(load(s, "red-claw").expect("내장 red-claw 로드")));
            }
        }
    });
}

/// 원본 `setTheme`. 실패하면 `red-claw`로 되돌리고 오류 문구를 돌려준다.
pub fn set_theme(name: &str, should_apply: Option<&dyn Fn() -> bool>) -> Result<(), String> {
    let apply = || should_apply.is_none_or(|f| f());
    let loaded = with(|s| load(s, name));
    match loaded {
        Ok(t) => {
            if !apply() {
                return Err("Theme change cancelled".into());
            }
            with(|s| {
                s.auto_detected = false;
            });
            sync_appearance_demand();
            with(|s| {
                s.preview_active = false;
                s.current_theme_name = Some(name.to_string());
                s.theme = Some(Rc::new(t));
            });
            if !apply() {
                return Err("Theme change cancelled".into());
            }
            notify_change();
            Ok(())
        }
        Err(e) => {
            let fallback = with(|s| load(s, "red-claw")).expect("내장 red-claw 로드");
            if !apply() {
                return Err("Theme change cancelled".into());
            }
            with(|s| {
                s.current_theme_name = Some("red-claw".into());
                s.theme = Some(Rc::new(fallback));
            });
            Err(e)
        }
    }
}

/// 원본 `previewTheme`.
pub fn preview_theme(name: &str) -> Result<(), String> {
    let t = with(|s| load(s, name))?;
    with(|s| {
        s.theme = Some(Rc::new(t));
        s.preview_active = true;
    });
    notify_change();
    Ok(())
}

/// 원본 `restoreThemePreview`.
pub fn restore_theme_preview(name: &str) -> Result<(), String> {
    let resolved = with(|s| if s.auto_detected { default_theme_name(s) } else { name.to_string() });
    let t = with(|s| load(s, &resolved))?;
    with(|s| {
        s.theme = Some(Rc::new(t));
        s.current_theme_name = Some(resolved);
        s.preview_active = false;
    });
    notify_change();
    Ok(())
}

/// 원본 `reevaluateAutoTheme`.
pub fn reevaluate_auto_theme() -> Result<(), String> {
    let loaded = with(|s| {
        if !s.auto_detected {
            return None;
        }
        let resolved = default_theme_name(s);
        if Some(&resolved) == s.current_theme_name.as_ref() && !s.preview_active {
            return None;
        }
        s.current_theme_name = Some(resolved.clone());
        Some(load(s, &resolved))
    });
    match loaded {
        None => Ok(()),
        Some(Err(e)) => Err(e),
        Some(Ok(t)) => {
            with(|s| {
                s.theme = Some(Rc::new(t));
                s.preview_active = false;
            });
            notify_change();
            Ok(())
        }
    }
}

pub fn enable_auto_theme() -> Result<(), String> {
    with(|s| s.auto_detected = true);
    sync_appearance_demand();
    reevaluate_auto_theme()
}

pub fn set_auto_theme_mapping(mode: Appearance, theme_name: &str) -> Result<(), String> {
    with(|s| match mode {
        Appearance::Dark => s.auto_dark = theme_name.to_string(),
        Appearance::Light => s.auto_light = theme_name.to_string(),
    });
    sync_appearance_demand();
    reevaluate_auto_theme()
}

/// 터미널이 알려 준 밝기 변화(OSC 11 휘도).
pub fn on_terminal_appearance_change(mode: Appearance) -> Result<(), String> {
    let same = with(|s| {
        if s.terminal_reported_appearance == Some(mode) {
            true
        } else {
            s.terminal_reported_appearance = Some(mode);
            false
        }
    });
    if same { Ok(()) } else { reevaluate_auto_theme() }
}

/// macOS 외관 관찰자가 알려 준 값을 기록한다(원본 `macOSReportedAppearance`).
pub fn set_mac_reported_appearance(mode: Option<Appearance>) {
    with(|s| s.mac_reported_appearance = mode);
}

pub fn set_theme_instance(theme: Theme) {
    with(|s| s.auto_detected = false);
    sync_appearance_demand();
    with(|s| {
        s.preview_active = false;
        s.theme = Some(Rc::new(theme));
        s.current_theme_name = Some("<in-memory>".into());
        // `stopThemeWatcher`가 하는 터미널 보고 밝기 초기화
        s.terminal_reported_appearance = None;
    });
    notify_change();
}

/// 원본 `stopThemeWatcher`의 상태 부분(보고된 터미널 밝기를 잊는다).
pub fn stop_theme_watcher() {
    with(|s| s.terminal_reported_appearance = None);
}

pub fn set_symbol_preset(preset: SymbolPreset) {
    let name = with(|s| {
        s.symbol_preset_override = Some(preset);
        s.current_theme_name.clone()
    });
    if let Some(name) = name {
        with(|s| {
            let t = load(s, &name).or_else(|_| load(s, "red-claw")).expect("내장 red-claw 로드");
            s.theme = Some(Rc::new(t));
        });
        notify_change();
    }
}

pub fn set_color_blind_mode(enabled: bool) {
    let name = with(|s| {
        s.color_blind_mode = enabled;
        s.current_theme_name.clone()
    });
    if let Some(name) = name {
        with(|s| {
            let t = load(s, &name).or_else(|_| load(s, "red-claw")).expect("내장 red-claw 로드");
            s.theme = Some(Rc::new(t));
        });
        notify_change();
    }
}

pub fn on_theme_change(callback: Rc<dyn Fn()>) {
    with(|s| s.on_theme_change = Some(callback));
}

pub fn get_current_theme_name() -> Option<String> {
    with(|s| s.current_theme_name.clone())
}
pub fn get_symbol_preset_override() -> Option<SymbolPreset> {
    with(|s| s.symbol_preset_override)
}
pub fn get_color_blind_mode() -> bool {
    with(|s| s.color_blind_mode)
}
pub fn syntax_highlighting_enabled() -> bool {
    with(|s| s.syntax_highlighting_enabled)
}
pub fn is_preview_theme_active() -> bool {
    with(|s| s.preview_active)
}

/// 현재 전역 테마. 초기화 전이면 원본(`theme`가 `undefined`)처럼 쓸 수 없으므로 패닉한다.
pub fn theme() -> Rc<Theme> {
    with(|s| s.theme.clone()).expect("테마가 초기화되지 않았다(init_theme 먼저)")
}

/// 전역 테마가 초기화됐는지.
pub fn theme_initialized() -> bool {
    with(|s| s.theme.is_some())
}

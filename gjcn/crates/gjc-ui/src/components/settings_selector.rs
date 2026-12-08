//! 설정 선택기(원본 `modes/components/settings-selector.ts`의 `SettingsSelectorComponent`와 두 하위 메뉴).
//!
//! 탭 막대 + 탭별 `SettingsList` + 선택 하위 메뉴(`SelectSubmenu`)·글 입력 하위 메뉴(`TextInputSubmenu`). 항목은 `settings_defs`의 정의 표
//! (원본 `settings-defs.ts`가 스키마에서 만든 것)에서 만든다. 값은 `SettingsCallbacks::write`가 설정 파일에 쓰고, 부수 효과는 `on_change`로 알린다.
//!
//! 이식하지 않은 것(이유): 상태줄 맞춤 편집기(`StatusLineCustomEditor`, 별도 2천 줄 컴포넌트)와 그 행, 플러그인·GJC 번들·알림 탭의 본문
//! (`PluginSettingsComponent`·`GjcBundleSettingsComponent`·`NotificationsSettingsEditorComponent` — 바탕 기능이 이 구현에 없다),
//! 공급자 순서 편집기(`providerOrder` 행은 `create_provider_order_editor`가 없으면 원본처럼 숨긴다), 새로 만든 설정 갱신(`refreshFromConfiguration`).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gjc_tui::component::{Component, ComponentRef, Container, component_ref};
use gjc_tui::components::select_list::SelectListLayout;
use gjc_tui::components::{Input, SelectItem, SelectList, SettingItem, SettingsList, SettingsListTheme, Spacer, SubmenuDone, Tab, TabBar, TabBarTheme, Text};
use gjc_tui::key_input::matches_key;
use serde_json::{Number, Value};

use super::dynamic_border::DynamicBorder;
use super::dynamic_theme_text::DynamicThemeText;
use crate::settings_defs::{DefType, DefValue, SETTING_DEFS, SETTING_TABS, SettingDef, SubOpt};
use crate::theme_keys::{ThemeBg, ThemeColor};
use crate::theme_state::{get_current_theme_name, theme};
use crate::theme_tui::get_select_list_theme;
use crate::ui_language::{resolve_ui_language, ui_string};

/// 점 경로로 설정 값을 읽는 함수.
pub type ValueGetter = Rc<dyn Fn(&str) -> Option<Value>>;
/// 점 경로에 설정 값을 쓰는 함수(실패하면 사용자에게 보일 문구).
pub type ValueWriter = Rc<dyn Fn(&str, Value) -> Result<(), String>>;
/// 값이 바뀌었음을 알리는 콜백.
pub type ChangeHook = Rc<dyn Fn(&str, &Value)>;
/// 테마 확정 콜백 `(경로, 테마, 이전 테마)`.
pub type ThemeCommitHook = Rc<dyn Fn(&str, &str, &str) -> bool>;
/// Result of delegating a `defaultThinkingLevel` selection to a session-owned control.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThinkingCommitOutcome {
    /// Committed synchronously; close the submenu and refresh immediately.
    Committed,
    /// In flight asynchronously; keep the submenu open until `SettingsSelector::finish_thinking_commit`.
    Pending,
    /// Rejected or failed; report error via `on_error` and keep the submenu open.
    Failed(String),
}
/// Session-owned thinking level commit hook for `defaultThinkingLevel`.
pub type ThinkingCommitHook = Rc<dyn Fn(&str) -> ThinkingCommitOutcome>;
/// 문자열 하나를 받는 콜백.
type StrHook = Box<dyn FnMut(&str)>;
/// `(값, 편집 여부)`로 제출하는 콜백.
type SubmitHook = Box<dyn FnMut(&str, bool)>;

/// 원본 `SettingsRuntimeContext`.
pub struct SettingsRuntimeContext {
    /// 병합된 설정에서 점 경로의 값을 읽는다(없으면 `None`; 스키마 기본값은 이쪽에서 채운다).
    pub get: ValueGetter,
    /// 세션이 지원하는 생각 수준(`off`는 이쪽에서 앞에 붙인다).
    pub available_thinking_levels: Vec<String>,
    pub available_themes: Vec<String>,
    pub available_model_profiles: Vec<String>,
    /// 터미널이 이미지 프로토콜을 쓰는가(원본 `CONDITIONS.hasImageProtocol`).
    pub image_protocol: bool,
}

/// 원본 `SettingsCallbacks`(이 구현이 쓰는 것만).
pub struct SettingsCallbacks {
    /// 값을 설정 파일에 쓰고 읽기 쪽을 다시 읽게 한다. 실패하면 사용자에게 보일 문구.
    pub write: ValueWriter,
    /// 값이 바뀌었다(부수 효과를 건다).
    pub on_change: ChangeHook,
    pub on_error: Rc<dyn Fn(&str)>,
    pub on_theme_preview: Rc<dyn Fn(&str)>,
    pub on_theme_preview_cancel: Rc<dyn Fn(&str)>,
    /// 테마 하위 메뉴의 확정(`(경로, 테마, 이전 테마)`). 받아들였으면 `true`.
    pub on_theme_commit: ThemeCommitHook,
    /// 상태줄 미리보기 글(원본 `getStatusLinePreview`).
    pub get_status_line_preview: Option<Rc<dyn Fn() -> String>>,
    pub on_cancel: Rc<dyn Fn()>,
}

/// JS `String(value)`에 해당하는 글.
pub fn js_string(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 1e21 => format!("{}", f as i64),
            Some(f) => format!("{f}"),
            None => n.to_string(),
        },
        other => other.to_string(),
    }
}

fn default_value(d: &SettingDef) -> Option<Value> {
    match d.default {
        DefValue::None => None,
        DefValue::Bool(b) => Some(Value::Bool(b)),
        DefValue::Num(n) => Some(num_value(n)),
        DefValue::Str(s) => Some(Value::String(s.to_string())),
    }
}

fn num_value(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9e15 { Value::Number(Number::from(n as i64)) } else { Number::from_f64(n).map_or(Value::Null, Value::Number) }
}

/// 하위 메뉴 값 줄이 보이는 글(원본 `#getSubmenuCurrentValue`).
fn submenu_current_value(path: &str, value: &Value) -> String {
    let raw = js_string(value);
    if matches!(path, "compaction.thresholdPercent" | "compaction.thresholdTokens") && (raw == "-1" || raw.is_empty()) {
        return "default".to_string();
    }
    raw
}

pub fn get_settings_list_theme() -> SettingsListTheme {
    SettingsListTheme {
        label: Rc::new(|text: &str, selected: bool| if selected { theme().fg(ThemeColor::Accent, text) } else { text.to_string() }),
        value: Rc::new(|text: &str, selected: bool| theme().fg(if selected { ThemeColor::Accent } else { ThemeColor::Muted }, text)),
        description: Rc::new(|text: &str| theme().fg(ThemeColor::Dim, text)),
        cursor: theme().fg(ThemeColor::Accent, &format!("{} ", theme().symbol("nav.cursor"))),
        hint: Rc::new(|text: &str| theme().fg(ThemeColor::Dim, text)),
    }
}

fn tab_bar_theme() -> TabBarTheme {
    TabBarTheme {
        label: Rc::new(|s: &str| theme().bold(&theme().fg(ThemeColor::Accent, s))),
        active_tab: Rc::new(|s: &str| theme().bold(&theme().bg(ThemeBg::SelectedBg, &theme().fg(ThemeColor::Text, s)))),
        inactive_tab: Rc::new(|s: &str| theme().fg(ThemeColor::Muted, s)),
        hint: Rc::new(|s: &str| theme().fg(ThemeColor::Dim, s)),
    }
}

/// 원본 `TextInputSubmenu`: 제목·설명·입력·안내. Enter는 `(값, 편집 여부)`로 제출, Esc는 취소.
struct TextInputSubmenu {
    container: Container,
    input: Rc<RefCell<Input>>,
    on_cancel: Box<dyn FnMut()>,
}

impl TextInputSubmenu {
    fn new(label: &str, description: &str, current: &str, on_submit: SubmitHook, on_cancel: Box<dyn FnMut()>) -> Self {
        let mut container = Container::new();
        let label = label.to_string();
        container.add_child(component_ref(DynamicThemeText::new(move || theme().bold(&theme().fg(ThemeColor::Accent, &label)))));
        if !description.is_empty() {
            container.add_child(component_ref(Spacer::new(1)));
            let description = description.to_string();
            container.add_child(component_ref(DynamicThemeText::new(move || theme().fg(ThemeColor::Muted, &description))));
        }
        container.add_child(component_ref(Spacer::new(1)));
        let edited = Rc::new(Cell::new(false));
        let mut input = Input::new();
        if !current.is_empty() {
            input.set_value(current);
        }
        let e = edited.clone();
        input.on_edit = Some(Box::new(move || e.set(true)));
        let mut on_submit = on_submit;
        input.on_submit = Some(Box::new(move |value: &str| on_submit(value, edited.get())));
        let input = Rc::new(RefCell::new(input));
        let input_ref: ComponentRef = input.clone();
        container.add_child(input_ref);
        container.add_child(component_ref(Spacer::new(1)));
        container.add_child(component_ref(DynamicThemeText::new(|| theme().fg(ThemeColor::Dim, "  Enter to save · Esc to cancel · Clear field to unset"))));
        Self { container, input, on_cancel }
    }
}

impl Component for TextInputSubmenu {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.container.render(width)
    }
    fn handle_input(&mut self, data: &str) -> bool {
        if data == "\x1b" || data == "\x1b\x1b" {
            (self.on_cancel)();
        } else {
            self.input.borrow_mut().handle_input(data);
        }
        true
    }
    fn invalidate(&mut self) {
        self.container.invalidate_all();
    }
    fn name(&self) -> &'static str {
        "TextInputSubmenu"
    }
}

/// 원본 `SelectSubmenu`: 제목·설명·(미리보기)·목록·안내.
struct SelectSubmenu {
    container: Container,
    select_list: Rc<RefCell<SelectList>>,
}

struct SelectSubmenuArgs {
    language: Option<String>,
    title: String,
    description: String,
    options: Vec<SelectItem>,
    current: String,
    on_select: Box<dyn FnMut(&str)>,
    on_cancel: Box<dyn FnMut()>,
    on_selection_change: Option<StrHook>,
    get_preview: Option<Rc<dyn Fn() -> String>>,
}

impl SelectSubmenu {
    fn new(a: SelectSubmenuArgs) -> Self {
        let mut container = Container::new();
        let title = a.title.clone();
        container.add_child(component_ref(DynamicThemeText::new(move || theme().bold(&theme().fg(ThemeColor::Accent, &title)))));
        if !a.description.is_empty() {
            container.add_child(component_ref(Spacer::new(1)));
            let d = a.description.clone();
            container.add_child(component_ref(DynamicThemeText::new(move || theme().fg(ThemeColor::Muted, &d))));
        }
        let preview_text: Option<Rc<RefCell<Text>>> = a.get_preview.as_ref().map(|g| Rc::new(RefCell::new(Text::new(g(), 0, 0, None))));
        if let (Some(text), Some(_)) = (&preview_text, &a.get_preview) {
            container.add_child(component_ref(Spacer::new(1)));
            let lang = a.language.clone();
            container.add_child(component_ref(DynamicThemeText::new(move || theme().fg(ThemeColor::Muted, ui_string(lang.as_deref(), "settings.preview")))));
            let r: ComponentRef = text.clone();
            container.add_child(r);
        }
        container.add_child(component_ref(Spacer::new(1)));
        let max_visible = a.options.len().min(10);
        let mut list = SelectList::new(a.options.clone(), max_visible, Rc::new(get_select_list_theme), SelectListLayout::default());
        if let Some(i) = a.options.iter().position(|o| o.value == a.current) {
            list.set_selected_index(i as i64);
        }
        let mut on_select = a.on_select;
        list.on_select = Some(Box::new(move |item| on_select(&item.value)));
        list.on_cancel = Some(Box::new(a.on_cancel));
        if let Some(mut change) = a.on_selection_change {
            let (text, get) = (preview_text.clone(), a.get_preview.clone());
            list.on_selection_change = Some(Box::new(move |item| {
                change(&item.value);
                if let (Some(text), Some(get)) = (&text, &get) {
                    text.borrow_mut().set_text(get());
                }
            }));
        }
        let select_list = Rc::new(RefCell::new(list));
        let r: ComponentRef = select_list.clone();
        container.add_child(r);
        container.add_child(component_ref(Spacer::new(1)));
        let lang = a.language;
        container.add_child(component_ref(DynamicThemeText::new(move || theme().fg(ThemeColor::Dim, ui_string(lang.as_deref(), "settings.selectHint")))));
        Self { container, select_list }
    }
}

impl Component for SelectSubmenu {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.container.render(width)
    }
    fn handle_input(&mut self, data: &str) -> bool {
        self.select_list.borrow_mut().handle_input(data)
    }
    fn invalidate(&mut self) {
        self.container.invalidate_all();
    }
    fn name(&self) -> &'static str {
        "SelectSubmenu"
    }
}

const STATUS_LINE_USAGE_MODE_ID: &str = "statusLine.usageMode";
const APPEARANCE_ANCHORS: [&str; 6] = ["theme.dark", "theme.light", "ui.language", "symbolPreset", "colorBlindMode", "statusLine.preset"];

struct PendingThinkingCommit {
    submenu_id: u64,
    value: String,
    done: SubmenuDone,
}

/// 선택기가 공유하는 상태. 하위 메뉴·목록 콜백이 `Rc`로 붙잡는다.
struct Shared {
    ctx: SettingsRuntimeContext,
    cb: SettingsCallbacks,
    /// 목록 콜백 안에서는 목록을 바꿀 수 없어 표시만 해 두고 입력 처리 뒤에 반영한다.
    refresh: Cell<bool>,
    /// 탭 막대 콜백이 올린 탭 전환 요청.
    switch_to: Cell<Option<usize>>,
    text_input_active: Cell<bool>,
    /// UI 언어가 바뀌어 탭 막대를 다시 만들어야 한다.
    retab: Cell<bool>,
    /// Optional session-owned commit hook for `defaultThinkingLevel`.
    thinking_commit_hook: RefCell<Option<ThinkingCommitHook>>,
    /// Optional render notification fired when an async thinking commit finishes.
    on_render_requested: RefCell<Option<Rc<dyn Fn()>>>,
    /// Monotonic counter identifying each opened submenu instance.
    next_submenu_id: Cell<u64>,
    /// Currently open select submenu id (`None` once closed or cancelled).
    active_submenu_id: Cell<Option<u64>>,
    /// In-flight async thinking-level commit awaiting `finish_thinking_commit`.
    pending_thinking_commit: RefCell<Option<PendingThinkingCommit>>,
}

impl Shared {
    /// 원본 `settings.get`: 파일 값, 없으면 스키마 기본값.
    fn effective(&self, d: &SettingDef) -> Option<Value> {
        (self.ctx.get)(d.path).or_else(|| default_value(d))
    }

    fn language(&self) -> Option<String> {
        (self.ctx.get)("ui.language").and_then(|v| v.as_str().map(str::to_string))
    }

    fn lang(&self) -> &'static str {
        resolve_ui_language(self.language().as_deref())
    }

    /// 원본 `#setSettingValue`: 현재 값의 종류에 맞춰 바꿔 쓴다.
    fn set_setting_value(&self, d: &SettingDef, value: &str) -> Result<Value, String> {
        let current = self.effective(d);
        let v = if matches!(d.path, "compaction.thresholdPercent" | "compaction.thresholdTokens") && value == "default" {
            Value::Number(Number::from(-1))
        } else {
            match current {
                Some(Value::Number(_)) => value.trim().parse::<f64>().ok().map_or(Value::Null, num_value),
                Some(Value::Bool(_)) => Value::Bool(value == "true"),
                _ => Value::String(value.to_string()),
            }
        };
        (self.cb.write)(d.path, v.clone())?;
        Ok(v)
    }
}

fn sub_opts_to_items(options: &[SubOpt]) -> Vec<SelectItem> {
    options.iter().map(|o| SelectItem { value: o.value.to_string(), label: o.label.to_string(), description: o.description.map(str::to_string), ..Default::default() }).collect()
}

fn select_item(value: &str, label: &str) -> SelectItem {
    SelectItem { value: value.to_string(), label: label.to_string(), ..Default::default() }
}

/// 원본 `#createSubmenu`.
fn create_submenu(sh: &Rc<Shared>, def: SettingDef, current: String, done: SubmenuDone) -> Box<dyn Component> {
    let DefType::Submenu(base) = def.ty else { unreachable!("하위 메뉴 정의만 온다") };
    let lang = sh.lang();
    let is_theme = matches!(def.path, "theme.dark" | "theme.light");
    let mut title = def.label.to_string();
    let mut description = def.description.to_string();
    let options: Vec<SelectItem> = match def.path {
        "defaultThinkingLevel" => std::iter::once("off".to_string())
            .chain(sh.ctx.available_thinking_levels.iter().cloned())
            .map(|level| base.iter().find(|o| o.value == level).map_or_else(|| select_item(&level, &level), |o| sub_opts_to_items(std::slice::from_ref(o)).remove(0)))
            .collect(),
        "theme.dark" | "theme.light" => sh.ctx.available_themes.iter().map(|t| select_item(t, t)).collect(),
        "modelProfile.default" => sh.ctx.available_model_profiles.iter().map(|p| select_item(p, p)).collect(),
        "ui.language" => {
            title = ui_string(Some(lang), "settings.language.label").to_string();
            description = ui_string(Some(lang), "settings.language.description").to_string();
            [("en", "settings.language.english"), ("ko", "settings.language.korean"), ("zh", "settings.language.chinese"), ("ja", "settings.language.japanese")]
                .iter()
                .map(|(v, k)| select_item(v, ui_string(Some(lang), k)))
                .collect()
        }
        "statusLine.preset" => sub_opts_to_items(base).into_iter().filter(|o| o.value != "custom").collect(),
        _ => sub_opts_to_items(base),
    };
    let on_selection_change: Option<StrHook> = if is_theme {
        let s = sh.clone();
        Some(Box::new(move |v: &str| (s.cb.on_theme_preview)(v)))
    } else {
        None
    };
    let submenu_id = sh.next_submenu_id.get().wrapping_add(1);
    sh.next_submenu_id.set(submenu_id);
    sh.active_submenu_id.set(Some(submenu_id));
    let before_theme = get_current_theme_name().unwrap_or_else(|| current.clone());
    let (s_sel, s_cancel) = (sh.clone(), sh.clone());
    let (done_sel, done_cancel) = (done.clone(), done);
    let current_for_commit = current.clone();
    let on_select = move |value: &str| {
        let sh = &s_sel;
        if def.path == "defaultThinkingLevel" {
            let hook = sh.thinking_commit_hook.borrow().clone();
            if let Some(commit_hook) = hook {
                if sh.pending_thinking_commit.borrow().as_ref().is_some_and(|p| p.submenu_id == submenu_id) {
                    return;
                }
                // The session control owns admission, persistence, and publication.
                // Keep the draft open until that transaction has succeeded.
                match commit_hook(value) {
                    ThinkingCommitOutcome::Committed => {
                        if sh.active_submenu_id.get() == Some(submenu_id) {
                            sh.active_submenu_id.set(None);
                            done_sel(Some(value.to_string()), None);
                            if let Some(req) = sh.on_render_requested.borrow().as_ref() {
                                req();
                            }
                        }
                    }
                    ThinkingCommitOutcome::Pending => {
                        *sh.pending_thinking_commit.borrow_mut() = Some(PendingThinkingCommit {
                            submenu_id,
                            value: value.to_string(),
                            done: done_sel.clone(),
                        });
                    }
                    ThinkingCommitOutcome::Failed(err) => {
                        (sh.cb.on_error)(&err);
                    }
                }
                return;
            }
        }
        if def.path == "modelProfile.default" {
            if sh.active_submenu_id.get() == Some(submenu_id) {
                sh.active_submenu_id.set(None);
            }
            (sh.cb.on_change)(def.path, &Value::String(value.to_string()));
            done_sel(Some(value.to_string()), None);
            return;
        }
        if is_theme {
            if (sh.cb.on_theme_commit)(def.path, value, &current_for_commit) {
                if sh.active_submenu_id.get() == Some(submenu_id) {
                    sh.active_submenu_id.set(None);
                }
                done_sel(Some(value.to_string()), None);
            }
            return;
        }
        match sh.set_setting_value(&def, value) {
            Ok(_) => {
                // 원본은 변환 전의 글을 그대로 `onChange`에 넘긴다(`handleSettingChange`가 필요하면 직접 바꾼다).
                (sh.cb.on_change)(def.path, &Value::String(value.to_string()));
                if def.path == "ui.language" {
                    sh.retab.set(true);
                }
                if sh.active_submenu_id.get() == Some(submenu_id) {
                    sh.active_submenu_id.set(None);
                }
                done_sel(Some(value.to_string()), None);
            }
            Err(e) => (sh.cb.on_error)(&e),
        }
    };
    let on_cancel = move || {
        if s_cancel.active_submenu_id.get() == Some(submenu_id) {
            s_cancel.active_submenu_id.set(None);
        }
        if is_theme {
            (s_cancel.cb.on_theme_preview_cancel)(&before_theme);
        }
        done_cancel(None, None);
    };
    let get_preview = if is_theme { sh.cb.get_status_line_preview.clone() } else { None };
    Box::new(SelectSubmenu::new(SelectSubmenuArgs {
        language: sh.language(),
        title,
        description,
        options,
        current,
        on_select: Box::new(on_select),
        on_cancel: Box::new(on_cancel),
        on_selection_change,
        get_preview,
    }))
}

/// 원본 `#createTextInput`.
fn create_text_input(sh: &Rc<Shared>, def: SettingDef, current: String, done: SubmenuDone) -> Box<dyn Component> {
    sh.text_input_active.set(true);
    let (s_submit, s_cancel) = (sh.clone(), sh.clone());
    let (done_submit, done_cancel) = (done.clone(), done);
    let on_submit = move |value: &str, edited: bool| {
        // 편집하지 않았으면 저장된 문자열·숫자를 그대로 둔다.
        let stored = (s_submit.ctx.get)(def.path);
        let committed = match (&stored, edited) {
            (Some(v @ (Value::String(_) | Value::Number(_))), false) => js_string(v),
            _ => value.to_string(),
        };
        match s_submit.set_setting_value(&def, &committed) {
            Ok(_) => {
                (s_submit.cb.on_change)(def.path, &Value::String(committed.clone()));
                s_submit.text_input_active.set(false);
                done_submit(Some(committed), Some(edited));
            }
            Err(e) => (s_submit.cb.on_error)(&e),
        }
    };
    let on_cancel = move || {
        s_cancel.text_input_active.set(false);
        done_cancel(None, None);
    };
    Box::new(TextInputSubmenu::new(def.label, def.description, &current, Box::new(on_submit), Box::new(on_cancel)))
}

/// 원본 `#defToItem`. 조건이 거짓이거나 편집기가 없는 종류면 `None`.
fn def_to_item(sh: &Rc<Shared>, d: SettingDef) -> Option<SettingItem> {
    match d.condition {
        Some("hasImageProtocol") if !sh.ctx.image_protocol => return None,
        Some("hindsightActive") if (sh.ctx.get)("memory.backend").and_then(|v| v.as_str().map(str::to_string)).as_deref() != Some("hindsight") => return None,
        _ => {}
    }
    let current = sh.effective(&d);
    let lang = sh.lang();
    let is_lang = d.path == "ui.language";
    let label = if is_lang { ui_string(Some(lang), "settings.language.label") } else { d.label };
    let description = Some(if is_lang { ui_string(Some(lang), "settings.language.description") } else { d.description }.to_string());
    let base = SettingItem { id: d.path.to_string(), label: label.to_string(), description, ..Default::default() };
    match d.ty {
        DefType::Boolean => Some(SettingItem { current_value: if current == Some(Value::Bool(true)) { "true" } else { "false" }.to_string(), values: Some(vec!["true".into(), "false".into()]), ..base }),
        DefType::Enum(values) => Some(SettingItem { current_value: current.as_ref().map(js_string).unwrap_or_default(), values: Some(values.iter().map(|v| (*v).to_string()).collect()), ..base }),
        DefType::Submenu(_) => {
            let sh = sh.clone();
            Some(SettingItem {
                current_value: submenu_current_value(d.path, &current.unwrap_or(Value::Null)),
                submenu: Some(Rc::new(move |_display: &str, done: SubmenuDone, stored: &str| create_submenu(&sh, d, stored.to_string(), done))),
                ..base
            })
        }
        DefType::ProviderOrder => None,
        DefType::Text => {
            let sh = sh.clone();
            Some(SettingItem {
                current_value: current.as_ref().map(js_string).unwrap_or_default(),
                submenu: Some(Rc::new(move |display: &str, done: SubmenuDone, _stored: &str| create_text_input(&sh, d, display.to_string(), done))),
                ..base
            })
        }
    }
}

/// 상태줄 사용량 표시(`statusLine.segmentOptions.usage.mode`)의 저장된 값(원본 `getSavedUsageMode`).
fn saved_usage_mode(sh: &Shared) -> &'static str {
    let opts = (sh.ctx.get)("statusLine.segmentOptions");
    if opts.as_ref().and_then(|o| o.get("usage")).and_then(|u| u.get("mode")).and_then(Value::as_str) == Some("remaining") { "remaining" } else { "used" }
}

/// 원본 `#buildItemsForTab`.
fn build_items(sh: &Rc<Shared>, tab: &str) -> Vec<SettingItem> {
    let mut items: Vec<SettingItem> = SETTING_DEFS.iter().filter(|d| d.tab == tab).filter_map(|d| def_to_item(sh, *d)).collect();
    if tab == "appearance" {
        let anchored: Vec<SettingItem> = APPEARANCE_ANCHORS.iter().filter_map(|id| items.iter().find(|i| i.id == *id).cloned()).collect();
        let rest: Vec<SettingItem> = items.into_iter().filter(|i| !APPEARANCE_ANCHORS.contains(&i.id.as_str())).collect();
        items = anchored.into_iter().chain(rest).collect();
        let usage = SettingItem {
            id: STATUS_LINE_USAGE_MODE_ID.to_string(),
            label: "Status Line Usage Mode".to_string(),
            description: Some("Show provider quota in the status line as used or remaining.".to_string()),
            current_value: saved_usage_mode(sh).to_string(),
            values: Some(vec!["used".into(), "remaining".into()]),
            ..Default::default()
        };
        match items.iter().position(|i| i.id == "statusLine.preset") {
            // 맞춤 편집기 행(`statusLine.customEditor`)은 이식하지 않아 프리셋 바로 뒤에 사용량 행이 온다.
            Some(p) => items.insert(p + 1, usage),
            None => items.push(usage),
        }
    }
    items
}

/// 목록의 값 변경 콜백(원본 `#showSettingsTab`의 `onChange`).
fn on_list_change(sh: &Rc<Shared>, id: &str, value: &str) {
    sh.refresh.set(true);
    if id == STATUS_LINE_USAGE_MODE_ID {
        let mode = if value == "remaining" { "remaining" } else { "used" };
        let mut opts = (sh.ctx.get)("statusLine.segmentOptions").filter(Value::is_object).unwrap_or_else(|| Value::Object(Default::default()));
        let usage = opts.as_object_mut().expect("맵").entry("usage").or_insert_with(|| Value::Object(Default::default()));
        if let Some(u) = usage.as_object_mut() {
            u.insert("mode".to_string(), Value::String(mode.to_string()));
        }
        match (sh.cb.write)("statusLine.segmentOptions", opts.clone()) {
            Ok(()) => (sh.cb.on_change)("statusLine.segmentOptions", &opts),
            Err(e) => (sh.cb.on_error)(&e),
        }
        return;
    }
    let Some(d) = SETTING_DEFS.iter().find(|d| d.path == id) else { return };
    // 하위 메뉴·글 입력은 자기 `done` 안에서 이미 저장했다.
    let v = match d.ty {
        DefType::Boolean => Value::Bool(value == "true"),
        DefType::Enum(_) => Value::String(value.to_string()),
        _ => return,
    };
    match (sh.cb.write)(d.path, v.clone()) {
        Ok(()) => (sh.cb.on_change)(d.path, &v),
        Err(e) => (sh.cb.on_error)(&e),
    }
}

/// 설정 선택기 본체(원본 `SettingsSelectorComponent`).
pub struct SettingsSelector {
    container: Container,
    sh: Rc<Shared>,
    tab_ids: Vec<&'static str>,
    tab_bar: Rc<RefCell<TabBar>>,
    list: Rc<RefCell<SettingsList>>,
    preview: Option<Rc<RefCell<Text>>>,
    tab_index: usize,
    /// 원본은 생성자가 탭 뒤 간격을 내용 뒤로 밀어 둔다(`#switchToTab`이 마지막 자식을 "아래 테두리"로 떼었다 붙인다). 첫 탭 전환 뒤에는 탭 막대 바로 아래로 온다.
    initial_layout: bool,
}

impl SettingsSelector {
    pub fn new(ctx: SettingsRuntimeContext, cb: SettingsCallbacks) -> Self {
        let sh = Rc::new(Shared {
            ctx,
            cb,
            refresh: Cell::new(false),
            switch_to: Cell::new(None),
            text_input_active: Cell::new(false),
            retab: Cell::new(false),
            thinking_commit_hook: RefCell::new(None),
            on_render_requested: RefCell::new(None),
            next_submenu_id: Cell::new(0),
            active_submenu_id: Cell::new(None),
            pending_thinking_commit: RefCell::new(None),
        });
        let tab_ids: Vec<&'static str> = SETTING_TABS.iter().map(|(id, _)| *id).filter(|id| *id != "notifications").collect();
        let tab_bar = Self::make_tab_bar(&sh, &tab_ids, 0);
        let list = Self::make_list(&sh, tab_ids[0]);
        let mut s = Self { container: Container::new(), sh, tab_ids, tab_bar, list, preview: None, tab_index: 0, initial_layout: true };
        s.layout();
        s
    }

    /// Delegate `defaultThinkingLevel` commits to a session-owned control (may complete async).
    pub fn set_thinking_commit_hook(&mut self, hook: ThinkingCommitHook) {
        *self.sh.thinking_commit_hook.borrow_mut() = Some(hook);
    }

    /// Register a callback invoked when an async thinking commit settles and requires a redraw.
    pub fn set_on_render_requested(&mut self, hook: Rc<dyn Fn()>) {
        *self.sh.on_render_requested.borrow_mut() = Some(hook);
    }

    /// Whether a `defaultThinkingLevel` commit is currently awaiting `finish_thinking_commit`.
    pub fn is_thinking_commit_pending(&self) -> bool {
        self.sh.pending_thinking_commit.borrow().is_some()
    }

    /// Complete an in-flight `defaultThinkingLevel` commit started via `ThinkingCommitOutcome::Pending`.
    pub fn finish_thinking_commit(&mut self, result: Result<(), String>) {
        let Some(pending) = self.sh.pending_thinking_commit.borrow_mut().take() else { return };
        match result {
            Err(err) => {
                (self.sh.cb.on_error)(&err);
            }
            Ok(()) => {
                if self.sh.active_submenu_id.get() != Some(pending.submenu_id) {
                    return;
                }
                self.sh.active_submenu_id.set(None);
                (pending.done)(Some(pending.value), None);
                self.list.borrow_mut().flush_submenu_done();
                self.apply_pending();
                if let Some(req) = self.sh.on_render_requested.borrow().as_ref() {
                    req();
                }
            }
        }
    }

    fn make_tab_bar(sh: &Rc<Shared>, tab_ids: &[&'static str], initial: usize) -> Rc<RefCell<TabBar>> {
        let lang = sh.language();
        let l = lang.as_deref();
        let tabs: Vec<Tab> = tab_ids
            .iter()
            .map(|id| {
                let icon_key = SETTING_TABS.iter().find(|(t, _)| t == id).map_or("tab.appearance", |(_, i)| *i);
                Tab { id: (*id).to_string(), label: format!("{} {}", theme().symbol(icon_key), ui_string(l, &format!("settings.tab.{id}"))) }
            })
            .collect();
        let mut bar = TabBar::new(ui_string(l, "settings.title"), tabs, tab_bar_theme(), initial as i64, Some(ui_string(l, "settings.navigationHint")));
        let s = sh.clone();
        bar.on_tab_change = Some(Box::new(move |_tab, index| s.switch_to.set(Some(index))));
        Rc::new(RefCell::new(bar))
    }

    fn make_list(sh: &Rc<Shared>, tab: &str) -> Rc<RefCell<SettingsList>> {
        let (s_change, s_cancel) = (sh.clone(), sh.clone());
        let list = SettingsList::new(
            build_items(sh, tab),
            10,
            get_settings_list_theme(),
            Box::new(move |id, value| on_list_change(&s_change, id, value)),
            Box::new(move || (s_cancel.cb.on_cancel)()),
            None,
            0,
        );
        Rc::new(RefCell::new(list))
    }

    fn preview_string(&self) -> String {
        self.sh.cb.get_status_line_preview.as_ref().map_or_else(|| theme().fg(ThemeColor::Dim, "(preview not available)"), |g| g())
    }

    /// 테두리·탭 막대·간격·(외형 탭의 미리보기)·목록·테두리 순으로 다시 쌓는다.
    fn layout(&mut self) {
        let tab = self.tab_ids[self.tab_index];
        let mut children: Vec<ComponentRef> = vec![component_ref(DynamicBorder::new(None)), self.tab_bar.clone()];
        if !self.initial_layout {
            children.push(component_ref(Spacer::new(1)));
        }
        self.preview = None;
        if tab == "appearance" {
            let mut c = Container::new();
            c.add_child(component_ref(Spacer::new(1)));
            let lang = self.sh.language();
            c.add_child(component_ref(DynamicThemeText::new(move || theme().fg(ThemeColor::Muted, ui_string(lang.as_deref(), "settings.preview")))));
            let text = Rc::new(RefCell::new(Text::new(self.preview_string(), 0, 0, None)));
            let r: ComponentRef = text.clone();
            c.add_child(r);
            c.add_child(component_ref(Spacer::new(1)));
            self.preview = Some(text);
            children.push(Rc::new(RefCell::new(c)));
        }
        children.push(self.list.clone());
        if self.initial_layout {
            children.push(component_ref(Spacer::new(1)));
        }
        children.push(component_ref(DynamicBorder::new(None)));
        self.container.replace_children(children);
    }

    /// 입력 처리 뒤에 콜백이 올린 요청(탭 전환·목록 새로고침·언어 변경)을 반영한다.
    fn apply_pending(&mut self) {
        if let Some(index) = self.sh.switch_to.take() {
            self.tab_index = index.min(self.tab_ids.len() - 1);
            self.sh.text_input_active.set(false);
            self.sh.active_submenu_id.set(None);
            self.list = Self::make_list(&self.sh, self.tab_ids[self.tab_index]);
            self.sh.refresh.set(false);
            self.initial_layout = false;
            self.layout();
        }
        if self.sh.refresh.take() {
            let tab = self.tab_ids[self.tab_index];
            self.list.borrow_mut().set_items(build_items(&self.sh, tab));
            if let Some(p) = &self.preview {
                p.borrow_mut().set_text(self.preview_string());
            }
        }
        // 언어가 바뀌었으면 탭 막대의 글도 새로 만든다(원본 `#refreshTabBarLanguage`).
        if self.sh.retab.take() {
            self.tab_bar = Self::make_tab_bar(&self.sh, &self.tab_ids, self.tab_index);
            self.layout();
        }
    }
}

impl Component for SettingsSelector {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.container.render(width)
    }

    fn handle_input(&mut self, data: &str) -> bool {
        let tab_nav = matches_key(data, "tab") || matches_key(data, "shift+tab") || matches_key(data, "left") || matches_key(data, "right");
        // 글 입력 중에는 방향키·Tab이 입력창으로 가야 한다.
        if !self.sh.text_input_active.get() && tab_nav {
            self.tab_bar.borrow_mut().handle_input(data);
        } else {
            self.list.borrow_mut().handle_input(data);
        }
        self.apply_pending();
        true
    }

    fn invalidate(&mut self) {
        self.container.invalidate_all();
    }

    fn name(&self) -> &'static str {
        "SettingsSelector"
    }
}

//! 모델 선택기의 프리셋 첫 화면(원본 `components/model-selector.ts` viewMode `presets`: `#renderPresetLanding` 2128·
//! `#handlePresetLandingInput` 2664·`#handlePresetEnter` 2749·`#getPresetRows` 1408).
//!
//! 화면: 머리(`Model presets`·`Current:` 줄·역할 줄)와 목록(공급자 묶음 행·펼친 프리셋 행·사용자 프리셋 만들기 행·`Image Role`·
//! `Smart routing setup`·`Browse all models`), 로그인 안내, 프리셋 미리보기와 적용 범위 메뉴.
//! 자료(묶음·프리셋별 사용 가능 여부·빠진 공급자·미리보기 줄)는 호스트가 `PresetLandingData`로 미리 계산해 준다. 원본은 인증 확인을
//! 비동기로 하며 그동안 `…` 표시와 "Refreshing preset availability..." 안내를 내지만, 여기서는 열 때 이미 끝나 있으므로 그 상태가 없다.

use std::cmp::Ordering;

use gjc_tui::key_input::matches_key;

use super::keybinding_matchers::matches_select_cancel;
use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;

/// 원본 `PRESET_SCOPE_LABELS`.
const PRESET_SCOPE_LABELS: [&str; 2] = ["Apply for this session", "Set as default"];
/// 원본 `CUSTOM_PRESET_SCOPE_LABELS`.
const CUSTOM_PRESET_SCOPE_LABELS: [&str; 4] = ["Apply for this session", "Set as default", "Rename", "Delete"];
/// 원본 `#getPresetRows`의 `createUnavailable` 문구.
const CREATE_UNAVAILABLE: &str = "Select a model before creating a custom preset";

/// 프리셋 하나(원본 `ModelProfileDefinition`에서 화면이 쓰는 것).
#[derive(Clone, Debug)]
pub struct PresetProfile {
    pub name: String,
    /// 원본 `getModelProfilePresentation(profile).displayName`.
    pub display_name: String,
    /// 원본 `#isPresetAuthenticated(profile)`.
    pub usable: bool,
    /// 원본 `#getMissingProviders(profile)`(정렬 전이어도 된다).
    pub missing: Vec<String>,
    /// 원본 `isCustomUserProfile`(`source === "user"`).
    pub custom: bool,
    /// 원본 `#renderPresetPreview`의 역할 줄 `DEFAULT: provider/id`(차례 `PROFILE_ROLE_PREVIEW_ORDER`).
    pub preview: Vec<String>,
}

/// 공급자 묶음(원본 `groupModelProfilesForPresetLanding`의 한 항목). 프리셋 차례는 호스트가 정한다.
#[derive(Clone, Debug)]
pub struct PresetGroup {
    pub id: String,
    pub profiles: Vec<PresetProfile>,
}

/// 사용자 프리셋 만들기 행(원본 `create`·`alreadySaved`·`createUnavailable`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CreateRow {
    Create,
    /// 지금 배정과 같은 프리셋이 이미 있다: 그 이름과 표시 이름.
    AlreadySaved { name: String, display_name: String },
    Unavailable,
}

#[derive(Clone)]
pub struct PresetLandingData {
    pub groups: Vec<PresetGroup>,
    /// 활성 프리셋 이름(원본 `#activeModelProfile`).
    pub active_profile: Option<String>,
    /// `Current:` 줄의 활성 프리셋 표시 이름.
    pub active_display: Option<String>,
    /// `Current:` 줄의 현재 모델 표시(`provider/id (단계) [과금]`).
    pub current_model: Option<String>,
    /// 역할 줄 `(태그, 표시)`(원본 `#formatCurrentSessionLines`, 차례 `PROFILE_ROLE_PREVIEW_ORDER`).
    pub roles: Vec<(String, String)>,
    pub create: CreateRow,
    /// `modelRoles.image`의 앞 선택자.
    pub image_role: Option<String>,
    /// 스마트 라우팅 행 글(`Smart routing setup`·`(stale)`·`(unknown)`).
    pub smart_routing_label: String,
    /// 레지스트리 오류(원본 `#errorMessage`).
    pub error: Option<String>,
    pub locale_compare: fn(&str, &str) -> Ordering,
}

/// 첫 화면이 낸 동작. 선택기가 받아 처리한다.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PresetAction {
    /// 화면 안에서 끝났다.
    Stay,
    /// 모델 보기로 넘어간다(원본 `#switchToModelMode(seed, {imageRoleFilter})`).
    Models { seed: Option<String>, image_filter: bool },
    /// 선택기를 닫는다.
    Cancel,
    /// 프리셋을 켠다(원본 `onSelect({kind: "profile", profileName, setDefault})`).
    Apply { name: String, set_default: bool },
    SmartRouting,
    CreateProfile,
    RenameProfile(String),
    DeleteProfile(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Row {
    Group(usize),
    Profile(usize, usize),
    Create,
    Image,
    Smart,
    Browse,
}

pub struct PresetLanding {
    data: PresetLandingData,
    cursor: usize,
    expanded: Option<String>,
    preview: Option<String>,
    scope_open: bool,
    scope_index: usize,
    hint: Option<String>,
}

/// 원본 `isPrintableCharacter`: UTF-16 한 단위이고 공백 이상이며 DEL이 아니다.
fn is_printable(data: &str) -> bool {
    let mut chars = data.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => c.len_utf16() == 1 && c >= ' ' && c != '\x7f',
        _ => false,
    }
}

impl PresetLanding {
    pub fn new(data: PresetLandingData) -> Self {
        Self { data, cursor: 0, expanded: None, preview: None, scope_open: false, scope_index: 0, hint: None }
    }

    /// 호스트가 자료를 새로 계산했을 때(원본 `refreshPresetProfiles`·`refreshRoleAssignments`). `profile`을 주면 그 프리셋을 미리보기로 연다.
    pub fn refresh(&mut self, data: PresetLandingData, profile: Option<&str>) {
        self.data = data;
        self.hint = None;
        match profile {
            Some(name) => {
                self.preview = Some(name.to_string());
                if !self.relocate_for_profile(name) {
                    self.clamp();
                }
            }
            None => {
                self.preview = None;
                self.scope_open = false;
                self.scope_index = 0;
                self.clamp();
            }
        }
    }

    /// 스마트 라우팅 패널에서 돌아왔을 때 커서를 그 행에 둔다(원본 `#switchToPresetMode`는 커서를 그대로 둔다).
    pub fn focus_smart_routing(&mut self) {
        self.relocate("smartRouting");
    }

    fn rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        for (gi, group) in self.data.groups.iter().enumerate() {
            rows.push(Row::Group(gi));
            if self.expanded.as_deref() == Some(group.id.as_str()) {
                rows.extend((0..group.profiles.len()).map(|pi| Row::Profile(gi, pi)));
            }
        }
        rows.extend([Row::Create, Row::Image, Row::Smart, Row::Browse]);
        rows
    }

    /// 원본 `presetRowIdentity`.
    fn identity(&self, row: &Row) -> String {
        match row {
            Row::Group(gi) => format!("group:{}", self.data.groups[*gi].id),
            Row::Profile(gi, pi) => format!("profile:{}:{}", self.data.groups[*gi].id, self.data.groups[*gi].profiles[*pi].name),
            Row::Create => match &self.data.create {
                CreateRow::Create => "create".into(),
                CreateRow::Unavailable => "createUnavailable".into(),
                CreateRow::AlreadySaved { name, .. } => format!("alreadySaved:{name}"),
            },
            Row::Image => "imageRole".into(),
            Row::Smart => "smartRouting".into(),
            Row::Browse => "browse".into(),
        }
    }

    fn selected_row(&self) -> Option<Row> {
        self.rows().get(self.cursor).cloned()
    }

    fn profile(&self, name: &str) -> Option<&PresetProfile> {
        self.data.groups.iter().flat_map(|g| g.profiles.iter()).find(|p| p.name == name)
    }

    fn clamp(&mut self) {
        let len = self.rows().len();
        self.cursor = self.cursor.min(len.saturating_sub(1));
    }

    fn relocate(&mut self, identity: &str) -> bool {
        let rows = self.rows();
        match rows.iter().position(|r| self.identity(r) == identity) {
            Some(i) => {
                self.cursor = i;
                true
            }
            None => false,
        }
    }

    fn relocate_for_profile(&mut self, name: &str) -> bool {
        let Some(group) = self.data.groups.iter().find(|g| g.profiles.iter().any(|p| p.name == name)).map(|g| g.id.clone()) else { return false };
        self.expanded = Some(group.clone());
        self.relocate(&format!("profile:{group}:{name}"))
    }

    fn group_of(&self, row: &Row) -> Option<String> {
        match row {
            Row::Group(gi) | Row::Profile(gi, _) => Some(self.data.groups[*gi].id.clone()),
            _ => None,
        }
    }

    /// 원본 `#expandSelectedPresetProvider`.
    fn expand(&mut self) {
        let Some(row) = self.selected_row() else { return };
        let Some(group) = self.group_of(&row) else { return };
        if self.expanded.as_deref() == Some(group.as_str()) {
            return;
        }
        let identity = self.identity(&row);
        self.expanded = Some(group);
        if !self.relocate(&identity) {
            self.clamp();
        }
    }

    /// 원본 `#collapseSelectedPresetProvider`.
    fn collapse(&mut self) {
        let Some(row) = self.selected_row() else { return };
        let Some(group) = self.group_of(&row) else { return };
        if self.expanded.as_deref() != Some(group.as_str()) {
            return;
        }
        let identity = if matches!(row, Row::Profile(..)) { format!("group:{group}") } else { self.identity(&row) };
        self.expanded = None;
        if !self.relocate(&identity) {
            self.clamp();
        }
    }

    /// 원본 `#getMissingProviders(profiles)`: 프리셋들의 빠진 공급자를 합쳐 정렬한다.
    fn missing(&self, profiles: &[&PresetProfile]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for p in profiles {
            for m in &p.missing {
                if !out.contains(m) {
                    out.push(m.clone());
                }
            }
        }
        out.sort_by(|a, b| (self.data.locale_compare)(a, b));
        out
    }

    fn login_hint(missing: &[String]) -> String {
        format!("Run {}", missing.iter().map(|p| format!("/login {p}")).collect::<Vec<_>>().join(", "))
    }

    fn scope_labels(&self) -> &'static [&'static str] {
        match self.preview.as_deref().and_then(|n| self.profile(n)) {
            Some(p) if p.custom => &CUSTOM_PRESET_SCOPE_LABELS,
            _ => &PRESET_SCOPE_LABELS,
        }
    }

    /// 원본 `#formatCurrentSessionLines`를 앞에 두른 머리 줄들(`Model presets` 포함).
    pub fn header_lines(&self) -> Vec<String> {
        let t = theme();
        let mut lines = vec![t.fg(ThemeColor::Accent, "Model presets")];
        let mut parts = Vec::new();
        if let Some(name) = &self.data.active_display {
            parts.push(format!("preset {}", t.fg(ThemeColor::Accent, name)));
        }
        if let Some(model) = &self.data.current_model {
            parts.push(model.clone());
        }
        if !parts.is_empty() {
            lines.push(t.fg(ThemeColor::Muted, &format!("Current: {}", parts.join(" · "))));
        }
        for (tag, label) in &self.data.roles {
            lines.push(t.fg(ThemeColor::Dim, &format!("  {tag}: {label}")));
        }
        lines
    }

    /// 원본 `#renderPresetLanding`의 목록 줄들. 빈 문자열은 `Spacer(1)`이다.
    pub fn list_lines(&self) -> Vec<String> {
        let t = theme();
        let mut lines = Vec::new();
        if let Some(error) = &self.data.error {
            lines.extend(error.split('\n').map(|l| t.fg(ThemeColor::Error, l)));
            lines.push(String::new());
        }
        let cursor = t.fg(ThemeColor::Accent, &format!("{} ", t.symbol("nav.cursor")));
        let active = self.data.active_profile.as_deref();
        for (i, row) in self.rows().iter().enumerate() {
            let selected = i == self.cursor;
            let prefix = if selected { cursor.clone() } else { "  ".to_string() };
            let plain = |label: &str| if selected { t.fg(ThemeColor::Accent, label) } else { label.to_string() };
            let dimmed = |label: &str| if selected { t.fg(ThemeColor::Accent, label) } else { t.fg(ThemeColor::Dim, label) };
            let line = match row {
                Row::Smart => plain(&self.data.smart_routing_label),
                Row::Create => match &self.data.create {
                    CreateRow::Create => plain("Create custom preset"),
                    CreateRow::Unavailable => dimmed(CREATE_UNAVAILABLE),
                    CreateRow::AlreadySaved { display_name, .. } => dimmed(&format!("Already saved as {display_name}")),
                },
                Row::Browse => plain("Browse all models"),
                Row::Image => plain(&format!("Image Role: {}", self.data.image_role.as_deref().unwrap_or("No image model set"))),
                Row::Group(gi) => {
                    let group = &self.data.groups[*gi];
                    let usable = group.profiles.iter().any(|p| p.usable);
                    let label = format!("{} {}", if usable { "✓" } else { "✗" }, group.id);
                    let rendered = if usable { plain(&label) } else { dimmed(&label) };
                    let current = active.is_some_and(|a| group.profiles.iter().any(|p| p.name == a));
                    format!("{rendered}{}", if current { t.fg(ThemeColor::Muted, " (current)") } else { String::new() })
                }
                Row::Profile(gi, pi) => {
                    let profile = &self.data.groups[*gi].profiles[*pi];
                    let label = format!("  {} {}", if profile.usable { "✓" } else { "✗" }, profile.display_name);
                    let rendered = if profile.usable { plain(&label) } else { dimmed(&label) };
                    let current = active == Some(profile.name.as_str());
                    format!("{rendered}{}", if current { t.fg(ThemeColor::Muted, " (current)") } else { String::new() })
                }
            };
            lines.push(format!("{prefix}{line}"));
        }
        if let Some(hint) = &self.hint {
            lines.push(String::new());
            lines.push(t.fg(ThemeColor::Warning, &format!("  {hint}")));
        }
        if let Some(profile) = self.preview.as_deref().and_then(|n| self.profile(n)) {
            self.preview_lines(profile, &mut lines);
        }
        lines
    }

    /// 원본 `#renderPresetPreview`.
    fn preview_lines(&self, profile: &PresetProfile, lines: &mut Vec<String>) {
        let t = theme();
        lines.push(String::new());
        lines.push(t.fg(ThemeColor::Muted, &format!("  Preset preview: {}", profile.display_name)));
        lines.extend(profile.preview.iter().map(|l| format!("  {l}")));
        lines.push(String::new());
        if self.scope_open {
            for (i, label) in self.scope_labels().iter().enumerate() {
                if i == self.scope_index {
                    lines.push(format!("{}{}", t.fg(ThemeColor::Accent, &format!("{} ", t.symbol("nav.cursor"))), t.fg(ThemeColor::Accent, label)));
                } else {
                    lines.push(format!("  {label}"));
                }
            }
            lines.push(String::new());
            lines.push(t.fg(ThemeColor::Muted, "  Enter: apply | d: set as default | Esc: back"));
        } else {
            lines.push(t.fg(ThemeColor::Muted, "  Press Enter to apply or d to set as default"));
        }
    }

    /// 원본 `#handlePresetLandingInput`.
    pub fn handle_input(&mut self, data: &str) -> PresetAction {
        if (data == "d" || data == "D") && self.preview.is_some() {
            self.scope_open = true;
            self.scope_index = 1;
            return self.enter();
        }
        if is_printable(data) {
            return PresetAction::Models { seed: Some(data.to_string()), image_filter: false };
        }
        let rows = self.rows().len();
        if matches_key(data, "up") {
            if rows == 0 {
                return PresetAction::Stay;
            }
            if self.scope_open {
                let count = self.scope_labels().len();
                self.scope_index = if self.scope_index == 0 { count - 1 } else { self.scope_index - 1 };
            } else {
                self.cursor = if self.cursor == 0 { rows - 1 } else { self.cursor - 1 };
                self.preview = None;
                self.hint = None;
                self.clamp();
            }
        } else if matches_key(data, "down") {
            if rows == 0 {
                return PresetAction::Stay;
            }
            if self.scope_open {
                self.scope_index = (self.scope_index + 1) % self.scope_labels().len();
            } else {
                self.cursor = (self.cursor + 1) % rows;
                self.preview = None;
                self.hint = None;
                self.clamp();
            }
        } else if matches_key(data, "right") {
            if !self.scope_open {
                self.expand();
                self.preview = None;
                self.hint = None;
            }
        } else if matches_key(data, "left") {
            if !self.scope_open {
                self.collapse();
                self.preview = None;
                self.hint = None;
            }
        } else if matches_key(data, "enter") || matches_key(data, "return") || data == "\n" {
            return self.enter();
        } else if matches_select_cancel(data) {
            if self.scope_open {
                self.scope_open = false;
            } else if self.preview.is_some() {
                self.preview = None;
            } else if self.expanded.is_some() {
                self.expanded = None;
                self.clamp();
            } else {
                return PresetAction::Cancel;
            }
        }
        PresetAction::Stay
    }

    /// 프리셋을 쓸 수 없으면 안내를 띄우고 `false`(원본의 `missing`·`No available model matches this preset` 검사).
    fn check_usable(&mut self, name: &str) -> bool {
        let Some(profile) = self.profile(name).cloned() else { return false };
        let missing = self.missing(&[&profile]);
        if !missing.is_empty() {
            self.hint = Some(Self::login_hint(&missing));
            return false;
        }
        if !profile.usable {
            self.hint = Some("No available model matches this preset".into());
            return false;
        }
        true
    }

    /// 원본 `#handlePresetEnter`.
    fn enter(&mut self) -> PresetAction {
        if let (true, Some(name)) = (self.scope_open, self.preview.clone()) {
            let Some(custom) = self.profile(&name).map(|p| p.custom) else { return PresetAction::Stay };
            if self.scope_index == 2 && custom {
                return PresetAction::RenameProfile(name);
            }
            if self.scope_index == 3 && custom {
                return PresetAction::DeleteProfile(name);
            }
            if !self.check_usable(&name) {
                return PresetAction::Stay;
            }
            return PresetAction::Apply { name, set_default: self.scope_index == 1 };
        }
        if self.preview.is_some() {
            self.scope_open = true;
            self.scope_index = 0;
            return PresetAction::Stay;
        }
        let Some(row) = self.selected_row() else { return PresetAction::Stay };
        match row {
            Row::Smart => PresetAction::SmartRouting,
            Row::Create => match self.data.create {
                CreateRow::Create => PresetAction::CreateProfile,
                _ => PresetAction::Stay,
            },
            Row::Browse => PresetAction::Models { seed: None, image_filter: false },
            Row::Image => PresetAction::Models { seed: None, image_filter: true },
            Row::Group(gi) => {
                let group = &self.data.groups[gi];
                // 묶음은 대안 프리셋의 목록이다: 쓸 수 있는 것이 하나도 없을 때만 로그인 안내를 낸다.
                if !group.profiles.iter().any(|p| p.usable) {
                    let missing = self.missing(&group.profiles.iter().collect::<Vec<_>>());
                    self.hint = Some(if missing.is_empty() { "No available model matches this preset".into() } else { Self::login_hint(&missing) });
                    return PresetAction::Stay;
                }
                if self.expanded.as_deref() == Some(group.id.as_str()) {
                    self.collapse();
                } else {
                    self.expand();
                }
                self.hint = None;
                PresetAction::Stay
            }
            Row::Profile(gi, pi) => {
                let profile = self.data.groups[gi].profiles[pi].clone();
                if !profile.custom && !self.check_usable(&profile.name) {
                    return PresetAction::Stay;
                }
                self.preview = Some(profile.name);
                self.hint = None;
                PresetAction::Stay
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme_state::{self, ThemeEnv};

    fn init() {
        theme_state::configure("/nonexistent-themes", ThemeEnv { get: std::rc::Rc::new(|_| None), is_macos: false });
        theme_state::init_theme(false, None, Some(false), Some("red-claw"), Some("blue-crab"), false);
    }

    fn profile(name: &str, usable: bool, missing: &[&str], custom: bool) -> PresetProfile {
        PresetProfile { name: name.into(), display_name: name.to_uppercase(), usable, missing: missing.iter().map(|s| s.to_string()).collect(), custom, preview: vec![format!("DEFAULT: p/{name}")] }
    }

    fn landing() -> PresetLanding {
        PresetLanding::new(PresetLandingData {
            groups: vec![
                PresetGroup { id: "CODEX".into(), profiles: vec![profile("c1", false, &["openai-codex"], false), profile("c2", false, &["anthropic", "openai-codex"], false)] },
                PresetGroup { id: "CUSTOM".into(), profiles: vec![profile("mine", true, &[], true)] },
            ],
            active_profile: None,
            active_display: None,
            current_model: Some("mock/m".into()),
            roles: vec![("DEFAULT".into(), "mock/m".into())],
            create: CreateRow::Create,
            image_role: None,
            smart_routing_label: "Smart routing setup".into(),
            error: None,
            locale_compare: |a, b| a.cmp(b),
        })
    }

    fn plain(lines: Vec<String>) -> Vec<String> {
        let ansi = regex::Regex::new("\x1b\\[[0-9;]*m").unwrap();
        lines.iter().map(|l| ansi.replace_all(l, "").into_owned()).collect()
    }

    #[test]
    fn 쓸_수_없는_묶음은_로그인_안내를_낸다() {
        init();
        let mut l = landing();
        assert_eq!(l.handle_input("\r"), PresetAction::Stay);
        let lines = plain(l.list_lines());
        assert_eq!(lines.last().unwrap(), "  Run /login anthropic, /login openai-codex");
        // 오른쪽 화살표는 쓸 수 없는 묶음도 펼친다.
        l.handle_input("\x1b[C");
        assert!(plain(l.list_lines()).contains(&"    ✗ C1".to_string()));
    }

    #[test]
    fn 사용자_프리셋은_미리보기와_네_범위를_거쳐_적용된다() {
        init();
        let mut l = landing();
        l.handle_input("\x1b[B");
        assert_eq!(l.handle_input("\r"), PresetAction::Stay);
        l.handle_input("\x1b[B");
        assert_eq!(l.handle_input("\r"), PresetAction::Stay);
        let lines = plain(l.list_lines());
        assert!(lines.contains(&"  Preset preview: MINE".to_string()));
        assert!(lines.contains(&"  Press Enter to apply or d to set as default".to_string()));
        l.handle_input("\r");
        let lines = plain(l.list_lines());
        assert!(lines.contains(&"  Delete".to_string()));
        l.handle_input("\x1b[A");
        assert_eq!(l.handle_input("\r"), PresetAction::DeleteProfile("mine".into()));
        assert_eq!(l.handle_input("d"), PresetAction::Apply { name: "mine".into(), set_default: true });
    }

    #[test]
    fn 글자는_모델_보기로_넘기고_esc는_단계별로_물러난다() {
        init();
        let mut l = landing();
        assert_eq!(l.handle_input("g"), PresetAction::Models { seed: Some("g".into()), image_filter: false });
        l.handle_input("\x1b[C");
        assert_eq!(l.handle_input("\x1b"), PresetAction::Stay);
        assert_eq!(l.handle_input("\x1b"), PresetAction::Cancel);
        l.handle_input("\x1b[A");
        assert_eq!(l.handle_input("\r"), PresetAction::Models { seed: None, image_filter: false });
        l.handle_input("\x1b[A");
        l.handle_input("\x1b[A");
        assert_eq!(l.handle_input("\r"), PresetAction::Models { seed: None, image_filter: true });
    }
}

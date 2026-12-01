//! `/extensions` 우산 로컬 사용자화 대시보드(원본 `modes/components/customization/customization-dashboard.ts`, 이슈 #4291).
//!
//! 스코프(Project `.gjc` / Global `.gjc`)와 섹션(Skills│Hooks│MCPs)마다 한 화면씩 SelectList를 둔다.
//! 행 데이터는 호출자가 채우고, 토글·삭제 같은 변경은 `on_action`으로 알리기만 한다(실행은 앱 쪽 `cmd_extensions.rs`).
//! `i`는 가져오기 마법사(`import_wizard.rs`, 원본 `import-wizard.ts`)를 목록 자리에 연다. 마법사는 앱이 넘긴 `wizard_factory`가 만든다.

use std::collections::HashMap;
use std::rc::Rc;


use gjc_core::sanitize::sanitize_text;
use gjc_tui::component::Component;
use gjc_tui::components::select_list::{SelectItem, SelectList, SelectListLayout};
use gjc_tui::key_input::matches_key;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{padding, replace_tabs, truncate_to_width, wrap_text_with_ansi};

use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;
use crate::theme_tui::get_select_list_theme;

use super::import_wizard::ImportWizard;
use super::keybinding_matchers::{matches_app_interrupt, matches_select_cancel};

/// 원본 `CustomizationSurface`(`CUSTOMIZATION_SURFACES` 순서).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Surface {
    Skills,
    Hooks,
    Mcps,
}

pub const SURFACES: [Surface; 3] = [Surface::Skills, Surface::Hooks, Surface::Mcps];

impl Surface {
    /// 원본 `surfaceLabel`.
    pub fn label(self) -> &'static str {
        match self {
            Surface::Skills => "Skills",
            Surface::Hooks => "Hooks",
            Surface::Mcps => "MCPs",
        }
    }
    /// `SelectItem` 자리값과 행 id에 쓰는 원본 키 이름.
    pub fn key(self) -> &'static str {
        match self {
            Surface::Skills => "skills",
            Surface::Hooks => "hooks",
            Surface::Mcps => "mcps",
        }
    }
}

/// 원본 `GjcScope`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scope {
    Project,
    Global,
}

impl Scope {
    /// 원본 `scopeLabel`.
    pub fn label(self) -> &'static str {
        match self {
            Scope::Project => "Project .gjc",
            Scope::Global => "Global .gjc",
        }
    }
    /// `resolveScopePaths`에서 쓰는 원본 키 이름.
    pub fn key(self) -> &'static str {
        match self {
            Scope::Project => "project",
            Scope::Global => "global",
        }
    }
}

/// 원본 `InventoryStatus`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Enabled,
    StoredOnly,
    Disabled,
    Invalid,
    Shadowed,
    Quarantined,
    Imported,
    RestartRequired,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Enabled => "enabled",
            Status::StoredOnly => "stored-only",
            Status::Disabled => "disabled",
            Status::Invalid => "invalid",
            Status::Shadowed => "shadowed",
            Status::Quarantined => "quarantined",
            Status::Imported => "imported",
            Status::RestartRequired => "restart-required",
        }
    }
    /// 원본 `STATUS_COLORS`.
    fn color(self) -> ThemeColor {
        match self {
            Status::Enabled => ThemeColor::Success,
            Status::Disabled => ThemeColor::Muted,
            Status::Imported => ThemeColor::Accent,
            Status::Invalid => ThemeColor::Error,
            Status::StoredOnly | Status::Shadowed | Status::Quarantined | Status::RestartRequired => ThemeColor::Warning,
        }
    }
}

/// 원본 `InventoryRow`.
#[derive(Clone, Debug)]
pub struct InventoryRow {
    /// `<surface>:<scope>:<path>`(`inventoryRowId`).
    pub id: String,
    pub surface: Surface,
    pub name: String,
    pub display_name: String,
    pub status: Status,
    pub provenance: String,
    pub path: String,
    pub scope: Scope,
    pub description: Option<String>,
    pub diagnostics: Vec<String>,
}

/// 원본 `CustomizationInventory`.
#[derive(Clone, Debug, Default)]
pub struct CustomizationInventory {
    pub rows: Vec<InventoryRow>,
    pub warnings: Vec<String>,
}

/// 컴포넌트가 앱에 요청하는 변경(실행은 앱이 한다). 원본의 `#toggleSelected`·`#confirmRemoveSelected`의 뒷부분.
#[derive(Clone, Debug)]
pub enum CustAction {
    /// 선택 행 켜기/끄기(원본 `e` → `setSkillEnabled`/`setMcpServerEnabled`).
    Toggle(String),
    /// 확인된 삭제(원본 `x` + `y` → `removeSkill`/`removeMcpServerEntry`/`removeHookFile`).
    Remove(String),
    /// 가져오기가 적용되어 인벤토리를 다시 읽어야 한다(앱은 `import_applied`로 돌려준다).
    ImportApplied,
}

/// `safe(text)`: `replaceTabs(sanitizeText(text))`.
fn safe(text: &str) -> String {
    replace_tabs(&sanitize_text(text))
}

/// 원본 `rowToSelectItem`.
fn row_to_select_item(row: &InventoryRow) -> SelectItem {
    let t = theme();
    let status = t.fg(row.status.color(), row.status.as_str());
    let mut description = format!("{status} {}", t.fg(ThemeColor::Muted, &format!("· {}", safe(&row.provenance))));
    if let Some(desc) = &row.description {
        description.push_str(&t.fg(ThemeColor::Muted, &format!(" — {}", safe(desc))));
    }
    if let Some(first) = row.diagnostics.first() {
        description.push_str(&t.fg(ThemeColor::Warning, &format!(" — {}", safe(first))));
    }
    SelectItem {
        value: row.id.clone(),
        label: safe(&row.display_name),
        description: Some(description),
        ..Default::default()
    }
}

/// 가로선 하나(원본 `DynamicBorder` 기본색).
pub(super) fn border_line(width: usize) -> String {
    let t = theme();
    t.fg(ThemeColor::Border, &t.box_sharp().horizontal.repeat(width.max(1)))
}

/// `new Text(text, 0, 0)`와 같이 폭에 맞춰 접고 각 줄을 폭까지 채운다.
pub(super) fn wrap(text: &str, width: usize) -> Vec<String> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    let w = width.max(1);
    wrap_text_with_ansi(&replace_tabs(text), w)
        .iter()
        .map(|line| {
            let measured = gjc_tui::utils::visible_width(line);
            if measured > width { gjc_tui::utils::slice_by_column(line, 0, width, true) } else { format!("{line}{}", padding(width - measured)) }
        })
        .collect()
}

/// 원본 `CustomizationDashboard`.
pub struct CustomizationDashboard {
    scope: Scope,
    section: Surface,
    inventory: CustomizationInventory,
    lists: HashMap<Surface, SelectList>,
    status_message: Option<String>,
    confirm_remove: Option<InventoryRow>,
    /// `skills.enabled === false`일 때 스킬 켜기를 막는 원본 분기에 필요한 설정 스냅샷.
    skills_enabled: bool,
    /// 열린 가져오기 마법사(원본 `#wizard`).
    wizard: Option<ImportWizard>,
    /// 마법사를 여는 동안 원본이 다시 그리지 않아 남는 발바닥 줄.
    wizard_footer: Option<String>,
    /// 활성 스코프를 목적지로 하는 마법사를 만든다. 없으면 `i`는 아무것도 하지 않는다.
    pub wizard_factory: Option<Box<dyn FnMut(Scope) -> ImportWizard>>,
    pub on_close: Box<dyn FnMut()>,
    pub on_action: Box<dyn FnMut(CustAction)>,
    pub on_request_render: Box<dyn FnMut()>,
}

impl CustomizationDashboard {
    /// 원본 `CustomizationDashboard.create`: 인벤토리는 미리 읽어 넘긴다.
    pub fn new(
        inventory: CustomizationInventory,
        skills_enabled: bool,
        on_close: Box<dyn FnMut()>,
        on_action: Box<dyn FnMut(CustAction)>,
        on_request_render: Box<dyn FnMut()>,
    ) -> Self {
        let mut d = Self {
            scope: Scope::Project,
            section: Surface::Skills,
            inventory,
            lists: HashMap::new(),
            status_message: None,
            confirm_remove: None,
            skills_enabled,
            wizard: None,
            wizard_footer: None,
            wizard_factory: None,
            on_close,
            on_action,
            on_request_render,
        };
        d.build_chrome();
        d
    }

    /// 원본 `#visibleRows`: 활성 스코프의 행만(스코프 전환은 실제 관리 경계).
    fn visible_rows(&self, surface: Surface) -> Vec<&InventoryRow> {
        self.inventory.rows.iter().filter(|r| r.surface == surface && r.scope == self.scope).collect()
    }

    /// 원본 `#buildChrome`: 스코프가 바뀌거나 인벤토리를 다시 읽으면 세 목록을 다시 만든다.
    fn build_chrome(&mut self) {
        self.lists.clear();
        for surface in SURFACES {
            let rows = self.visible_rows(surface);
            let items: Vec<SelectItem> = if rows.is_empty() {
                let t = theme();
                vec![SelectItem {
                    value: format!("{}:empty", surface.key()),
                    label: t.fg(ThemeColor::Muted, &format!("(no {} at {})", surface.label().to_lowercase(), self.scope.label())),
                    description: Some(t.fg(ThemeColor::Muted, "switch scope with s, or import with i")),
                    disabled: true,
                    ..Default::default()
                }]
            } else {
                rows.iter().map(|r| row_to_select_item(r)).collect()
            };
            let max_visible = items.len().clamp(1, 8);
            let list = SelectList::new(items, max_visible, Rc::new(get_select_list_theme), SelectListLayout::default());
            self.lists.insert(surface, list);
        }
    }

    /// 원본 `#refreshChrome`의 제목·스코프 줄·탭 줄.
    fn chrome_lines(&self) -> Vec<String> {
        let t = theme();
        let title = t.bold(&t.fg(ThemeColor::Accent, "/extensions")) + &t.fg(ThemeColor::Muted, " — Configure skills, hooks, and MCPs.");
        let other = match self.scope {
            Scope::Project => Scope::Global,
            Scope::Global => Scope::Project,
        };
        let scope_line = format!(
            "{} {}  {}",
            t.fg(ThemeColor::Muted, "scope:"),
            t.bold(self.scope.label()),
            t.fg(ThemeColor::Muted, &format!("(s: switch to {} — lists and actions follow the scope)", other.label()))
        );
        let tabs = SURFACES
            .iter()
            .map(|s| {
                if *s == self.section {
                    t.bold(&t.fg(ThemeColor::Accent, &format!("[{}]", s.label())))
                } else {
                    format!(" {} ", s.label())
                }
            })
            .collect::<Vec<_>>()
            .join(&t.fg(ThemeColor::Muted, "│"));
        vec![title, scope_line, tabs]
    }

    /// 원본 `#refreshChrome`의 발바닥 줄.
    fn footer_line(&self) -> String {
        let t = theme();
        let mut s = "↑/↓ navigate · ←/→ section · s scope · e enable/disable · x remove · i import · esc close".to_string();
        let warnings = self.inventory.warnings.len();
        if warnings > 0 {
            s.push_str(&format!(" · {}", t.fg(ThemeColor::Warning, &format!("{warnings} diagnostic{}", if warnings == 1 { "" } else { "s" }))));
        }
        if let Some(row) = &self.confirm_remove {
            s.push_str(&format!(" · {}", t.fg(ThemeColor::Warning, &format!("remove {}? y/n", safe(&row.display_name)))));
        }
        if let Some(msg) = &self.status_message {
            s.push_str(&format!(" · {}", t.fg(ThemeColor::Accent, &safe(msg))));
        }
        t.fg(ThemeColor::Muted, &s)
    }

    /// 원본 `#selectedRow`: 활성 섹션·스코프에서 선택된 행.
    pub fn selected_row(&self) -> Option<InventoryRow> {
        let selected = self.lists.get(&self.section)?.selected_item()?;
        self.visible_rows(self.section).into_iter().find(|r| r.id == selected.value).cloned()
    }

    /// 원본 `#applyMutation`: 결과 문구를 발바닥에 두고 인벤토리를 다시 받아 크롬을 다시 만든다.
    pub fn apply_mutation(&mut self, inventory: CustomizationInventory, result: Result<(), String>) {
        self.status_message = Some(match result {
            Ok(()) => "done — reloaded inventory".to_string(),
            Err(reason) => reason,
        });
        self.inventory = inventory;
        self.build_chrome();
        (self.on_request_render)();
    }

    /// 원본 `#openImportWizard`: 목록 자리에 마법사를 둔다. 발바닥 줄은 원본처럼 다시 그리지 않는다.
    fn open_import_wizard(&mut self) {
        let scope = self.scope;
        let Some(factory) = self.wizard_factory.as_mut() else { return };
        let wizard = factory(scope);
        self.wizard_footer = Some(self.footer_line());
        self.wizard = Some(wizard);
        self.status_message = None;
        (self.on_request_render)();
    }

    /// 원본 `wizard.onClose`: 적용됐으면 앱에 다시 읽기를 맡기고, 아니면 크롬만 다시 그린다.
    fn close_import_wizard(&mut self, applied: bool) {
        self.wizard = None;
        self.wizard_footer = None;
        if applied {
            (self.on_action)(CustAction::ImportApplied);
        }
        (self.on_request_render)();
    }

    /// 가져오기 뒤 다시 읽은 인벤토리(원본 `#reload` + `#buildChrome`, 문구 "import applied — reloaded inventory").
    pub fn import_applied(&mut self, inventory: CustomizationInventory) {
        self.status_message = Some("import applied — reloaded inventory".to_string());
        self.inventory = inventory;
        self.build_chrome();
        (self.on_request_render)();
    }

    /// 원본 `#flashStatus`: 변경 없이 문구만.
    fn flash(&mut self, message: &str) {
        self.status_message = Some(message.to_string());
        (self.on_request_render)();
    }

    /// 원본 `#guardScope`: 활성 스코프의 행만 변경할 수 있다.
    fn guard_scope(&mut self, row: &InventoryRow) -> bool {
        if row.scope != self.scope {
            self.flash(&format!("refusing to mutate a {} entry while viewing {}", row.scope.label(), self.scope.label()));
            return false;
        }
        true
    }

    /// 원본 `#toggleSelected`.
    fn toggle_selected(&mut self) {
        let Some(row) = self.selected_row() else { return };
        if !self.guard_scope(&row) {
            return;
        }
        if row.status == Status::StoredOnly {
            self.flash("project hooks are stored-only; import into Global .gjc or configure an explicit hook path to load them");
            return;
        }
        if matches!(row.status, Status::Invalid | Status::Shadowed | Status::Quarantined) {
            self.flash(&format!("cannot toggle a {} entry; resolve its diagnostics first", row.status.as_str()));
            return;
        }
        let enable = row.status == Status::Disabled;
        match row.surface {
            Surface::Skills => {
                if enable && !self.skills_enabled {
                    self.flash("native skills are disabled globally; enable skills.enabled in /settings first");
                    return;
                }
                (self.on_action)(CustAction::Toggle(row.id));
            }
            Surface::Mcps => (self.on_action)(CustAction::Toggle(row.id)),
            Surface::Hooks => self.flash("hook enable/disable is not part of the canonical hook contract; remove instead"),
        }
    }

    /// 원본 `#beginRemove`.
    fn begin_remove(&mut self) {
        let Some(row) = self.selected_row() else { return };
        if !self.guard_scope(&row) {
            return;
        }
        self.confirm_remove = Some(row);
        (self.on_request_render)();
    }

    /// 원본 `#switchSection`·`#cycleSection`: 목록은 그대로 두고 보이는 목록만 바꾼다.
    fn cycle_section(&mut self, direction: i64) {
        let index = SURFACES.iter().position(|s| *s == self.section).unwrap_or(0) as i64;
        let n = SURFACES.len() as i64;
        self.section = SURFACES[((index + direction + n) % n) as usize];
        (self.on_request_render)();
    }

    /// 원본 `#switchScope`: 스코프가 바뀌면 보이는 행이 달라지므로 목록을 다시 만든다.
    fn switch_scope(&mut self) {
        self.scope = match self.scope {
            Scope::Project => Scope::Global,
            Scope::Global => Scope::Project,
        };
        self.build_chrome();
        (self.on_request_render)();
    }
}

impl Component for CustomizationDashboard {
    fn render(&mut self, width: usize) -> Vec<String> {
        if width < 24 {
            return vec![truncate_to_width(&theme().fg(ThemeColor::Muted, "/extensions: terminal too narrow"), width, Ellipsis::Omit, false)];
        }
        let mut out = vec![border_line(width)];
        for line in self.chrome_lines() {
            out.extend(wrap(&line, width));
        }
        out.push(border_line(width));
        if let Some(wizard) = self.wizard.as_mut() {
            out.extend(wizard.render(width));
        } else if let Some(list) = self.lists.get_mut(&self.section) {
            out.extend(list.render(width));
        }
        out.push(border_line(width));
        let footer = self.wizard_footer.clone().unwrap_or_else(|| self.footer_line());
        out.extend(wrap(&footer, width));
        out.push(border_line(width));
        out
    }

    fn handle_input(&mut self, data: &str) -> bool {
        if let Some(wizard) = self.wizard.as_mut() {
            wizard.handle_input(data);
            match wizard.take_closed() {
                Some(applied) => self.close_import_wizard(applied),
                None => (self.on_request_render)(),
            }
            return true;
        }
        if let Some(_row) = self.confirm_remove.clone() {
            if data == "y" {
                let row = self.confirm_remove.take().expect("확인 행");
                (self.on_action)(CustAction::Remove(row.id));
            } else {
                self.confirm_remove = None;
                self.flash("remove cancelled");
            }
            return true;
        }
        if matches_app_interrupt(data) {
            (self.on_close)();
            return true;
        }
        // 원본은 목록의 `onCancel`(`tui.select.cancel`: Esc·Ctrl+C)이 `onClose`를 부른다.
        if matches_select_cancel(data) {
            (self.on_close)();
            return true;
        }
        if matches_key(data, "left") {
            self.cycle_section(-1);
            return true;
        }
        if matches_key(data, "right") {
            self.cycle_section(1);
            return true;
        }
        match data {
            "s" => {
                self.switch_scope();
                return true;
            }
            "e" => {
                self.toggle_selected();
                return true;
            }
            "x" => {
                self.begin_remove();
                return true;
            }
            "i" => {
                self.open_import_wizard();
                return true;
            }
            "q" => {
                (self.on_close)();
                return true;
            }
            _ => {}
        }
        if let Some(list) = self.lists.get_mut(&self.section)
            && list.handle_input(data) {
                (self.on_request_render)();
            }
        true
    }

    fn name(&self) -> &'static str {
        "CustomizationDashboard"
    }

    fn is_focusable(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_core::sanitize::strip_ansi;
    use std::cell::RefCell;

    fn theme_on() {
        crate::theme_state::configure("/nonexistent-themes", crate::theme_state::ThemeEnv { get: std::rc::Rc::new(|_| None), is_macos: false });
        crate::theme_state::init_theme(false, None, Some(false), Some("red-claw"), Some("blue-crab"), false);
    }

    fn row(id: &str, surface: Surface, scope: Scope, status: Status) -> InventoryRow {
        InventoryRow {
            id: format!("{}:{}:{}", surface.key(), scope.key(), id),
            surface,
            name: id.to_string(),
            display_name: id.to_string(),
            status,
            provenance: "project .gjc/skills".to_string(),
            path: format!("/x/{id}"),
            scope,
            description: Some(format!("{id} desc")),
            diagnostics: Vec::new(),
        }
    }

    fn dash(rows: Vec<InventoryRow>) -> CustomizationDashboard {
        theme_on();
        CustomizationDashboard::new(
            CustomizationInventory { rows, warnings: Vec::new() },
            true,
            Box::new(|| {}),
            Box::new(|_| {}),
            Box::new(|| {}),
        )
    }

    fn lines(d: &mut CustomizationDashboard, width: usize) -> Vec<String> {
        d.render(width).iter().map(|l| strip_ansi(l).trim_end().to_string()).collect()
    }

    #[test]
    fn 크롬_모양은_원본과_같다() {
        let mut d = dash(vec![row("alpha-skill", Surface::Skills, Scope::Project, Status::Enabled), row("beta-skill", Surface::Skills, Scope::Project, Status::Disabled)]);
        let l = lines(&mut d, 110);
        assert_eq!(l[1], "/extensions — Configure skills, hooks, and MCPs.");
        assert_eq!(l[2], "scope: Project .gjc  (s: switch to Global .gjc — lists and actions follow the scope)");
        assert_eq!(l[3], "[Skills]│ Hooks │ MCPs");
        assert_eq!(l[5], "❯ alpha-skill                     enabled · project .gjc/skills — alpha-skill desc");
        assert_eq!(l[6], "  beta-skill                      disabled · project .gjc/skills — beta-skill desc");
        assert_eq!(l[8], "↑/↓ navigate · ←/→ section · s scope · e enable/disable · x remove · i import · esc close");
    }

    #[test]
    fn 좌우로_섹션을_돌고_s로_스코프를_바꾼다() {
        let mut d = dash(vec![
            row("alpha-skill", Surface::Skills, Scope::Project, Status::Enabled),
            row("pre/run.sh", Surface::Hooks, Scope::Project, Status::StoredOnly),
            row("gamma-skill", Surface::Skills, Scope::Global, Status::Enabled),
        ]);
        d.handle_input("\x1b[C");
        let l = lines(&mut d, 110);
        assert_eq!(l[3], " Skills │[Hooks]│ MCPs");
        assert!(l[5].contains("pre/run.sh"));
        d.handle_input("s");
        let l = lines(&mut d, 110);
        assert_eq!(l[3], " Skills │[Hooks]│ MCPs");
        assert!(l[5].starts_with("  (no hooks at Global .gjc)") && l[5].contains("switch scope with s, or import with i"));
        d.handle_input("\x1b[D");
        let l = lines(&mut d, 110);
        assert_eq!(l[3], "[Skills]│ Hooks │ MCPs");
        assert!(l[5].contains("gamma-skill"));
    }

    #[test]
    fn 토글과_삭제는_행동으로만_알린다() {
        let actions = Rc::new(RefCell::new(Vec::new()));
        let a = actions.clone();
        theme_on();
        let mut d = CustomizationDashboard::new(
            CustomizationInventory { rows: vec![row("pre/run.sh", Surface::Hooks, Scope::Project, Status::StoredOnly), row("server-one", Surface::Mcps, Scope::Project, Status::Enabled)], warnings: Vec::new() },
            true,
            Box::new(|| {}),
            Box::new(move |act| a.borrow_mut().push(act)),
            Box::new(|| {}),
        );
        // 스킬 탭은 비어 있다: 토글할 행이 없다.
        d.handle_input("e");
        assert!(actions.borrow().is_empty());
        // Hooks 탭의 stored-only 행은 저장 전용 문구를 띄운다.
        d.handle_input("\x1b[C");
        d.handle_input("e");
        assert!(strip_ansi(&d.render(110).join("\n")).contains("stored-only"));
        // MCPs 탭은 토글 행동을 낸다.
        d.handle_input("\x1b[C");
        d.handle_input("e");
        assert!(matches!(actions.borrow()[..], [CustAction::Toggle(ref id)] if id == "mcps:project:server-one"));
        // x + y 확인 삭제 행동.
        d.handle_input("x");
        assert!(strip_ansi(&d.render(110).join(" ")).contains("remove server-one? y/n"));
        d.handle_input("y");
        assert!(matches!(actions.borrow()[..], [.., CustAction::Remove(ref id)] if id == "mcps:project:server-one"));
    }

    #[test]
    fn 삭제_확인은_y가_아니면_취소된다() {
        let mut d = dash(vec![row("alpha-skill", Surface::Skills, Scope::Project, Status::Enabled)]);
        d.handle_input("x");
        d.handle_input("n");
        assert!(strip_ansi(&d.render(110).join("\n")).contains("remove cancelled"));
    }
}

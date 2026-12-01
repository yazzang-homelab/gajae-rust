//! `/extensions` 안의 가져오기 마법사(원본 `modes/components/customization/import-wizard.ts`, 이슈 #4291).
//!
//! 단계: 출처 제품 → 출처 범위 → 표면 → 충돌 정책 → 정규화 미리보기(쪽 넘김) → 적용 결과.
//! 미리보기를 읽고 적용하는 일은 앱이 넘긴 `build`·`apply`가 한다(원본 `customization/import.ts`, 앱 쪽
//! `customization_import.rs`). 미리보기 DTO에는 비밀 값이 없고, `applied`는 거래가 성공했을 때만 참이다.
//! 원본의 "Reading source configuration…"·"Applying import…" 중간 화면은 읽기·쓰기가 동기라 보이지 않는다.

use std::cell::RefCell;
use std::rc::Rc;

use gjc_core::sanitize::sanitize_text;
use gjc_tui::component::Component;
use gjc_tui::components::select_list::{SelectItem, SelectList, SelectListLayout};
use gjc_tui::key_input::matches_key;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{replace_tabs, truncate_to_width};

use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;
use crate::theme_tui::get_select_list_theme;

use super::customization_dashboard::{border_line, wrap, Scope, Surface};
use super::keybinding_matchers::{matches_app_interrupt, matches_select_cancel};

/// 원본 `ImportProduct`(`IMPORT_PRODUCTS` 순서).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ImportProduct {
    ClaudeCode,
    Codex,
}

impl ImportProduct {
    pub fn key(self) -> &'static str {
        match self {
            ImportProduct::ClaudeCode => "claude-code",
            ImportProduct::Codex => "codex",
        }
    }
    /// 원본 `productLabel`.
    pub fn label(self) -> &'static str {
        match self {
            ImportProduct::ClaudeCode => "Claude Code",
            ImportProduct::Codex => "Codex",
        }
    }
}

/// 원본 `ImportSourceScope`(`IMPORT_SOURCE_SCOPES` 순서).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SourceScope {
    Project,
    User,
}

impl SourceScope {
    pub fn key(self) -> &'static str {
        match self {
            SourceScope::Project => "project",
            SourceScope::User => "user",
        }
    }
    /// 원본 `sourceScopeLabel`.
    pub fn label(self) -> &'static str {
        match self {
            SourceScope::Project => "Project-local",
            SourceScope::User => "User-global",
        }
    }
}

/// 원본 `ImportCollisionPolicy`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CollisionPolicy {
    Skip,
    Rename,
    Overwrite,
}

impl CollisionPolicy {
    pub fn key(self) -> &'static str {
        match self {
            CollisionPolicy::Skip => "skip",
            CollisionPolicy::Rename => "rename",
            CollisionPolicy::Overwrite => "overwrite",
        }
    }
}

/// 원본 `ImportEntryStatus`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EntryStatus {
    Add,
    Conflict,
    Unsupported,
    Redacted,
    Overwrite,
}

/// 원본 `ImportPreviewEntry`.
#[derive(Clone, Debug)]
pub struct PreviewEntry {
    pub surface: Surface,
    pub source_name: String,
    pub destination_name: String,
    pub status: EntryStatus,
    pub source_category: String,
    pub description: String,
    pub reason: Option<String>,
}

/// 원본 `ImportPreview`.
#[derive(Clone, Debug)]
pub struct ImportPreview {
    pub product: ImportProduct,
    pub source_scope: SourceScope,
    pub destination_scope: Scope,
    pub surfaces: Vec<Surface>,
    pub entries: Vec<PreviewEntry>,
    pub warnings: Vec<String>,
}

/// 원본 `ImportOutcome`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
    Imported,
    Skipped,
    Renamed,
    Overwritten,
    Failed,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Imported => "imported",
            Outcome::Skipped => "skipped",
            Outcome::Renamed => "renamed",
            Outcome::Overwritten => "overwritten",
            Outcome::Failed => "failed",
        }
    }
}

/// 원본 `ImportResultEntry`.
#[derive(Clone, Debug)]
pub struct ResultEntry {
    pub surface: Surface,
    pub source_name: String,
    pub destination_name: String,
    pub outcome: Outcome,
    pub reason: Option<String>,
}

/// 원본 `ImportResult`.
#[derive(Clone, Debug)]
pub struct ImportResult {
    pub entries: Vec<ResultEntry>,
    pub ok: bool,
}

/// 원본 `BuildImportPreviewOptions`에서 `cwd`·`homeDir`를 뺀 선택값(그 둘은 앱이 안다).
#[derive(Clone, Debug)]
pub struct PreviewOptions {
    pub product: ImportProduct,
    pub source_scope: SourceScope,
    pub destination_scope: Scope,
    pub surfaces: Vec<Surface>,
    pub collision_policy: CollisionPolicy,
}

/// 미리보기를 만든다(원본 `buildImportPreview`). 적용용 계획은 앱이 보관한다.
pub type BuildPreview = Box<dyn FnMut(&PreviewOptions) -> ImportPreview>;
/// 마지막으로 만든 미리보기의 계획을 적용한다(원본 `applyImport`). `Err`는 던져진 예외 문구.
pub type ApplyImport = Box<dyn FnMut() -> Result<ImportResult, String>>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Step {
    Product,
    SourceScope,
    Surfaces,
    Collision,
    Preview,
    Result,
}

/// 원본 `SURFACE_CHOICES`.
const SURFACE_CHOICES: [(&str, &str, &[Surface]); 4] = [
    ("all", "Skills + Hooks + MCPs", &[Surface::Skills, Surface::Hooks, Surface::Mcps]),
    ("skills", "Skills only", &[Surface::Skills]),
    ("hooks", "Hooks only", &[Surface::Hooks]),
    ("mcps", "MCPs only", &[Surface::Mcps]),
];

/// 원본 `COLLISION_CHOICES`.
const COLLISION_CHOICES: [(CollisionPolicy, &str); 3] = [
    (CollisionPolicy::Skip, "keep existing .gjc entries; conflicting sources are skipped"),
    (CollisionPolicy::Rename, "conflicting sources import under an -imported suffix"),
    (CollisionPolicy::Overwrite, "replace existing .gjc entries (explicit, never silent)"),
];

const PREVIEW_PAGE_SIZE: usize = 8;

/// `safe(text)`: `replaceTabs(sanitizeText(text))`.
fn safe(text: &str) -> String {
    replace_tabs(&sanitize_text(text))
}

enum ListEvent {
    Select(String),
    Cancel,
}

/// 원본 `ImportWizard`.
pub struct ImportWizard {
    destination_scope: Scope,
    step: Step,
    product: ImportProduct,
    source_scope: SourceScope,
    surfaces: Vec<Surface>,
    collision_policy: CollisionPolicy,
    preview: Option<ImportPreview>,
    result: Option<ImportResult>,
    applied: bool,
    preview_page: usize,
    header: String,
    list: Option<SelectList>,
    list_event: Rc<RefCell<Option<ListEvent>>>,
    body: String,
    footer: String,
    /// 닫혔으면 `Some(applied)`(원본 `onClose(applied)`). 대시보드가 입력 뒤에 거둔다.
    closed: Option<bool>,
    build: BuildPreview,
    apply: ApplyImport,
}

impl ImportWizard {
    pub fn new(destination_scope: Scope, build: BuildPreview, apply: ApplyImport) -> Self {
        let mut w = Self {
            destination_scope,
            step: Step::Product,
            product: ImportProduct::ClaudeCode,
            source_scope: SourceScope::Project,
            surfaces: vec![Surface::Skills, Surface::Hooks, Surface::Mcps],
            collision_policy: CollisionPolicy::Skip,
            preview: None,
            result: None,
            applied: false,
            preview_page: 0,
            header: String::new(),
            list: None,
            list_event: Rc::new(RefCell::new(None)),
            body: String::new(),
            footer: String::new(),
            closed: None,
            build,
            apply,
        };
        w.render_step();
        w
    }

    pub fn step(&self) -> Step {
        self.step
    }

    pub fn preview(&self) -> Option<&ImportPreview> {
        self.preview.as_ref()
    }

    pub fn result(&self) -> Option<&ImportResult> {
        self.result.as_ref()
    }

    /// 닫혔으면 `Some(applied)`를 한 번 돌려준다.
    pub fn take_closed(&mut self) -> Option<bool> {
        self.closed.take()
    }

    fn close(&mut self) {
        self.closed = Some(self.applied);
    }

    /// 원본 `#setSelectStep`.
    fn set_select_step(&mut self, title: &str, items: Vec<SelectItem>) {
        let t = theme();
        let max_visible = items.len().min(8);
        let mut list = SelectList::new(items, max_visible, Rc::new(get_select_list_theme), SelectListLayout::default());
        let (on_select, on_cancel) = (self.list_event.clone(), self.list_event.clone());
        list.on_select = Some(Box::new(move |item: &SelectItem| *on_select.borrow_mut() = Some(ListEvent::Select(item.value.clone()))));
        list.on_cancel = Some(Box::new(move || *on_cancel.borrow_mut() = Some(ListEvent::Cancel)));
        self.list = Some(list);
        self.header = t.bold(&t.fg(ThemeColor::Accent, title));
        self.body = String::new();
        self.footer = t.fg(ThemeColor::Muted, "↑/↓ navigate · enter select · esc cancel");
    }

    /// 원본 `#renderStep`.
    fn render_step(&mut self) {
        let item = |value: &str, label: &str, description: Option<&str>| SelectItem {
            value: value.to_string(),
            label: label.to_string(),
            description: description.map(str::to_string),
            ..Default::default()
        };
        match self.step {
            Step::Product => {
                let title = format!("Import into {} — choose source product", self.destination_scope.label());
                let items = [ImportProduct::ClaudeCode, ImportProduct::Codex].iter().map(|p| item(p.key(), p.label(), None)).collect();
                self.set_select_step(&title, items);
            }
            Step::SourceScope => {
                let title = format!("Import from {} — choose source scope", self.product.label());
                let items = [SourceScope::Project, SourceScope::User]
                    .iter()
                    .map(|s| {
                        let description = match s {
                            SourceScope::User => "explicit selection required; nothing is scanned or injected automatically",
                            SourceScope::Project => "current trusted project convention roots only",
                        };
                        item(s.key(), s.label(), Some(description))
                    })
                    .collect();
                self.set_select_step(&title, items);
            }
            Step::Surfaces => {
                let items = SURFACE_CHOICES.iter().map(|(value, label, _)| item(value, label, None)).collect();
                self.set_select_step("Choose surfaces to import", items);
            }
            Step::Collision => {
                let items = COLLISION_CHOICES.iter().map(|(p, hint)| item(p.key(), p.key(), Some(hint))).collect();
                self.set_select_step("Collision policy for existing .gjc entries", items);
            }
            Step::Preview | Step::Result => {}
        }
    }

    fn on_list_select(&mut self, value: &str) {
        match self.step {
            Step::Product => {
                self.product = if value == "codex" { ImportProduct::Codex } else { ImportProduct::ClaudeCode };
                self.step = Step::SourceScope;
                self.render_step();
            }
            Step::SourceScope => {
                self.source_scope = if value == "user" { SourceScope::User } else { SourceScope::Project };
                self.step = Step::Surfaces;
                self.render_step();
            }
            Step::Surfaces => {
                if let Some((_, _, surfaces)) = SURFACE_CHOICES.iter().find(|(v, _, _)| *v == value) {
                    self.surfaces = surfaces.to_vec();
                }
                self.step = Step::Collision;
                self.render_step();
            }
            Step::Collision => {
                self.collision_policy = COLLISION_CHOICES.iter().find(|(p, _)| p.key() == value).map_or(self.collision_policy, |(p, _)| *p);
                self.build_preview();
            }
            Step::Preview | Step::Result => {}
        }
    }

    /// 원본 `#buildPreview`.
    fn build_preview(&mut self) {
        self.list = None;
        let options = PreviewOptions {
            product: self.product,
            source_scope: self.source_scope,
            destination_scope: self.destination_scope,
            surfaces: self.surfaces.clone(),
            collision_policy: self.collision_policy,
        };
        self.preview = Some((self.build)(&options));
        self.preview_page = 0;
        self.step = Step::Preview;
        self.render_preview();
    }

    fn preview_page_count(&self) -> usize {
        let total = self.preview.as_ref().map_or(0, |p| p.entries.len());
        total.div_ceil(PREVIEW_PAGE_SIZE).max(1)
    }

    /// 원본 `#renderPreview`.
    fn render_preview(&mut self) {
        let Some(preview) = &self.preview else { return };
        let t = theme();
        let writable = preview.entries.iter().filter(|e| matches!(e.status, EntryStatus::Add | EntryStatus::Overwrite | EntryStatus::Redacted)).count();
        let skipped = preview.entries.iter().filter(|e| matches!(e.status, EntryStatus::Conflict | EntryStatus::Unsupported)).count();
        let page_count = self.preview_page_count();
        let page = self.preview_page.min(page_count - 1);
        let start = (page * PREVIEW_PAGE_SIZE).min(preview.entries.len());
        let end = ((page + 1) * PREVIEW_PAGE_SIZE).min(preview.entries.len());

        let mut lines = vec![
            format!(
                "{} {} {} → {} · policy: {}",
                t.bold("Preview:"),
                preview.product.label(),
                preview.source_scope.label(),
                preview.destination_scope.label(),
                self.collision_policy.key()
            ),
            String::new(),
        ];
        if preview.entries.is_empty() {
            lines.push(t.fg(ThemeColor::Muted, "(nothing found to import at the selected source)"));
        }
        for entry in &preview.entries[start..end] {
            let mark = match entry.status {
                EntryStatus::Add => t.fg(ThemeColor::Success, "+"),
                EntryStatus::Overwrite => t.fg(ThemeColor::Warning, "!"),
                EntryStatus::Redacted => t.fg(ThemeColor::Accent, "+"),
                EntryStatus::Conflict | EntryStatus::Unsupported => t.fg(ThemeColor::Muted, "-"),
            };
            let name = if entry.destination_name == entry.source_name {
                entry.source_name.clone()
            } else {
                format!("{} → {}", entry.source_name, entry.destination_name)
            };
            let reason = entry.reason.as_ref().map_or(String::new(), |r| t.fg(ThemeColor::Muted, &format!(" — {}", safe(r))));
            lines.push(format!(" {mark} {}: {}{reason}", entry.surface.label(), safe(&name)));
        }
        for warning in preview.warnings.iter().take(3) {
            lines.push(t.fg(ThemeColor::Warning, &format!(" ⚠ {}", safe(warning))));
        }
        if preview.warnings.len() > 3 {
            lines.push(t.fg(ThemeColor::Muted, &format!(" … {} more diagnostics", preview.warnings.len() - 3)));
        }
        self.header = t.bold(&t.fg(ThemeColor::Accent, "Confirm import"));
        self.body = lines.join("\n");
        let paging = if page_count > 1 { format!("←/→ page {}/{page_count} · ", page + 1) } else { String::new() };
        self.footer = t.fg(
            ThemeColor::Muted,
            &format!("{paging}enter: apply {writable} entr{} ({skipped} skipped) · esc: cancel (no writes)", if writable == 1 { "y" } else { "ies" }),
        );
    }

    /// 원본 `#apply`.
    fn apply(&mut self) {
        if self.preview.is_none() {
            return;
        }
        let result = (self.apply)().unwrap_or_else(|reason| ImportResult {
            entries: vec![ResultEntry {
                surface: Surface::Skills,
                source_name: String::new(),
                destination_name: String::new(),
                outcome: Outcome::Failed,
                reason: Some(reason),
            }],
            ok: false,
        });
        self.applied = result.ok;
        self.step = Step::Result;
        let t = theme();
        // 원본 `Map` 삽입 순서(처음 나온 결과 순).
        let mut counts: Vec<(Outcome, usize)> = Vec::new();
        for entry in &result.entries {
            match counts.iter_mut().find(|(o, _)| *o == entry.outcome) {
                Some((_, n)) => *n += 1,
                None => counts.push((entry.outcome, 1)),
            }
        }
        let summary = counts.iter().map(|(o, n)| format!("{n} {}", o.as_str())).collect::<Vec<_>>().join(", ");
        let stored_only_project_hooks = result.ok
            && self.preview.as_ref().is_some_and(|p| p.destination_scope == Scope::Project)
            && result
                .entries
                .iter()
                .any(|e| e.surface == Surface::Hooks && matches!(e.outcome, Outcome::Imported | Outcome::Renamed | Outcome::Overwritten));
        self.header = if result.ok {
            t.bold(&t.fg(ThemeColor::Success, "Import complete"))
        } else {
            t.bold(&t.fg(ThemeColor::Error, "Import failed — rolled back, no partial import"))
        };
        let mut lines = vec![summary, String::new()];
        for e in result.entries.iter().filter(|e| e.outcome == Outcome::Failed).take(5) {
            lines.push(t.fg(
                ThemeColor::Error,
                &format!(" ✗ {}: {} — {}", e.surface.key(), safe(&e.source_name), safe(e.reason.as_deref().unwrap_or(""))),
            ));
        }
        if result.ok {
            if stored_only_project_hooks {
                lines.push(t.fg(ThemeColor::Warning, "Project-scope hooks are stored-only; ordinary sessions do not load repository hook modules."));
                lines.push(t.fg(ThemeColor::Muted, "Import hooks into Global .gjc or configure an explicit hook path to activate them."));
                lines.push(t.fg(ThemeColor::Muted, "Other imported entries take effect after the documented reload/new-session boundary."));
            } else {
                lines.push(t.fg(ThemeColor::Muted, "Imported entries take effect after the documented reload/new-session boundary."));
            }
        }
        self.body = lines.join("\n");
        self.footer = t.fg(ThemeColor::Muted, "enter/esc: close");
        self.result = Some(result);
    }

    /// 원본 `handleInput`.
    pub fn handle_input(&mut self, data: &str) {
        if matches_app_interrupt(data) {
            self.close();
            return;
        }
        match self.step {
            Step::Preview => {
                if matches_key(data, "left") || matches_key(data, "right") {
                    let page_count = self.preview_page_count();
                    self.preview_page = if matches_key(data, "right") { (self.preview_page + 1) % page_count } else { (self.preview_page + page_count - 1) % page_count };
                    self.render_preview();
                } else if data == "\r" || data == "\n" {
                    self.apply();
                }
                return;
            }
            Step::Result => {
                self.close();
                return;
            }
            _ => {}
        }
        let Some(list) = self.list.as_mut() else { return };
        // 원본 SelectList는 `tui.select.cancel`(Esc·Ctrl+C)에서 `onCancel`을 부른다.
        if matches_select_cancel(data) {
            self.close();
            return;
        }
        list.handle_input(data);
        let event = self.list_event.borrow_mut().take();
        match event {
            Some(ListEvent::Select(value)) => self.on_list_select(&value),
            Some(ListEvent::Cancel) => self.close(),
            None => {}
        }
    }

    pub fn render(&mut self, width: usize) -> Vec<String> {
        if width < 24 {
            return vec![truncate_to_width(&theme().fg(ThemeColor::Muted, "import: terminal too narrow"), width, Ellipsis::Omit, false)];
        }
        let mut out = vec![border_line(width)];
        out.extend(wrap(&self.header, width));
        out.push(border_line(width));
        if let Some(list) = self.list.as_mut() {
            out.extend(list.render(width));
        }
        out.extend(wrap(&self.body, width));
        out.push(border_line(width));
        out.extend(wrap(&self.footer, width));
        out.push(border_line(width));
        out
    }
}

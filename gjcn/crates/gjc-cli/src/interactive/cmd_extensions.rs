//! `/extensions`(원본 `slash-commands/builtin-registry.ts`의 `showCustomizationDashboard` + `customization/` 모듈).
//!
//! 인벤토리·변경은 원본 `customization/{inventory,mutations,types}.ts`를 따른다: 스킬은 `gjc-tools`의
//! `list_native_skills_for_management`(원본 `extensibility/skill-management.ts`), 훅은 `<root>/hooks/<pre|post>/`
//! 정식 배치, MCP는 `subcmd::mcp_store`(원본 `runtime-mcp/config-writer.ts`)의 정규 파일로 모은다.
//! `disabledExtensions`는 `settings.set`과 같이 전역 `config.yml`에 쓴다(`settings_write::set_global`).
//!
//! `i` 가져오기 마법사의 읽기·쓰기는 `crate::customization_import`(원본 `customization/import.ts`)가 한다.
//!
//! 이식하지 않은 것: 사용자 스킬 심볼릭 링크 밖 스캔을 이미 정책으로 켜 둔 실행(기본 true).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gjc_session::settings::Settings;
use gjc_tools::skill::discovery::{self, Level, ManagedDisabled, SkillPolicy};
use gjc_tools::skill::frontmatter::parse_frontmatter;
use gjc_tui::component::ComponentRef;
use gjc_ui::components::customization_dashboard::{CustAction, CustomizationDashboard, CustomizationInventory, InventoryRow, Scope, Status, Surface};
use gjc_ui::components::import_wizard::ImportWizard;
use serde_json::{json, Value};
use std::cell::RefCell;

use super::driver::App;
use super::selector::SelectorEvent;
use crate::subcmd::mcp_store;

/// 원본 `resolveScopePaths`: 프로젝트 `<cwd>/.gjc`, 전역 `<agentDir>`.
fn scope_paths(scope: Scope, cwd: &Path, agent_dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let root = match scope {
        Scope::Project => gjc_session::Paths::project_agent_dir(cwd),
        Scope::Global => agent_dir.to_path_buf(),
    };
    (root.join("mcp.json"), root.join("skills"), root.join("hooks"))
}

fn scope_label(scope: Scope) -> &'static str {
    scope.label()
}

fn row_id(surface: Surface, scope: Scope, path: &str) -> String {
    format!("{}:{}:{}", surface.key(), scope.key(), path)
}

/// 원본 `importedProductLabel`.
fn imported_label(marker: &str) -> &str {
    match marker {
        "claude-code" => "Claude Code",
        "codex" => "Codex",
        other => other,
    }
}

/// Node `path.resolve`(어휘 정규화, 링크는 풀지 않는다).
fn resolve(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(p) };
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn skill_policy(settings: &Settings) -> SkillPolicy {
    SkillPolicy::from_settings(settings.raw(), settings.global_layer())
}

fn disabled_extensions(settings: &Settings) -> Vec<String> {
    settings
        .get("disabledExtensions")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

/// 원본 `loadSkillRows` + 보조 `invalid` 통과.
fn skill_rows(cwd: &Path, paths: &gjc_session::Paths, policy: &SkillPolicy) -> Result<Vec<InventoryRow>, String> {
    let mut rows = Vec::new();
    let records = discovery::list_native_skills_for_management(cwd, paths.home(), paths.config_dir_name(), paths.agent_dir(), policy)?;
    let mut managed_paths: HashSet<PathBuf> = HashSet::new();
    for record in &records {
        managed_paths.insert(resolve(&record.path));
        let scope = if record.level == Level::Project { Scope::Project } else { Scope::Global };
        let mut diagnostics: Vec<String> = Vec::new();
        let status = if !policy.enabled {
            diagnostics.push("native skills are disabled globally (skills.enabled=false)".to_string());
            Status::Disabled
        } else if record.enabled {
            if record.imported_from.is_some() { Status::Imported } else { Status::Enabled }
        } else if record.disabled_reason == Some(ManagedDisabled::Protected) {
            diagnostics.push("bundled GJC workflow skill — protected name, always available".to_string());
            Status::Enabled
        } else {
            if let Some(reason) = record.disabled_reason {
                diagnostics.push(format!("disabled ({})", reason.as_str()));
            }
            Status::Disabled
        };
        let provenance = match &record.imported_from {
            Some(marker) => format!("{} · imported from {}", record.source, imported_label(marker)),
            None => record.source.clone(),
        };
        rows.push(InventoryRow {
            id: row_id(Surface::Skills, scope, &record.path.to_string_lossy()),
            surface: Surface::Skills,
            name: record.name.clone(),
            display_name: record.name.clone(),
            status,
            provenance,
            path: record.path.to_string_lossy().into_owned(),
            scope,
            description: (!record.description.is_empty()).then(|| record.description.clone()),
            diagnostics,
        });
    }

    // 보조 통과(원본 inventory.ts): 관리 적재기가 거른 `SKILL.md`(앞머리 없음/잘못됨)를 `invalid`로 올린다.
    for scope in [Scope::Project, Scope::Global] {
        let (_, skills_dir, _) = scope_paths(scope, cwd, paths.agent_dir());
        let mut names: Vec<String> = match std::fs::read_dir(&skills_dir) {
            Ok(rd) => rd.filter_map(|e| e.ok()).filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| !n.starts_with('.')).collect(),
            Err(_) => continue,
        };
        names.sort();
        for dir_name in names {
            let skill_path = skills_dir.join(&dir_name).join("SKILL.md");
            if managed_paths.contains(&resolve(&skill_path)) {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(&skill_path) else { continue };
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(&skill_path) else { continue };
            let parsed = parse_frontmatter(&content);
            let description = parsed.frontmatter.get("description").and_then(Value::as_str).map(str::trim).unwrap_or_default();
            if !description.is_empty() {
                continue; // 유효하지만 가려진 것 — 권위는 적재기에 있다.
            }
            rows.push(InventoryRow {
                id: row_id(Surface::Skills, scope, &skill_path.to_string_lossy()),
                surface: Surface::Skills,
                name: dir_name.clone(),
                display_name: dir_name,
                status: Status::Invalid,
                provenance: format!("{} skills", scope_label(scope)),
                path: skill_path.to_string_lossy().into_owned(),
                scope,
                description: None,
                diagnostics: vec!["invalid skill frontmatter: add a YAML frontmatter block with a non-empty description".to_string()],
            });
        }
    }
    Ok(rows)
}

/// 원본 `loadHookRows`: 프로젝트 훅은 세션이 읽지 않으므로 `stored-only`, 같은 키의 전역 훅은 `shadowed`.
fn hook_rows(cwd: &Path, paths: &gjc_session::Paths) -> Vec<InventoryRow> {
    let mut rows = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for scope in [Scope::Project, Scope::Global] {
        let (_, _, hooks_dir) = scope_paths(scope, cwd, paths.agent_dir());
        for phase in ["pre", "post"] {
            let phase_dir = hooks_dir.join(phase);
            let Ok(rd) = std::fs::read_dir(&phase_dir) else { continue };
            let mut entries: Vec<(String, PathBuf)> = rd
                .filter_map(|e| e.ok())
                .filter(|e| !e.file_name().to_string_lossy().starts_with('.') && e.file_type().is_ok_and(|t| t.is_file()))
                .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            for (name, hook_path) in entries {
                let base = name.rsplit_once('.').map(|(b, _)| b).unwrap_or(&name).to_string();
                let key = format!("{phase}:{base}:{name}");
                let stored_only = scope == Scope::Project;
                let shadowed = !stored_only && seen.contains(&key);
                if !stored_only {
                    seen.insert(key);
                }
                let (status, diagnostics) = if stored_only {
                    (Status::StoredOnly, vec!["project hooks are stored only; sessions do not load repository hook modules automatically".to_string()])
                } else if shadowed {
                    (Status::Shadowed, vec!["shadowed by the same hook at higher-precedence scope".to_string()])
                } else {
                    (Status::Enabled, Vec::new())
                };
                rows.push(InventoryRow {
                    id: row_id(Surface::Hooks, scope, &hook_path.to_string_lossy()),
                    surface: Surface::Hooks,
                    name: name.clone(),
                    display_name: format!("{phase}/{name}"),
                    status,
                    provenance: format!("{} hooks/{phase}", scope_label(scope)),
                    path: hook_path.to_string_lossy().into_owned(),
                    scope,
                    description: Some(format!("{phase}-tool hook for {base}")),
                    diagnostics,
                });
            }
        }
    }
    rows
}

/// 원본 `mcpCapability.validate`.
fn validate_mcp(name: &str, record: &Value) -> Option<String> {
    if name.is_empty() {
        return Some("Missing server name".to_string());
    }
    let has_command = record.get("command").is_some_and(|c| c.is_string() && !c.as_str().unwrap_or_default().is_empty());
    let has_url = record.get("url").is_some_and(|u| u.is_string() && !u.as_str().unwrap_or_default().is_empty());
    if !has_command && !has_url {
        return Some("Must have command or url".to_string());
    }
    let transport = record.get("transport").and_then(Value::as_str);
    if transport == Some("stdio") && !has_command {
        return Some("stdio transport requires command field".to_string());
    }
    if matches!(transport, Some("http") | Some("sse")) && !has_url {
        return Some("http/sse transport requires url field".to_string());
    }
    None
}

/// 원본 `mcpDescription`.
fn mcp_description(name: &str, record: &Value) -> String {
    if record.get("command").and_then(Value::as_str).is_some_and(|c| !c.is_empty()) {
        return format!("stdio MCP \"{name}\" (command redacted)");
    }
    let ty = record.get("type").and_then(Value::as_str).unwrap_or("http");
    format!("{ty} MCP \"{name}\" (endpoint redacted)")
}

/// 원본 `loadMcpRows`: 두 스코프의 정규 `mcp.json`을 읽는다(프로젝트가 먼저 — 같은 이름의 전역은 `shadowed`).
/// 범위·mcp.json 경로·읽은 설정(못 읽으면 None).
type ScopeConfig = (Scope, PathBuf, Option<serde_json::Map<String, Value>>);

fn mcp_rows(cwd: &Path, paths: &gjc_session::Paths, disabled: &[String], warnings: &mut Vec<String>) -> Vec<InventoryRow> {
    let mut rows = Vec::new();
    let disabled_extensions: HashSet<&str> = disabled.iter().filter_map(|id| id.strip_prefix("mcp:")).collect();
    let mut scope_configs: Vec<ScopeConfig> = Vec::new();
    for scope in [Scope::Project, Scope::Global] {
        let (mcp_path, _, _) = scope_paths(scope, cwd, paths.agent_dir());
        let config = mcp_store::read_config(&mcp_path).ok();
        scope_configs.push((scope, mcp_path, config));
    }
    let mut disabled_servers: HashSet<String> = HashSet::new();
    for (_, _, config) in &scope_configs {
        if let Some(c) = config
            && let Some(Value::Array(a)) = c.get("disabledServers")
        {
            disabled_servers.extend(a.iter().filter_map(|v| v.as_str().map(str::to_string)));
        }
    }
    let mut seen: HashSet<String> = HashSet::new();
    for (scope, mcp_path, config) in scope_configs {
        let Some(config) = config else {
            // 읽기/파싱 실패: 파일이 있으면 경고 + `invalid` 행.
            if mcp_path.is_file() {
                warnings.push(format!("{} is malformed; fix or remove it to manage MCP servers", mcp_path.display()));
                rows.push(InventoryRow {
                    id: row_id(Surface::Mcps, scope, &mcp_path.to_string_lossy()),
                    surface: Surface::Mcps,
                    name: mcp_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                    display_name: mcp_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                    status: Status::Invalid,
                    provenance: format!("{} MCP config", scope_label(scope)),
                    path: mcp_path.to_string_lossy().into_owned(),
                    scope,
                    description: None,
                    diagnostics: vec!["malformed MCP config file; fix or remove it (contents not shown)".to_string()],
                });
            }
            continue;
        };
        let servers = match config.get("mcpServers") {
            Some(Value::Object(m)) => m,
            _ => continue,
        };
        let mut names: Vec<&String> = servers.keys().collect();
        names.sort();
        for name in names {
            let record = &servers[name];
            let shadowed = seen.contains(name);
            seen.insert(name.clone());
            let validation_error = validate_mcp(name, record);
            let is_disabled = disabled_extensions.contains(name.as_str()) || disabled_servers.contains(name) || record.get("enabled") == Some(&Value::Bool(false));
            let status = if validation_error.is_some() {
                Status::Invalid
            } else if shadowed {
                Status::Shadowed
            } else if is_disabled {
                Status::Disabled
            } else {
                Status::Enabled
            };
            let diagnostics = if let Some(e) = validation_error {
                vec![e]
            } else if shadowed {
                vec!["shadowed by the same server at higher-precedence scope".to_string()]
            } else {
                Vec::new()
            };
            rows.push(InventoryRow {
                id: row_id(Surface::Mcps, scope, &format!("{}#{name}", mcp_path.display())),
                surface: Surface::Mcps,
                name: name.clone(),
                display_name: name.clone(),
                status,
                provenance: format!("{} mcp.json", scope_label(scope)),
                path: mcp_path.to_string_lossy().into_owned(),
                scope,
                description: Some(mcp_description(name, record)),
                diagnostics,
            });
        }
    }
    rows
}

/// 원본 `loadCustomizationInventory`.
pub fn load_inventory(paths: &gjc_session::Paths, cwd: &Path, settings: &Settings) -> Result<CustomizationInventory, String> {
    let policy = skill_policy(settings);
    let disabled = disabled_extensions(settings);
    let mut warnings = Vec::new();
    let mut rows = skill_rows(cwd, paths, &policy)?;
    rows.extend(hook_rows(cwd, paths));
    rows.extend(mcp_rows(cwd, paths, &disabled, &mut warnings));
    Ok(CustomizationInventory { rows, warnings })
}

// ───────────────────────────── 변경(`customization/mutations.ts`) ─────────────────────────────

const BUNDLED_SKILL_NAMES: [&str; 4] = discovery::CANONICAL_WORKFLOW_SKILLS;

/// 원본 `setNativeSkillEnabled`: `skill:<name>` 항목을 넣거나 뺀 목록.
fn set_native_skill_enabled(name: &str, enabled: bool, disabled: &[String]) -> Vec<String> {
    let id = format!("skill:{name}");
    let mut next: Vec<String> = disabled.to_vec();
    if BUNDLED_SKILL_NAMES.contains(&discovery::skill_filesystem_identity(name).as_str()) {
        return next;
    }
    if enabled {
        next.retain(|d| *d != id);
    } else if !next.contains(&id) {
        next.push(id);
    }
    next
}

/// 원본 `setSkillEnabled`.
fn set_skill_enabled(paths: &gjc_session::Paths, name: &str, enabled: bool, disabled: &[String]) -> Result<(), String> {
    if BUNDLED_SKILL_NAMES.contains(&discovery::skill_filesystem_identity(name).as_str()) {
        return Err(format!("\"{name}\" is a protected bundled workflow skill name"));
    }
    let next = set_native_skill_enabled(name, enabled, disabled);
    gjc_session::settings_write::set_global(paths, "disabledExtensions", json!(next))
}

/// 원본 `setMcpServerEnabled`: `enabled:false` 해제 → `disabledServers` 갱신 → `mcp:<name>` 갱신.
fn set_mcp_server_enabled(paths: &gjc_session::Paths, mcp_path: &Path, name: &str, enabled: bool, disabled: &[String]) -> Result<(), String> {
    let mut config = match mcp_store::read_config(mcp_path) {
        Ok(c) => c,
        Err(_) => return Err(format!("{} is malformed; fix or remove it first", mcp_path.display())),
    };
    let server = config.get("mcpServers").and_then(Value::as_object).and_then(|m| m.get(name)).cloned();
    let Some(mut server) = server else {
        return Err(format!("server \"{name}\" not found in {}", mcp_path.display()));
    };
    if enabled && server.get("enabled") == Some(&Value::Bool(false)) {
        if let Value::Object(m) = &mut server {
            m.shift_remove("enabled");
        }
        let mut servers = config.get("mcpServers").and_then(Value::as_object).cloned().unwrap_or_default();
        servers.insert(name.to_string(), server);
        config.insert("mcpServers".to_string(), Value::Object(servers));
        mcp_store::write_config(mcp_path, &config)?;
    }
    // 원본 `setServerDisabled`.
    let mut config = mcp_store::read_config(mcp_path).map_err(|e| e.to_string())?;
    let mut current: Vec<String> = config.get("disabledServers").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
    if enabled {
        current.retain(|n| n != name);
    } else if !current.iter().any(|n| n == name) {
        current.push(name.to_string());
    }
    current.sort();
    if current.is_empty() {
        config.shift_remove("disabledServers");
    } else {
        config.insert("disabledServers".to_string(), json!(current));
    }
    mcp_store::write_config(mcp_path, &config)?;
    let id = format!("mcp:{name}");
    let mut next: Vec<String> = disabled.to_vec();
    if enabled {
        next.retain(|d| *d != id);
    } else if !next.contains(&id) {
        next.push(id);
    }
    gjc_session::settings_write::set_global(paths, "disabledExtensions", json!(next))
}

/// 원본 `removeSkill`: 발견된 `SKILL.md`의 폴더째 지운다(번들 이름·심볼릭 링크는 거절).
fn remove_skill(name: &str, path: &Path) -> Result<(), String> {
    if BUNDLED_SKILL_NAMES.contains(&discovery::skill_filesystem_identity(name).as_str()) {
        return Err(format!("\"{name}\" is a protected bundled workflow skill name"));
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    match std::fs::symlink_metadata(path) {
        Ok(s) if s.file_type().is_symlink() => return Err(format!("refusing to remove symlinked skill file: {}", path.display())),
        Ok(s) if !s.is_file() => return Err(format!("discovered skill file is not a regular file: {}", path.display())),
        Ok(_) => {}
        Err(_) => return Err(format!("discovered skill file is absent: {}", path.display())),
    };
    match std::fs::symlink_metadata(dir) {
        Ok(s) if s.file_type().is_symlink() => return Err(format!("refusing to remove symlinked skill directory: {}", dir.display())),
        Ok(s) if !s.is_dir() => return Err(format!("not a skill directory: {}", dir.display())),
        Ok(_) => {}
        Err(_) => return Err(format!("discovered skill file is absent: {}", path.display())),
    }
    std::fs::remove_dir_all(dir).map_err(|e| e.to_string())
}

/// 원본 `removeHookFile`.
fn remove_hook_file(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(s) if s.file_type().is_symlink() => Err(format!("refusing to remove symlinked hook: {}", path.display())),
        Ok(s) if !s.is_file() => Err(format!("not a hook file: {}", path.display())),
        Ok(_) => std::fs::remove_file(path).map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    }
}

/// 선택 행에 원본 `#toggleSelected`의 변경을 적용한다(스킬·MCP만, 훅은 컴포넌트가 거절한다).
fn toggle_row(paths: &gjc_session::Paths, cwd: &Path, settings: &Settings, row: &InventoryRow) -> Result<(), String> {
    let enable = row.status == Status::Disabled;
    let disabled = disabled_extensions(settings);
    match row.surface {
        Surface::Skills => set_skill_enabled(paths, &row.name, enable, &disabled),
        Surface::Mcps => {
            let (mcp_path, _, _) = scope_paths(row.scope, cwd, paths.agent_dir());
            set_mcp_server_enabled(paths, &mcp_path, &row.name, enable, &disabled)
        }
        Surface::Hooks => Ok(()),
    }
}

/// 원본 `#confirmRemoveSelected`.
fn remove_row(paths: &gjc_session::Paths, cwd: &Path, row: &InventoryRow) -> Result<(), String> {
    match row.surface {
        Surface::Skills => remove_skill(&row.name, Path::new(&row.path)),
        Surface::Mcps => {
            let (mcp_path, _, _) = scope_paths(row.scope, cwd, paths.agent_dir());
            mcp_store::remove_server(&mcp_path, &row.name).map_err(|e| e.trim_start_matches("Error: ").to_string())
        }
        Surface::Hooks => remove_hook_file(Path::new(&row.path)),
    }
}

const ACTION_PREFIX: &str = "custext:";

impl App {
    /// 원본 `showCustomizationDashboard`(`selector-controller.ts` 1319): 인벤토리를 읽어 대시보드를 선택기 자리에 연다.
    pub(super) fn show_customization_dashboard(&mut self) {
        let settings = Settings::load(&self.paths, &self.cwd);
        let skills_enabled = skill_policy(&settings).enabled;
        let inventory = match load_inventory(&self.paths, &self.cwd, &settings) {
            Ok(inv) => inv,
            Err(e) => {
                self.shared.chat.borrow_mut().show_error(&format!("Failed to open /extensions: {e}"));
                return;
            }
        };
        let events = self.selector_events();
        let (e_close, e_action) = (events.clone(), events);
        let mut dashboard = CustomizationDashboard::new(
            inventory,
            skills_enabled,
            Box::new(move || e_close.borrow_mut().push_back(SelectorEvent::Cancel)),
            Box::new(move |action| {
                let id = match action {
                    CustAction::Toggle(id) => format!("{ACTION_PREFIX}toggle:{id}"),
                    CustAction::Remove(id) => format!("{ACTION_PREFIX}remove:{id}"),
                    CustAction::ImportApplied => format!("{ACTION_PREFIX}reload:"),
                };
                e_action.borrow_mut().push_back(SelectorEvent::Select(id));
            }),
            Box::new(move || {}),
        );
        // 원본 `#openImportWizard`: 활성 스코프를 목적지로 하는 마법사. 계획(비밀 값 포함)은 미리보기와 따로 둔다.
        let (cwd, home, agent_dir) = (self.cwd.clone(), self.paths.home().to_path_buf(), self.paths.agent_dir().to_path_buf());
        dashboard.wizard_factory = Some(Box::new(move |scope| {
            let plan: Rc<RefCell<Option<crate::customization_import::Plan>>> = Rc::new(RefCell::new(None));
            let (plan_w, plan_r) = (plan.clone(), plan);
            let (cwd_b, cwd_a, agent_b, agent_a, home_b) = (cwd.clone(), cwd.clone(), agent_dir.clone(), agent_dir.clone(), home.clone());
            ImportWizard::new(
                scope,
                Box::new(move |options| {
                    let built = crate::customization_import::build_import_preview(options, &cwd_b, &home_b, &agent_b);
                    let preview = built.preview.clone();
                    *plan_w.borrow_mut() = Some(built);
                    preview
                }),
                Box::new(move || match plan_r.borrow().as_ref() {
                    Some(plan) => Ok(crate::customization_import::apply_import(plan, &cwd_a, &agent_a)),
                    None => Err("no import plan".to_string()),
                }),
            )
        }));
        let dash = Rc::new(RefCell::new(dashboard));
        let component: ComponentRef = dash.clone();
        let comp = dash;
        self.open_selector(
            component.clone(),
            component,
            Box::new(move |app, event| {
                let SelectorEvent::Select(value) = &event else {
                    app.close_selector();
                    return;
                };
                let Some(rest) = value.strip_prefix(ACTION_PREFIX) else { return };
                let (kind, id) = rest.split_once(':').unwrap_or((rest, ""));
                let paths = app.paths.clone();
                let cwd = app.cwd.clone();
                if kind == "reload" {
                    // 원본 `wizard.onClose(true)`: 인벤토리를 다시 읽어 크롬을 다시 만든다.
                    let settings = Settings::load(&paths, &cwd);
                    let inventory = load_inventory(&paths, &cwd, &settings).unwrap_or_default();
                    comp.borrow_mut().import_applied(inventory);
                    app.tui.request_render(false, "extensions");
                    return;
                }
                let settings = Settings::load(&paths, &cwd);
                // 원본 `#toggleSelected`/`#confirmRemoveSelected`: 먼저 바꾸고, `#applyMutation`이 다시 읽어
                // 발바닥에 "done — reloaded inventory" 또는 사유를 띄운다. 설정은 쓰기 뒤에 다시 읽는다.
                let result = load_inventory(&paths, &cwd, &settings)
                    .ok()
                    .and_then(|inv| {
                        inv.rows.into_iter().find(|r| r.id == id).map(|row| match kind {
                            "toggle" => toggle_row(&paths, &cwd, &settings, &row),
                            _ => remove_row(&paths, &cwd, &row),
                        })
                    });
                let settings = Settings::load(&paths, &cwd);
                match (load_inventory(&paths, &cwd, &settings), result) {
                    (Ok(inv), Some(r)) => comp.borrow_mut().apply_mutation(inv, r),
                    // 행이 이미 없다: 다시 읽은 목록만 반영(원본은 그래도 "done — reloaded inventory"를 띄운다).
                    (Ok(inv), None) => comp.borrow_mut().apply_mutation(inv, Ok(())),
                    (Err(e), _) => comp.borrow_mut().apply_mutation(CustomizationInventory::default(), Err(e)),
                }
                app.tui.request_render(false, "extensions");
            }),
        );
    }
}

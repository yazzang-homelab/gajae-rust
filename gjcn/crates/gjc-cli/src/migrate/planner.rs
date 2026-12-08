//! 동작 계획기(원본 `migrate/action-planner.ts`의 `planMigration`).
//!
//! 목적지 상태를 한 번 읽어 바꿀 수 없는 동작 목록을 만든다. dry-run과 실제 실행이 같은 목록을 쓴다.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::Value;

use super::mcp_mapper::{Mapped, map_entry};
use super::{Action, AdapterResult, Destinations, ItemType, ManualAction, Op, Source, Status, Warning, basename, dirname, hook_module, io_message, is_enoent, join, relative, resolve};

pub struct Plan {
    pub actions: Vec<Action>,
    pub warnings: Vec<Warning>,
    pub manual: Vec<ManualAction>,
}

/// 원본 `PROTECTED_AGENT_NAMES`.
const PROTECTED_AGENT_NAMES: [&str; 4] = ["executor", "architect", "planner", "critic"];

fn valid_segment(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric()) && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

#[derive(Clone, Copy, PartialEq)]
enum SlugKind {
    DirWithSkill,
    StaleDir,
    Occupied,
}

#[derive(Default)]
struct SkillIndex {
    slugs: HashMap<String, SlugKind>,
    effective: HashMap<String, String>,
    root_unsafe: bool,
}

/// 원본 `indexDestinationSkills`. 읽기 오류(ENOENT 밖)는 원본에서 처리 안 된 예외가 된다.
fn index_skills(skills_dir: &str) -> Result<SkillIndex, String> {
    let mut index = SkillIndex::default();
    let meta = match std::fs::symlink_metadata(skills_dir) {
        Ok(m) => m,
        Err(e) if is_enoent(&e) => return Ok(index),
        Err(e) => return Err(io_message(&e, "lstat", skills_dir)),
    };
    if !meta.is_dir() || meta.file_type().is_symlink() {
        index.root_unsafe = true;
        return Ok(index);
    }
    let rd = std::fs::read_dir(skills_dir).map_err(|e| io_message(&e, "scandir", skills_dir))?;
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        let Ok(ft) = ent.file_type() else { continue };
        if !ft.is_dir() {
            index.slugs.insert(name, SlugKind::Occupied);
            continue;
        }
        let skill_file = join(skills_dir, &[&name, "SKILL.md"]);
        let content = match std::fs::symlink_metadata(&skill_file) {
            Ok(m) if !m.is_file() || m.file_type().is_symlink() => {
                index.slugs.insert(name, SlugKind::Occupied);
                continue;
            }
            Ok(_) => std::fs::read(&skill_file).map(|b| String::from_utf8_lossy(&b).into_owned()).map_err(|e| io_message(&e, "open", &skill_file))?,
            Err(e) if is_enoent(&e) => {
                index.slugs.insert(name, SlugKind::StaleDir);
                continue;
            }
            Err(e) => return Err(io_message(&e, "lstat", &skill_file)),
        };
        index.slugs.insert(name.clone(), SlugKind::DirWithSkill);
        let fm = gjc_tools::skill::frontmatter::parse_frontmatter(&content).frontmatter;
        let effective = match fm.get("name").and_then(Value::as_str) {
            Some(n) if !super::adapters::js_trim(n).is_empty() => super::adapters::slugify(n),
            _ => name.clone(),
        };
        index.effective.insert(effective, name);
    }
    Ok(index)
}

fn command_name_from_destination(commands_dir: &str, destination: &str) -> String {
    let rel = relative(commands_dir, destination);
    rel.strip_suffix(".md").unwrap_or(&rel).split('/').collect::<Vec<_>>().join(":")
}

/// 원본 `indexExistingCommandNames`: 소문자 이름 → (이름, 경로) 목록.
fn index_existing_commands(commands_dir: &str) -> Result<HashMap<String, Vec<(String, String)>>, String> {
    let mut index: HashMap<String, Vec<(String, String)>> = HashMap::new();
    let root = resolve(commands_dir);
    match std::fs::symlink_metadata(&root) {
        Ok(m) if !m.is_dir() || m.file_type().is_symlink() => return Ok(index),
        Ok(_) => {}
        Err(e) if is_enoent(&e) => return Ok(index),
        Err(e) => return Err(io_message(&e, "lstat", &root)),
    }
    for path in gjc_session::capability::glob_dir_files_recursive(Path::new(&root), &["md"]) {
        let destination = path.to_string_lossy().into_owned();
        let rel = relative(&root, &destination);
        if rel == ".." || rel.starts_with("../") || rel.starts_with('/') {
            continue;
        }
        match std::fs::symlink_metadata(&destination) {
            Ok(m) if m.is_file() && !m.file_type().is_symlink() => {}
            Ok(_) => continue,
            Err(e) if is_enoent(&e) => continue,
            Err(e) => return Err(io_message(&e, "lstat", &destination)),
        }
        let name = command_name_from_destination(&root, &destination);
        index.entry(name.to_lowercase()).or_default().push((name, destination));
    }
    Ok(index)
}

struct Inspection {
    destination: String,
    exists: bool,
    unsafe_reason: Option<String>,
}

/// 원본 `inspectCommandDestination`: 대소문자만 다른 기존 경로를 찾아 이식성 있는 충돌 판단을 한다.
fn inspect_command_destination(commands_dir: &str, name_parts: &[&str]) -> Result<Inspection, String> {
    let mut segments: Vec<String> = name_parts[..name_parts.len() - 1].iter().map(|s| s.to_string()).collect();
    segments.push(format!("{}.md", name_parts[name_parts.len() - 1]));
    let mut directory = commands_dir.to_string();
    for (index, segment) in segments.iter().enumerate() {
        let rest: Vec<&str> = segments[index..].iter().map(String::as_str).collect();
        let entries = match std::fs::read_dir(&directory) {
            Ok(rd) => rd.flatten().collect::<Vec<_>>(),
            Err(e) if is_enoent(&e) => return Ok(Inspection { destination: join(&directory, &rest), exists: false, unsafe_reason: None }),
            Err(e) => return Err(io_message(&e, "scandir", &directory)),
        };
        let matches: Vec<_> = entries.iter().filter(|e| e.file_name().to_string_lossy().to_lowercase() == segment.to_lowercase()).collect();
        if matches.len() > 1 {
            return Ok(Inspection {
                destination: join(&directory, &[segment]),
                exists: false,
                unsafe_reason: Some(format!("multiple case-equivalent destination entries exist for {segment} in {directory}")),
            });
        }
        let Some(entry) = matches.first() else {
            return Ok(Inspection { destination: join(&directory, &rest), exists: false, unsafe_reason: None });
        };
        let entry_name = entry.file_name().to_string_lossy().into_owned();
        let entry_path = join(&directory, &[&entry_name]);
        let ft = entry.file_type().map_err(|e| io_message(&e, "lstat", &entry_path))?;
        if index < segments.len() - 1 {
            if !ft.is_dir() {
                return Ok(Inspection {
                    destination: entry_path.clone(),
                    exists: false,
                    unsafe_reason: Some(format!("command destination ancestor is not a real directory: {entry_path}")),
                });
            }
            directory = entry_path;
            continue;
        }
        if !ft.is_file() {
            return Ok(Inspection { destination: entry_path, exists: false, unsafe_reason: Some("destination is not a regular file; refusing to replace it".into()) });
        }
        if !entry_name.ends_with(".md") {
            return Ok(Inspection {
                destination: entry_path,
                exists: false,
                unsafe_reason: Some("destination filename must end in lowercase .md for native slash-command discovery".into()),
            });
        }
        return Ok(Inspection { destination: entry_path, exists: true, unsafe_reason: None });
    }
    Err("slash command name has no destination segment".into())
}

fn is_strict_prefix(prefix: &[String], candidate: &[String]) -> bool {
    prefix.len() < candidate.len() && prefix.iter().zip(candidate).all(|(a, b)| a == b)
}

/// lstat 결과: 없음 / 일반 파일 / 그 밖(링크·디렉터리 등) / 오류.
enum Stat {
    Absent,
    File,
    Other,
    Error(String),
}

fn lstat(path: &str) -> Stat {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_file() && !m.file_type().is_symlink() => Stat::File,
        Ok(_) => Stat::Other,
        Err(e) if is_enoent(&e) => Stat::Absent,
        Err(e) => Stat::Error(io_message(&e, "lstat", path)),
    }
}

struct Ctx<'a> {
    force: bool,
    dest: &'a Destinations,
    actions: Vec<Action>,
    warnings: Vec<Warning>,
}

fn act(source: Source, ty: ItemType, name: Option<String>, destination: Option<String>, op: Op, status: Status, reason: Option<String>) -> Action {
    Action { name, destination, reason, ..Action::new(source, ty, op, status) }
}

fn skip_or_fail(force: bool) -> (Op, Status) {
    if force { (Op::Fail, Status::FailedInvalidDestination) } else { (Op::Skip, Status::SkippedExists) }
}

pub fn plan(results: &[AdapterResult], dest: &Destinations, force: bool) -> Plan {
    let mut cx = Ctx { force, dest, actions: Vec::new(), warnings: Vec::new() };
    let manual: Vec<ManualAction> = results.iter().flat_map(|r| r.manual.iter().cloned()).collect();

    // 1. 출처 진단 → `source` 동작.
    for r in results {
        for d in &r.diagnostics {
            let op = if d.status.is_failure() { Op::Fail } else { Op::Skip };
            cx.actions.push(act(d.source, ItemType::Source, None, None, op, d.status, Some(d.message.clone())));
        }
    }
    plan_hooks(&mut cx, results);
    plan_mcp(&mut cx, results);
    plan_skills(&mut cx, results);
    plan_instructions(&mut cx, results);
    plan_commands(&mut cx, results);
    plan_agents(&mut cx, results);
    Plan { actions: cx.actions, warnings: cx.warnings, manual }
}

/// 1b. 훅: 가져올 수 있는 사건이 있는 출처마다 생성 모듈 하나.
fn plan_hooks(cx: &mut Ctx, results: &[AdapterResult]) {
    enum HooksRoot {
        Ok,
        Unsafe,
        Error(String),
    }
    let hooks_root = match std::fs::symlink_metadata(&cx.dest.hooks_dir) {
        Ok(m) if !m.is_dir() || m.file_type().is_symlink() => HooksRoot::Unsafe,
        Ok(_) => HooksRoot::Ok,
        Err(e) if is_enoent(&e) => HooksRoot::Ok,
        Err(e) => HooksRoot::Error(io_message(&e, "lstat", &cx.dest.hooks_dir)),
    };

    for r in results {
        let importable: Vec<_> = r.hooks.iter().filter(|c| hook_module::is_supported(&c.event)).collect();
        for c in r.hooks.iter().filter(|c| !hook_module::is_supported(&c.event)) {
            cx.actions.push(act(
                c.source,
                ItemType::Hook,
                Some(c.event.clone()),
                None,
                Op::Skip,
                Status::SkippedUnmappable,
                Some(format!("{} has no faithful gjc hook event; port this command by hand", c.event)),
            ));
        }
        let Some(source) = importable.first().map(|c| c.source) else { continue };
        let destination = join(&cx.dest.hooks_dir, &[&format!("migrated-{}.ts", source.id())]);
        let name = Some(basename(&destination));
        match &hooks_root {
            HooksRoot::Unsafe => {
                if !cx.force {
                    cx.actions.push(act(
                        source,
                        ItemType::Hook,
                        name,
                        Some(destination),
                        Op::Skip,
                        Status::SkippedExists,
                        Some("hook destination root is not a real directory".into()),
                    ));
                } else {
                    cx.actions.push(act(
                        source,
                        ItemType::Hook,
                        name,
                        Some(destination),
                        Op::Fail,
                        Status::FailedInvalidDestination,
                        Some("hook destination root is not a real directory; refusing to write".into()),
                    ));
                }
                continue;
            }
            HooksRoot::Error(msg) => {
                cx.actions.push(act(
                    source,
                    ItemType::Hook,
                    name,
                    Some(destination),
                    Op::Fail,
                    Status::FailedIo,
                    Some(format!("failed to inspect hooks directory: {msg}")),
                ));
                continue;
            }
            HooksRoot::Ok => {}
        }
        let content = hook_module::render(source, &importable);
        let exists = match lstat(&destination) {
            Stat::Absent => false,
            Stat::File => true,
            Stat::Other => {
                cx.actions.push(act(
                    source,
                    ItemType::Hook,
                    name,
                    Some(destination),
                    Op::Fail,
                    Status::FailedInvalidDestination,
                    Some("destination is not a regular file; refusing to replace it".into()),
                ));
                continue;
            }
            Stat::Error(m) => {
                let is_parent_problem = m.contains("ENOTDIR") || m.contains("EACCES");
                cx.actions.push(act(
                    source,
                    ItemType::Hook,
                    name,
                    Some(destination),
                    Op::Fail,
                    if is_parent_problem { Status::FailedInvalidDestination } else { Status::FailedIo },
                    Some(if is_parent_problem { "hook destination ancestor is not a directory".into() } else { format!("failed to inspect destination: {m}") }),
                ));
                continue;
            }
        };
        let (op, status) = if exists && !cx.force {
            (Op::Skip, Status::SkippedExists)
        } else if exists {
            (Op::Update, Status::Updated)
        } else {
            (Op::Create, Status::Imported)
        };
        cx.actions.push(Action { content: Some(content), ..act(source, ItemType::Hook, name, Some(destination), op, status, None) });
    }
}

/// 2. MCP: 목적지 설정을 한 번 읽는다.
fn plan_mcp(cx: &mut Ctx, results: &[AdapterResult]) {
    let path = cx.dest.mcp_config_path.clone();
    let existing = crate::subcmd::mcp_store::read_config(Path::new(&path)).ok();
    let invalid = existing.is_none();
    let mut servers: HashSet<String> = existing.as_ref().and_then(|c| c.get("mcpServers")).and_then(Value::as_object).map(|m| m.keys().cloned().collect()).unwrap_or_default();
    let disabled: HashSet<String> =
        existing.as_ref().and_then(|c| c.get("disabledServers")).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    for r in results {
        for c in &r.mcp {
            let name = Some(c.name.clone());
            if let Some(err) = crate::subcmd::mcp_store::validate_server_name(&c.name) {
                cx.actions.push(act(c.source, ItemType::Mcp, name, None, Op::Fail, Status::FailedInvalidSource, Some(err.into())));
                continue;
            }
            let (config, mapped_warnings) = match map_entry(c.source, &c.name, &c.raw) {
                Mapped::Err(status, reason) => {
                    let op = if status.is_failure() { Op::Fail } else { Op::Skip };
                    cx.actions.push(act(c.source, ItemType::Mcp, name, None, op, status, Some(reason)));
                    continue;
                }
                Mapped::Ok(config, warnings) => (config, warnings),
            };
            for w in &mapped_warnings {
                cx.warnings.push(Warning { source: c.source, ty: "mcp", name: name.clone(), message: w.clone() });
            }
            if invalid {
                cx.actions.push(act(c.source, ItemType::Mcp, name, Some(path.clone()), Op::Fail, Status::FailedInvalidDestination, Some("destination mcp.json is malformed".into())));
                continue;
            }
            let exists = servers.contains(&c.name);
            if exists && !cx.force {
                cx.actions.push(act(c.source, ItemType::Mcp, name, Some(path.clone()), Op::Skip, Status::SkippedExists, None));
                continue;
            }
            let mut action_warnings = mapped_warnings.clone();
            if exists && disabled.contains(&c.name) {
                let msg = format!("disabled MCP state preserved for \"{}\"", c.name);
                action_warnings.push(msg.clone());
                cx.warnings.push(Warning { source: c.source, ty: "mcp", name: name.clone(), message: msg });
            }
            let (op, status) = if exists { (Op::Update, Status::Updated) } else { (Op::Create, Status::Imported) };
            cx.actions.push(Action {
                warnings: (!action_warnings.is_empty()).then_some(action_warnings),
                mcp: Some(config),
                ..act(c.source, ItemType::Mcp, name, Some(path.clone()), op, status, None)
            });
            servers.insert(c.name.clone());
        }
    }
}

/// 3. 스킬: 목적지 스킬 트리를 한 번 색인한다.
fn plan_skills(cx: &mut Ctx, results: &[AdapterResult]) {
    let index = match index_skills(&cx.dest.skills_dir) {
        Ok(i) => i,
        Err(e) => {
            // 원본은 여기서 처리 안 된 예외로 끝난다. 같은 결과를 내도록 위로 올린다.
            crate::migrate::executor::uncaught(&e);
        }
    };
    let mut planned_slugs: HashSet<String> = HashSet::new();
    for r in results {
        for c in &r.skills {
            for w in &c.warnings {
                cx.warnings.push(Warning { source: c.source, ty: "skill", name: Some(c.slug.clone()), message: w.clone() });
            }
            let slug = &c.slug;
            let destination = join(&cx.dest.skills_dir, &[slug, "SKILL.md"]);
            let base = |op: Op, status: Status, reason: Option<&str>| Action {
                effective_name: Some(slug.clone()),
                ..act(c.source, ItemType::Skill, Some(slug.clone()), Some(destination.clone()), op, status, reason.map(str::to_string))
            };
            let with_content = |a: Action| Action { content: Some(c.content.clone()), ..a };
            if planned_slugs.contains(slug) {
                cx.actions.push(if cx.force {
                    with_content(base(Op::Update, Status::Updated, Some("duplicate within this run (overwritten under --force)")))
                } else {
                    base(Op::Skip, Status::SkippedExists, Some("duplicate within this run"))
                });
                continue;
            }
            if index.root_unsafe {
                cx.actions.push(if cx.force {
                    base(Op::Fail, Status::FailedInvalidDestination, Some("skills destination root is not a real directory; refusing to write"))
                } else {
                    base(Op::Skip, Status::SkippedExists, Some("skills destination root is not a real directory"))
                });
                continue;
            }
            if let Some(owner) = index.effective.get(slug).filter(|o| *o != slug) {
                let (op, status) = skip_or_fail(cx.force);
                cx.actions.push(base(op, status, Some(&format!("effective name collides with \"{owner}\""))));
                continue;
            }
            match index.slugs.get(slug) {
                Some(SlugKind::Occupied) => {
                    cx.actions.push(if cx.force {
                        base(Op::Fail, Status::FailedInvalidDestination, Some("a non-directory or unsafe file occupies the destination path; refusing to delete"))
                    } else {
                        base(Op::Skip, Status::SkippedExists, Some("a non-directory or unsafe file occupies the destination path"))
                    });
                    continue;
                }
                Some(SlugKind::DirWithSkill) => {
                    cx.actions.push(if cx.force { with_content(base(Op::Update, Status::Updated, None)) } else { base(Op::Skip, Status::SkippedExists, None) });
                }
                Some(SlugKind::StaleDir) => {
                    cx.actions.push(if cx.force {
                        with_content(base(Op::Update, Status::Updated, Some("stale skill directory reused")))
                    } else {
                        base(Op::Skip, Status::SkippedExists, Some("stale skill directory"))
                    });
                }
                None => cx.actions.push(with_content(base(Op::Create, Status::Imported, None))),
            }
            planned_slugs.insert(slug.clone());
        }
    }
}

/// 4. 지시 파일: 고른 출처 모두가 같은 범위의 AGENTS.md를 겨눈다.
fn plan_instructions(cx: &mut Ctx, results: &[AdapterResult]) {
    let mut planned = false;
    for r in results {
        for c in &r.instructions {
            let destination = cx.dest.instructions_path.clone();
            let base = |op, status, reason: Option<String>| act(c.source, ItemType::Instruction, Some(c.name.clone()), Some(destination.clone()), op, status, reason);
            if planned {
                cx.actions.push(base(Op::Skip, Status::SkippedExists, Some("another selected source already targets this file; import one source at a time".into())));
                continue;
            }
            planned = true;
            let exists = match lstat(&destination) {
                Stat::Absent => false,
                Stat::File => true,
                Stat::Other => {
                    let (op, status) = skip_or_fail(cx.force);
                    cx.actions.push(base(op, status, Some("destination is not a regular file; refusing to replace it".into())));
                    continue;
                }
                Stat::Error(m) => {
                    cx.actions.push(base(Op::Fail, Status::FailedIo, Some(format!("failed to inspect destination: {m}"))));
                    continue;
                }
            };
            cx.actions.push(if exists && !cx.force {
                base(Op::Skip, Status::SkippedExists, None)
            } else {
                let (op, status) = if exists { (Op::Update, Status::Updated) } else { (Op::Create, Status::Imported) };
                Action { content: Some(c.content.clone()), ..base(op, status, None) }
            });
        }
    }
}

struct PlannedCommand {
    name: String,
    destination: String,
    segments: Vec<String>,
}

/// 5. 슬래시 명령: 이름은 출처 접두사(`<source>:`)를 단다.
fn plan_commands(cx: &mut Ctx, results: &[AdapterResult]) {
    let commands_dir = cx.dest.commands_dir.clone();
    let mut existing: HashMap<String, Vec<(String, String)>> = HashMap::new();
    let mut index_error: Option<String> = None;
    if results.iter().any(|r| !r.commands.is_empty()) {
        match index_existing_commands(&commands_dir) {
            Ok(i) => existing = i,
            Err(e) => index_error = Some(e),
        }
    }
    // 충돌 열쇠(소문자 절대 경로) → 계획. 구조 충돌 검사는 넣은 순서대로 본다.
    let mut planned: Vec<(String, PlannedCommand)> = Vec::new();
    let force = cx.force;
    for r in results {
        for c in &r.commands {
            let name = format!("{}:{}", c.source.id(), c.name);
            let parts: Vec<&str> = name.split(':').collect();
            if !parts.iter().all(|p| valid_segment(p)) {
                cx.actions.push(act(
                    c.source,
                    ItemType::Command,
                    Some(name),
                    None,
                    Op::Fail,
                    Status::FailedInvalidSource,
                    Some("slash command name must use letters, numbers, dots, underscores, or hyphens separated by colons".into()),
                ));
                continue;
            }
            let mut file_segments: Vec<String> = parts[..parts.len() - 1].iter().map(|s| s.to_string()).collect();
            file_segments.push(format!("{}.md", parts[parts.len() - 1]));
            let requested = join(&commands_dir, &file_segments.iter().map(String::as_str).collect::<Vec<_>>());
            let key = resolve(&requested).to_lowercase();
            let segments: Vec<String> = file_segments.iter().map(|s| s.to_lowercase()).collect();
            let planned_hit = planned.iter().find(|(k, _)| *k == key).map(|(_, p)| (p.name.clone(), p.destination.clone()));
            let mut destination = planned_hit.as_ref().map(|(_, d)| d.clone()).unwrap_or_else(|| requested.clone());
            let mk = |name: String, destination: String, op, status, reason: Option<String>| act(c.source, ItemType::Command, Some(name), Some(destination), op, status, reason);
            if let Some(e) = &index_error {
                cx.actions.push(mk(name, destination, Op::Fail, Status::FailedIo, Some(format!("failed to index existing slash commands: {e}"))));
                continue;
            }
            if let Some((planned_name, _)) = planned_hit {
                let reason = if planned_name == name { "duplicate within this run".to_string() } else { format!("case-insensitive destination collision with \"{planned_name}\"") };
                cx.actions.push(if force {
                    Action { content: Some(c.content.clone()), ..mk(planned_name, destination, Op::Update, Status::Updated, Some(format!("{reason} (overwritten under --force)"))) }
                } else {
                    mk(name, destination, Op::Skip, Status::SkippedExists, Some(reason))
                });
                continue;
            }
            let matching = existing.get(&name.to_lowercase()).cloned().unwrap_or_default();
            if matching.len() > 1 {
                let paths = matching.iter().map(|(_, d)| d.as_str()).collect::<Vec<_>>().join(", ");
                let (op, status) = skip_or_fail(force);
                cx.actions.push(mk(name.clone(), destination, op, status, Some(format!("multiple existing files resolve to /{name}: {paths}"))));
                continue;
            }
            if let Some((existing_name, existing_dest)) = matching.into_iter().next() {
                cx.actions.push(if force {
                    Action { content: Some(c.content.clone()), ..mk(existing_name.clone(), existing_dest.clone(), Op::Update, Status::Updated, None) }
                } else {
                    mk(existing_name.clone(), existing_dest.clone(), Op::Skip, Status::SkippedExists, Some(format!("command name already resolves from {existing_dest}")))
                });
                planned.push((key, PlannedCommand { name: existing_name, destination: existing_dest, segments }));
                continue;
            }
            if let Some(collision) = planned.iter().map(|(_, p)| p).find(|p| is_strict_prefix(&p.segments, &segments) || is_strict_prefix(&segments, &p.segments)) {
                let (op, status) = skip_or_fail(force);
                let reason = format!("structural destination collision with \"{}\"; a command file cannot also be a directory", collision.name);
                cx.actions.push(mk(name, destination.clone(), op, status, Some(reason)));
                planned.push((key, PlannedCommand { name: c.name.clone(), destination, segments }));
                continue;
            }
            let mut dirs = vec![dirname(&commands_dir), commands_dir.clone()];
            let mut dir = commands_dir.clone();
            for seg in &parts[..parts.len() - 1] {
                dir = join(&dir, &[seg]);
                dirs.push(dir.clone());
            }
            let mut unsafe_dir = None;
            let mut read_error = None;
            for d in &dirs {
                match std::fs::symlink_metadata(d) {
                    Ok(m) if !m.is_dir() || m.file_type().is_symlink() => {
                        unsafe_dir = Some(d.clone());
                        break;
                    }
                    Ok(_) => {}
                    Err(e) if is_enoent(&e) => {}
                    Err(e) => {
                        read_error = Some(io_message(&e, "lstat", d));
                        break;
                    }
                }
            }
            if let Some(e) = read_error {
                cx.actions.push(mk(name, destination.clone(), Op::Fail, Status::FailedIo, Some(format!("failed to inspect command destination directory: {e}"))));
                planned.push((key, PlannedCommand { name: c.name.clone(), destination, segments }));
                continue;
            }
            if let Some(d) = unsafe_dir {
                let (op, status) = skip_or_fail(force);
                cx.actions.push(mk(name, destination.clone(), op, status, Some(format!("command destination ancestor is not a real directory: {d}"))));
                planned.push((key, PlannedCommand { name: c.name.clone(), destination, segments }));
                continue;
            }
            let inspection = match inspect_command_destination(&commands_dir, &parts) {
                Ok(i) => i,
                Err(e) => {
                    cx.actions.push(mk(name, destination.clone(), Op::Fail, Status::FailedIo, Some(format!("failed to inspect command destination: {e}"))));
                    planned.push((key, PlannedCommand { name: c.name.clone(), destination, segments }));
                    continue;
                }
            };
            destination = inspection.destination;
            if let Some(reason) = inspection.unsafe_reason {
                let (op, status) = skip_or_fail(force);
                cx.actions.push(mk(name, destination.clone(), op, status, Some(reason)));
                planned.push((key, PlannedCommand { name: c.name.clone(), destination, segments }));
                continue;
            }
            let effective = command_name_from_destination(&commands_dir, &destination);
            cx.actions.push(if inspection.exists && !force {
                mk(effective.clone(), destination.clone(), Op::Skip, Status::SkippedExists, None)
            } else {
                let (op, status) = if inspection.exists { (Op::Update, Status::Updated) } else { (Op::Create, Status::Imported) };
                Action { content: Some(c.content.clone()), ..mk(effective.clone(), destination.clone(), op, status, None) }
            });
            planned.push((key, PlannedCommand { name: effective, destination, segments }));
        }
    }
}

/// 6. 서브에이전트: `<name>.md` 하나씩. 번들 역할 이름은 출처 접두사로 피한다.
fn plan_agents(cx: &mut Ctx, results: &[AdapterResult]) {
    let mut planned: Vec<(String, String)> = Vec::new();
    let force = cx.force;
    for r in results {
        for c in &r.agents {
            let mut warnings = c.warnings.clone();
            let mut name = c.name.clone();
            if PROTECTED_AGENT_NAMES.contains(&name.to_lowercase().as_str()) {
                name = format!("{}-{}", c.source.id(), name);
                warnings.push(format!("renamed agent \"{}\" to \"{name}\" so the bundled {} role stays authoritative", c.name, c.name));
            }
            if !valid_segment(&name) {
                cx.actions.push(act(
                    c.source,
                    ItemType::Agent,
                    Some(name),
                    None,
                    Op::Fail,
                    Status::FailedInvalidSource,
                    Some("agent name must use letters, numbers, dots, underscores, or hyphens".into()),
                ));
                continue;
            }
            let destination = join(&cx.dest.agents_dir, &[&format!("{name}.md")]);
            let key = resolve(&destination).to_lowercase();
            let warn = (!warnings.is_empty()).then_some(warnings);
            let base = |op, status, reason: Option<String>| Action { warnings: warn.clone(), ..act(c.source, ItemType::Agent, Some(name.clone()), Some(destination.clone()), op, status, reason) };
            if let Some((_, planned_name)) = planned.iter().find(|(k, _)| *k == key) {
                let reason = Some(format!("duplicate agent destination with \"{planned_name}\""));
                cx.actions.push(if force { Action { content: Some(c.content.clone()), ..base(Op::Update, Status::Updated, reason) } } else { base(Op::Skip, Status::SkippedExists, reason) });
                continue;
            }
            let exists = match lstat(&destination) {
                Stat::Absent => false,
                Stat::File => true,
                Stat::Other => {
                    let (op, status) = skip_or_fail(force);
                    cx.actions.push(base(op, status, Some("destination is not a regular file; refusing to replace it".into())));
                    planned.push((key, name.clone()));
                    continue;
                }
                Stat::Error(m) => {
                    cx.actions.push(base(Op::Fail, Status::FailedIo, Some(format!("failed to inspect destination: {m}"))));
                    planned.push((key, name.clone()));
                    continue;
                }
            };
            cx.actions.push(if exists && !force {
                base(Op::Skip, Status::SkippedExists, None)
            } else {
                let (op, status) = if exists { (Op::Update, Status::Updated) } else { (Op::Create, Status::Imported) };
                Action { content: Some(c.content.clone()), ..base(op, status, None) }
            });
            planned.push((key, name.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrate::HookCandidate;

    fn sample_dest(root: &Path, hooks_dir: &Path) -> Destinations {
        Destinations {
            mcp_config_path: root.join("mcp.json").to_string_lossy().into_owned(),
            skills_dir: root.join("skills").to_string_lossy().into_owned(),
            instructions_path: root.join("AGENTS.md").to_string_lossy().into_owned(),
            commands_dir: root.join("commands").to_string_lossy().into_owned(),
            agents_dir: root.join("agents").to_string_lossy().into_owned(),
            hooks_dir: hooks_dir.to_string_lossy().into_owned(),
        }
    }

    fn hook_result() -> AdapterResult {
        AdapterResult {
            hooks: vec![HookCandidate {
                source: Source::ClaudeCode,
                event: "PreToolUse".into(),
                matcher: None,
                command: "echo hi".into(),
            }],
            ..AdapterResult::default()
        }
    }

    #[test]
    fn unsafe_hooks_root_skips_without_force_and_fails_with_force() {
        let dir = tempfile::tempdir().unwrap();
        let fake_hooks = dir.path().join("hooks");
        std::fs::write(&fake_hooks, "not a dir").unwrap();
        let dest = sample_dest(dir.path(), &fake_hooks);
        let res = vec![hook_result()];

        let p_no_force = plan(&res, &dest, false);
        assert_eq!(p_no_force.actions.len(), 1);
        assert_eq!(p_no_force.actions[0].op, Op::Skip);
        assert_eq!(p_no_force.actions[0].status, Status::SkippedExists);
        assert_eq!(p_no_force.actions[0].reason.as_deref(), Some("hook destination root is not a real directory"));

        let p_force = plan(&res, &dest, true);
        assert_eq!(p_force.actions.len(), 1);
        assert_eq!(p_force.actions[0].op, Op::Fail);
        assert_eq!(p_force.actions[0].status, Status::FailedInvalidDestination);
        assert_eq!(
            p_force.actions[0].reason.as_deref(),
            Some("hook destination root is not a real directory; refusing to write")
        );
    }
}

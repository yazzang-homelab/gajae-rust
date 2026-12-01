//! `gjc migrate` — 다른 코딩 에이전트(Claude Code·Codex·OpenCode)의 MCP 서버·스킬·슬래시 명령·서브에이전트·훅·지시 파일을
//! GJC 설정으로 가져온다. 원본 `cli/migrate-cli.ts`와 `migrate/*`(adapters·action-planner·executor·hook-module·mcp-mapper·
//! report·skill-normalizer·types)의 포트.
//!
//! 흐름: 출처 해석 → 어댑터가 후보·진단을 모음 → 계획기가 목적지 상태를 한 번 읽어 동작 목록을 정함 →
//! (dry-run이 아니면) 실행기가 만들기·갱신만 수행 → 보고서(사람용 또는 `--json`). 실패 상태가 하나라도 있으면 종료 1.
//!
//! 원본과 다른 점: Codex `config.toml` 해석 오류 문구는 Bun TOML 파서가 아니라 `toml` 크레이트의 것이다.

pub(crate) mod adapters;
mod executor;
mod hook_module;
mod mcp_mapper;
mod planner;
pub mod yaml;

pub use executor::uncaught as executor_uncaught;

use std::path::Path;

use serde_json::{Map, Value, json};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    ClaudeCode,
    Codex,
    Opencode,
}

/// 원본 `MIGRATE_SOURCES`(= `CANONICAL_SOURCE_ORDER`).
pub const SOURCES: [Source; 3] = [Source::ClaudeCode, Source::Codex, Source::Opencode];

impl Source {
    pub fn id(self) -> &'static str {
        match self {
            Source::ClaudeCode => "claude-code",
            Source::Codex => "codex",
            Source::Opencode => "opencode",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Imported,
    Updated,
    SkippedExists,
    SkippedAbsentSource,
    SkippedUnmappable,
    FailedInvalidSource,
    FailedInvalidDestination,
    FailedIo,
}

/// 원본 `MIGRATION_STATUSES`(보고서 셈 칸 순서).
const STATUSES: [Status; 8] = [
    Status::Imported,
    Status::Updated,
    Status::SkippedExists,
    Status::SkippedAbsentSource,
    Status::SkippedUnmappable,
    Status::FailedInvalidSource,
    Status::FailedInvalidDestination,
    Status::FailedIo,
];

impl Status {
    pub fn id(self) -> &'static str {
        match self {
            Status::Imported => "imported",
            Status::Updated => "updated",
            Status::SkippedExists => "skipped_exists",
            Status::SkippedAbsentSource => "skipped_absent_source",
            Status::SkippedUnmappable => "skipped_unmappable",
            Status::FailedInvalidSource => "failed_invalid_source",
            Status::FailedInvalidDestination => "failed_invalid_destination",
            Status::FailedIo => "failed_io",
        }
    }
    pub fn is_failure(self) -> bool {
        matches!(self, Status::FailedInvalidSource | Status::FailedInvalidDestination | Status::FailedIo)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ItemType {
    Mcp,
    Skill,
    Command,
    Agent,
    Hook,
    Instruction,
    Source,
}

const ITEM_TYPES: [ItemType; 7] = [ItemType::Mcp, ItemType::Skill, ItemType::Command, ItemType::Agent, ItemType::Hook, ItemType::Instruction, ItemType::Source];

impl ItemType {
    pub fn id(self) -> &'static str {
        match self {
            ItemType::Mcp => "mcp",
            ItemType::Skill => "skill",
            ItemType::Command => "command",
            ItemType::Agent => "agent",
            ItemType::Hook => "hook",
            ItemType::Instruction => "instruction",
            ItemType::Source => "source",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Op {
    Create,
    Update,
    Skip,
    Fail,
}

impl Op {
    fn id(self) -> &'static str {
        match self {
            Op::Create => "create",
            Op::Update => "update",
            Op::Skip => "skip",
            Op::Fail => "fail",
        }
    }
}

pub struct Diagnostic {
    pub source: Source,
    pub status: Status,
    pub message: String,
}

pub struct McpCandidate {
    pub source: Source,
    pub name: String,
    pub raw: Value,
}

pub struct SkillCandidate {
    pub source: Source,
    pub slug: String,
    pub content: String,
    pub warnings: Vec<String>,
}

pub struct InstructionCandidate {
    pub source: Source,
    pub name: String,
    pub content: String,
}

pub struct AgentCandidate {
    pub source: Source,
    pub name: String,
    pub content: String,
    pub warnings: Vec<String>,
}

pub struct CommandCandidate {
    pub source: Source,
    pub name: String,
    pub content: String,
}

pub struct HookCandidate {
    pub source: Source,
    pub event: String,
    pub matcher: Option<String>,
    pub command: String,
}

#[derive(Clone)]
pub struct ManualAction {
    pub source: Source,
    pub area: String,
    pub detail: String,
}

#[derive(Default)]
pub struct AdapterResult {
    pub mcp: Vec<McpCandidate>,
    pub skills: Vec<SkillCandidate>,
    pub commands: Vec<CommandCandidate>,
    pub agents: Vec<AgentCandidate>,
    pub hooks: Vec<HookCandidate>,
    pub instructions: Vec<InstructionCandidate>,
    pub diagnostics: Vec<Diagnostic>,
    pub manual: Vec<ManualAction>,
}

/// 계획된 동작 하나(원본 `MigrateAction`). 실행에 필요한 내용(`mcp`·`content`)은 보고서에 나가지 않는다.
#[derive(Clone)]
pub struct Action {
    pub source: Source,
    pub ty: ItemType,
    pub name: Option<String>,
    pub effective_name: Option<String>,
    pub destination: Option<String>,
    pub op: Op,
    pub status: Status,
    pub reason: Option<String>,
    pub warnings: Option<Vec<String>>,
    pub mcp: Option<Value>,
    pub content: Option<String>,
}

impl Action {
    pub fn new(source: Source, ty: ItemType, op: Op, status: Status) -> Self {
        Action { source, ty, name: None, effective_name: None, destination: None, op, status, reason: None, warnings: None, mcp: None, content: None }
    }
}

pub struct Warning {
    pub source: Source,
    pub ty: &'static str,
    pub name: Option<String>,
    pub message: String,
}

pub struct Destinations {
    pub mcp_config_path: String,
    pub skills_dir: String,
    pub commands_dir: String,
    pub agents_dir: String,
    pub hooks_dir: String,
    pub instructions_path: String,
}

pub struct Args {
    pub from: Vec<String>,
    pub project: bool,
    pub force: bool,
    pub dry_run: bool,
    pub json: bool,
}

/// 원본 `resolveSources`. 오류는 `MigrateArgsError` 문구.
pub fn resolve_sources(from: &[String]) -> Result<Vec<Source>, String> {
    if from.is_empty() {
        return Err("No source selected. Use --from <claude-code|codex|opencode|all> (repeatable).".into());
    }
    let mut selected = Vec::new();
    for raw in from {
        let value = crate::migrate::adapters::js_trim(raw).to_lowercase();
        if value == "all" {
            selected.extend(SOURCES);
            continue;
        }
        match SOURCES.iter().find(|s| s.id() == value) {
            Some(s) => selected.push(*s),
            None => return Err(format!("Unknown source \"{raw}\". Valid: claude-code, codex, opencode, all.")),
        }
    }
    Ok(SOURCES.into_iter().filter(|s| selected.contains(s)).collect())
}

// ── 경로(node `path`) ──────────────────────────────────────────────────────────

/// node `path.normalize`(POSIX).
pub fn normalize(p: &str) -> String {
    let absolute = p.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in p.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|l| *l != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let body = parts.join("/");
    if absolute {
        format!("/{body}")
    } else if body.is_empty() {
        ".".into()
    } else {
        body
    }
}

/// node `path.join(a, …parts)`.
pub fn join(base: &str, parts: &[&str]) -> String {
    let mut s = base.to_string();
    for p in parts {
        if !p.is_empty() {
            if !s.is_empty() {
                s.push('/');
            }
            s.push_str(p);
        }
    }
    normalize(&s)
}

/// node `path.resolve(p)`.
pub fn resolve(p: &str) -> String {
    if p.starts_with('/') {
        normalize(p)
    } else {
        let cwd = std::env::current_dir().unwrap_or_default();
        normalize(&format!("{}/{p}", cwd.display()))
    }
}

/// node `path.dirname`.
pub fn dirname(p: &str) -> String {
    let trimmed = p.trim_end_matches('/');
    if trimmed.is_empty() {
        return if p.starts_with('/') { "/".into() } else { ".".into() };
    }
    match trimmed.rfind('/') {
        Some(0) => "/".into(),
        Some(i) => trimmed[..i].to_string(),
        None => ".".into(),
    }
}

/// node `path.basename`.
pub fn basename(p: &str) -> String {
    let trimmed = p.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or("").to_string()
}

/// node `path.relative(from, to)`(둘 다 절대 경로로 풀어서).
pub fn relative(from: &str, to: &str) -> String {
    let from = resolve(from);
    let to = resolve(to);
    let f: Vec<&str> = from.split('/').filter(|s| !s.is_empty()).collect();
    let t: Vec<&str> = to.split('/').filter(|s| !s.is_empty()).collect();
    let common = f.iter().zip(&t).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<&str> = std::iter::repeat_n("..", f.len() - common).collect();
    parts.extend(&t[common..]);
    parts.join("/")
}

/// node 오류 문구(`ENOENT: no such file or directory, lstat '/x'`).
pub fn io_message(e: &std::io::Error, syscall: &str, path: &str) -> String {
    let (code, desc) = match e.raw_os_error() {
        Some(libc::ENOENT) => ("ENOENT", "no such file or directory"),
        Some(libc::EACCES) => ("EACCES", "permission denied"),
        Some(libc::EPERM) => ("EPERM", "operation not permitted"),
        Some(libc::ENOTDIR) => ("ENOTDIR", "not a directory"),
        Some(libc::EISDIR) => ("EISDIR", "illegal operation on a directory"),
        Some(libc::ELOOP) => ("ELOOP", "too many symbolic links encountered"),
        Some(libc::EEXIST) => ("EEXIST", "file already exists"),
        Some(libc::ENOSPC) => ("ENOSPC", "no space left on device"),
        Some(libc::EROFS) => ("EROFS", "read-only file system"),
        _ => return e.to_string(),
    };
    format!("{code}: {desc}, {syscall} '{path}'")
}

pub fn is_enoent(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound
}

// ── 실행 ───────────────────────────────────────────────────────────────────

fn destinations(project: bool, cwd: &Path, agent_dir: &Path) -> Destinations {
    let root = if project { gjc_session::Paths::project_agent_dir(cwd) } else { agent_dir.to_path_buf() };
    let root = normalize(&root.to_string_lossy());
    Destinations {
        mcp_config_path: join(&root, &["mcp.json"]),
        skills_dir: join(&root, &["skills"]),
        commands_dir: join(&root, &["commands"]),
        agents_dir: join(&root, &["agents"]),
        hooks_dir: join(&root, &["hooks"]),
        instructions_path: join(&root, &["AGENTS.md"]),
    }
}

pub struct Report {
    pub ok: bool,
    pub json: Value,
    pub human: String,
}

/// 원본 `runMigrate` + 보고서 만들기. 인자 오류는 `Err`(종료 2).
pub fn run(args: &Args, cwd: &Path, home: &Path, agent_dir: &Path) -> Result<Report, String> {
    let sources = resolve_sources(&args.from)?;
    let dest = destinations(args.project, cwd, agent_dir);
    let home = normalize(&home.to_string_lossy());
    let cwd_s = normalize(&cwd.to_string_lossy());
    let results: Vec<AdapterResult> = sources.iter().map(|s| adapters::collect(*s, &home, &cwd_s, args.project)).collect();
    let plan = planner::plan(&results, &dest, args.force);
    let actions = if args.dry_run { plan.actions } else { executor::execute(plan.actions, args.project, &home) };
    Ok(build_report(&actions, &plan.warnings, &plan.manual, &sources, &dest, args))
}

fn counts_json(counts: &[usize; 8]) -> Value {
    let mut m = Map::new();
    for (i, s) in STATUSES.iter().enumerate() {
        m.insert(s.id().into(), json!(counts[i]));
    }
    Value::Object(m)
}

fn status_index(s: Status) -> usize {
    STATUSES.iter().position(|x| *x == s).unwrap_or(0)
}

fn summarize(counts: &[usize; 8]) -> String {
    let parts: Vec<String> = STATUSES.iter().enumerate().filter(|(i, _)| counts[*i] > 0).map(|(i, s)| format!("{}={}", s.id(), counts[i])).collect();
    if parts.is_empty() { "nothing".into() } else { parts.join(", ") }
}

/// 원본 `buildReport` + `renderHuman`.
fn build_report(actions: &[Action], warnings: &[Warning], manual: &[ManualAction], sources: &[Source], dest: &Destinations, args: &Args) -> Report {
    let mut total = [0usize; 8];
    let mut by_type = [[0usize; 8]; 7];
    let mut by_source = vec![[0usize; 8]; sources.len()];
    let mut ok = true;
    for a in actions {
        let si = status_index(a.status);
        total[si] += 1;
        let ti = ITEM_TYPES.iter().position(|t| *t == a.ty).unwrap_or(0);
        by_type[ti][si] += 1;
        if let Some(pos) = sources.iter().position(|s| *s == a.source) {
            by_source[pos][si] += 1;
        }
        if a.status.is_failure() {
            ok = false;
        }
    }
    let mut by_type_json = Map::new();
    for (i, t) in ITEM_TYPES.iter().enumerate() {
        by_type_json.insert(t.id().into(), counts_json(&by_type[i]));
    }
    let mut by_source_json = Map::new();
    for (i, s) in sources.iter().enumerate() {
        by_source_json.insert(s.id().into(), counts_json(&by_source[i]));
    }
    let action_json: Vec<Value> = actions
        .iter()
        .map(|a| {
            let mut m = Map::new();
            m.insert("source".into(), json!(a.source.id()));
            m.insert("type".into(), json!(a.ty.id()));
            if let Some(n) = &a.name {
                m.insert("name".into(), json!(n));
            }
            if let Some(n) = &a.effective_name {
                m.insert("effectiveName".into(), json!(n));
            }
            if let Some(d) = &a.destination {
                m.insert("destination".into(), json!(d));
            }
            m.insert("operation".into(), json!(a.op.id()));
            m.insert("status".into(), json!(a.status.id()));
            if let Some(r) = &a.reason {
                m.insert("reason".into(), json!(r));
            }
            if let Some(w) = &a.warnings {
                m.insert("warnings".into(), json!(w));
            }
            Value::Object(m)
        })
        .collect();
    let manual_json: Vec<Value> = manual.iter().map(|m| json!({"source": m.source.id(), "area": m.area, "detail": m.detail})).collect();
    let warning_json: Vec<Value> = warnings
        .iter()
        .map(|w| {
            let mut m = Map::new();
            m.insert("source".into(), json!(w.source.id()));
            m.insert("type".into(), json!(w.ty));
            if let Some(n) = &w.name {
                m.insert("name".into(), json!(n));
            }
            m.insert("message".into(), json!(w.message));
            Value::Object(m)
        })
        .collect();
    let report = json!({
        "ok": ok,
        "dryRun": args.dry_run,
        "project": args.project,
        "force": args.force,
        "sources": sources.iter().map(|s| s.id()).collect::<Vec<_>>(),
        "destinations": {
            "mcpConfigPath": dest.mcp_config_path,
            "skillsDir": dest.skills_dir,
            "commandsDir": dest.commands_dir,
            "agentsDir": dest.agents_dir,
            "hooksDir": dest.hooks_dir,
            "instructionsPath": dest.instructions_path,
        },
        "summary": {"total": counts_json(&total), "byType": by_type_json, "bySource": by_source_json},
        "manualActions": manual_json,
        "actions": action_json,
        "warnings": warning_json,
    });

    let mut lines: Vec<String> = Vec::new();
    let mode = if args.dry_run { " (dry-run)" } else { "" };
    lines.push(format!("gjc migrate{mode}: {}", if ok { "ok" } else { "completed with failures" }));
    let src_list = sources.iter().map(|s| s.id()).collect::<Vec<_>>().join(", ");
    lines.push(format!("Sources: {}", if src_list.is_empty() { "none" } else { &src_list }));
    lines.push(format!(
        "Destination: mcp={} skills={} commands={} agents={} hooks={} instructions={}",
        dest.mcp_config_path, dest.skills_dir, dest.commands_dir, dest.agents_dir, dest.hooks_dir, dest.instructions_path
    ));
    lines.push(String::new());
    lines.push(format!("MCP:    {}", summarize(&by_type[0])));
    lines.push(format!("Skills: {}", summarize(&by_type[1])));
    lines.push(format!("Commands: {}", summarize(&by_type[2])));
    lines.push(format!("Agents: {}", summarize(&by_type[3])));
    lines.push(format!("Hooks:  {}", summarize(&by_type[4])));
    lines.push(format!("Instructions: {}", summarize(&by_type[5])));
    let reason = |a: &Action| a.reason.as_ref().map(|r| format!(" ({r})")).unwrap_or_default();
    let name = |a: &Action| a.name.clone().unwrap_or_default();
    let section = |lines: &mut Vec<String>, ty: ItemType, title: &str, fmt: &dyn Fn(&Action) -> String| {
        let list: Vec<&Action> = actions.iter().filter(|a| a.ty == ty).collect();
        if !list.is_empty() {
            lines.push(title.to_string());
            for a in list {
                lines.push(fmt(a));
            }
        }
    };
    section(&mut lines, ItemType::Command, "Slash commands:", &|a| format!("  - [{}] /{}: {}{}", a.source.id(), name(a), a.status.id(), reason(a)));
    section(&mut lines, ItemType::Agent, "Subagents:", &|a| format!("  - [{}] {}: {}{}", a.source.id(), name(a), a.status.id(), reason(a)));
    section(&mut lines, ItemType::Hook, "Hooks:", &|a| format!("  - [{}] {}: {}{}", a.source.id(), name(a), a.status.id(), reason(a)));
    section(&mut lines, ItemType::Instruction, "Instruction files:", &|a| {
        format!("  - [{}] {}: {}{}", a.source.id(), a.name.clone().unwrap_or_else(|| "AGENTS.md".into()), a.status.id(), reason(a))
    });
    if by_type[6].iter().any(|n| *n > 0) {
        lines.push(format!("Source: {}", summarize(&by_type[6])));
    }
    let failures: Vec<&Action> = actions.iter().filter(|a| a.status.is_failure()).collect();
    if !failures.is_empty() {
        lines.push(String::new());
        lines.push("Failures:".into());
        for f in failures {
            lines.push(format!("  - [{}] {} {}: {}{}", f.source.id(), f.ty.id(), name(f), f.status.id(), reason(f)));
        }
    }
    if !manual.is_empty() {
        lines.push(String::new());
        lines.push("Manual actions:".into());
        for m in manual {
            lines.push(format!("  - [{}] {}: {}", m.source.id(), m.area, m.detail));
        }
    }
    if !warnings.is_empty() {
        lines.push(String::new());
        lines.push("Warnings:".into());
        for w in warnings {
            lines.push(format!("  - [{}] {} {}: {}", w.source.id(), w.ty, w.name.clone().unwrap_or_default(), w.message));
        }
    }
    Report { ok, json: report, human: lines.join("\n") }
}


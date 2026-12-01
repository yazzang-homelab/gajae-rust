//! 계획된 동작 실행(원본 `migrate/executor.ts`의 `executeActions`).
//!
//! 만들기·갱신만 수행하고 다시 계획하지 않는다. 쓰기는 트랜잭션이 아니다: 실패한 동작만 `failed_io`로 바뀌고
//! 이미 쓴 것은 남으며 나머지는 계속 돈다. 목적지 상위 폴더는 심볼릭 링크를 따르지 않고 확인한다.

use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

use super::{Action, ItemType, Op, Status, basename, dirname, io_message, is_enoent, join, relative, resolve};

/// 원본에서 처리 안 된 예외로 끝나는 경우: Bun 첫 줄과 같은 문구를 내고 종료 1.
pub fn uncaught(message: &str) -> ! {
    eprintln!("\n[Uncaught Exception] Error: {message}");
    std::process::exit(1)
}

struct WriteError {
    message: String,
    eexist: bool,
}

impl From<String> for WriteError {
    fn from(message: String) -> Self {
        WriteError { message, eexist: false }
    }
}

/// 원본 `ensureRealDirectoryPathNoFollow`.
fn ensure_real_dir(directory: &str, trusted_base: &str, label: &str, create_missing: bool, mode: Option<u32>) -> Result<(), String> {
    let base = resolve(trusted_base);
    let dir = resolve(directory);
    let rel = relative(&base, &dir);
    if rel == ".." || rel.starts_with("../") || rel.starts_with('/') {
        return Err(format!("{label} escapes trusted base: {dir}"));
    }
    let meta = std::fs::metadata(&base).map_err(|e| io_message(&e, "stat", &base))?;
    if !meta.is_dir() {
        return Err(format!("{label} base is not a directory: {base}"));
    }
    let mut current = base;
    for part in rel.split('/').filter(|p| !p.is_empty() && *p != ".") {
        current = join(&current, &[part]);
        match std::fs::symlink_metadata(&current) {
            Ok(m) => {
                if !m.is_dir() || m.file_type().is_symlink() {
                    return Err(format!("{label} ancestor is not a real directory: {current}"));
                }
            }
            Err(e) if is_enoent(&e) => {
                if !create_missing {
                    return Ok(());
                }
                let mut builder = std::fs::DirBuilder::new();
                builder.mode(mode.unwrap_or(0o777));
                builder.create(&current).map_err(|e| io_message(&e, "mkdir", &current))?;
                let m = std::fs::symlink_metadata(&current).map_err(|e| io_message(&e, "lstat", &current))?;
                if !m.is_dir() || m.file_type().is_symlink() {
                    return Err(format!("{label} ancestor is not a real directory: {current}"));
                }
            }
            Err(e) => return Err(io_message(&e, "lstat", &current)),
        }
    }
    Ok(())
}

fn write_no_follow(destination: &str, content: &str, create_only: bool) -> Result<(), WriteError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).mode(0o666).custom_flags(libc::O_NOFOLLOW);
    if create_only {
        opts.create_new(true);
    } else {
        opts.create(true).truncate(true);
    }
    let mut file = opts.open(destination).map_err(|e| WriteError { eexist: e.kind() == std::io::ErrorKind::AlreadyExists, message: io_message(&e, "open", destination) })?;
    std::io::Write::write_all(&mut file, content.as_bytes()).map_err(|e| WriteError::from(io_message(&e, "write", destination)))
}

/// 원본 `trustedSkillDestinationBase`.
fn trusted_skill_base(destination: &str) -> String {
    let skill_dir = dirname(&resolve(destination));
    let skills_root = dirname(&skill_dir);
    let scope_root = dirname(&skills_root);
    if basename(&scope_root) == ".gjc" { dirname(&scope_root) } else { scope_root }
}

/// 원본 `ensureInstructionDirectory`.
fn ensure_instruction_dir(directory: &str, project: bool, home: &str, label: &str) -> Result<(), String> {
    let mut trusted = dirname(directory);
    if !project {
        let home = resolve(home);
        let dir = resolve(directory);
        let rel = relative(&home, &dir);
        if rel.is_empty() || (rel != ".." && !rel.starts_with("../") && !rel.starts_with('/')) {
            trusted = home;
        } else {
            let mut current = dirname(&dir);
            loop {
                match std::fs::symlink_metadata(&current) {
                    Ok(m) => {
                        if !m.is_dir() || m.file_type().is_symlink() {
                            return Err(format!("user {label} ancestor is not a real directory: {current}"));
                        }
                        trusted = current;
                        break;
                    }
                    Err(e) if is_enoent(&e) => {
                        let parent = dirname(&current);
                        if parent == current {
                            return Err(io_message(&e, "lstat", &current));
                        }
                        current = parent;
                    }
                    Err(e) => return Err(io_message(&e, "lstat", &current)),
                }
            }
        }
    }
    ensure_real_dir(directory, &trusted, label, true, Some(0o700))
}

/// 프로젝트 범위 명령·에이전트 목적지: `<agentRoot>/<kind>/…`의 각 층을 0o700으로 만든다.
fn ensure_project_tree(agent_root: &str, kind_root: &str, destination_dir: &str, label: &str) -> Result<(), String> {
    ensure_real_dir(agent_root, &dirname(agent_root), label, true, Some(0o700))?;
    ensure_real_dir(kind_root, agent_root, label, true, Some(0o700))?;
    ensure_real_dir(destination_dir, kind_root, label, true, Some(0o700))
}

fn execute_one(action: &Action, project: bool, home: &str) -> Result<(), WriteError> {
    let Some(destination) = action.destination.as_deref() else { return Ok(()) };
    let create_only = action.op == Op::Create;
    match action.ty {
        ItemType::Mcp => {
            let (Some(config), Some(name)) = (&action.mcp, &action.name) else { return Ok(()) };
            if project {
                let dir = dirname(destination);
                ensure_real_dir(&dir, &dirname(&resolve(&dir)), "mcp destination", false, None)?;
            }
            crate::subcmd::mcp_store::upsert_server(Path::new(destination), name, config.clone(), action.op == Op::Update)
                .map_err(|e| WriteError::from(e.strip_prefix("Error: ").unwrap_or(&e).to_string()))?;
            Ok(())
        }
        ItemType::Skill => {
            let Some(content) = &action.content else { return Ok(()) };
            ensure_real_dir(&dirname(destination), &trusted_skill_base(destination), "skill destination", true, None)?;
            write_no_follow(destination, content, false)
        }
        ItemType::Instruction => {
            let Some(content) = &action.content else { return Ok(()) };
            ensure_instruction_dir(&dirname(destination), project, home, "instruction destination")?;
            write_no_follow(destination, content, false)
        }
        ItemType::Hook => {
            let Some(content) = &action.content else { return Ok(()) };
            ensure_instruction_dir(&dirname(destination), false, home, "hook destination")?;
            write_no_follow(destination, content, create_only)
        }
        ItemType::Agent => {
            let Some(content) = &action.content else { return Ok(()) };
            let dir = dirname(destination);
            if project {
                let agents_root = dirname(&dir);
                ensure_project_tree(&dirname(&agents_root), &agents_root, &dir, "agent destination")?;
            } else {
                ensure_instruction_dir(&dir, false, home, "agent destination")?;
            }
            write_no_follow(destination, content, create_only)
        }
        ItemType::Command => {
            let (Some(content), Some(name)) = (&action.content, &action.name) else { return Ok(()) };
            let dir = dirname(destination);
            if project {
                let mut commands_root = dir.clone();
                for _ in 1..name.split(':').count() {
                    commands_root = dirname(&commands_root);
                }
                ensure_project_tree(&dirname(&commands_root), &commands_root, &dir, "slash command destination")?;
            } else {
                ensure_instruction_dir(&dir, false, home, "slash command destination")?;
            }
            write_no_follow(destination, content, create_only)
        }
        ItemType::Source => Ok(()),
    }
}

pub fn execute(actions: Vec<Action>, project: bool, home: &str) -> Vec<Action> {
    actions
        .into_iter()
        .map(|action| {
            if action.op != Op::Create && action.op != Op::Update {
                return action;
            }
            match execute_one(&action, project, home) {
                Ok(()) => action,
                Err(e) if matches!(action.ty, ItemType::Command | ItemType::Agent) && action.op == Op::Create && e.eexist => Action {
                    op: Op::Skip,
                    status: Status::SkippedExists,
                    reason: Some("destination appeared after planning; refusing to overwrite it".into()),
                    ..action
                },
                Err(e) => Action { op: Op::Fail, status: Status::FailedIo, reason: Some(format!("write failed: {}", e.message)), ..action },
            }
        })
        .collect()
}

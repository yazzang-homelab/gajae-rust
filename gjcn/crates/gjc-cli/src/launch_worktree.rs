//! `-w`·`--worktree`: 시작 전에 관리되는 git worktree를 준비하고 세션이 그 폴더를 cwd로 쓰게 한다.
//! 원본 `gjc-runtime/launch-worktree.ts`(인자 해석·계획·준비·되돌리기·의존성)와 `commands/launch.ts`(시작 흐름)를 옮겼다.
//!
//! 흐름(원본 `commands/launch.ts` `run`): 인자에서 worktree 선택자를 걷어 계획을 세우고(`plan`), 같은 경로를 겨냥한
//! 다른 시작과 겹치지 않게 예약 파일을 쓰고(`launch_worktree_reservation`), 세션 색인에서 그 worktree를 쥔 세션이 없는지 보고,
//! worktree를 만들거나 재사용한 뒤(`ensure`) 의존성(`node_modules`)을 맞추고 그 폴더로 `chdir`한다.
//! 예약은 호스트 모드에서 `host_registered`가 색인에 덧붙은 뒤(`host_index.rs`) 또는 시작이 끝날 때 풀린다.
//!
//! 범위 밖(원본에는 있음): `--tmux`와 엮인 시작(`launch-tmux.ts`)은 `main.rs`에서 원본과 같은 자리에서 거절한다.
//! 취소 가능한 준비(`ensureLaunchWorktreeCancellable`·`*Cancellable`)는 브로커 수명 주기 전용이라 옮기지 않았다.
//! 차이: 원본은 `process.chdir` 뒤 `setProjectDir(launch.cwd)`로 논리 경로를 쓰지만, 여기서는 `current_dir()`(실제 경로)를 쓴다.

use regex::Regex;
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

/// 원본 `GjcLaunchWorktreeMode`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mode {
    Disabled,
    Detached,
    Named(String),
}

/// 원본 `ParsedLaunchWorktreeMode`.
#[derive(Debug)]
pub struct Parsed {
    pub mode: Mode,
    pub remaining: Vec<String>,
}

/// 원본 `GjcLaunchWorktreePlan`.
#[derive(Clone, Debug)]
pub struct Plan {
    pub repo_root: PathBuf,
    pub worktree_path: PathBuf,
    pub detached: bool,
    pub base_ref: String,
    pub branch_name: Option<String>,
}

/// 원본 `GjcLaunchWorktreeResult`.
#[derive(Clone, Debug)]
pub struct Ensured {
    pub plan: Plan,
    pub created: bool,
    pub reused: bool,
    pub created_branch: bool,
    /// 재사용한 worktree에 커밋 안 된 변경이 있는가(원본은 결과에만 싣고 막지 않는다).
    #[allow(dead_code)]
    pub dirty: bool,
}

#[derive(Clone, Debug)]
struct Entry {
    path: PathBuf,
    head: String,
    branch_ref: Option<String>,
    detached: bool,
}

// ───────────────────────── 경로·문자열 도우미 ─────────────────────────

/// Node `path.resolve(...)`: 뒤쪽 절대 경로가 앞을 덮고 `.`·`..`을 정리한다(심볼릭 링크는 건드리지 않는다).
pub fn js_resolve(base: &Path, rel: &str) -> PathBuf {
    let joined = if Path::new(rel).is_absolute() { PathBuf::from(rel) } else { base.join(rel) };
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    if out.as_os_str().is_empty() { PathBuf::from("/") } else { out }
}

fn resolve_from_cwd(path: &str) -> PathBuf {
    js_resolve(&std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")), path)
}

/// 원본 `lexicalPathInsideRepository`/`path.relative` 판정: `target`이 `base` 아래(같은 곳 포함)인가.
fn lexically_inside(base: &Path, target: &Path) -> bool {
    js_resolve(Path::new("/"), &target.to_string_lossy()).starts_with(js_resolve(Path::new("/"), &base.to_string_lossy()))
}

/// 원본 `sanitizeWorktreeDiagnostic`: 비밀·URL을 가리고 512 UTF-16 단위로 자른다.
pub fn sanitize_diagnostic(value: &str) -> String {
    let query = Regex::new(r"(?iu)([?&](?:token|secret|password|key|api[_-]?key)=[^\s&]*)").expect("정규식");
    let secret = Regex::new(r"(?iu)(^|[^\p{L}\p{N}_-])[\p{L}\p{N}_-]*(?:token|secret|password|api[_-]?key|key|credential|auth)\s*[=:]\s*[^\s,;]+").expect("정규식");
    let url = Regex::new(r"(?iu)\b(?:https?|wss?)://[^\s]+").expect("정규식");
    let step1 = query.replace_all(value, "[redacted-query]");
    let step2 = secret.replace_all(&step1, "${1}[redacted-secret]");
    let step3 = url.replace_all(&step2, "[redacted-url]");
    let mut units = 0usize;
    let mut out = String::new();
    for ch in step3.chars() {
        units += ch.len_utf16();
        if units > 512 {
            break;
        }
        out.push(ch);
    }
    out
}

/// 원본 `sanitizePathToken`: 소문자·영숫자만 남긴 읽을 수 있는 접두 + 값의 sha256 앞 8자.
pub fn sanitize_path_token(value: &str) -> String {
    let lower = value.to_lowercase();
    let mut readable = String::new();
    let mut pending_dash = false;
    for ch in lower.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            if pending_dash && !readable.is_empty() {
                readable.push('-');
            }
            pending_dash = false;
            readable.push(ch);
        } else {
            pending_dash = true;
        }
    }
    let prefix = if readable.is_empty() { "default".to_string() } else { readable };
    let digest = Sha256::digest(value.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("{prefix}-{}", &hex[..8])
}

fn format_bucket_path(bucket: &Path) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let shown = gjc_session::prompt::shorten_path(&bucket.to_string_lossy(), home.as_deref());
    serde_json::to_string(&shown).unwrap_or_default()
}

// ───────────────────────── git 실행 ─────────────────────────

fn git_output(cwd: Option<&Path>, args: &[&str]) -> Option<std::process::Output> {
    let mut command = Command::new("git");
    command.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    command.output().ok()
}

/// 원본 `runGit`: 성공하면 trim한 stdout, 실패하면 가린 stderr(없으면 `git <인자> failed`)를 오류로 낸다.
fn run_git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    match git_output(Some(cwd), args) {
        Some(out) if out.status.success() => Ok(String::from_utf8_lossy(&out.stdout).trim().to_string()),
        Some(out) => {
            let stderr = sanitize_diagnostic(String::from_utf8_lossy(&out.stderr).trim());
            Err(if stderr.is_empty() { format!("git {} failed", args.join(" ")) } else { stderr })
        }
        None => Err(format!("git {} failed", args.join(" "))),
    }
}

/// 원본 `tryRunGit`.
fn try_run_git(cwd: &Path, args: &[&str]) -> Option<String> {
    git_output(Some(cwd), args).filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

fn git_succeeds(cwd: Option<&Path>, args: &[&str]) -> bool {
    git_output(cwd, args).is_some_and(|o| o.status.success())
}

fn branch_exists(repo_root: &Path, branch: &str) -> bool {
    git_succeeds(Some(repo_root), &["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")])
}

/// 원본 `validateBranchName`: 오류는 가리지 않은 trim한 stderr.
fn validate_branch_name(repo_root: &Path, branch: &str) -> Result<(), String> {
    let out = git_output(Some(repo_root), &["check-ref-format", "--branch", branch]);
    match out {
        Some(o) if o.status.success() => Ok(()),
        Some(o) => {
            let stderr = String::from_utf8_lossy(&o.stderr).trim().to_string();
            Err(if stderr.is_empty() { format!("invalid_worktree_branch:{branch}") } else { stderr })
        }
        None => Err(format!("invalid_worktree_branch:{branch}")),
    }
}

// ───────────────────────── 인자 해석 ─────────────────────────

/// 원본 `resolveOptionalWorktreeName`: 바로 뒤 위치 인자가 유효한 ref 이름일 때만 브랜치 이름으로 삼는다.
fn optional_worktree_name(args: &[String], index: usize) -> (Option<String>, usize) {
    let Some(next) = args.get(index + 1).filter(|n| !n.is_empty()) else { return (None, index) };
    if next == "--" || next.starts_with('-') {
        return (None, index);
    }
    let trimmed = next.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return (None, index);
    }
    if git_succeeds(None, &["check-ref-format", "--branch", trimmed]) { (Some(trimmed.to_string()), index + 1) } else { (None, index) }
}

fn mode_from_inline(name: &str) -> Mode {
    let name = name.trim();
    if name.is_empty() { Mode::Detached } else { Mode::Named(name.to_string()) }
}

/// 원본 `parseLaunchWorktreeMode`: 마지막 선택자가 이긴다. `--` 뒤는 그대로 남긴다.
pub fn parse_mode(args: &[String]) -> Parsed {
    let mut mode = Mode::Disabled;
    let mut remaining = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            remaining.extend(args[index..].iter().cloned());
            break;
        }
        if arg == "--worktree" || arg == "-w" {
            let (name, next) = optional_worktree_name(args, index);
            mode = name.map_or(Mode::Detached, Mode::Named);
            index = next + 1;
            continue;
        }
        if let Some(name) = arg.strip_prefix("--worktree=") {
            mode = mode_from_inline(name);
        } else if let Some(name) = arg.strip_prefix("-w=") {
            mode = mode_from_inline(name);
        } else if arg.starts_with("-w") && arg.len() > 2 {
            mode = mode_from_inline(&arg[2..]);
        } else {
            remaining.push(arg.to_string());
        }
        index += 1;
    }
    Parsed { mode, remaining }
}

// ───────────────────────── worktree 묶음 폴더 ─────────────────────────

/// 저장소의 시작 worktree를 모아 둘 폴더를 바꾸는 환경 변수(원본 `WORKTREE_BUCKET_ENV`).
const WORKTREE_BUCKET_ENV: &str = "GJC_WORKTREE_DIR";
const REPO_NAME_PLACEHOLDER: &str = "{repo}";
const DEFAULT_WORKTREE_BUCKET: &str = "{repo}/.worktrees";
/// 시작기가 미리 심어 둘 수 있는 설정 폴더. `git worktree add`는 비어 있지 않은 대상을 거절하므로 옮겨 두었다 되돌린다.
const PRE_WORKTREE_GJC_DIR: &str = ".gjc";

/// 원본 `resolveWorktreeBucketForPath`.
pub fn resolve_bucket_for_path(repo_root: &Path, env_value: Option<&str>, home: &Path) -> PathBuf {
    let configured = env_value.map(str::trim).filter(|v| !v.is_empty());
    let template = configured.unwrap_or(DEFAULT_WORKTREE_BUCKET);
    let template = if template == "~" {
        home.to_string_lossy().into_owned()
    } else if let Some(rest) = template.strip_prefix("~/") {
        home.join(rest).to_string_lossy().into_owned()
    } else {
        template.to_string()
    };
    let name = repo_root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    js_resolve(repo_root.parent().unwrap_or(Path::new("/")), &template.replace(REPO_NAME_PLACEHOLDER, &name))
}

/// 원본 `trustedWorktreeBucketEnv`: 이 구현은 프로젝트 `.env`를 환경에 싣지 않으므로 운영자가 준 값만 남는다.
fn trusted_bucket_env() -> Option<String> {
    std::env::var(WORKTREE_BUCKET_ENV).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn resolve_bucket(repo_root: &Path) -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"));
    resolve_bucket_for_path(repo_root, trusted_bucket_env().as_deref(), &home)
}

fn error_code(error: &std::io::Error) -> Option<&'static str> {
    use std::io::ErrorKind::*;
    match (error.kind(), error.raw_os_error()) {
        (NotFound, _) => Some("ENOENT"),
        (_, Some(libc::ENOTDIR)) => Some("ENOTDIR"),
        (_, Some(libc::ELOOP)) => Some("ELOOP"),
        (AlreadyExists, _) => Some("EEXIST"),
        (PermissionDenied, _) => Some("EACCES"),
        _ => None,
    }
}

fn code_suffix(error: &std::io::Error) -> String {
    error_code(error).map(|c| format!(" ({c})")).unwrap_or_default()
}

fn outside_repo(repo_real: &Path, real: &Path) -> bool {
    !real.starts_with(repo_real)
}

fn throw_if_bucket_realpath_escapes(repo_root: &Path, bucket: &Path) -> Result<(), String> {
    let real_bucket = match fs::canonicalize(bucket) {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    let repo_real = fs::canonicalize(repo_root).map_err(|e| e.to_string())?;
    if outside_repo(&repo_real, &real_bucket) {
        return Err([
            "worktree_bucket_escapes_repository".to_string(),
            "The GJC launch worktree bucket resolves outside the repository.".into(),
            format!("Path: {}", format_bucket_path(bucket)),
            "Safe remediation: replace the path with a real directory inside the repository, or set GJC_WORKTREE_DIR to a directory outside the repository. GJC did not create a worktree.".into(),
        ].join("\n"));
    }
    Ok(())
}

/// 원본 `ensureRepositoryBucketIgnored`: 저장소 안의 묶음 폴더는 git이 무시해야 한다.
fn ensure_bucket_ignored(repo_root: &Path, bucket: &Path) -> Result<(), String> {
    let relative = js_relative(repo_root, bucket);
    if relative == ".." || relative.starts_with("../") || Path::new(&relative).is_absolute() {
        return Ok(());
    }
    throw_if_bucket_realpath_escapes(repo_root, bucket)?;
    let probe = Path::new(&relative).join(".gjc-worktree-probe").to_string_lossy().into_owned();
    for candidate in [relative.as_str(), probe.as_str()] {
        if git_succeeds(Some(repo_root), &["check-ignore", "--quiet", "--", candidate]) {
            return Ok(());
        }
    }
    Err([
        "worktree_bucket_not_ignored".to_string(),
        "The GJC launch worktree bucket is inside the repository but is not ignored by Git.".into(),
        format!("Path: {}", format_bucket_path(bucket)),
        format!("Safe remediation: add /{} to {}, then relaunch.", relative, repo_root.join(".gitignore").display()),
    ].join("\n"))
}

/// Node `path.relative(from, to)`(둘 다 절대 경로).
fn js_relative(from: &Path, to: &Path) -> String {
    let (from, to) = (js_resolve(Path::new("/"), &from.to_string_lossy()), js_resolve(Path::new("/"), &to.to_string_lossy()));
    let (from, to): (Vec<_>, Vec<_>) = (from.components().collect(), to.components().collect());
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<String> = from[common..].iter().map(|_| "..".to_string()).collect();
    parts.extend(to[common..].iter().map(|c| c.as_os_str().to_string_lossy().into_owned()));
    parts.join("/")
}

// ───────────────────────── 묶음 폴더 점검 ─────────────────────────

fn broken_symlink_error(bucket: &Path) -> String {
    [
        "worktree_bucket_broken_symlink".to_string(),
        "The GJC launch worktree bucket is a symbolic link whose target cannot be resolved; it may be unmounted or offloaded cold storage.".into(),
        format!("Path: {}", format_bucket_path(bucket)),
        "Safe remediation: restore or remount the link target, or inspect and remove the dangling link with platform-appropriate filesystem tools, then relaunch. GJC did not delete or replace the entry.".into(),
    ].join("\n")
}

fn bucket_not_directory_error(bucket: &Path, symlink_target: bool) -> String {
    [
        "worktree_bucket_not_directory".to_string(),
        if symlink_target { "The GJC launch worktree bucket is a symbolic link whose target is not a directory.".into() } else { "The GJC launch worktree bucket path exists but is not a directory.".to_string() },
        format!("Path: {}", format_bucket_path(bucket)),
        "Safe remediation: inspect the obstructing entry and move or remove it with platform-appropriate filesystem tools, then relaunch. GJC did not delete or replace the entry.".into(),
    ].join("\n")
}

/// 원본 `inspectBucketDir`: 없으면 `false`, 쓸 수 있으면 `true`, 아니면 오류 문구.
fn inspect_bucket_dir(bucket: &Path) -> Result<bool, String> {
    let entry = match fs::symlink_metadata(bucket) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err([
                "worktree_bucket_inspection_failed".to_string(),
                format!("GJC could not inspect the launch worktree bucket{}.", code_suffix(&e)),
                format!("Path: {}", format_bucket_path(bucket)),
                "Safe remediation: verify that the bucket parent is accessible, then relaunch. GJC did not modify the entry.".into(),
            ].join("\n"));
        }
    };
    if entry.is_dir() {
        return Ok(true);
    }
    if !entry.file_type().is_symlink() {
        return Err(bucket_not_directory_error(bucket, false));
    }
    match fs::metadata(bucket) {
        Ok(target) if target.is_dir() => Ok(true),
        Ok(_) => Err(bucket_not_directory_error(bucket, true)),
        Err(e) if matches!(error_code(&e), Some("ENOENT" | "ENOTDIR" | "ELOOP")) => Err(broken_symlink_error(bucket)),
        Err(e) => Err([
            "worktree_bucket_target_inspection_failed".to_string(),
            format!("GJC could not inspect the launch worktree bucket link target{}.", code_suffix(&e)),
            format!("Path: {}", format_bucket_path(bucket)),
            "Safe remediation: verify that the link target is accessible, then relaunch. GJC did not modify the link.".into(),
        ].join("\n")),
    }
}

fn ensure_bucket_dir_usable(bucket: &Path) -> Result<(), String> {
    inspect_bucket_dir(bucket)?;
    if let Err(e) = fs::create_dir_all(bucket) {
        inspect_bucket_dir(bucket)?;
        return Err([
            "worktree_bucket_create_failed".to_string(),
            format!("GJC could not create or reuse the launch worktree bucket{}.", code_suffix(&e)),
            format!("Path: {}", format_bucket_path(bucket)),
            "Safe remediation: verify parent permissions and bucket accessibility, then relaunch. GJC did not delete or replace any entry.".into(),
        ].join("\n"));
    }
    if !inspect_bucket_dir(bucket)? {
        return Err([
            "worktree_bucket_changed_during_preflight".to_string(),
            "The GJC launch worktree bucket disappeared while launch was preparing it.".into(),
            format!("Path: {}", format_bucket_path(bucket)),
            "Safe remediation: stabilize the bucket mount or parent directory, then relaunch. GJC did not delete or replace any entry.".into(),
        ].join("\n"));
    }
    Ok(())
}

// ───────────────────────── git worktree 목록 ─────────────────────────

fn list_worktrees(repo_root: &Path) -> Result<Vec<Entry>, String> {
    let raw = run_git(repo_root, &["worktree", "list", "--porcelain"])?;
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let mut entries = Vec::new();
    for chunk in raw.replace("\r\n", "\n").split("\n\n") {
        let lines: Vec<&str> = chunk.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        let worktree = lines.iter().find_map(|l| l.strip_prefix("worktree "));
        let head = lines.iter().find_map(|l| l.strip_prefix("HEAD "));
        let branch = lines.iter().find_map(|l| l.strip_prefix("branch "));
        let (Some(worktree), Some(head)) = (worktree, head) else { continue };
        entries.push(Entry {
            path: resolve_from_cwd(worktree),
            head: head.trim().to_string(),
            branch_ref: branch.map(|b| b.trim().to_string()),
            detached: lines.contains(&"detached") || branch.is_none(),
        });
    }
    Ok(entries)
}

fn find_worktree_by_path<'a>(entries: &'a [Entry], path: &Path) -> Option<&'a Entry> {
    let resolved = js_resolve(Path::new("/"), &path.to_string_lossy());
    entries.iter().find(|e| e.path == resolved)
}

fn describe_entry(entry: &Entry) -> String {
    if entry.detached { format!("detached HEAD {}", entry.head) } else { entry.branch_ref.clone().unwrap_or_else(|| format!("HEAD {}", entry.head)) }
}

fn target_mismatch(plan: &Plan, existing: &Entry) -> String {
    let expected = if plan.detached { format!("detached HEAD {}", plan.base_ref) } else { format!("branch refs/heads/{}", plan.branch_name.clone().unwrap_or_default()) };
    let path = plan.worktree_path.display();
    [
        format!("worktree_target_mismatch:{path}"),
        format!("GJC launch worktree target is already registered for {}, but this launch expects {expected}.", describe_entry(existing)),
        format!("Path: {path}"),
        "Refusing to delete or reuse the conflicting worktree automatically. Safe remediation: inspect the path, commit/stash any work, then remove or prune the stale worktree with git worktree remove <path> when it is no longer needed, or choose a different --worktree name.".into(),
    ].join("\n")
}

fn has_branch_in_use(entries: &[Entry], branch: &str, worktree_path: &Path) -> bool {
    let expected = format!("refs/heads/{branch}");
    let resolved = js_resolve(Path::new("/"), &worktree_path.to_string_lossy());
    entries.iter().any(|e| e.branch_ref.as_deref() == Some(expected.as_str()) && e.path != resolved)
}

/// 원본 `readWorktreeEntryFromPath`: 같은 저장소에 속한 실제 worktree만 읽는다.
fn read_entry_from_path(repo_root: &Path, worktree_path: &Path) -> Option<Entry> {
    if !worktree_path.exists() || !worktree_path.join(".git").exists() {
        return None;
    }
    let repo_common = try_run_git(repo_root, &["rev-parse", "--git-common-dir"])?;
    let wt_common = try_run_git(worktree_path, &["rev-parse", "--git-common-dir"])?;
    if js_resolve(repo_root, &repo_common) != js_resolve(worktree_path, &wt_common) {
        return None;
    }
    let head = try_run_git(worktree_path, &["rev-parse", "HEAD"])?;
    let branch_ref = try_run_git(worktree_path, &["symbolic-ref", "-q", "HEAD"]).filter(|b| !b.is_empty());
    Some(Entry { path: js_resolve(Path::new("/"), &worktree_path.to_string_lossy()), head, detached: branch_ref.is_none(), branch_ref })
}

/// 원본 `resolveCanonicalRepoRoot`: 링크된 worktree에서 불러도 본 저장소 루트로 올라간다.
fn resolve_canonical_repo_root(cwd: &Path) -> Result<PathBuf, String> {
    let top = run_git(cwd, &["rev-parse", "--show-toplevel"])?;
    let repo_root = PathBuf::from(&top);
    let Some(common) = try_run_git(&repo_root, &["rev-parse", "--git-common-dir"]) else { return Ok(repo_root) };
    let resolved = js_resolve(&repo_root, &common);
    if resolved.file_name().and_then(|n| n.to_str()) != Some(".git") {
        return Ok(repo_root);
    }
    let owner = resolved.parent().unwrap_or(Path::new("/")).to_path_buf();
    if try_run_git(&owner, &["rev-parse", "--is-inside-work-tree"]).as_deref() != Some("true") {
        return Ok(repo_root);
    }
    Ok(owner)
}

/// 원본 `planLaunchWorktree`.
pub fn plan(cwd: &Path, mode: &Mode) -> Result<Option<Plan>, String> {
    if *mode == Mode::Disabled {
        return Ok(None);
    }
    let repo_root = resolve_canonical_repo_root(cwd)?;
    let base_ref = run_git(&repo_root, &["rev-parse", "HEAD"])?;
    let (detached, branch_name) = match mode {
        Mode::Named(name) => (false, Some(name.clone())),
        _ => (true, None),
    };
    if let Some(name) = &branch_name {
        validate_branch_name(&repo_root, name)?;
    }
    let slug = match mode {
        Mode::Named(name) => sanitize_path_token(name),
        _ => match try_run_git(&repo_root, &["symbolic-ref", "--quiet", "--short", "HEAD"]).filter(|b| !b.is_empty()) {
            Some(branch) => sanitize_path_token(&branch),
            None => format!("head-{}", base_ref.chars().take(12).collect::<String>()),
        },
    };
    let worktree_path = resolve_bucket(&repo_root).join(slug);
    if js_resolve(Path::new("/"), &worktree_path.to_string_lossy()) == js_resolve(Path::new("/"), &repo_root.to_string_lossy()) {
        return Err(format!("worktree_path_conflict:{}", worktree_path.display()));
    }
    Ok(Some(Plan { repo_root, worktree_path, detached, base_ref, branch_name }))
}

// ───────────────────────── 대상 폴더·미리 심은 .gjc ─────────────────────────

/// 원본 `assertRealpathContained`: 실제 경로가 `parent` 밖으로 새지 않아야 한다.
fn assert_realpath_contained(target: &Path, parent: &Path) -> Result<(), String> {
    let real_parent = fs::canonicalize(parent).map_err(|e| e.to_string())?;
    let real_target = fs::canonicalize(target).map_err(|e| e.to_string())?;
    if real_target.starts_with(&real_parent) { Ok(()) } else { Err(format!("worktree_path_conflict:{}", target.display())) }
}

/// 원본 `isReplaceableWorktreeTarget`: 없거나, 빈 폴더이거나, 미리 심은 `.gjc`만 든 실제 폴더. 심볼릭 링크는 늘 충돌이다.
pub fn is_replaceable_target(worktree_path: &Path) -> Result<bool, String> {
    let meta = match fs::symlink_metadata(worktree_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e.to_string()),
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Ok(false);
    }
    let entries = fs::read_dir(worktree_path).map_err(|e| e.to_string())?;
    for entry in entries {
        if entry.map_err(|e| e.to_string())?.file_name() != PRE_WORKTREE_GJC_DIR {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `fs.cpSync(src, dst, {recursive, force})`: 겹치는 이름은 원본(`src`)이 이긴다.
fn copy_overlay(src: &Path, dst: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            match fs::symlink_metadata(&to) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => return Err(std::io::Error::other(format!("cannot overwrite non-directory {} with directory {}", to.display(), from.display()))),
                Err(_) => fs::create_dir(&to)?,
            }
            copy_overlay(&from, &to)?;
        } else if kind.is_symlink() {
            if fs::symlink_metadata(&to).is_ok() {
                fs::remove_file(&to)?;
            }
            symlink(fs::read_link(&from)?, &to)?;
        } else {
            if fs::symlink_metadata(&to).is_ok_and(|m| m.is_dir()) {
                return Err(std::io::Error::other(format!("cannot overwrite directory {} with non-directory {}", to.display(), from.display())));
            }
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// 원본 `restorePreWorktreeGjc`.
pub fn restore_pre_worktree_gjc(stash: &Path, worktree_path: &Path) -> Result<(), String> {
    fs::create_dir_all(worktree_path).map_err(|e| e.to_string())?;
    let target = worktree_path.join(PRE_WORKTREE_GJC_DIR);
    match fs::symlink_metadata(&target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!("worktree_path_conflict:{}", target.display()));
            }
            assert_realpath_contained(&target, worktree_path)?;
            copy_overlay(stash, &target).map_err(|e| e.to_string())?;
            fs::remove_dir_all(stash).map_err(|e| e.to_string())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => fs::rename(stash, &target).map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    }
}

/// 원본 `EvacuationHandle`: 옮겨 둔 `.gjc` 보관 경로(없으면 `None`).
#[derive(Debug)]
pub struct Evacuation {
    pub stash: Option<PathBuf>,
}

impl Evacuation {
    fn restore(&self, worktree_path: &Path) -> Result<(), String> {
        match &self.stash {
            Some(stash) => restore_pre_worktree_gjc(stash, worktree_path),
            None => Ok(()),
        }
    }
}

/// 원본 `evacuatePreWorktreeTarget`.
pub fn evacuate_target(worktree_path: &Path) -> Result<Evacuation, String> {
    if !worktree_path.exists() {
        return Ok(Evacuation { stash: None });
    }
    let source = worktree_path.join(PRE_WORKTREE_GJC_DIR);
    match fs::symlink_metadata(&source) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::remove_dir(worktree_path).map_err(|e| e.to_string())?;
            return Ok(Evacuation { stash: None });
        }
        Err(e) => return Err(e.to_string()),
        Ok(meta) if meta.file_type().is_symlink() => return Err(format!("worktree_path_conflict:{}", source.display())),
        Ok(_) => {}
    }
    assert_realpath_contained(&source, worktree_path)?;
    let base = worktree_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let stash = worktree_path.parent().unwrap_or(Path::new("/")).join(format!(".gjc-pre-wt-{base}"));
    if stash.exists() {
        return Err(format!("stash path already occupied: {} — remove it manually before retrying", stash.display()));
    }
    fs::rename(&source, &stash).map_err(|e| e.to_string())?;
    fs::remove_dir(worktree_path).map_err(|e| e.to_string())?;
    Ok(Evacuation { stash: Some(stash) })
}

fn real_path_escapes_repository(repo_root: &Path, target: &Path) -> bool {
    let real = match fs::canonicalize(target) {
        Ok(p) => p,
        Err(e) => return e.kind() != std::io::ErrorKind::NotFound,
    };
    match fs::canonicalize(repo_root) {
        Ok(repo_real) => outside_repo(&repo_real, &real),
        Err(_) => true,
    }
}

fn prune_registration(repo_root: &Path) {
    let _ = run_git(repo_root, &["worktree", "prune"]);
}

/// 원본 `removeCreatedWorktree`: 방금 만든 worktree를 지운다. 심볼릭 링크는 링크만 떼고 가리키는 곳은 지우지 않는다.
fn remove_created_worktree(repo_root: &Path, worktree_path: &Path) {
    let meta = match fs::symlink_metadata(worktree_path) {
        Ok(m) => Some(m),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => {
            prune_registration(repo_root);
            return;
        }
    };
    let inside = lexically_inside(repo_root, worktree_path);
    if inside && real_path_escapes_repository(repo_root, worktree_path.parent().unwrap_or(Path::new("/"))) {
        prune_registration(repo_root);
        return;
    }
    if meta.as_ref().is_some_and(|m| m.file_type().is_symlink()) {
        let _ = fs::remove_file(worktree_path);
        prune_registration(repo_root);
        return;
    }
    if meta.as_ref().is_some_and(fs::Metadata::is_dir) && inside && real_path_escapes_repository(repo_root, worktree_path) {
        prune_registration(repo_root);
        return;
    }
    if run_git(repo_root, &["worktree", "remove", "--force", &worktree_path.to_string_lossy()]).is_err() {
        prune_registration(repo_root);
    }
}

/// 원본 `commitPreWorktreeRestore`: 복원이 실패하면 방금 만든 worktree를 되돌리고 성공을 보고하지 않는다.
fn commit_pre_worktree_restore(evacuation: &Evacuation, plan: &Plan) -> Result<(), String> {
    match evacuation.restore(&plan.worktree_path) {
        Ok(()) => Ok(()),
        Err(detail) => {
            remove_created_worktree(&plan.repo_root, &plan.worktree_path);
            let recovery = match &evacuation.stash {
                Some(stash) => format!("The stashed launcher .gjc was preserved at {} for manual recovery.", stash.display()),
                None => "No launcher .gjc stash was created.".to_string(),
            };
            Err([
                format!("worktree_gjc_restore_failed:{}", plan.worktree_path.display()),
                format!("GJC created the worktree but could not restore the pre-seeded .gjc overlay: {detail}"),
                recovery,
                "The newly created worktree was rolled back; resolve the obstruction and relaunch.".into(),
            ].join("\n"))
        }
    }
}

/// 원본 `acquireTargetLock`이 돌려주는 잠금: 지워질 때 풀린다(여러 번 풀어도 안전).
#[derive(Debug)]
pub struct TargetLock {
    path: PathBuf,
    released: bool,
}

impl TargetLock {
    pub fn release(&mut self) {
        if !std::mem::replace(&mut self.released, true) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl Drop for TargetLock {
    fn drop(&mut self) {
        self.release();
    }
}

/// 원본 `acquireTargetLock`: 대상 옆에 `O_EXCL` 잠금 파일을 만든다. 이미 있으면 `worktree_target_locked`.
pub fn acquire_target_lock(worktree_path: &Path) -> Result<TargetLock, String> {
    let base = worktree_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let lock = worktree_path.parent().unwrap_or(Path::new("/")).join(format!(".gjc-lock-{base}"));
    match fs::OpenOptions::new().write(true).create_new(true).open(&lock) {
        Ok(_) => Ok(TargetLock { path: lock, released: false }),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(format!("worktree_target_locked:{} — another launch is preparing this worktree (lock: {})", worktree_path.display(), lock.display())),
        Err(e) => Err(e.to_string()),
    }
}

// ───────────────────────── 준비(ensure) ─────────────────────────

fn is_commit_ancestor(cwd: &Path, ancestor: &str, descendant: &str) -> Result<bool, String> {
    let out = git_output(Some(cwd), &["merge-base", "--is-ancestor", ancestor, descendant]).ok_or("git merge-base --is-ancestor failed")?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => {
            let stderr = sanitize_diagnostic(String::from_utf8_lossy(&out.stderr).trim());
            Err(if stderr.is_empty() { "git merge-base --is-ancestor failed".into() } else { stderr })
        }
    }
}

fn worktree_diverged(worktree_path: &Path, existing_head: &str, base_ref: &str) -> String {
    let path = worktree_path.display();
    [
        format!("worktree_diverged:{path}"),
        format!("GJC refused to move detached launch worktree {existing_head} onto {base_ref} because that commit is not an ancestor of the source HEAD."),
        format!("Path: {path}"),
        "Checking out the source HEAD would drop that commit from this worktree. Safe remediation: create a branch at HEAD so the commit stays reachable (git branch <name>), then retarget or remove the worktree yourself if a later launch should reuse this path. GJC did not change HEAD.".into(),
    ].join("\n")
}

/// 원본 `reuseDetachedLaunchHead`: 더럽지 않고 조상일 때만 HEAD를 원본 HEAD로 옮긴다.
fn reuse_detached_head(plan: &Plan, existing_head: &str, dirty: bool) -> Result<(), String> {
    if dirty {
        return Err(format!("worktree_dirty:{}", plan.worktree_path.display()));
    }
    if !is_commit_ancestor(&plan.worktree_path, existing_head, &plan.base_ref)? {
        return Err(worktree_diverged(&plan.worktree_path, existing_head, &plan.base_ref));
    }
    run_git(&plan.worktree_path, &["checkout", "--detach", &plan.base_ref]).map(|_| ())
}

fn worktree_add_args(plan: &Plan, branch_existed: bool) -> Vec<String> {
    let path = plan.worktree_path.to_string_lossy().into_owned();
    let branch = plan.branch_name.clone().unwrap_or_default();
    let mut args = vec!["worktree".to_string(), "add".to_string()];
    if plan.detached {
        args.extend(["--detach".to_string(), path, plan.base_ref.clone()]);
    } else if branch_existed {
        args.extend([path, branch]);
    } else {
        args.extend(["-b".to_string(), branch, path, plan.base_ref.clone()]);
    }
    args
}

fn classify_add_failure(plan: &Plan, args: &[String], stderr: &str) -> String {
    let in_use = Regex::new(r"(?i)already checked out|already used by worktree|is already checked out").expect("정규식");
    if let Some(branch) = &plan.branch_name
        && in_use.is_match(stderr)
    {
        return format!("branch_in_use:{branch}");
    }
    if stderr.is_empty() { format!("worktree_add_failed:{}", args.join(" ")) } else { stderr.to_string() }
}

/// 원본 `ensureLaunchWorktree`.
pub fn ensure(plan: &Plan) -> Result<Ensured, String> {
    let path = plan.worktree_path.as_path();
    let bucket = path.parent().unwrap_or(Path::new("/"));
    inspect_bucket_dir(bucket)?;
    ensure_bucket_ignored(&plan.repo_root, bucket)?;
    let mut all = list_worktrees(&plan.repo_root)?;
    if let Some(stale) = find_worktree_by_path(&all, path)
        && !stale.path.exists()
    {
        run_git(&plan.repo_root, &["worktree", "prune"])?;
        all = list_worktrees(&plan.repo_root)?;
    }
    let listed = find_worktree_by_path(&all, path).is_some();
    let existing = read_entry_from_path(&plan.repo_root, path);
    if listed && existing.is_none() {
        if path.exists() {
            return Err(format!("worktree_path_conflict:{}", path.display()));
        }
        return Err([
            "worktree_path_unavailable".to_string(),
            "The requested launch worktree is still registered by Git but its directory is unavailable or locked.".into(),
            format!("Path: {}", format_bucket_path(path)),
            "Safe remediation: inspect the worktree lock and remove or repair it with git worktree remove/prune when it is no longer needed, then relaunch. GJC did not delete or replace the entry.".into(),
        ].join("\n"));
    }
    let expected_ref = plan.branch_name.as_ref().map(|b| format!("refs/heads/{b}"));
    let resolved = js_resolve(Path::new("/"), &path.to_string_lossy());
    let reused_plan = Plan { worktree_path: resolved.clone(), ..plan.clone() };

    if let Some(existing) = existing {
        let mut dirty = !run_git(path, &["status", "--porcelain"])?.is_empty();
        if plan.detached {
            if !existing.detached {
                return Err(target_mismatch(plan, &existing));
            }
            if existing.head != plan.base_ref {
                reuse_detached_head(plan, &existing.head, dirty)?;
                dirty = false;
            }
        } else if existing.branch_ref != expected_ref {
            return Err(target_mismatch(plan, &existing));
        }
        return Ok(Ensured { plan: reused_plan, created: false, reused: true, created_branch: false, dirty });
    }

    if !is_replaceable_target(path)? {
        return Err(format!("worktree_path_conflict:{}", path.display()));
    }
    if let Some(branch) = &plan.branch_name
        && has_branch_in_use(&all, branch, path)
    {
        return Err(format!("branch_in_use:{branch}"));
    }
    ensure_bucket_dir_usable(bucket)?;
    let mut lock = acquire_target_lock(path)?;
    let outcome = ensure_under_lock(plan);
    lock.release();
    let created_branch = outcome?;
    Ok(Ensured { plan: reused_plan, created: true, reused: false, created_branch, dirty: false })
}

/// 잠금 아래: 대상 재검사 → `.gjc` 옮김 → `git worktree add` → 복원. 새 브랜치를 만들었는지 돌려준다.
fn ensure_under_lock(plan: &Plan) -> Result<bool, String> {
    let path = plan.worktree_path.as_path();
    if !is_replaceable_target(path)? {
        return Err(format!("worktree_path_conflict:{}", path.display()));
    }
    let branch_existed = plan.branch_name.as_deref().is_some_and(|b| branch_exists(&plan.repo_root, b));
    let args = worktree_add_args(plan, branch_existed);
    let evacuation = evacuate_target(path)?;
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let added = match git_output(Some(&plan.repo_root), &arg_refs) {
        Some(out) if out.status.success() => Ok(()),
        Some(out) => Err(classify_add_failure(plan, &args, &sanitize_diagnostic(String::from_utf8_lossy(&out.stderr).trim()))),
        None => Err(classify_add_failure(plan, &args, "")),
    };
    if let Err(error) = added {
        let _ = evacuation.restore(path);
        return Err(error);
    }
    commit_pre_worktree_restore(&evacuation, plan)?;
    Ok(plan.branch_name.is_some() && !branch_existed)
}

/// 원본 `removeOwnedLaunchWorktree`: 이 시작이 만든 worktree(와 새로 만든 브랜치)만 지운다.
#[allow(dead_code)]
pub fn remove_owned(plan: &Plan, receipt: &Ensured) {
    if !receipt.created || receipt.reused {
        return;
    }
    remove_created_worktree(&plan.repo_root, &plan.worktree_path);
    if receipt.created_branch
        && let Some(branch) = &plan.branch_name
    {
        let _ = run_git(&plan.repo_root, &["branch", "-D", branch]);
    }
}

// ───────────────────────── 의존성(node_modules) ─────────────────────────

struct PackageManager {
    name: String,
    version: Option<String>,
}

fn read_manifest(worktree_path: &Path) -> Result<Option<serde_json::Value>, String> {
    match fs::read_to_string(worktree_path.join("package.json")) {
        Ok(text) => serde_json::from_str(&text).map(Some).map_err(|e| format!("JSON Parse error: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn is_workspace_root(worktree_path: &Path, manifest: Option<&serde_json::Value>) -> bool {
    manifest.and_then(|m| m.get("workspaces")).is_some() || worktree_path.join("pnpm-workspace.yaml").exists()
}

fn resolve_package_manager(worktree_path: &Path, manifest: Option<&serde_json::Value>) -> Result<PackageManager, String> {
    if let Some(declared) = manifest.and_then(|m| m.get("packageManager")).and_then(|v| v.as_str()) {
        let (name, version) = match declared.find('@') {
            Some(i) => (declared[..i].trim(), Some(declared[i + 1..].trim()).filter(|v| !v.is_empty())),
            None => (declared.trim(), None),
        };
        if !name.is_empty() {
            if matches!(name, "bun" | "npm" | "pnpm") {
                return Ok(PackageManager { name: name.to_string(), version: version.map(str::to_string) });
            }
            return Err(format!("worktree_dependency_manager_unsupported:{name}"));
        }
    }
    let mut found = Vec::new();
    if worktree_path.join("bun.lock").exists() || worktree_path.join("bun.lockb").exists() {
        found.push("bun");
    }
    if worktree_path.join("pnpm-lock.yaml").exists() {
        found.push("pnpm");
    }
    if worktree_path.join("package-lock.json").exists() || worktree_path.join("npm-shrinkwrap.json").exists() {
        found.push("npm");
    }
    match found.len() {
        1 => Ok(PackageManager { name: found[0].to_string(), version: None }),
        0 => Err("worktree_dependency_lockfile_missing".into()),
        _ => Err(format!("worktree_dependency_manager_ambiguous:{}", found.join(","))),
    }
}

fn find_on_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
}

fn is_numeric_identifier(part: &str) -> bool {
    part == "0" || (!part.is_empty() && !part.starts_with('0') && part.bytes().all(|b| b.is_ascii_digit()))
}

fn is_prerelease(pre: &str) -> bool {
    !pre.is_empty()
        && pre.split('.').all(|id| {
            is_numeric_identifier(id) || (id.bytes().any(|b| b.is_ascii_alphabetic() || b == b'-') && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        })
}

fn is_build_metadata(build: &str) -> bool {
    !build.is_empty() && build.split('.').all(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

/// 원본 `isExactPackageManagerVersion`: 선택적 앞 `v`가 붙은 정확한 semver만 허용한다.
fn is_exact_package_manager_version(version: &str) -> bool {
    let rest = version.strip_prefix('v').unwrap_or(version);
    let (release, build) = match rest.find('+') {
        Some(i) => (&rest[..i], Some(&rest[i + 1..])),
        None => (rest, None),
    };
    if build.is_some_and(|b| !is_build_metadata(b)) {
        return false;
    }
    let (core, pre) = match release.find('-') {
        Some(i) => (&release[..i], Some(&release[i + 1..])),
        None => (release, None),
    };
    if pre.is_some_and(|p| !is_prerelease(p)) {
        return false;
    }
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3 && parts.iter().all(|p| is_numeric_identifier(p))
}

fn install_command(manager: &PackageManager) -> Result<Vec<String>, String> {
    let args: Vec<&str> = if manager.name == "npm" { vec!["ci"] } else { vec!["install", "--frozen-lockfile"] };
    if manager.name == "bun" || find_on_path(&manager.name) {
        return Ok(std::iter::once(manager.name.as_str()).chain(args).map(str::to_string).collect());
    }
    let Some(version) = &manager.version else { return Err(format!("worktree_dependency_manager_unavailable:{}", manager.name)) };
    if !is_exact_package_manager_version(version) {
        return Err(format!("worktree_dependency_manager_version_invalid:{}", manager.name));
    }
    Ok(["bun".to_string(), "x".to_string(), format!("{}@{version}", manager.name)].into_iter().chain(args.into_iter().map(str::to_string)).collect())
}

/// 원본 `removeLegacySourceNodeModulesLink`: 원본 저장소 `node_modules`를 가리키던 옛 링크만 떼어 낸다.
fn remove_legacy_node_modules_link(source_root: &Path, worktree_path: &Path) -> Result<(), String> {
    let target = worktree_path.join("node_modules");
    match fs::symlink_metadata(&target) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
        Ok(meta) if !meta.file_type().is_symlink() => return Ok(()),
        Ok(_) => {}
    }
    let source_modules = source_root.join("node_modules");
    let link = fs::read_link(&target).map_err(|e| e.to_string())?;
    let link_target = js_resolve(worktree_path, &link.to_string_lossy());
    let mut links_to_source = link_target == js_resolve(Path::new("/"), &source_modules.to_string_lossy());
    match (fs::canonicalize(&target), fs::canonicalize(&source_modules)) {
        (Ok(a), Ok(b)) => links_to_source = links_to_source || a == b,
        (Err(e), _) | (_, Err(e)) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
        _ => {}
    }
    if !links_to_source {
        return Err(format!("worktree_node_modules_not_local:{}", target.display()));
    }
    fs::remove_file(&target).map_err(|e| e.to_string())
}

fn install_workspace_dependencies(source_root: &Path, worktree_path: &Path, manifest: Option<&serde_json::Value>) -> Result<(), String> {
    remove_legacy_node_modules_link(source_root, worktree_path)?;
    let manager = resolve_package_manager(worktree_path, manifest)?;
    let command = install_command(&manager)?;
    let output = Command::new(&command[0])
        .args(&command[1..])
        .current_dir(worktree_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("worktree_dependency_install_failed:{}:{}", manager.name, sanitize_diagnostic(&e.to_string())))?;
    if !output.status.success() {
        return Err(format!("worktree_dependency_install_failed:{}:{}", manager.name, sanitize_diagnostic(String::from_utf8_lossy(&output.stderr).trim())));
    }
    match fs::symlink_metadata(worktree_path.join("node_modules")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
        Ok(meta) if !meta.is_dir() || meta.file_type().is_symlink() => Err("worktree_dependency_install_not_local".into()),
        Ok(_) => Ok(()),
    }
}

/// 원본 `ensureReusableNodeModules`: 워크스페이스 루트는 자기 의존성을 직접 설치하고, 아니면 원본의 `node_modules`를 링크한다.
pub fn ensure_reusable_node_modules(source_root: &Path, worktree_path: &Path) -> Result<(), String> {
    let target = worktree_path.join("node_modules");
    let manifest = read_manifest(worktree_path)?;
    if is_workspace_root(worktree_path, manifest.as_ref()) {
        return install_workspace_dependencies(source_root, worktree_path, manifest.as_ref());
    }
    if target.exists() {
        return Ok(());
    }
    let source = source_root.join("node_modules");
    if !source.exists() {
        return Ok(());
    }
    symlink(&source, &target).map_err(|e| e.to_string())
}

// ───────────────────────── 시작 흐름 ─────────────────────────

/// 원본 `PreparedLaunchWorktree`.
pub struct Prepared {
    pub cwd: PathBuf,
    pub args: Vec<String>,
}

/// 원본 `prepareLaunchWorktree`.
pub fn prepare(cwd: &Path, args: &[String]) -> Result<Prepared, String> {
    let parsed = parse_mode(args);
    let Some(planned) = plan(cwd, &parsed.mode)? else { return Ok(Prepared { cwd: cwd.to_path_buf(), args: parsed.remaining }) };
    let ensured = ensure(&planned)?;
    ensure_reusable_node_modules(&ensured.plan.repo_root, &ensured.plan.worktree_path)?;
    Ok(Prepared { cwd: ensured.plan.worktree_path.clone(), args: parsed.remaining })
}

// ───────────────────────── 이어받은 세션의 cwd ─────────────────────────

/// 원본 `main.ts` 2491~2505: 이어받은 세션이 만들어진 폴더(예: `--worktree`로 만든 연결 worktree)가 지금 폴더와 다르고
/// 아직 있는 디렉터리면 그 폴더를 프로젝트 폴더로 쓴다. 없어졌으면(worktree가 지워짐) 지금 폴더를 그대로 둔다.
pub fn resumed_session_cwd(session_cwd: Option<&str>, current: &Path) -> PathBuf {
    let comparable = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| js_resolve(Path::new("/"), &p.to_string_lossy()));
    match session_cwd.filter(|c| !c.is_empty()) {
        Some(session_cwd) if comparable(Path::new(session_cwd)) != comparable(current) && fs::metadata(session_cwd).is_ok_and(|m| m.is_dir()) => PathBuf::from(session_cwd),
        _ => current.to_path_buf(),
    }
}

// ───────────────────────── 점유 판정 ─────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Observation {
    Alive,
    Exited,
    Uncertain,
}

/// 원본 `observeProcess`(Linux): ESRCH이거나 읽을 수 있는 incarnation이 바뀐 경우만 `Exited`.
fn observe_process(pid: f64, expected: Option<&str>) -> Observation {
    if !pid.is_finite() || pid <= 0.0 || pid > f64::from(i32::MAX) {
        return Observation::Uncertain;
    }
    // SAFETY: 신호 0은 프로세스 존재만 확인한다.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc != 0 {
        return if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) { Observation::Exited } else { Observation::Uncertain };
    }
    let actual = gjc_sdk_state::process::process_incarnation(pid);
    if let Ok(stat) = fs::read_to_string(format!("/proc/{}/stat", pid as i64))
        && let Some(close) = stat.rfind(')')
        && stat[close + 1..].trim_start().starts_with('Z')
        && expected.is_some()
        && expected == actual.as_deref()
    {
        return Observation::Exited;
    }
    let Some(expected) = expected.filter(|e| !e.is_empty()) else { return Observation::Uncertain };
    let Some(actual) = actual else { return Observation::Uncertain };
    if actual == expected { Observation::Alive } else { Observation::Exited }
}

fn equivalent_path(path: &str) -> String {
    crate::launch_worktree_reservation::canonical_worktree_path(Path::new(path))
}

/// 원본 `worktreeOccupant`: 그 worktree를 아직 쓰는 세션 id(없으면 `None`). 확실히 끝난 프로세스만 풀어 준다.
fn worktree_occupant(sessions: &[gjc_sdk_state::index::IndexedSession], worktree_path: &Path) -> Option<String> {
    let target = equivalent_path(&worktree_path.to_string_lossy());
    for session in sessions {
        let root = session.locator.get("worktreeRoot").and_then(|v| v.as_str()).filter(|r| !r.is_empty());
        if session.terminal || (session.terminal_uncertain && session.forced_stale_release) {
            continue;
        }
        let Some(root) = root else { continue };
        if equivalent_path(root) != target {
            continue;
        }
        let recorded = session.host_incarnation.as_ref().or(session.process_incarnation.as_ref()).and_then(|v| v.as_str());
        if observe_process(session.pid, recorded) == Observation::Exited {
            continue;
        }
        return Some(session.session_id.clone());
    }
    None
}

fn worktree_in_use_error(worktree_path: &Path, occupant: Option<&str>) -> String {
    let holder = occupant.map_or_else(|| "another launch".to_string(), |o| format!("session {o}"));
    format!("worktree_in_use:{} is already held by {holder}. Use gjc --worktree <name> for a separate checkout, or stop that session.", worktree_path.display())
}

fn assert_unoccupied(agent_dir: &Path, plan: &Plan) -> Result<(), String> {
    let unavailable = || format!("worktree_occupancy_unavailable:{}", plan.worktree_path.display());
    let mut index = gjc_sdk_state::index::SessionIndex::new(agent_dir).map_err(|_| unavailable())?;
    index.replay().map_err(|_| unavailable())?;
    match worktree_occupant(&index.list_session_identities(None), &plan.worktree_path) {
        Some(occupant) => Err(worktree_in_use_error(&plan.worktree_path, Some(&occupant))),
        None => Ok(()),
    }
}

// ───────────────────────── 시작 껍질 ─────────────────────────

/// 원본 `persistCoordinatorLaunchFailure`: 조정자가 준 상태 파일에 시작 실패를 남긴다.
pub fn persist_launch_failure(message: &str, cwd: &Path) {
    let env = |name: &str| std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let Some(state_file) = env("GJC_COORDINATOR_SESSION_STATE_FILE") else { return };
    let code = message.split(':').next().filter(|c| !c.is_empty()).unwrap_or("launch_failed");
    let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
    let session_id = env("GJC_COORDINATOR_SESSION_ID");
    let mut payload = serde_json::json!({
        "schema_version": 1,
        "session_id": session_id,
        "state": "errored",
        "ready_for_input": false,
        "updated_at": now,
        "current_turn_id": null,
        "last_turn_id": null,
        "live": false,
        "reason": code,
        "source": "agent_session_event",
        "event": "launch_error",
        "cwd": cwd.to_string_lossy(),
        "session_file": null,
        "final_response": {"text": message, "format": "markdown", "source": "launch_error", "artifact_path": null, "truncated": false},
        "error": {"code": code, "message": message, "recoverable": true},
    });
    if session_id.is_some() {
        payload["owner_generation"] = serde_json::json!(std::env::var("GJC_TMUX_OWNER_GENERATION").ok());
    }
    if let Ok(text) = serde_json::to_string_pretty(&payload) {
        let _ = gjc_sdk_state::durability::write_atomic(Path::new(&state_file), &format!("{text}\n"));
    }
}

/// 시작이 끝날 때까지(또는 호스트가 등록할 때까지) 예약을 쥔 worktree 시작.
pub struct Launched {
    /// worktree 선택자를 걷어 낸 인자.
    pub args: Vec<String>,
    /// 원본 `worktreeBranch`: 분리된 HEAD가 아닌 worktree의 브랜치.
    pub branch: Option<String>,
    _reservation: crate::launch_worktree_reservation::Reservation,
}

/// 원본 `commands/launch.ts` `run`의 worktree 부분: 계획 → 예약 → 점유 확인 → 준비 → `chdir`.
/// `-w`가 없으면 `None`. 실패하면 조정자 상태 파일에 기록하고 오류를 돌려준다.
pub fn launch(rest: &[String], agent_dir: &Path) -> Result<Option<Launched>, String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let attempt = (|| -> Result<Option<Launched>, String> {
        let Some(planned) = plan(&cwd, &parse_mode(rest).mode)? else { return Ok(None) };
        let reservation = crate::launch_worktree_reservation::reserve(agent_dir, &planned.worktree_path)?.ok_or_else(|| worktree_in_use_error(&planned.worktree_path, None))?;
        assert_unoccupied(agent_dir, &planned)?;
        let prepared = prepare(&cwd, rest)?;
        std::env::set_current_dir(&prepared.cwd).map_err(|e| e.to_string())?;
        Ok(Some(Launched { args: prepared.args, branch: planned.branch_name.clone().filter(|_| !planned.detached), _reservation: reservation }))
    })();
    if let Err(message) = &attempt {
        persist_launch_failure(message, &cwd);
    }
    attempt
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn git_in(dir: &Path, list: &[&str]) -> String {
        let out = Command::new("git")
            .args(list)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "n")
            .env("GIT_AUTHOR_EMAIL", "n@e")
            .env("GIT_COMMITTER_NAME", "n")
            .env("GIT_COMMITTER_EMAIL", "n@e")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {list:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// 커밋 하나와 `.worktrees/` 무시 규칙이 있는 저장소.
    fn repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap().join("repo");
        fs::create_dir_all(&root).unwrap();
        git_in(&root, &["init", "-q", "-b", "main", "."]);
        fs::write(root.join(".gitignore"), ".worktrees/\n").unwrap();
        fs::write(root.join("a.txt"), "hi\n").unwrap();
        git_in(&root, &["add", "-A"]);
        git_in(&root, &["commit", "-qm", "c"]);
        (dir, root)
    }

    #[test]
    fn parse_mode_follows_the_original_selector_rules() {
        let cases: [(&[&str], Mode, &[&str]); 12] = [
            (&["hi"], Mode::Disabled, &["hi"]),
            (&["-w"], Mode::Detached, &[]),
            (&["--worktree"], Mode::Detached, &[]),
            (&["-w", "feat", "hi"], Mode::Named("feat".into()), &["hi"]),
            (&["--worktree=feat"], Mode::Named("feat".into()), &[]),
            (&["-w=feat"], Mode::Named("feat".into()), &[]),
            (&["-wfeat"], Mode::Named("feat".into()), &[]),
            (&["--worktree="], Mode::Detached, &[]),
            (&["-w", "has space"], Mode::Detached, &["has space"]),
            (&["-w", "--no-title"], Mode::Detached, &["--no-title"]),
            (&["-w", "a", "-w", "b"], Mode::Named("b".into()), &[]),
            (&["-w", "--", "-w", "x"], Mode::Detached, &["--", "-w", "x"]),
        ];
        for (input, mode, rest) in cases {
            let parsed = parse_mode(&args(input));
            assert_eq!((parsed.mode, parsed.remaining), (mode, args(rest)), "{input:?}");
        }
        // 유효하지 않은 ref 이름은 브랜치가 아니라 시작 프롬프트로 남는다.
        let parsed = parse_mode(&args(&["-w", "bad..name"]));
        assert_eq!((parsed.mode, parsed.remaining), (Mode::Detached, args(&["bad..name"])));
    }

    #[test]
    fn path_token_and_bucket_follow_the_original() {
        assert_eq!(sanitize_path_token("feat"), "feat-9b5caa85");
        assert_eq!(sanitize_path_token("Feature/Login"), format!("feature-login-{}", &sanitize_path_token("Feature/Login")[14..]));
        assert!(sanitize_path_token("___").starts_with("default-"));
        let (repo, home) = (Path::new("/w/proj"), Path::new("/home/u"));
        assert_eq!(resolve_bucket_for_path(repo, None, home), Path::new("/w/proj/.worktrees"));
        assert_eq!(resolve_bucket_for_path(repo, Some("  "), home), Path::new("/w/proj/.worktrees"));
        assert_eq!(resolve_bucket_for_path(repo, Some("{repo}.worktrees"), home), Path::new("/w/proj.worktrees"));
        assert_eq!(resolve_bucket_for_path(repo, Some("../x/{repo}"), home), Path::new("/x/proj"));
        assert_eq!(resolve_bucket_for_path(repo, Some("~/wt/{repo}"), home), Path::new("/home/u/wt/proj"));
        assert_eq!(resolve_bucket_for_path(repo, Some("/abs/b"), home), Path::new("/abs/b"));
        assert_eq!(resolve_bucket_for_path(Path::new("/w/we$ird"), Some("{repo}-b"), home), Path::new("/w/we$ird-b"));
    }

    #[test]
    fn diagnostics_hide_secrets_and_urls_and_truncate() {
        assert_eq!(sanitize_diagnostic("see https://x.example/a?b=1 now"), "see [redacted-url] now");
        assert_eq!(sanitize_diagnostic("url ?token=abc&x=1"), "url [redacted-query]&x=1");
        assert_eq!(sanitize_diagnostic("failed: api_key=sk-123, next"), "failed: [redacted-secret], next");
        assert_eq!(sanitize_diagnostic(&"a".repeat(600)).len(), 512);
    }

    #[test]
    fn package_manager_versions_must_be_exact_semver() {
        for ok in ["1.2.3", "v1.2.3", "1.2.3-rc.1", "1.2.3+build.5", "10.0.0-alpha-1+x"] {
            assert!(is_exact_package_manager_version(ok), "{ok}");
        }
        for bad in ["1.2", "npm:foo", "file:../x", "01.2.3", "1.2.3-", "1.2.3+", "latest", "https://e.x/p.tgz"] {
            assert!(!is_exact_package_manager_version(bad), "{bad}");
        }
    }

    #[test]
    fn replaceable_target_accepts_only_empty_or_gjc_only_real_directories() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        assert!(is_replaceable_target(&base.join("missing")).unwrap());
        fs::create_dir_all(base.join("only-gjc/.gjc")).unwrap();
        assert!(is_replaceable_target(&base.join("only-gjc")).unwrap());
        fs::create_dir_all(base.join("other")).unwrap();
        fs::write(base.join("other/x"), "").unwrap();
        assert!(!is_replaceable_target(&base.join("other")).unwrap());
        symlink(base.join("only-gjc"), base.join("link")).unwrap();
        assert!(!is_replaceable_target(&base.join("link")).unwrap(), "심볼릭 링크는 늘 충돌");
    }

    #[test]
    fn evacuation_refuses_a_symlinked_gjc_and_restore_overlays_tracked_content() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        fs::create_dir_all(base.join("outside")).unwrap();
        fs::create_dir_all(base.join("wt")).unwrap();
        symlink(base.join("outside"), base.join("wt/.gjc")).unwrap();
        assert!(evacuate_target(&base.join("wt")).unwrap_err().starts_with("worktree_path_conflict:"));

        fs::remove_file(base.join("wt/.gjc")).unwrap();
        fs::create_dir_all(base.join("wt/.gjc")).unwrap();
        fs::write(base.join("wt/.gjc/seed"), "seed").unwrap();
        let evacuation = evacuate_target(&base.join("wt")).unwrap();
        let stash = evacuation.stash.clone().expect("보관 경로");
        assert!(!base.join("wt").exists() && stash.join("seed").exists());
        // `git worktree add`가 추적 파일을 먼저 깔았다고 가정한다: 보관한 쪽이 이기고, 추적만 있던 것은 남는다.
        fs::create_dir_all(base.join("wt/.gjc/qa")).unwrap();
        fs::write(base.join("wt/.gjc/qa/t"), "tracked").unwrap();
        fs::write(base.join("wt/.gjc/seed"), "tracked-seed").unwrap();
        evacuation.restore(&base.join("wt")).unwrap();
        assert_eq!(fs::read_to_string(base.join("wt/.gjc/seed")).unwrap(), "seed");
        assert!(base.join("wt/.gjc/qa/t").exists() && !stash.exists());

        // 도착 지점이 심볼릭 링크면 복원은 거절한다.
        fs::create_dir_all(base.join("stash2")).unwrap();
        fs::remove_dir_all(base.join("wt/.gjc")).unwrap();
        symlink(base.join("outside"), base.join("wt/.gjc")).unwrap();
        assert!(restore_pre_worktree_gjc(&base.join("stash2"), &base.join("wt")).unwrap_err().starts_with("worktree_path_conflict:"));
    }

    #[test]
    fn target_lock_is_exclusive_and_release_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("wt-x");
        let mut first = acquire_target_lock(&target).unwrap();
        assert!(acquire_target_lock(&target).unwrap_err().starts_with("worktree_target_locked:"));
        first.release();
        first.release();
        drop(acquire_target_lock(&target).unwrap());
    }

    #[test]
    fn plan_ensure_creates_reuses_and_flags_dirty_worktrees() {
        let (_guard, root) = repo();
        let planned = plan(&root, &Mode::Named("feat".into())).unwrap().unwrap();
        assert_eq!(planned.worktree_path, root.join(".worktrees").join(sanitize_path_token("feat")));
        let created = ensure(&planned).unwrap();
        assert!(created.created && !created.reused && created.created_branch && !created.dirty);
        assert_eq!(git_in(&planned.worktree_path, &["branch", "--show-current"]), "feat");

        fs::write(planned.worktree_path.join("d.txt"), "d").unwrap();
        let reused = ensure(&planned).unwrap();
        assert!(reused.reused && !reused.created && reused.dirty, "더러운 재사용은 막지 않고 표시만 한다");

        // 계획은 링크된 worktree에서 불러도 본 저장소 기준이다.
        assert_eq!(plan(&planned.worktree_path, &Mode::Detached).unwrap().unwrap().repo_root, root);
        // 같은 브랜치를 다른 경로에서 쓰려 하면 거절한다.
        let other = Plan { worktree_path: root.join(".worktrees/elsewhere"), ..planned.clone() };
        assert_eq!(ensure(&other).unwrap_err(), "branch_in_use:feat");
    }

    #[test]
    fn detached_reuse_moves_head_forward_only_when_clean_and_an_ancestor() {
        let (_guard, root) = repo();
        let first = git_in(&root, &["rev-parse", "HEAD"]);
        let planned = plan(&root, &Mode::Detached).unwrap().unwrap();
        fs::create_dir_all(root.join(".worktrees")).unwrap();
        git_in(&root, &["worktree", "add", "--detach", &planned.worktree_path.to_string_lossy(), &first]);
        fs::write(root.join("a.txt"), "two\n").unwrap();
        git_in(&root, &["commit", "-qam", "two"]);
        let planned = plan(&root, &Mode::Detached).unwrap().unwrap();
        assert_ne!(planned.base_ref, first);

        fs::write(planned.worktree_path.join("dirty"), "d").unwrap();
        assert!(ensure(&planned).unwrap_err().starts_with("worktree_dirty:"));
        fs::remove_file(planned.worktree_path.join("dirty")).unwrap();
        let reused = ensure(&planned).unwrap();
        assert!(reused.reused && !reused.dirty);
        assert_eq!(git_in(&planned.worktree_path, &["rev-parse", "HEAD"]), planned.base_ref);

        // 조상이 아닌 커밋이 있으면 HEAD를 옮기지 않는다.
        fs::write(planned.worktree_path.join("side"), "s").unwrap();
        git_in(&planned.worktree_path, &["add", "-A"]);
        git_in(&planned.worktree_path, &["commit", "-qm", "side"]);
        assert!(ensure(&planned).unwrap_err().starts_with("worktree_diverged:"));
    }

    #[test]
    fn ensure_rejects_unignored_buckets_and_mismatched_targets() {
        let (_guard, root) = repo();
        fs::write(root.join(".gitignore"), "").unwrap();
        git_in(&root, &["commit", "-qam", "noignore"]);
        let planned = plan(&root, &Mode::Named("feat".into())).unwrap().unwrap();
        assert!(ensure(&planned).unwrap_err().starts_with("worktree_bucket_not_ignored\n"));

        fs::write(root.join(".gitignore"), ".worktrees/\n").unwrap();
        git_in(&root, &["commit", "-qam", "ignore"]);
        git_in(&root, &["worktree", "add", "-b", "other", &planned.worktree_path.to_string_lossy()]);
        assert!(ensure(&planned).unwrap_err().starts_with(&format!("worktree_target_mismatch:{}\n", planned.worktree_path.display())));
        let detached = plan(&root, &Mode::Detached).unwrap().unwrap();
        let wanted = Plan { worktree_path: planned.worktree_path.clone(), ..detached };
        assert!(ensure(&wanted).unwrap_err().contains("is already registered for refs/heads/other, but this launch expects detached HEAD"));
    }

    #[test]
    fn remove_owned_never_follows_a_symlink_to_a_forged_gitdir() {
        let (_guard, root) = repo();
        let planned = plan(&root, &Mode::Named("feat".into())).unwrap().unwrap();
        let created = ensure(&planned).unwrap();
        remove_owned(&planned, &created);
        assert!(!planned.worktree_path.exists());
        assert!(!branch_exists(&root, "feat"), "새로 만든 브랜치도 지운다");

        // 이미 있던 브랜치와 재사용한 worktree는 건드리지 않는다.
        git_in(&root, &["branch", "keep"]);
        let planned = plan(&root, &Mode::Named("keep".into())).unwrap().unwrap();
        let created = ensure(&planned).unwrap();
        assert!(!created.created_branch);
        remove_owned(&planned, &Ensured { reused: true, ..created.clone() });
        assert!(planned.worktree_path.exists());
        remove_owned(&planned, &created);
        assert!(branch_exists(&root, "keep"));

        // 링크로 바뀐 경로는 링크만 떼고 가리키는 곳은 남긴다.
        let victim = root.join("victim");
        fs::create_dir_all(&victim).unwrap();
        fs::write(victim.join("precious"), "x").unwrap();
        let link = root.join(".worktrees/linked");
        symlink(&victim, &link).unwrap();
        remove_created_worktree(&root, &link);
        assert!(!link.exists() && victim.join("precious").exists());
    }

    #[test]
    fn node_modules_are_linked_from_the_source_and_workspaces_need_a_lockfile() {
        let (_guard, root) = repo();
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        let wt = root.join(".worktrees/n");
        fs::create_dir_all(&wt).unwrap();
        ensure_reusable_node_modules(&root, &wt).unwrap();
        assert_eq!(fs::read_link(wt.join("node_modules")).unwrap(), root.join("node_modules"));
        ensure_reusable_node_modules(&root, &wt).unwrap();

        let ws = root.join(".worktrees/w");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("package.json"), r#"{"workspaces":["a"]}"#).unwrap();
        assert_eq!(ensure_reusable_node_modules(&root, &ws).unwrap_err(), "worktree_dependency_lockfile_missing");
        fs::write(ws.join("bun.lock"), "").unwrap();
        fs::write(ws.join("pnpm-lock.yaml"), "").unwrap();
        assert_eq!(ensure_reusable_node_modules(&root, &ws).unwrap_err(), "worktree_dependency_manager_ambiguous:bun,pnpm");
        fs::write(ws.join("package.json"), r#"{"workspaces":["a"],"packageManager":"yarn@1.0.0"}"#).unwrap();
        assert_eq!(ensure_reusable_node_modules(&root, &ws).unwrap_err(), "worktree_dependency_manager_unsupported:yarn");
    }

    fn session(id: &str, root: Option<&str>, pid: f64, incarnation: Option<&str>, terminal: bool) -> gjc_sdk_state::index::IndexedSession {
        gjc_sdk_state::index::IndexedSession {
            session_id: id.into(),
            ephemeral: false,
            locator: serde_json::json!({"cwd": "/w", "worktreeRoot": root, "stateRoot": "/w/.gjc/state"}),
            endpoint_generation: 1.0,
            pid,
            process_incarnation: incarnation.map(|i| serde_json::json!(i)),
            endpoint_mtime_ms: None,
            endpoint_file_id: None,
            live: false,
            index_seq: 1.0,
            lifecycle_request_id: None,
            abort_capability: None,
            close_capability: None,
            host_unregistered_reason: None,
            terminal_uncertain: false,
            forced_stale_release: false,
            host_incarnation: None,
            identity_provenance: "composite",
            activity: None,
            last_heartbeat_at: None,
            master_role: None,
            ambiguous: false,
            terminal,
        }
    }

    #[test]
    fn occupancy_is_released_only_by_definite_exit() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let target = root.to_string_lossy().into_owned();
        let me = f64::from(std::process::id());
        let mine = gjc_sdk_state::process::process_incarnation(me).unwrap();
        // 살아 있는 소유자(같은 incarnation)는 점유한다.
        assert_eq!(worktree_occupant(&[session("live", Some(&target), me, Some(&mine), false)], &root).as_deref(), Some("live"));
        // incarnation이 다르면(pid 재사용) 확실한 종료다.
        assert_eq!(worktree_occupant(&[session("reused", Some(&target), me, Some("linux:1"), false)], &root), None);
        // 기록이 없으면 불확실이고 불확실은 점유다.
        assert_eq!(worktree_occupant(&[session("unsure", Some(&target), me, None, false)], &root).as_deref(), Some("unsure"));
        // 없는 pid(ESRCH)는 종료다. 종료 행·다른 경로·루트 없는 행은 건너뛴다.
        assert_eq!(worktree_occupant(&[session("dead", Some(&target), 2_147_483_000.0, Some("linux:9"), false)], &root), None);
        assert_eq!(worktree_occupant(&[session("closed", Some(&target), me, Some(&mine), true)], &root), None);
        assert_eq!(worktree_occupant(&[session("elsewhere", Some("/nowhere/else"), me, Some(&mine), false)], &root), None);
        assert_eq!(worktree_occupant(&[session("norooot", None, me, Some(&mine), false)], &root), None);
        // 강제 정리된 불확실 행만 풀린다.
        let mut forced = session("forced", Some(&target), me, None, false);
        forced.terminal_uncertain = true;
        assert_eq!(worktree_occupant(std::slice::from_ref(&forced), &root).as_deref(), Some("forced"));
        forced.forced_stale_release = true;
        assert_eq!(worktree_occupant(&[forced], &root), None);
    }

    #[test]
    fn resumed_session_cwd_follows_the_session_only_to_a_live_different_directory() {
        let dir = tempfile::tempdir().unwrap();
        let (here, there) = (dir.path().join("here"), dir.path().join("there"));
        fs::create_dir_all(&here).unwrap();
        fs::create_dir_all(&there).unwrap();
        assert_eq!(resumed_session_cwd(Some(&there.to_string_lossy()), &here), there, "다른 살아 있는 폴더로 옮긴다");
        assert_eq!(resumed_session_cwd(Some(&here.to_string_lossy()), &here), here);
        assert_eq!(resumed_session_cwd(Some(&dir.path().join("gone").to_string_lossy()), &here), here, "없어졌으면 지금 폴더");
        fs::write(dir.path().join("file"), "").unwrap();
        assert_eq!(resumed_session_cwd(Some(&dir.path().join("file").to_string_lossy()), &here), here, "파일이면 지금 폴더");
        assert_eq!(resumed_session_cwd(None, &here), here);
        assert_eq!(resumed_session_cwd(Some(""), &here), here);
    }

    #[test]
    fn in_use_message_names_the_holder() {
        assert_eq!(worktree_in_use_error(Path::new("/w/x"), None), "worktree_in_use:/w/x is already held by another launch. Use gjc --worktree <name> for a separate checkout, or stop that session.");
        assert!(worktree_in_use_error(Path::new("/w/x"), Some("s1")).contains("held by session s1."));
    }
}

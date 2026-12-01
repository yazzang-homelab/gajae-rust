//! 스킬 발견·적재. 원본 `extensibility/runtime-skill-discovery.ts`(`discoverRuntimeSkills`, `findRuntimeSkillByName`),
//! `extensibility/skills.ts`(`loadSkills`), `discovery/helpers.ts`(`scanSkillsFromDir`·`getUserSkillScanDirs`·`getAncestorDirs`·
//! `compareSkillOrder`), `discovery/builtin.ts`(네이티브 스킬 공급자), `discovery/claude.ts`·`codex.ts`(가져오기 후보 스캔)를 옮겼다.
//!
//! 미구현(원본이 "없을 때" 하는 동작으로 처리):
//! - 마켓플레이스 플러그인 스킬(`loadMarketplaceSkills`): 설치된 플러그인이 없는 것으로 보고 빈 목록과 빈 경고를 낸다.
//! - 고립 홈(`isolatedHome`) 경로 정규화와 읽기 사이의 경쟁(TOCTOU) 재검사: 스캔 시작 시점의 정적 검사(심볼릭 링크 규칙,
//!   하드링크 거부, 스캔 루트 밖 거부)만 한다.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use globset::Glob;
use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value};

use super::bundled;
use super::frontmatter::{js_trim, parse_frontmatter};

/// 한 번에 돌려주는 진단 문구의 상한(`MAX_DIAGNOSTICS`).
const MAX_DIAGNOSTICS: usize = 10;
const DEFAULT_LIMIT: usize = 20;
/// 호출자 `limit`이 맞춰지는 상한(`SKILL_DISCOVERY_MAX_LIMIT`).
pub const SKILL_DISCOVERY_MAX_LIMIT: usize = 50;
/// frontmatter 닫는 줄을 찾느라 읽는 최대 바이트(`SKILL_FRONTMATTER_SCAN_TOTAL_BYTES`).
const FRONTMATTER_SCAN_TOTAL_BYTES: u64 = 64 * 1024;

// ───────────────────────────── 설정 ─────────────────────────────

/// 스킬 발견 정책. 원본 `SkillsSettings`(+ 최상위 `disabledExtensions`).
#[derive(Debug, Clone)]
pub struct SkillPolicy {
    /// `skills.enabled`(기본 true).
    pub enabled: bool,
    pub trust_project_skills: Option<bool>,
    pub trust_user_skills: Option<bool>,
    /// 폐기된 별칭 `skills.enablePiUser`.
    pub enable_pi_user: Option<bool>,
    /// 폐기된 별칭 `skills.enablePiProject`.
    pub enable_pi_project: Option<bool>,
    pub custom_directories: Vec<String>,
    pub ignored_skills: Vec<String>,
    pub include_skills: Vec<String>,
    /// 최상위 `disabledExtensions`(`skill:<이름>` 항목만 쓴다).
    pub disabled_extensions: Vec<String>,
    /// 사용자 스킬 심볼릭 링크가 스캔 루트 밖을 가리켜도 되는지. 원본은 **전역** 설정 값
    /// (`resolveGlobalUserSkillLinkTrust`)만 보므로 프로젝트 설정으로는 올릴 수 없다.
    pub allow_external_user_skill_symlinks: bool,
}

impl Default for SkillPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            trust_project_skills: None,
            trust_user_skills: None,
            enable_pi_user: None,
            enable_pi_project: None,
            custom_directories: Vec::new(),
            ignored_skills: Vec::new(),
            include_skills: Vec::new(),
            disabled_extensions: Vec::new(),
            allow_external_user_skill_symlinks: true,
        }
    }
}

fn str_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

impl SkillPolicy {
    /// 병합된 설정(`Settings::raw()`)과 전역 레이어(`Settings::global_layer()`)에서 정책을 읽는다.
    pub fn from_settings(merged: &Value, global: &Value) -> Self {
        let skills = merged.get("skills");
        let flag = |key: &str| skills.and_then(|s| s.get(key)).and_then(Value::as_bool);
        let gskills = global.get("skills");
        let gflag = |key: &str| gskills.and_then(|s| s.get(key)).and_then(Value::as_bool);
        let allow_external = gflag("trustUserSkills").or_else(|| gflag("enablePiUser")).unwrap_or(true);
        Self {
            enabled: flag("enabled").unwrap_or(true),
            trust_project_skills: flag("trustProjectSkills"),
            trust_user_skills: flag("trustUserSkills"),
            enable_pi_user: flag("enablePiUser"),
            enable_pi_project: flag("enablePiProject"),
            custom_directories: str_list(skills.and_then(|s| s.get("customDirectories"))),
            ignored_skills: str_list(skills.and_then(|s| s.get("ignoredSkills"))),
            include_skills: str_list(skills.and_then(|s| s.get("includeSkills"))),
            disabled_extensions: str_list(merged.get("disabledExtensions")),
            allow_external_user_skill_symlinks: allow_external,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Project,
    User,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Level::Project => "project",
            Level::User => "user",
        }
    }
}

/// 검색 범위 요청(`source`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceScope {
    All,
    Project,
    User,
}

impl SourceScope {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "all" => Some(Self::All),
            "project" => Some(Self::Project),
            "user" => Some(Self::User),
            _ => None,
        }
    }
    fn covers(self, level: Level) -> bool {
        matches!((self, level), (Self::All, _) | (Self::Project, Level::Project) | (Self::User, Level::User))
    }
}

/// 원본 `resolveSkillScopeTrust`: 신뢰 플래그 → 폐기 별칭 → 기본 true.
pub fn resolve_skill_scope_trust(policy: &SkillPolicy, level: Level) -> bool {
    let (trust, legacy) = match level {
        Level::Project => (policy.trust_project_skills, policy.enable_pi_project),
        Level::User => (policy.trust_user_skills, policy.enable_pi_user),
    };
    trust.or(legacy).unwrap_or(true)
}

fn source_enabled(level: Level, policy: &SkillPolicy) -> bool {
    policy.enabled && resolve_skill_scope_trust(policy, level)
}

// ───────────────────────────── 경로·이름 도우미 ─────────────────────────────

/// Node `path.resolve`: 절대 경로로 만들고 `.`·`..`을 접는다(심볼릭 링크는 풀지 않는다).
fn resolve(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(p) };
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// 원본 `normalizePathForComparison`: 존재하면 실경로, 아니면 어휘 정규화.
fn norm(p: &Path) -> PathBuf {
    fs::canonicalize(p).unwrap_or_else(|_| resolve(p))
}

/// Node `path.join`.
fn join_norm(base: &Path, segs: &[&str]) -> PathBuf {
    let mut p = base.to_path_buf();
    for s in segs {
        p.push(s);
    }
    resolve(&p)
}

/// `path.relative(root, candidate)`가 루트 안(같음 포함)을 가리키는지. 상대 경로가 `..`로 시작하면 밖이다.
fn is_within_root(root: &Path, candidate: &Path) -> bool {
    match candidate.strip_prefix(root) {
        Ok(rest) => {
            let s = rest.to_string_lossy();
            s.is_empty() || !s.starts_with("..")
        }
        Err(_) => false,
    }
}

/// 원본 `isWithinOrEqual`(경로 구성 요소 단위 `..` 검사).
fn is_within_or_equal(root: &Path, candidate: &Path) -> bool {
    candidate.strip_prefix(root).is_ok()
}

/// JS 문자열 비교(UTF-16 코드 유닛 순).
fn cmp_js(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// 원본 `compareSkillOrder`: 소문자 이름 → 이름 → 경로.
pub fn compare_skill_order(a_name: &str, a_path: &str, b_name: &str, b_path: &str) -> std::cmp::Ordering {
    cmp_js(&a_name.to_lowercase(), &b_name.to_lowercase()).then_with(|| cmp_js(a_name, b_name)).then_with(|| cmp_js(a_path, b_path))
}

/// 원본 `getSkillFilesystemIdentity`: 끝의 `.`·공백을 떼고 소문자로.
pub fn skill_filesystem_identity(name: &str) -> String {
    name.trim_end_matches(['.', ' ']).to_lowercase()
}

/// 번들 워크플로 스킬 이름과 같은 파일시스템 별칭인지(`isCanonicalGjcWorkflowSkillFilesystemAlias`).
pub fn is_canonical_workflow_alias(name: &str) -> bool {
    CANONICAL_WORKFLOW_SKILLS.contains(&skill_filesystem_identity(name).as_str())
}

pub const CANONICAL_WORKFLOW_SKILLS: [&str; 4] = ["deep-interview", "ralplan", "ultragoal", "autoresearch"];

fn expand_tilde(p: &str, home: &Path) -> String {
    let h = home.to_string_lossy();
    if p == "~" {
        return h.to_string();
    }
    if p.starts_with("~/") || p.starts_with("~\\") {
        return format!("{h}{}", &p[1..]);
    }
    if let Some(rest) = p.strip_prefix('~') {
        return join_norm(home, &[rest]).to_string_lossy().to_string();
    }
    p.to_string()
}

fn glob_matches(patterns: &[String], name: &str) -> bool {
    patterns.iter().any(|p| Glob::new(p).is_ok_and(|g| g.compile_matcher().is_match(name)))
}

/// 원본 `findRepoRoot`: `.git` 항목이 있는 가장 가까운 조상.
pub fn find_repo_root(start: &Path) -> Option<PathBuf> {
    let mut current = resolve(start);
    loop {
        if current.join(".git").symlink_metadata().is_ok() {
            return Some(current);
        }
        let parent = current.parent()?.to_path_buf();
        if parent == current {
            return None;
        }
        current = parent;
    }
}

/// 원본 `getAncestorDirs`: `cwd`에서 `stop_at`까지(포함), `exclude`는 뺀다.
fn get_ancestor_dirs(cwd: &Path, stop_at: Option<&Path>, exclude: Option<&Path>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut current = resolve(cwd);
    let stop = stop_at.map(|p| norm(&resolve(p)));
    let excl = exclude.map(|p| norm(&resolve(p)));
    loop {
        let n = norm(&current);
        if excl.as_ref() != Some(&n) {
            out.push(current.clone());
        }
        if stop.as_ref() == Some(&n) {
            break;
        }
        let Some(parent) = current.parent().map(Path::to_path_buf) else { break };
        if parent == current {
            break;
        }
        current = parent;
    }
    out
}

/// 사용자 범위 스캔 디렉터리(우선순위 높은 순). 원본 `getUserSkillScanDirs`.
fn user_skill_scan_dirs(home: &Path, config_dir_name: &str, agent_dir: &Path) -> Vec<PathBuf> {
    let config_dir_name = cfg_name(config_dir_name);
    let resolved = resolve(agent_dir);
    let default_agent = join_norm(home, &[config_dir_name, "agent"]);
    if norm(&resolved) != norm(&default_agent) {
        return vec![resolved.join("skills")];
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    for d in [resolved.join("skills"), join_norm(home, &[config_dir_name, "skills"]), join_norm(home, &[".gjc", "skills"])] {
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    dirs
}

// ───────────────────────────── 스킬 스캔 ─────────────────────────────

/// 스캔으로 찾은 스킬 하나.
#[derive(Debug, Clone)]
pub struct ScannedSkill {
    pub name: String,
    /// `SKILL.md`의 실경로.
    pub path: PathBuf,
    pub frontmatter: Map<String, Value>,
    pub level: Level,
}

#[derive(Default)]
struct ScanOut {
    items: Vec<ScannedSkill>,
    warnings: Vec<String>,
}

struct ScanOpts<'a> {
    dir: &'a Path,
    /// 이 루트 자신이 심볼릭 링크이면 안 되는 사용자 에이전트 디렉터리.
    authority_root: Option<&'a Path>,
    level: Level,
    /// 프로젝트 스캔: 스캔 디렉터리 자신이 링크여도 되는 저장소 루트.
    link_containment_root: Option<&'a Path>,
    allow_external_user_skill_symlinks: bool,
}

/// 원본 `captureDirectoryIdentity`(링크 불허): 링크가 아닌 디렉터리이면 실경로.
fn capture_directory_identity(root: &Path) -> io::Result<Option<PathBuf>> {
    let observed = fs::symlink_metadata(root)?;
    if observed.file_type().is_symlink() || !observed.is_dir() {
        return Ok(None);
    }
    let real = fs::canonicalize(root)?;
    let resolved = fs::metadata(&real)?;
    if !resolved.is_dir() || observed.dev() != resolved.dev() || observed.ino() != resolved.ino() {
        return Ok(None);
    }
    Ok(Some(real))
}

enum Prep {
    Ready { real_root: PathBuf, entries: Vec<(String, bool, bool)> },
    Refuse(String),
    Silent,
}

fn err_text(e: &io::Error) -> String {
    format!("Error: {e}")
}

/// 스캔 루트 검증과 항목 나열(원본 `scanSkillsFromDir`의 큰 try 블록).
fn prepare_scan(opts: &ScanOpts<'_>, scan_dir: &Path, repo_real: Option<&Path>) -> io::Result<Prep> {
    if let Some(authority) = opts.authority_root {
        match capture_directory_identity(authority) {
            Ok(None) => return Ok(Prep::Refuse(format!("Refusing unsafe skill authority root: {}", authority.display()))),
            Ok(Some(_)) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Prep::Silent),
            Err(e) => return Err(e),
        }
    }
    let real_root;
    if let Some(repo_real) = repo_real {
        // 스캔 디렉터리 자신이 링크일 수 있다(저장소 안을 가리킬 때만).
        let observed = fs::symlink_metadata(scan_dir)?;
        let mut link_target: Option<PathBuf> = None;
        if observed.file_type().is_symlink() {
            let target_path = match fs::canonicalize(scan_dir) {
                Ok(p) => p,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    return Err(io::Error::other(format!("Dangling skills directory link: {}", scan_dir.display())));
                }
                Err(e) => return Err(e),
            };
            link_target = capture_directory_identity(&target_path)?;
        }
        let captured = match link_target {
            Some(t) => Some(t),
            None => capture_directory_identity(scan_dir)?,
        };
        let Some(captured) = captured else {
            return Ok(Prep::Refuse(format!("Refusing unsafe skills directory: {}", opts.dir.display())));
        };
        if !is_within_or_equal(repo_real, &captured) {
            return Ok(Prep::Refuse(format!("Refusing skills directory outside repository root: {}", opts.dir.display())));
        }
        real_root = captured;
    } else {
        match capture_directory_identity(scan_dir)? {
            Some(r) => real_root = r,
            None => return Ok(Prep::Refuse(format!("Refusing unsafe skills directory: {}", opts.dir.display()))),
        }
    }
    let mut entries = Vec::new();
    for e in fs::read_dir(scan_dir)? {
        let e = e?;
        let ft = e.file_type()?;
        entries.push((e.file_name().to_string_lossy().to_string(), ft.is_dir(), ft.is_symlink()));
    }
    Ok(Prep::Ready { real_root, entries })
}

static OPENING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^---[ \t]*(?:\r?\n|$)").expect("정규식"));
static CLOSING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\r?\n---[ \t]*(?:\r?\n|$)").expect("정규식"));

/// SKILL.md의 앞머리만 안전하게 읽는다. 앞머리가 없으면 `None`과 파일 크기.
fn read_skill_frontmatter(skill_path: &Path) -> io::Result<(Option<Map<String, Value>>, u64)> {
    let mut f = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(skill_path)?;
    let meta = f.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(io::Error::other(format!("Unsafe skill file: {}", skill_path.display())));
    }
    let size = meta.len();
    let limit = size.min(FRONTMATTER_SCAN_TOTAL_BYTES);
    let mut buf = Vec::new();
    (&mut f).take(limit).read_to_end(&mut buf)?;
    let prefix = String::from_utf8_lossy(&buf).to_string();
    let Some(opening) = OPENING.find(&prefix) else { return Ok((None, size)) };
    let after = &prefix[opening.end()..];
    let Some(closing) = CLOSING.find(after) else { return Ok((None, size)) };
    let bounded = &prefix[..opening.end() + closing.end()];
    Ok((Some(parse_frontmatter(bounded).frontmatter), size))
}

fn js_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(_) => true,
    }
}

/// 스킬 하나를 읽는다. 원본 `loadSkill`.
fn load_skill(candidate: &Path, real_root: &Path, opts: &ScanOpts<'_>, warnings: &mut Vec<String>) -> Option<ScannedSkill> {
    let fail = |e: &io::Error, warnings: &mut Vec<String>| {
        if e.kind() != io::ErrorKind::NotFound {
            warnings.push(format!("Failed to read skill file: {}", candidate.display()));
        }
    };
    // 링크 정체 포착: 상위 디렉터리와 SKILL.md 자신.
    let parent = candidate.parent().unwrap_or(Path::new("/"));
    let mut links: Vec<(PathBuf, PathBuf, bool)> = Vec::new(); // (링크 경로, 대상 실경로, 대상이 디렉터리인가)
    for p in [parent, candidate] {
        match fs::symlink_metadata(p) {
            Err(e) => {
                fail(&e, warnings);
                return None;
            }
            Ok(m) if m.file_type().is_symlink() => {
                let real = match fs::canonicalize(p) {
                    Ok(r) => r,
                    Err(e) => {
                        fail(&e, warnings);
                        return None;
                    }
                };
                let t = match fs::metadata(&real) {
                    Ok(t) => t,
                    Err(e) => {
                        fail(&e, warnings);
                        return None;
                    }
                };
                if t.is_dir() || t.is_file() {
                    links.push((p.to_path_buf(), real, t.is_dir()));
                }
            }
            Ok(_) => {}
        }
    }
    let skill_path = match fs::canonicalize(candidate) {
        Ok(p) => p,
        Err(e) => {
            fail(&e, warnings);
            return None;
        }
    };
    let allow_outside = opts.allow_external_user_skill_symlinks && opts.level == Level::User;
    let within = is_within_root(real_root, &skill_path);
    if !within && !allow_outside {
        let remedy = if opts.level == Level::User {
            let grand = skill_path.parent().and_then(Path::parent).map(|p| p.display().to_string()).unwrap_or_default();
            format!("add {grand} to skills.customDirectories to load it, or enable skills.trustUserSkills")
        } else {
            "keep project skill targets inside the skills scan root".to_string()
        };
        warnings.push(format!("Refusing skill path outside scan root: {} (resolves to {}; {remedy})", candidate.display(), skill_path.display()));
        return None;
    }
    let stat = match fs::metadata(&skill_path) {
        Ok(s) => s,
        Err(e) => {
            fail(&e, warnings);
            return None;
        }
    };
    if !stat.is_file() || stat.nlink() != 1 {
        warnings.push(format!("Skill path is not a regular file: {}", candidate.display()));
        return None;
    }
    if !within && allow_outside {
        let file_link = links.iter().find(|(p, _, _)| p == candidate);
        let parent_link = links.iter().find(|(p, _, _)| p == parent);
        let captured = match (file_link, parent_link) {
            (Some((_, real, false)), _) => Some(real.clone()),
            (_, Some((_, real, true))) => Some(real.join(candidate.file_name().unwrap_or(OsStr::new("SKILL.md")))),
            _ => None,
        };
        if captured.as_ref().is_none_or(|c| norm(&skill_path) != norm(c)) {
            warnings.push(format!("Refusing skill path not bound to its captured external link target: {}", candidate.display()));
            return None;
        }
    }
    let (frontmatter, size) = match read_skill_frontmatter(&skill_path) {
        Ok(r) => r,
        Err(e) => {
            fail(&e, warnings);
            return None;
        }
    };
    let Some(frontmatter) = frontmatter else {
        if size > FRONTMATTER_SCAN_TOTAL_BYTES {
            warnings.push(format!("Skill frontmatter exceeded {FRONTMATTER_SCAN_TOTAL_BYTES} byte scan cap: {}", skill_path.display()));
        } else {
            warnings.push(format!(
                "Skill file has no parseable frontmatter (expected a leading `---` YAML block with name/description): {}",
                skill_path.display()
            ));
        }
        return None;
    };
    if frontmatter.get("enabled") == Some(&Value::Bool(false)) {
        return None;
    }
    if !js_truthy(frontmatter.get("description")) {
        warnings.push(format!("Skill is missing a description in frontmatter: {}", skill_path.display()));
        return None;
    }
    let dir_name = skill_path.parent().and_then(Path::file_name).map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let name = match frontmatter.get("name") {
        Some(Value::String(s)) => {
            let t = js_trim(s);
            if t.is_empty() { dir_name } else { t.to_string() }
        }
        _ => dir_name,
    };
    Some(ScannedSkill { name, path: skill_path, frontmatter, level: opts.level })
}

/// 원본 `scanSkillsFromDir`(`requireDescription: true` 고정, 고립 홈 없음). 던져진 오류는 `Err`.
fn scan_skills_from_dir(opts: &ScanOpts<'_>) -> Result<ScanOut, String> {
    let mut out = ScanOut::default();
    if opts.link_containment_root.is_some() && opts.level != Level::Project {
        out.warnings.push(format!("Refusing link containment root outside project scope: {}", opts.link_containment_root.map(|p| p.display().to_string()).unwrap_or_default()));
        return Ok(out);
    }
    let scan_dir = if opts.link_containment_root.is_some() { resolve(opts.dir) } else { opts.dir.to_path_buf() };
    let mut repo_real: Option<PathBuf> = None;
    if let Some(root) = opts.link_containment_root {
        let lexical = resolve(root);
        let probe = (|| -> io::Result<Option<PathBuf>> {
            let real = fs::canonicalize(&lexical)?;
            capture_directory_identity(&real)
        })();
        match probe {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(err_text(&e)),
            Ok(None) => {
                out.warnings.push(format!("Refusing unsafe repository root: {}", root.display()));
                return Ok(out);
            }
            Ok(Some(real)) => repo_real = Some(real),
        }
        let dir_abs = resolve(opts.dir);
        let escapes = match dir_abs.strip_prefix(&lexical) {
            Ok(rest) => rest.to_string_lossy().starts_with(".."),
            Err(_) => true,
        };
        if escapes {
            out.warnings.push(format!("Refusing skills directory outside repository root: {}", opts.dir.display()));
            return Ok(out);
        }
    }
    let (real_root, entries) = match prepare_scan(opts, &scan_dir, repo_real.as_deref()) {
        Ok(Prep::Ready { real_root, entries }) => (real_root, entries),
        Ok(Prep::Refuse(w)) => {
            out.warnings.push(w);
            return Ok(out);
        }
        Ok(Prep::Silent) => return Ok(out),
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                out.warnings.push(format!("Failed to read skills directory: {} ({})", scan_dir.display(), err_text(&e)));
            }
            return Ok(out);
        }
    };
    for (name, is_dir, is_symlink) in entries {
        if name.starts_with('.') || (!is_dir && !is_symlink) {
            continue;
        }
        let candidate = scan_dir.join(&name).join("SKILL.md");
        if let Some(s) = load_skill(&candidate, &real_root, opts, &mut out.warnings) {
            out.items.push(s);
        }
    }
    out.items.sort_by(|a, b| compare_skill_order(&a.name, &a.path.to_string_lossy(), &b.name, &b.path.to_string_lossy()));
    Ok(out)
}

// ───────────────────────────── 발견 ─────────────────────────────

/// 발견 결과 후보 하나. 직렬화 모양은 원본 `RuntimeSkillDiscoveryCandidate`.
#[derive(Debug, Clone, Serialize)]
pub struct Candidate {
    pub name: String,
    pub description: String,
    pub source: String,
    pub path: String,
    #[serde(rename = "useWhen", skip_serializing_if = "Option::is_none")]
    pub use_when: Option<Vec<String>>,
}

pub struct DiscoverOptions<'a> {
    pub cwd: &'a Path,
    pub home: &'a Path,
    pub agent_dir: &'a Path,
    pub config_dir_name: &'a str,
    pub query: Option<&'a str>,
    pub source: SourceScope,
    pub limit: Option<f64>,
    pub offset: Option<usize>,
    pub policy: &'a SkillPolicy,
}

pub struct DiscoveryResult {
    pub candidates: Vec<Candidate>,
    /// 질의 필터가 돌아간 중복 제거된 스킬 수(번들 포함).
    pub scanned: usize,
    pub matching: usize,
    pub offset: usize,
    pub next_offset: Option<usize>,
    pub diagnostics: Vec<String>,
}

fn normalize_limit(limit: Option<f64>) -> usize {
    match limit {
        Some(l) if l.is_finite() => (l.trunc().clamp(1.0, SKILL_DISCOVERY_MAX_LIMIT as f64)) as usize,
        _ => DEFAULT_LIMIT,
    }
}

fn push_diag(d: &mut Vec<String>, m: String) {
    if d.len() < MAX_DIAGNOSTICS {
        d.push(m);
    }
}

fn use_when(fm: &Map<String, Value>) -> Option<Vec<String>> {
    let mut values: Vec<String> = Vec::new();
    match fm.get("globs") {
        Some(Value::Array(a)) => values.extend(a.iter().filter_map(|v| v.as_str().map(str::to_string))),
        Some(Value::String(s)) => values.push(s.clone()),
        _ => {}
    }
    for key in ["use_when", "useWhen", "conditions"] {
        match fm.get(key) {
            Some(Value::String(s)) => values.push(s.clone()),
            Some(Value::Array(a)) => values.extend(a.iter().filter_map(|v| v.as_str().map(str::to_string))),
            _ => {}
        }
    }
    if values.is_empty() { None } else { Some(values) }
}

fn matches_query(c: &Candidate, query: &str) -> bool {
    let lowered = query.trim().to_lowercase();
    let terms: Vec<&str> = lowered.split_whitespace().collect();
    if terms.is_empty() {
        return true;
    }
    if terms.contains(&c.name.to_lowercase().as_str()) {
        return true;
    }
    let mut parts: Vec<&str> = vec![&c.name, &c.description, &c.source];
    if let Some(u) = &c.use_when {
        parts.extend(u.iter().map(String::as_str));
    }
    let haystack = parts.join("\n").to_lowercase();
    terms.iter().all(|t| haystack.contains(t))
}

fn is_disabled(name: &str, policy: &SkillPolicy) -> bool {
    let id = format!("skill:{name}");
    policy.disabled_extensions.contains(&id)
}

fn is_allowed_by_policy(name: &str, path: &Path, policy: &SkillPolicy, diagnostics: &mut Vec<String>) -> bool {
    if is_canonical_workflow_alias(name) {
        push_diag(
            diagnostics,
            format!(
                "skill \"{name}\" is a bundled GJC workflow skill and always resolves to the bundled definition; the filesystem copy at {} is shadowed",
                path.display()
            ),
        );
        return false;
    }
    if is_disabled(name, policy) {
        push_diag(diagnostics, format!("skill \"{name}\" is disabled via disabledExtensions; ignoring {}", path.display()));
        return false;
    }
    if !policy.ignored_skills.is_empty() && glob_matches(&policy.ignored_skills, name) {
        push_diag(diagnostics, format!("skill \"{name}\" is filtered by skills.ignoredSkills; ignoring {}", path.display()));
        return false;
    }
    if !policy.include_skills.is_empty() && !glob_matches(&policy.include_skills, name) {
        push_diag(diagnostics, format!("skill \"{name}\" does not match skills.includeSkills; ignoring {}", path.display()));
        return false;
    }
    true
}

fn custom_skill_dirs(policy: &SkillPolicy, home: &Path) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    for d in policy.custom_directories.iter().filter(|d| !js_trim(d).is_empty()) {
        let e = expand_tilde(d, home);
        if !seen.contains(&e) {
            seen.push(e);
        }
    }
    seen
}

/// 원본 `diagnoseCustomDir`.
fn diagnose_custom_dir(dir: &str, diagnostics: &mut Vec<String>) {
    match fs::symlink_metadata(dir) {
        Ok(m) if m.file_type().is_symlink() => {
            if fs::metadata(dir).is_err() {
                push_diag(
                    diagnostics,
                    format!("skills.customDirectories entry \"{dir}\" is a dangling symlink (target missing, likely a purged plugin cache dir); fix or remove it"),
                );
            }
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => push_diag(
            diagnostics,
            format!("skills.customDirectories entry \"{dir}\" does not exist (missing directory, likely a purged plugin cache dir); fix or remove it"),
        ),
        Err(_) => {}
    }
}

struct Item {
    skill: ScannedSkill,
    level: Level,
    priority: i32,
}

struct ScanJob {
    items: Vec<Item>,
    warnings: Vec<String>,
    label: String,
    error: Option<String>,
}

fn run_scan(label: String, opts: &ScanOpts<'_>, priority: i32) -> ScanJob {
    match scan_skills_from_dir(opts) {
        Ok(out) => ScanJob {
            items: out.items.into_iter().map(|skill| Item { level: opts.level, skill, priority }).collect(),
            warnings: out.warnings,
            label,
            error: None,
        },
        Err(e) => ScanJob { items: Vec::new(), warnings: Vec::new(), label: String::new(), error: Some(e) },
    }
}

fn bundled_candidates() -> Vec<Candidate> {
    bundled::SKILLS
        .iter()
        .map(|s| Candidate {
            name: s.name.to_string(),
            description: s.description.to_string(),
            source: "bundled".to_string(),
            path: format!("embedded:gjc/{}", s.relative_path),
            use_when: None,
        })
        .collect()
}

struct ConventionScan {
    host: &'static str,
    dir: &'static str,
    scope: Level,
    skills: Vec<ScannedSkill>,
}

fn convention_scan(dir: &Path, level: Level) -> Vec<ScannedSkill> {
    scan_skills_from_dir(&ScanOpts { dir, authority_root: None, level, link_containment_root: None, allow_external_user_skill_symlinks: false })
        .map(|o| o.items)
        .unwrap_or_default()
}

/// 원본 `collectConventionImportCandidates`: Claude Code·Codex 배치를 가져오기 후보로 나열한다.
fn collect_convention_import_candidates(cwd: &Path, home: &Path, repo_root: Option<&Path>, source: SourceScope, policy: &SkillPolicy) -> Vec<ConventionScan> {
    let mut scans = Vec::new();
    if source.covers(Level::Project) && source_enabled(Level::Project, policy) {
        // Claude: cwd에서 저장소 루트(없으면 홈)까지 조상마다 `.claude/skills`.
        let mut items = Vec::new();
        let mut current = cwd.to_path_buf();
        let stop = repo_root.map(Path::to_path_buf).unwrap_or_else(|| home.to_path_buf());
        loop {
            items.extend(convention_scan(&current.join(".claude").join("skills"), Level::Project));
            if current == stop {
                break;
            }
            let Some(parent) = current.parent().map(Path::to_path_buf) else { break };
            if parent == current {
                break;
            }
            current = parent;
        }
        scans.push(ConventionScan { host: "Claude Code", dir: ".claude/skills", scope: Level::Project, skills: items });
        scans.push(ConventionScan { host: "Codex", dir: ".codex/skills", scope: Level::Project, skills: convention_scan(&cwd.join(".codex").join("skills"), Level::Project) });
    }
    if source.covers(Level::User) && source_enabled(Level::User, policy) {
        scans.push(ConventionScan { host: "Claude Code", dir: "~/.claude/skills", scope: Level::User, skills: convention_scan(&home.join(".claude").join("skills"), Level::User) });
        scans.push(ConventionScan { host: "Codex", dir: "~/.codex/skills", scope: Level::User, skills: convention_scan(&home.join(".codex").join("skills"), Level::User) });
    }
    scans
}

/// `list_convention_skill_import_sources`의 항목(원본 `ConventionSkillImportSource`).
#[derive(Debug, Clone)]
pub struct ConventionSkillSource {
    pub scope: Level,
    pub name: String,
    /// `SKILL.md` 경로.
    pub path: PathBuf,
}

/// 원본 `listConventionSkillImportSources`(`host` 하나): Claude는 cwd에서 저장소 루트(없으면 홈)까지 조상마다
/// `.claude/skills`와 `~/.claude/skills`, Codex는 `<cwd>/.codex/skills`와 `~/.codex/skills`. 정책과 무관하게 전부 읽고
/// `범위:이름`이 같으면 먼저 온 쪽만 남긴 뒤 `compareSkillOrder`로 정렬한다.
pub fn list_convention_skill_import_sources(cwd: &Path, home: &Path, claude: bool) -> Vec<ConventionSkillSource> {
    let repo_root = find_repo_root(cwd);
    let mut items = Vec::new();
    if claude {
        let stop = repo_root.clone().unwrap_or_else(|| home.to_path_buf());
        let mut current = cwd.to_path_buf();
        loop {
            items.extend(convention_scan(&current.join(".claude").join("skills"), Level::Project));
            if current == stop {
                break;
            }
            let Some(parent) = current.parent().map(Path::to_path_buf) else { break };
            if parent == current {
                break;
            }
            current = parent;
        }
        items.extend(convention_scan(&home.join(".claude").join("skills"), Level::User));
    } else {
        items.extend(convention_scan(&cwd.join(".codex").join("skills"), Level::Project));
        items.extend(convention_scan(&home.join(".codex").join("skills"), Level::User));
    }
    let mut seen = HashSet::new();
    let mut out: Vec<ConventionSkillSource> = items
        .into_iter()
        .filter(|s| seen.insert((s.level == Level::Project, s.name.clone())))
        .map(|s| ConventionSkillSource { scope: s.level, name: s.name, path: s.path })
        .collect();
    out.sort_by(|a, b| compare_skill_order(&a.name, &a.path.to_string_lossy(), &b.name, &b.path.to_string_lossy()));
    out
}

/// 원본 `reportConventionImportCandidates`. 프로젝트 → 사용자, 호스트 → 디렉터리 순.
fn report_convention_import_candidates(mut scans: Vec<ConventionScan>, seen_names: &mut HashSet<String>, diagnostics: &mut Vec<String>) {
    let rank = |s: &ConventionScan| if s.scope == Level::Project { 0 } else { 1 };
    scans.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.host.cmp(b.host)).then_with(|| a.dir.cmp(b.dir)));
    for scan in scans {
        for skill in scan.skills {
            let id = skill_filesystem_identity(&skill.name);
            if !seen_names.insert(id) {
                continue;
            }
            let p = skill.path.display();
            push_diag(
                diagnostics,
                format!(
                    "skill \"{}\" found at {p} ({} convention): import sources are not loaded directly; copy it into a trusted .gjc/skills directory to enable it, e.g. mkdir -p .gjc/skills/{} && cp {p} .gjc/skills/{}/SKILL.md",
                    skill.name, scan.host, skill.name, skill.name
                ),
            );
        }
    }
}

/// 원본 `describeDisabledSkillScopes`.
pub fn describe_disabled_skill_scopes(source: SourceScope, policy: &SkillPolicy) -> Option<String> {
    if !policy.enabled {
        return Some("Runtime skill discovery is disabled: `skills.enabled` is false, so no skill directories were searched. Enable it with `gjc config set skills.enabled true`.".to_string());
    }
    let mut skipped = Vec::new();
    let mut commands = Vec::new();
    if source.covers(Level::Project) && !resolve_skill_scope_trust(policy, Level::Project) {
        skipped.push("project (`skills.trustProjectSkills` is false)");
        commands.push("`gjc config set skills.trustProjectSkills true`");
    }
    if source.covers(Level::User) && !resolve_skill_scope_trust(policy, Level::User) {
        skipped.push("user (`skills.trustUserSkills` is false)");
        commands.push("`gjc config set skills.trustUserSkills true`");
    }
    if skipped.is_empty() {
        return None;
    }
    Some(format!("Skill discovery skipped disabled scope(s): {}. Enable them with {}.", skipped.join(", "), commands.join(" and ")))
}

/// 원본 `describeNoSkillMatch`.
pub fn describe_no_skill_match(query: Option<&str>, scanned: usize) -> Option<String> {
    let trimmed = js_trim(query.unwrap_or(""));
    if trimmed.is_empty() || scanned == 0 {
        return None;
    }
    let plural = if scanned == 1 { "" } else { "s" };
    Some(format!(
        "No skill matched every query term ({scanned} skill{plural} scanned). Matching is conjunctive substring: every whitespace-separated term must appear in the skill's name, description, source, or use conditions, unless a term equals the exact skill name. Retry with the exact skill name or fewer terms; a zero-candidate result does not prove no skills exist."
    ))
}

/// 원본 `discoverRuntimeSkills`.
pub fn discover_runtime_skills(o: &DiscoverOptions<'_>) -> DiscoveryResult {
    let policy = o.policy;
    let home = o.home;
    let agent_dir = effective_agent_dir(home, o.config_dir_name, o.agent_dir);
    let mut diagnostics: Vec<String> = Vec::new();
    let repo_root = find_repo_root(o.cwd);
    let project_walk = get_ancestor_dirs(o.cwd, Some(&resolve(repo_root.as_deref().unwrap_or(o.cwd))), Some(home));

    let mut jobs: Vec<ScanJob> = Vec::new();
    if o.source.covers(Level::Project) && source_enabled(Level::Project, policy) {
        for dir in &project_walk {
            let scan = dir.join(".gjc").join("skills");
            jobs.push(run_scan(
                "project .gjc/skills".to_string(),
                &ScanOpts { dir: &scan, authority_root: None, level: Level::Project, link_containment_root: repo_root.as_deref(), allow_external_user_skill_symlinks: false },
                100,
            ));
        }
    }
    if o.source.covers(Level::User) && source_enabled(Level::User, policy) {
        for dir in user_skill_scan_dirs(home, o.config_dir_name, &agent_dir) {
            let authority = (resolve(&dir) == resolve(&agent_dir.join("skills"))).then(|| agent_dir.clone());
            jobs.push(run_scan(
                format!("user {}", dir.display()),
                &ScanOpts { dir: &dir, authority_root: authority.as_deref(), level: Level::User, link_containment_root: None, allow_external_user_skill_symlinks: policy.allow_external_user_skill_symlinks },
                100,
            ));
        }
    }
    if o.source.covers(Level::User) && policy.enabled {
        for dir in custom_skill_dirs(policy, home) {
            let p = PathBuf::from(&dir);
            jobs.push(run_scan(
                format!("custom {dir}"),
                &ScanOpts { dir: &p, authority_root: None, level: Level::User, link_containment_root: None, allow_external_user_skill_symlinks: policy.allow_external_user_skill_symlinks },
                0,
            ));
        }
    }
    // 마켓플레이스 플러그인 스킬: 이 구현에는 플러그인 설치가 없어 항상 비어 있다.
    if policy.enabled && !policy.custom_directories.is_empty() {
        for dir in custom_skill_dirs(policy, home) {
            diagnose_custom_dir(&dir, &mut diagnostics);
        }
    }

    let mut seen_names: HashSet<String> = HashSet::new();
    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut candidates: Vec<Candidate> = Vec::new();
    let mut scanned = 0usize;
    let query = o.query.unwrap_or("");
    // 번들 워크플로 스킬은 프로젝트·사용자 범위가 아니므로 `all`일 때만 들어가고, 신뢰·정책 필터와 무관하다.
    if o.source == SourceScope::All {
        for c in bundled_candidates() {
            seen_names.insert(skill_filesystem_identity(&c.name));
            seen_paths.insert(c.path.clone());
            scanned += 1;
            if matches_query(&c, query) {
                candidates.push(c);
            }
        }
    }
    let mut ordered: Vec<Item> = Vec::new();
    for job in jobs {
        if let Some(e) = job.error {
            push_diag(&mut diagnostics, format!("skill scan failed: {e}"));
            continue;
        }
        if !job.label.is_empty() {
            for w in job.warnings {
                push_diag(&mut diagnostics, format!("{}: {w}", job.label));
            }
        }
        ordered.extend(job.items);
    }
    // 안정 정렬: 프로젝트 → 사용자, 같은 범위에서는 공급자 우선순위 내림차순.
    ordered.sort_by(|a, b| (a.level as u8).cmp(&(b.level as u8)).then(b.priority.cmp(&a.priority)));
    for item in ordered {
        if !is_allowed_by_policy(&item.skill.name, &item.skill.path, policy, &mut diagnostics) {
            continue;
        }
        let real = fs::canonicalize(&item.skill.path).unwrap_or_else(|_| item.skill.path.clone()).to_string_lossy().to_string();
        let identity = skill_filesystem_identity(&item.skill.name);
        if seen_paths.contains(&real) || seen_names.contains(&identity) {
            push_diag(
                &mut diagnostics,
                format!("skill \"{}\" already resolved from a higher-precedence location; ignoring {}", item.skill.name, item.skill.path.display()),
            );
            continue;
        }
        seen_paths.insert(real);
        seen_names.insert(identity);
        let candidate = Candidate {
            name: item.skill.name.clone(),
            description: item.skill.frontmatter.get("description").and_then(Value::as_str).unwrap_or("").to_string(),
            source: item.level.as_str().to_string(),
            path: item.skill.path.to_string_lossy().to_string(),
            use_when: use_when(&item.skill.frontmatter),
        };
        scanned += 1;
        if matches_query(&candidate, query) {
            candidates.push(candidate);
        }
    }
    candidates.sort_by(|a, b| compare_skill_order(&a.name, &a.path, &b.name, &b.path));
    let convention = collect_convention_import_candidates(o.cwd, home, repo_root.as_deref(), o.source, policy);
    report_convention_import_candidates(convention, &mut seen_names, &mut diagnostics);

    let limit = normalize_limit(o.limit);
    let offset = o.offset.unwrap_or(0);
    let matching = candidates.len();
    let page: Vec<Candidate> = candidates.into_iter().skip(offset).take(limit).collect();
    let next_offset = (offset + page.len() < matching).then_some(offset + page.len());
    // 쪽 안내는 상한(`MAX_DIAGNOSTICS`)과 무관하게 직접 붙인다: 잘림이 보이지 않게 되는 것을 막는다.
    if page.is_empty() {
        if offset > 0 && matching > 0 {
            diagnostics.push(format!(
                "no skills at offset {offset}; {matching} matching skill{} total, pass --offset 0 to start over",
                if matching == 1 { "" } else { "s" }
            ));
        }
    } else if let Some(next) = next_offset {
        diagnostics.push(format!(
            "showing {}-{} of {matching} matching skills; pass --offset {next} for the next page, or narrow the query",
            offset + 1,
            offset + page.len()
        ));
    } else if offset > 0 {
        diagnostics.push(format!("showing {}-{} of {matching} matching skills", offset + 1, offset + page.len()));
    }
    DiscoveryResult { candidates: page, scanned, matching, offset, next_offset, diagnostics }
}

fn effective_agent_dir(home: &Path, config_dir_name: &str, agent_dir: &Path) -> PathBuf {
    if agent_dir.as_os_str().is_empty() { join_norm(home, &[cfg_name(config_dir_name), "agent"]) } else { agent_dir.to_path_buf() }
}

pub(super) fn cfg_name(config_dir_name: &str) -> &str {
    if config_dir_name.is_empty() { ".gjc" } else { config_dir_name }
}

// ───────────────────────────── 세션 적재 ─────────────────────────────

/// 본문 출처.
#[derive(Debug, Clone)]
pub enum SkillSource {
    /// 바이너리에 들어 있는 번들 SKILL.md 전체 내용.
    Bundled(&'static str),
    File(PathBuf),
}

/// 세션에 적재된 스킬. 원본 `Skill`.
#[derive(Debug, Clone)]
pub struct LoadedSkill {
    pub name: String,
    pub description: String,
    /// 번들이면 `embedded:gjc/skills/<이름>/SKILL.md`, 아니면 SKILL.md 실경로.
    pub file_path: String,
    pub source: SkillSource,
}

impl LoadedSkill {
    /// 원본 `loadContent`: 번들은 원문 그대로, 파일 스킬은 앞머리를 뗀 본문.
    pub fn load_content(&self) -> io::Result<String> {
        match &self.source {
            SkillSource::Bundled(s) => Ok((*s).to_string()),
            SkillSource::File(p) => {
                let raw = fs::read_to_string(p)?;
                Ok(parse_frontmatter(&raw).body)
            }
        }
    }
}

fn loaded_from_scanned(s: &ScannedSkill) -> LoadedSkill {
    LoadedSkill {
        name: s.name.clone(),
        description: s.frontmatter.get("description").and_then(Value::as_str).unwrap_or("").to_string(),
        file_path: s.path.to_string_lossy().to_string(),
        source: SkillSource::File(s.path.clone()),
    }
}

/// 원본 `loadSkills`(네이티브 공급자 + `skills.customDirectories`). 마켓플레이스 플러그인 스킬은 없다.
pub fn load_skills(cwd: &Path, home: &Path, config_dir_name: &str, agent_dir: &Path, policy: &SkillPolicy) -> Vec<LoadedSkill> {
    if !policy.enabled {
        return Vec::new();
    }
    let agent_dir = effective_agent_dir(home, config_dir_name, agent_dir);
    let project_trusted = resolve_skill_scope_trust(policy, Level::Project);
    let user_trusted = resolve_skill_scope_trust(policy, Level::User);
    let allow_external = policy.allow_external_user_skill_symlinks;

    let repo_root = find_repo_root(cwd);
    // 프로젝트 스캔의 멈춤 지점: 저장소 루트, 없으면 cwd가 홈 안일 때 홈, 아니면 파일시스템 루트까지.
    let stop: Option<PathBuf> = match &repo_root {
        Some(r) => Some(r.clone()),
        None => {
            let rel_ok = resolve(cwd).strip_prefix(resolve(home)).is_ok();
            rel_ok.then(|| home.to_path_buf())
        }
    };
    let mut jobs: Vec<ScanJob> = Vec::new();
    for dir in get_ancestor_dirs(cwd, stop.as_deref(), None).into_iter().filter(|d| resolve(d) != resolve(home)) {
        let scan = dir.join(".gjc").join("skills");
        jobs.push(run_scan(
            String::new(),
            &ScanOpts { dir: &scan, authority_root: None, level: Level::Project, link_containment_root: repo_root.as_deref(), allow_external_user_skill_symlinks: false },
            100,
        ));
    }
    for dir in user_skill_scan_dirs(home, config_dir_name, &agent_dir) {
        let authority = (resolve(&dir) == resolve(&agent_dir.join("skills"))).then(|| agent_dir.clone());
        jobs.push(run_scan(
            String::new(),
            &ScanOpts { dir: &dir, authority_root: authority.as_deref(), level: Level::User, link_containment_root: None, allow_external_user_skill_symlinks: allow_external },
            100,
        ));
    }
    let mut items: Vec<Item> = jobs.into_iter().flat_map(|j| j.items).collect();
    items.retain(|i| {
        let trusted = match i.level {
            Level::User => user_trusted,
            Level::Project => project_trusted,
        };
        trusted && !is_disabled(&i.skill.name, policy) && !glob_matches_ignored(policy, &i.skill.name) && glob_matches_included(policy, &i.skill.name)
    });
    items.sort_by(|a, b| (a.level as u8).cmp(&(b.level as u8)).then(b.priority.cmp(&a.priority)));

    let mut map: Vec<(String, LoadedSkill)> = Vec::new();
    let mut real_paths: HashSet<PathBuf> = HashSet::new();
    for item in &items {
        let resolved = fs::canonicalize(&item.skill.path).unwrap_or_else(|_| item.skill.path.clone());
        if real_paths.contains(&resolved) {
            continue;
        }
        let key = skill_filesystem_identity(&item.skill.name);
        if map.iter().any(|(k, _)| *k == key) {
            continue;
        }
        map.push((key, loaded_from_scanned(&item.skill)));
        real_paths.insert(resolved);
    }
    let mut custom: Vec<(LoadedSkill, PathBuf)> = Vec::new();
    for dir in policy.custom_directories.iter().map(|d| expand_tilde(d, home)) {
        let p = PathBuf::from(&dir);
        let Ok(out) = scan_skills_from_dir(&ScanOpts { dir: &p, authority_root: None, level: Level::User, link_containment_root: None, allow_external_user_skill_symlinks: allow_external }) else {
            continue;
        };
        for s in out.items {
            if is_disabled(&s.name, policy) || glob_matches_ignored(policy, &s.name) || !glob_matches_included(policy, &s.name) {
                continue;
            }
            let real = fs::canonicalize(&s.path).unwrap_or_else(|_| s.path.clone());
            custom.push((loaded_from_scanned(&s), real));
        }
    }
    for (skill, real) in custom {
        if real_paths.contains(&real) {
            continue;
        }
        let key = skill_filesystem_identity(&skill.name);
        if map.iter().any(|(k, _)| *k == key) {
            continue;
        }
        map.push((key, skill));
        real_paths.insert(real);
    }
    let mut skills: Vec<LoadedSkill> = map.into_iter().map(|(_, s)| s).collect();
    skills.sort_by(|a, b| compare_skill_order(&a.name, &a.file_path, &b.name, &b.file_path));
    skills
}

fn glob_matches_ignored(policy: &SkillPolicy, name: &str) -> bool {
    !policy.ignored_skills.is_empty() && glob_matches(&policy.ignored_skills, name)
}

fn glob_matches_included(policy: &SkillPolicy, name: &str) -> bool {
    policy.include_skills.is_empty() || glob_matches(&policy.include_skills, name)
}

/// 원본 `getEmbeddedDefaultGjcSkills`.
fn embedded_default_skills() -> Vec<LoadedSkill> {
    bundled::SKILLS
        .iter()
        .map(|s| LoadedSkill {
            name: s.name.to_string(),
            description: s.description.to_string(),
            file_path: format!("embedded:gjc/{}", s.relative_path),
            source: SkillSource::Bundled(s.content),
        })
        .collect()
}

/// 세션 `skills`: 파일시스템 스킬(활성일 때)에 번들 4종을 덮어쓴 목록(`withEmbeddedDefaultGjcSkills`).
/// `skills.enabled`가 꺼져 있으면 번들 4종뿐이다.
pub fn session_skills(cwd: &Path, home: &Path, config_dir_name: &str, agent_dir: &Path, policy: &SkillPolicy) -> Vec<LoadedSkill> {
    if !policy.enabled {
        return embedded_default_skills();
    }
    let mut by_name: Vec<(String, LoadedSkill)> = Vec::new();
    for s in load_skills(cwd, home, config_dir_name, agent_dir, policy) {
        let key = skill_filesystem_identity(&s.name);
        if !by_name.iter().any(|(k, _)| *k == key) {
            by_name.push((key, s));
        }
    }
    for d in embedded_default_skills() {
        let key = skill_filesystem_identity(&d.name);
        match by_name.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = d,
            None => by_name.push((key, d)),
        }
    }
    by_name.into_iter().map(|(_, s)| s).collect()
}

/// 원본 `findRuntimeSkillByName`: 번들 별칭이면 `None`, 아니면 새로 적재해 이름이 정확히 같은 스킬.
pub fn find_runtime_skill_by_name(cwd: &Path, name: &str, policy: &SkillPolicy, home: &Path, config_dir_name: &str, agent_dir: &Path) -> Option<LoadedSkill> {
    let normalized = js_trim(name);
    if normalized.is_empty() || is_canonical_workflow_alias(normalized) {
        return None;
    }
    load_skills(cwd, home, config_dir_name, agent_dir, policy).into_iter().find(|s| s.name == normalized)
}

// ───────────────────────────── 관리 목록(`/extensions`) ─────────────────────────────

/// 관리용으로 발견한 스킬 하나(원본 `ManagedSkillRecord`).
#[derive(Debug, Clone)]
pub struct ManagedSkill {
    pub name: String,
    pub description: String,
    /// 가져오기 표시(`x-gjc-imported-from`·`xGjcImportedFrom` 앞머리).
    pub imported_from: Option<String>,
    /// 발견된 `SKILL.md` 경로.
    pub path: PathBuf,
    pub level: Level,
    /// 원본 `source` 라벨(`project .gjc/skills` 또는 `user <스캔 폴더>`).
    pub source: String,
    pub hidden: bool,
    pub enabled: bool,
    pub disabled_reason: Option<ManagedDisabled>,
}

/// 원본 `SkillDisabledReason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedDisabled {
    Protected,
    ScopeTrust,
    Ignored,
    Include,
    DisabledExtension,
}

impl ManagedDisabled {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Protected => "protected",
            Self::ScopeTrust => "scope-trust",
            Self::Ignored => "ignored",
            Self::Include => "include",
            Self::DisabledExtension => "disabled-extension",
        }
    }
}

/// 원본 `listNativeSkillsForManagement`: 꺼진·가려진·보호 이름까지 전부 모으는 관리 목록.
/// 프로젝트는 `cwd`의 조상 `.gjc/skills`들(저장소 뿌리까지, 홈 제외), 사용자는 `user_skill_scan_dirs` 순서로 읽고
/// 같은 실경로·같은 이름은 먼저 온 쪽만 남긴다(`seenPaths`·`seenNames`).
pub fn list_native_skills_for_management(cwd: &Path, home: &Path, config_dir_name: &str, agent_dir: &Path, policy: &SkillPolicy) -> Result<Vec<ManagedSkill>, String> {
    let project_trusted = resolve_skill_scope_trust(policy, Level::Project);
    let user_trusted = resolve_skill_scope_trust(policy, Level::User);
    let allow_external = policy.allow_external_user_skill_symlinks;

    let repo_root = find_repo_root(cwd);
    // 원본 `getProjectSkillDirs`: `cwd`에서 저장소 뿌리(없으면 `cwd`)까지 올라가며(홈 제외) `.gjc/skills`를 붙인다.
    let stop = repo_root.clone().unwrap_or_else(|| resolve(cwd));
    let project_dirs: Vec<PathBuf> = get_ancestor_dirs(cwd, Some(&stop), Some(home)).iter().map(|d| d.join(".gjc").join("skills")).collect();

    let mut jobs: Vec<(PathBuf, Level, ScanOut)> = Vec::new();
    if project_trusted {
        for dir in &project_dirs {
            let out = scan_skills_from_dir(&ScanOpts { dir, authority_root: None, level: Level::Project, link_containment_root: repo_root.as_deref(), allow_external_user_skill_symlinks: false })?;
            jobs.push((dir.clone(), Level::Project, out));
        }
    }
    if user_trusted {
        for dir in user_skill_scan_dirs(home, config_dir_name, agent_dir) {
            let authority = (resolve(&dir) == resolve(&agent_dir.join("skills"))).then_some(agent_dir);
            let out = scan_skills_from_dir(&ScanOpts { dir: &dir, authority_root: authority, level: Level::User, link_containment_root: None, allow_external_user_skill_symlinks: allow_external })?;
            jobs.push((dir, Level::User, out));
        }
    }

    let mut records: Vec<ManagedSkill> = Vec::new();
    let mut seen_names: HashSet<String> = HashSet::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    for (dir, level, out) in jobs {
        let source = if level == Level::Project { "project .gjc/skills".to_string() } else { format!("user {}", dir.display()) };
        for skill in out.items {
            let real = fs::canonicalize(&skill.path).unwrap_or_else(|_| skill.path.clone());
            if !seen_paths.insert(real) {
                continue;
            }
            let mut enabled = true;
            let mut disabled_reason = None;
            if is_canonical_workflow_alias(&skill.name) {
                enabled = false;
                disabled_reason = Some(ManagedDisabled::Protected);
            } else if !resolve_skill_scope_trust(policy, level) {
                enabled = false;
                disabled_reason = Some(ManagedDisabled::ScopeTrust);
            } else if glob_matches(&policy.ignored_skills, &skill.name) {
                enabled = false;
                disabled_reason = Some(ManagedDisabled::Ignored);
            } else if !policy.include_skills.is_empty() && !glob_matches(&policy.include_skills, &skill.name) {
                enabled = false;
                disabled_reason = Some(ManagedDisabled::Include);
            } else if is_disabled(&skill.name, policy) {
                enabled = false;
                disabled_reason = Some(ManagedDisabled::DisabledExtension);
            }
            if seen_names.insert(skill.name.clone()) {
                let imported_from = skill
                    .frontmatter
                    .get("xGjcImportedFrom")
                    .or_else(|| skill.frontmatter.get("x-gjc-imported-from"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                records.push(ManagedSkill {
                    name: skill.name.clone(),
                    description: skill.frontmatter.get("description").and_then(Value::as_str).unwrap_or_default().to_string(),
                    imported_from,
                    path: skill.path.clone(),
                    level,
                    source: source.clone(),
                    hidden: skill.frontmatter.get("hide") == Some(&Value::Bool(true)),
                    enabled,
                    disabled_reason,
                });
            }
        }
    }
    records.sort_by(|a, b| compare_skill_order(&a.name, &a.path.to_string_lossy(), &b.name, &b.path.to_string_lossy()));
    Ok(records)
}

//! 계획 단계 경로 판정(원본 `workflow-mutation-guard.ts` 3841~4133행)과 그 아래 보조:
//! `tools/path-utils.ts`의 `resolveToCwd`, `utils/env-file.ts`의 `projectEnvSnapshot`·`canonicalEnvKey`,
//! `autoresearch/git.ts`의 `isAutoresearchAuthorizedResearchPath`·`autoresearch/harness.ts`의 `normalizePathSpec`,
//! `tools/ast-edit-write-path.ts`의 `resolveAstEditPreviewWritePaths`·`canonicalizeAstEditWritePath`.
//!
//! 원본과 다른 점:
//! - `startupTempSnapshot`은 모듈 import 시점이 아니라 첫 호출 시점의 `process.cwd()` 스냅숍이다(LazyLock).
//! - `local://` 풀이는 `crate::local::resolve_local`을 쓴다(세션 범위가 없으면 미해석=unknown).
//! - darwin 전용 `getconf` 호출은 `cfg!(target_os = "macos")`일 때만 돌린다.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use gjc_core::SessionScope;
use regex::Regex;

use super::state::GJC_SESSION_PREFIX;
use super::ExtractedTargets;
use super::state::session_dir_name;

/// 원본 `ARCHIVE_OR_SQLITE_BASE_RE`.
static ARCHIVE_OR_SQLITE_BASE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(.+?\.(?:tar\.gz|sqlite3|sqlite|db3|zip|tgz|tar|db))(?:$|:)").unwrap());
/// 원본 `INTERNAL_SCHEME_RE`.
static INTERNAL_SCHEME_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^[a-z][a-z0-9+.-]*://").unwrap());
/// 원본 `TOP_LEVEL_INTERNAL_URL_PREFIXES`(`path-utils.ts`): 파일시스템 경로로 풀 수 없는 내부 주소.
const INTERNAL_URL_PREFIXES: [&str; 4] = ["agent://", "artifact://", "rule://", "local://"];

// ───────────────────────────── Node path 보조 ─────────────────────────────

/// `path.resolve`: 절대면 정규형, 아니면 cwd에 이어 붙인 정규형(파일 시스템은 보지 않는다).
fn path_resolve(base: &Path, p: &str) -> PathBuf {
    let pb = PathBuf::from(p);
    if pb.is_absolute() { crate::path::lexical_normalize(&pb) } else { crate::path::lexical_normalize(&base.join(pb)) }
}

/// `path.relative`(POSIX): 절대 `from`에서 절대 `to`까지의 상대 철자.
fn path_relative(from: &Path, to: &Path) -> String {
    let a = crate::path::lexical_normalize(from);
    let b = crate::path::lexical_normalize(to);
    let ac: Vec<String> = a.components().filter_map(|c| match c { std::path::Component::RootDir => None, other => Some(other.as_os_str().to_string_lossy().into_owned()) }).collect();
    let bc: Vec<String> = b.components().filter_map(|c| match c { std::path::Component::RootDir => None, other => Some(other.as_os_str().to_string_lossy().into_owned()) }).collect();
    let common = ac.iter().zip(bc.iter()).take_while(|(x, y)| x == y).count();
    let mut parts: Vec<String> = vec!["..".to_string(); ac.len() - common];
    parts.extend(bc[common..].iter().cloned());
    parts.join("/")
}

/// 원본 `normalizePosix`.
fn normalize_posix(v: &str) -> String {
    v.replace('\\', "/")
}

/// 원본 `isPathWithin`: `target`이 `root`와 같거나 그 아래인가.
fn is_path_within(root: &Path, target: &Path) -> bool {
    let rel = path_relative(root, target);
    rel.is_empty() || (!rel.starts_with("..") && !rel.starts_with('/'))
}

// ───────────────────────────── 대상 경로 해석 ─────────────────────────────

/// 원본 `stripSelectorBase`: 아카이브·SQLite의 `:selector` 꼬리를 떼고 파일 이름만 남긴다.
fn strip_selector_base(raw_path: &str) -> &str {
    if let Some(m) = ARCHIVE_OR_SQLITE_BASE_RE.captures(raw_path)
        && let Some(base) = m.get(1)
    {
        return base.as_str();
    }
    raw_path
}

/// 원본 `resolveToCwd`의 파일시스템 부분: `~`·`file://`·`@` 확장 뒤 cwd 기준 해석.
/// 내부 주소(`agent://` 등)는 원본이 던지는 것처럼 `None`이다(호출부가 unknown으로 본다).
fn resolve_to_cwd(file_path: &str, cwd: &Path) -> Option<PathBuf> {
    let normalized = crate::local::normalize_local_scheme(file_path);
    let expanded = crate::path::expand_path(&normalized);
    let expanded = crate::local::normalize_local_scheme(&expanded);
    if INTERNAL_URL_PREFIXES.iter().any(|p| expanded.starts_with(p)) {
        return None;
    }
    if expanded.chars().all(|c| c == '/') {
        return Some(crate::path::lexical_normalize(cwd));
    }
    let pb = PathBuf::from(&expanded);
    Some(if pb.is_absolute() { pb } else { path_resolve(cwd, &expanded) })
}

/// 원본 `resolveRawPath`.
pub(crate) struct RawPath {
    pub(crate) absolute: Option<PathBuf>,
    pub(crate) unknown: bool,
}

pub(crate) fn resolve_raw_path(cwd: &Path, scope: Option<&SessionScope>, raw_path: &str) -> RawPath {
    let normalized = raw_path.trim();
    if normalized.is_empty() {
        return RawPath { absolute: None, unknown: true };
    }
    if normalized == "." {
        return RawPath { absolute: Some(crate::path::lexical_normalize(cwd)), unknown: false };
    }
    if normalized.starts_with("local://") || normalized.starts_with("local:/") {
        return match scope {
            None => RawPath { absolute: None, unknown: true },
            Some(scope) => match crate::local::resolve_local(Some(scope), normalized) {
                Ok(p) => RawPath { absolute: Some(p), unknown: false },
                Err(_) => RawPath { absolute: None, unknown: true },
            },
        };
    }
    if INTERNAL_SCHEME_RE.is_match(normalized) {
        return RawPath { absolute: None, unknown: true };
    }
    let base = strip_selector_base(normalized);
    match resolve_to_cwd(base, cwd) {
        Some(p) => RawPath { absolute: Some(p), unknown: false },
        None => RawPath { absolute: None, unknown: true },
    }
}

/// 원본 `relativeGjcSegments`: cwd 안의 경로 조각(`.gjc`가 첫 조각인지 본다).
fn relative_gjc_segments(cwd: &Path, scope: Option<&SessionScope>, raw_path: &str) -> Option<Vec<String>> {
    let resolved = resolve_raw_path(cwd, scope, raw_path);
    if resolved.unknown {
        return None;
    }
    let absolute = resolved.absolute?;
    let relative = path_relative(&crate::path::lexical_normalize(cwd), &crate::path::lexical_normalize(&absolute));
    if relative.is_empty() || relative.starts_with("..") || relative.starts_with('/') {
        return None;
    }
    Some(normalize_posix(&relative).split('/').filter(|s| !s.is_empty()).map(str::to_string).collect())
}

/// 원본 `workflowModeStateFileName`.
fn workflow_mode_state_file_name(skill: &str) -> String {
    format!("{skill}-state.json")
}

/// 원본 `sanctionedWorkflowStateCommand`.
pub(crate) fn sanctioned_workflow_state_command(skill: &str) -> String {
    format!("gjc state {skill} write --input '<json>'")
}

/// 원본 `blockedWorkflowStateSkill`: `.gjc` 상태 파일에 대응하는 워크플로 스킬.
fn blocked_workflow_state_skill(cwd: &Path, scope: Option<&SessionScope>, raw_path: &str) -> Option<&'static str> {
    let segments = relative_gjc_segments(cwd, scope, raw_path)?;
    if segments.first().map(String::as_str) != Some(".gjc") {
        return None;
    }
    let generated_root = if segments.get(1).is_some_and(|s| s.starts_with(GJC_SESSION_PREFIX)) { segments.get(2) } else { segments.get(1) };
    let generated_root = generated_root.map(String::as_str);
    if generated_root == Some("specs") || generated_root == Some("plans") {
        return None;
    }
    if generated_root != Some("state") {
        return None;
    }
    let file_name = segments.last().map(String::as_str).unwrap_or("");
    for skill in ["deep-interview", "ralplan", "ultragoal"] {
        if file_name == workflow_mode_state_file_name(skill) {
            return Some(skill);
        }
    }
    if file_name == "skill-active-state.json" {
        return Some("deep-interview");
    }
    None
}

/// 원본 `firstBlockedWorkflowStateSkill`.
pub(crate) fn first_blocked_workflow_state_skill(cwd: &Path, scope: Option<&SessionScope>, targets: &ExtractedTargets) -> Option<&'static str> {
    targets.paths.iter().find_map(|p| blocked_workflow_state_skill(cwd, scope, p))
}

/// 원본 `planningSessionDirName`.
fn planning_session_dir_name(session_id: Option<&str>) -> Option<String> {
    session_id.map(str::trim).filter(|s| !s.is_empty()).map(session_dir_name)
}

/// 원본 `isAllowlistedPath`: `.gjc/{specs,plans}`와 이 세션의 `_session-*/{specs,plans}`만 계획 중 쓸 수 있다.
fn is_allowlisted_path(cwd: &Path, scope: Option<&SessionScope>, raw_path: &str, session_id: Option<&str>) -> bool {
    let Some(segments) = relative_gjc_segments(cwd, scope, raw_path) else { return false };
    if segments.first().map(String::as_str) != Some(".gjc") {
        return false;
    }
    let head = segments.get(1).map(String::as_str).unwrap_or("");
    if head.starts_with(GJC_SESSION_PREFIX) {
        let Some(bound) = planning_session_dir_name(session_id) else { return false };
        if head != bound {
            return false;
        }
        return matches!(segments.get(2).map(String::as_str), Some("specs") | Some("plans"));
    }
    matches!(head, "specs" | "plans")
}

/// 원본 `isAgentWritableGjcSkillPath`:
/// 프로젝트 스킬(`.gjc/skills/<name>/...`)은 사용자 작성 정의이므로 에이전트 파일 도구가 수정할 수 있다.
/// `.gjc/skills` 자체와 그 밖의 `.gjc/**`, 그리고 심링크·하드링크로 스킬 루트 밖이나 다른 `.gjc/**`로
/// 빠지는 경로는 계속 차단한다.
fn is_agent_writable_gjc_skill_path(cwd: &Path, scope: Option<&SessionScope>, raw_path: &str, segments: &[String]) -> bool {
    if segments.first().map(String::as_str) != Some(".gjc")
        || segments.get(1).map(String::as_str) != Some("skills")
        || segments.len() < 3
    {
        return false;
    }
    let resolved = resolve_raw_path(cwd, scope, raw_path);
    if resolved.unknown {
        return false;
    }
    let Some(absolute) = resolved.absolute else { return false };
    let gjc_root = crate::path::lexical_normalize(cwd).join(".gjc");
    let real_gjc_root = canonicalize_for_containment(&gjc_root);
    let real_skills_root = canonicalize_for_containment(&gjc_root.join("skills"));
    let real_target = canonicalize_for_containment(&absolute);
    if real_target == real_skills_root || !is_path_within(&real_skills_root, &real_target) {
        return false;
    }
    let real_gjc_skills_dir = real_gjc_root.join("skills");
    if is_path_within(&real_gjc_root, &real_target)
        && (real_target == real_gjc_skills_dir || !is_path_within(&real_gjc_skills_dir, &real_target))
    {
        return false;
    }
    has_unshared_file_target(cwd, scope, raw_path)
}

/// 원본 `isBlockedGjcPath`.
fn is_blocked_gjc_path(cwd: &Path, scope: Option<&SessionScope>, raw_path: &str) -> bool {
    let Some(segments) = relative_gjc_segments(cwd, scope, raw_path) else { return false };
    if segments.first().map(String::as_str) != Some(".gjc") {
        return false;
    }
    !is_agent_writable_gjc_skill_path(cwd, scope, raw_path, &segments)
}

/// 원본 `hasBlockedGjcTarget`.
pub(crate) fn has_blocked_gjc_target(cwd: &Path, scope: Option<&SessionScope>, targets: &ExtractedTargets) -> bool {
    targets.paths.iter().any(|p| is_blocked_gjc_path(cwd, scope, p))
}

/// 원본 `allTargetsAllowlisted`.
pub(crate) fn all_targets_allowlisted(cwd: &Path, scope: Option<&SessionScope>, targets: &ExtractedTargets, session_id: Option<&str>) -> bool {
    !targets.unknown && !targets.paths.is_empty() && targets.paths.iter().all(|p| is_allowlisted_path(cwd, scope, p, session_id))
}

// ───────────────────────────── 중립 임시 경로 ─────────────────────────────

/// 원본 `POSIX_SYSTEM_TEMP_ROOTS`.
const POSIX_SYSTEM_TEMP_ROOTS: [&str; 4] = ["/tmp", "/var/tmp", "/private/tmp", "/private/var/tmp"];

/// 원본 `tempEnvNames`.
fn temp_env_names() -> &'static [&'static str] {
    if cfg!(windows) { &["TEMP", "TMP", "TMPDIR"] } else { &["TMPDIR"] }
}

/// 원본 `canonicalEnvKey`: Windows만 대문자로 맞춘다.
fn canonical_env_key(name: &str) -> String {
    if cfg!(windows) { name.to_uppercase() } else { name.to_string() }
}

/// 원본 `darwinUserTempDir`: macOS 계정 임시 폴더(`getconf`). Linux에서는 `None`.
fn darwin_user_temp_dir() -> Option<String> {
    if cfg!(target_os = "macos") {
        static CACHE: LazyLock<Option<String>> = LazyLock::new(|| {
            std::process::Command::new("/usr/bin/getconf")
                .arg("DARWIN_USER_TEMP_DIR")
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .env("LC_ALL", "C")
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty())
        });
        (*CACHE).clone()
    } else {
        None
    }
}

fn add_resolved_temp_root(roots: &mut BTreeSet<PathBuf>, value: Option<String>) {
    if let Some(trimmed) = value.map(|v| v.trim().to_string()).filter(|s| !s.is_empty()) {
        // 원본 `path.resolve`: 상대값은 프로세스 cwd 기준으로 푼다.
        let pb = PathBuf::from(&trimmed);
        roots.insert(if pb.is_absolute() { crate::path::lexical_normalize(&pb) } else { crate::path::lexical_normalize(&std::env::current_dir().unwrap_or_default().join(&pb)) });
    }
}

/// 원본 `isPlatformTempPath`: 고정 POSIX 뿌리나 macOS 계정 임시 폴더 안인가.
fn is_platform_temp_path(resolved: &Path) -> bool {
    for root in POSIX_SYSTEM_TEMP_ROOTS {
        let root = crate::path::lexical_normalize(Path::new(root));
        if resolved == root || is_path_within(&root, resolved) {
            return true;
        }
    }
    let Some(darwin) = darwin_user_temp_dir() else { return false };
    let darwin = crate::path::lexical_normalize(Path::new(&darwin));
    resolved == darwin || is_path_within(&darwin, resolved)
}

// ---- `projectEnvSnapshot` 포트(`utils/env-file.ts`) ----

/// 원본 `ENV_NAME_RE`.
fn is_valid_env_name(name: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").unwrap());
    RE.is_match(name)
}

/// 원본 `isSafeEnvValue`.
fn is_safe_env_value(value: &str) -> bool {
    !value.contains('\0')
}

/// 원본 `stripInlineDotenvComment`: 따옴표 밖의 `#`은 주석이다.
fn strip_inline_dotenv_comment(value: &str) -> String {
    let bytes: Vec<char> = value.chars().collect();
    let mut quote: Option<char> = None;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        let next = bytes.get(i + 1).copied();
        if quote.is_none() && c == '\\' && matches!(next, Some('"') | Some('\'')) {
            i += 2;
            continue;
        }
        if quote.is_some() && c == '\\' {
            i += 2;
            continue;
        }
        if matches!(c, '"' | '\'') && (quote.is_none() || quote == Some(c)) {
            quote = if quote.is_some() { None } else { Some(c) };
            i += 1;
            continue;
        }
        if c == '#' && quote.is_none() {
            return bytes[..i].iter().collect::<String>().trim_end().to_string();
        }
        i += 1;
    }
    bytes.iter().collect::<String>().trim_end().to_string()
}

/// 원본 `indexOfUnescapedCloser`: 백슬래시는 다음 글자를 건너뛴다.
fn index_of_unescaped_closer(value: &[char], opener: char) -> Option<usize> {
    let mut i = 1;
    while i < value.len() {
        if value[i] == '\\' {
            i += 2;
            continue;
        }
        if value[i] == opener {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// 원본 `dotenvQuotedLiteral`.
fn dotenv_quoted_literal(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let opener = chars.first().copied().unwrap_or_default();
    if opener != '"' && opener != '\'' {
        return value.to_string();
    }
    if let Some(closed) = index_of_unescaped_closer(&chars, opener) {
        return chars[1..closed].iter().collect();
    }
    // 원본 `value.slice(1, -1)`: 따옴표 하나뿐이면 빈 문자열이다.
    if chars.last() == Some(&opener) {
        return chars.get(1..chars.len().saturating_sub(1)).map(|s| s.iter().collect()).unwrap_or_default();
    }
    value.to_string()
}

/// 원본 `rawValueDisagreesWithLineParser`.
fn raw_value_disagrees_with_line_parser(raw: &str) -> bool {
    let trimmed: Vec<char> = raw.trim().chars().collect();
    if let Some(&opener) = trimmed.first()
        && (opener == '"' || opener == '\'')
        && let Some(closed) = index_of_unescaped_closer(&trimmed, opener)
    {
        let inner: String = trimmed[1..closed].iter().collect();
        if inner.contains(opener) || inner.contains('`') || inner.contains('\r') || inner.contains('\n') {
            return true;
        }
        // Bun은 큰따옴표 안의 `\n`·`\r` 이스케이프만 제어문자로 바꾼다.
        if opener == '"' && inner.contains("\\n") || opener == '"' && inner.contains("\\r") {
            return true;
        }
        return inner.trim() != inner;
    }
    trimmed.iter().any(|c| matches!(c, '"' | '\'' | '`' | '\r'))
}

/// 원본 `nonIdentifierDeclarationKeys`.
fn non_identifier_declaration_keys(content: &str) -> HashSet<String> {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:export\s+)?([A-Za-z0-9_.-]+)\s*(?:=|:)").unwrap());
    let mut keys = HashSet::new();
    for line in content.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(m) = RE.captures(trimmed)
            && let Some(key) = m.get(1).map(|k| k.as_str())
            && !is_valid_env_name(key)
        {
            keys.insert(canonical_env_key(key));
        }
    }
    keys
}

/// 원본 `quotedDeclarationKeys`.
fn quoted_declaration_keys(content: &str) -> HashSet<String> {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*(?:=|:)\s*([\s\S]*)$").unwrap());
    let mut quoted = HashSet::new();
    for line in content.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some(m) = RE.captures(trimmed) else { continue };
        let key = m.get(1).map(|k| k.as_str()).unwrap_or("");
        if key.is_empty() || !is_valid_env_name(key) {
            continue;
        }
        let canonical = canonical_env_key(key);
        let comparable = strip_inline_dotenv_comment(m.get(2).map(|v| v.as_str()).unwrap_or(""));
        if raw_value_disagrees_with_line_parser(&comparable) {
            quoted.insert(canonical);
        } else {
            quoted.remove(&canonical);
        }
    }
    quoted
}

/// 원본 `parseEnvFileContent`.
fn parse_env_file_content(content: &str) -> BTreeMap<String, String> {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*(?:=|:)\s*(.*)$").unwrap());
    let mut result = BTreeMap::new();
    for line in content.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some(m) = RE.captures(trimmed) else { continue };
        let key = m.get(1).map(|k| k.as_str()).unwrap_or("");
        if !is_valid_env_name(key) {
            continue;
        }
        let value = dotenv_quoted_literal(strip_inline_dotenv_comment(m.get(2).map(|v| v.as_str()).unwrap_or("")).trim());
        if !is_safe_env_value(&value) {
            continue;
        }
        result.insert(key.to_string(), value);
    }
    result
}

/// 원본 `projectDeclarationIsDynamic`: `\$`는 리터럴, 다른 `$`·역따옴표는 확장이다.
fn project_declaration_is_dynamic(value: &str) -> bool {
    let chars: Vec<char> = value.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && chars.get(i + 1) == Some(&'$') {
            i += 2;
            continue;
        }
        if chars[i] == '$' || chars[i] == '`' {
            return true;
        }
        i += 1;
    }
    false
}

/// 원본 `decodeEscapedProjectLiteral`.
fn decode_escaped_project_literal(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && chars.get(i + 1) == Some(&'$') {
            out.push('$');
            i += 2;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// 원본 `projectEnvLayerFiles`: `NODE_ENV`가 정한 dotenv 층.
fn project_env_layer_files(node_env: Option<&str>) -> Vec<String> {
    static VALID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]+$").unwrap());
    let valid = node_env.filter(|e| VALID.is_match(e));
    let layer = match (valid, node_env) {
        (Some(v), _) => Some(v.to_string()),
        (None, None) => Some("development".to_string()),
        (None, Some(_)) => None,
    };
    let mut files = vec![".env".to_string()];
    if let Some(layer) = &layer {
        files.push(format!(".env.{layer}"));
    }
    if layer.as_deref() != Some("test") {
        files.push(".env.local".to_string());
    }
    if let Some(layer) = &layer {
        files.push(format!(".env.{layer}.local"));
    }
    files
}

/// 원본 `readEnvFile`: 일반 파일만, `max_file_bytes`까지. 없으면 완전·빈, 다른 실패는 incomplete.
fn read_env_file(path: &Path, max_file_bytes: u64) -> (Option<String>, bool) {
    let file = match std::fs::OpenOptions::new().read(true).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (None, false),
        Err(_) => return (None, true),
    };
    let Ok(meta) = file.metadata() else { return (None, true) };
    // 원본은 일반 파일만 읽는다(FIFO·장치는 거부).
    if !meta.file_type().is_file() || meta.len() > max_file_bytes {
        return (None, true);
    }
    // 원본은 max+1 바이트까지만 읽는다. 넘거나 끝까지 못 읽으면 incomplete.
    let mut buf = Vec::new();
    let mut take = std::io::Read::take(&file, max_file_bytes.saturating_add(1));
    match std::io::Read::read_to_end(&mut take, &mut buf) {
        Ok(_) => {
            if buf.len() as u64 > max_file_bytes { (None, true) } else { (Some(String::from_utf8_lossy(&buf).into_owned()), false) }
        }
        Err(_) => (None, true),
    }
}

/// 원본 `ProjectEnvSnapshot`.
pub(crate) struct ProjectEnvSnapshot {
    pub(crate) values: HashMap<String, String>,
    pub(crate) dynamic: HashSet<String>,
    pub(crate) incomplete: bool,
}

/// 원본 `PROJECT_TEMP_DOTENV_MAX_FILE_BYTES`.
const PROJECT_TEMP_DOTENV_MAX_FILE_BYTES: u64 = 64 * 1024;

/// 원본 `projectEnvSnapshot`.
pub(crate) fn project_env_snapshot(cwd: &Path, max_file_bytes: u64) -> ProjectEnvSnapshot {
    let files = project_env_layer_files(std::env::var("NODE_ENV").ok().as_deref());
    let mut values: HashMap<String, String> = HashMap::new();
    let mut dynamic: HashSet<String> = HashSet::new();
    let mut incomplete = false;
    for file in files {
        let (content, bad) = read_env_file(&cwd.join(&file), max_file_bytes);
        if bad {
            incomplete = true;
            continue;
        }
        let Some(content) = content else { continue };
        let quoted = quoted_declaration_keys(&content);
        let mut seen = HashSet::new();
        for (raw_key, value) in parse_env_file_content(&content) {
            let key = canonical_env_key(&raw_key);
            seen.insert(key.clone());
            let expands = project_declaration_is_dynamic(&value);
            let is_quoted = quoted.contains(&key);
            values.insert(key.clone(), if expands || is_quoted { value } else { decode_escaped_project_literal(&value) });
            if is_quoted || expands {
                dynamic.insert(key);
            } else {
                dynamic.remove(&key);
            }
        }
        for key in quoted.iter().chain(non_identifier_declaration_keys(&content).iter()) {
            if !seen.contains(key) {
                values.insert(key.clone(), String::new());
                dynamic.insert(key.clone());
            }
        }
    }
    ProjectEnvSnapshot { values, dynamic, incomplete }
}

/// 원본 `startupTempSnapshot`: 모듈 적재 시점의 cwd 스냅숍. 여기서는 첫 가드 호출 시점에 찍는다.
fn startup_temp_snapshot() -> &'static ProjectEnvSnapshot {
    static SNAP: LazyLock<ProjectEnvSnapshot> = LazyLock::new(|| project_env_snapshot(&std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")), PROJECT_TEMP_DOTENV_MAX_FILE_BYTES));
    &SNAP
}

/// 원본 `projectTempSnapshots`: 호출부 cwd와 시작 스냅숍 두 겹.
fn project_temp_snapshots(cwd: &Path) -> [ProjectEnvSnapshot; 2] {
    [project_env_snapshot(cwd, PROJECT_TEMP_DOTENV_MAX_FILE_BYTES), ProjectEnvSnapshot { values: startup_temp_snapshot().values.clone(), dynamic: startup_temp_snapshot().dynamic.clone(), incomplete: startup_temp_snapshot().incomplete }]
}

/// 원본 `projectDeclaresTempPath`: 프로젝트 dotenv가 `live`를 임시 뿌리로 선언했는가(못 읽으면 선언한 것으로 본다).
pub(crate) fn project_declares_temp_path(snapshots: &[ProjectEnvSnapshot], live: &str) -> bool {
    let trimmed_live = live.trim();
    if trimmed_live.is_empty() {
        return false;
    }
    // 원본 `path.resolve`: 상대값은 프로세스 cwd 기준으로 푼다.
    let resolve_proc = |s: &str| {
        let pb = PathBuf::from(s);
        if pb.is_absolute() { crate::path::lexical_normalize(&pb) } else { crate::path::lexical_normalize(&std::env::current_dir().unwrap_or_default().join(&pb)) }
    };
    let resolved_live = resolve_proc(trimmed_live);
    for snapshot in snapshots {
        if snapshot.incomplete && !is_platform_temp_path(&resolved_live) {
            return true;
        }
        for name in temp_env_names() {
            let key = canonical_env_key(name);
            let Some(declared) = snapshot.values.get(&key) else { continue };
            if snapshot.dynamic.contains(&key) {
                if !is_platform_temp_path(&resolved_live) {
                    return true;
                }
                continue;
            }
            let trimmed = declared.trim();
            if !trimmed.is_empty() && resolve_proc(trimmed) == resolved_live {
                return true;
            }
        }
    }
    false
}

/// 원본 `neutralTempRoots`.
fn neutral_temp_roots(cwd: &Path) -> Vec<PathBuf> {
    let mut roots = BTreeSet::new();
    for fixed in POSIX_SYSTEM_TEMP_ROOTS {
        add_resolved_temp_root(&mut roots, Some(fixed.to_string()));
    }
    add_resolved_temp_root(&mut roots, darwin_user_temp_dir());
    let mut candidates = vec![std::env::temp_dir().to_string_lossy().into_owned(), std::env::var("TMPDIR").unwrap_or_default()];
    if cfg!(windows) {
        candidates.push(std::env::var("TEMP").unwrap_or_default());
        candidates.push(std::env::var("TMP").unwrap_or_default());
    }
    let snapshots = project_temp_snapshots(cwd);
    for candidate in candidates {
        if candidate.trim().is_empty() || project_declares_temp_path(&snapshots, &candidate) {
            continue;
        }
        add_resolved_temp_root(&mut roots, Some(candidate));
    }
    roots.into_iter().collect()
}

// ───────────────────────────── 실경로·하드링크 ─────────────────────────────

/// 원본 `realpathOrSelf`.
fn realpath_or_self(target: &Path) -> PathBuf {
    std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf())
}

/// 원본 `canonicalizeForContainment`: 없는 꼬리는 가장 가까운 실존 조상의 realpath에 다시 붙인다.
fn canonicalize_for_containment(absolute: &Path) -> PathBuf {
    let mut suffix: Vec<String> = Vec::new();
    let mut current = absolute.to_path_buf();
    for _ in 0..64 {
        match std::fs::canonicalize(&current) {
            Ok(real) => {
                let mut out = real;
                for part in suffix.iter().rev() {
                    out.push(part);
                }
                return out;
            }
            Err(_) => {
                let Some(name) = current.file_name().map(|n| n.to_string_lossy().into_owned()) else { break };
                let Some(parent) = current.parent().map(Path::to_path_buf) else { break };
                if parent == current {
                    break;
                }
                suffix.push(name);
                current = parent;
            }
        }
    }
    absolute.to_path_buf()
}

/// 원본 `isNeutralTempPath`.
fn is_neutral_temp_path(cwd: &Path, scope: Option<&SessionScope>, raw_path: &str) -> bool {
    let resolved = resolve_raw_path(cwd, scope, raw_path);
    if resolved.unknown {
        return false;
    }
    let Some(absolute) = resolved.absolute else { return false };
    let resolved_cwd = crate::path::lexical_normalize(cwd);
    if is_path_within(&resolved_cwd, &absolute) {
        return false;
    }
    let roots = neutral_temp_roots(cwd);
    let real_roots: Vec<PathBuf> = roots.iter().map(|r| realpath_or_self(r)).collect();
    let lexical_roots: BTreeSet<PathBuf> = roots.iter().cloned().chain(real_roots.iter().cloned()).collect();
    if !lexical_roots.iter().any(|root| is_path_within(root, &absolute)) {
        return false;
    }
    let real_target = canonicalize_for_containment(&absolute);
    if is_path_within(&realpath_or_self(&resolved_cwd), &real_target) {
        return false;
    }
    real_roots.iter().any(|root| is_path_within(root, &real_target))
}

/// 원본 `hasUnsharedFileTarget`: 하드링크(nlink>1)된 실 파일은 공유된 대상이라 막는다.
/// 새 파일(ENOENT)은 쓸 수 있고, 그 밖의 실패는 닫힌 판정이다.
pub(crate) fn has_unshared_file_target(cwd: &Path, scope: Option<&SessionScope>, raw_path: &str) -> bool {
    let resolved = resolve_raw_path(cwd, scope, raw_path);
    if resolved.unknown {
        return false;
    }
    let Some(absolute) = resolved.absolute else { return false };
    match std::fs::metadata(&absolute) {
        Ok(meta) => {
            if !meta.is_file() {
                return true;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                meta.nlink() == 1
            }
            #[cfg(not(unix))]
            {
                true
            }
        }
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

/// 원본 `planningBlockedTargets`: 계획 단계에도 남는 차단 대상(중립 임시 스크래치는 뺀다).
pub(crate) fn planning_blocked_targets(cwd: &Path, scope: Option<&SessionScope>, targets: &ExtractedTargets, session_id: Option<&str>) -> Vec<String> {
    let mut blocked = Vec::new();
    for raw_path in &targets.paths {
        if !has_unshared_file_target(cwd, scope, raw_path) {
            blocked.push(raw_path.clone());
            continue;
        }
        if is_allowlisted_path(cwd, scope, raw_path, session_id) {
            continue;
        }
        if !is_neutral_temp_path(cwd, scope, raw_path) {
            blocked.push(raw_path.clone());
        }
    }
    blocked
}

// ───────────────────────────── autoresearch 하니스 ─────────────────────────────

/// 원본 `normalizePathSpec`(`autoresearch/harness.ts`).
fn normalize_path_spec(value: &str) -> String {
    let trimmed = value.trim().replace('\\', "/");
    if trimmed.is_empty() || trimmed == "." || trimmed == "./" {
        return ".".to_string();
    }
    let collapsed = trimmed.trim_start_matches("./").trim_end_matches('/');
    if collapsed.is_empty() { ".".to_string() } else { collapsed.to_string() }
}

/// 원본 `isAutoresearchAuthorizedResearchPath`: 루트의 `autoresearch.sh` 하나만, 심볼릭 링크가 아닐 때.
pub(crate) fn is_autoresearch_authorized_research_path(cwd: &Path, raw_path: &str) -> bool {
    let normalized = normalize_path_spec(raw_path);
    if normalized == "." || normalized != "autoresearch.sh" {
        return false;
    }
    match std::fs::symlink_metadata(cwd.join("autoresearch.sh")) {
        Ok(meta) => !meta.file_type().is_symlink(),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

// ───────────────────────────── ast_edit 미리보기 경로 ─────────────────────────────

/// 원본 `canonicalizeAstEditWritePath`.
fn canonicalize_ast_edit_write_path(absolute: &Path) -> PathBuf {
    let mut suffix: Vec<String> = Vec::new();
    let mut current = crate::path::lexical_normalize(absolute);
    for _ in 0..64 {
        match std::fs::canonicalize(&current) {
            Ok(real) => {
                let mut out = real;
                for part in suffix.iter().rev() {
                    out.push(part);
                }
                return out;
            }
            Err(_) => {
                let Some(name) = current.file_name().map(|n| n.to_string_lossy().into_owned()) else { break };
                let Some(parent) = current.parent().map(Path::to_path_buf) else { break };
                if parent == current {
                    break;
                }
                suffix.push(name);
                current = parent;
            }
        }
    }
    crate::path::lexical_normalize(absolute)
}

/// 원본 `resolveAstEditPreviewWritePaths`: 미리보기 철자와 정본 철자를 함께 돌려준다.
pub fn ast_edit_preview_write_paths(cwd: &Path, previewed_paths: &[String]) -> Vec<String> {
    let resolved_cwd = crate::path::lexical_normalize(cwd);
    let real_cwd = realpath_or_self(&resolved_cwd);
    let mut resolved = Vec::new();
    for previewed in previewed_paths {
        let lexical = path_resolve(&resolved_cwd, previewed);
        let real = canonicalize_ast_edit_write_path(&lexical);
        let relative = path_relative(&real_cwd, &real);
        let inside = is_path_within(&real_cwd, &real);
        let canonical = if inside && !relative.is_empty() { path_resolve(&resolved_cwd, &relative) } else if inside { resolved_cwd.clone() } else { real };
        resolved.push(previewed.clone());
        if crate::path::lexical_normalize(&canonical) != lexical {
            resolved.push(canonical.to_string_lossy().into_owned());
        }
    }
    resolved
}


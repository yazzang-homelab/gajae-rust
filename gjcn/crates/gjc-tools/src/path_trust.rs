//! 프로젝트가 통제하는 경로 판정과 신뢰 명령 찾기(원본 `lsp/path-trust.ts`, `lsp/config.ts`의 `resolveTrustedCommand`·`hasRootMarkers`).
//!
//! 디버거·언어 서버 같은 외부 프로그램을 띄우기 전에, 명령 파일이 작업 디렉터리(프로젝트) 안에 있으면 거절하는 데 쓴다.
//!
//! # 미구현
//! - Windows 경로 대소문자 접기와 PATHEXT 탐색(이 호스트는 POSIX 한정).
//! - `$which`의 프로세스 내 캐시(PATH가 바뀌면 곧바로 새 결과를 준다).

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

const CONFIG_DIR_NAME: &str = ".gjc";

/// Node `path.resolve`: 상대 경로는 현재 디렉터리 기준으로 풀고 `.`·`..`을 어휘적으로 정리한다.
pub fn resolve(p: &Path) -> PathBuf {
    let base = if p.is_absolute() { PathBuf::new() } else { std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")) };
    let mut out = PathBuf::from("/");
    for comp in base.join(p).components() {
        match comp {
            Component::Normal(n) => out.push(n),
            Component::ParentDir => {
                out.pop();
            }
            _ => {}
        }
    }
    out
}

/// 원본 `resolveEquivalentPath`: 절대화한 뒤 실제 경로(realpath)를 시도하고 실패하면 절대화한 경로.
pub(crate) fn resolve_equivalent_path(p: &Path) -> PathBuf {
    let resolved = resolve(p);
    std::fs::canonicalize(&resolved).unwrap_or(resolved)
}

/// Node `path.relative(from, to)`(둘 다 절대 경로로 본다).
fn relative(from: &Path, to: &Path) -> String {
    let (from, to) = (resolve(from), resolve(to));
    let f: Vec<_> = from.components().filter(|c| matches!(c, Component::Normal(_))).collect();
    let t: Vec<_> = to.components().filter(|c| matches!(c, Component::Normal(_))).collect();
    let common = f.iter().zip(t.iter()).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<String> = Vec::new();
    for _ in common..f.len() {
        parts.push("..".to_string());
    }
    for c in &t[common..] {
        parts.push(c.as_os_str().to_string_lossy().into_owned());
    }
    parts.join("/")
}

/// 원본 `relativePathEscapesRoot`.
fn relative_escapes_root(rel: &str) -> bool {
    rel == ".." || rel.starts_with("../") || rel.starts_with('/')
}

/// 원본 `pathIsWithin`: 둘 다 realpath로 바꿔 비교한다.
pub(crate) fn path_is_within(root: &Path, candidate: &Path) -> bool {
    !relative_escapes_root(&relative(&resolve_equivalent_path(root), &resolve_equivalent_path(candidate)))
}

/// 원본 `pathIsLexicallyWithin`: realpath 없이 어휘적으로만 비교한다.
fn path_is_lexically_within(root: &Path, candidate: &Path) -> bool {
    !relative_escapes_root(&relative(root, candidate))
}

fn canonical_path(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| resolve(p))
}

fn canonical_parent_path(p: &Path) -> PathBuf {
    let resolved = resolve(p);
    match (resolved.parent(), resolved.file_name()) {
        (Some(parent), Some(name)) => canonical_path(parent).join(name),
        _ => resolved,
    }
}

fn is_directory(p: &Path) -> bool {
    std::fs::metadata(p).map(|m| m.is_dir()).unwrap_or(false)
}

fn path_matches_stop(candidate: &Path, stop: &HashSet<PathBuf>) -> bool {
    stop.contains(&resolve(candidate)) || stop.contains(&resolve(&canonical_path(candidate)))
}

fn find_project_trust_root(start: &Path, stop: &HashSet<PathBuf>) -> Option<PathBuf> {
    let fallback = resolve(start);
    let mut nearest_config_root: Option<PathBuf> = None;
    let mut current = fallback.clone();
    loop {
        if path_matches_stop(&current, stop) {
            return if current == fallback { None } else { Some(nearest_config_root.unwrap_or(fallback)) };
        }
        if current.join(".git").exists() {
            return Some(current);
        }
        if nearest_config_root.is_none() && is_directory(&current.join(CONFIG_DIR_NAME)) {
            nearest_config_root = Some(current.clone());
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent.to_path_buf(),
            _ => return Some(nearest_config_root.unwrap_or(fallback)),
        }
    }
}

fn is_project_marker_root(root: &Path) -> bool {
    root.join(".git").exists() || is_directory(&root.join(CONFIG_DIR_NAME))
}

/// `candidate`의 철자 가운데 HOME을 부르는 이름만 다른 것들(원본 `candidateSpellings`).
fn candidate_spellings(candidate: &Path, canonical_home: &Path, project_root: Option<&Path>) -> Vec<PathBuf> {
    let resolved = resolve(candidate);
    let mut spellings = vec![resolved.clone()];
    let normalized_home = resolve(canonical_home);
    let mut current = resolved.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/"));
    loop {
        if resolve(&current) != normalized_home
            && project_root.is_none_or(|root| !path_is_lexically_within(root, &current))
            && resolve(&canonical_path(&current)) == normalized_home
        {
            let rel = relative(&current, &resolved);
            spellings.push(canonical_home.join(rel));
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent.to_path_buf(),
            _ => return spellings,
        }
    }
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/root"))
}

/// 원본 `isProjectControlledPath`: `candidate`가 `cwd`의 프로젝트 신뢰 루트가 소유한 경로면 참.
pub fn is_project_controlled_path(candidate: &Path, cwd: &Path) -> bool {
    let home = home_dir();
    let canonical_home = canonical_path(&home);
    let stop: HashSet<PathBuf> = [resolve(&home), canonical_home.clone()].iter().map(|p| resolve(p)).collect();
    let lexical_trust_root = find_project_trust_root(cwd, &stop);
    if let Some(root) = &lexical_trust_root {
        let trust_root_is_home_scoped = path_is_within(&canonical_home, root);
        let alias_boundary = if !trust_root_is_home_scoped && is_project_marker_root(root) { Some(root.as_path()) } else { None };
        let root_spellings = candidate_spellings(root, &canonical_home, None);
        let spellings = candidate_spellings(candidate, &canonical_home, alias_boundary);
        let candidate_is_home_scoped =
            spellings.iter().any(|s| path_is_lexically_within(&home, s) || path_is_lexically_within(&canonical_home, s));
        if (!candidate_is_home_scoped || trust_root_is_home_scoped)
            && spellings.iter().any(|s| root_spellings.iter().any(|r| path_is_lexically_within(r, s)))
        {
            return true;
        }
    }
    let canonical_candidate = canonical_path(candidate);
    let canonical_candidate_parent = canonical_parent_path(candidate);
    let parent_is_home_scoped = path_is_lexically_within(&canonical_home, &canonical_candidate_parent);
    let target_is_home_scoped = path_is_within(&canonical_home, &canonical_candidate);
    let mut canonical_trust_roots: Vec<PathBuf> = Vec::new();
    if let Some(root) = &lexical_trust_root {
        canonical_trust_roots.push(canonical_path(root));
    }
    if let Some(root) = find_project_trust_root(&canonical_path(cwd), &stop) {
        let c = canonical_path(&root);
        if !canonical_trust_roots.contains(&c) {
            canonical_trust_roots.push(c);
        }
    }
    for root in &canonical_trust_roots {
        let root_is_home_scoped = path_is_lexically_within(&canonical_home, root);
        let parent_owned = path_is_lexically_within(root, &canonical_candidate_parent) && (!parent_is_home_scoped || root_is_home_scoped);
        let target_owned = path_is_within(root, &canonical_candidate) && (!target_is_home_scoped || root_is_home_scoped);
        if parent_owned || target_owned {
            return true;
        }
    }
    false
}

/// `$which`: PATH를 앞에서부터 찾아 실행 가능한 일반 파일을 돌려준다.
fn which(command: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).filter(|d| !d.as_os_str().is_empty()).map(|d| d.join(command)).find(|p| {
        std::fs::metadata(p).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
    })
}

/// 원본 `resolveTrustedCommand`: 프로젝트 안의 명령은 찾지 않는다. 경로 구분자가 든 상대 경로는 거절한다.
pub fn resolve_trusted_command(command: &str, cwd: &Path) -> Option<PathBuf> {
    let path = Path::new(command);
    if !path.is_absolute() && (command.contains('/') || command.contains('\\')) {
        return None;
    }
    let discovered = if path.is_absolute() { path.to_path_buf() } else { which(command)? };
    if is_project_controlled_path(&discovered, cwd) {
        return None;
    }
    std::fs::canonicalize(&discovered).ok()?;
    Some(discovered)
}

/// 원본 `hasRootMarkers`: 마커 하나라도 `cwd` 바로 아래에 있으면 참. `*`가 든 마커는 한 단계 glob으로 맞춘다.
pub fn has_root_markers(cwd: &Path, markers: &[String]) -> bool {
    let mut entries: Option<Vec<String>> = None;
    for marker in markers {
        if marker.contains('*') {
            let list = entries.get_or_insert_with(|| {
                std::fs::read_dir(cwd).map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default()
            });
            if let Ok(glob) = globset::Glob::new(marker) {
                let matcher = glob.compile_matcher();
                if list.iter().any(|e| matcher.is_match(e)) {
                    return true;
                }
            }
            continue;
        }
        if cwd.join(marker).exists() {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 프로젝트_안의_명령은_통제_경로이고_밖은_아니다() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join(".git")).unwrap();
        let inside = d.path().join("bin");
        std::fs::create_dir(&inside).unwrap();
        std::fs::write(inside.join("gdb"), "").unwrap();
        assert!(is_project_controlled_path(&inside.join("gdb"), d.path()));
        assert!(!is_project_controlled_path(Path::new("/usr/bin/env"), d.path()));
    }

    #[test]
    fn 상대_경로_명령은_거절하고_루트_마커는_glob도_맞춘다() {
        let d = tempfile::tempdir().unwrap();
        assert!(resolve_trusted_command("./gdb", d.path()).is_none());
        std::fs::write(d.path().join("a.csproj"), "").unwrap();
        assert!(has_root_markers(d.path(), &["*.csproj".to_string()]));
        assert!(!has_root_markers(d.path(), &["*.sln".to_string(), "go.mod".to_string()]));
    }
}

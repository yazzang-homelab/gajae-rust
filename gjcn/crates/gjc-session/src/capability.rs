//! 규칙·컨텍스트 파일 발견이 같이 쓰는 도우미. 원본 `capability/index.ts`(`loadCapability`의 제공자 우선순위·키 중복 제거·검증)와
//! `discovery/helpers.ts`(`getAncestorDirs`·`loadFilesFromDir`·`calculateDepth`·읽기 격리), `capability/fs.ts`(`readFile`·`findRepoRoot`).
//!
//! 원본에는 `isolatedHome` 모드(명시 홈 발견, 신원 재검사)도 있지만, 일반 세션은 쓰지 않는다. 이 구현은 일반 경로만 따른다:
//! 프로젝트 범위 읽기는 `repoRoot ?? cwd` 안에 어휘적으로 든 경로의 실제 경로가 그 안에 남아야 읽는다.

use crate::paths::Paths;
use crate::settings::Settings;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// 제공자가 받는 발견 맥락(원본 `LoadContext`).
#[derive(Debug, Clone)]
pub struct LoadCtx {
    pub cwd: PathBuf,
    pub home: PathBuf,
    /// 사용자 범위 에이전트 디렉터리(`--agent-dir`·`GJC_CODING_AGENT_DIR` 반영).
    pub agent_dir: PathBuf,
    /// `.git` 항목이 있는 가장 가까운 조상.
    pub repo_root: Option<PathBuf>,
    /// 설정 `disabledProviders`.
    pub disabled_providers: HashSet<String>,
    /// 설정 `disabledExtensions`(`rule:<이름>`·`context-file:<level>:<파일명>`).
    pub disabled_extensions: HashSet<String>,
}

impl LoadCtx {
    pub fn new(paths: &Paths, cwd: &Path, settings: Option<&Settings>) -> LoadCtx {
        let cwd = std::path::absolute(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        let home = paths.home().to_path_buf();
        let (disabled_providers, disabled_extensions) = match settings {
            Some(s) => (
                s.disabled_providers(&cwd, &home).into_iter().collect(),
                s.get("disabledExtensions").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default(),
            ),
            None => Default::default(),
        };
        LoadCtx { repo_root: find_repo_root(&cwd), cwd, home, agent_dir: paths.agent_dir().to_path_buf(), disabled_providers, disabled_extensions }
    }

    pub fn cwd_within_home(&self) -> bool {
        self.cwd.starts_with(&self.home)
    }

    /// `ctx.repoRoot ?? (cwd가 홈 안이면 홈 : cwd의 파일시스템 루트)` 중 cwd를 품은 것, 아니면 cwd(원본 `effectiveStopDirectory`).
    pub fn walk_stop_directory(&self) -> PathBuf {
        let stop = self.repo_root.clone().unwrap_or_else(|| if self.cwd_within_home() { self.home.clone() } else { self.cwd.ancestors().last().map(Path::to_path_buf).unwrap_or_else(|| self.cwd.clone()) });
        if self.cwd.starts_with(&stop) { stop } else { self.cwd.clone() }
    }

    /// 원본 `getProjectStopDirectory`(builtin): `repoRoot ?? (홈 안이면 홈)`. 없으면 루트까지 오른다.
    pub fn builtin_stop_directory(&self) -> Option<PathBuf> {
        self.repo_root.clone().or_else(|| self.cwd_within_home().then(|| self.home.clone()))
    }

    /// 프로젝트 범위 읽기의 격리 경계(`repoRoot ?? cwd`).
    pub fn containment_root(&self) -> &Path {
        self.repo_root.as_deref().unwrap_or(&self.cwd)
    }

    pub fn provider_enabled(&self, id: &str) -> bool {
        !self.disabled_providers.contains(id)
    }
}

/// 원본 `findRepoRoot`: `.git` 항목(파일·디렉터리·링크)이 있는 가장 가까운 조상.
pub fn find_repo_root(start: &Path) -> Option<PathBuf> {
    start.ancestors().find(|dir| dir.join(".git").symlink_metadata().is_ok()).map(Path::to_path_buf)
}

/// 원본 `getAncestorDirs`: `cwd`에서 `stop`(포함)까지 `(경로, 깊이)`. `stop`이 없으면 루트까지.
pub fn ancestor_dirs(cwd: &Path, stop: Option<&Path>) -> Vec<(PathBuf, usize)> {
    let mut out = Vec::new();
    for (depth, dir) in cwd.ancestors().enumerate() {
        out.push((dir.to_path_buf(), depth));
        if stop == Some(dir) {
            break;
        }
    }
    out
}

/// 원본 `calculateDepth(cwd, targetDir, "/")`: 경로 마디 수의 차(대상이 cwd 아래면 음수).
pub fn calculate_depth(cwd: &Path, target: &Path) -> i64 {
    let count = |p: &Path| p.to_string_lossy().split('/').count() as i64;
    count(cwd) - count(target)
}

fn within_or_equal(root: &Path, candidate: &Path) -> bool {
    candidate.starts_with(root)
}

/// 원본 `readFile(path, getReadOptions(ctx, "project"))`: 경계 안의 어휘 경로는 실제 경로도 경계 안이어야 읽고, 경계 밖이면 그대로 읽는다.
pub fn read_project_file(ctx: &LoadCtx, path: &Path) -> Option<String> {
    let lexical = std::path::absolute(path).ok()?;
    let boundary = ctx.containment_root();
    let readable = if within_or_equal(boundary, &lexical) {
        let (boundary_real, target_real) = (std::fs::canonicalize(boundary).ok()?, std::fs::canonicalize(&lexical).ok()?);
        if !within_or_equal(&boundary_real, &target_real) {
            return None;
        }
        target_real
    } else {
        lexical
    };
    read_text(&readable)
}

/// 원본 `readFile(path)`(격리 없음): 사용자 범위 읽기.
pub fn read_plain_file(path: &Path) -> Option<String> {
    read_text(&std::path::absolute(path).ok()?)
}

fn read_text(path: &Path) -> Option<String> {
    std::fs::read(path).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// 원본 `readContainedFile(root, file)`: 일반 파일이고 하드 링크가 하나뿐이며 실제 경로가 `root` 안에 남을 때만 읽는다.
pub fn read_contained_file(root: &Path, file: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let root_real = std::fs::canonicalize(root).ok()?;
    if file.strip_prefix(root).is_err() {
        return None;
    }
    let handle = std::fs::File::open(file).ok()?;
    let meta = handle.metadata().ok()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return None;
    }
    let real = std::fs::canonicalize(file).ok()?;
    if !real.starts_with(&root_real) {
        return None;
    }
    read_text(file)
}

/// 원본 `readDirEntries(dir).length > 0`.
pub fn is_non_empty_dir(dir: &Path) -> bool {
    std::fs::read_dir(dir).map(|mut it| it.next().is_some()).unwrap_or(false)
}

/// 원본 `loadFilesFromDir`가 쓰는 네이티브 `glob`: `dir` 바로 아래(깊이 1)의 숨김이 아닌 일반 파일(링크는 대상이 파일일 때),
/// `.gitignore`·`.ignore` 존중, 확장자 일치, 경로 바이트 순. `.git`은 건너뛴다.
pub fn glob_dir_files(dir: &Path, extensions: &[&str]) -> Vec<PathBuf> {
    let mut builder = ignore::WalkBuilder::new(dir);
    builder
        .max_depth(Some(1))
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .ignore(true)
        .require_git(false)
        .parents(find_repo_root(dir).is_some())
        .follow_links(false)
        .filter_entry(|e| e.depth() == 0 || e.file_name() != ".git");
    let mut out: Vec<PathBuf> = Vec::new();
    for entry in builder.build().flatten() {
        if entry.depth() == 0 {
            continue;
        }
        let name = entry.file_name().to_string_lossy();
        if !extensions.iter().any(|ext| name.strip_suffix(*ext).is_some_and(|stem| stem.ends_with('.') && stem.len() > 1)) {
            continue;
        }
        if std::fs::metadata(entry.path()).is_ok_and(|m| m.is_file()) {
            out.push(entry.path().to_path_buf());
        }
    }
    out.sort_by(|a, b| a.file_name().map(|n| n.as_encoded_bytes()).cmp(&b.file_name().map(|n| n.as_encoded_bytes())));
    out
}

/// `glob_dir_files`의 재귀판(원본 `loadFilesFromDir`의 `recursive: true` → `**/*.ext`): 숨긴 항목은 디렉터리째 건너뛰고,
/// `.gitignore`를 따르며 `dir` 기준 상대 경로 바이트 순이다.
pub fn glob_dir_files_recursive(dir: &Path, extensions: &[&str]) -> Vec<PathBuf> {
    let mut builder = ignore::WalkBuilder::new(dir);
    builder
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .ignore(true)
        .require_git(false)
        .parents(find_repo_root(dir).is_some())
        .follow_links(false)
        .filter_entry(|e| e.depth() == 0 || e.file_name() != ".git");
    let mut out: Vec<PathBuf> = Vec::new();
    for entry in builder.build().flatten() {
        if entry.depth() == 0 {
            continue;
        }
        let name = entry.file_name().to_string_lossy();
        if !extensions.iter().any(|ext| name.strip_suffix(*ext).is_some_and(|stem| stem.ends_with('.') && stem.len() > 1)) {
            continue;
        }
        if std::fs::metadata(entry.path()).is_ok_and(|m| m.is_file()) {
            out.push(entry.path().to_path_buf());
        }
    }
    out.sort_by(|a, b| a.as_os_str().as_encoded_bytes().cmp(b.as_os_str().as_encoded_bytes()));
    out
}

/// 한 항목의 제공자 정보. `key`로 우선순위 높은 제공자가 낮은 쪽을 가린다.
pub fn dedupe_first_wins<T>(items: Vec<T>, key: impl Fn(&T) -> String) -> Vec<T> {
    let mut seen = HashSet::new();
    items.into_iter().filter(|item| seen.insert(key(item))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(p: &Path, text: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    #[test]
    fn 깊이는_마디_수의_차다() {
        assert_eq!(calculate_depth(Path::new("/a/b/c"), Path::new("/a")), 2);
        assert_eq!(calculate_depth(Path::new("/a/b/c"), Path::new("/a/b/c")), 0);
        assert_eq!(calculate_depth(Path::new("/a/b"), Path::new("/a/b/.gemini")), -1);
    }

    #[test]
    fn 조상_순회는_멈춤_디렉터리를_포함한다() {
        let dirs: Vec<usize> = ancestor_dirs(Path::new("/a/b/c"), Some(Path::new("/a"))).into_iter().map(|(_, d)| d).collect();
        assert_eq!(dirs, [0, 1, 2]);
        assert_eq!(ancestor_dirs(Path::new("/a/b"), None).len(), 3);
    }

    #[test]
    fn glob은_숨김과_무시_파일을_빼고_이름순이다() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        for n in ["b.md", "a.mdc", ".h.md", "z.txt", "c.md", "ign.md"] {
            write(&d.join(n), "x");
        }
        write(&d.join("sub/x.md"), "x");
        write(&d.join(".gitignore"), "ign.md\n");
        let names: Vec<String> = glob_dir_files(d, &["md", "mdc"]).iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["a.mdc", "b.md", "c.md"]);
    }

    #[test]
    fn 프로젝트_읽기는_저장소_밖으로_빠지는_링크를_거부한다() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let outside = tmp.path().join("outside.md");
        write(&outside, "비밀");
        write(&repo.join("ok.md"), "안");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::os::unix::fs::symlink(&outside, repo.join("link.md")).unwrap();
        let ctx = LoadCtx { cwd: repo.clone(), home: tmp.path().to_path_buf(), agent_dir: tmp.path().join("agent"), repo_root: Some(repo.clone()), disabled_providers: Default::default(), disabled_extensions: Default::default() };
        assert_eq!(read_project_file(&ctx, &repo.join("ok.md")).as_deref(), Some("안"));
        assert_eq!(read_project_file(&ctx, &repo.join("link.md")), None);
        assert_eq!(read_project_file(&ctx, &outside).as_deref(), Some("비밀"));
    }

    #[test]
    fn 하드링크_파일은_사용자_범위에서_거부한다() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path().join("agent");
        write(&agent.join("A.md"), "내용");
        assert_eq!(read_contained_file(&agent, &agent.join("A.md")).as_deref(), Some("내용"));
        std::fs::hard_link(agent.join("A.md"), tmp.path().join("other")).unwrap();
        assert_eq!(read_contained_file(&agent, &agent.join("A.md")), None);
    }
}

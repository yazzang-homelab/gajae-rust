//! 작업 폴더의 Git 저장소 신원. 원본 `utils/git.ts`의 `resolveRepository`(500-540, `.git` 항목을 위로 찾아 올라가며 gitdir·commondir를 해석)와
//! `sdk/broker/session-index.ts`의 `canonicalSessionCwd`·`sessionWorktreeRoot`(101-117)를 옮겼다. `git` 프로세스는 부르지 않는다.

use std::path::{Path, PathBuf};

/// 원본 `GitRepository`에서 쓰는 두 칸.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repository {
    pub repo_root: PathBuf,
    pub common_dir: PathBuf,
}

/// 원본 `path.resolve`: 절대 경로로 만들고 `.`·`..`를 어휘적으로 접는다(링크는 따라가지 않는다).
pub fn resolve(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = PathBuf::new();
    for part in absolute.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// 원본 `canonicalSessionCwd`: realpath, 실패하면 어휘적 절대 경로.
pub fn canonical_session_cwd(cwd: &Path) -> PathBuf {
    std::fs::canonicalize(cwd).unwrap_or_else(|_| resolve(cwd))
}

/// 원본 `parseGitDirPointer`: `gitdir: <경로>`(대소문자 무시).
fn parse_git_dir_pointer(content: &str) -> Option<String> {
    let text = content.trim();
    let head = text.get(..7)?;
    if !head.eq_ignore_ascii_case("gitdir:") {
        return None;
    }
    let value = text[7..].trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn is_dir(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_dir())
}

/// `.git` 항목 하나에서 저장소를 해석한다(원본 `resolveRepoFromEntry`). 해석하지 못하면 `None`(위로 계속 올라간다).
fn from_entry(repo_root: &Path, entry: &Path) -> Option<Repository> {
    let meta = std::fs::metadata(entry).ok()?;
    let git_dir = if meta.is_dir() {
        entry.to_path_buf()
    } else if meta.is_file() {
        let pointer = parse_git_dir_pointer(&std::fs::read_to_string(entry).ok()?)?;
        let dir = resolve(&entry.parent()?.join(pointer));
        if !is_dir(&dir) {
            return None;
        }
        dir
    } else {
        return None;
    };
    let common_dir = match std::fs::read_to_string(git_dir.join("commondir")).map(|s| s.trim().to_string()) {
        Ok(relative) if !relative.is_empty() => resolve(&git_dir.join(relative)),
        _ => git_dir,
    };
    Some(Repository { repo_root: repo_root.to_path_buf(), common_dir })
}

/// 원본 `repo.resolve(cwd)`: `cwd`부터 위로 올라가며 처음 해석되는 저장소.
pub fn resolve_repository(start: &Path) -> Option<Repository> {
    let mut current = resolve(start);
    loop {
        if let Some(repository) = from_entry(&current, &current.join(".git")) {
            return Some(repository);
        }
        if !current.pop() {
            return None;
        }
    }
}

/// 원본 `sessionWorktreeRoot`: 정규화한 작업 트리 루트. Git 밖이면 `None`.
pub fn session_worktree_root(cwd: &Path) -> Option<PathBuf> {
    resolve_repository(cwd).map(|repository| canonical_session_cwd(&repository.repo_root))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_nearest_repository_and_its_common_dir() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        let found = resolve_repository(&root.join("a/b")).unwrap();
        assert_eq!(found.repo_root, root);
        assert_eq!(found.common_dir, root.join(".git"));
        assert!(resolve_repository(Path::new("/proc/self")).is_none());
    }

    #[test]
    fn a_linked_worktree_points_at_the_shared_common_dir() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        let linked = dir.path().join("linked");
        std::fs::create_dir_all(main.join(".git/worktrees/w")).unwrap();
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::write(main.join(".git/worktrees/w/commondir"), "../..\n").unwrap();
        std::fs::write(linked.join(".git"), format!("gitdir: {}\n", main.join(".git/worktrees/w").display())).unwrap();
        let found = resolve_repository(&linked).unwrap();
        assert_eq!(found.repo_root, linked);
        assert_eq!(found.common_dir, main.join(".git"));
    }

    #[test]
    fn an_unparsable_git_file_does_not_stop_the_climb() {
        let dir = tempfile::tempdir().unwrap();
        let outer = dir.path().join("outer");
        std::fs::create_dir_all(outer.join(".git")).unwrap();
        std::fs::create_dir_all(outer.join("inner")).unwrap();
        std::fs::write(outer.join("inner/.git"), "garbage").unwrap();
        assert_eq!(resolve_repository(&outer.join("inner")).unwrap().repo_root, outer);
    }
}

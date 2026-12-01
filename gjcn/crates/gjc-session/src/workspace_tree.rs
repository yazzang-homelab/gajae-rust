//! 턴 앞에 붙는 워크스페이스 트리와 하위 `AGENTS.md` 목록.
//! 원본: `packages/coding-agent/src/workspace-tree.ts`(조립·렌더), `crates/pi-natives/src/workspace.rs`(스캔).
//!
//! 트리 조립·렌더는 read 도구의 디렉터리 목록과 같이 쓰는 `gjc_core::dirtree`에 있다. 여기는 훑기만 한다.
//!
//! 스캔 제한 시간은 5초다(원본 `listWorkspace`의 `timeoutMs`). 넘기면 훑기는 실패로 끝나고 빈 트리가 된다.
//!
//! 원본과 다른 점(추정):
//! - 제한 시간은 벽시계로 잰다(원본 시스템 프롬프트 준비 기한은 이벤트 루프가 멈춘 시간을 빼는 `waitForResponsiveBudget`).
//! - gitignore 해석은 `ignore` 크레이트를 쓴다(원본은 `pi-walker`). 전역 gitignore는 보지 않는다(추정).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gjc_core::dirtree::{MAX_ENTRIES, TreeEntry, TreeLimits, assemble, is_excluded};

const MAX_DEPTH: usize = 3;
const PER_DIR_LIMIT: usize = 12;
const LINE_CAP: usize = 120;
const AGENTS_MD_MAX_DEPTH: usize = 4;
const AGENTS_MD_LIMIT: usize = 200;

/// 렌더된 트리와 같은 스캔에서 얻은 `AGENTS.md` 상대 경로(깊이 1~4).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkspaceTree {
    pub rendered: String,
    pub truncated: bool,
    pub total_lines: usize,
    pub agents_md_files: Vec<String>,
}

fn mtime_ms(meta: &std::fs::Metadata) -> u64 {
    meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as u64)
}

/// 훑기 제한 시간(원본 `SYSTEM_PROMPT_PREP_TIMEOUT_MS`·`agent-session.ts`의 다시 훑기 `timeoutMs: 5000`).
pub const SCAN_TIMEOUT: Duration = Duration::from_secs(5);

/// `cwd` 아래를 한 번 훑어 트리와 `AGENTS.md` 목록을 만든다. 실패하거나 제한 시간을 넘기면 빈 트리.
pub fn build_workspace_tree(cwd: &Path) -> WorkspaceTree {
    build_with_deadline(cwd, SCAN_TIMEOUT).unwrap_or_default()
}

/// [`build_workspace_tree`]와 같되 제한 시간을 넘기면 `None`이다(시스템 프롬프트 준비의 시간 초과 경고에 쓴다).
pub fn build_with_deadline(cwd: &Path, timeout: Duration) -> Option<WorkspaceTree> {
    build_at(cwd, SystemTime::now(), Instant::now() + timeout)
}

fn build_at(root: &Path, now: SystemTime, deadline: Instant) -> Option<WorkspaceTree> {
    let mut entries: BTreeMap<String, TreeEntry> = BTreeMap::new();
    let mut agents: BTreeSet<String> = BTreeSet::new();
    let mut truncated = false;

    let check_agents = |dir: &Path, rel_dir: &str, dir_depth: usize, entries: &mut BTreeMap<String, TreeEntry>, agents: &mut BTreeSet<String>| {
        let candidate = dir.join("AGENTS.md");
        let Ok(meta) = std::fs::metadata(&candidate) else { return };
        if !meta.is_file() {
            return;
        }
        let rel = if rel_dir.is_empty() { "AGENTS.md".to_string() } else { format!("{rel_dir}/AGENTS.md") };
        if dir_depth < MAX_DEPTH {
            let lmeta = std::fs::symlink_metadata(&candidate).unwrap_or(meta);
            let is_file = lmeta.is_file();
            entries.entry(rel.clone()).or_insert(TreeEntry { is_dir: false, mtime_ms: mtime_ms(&lmeta), size: if is_file { lmeta.len() } else { 0 } });
        }
        if (1..=AGENTS_MD_MAX_DEPTH).contains(&dir_depth) {
            agents.insert(rel);
        }
    };
    check_agents(root, "", 0, &mut entries, &mut agents);

    let root_owned = root.to_path_buf();
    let filter_root = root_owned.clone();
    let walker = ignore::WalkBuilder::new(root)
        .hidden(true)
        .git_ignore(true)
        .git_exclude(true)
        .git_global(false)
        .require_git(false)
        .follow_links(false)
        .max_depth(Some(AGENTS_MD_MAX_DEPTH))
        .sort_by_file_name(|a, b| a.cmp(b))
        .filter_entry(move |e| {
            let rel = e.path().strip_prefix(&filter_root).map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_default();
            rel.is_empty() || !is_excluded(&rel, e.file_type().is_some_and(|t| t.is_dir()))
        })
        .build();
    for item in walker {
        if Instant::now() >= deadline {
            return None;
        }
        let Ok(e) = item else { continue };
        let depth = e.depth();
        if depth == 0 {
            continue;
        }
        let Ok(rel) = e.path().strip_prefix(&root_owned) else { continue };
        let rel = rel.to_string_lossy().replace('\\', "/");
        let is_dir = e.file_type().is_some_and(|t| t.is_dir());
        if is_dir {
            check_agents(e.path(), &rel, depth, &mut entries, &mut agents);
        }
        // 상한이 찬 뒤 마지막 키보다 뒤인 항목은 넣자마자 빠지므로 stat하지 않는다(결과는 사전순 앞 `MAX_ENTRIES`개라 차례와 무관).
        if depth <= MAX_DEPTH && entries.len() >= MAX_ENTRIES && entries.last_key_value().is_some_and(|(last, _)| rel.as_str() > last.as_str()) {
            truncated = true;
        } else if depth <= MAX_DEPTH {
            let Ok(meta) = e.metadata() else { continue };
            entries.entry(rel).or_insert(TreeEntry { is_dir, mtime_ms: mtime_ms(&meta), size: if meta.is_file() { meta.len() } else { 0 } });
            if entries.len() > MAX_ENTRIES {
                entries.pop_last();
                truncated = true;
            }
        }
    }
    while agents.len() > AGENTS_MD_LIMIT {
        agents.pop_last();
        truncated = true;
    }

    let now_ms = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    let limits = TreeLimits { per_dir_limit: Some(PER_DIR_LIMIT), root_limit: Some(PER_DIR_LIMIT), line_cap: Some(LINE_CAP) };
    let tree = assemble(&entries, limits, truncated, now_ms);
    Some(WorkspaceTree { rendered: tree.rendered, truncated: tree.truncated, total_lines: tree.total_lines, agents_md_files: agents.into_iter().collect() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_at(root: &Path, now: SystemTime) -> WorkspaceTree {
        super::build_at(root, now, Instant::now() + SCAN_TIMEOUT).unwrap()
    }

    #[test]
    fn 제한_시간을_넘기면_훑기는_실패한다() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.txt"), "x").unwrap();
        assert_eq!(build_with_deadline(d.path(), Duration::ZERO), None);
        assert_eq!(build_workspace_tree(d.path()).agents_md_files.len(), 0);
        assert!(build_with_deadline(d.path(), SCAN_TIMEOUT).is_some_and(|t| t.rendered.contains("a.txt")));
    }

    #[test]
    fn 실측과_같은_한_파일_트리() {
        // 원본 실측: ".\n  - data.txt  4.6KB     just now" (4.6KB 파일, 방금 수정)
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("data.txt"), vec![b'x'; 4690]).unwrap();
        let t = build_at(d.path(), SystemTime::now() + Duration::from_secs(5));
        assert_eq!(t.rendered, ".\n  - data.txt  4.6KB     just now");
        assert!(!t.truncated);
    }

    #[test]
    fn 제외_디렉터리와_숨김은_빠지고_agents_md는_깊이_1부터_모은다() {
        let d = tempfile::tempdir().unwrap();
        for p in ["node_modules/x.js", ".hidden/a", "src/AGENTS.md", "src/main.rs", "AGENTS.md", "target/out"] {
            let f = d.path().join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "x").unwrap();
        }
        let t = build_at(d.path(), SystemTime::now() + Duration::from_secs(120));
        assert_eq!(t.agents_md_files, ["src/AGENTS.md"]);
        assert!(t.rendered.contains("- src/"), "{}", t.rendered);
        assert!(t.rendered.contains("    - main.rs"), "{}", t.rendered);
        assert!(t.rendered.contains("  - AGENTS.md"), "{}", t.rendered);
        assert!(!t.rendered.contains("node_modules") && !t.rendered.contains(".hidden") && !t.rendered.contains("target"), "{}", t.rendered);
        assert!(t.rendered.contains("2m ago"), "{}", t.rendered);
    }

    #[test]
    fn 디렉터리당_12개를_넘으면_최근_11개와_가장_오래된_하나만_남긴다() {
        let d = tempfile::tempdir().unwrap();
        for i in 0..15 {
            std::fs::write(d.path().join(format!("f{i:02}")), "x").unwrap();
        }
        let t = build_at(d.path(), SystemTime::now() + Duration::from_secs(5));
        assert!(t.truncated);
        assert_eq!(t.total_lines, 1 + 11 + 1 + 1);
        assert!(t.rendered.contains("  - … 3 more"), "{}", t.rendered);
    }
}

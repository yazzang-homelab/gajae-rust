//! 디렉터리 트리 조립과 렌더(파일 시스템을 만지지 않는 순수 부분).
//! 원본: `packages/coding-agent/src/workspace-tree.ts`의 `assembleTree`·`renderNode`·`applyLineCap`·`formatLines`,
//! `packages/utils/src/format.ts`의 `formatAge`·`formatBytes`, `crates/pi-natives/src/workspace.rs`의 제외 목록.
//!
//! 턴 앞에 붙는 워크스페이스 트리(`gjc-session`)와 read 도구의 디렉터리 목록(`gjc-tools`)이 같이 쓴다.
//! 훑기(스캔)는 쓰는 쪽이 한다. 여기에는 훑은 결과(`경로 → TreeEntry`)만 들어온다.
//!
//! 원본과 다른 점:
//! - 이름 동률 정렬은 `localeCompare` 대신 바이트 순서다.

use std::collections::{BTreeMap, BTreeSet, HashMap};

/// 훑을 때 내려가지 않는 디렉터리 이름(원본 `EXCLUDED_DIRS`).
pub const EXCLUDED_DIRS: [&str; 11] =
    ["node_modules", ".git", ".next", "dist", "build", "target", ".venv", ".cache", ".turbo", ".parcel-cache", "coverage"];
/// 훑기 한 번이 돌려주는 항목 수의 상한(원본 `MAX_ENTRIES`).
pub const MAX_ENTRIES: usize = 100_000;

/// 원본 `is_excluded_workspace_entry`: `.DS_Store`와, 제외 디렉터리 아래의 모든 것(제외 이름의 일반 파일은 남긴다).
pub fn is_excluded(relative: &str, is_dir: bool) -> bool {
    let parts: Vec<&str> = relative.split('/').filter(|c| !c.is_empty()).collect();
    parts.iter().enumerate().any(|(i, c)| *c == ".DS_Store" || (EXCLUDED_DIRS.contains(c) && (i + 1 < parts.len() || is_dir)))
}

/// 훑은 항목 하나. `size`는 일반 파일만 채운다(그 밖은 0).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeEntry {
    pub is_dir: bool,
    pub mtime_ms: u64,
    pub size: u64,
}

/// 조립 한도. `None`은 한도 없음(원본의 `null`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeLimits {
    /// 뿌리 아래 디렉터리마다 보이는 자식 수.
    pub per_dir_limit: Option<usize>,
    /// 뿌리 바로 아래에 보이는 자식 수.
    pub root_limit: Option<usize>,
    /// 렌더된 줄 수.
    pub line_cap: Option<usize>,
}

/// 렌더 결과.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RenderedTree {
    pub rendered: String,
    pub truncated: bool,
    pub total_lines: usize,
}

struct Node {
    name: String,
    is_dir: bool,
    mtime_ms: u64,
    size: u64,
    depth: usize,
    children: Vec<Node>,
    dropped: usize,
}

struct Line {
    label: String,
    depth: usize,
    is_root: bool,
    size: Option<String>,
    age: Option<String>,
}

/// 원본 `assembleTree`. `entries`의 열쇠는 뿌리 기준 상대 경로(`/` 구분)다.
pub fn assemble(entries: &BTreeMap<String, TreeEntry>, limits: TreeLimits, scan_truncated: bool, now_ms: u64) -> RenderedTree {
    let mut by_parent: HashMap<&str, Vec<(&str, &TreeEntry)>> = HashMap::new();
    for (path, entry) in entries {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path.as_str()));
        by_parent.entry(parent).or_default().push((name, entry));
    }
    let mut truncated = scan_truncated;
    let root_entry = TreeEntry { is_dir: true, mtime_ms: 0, size: 0 };
    let root = build_node(".".into(), &root_entry, 0, "", &by_parent, limits, &mut truncated);
    let mut raw = Vec::new();
    render(&root, now_ms, &mut raw);
    let (lines, elided) = apply_line_cap(raw, limits.line_cap);
    RenderedTree { rendered: format_lines(&lines), truncated: truncated || elided > 0, total_lines: lines.len() }
}

fn build_node(name: String, entry: &TreeEntry, depth: usize, rel: &str, by_parent: &HashMap<&str, Vec<(&str, &TreeEntry)>>, limits: TreeLimits, truncated: &mut bool) -> Node {
    let mut node = Node { name, is_dir: entry.is_dir, mtime_ms: entry.mtime_ms, size: entry.size, depth, children: Vec::new(), dropped: 0 };
    if !entry.is_dir {
        return node;
    }
    let mut all: Vec<(&str, &TreeEntry)> = by_parent.get(rel).cloned().unwrap_or_default();
    // 최근 수정 순, 같으면 이름 순(원본 `byRecency`).
    all.sort_by(|a, b| b.1.mtime_ms.cmp(&a.1.mtime_ms).then_with(|| a.0.cmp(b.0)));
    let limit = if depth == 0 { limits.root_limit } else { limits.per_dir_limit };
    let kept: Vec<(&str, &TreeEntry)> = match limit {
        Some(limit) if all.len() > limit => {
            node.dropped = all.len() - limit;
            *truncated = true;
            // 최근 것 `limit - 1`개와 가장 오래된 하나. 한도가 1 이하면 앞에서 그만큼만.
            let mut k: Vec<_> = all.iter().take(if limit <= 1 { limit } else { limit - 1 }).copied().collect();
            if limit > 1 {
                k.extend(all.last().copied());
            }
            k
        }
        _ => all,
    };
    for (child_name, e) in kept {
        let child_rel = if rel.is_empty() { child_name.to_string() } else { format!("{rel}/{child_name}") };
        node.children.push(build_node(child_name.to_string(), e, depth + 1, &child_rel, by_parent, limits, truncated));
    }
    node
}

fn render(node: &Node, now_ms: u64, out: &mut Vec<Line>) {
    if node.depth == 0 {
        out.push(Line { label: node.name.clone(), depth: 0, is_root: true, size: None, age: None });
    } else {
        let age = format_age(now_ms.saturating_sub(node.mtime_ms) / 1000);
        out.push(Line {
            label: format!("{}- {}{}", "  ".repeat(node.depth), node.name, if node.is_dir { "/" } else { "" }),
            depth: node.depth,
            is_root: false,
            size: if node.is_dir { None } else { Some(format_bytes(node.size)) },
            age: Some(age),
        });
    }
    if node.dropped == 0 {
        for c in &node.children {
            render(c, now_ms, out);
        }
        return;
    }
    // 최근 자식들, `… N more` 표시, 가장 오래된 자식 순.
    let (oldest, recent) = match node.children.split_last() {
        Some((o, r)) => (Some(o), r),
        None => (None, &node.children[..0]),
    };
    for c in recent {
        render(c, now_ms, out);
    }
    out.push(Line { label: format!("{}- … {} more", "  ".repeat(node.depth + 1), node.dropped), depth: node.depth + 1, is_root: false, size: None, age: None });
    if let Some(o) = oldest {
        render(o, now_ms, out);
    }
}

/// 원본 `applyLineCap`: 가장 깊은 뒤쪽 줄부터 지운다. 뿌리와 뿌리 바로 아래(깊이 1 이하)는 남긴다.
fn apply_line_cap(lines: Vec<Line>, line_cap: Option<usize>) -> (Vec<Line>, usize) {
    let Some(cap) = line_cap else { return (lines, 0) };
    if lines.len() <= cap {
        return (lines, 0);
    }
    let target = cap.saturating_sub(1).max(1);
    let mut removable: Vec<(usize, usize)> =
        lines.iter().enumerate().filter(|(_, l)| !l.is_root && l.depth > 1).map(|(i, l)| (i, l.depth)).collect();
    removable.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
    removable.truncate(lines.len().saturating_sub(target));
    if removable.is_empty() {
        return (lines, 0);
    }
    let removed: BTreeSet<usize> = removable.iter().map(|(i, _)| *i).collect();
    let count = removed.len();
    let mut kept: Vec<Line> = lines.into_iter().enumerate().filter(|(i, _)| !removed.contains(i)).map(|(_, l)| l).collect();
    kept.push(Line { label: format!("… ({count} lines elided beyond depth/cap)"), depth: 0, is_root: false, size: None, age: None });
    (kept, count)
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn pad_end(s: &str, width: usize) -> String {
    let n = utf16_len(s);
    if n >= width { s.to_string() } else { format!("{s}{}", " ".repeat(width - n)) }
}

fn format_lines(lines: &[Line]) -> String {
    let max = lines.iter().map(|l| utf16_len(&l.label)).max().unwrap_or(0);
    lines
        .iter()
        .map(|l| match l.age.as_deref() {
            // JS에서 빈 문자열 age는 falsy다(`formatAge(0)`): 방금(1초 안에) 고친 항목은 크기·나이 칸이 없다.
            Some(age) if !age.is_empty() => {
                format!("{}{}  {}", pad_end(&l.label, max + 2), pad_end(l.size.as_deref().unwrap_or(""), 8), pad_end(age, 4)).trim_end().to_string()
            }
            _ => l.label.clone(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `formatAge`(`packages/utils/src/format.ts`): 0초는 빈 문자열.
pub fn format_age(secs: u64) -> String {
    if secs == 0 {
        return String::new();
    }
    let mins = secs / 60;
    let hours = mins / 60;
    let days = hours / 24;
    if days / 30 > 0 {
        format!("{}mo ago", days / 30)
    } else if days / 7 > 0 {
        format!("{}w ago", days / 7)
    } else if days > 0 {
        format!("{days}d ago")
    } else if hours > 0 {
        format!("{hours}h ago")
    } else if mins > 0 {
        format!("{mins}m ago")
    } else {
        "just now".into()
    }
}

/// `formatBytes`: 소수 1자리, KB/MB는 다음 단위 경계 바로 아래로 자른다.
pub fn format_bytes(bytes: u64) -> String {
    let unit = |u: f64, clamp: bool| {
        let tenths = ((bytes as f64 / u) * 10.0).round();
        let tenths = if clamp { tenths.min(10239.0) } else { tenths };
        format!("{:.1}", tenths / 10.0)
    };
    const K: u64 = 1024;
    if bytes < K {
        format!("{bytes}B")
    } else if bytes < K * K {
        format!("{}KB", unit(K as f64, true))
    } else if bytes < K * K * K {
        format!("{}MB", unit((K * K) as f64, true))
    } else {
        format!("{}GB", unit((K * K * K) as f64, false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000_000;

    fn file(age_secs: u64, size: u64) -> TreeEntry {
        TreeEntry { is_dir: false, mtime_ms: NOW - age_secs * 1000, size }
    }

    fn dir(age_secs: u64) -> TreeEntry {
        TreeEntry { is_dir: true, mtime_ms: NOW - age_secs * 1000, size: 0 }
    }

    fn tree(items: &[(&str, TreeEntry)], limits: TreeLimits) -> RenderedTree {
        let entries: BTreeMap<String, TreeEntry> = items.iter().map(|(p, e)| ((*p).to_string(), *e)).collect();
        assemble(&entries, limits, false, NOW)
    }

    const NONE: TreeLimits = TreeLimits { per_dir_limit: None, root_limit: None, line_cap: None };

    #[test]
    fn 원본이_낸_디렉터리_목록과_글자까지_같다() {
        // 원본 실측(`parity/out/wire/anthropic/orig`, read "."): 디렉터리는 크기 칸이 비고 나이만 있다.
        let t = tree(
            &[
                ("sub", dir(2)),
                ("sub/new.txt", file(2, 13)),
                ("data.txt", file(3, 4690)),
                (".gjc", dir(4)),
                (".gjc/_session-01a1cd37-f9b4-756f-91e0-333a70e437ed", dir(4)),
            ],
            TreeLimits { per_dir_limit: Some(12), root_limit: None, line_cap: None },
        );
        let want = ".\n  - sub/                                                        just now\n    - new.txt                                         13B       just now\n  - data.txt                                          4.6KB     just now\n  - .gjc/                                                       just now\n    - _session-01a1cd37-f9b4-756f-91e0-333a70e437ed/            just now";
        assert_eq!(t.rendered, want);
        assert_eq!((t.truncated, t.total_lines), (false, 6));
    }

    #[test]
    fn 방금_고친_항목은_크기와_나이_칸이_없다() {
        let t = tree(&[("a.txt", file(0, 10)), ("b.txt", file(90, 10))], NONE);
        assert_eq!(t.rendered, ".\n  - a.txt\n  - b.txt  10B       1m ago");
    }

    #[test]
    fn 뿌리_한도와_하위_한도는_따로_센다() {
        let mut items: Vec<(String, TreeEntry)> = (0..20).map(|i| (format!("f{i:02}"), file(10 + i, 1))).collect();
        items.push(("d".into(), dir(5)));
        items.extend((0..15).map(|i| (format!("d/g{i:02}"), file(10 + i, 1))));
        let refs: Vec<(&str, TreeEntry)> = items.iter().map(|(p, e)| (p.as_str(), *e)).collect();
        // read 도구: 뿌리는 한도 없음, 하위는 12개.
        let t = tree(&refs, TreeLimits { per_dir_limit: Some(12), root_limit: None, line_cap: None });
        assert!(t.truncated);
        assert_eq!(t.total_lines, 1 + 21 + 11 + 1 + 1);
        assert!(t.rendered.contains("\n    - … 3 more\n    - g14 "), "{}", t.rendered);
        assert!(!t.rendered.contains("\n  - … "), "뿌리는 자르지 않는다: {}", t.rendered);
        // 워크스페이스 트리: 뿌리도 12개.
        let t = tree(&refs, TreeLimits { per_dir_limit: Some(12), root_limit: Some(12), line_cap: None });
        assert!(t.rendered.contains("\n  - … 9 more\n  - f19 "), "{}", t.rendered);
    }

    #[test]
    fn 한도가_1_이하면_앞에서_그만큼만_남긴다() {
        let items = [("a", file(1, 1)), ("b", file(2, 1)), ("c", file(3, 1))];
        let one = tree(&items, TreeLimits { per_dir_limit: None, root_limit: Some(1), line_cap: None });
        // 칸 너비는 가장 긴 이름표(여기서는 생략 표시 12자)에 2를 더한 값이다.
        assert_eq!(one.rendered, format!(".\n  - … 2 more\n{:<14}{:<8}  just now", "  - a", "1B"));
        let zero = tree(&items, TreeLimits { per_dir_limit: None, root_limit: Some(0), line_cap: None });
        assert_eq!(zero.rendered, ".\n  - … 3 more");
    }

    #[test]
    fn 줄_한도는_깊은_뒤쪽_줄부터_지우고_깊이_1은_남긴다() {
        let items = [("d", dir(1)), ("d/a", file(1, 1)), ("d/b", file(2, 1)), ("d/c", file(3, 1)), ("e", file(5, 1))];
        let t = tree(&items, TreeLimits { per_dir_limit: None, root_limit: None, line_cap: Some(4) });
        // 6줄 → 목표 3줄: 깊이 2의 세 줄을 지우고 생략 줄을 붙인다.
        // 생략 줄(35자)도 이름표 너비에 든다.
        let want = [".".to_string(), format!("{:<37}{:<8}  just now", "  - d/", ""), format!("{:<37}{:<8}  just now", "  - e", "1B"), "… (3 lines elided beyond depth/cap)".to_string()];
        assert_eq!(t.rendered.lines().map(str::to_string).collect::<Vec<_>>(), want);
        assert_eq!((t.truncated, t.total_lines), (true, 4));
        // 지울 수 있는 줄이 없으면(깊이 1뿐) 한도를 넘어도 그대로 둔다.
        let flat = tree(&[("a", file(1, 1)), ("b", file(2, 1)), ("c", file(3, 1))], TreeLimits { per_dir_limit: None, root_limit: None, line_cap: Some(2) });
        assert_eq!((flat.truncated, flat.total_lines), (false, 4));
    }

    #[test]
    fn 제외_이름은_디렉터리이거나_경로_중간일_때만_거른다() {
        assert!(is_excluded("node_modules", true));
        assert!(is_excluded("a/target/x.rs", false));
        assert!(!is_excluded("target", false), "같은 이름의 일반 파일은 남긴다");
        assert!(is_excluded("a/.DS_Store", false));
        assert!(!is_excluded(".gjc", true));
    }

    #[test]
    fn 바이트와_나이_표기_경계() {
        assert_eq!(format_bytes(1023), "1023B");
        assert_eq!(format_bytes(1024), "1.0KB");
        assert_eq!(format_bytes(1024 * 1024 - 1), "1023.9KB");
        assert_eq!(format_age(0), "");
        assert_eq!(format_age(59), "just now");
        assert_eq!(format_age(3600), "1h ago");
        assert_eq!(format_age(86400 * 8), "1w ago");
        assert_eq!(format_age(86400 * 31), "1mo ago");
    }
}

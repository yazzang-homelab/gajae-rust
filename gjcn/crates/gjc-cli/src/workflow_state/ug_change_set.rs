//! ultragoal 체크포인트 변경 집합(원본 `gjc-runtime/ultragoal-change-set.ts`의 `computeCheckpointChangeSet`·
//! `computeUltragoalReviewSourceHash`)과 검증 적용 정책(`ultragoal-validation-policy.ts`).
//!
//! 원본과 다른 점: git 호출마다 3~5초 시간 제한을 두지 않는다(로컬 git 읽기만 한다).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::maint::locale_cmp;

/// 원본 `UltragoalChangeSetPath`.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct ChangePath {
    pub(super) path: String,
    pub(super) status: &'static str,
    pub(super) old_path: Option<String>,
    pub(super) category: &'static str,
}

/// 원본 `UltragoalChangeSet`(`source: "checkpoint-git"`, 늘 `trusted`). `rawDiffStat`은 검토 원천에서만 쓰여 담지 않는다.
#[derive(Clone, Debug, Default)]
pub(super) struct ChangeSet {
    pub(super) base_ref: Option<String>,
    pub(super) head_ref: Option<String>,
    pub(super) merge_base: Option<String>,
    pub(super) paths: Vec<ChangePath>,
    pub(super) raw_diff: Option<String>,
    pub(super) untracked_content_hash: Option<String>,
    pub(super) capture_incomplete: bool,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut acc, b| {
        acc.push_str(&format!("{b:02x}"));
        acc
    })
}

fn normalize_repo_path(value: &str) -> String {
    let v = value.replace('\\', "/");
    v.strip_prefix("./").map_or(v.clone(), str::to_string)
}

fn normalize_change_path(value: &str) -> String {
    value.strip_prefix("./").unwrap_or(value).to_string()
}

/// 원본 `categorizeComputerChangePath`.
pub(super) fn categorize(path_value: &str) -> &'static str {
    let n = normalize_repo_path(path_value);
    if n.starts_with("crates/pi-natives/src/computer/") {
        return "code";
    }
    if n == "packages/natives/native/index.d.ts" || n == "packages/natives/native/index.js" {
        return "generated-binding";
    }
    if n == "packages/coding-agent/src/tools/computer.ts" || n.starts_with("packages/coding-agent/src/tools/computer/") {
        return "tool";
    }
    if ["packages/coding-agent/src/config/settings-schema.ts", "packages/coding-agent/src/tools/index.ts", "packages/coding-agent/src/tools/renderers.ts"].contains(&n.as_str()) {
        return "settings-registry";
    }
    if ["packages/coding-agent/src/prompts/tools/computer.md", "packages/coding-agent/src/defaults/gjc/skills/ultragoal/SKILL.md", "packages/coding-agent/src/prompts/agents/executor.md"].contains(&n.as_str()) {
        return "prompt-doc-behavior";
    }
    if n == "docs/tools/computer.md" || n == "docs/computer-use/README.md" {
        return "docs-static";
    }
    "other"
}

impl ChangeSet {
    /// 원본 `computeUltragoalReviewSourceHash`: 포착이 온전하고 추가 파일 내용까지 확인된 때만.
    pub(super) fn source_hash(&self) -> Option<String> {
        let raw_diff = self.raw_diff.as_ref().filter(|_| !self.capture_incomplete)?;
        if self.paths.iter().any(|r| r.status == "unknown") {
            return None;
        }
        if self.paths.iter().any(|r| r.status == "added") && self.untracked_content_hash.is_none() {
            return None;
        }
        let mut rows: Vec<(String, &str, Option<String>)> = self.paths.iter().map(|r| (normalize_repo_path(&r.path), r.status, r.old_path.as_deref().map(normalize_repo_path))).collect();
        rows.sort_by(|a, b| {
            let key = |r: &(String, &str, Option<String>)| format!("{}\u{0}{}\u{0}{}", r.0, r.1, r.2.as_deref().unwrap_or(""));
            locale_cmp(&key(a), &key(b))
        });
        let mut basis = Map::new();
        basis.insert("source".into(), json!("checkpoint-git"));
        for (key, value) in [("baseRef", &self.base_ref), ("headRef", &self.head_ref), ("mergeBase", &self.merge_base)] {
            if let Some(v) = value {
                basis.insert(key.into(), json!(v));
            }
        }
        let paths: Vec<Value> = rows
            .into_iter()
            .map(|(path, status, old)| {
                let mut m = Map::new();
                m.insert("path".into(), json!(path));
                m.insert("status".into(), json!(status));
                if let Some(o) = old {
                    m.insert("oldPath".into(), json!(o));
                }
                Value::Object(m)
            })
            .collect();
        basis.insert("paths".into(), Value::Array(paths));
        basis.insert("rawDiff".into(), json!(raw_diff));
        if let Some(h) = &self.untracked_content_hash {
            basis.insert("untrackedContentHash".into(), json!(h));
        }
        let text = serde_json::to_string(&Value::Object(basis)).unwrap_or_default();
        Some(format!("sha256:{}", hex(&Sha256::digest(text.as_bytes()))))
    }
}

// ───────────────────────────── git ─────────────────────────────

/// 원본 `spawnText`: 종료 코드 0이고 표준 출력이 UTF-8이면 `Some(stdout)`.
fn git(cwd: &Path, args: &[&str], stdin: Option<&str>) -> Option<String> {
    let mut cmd = Command::new("git");
    cmd.args(args).current_dir(cwd).stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().ok()?;
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        use std::io::Write;
        let _ = pipe.write_all(text.as_bytes());
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

/// 원본 `getEmptyTreeId`.
fn empty_tree_id(cwd: &Path) -> String {
    git(cwd, &["hash-object", "-t", "tree", "--stdin"], Some("")).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "4b825dc642cb6eb9a060e54bf8d69288fbee4904".into())
}

/// 원본 `resolveGitBase`(가지 지정 없음): HEAD에서 가장 가까운 통합 기준. 지금 체크아웃한 로컬 가지는 뺀다.
pub(super) fn resolve_git_base(cwd: &Path) -> Result<String, String> {
    const CANDIDATES: [&str; 8] = ["refs/remotes/origin/dev", "refs/heads/dev", "refs/remotes/origin/develop", "refs/heads/develop", "refs/remotes/origin/main", "refs/remotes/origin/master", "refs/heads/main", "refs/heads/master"];
    let current = git(cwd, &["symbolic-ref", "--quiet", "HEAD"], None).map(|s| s.trim().to_string());
    let mut best: Option<(&str, i64)> = None;
    for candidate in CANDIDATES {
        let Some(name) = git(cwd, &["rev-parse", "--symbolic-full-name", "--verify", candidate], None) else { continue };
        if name.trim() != candidate || current.as_deref() == Some(candidate) {
            continue;
        }
        let Some(merge_base) = git(cwd, &["merge-base", "HEAD", candidate], None).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else { continue };
        let count = git(cwd, &["rev-list", "--count", &format!("{merge_base}..HEAD")], None).unwrap_or_default();
        let Ok(ahead) = count.trim().parse::<i64>() else { continue };
        if best.is_none_or(|(_, b)| ahead < b) {
            best = Some((candidate, ahead));
        }
    }
    best.map(|(r, _)| r.to_string()).ok_or_else(|| "unable to resolve an authoritative integration base".into())
}

/// 원본 `parseGitNameStatus`.
pub(super) fn parse_name_status(output: &str) -> Vec<ChangePath> {
    let mut rows = Vec::new();
    let mut push = |code: &str, path: Option<&str>, old: Option<&str>| {
        let Some(path) = path.filter(|p| !p.is_empty()) else { return };
        let status = match code.chars().next() {
            Some('A') => "added",
            Some('M') => "modified",
            Some('D') => "deleted",
            Some('R') => "renamed",
            Some('C') => "copied",
            _ => "unknown",
        };
        rows.push(ChangePath { path: normalize_change_path(path), status, old_path: old.filter(|o| !o.is_empty()).map(normalize_change_path), category: categorize(path) });
    };
    if output.contains('\0') {
        let tokens: Vec<&str> = output.split('\0').collect();
        let mut i = 0;
        while i < tokens.len() {
            let code = tokens[i];
            i += 1;
            if code.is_empty() {
                continue;
            }
            if code.starts_with('R') || code.starts_with('C') {
                let old = tokens.get(i).copied();
                let new = tokens.get(i + 1).copied();
                i += 2;
                push(code, new, old);
            } else {
                push(code, tokens.get(i).copied(), None);
                i += 1;
            }
        }
        return rows;
    }
    for line in output.split('\n') {
        if line.trim().is_empty() {
            continue;
        }
        let mut parts = line.split('\t');
        let code = parts.next().unwrap_or("").trim().to_string();
        let (first, second) = (parts.next(), parts.next());
        if code.starts_with('R') || code.starts_with('C') { push(&code, second, first) } else { push(&code, first, None) }
    }
    rows
}

/// 원본 `parseGitUntrackedPaths`.
pub(super) fn parse_untracked(output: &str) -> Vec<ChangePath> {
    let parts: Vec<&str> = if output.contains('\0') { output.split('\0').collect() } else { output.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect() };
    parts.into_iter().filter(|p| !p.is_empty()).map(|p| ChangePath { path: normalize_change_path(p), status: "added", old_path: None, category: categorize(p) }).collect()
}

/// 원본 `ciDevChangedPathRows`.
pub(super) fn ci_changed_rows() -> Vec<ChangePath> {
    let Ok(raw) = std::env::var("CI_DEV_CHANGED_PATHS") else { return Vec::new() };
    raw.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).filter(|r| !r.is_empty()).map(|p| ChangePath { path: normalize_repo_path(p), status: "unknown", old_path: None, category: categorize(p) }).collect()
}

/// 원본 `mergeChangeSetPaths`: (옛 경로, 경로)마다 마지막 행. 이미 알려진 상태를 `unknown`으로 덮지 않는다.
pub(super) fn merge_paths(groups: Vec<Vec<ChangePath>>) -> Vec<ChangePath> {
    let mut rows: Vec<(String, ChangePath)> = Vec::new();
    for mut row in groups.into_iter().flatten() {
        row.path = normalize_repo_path(&row.path);
        row.old_path = row.old_path.as_deref().map(normalize_repo_path);
        let key = format!("{}\u{0}{}", row.old_path.as_deref().unwrap_or(""), row.path);
        match rows.iter_mut().find(|(k, _)| *k == key) {
            Some((_, existing)) => {
                if existing.status != "unknown" && row.status == "unknown" {
                    continue;
                }
                *existing = row;
            }
            None => rows.push((key, row)),
        }
    }
    rows.into_iter().map(|(_, r)| r).collect()
}

/// `path.resolve(root, rel)`이 뿌리 밖으로 나가는지.
fn inside(root: &Path, rel: &str) -> Option<PathBuf> {
    let mut out = root.to_path_buf();
    for c in Path::new(rel).components() {
        match c {
            Component::Normal(p) => out.push(p),
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    out.starts_with(root).then_some(out)
}

/// 경로 하나의 내용을 해시에 넣는다(`missing`은 `None`).
fn digest_entry(hasher: &mut Sha256, path: &Path) -> Result<Option<()>, ()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => return Ok(None),
    };
    if meta.file_type().is_symlink() {
        hasher.update(b"symlink\0");
        hasher.update(fs::read_link(path).map_err(|_| ())?.as_os_str().as_encoded_bytes());
    } else if meta.is_file() {
        hasher.update(b"file\0");
        hasher.update(fs::read(path).map_err(|_| ())?);
    } else {
        return Err(());
    }
    Ok(Some(()))
}

/// 원본 `hashAddedFiles`.
fn hash_added(cwd: &Path, paths: &[&ChangePath]) -> Option<String> {
    let mut sorted: Vec<&&ChangePath> = paths.iter().collect();
    sorted.sort_by(|a, b| locale_cmp(&a.path, &b.path));
    let mut hasher = Sha256::new();
    for row in sorted {
        let file = inside(cwd, &row.path)?;
        hasher.update(row.path.as_bytes());
        hasher.update(b"\0");
        digest_entry(&mut hasher, &file).ok()??;
        hasher.update(b"\0");
    }
    Some(format!("sha256:{}", hex(&hasher.finalize())))
}

/// 원본 `repositoryStateWitness`: HEAD·상태·모든 추적/미추적 파일 내용의 증인.
fn witness(cwd: &Path) -> Option<String> {
    let head = git(cwd, &["rev-parse", "HEAD"], None);
    let status = git(cwd, &["status", "--porcelain=v1", "-z", "--untracked-files=all"], None)?;
    let tracked = git(cwd, &["ls-files", "-z"], None)?;
    let untracked = git(cwd, &["ls-files", "--others", "--exclude-standard", "-z"], None)?;
    let set: BTreeSet<String> = parse_untracked(&tracked).into_iter().chain(parse_untracked(&untracked)).map(|r| r.path).collect();
    let mut paths: Vec<String> = set.into_iter().collect();
    paths.sort_by(|a, b| locale_cmp(a, b));
    let mut hasher = Sha256::new();
    for rel in &paths {
        let file = inside(cwd, rel)?;
        hasher.update(rel.as_bytes());
        hasher.update(b"\0");
        match fs::symlink_metadata(&file) {
            Err(_) => {
                hasher.update(b"missing\0");
                continue;
            }
            Ok(m) if m.file_type().is_symlink() => {
                hasher.update(b"symlink\0");
                hasher.update(fs::read_link(&file).ok()?.as_os_str().as_encoded_bytes());
            }
            Ok(m) if m.is_file() => {
                hasher.update(b"file\0");
                hasher.update(fs::read(&file).ok()?);
            }
            Ok(_) => hasher.update(b"other\0"),
        }
        hasher.update(b"\0");
    }
    let head_token = head.map_or_else(|| "unborn".to_string(), |h| h.trim().to_string());
    Some(format!("{head_token}\u{0}{status}\u{0}sha256:{}", hex(&hasher.finalize())))
}

/// 원본 `computeCheckpointChangeSet`.
pub(super) fn compute(cwd: &Path) -> Result<ChangeSet, String> {
    let mut ci = ci_changed_rows();
    let in_git = git(cwd, &["rev-parse", "--is-inside-work-tree"], None);
    if let Some(workspace) = std::env::var("GITHUB_WORKSPACE").ok().map(|w| w.trim().to_string()).filter(|w| !w.is_empty()) {
        let top = in_git.as_ref().and_then(|_| git(cwd, &["rev-parse", "--show-toplevel"], None));
        if top.is_none_or(|t| Path::new(t.trim()) != Path::new(&workspace)) {
            ci.clear();
        }
    }
    if in_git.as_deref().map(str::trim) != Some("true") {
        let incomplete = ci.is_empty();
        return Ok(ChangeSet { paths: ci, capture_incomplete: incomplete, ..ChangeSet::default() });
    }
    let capture_witness = witness(cwd);
    let unborn = git(cwd, &["rev-parse", "--verify", "HEAD"], None).is_none();
    let base = if unborn { empty_tree_id(cwd) } else { resolve_git_base(cwd)? };
    let merge_base = if unborn { None } else { git(cwd, &["merge-base", "HEAD", &base], None).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) };
    let range = if unborn { base.clone() } else { format!("{base}...HEAD") };
    let committed = git(cwd, &["diff", "--name-status", "-z", &range], None);
    let unstaged = git(cwd, &["diff", "--name-status", "-z"], None);
    let staged = git(cwd, &["diff", "--cached", "--name-status", "-z"], None);
    let untracked = git(cwd, &["ls-files", "--others", "--exclude-standard", "-z"], None);
    let stat = git(cwd, &["diff", "--stat", &range], None);
    let committed_diff = git(cwd, &["diff", &range], None);
    let unstaged_diff = git(cwd, &["diff"], None);
    let staged_diff = git(cwd, &["diff", "--cached"], None);
    let base_ref = Some(base);
    let head_ref = Some("HEAD".to_string());
    let (Some(committed), Some(unstaged), Some(staged), Some(untracked)) = (&committed, &unstaged, &staged, &untracked) else {
        let opt = |o: &Option<String>, f: fn(&str) -> Vec<ChangePath>| o.as_deref().map(f).unwrap_or_default();
        let paths = merge_paths(vec![opt(&committed, parse_name_status), opt(&unstaged, parse_name_status), opt(&staged, parse_name_status), opt(&untracked, parse_untracked), ci]);
        return Ok(ChangeSet { base_ref, head_ref, merge_base, paths, capture_incomplete: true, ..ChangeSet::default() });
    };
    let paths = merge_paths(vec![parse_name_status(committed), parse_name_status(unstaged), parse_name_status(staged), parse_untracked(untracked), ci]);
    let added: Vec<&ChangePath> = paths.iter().filter(|r| r.status == "added").collect();
    let untracked_hash = hash_added(cwd, &added);
    let drifted = capture_witness.is_none() || witness(cwd) != capture_witness;
    let raw_diff = match (&committed_diff, &unstaged_diff, &staged_diff) {
        (Some(a), Some(b), Some(c)) => Some([a.as_str(), b, c].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n")),
        _ => None,
    };
    let capture_incomplete = stat.is_none() || raw_diff.is_none() || drifted || (!added.is_empty() && untracked_hash.is_none());
    Ok(ChangeSet { base_ref, head_ref, merge_base, paths, raw_diff, untracked_content_hash: untracked_hash, capture_incomplete })
}

// ───────────────────────────── 검증 적용 정책 ─────────────────────────────

const SECURITY_MARKERS: [&str; 12] = ["auth-storage", "auth-broker", "auth-config", "oauth", "credential", "secure-token", "api-key", "apikey", "secret", "token-store", "keychain", "permission"];
const HIGH_RISK_PREFIXES: [&str; 20] = [
    "packages/coding-agent/src/session/auth-storage.ts",
    "packages/coding-agent/src/session/secure-token-file.ts",
    "packages/coding-agent/src/session/startup-auth-config.ts",
    "packages/coding-agent/src/runtime-api-key.ts",
    "packages/coding-agent/src/runtime-credential-selector.ts",
    "packages/coding-agent/src/secrets",
    "packages/ai/src/auth-storage.ts",
    "packages/natives",
    "packages/coding-agent/src/runtime-mcp/oauth-flow.ts",
    "packages/coding-agent/src/commands/auth-broker.ts",
    "crates/pi-natives/src",
    "crates/git-daemon",
    "packages/coding-agent/src/gjc-runtime",
    "packages/coding-agent/src/session/agent-session.ts",
    "packages/coding-agent/src/sdk",
    "packages/coding-agent/src/extensibility",
    "packages/coding-agent/src/modes/shared/agent-wire",
    "packages/coding-agent/src/tools/index.ts",
    "packages/coding-agent/src/tools/renderers.ts",
    "packages/coding-agent/src/config/settings-schema.ts",
];
const MIGRATION_PREFIXES: [&str; 4] = ["packages/coding-agent/src/gjc-runtime/state-migrations.ts", "packages/coding-agent/src/session/session-manager.ts", "packages/coding-agent/src/session/session-manager-internal.ts", "scripts"];

fn candidates(row: &ChangePath) -> Vec<String> {
    std::iter::once(row.path.as_str()).chain(row.old_path.as_deref()).map(normalize_repo_path).collect()
}

fn under(candidate: &str, prefix: &str) -> bool {
    !prefix.is_empty() && (candidate == prefix || candidate.starts_with(&format!("{prefix}/")))
}

/// 원본 `isHighRiskChangePath`.
pub(super) fn is_high_risk(row: &ChangePath) -> bool {
    let generic = regex::Regex::new(r"(?i)(^|/)(auth|authentication|authorization|security|permission|permissions)(?:[._-]|/|$)").expect("정규식");
    let natives = regex::Regex::new(r"^packages/natives(?:-|/|$)").expect("정규식");
    let file_word = regex::Regex::new(r"(?i)(auth|oauth|security|credential|token|secret|permission)").expect("정규식");
    candidates(row).iter().any(|c| {
        if generic.is_match(c) || natives.is_match(c) || HIGH_RISK_PREFIXES.iter().any(|p| under(c, p)) {
            return true;
        }
        let file = c.rsplit('/').next().unwrap_or("").to_lowercase();
        row.category == "generated-binding" || file_word.is_match(&file) || SECURITY_MARKERS.iter().any(|m| file.contains(m))
    })
}

fn is_migration(row: &ChangePath) -> bool {
    candidates(row).iter().any(|c| MIGRATION_PREFIXES.iter().any(|p| under(c, p)))
}

pub(super) fn is_computer_surface(row: &ChangePath) -> bool {
    std::iter::once(row.path.as_str()).chain(row.old_path.as_deref()).any(|c| matches!(categorize(c), "code" | "tool" | "settings-registry"))
}

/// 원본 `UltragoalValidationApplicabilityInput`.
pub(super) struct ApplicabilityInput<'a> {
    pub(super) change_set: Option<&'a ChangeSet>,
    pub(super) required_goals: Option<usize>,
    pub(super) has_open_review_blockers: bool,
    pub(super) latest_cohort_source_hash: Option<String>,
    pub(super) current_source_hash: Option<String>,
    pub(super) authoritative_source_hash: Option<String>,
}

/// 원본 `resolveUltragoalValidationApplicability` → `validationLaneSelectionFor`의 필요한 몫.
pub(super) struct Applicability {
    pub(super) high_risk: bool,
    pub(super) basis_unchanged: bool,
    pub(super) selection: Vec<String>,
}

impl Applicability {
    pub(super) fn risk_class(&self) -> &'static str {
        if self.high_risk { "high" } else { "low" }
    }

    /// 빠지는 레인(정렬). `qa`는 늘 남는다.
    pub(super) fn omitted_lanes(&self) -> Vec<&'static str> {
        if self.high_risk { Vec::new() } else { vec!["architect", "cleaner", "terminal-critic"] }
    }

    /// 원본 `validationLaneSelectionFor`.
    pub(super) fn lane_selection(&self) -> Value {
        json!({"riskClass": self.risk_class(), "reasons": self.selection, "omittedLanes": self.omitted_lanes()})
    }
}

pub(super) fn applicability(input: &ApplicabilityInput) -> Applicability {
    let paths: &[ChangePath] = input.change_set.map_or(&[], |c| c.paths.as_slice());
    let mut reasons: Vec<&str> = Vec::new();
    if input.change_set.is_none() {
        reasons.push("change-set-untrusted-or-missing");
    }
    if input.change_set.is_some_and(|c| c.capture_incomplete) {
        reasons.push("capture-incomplete");
    }
    if input.authoritative_source_hash.is_none() {
        reasons.push("source-basis-unverified");
    }
    if input.required_goals.unwrap_or(0) > 1 {
        reasons.push("multiple-outstanding-goals");
    }
    if input.has_open_review_blockers {
        reasons.push("open-review-blockers");
    }
    if paths.iter().any(is_high_risk) {
        reasons.push("high-risk-paths");
    }
    if paths.iter().any(is_migration) {
        reasons.push("migration-paths");
    }
    if paths.iter().any(is_computer_surface) {
        reasons.push("computer-control-surface");
    }
    if input.required_goals.is_none() {
        reasons.push("progress-unknown");
    }
    let high_risk = !reasons.is_empty();
    let basis_unchanged = input.latest_cohort_source_hash.is_some()
        && input.authoritative_source_hash.is_some()
        && input.current_source_hash == input.latest_cohort_source_hash
        && input.current_source_hash == input.authoritative_source_hash
        && !input.has_open_review_blockers;
    let mut selection = vec![format!("riskClass={}", if high_risk { "high" } else { "low" }), format!("basisUnchanged={basis_unchanged}")];
    if !reasons.is_empty() {
        selection.push(format!("heavyweightReasons={}", reasons.join(",")));
    }
    Applicability { high_risk, basis_unchanged, selection }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 이름_상태는_널_구분과_탭_구분을_모두_읽는다() {
        let rows = parse_name_status("M\0a.rs\0R100\0old.rs\0new.rs\0A\0./b.md\0");
        assert_eq!(rows.iter().map(|r| (r.path.as_str(), r.status, r.old_path.as_deref())).collect::<Vec<_>>(), vec![("a.rs", "modified", None), ("new.rs", "renamed", Some("old.rs")), ("b.md", "added", None)]);
        let rows = parse_name_status("C75\tx\ty\nX\tz\n");
        assert_eq!(rows[0].old_path.as_deref(), Some("x"));
        assert_eq!(rows[1].status, "unknown");
    }

    #[test]
    fn 합치기는_알려진_상태를_unknown으로_덮지_않는다() {
        let row = |p: &str, s: &'static str| ChangePath { path: p.into(), status: s, old_path: None, category: "other" };
        let merged = merge_paths(vec![vec![row("a", "modified")], vec![row("./a", "unknown"), row("b", "unknown")], vec![row("b", "added")]]);
        assert_eq!(merged.iter().map(|r| (r.path.as_str(), r.status)).collect::<Vec<_>>(), vec![("a", "modified"), ("b", "added")]);
    }

    #[test]
    fn 위험_경로_판정() {
        let row = |p: &str| ChangePath { path: p.into(), status: "modified", old_path: None, category: categorize(p) };
        assert!(is_high_risk(&row("src/auth/login.rs")));
        assert!(is_high_risk(&row("lib/my-token.rs")));
        assert!(is_high_risk(&row("packages/natives-x/a.ts")));
        assert!(!is_high_risk(&row("src/main.rs")));
        assert!(is_migration(&row("scripts/x.sh")));
        assert!(!is_migration(&row("scriptsx/a")));
    }

    #[test]
    fn 저위험이면_검토_레인을_뺀다() {
        let cs = ChangeSet { raw_diff: Some(String::new()), ..ChangeSet::default() };
        let input = ApplicabilityInput { change_set: Some(&cs), required_goals: Some(1), has_open_review_blockers: false, latest_cohort_source_hash: None, current_source_hash: cs.source_hash(), authoritative_source_hash: cs.source_hash() };
        let a = applicability(&input);
        assert_eq!(a.omitted_lanes(), vec!["architect", "cleaner", "terminal-critic"]);
        assert_eq!(a.selection, vec!["riskClass=low", "basisUnchanged=false"]);
        let b = applicability(&ApplicabilityInput { required_goals: None, ..input });
        assert_eq!(b.selection[2], "heavyweightReasons=progress-unknown");
    }
}

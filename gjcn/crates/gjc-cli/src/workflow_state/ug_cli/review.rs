//! `gjcn ultragoal review`(원본 `runUltragoalReview`·`resolveReviewSource`·`localDiffSource`·
//! `changeSetFromReviewSource`·`recordReviewFindingGoals`).

use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{Map, Value, json};

use super::qg_evidence::{self as ev, nes, nes_array};
use super::{Paths, Res, append_ledger, event, gid, gstatus, read_plan, read_structured, write_plan};
use crate::workflow_state::ug_change_set::{self, ChangePath, ChangeSet};
use crate::workflow_state::DEFAULT_ULTRAGOAL_OBJECTIVE;
use crate::workflow_state::ultragoal::Plan;
use crate::workflow_state::{Store, now_iso};

/// 원본 `spawnText`의 결과: (`ok`, stdout, stderr).
struct Spawned {
    ok: bool,
    stdout: String,
    stderr: String,
}

fn spawn(cwd: &Path, argv: &[&str]) -> Spawned {
    let out = Command::new(argv[0]).args(&argv[1..]).current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).output();
    match out {
        Ok(o) => match String::from_utf8(o.stdout) {
            Ok(stdout) => Spawned { ok: o.status.success(), stdout, stderr: String::from_utf8_lossy(&o.stderr).into_owned() },
            Err(_) => Spawned { ok: false, stdout: String::new(), stderr: "command stdout was not valid UTF-8".into() },
        },
        Err(e) => Spawned { ok: false, stdout: String::new(), stderr: e.to_string() },
    }
}

fn git(cwd: &Path, args: &[&str]) -> Spawned {
    let mut argv = vec!["git"];
    argv.extend_from_slice(args);
    spawn(cwd, &argv)
}

/// 원본 `localDiffSource`.
fn local_diff_source(cwd: &Path, kind: &str, branch: Option<&str>) -> Res<Value> {
    let mut m = Map::new();
    m.insert("kind".into(), json!(kind));
    if kind == "worktree" {
        let status = git(cwd, &["status", "--short"]);
        let stat = git(cwd, &["diff", "--stat"]);
        let unstaged = git(cwd, &["diff", "--name-status", "-z"]);
        let staged = git(cwd, &["diff", "--cached", "--name-status", "-z"]);
        let untracked = git(cwd, &["ls-files", "--others", "--exclude-standard", "-z"]);
        let unstaged_diff = git(cwd, &["diff"]);
        let staged_diff = git(cwd, &["diff", "--cached"]);
        if status.ok {
            m.insert("status".into(), json!(status.stdout));
        }
        if stat.ok {
            m.insert("diffStat".into(), json!(stat.stdout));
        }
        if unstaged_diff.ok && staged_diff.ok {
            let parts: Vec<&str> = [unstaged_diff.stdout.as_str(), staged_diff.stdout.as_str()].into_iter().filter(|s| !s.is_empty()).collect();
            m.insert("diff".into(), json!(parts.join("\n")));
        }
        let name_status = format!("{}{}", if unstaged.ok { unstaged.stdout.as_str() } else { "" }, if staged.ok { staged.stdout.as_str() } else { "" });
        m.insert("nameStatus".into(), json!(name_status));
        if untracked.ok {
            m.insert("untracked".into(), json!(untracked.stdout));
        }
        let incomplete = [&status, &stat, &unstaged, &staged, &untracked, &unstaged_diff, &staged_diff].iter().any(|s| !s.ok);
        m.insert("captureIncomplete".into(), json!(incomplete));
        return Ok(Value::Object(m));
    }
    if let Some(b) = branch
        && !git(cwd, &["rev-parse", "--verify", b]).ok
    {
        return Err(format!("review branch {b} does not resolve"));
    }
    let base = match branch {
        Some(b) => b.to_string(),
        None => ug_change_set::resolve_git_base(cwd)?,
    };
    let range = format!("{base}...HEAD");
    let stat = git(cwd, &["diff", "--stat", &range]);
    let name_status = git(cwd, &["diff", "--name-status", "-z", &range]);
    let diff = git(cwd, &["diff", &range]);
    m.insert("base".into(), json!(base));
    if let Some(b) = branch {
        m.insert("branch".into(), json!(b));
    }
    if stat.ok {
        m.insert("diffStat".into(), json!(stat.stdout));
    }
    if diff.ok {
        m.insert("diff".into(), json!(diff.stdout));
    }
    m.insert("nameStatus".into(), json!(if name_status.ok { name_status.stdout.as_str() } else { "" }));
    m.insert("captureIncomplete".into(), json!(!stat.ok || !name_status.ok || !diff.ok));
    Ok(Value::Object(m))
}

/// 원본 `path.resolve(cwd, p)`: 절대 경로로 만들고 `.`·`..`를 접는다.
fn resolve_path(cwd: &Path, p: &str) -> std::path::PathBuf {
    crate::workflow_state::ralplan::normalize(&cwd.join(p))
}

/// Bun `Bun.file(path).text()`의 흔한 실패 문구.
fn read_spec(path: &Path) -> Res<String> {
    if path.is_dir() {
        return Err("Directories cannot be read like files".into());
    }
    std::fs::read(path).map(|b| String::from_utf8_lossy(&b).into_owned()).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => format!("ENOENT: no such file or directory, open '{}'", path.display()),
        std::io::ErrorKind::PermissionDenied => format!("EACCES: permission denied, open '{}'", path.display()),
        _ => e.to_string(),
    })
}

/// 원본 `resolveReviewSource`: (`contractStrength`, source).
fn resolve_source(cwd: &Path, args: &[String], spec: Option<&str>) -> Res<(&'static str, Value)> {
    if let Some(spec) = spec.filter(|s| !s.is_empty()) {
        let absolute = resolve_path(cwd, spec);
        let (_, code_source) = resolve_source(cwd, args, None)?;
        let contract = read_spec(&absolute)?;
        return Ok(("strong", json!({"kind": "spec", "path": spec, "contract": contract, "codeSource": code_source})));
    }
    if let Some(pr) = super::flag_value(args, "--pr").filter(|p| !p.is_empty()) {
        let view = spawn(cwd, &["gh", "pr", "view", pr, "--json", "title,body,baseRefName"]);
        let diff = spawn(cwd, &["gh", "pr", "diff", pr]);
        if view.ok && diff.ok {
            return Ok(("thin-derived", json!({"kind": "pr", "pr": pr, "prSource": "gh", "metadata": view.stdout, "diff": diff.stdout})));
        }
        let gh_error = format!("{}{}", view.stderr, diff.stderr).trim().to_string();
        let local = local_diff_source(cwd, "pr-fallback", None)?;
        return Ok(("thin-derived", json!({"kind": "pr", "pr": pr, "prSource": "gh-unavailable", "ghError": gh_error, "local": local})));
    }
    if let Some(branch) = super::flag_value(args, "--branch").filter(|b| !b.is_empty()) {
        return Ok(("thin-derived", local_diff_source(cwd, "branch", Some(branch))?));
    }
    Ok(("thin-derived", local_diff_source(cwd, "worktree", None)?))
}

/// 원본 `parseUnifiedDiffPaths`.
fn parse_unified_diff(diff: &str) -> Vec<ChangePath> {
    let re = regex::Regex::new(r"^diff --git a/(.+?) b/(.+)$").expect("정규식");
    diff.split('\n')
        .filter(|l| l.starts_with("diff --git "))
        .filter_map(|l| re.captures(l))
        .map(|c| {
            let old = c[1].strip_prefix("./").unwrap_or(&c[1]).to_string();
            let new = c[2].strip_prefix("./").unwrap_or(&c[2]).to_string();
            let same = old == new;
            ChangePath { category: ug_change_set::categorize(&new), status: if same { "modified" } else { "renamed" }, old_path: (!same).then_some(old), path: new }
        })
        .collect()
}

fn text(source: &Value, key: &str) -> String {
    match source.get(key) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// 원본 `changeSetFromReviewSource`. 쓰는 몫은 컴퓨터 레드팀 요구 판정(경로·포착 불완전)뿐이다.
fn change_set(source: &Value) -> Option<ChangeSet> {
    let kind = nes(source.get("kind"));
    let incomplete = source.get("captureIncomplete") == Some(&Value::Bool(true));
    match kind.as_deref() {
        Some("spec") => source.get("codeSource").filter(|c| c.is_object()).and_then(change_set),
        Some("pr") if source.get("diff").is_some_and(Value::is_string) => Some(ChangeSet { paths: parse_unified_diff(&text(source, "diff")), capture_incomplete: true, ..ChangeSet::default() }),
        Some("pr") => source.get("local").filter(|l| l.is_object()).and_then(change_set).map(|c| ChangeSet { capture_incomplete: true, ..c }),
        Some("worktree") => {
            let status = if source.get("nameStatus").is_some_and(|v| !v.is_null()) { text(source, "nameStatus") } else { text(source, "status") };
            let paths = ug_change_set::merge_paths(vec![ug_change_set::parse_name_status(&status), ug_change_set::parse_untracked(&text(source, "untracked")), ug_change_set::ci_changed_rows()]);
            Some(ChangeSet { paths, capture_incomplete: incomplete, ..ChangeSet::default() })
        }
        Some("branch" | "pr-fallback") => {
            let paths = ug_change_set::merge_paths(vec![ug_change_set::parse_name_status(&text(source, "nameStatus")), ug_change_set::ci_changed_rows()]);
            Some(ChangeSet { paths, capture_incomplete: incomplete, ..ChangeSet::default() })
        }
        _ => None,
    }
}

/// 원본 `readOptionalExecutorQa`.
fn read_executor_qa(cwd: &Path, value: Option<&str>) -> Res<Value> {
    let Some(value) = value.filter(|v| !v.is_empty()) else {
        return Ok(json!({
            "status": "passed", "e2eStatus": "passed", "redTeamStatus": "passed",
            "evidence": "review evidence bundle was not supplied; runtime reports this as a finding",
            "e2eCommands": ["gjc ultragoal review"], "redTeamCommands": ["gjc ultragoal review"],
            "artifactRefs": [], "contractCoverage": [], "surfaceEvidence": [], "adversarialCases": [], "blockers": [],
        }));
    };
    let structured = read_structured(cwd, value)?;
    if !structured.is_object() {
        return Err("review --executor-qa-json must resolve to an executorQa object".into());
    }
    Ok(structured)
}

/// 원본 `recordReviewFindingGoals`.
fn record_finding_goals(store: &Store, paths: &Paths, findings: &[String]) -> Res<Vec<String>> {
    let now = now_iso();
    let mut plan = match read_plan(paths)? {
        Some(p) => p,
        None => Plan {
            brief: "Ultragoal review-start findings".into(),
            mode: "aggregate".into(),
            objective: DEFAULT_ULTRAGOAL_OBJECTIVE.into(),
            aliases: None,
            created_at: now.clone(),
            updated_at: now.clone(),
            goals: Vec::new(),
            binding: None,
            revision: None,
        },
    };
    let (mut ids, mut created) = (Vec::new(), Vec::new());
    for message in findings {
        let objective = message.trim();
        let existing = plan.goals.iter().find(|g| {
            g.pointer("/steering/kind").and_then(Value::as_str) == Some("review_blocker") && g.get("objective").and_then(Value::as_str).map(str::trim) == Some(objective) && !matches!(gstatus(g), "complete" | "superseded")
        });
        if let Some(g) = existing {
            let id = gid(g).to_string();
            if !ids.contains(&id) {
                ids.push(id);
            }
            continue;
        }
        let id = super::steer::next_goal_id(&plan, 1);
        plan.goals.push(json!({"id": id, "title": "Resolve ultragoal review finding", "objective": message, "status": "pending", "createdAt": now, "updatedAt": now, "steering": {"kind": "review_blocker"}}));
        ids.push(id.clone());
        created.push(id);
    }
    if !created.is_empty() {
        plan.updated_at = now;
        write_plan(store, paths, &mut plan)?;
        append_ledger(store, paths, event(vec![("event", json!("review_blockers_recorded")), ("blockerGoalIds", json!(created)), ("findings", json!(findings))]))?;
    }
    Ok(ids)
}

/// `review`의 결과와 목표 모드 요청 여부(`blockerGoalIds`가 있으면 참).
pub(super) fn review(store: &Store, paths: &Paths, args: &[String], json_out: bool) -> Res<(String, bool)> {
    let start = match super::flag_value(args, "--mode") {
        None | Some("review-only") => false,
        Some("review-start") => true,
        Some(_) => return Err("review --mode must be review-only or review-start".into()),
    };
    let (strength, source) = resolve_source(&store.cwd, args, super::flag_value(args, "--spec"))?;
    let cs = change_set(&source);
    let qa = read_executor_qa(&store.cwd, super::flag_value(args, "--executor-qa-json").or_else(|| super::flag_value(args, "--executor-qa")))?;
    let qa = qa.as_object().expect("객체만 통과");
    let mut findings = Vec::new();
    let requires = cs.as_ref().is_some_and(|c| c.capture_incomplete || c.paths.iter().any(ug_change_set::is_computer_surface));
    if let Err(e) = ev::validate_executor_qa(&store.cwd, qa, requires) {
        findings.push(e);
    }
    for b in nes_array(qa.get("blockers")).unwrap_or_default() {
        findings.push(format!("executorQa.blockers: {b}"));
    }
    let weak = strength == "thin-derived";
    let clean = strength == "strong" && findings.is_empty();
    let verdict = if clean {
        "pass"
    } else if weak && findings.is_empty() {
        "inconclusive: weak-contract"
    } else {
        "fail"
    };
    let mut result = Map::new();
    result.insert("verdict".into(), json!(verdict));
    result.insert("contractStrength".into(), json!(strength));
    result.insert("cleanPassEligible".into(), json!(clean));
    result.insert("source".into(), source);
    result.insert("findings".into(), Value::Array(findings.iter().map(|m| json!({"severity": "blocker", "message": m})).collect()));
    result.insert("artifactValidationSummary".into(), json!({"validator": "validateExecutorQaRedTeamEvidenceForReview", "mode": "review", "passed": findings.is_empty(), "findingCount": findings.len()}));
    result.insert("weakContractCapApplied".into(), json!(weak));
    let mut blockers = Vec::new();
    if start && !findings.is_empty() {
        blockers = record_finding_goals(store, paths, &findings)?;
        result.insert("blockerGoalIds".into(), json!(blockers));
    }
    let out = if json_out { format!("{}\n", serde_json::to_string_pretty(&Value::Object(result)).unwrap_or_default()) } else { format!("{verdict}\n") };
    Ok((out, !blockers.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 통합_diff_경로는_이름바꿈을_가린다() {
        let rows = parse_unified_diff("diff --git a/x.rs b/x.rs\n+a\ndiff --git a/old.ts b/packages/coding-agent/src/tools/computer.ts\n");
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].path.as_str(), rows[0].status, rows[0].old_path.as_deref()), ("x.rs", "modified", None));
        assert_eq!((rows[1].status, rows[1].old_path.as_deref(), rows[1].category), ("renamed", Some("old.ts"), "tool"));
    }

    #[test]
    fn pr_diff_원천은_늘_포착_불완전() {
        let cs = change_set(&json!({"kind": "pr", "diff": ""})).expect("변경 집합");
        assert!(cs.capture_incomplete);
        let spec = change_set(&json!({"kind": "spec", "codeSource": {"kind": "branch", "nameStatus": "M\0a.rs\0"}})).expect("변경 집합");
        assert_eq!(spec.paths.len(), 1);
        assert!(change_set(&json!({"kind": "other"})).is_none());
    }
}

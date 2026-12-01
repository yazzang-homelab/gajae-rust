//! `bisect` 도구: `git bisect`를 셸 술어로 돌려 문제를 만든(또는 고친) 커밋을 찾고 작업 트리를 되돌린다(원본 `tools/bisect.ts`).
//!
//! # 미구현
//! - 술어가 이 에이전트의 tmux 창에 키를 보내는지 막는 검사(`tmux-self-injection-guard.ts` `checkTmuxSelfInjection`, 3500여 줄의 정적 분석).
//!   이 재구현의 `bash`에도 없다. 원본도 창 정체(`TMUX_PANE` 등)가 없으면 이 검사를 하지 않는다.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use futures::future::BoxFuture;
use gjc_core::{AgentTool, Cancel, ToolContext, ToolError, ToolResult};
use regex::Regex;
use serde_json::{Map, Value, json};
use tokio::process::Command;

use crate::bash::NON_INTERACTIVE_ENV;

const DESCRIPTION: &str = include_str!("../prompts/bisect.md");
const DEFAULT_MAX_STEPS: u64 = 40;
const DEFAULT_STEP_TIMEOUT_MS: u64 = 10 * 60 * 1000;
/// `git bisect run` 관례: 술어가 125로 끝나면 "이 리비전은 시험할 수 없다".
const SKIP_EXIT_CODE: i32 = 125;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Good,
    Bad,
    Skip,
}

impl Verdict {
    fn as_str(self) -> &'static str {
        match self {
            Verdict::Good => "good",
            Verdict::Bad => "bad",
            Verdict::Skip => "skip",
        }
    }
}

struct Step {
    rev: String,
    verdict: Verdict,
}

struct Outcome {
    culprit: Option<String>,
    steps: Vec<Step>,
    concluded: bool,
    reason: Option<String>,
}

/// `git bisect good|bad`의 출력에서 "처음 나쁜" 커밋을 꺼낸다(원본 `parseFirstBadCommit`).
pub fn parse_first_bad_commit(output: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?m)^\s*([0-9a-f]{7,40})\s+is the first (?:bad|'bad') commit\b").unwrap());
    re.captures(output).map(|c| c[1].to_string())
}

fn only_skipped(output: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)only '?skip'?ped commits left to test").unwrap()).is_match(output)
}

/// 술어 종료 코드를 판정으로 바꾼다. `invert`는 good/bad를 뒤바꾸되 skip은 건드리지 않는다(원본 `classifyExit`).
pub fn classify_exit(exit_code: i32, invert: bool) -> Verdict {
    if exit_code == SKIP_EXIT_CODE {
        return Verdict::Skip;
    }
    let verdict = if exit_code == 0 { Verdict::Good } else { Verdict::Bad };
    match (invert, verdict) {
        (false, v) => v,
        (true, Verdict::Good) => Verdict::Bad,
        (true, _) => Verdict::Good,
    }
}

struct GitOut {
    exit_code: i32,
    stdout: String,
    stderr: String,
}

/// 원본 `runCommand`: `-c core.fsmonitor=false -c core.untrackedCache=false`를 앞에 붙이고, 읽기 전용이면 `--no-optional-locks`도 붙인다.
async fn git_run(cwd: &Path, args: &[&str], read_only: bool, cancel: &Cancel) -> Result<GitOut, ToolError> {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "core.fsmonitor=false", "-c", "core.untrackedCache=false"]);
    if read_only {
        cmd.arg("--no-optional-locks");
    }
    cmd.args(args).current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound { ToolError::new("git is not installed.") } else { ToolError::new(e.to_string()) }
    })?;
    let out = tokio::select! {
        out = child.wait_with_output() => out.map_err(|e| ToolError::new(e.to_string()))?,
        () = cancel.cancelled() => return Ok(GitOut { exit_code: 143, stdout: String::new(), stderr: String::new() }),
    };
    Ok(GitOut {
        exit_code: out.status.code().unwrap_or(128 + std::os::unix::process::ExitStatusExt::signal(&out.status).unwrap_or(0)),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// 원본 `runChecked`: 0이 아니면 `GitCommandError`(문구는 stderr, 없으면 stdout, 없으면 `git … failed with exit code N`).
async fn git_checked(cwd: &Path, args: &[&str], read_only: bool, cancel: &Cancel) -> Result<String, ToolError> {
    let out = git_run(cwd, args, read_only, cancel).await?;
    if out.exit_code != 0 {
        let (stderr, stdout) = (out.stderr.trim(), out.stdout.trim());
        return Err(ToolError::new(if !stderr.is_empty() {
            stderr.to_string()
        } else if !stdout.is_empty() {
            stdout.to_string()
        } else {
            format!("git {} failed with exit code {}", args.join(" "), out.exit_code)
        }));
    }
    Ok(out.stdout)
}

fn aborted() -> ToolError {
    ToolError::new("Operation aborted")
}

fn throw_if_aborted(cancel: &Cancel) -> Result<(), ToolError> {
    if cancel.is_cancelled() { Err(aborted()) } else { Ok(()) }
}

/// 술어를 `sh -c`로 돌려 종료 코드를 돌려준다. 시간이 넘으면 죽이고 skip(125)로 본다.
async fn evaluate_predicate(run: &str, cwd: &Path, timeout_ms: u64, cancel: &Cancel) -> Result<i32, ToolError> {
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(run).current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
    for (k, v) in NON_INTERACTIVE_ENV {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().map_err(|e| ToolError::new(format!("Failed to run bisect predicate: {e}")))?;
    let terminate = |child: &tokio::process::Child| {
        if let Some(pid) = child.id() {
            // SAFETY: 우리가 띄운 자식 프로세스에 SIGTERM을 보낸다.
            unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        }
    };
    enum End {
        Exited(std::io::Result<std::process::ExitStatus>),
        TimedOut,
        Aborted,
    }
    let end = tokio::select! {
        status = child.wait() => End::Exited(status),
        () = tokio::time::sleep(Duration::from_millis(timeout_ms)) => End::TimedOut,
        () = cancel.cancelled() => End::Aborted,
    };
    match end {
        End::Exited(status) => {
            let status = status.map_err(|e| ToolError::new(format!("Failed to run bisect predicate: {e}")))?;
            if cancel.is_cancelled() {
                return Err(aborted());
            }
            Ok(status.code().unwrap_or(128 + std::os::unix::process::ExitStatusExt::signal(&status).unwrap_or(0)))
        }
        End::TimedOut => {
            terminate(&child);
            let _ = child.wait().await;
            Ok(SKIP_EXIT_CODE)
        }
        End::Aborted => {
            terminate(&child);
            let _ = child.wait().await;
            Err(aborted())
        }
    }
}

fn format_steps(steps: &[Step]) -> String {
    if steps.is_empty() {
        return "  (seeded range converged immediately)".to_string();
    }
    steps
        .iter()
        .enumerate()
        .map(|(i, s)| format!("  {}. {} → {}", i + 1, s.rev.chars().take(12).collect::<String>(), s.verdict.as_str()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 정리 뒤 작업 트리 상태를 정직하게 적는다(원본 `describeRestore`).
async fn describe_restore(cwd: &Path, cancel: &Cancel) -> String {
    let status = |untracked: &'static str| async move {
        let arg = format!("--untracked-files={untracked}");
        git_checked(cwd, &["status", "--porcelain=v1", &arg], true, cancel).await.unwrap_or_default().trim().to_string()
    };
    let tracked = status("no").await;
    if !tracked.is_empty() {
        return format!("WARNING: working tree not fully restored — tracked changes remain after teardown:\n{tracked}");
    }
    if !status("all").await.is_empty() {
        return "Working tree restored: tracked files reset to their pre-bisect state (untracked files the predicate created are left in place).".to_string();
    }
    "Working tree restored to its pre-bisect state.".to_string()
}

struct Params {
    good: String,
    bad: String,
    run: String,
    invert: bool,
    max_steps: u64,
    step_timeout_ms: u64,
}

fn parse_params(args: &Value) -> Result<Params, ToolError> {
    Ok(Params {
        good: crate::req_str(args, "good")?.to_string(),
        bad: args.get("bad").and_then(Value::as_str).unwrap_or("HEAD").to_string(),
        run: crate::req_str(args, "run")?.to_string(),
        invert: args.get("invert").and_then(Value::as_bool).unwrap_or(false),
        max_steps: args.get("maxSteps").and_then(Value::as_u64).unwrap_or(DEFAULT_MAX_STEPS),
        step_timeout_ms: args.get("stepTimeoutMs").and_then(Value::as_u64).unwrap_or(DEFAULT_STEP_TIMEOUT_MS),
    })
}

/// `bisect` 도구.
#[derive(Debug, Default)]
pub struct BisectTool;

/// 이분 탐색 본체(원본 `runBisectController`): 한 걸음마다 판정해 `git bisect good|bad|skip`로 표시한다.
async fn run_controller(cwd: &Path, p: &Params, cancel: &Cancel) -> Result<Outcome, ToolError> {
    let mut steps: Vec<Step> = Vec::new();
    for _ in 0..p.max_steps {
        throw_if_aborted(cancel)?;
        let head = git_run(cwd, &["rev-parse", "HEAD"], true, cancel).await?;
        let rev = Some(head.stdout.trim().to_string()).filter(|s| head.exit_code == 0 && !s.is_empty()).unwrap_or_else(|| "HEAD".to_string());
        let exit = evaluate_predicate(&p.run, cwd, p.step_timeout_ms, cancel).await?;
        let verdict = classify_exit(exit, p.invert);
        steps.push(Step { rev, verdict });
        let marked = git_run(cwd, &["bisect", verdict.as_str()], false, cancel).await?;
        let output = format!("{}\n{}", marked.stdout, marked.stderr);
        if marked.exit_code != 0 {
            let reason = output.trim();
            return Ok(Outcome {
                culprit: None,
                steps,
                concluded: false,
                reason: Some(if reason.is_empty() { format!("git bisect {} failed with exit code {}", verdict.as_str(), marked.exit_code) } else { reason.to_string() }),
            });
        }
        if let Some(culprit) = parse_first_bad_commit(&output) {
            return Ok(Outcome { culprit: Some(culprit), steps, concluded: true, reason: None });
        }
        if only_skipped(&output) {
            return Ok(Outcome { culprit: None, steps, concluded: false, reason: Some("only skipped commits are left to test — the result is undetermined".into()) });
        }
    }
    Ok(Outcome { culprit: None, steps, concluded: false, reason: Some(format!("reached the {}-step limit without converging", p.max_steps)) })
}

async fn seed_and_run(cwd: &Path, p: &Params, good_sha: &str, bad_sha: &str, cancel: &Cancel) -> Result<Outcome, ToolError> {
    git_checked(cwd, &["bisect", "start"], false, cancel).await?;
    let bad_mark = git_run(cwd, &["bisect", "bad", bad_sha], false, cancel).await?;
    if bad_mark.exit_code != 0 {
        let msg = if bad_mark.stderr.trim().is_empty() { bad_mark.stdout.trim() } else { bad_mark.stderr.trim() };
        return Err(ToolError::new(format!("git bisect bad failed: {msg}")));
    }
    let good_mark = git_run(cwd, &["bisect", "good", good_sha], false, cancel).await?;
    if good_mark.exit_code != 0 {
        let msg = if good_mark.stderr.trim().is_empty() { good_mark.stdout.trim() } else { good_mark.stderr.trim() };
        return Err(ToolError::new(format!("git bisect good failed: {msg}")));
    }
    // 아주 짧은 구간은 씨앗 표시만으로 끝날 수 있다.
    if let Some(culprit) = parse_first_bad_commit(&format!("{}\n{}", good_mark.stdout, good_mark.stderr)) {
        return Ok(Outcome { culprit: Some(culprit), steps: Vec::new(), concluded: true, reason: None });
    }
    run_controller(cwd, p, cancel).await
}

async fn repo_root(cwd: &Path, cancel: &Cancel) -> Option<PathBuf> {
    let out = git_run(cwd, &["rev-parse", "--show-toplevel"], true, cancel).await.ok()?;
    let root = out.stdout.trim().to_string();
    if out.exit_code != 0 || root.is_empty() { None } else { Some(PathBuf::from(root)) }
}

async fn resolve_ref(cwd: &Path, name: &str, cancel: &Cancel) -> Option<String> {
    let out = git_run(cwd, &["rev-parse", name], true, cancel).await.ok()?;
    let sha = out.stdout.trim().to_string();
    if out.exit_code != 0 || sha.is_empty() { None } else { Some(sha) }
}

async fn execute_bisect(args: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
    let p = parse_params(&args)?;
    let cancel = &ctx.cancel;
    let Some(cwd) = repo_root(&ctx.cwd, cancel).await else {
        return Err(ToolError::new("bisect requires a git repository; the current directory is not inside a git worktree."));
    };
    let dirty = git_checked(&cwd, &["status", "--porcelain=v1", "--untracked-files=no"], true, cancel).await?;
    if !dirty.trim().is_empty() {
        return Err(ToolError::new(
            "Working tree has uncommitted changes. Commit or stash them before bisecting — git bisect checks out historical commits and would clobber uncommitted work.",
        ));
    }
    let Some(good_sha) = resolve_ref(&cwd, &p.good, cancel).await else {
        return Err(ToolError::new(format!("Could not resolve the good ref: {}", p.good)));
    };
    let Some(bad_sha) = resolve_ref(&cwd, &p.bad, cancel).await else {
        return Err(ToolError::new(format!("Could not resolve the bad ref: {}", p.bad)));
    };
    if good_sha == bad_sha {
        return Err(ToolError::new("good and bad resolve to the same commit; there is nothing to bisect."));
    }
    if git_run(&cwd, &["merge-base", "--is-ancestor", &good_sha, &bad_sha], true, cancel).await?.exit_code != 0 {
        return Err(ToolError::new(format!(
            "good ({}) must be an ancestor of bad ({}). Swap them or pick a correct known-good commit.",
            p.good, p.bad
        )));
    }
    // 이전의 끊긴 이분 탐색이 남긴 상태를 먼저 치운다(탐색 중이 아니면 아무 일도 없다).
    let _ = git_run(&cwd, &["bisect", "reset"], false, cancel).await;
    let outcome = seed_and_run(&cwd, &p, &good_sha, &bad_sha, cancel).await;
    // 오류·중단이어도 늘 작업 트리를 되돌린다: 술어가 고친 추적 파일은 되돌리고(시작 전 트리는 깨끗했다), 원래 HEAD로 돌아간다.
    let _ = git_checked(&cwd, &["reset", "--hard"], false, cancel).await;
    let _ = git_run(&cwd, &["bisect", "reset"], false, cancel).await;
    let outcome = outcome?;
    let restore_line = describe_restore(&cwd, cancel).await;

    let steps_json: Vec<Value> = outcome.steps.iter().map(|s| json!({"rev": s.rev, "verdict": s.verdict.as_str()})).collect();
    let mut details = Map::new();
    details.insert("culprit".into(), outcome.culprit.as_ref().map_or(Value::Null, |c| json!(c)));
    details.insert("invert".into(), json!(p.invert));
    details.insert("concluded".into(), json!(outcome.concluded));
    details.insert("steps".into(), Value::Array(steps_json));

    if let (true, Some(culprit)) = (outcome.concluded, outcome.culprit.as_ref()) {
        let info = describe_commit(&cwd, culprit, cancel).await;
        let mut lines = vec![if p.invert { format!("First fixing commit: {culprit}") } else { format!("First bad commit: {culprit}") }];
        if let Some(info) = &info {
            lines.push(format!("Author:  {}", info.author));
            lines.push(format!("Date:    {}", info.date));
            lines.push(format!("Subject: {}", info.subject));
            if !info.stat.is_empty() {
                lines.extend(["".to_string(), "Files changed:".to_string(), info.stat.clone()]);
            }
            details.insert("author".into(), json!(info.author));
            details.insert("date".into(), json!(info.date));
            details.insert("subject".into(), json!(info.subject));
        }
        lines.extend(["".to_string(), format!("Tested {} revision(s):", outcome.steps.len()), format_steps(&outcome.steps), "".to_string(), restore_line]);
        return Ok(ToolResult::text(lines.join("\n")).with_details(Value::Object(details)));
    }
    if let Some(reason) = &outcome.reason {
        details.insert("reason".into(), json!(reason));
    }
    let lines = [
        format!("Bisect did not converge: {}.", outcome.reason.as_deref().unwrap_or("unknown reason")),
        String::new(),
        format!("Tested {} revision(s):", outcome.steps.len()),
        format_steps(&outcome.steps),
        String::new(),
        restore_line,
    ];
    Ok(ToolResult::text(lines.join("\n")).with_details(Value::Object(details)))
}

struct CommitInfo {
    author: String,
    date: String,
    subject: String,
    stat: String,
}

/// 원본 `git.bisect.describe`: 작성자·날짜·제목과 변경 통계. 실패하면 `None`.
async fn describe_commit(cwd: &Path, sha: &str, cancel: &Cancel) -> Option<CommitInfo> {
    let meta = git_checked(cwd, &["show", "-s", "--format=%H%n%an <%ae>%n%aI%n%s", sha], true, cancel).await.ok()?;
    let stat = git_checked(cwd, &["show", "--stat", "--format=", sha], true, cancel).await.ok()?;
    let mut parts = meta.split('\n');
    let _sha = parts.next();
    let mut next = || parts.next().unwrap_or("").to_string();
    Some(CommitInfo { author: next(), date: next(), subject: next(), stat: stat.trim().to_string() })
}

impl AgentTool for BisectTool {
    fn name(&self) -> &str {
        "bisect"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "good": { "type": "string", "minLength": 1, "description": "A known-good commit-ish (must be an ancestor of `bad`) where the predicate passes." },
                "bad": { "default": "HEAD", "description": "A known-bad commit-ish (defaults to HEAD) where the predicate fails.", "type": "string", "minLength": 1 },
                "run": { "type": "string", "minLength": 1, "description": "Shell command evaluated at each revision. Exit 0 = good, 125 = skip, any other non-zero = bad." },
                "invert": { "default": false, "description": "Find the commit that FIXED the behavior instead of the one that broke it (exit 0 is treated as bad).", "type": "boolean" },
                "maxSteps": { "default": 40, "description": "Maximum bisection steps before giving up.", "type": "integer", "exclusiveMinimum": 0, "maximum": 1000 },
                "stepTimeoutMs": { "default": 600000, "description": "Per-step timeout in milliseconds; a timed-out step is treated as a skip.", "type": "integer", "exclusiveMinimum": 0 }
            },
            "required": ["good", "run"],
            "additionalProperties": false
        })
    }

    fn intent(&self, args: &Value) -> Option<String> {
        Some(match args.get("run").and_then(Value::as_str).filter(|r| !r.is_empty()) {
            Some(run) => format!("bisecting: {run}"),
            None => "bisecting regression".to_string(),
        })
    }

    fn execute<'a>(&'a self, _tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(execute_bisect(args, ctx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn git(dir: &Path, args: &[&str]) {
        let date = "2024-01-01T00:00:00Z";
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// f가 c1~c3에서 ok, c4~c6에서 bad인 저장소.
    fn repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        git(d.path(), &["init", "-q", "-b", "main"]);
        for i in 1..=6 {
            std::fs::write(d.path().join("f"), if i <= 3 { "ok\n" } else { "bad\n" }).unwrap();
            std::fs::write(d.path().join("n"), format!("{i}\n")).unwrap();
            git(d.path(), &["add", "-A"]);
            git(d.path(), &["commit", "-q", "-m", &format!("c{i}")]);
            if i == 1 {
                git(d.path(), &["tag", "v1"]);
            }
        }
        d
    }

    async fn bisect(dir: &Path, args: Value) -> Result<ToolResult, ToolError> {
        let mut full = json!({"bad": "HEAD", "invert": false, "maxSteps": 40, "stepTimeoutMs": 600000});
        full.as_object_mut().unwrap().extend(args.as_object().unwrap().clone());
        BisectTool.execute("t", full, ToolContext::new(dir)).await
    }

    #[tokio::test]
    async fn 처음_나쁜_커밋을_찾고_작업_트리를_되돌린다() {
        let d = repo();
        let r = bisect(d.path(), json!({"good": "v1", "run": "grep -q ok f"})).await.unwrap();
        let text = r.joined_text();
        assert!(text.starts_with("First bad commit: "), "{text}");
        assert!(text.contains("Subject: c4"), "{text}");
        assert_eq!(r.details.as_ref().unwrap()["concluded"], json!(true));
        // 되돌린 뒤 HEAD 가지에 있고 파일이 깨끗하다.
        let status = std::process::Command::new("git").args(["status", "--porcelain"]).current_dir(d.path()).output().unwrap();
        assert!(status.stdout.is_empty());
    }

    #[tokio::test]
    async fn invert이면_고친_커밋을_찾는다() {
        let d = repo();
        let r = bisect(d.path(), json!({"good": "v1", "run": "grep -q bad f", "invert": true})).await.unwrap();
        assert!(r.joined_text().starts_with("First fixing commit: "), "{}", r.joined_text());
    }

    #[tokio::test]
    async fn 시작_조건이_틀리면_원본_문구로_거절한다() {
        let d = repo();
        let e = |r: Result<ToolResult, ToolError>| r.unwrap_err().0;
        assert_eq!(e(bisect(d.path(), json!({"good": "nope", "run": "true"})).await), "Could not resolve the good ref: nope");
        assert_eq!(e(bisect(d.path(), json!({"good": "HEAD", "run": "true"})).await), "good and bad resolve to the same commit; there is nothing to bisect.");
        std::fs::write(d.path().join("f"), "dirty\n").unwrap();
        assert!(e(bisect(d.path(), json!({"good": "v1", "run": "true"})).await).starts_with("Working tree has uncommitted changes."));
        let plain = tempfile::tempdir().unwrap();
        assert_eq!(e(bisect(plain.path(), json!({"good": "v1", "run": "true"})).await), "bisect requires a git repository; the current directory is not inside a git worktree.");
    }

    #[test]
    fn 종료_코드를_판정으로_바꾼다() {
        assert_eq!(classify_exit(0, false), Verdict::Good);
        assert_eq!(classify_exit(1, false), Verdict::Bad);
        assert_eq!(classify_exit(125, false), Verdict::Skip);
        assert_eq!(classify_exit(0, true), Verdict::Bad);
        assert_eq!(classify_exit(125, true), Verdict::Skip);
        assert_eq!(parse_first_bad_commit("abc1234 is the first bad commit\n").as_deref(), Some("abc1234"));
        assert_eq!(parse_first_bad_commit("nothing"), None);
    }
}
